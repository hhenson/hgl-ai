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
    fn main_tip(
        &self,
        _repo: &str,
        _unit: &str,
        _head: &str,
        _pair: (&str, &str),
    ) -> Result<String> {
        anyhow::bail!("main admission unavailable")
    }
    /// The `life` and `opening` of the task's place `key` by tree's list, from whichever of its
    /// trees still stand. Null where tree states none.
    fn listed_place(&self, _key: &str) -> Result<Value> {
        Ok(Value::Null)
    }
    fn remove_place(&self, key: &str, id: &str, life: Option<u64>) -> Result<Value>;
    /// [`Self::remove_place`], if the place is still in `opening` when tree has its lock.
    fn remove_opened(&self, key: &str, _id: &str, _opening: &str) -> Result<Value> {
        bail!("no removal of {key} by its opening here")
    }
    fn refresh(&self, repo: &str, unit: &str) -> Result<()>;
}

impl Admin for Lane {
    fn main_tip(&self, repo: &str, unit: &str, head: &str, pair: (&str, &str)) -> Result<String> {
        let (tip, pairs) = self.fixed_main(repo, unit, head)?;
        anyhow::ensure!(pairs.contains(&pair), "pair outside main matrix");
        Ok(tip)
    }
    fn listed_place(&self, key: &str) -> Result<Value> {
        let list = self.listed()?;
        let mut place = json!({"life":null,"opening":null});
        for row in list.as_array().context("invalid tree list")? {
            let rest = row["key"].as_str().and_then(|k| k.strip_prefix(key));
            if !rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('=')) {
                continue;
            }
            for k in ["life", "opening"] {
                if !row[k].is_null() {
                    place[k] = row[k].clone();
                }
            }
        }
        Ok(place)
    }

    fn remove_place(&self, key: &str, id: &str, life: Option<u64>) -> Result<Value> {
        self.settle_place(key)?;
        let mut args = vec![key, "--salvage", "--id", id];
        let life = life.map(|n| n.to_string());
        if let Some(life) = life.as_deref() {
            args.extend(["--life", life]);
        } else if key.split('=').count() == 3 {
            // No life to give tree for a retired or damaged place. A
            // checkout may have appeared while the plan was being saved.
            let life = self.listed_place(key)?["life"].as_u64();
            ensure!(life.is_none(), "{key} now has a life, ask again");
        }
        self.tree("remove", &args, None)
    }
    fn remove_opened(&self, key: &str, id: &str, opening: &str) -> Result<Value> {
        self.settle_place(key)?;
        let args = [key, "--salvage", "--id", id, "--opening", opening];
        self.tree("remove", &args, None)
    }
    fn refresh(&self, repo: &str, unit: &str) -> Result<()> {
        self.refresh_recipe(repo, unit)
    }
}

fn missing_answer(id: &str, key: &str) -> String {
    format!(
        "tree-remove request {id} for {key} has no recorded answer from tree. Check the place and run `hgl-ai tree remove {key} --salvage` by hand."
    )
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
            if action.way == "tree-remove" {
                worker.left_changed();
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
        // Only the creator may initiate a task removal. A successor cannot
        // tell whether the original command even reached tree.
        let name = format!("doc.builder.salvage.{id}");
        let missing = || missing_answer(id, key);
        let (plan, _lock) = match h.doc_get(&name).await? {
            Some(doc) => {
                ensure!(doc.value["key"] == key, "different removal key");
                (doc.value, lock)
            }
            None => {
                // Exclude local make and copy from the first observation
                // through removal, also when a retired place has no list
                // row or a damaged life.json gives no life to pass.
                let lane = self.lane.clone();
                let place = key.to_owned();
                let fence = self.on_checkout(move || Ok(lane.fence(&place))).await?;
                let mut plan = json!({"key":key});
                if let Some(issue) = issue {
                    let history = self.history(h).await?;
                    let mut builds = Vec::new();
                    for doc in history.values() {
                        let row = &doc.value;
                        if self.of_task_here(row, repo, issue)
                            && row["gone"] != true
                            && !pending(row)
                        {
                            builds.push(field(row, "id")?);
                        }
                    }
                    plan["builds"] = json!(builds);
                    plan["target"] = self.salvage_target(h, repo, issue).await?;
                    // The last look before the removal. Tree judges under its own lock
                    // whether the place is still the one that was seen here.
                    let row = match self.check_left(h, key, id).await? {
                        Some(row) => row,
                        None => {
                            let admin = self.admin.clone();
                            let place = key.to_owned();
                            self.on_checkout(move || admin.listed_place(&place)).await?
                        }
                    };
                    for k in ["life", "opening"] {
                        plan[k] = row[k].clone();
                    }
                }
                let revision = h
                    .doc_create(&name, plan.clone())
                    .await
                    .with_context(missing)?;
                let life = plan["life"].as_u64();
                let opening = plan["opening"].as_str().map(str::to_owned);
                let admin = self.admin.clone();
                let (place, request) = (key.to_owned(), id.to_owned());
                // Even a cancelled waiter leaves both guards with the command.
                let (answer, lock) = self
                    .on_checkout(move || {
                        let _fence = fence;
                        let answer = match opening {
                            Some(opening) => admin.remove_opened(&place, &request, &opening),
                            None => admin.remove_place(&place, &request, life),
                        };
                        Ok((answer, lock))
                    })
                    .await
                    .with_context(missing)?;
                match answer {
                    Ok(result) => plan["answer"] = result,
                    Err(error) if error.is::<crate::lane::RemovalRefused>() => {
                        plan["refused"] = error.to_string().into();
                    }
                    Err(error) => bail!("{} {error}", missing()),
                }
                // Journal tree's answer before any of the build or landing
                // writes. A lost acknowledgement can be checked here.
                if let Err(error) = h.doc_update(&name, plan.clone(), revision).await
                    && !matches!(h.doc_get(&name).await, Ok(Some(d)) if d.value == plan)
                {
                    bail!("{} {error}", missing());
                }
                (plan, lock)
            }
        };
        if let Some(reason) = plan["refused"].as_str() {
            bail!("{reason}");
        }
        let result = plan.get("answer").with_context(missing)?;
        if let Some(issue) = issue {
            let handled = self
                .finish_salvage(h, repo, issue, &plan["target"], id)
                .await?;
            if !handled {
                // Tree's answer precedes these writes.
                // Never add builds that came after the original request.
                for build in plan["builds"].as_array().into_iter().flatten() {
                    self.clear_outputs(
                        h,
                        build.as_str().context("invalid salvage build")?,
                        OutputCleanup::Salvage,
                    )
                    .await?;
                }
            }
        }
        Ok(Changed {
            before: Some(item.clone()),
            after: Some(result.clone()),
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
