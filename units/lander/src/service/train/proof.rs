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
    /// does ends that, and a failure beside it says nothing for sure.
    pub(super) stuck: bool,
    /// Some work has not ended.
    pub(super) running: bool,
}

/// What the gate of now has to prove, in the order of its plan.
fn planned_pairs(
    gate: &TrainGate,
    jobs: &TrainJobs,
    planned: &[(u64, Draft)],
    root_revision: Option<u64>,
) -> Result<Vec<(String, String, u64)>> {
    let now = gate.targets()?;
    if gate.unit_train() {
        let mut pairs = Vec::new();
        let mut planned = planned.iter();
        for GateUnit { unit, platforms } in now {
            for platform in platforms {
                let (revision, job) = planned.next().context("unit gate differs from its plan")?;
                ensure!(
                    job.body["unit"] == unit && crate::builds::platform(&job.body) == platform,
                    "unit gate differs from its plan"
                );
                pairs.push((unit.clone(), platform, *revision));
            }
        }
        ensure!(planned.next().is_none(), "unit gate differs from its plan");
        return Ok(pairs);
    }

    // A lander before #6624 asked for a repository probe on every platform.
    // Such a probe ends as it began.
    ensure!(planned.is_empty(), "repository gate has a unit plan");
    let revision = root_revision.context("missing repository plan")?;
    let mut pairs = Vec::new();
    for GateUnit { unit, platforms } in gate.whole()? {
        for platform in platforms {
            if now
                .iter()
                .any(|t| t.unit == unit && t.platforms.contains(&platform))
                || jobs
                    .values()
                    .any(|job| job.target() == (&*unit, &*platform))
            {
                pairs.push((unit.clone(), platform, revision));
            }
        }
    }
    Ok(pairs)
}

impl Tip {
    /// `jobs`: what the saved `gate` sent, and `asked` the replies to that. `planned` is
    /// [Tip::unit_plan] of the same gate, of which a repository without units has none. Work
    /// that was not run is asked for once more after `again`, each time.
    pub(super) async fn prove(
        self,
        (hub, work): (&dyn Hub, &cancel::Work),
        gate: &TrainGate,
        planned: &[(u64, Draft)],
        (jobs, asked): (&TrainJobs, &plan::Asked),
        originals: &[&Message],
        again: chrono::Duration,
    ) -> Result<Proof> {
        gate.check_jobs(jobs)?;
        let units = gate.unit_train();
        let pairs = planned_pairs(gate, jobs, planned, self.root.as_ref().map(|(_, r)| *r))?;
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
        // Only a not-run can have a coordinator repeat. Its ID need not share
        // the gate timestamp. Read the cancellation view once across all pairs.
        let mut retries = BTreeMap::<String, Vec<String>>::new();
        let missed = originals.iter().any(|m| {
            m.env.kind == "evt.builder.not_run"
                && jobs.values().any(|job| m.body["id"] == job.build)
        });
        if missed {
            for (key, doc) in work.builds(hub).await?.iter() {
                let b = &doc.value;
                if let Some(request) = cancel::train_retry(b, &ask.repo, gate, jobs) {
                    let id = b["id"].as_str().context("missing train retry ID")?;
                    ensure!(
                        key.strip_prefix("doc.builder.build.") == Some(id),
                        "wrong train retry ID"
                    );
                    retries
                        .entry(request.to_owned())
                        .or_default()
                        .push(id.to_owned());
                }
            }
        }
        // Its only unit needs no name.
        let named = |unit: &str| {
            if units {
                format!("{unit} ")
            } else {
                String::new()
            }
        };
        let (mut found, mut waits) = (Vec::new(), Waits::default());
        // Each that a person has to see to, then the first of what else holds the gate up.
        let (mut stuck, mut held, mut refused) = (Vec::new(), None, None);
        for (unit, platform, test_recipe) in &pairs {
            let own = root.as_ref().filter(|_| unit == plan::REPOSITORY);
            let pair = plan::Gate {
                ask: &ask,
                // The members can be of tasks in several lives.
                life: None,
                staged: &self.staged,
                unit,
                test_recipe: *test_recipe,
                change: own.map(|(change, _)| change),
                originals,
                after,
                visit: None,
                moved: gate.moved(),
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
            if let Some((id, why)) = refusals.newest() {
                refused.get_or_insert(format!("{name}: {id}: {why}"));
            }
            let train = Some(plan::OfTrain {
                again,
                units,
                retries: &retries,
            });
            match pair.pending(hub, platform, &refusals, train).await {
                Ok(State::Open(draft) | State::Unheard(draft)) => waits.requests.push(*draft),
                Ok(State::Held(why)) => {
                    held.get_or_insert(format!("{name}: {why}"));
                }
                Ok(State::Building(_) | State::Testing(_)) => waits.running = true,
                Ok(State::Pass(_)) => anyhow::bail!("missing train pass revisions"),
                Err(e) if e.is::<HubError>() => return Err(e),
                // Its text begins with the platform.
                Err(e) if plan::is_end(&e) => {
                    let mut why = format!("{}{e}", named(unit));
                    if let Some(id) = e
                        .downcast_ref::<crate::standing::Unmet>()
                        .and_then(|e| e.lacked())
                    {
                        use std::fmt::Write;
                        write!(&mut why, " ({id})")?;
                    }
                    stuck.push(why);
                }
                Err(e) => match e.downcast::<plan::TrainFailure>() {
                    Ok(failure) => waits.failures.push(failure),
                    Err(e) => stuck.push(format!("{name}: {e}")),
                },
            }
        }
        // Passes that contradict each other say nothing of any member, so this comes before
        // each failure beside them.
        if units && let Err(why) = distinct(&found) {
            stuck.insert(0, format!("{why:#}"));
        }
        if found.len() < pairs.len() || !stuck.is_empty() {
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
pub(super) fn distinct(found: &[(&String, (Work, DispatchPass))]) -> Result<()> {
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
