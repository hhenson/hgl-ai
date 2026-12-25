//! Drain stops new starts, while the hub keeps queued records available
//! for resume. A successor takes them through startup reconciliation.
use super::*;
use std::pin::pin;
use tokio::sync::{SemaphorePermit, watch};

/// What a queued build waits for, in the order in which such builds start: those that
/// have their checkout are first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum For {
    Slot,
    Tree,
    Inputs,
    Resume,
}

/// The builds that wait, by what for and since when.
#[derive(Default)]
struct Waiting {
    last: u64,
    line: BTreeSet<(For, u64)>,
}

#[derive(Clone, Default)]
pub(super) struct Line(Arc<watch::Sender<Waiting>>);

/// One build in the line. It leaves when this is dropped.
struct Place {
    line: Line,
    at: Option<(For, u64)>,
}

impl Place {
    /// Wait for `what` from now on, behind those that do already.
    fn wait(&mut self, what: For) {
        if self.at.is_some_and(|(now, _)| now == what) {
            return;
        }
        self.line.0.send_modify(|w| {
            if let Some(old) = self.at {
                w.line.remove(&old);
            }
            w.last += 1;
            w.line.insert((what, w.last));
            self.at = Some((what, w.last));
        });
    }
    fn position(&self, w: &Waiting) -> usize {
        self.at.map_or(1, |at| w.line.range(..at).count() + 1)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Some(at) = self.at {
            self.line.0.send_modify(|w| {
                w.line.remove(&at);
            });
        }
    }
}

/// The checkout that a build takes, in words.
fn checkout(r: &Value) -> String {
    match task_issue(r) {
        Some(n) => format!("{}#{n}", r["repo"].as_str().unwrap_or_default()),
        None => "main".into(),
    }
}

impl Worker {
    /// Wait for `end`, and meanwhile state in the queued record what the build waits for
    /// and its place in the line. A build that need not wait writes nothing.
    async fn wait_for<T>(
        &self,
        h: &dyn Hub,
        row: &mut Row<'_>,
        place: &mut Place,
        (what, why): (For, String),
        end: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let mut end = pin!(end);
        tokio::select! {
            biased;
            got = &mut end => return got,
            () = std::future::ready(()) => {}
        }
        place.wait(what);
        let clock = h.clock();
        let mut line = self.line.0.subscribe();
        loop {
            let position = place.position(&line.borrow_and_update());
            let stated = self
                .state(h, row, |r| {
                    r["queue_position"] = position.into();
                    r["reason"] = why.clone().into();
                })
                .await;
            tokio::select! {
                biased;
                got = &mut end => return got,
                changed = line.changed() => changed?,
                () = self.lane.cfg.waits.pause(clock.as_ref(), |w| w.owner_retry), if !stated => {}
            }
        }
    }

    /// Start no queued build from now on. Those that run go on, and requests are answered
    /// until the service has stopped.
    pub(crate) fn close(&self) {
        self.closing.cancel();
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.closing.is_cancelled()
    }

    pub(crate) async fn closed(&self) {
        cancelled(&self.closing).await;
    }

    /// End the builds that run as not run.
    pub(crate) fn end_running(&self) {
        self.close();
        self.ending.cancel();
    }

    pub(crate) async fn ended_running(&self) {
        cancelled(&self.ending).await;
    }

    pub fn quiesce(&self) {
        self.close();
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
        let _closing = self.closing.hook(move || wake.notify_one());
        let host = self.lane.cfg.host.clone();
        let in_tree = checkout(&d.value);
        let mut row = Row::of(d);
        let mut place = Place {
            line: self.line.clone(),
            at: None,
        };
        loop {
            ensure!(!cancel.is_cancelled(), "ended");
            if self.closing.is_cancelled() {
                return Ok(None);
            }
            if let Some(gate) = h.doc_get(&control).await? {
                match gate.value["state"].as_str() {
                    Some("active") => {}
                    Some("draining") => {
                        // Watch includes the current revision, including a
                        // resume that arrived between the read and watch.
                        let mut updates = h.doc_watch(&control).await?;
                        let resumed = async {
                            loop {
                                tokio::select! {
                                    _=stop.notified()=>return Ok(()),
                                    row=updates.next()=>{
                                        if row.context("control stream ended")??.value["state"]!="draining"{return Ok(());}
                                    }
                                }
                            }
                        };
                        let why = format!(
                            "waits until {host} starts builds again: it is drained, and \
                             `hgl-ai build override resume {host} --reason TEXT` ends that"
                        );
                        self.wait_for(h, &mut row, &mut place, (For::Resume, why), resumed)
                            .await?;
                        continue;
                    }
                    Some("handover" | "retired") => return Ok(None),
                    _ => bail!("unknown builder state"),
                }
            }
            // A producer needs the checkout and a slot too, so wait without them.
            if row.doc.value["unit"] == "release"
                && let Some(input) = self.replaced_input(h, &row.doc.value).await?
            {
                let mut updates = h.doc_watch(&key(&input)).await?;
                let ended = async {
                    loop {
                        tokio::select! {
                            () = stop.notified() => return Ok(()),
                            row = updates.next() => {
                                if !pending(&row.context("build stream ended")??.value) {
                                    return Ok(());
                                }
                            }
                        }
                    }
                };
                let why = format!(
                    "waits for build {input}, which replaces one of its inputs: \
                     `hgl-ai build list` shows it"
                );
                self.wait_for(h, &mut row, &mut place, (For::Inputs, why), ended)
                    .await?;
                continue;
            }
            // All the units of a landing use the same main tree. Wait
            // for it outside the execution slots.
            let why = format!(
                "waits for the checkout of {in_tree}, which an earlier build has: \
                 `hgl-ai build list` shows it"
            );
            let tree = acquire(tree_lock, cancel);
            let tree = self.wait_for(h, &mut row, &mut place, (For::Tree, why), tree);
            let tree = Some(tree.await?);
            let why = match self.lane.cfg.resources.concurrency.max(1) {
                1 => format!("waits for its turn on {host}, which runs one build at a time"),
                n => format!("waits for one of the {n} places on {host}: other builds have them"),
            };
            let slot = acquire(&self.slots, cancel);
            let slot = self.wait_for(h, &mut row, &mut place, (For::Slot, why), slot);
            let slot = slot.await?;
            if self.closing.is_cancelled() {
                return Ok(None);
            }
            // An input can have been replaced while this waited, and its new build needs
            // both of these.
            if row.doc.value["unit"] == "release"
                && self.replaced_input(h, &row.doc.value).await?.is_some()
            {
                drop((tree, slot));
                continue;
            }
            self.settle(h, &mut row).await?;
            waits_no_more(&mut row.doc.value);
            row.doc.value["status"] = "running".into();
            self.save(h, row.doc).await?;
            if h.doc_get(&control)
                .await?
                .is_none_or(|v| v.value["state"] == "active")
            {
                return Ok(Some((tree, slot)));
            }
            // Drain may have arrived while the claim was in flight.
            // No tree or execution has started. Restore the queued job.
            row.doc.value["status"] = "queued".into();
            self.save(h, row.doc).await?;
        }
    }
}
