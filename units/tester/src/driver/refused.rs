//! Named steps that a run cannot have (hgl-ai#7431).
use super::{Options, elsewhere, scope_exclusion};
use crate::build::Platform;
use crate::recipe::{Recipe, Step, StepTrigger};
use std::collections::HashSet;

/// The longest list of unknown names in a reason. A run's record keeps 64 KiB free for its
/// result, which the steps of the recipe need too.
const UNKNOWN_BYTES: usize = 32 << 10;

/// Why a run has no plan.
#[derive(Debug, thiserror::Error)]
#[error("{why}")]
pub(crate) struct NoPlan {
    pub(crate) why: String,
    /// The names asked for are at fault, so the same request fails again.
    pub(crate) invalid: bool,
}

impl From<String> for NoPlan {
    fn from(why: String) -> Self {
        Self {
            why,
            invalid: false,
        }
    }
}

/// Refuse the steps that `opts` names if one of them is no step of this platform and
/// processor, or if the trigger leaves out all of them. The refusal then tells of each
/// name that gets no run, so that one correction is enough.
pub(crate) fn check_names(
    recipe: &Recipe,
    platform: Platform,
    opts: &Options,
) -> Result<(), NoPlan> {
    let Some(names) = opts.only.as_deref().filter(|names| !names.is_empty()) else {
        return Ok(());
    };
    let (mut unknown, mut wrong, mut left_out) = (Vec::new(), Vec::new(), Vec::new());
    for name in names {
        match recipe.steps.iter().find(|s| &s.name == name) {
            None => unknown.push(name.as_str()),
            Some(step) if elsewhere(step, platform).is_some() => {
                wrong.push(format!("step {name} runs on {}", places(step, platform)));
            }
            Some(step) if scope_exclusion(step, platform, opts).is_some() => {
                left_out.push(shown(step));
            }
            Some(_) => {}
        }
    }
    if unknown.is_empty() && wrong.is_empty() && left_out.len() < names.len() {
        return Ok(());
    }
    if !unknown.is_empty() {
        let mut told = format!("no step {}", unknown.join(", "));
        if told.len() > UNKNOWN_BYTES {
            // The run's record holds the names already and has no room for them twice, so
            // tell which of them are steps. The recipe bounds that, and it says as much.
            let unknown: HashSet<_> = unknown.iter().copied().collect();
            let known = names.iter().map(String::as_str);
            let known: Vec<_> = known.filter(|n| !unknown.contains(n)).collect();
            told = format!("{} of the {} names are no step", unknown.len(), names.len());
            told += &match known.is_empty() {
                true => ", so none is one".to_owned(),
                false => format!(", all but {}", known.join(", ")),
            };
        }
        wrong.insert(0, told);
    }
    if !left_out.is_empty() {
        let steps = left_out.join(", ");
        wrong.push(format!("this run's trigger does not select step {steps}"));
    }
    let here: Vec<_> = recipe
        .steps
        .iter()
        .filter(|s| elsewhere(s, platform).is_none())
        .map(shown)
        .collect();
    let here = match here.is_empty() {
        true => "none".to_owned(),
        false => here.join(", "),
    };
    Err(NoPlan {
        why: format!(
            "asking again with the same names cannot succeed: {}; steps on {platform} {}: {here}",
            wrong.join("; "),
            std::env::consts::ARCH,
        ),
        invalid: true,
    })
}

/// Where `step` runs, for a reader who asked for it on `platform`.
fn places(step: &Step, platform: Platform) -> String {
    if step.applies(platform) {
        let arches = step.arch.as_deref().unwrap_or_default().join(", ");
        return format!("{arches}, not on {}", std::env::consts::ARCH);
    }
    let on: Vec<_> = Platform::ALL
        .iter()
        .filter(|p| step.applies(**p))
        .map(|p| p.as_str())
        .collect();
    match on.is_empty() {
        true => "no platform".into(),
        false => format!("{}, not on {platform}", on.join(", ")),
    }
}

/// The step's name, with its `on` where it has one.
fn shown(step: &Step) -> String {
    let word = |t: &StepTrigger| match t {
        StepTrigger::Main => "main",
        StepTrigger::Release => "release",
        StepTrigger::PullRequest => "pull-request",
        StepTrigger::Train => "train",
        StepTrigger::WorkflowDispatch => "workflow-dispatch",
        StepTrigger::Nightly => "nightly",
    };
    match &step.on {
        None => step.name.clone(),
        Some(on) => {
            let on: Vec<_> = on.iter().map(word).collect();
            format!("{} (on {})", step.name, on.join(", "))
        }
    }
}
