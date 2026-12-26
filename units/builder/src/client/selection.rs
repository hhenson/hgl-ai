//! Step selection shared by submission and execution.
use crate::build::{StepSelection as Selection, TriggerSkip};
use crate::recipe::{Need, Step, StepTrigger};
use std::collections::BTreeSet;

pub use crate::build::Trigger;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StepPlan {
    pub omitted: bool,
    pub selection: Option<Selection>,
    pub trigger_skip: Option<TriggerSkip>,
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
                omitted: false,
                selection: None,
                trigger_skip: Some(reason),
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
