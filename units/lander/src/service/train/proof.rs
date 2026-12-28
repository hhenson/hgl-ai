//! The proof of a unit train's gate (#6506): one build and one release verdict for each unit
//! and platform, in the order of the saved gate. Nothing less may become a v4 decision.
use super::*;
use crate::{builds::DispatchPass, journal::Work};

#[cfg(test)]
mod tests;

pub(super) enum Proof {
    /// One for each pair of the gate, in its order.
    Passed(Vec<DispatchPass>),
    /// With why a pass that is there does not count, if one is.
    Waiting(Option<String>),
}

impl Tip {
    /// `jobs`: what the saved `gate` sent. `planned` is [Tip::unit_plan] of the same gate.
    pub(super) async fn prove(
        self,
        hub: &dyn Hub,
        gate: &TrainGate,
        planned: &[(u64, Draft)],
        jobs: &crate::journal::TrainJobs,
        originals: &[&Message],
    ) -> Result<Proof> {
        gate.check_jobs(jobs)?;
        let targets = gate.targets()?;
        let pairs: Vec<_> = targets
            .iter()
            .flat_map(|t| t.platforms.iter().map(move |p| (t, p)))
            .collect();
        ensure!(
            gate.unit_train()
                && pairs.len() == planned.len()
                && pairs
                    .iter()
                    .zip(planned)
                    .all(|((target, platform), (_, job))| {
                        job.body["unit"] == target.unit
                            && crate::builds::platform(&job.body) == **platform
                    }),
            "unit gate differs from its plan"
        );
        if jobs.is_empty() {
            return Ok(Proof::Waiting(None));
        }
        let mut ask = self.ask;
        ask.request = gate.request()?;
        let after = gate.after();
        let root = self
            .root
            .map(|(change, _)| change.for_train(plan::ask_tag(&ask, after)));
        let asked = plan::Asked::new();
        let (mut found, mut refused, mut whole) = (Vec::new(), None, true);
        for ((target, platform), (test_recipe, _)) in pairs.into_iter().zip(planned) {
            let pair = plan::Gate {
                ask: &ask,
                staged: &self.staged,
                unit: &target.unit,
                test_recipe: *test_recipe,
                change: root.as_ref().filter(|_| target.unit == plan::REPOSITORY),
                originals,
                after,
                asked: &asked,
                past: None,
                recorded: None,
            };
            match pair.unit_pass(hub, platform, jobs).await? {
                Ok(pass) => found.push((&target.unit, pass)),
                Err(why) => {
                    whole = false;
                    // The newest build says the most.
                    if let Some((id, why)) = why.last_key_value() {
                        let on = format!("{} {platform}: {id}: {why}", target.unit);
                        refused.get_or_insert(on);
                    }
                }
            }
        }
        if !whole {
            return Ok(Proof::Waiting(refused));
        }
        if let Err(why) = distinct(&found) {
            return Ok(Proof::Waiting(Some(format!("{why:#}"))));
        }
        Ok(Proof::Passed(
            found.into_iter().map(|(_, (_, pass))| pass).collect(),
        ))
    }
}

/// No event and no record can prove two pairs, and a unit has one build recipe on all of its
/// platforms: the builder takes the revision before it leaves out the steps of others.
fn distinct(found: &[(&String, (Work, DispatchPass))]) -> Result<()> {
    let (mut places, mut records) = (BTreeSet::new(), BTreeSet::new());
    let mut triggers = BTreeMap::new();
    let mut recipes = BTreeMap::new();
    for (unit, (work, pass)) in found {
        ensure!(
            pass.build < pass.verdict
                && places.insert(pass.build)
                && places.insert(pass.verdict)
                && pass.records.keys().all(|key| records.insert(key)),
            "{unit}: evidence of another unit or platform"
        );
        for (event, build) in &pass.triggers {
            crate::builds::one_build(&mut triggers, event.clone(), build.clone())
                .with_context(|| (*unit).clone())?;
        }
        ensure!(
            *recipes.entry(unit).or_insert(work.build_recipe) == work.build_recipe,
            "{unit}: different build recipes on its platforms"
        );
    }
    Ok(())
}
