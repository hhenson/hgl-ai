//! Named steps that a run cannot have (hgl-ai#7431).
use super::{Options, elsewhere, scope_exclusion};
use crate::build::Platform;
use crate::recipe::{Recipe, Step, StepTrigger};
use std::collections::{BTreeMap, BTreeSet, HashMap};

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
    let mut unknown = Vec::new();
    let mut left_out = Vec::new();
    let mut elsewhere_only = Groups::new();
    let steps: HashMap<_, _> = recipe.steps.iter().map(|s| (&s.name, s)).collect();
    for name in names {
        match steps.get(name).copied() {
            None => unknown.push(name.as_str()),
            Some(step) if elsewhere(step, platform, opts).is_some() => {
                let places = places(step, platform);
                elsewhere_only.entry(places).or_default().push(name);
            }
            Some(step) if scope_exclusion(step, platform, opts).is_some() => left_out.push(name),
            Some(_) => {}
        }
    }
    if unknown.is_empty() && elsewhere_only.is_empty() && left_out.len() < names.len() {
        return Ok(());
    }
    let mut wrong = Vec::new();
    if !unknown.is_empty() {
        wrong.push(format!("no step {}", unknown.join(", ")));
    }
    wrong.extend(told(&elsewhere_only));
    if !left_out.is_empty() {
        let names = left_out.iter().map(|n| n.as_str()).collect::<Vec<_>>();
        wrong.push(format!(
            "left out by this run's trigger: {}",
            names.join(", ")
        ));
    }
    let mut here = Groups::new();
    for step in &recipe.steps {
        if elsewhere(step, platform, opts).is_none() {
            here.entry(triggers(step)).or_default().push(&step.name);
        }
    }
    let here = match here.is_empty() {
        true => "none".to_owned(),
        false => told(&here).join("; "),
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

/// Names by what holds for all of them. Each is told once and with nothing of its own, so
/// that many of them fit a reason. A comma stands between names alone: the run's log has each
/// name on a line of its own.
type Groups<'a> = BTreeMap<String, Vec<&'a str>>;

fn told(groups: &Groups<'_>) -> Vec<String> {
    let line = |(what, names): (&String, &Vec<&str>)| match what.is_empty() {
        true => names.join(", "),
        false => format!("{what}: {}", names.join(", ")),
    };
    groups.iter().map(line).collect()
}

/// Where `step` runs, for a reader who asked for it on `platform`.
fn places(step: &Step, platform: Platform) -> String {
    if step.applies(platform) {
        let arches: BTreeSet<_> = step.arch.iter().flatten().map(String::as_str).collect();
        let arches: Vec<_> = arches.into_iter().collect();
        return format!(
            "not on {} but on {}",
            std::env::consts::ARCH,
            arches.join(" or ")
        );
    }
    let on: Vec<_> = Platform::ALL
        .iter()
        .filter(|p| step.applies(**p))
        .map(|p| p.as_str())
        .collect();
    match on.is_empty() {
        true => "on no platform".into(),
        false => format!("not on {platform} but on {}", on.join(" or ")),
    }
}

/// What the step's `on` says, or nothing where it has none.
fn triggers(step: &Step) -> String {
    let word = |t: StepTrigger| match t {
        StepTrigger::Main => "main",
        StepTrigger::Release => "release",
        StepTrigger::PullRequest => "pull-request",
        StepTrigger::Train => "train",
        StepTrigger::WorkflowDispatch => "workflow-dispatch",
        StepTrigger::Nightly => "nightly",
    };
    let Some(on) = &step.on else {
        return String::new();
    };
    let on: BTreeSet<_> = on.iter().copied().collect();
    let on: Vec<_> = on.into_iter().map(word).collect();
    format!("only on {}", on.join(" or "))
}
