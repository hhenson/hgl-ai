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
    /// The kit keeps the claim and redelivers the same override until it
    /// gets an outcome. Keep the result for that delivery. In particular,
    /// asking again during a removal must not start another tree command.
    pub(super) fn tree_override(&self, h: Bus, m: &Message, ov: &Override) -> Option<WayOutcome> {
        let mut jobs = self.tree_overrides.lock().unwrap();
        let id = &m.env.id;
        if let Some(job) = jobs.get(id) {
            let answer = job.answer.clone().now_or_never()?;
            jobs.remove(id);
            return Some(answer);
        }
        // Leave excess work on the hub, not in a queue of spawned tasks.
        if jobs
            .values()
            .any(|j| j.way == ov.way && !j.task.is_finished())
        {
            return None;
        }
        let (worker, request, action) = (self.clone(), m.clone(), ov.clone());
        let work = tokio::spawn(async move {
            match worker.way(h, &request, &action).await {
                Ok(change) => WayOutcome::Done(change),
                Err(error) => WayOutcome::Refused(error.to_string()),
            }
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
