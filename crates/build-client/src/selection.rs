//! Step selection shared by submission and execution.
use crate::recipe::{Need, Step, StepTrigger};
use hgl_ai_proto::build::{StepSelection as Selection, TriggerSkip};
use std::collections::BTreeSet;

pub use hgl_ai_proto::build::Trigger;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StepPlan {
    pub selection: Option<Selection>,
    pub trigger_skip: Option<TriggerSkip>,
}

impl StepPlan {
    pub fn is_skipped(self) -> bool {
        self.trigger_skip.is_some() || self.selection == Some(Selection::Unrelated)
    }
}

fn trigger_matches(on: &[StepTrigger], trigger: &Trigger) -> bool {
    on.iter().any(|t| {
        matches!(
            (t, trigger),
            (StepTrigger::Main, Trigger::Full)
                | (StepTrigger::Release, Trigger::ReleaseTag)
                | (StepTrigger::PullRequest, Trigger::PullRequest { .. })
                | (StepTrigger::WorkflowDispatch, Trigger::WorkflowDispatch)
                | (StepTrigger::Nightly, Trigger::Nightly)
        )
    })
}

fn trigger_skip_reason(on: &[StepTrigger]) -> TriggerSkip {
    let has_main = on.contains(&StepTrigger::Main);
    let has_release = on.contains(&StepTrigger::Release);
    let only_main_release = on
        .iter()
        .all(|t| matches!(t, StepTrigger::Main | StepTrigger::Release));
    if only_main_release {
        match (has_main, has_release) {
            (true, true) => TriggerSkip::MainReleaseOnly,
            (true, false) => TriggerSkip::MainOnly,
            (false, true) => TriggerSkip::ReleaseOnly,
            (false, false) => TriggerSkip::TriggerMismatch,
        }
    } else {
        TriggerSkip::TriggerMismatch
    }
}

impl Step {
    /// An exclusion by `on` is the only permitted skip in a full release build.
    pub fn trigger_skip(&self, trigger: &Trigger) -> Option<TriggerSkip> {
        self.on
            .as_deref()
            .filter(|on| !trigger_matches(on, trigger))
            .map(trigger_skip_reason)
    }
}

/// Without an explicit trigger a remote job is a pull request (`verdict`,
/// `issue > 0` or `base`) or `main`. A gate build that is not a full verdict filters its
/// steps by path, and so does an iteration build (no verdict) naming no steps, whose
/// asking steps may then choose their tests from the changed paths (hgl-ai#1698); named
/// steps all run. `base` is the prepared checkout's base commit.
pub fn job_trigger(job: &hgl_ai_proto::build::BuildJob, base: Option<String>) -> Trigger {
    if let Some(trigger) = &job.worktree_trigger {
        trigger.clone()
    } else if job.verdict.is_some() || job.issue > 0 || job.base.is_some() {
        Trigger::PullRequest {
            base,
            full: job.full || (job.verdict.is_none() && job.steps.is_some()),
        }
    } else {
        Trigger::Full
    }
}

/// Plan with the path comparison of a pull request's step given: `compare` answers
/// for a step's `paths` filter. Submission plans with every filter unrelated and with
/// every one matched to bound the steps that may run (hgl-ai#1690).
pub fn plan_by<'a>(
    steps: Vec<&'a Step>,
    trigger: &Trigger,
    mut compare: impl FnMut(&[String]) -> Selection,
) -> Vec<(&'a Step, StepPlan)> {
    // A selected step can require any earlier step in the plan, including one
    // that would otherwise be omitted by its own path filter. Trigger exclusions
    // (`on`) are never bypassed by downstream dependencies. A manual run
    // already contains only the explicit selection.
    let mut needed = BTreeSet::new();
    let mut plan = Vec::with_capacity(steps.len());
    for step in steps.into_iter().rev() {
        let mut planned = if *trigger != Trigger::Manual
            && let Some(reason) = step.trigger_skip(trigger)
        {
            StepPlan {
                selection: None,
                trigger_skip: Some(reason),
            }
        } else {
            let selection = step.paths.as_ref().map(|paths| match trigger {
                Trigger::PullRequest { full: false, .. } => compare(paths),
                Trigger::Manual | Trigger::Full | Trigger::PullRequest { full: true, .. } => {
                    Selection::Full
                }
                Trigger::ReleaseTag => Selection::ReleaseTag,
                Trigger::WorkflowDispatch => Selection::WorkflowDispatch,
                Trigger::Nightly => Selection::Nightly,
            });
            StepPlan {
                selection,
                trigger_skip: None,
            }
        };
        if planned.selection == Some(Selection::Unrelated) && needed.contains(&step.name) {
            planned.selection = Some(Selection::Required);
        }
        if !planned.is_skipped() {
            needed.extend(step.needs().into_iter().filter_map(|need| match need {
                Need::Step(dep) => Some(dep),
                _ => None,
            }));
        }
        plan.push((step, planned));
    }
    plan.reverse();
    plan
}
