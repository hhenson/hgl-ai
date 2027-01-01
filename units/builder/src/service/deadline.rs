//! One budget from admission through the result. Dropping a future fences its hub writes
//! by revision, but cannot stop a blocking writer. It keeps its own checkout hold.
use super::*;
use futures::FutureExt;
use hgl_ai_kit::clock::Time;
use std::{panic::AssertUnwindSafe, time::Duration};
use tokio::sync::watch;

#[derive(Clone, Copy)]
pub(super) struct Budget {
    start: Time,
    usual: Option<u64>,
}

impl Budget {
    /// The limit counted from `start`, without a history.
    pub(super) fn from(start: Time) -> Self {
        Self { start, usual: None }
    }

    fn limit(self, configured: Duration) -> Duration {
        if !configured.is_zero() {
            return configured;
        }
        Duration::from_millis(self.usual.unwrap_or(0))
            .saturating_mul(10)
            .max(Duration::from_secs(15 * 60))
    }
}

#[derive(Clone)]
struct Job {
    budget: watch::Sender<Option<Budget>>,
    clock: Arc<dyn hgl_ai_kit::Clock>,
    // The blocking coordinator owns its own copy of the job.
    running: std::cell::Cell<usize>,
}

impl Job {
    fn new(budget: watch::Sender<Option<Budget>>, h: &dyn Hub) -> Self {
        Self {
            budget,
            clock: h.clock(),
            running: Default::default(),
        }
    }
}

pub(crate) fn running_steps(count: usize) {
    let _ = BUDGET.try_with(|job| job.running.set(count));
}

tokio::task_local! {
    static BUDGET: Job;
}

/// Arm before even the first hub wait with a slot. A claim in isolation has no job.
pub(super) fn start(h: &dyn Hub) {
    let _ = BUDGET.try_with(|job| {
        job.budget.send_replace(Some(Budget {
            start: h.clock().now(),
            usual: None,
        }));
    });
}

pub(super) fn queued() {
    let _ = BUDGET.try_with(|job| job.budget.send_replace(None));
}

/// Only the coordinator can suspend the budget, and only while no step
/// runs. Child threads do not inherit its task local.
pub(crate) struct Suspended(Job, Time, Budget);

pub(crate) fn suspend() -> Option<Suspended> {
    let job = BUDGET.try_with(Clone::clone).ok()?;
    if job.running.get() != 0 {
        return None;
    }
    let at = job.clock.now();
    let budget = job.budget.send_replace(None)?;
    Some(Suspended(job, at, budget))
}

impl Drop for Suspended {
    fn drop(&mut self) {
        let Self(job, at, budget) = self;
        budget.start += job.clock.now() - *at;
        job.budget.send_replace(Some(*budget));
    }
}

pub(super) async fn waiting<T>(resource: impl Future<Output = T>) -> T {
    let _idle = suspend();
    resource.await
}

pub(super) fn usual(ms: Option<u64>) {
    // No pass of the new recipe yet. Keep the unit's history.
    if ms.is_none() {
        return;
    }
    let _ = BUDGET.try_with(|job| {
        job.budget.send_if_modified(|b| {
            if let Some(b) = b
                && b.usual != ms
            {
                b.usual = ms;
                return true;
            }
            false
        })
    });
}

/// The first part of the preparation.
pub(super) const CHECKOUT: &str = "prepare: checkout";

pub(super) fn progress(h: &dyn Hub, r: &mut Value, phase: &str) {
    r["phase"] = phase.into();
    r["progress_at"] = utc_stamp(h.clock().now()).into();
}

pub(super) fn clear(r: &mut Value) {
    if let Some(r) = r.as_object_mut() {
        r.remove("phase");
        r.remove("progress_at");
    }
}

/// Runtime shutdown cancels timers while it waits for blocking threads.
struct Escalate(Cancel);

impl Drop for Escalate {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Shutdown may drop a detached sweep before its timer has fired. There
/// is then no runtime left to provide a grace period.
struct RecoveryStop(Option<crate::exec::BuildStop>);

impl Drop for RecoveryStop {
    fn drop(&mut self) {
        if let Some(stop) = self.0.take() {
            stop.kill.cancel();
            stop.stop.cancel();
        }
    }
}

fn escalate_after(
    kill: Cancel,
    grace: impl Future<Output = ()> + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    let escalation = Escalate(kill);
    tokio::spawn(async move {
        grace.await;
        drop(escalation);
    })
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct Interrupted(String);

/// A cleanup reached its limit, this many seconds. Its writer can go on.
#[derive(Debug, thiserror::Error)]
#[error("checkout recovery exceeded {0}s")]
pub(super) struct Expired(u64);

impl Worker {
    /// A blocking writer can outlive its async waiter and even the last
    /// Worker on shutdown. A successor must still see its live build file
    /// while it can change the checkout directly, without any child process.
    pub(super) async fn blocking<T: Send + 'static>(
        &self,
        writing: queue::Hold,
        run: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, tokio::task::JoinError> {
        let stop = crate::exec::build_stop();
        let live = self.live.clone();
        let job = BUDGET.try_with(Clone::clone).ok();
        tokio::task::spawn_blocking(move || {
            let _live = live;
            let _writing = writing;
            let work = || crate::exec::BUILD_STOP.sync_scope(stop, run);
            match job {
                Some(job) => BUDGET.sync_scope(job, work),
                None => work(),
            }
        })
        .await
    }

    /// Wait until the budget is spent. Nothing counts while there is none.
    pub(super) async fn limit(
        &self,
        h: &dyn Hub,
        mut budget: watch::Receiver<Option<Budget>>,
    ) -> Duration {
        let clock = h.clock();
        let mut settings = self.lane.cfg.waits.changes();
        loop {
            let current = *budget.borrow_and_update();
            let Some(current) = current else {
                budget.changed().await.expect("job alive");
                continue;
            };
            let limit = current.limit(settings.borrow_and_update().in_force.build_limit);
            let end = chrono::Duration::from_std(limit)
                .ok()
                .and_then(|by| current.start.checked_add_signed(by))
                .unwrap_or(Time::MAX_UTC);
            tokio::select! {
                biased;
                _ = budget.changed() => {}
                _ = settings.changed() => {}
                () = clock.until(end) => {
                    // The blocking driver can suspend between the two polls.
                    if !budget.has_changed().expect("job alive") {
                        return limit;
                    }
                }
            }
        }
    }

    pub(super) async fn supervise(
        &self,
        h: Bus,
        id: &str,
        cancel: &Cancel,
        asked: u64,
    ) -> Result<()> {
        let (budget, changes) = watch::channel(None);
        let stop = crate::exec::BuildStop::default();
        let run = async {
            if let Err(error) = self.run_job(h.clone(), id, cancel, asked).await {
                tracing::warn!(%id,%error,"builder could not finish");
                if !self.lost(h.as_ref(), id).await {
                    let error = &error;
                    self.insist(h.as_ref(), id, || async {
                        loop {
                            // A queue report that was cut short can still arrive.
                            match self.recover(h.as_ref(), id, Some(error)).await {
                                Err(e)
                                    if matches!(
                                        e.downcast_ref(),
                                        Some(HubError::Conflict { .. })
                                    ) => {}
                                result => return result,
                            }
                        }
                    })
                    .await?;
                }
            }
            anyhow::Ok(())
        };
        let run = Box::pin(BUDGET.scope(
            Job::new(budget, h.as_ref()),
            crate::exec::BUILD_STOP.scope(stop.clone(), run),
        ));
        let reason = tokio::select! {
            biased;
            limit = self.limit(h.as_ref(), changes) => {
                format!("build exceeded its overall limit of {}s", limit.as_secs())
            }
            done = AssertUnwindSafe(run).catch_unwind() => match done {
                Ok(result) => return result,
                Err(_) => "build job panicked".into(),
            }
        };
        // The async job (and its slot) is gone. Cancel even a command outside the driver.
        let ended = cancel.request_stop();
        self.stop_writer(h.as_ref(), stop);
        if ended {
            return Err(Interrupted("ended".into()).into());
        }
        Err(Interrupted(format!("builder host fault: {reason}")).into())
    }

    fn stop_writer(&self, h: &dyn Hub, stop: crate::exec::BuildStop) {
        let clock = h.clock();
        let kill_at = clock.now() + self.lane.cfg.waits.get().cap_grace;
        drop(escalate_after(stop.kill, async move {
            clock.until(kill_at).await
        }));
        stop.stop.request_stop();
    }

    /// Within a build the caller's deadline already covers this work. A
    /// sweep after expiry or restart needs its own bounded attempt. Dropping
    /// the waiter leaves the writer and reservation for the next sweep.
    pub(super) async fn cleanup_attempt<T>(
        &self,
        h: &dyn Hub,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        if BUDGET
            .try_with(|job| job.budget.borrow().is_some())
            .unwrap_or(false)
        {
            return work.await;
        }
        let stop = crate::exec::BuildStop::default();
        let mut guard = RecoveryStop(Some(stop.clone()));
        let (_budget, changes) = watch::channel(Some(Budget::from(h.clock().now())));
        tokio::select! {
            biased;
            limit = self.limit(h, changes) => {
                self.stop_writer(h, guard.0.take().unwrap());
                Err(Expired(limit.as_secs()).into())
            }
            result = crate::exec::BUILD_STOP.scope(stop, work) => {
                guard.0 = None;
                result
            }
        }
    }

    /// Re-read after any write that might have committed just as the job was stopped.
    /// A late progress write can win one CAS, never replace a terminal result.
    pub(super) async fn interrupted(&self, h: &dyn Hub, id: &str, why: &Interrupted) -> Result<()> {
        loop {
            let mut d = get(h, id).await?;
            self.check_owner(&d.value)?;
            if !pending(&d.value) {
                self.keep(h, &d.value).await;
                return publish(h, &d.value, &self.lane).await;
            }
            let mut reason = why.to_string();
            if reason != "ended"
                && let Some(phase) = d.value["phase"].as_str()
            {
                reason.push_str(&format!(" during {phase}"));
            }
            cut_short(&mut d.value);
            match self.finish(h, d, Some(&reason)).await {
                Err(e) if matches!(e.downcast_ref(), Some(HubError::Conflict { .. })) => continue,
                result => return result,
            }
        }
    }

    pub(super) fn release_after_stop(&self, h: Bus, id: String) {
        if !self.kept.has(&id) {
            return;
        }
        let worker = self.clone();
        tokio::spawn(async move {
            worker.slots.writer_done(&id).await;
            if let Ok(d) = get(h.as_ref(), &id).await {
                worker
                    .free_kept(h.as_ref(), Some(&owner::place(&d.value)))
                    .await;
            }
        });
    }
}

#[cfg(test)]
#[test]
fn the_default_covers_ten_usual_runs_and_at_least_fifteen_minutes() {
    for (usual, seconds) in [(None, 900), (Some(90_000), 900), (Some(170_000), 1700)] {
        let budget = Budget {
            start: Time::UNIX_EPOCH,
            usual,
        };
        assert_eq!(budget.limit(Duration::ZERO).as_secs(), seconds);
        assert_eq!(budget.limit(Duration::from_secs(300)).as_secs(), 300);
    }
}

#[cfg(test)]
async fn with_budget(
    check: impl AsyncFnOnce(hgl_ai_kit::ScriptedClock, watch::Receiver<Option<Budget>>),
) {
    use hgl_ai_kit::hub::memory::MemoryHub;
    let (hub, clock) = MemoryHub::scripted();
    let h = hub.connect("builder");
    let (budget, state) = watch::channel(None);
    BUDGET
        .scope(Job::new(budget, &h), async {
            start(&h);
            check(clock, state).await;
        })
        .await;
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn follower_wait_preserves_the_budget_and_the_cross_recipe_history() {
    use hgl_ai_kit::Clock as _;
    with_budget(async |clock, state| {
        usual(Some(180_000));
        clock.advance(chrono::Duration::minutes(5));
        let held = suspend();
        assert!(state.borrow().is_none());
        clock.advance(chrono::Duration::hours(1));
        drop(held);
        usual(None);
        let b = state.borrow().unwrap();
        assert_eq!(clock.now() - b.start, chrono::Duration::minutes(5));
        assert_eq!(b.limit(Duration::ZERO).as_secs(), 1800);
    })
    .await;
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn waiting_for_a_lock_keeps_the_time_already_used() {
    use hgl_ai_kit::Clock as _;
    with_budget(async |clock, state| {
        let lock = tokio::sync::Mutex::new(());
        let owner = lock.lock().await;
        clock.advance(chrono::Duration::minutes(4));
        let mut take = std::pin::pin!(waiting(lock.lock()));
        assert!(take.as_mut().now_or_never().is_none());
        assert!(state.borrow().is_none());
        clock.advance(chrono::Duration::hours(1));
        drop(owner);
        let _held = take.await;
        clock.advance(chrono::Duration::minutes(2));
        assert_eq!(
            clock.now() - state.borrow().unwrap().start,
            chrono::Duration::minutes(6)
        );
    })
    .await;
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn source_trim_pauses_the_budget_and_cancellation_leaves_a_retry() {
    use crate::exec::{Executor, local::Local, source};
    use hgl_ai_kit::Clock as _;
    for (gate, exclusive) in [(true, true), (false, true), (false, false)] {
        with_budget(async |clock, mut state| {
            let root = tempfile::tempdir().unwrap();
            let sources = root.path().join("sources");
            let cache = source::archive_dir(&sources).unwrap();
            let archive = cache.join("a".repeat(64));
            std::fs::write(&archive, b"archive").unwrap();
            let local = Local::new(root.path().into(), Default::default(), Default::default())
                .cache_limits(Some(0), None);
            let holder = source::store_lock(
                if gate { &sources } else { &cache },
                exclusive,
                &Cancel::default(),
            )
            .unwrap();
            let cancel = Cancel::default();
            let stop = cancel.clone();
            let job = BUDGET.with(Clone::clone);
            clock.advance(chrono::Duration::minutes(4));
            let waiter = tokio::task::spawn_blocking(move || {
                BUDGET.sync_scope(job, || local.reclaim_sources(&cache, &stop));
                local
            });
            drop(state.wait_for(Option::is_none).await.unwrap());
            cancel.cancel();
            let local = waiter.await.unwrap();
            assert_eq!(
                clock.now() - state.borrow().unwrap().start,
                chrono::Duration::minutes(4)
            );
            assert!(archive.exists());
            drop(holder);
            local.clean_older(&Default::default()).unwrap();
            assert!(!archive.exists());
        })
        .await;
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn a_running_sibling_keeps_the_budget_armed_during_admission() {
    with_budget(async |_, state| {
        running_steps(1);
        assert!(suspend().is_none());
        assert!(state.borrow().is_some());
        running_steps(0);
        let _idle = suspend();
        assert!(state.borrow().is_none());
    })
    .await;
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn dropping_the_timer_at_shutdown_still_escalates() {
    let kill = Cancel::default();
    let timer = escalate_after(kill.clone(), std::future::pending());
    assert!(!kill.is_cancelled());
    timer.abort();
    assert!(timer.await.unwrap_err().is_cancelled());
    assert!(kill.is_cancelled());
}

/// Also release the active entry on unwind in the supervisor's own settlement.
pub(super) struct Active<'a>(pub(super) &'a Worker, pub(super) &'a str);

impl Drop for Active<'_> {
    fn drop(&mut self) {
        let Self(worker, id) = *self;
        let mut active = worker.active.lock().unwrap();
        active.remove(id);
        worker.replaced.lock().unwrap().remove(id);
        if !worker.kept.has(id) && !worker.lane.holds(id) {
            worker.slots.without_writer(id, || {
                worker.live.release(id);
                worker.lane.retired(id);
            });
        }
        worker.finished.send_replace(());
    }
}
