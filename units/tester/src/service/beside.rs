//! Two testers of one `root` in a roll (hgl-ai#7288). The one that is told to stop gives
//! `tester.lock` up once all that it still has are runs past their preparation. It keeps
//! the file of each such run ([`crate::live`]) until the result is sent and the scratch is
//! gone. The next tester counts those runs, leaves them alone, and looks at each one once
//! its file is free.
use super::*;
use crate::{live, lock::FileLock};

/// Why the next tester cannot end such a run yet (hgl-ai#7289).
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

    /// The run `id` goes on to its end here, whoever has `tester.lock`.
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

    /// Wait until only runs past their preparation are left here and a tester waits that
    /// can leave them alone. For ever where only the end of this process can free
    /// `tester.lock`.
    pub(crate) async fn can_hand_over(&self, h: &dyn Hub) {
        if !cfg!(unix) || !self.counts_both() {
            std::future::pending::<()>().await;
        }
        self.settled().await;
        resources::successor(h, &self.lane).await;
    }

    /// Stop all but the runs past their preparation. This can take long, so
    /// [`Worker::give_up`] looks again whether a tester waits.
    pub(crate) async fn hand_over(&self) {
        self.leave().await;
        self.root_free().await;
    }

    /// Wait until `tester.lock` can go at once. The next tester writes the row from then on.
    pub(crate) async fn give_up(&self, h: &dyn Hub) {
        loop {
            resources::successor(h, &self.lane).await;
            // A write of the row that is under way ends first.
            let mut reports = self.reports.lock().await;
            match resources::succeeds(h, &self.lane).await {
                Ok(true) => return *reports = false,
                Ok(false) => {}
                Err(e) => tracing::warn!(%e, "cannot see whether another tester still waits"),
            }
            drop(reports);
            pause(h.clock().as_ref()).await;
        }
    }

    /// Wait for the runs here, and for those that an earlier tester still has: until then
    /// `tester.lock` keeps out a tester that cannot work beside them.
    pub(crate) async fn finished(&self, h: &dyn Hub) {
        self.drained().await;
        for id in self.former_runs() {
            let path = self.lane.live.dir().join(id);
            let free = released(h.clock().as_ref(), &path).await;
            unlink(&path, free);
        }
    }

    pub(crate) fn former_runs(&self) -> Vec<String> {
        self.beside.lock().unwrap().iter().cloned().collect()
    }

    /// The runs of earlier testers that this one cannot work beside, as their files state.
    fn unfit(&self) -> std::io::Result<Vec<String>> {
        let others = self.lane.live.others()?;
        let fits = |id: &String| {
            others
                .beside
                .get(id)
                .is_some_and(|b| b == self.lane.beside())
        };
        Ok(others.runs.keys().filter(|id| !fits(id)).cloned().collect())
    }

    pub(crate) fn can_begin(&self) -> std::io::Result<bool> {
        Ok(self.unfit()?.is_empty())
    }

    /// With `tester.lock` held: wait for the runs that this tester cannot work beside. Such
    /// a run is left where the tester between was killed.
    pub(crate) async fn fit(&self, clock: &dyn hgl_ai_kit::Clock) -> std::io::Result<()> {
        loop {
            let unfit = self.unfit()?;
            if unfit.is_empty() {
                return Ok(());
            }
            let runs = unfit.join(" ");
            tracing::info!(%runs, "no work until these runs of an earlier tester have ended");
            for id in unfit {
                let path = self.lane.live.dir().join(id);
                let free = released(clock, &path).await;
                unlink(&path, free);
            }
        }
    }

    /// Count the runs that earlier testers still have, by their records in `rows`.
    pub(super) fn count_beside(&self, rows: &[Value]) {
        let beside = self.beside.lock().unwrap();
        self.line.send_modify(|line| {
            line.apart = self.lane.pool().is_none();
            for id in beside.iter() {
                let row = rows.iter().find(|r| r["id"] == **id);
                // One that only has its result left to send needs no place.
                if row.is_none_or(pending) {
                    let row = row.unwrap_or(&Value::Null);
                    let repo = row["repo"].as_str().unwrap_or_default();
                    line.hold(id, repo, lane::landing(row));
                }
            }
        });
    }

    /// Take the run `id` over once the tester that has it lets it go, also by its death.
    pub(super) fn follow_former(&self, h: Bus, id: String) {
        let worker = self.clone();
        let mut stop = self.stop.subscribe();
        let work = async move {
            let mut stopped = std::pin::pin!(async {
                let _ = stop.wait_for(|s| *s).await;
            });
            let path = worker.lane.live.dir().join(&id);
            let clock = h.clock();
            let free = tokio::select! {
                biased;
                () = &mut stopped => return,
                free = released(clock.as_ref(), &path) => free,
                () = worker.free_place(&h, &id) => unreachable!(),
            };
            let cleared = loop {
                let cleared = worker.clear_former(&id).await;
                let unseen = cleared.is_err();
                worker
                    .line
                    .send_if_modified(|line| std::mem::replace(&mut line.unseen, unseen) != unseen);
                match cleared {
                    Ok(cleared) => break cleared,
                    Err(e) => tracing::warn!(%id, %e, "no test starts: a former run is unclear"),
                }
                tokio::select! {
                    biased;
                    // The next start looks again.
                    () = worker.quieted() => return,
                    () = pause(clock.as_ref()) => {}
                }
            };
            if !cleared {
                // No test starts any more, `health` says why, and the claim stays.
                return tracing::error!(%id, "{RECOVERY}");
            }
            // Before the run can start here: its start takes the file.
            unlink(&path, free);
            // Before the look at its record: a closure from here on ends the run itself.
            worker.beside.lock().unwrap().remove(&id);
            worker.line.send_modify(|line| line.leave(&id));
            worker.settle_or_retry(&h, &id, stopped).await;
        };
        self.retries.lock().unwrap().spawn(work);
    }

    /// A run that has its result keeps no place while that is still to be sent.
    async fn free_place(&self, h: &Bus, id: &str) {
        let ended = async || -> Result<()> {
            let mut rows = h.doc_watch(&key(id)).await?;
            while let Some(row) = rows.next().await {
                let row = row?;
                if !row.is_deleted() && !pending(&row.value) {
                    return Ok(());
                }
            }
            bail!("the watch ended")
        };
        while let Err(e) = ended().await {
            tracing::warn!(%id, %e, "cannot see whether a former run has its result");
            pause(h.clock().as_ref()).await;
        }
        self.line.send_modify(|line| line.leave(id));
        std::future::pending().await
    }

    /// Whether the task of `r` is over and the output is still there: the tester that
    /// noted this ended before the run was let go.
    pub(super) fn owes_removal(&self, r: &Value) -> bool {
        self.owns(r)
            && !pending(r)
            && r["closed"] == true
            && r["taking"] == true
            && r["gone"] != true
            && task(r).is_some()
    }

    pub(super) fn settle_later(&self, h: Bus, id: String) {
        let worker = self.clone();
        let mut stop = self.stop.subscribe();
        self.retries.lock().unwrap().spawn(async move {
            let stopped = async {
                let _ = stop.wait_for(|s| *s).await;
            };
            worker.settle_or_retry(&h, &id, stopped).await;
        });
    }

    async fn settle_or_retry(&self, h: &Bus, id: &str, stopped: impl Future<Output = ()>) {
        let look = || async { self.settle_former(h, id).await.map(Some) };
        if let Err(e) = look().await {
            tracing::warn!(%id, %e, "a former tester's run needs recovery");
            let clock = h.clock();
            let start = clock.now();
            retry_on_clock(clock, start, id, stopped, look).await;
        }
    }

    /// End the commands that a killed tester left, before the place of the run is free.
    /// `false`: a command may still run.
    async fn clear_former(&self, id: &str) -> Result<bool> {
        let held = self.root_cleanup.clone().lock_owned().await;
        let (lane, id) = (self.lane.clone(), id.to_owned());
        tokio::task::spawn_blocking(move || {
            let _held = held;
            #[cfg(unix)]
            if !lane.launcher.take_over_beside()?.unproven.is_empty() {
                return Ok(false);
            }
            lane.clear_scratch(Some(&id));
            Ok(true)
        })
        .await?
    }

    /// What a start does for the run `id`. One that ended in order needs nothing more.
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
        if r["status"] == "queued" {
            let mut intake = self.intake.lock().await;
            self.register(&mut intake, id, &r);
        } else if r["status"] == "running" && self.return_marker(id).try_exists()? {
            drop(own.follow_return(h.clone(), id.into(), ReturnCheck::Restore));
            return Ok(());
        } else if r["published"] != true {
            own.recover(h.as_ref(), id).await?;
        }
        let Some(t) = task(&r) else { return Ok(()) };
        if r["closed"] == true || closing::is_closed(h.as_ref(), &t).await? {
            self.end(h.as_ref(), id).await?;
            self.complete(h.as_ref(), id).await?;
            let ids = vec![id.to_owned()];
            self.retire(h.as_ref(), t, ids.clone(), ids).await?;
        }
        Ok(())
    }
}

/// Wait until no process holds the run file `path`, and hold it.
async fn released(clock: &dyn hgl_ai_kit::Clock, path: &std::path::Path) -> FileLock {
    loop {
        match FileLock::wait(path.to_owned()).await {
            Ok(lock) if lock.is_at(path) => return lock,
            // Its holder removed the file that this wait had open.
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(%e, "cannot see whether a former tester's run has ended");
                pause(clock).await;
            }
        }
    }
}

/// Remove the run file `path` that `lock` holds, and let it go.
fn unlink(path: &std::path::Path, lock: FileLock) {
    let _ = std::fs::remove_file(path);
    drop(lock);
}

async fn pause(clock: &dyn hgl_ai_kit::Clock) {
    let next = clock.now() + chrono::Duration::seconds(1);
    clock.until(next).await;
}

/// The file of a run, kept while its result is still to be sent.
pub(super) type Held = Option<live::Run>;
