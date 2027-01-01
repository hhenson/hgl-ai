//! The builders that still finish their builds beside this one (hgl-ai#4955). Each holds a
//! file for every build that it runs, and one for itself ([`crate::live`]). What it holds is
//! left alone. Once a file is free, this builder does what a start does for that build, so
//! a builder that is killed leaves nothing that waits for a restart.
use super::*;
use crate::live::{self, Held};
use futures::{future::BoxFuture, stream::FuturesUnordered};
use hgl_ai_kit::clock::Time;
use std::sync::atomic::Ordering::SeqCst;

/// What this builder knows of the others.
#[derive(Default)]
pub(super) struct Known {
    /// The builds that they run, each until this builder may look at it.
    builds: Mutex<BTreeSet<String>>,
    /// When those of them ended whose record says so, or whose process let them go, each
    /// until its place here is free. This gives no right to free its checkout.
    ended: tokio::sync::watch::Sender<BTreeMap<String, Time>>,
    /// One at a time ends what a process left.
    pub(super) leaving: Arc<tokio::sync::Mutex<()>>,
    /// This builder has begun to follow them: from then on it sees when one lets a build go.
    followed: std::sync::atomic::AtomicBool,
    /// Nobody here follows them any more.
    left: std::sync::atomic::AtomicBool,
    /// How often this builder has begun to wait for the end of a process.
    #[cfg(test)]
    pub(super) waits: tokio::sync::watch::Sender<usize>,
}

impl Known {
    fn note(&self, r: &Value) {
        let Some(id) = r["id"].as_str() else { return };
        let at = r["ended_at"].as_str().and_then(crate::parse_stamp);
        let at = at.filter(|_| !pending(r));
        self.ended.send_if_modified(|ended| match at {
            Some(at) => ended.insert(id.into(), at) != Some(at),
            None => ended.remove(id).is_some(),
        });
    }

    pub(super) fn ended(&self) -> tokio::sync::watch::Receiver<BTreeMap<String, Time>> {
        self.ended.subscribe()
    }
}

/// What the others held as this builder started. They take no new build, as this one has
/// `builder.lock`.
pub(super) struct Beside {
    // The first field: it is dropped before the places of the builds.
    end: Option<End>,
    processes: Vec<String>,
    gone: Vec<String>,
    builds: Vec<(Held, queue::Hold)>,
}

impl Beside {
    /// The processes that were gone at the look. Their commands may not have ended.
    pub(super) fn gone(&self) -> Vec<u32> {
        self.gone
            .iter()
            .filter_map(|name| live::pid(name))
            .collect()
    }
}

/// Dropped when this builder stops following the others, for whatever reason. Their places
/// are free here then, so nothing may start any more, and no `end` may wait for them.
struct End {
    places: queue::Places,
    known: Arc<Known>,
    finished: Arc<tokio::sync::watch::Sender<()>>,
}

impl Drop for End {
    fn drop(&mut self) {
        self.places.close();
        self.known.left.store(true, SeqCst);
        self.finished.send_replace(());
    }
}

/// Held while what a process left is ended. The threads that do it share it, so it lasts
/// until they have finished, also when nobody waits for them any longer.
pub(super) struct Recovery {
    stopped: queue::Stopped,
    _one: tokio::sync::OwnedMutexGuard<()>,
}

impl Worker {
    /// A landing may wait for a build of the others from now on: no build here waits for it.
    pub(super) fn follows_from_now(&self) {
        self.beside.followed.store(true, SeqCst);
    }

    /// Whether another process of this host runs the build `id`. Then nothing here may
    /// start, end or free it.
    pub(super) fn held_beside(&self, id: &str) -> bool {
        self.beside.builds.lock().unwrap().contains(id)
    }

    pub(super) fn beside_builds(&self) -> BTreeSet<String> {
        self.beside.builds.lock().unwrap().clone()
    }

    /// Whether another process of this host runs any build.
    pub(super) fn any_beside(&self) -> bool {
        !self.beside.builds.lock().unwrap().is_empty()
    }

    /// Whether a build in [`Worker::held_beside`] is still looked at once it is free.
    pub(super) fn follows_beside(&self) -> bool {
        !self.beside.left.load(SeqCst)
    }

    /// Whether a wait for the build `id` would hold up the first look, for which all builds
    /// here wait.
    pub(super) fn not_followed_yet(&self, id: &str) -> bool {
        self.held_beside(id) && !self.beside.followed.load(SeqCst)
    }

    /// The commands of the processes that were gone at the look `beside` are ended.
    pub(super) fn forget_gone(&self, beside: &Beside) {
        for process in &beside.gone {
            self.live.forget(process);
        }
    }

    /// Wait until no thread ends what another builder left or works on a checkout for no
    /// build. Only once nobody follows the others, looks at the landings or answers requests
    /// any more.
    pub(crate) async fn recovery_ended(&self) {
        drop(self.beside.leaving.lock().await);
        drop(self.checkouts.write().await);
    }

    /// Look who else is here, and count their builds against the places and the checkouts.
    pub(super) async fn look_beside(&self, h: &dyn Hub) -> Result<Beside> {
        let others = self.live.begin().and_then(|()| self.live.others());
        let others = others.context("cannot see the other builders")?;
        // A builder that is alone goes on as before when its owner task has ended.
        let any = !(others.processes.is_empty() && others.builds.is_empty());
        let end = any.then(|| End {
            places: self.slots.clone(),
            known: self.beside.clone(),
            finished: self.finished.clone(),
        });
        let mut beside = Beside {
            end,
            processes: others.processes,
            gone: others.gone,
            builds: Vec::new(),
        };
        for held in others.builds {
            tracing::info!(id = %held.build, "another process of this host finishes this build");
            self.beside
                .builds
                .lock()
                .unwrap()
                .insert(held.build.clone());
            let row = h.doc_get(&key(&held.build)).await?;
            if let Some(d) = &row {
                self.beside.note(&d.value);
            }
            let place = self.slots.beside_build(
                row.as_ref().map(|d| queue::tree(&d.value)),
                &held.build,
                row.as_ref().map_or(&Value::Null, |d| &d.value),
            );
            beside.builds.push((held, place));
        }
        Ok(beside)
    }

    /// Take up what the others leave. Returns only with an error.
    pub(super) async fn follow_beside(&self, h: &Bus, beside: Beside) -> Result<()> {
        let mut all = FuturesUnordered::<BoxFuture<'_, Result<()>>>::new();
        let Beside {
            end,
            processes,
            builds,
            ..
        } = beside;
        for process in processes {
            all.push(Box::pin(self.follow_process(h, process)));
        }
        for (held, place) in builds {
            all.push(Box::pin(self.follow_build(h, held, place)));
        }
        // After `all`, so that it is dropped first.
        let _end = end;
        while let Some(followed) = all.next().await {
            followed?;
        }
        std::future::pending().await
    }

    /// Some of its commands and checkouts belong to no build that it still held.
    async fn follow_process(&self, h: &Bus, process: String) -> Result<()> {
        self.end_left(h.as_ref(), &process).await?;
        self.sweep_left(h.as_ref()).await;
        Ok(())
    }

    /// [`Worker::free_left`], again until tree and the hub have said what is left.
    async fn sweep_left(&self, h: &dyn Hub) {
        while let Err(error) = self.free_left(h).await {
            tracing::warn!(%error, "cannot free the checkouts of another builder yet");
            self.kept_pause(h).await;
        }
    }

    async fn follow_build(&self, h: &Bus, held: Held, place: queue::Hold) -> Result<()> {
        let id = held.build.clone();
        let freed = tokio::select! {
            biased;
            freed = self.freed(h.as_ref(), held) => freed,
            () = self.follow_record(h.as_ref(), &id) => unreachable!("it is followed for ever"),
        };
        if freed.is_err() {
            // Before `place` is dropped: that build may still run.
            self.slots.close();
        }
        freed?;
        self.beside.builds.lock().unwrap().remove(&id);
        // `place` still has the checkout, and what follows can take for ever. So the deadline
        // of those that wait for it goes on until then, also if the record names no end.
        let ended = &self.beside.ended;
        let now = h.clock().now();
        ended.send_modify(|ended| {
            ended.entry(id.clone()).or_insert(now);
        });
        // Only now has end_left accounted for a dead builder's commands.
        self.reclaim_stages(Some(&id)).await?;
        let settled = self.settle_released(h, &id).await;
        drop(place);
        ended.send_modify(|ended| {
            ended.remove(&id);
        });
        // An `end` can wait for it.
        self.finished.send_replace(());
        settled
    }

    /// Note when the other builder ends the build `id`, however long it holds it after that.
    /// Only the deadline of those that wait for the checkout needs it, so a fault of the hub
    /// ends nothing here.
    async fn follow_record(&self, h: &dyn Hub, id: &str) {
        loop {
            if let Ok(mut rows) = h.doc_watch(&key(id)).await {
                while let Some(Ok(d)) = rows.next().await {
                    self.beside.note(&d.value);
                }
            }
            self.result_pause(h).await;
        }
    }

    /// Wait until no process and no command of one has the build `held`.
    async fn freed(&self, h: &dyn Hub, held: Held) -> Result<()> {
        let id = held.build.clone();
        let left = held.released().await;
        if let Some(left) = left.context("cannot wait for the build of another builder")? {
            tracing::warn!(%id, "the builder of this build is gone");
            // Until then the file stays: if this builder ends meanwhile, the next one must
            // not take the build for one that nobody has.
            self.end_left(h, &left.process).await?;
            let removed = left.remove();
            removed.context("cannot remove the file of a build whose builder is gone")?;
        }
        Ok(())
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
            // A peer took it over, but not the checkout that it had here. Its place is let go
            // after this, and the process that had it can go on for hours.
            if had(&d.value, &self.lane.cfg.host) {
                self.sweep_left(h.as_ref()).await;
            }
            return Ok(());
        }
        let (queued, place) = (d.value["status"] == "queued", owner::place(&d.value));
        let mut later = Later::default();
        self.reconcile_run(h, d, &mut later).await?;
        self.submit_later(h, later).await?;
        // The faults of main that it met are this builder's to tell.
        self.faults.notify_one();
        if !queued {
            // An `end` may have come too late for it, or its builder was killed first.
            self.forget_end(h.as_ref(), id).await?;
            self.free_kept(h.as_ref(), Some(&place)).await;
            // Its builder may have been killed before it did.
            self.artifact_ended(h.as_ref(), id).await?;
        }
        Ok(())
    }

    /// Once `process` is gone, end the commands that it left. After that the places and
    /// checkouts of its builds are free.
    async fn end_left(&self, h: &dyn Hub, process: &str) -> Result<()> {
        #[cfg(test)]
        self.beside.waits.send_modify(|waits| *waits += 1);
        let ended = self.live.ended(process).await;
        ended.context("cannot wait for the end of another builder")?;
        let Some(pid) = live::pid(process) else {
            return Ok(());
        };
        let recovery = Arc::new(self.recovery().await);
        let shared = self
            .until_done(h, &recovery, move |lane| lane.exec.end_left(pid))
            .await?;
        if shared {
            // Such a command may write where the builds here do.
            tracing::warn!(
                "a command of another builder may still write in the roots of this one: no \
                 build starts until those that run have ended and the roots are replaced"
            );
            recovery.stopped.idle().await;
            let stop = self.shutdown.clone();
            self.until_done(h, &recovery, move |lane| lane.exec.take_over(&stop))
                .await?;
        }
        self.live.forget(process);
        Ok(())
    }

    /// No build starts from now on: until the commands of that process are ended, nothing
    /// says where they still write. The builds that run go on.
    pub(super) async fn recovery(&self) -> Recovery {
        Recovery {
            stopped: self.slots.pause(),
            _one: self.beside.leaving.clone().lock_owned().await,
        }
    }

    /// `work` on the lane, again until it succeeds.
    pub(super) async fn until_done<T: Send + 'static>(
        &self,
        h: &dyn Hub,
        recovery: &Arc<Recovery>,
        work: impl Fn(&Lane) -> Result<T, crate::exec::HostError> + Clone + Send + 'static,
    ) -> Result<T> {
        loop {
            let (lane, work, held) = (self.lane.clone(), work.clone(), recovery.clone());
            let done = crate::lock::apart(move || {
                let _held = held;
                work(&lane)
            });
            let done = done.await;
            if done.is_err() {
                // Before the caller lets `recovery` go: what was left may still run.
                self.slots.close();
            }
            match done? {
                Ok(done) => return Ok(done),
                Err(error) => {
                    tracing::warn!(?error, "cannot end what another builder left yet");
                    if self.shutdown.is_cancelled() {
                        // The takeover heeds the stop, so it may never succeed. A build that
                        // waits for a place again must not hold up the stop.
                        self.slots.close();
                    }
                    self.kept_pause(h).await;
                }
            }
        }
    }
}
