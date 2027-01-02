//! Two testers of one `root` in a roll (hgl-ai#7288). The one that is told to stop gives
//! the work up once all that it still has are runs past their preparation. It keeps
//! the file of each such run ([`crate::live`]) until the result is sent and the scratch is
//! gone. The next tester counts those runs, leaves them alone, and looks at each one once
//! its file is free.
use super::*;
use crate::live;

/// Why the next tester does nothing to such a run itself. It asks for its end (`ends`).
const HELD: &str = "the tester that this one replaced still runs it and will send its result";

impl Worker {
    /// Whether an earlier tester of this host still has the run `id`. Then nothing here
    /// may start, end, publish or remove it.
    pub(super) fn is_beside(&self, id: &str) -> bool {
        self.beside.lock().unwrap().contains(id)
    }

    pub(super) fn check_not_beside(&self, id: &str) -> Result<()> {
        ensure!(!self.is_beside(id), "{HELD}: see `hgl-ai test status {id}`");
        Ok(())
    }

    /// The run `id` goes on to its end here, whoever takes work.
    pub(super) fn executes(&self, id: &str) {
        self.executing
            .send_if_modified(|runs| runs.insert(id.into()));
    }

    /// Whether the places of this host hold for two testers: the memory pool counts the
    /// steps of both, or one run at a time is all there is.
    fn counts_both(&self) -> bool {
        self.lane.pool().is_some() || self.line.borrow().one_at_a_time()
    }

    /// Wait until all that is left here are runs past their preparation. Only after
    /// [`Worker::quiesce`]: from then on none begins.
    async fn settled(&self) {
        let mut executing = self.executing.subscribe();
        loop {
            let next = {
                let executing = executing.borrow_and_update();
                let active = self.active.lock().unwrap();
                let mut rest = active.iter().filter(|(id, _)| !executing.contains(*id));
                rest.next().map(|(_, (_, done))| done.clone())
            };
            let Some(mut done) = next else { return };
            tokio::select! {
                _ = done.wait_for(|v| *v) => {}
                changed = executing.changed() => changed.expect("the sender lives in self"),
            }
        }
    }

    /// Wait until only runs past their preparation are left here and a tester waits that can
    /// leave them alone. For ever where only the end of this process can free the work.
    pub(crate) async fn can_hand_over(&self, h: &dyn Hub) {
        if !cfg!(unix) || !self.counts_both() {
            std::future::pending::<()>().await;
        }
        self.settled().await;
        resources::successor(h, &self.lane).await;
    }

    /// Stop all but the runs past their preparation. Afterwards another tester can have the
    /// work. That a fitting one waited is no condition of this: the lock on `tester.lock`,
    /// which stays, keeps out one that does not know of these runs, and any other one looks
    /// at their files first ([`Worker::fit`]).
    pub(crate) async fn hand_over(&self) {
        let bus = self.serving.lock().unwrap().clone();
        self.leave().await;
        if let Some(bus) = bus {
            self.watch_ends(&bus);
        }
        // A write of the row that is under way ends first. The next tester has it then.
        *self.reports.lock().await = false;
        self.root_free().await;
    }

    /// Whether this tester can work beside a run whose file states `beside`.
    fn fits(&self, beside: Option<&String>) -> bool {
        beside.is_some_and(|b| b == self.lane.beside())
    }

    pub(crate) fn can_begin(&self) -> std::io::Result<bool> {
        let others = self.lane.live.others()?;
        let mut runs = others.runs.keys();
        Ok(runs.all(|id| self.fits(others.beside.get(id))))
    }

    /// With the work held: wait for the runs that this tester cannot work beside.
    pub(crate) async fn fit(&self, h: &dyn Hub) {
        let clock = h.clock();
        loop {
            let others = match self.lane.live.others() {
                Ok(others) => others,
                Err(e) => {
                    tracing::warn!(%e, "cannot see the runs of an earlier tester");
                    pause(clock.as_ref()).await;
                    continue;
                }
            };
            let left: Vec<_> = others
                .held
                .into_iter()
                .filter(|held| !self.fits(others.beside.get(&held.build)))
                .collect();
            let legacy = others.legacy;
            if left.is_empty() && legacy.is_empty() {
                return;
            }
            let names: Vec<_> = left
                .iter()
                .map(|held| held.build.as_str())
                .chain(legacy.iter().map(String::as_str))
                .collect();
            tracing::info!(runs = %names.join(" "), "no work until these have ended");
            for held in left {
                let id = held.build.clone();
                match held.released().await {
                    Ok(Some(left)) => {
                        let process = left.process.clone();
                        self.lane.live.clear_sidecars(&id);
                        if let Err(e) = left.remove() {
                            tracing::warn!(%id, %e, "cannot remove stale run file");
                        }
                        self.lane.live.forget(&process);
                    }
                    Ok(None) => self.lane.live.clear_sidecars(&id),
                    Err(e) => {
                        tracing::warn!(%id, %e, "cannot see whether a former tester's run has ended");
                        pause(clock.as_ref()).await;
                    }
                }
            }
            for id in legacy {
                if let Err(e) = self.lane.live.wait_legacy(&id).await {
                    tracing::warn!(%id, %e, "cannot see whether a former tester's run has ended");
                    pause(clock.as_ref()).await;
                }
            }
        }
    }

    /// Where the steps of the run in `held` have ended for certain, its file says so, before
    /// its record can: the next tester frees the place by that. A run that never got as far
    /// as its steps has started no command, so for it the fence says nothing.
    pub(super) fn note_ended(&self, held: &Held) {
        if let Some(run) = held
            && (!self.lane.launcher.fenced() || !self.executing.borrow().contains(run.id()))
            && let Err(e) = run.note_ended()
        {
            tracing::warn!(id = run.id(), %e, "the place of this run stays taken until it is sent");
        }
    }

    /// Count the runs that earlier testers still have, by their records in `rows`.
    pub(super) fn count_beside<'a>(&self, rows: impl Iterator<Item = &'a Value> + Clone) {
        let beside = self.beside.lock().unwrap();
        self.line.send_modify(|line| {
            line.apart = self.lane.pool().is_none();
            for id in beside.iter() {
                let row = rows.clone().find(|r| r["id"] == **id);
                // One that only has its result left to send needs no place.
                if !self.lane.live.has_ended(id) {
                    let row = row.unwrap_or(&Value::Null);
                    let repo = row["repo"].as_str().unwrap_or_default();
                    line.hold(id, repo, lane::landing(row));
                }
            }
        });
    }

    /// Take the run `held` over once the tester that has it lets it go, also by its death.
    pub(super) fn follow_former(&self, h: Bus, held: hgl_ai_kit::standby::live::Held) {
        let worker = self.clone();
        let mut stop = self.stop.subscribe();
        let work = async move {
            let mut stopped = std::pin::pin!(async {
                let _ = stop.wait_for(|s| *s).await;
            });
            let id = held.build.clone();
            let clock = h.clock();
            let mut current = Some(held);
            let left = loop {
                let held = match current.take() {
                    Some(held) => held,
                    None => match worker.lane.live.others() {
                        Ok(others) => match others.held.into_iter().find(|h| h.build == id) {
                            Some(held) => held,
                            None => break None,
                        },
                        Err(e) => {
                            tracing::warn!(%id, %e, "cannot see whether a former tester's run has ended");
                            tokio::select! {
                                biased;
                                () = &mut stopped => return,
                                () = pause(clock.as_ref()) => continue,
                            }
                        }
                    },
                };
                let released = tokio::select! {
                    biased;
                    () = &mut stopped => return,
                    released = held.released() => released,
                    () = worker.free_place(clock.as_ref(), &id) => unreachable!(),
                };
                match released {
                    Ok(left) => break left,
                    Err(e) => {
                        tracing::warn!(%id, %e, "cannot see whether a former tester's run has ended");
                        tokio::select! {
                            biased;
                            () = &mut stopped => return,
                            () = pause(clock.as_ref()) => {}
                        }
                    }
                }
            };
            let cleared = loop {
                let next = clock.now() + chrono::Duration::seconds(1);
                match worker.clear_former(&id).await {
                    Ok(cleared) => break cleared,
                    Err(e) => tracing::warn!(%id, %e, "no test starts: a former run is unclear"),
                }
                tokio::select! {
                    biased;
                    // The next start looks again.
                    () = worker.quieted() => return,
                    () = clock.until(next) => {}
                }
            };
            if !cleared {
                // No test starts any more, `health` says why, and the claim stays.
                return tracing::error!(%id, "{RECOVERY}");
            }
            worker.lane.live.clear_sidecars(&id);
            // Before the run can start here: its start takes the file.
            if let Some(left) = left {
                let process = left.process.clone();
                if let Err(e) = left.remove() {
                    tracing::warn!(%id, %e, "cannot remove stale run file");
                }
                worker.lane.live.forget(&process);
            }
            // Before the look at its record: a closure from here on ends the run itself.
            worker.beside.lock().unwrap().remove(&id);
            worker.line.send_modify(|line| line.leave(&id));
            worker.settle_or_retry(&h, &id, clock.now(), stopped).await;
        };
        self.retries.lock().unwrap().spawn(work);
    }

    /// A run that has its result keeps no place while that is still to be sent. Its file is
    /// read each second. Its record proves nothing: it says nothing while the hub is away,
    /// and another host can have ended the run while the steps go on here. Until then a
    /// command of the run can also be lost, which is looked for as often. Never ends.
    pub(super) async fn free_place(&self, clock: &dyn hgl_ai_kit::Clock, id: &str) {
        let place = async {
            while !self.lane.live.has_ended(id) {
                pause(clock).await;
            }
            self.line.send_modify(|line| line.leave(id));
        };
        #[cfg(unix)]
        if self.serving.lock().unwrap().is_none() {
            tokio::join!(place, self.watch_commands(clock, id));
        } else {
            place.await;
        }
        #[cfg(windows)]
        place.await;
        std::future::pending().await
    }

    /// Whether the task of `r` is over and the output is still there: the tester that
    /// noted this ended before the run was let go. The run itself can still need recovery.
    pub(super) fn owes_removal(&self, r: &Value) -> bool {
        self.owns(r)
            && r["status"] != "queued"
            && r["closed"] == true
            && r["taking"] == true
            && r["gone"] != true
            && task(r).is_some()
    }

    pub(super) fn settle_later(&self, h: Bus, id: String) {
        let worker = self.clone();
        let start = h.clock().now();
        let mut stop = self.stop.subscribe();
        self.retries.lock().unwrap().spawn(async move {
            let stopped = async {
                let _ = stop.wait_for(|s| *s).await;
            };
            worker.settle_or_retry(&h, &id, start, stopped).await;
        });
    }

    async fn settle_or_retry(
        &self,
        h: &Bus,
        id: &str,
        start: hgl_ai_kit::Time,
        stopped: impl Future<Output = ()>,
    ) {
        let clock = h.clock();
        let look = || async { self.settle_former(h, id).await.map(Some) };
        if let Err(e) = look().await {
            tracing::warn!(%id, %e, "a former tester's run needs recovery");
            retry_on_clock(clock, start, id, stopped, look).await;
        }
    }

    /// Recover orphaned launch records while this tester holds the work: wakes immediately
    /// when a local step loses its cap result, and checks each second while earlier testers
    /// hold runs or a local loss/unreadable record directory is unresolved.
    #[cfg(unix)]
    pub(super) async fn watch_host_commands(&self, h: &Bus) {
        let mut stop = self.stop.subscribe();
        let clock = h.clock();
        let wake = self.lane.launcher.fenced.waiter();
        let mut stopped = std::pin::pin!(async {
            let _ = stop.wait_for(|s| *s).await;
        });
        loop {
            let beside = !self.beside.lock().unwrap().is_empty();
            let why = self.lane.launcher.why();
            let active = match why {
                Some(Why::Unproven) => !self.line.borrow().fenced,
                Some(Why::Pending | Why::Unseen) => true,
                None => beside,
            };
            if !active {
                tokio::select! {
                    biased;
                    () = &mut stopped => return,
                    () = wake.notified() => {}
                }
                continue;
            }
            let next = clock.now() + chrono::Duration::seconds(1);
            let held = tokio::select! {
                biased;
                () = &mut stopped => return,
                held = self.root_cleanup.clone().lock_owned() => held,
            };
            let w = self.clone();
            let look = tokio::task::spawn_blocking(move || {
                let _held = held;
                w.look_at_commands()
            });
            match look.await {
                Ok(Ok(true)) => {
                    if let Some(pool) = self.lane.pool() {
                        pool.wake();
                    }
                }
                Ok(Ok(false)) => tracing::error!("{RECOVERY}"),
                Ok(Err(e)) => tracing::warn!(%e, "no test starts: launch records are unclear"),
                Err(e) => tracing::warn!(%e, "the look at the launch records failed"),
            }
            tokio::select! {
                biased;
                () = &mut stopped => return,
                () = wake.notified() => {}
                () = clock.until(next) => {}
            }
        }
    }

    /// Look each second whether an earlier tester that still runs has lost a command of the
    /// run `id` (hgl-ai#8186). Its own fence is not seen here, but the launch record that it
    /// let go is. Each start looks for itself: this tells the line and `health`.
    #[cfg(unix)]
    async fn watch_commands(&self, clock: &dyn hgl_ai_kit::Clock, id: &str) {
        loop {
            // First, as the look takes time too.
            let next = clock.now() + chrono::Duration::seconds(1);
            let why = self.lane.launcher.why();
            // Nothing lifts an unproven command before the next start. A look that failed is
            // made again also after the steps of the run.
            let due = match why {
                Some(Why::Unproven) => !self.line.borrow().fenced,
                Some(Why::Pending | Why::Unseen) => true,
                None => !self.lane.live.has_ended(id),
            };
            if due {
                // Kept by the look itself, which goes on when nobody waits for it any more.
                let held = self.root_cleanup.clone().lock_owned().await;
                let worker = self.clone();
                let look = tokio::task::spawn_blocking(move || {
                    let _held = held;
                    worker.look_at_commands()
                });
                match look.await {
                    Ok(Ok(true)) => {}
                    Ok(Ok(false)) => tracing::error!("{RECOVERY}"),
                    Ok(Err(e)) => tracing::warn!(%e, "no test starts: launch records are unclear"),
                    Err(e) => tracing::warn!(%e, "the look at the launch records failed"),
                }
            }
            clock.until(next).await;
        }
    }

    /// End the commands whose tester let them go. While one may still run, or the records
    /// cannot be read, neither a step nor a run starts. `false`: a command may still run.
    /// The caller holds `root_cleanup`, so that the last look counts for the line too.
    #[cfg(unix)]
    fn look_at_commands(&self) -> Result<bool> {
        let survey = self.lane.launcher.take_over_beside();
        self.show_fence();
        Ok(survey?.unproven.is_empty())
    }

    #[cfg(unix)]
    fn show_fence(&self) {
        self.line.send_if_modified(|line| {
            let up = self.lane.launcher.fenced();
            std::mem::replace(&mut line.fenced, up) != up
        });
    }

    /// Whether a run may start beside those of an earlier tester: none of its commands is
    /// lost at this moment.
    #[cfg(unix)]
    pub(super) async fn none_lost(&self, cancel: &Cancel) -> bool {
        if self.beside.lock().unwrap().is_empty() {
            return true;
        }
        // The next tester waits for this look as for any other that has the root.
        let held = tokio::select! {
            biased;
            () = cancelled(cancel) => return false,
            held = self.root_cleanup.clone().lock_owned() => held,
        };
        // Nobody waits for the look any more where this is dropped, so it ends too.
        let stop = Ended(Cancel::default());
        let ends = stop.0.clone();
        let _hook = cancel.hook(move || ends.cancel());
        let (lane, ends) = (self.lane.clone(), stop.0.clone());
        let look = tokio::task::spawn_blocking(move || {
            let _held = held;
            lane.launcher.none_lost(&ends)
        });
        let look = look.await;
        self.admits(look.map_err(anyhow::Error::from).and_then(|l| Ok(l?)))
    }

    /// Whether `look` lets a run start now: another look can have found more since.
    #[cfg(unix)]
    pub(super) fn admits(&self, look: Result<bool>) -> bool {
        self.show_fence();
        match look {
            Ok(clear) => clear && !self.line.borrow().fenced,
            Err(e) => {
                tracing::warn!(%e, "no run starts beside those of an earlier tester");
                false
            }
        }
    }

    /// Take a place for a run, and give it back while a command may be lost.
    pub(super) async fn take_place(
        &self,
        clock: &dyn hgl_ai_kit::Clock,
        turn: &line::Turn,
        cancel: &Cancel,
    ) -> Result<()> {
        loop {
            turn.acquire(cancel).await?;
            #[cfg(unix)]
            if !self.none_lost(cancel).await {
                turn.give_back();
                tokio::select! {
                    biased;
                    () = cancelled(cancel) => bail!("ended"),
                    () = pause(clock) => continue,
                }
            }
            #[cfg(windows)]
            let _ = clock;
            return Ok(());
        }
    }

    /// End the commands that a killed tester left, before the place of the run is free.
    /// `false`: a command may still run.
    async fn clear_former(&self, id: &str) -> Result<bool> {
        let held = self.root_cleanup.clone().lock_owned().await;
        let (worker, id) = (self.clone(), id.to_owned());
        tokio::task::spawn_blocking(move || {
            let _held = held;
            #[cfg(unix)]
            if !worker.look_at_commands()? {
                return Ok(false);
            }
            worker.lane.clear_scratch(Some(&id));
            Ok(true)
        })
        .await?
    }

    /// What a start does for the run `id`.
    async fn settle_former(&self, h: &Bus, id: &str) -> Result<()> {
        let Some(d) = h.doc_get(&key(id)).await? else {
            return Ok(());
        };
        let r = d.value;
        if !self.owns(&r) {
            if self.former(&r) && (task(&r).is_some() || self.left_behind(&r)) {
                self.schedule_cleanup(h, id);
            }
            return Ok(());
        }
        let own = self.for_run(&r);
        let mut ids = vec![id.to_owned()];
        if r["status"] == "queued" {
            let mut intake = self.intake.lock().await;
            self.register(&mut intake, id, &r);
        } else if r["status"] == "running" && self.return_marker(id).try_exists()? {
            drop(own.follow_return(h.clone(), id.into(), ReturnCheck::Restore));
            return Ok(());
        } else {
            // Also a published one: its output may still have to be let age out.
            own.recover(h.as_ref(), id).await?;
            ids.extend(in_force::take_retry(self, h.as_ref(), &r).await?);
        }
        let Some(t) = task(&r) else { return Ok(()) };
        // Read anew: a closure can have marked it since.
        let now = get(h.as_ref(), id).await?.value;
        if now["closed"] == true || closing::is_closed(h.as_ref(), &t).await? {
            // First, as the release of a retry that is left out below looks for this mark.
            if self.owns(&now) {
                publish::mark(h.as_ref(), id, "closed").await?;
            }
            let (mut over, mut owned) = (Vec::new(), Vec::new());
            for id in ids {
                let beside = self.is_beside(&id);
                if !beside {
                    // Also one that a peer has now: its files go below.
                    self.stop_local(&id).await;
                }
                // A peer that has taken the retry over ends it itself.
                let owns = self.owns(&get(h.as_ref(), &id).await?.value);
                if beside {
                    // An earlier tester still runs the retry. The rest follows its release.
                    if owns {
                        let _fence = self.fence(&t).await?;
                        self.close_beside(h.as_ref(), &id).await?;
                    }
                    continue;
                }
                if owns {
                    self.end(h.as_ref(), &id).await?;
                    self.complete(h.as_ref(), &id).await?;
                    owned.push(id.clone());
                }
                over.push(id);
            }
            self.retire(h.as_ref(), t, over, owned).await?;
        }
        Ok(())
    }
}

/// Cancelled when dropped.
#[cfg(unix)]
struct Ended(Cancel);

#[cfg(unix)]
impl Drop for Ended {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(super) async fn pause(clock: &dyn hgl_ai_kit::Clock) {
    let next = clock.now() + chrono::Duration::seconds(1);
    clock.until(next).await;
}

/// The file of a run, kept while its result is still to be sent.
pub(super) type Held = Option<live::Run>;
