//! The coordinator owns progress and cancellation. Workers own one log and its artifacts.
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::mpsc;
use std::time::Instant;

use hgl_ai_proto::build::{StepStatus, StepSummary, Summary};
use hgl_ai_proto::utc_now_stamp;

use super::Driven;
use super::step::{Completion, StepContext};
use crate::exec::{Cancel, HostError, StepSpec};
use crate::recipe::{Need, Step};
use crate::selection::StepPlan;
use crate::summary::{Collect, overall};

struct Slot<'a> {
    step: &'a Step,
    plan: StepPlan,
    deps: Vec<usize>,
    summary: Option<StepSummary>,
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

    fn next(&self, stopping: bool) -> Option<usize> {
        self.slots.iter().position(|slot| {
            slot.summary.is_none()
                && (stopping
                    || slot.plan.is_skipped()
                    || slot.deps.iter().all(|&idx| {
                        self.slots[idx]
                            .summary
                            .as_ref()
                            .is_some_and(|st| st.status != StepStatus::Running)
                    }))
        })
    }

    /// Record an immediate outcome or prepare a command. A missing static
    /// need keeps its original NotRun precedence over a non-passing prerequisite.
    fn prepare(
        &mut self,
        index: usize,
        ctx: &StepContext<'_>,
        external: &Cancel,
        child: &Cancel,
    ) -> Option<(StepSpec, StepSummary)> {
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
        } else {
            let failed_dep = slot
                .deps
                .iter()
                .rev()
                .filter_map(|&dep| self.slots[dep].summary.as_ref())
                .find(|s| s.status != StepStatus::Pass);
            match (ctx.prepare(step), failed_dep) {
                (Err(HostError::Unreachable(_)), _) => {
                    self.unreachable = true;
                    child.cancel();
                }
                (Err(HostError::Failed(why)), _) => {
                    st.status = StepStatus::NotRun;
                    st.reason = Some(why);
                    if !ctx.opts.keep_going {
                        self.stop_after(format!("{} did not run", step.name), child);
                    }
                }
                (Ok(_), Some(dep)) => {
                    st.status = StepStatus::Skipped;
                    st.reason = Some(format!("needs step {}, which did not pass", dep.name));
                }
                (Ok(spec), None) => {
                    st.log = Some(ctx.log(step).display().to_string());
                    self.slots[index].summary = Some(st.clone());
                    return Some((spec, st));
                }
            }
        }
        self.slots[index].summary = Some(st);
        None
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

    fn finished(&mut self, index: usize, done: Completion, keep_going: bool, cancel: &Cancel) {
        let mut st = done.summary;
        if done.unreachable {
            self.unreachable = true;
            cancel.cancel();
        } else if !keep_going && st.status != StepStatus::Pass {
            self.stop_after(format!("{} did not pass", st.name), cancel);
        }
        (st.errors, st.warnings) = self.findings[index].add(&st.name, done.parsed);
        self.slots[index].summary = Some(st);
        Collect::fill_ordered(&self.findings, &mut self.summary);
    }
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
        let (tx, rx) = mpsc::channel::<(usize, std::thread::Result<Completion>)>();
        let mut running = 0;
        loop {
            // Observe queued completions before issuing more work. Wait only
            // when at capacity or every remaining step needs a running one.
            let stopping = external.is_cancelled() || state.stop_rest.is_some();
            let next = (running < width && !state.unreachable)
                .then(|| state.next(stopping))
                .flatten();
            let completed = if running > 0 && next.is_none() {
                Some(rx.recv().expect("every worker reports its result"))
            } else {
                rx.try_recv().ok()
            };
            if let Some((index, result)) = completed {
                running -= 1;
                let done = result.unwrap_or_else(|panic| resume_unwind(panic));
                state.finished(index, done, ctx.opts.keep_going, child);
                if !state.unreachable {
                    state.publish(progress);
                }
                continue;
            }
            let Some(index) = next else { break };
            let Some((spec, mut st)) = state.prepare(index, ctx, external, child) else {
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
                state.finished(index, done, ctx.opts.keep_going, child);
                if !state.unreachable {
                    state.publish(progress);
                }
            } else {
                let tx = tx.clone();
                scope.spawn(move || {
                    let done =
                        catch_unwind(AssertUnwindSafe(|| ctx.execute(step, spec, st, child)));
                    let _ = tx.send((index, done));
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
