//! The gate of a unit train (#6506): one build and one release verdict for each unit and
//! platform, in the order of the saved gate. Nothing less may become a v4 decision. A pair
//! without them says what is to be sent for it, or why nothing is.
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
    /// does ends that, and a failure beside it says nothing for sure.
    pub(super) stuck: bool,
    /// Some work has not ended.
    pub(super) running: bool,
}

impl Tip {
    /// `jobs`: what the saved `gate` sent, and `asked` the replies to that. `planned` is
    /// [Tip::unit_plan] of the same gate. Work that was not run is asked for once more after
    /// `again`, each time.
    pub(super) async fn prove(
        self,
        hub: &dyn Hub,
        gate: &TrainGate,
        planned: &[(u64, Draft)],
        (jobs, asked): (&crate::journal::TrainJobs, &plan::Asked),
        originals: &[&Message],
        again: chrono::Duration,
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
        let mut ask = self.ask;
        ask.request = gate.request()?;
        let after = gate.after();
        let root = self
            .root
            .map(|(change, _)| change.for_train(plan::ask_tag(&ask, after, None)));
        let (mut found, mut waits) = (Vec::new(), Waits::default());
        // Each that a person has to see to, then the first of what else holds the gate up.
        let (mut stuck, mut held, mut refused) = (Vec::new(), None, None);
        for ((target, platform), (test_recipe, _)) in pairs.into_iter().zip(planned) {
            let pair = plan::Gate {
                ask: &ask,
                // The members can be of tasks in several lives.
                life: None,
                staged: &self.staged,
                unit: &target.unit,
                test_recipe: *test_recipe,
                change: root.as_ref().filter(|_| target.unit == plan::REPOSITORY),
                originals,
                after,
                asked,
                past: None,
                recorded: None,
            };
            let unit = &target.unit;
            let refusals = match pair.unit_pass(hub, platform, jobs).await? {
                Ok(pass) => {
                    found.push((unit, pass));
                    continue;
                }
                Err(refusals) => refusals,
            };
            // The newest build says the most.
            if let Some((id, why)) = refusals.last_key_value() {
                refused.get_or_insert(format!("{unit} {platform}: {id}: {why}"));
            }
            match pair.pending(hub, platform, &refusals, Some(again)).await {
                Ok(State::Open(draft) | State::Unheard(draft)) => waits.requests.push(*draft),
                Ok(State::Held(why)) => {
                    held.get_or_insert(format!("{unit} {platform}: {why}"));
                }
                Ok(State::Building(_) | State::Testing(_)) => waits.running = true,
                Ok(State::Pass(_)) => anyhow::bail!("missing train pass revisions"),
                Err(e) if e.is::<HubError>() => return Err(e),
                // Its text begins with the platform.
                Err(e) if plan::is_end(&e) => stuck.push(format!("{unit} {e}")),
                Err(e) => match e.downcast::<plan::TrainFailure>() {
                    Ok(failure) => waits.failures.push(failure),
                    Err(e) => stuck.push(format!("{unit} {platform}: {e}")),
                },
            }
        }
        // Passes that contradict each other say nothing of any member, so this comes before
        // each failure beside them.
        if let Err(why) = distinct(&found) {
            stuck.insert(0, format!("{why:#}"));
        }
        if found.len() < planned.len() || !stuck.is_empty() {
            waits.stuck = !stuck.is_empty();
            let failed = waits.failures.iter().map(ToString::to_string);
            let ended: Vec<_> = stuck.into_iter().chain(failed).collect();
            if !ended.is_empty() {
                waits.requests.clear();
            }
            if waits.stuck {
                waits.failures.clear();
            }
            waits.why = (!ended.is_empty())
                .then(|| ended.join("; "))
                .or(held)
                .or(refused);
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
