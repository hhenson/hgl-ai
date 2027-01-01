//! The coordinator owns progress and cancellation. Workers own one log and its artifacts.
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Mutex, mpsc};
use std::time::Instant;

use crate::build::{AdmissionWait, BuildStatus, HOST_OOM, StepStatus, StepSummary, Summary};
use crate::utc_now_stamp;

use super::Driven;
use super::admission::{Admission, BuildAdmission, Client, Permit};
use super::figures::Rules;
use super::step::{Completion, StepContext};
use crate::exec::{Cancel, HostError, StepSpec};
use crate::recipe::{Need, ParserKind, Step};
use crate::render::waiting;
use crate::selection::StepPlan;
use crate::summary::{Collect, overall};

struct Slot<'a> {
    step: &'a Step,
    plan: StepPlan,
    deps: Vec<usize>,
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
    stopped_after_failure: bool,
    unreachable: bool,
    /// What the last look found its first step waiting for at the step pool.
    waiting: Option<AdmissionWait>,
}

impl<'a> Schedule<'a> {
    fn new(plan: Vec<(&'a Step, StepPlan)>, summary: Summary, started: Instant) -> Self {
        // Recipe validation puts prerequisites first. An explicit --steps plan
        // can omit one, in which case it imposes no dependency on this run.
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
                // Omission bypasses this step, never its prerequisites.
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
            stopped_after_failure: false,
            unreachable: false,
            waiting: None,
        }
    }

    fn ready(&self, index: usize, stopping: bool) -> bool {
        let slot = &self.slots[index];
        slot.summary.is_none()
            && (stopping
                || slot.plan.is_skipped()
                || slot.deps.iter().all(|&dep| {
                    self.slots[dep]
                        .summary
                        .as_ref()
                        .is_some_and(|st| st.status != StepStatus::Running)
                }))
    }

    fn retain_passes(&mut self, prior: &[StepSummary]) {
        if prior.is_empty() {
            return;
        }
        let mut needed = vec![false; self.slots.len()];
        let mut later_executes = false;
        let mut later_barrier_executes = false;
        for (index, slot) in self.slots.iter_mut().enumerate().rev() {
            if slot.plan.is_skipped() {
                continue;
            }
            // Packing needs fresh artifact files and executable Cargo outputs.
            // Executing steps need fresh outputs from prerequisites and earlier
            // steps ordered before them by an unaudited barrier.
            let position = u32::try_from(index + 1).ok();
            if !needed[index]
                && !later_barrier_executes
                && (slot.step.parallel_safe || !later_executes)
                && slot.step.artifacts.is_empty()
                && slot.step.name != "pack"
                && let Some(pass) = prior.iter().find(|pass| {
                    pass.status == StepStatus::Pass
                        && pass.name == slot.step.name
                        && pass.index.is_none_or(|_| pass.index == position)
                        && pass.selection == slot.plan.selection
                        && (slot.step.parser != ParserKind::Cargo || pass.cargo_pack_empty)
                        && pass.test_counts.map_or_else(
                            || {
                                matches!(
                                    slot.step.parser,
                                    ParserKind::Lines
                                        | ParserKind::Gcc
                                        | ParserKind::Clang
                                        | ParserKind::Msvc
                                )
                            },
                            |counts| counts[1] == 0,
                        )
                })
            {
                let mut pass = pass.clone();
                pass.index = position;
                self.findings[index].retain_tests(pass.test_counts.unwrap_or_default());
                slot.summary = Some(pass);
            } else {
                later_executes = true;
                later_barrier_executes |= !slot.step.parallel_safe;
                for &dep in &slot.deps {
                    needed[dep] = true;
                }
            }
        }
        Collect::fill_ordered(&self.findings, &mut self.summary);
    }

    /// Record an immediate outcome or prepare a command. A missing static
    /// need keeps its original NotRun precedence over a non-passing prerequisite.
    fn prepare(
        &mut self,
        index: usize,
        ctx: &StepContext<'_>,
        external: &Cancel,
        child: &Cancel,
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
            st.left_for = slot.plan.left_for;
            if slot.plan.omitted {
                st.reason = Some(
                    if ctx.opts.without.as_ref() == Some(&step.name) {
                        "left out by the override (without)"
                    } else {
                        "left out by the landed recipe"
                    }
                    .into(),
                );
            } else if slot.plan.unbased {
                st.reason = Some(
                    if ctx.opts.implicit_iteration() {
                        "iteration build has no comparison base"
                    } else {
                        "build has no comparison base"
                    }
                    .into(),
                );
            }
        } else if let Some(why) = &self.stop_rest {
            st.status = StepStatus::Skipped;
            st.reason = Some(why.clone());
        } else if slot.prepared.is_some() {
            return true;
        } else {
            let failed_dep = slot
                .deps
                .iter()
                .rev()
                .filter_map(|&dep| self.slots[dep].summary.as_ref())
                .find(|s| s.status != StepStatus::Pass);
            let spec = ctx.prepare(index, step);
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
                        st.changed_paths = ctx.changed.get(&index).map(|offer| offer.count);
                        self.slots[index].prepared = Some((spec, st));
                        return true;
                    }
                },
            }
        }
        self.slots[index].summary = Some(st);
        false
    }

    fn report_waits(&mut self, waits: &[(usize, super::admission::Blocked)], client: &Client) {
        if let Some((&(index, first), rest)) = waits.split_first() {
            let mut wait = first.report(&self.slots[index].step.name);
            wait.held_jobs = client.holders();
            wait.other_jobs = rest
                .iter()
                .filter_map(|(j, why)| Some((self.slots[*j].step.name.clone(), why.jobs?)))
                .collect();
            self.waiting = Some(wait);
        }
    }

    fn dispatch(&mut self, index: usize, permit: Option<Permit>) -> Dispatch {
        let slot = &mut self.slots[index];
        let (mut spec, mut st) = slot.prepared.take().expect("prepared step");
        st.time_limit_secs = Some(spec.time.as_secs());
        if let Some(permit) = &permit {
            st.admission_wait_ms = Some(permit.waited.as_millis() as u64);
            let cmake = crate::step_width::bound_jobs(permit.jobs, &mut spec.env);
            st.jobs = Some(permit.jobs);
            st.reserved_bytes = Some(permit.reserved);
            st.cmake_jobs = (cmake < permit.jobs).then_some(cmake);
            spec.mem_bytes = permit.session_limit(spec.mem_bytes);
            spec.track_profile = permit.track_profile;
            spec.slice = Some(permit.registration());
        } else {
            st.jobs = slot
                .step
                .jobs
                .or(slot.step.min_jobs)
                .map(|jobs| jobs as usize);
            st.cmake_jobs = super::capacity::unpooled(slot.step, &mut spec.env);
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
        self.waiting = None;
        if self.unreachable || running >= width {
            if let Some((_, client)) = admission {
                client.withdraw_all();
            }
            return Err(if running == 0 { Idle::Done } else { Idle::Wait });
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
        let mut blocked = false;
        let mut waits: Vec<(usize, super::admission::Blocked)> = Vec::new();
        let mut earlier_pending = false;
        for i in 0..self.slots.len() {
            let slot = &self.slots[i];
            if slot.summary.is_some() {
                continue;
            }
            let stopping = external.is_cancelled() || self.stop_rest.is_some();
            let step = slot.step;
            // An unaudited step is a barrier in both directions. Never pass
            // it just because it is waiting on a dependency or on memory.
            if admission.is_some() && !stopping && !slot.plan.is_skipped() {
                if !step.parallel_safe && (running > 0 || earlier_pending) {
                    break;
                }
                earlier_pending = true;
                if groups.contains(&slot.group()) {
                    continue;
                }
            }
            if !self.ready(i, stopping) {
                continue;
            }
            if !self.prepare(i, ctx, external, child) {
                if let Some((_, client)) = admission
                    && self.slots[i].prepared.is_some()
                    && let Some(st) = self.slots[i].summary.as_mut()
                {
                    st.admission_wait_ms = client.end_wait(i);
                }
                return Err(Idle::Retry);
            }
            let Some((policy, client)) = admission else {
                return Ok(self.dispatch(i, None));
            };
            match client.admit_ready(i, &ctx.opts.measured_as, step, width) {
                Ok(Admission::Start(permit)) => {
                    // The start's snapshot shows an earlier step that waits on (hgl-ai#3247).
                    if running + 1 < width {
                        let group = self.slots[i].group();
                        waits.retain(|(j, _)| self.slots[*j].group() != group);
                        self.report_waits(&waits, client);
                    }
                    self.wait_changed(&policy.host.rules());
                    return Ok(self.dispatch(i, Some(permit)));
                }
                Ok(Admission::Retry) => return Err(Idle::Retry),
                Ok(Admission::Wait) => {
                    blocked = true;
                    if let Some(why) = client.blocked() {
                        waits.push((i, why));
                    }
                }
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
        if let Some((_, client)) = admission {
            self.report_waits(&waits, client);
        }
        Err(if blocked || running > 0 {
            Idle::Wait
        } else {
            Idle::Done
        })
    }

    fn publish(&mut self, progress: &mut dyn FnMut(&Summary)) {
        self.snapshot();
        progress(&self.summary);
    }

    /// Take the wait of the last look into the summary, if it differs enough from the one
    /// shown there ([`Rules::wait_moved`]).
    fn wait_changed(&mut self, rules: &Rules) -> bool {
        let changed = rules.wait_moved(self.waiting.as_ref(), self.summary.admission.as_ref());
        if changed {
            self.summary.admission = self.waiting.clone();
            if let Some(wait) = &self.waiting {
                tracing::info!(build = %self.summary.id, "{}", waiting(wait));
            }
        }
        changed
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

    fn finished(&mut self, index: usize, done: Completion, ctx: &StepContext<'_>, cancel: &Cancel) {
        let opts = ctx.opts;
        if let Some(policy) = &opts.admission {
            policy
                .host
                .record(&opts.measured_as, &self.summary.id, &done.summary);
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
            if reason == HOST_OOM {
                self.summary.reason = Some(reason.clone());
            }
            if self.stop_rest.is_none() {
                // Record why siblings stopped. A time limit on the failed step
                // still makes the result retryable in its own right.
                self.stopped_after_failure = st.status == StepStatus::Fail;
            }
            if st.status == StepStatus::Stopped
                && self.stopped_after_failure
                && !ctx.build_stop.is_cancelled()
            {
                st.reason = Some(crate::build::FAIL_FAST_STOP.into());
            }
            self.stop_after(reason, cancel);
        }
        (st.errors, st.warnings) = self.findings[index].add(&st.name, done.parsed);
        if st.status == StepStatus::Pass {
            st.test_counts = Some(self.findings[index].test_counts());
        }
        self.slots[index].summary = Some(st);
        Collect::fill_ordered(&self.findings, &mut self.summary);
    }
}

impl Completion {
    // Only a final worker outcome (after any retries) can stop its siblings.
    fn stop_reason(&self, opts: &super::Options) -> Option<String> {
        let st = &self.summary;
        if st.status == StepStatus::NotRun && st.reason.as_deref() == Some(HOST_OOM) {
            Some(HOST_OOM.into())
        } else if opts.gate && st.status == StepStatus::Fail {
            Some("earlier failure".into())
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
    summary: Summary,
    started: Instant,
    external: &Cancel,
    progress: &mut dyn FnMut(&Summary),
    width: usize,
) -> Driven {
    assert!(width > 0);
    let mut state = Schedule::new(plan, summary, started);
    state.retain_passes(&ctx.opts.prior_passes);
    let child = Cancel::default();
    let forward = child.clone();
    let _hook = external.hook(move || forward.cancel());
    // Serialize the launch decision with delivery of a stopping completion.
    // Neither preparation nor a potentially blocking progress callback holds this lock.
    let closing = &Mutex::new(false);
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
        let client = ctx
            .opts
            .admission
            .as_ref()
            .map(|a| a.client(wake()).for_run(&state.summary.id));
        let _on_stop = external.hook(wake());
        let admission = ctx.opts.admission.as_ref().zip(client.as_ref());
        let shared = ctx.opts.admission.as_ref().is_some_and(|a| a.host.shared());
        let poll_ledger = ctx
            .opts
            .admission
            .as_ref()
            .is_some_and(|a| a.host.polls_ledger());
        let poll = || {
            let rules = ctx.opts.admission.as_ref().map(|a| a.host.rules());
            rules.map_or(std::time::Duration::from_secs(1), |r| r.poll)
        };
        let mut running = 0;
        loop {
            let width = admission.map_or(width, |(policy, _)| policy.width());
            let (work, event) = match rx.try_recv() {
                Ok(event) => (None, event),
                Err(_) => match state.choose(ctx, external, child, admission, running, width) {
                    Ok(work) => (Some(work), None),
                    Err(Idle::Retry) => continue,
                    Err(Idle::Done) => break,
                    // Show what holds the next step before waiting (hgl-ai#2904).
                    Err(Idle::Wait) => {
                        if admission.is_some_and(|(p, _)| state.wait_changed(&p.host.rules()))
                            && !state.unreachable
                        {
                            state.publish(progress);
                        }
                        // Progress writes and running siblings still use the budget.
                        let _idle = crate::service::suspend_budget();
                        #[cfg(test)]
                        if running == 0
                            && let Some((policy, _)) = admission
                        {
                            policy.host.idle.notify_one();
                        }
                        // Another builder process's release wakes nobody here: a shared
                        // pool looks again each `step_poll_ms` (hgl-ai#1530).
                        let event = if poll_ledger {
                            match rx.recv_timeout(poll()) {
                                Ok(event) => event,
                                Err(mpsc::RecvTimeoutError::Timeout) => {
                                    drop(_idle);
                                    if let Some((policy, _)) = admission {
                                        policy.host.retry_waiter();
                                    }
                                    None
                                }
                                Err(mpsc::RecvTimeoutError::Disconnected) => {
                                    unreachable!("this thread holds a sender")
                                }
                            }
                        } else {
                            rx.recv()
                                .expect("a worker, pool or cancellation wakes the build")
                        };
                        (None, event)
                    }
                },
            };
            if let Some(event) = event {
                // A retry publishes progress while retaining its slot and permit.
                if let WorkerEvent::Finished(index, result, permit) = event {
                    running -= 1;
                    crate::service::running_steps(running);
                    let done = result.unwrap_or_else(|panic| resume_unwind(panic));
                    state.finished(index, *done, ctx, child);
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
            if !*closing.lock().unwrap() {
                state.publish(progress);
            }
            let guard = closing.lock().unwrap();
            if *guard {
                // Let the queued completion choose the skip reason. The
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

            let step = state.slots[index].step;
            // A serial shared pool also needs the coordinator's ledger
            // wakes while its one worker runs. Width still limits dispatch.
            if width == 1 && !shared {
                drop(guard);
                let done = ctx.execute(step, spec, st, child, || state.publish(progress));
                state.finished(index, done, ctx, child);
                drop(permit);
                if !state.unreachable {
                    state.publish(progress);
                }
            } else {
                let tx = tx.clone();
                let stop = crate::exec::build_stop();
                scope.spawn(move || {
                    let done = catch_unwind(AssertUnwindSafe(|| {
                        crate::exec::BUILD_STOP.sync_scope(stop, || {
                            ctx.execute(step, spec, st, child, || {
                                let _ = tx.send(Some(WorkerEvent::Retrying));
                            })
                        })
                    }));
                    // Only reuse this worker's capacity after the coordinator
                    // has observed its verdict, including any fail-fast stop.
                    let stop = done
                        .as_ref()
                        .map_or(true, |d| d.unreachable || d.stop_reason(ctx.opts).is_some());
                    let hooks = {
                        let mut guard = closing.lock().unwrap();
                        *guard |= stop;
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
                crate::service::running_steps(running);
            }
        }
    });
    state.snapshot();
    state.summary.admission = None;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::AdmissionWait;

    #[test]
    fn a_waits_report_changes_with_the_size_of_the_pool() {
        let summary: Summary = serde_json::from_value(serde_json::json!({
            "v":1, "id":"20261222-100000-aaaaaa", "host":"h", "repo":"demo",
            "platform":"linux", "executor":"local", "status":"running",
            "started_at":"20261222T100000Z", "log_dir":"", "steps":[]
        }))
        .unwrap();
        let mut state = Schedule::new(Vec::new(), summary, Instant::now());
        let mut rules = Rules::of(64 << 30);
        let look = |state: &mut Schedule<'_>, rules: &Rules, pool: u64, charged| {
            state.waiting = Some(AdmissionWait {
                other_jobs: Default::default(),
                held_jobs: Default::default(),
                step: "large".into(),
                reason: crate::build::AdmissionBlock::MemoryPool,
                request_bytes: 32 << 30,
                ahead_bytes: None,
                pool_bytes: pool << 30,
                charged_bytes: Some(charged),
                resident_bytes: None,
                unread_steps: 0,
                available_bytes: None,
                jobs: None,
            });
            state.wait_changed(rules)
        };
        const G: u64 = 1 << 30;
        for (gib, changed) in [(40, true), (40, false), (36, true)] {
            assert_eq!(look(&mut state, &rules, gib, 16 * G), changed, "{gib}");
        }
        assert_eq!(
            state.summary.admission.as_ref().unwrap().pool_bytes,
            36 << 30
        );
        // hgl-ai#3240: how far the other figures move first is a setting, and the next
        // look has it.
        assert!(!look(&mut state, &rules, 36, 19 * G));
        rules.report_bytes = 3 * G;
        assert!(look(&mut state, &rules, 36, 19 * G));
        // With 0 each move counts, and a look at which nothing moved writes nothing.
        rules.report_bytes = 0;
        assert!(!look(&mut state, &rules, 36, 19 * G));
        assert!(look(&mut state, &rules, 36, 19 * G + 1));
        assert!(!look(&mut state, &rules, 36, 19 * G + 1));
    }
}
