//! The builders that still finish their builds beside this one (hgl-ai#4955). Each holds a
//! file for every build that it runs, and one for itself ([`crate::live`]). What it holds is
//! left alone. Once a file is free, this builder does what a start does for that build, so
//! a builder that is killed leaves nothing that waits for a restart.
use super::*;
use crate::live::{self, Held};
use futures::{future::BoxFuture, stream::FuturesUnordered};

/// What this builder knows of the others.
#[derive(Default)]
pub(super) struct Known {
    /// The builds that they run, each until this builder may look at it.
    builds: Mutex<BTreeSet<String>>,
    /// One at a time ends what a process left.
    leaving: tokio::sync::Mutex<()>,
}

/// What the others held as this builder started. They take no new build, as this one has
/// `builder.lock`.
pub(super) struct Beside {
    processes: Vec<String>,
    builds: Vec<(Held, queue::Hold)>,
}

impl Worker {
    /// Whether another process of this host runs the build `id`. Then nothing here may
    /// start, end or free it.
    pub(super) fn held_beside(&self, id: &str) -> bool {
        self.beside.builds.lock().unwrap().contains(id)
    }

    /// Look who else is here, and count their builds against the places and the checkouts.
    pub(super) async fn look_beside(&self, h: &dyn Hub) -> Result<Beside> {
        let others = self.live.begin().and_then(|()| self.live.others());
        let others = others.context("cannot see the other builders")?;
        let mut builds = Vec::new();
        for held in others.builds {
            tracing::info!(id = %held.build, "another process of this host finishes this build");
            self.beside
                .builds
                .lock()
                .unwrap()
                .insert(held.build.clone());
            let row = h.doc_get(&key(&held.build)).await?;
            let place = self.slots.beside(row.map(|d| queue::tree(&d.value)));
            builds.push((held, place));
        }
        Ok(Beside {
            processes: others.processes,
            builds,
        })
    }

    /// Take up what the others leave. Returns only with an error.
    pub(super) async fn follow_beside(&self, h: &Bus, beside: Beside) -> Result<()> {
        let mut all = FuturesUnordered::<BoxFuture<'_, Result<()>>>::new();
        for process in beside.processes {
            all.push(Box::pin(self.follow_process(h, process)));
        }
        for (held, place) in beside.builds {
            all.push(Box::pin(self.follow_build(h, held, place)));
        }
        while let Some(followed) = all.next().await {
            followed?;
        }
        std::future::pending().await
    }

    /// Some of its commands and checkouts belong to no build that it still held.
    async fn follow_process(&self, h: &Bus, process: String) -> Result<()> {
        self.end_left(h.as_ref(), &process).await?;
        while let Err(error) = self.free_left(h.as_ref()).await {
            tracing::warn!(%error, "cannot free the checkouts of another builder yet");
            self.kept_pause(h.as_ref()).await;
        }
        Ok(())
    }

    async fn follow_build(&self, h: &Bus, held: Held, place: queue::Hold) -> Result<()> {
        let id = held.build.clone();
        let left = held.released().await;
        if let Some(process) = left.context("cannot wait for the build of another builder")? {
            tracing::warn!(%id, "the builder of this build is gone");
            self.end_left(h.as_ref(), &process).await?;
        }
        self.beside.builds.lock().unwrap().remove(&id);
        let settled = self.settle_released(h, &id).await;
        drop(place);
        // An `end` can wait for it.
        self.finished.send_replace(());
        settled
    }

    /// Do what a start does for the build `id`, however long the hub is away.
    async fn settle_released(&self, h: &Bus, id: &str) -> Result<()> {
        loop {
            let settled = match self.try_settle_released(h, id).await {
                Err(error) => self.pass_over(h.as_ref(), id, error).await,
                settled => settled,
            };
            match settled {
                Err(error) if is_away(&error) => {
                    tracing::warn!(%id, %error, "tried again until the hub takes it");
                    self.result_pause(h.as_ref()).await;
                }
                settled => return settled,
            }
        }
    }

    async fn try_settle_released(&self, h: &Bus, id: &str) -> Result<()> {
        let Some(d) = h.doc_get(&key(id)).await? else {
            return Ok(());
        };
        if d.value["host"] != self.lane.cfg.host {
            return Ok(());
        }
        let (queued, place) = (d.value["status"] == "queued", owner::place(&d.value));
        let mut later = Later::default();
        self.reconcile_run(h, d, &mut later).await?;
        self.submit_later(h, later).await?;
        if !queued {
            self.free_kept(h.as_ref(), Some(&place)).await;
            // Its builder may have been killed before it did.
            self.artifact_ended(h.as_ref(), id).await?;
        }
        Ok(())
    }

    /// Once `process` is gone, end the commands that it left. After that the places and
    /// checkouts of its builds are free.
    async fn end_left(&self, h: &dyn Hub, process: &str) -> Result<()> {
        let ended = self.live.ended(process).await;
        ended.context("cannot wait for the end of another builder")?;
        let Some(pid) = live::pid(process) else {
            return Ok(());
        };
        let _one = self.beside.leaving.lock().await;
        let shared = self
            .until_done(h, move |lane| lane.exec.end_left(pid))
            .await?;
        if shared {
            // Such a command may write where the builds here do.
            tracing::warn!(
                "a command of another builder may still write in the roots of this one: no \
                 build starts until those that run have ended and the roots are replaced"
            );
            let _stopped = self.slots.stopped().await;
            self.until_done(h, |lane| lane.exec.take_over(&Cancel::default()))
                .await?;
        }
        Ok(())
    }

    /// `work` on the lane, again until it succeeds.
    async fn until_done<T: Send + 'static>(
        &self,
        h: &dyn Hub,
        work: impl Fn(&Lane) -> Result<T, crate::exec::HostError> + Copy + Send + 'static,
    ) -> Result<T> {
        loop {
            let lane = self.lane.clone();
            match crate::lock::apart(move || work(&lane)).await? {
                Ok(done) => return Ok(done),
                Err(error) => {
                    tracing::warn!(?error, "cannot end what another builder left yet");
                    self.kept_pause(h).await;
                }
            }
        }
    }
}
