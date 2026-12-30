//! Only the neighbouring commands are played when the kit exercises
//! operator requests against the real worker.
use super::*;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};

pub(super) struct Pending {
    way: String,
    task: tokio::task::AbortHandle,
    pub(super) answer: Shared<BoxFuture<'static, WayOutcome>>,
}

pub trait Admin: Send + Sync + 'static {
    fn life(&self, _key: &str) -> Result<Option<u64>> {
        Ok(None)
    }
    fn remove_place(&self, key: &str, id: &str, life: Option<u64>) -> Result<Value>;
    fn refresh(&self, repo: &str, unit: &str) -> Result<()>;
}

impl Admin for Lane {
    fn life(&self, key: &str) -> Result<Option<u64>> {
        let list = self.listed()?;
        let rows = list.as_array().context("invalid tree list")?;
        Ok(rows
            .iter()
            .find(|row| row["key"] == key)
            .map(|row| row["life"].as_u64().unwrap_or(0)))
    }

    fn remove_place(&self, key: &str, id: &str, life: Option<u64>) -> Result<Value> {
        self.settle_place(key)?;
        let mut args = vec![key, "--salvage", "--id", id];
        let life = life.map(|n| n.to_string());
        if let Some(life) = life.as_deref() {
            args.extend(["--life", life]);
        }
        self.tree("remove", &args, None)
    }
    fn refresh(&self, repo: &str, unit: &str) -> Result<()> {
        self.refresh_recipe(repo, unit)
    }
}

async fn save_outcome(h: &dyn Hub, name: &str, outcome: &WayOutcome) -> Result<()> {
    let value = match outcome {
        WayOutcome::Done(change) => json!({"done":change}),
        WayOutcome::Refused(reason) => json!({"refused":reason}),
    };
    match h.doc_create(name, value).await {
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

impl Worker {
    /// The kit keeps the claim and redelivers the same override until it
    /// gets an outcome. Keep the result for that delivery. In particular,
    /// asking again during a removal must not start another tree command.
    pub(super) async fn tree_override(
        &self,
        h: Bus,
        m: &Message,
        ov: &Override,
    ) -> Option<WayOutcome> {
        let id = &m.env.id;
        let name = format!("doc.builder.tree-result.{id}");
        // The kit may still have no record after a handover or a lost write.
        match h.doc_get(&name).await {
            Ok(Some(doc)) => {
                self.tree_overrides.lock().unwrap().remove(id);
                let value = doc.value;
                return Some(if let Some(reason) = value["refused"].as_str() {
                    WayOutcome::Refused(reason.into())
                } else {
                    match serde_json::from_value(value["done"].clone()) {
                        Ok(change) => WayOutcome::Done(change),
                        Err(error) => WayOutcome::Refused(error.to_string()),
                    }
                });
            }
            Err(error) => {
                tracing::warn!(%id, %error, "cannot read the tree override result");
                return None;
            }
            Ok(None) => {}
        }
        // A failed save (or a panicked job) still has its local outcome.
        // Retry only the write. The next delivery reads the winning record.
        let pending = self
            .tree_overrides
            .lock()
            .unwrap()
            .get(id)
            .map(|job| job.answer.clone());
        if let Some(answer) = pending {
            let outcome = answer.now_or_never()?;
            if let Err(error) = save_outcome(h.as_ref(), &name, &outcome).await {
                tracing::warn!(%name, %error, "retrying tree override result");
            }
            return None;
        }
        let mut jobs = self.tree_overrides.lock().unwrap();
        // Leave excess work on the hub, not in a queue of spawned tasks.
        if jobs
            .values()
            .any(|j| j.way == ov.way && !j.task.is_finished())
        {
            return None;
        }
        let (worker, request, action) = (self.clone(), m.clone(), ov.clone());
        let work = tokio::spawn(async move {
            let outcome = match worker.way(h.clone(), &request, &action).await {
                Ok(change) => WayOutcome::Done(change),
                Err(error) => WayOutcome::Refused(error.to_string()),
            };
            let save = || save_outcome(h.as_ref(), &name, &outcome);
            if let Err(error) = worker.insist(h.as_ref(), &request.env.id, save).await {
                tracing::error!(%name, %error, "could not save tree override result");
            }
            outcome
        });
        let job = Pending {
            way: ov.way.clone(),
            task: work.abort_handle(),
            answer: work
                .map(|done| done.unwrap_or_else(|e| WayOutcome::Refused(e.to_string())))
                .boxed()
                .shared(),
        };
        jobs.insert(id.clone(), job);
        None
    }

    /// After the service stops, no new override can start. On a second
    /// stop, recovery_ended still waits for any blocking checkout thread.
    pub(crate) async fn finish_tree_overrides(&self) {
        let jobs = std::mem::take(&mut *self.tree_overrides.lock().unwrap());
        for mut job in jobs.into_values() {
            tokio::select! {
                _ = &mut job.answer => {}
                () = self.ended_running() => {
                    job.task.abort();
                    job.answer.await;
                }
            }
        }
    }

    /// `work` removes or uses a checkout for no build. Its thread goes on when nobody waits
    /// for it any more, and [`Worker::recovery_ended`] waits until it is done.
    pub(super) async fn on_checkout<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let working = self.checkouts.clone().read_owned().await;
        let done = tokio::task::spawn_blocking(move || {
            let _working = working;
            work()
        });
        done.await?
    }

    pub(super) async fn remove_override(
        &self,
        h: &dyn Hub,
        item: &Value,
        id: &str,
    ) -> Result<Changed> {
        let host = field(item, "host")?;
        ensure!(host == self.lane.cfg.host, "different host");
        let key = field(item, "id")?;
        let (owner, place) = key.split_once('=').context("missing place")?;
        ensure!(owner == host, "different key host");
        let (repo, issue) = place
            .split_once('=')
            .map_or((place, None), |(r, i)| (r, Some(i)));
        ensure!(
            hgl_ai_kit::hub::is_repo(repo)
                && issue.is_none_or(|s| !s.is_empty()
                    && s.len() <= 19
                    && !s.starts_with('0')
                    && s.bytes().all(|c| c.is_ascii_digit())),
            "invalid place key"
        );
        let issue = issue.map(str::parse::<u64>).transpose()?;
        let lock = self.cleanup.clone().lock_owned().await;
        let history = self.history(h).await?;
        // Bind retries to the original place and end, even if the process
        // dies after tree records the removal but before the kit answers.
        let name = format!("doc.builder.salvage.{id}");
        let plan = match h.doc_get(&name).await? {
            Some(doc) => {
                ensure!(doc.value["key"] == key, "different removal key");
                ensure!(
                    issue.is_none() || doc.value["life"].is_u64(),
                    "no task place at first request"
                );
                doc.value
            }
            None => {
                let (life, target) = if let Some(issue) = issue {
                    let admin = self.admin.clone();
                    let place = key.to_owned();
                    let life = self.on_checkout(move || admin.life(&place)).await?;
                    (life, self.salvage_target(h, repo, issue).await?)
                } else {
                    (None, Value::Null)
                };
                let plan = json!({"key":key,"life":life,"target":target});
                h.doc_create(&name, plan.clone()).await?;
                plan
            }
        };
        let life = plan["life"].as_u64();
        let admin = self.admin.clone();
        let (place, request) = (key.to_owned(), id.to_owned());
        // Cancellation drops the async waiter, but the command must still
        // exclude automatic removal until its blocking thread returns.
        let (result, _lock) = self
            .on_checkout(move || {
                let result = admin.remove_place(&place, &request, life)?;
                Ok((result, lock))
            })
            .await?;
        if let Some(issue) = issue {
            let handled = self.finish_salvage(h, repo, issue, &plan["target"]).await?;
            if !handled && result["repeated"] != true {
                for doc in history.values() {
                    let row = &doc.value;
                    // A waiting build still writes at the revision it read.
                    if self.of_task_here(row, repo, issue) && row["gone"] != true && !pending(row) {
                        self.mark_gone(h, field(row, "id")?, true).await?;
                    }
                }
            }
        }
        Ok(Changed {
            before: Some(item.clone()),
            after: Some(result),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Played;
    impl Admin for Played {
        fn remove_place(&self, key: &str, _: &str, _: Option<u64>) -> Result<Value> {
            assert!(matches!(key, "host-a=demo=12" | "host-a=demo"));
            Ok(json!({"key":key,"marked":true}))
        }
        fn refresh(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
    }
    async fn worker(root: &std::path::Path) -> Worker {
        let cfg = serde_json::from_value(json!({"host":"host-a","root":root,"tree":root.join("tree"),"checks":"unused","toolchain":"example"}))
        .unwrap();
        Worker::new(Lane::new(cfg).await.unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_whole_place_on_this_host_reaches_tree() {
        let temp = tempfile::tempdir().unwrap();
        let (_, h) = crate::service::tests::hub();
        let worker = worker(temp.path()).await.with_admin(Arc::new(Played));
        for item in [
            json!({"host":"host-b","id":"host-b=demo=12"}),
            json!({"host":"host-b","id":"host-a=demo=12"}),
            json!({"host":"host-a","id":"host-b=demo=12"}),
            json!({"host":"host-a","id":"host-a=demo=12=gate"}),
            json!({"host":"host-a","repo":"demo","issue":12,"kind":"task"}),
            json!({"id":"host-a=demo"}),
        ] {
            assert!(
                worker
                    .remove_override(h.as_ref(), &item, "remove")
                    .await
                    .is_err()
            );
        }
        for (key, id) in [("host-a=demo=12", "task"), ("host-a=demo", "main")] {
            let item = json!({"host":"host-a","id":key});
            let change = worker.remove_override(h.as_ref(), &item, id).await.unwrap();
            assert_eq!(change.before, Some(item));
            assert_eq!(change.after, Some(json!({"key":key,"marked":true})));
        }
    }

    crate::integration_items!("src_service_admin_tests.rs");
}
