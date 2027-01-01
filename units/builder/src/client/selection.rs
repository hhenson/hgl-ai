//! Step selection shared by submission and execution.
use crate::build::{LeftFor, StepSelection as Selection, TriggerSkip};
use crate::recipe::{Need, Step, StepTrigger};
use std::collections::BTreeSet;

pub use crate::build::Trigger;

/// A pull-request trigger alone does not distinguish a gate from a worktree run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Purpose {
    Main,
    Ready,
    Gate,
    #[default]
    Other,
}

impl From<&str> for Purpose {
    fn from(value: &str) -> Self {
        match value {
            "main" => Self::Main,
            "ready" => Self::Ready,
            "gate" => Self::Gate,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StepPlan {
    pub omitted: bool,
    pub selection: Option<Selection>,
    pub trigger_skip: Option<TriggerSkip>,
    pub left_for: Option<LeftFor>,
    /// A strict base marker skipped because the build has no comparison base
    /// (hgl-ai#2913, #5687). No trigger excluded it, so the build did not run in full.
    pub unbased: bool,
}

impl StepPlan {
    pub fn is_skipped(self) -> bool {
        self.omitted
            || self.unbased
            || self.trigger_skip.is_some()
            || self.selection == Some(Selection::Unrelated)
    }
}

fn trigger_matches(on: &[StepTrigger], trigger: &Trigger, purpose: Purpose) -> bool {
    on.iter().any(|t| {
        matches!(
            (t, trigger, purpose),
            (StepTrigger::Main, Trigger::Full, _)
                | (StepTrigger::Release, Trigger::ReleaseTag, _)
                | (StepTrigger::PullRequest, Trigger::PullRequest { .. }, _)
                | (
                    StepTrigger::Train,
                    Trigger::PullRequest { .. },
                    Purpose::Gate
                )
                | (StepTrigger::WorkflowDispatch, Trigger::WorkflowDispatch, _)
                | (StepTrigger::Nightly, Trigger::Nightly, _)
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
    pub(crate) fn train_only(&self) -> bool {
        self.on.as_ref().is_some_and(|on| {
            on.contains(&StepTrigger::Train) && !on.contains(&StepTrigger::PullRequest)
        })
    }

    /// An exclusion by `on` is the only permitted skip in a full release build.
    pub fn trigger_skip(&self, trigger: &Trigger) -> Option<TriggerSkip> {
        self.trigger_skip_for(trigger, Purpose::Other)
    }

    pub(crate) fn trigger_skip_for(
        &self,
        trigger: &Trigger,
        purpose: Purpose,
    ) -> Option<TriggerSkip> {
        self.on
            .as_deref()
            .filter(|on| !trigger_matches(on, trigger, purpose))
            .map(trigger_skip_reason)
    }
}

/// Plan with the path comparison of a pull request's step given: `compare` answers
/// for a step's `paths` filter. Submission plans with every filter unrelated and with
/// every one matched to bound the steps that may run (hgl-ai#1690).
pub fn plan_by<'a>(
    steps: Vec<&'a Step>,
    trigger: &Trigger,
    compare: impl FnMut(&[String]) -> Selection,
) -> Vec<(&'a Step, StepPlan)> {
    plan_for(steps, trigger, Purpose::Other, compare)
}

pub fn plan_for<'a>(
    steps: Vec<&'a Step>,
    trigger: &Trigger,
    purpose: Purpose,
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
            && let Some(reason) = step.trigger_skip_for(trigger, purpose)
        {
            StepPlan {
                omitted: false,
                selection: None,
                trigger_skip: Some(reason),
                left_for: (purpose == Purpose::Ready
                    && matches!(trigger, Trigger::PullRequest { .. })
                    && step.train_only())
                .then_some(LeftFor::Train),
                unbased: false,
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
                omitted: false,
                selection,
                trigger_skip: None,
                left_for: None,
                unbased: false,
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
