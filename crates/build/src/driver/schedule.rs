//! The coordinator owns progress and cancellation. Workers own one log and its artifacts.
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::mpsc;
use std::time::Instant;

use hgl_ai_proto::build::{StepStatus, StepSummary, Summary};
use hgl_ai_proto::utc_now_stamp;

use super::Driven;
use super::admission::{BuildAdmission, Client, Permit};
use super::step::{Completion, StepContext};
use crate::exec::{Cancel, HostError, StepSpec};

/// How often a build waiting on a step pool shared with another builder process looks
/// again for the bytes that process released.
const LEDGER_POLL: std::time::Duration = std::time::Duration::from_secs(1);
use crate::recipe::{Need, Step};
use crate::selection::StepPlan;
use crate::summary::{Collect, overall};

struct Slot<'a> {
    step: &'a Step,
    plan: StepPlan,
    deps: Vec<usize>,
    summary: Option<StepSummary>,
    prepared: Option<(StepSpec, StepSummary)>,
    waiting: Option<Instant>,
}

struct Schedule<'a> {
    slots: Vec<Slot<'a>>,
    findings: Vec<Collect>,
    summary: Summary,
    started: Instant,
    stop_rest: Option<String>,
    unreachable: bool,
}

impl<'a> Schedule<'a> {
    fn new(plan: Vec<(&'a Step, StepPlan)>, summary: Summary, started: Instant) -> Self {
        // Recipe validation puts prerequisites first. An explicit --steps plan
        // can omit one, in which case it imposes no dependency on this run.
        let mut indices = HashMap::new();
        let findings = (0..plan.len()).map(|_| Collect::default()).collect();
        let slots = plan
            .into_iter()
            .enumerate()
            .map(|(index, (step, plan))| {
                let deps = step
                    .needs()
                    .into_iter()
                    .filter_map(|need| match need {
                        Need::Step(dep) => indices.get(dep.as_str()).copied(),
                        _ => None,
                    })
                    .collect();
                indices.insert(step.name.as_str(), index);
                Slot {
                    step,
                    plan,
                    deps,
                    summary: None,
                    prepared: None,
                    waiting: None,
                }
            })
            .collect();
        Self {
            slots,
            findings,
            summary,
            started,
            stop_rest: None,
            unreachable: false,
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
        st.index = u32::try_from(index + 1).ok();
        st.selection = slot.plan.selection;
        st.trigger_skip = slot.plan.trigger_skip;
        if external.is_cancelled() {
            st.status = StepStatus::Stopped;
            st.reason = Some("stopped before it started".into());
        } else if slot.plan.is_skipped() {
            st.status = StepStatus::Skipped;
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
            match (ctx.prepare(index, step), failed_dep) {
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
        st.admission_wait_ms = self.slots[index]
            .waiting
            .map(|start| start.elapsed().as_millis() as u64);
        self.slots[index].summary = Some(st);
        false
    }

    fn dispatch(&mut self, index: usize, permit: Option<Permit>) -> Dispatch {
        let slot = &mut self.slots[index];
        let (mut spec, mut st) = slot.prepared.take().expect("prepared step");
        if let Some(permit) = &permit {
            st.admission_wait_ms = slot.waiting.map(|start| start.elapsed().as_millis() as u64);
            permit.free.bound_jobs(slot.step, &mut spec.env);
            spec.slice = permit.slice.clone();
        }
        slot.summary = Some(st.clone());
        Dispatch {
            index,
            spec,
            st,
            permit,
        }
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
        if self.unreachable || running == width {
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
            groups.push(slot.step.cargo_group.as_deref().unwrap_or("default"));
        }
        let mut blocked = None;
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
                if groups.contains(&step.cargo_group.as_deref().unwrap_or("default")) {
                    continue;
                }
            }
            if !self.ready(i, stopping) {
                continue;
            }
            if !self.prepare(i, ctx, external, child) {
                return Err(Idle::Retry);
            }
            let Some((policy, client)) = admission else {
                return Ok(self.dispatch(i, None));
            };
            // Darwin has no MemAvailable or cgroup RSS. Keep the entire
            // kill limit reserved through the last profile sweep.
            let bytes = if policy.host.profiles
                || (cfg!(target_os = "macos") && !policy.host.allows_slices)
            {
                step.memcap_bytes().max(step.job_bytes())
            } else {
                step.job_bytes()
            };
            if bytes > policy.host.total {
                let (_, mut st) = self.slots[i].prepared.take().unwrap();
                st.log = None;
                st.status = StepStatus::NotRun;
                st.reason = Some(format!(
                    "requests {} bytes, host step budget is {} bytes",
                    bytes, policy.host.total
                ));
                self.slots[i].summary = Some(st);
                if !ctx.opts.keep_going || ctx.opts.gate {
                    self.stop_after(format!("{} did not run", step.name), child);
                }
                return Err(Idle::Retry);
            }
            self.slots[i].waiting.get_or_insert_with(Instant::now);
            let shares = if policy.host.profiles && step.parallel_safe {
                let mut pending = groups.clone();
                for (j, s) in self.slots.iter().enumerate().skip(i) {
                    if s.summary.is_some() || s.plan.is_skipped() {
                        continue;
                    }
                    if !s.step.parallel_safe || pending.len() == width {
                        break;
                    }
                    let group = s.step.cargo_group.as_deref().unwrap_or("default");
                    if self.ready(j, false) && !pending.contains(&group) {
                        pending.push(group);
                    }
                }
                pending.len().saturating_sub(groups.len()).max(1)
            } else {
                1
            };
            if let Some(permit) = client.take_step(bytes, false, shares) {
                return Ok(self.dispatch(i, Some(permit)));
            }
            blocked.get_or_insert((i, bytes, shares));
            // Width one preserves recipe order even when the host is full.
            if width == 1 || !step.parallel_safe {
                break;
            }
        }
        if let Some((index, bytes, shares)) = blocked {
            if running == 0
                && let Some(permit) = admission.unwrap().1.take_step(bytes, true, shares)
            {
                return Ok(self.dispatch(index, Some(permit)));
            }
            return Err(Idle::Wait);
        }
        Err(if running == 0 { Idle::Done } else { Idle::Wait })
    }

    fn publish(&mut self, progress: &mut dyn FnMut(&Summary)) {
        self.snapshot();
        progress(&self.summary);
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

    fn finished(&mut self, index: usize, done: Completion, opts: &super::Options, cancel: &Cancel) {
        let mut st = done.summary;
        if done.unreachable {
            self.unreachable = true;
            cancel.cancel();
        } else if opts.gate && st.status == StepStatus::Fail {
            self.stop_after("earlier failure".into(), cancel);
        } else if (!opts.keep_going || opts.gate) && st.status != StepStatus::Pass {
            self.stop_after(format!("{} did not pass", st.name), cancel);
        }
        (st.errors, st.warnings) = self.findings[index].add(&st.name, done.parsed);
        self.slots[index].summary = Some(st);
        Collect::fill_ordered(&self.findings, &mut self.summary);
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
    let child = Cancel::default();
    let forward = child.clone();
    let _hook = external.hook(move || forward.cancel());
    std::thread::scope(|scope| {
        let _on_unwind = CancelOnUnwind(&child);
        let child = &child;
        // None wakes a capacity/cancellation waiter, Some carries a reaped worker.
        let (tx, rx) =
            mpsc::channel::<Option<(usize, std::thread::Result<Completion>, Option<Permit>)>>();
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
        let mut running = 0;
        loop {
            let (work, event) = match rx.try_recv() {
                Ok(event) => (None, event),
                Err(_) => match state.choose(ctx, external, child, admission, running, width) {
                    Ok(work) => (Some(work), None),
                    Err(Idle::Retry) => continue,
                    Err(Idle::Done) => break,
                    // Another builder process's release wakes nobody here: a shared
                    // pool looks again each second (hgl-ai#1530).
                    Err(Idle::Wait) if shared => match rx.recv_timeout(LEDGER_POLL) {
                        Ok(event) => (None, event),
                        Err(mpsc::RecvTimeoutError::Timeout) => (None, None),
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            unreachable!("this thread holds a sender")
                        }
                    },
                    Err(Idle::Wait) => (
                        None,
                        rx.recv()
                            .expect("a worker, pool or cancellation wakes the build"),
                    ),
                },
            };
            if let Some((index, result, permit)) = event {
                running -= 1;
                let done = result.unwrap_or_else(|panic| resume_unwind(panic));
                state.finished(index, done, ctx.opts, child);
                drop(permit);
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
            state.publish(progress);
            // Progress may block for wake, or request an external stop.
            if external.is_cancelled() {
                st.status = StepStatus::Stopped;
                st.reason = Some("stopped before it started".into());
                state.slots[index].summary = Some(st);
                continue;
            }

            let step = state.slots[index].step;
            if width == 1 {
                let done = ctx.execute(step, spec, st, child);
                drop(permit);
                state.finished(index, done, ctx.opts, child);
                if !state.unreachable {
                    state.publish(progress);
                }
            } else {
                let tx = tx.clone();
                scope.spawn(move || {
                    let done =
                        catch_unwind(AssertUnwindSafe(|| ctx.execute(step, spec, st, child)));
                    // Only reuse this worker's capacity after the coordinator
                    // has observed its verdict, including any fail-fast stop.
                    let _ = tx.send(Some((index, done, permit)));
                });
                running += 1;
            }
        }
    });
    state.snapshot();
    if !state.unreachable {
        state.summary.status = overall(&state.summary.steps);
        state.summary.ended_at = Some(utc_now_stamp());
    }
    Driven {
        summary: state.summary,
        unreachable: state.unreachable,
    }
}
