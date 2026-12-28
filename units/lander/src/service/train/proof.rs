//! The gate of a train: one build and one release verdict for each unit and platform, in the
//! order of the saved gate (#6506). A repository without units is one unit. Nothing less may
//! become a decision. A pair without them says what is to be sent for it, or why nothing is.
use super::*;
use crate::{builds::DispatchPass, journal::Work};

#[cfg(test)]
mod tests;

pub(super) enum Proof {
    /// One for each pair of the gate, in its order.
    Passed(Vec<DispatchPass>),
    Waiting(Waits),
}

/// What a gate without its whole proof waits for.
#[derive(Default)]
pub(super) struct Waits {
    /// Empty while a pair cannot pass.
    pub(super) requests: Vec<Draft>,
    pub(super) why: Option<String>,
    /// The pairs that failed. Empty while something else has to be cleared up first.
    pub(super) failures: Vec<plan::TrainFailure>,
    /// `why` is of a request at fault or of evidence that disagrees. Nothing that the train
    /// does ends that.
    pub(super) stuck: bool,
}

/// What the gate of now has to prove, in the order of its targets. A lander before #6624
/// asked for a probe of a repository without units on every platform. Such a probe ends as
/// it began.
fn pairs(gate: &TrainGate, jobs: &TrainJobs) -> Result<Vec<(String, String)>> {
    let now = gate.targets()?;
    let all = if gate.unit_train() {
        now.clone()
    } else {
        gate.whole()?
    };
    let asked = |unit: &str, platform: &String| {
        now.iter()
            .any(|t| t.unit == unit && t.platforms.contains(platform))
            || jobs.values().any(|job| job.target() == (unit, platform))
    };
    let mut pairs = Vec::new();
    for GateUnit { unit, platforms } in all {
        let of = platforms.into_iter().filter(|p| asked(&unit, p));
        pairs.extend(of.map(|platform| (unit.clone(), platform)));
    }
    Ok(pairs)
}

impl Tip {
    /// `jobs`: what the saved `gate` sent, and `asked` the replies to that. `planned` is
    /// [Tip::unit_plan] of the same gate, of which a repository without units has none. Work
    /// that was not run is asked for once more after `again`, each time.
    pub(super) async fn prove(
        self,
        hub: &dyn Hub,
        gate: &TrainGate,
        planned: &[(u64, Draft)],
        (jobs, asked): (&TrainJobs, &plan::Asked),
        originals: &[&Message],
        again: chrono::Duration,
    ) -> Result<Proof> {
        gate.check_jobs(jobs)?;
        let units = gate.unit_train();
        let pairs = pairs(gate, jobs)?;
        ensure!(
            planned.len() == if units { pairs.len() } else { 0 }
                && pairs
                    .iter()
                    .zip(planned)
                    .all(|((unit, platform), (_, job))| {
                        job.body["unit"] == **unit
                            && crate::builds::platform(&job.body) == **platform
                    }),
            "unit gate differs from its plan"
        );
        let mut ask = self.ask;
        ask.request = gate.request()?;
        let after = gate.after();
        let root = self.root.map(|(change, recipe)| {
            let change = change.for_train(plan::ask_tag(&ask, after, None));
            (change, recipe)
        });
        let recorded = match units {
            true => None,
            false => Some(plan::recorded_for(hub, &ask).await?),
        };
        // Its only unit needs no name.
        let named = |unit: &str| {
            if units {
                format!("{unit} ")
            } else {
                String::new()
            }
        };
        let (mut found, mut waits) = (Vec::new(), Waits::default());
        // Each that ended, then the first of what else holds the gate up.
        let (mut ended, mut stuck, mut held, mut refused) = (Vec::new(), None, None, None);
        for (i, (unit, platform)) in pairs.iter().enumerate() {
            let own = root.as_ref().filter(|_| unit == plan::REPOSITORY);
            let test_recipe = match planned.get(i) {
                Some((recipe, _)) => *recipe,
                None => own.context("missing repository plan")?.1,
            };
            let pair = plan::Gate {
                ask: &ask,
                // The members can be of tasks in several lives.
                life: None,
                staged: &self.staged,
                unit,
                test_recipe,
                change: own.map(|(change, _)| change),
                originals,
                after,
                asked,
                past: None,
                recorded: recorded.as_ref(),
            };
            let name = format!("{}{platform}", named(unit));
            let sent = units.then_some(jobs);
            let refusals = match pair.train_pass(hub, platform, sent).await? {
                Ok(pass) => {
                    found.push((unit, pass));
                    continue;
                }
                Err(refusals) => refusals,
            };
            // The newest build says the most.
            if let Some((id, why)) = refusals.last_key_value() {
                refused.get_or_insert(format!("{name}: {id}: {why}"));
            }
            let train = Some(plan::OfTrain { again, units });
            match pair.pending(hub, platform, &refusals, train).await {
                Ok(State::Open(draft) | State::Unheard(draft)) => waits.requests.push(*draft),
                Ok(State::Held(why)) => {
                    held.get_or_insert(format!("{name}: {why}"));
                }
                Ok(State::Building(_) | State::Testing(_)) => {}
                Ok(State::Pass(_)) => anyhow::bail!("missing train pass revisions"),
                Err(e) if e.is::<HubError>() => return Err(e),
                // Its text begins with the platform.
                Err(e) if plan::is_end(&e) => ended.push(format!("{}{e}", named(unit))),
                Err(e) => match e.downcast::<plan::TrainFailure>() {
                    Ok(failure) => {
                        ended.push(failure.to_string());
                        waits.failures.push(failure);
                    }
                    Err(e) => {
                        stuck.get_or_insert(format!("{name}: {e}"));
                    }
                },
            }
        }
        if found.len() < pairs.len() {
            waits.stuck = stuck.is_some() || (waits.failures.is_empty() && !ended.is_empty());
            if !ended.is_empty() || stuck.is_some() {
                waits.requests.clear();
            }
            if stuck.is_some() {
                waits.failures.clear();
            }
            // What nobody can clear up here comes first, whatever else failed beside it.
            let ends: Vec<_> = stuck.into_iter().chain(ended).collect();
            waits.why = (!ends.is_empty())
                .then(|| ends.join("; "))
                .or(held)
                .or(refused);
            return Ok(Proof::Waiting(waits));
        }
        if units && let Err(why) = distinct(&found) {
            waits.why = Some(format!("{why:#}"));
            waits.stuck = true;
            return Ok(Proof::Waiting(waits));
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
