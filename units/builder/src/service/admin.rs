//! Only the neighbouring commands are played when the kit exercises
//! operator requests against the real worker.
use super::*;

pub trait Admin: Send + Sync + 'static {
    fn remove_place(&self, key: &str) -> Result<Value>;
    fn refresh(&self, repo: &str, unit: &str) -> Result<()>;
}

impl Admin for Lane {
    fn remove_place(&self, key: &str) -> Result<Value> {
        self.settle_place(key)?;
        self.tree("remove", &[key, "--salvage"], None)
    }
    fn refresh(&self, repo: &str, unit: &str) -> Result<()> {
        self.refresh_recipe(repo, unit)
    }
}

impl Worker {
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

    /// The removal that the override `m` asks for, done beside the requests. `None`: it is
    /// not over. The kit asks again, and then its saved outcome is here.
    pub(super) async fn removal(&self, h: Bus, m: &Message) -> Option<WayOutcome> {
        let id = m.env.id.clone();
        let name = format!("doc.builder.removal.{id}");
        // Asked first: the task writes the outcome before it leaves the set.
        let runs = !self.removing.lock().unwrap().insert(id.clone());
        let saved = h.doc_get(&name).await;
        if !runs && !matches!(saved, Ok(None)) {
            self.removing.lock().unwrap().remove(&id);
        }
        match saved {
            Ok(Some(d)) => {
                return Some(match serde_json::from_value(d.value["done"].clone()) {
                    Ok(changed) => WayOutcome::Done(changed),
                    Err(_) => WayOutcome::Refused(
                        d.value["refused"].as_str().unwrap_or("no reason").into(),
                    ),
                });
            }
            Ok(None) if !runs => {}
            Ok(None) => return None,
            Err(error) => {
                tracing::warn!(%id, %error, "cannot read the outcome of a removal");
                return None;
            }
        }
        let (worker, item) = (self.clone(), m.body["item"].clone());
        tokio::spawn(async move {
            let _lock = worker.cleanup.lock().await;
            // The next builder is asked again.
            if !worker.handed_over() {
                let told = match worker.remove_named(h.as_ref(), &item).await {
                    Ok(changed) => json!({"done":changed}),
                    Err(e) => json!({"refused":e.to_string()}),
                };
                if let Err(error) = h.doc_create(&name, told).await {
                    tracing::warn!(%id, %error, "a removal is asked for again");
                }
            }
            worker.removing.lock().unwrap().remove(&id);
        });
        None
    }

    /// Remove the place that `item` of an override names. The caller holds `cleanup`.
    pub(super) async fn remove_named(&self, h: &dyn Hub, item: &Value) -> Result<Changed> {
        let rows = records(h).await?;
        let changed = self.remove_override(item).await?;
        if let [_, repo, number] = field(item, "id")?.split('=').collect::<Vec<_>>().as_slice() {
            let issue = number.parse::<u64>()?;
            if self.finish_salvage(h, repo, issue).await? {
                return Ok(changed);
            }
            for row in rows.iter().filter(|r| {
                r["repo"] == *repo
                    && task_issue(r) == Some(issue)
                    && r["host"] == self.lane.cfg.host
                    && r["gone"] != true
                    // A build that waits for another's result has freed its
                    // tree. It still writes its answer at the revision it read.
                    && !pending(r)
            }) {
                self.mark_gone(h, field(row, "id")?, true).await?;
            }
        }
        Ok(changed)
    }

    pub(super) async fn remove_override(&self, item: &Value) -> Result<Changed> {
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
        // Only tree can atomically check for a user and remove a place.
        // A queued build will find it removed when it tries to take it.
        let admin = self.admin.clone();
        let key = key.to_owned();
        let result = self.on_checkout(move || admin.remove_place(&key)).await?;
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
        fn remove_place(&self, key: &str) -> Result<Value> {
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
        let worker = worker(temp.path()).await.with_admin(Arc::new(Played));
        for item in [
            json!({"host":"host-b","id":"host-b=demo=12"}),
            json!({"host":"host-b","id":"host-a=demo=12"}),
            json!({"host":"host-a","id":"host-b=demo=12"}),
            json!({"host":"host-a","id":"host-a=demo=12=gate"}),
            json!({"host":"host-a","repo":"demo","issue":12,"kind":"task"}),
            json!({"id":"host-a=demo"}),
        ] {
            assert!(worker.remove_override(&item).await.is_err());
        }
        for key in ["host-a=demo=12", "host-a=demo"] {
            let item = json!({"host":"host-a","id":key});
            let change = worker.remove_override(&item).await.unwrap();
            assert_eq!(change.before, Some(item));
            assert_eq!(change.after, Some(json!({"key":key,"marked":true})));
        }
    }

    crate::integration_items!("src_service_admin_tests.rs");
}
