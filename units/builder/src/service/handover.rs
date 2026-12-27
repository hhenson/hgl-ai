//! A builder that stops lets the next one take work while it finishes its own builds
//! (hgl-ai#4955). `builder.lock` says who takes work, and the file of each build who runs
//! it ([`crate::live`]). The next builder asks for the end of such a build by
//! `doc.builder.end.<build>`: a mark in the build's record would make the next write of the
//! builder that runs it fail.
use super::*;
use std::sync::atomic::Ordering::SeqCst;

/// The wish of the next builder that the build `id` ends. Whoever ends the build deletes it.
pub(super) fn end_doc(id: &str) -> String {
    format!("doc.builder.end.{id}")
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
    /// [`Worker::quiesce`]: from then on no build comes to take one.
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
    /// [`Worker::start`], and is ended. `false`: another owner has the lane already, which
    /// has no part in `builder.lock`. The builds are cancelled then, and the lock stays.
    pub(crate) async fn hand_over(
        &self,
        h: &dyn Hub,
        ownership: &mut tokio::task::JoinHandle<Result<()>>,
    ) -> bool {
        self.quiesce();
        self.claimed().await;
        // No landing is between two of its steps while this is held.
        let _landings = tokio::select! {
            held = self.cleanup.lock() => Some(held),
            // A second stop does not wait for a hub that is away.
            () = self.ended_running() => None,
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
    /// that the next builder names.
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
        }
    }

    /// Cancel the build `id` once its end is asked for.
    async fn follow_end(&self, h: &dyn Hub, id: &str) {
        let asked = || async {
            let mut asks = h.doc_watch(&end_doc(id)).await?;
            loop {
                let ask = asks.next().await.context("the watch ended")??;
                // A document that is gone reads as null.
                if !ask.value.is_null() {
                    return anyhow::Ok(());
                }
            }
        };
        while let Err(error) = asked().await {
            tracing::warn!(%id, %error, "cannot see whether the build is to end");
            self.result_pause(h).await;
        }
        if let Some(cancel) = self.active.lock().unwrap().get(id) {
            tracing::info!(%id, "the next builder asks for the end of this build");
            cancel.cancel();
        }
    }

    /// Ask the builder of this host that runs the build `id` to end it.
    pub(super) async fn ask_end(&self, h: &dyn Hub, id: &str) -> Result<()> {
        owner::replace(h, &end_doc(id), json!({"id":id})).await?;
        Ok(())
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
