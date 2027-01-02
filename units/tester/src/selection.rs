//! Step selection shared by submission and execution.
use crate::build::{LeftFor, StepSelection as Selection, TriggerSkip};
use crate::recipe::{Step, StepTrigger};
use std::collections::{BTreeMap, BTreeSet};

pub use crate::build::Trigger;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StepPlan {
    pub carried: bool,
    pub omitted: bool,
    /// Not for this platform or processor. Only the plan of a fixed main has such a row.
    pub elsewhere: bool,
    pub selection: Option<Selection>,
    pub trigger_skip: Option<TriggerSkip>,
    pub left_for: Option<LeftFor>,
}

impl StepPlan {
    pub fn is_skipped(self) -> bool {
        self.omitted
            || self.elsewhere
            || self.trigger_skip.is_some()
            || self.selection == Some(Selection::Unrelated)
    }
}

/// One row of the `test_plan` in a build's record: a step that runs, or the
/// one word that says why it is left out.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct PlanRow {
    pub name: String,
    pub selection: Option<Selection>,
    pub trigger_skip: Option<TriggerSkip>,
    pub left_for: Option<LeftFor>,
}

/// The plan by step name. It must have one row for each of `steps`, those of
/// the packed recipe for this platform and processor, and no other row.
pub fn by_step(
    rows: &[PlanRow],
    steps: &[&Step],
    ready: bool,
    gate: bool,
    release_cut_possible: bool,
) -> Result<BTreeMap<String, StepPlan>, String> {
    let mut plan = BTreeMap::new();
    for row in rows {
        let how = StepPlan {
            selection: row.selection,
            trigger_skip: row.trigger_skip,
            left_for: row.left_for,
            ..Default::default()
        };
        if plan.insert(row.name.clone(), how).is_some() {
            return Err(format!(
                "the build's test plan names step {} twice",
                row.name
            ));
        }
    }
    // Repository gate and Ready plans use one of these two triggers. The
    // pull-request fields affect path selection, but do not affect `on`.
    let triggers = [
        Trigger::PullRequest {
            base: None,
            full: false,
        },
        Trigger::Nightly,
    ];
    for step in steps {
        if let Some(how) = plan.get(&step.name)
            && how.left_for.is_some()
            && (!ready
                || !step.waits_for_train()
                || how.trigger_skip != Some(TriggerSkip::TriggerMismatch)
                || how.selection.is_some())
        {
            return Err(format!("invalid left_for on test plan step {}", step.name));
        }
        if let Some(how) = plan.get(&step.name)
            && step.waits_for_train()
            && how.trigger_skip.is_some()
            && (!release_cut_possible || step.trigger_skip(&Trigger::Nightly).is_none())
        {
            if gate {
                return Err(format!(
                    "the build's test plan leaves out required train step {}",
                    step.name
                ));
            }
            if ready && how.left_for.is_none() {
                return Err(format!("missing left_for on test plan step {}", step.name));
            }
        }
    }
    if let Some(step) = steps.iter().find(|s| {
        plan.get(&s.name)
            .is_some_and(|how| how.trigger_skip.is_some())
            && triggers
                .iter()
                .all(|trigger| s.trigger_skip(trigger).is_none())
    }) {
        let why = if step.on.is_none() {
            "tests.toml gives it no `on`"
        } else {
            "tests.toml selects it for both pull-request and nightly"
        };
        return Err(format!(
            "the build's test plan leaves out step {} by its trigger, but {why}",
            step.name
        ));
    }
    let here: BTreeSet<_> = steps.iter().map(|s| s.name.as_str()).collect();
    if let Some(name) = here.iter().find(|n| !plan.contains_key(**n)) {
        return Err(format!(
            "the build's test plan has no row for step {name} of tests.toml"
        ));
    }
    if let Some(name) = plan.keys().find(|n| !here.contains(n.as_str())) {
        return Err(format!(
            "the build's test plan names step {name}, which tests.toml does not have here"
        ));
    }
    Ok(plan)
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
    pub fn waits_for_train(&self) -> bool {
        self.on.as_ref().is_some_and(|on| {
            on.contains(&StepTrigger::Train) && !on.contains(&StepTrigger::PullRequest)
        })
    }

    /// An exclusion by `on` is the only permitted skip in a full release build.
    pub fn trigger_skip(&self, trigger: &Trigger) -> Option<TriggerSkip> {
        self.on
            .as_deref()
            .filter(|on| !trigger_matches(on, trigger))
            .map(trigger_skip_reason)
    }
}
