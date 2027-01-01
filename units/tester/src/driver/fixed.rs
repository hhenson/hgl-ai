//! The plan of a fixed main (`contracts/README.md`, "Full runs of a fixed main"). The
//! handoff has a row for every step of the packed recipe, in order, also for one that
//! another platform or trigger runs. The recipe decides again which those are.
use super::{NoPlan, Plan, elsewhere};
use crate::build::Platform;
use crate::recipe::Recipe;
use crate::selection::{StepPlan, Trigger};

/// One row of `handoff.test_plan`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct Row {
    pub(crate) name: String,
    pub(crate) status: RowStatus,
    #[serde(default)]
    pub(crate) reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum RowStatus {
    Planned,
    Skipped,
}

impl Row {
    pub(crate) fn planned(&self) -> bool {
        self.status == RowStatus::Planned
    }
}

pub(crate) fn plan<'a>(
    recipe: &'a Recipe,
    platform: Platform,
    rows: &[Row],
) -> Result<Plan<'a>, NoPlan> {
    let names = recipe.steps.iter().map(|step| &step.name);
    if !names.eq(rows.iter().map(|row| &row.name)) {
        return Err(
            "the handoff's test plan does not have the steps of tests.toml in order"
                .to_owned()
                .into(),
        );
    }
    let mut planned = Vec::new();
    let mut absent = std::collections::HashMap::new();
    for (step, row) in recipe.steps.iter().zip(rows) {
        let other_host = elsewhere(step, platform);
        let trigger_skip = step.trigger_skip(&Trigger::Full);
        let skip = other_host.or(trigger_skip.map(|_| "main does not select"));
        if row.planned() != skip.is_none() {
            return Err(format!(
                "the handoff's test plan and tests.toml differ on whether step {} runs",
                step.name
            )
            .into());
        }
        if let Some(why) = skip {
            let why = format!("needs step {}, which {why}", step.name);
            absent.insert(step.name.as_str(), why);
        }
        let how = StepPlan {
            elsewhere: other_host.is_some(),
            trigger_skip,
            ..Default::default()
        };
        planned.push((step, how));
    }
    Ok(Plan {
        rows: planned,
        absent,
    })
}

#[cfg(test)]
fn recipe() -> Recipe {
    Recipe::parse(
        "repo = 'demo'\n\
         [[step]]\nname = 'unit'\nrun = 'unit'\n\
         [[step]]\nname = 'main'\nrun = 'main'\non = ['main', 'release']\n\
         [[step]]\nname = 'night'\nrun = 'night'\non = ['nightly']\n\
         [[step]]\nname = 'mac'\nrun = 'mac'\nplatforms = ['macos']\n\
         [[step]]\nname = 'after'\nrun = 'after'\nneeds = ['step:unit']\n",
    )
    .unwrap()
}

#[cfg(test)]
fn handoff(rows: &[(&str, bool)]) -> Vec<Row> {
    let row = |(name, planned): &(&str, bool)| Row {
        name: (*name).into(),
        status: match planned {
            true => RowStatus::Planned,
            false => RowStatus::Skipped,
        },
        reason: (!planned).then(|| format!("{name} is not for this run")),
    };
    rows.iter().map(row).collect()
}

#[cfg(test)]
const ROWS: [(&str, bool); 5] = [
    ("unit", true),
    ("main", true),
    ("night", false),
    ("mac", false),
    ("after", true),
];

#[test]
fn a_handoff_has_every_step_of_the_recipe_in_order_with_the_same_choice() {
    let recipe = recipe();
    let of = |rows: &[(&str, bool)]| plan(&recipe, Platform::Linux, &handoff(rows));
    let good = of(&ROWS).unwrap();
    let skips: Vec<_> = good.rows.iter().map(|(_, how)| how.is_skipped()).collect();
    assert_eq!(skips, [false, false, true, true, false]);
    for n in 0..ROWS.len() {
        let mut rows = ROWS;
        rows[n].1 = !rows[n].1;
        assert!(of(&rows).is_err(), "{n}");
        let mut rows = ROWS.to_vec();
        rows.remove(n);
        assert!(of(&rows).is_err(), "{n}");
        rows.push(ROWS[n]);
        assert_eq!(of(&rows).is_err(), n + 1 < ROWS.len(), "{n}");
    }
    assert!(of(&[]).is_err());
}

#[test]
fn a_step_that_needs_one_left_out_does_not_run() {
    let recipe = Recipe::parse(
        "repo = 'demo'\n\
         [[step]]\nname = 'night'\nrun = 'night'\non = ['nightly']\n\
         [[step]]\nname = 'unit'\nrun = 'unit'\nneeds = ['step:night']\n",
    )
    .unwrap();
    let rows = handoff(&[("night", false), ("unit", true)]);
    let plan = plan(&recipe, Platform::Linux, &rows).unwrap();
    assert_eq!(
        plan.absent["night"],
        "needs step night, which main does not select"
    );
}
