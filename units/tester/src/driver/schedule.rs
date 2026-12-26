//! The coordinator owns progress and cancellation. Workers own one log and its artifacts.
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Mutex, mpsc};
use std::time::Instant;

use crate::build::{BuildStatus, HOST_OOM, StepStatus, StepSummary, Summary};
use crate::config::AfterFailure;
use crate::utc_now_stamp;

use super::admission::{BuildAdmission, Client, Permit};
use super::step::{Completion, StepContext};
use super::{Driven, FailurePolicy, FailureSource};
use crate::exec::{Cancel, HostError, StepSpec};

use crate::recipe::{Need, Step};
use crate::selection::StepPlan;
use crate::summary::{Collect, overall};

struct Slot<'a> {
    step: &'a Step,
    plan: StepPlan,
    deps: Vec<usize>,
    // A prerequisite that the run's scope left out of the plan.
    missing: Option<String>,
    summary: Option<StepSummary>,
    prepared: Option<(StepSpec, StepSummary)>,
    // A sibling stopped the build after this grant was shown in progress.
    unlaunched_wait_ms: Option<u64>,
}

impl<'a> Slot<'a> {
    fn group(&self) -> &'a str {
        self.step.cargo_group.as_deref().unwrap_or("default")
    }
}

struct Schedule<'a> {
    slots: Vec<Slot<'a>>,
    findings: Vec<Collect>,
    summary: Summary,
    started: Instant,
    stop_rest: Option<String>,
    /// The first step that failed for good (`StepStatus::Fail`).
    failed_step: Option<String>,
    /// Set once `AfterFailure::Stop` cancelled running siblings.
    stopped_by_failure: bool,
    unreachable: bool,
    /// How many rows had ended at the last progress.
    stated: usize,
}

impl<'a> Schedule<'a> {
    fn new(
        plan: Vec<(&'a Step, StepPlan)>,
        mut absent: HashMap<&'a str, String>,
        summary: Summary,
        started: Instant,
    ) -> Self {
        // Recipe validation puts prerequisites first. An explicit --steps plan
        // can omit one, in which case it imposes no dependency on this run.
        // One in `absent` was removed by the scope, and still blocks.
        let mut indices: HashMap<&str, Vec<usize>> = HashMap::new();
        let findings = (0..plan.len()).map(|_| Collect::default()).collect();
        let slots = plan
            .into_iter()
            .enumerate()
            .map(|(index, (step, plan))| {
                let deps: Vec<_> = step
                    .needs()
                    .into_iter()
                    .filter_map(|need| match need {
                        Need::Step(dep) => indices.get(dep.as_str()),
                        _ => None,
                    })
                    .flatten()
                    .copied()
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let missing = step.needs().into_iter().find_map(|need| match need {
                    Need::Step(dep) => absent.get(dep.as_str()).cloned(),
                    _ => None,
                });
                // Omission bypasses this step, never its prerequisites.
                if plan.omitted
                    && let Some(why) = &missing
                {
                    absent.insert(step.name.as_str(), why.clone());
                }
                indices.insert(
                    step.name.as_str(),
                    if plan.omitted {
                        deps.clone()
                    } else {
                        vec![index]
                    },
                );
                Slot {
                    step,
                    plan,
                    deps,
                    missing,
                    summary: None,
                    prepared: None,
                    unlaunched_wait_ms: None,
                }
            })
            .collect();
        Self {
            slots,
            findings,
            summary,
            started,
            stop_rest: None,
            failed_step: None,
            stopped_by_failure: false,
            unreachable: false,
            stated: 0,
        }
    }

    /// Why step `index` is left out after an earlier failure, if it should not start.
    /// Callers pass one snapshot of `policy` through readiness, barriers, and preparation.
    fn after_failure_reason(
        &self,
        index: usize,
        ctx: &StepContext<'_>,
        policy: Option<FailurePolicy>,
    ) -> Option<String> {
        let failed = self.failed_step.as_deref()?;
        let policy = policy?;
        let name = &self.slots[index].step.name;
        if self.stopped_by_failure || !ctx.opts.runs_after_failure(name, policy) {
            Some(format!("not run: {failed} failed before it"))
        } else {
            None
        }
    }

    fn ready(&self, index: usize, stopping: bool, leave_out: bool) -> bool {
        let slot = &self.slots[index];
        slot.summary.is_none()
            && (stopping
                || leave_out
                || slot.plan.is_skipped()
                || slot.missing.is_some()
                || slot.deps.iter().all(|&dep| {
                    self.slots[dep]
                        .summary
                        .as_ref()
                        .is_some_and(|st| st.status != StepStatus::Running)
                }))
    }

    /// The steps of this run that step `index` builds on, directly or through another, in
    /// recipe order. One that the plan does not name is no dependency, and neither is what
    /// only it needs: whether that ran first is chance.
    fn after(&self, index: usize) -> Vec<String> {
        let mut after = std::collections::BTreeSet::new();
        let mut next = self.slots[index].deps.clone();
        while let Some(dep) = next.pop() {
            if after.insert(dep) {
                next.extend(&self.slots[dep].deps);
            }
        }
        after
            .into_iter()
            .map(|dep| self.slots[dep].step.name.clone())
            .collect()
    }

    /// Record an immediate outcome or prepare a command. A missing static
    /// need keeps its original NotRun precedence over a non-passing prerequisite.
    fn prepare(
        &mut self,
        index: usize,
        ctx: &StepContext<'_>,
        external: &Cancel,
        child: &Cancel,
        policy: Option<FailurePolicy>,
    ) -> bool {
        let slot = &self.slots[index];
        let step = slot.step;
        let mut st = StepSummary::new(&step.name, StepStatus::Running);
        st.admission_wait_ms = slot.unlaunched_wait_ms;
        st.index = u32::try_from(index + 1).ok();
        st.selection = slot.plan.selection;
        st.trigger_skip = slot.plan.trigger_skip;
        if external.is_cancelled() {
            st.status = StepStatus::Stopped;
            st.reason = Some("stopped before it started".into());
        } else if slot.plan.is_skipped() {
            st.status = StepStatus::Skipped;
            if slot.plan.omitted {
                st.reason = Some(
                    if ctx.opts.without.as_ref() == Some(&step.name) {
                        "left out by the override (without)"
                    } else {
                        "left out by the landed recipe"
                    }
                    .into(),
                );
            }
        } else if let Some(why) = &self.stop_rest {
            st.status = StepStatus::Skipped;
            st.reason = Some(why.clone());
        } else if let Some(why) = &slot.missing {
            // Not run rather than skipped: a pass of the other steps must not
            // hide it. Like a blocked tool, it stops none of them.
            st.status = StepStatus::NotRun;
            st.reason = Some(why.clone());
        } else if let Some(why) = self.after_failure_reason(index, ctx, policy) {
            st.status = StepStatus::NotRun;
            st.reason = Some(why);
        } else if slot.prepared.is_some() {
            return true;
        } else {
            let failed_dep = slot
                .deps
                .iter()
                .rev()
                .filter_map(|&dep| self.slots[dep].summary.as_ref())
                .find(|s| s.status != StepStatus::Pass);
            let spec = ctx.prepare(index, step, self.after(index));
            if child.is_cancelled() && !external.is_cancelled() {
                return false;
            }
            match (spec, failed_dep) {
                (Err(HostError::Unreachable(_)), _) => {
                    self.unreachable = true;
                    child.cancel();
                }
                (Err(HostError::Failed(why)), _) => {
                    st.status = StepStatus::NotRun;
                    st.reason = Some(why);
                    if !ctx.opts.keep_going || ctx.opts.gate {
                        self.stop_after(format!("{} did not run", step.name), child);
                    }
                }
                (Ok(_), Some(dep)) => {
                    st.status = StepStatus::Skipped;
                    st.reason = Some(format!("needs step {}, which did not pass", dep.name));
                }
                (Ok(spec), None) => match ctx.blocked(step, child) {
                    // A stop ends the probe: the step was stopped, not found unusable.
                    _ if external.is_cancelled() => {
                        st.status = StepStatus::Stopped;
                        st.reason = Some("stopped before it started".into());
                    }
                    _ if child.is_cancelled() => return false,
                    // Not run, and unlike a missing need it stops nothing (hgl-ai#1842).
                    Some(why) => {
                        st.status = StepStatus::NotRun;
                        st.reason = Some(why);
                    }
                    None => {
                        st.log = Some(ctx.log(step).display().to_string());
                        self.slots[index].prepared = Some((spec, st));
                        return true;
                    }
                },
            }
        }
        self.slots[index].summary = Some(st);
        false
    }

    fn dispatch(&mut self, index: usize, permit: Option<Permit>) -> Dispatch {
        let slot = &mut self.slots[index];
        let (mut spec, mut st) = slot.prepared.take().expect("prepared step");
        st.time_limit_secs = Some(spec.time.as_secs());
        if let Some(permit) = &permit {
            st.admission_wait_ms = Some(permit.waited.as_millis() as u64);
            let cmake = super::capacity::bound_jobs(permit.jobs, &mut spec.env);
            st.jobs = Some(permit.jobs);
            st.reserved_bytes = Some(permit.reserved);
            st.cmake_jobs = (cmake < permit.jobs).then_some(cmake);
            spec.mem_bytes = permit.session_limit(spec.mem_bytes);
            spec.track_profile = permit.track_profile;
            spec.slice = Some(permit.registration());
        }
        slot.summary = Some(st.clone());
        Dispatch {
            index,
            spec,
            st,
            permit,
        }
    }

    // A request can outlive its eligibility when a sibling backfills.
    // Keeping it in the pool would block every later build as soon as it
    // fits (or ages out), even though choose cannot dispatch it.
    fn withdraw_blocked(&self, client: &Client, index: usize, full: bool) {
        let group = self.slots[index].group();
        client.withdraw(|i| full || self.slots[i].group() == group);
    }

    fn choose(
        &mut self,
        ctx: &StepContext<'_>,
        external: &Cancel,
        child: &Cancel,
        admission: Option<(&BuildAdmission, &Client)>,
        running: usize,
        width: usize,
    ) -> Result<Dispatch, Idle> {
        if self.unreachable || running >= width {
            return Err(if running == 0 { Idle::Done } else { Idle::Wait });
        }
        // Snapshot the live failure policy once so readiness, barriers, and preparation
        // all follow the same decision.
        let policy = ctx.opts.after_failure.as_ref().map(FailureSource::get);
        if self.failed_step.is_some()
            && !self.stopped_by_failure
            && self.stop_rest.is_none()
            && policy.is_some_and(|p| p.mode == AfterFailure::Stop)
        {
            self.stopped_by_failure = true;
            child.cancel();
        }
        let active = self.slots.iter().filter(|s| {
            s.summary
                .as_ref()
                .is_some_and(|st| st.status == StepStatus::Running)
        });
        let mut groups = Vec::new();
        for slot in active {
            if admission.is_some() && !slot.step.parallel_safe {
                return Err(Idle::Wait);
            }
            groups.push(slot.group());
        }
        // Share this look's idle cores among distinct ready groups. Recompute
        // after each dispatch with the preceding grant already charged.
        let ready = self
            .slots
            .iter()
            .enumerate()
            .filter(|(i, s)| {
                s.summary.is_none()
                    && !s.plan.is_skipped()
                    && s.missing.is_none()
                    && self.after_failure_reason(*i, ctx, policy).is_none()
            })
            .take_while(|(_, s)| s.step.parallel_safe)
            .filter(|(_, s)| {
                s.deps.iter().all(|&dep| {
                    self.slots[dep]
                        .summary
                        .as_ref()
                        .is_some_and(|st| st.status == StepStatus::Pass)
                })
            })
            .filter(|(_, s)| !groups.contains(&s.group()))
            .map(|(_, s)| s.step)
            .collect::<Vec<_>>();
        let initial = ready
            .iter()
            .map(|s| s.cargo_group.as_deref().unwrap_or("default"))
            .collect::<std::collections::HashSet<_>>();
        let starting = initial.len().min(width - running).max(1);
        let mut blocked = false;
        let mut earlier_pending = false;
        for i in 0..self.slots.len() {
            let slot = &self.slots[i];
            if slot.summary.is_some() {
                continue;
            }
            let stopping = external.is_cancelled() || self.stop_rest.is_some();
            let leave_out = !stopping && self.after_failure_reason(i, ctx, policy).is_some();
            let step = slot.step;
            // An unaudited step is a barrier in both directions. Never pass
            // it just because it is waiting on a dependency or on memory.
            if admission.is_some() && !stopping && !leave_out && !slot.plan.is_skipped() {
                if !step.parallel_safe && (running > 0 || earlier_pending) {
                    break;
                }
                earlier_pending = true;
                if groups.contains(&slot.group()) {
                    continue;
                }
            }
            if !self.ready(i, stopping, leave_out) {
                continue;
            }
            if !self.prepare(i, ctx, external, child, policy) {
                if let Some((_, client)) = admission
                    && self.slots[i].prepared.take().is_some()
                    && let Some(st) = self.slots[i].summary.as_mut()
                {
                    st.admission_wait_ms = client.end_wait(i);
                }
                return Err(Idle::Retry);
            }
            let Some((_, client)) = admission else {
                return Ok(self.dispatch(i, None));
            };
            match client.admit_ready(i, &ctx.opts.measured_as, step, starting, &ready) {
                Ok(Some(permit)) => return Ok(self.dispatch(i, Some(permit))),
                Ok(None) => blocked = true,
                Err(HostError::Unreachable(reason)) => {
                    self.summary.reason = Some(reason);
                    self.unreachable = true;
                    child.cancel();
                    return Err(Idle::Retry);
                }
                Err(HostError::Failed(reason)) => {
                    let (_, mut st) = self.slots[i].prepared.take().unwrap();
                    st.admission_wait_ms = client.end_wait(i);
                    st.log = None;
                    st.status = StepStatus::NotRun;
                    st.reason = Some(reason);
                    self.slots[i].summary = Some(st);
                    if !ctx.opts.keep_going || ctx.opts.gate {
                        self.stop_after(format!("{} did not run", step.name), child);
                    }
                    return Err(Idle::Retry);
                }
            }
            // Width one preserves recipe order even when the host is full.
            if width == 1 || !step.parallel_safe {
                break;
            }
        }
        if blocked {
            return Err(Idle::Wait);
        }
        Err(if running == 0 { Idle::Done } else { Idle::Wait })
    }

    fn publish(&mut self, progress: &mut dyn FnMut(&Summary)) {
        self.stated = self.ended();
        self.snapshot();
        progress(&self.summary);
    }

    fn ended(&self) -> usize {
        let rows = self.slots.iter().filter_map(|slot| slot.summary.as_ref());
        rows.filter(|st| st.status != StepStatus::Running).count()
    }

    /// No start or end of a program states a row that ended without one.
    fn publish_unstarted(&mut self, progress: &mut dyn FnMut(&Summary)) {
        if !self.unreachable && self.ended() != self.stated {
            self.publish(progress);
        }
    }

    fn snapshot(&mut self) {
        self.summary.steps = self
            .slots
            .iter()
            .filter_map(|slot| slot.summary.clone())
            .collect();
        self.summary.wall_ms = self.started.elapsed().as_millis() as u64;
    }

    fn stop_after(&mut self, reason: String, cancel: &Cancel) {
        self.stop_rest.get_or_insert(reason);
        cancel.cancel();
    }

    fn finished(
        &mut self,
        index: usize,
        done: Completion,
        ctx: &StepContext<'_>,
        external: &Cancel,
        cancel: &Cancel,
    ) {
        let opts = ctx.opts;
        if let Some(policy) = &opts.admission {
            let run = &self.summary.id;
            policy.host.record(&opts.measured_as, run, &done.summary);
        }
        if opts.times == 1
            && let Some(times) = &opts.step_times
        {
            let mut times = times.lock().unwrap();
            times.record(&opts.time_scope, &self.summary.id, &done.summary);
        }
        let stop = done.stop_reason(opts);
        let mut st = done.summary;
        if let Some(reason) = opts.admission.as_ref().and_then(|a| a.host.fence.get()) {
            // A fence can race dispatch, including the pre-launch registration.
            self.summary.reason = Some(reason.clone());
            self.unreachable = true;
            cancel.cancel();
        } else if done.unreachable {
            self.unreachable = true;
            cancel.cancel();
        } else if let Some(reason) = stop {
            // A step that failed before the host ran out still fails the run.
            if reason == HOST_OOM && st.status == StepStatus::NotRun {
                self.summary.reason = Some(reason.clone());
            }
            self.stop_after(reason, cancel);
        } else if st.status == StepStatus::Fail
            && let Some(source) = &opts.after_failure
        {
            self.failed_step.get_or_insert_with(|| st.name.clone());
            if source.get().mode == AfterFailure::Stop
                || (cancel.is_cancelled() && !external.is_cancelled())
            {
                self.stopped_by_failure = true;
                cancel.cancel();
            }
        }
        (st.errors, st.warnings) = self.findings[index].add(&st.name, done.parsed);
        self.slots[index].summary = Some(st);
        Collect::fill_ordered(&self.findings, &mut self.summary);
    }
}

impl Completion {
    // Only a final worker outcome (after any retries) can stop its siblings.
    fn stop_reason(&self, opts: &super::Options) -> Option<String> {
        let st = &self.summary;
        if self.host_oom {
            Some(HOST_OOM.into())
        } else if opts.gate && st.status == StepStatus::Fail {
            Some("earlier failure".into())
        } else if opts.after_failure.is_some() && st.status == StepStatus::Fail {
            None
        } else if (!opts.keep_going || opts.gate) && st.status != StepStatus::Pass {
            Some(format!("{} did not pass", st.name))
        } else {
            None
        }
    }
}

struct Dispatch {
    index: usize,
    spec: StepSpec,
    st: StepSummary,
    permit: Option<Permit>,
}

enum Idle {
    Retry,
    Wait,
    Done,
}

enum WorkerEvent {
    Retrying,
    Finished(usize, std::thread::Result<Box<Completion>>, Option<Permit>),
}

#[derive(Default)]
struct Closing {
    stop_all: bool,
    failed: bool,
}

// A panicking progress callback or worker must also release siblings waiting on cancellation
// before the enclosing scope joins them.
struct CancelOnUnwind<'a>(&'a Cancel);

impl Drop for CancelOnUnwind<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.cancel();
        }
    }
}

pub(super) fn run(
    ctx: &StepContext<'_>,
    plan: Vec<(&Step, StepPlan)>,
    absent: HashMap<&str, String>,
    summary: Summary,
    external: &Cancel,
    progress: &mut dyn FnMut(&Summary),
    width: usize,
) -> Driven {
    assert!(width > 0);
    let mut state = Schedule::new(plan, absent, summary, ctx.started);
    let child = Cancel::default();
    let forward = child.clone();
    let _hook = external.hook(move || forward.cancel());
    // What the plan leaves out is settled before the first step, so that no
    // progress counts it as work that remains.
    for index in 0..state.slots.len() {
        if state.slots[index].plan.is_skipped() {
            state.prepare(index, ctx, external, &child, None);
        }
    }
    state.stated = state.ended();
    // Serialize the launch decision with delivery of a stopping completion.
    // Neither preparation nor a potentially blocking progress callback holds this lock.
    let closing = &Mutex::new(Closing::default());
    std::thread::scope(|scope| {
        let _on_unwind = CancelOnUnwind(&child);
        let child = &child;
        // None wakes a capacity/cancellation waiter.
        let (tx, rx) = mpsc::channel::<Option<WorkerEvent>>();
        let wake = || {
            let tx = tx.clone();
            move || {
                let _ = tx.send(None);
            }
        };
        let client = ctx.opts.admission.as_ref().map(|a| a.client(wake()));
        let _on_stop = external.hook(wake());
        let admission = ctx.opts.admission.as_ref().zip(client.as_ref());
        let shared = ctx.opts.admission.as_ref().is_some_and(|a| a.host.shared());
        let poll = || {
            let policy = ctx.opts.admission.as_ref();
            policy.map_or_else(Default::default, |a| a.host.poll())
        };
        let width = admission.map_or(width, |(policy, _)| policy.width());
        let mut running = 0;
        loop {
            let (work, event) = match rx.try_recv() {
                Ok(event) => (None, event),
                Err(_) => {
                    let chosen = state.choose(ctx, external, child, admission, running, width);
                    // Once for all the rows since the last start, before a wait or the end.
                    if matches!(chosen, Err(Idle::Wait | Idle::Done)) {
                        state.publish_unstarted(progress);
                    }
                    match chosen {
                        Ok(work) => (Some(work), None),
                        Err(Idle::Retry) => continue,
                        Err(Idle::Done) => break,
                        // Another builder process's release wakes nobody here: a shared
                        // pool looks again each `step_poll_ms` (hgl-ai#1530).
                        Err(Idle::Wait) if shared => match rx.recv_timeout(poll()) {
                            Ok(event) => (None, event),
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                if let Some((policy, _)) = admission {
                                    policy.host.retry_waiter();
                                    if running > 0 {
                                        policy.host.refresh_capacity();
                                    }
                                }
                                (None, None)
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => {
                                unreachable!("this thread holds a sender")
                            }
                        },
                        Err(Idle::Wait) => (
                            None,
                            rx.recv()
                                .expect("a worker, pool or cancellation wakes the build"),
                        ),
                    }
                }
            };
            if let Some(event) = event {
                // A retry publishes progress while retaining its slot and permit.
                if let WorkerEvent::Finished(index, result, permit) = event {
                    running -= 1;
                    let done = result.unwrap_or_else(|panic| resume_unwind(panic));
                    state.finished(index, *done, ctx, external, child);
                    drop(permit);
                }
                if !state.unreachable {
                    state.publish(progress);
                }
            }
            let Some(Dispatch {
                index,
                spec,
                mut st,
                permit,
            }) = work
            else {
                continue;
            };
            if let Some((_, client)) = admission {
                state.withdraw_blocked(client, index, running + 1 == width);
            }
            let step = state.slots[index].step;
            let skip = |guard: &Closing| {
                let policy = ctx.opts.after_failure.as_ref().map(FailureSource::get);
                guard.stop_all
                    || (guard.failed
                        && policy.is_some_and(|p| !ctx.opts.runs_after_failure(&step.name, p)))
            };
            if !skip(&closing.lock().unwrap()) {
                state.publish(progress);
            }
            let guard = closing.lock().unwrap();
            if skip(&guard) {
                // Let the queued completion choose the skip or not-run reason. The
                // grant already consumed the pool's record of this wait.
                state.slots[index].unlaunched_wait_ms = st.admission_wait_ms;
                state.slots[index].summary = None;
                continue;
            }
            if external.is_cancelled() {
                st.status = StepStatus::Stopped;
                st.reason = Some("stopped before it started".into());
                state.slots[index].summary = Some(st);
                continue;
            }

            // A shared pool of width one also needs the coordinator's ledger
            // wakes while its one worker runs. Width still limits dispatch.
            if width == 1 && !shared {
                drop(guard);
                let done = ctx.execute(step, spec, st, child, || state.publish(progress));
                state.finished(index, done, ctx, external, child);
                drop(permit);
                if !state.unreachable {
                    state.publish(progress);
                }
            } else {
                let tx = tx.clone();
                scope.spawn(move || {
                    let done = catch_unwind(AssertUnwindSafe(|| {
                        ctx.execute(step, spec, st, child, || {
                            let _ = tx.send(Some(WorkerEvent::Retrying));
                        })
                    }));
                    // Only reuse this worker's capacity after the coordinator
                    // has observed its verdict, including any fail-fast stop.
                    let failed = done
                        .as_ref()
                        .is_ok_and(|d| d.summary.status == StepStatus::Fail);
                    let stop_failure = done.as_ref().is_ok_and(|d| {
                        d.summary.status == StepStatus::Fail
                            && ctx
                                .opts
                                .after_failure
                                .as_ref()
                                .is_some_and(|s| s.get().mode == AfterFailure::Stop)
                    });
                    let stop = done
                        .as_ref()
                        .map_or(true, |d| d.unreachable || d.stop_reason(ctx.opts).is_some())
                        || stop_failure;
                    let hooks = {
                        let mut guard = closing.lock().unwrap();
                        guard.stop_all |= stop;
                        guard.failed |= failed;
                        let hooks = stop.then(|| child.begin_cancel());
                        let _ = tx.send(Some(WorkerEvent::Finished(
                            index,
                            done.map(Box::new),
                            permit,
                        )));
                        hooks
                    };
                    if let Some(run) = hooks {
                        run();
                    }
                });
                running += 1;
            }
        }
    });
    state.snapshot();
    if !state.unreachable {
        state.summary.status = if state.summary.reason.as_deref() == Some(HOST_OOM) {
            BuildStatus::NotRun
        } else {
            overall(&state.summary.steps)
        };
        state.summary.ended_at = Some(utc_now_stamp());
    }
    Driven {
        summary: state.summary,
        unreachable: state.unreachable,
    }
}
