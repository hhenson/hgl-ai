//! A builder that stops lets the next one take work while it finishes its own builds
//! (hgl-ai#4955). `builder.lock` says who takes work, and the file of each build who runs
//! it ([`crate::live`]). The next builder asks for the end of such a build by
//! `doc.builder.end.<build>`: a mark in the build's record would make the next write of the
//! builder that runs it fail.
use super::*;
use std::sync::atomic::Ordering::SeqCst;

const ENDS: &str = "doc.builder.end.";

/// The wish of the next builder that the build `id` ends. Whoever ends the build deletes it.
pub(super) fn end_doc(id: &str) -> String {
    format!("{ENDS}{id}")
}

/// Held while a build can still take its file and give it back.
pub(super) struct Claiming<'a>(&'a Worker);

impl<'a> Claiming<'a> {
    pub(super) fn new(worker: &'a Worker) -> Self {
        worker.claiming.send_modify(|n| *n += 1);
        Self(worker)
    }
}

impl Drop for Claiming<'_> {
    fn drop(&mut self) {
        self.0.claiming.send_modify(|n| *n -= 1);
    }
}

impl Worker {
    /// Whether another builder of this host may have taken over the queue.
    pub(super) fn handed_over(&self) -> bool {
        self.handed.load(SeqCst)
    }

    /// Wait until all that is left here are builds whose files this process holds. Only after
    /// [`Worker::quiesce`]: from then on [`Worker::dispatch`] starts no job.
    async fn claimed(&self) {
        let mut finished = self.finished.subscribe();
        let mut claiming = self.claiming.subscribe();
        loop {
            let none = *claiming.borrow_and_update() == 0;
            drop(finished.borrow_and_update());
            let held = |id: &String| self.live.holds(id);
            if none && self.active.lock().unwrap().keys().all(held) {
                return;
            }
            tokio::select! {
                changed = finished.changed() => changed.expect("the sender lives in self"),
                changed = claiming.changed() => changed.expect("the sender lives in self"),
            }
        }
    }

    /// Get ready for another builder to take `builder.lock`: afterwards this one works only
    /// for the builds whose files it holds, and a new owner document cancels none of them.
    /// Call it once no request is taken any more. `ownership` is the task of
    /// [`Worker::start`]. `false`: the lock stays until the exit. Either another owner has
    /// the lane already, which has no part in `builder.lock`, and the builds are cancelled
    /// then. Or a second stop came while the end of a build that no job here has, or a
    /// landing, was still under way.
    pub(crate) async fn hand_over(
        &self,
        h: &dyn Hub,
        ownership: &mut tokio::task::JoinHandle<Result<()>>,
    ) -> bool {
        self.quiesce();
        tokio::select! {
            biased;
            () = self.claimed() => {}
            // What it waits for can be the hub.
            () = self.ended_running() => return false,
        }
        // No landing is between two of its steps while this is held.
        let _landings = tokio::select! {
            biased;
            held = self.cleanup.lock() => held,
            // A second stop does not wait for a hub that is away. That landing can still
            // remove a checkout.
            () = self.ended_running() => return false,
        };
        // No program build is still running or clearing its claim while this is held.
        let _programs = tokio::select! {
            biased;
            held = self.programs.working.lock() => held,
            () = self.ended_running() => return false,
        };
        if !ownership.is_finished() {
            ownership.abort();
            let _ = ownership.await;
        }
        // What the task began in threads goes on without it.
        self.recovery_ended().await;
        self.slots.swept().await;
        // The task watched the owner document until now.
        // Without a build there is nothing to lose, also while the hub is away.
        while !self.active.lock().unwrap().is_empty() {
            match self.leads(h).await {
                Ok(true) => break,
                Ok(false) => {
                    self.fence();
                    return false;
                }
                Err(error) => {
                    tracing::warn!(%error, "builder.lock stays until the hub names the owner");
                    tokio::select! {
                        () = self.result_pause(h) => {}
                        () = self.drained() => {}
                    }
                }
            }
        }
        self.handed.store(true, SeqCst);
        // A build that waits for another's result and gets none goes back to the queue. The
        // next builder looks at it once its file is free.
        self.slots.close();
        self.kept.only(|id| self.live.holds(id));
        true
    }

    /// After [`Worker::hand_over`]: wait until the last build here has ended, and end those
    /// that the next builder names. Meanwhile no peer may take the host for one that is away.
    pub(crate) async fn finish_held(&self, h: &dyn Hub) {
        let ids: Vec<_> = self.active.lock().unwrap().keys().cloned().collect();
        let ends = futures::future::join_all(ids.iter().map(|id| self.follow_end(h, id)));
        let kept = async {
            loop {
                self.kept_pause(h).await;
                self.free_kept(h, None).await;
            }
        };
        tokio::select! {
            () = self.drained() => {}
            () = async { ends.await; std::future::pending().await } => {}
            () = kept => {}
            () = self.beats_after_handover(h) => {}
        }
    }

    /// Cancel the build `id` once its end is asked for or it is another owner's.
    async fn follow_end(&self, h: &dyn Hub, id: &str) {
        let why = loop {
            match self.end_due(h, id).await {
                Ok(why) => break why,
                Err(error) => {
                    tracing::warn!(%id, %error, "cannot see whether the build is to end");
                    self.result_pause(h).await;
                }
            }
        };
        if let Some(cancel) = self.active.lock().unwrap().get(id) {
            let (why, by) = why;
            tracing::info!(%id, why, ?by, "this build is to end");
            // The wish can change or go before the build has ended.
            match by {
                Some(by) => cancel.cancel_for(&by),
                None => cancel.cancel(),
            }
        }
    }

    /// Wait until the build `id` is to end: why, and the build of a newer landing that the
    /// wish names.
    async fn end_due(&self, h: &dyn Hub, id: &str) -> Result<(&'static str, Option<String>)> {
        let mut asks = h.doc_watch(&end_doc(id)).await?;
        // Nobody watches the owner document any more, and a builder with another root or on
        // another machine still takes the record.
        let mut records = h.doc_watch(&key(id)).await?;
        loop {
            tokio::select! {
                ask = asks.next() => {
                    // A document that is gone reads as null.
                    let ask = ask.context("the watch ended")??.value;
                    if !ask.is_null() {
                        let by = ask["by"].as_str().map(str::to_owned);
                        return Ok(("the next builder asks for it", by));
                    }
                }
                record = records.next() => {
                    let record = record.context("the watch ended")??;
                    if self.check_owner(&record.value).is_err() {
                        return Ok(("successor took over", None));
                    }
                }
            }
        }
    }

    /// Ask the builder of this host that runs the build `id` to end it. `by`: the build of a
    /// newer landing that replaces it. A wish that is there already stands as it is, also with
    /// the operator's reason ([`Worker::wish_end`]).
    pub(super) async fn ask_end(&self, h: &dyn Hub, id: &str, by: Option<&str>) -> Result<()> {
        let mut wish = json!({"id":id});
        if let Some(by) = by {
            wish["by"] = by.into();
        }
        match h.doc_create(&end_doc(id), wish).await {
            Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Whether [`Worker::ask_end`] was called for the build `id`, and it has not ended since.
    pub(super) async fn end_asked(&self, h: &dyn Hub, id: &str) -> Result<bool> {
        Ok(h.doc_get(&end_doc(id)).await?.is_some())
    }

    /// Nobody has to end the build `id` any more.
    pub(super) async fn forget_end(&self, h: &dyn Hub, id: &str) -> Result<()> {
        let name = end_doc(id);
        while let Some(ask) = h.doc_get(&name).await? {
            match h.doc_delete(&name, ask.revision).await {
                Ok(()) => break,
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// For a start: forget each wish for a build of this host that has ended. Whoever ended it
    /// was killed before it did. A queued build ends as its job begins.
    pub(super) async fn forget_ends(&self, h: &dyn Hub) -> Result<()> {
        for name in h.doc_keys(ENDS).await? {
            let id = name.strip_prefix(ENDS).unwrap_or(&name);
            if self.held_beside(id) {
                continue;
            }
            let build = h.doc_get(&key(id)).await?;
            let over = |d: Doc| d.value["host"] == self.lane.cfg.host && !pending(&d.value);
            if build.is_none_or(over) {
                self.forget_end(h, id).await?;
            }
        }
        Ok(())
    }

    /// The job of the build `id` is over. If the build is queued again, its end is still the
    /// next builder's to write.
    pub(super) async fn end_obeyed(&self, h: &dyn Hub, id: &str) {
        let forgotten = self.insist(h, id, || async {
            if pending(&get(h, id).await?.value) {
                return Ok(());
            }
            self.forget_end(h, id).await
        });
        if let Err(error) = forgotten.await {
            tracing::warn!(%id, %error, "the wish to end an ended build stays on the hub");
        }
    }
}
