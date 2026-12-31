//! Named steps that a run cannot have (hgl-ai#7431).
use super::{Options, elsewhere};
use crate::build::Platform;
use crate::recipe::{Recipe, Step, StepTrigger};

/// Why a run has no plan.
#[derive(Debug)]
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

/// The refusal of `names`, if one of them is no step of this platform and processor.
pub(super) fn wrong_names(recipe: &Recipe, platform: Platform, names: &[String]) -> Option<NoPlan> {
    let wrong: Vec<_> = names
        .iter()
        .filter_map(|name| {
            let Some(step) = recipe.steps.iter().find(|s| &s.name == name) else {
                return Some(format!("no step {name}"));
            };
            elsewhere(step, platform)?;
            Some(format!("step {name} runs on {}", places(step, platform)))
        })
        .collect();
    (!wrong.is_empty()).then(|| refusal(recipe, platform, &wrong))
}

/// The refusal of a run whose `names` are all left out by its trigger.
pub(super) fn all_left_out(
    recipe: &Recipe,
    platform: Platform,
    names: &[String],
    opts: &Options,
) -> NoPlan {
    let steps = recipe.steps.iter().filter(|s| names.contains(&s.name));
    let wrong: Vec<_> = steps
        .filter(|s| s.trigger_skip(&opts.trigger).is_some())
        .map(|s| format!("this run's trigger does not select step {}", shown(s)))
        .collect();
    refusal(recipe, platform, &wrong)
}

/// The names of the steps go last, since a long reason is cut at its end.
fn refusal(recipe: &Recipe, platform: Platform, wrong: &[String]) -> NoPlan {
    let steps = recipe.steps.iter();
    let here: Vec<_> = steps
        .filter(|s| elsewhere(s, platform).is_none())
        .map(shown)
        .collect();
    let here = match here.is_empty() {
        true => "none".to_owned(),
        false => here.join(", "),
    };
    NoPlan {
        why: format!(
            "asking again with the same names cannot succeed: {}; steps on {platform} {}: {here}",
            wrong.join("; "),
            std::env::consts::ARCH,
        ),
        invalid: true,
    }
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
