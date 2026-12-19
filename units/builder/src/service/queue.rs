//! Drain stops new starts, while the hub keeps queued records available
//! for resume. A successor takes them through startup reconciliation.
use super::*;
use tokio::sync::SemaphorePermit;

impl Worker {
    pub fn quiesce(&self) {
        self.shutdown.cancel();
    }

    pub(super) async fn claim<'a>(
        &'a self,
        h: &dyn Hub,
        d: &mut Doc,
        cancel: &Cancel,
    ) -> Result<Option<(Option<SemaphorePermit<'a>>, SemaphorePermit<'a>)>> {
        ensure!(
            d.value["host"] == self.lane.cfg.host && d.value["status"] == "queued",
            "not this lane's queued work"
        );
        let main = matches!(d.value["purpose"].as_str(), Some("release" | "artifact"));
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
            let tree = if main {
                Some(acquire(&self.main_tree, cancel).await?)
            } else {
                None
            };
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
