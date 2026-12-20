//! Drain stops new starts, while the hub keeps queued records available
//! for resume. A successor takes them through startup reconciliation.
use super::*;
use tokio::sync::SemaphorePermit;

impl Worker {
    pub fn quiesce(&self) {
        self.shutdown.cancel();
    }

    pub(super) fn tree_lock(&self, r: &Value) -> Arc<tokio::sync::Semaphore> {
        let Some(n) = task_issue(r) else {
            return self.main_tree.clone();
        };
        let mut locks = self.task_trees.lock().unwrap();
        locks.retain(|_, lock| lock.strong_count() != 0);
        let entry = locks
            .entry((r["repo"].as_str().unwrap_or_default().into(), n))
            .or_default();
        if let Some(lock) = entry.upgrade() {
            return lock;
        }
        let lock = Arc::new(tokio::sync::Semaphore::new(1));
        *entry = Arc::downgrade(&lock);
        lock
    }
    #[cfg(test)]
    pub(super) async fn claim<'a>(
        &'a self,
        h: &dyn Hub,
        d: &mut Doc,
        cancel: &Cancel,
    ) -> Result<Option<(Option<SemaphorePermit<'a>>, SemaphorePermit<'a>)>> {
        self.claim_tree(h, d, cancel, &self.main_tree).await
    }
    pub(super) async fn claim_tree<'a>(
        &'a self,
        h: &dyn Hub,
        d: &mut Doc,
        cancel: &Cancel,
        tree_lock: &'a tokio::sync::Semaphore,
    ) -> Result<Option<(Option<SemaphorePermit<'a>>, SemaphorePermit<'a>)>> {
        ensure!(
            d.value["host"] == self.lane.cfg.host && d.value["status"] == "queued",
            "not this lane's queued work"
        );
        let control = format!("doc.builder.control.{}", self.lane.cfg.host);
        let stop = Arc::new(tokio::sync::Notify::new());
        let wake = stop.clone();
        let _end = cancel.hook(move || wake.notify_one());
        let wake = stop.clone();
        let _shutdown = self.shutdown.hook(move || wake.notify_one());
        loop {
            ensure!(!cancel.is_cancelled(), "ended");
            if self.shutdown.is_cancelled() {
                return Ok(None);
            }
            if let Some(gate) = h.doc_get(&control).await? {
                match gate.value["state"].as_str() {
                    Some("active") => {}
                    Some("draining") => {
                        // Watch includes the current revision, including a
                        // resume that arrived between the read and watch.
                        let mut updates = h.doc_watch(&control).await?;
                        loop {
                            tokio::select! {
                                _=stop.notified()=>break,
                                row=updates.next()=>{
                                    if row.context("control stream ended")??.value["state"]!="draining"{break;}
                                }
                            }
                        }
                        continue;
                    }
                    Some("handover" | "retired") => return Ok(None),
                    _ => bail!("unknown builder state"),
                }
            }
            // All the units of a landing use the same main tree. Wait
            // for it outside the execution slots.
            let tree = Some(acquire(tree_lock, cancel).await?);
            let slot = acquire(&self.slots, cancel).await?;
            if self.shutdown.is_cancelled() {
                return Ok(None);
            }
            d.value["status"] = "running".into();
            d.revision = h.doc_update(&d.name, d.value.clone(), d.revision).await?;
            if h.doc_get(&control)
                .await?
                .is_none_or(|v| v.value["state"] == "active")
            {
                return Ok(Some((tree, slot)));
            }
            // Drain may have arrived while the claim was in flight.
            // No tree or execution has started. Restore the queued job.
            d.value["status"] = "queued".into();
            d.revision = h.doc_update(&d.name, d.value.clone(), d.revision).await?;
        }
    }
}
