//! Build approved followers on the complete clean prefix without changing PR branches.
use super::{
    BuildPosition, Car, GateAdapter, Inspect, Operation, history, predecessor_head,
    predecessor_head_with_forge,
};
use crate::{Result, exec::Gh, gate::Position};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy)]
pub(super) struct Prefix<'a> {
    main: &'a str,
    cars: &'a [Car],
}

impl Prefix<'_> {
    pub(super) fn key(self) -> String {
        prefix_key(self.main, self.cars)
    }

    pub(super) async fn current(
        self,
        forge: &impl crate::forge::Forge,
        repo: &str,
        main: &str,
    ) -> Result<bool> {
        if main != self.main {
            return Ok(false);
        }
        for car in self.cars {
            if predecessor_head_with_forge(forge, repo, car)
                .await?
                .is_none()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Identifies the exact ordered prefix the console can still observe.
pub(crate) fn prefix_key(main: &str, cars: &[Car]) -> String {
    let mut hash = Sha256::new();
    hash.update(main);
    for car in cars {
        hash.update(car.pr.to_be_bytes());
        hash.update(&car.head);
    }
    hex::encode(hash.finalize())
}

/// Use the gate's read-only lookup for both exact builds and reusable trees.
async fn has_build_at_base(
    bus: &hgl_ai_bus::Bus,
    repo: &str,
    car: &Car,
    verdicts: &[String],
    base: &str,
    trees: Option<&crate::builds::LandingTrees>,
) -> Result<bool> {
    for name in verdicts {
        let state = Box::pin(crate::builds::verdict_state_with(
            Some(bus),
            crate::builds::Requests::Train(None),
            trees,
            repo,
            car.pr,
            name,
            &car.head,
            base,
        ))
        .await?;
        if !matches!(state, crate::builds::VerdictState::Missing(_)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A hold prevents checking Git. Preserve cars with a verdict or an outstanding
/// dispatch until their proposed bases can be checked again.
async fn held_build_prefix(
    gate: &GateAdapter<'_, impl Gh>,
    cars: &[Car],
    fixed: usize,
    names: &[String],
) -> Result<usize> {
    let requested = crate::builds::requested_bases_on_hold(gate.bus).await?;
    for i in (fixed.max(1)..cars.len()).rev() {
        let car = &cars[i];
        let bases = std::iter::once(&cars[i - 1].head)
            .chain(requested.get(&car.head).into_iter().flatten());
        for base in bases {
            if has_build_at_base(gate.bus, gate.repo, car, names, base, None).await? {
                return Ok(i + 1);
            }
        }
        for name in names {
            let prefix = format!(
                "{}{name}.",
                hgl_ai_proto::build::verdict_prefix(gate.repo, car.pr)
            );
            if !gate.bus.verdict_keys(&prefix).await?.is_empty() {
                return Ok(i + 1);
            }
        }
    }
    Ok(fixed.max(1))
}

/// Keep the scratch repository alive so same-tree lookups can fetch synthetic commits.
async fn project_bases(
    gate: &GateAdapter<'_, impl Gh>,
    main: &str,
    cars: &[Car],
) -> Result<(history::Projection, Vec<String>)> {
    let heads = cars
        .iter()
        .map(|c| (c.pr, c.head.clone()))
        .collect::<Vec<_>>();
    let mut project =
        history::Projection::fetch(gate.url, main, &heads, gate.gh.git_read_token()).await?;
    let mut bases = vec![main.to_owned()];
    for car in cars.iter().take(cars.len().saturating_sub(1)) {
        if matches!(
            project.advance(&car.head).await?,
            history::Prediction::Conflict(_)
        ) {
            break;
        }
        bases.push(project.base.clone());
    }
    Ok((project, bases))
}

/// Pin the deepest car whose current position has a build. The ordinary gate
/// checks the previous head; build-ahead checks the cumulative clean merge.
pub(super) async fn fixed_build_prefix(
    gate: &GateAdapter<'_, impl Gh>,
    cars: &[Car],
    fixed: usize,
) -> Result<usize> {
    let names = gate.settings.gate_rules(gate.repo).verdicts;
    if names.is_empty() {
        return Ok(fixed);
    }
    if crate::guard::hold_now(gate.bus).await?.is_some() {
        return held_build_prefix(gate, cars, fixed, &names).await;
    }
    let main = crate::gate::main_head(gate.gh, gate.settings, gate.repo).await?;
    let Ok((project, bases)) = project_bases(gate, &main, cars).await else {
        // A stale head can disappear before the pass retires its car. Retain
        // the preference and let that pass reconcile the train in its old order.
        tracing::warn!(
            repo = gate.repo,
            "deferring train reorder until its bases can be projected"
        );
        return Ok(cars.len());
    };
    let trees = crate::builds::LandingTrees::local(project.url()?.into());
    for i in (fixed..cars.len()).rev() {
        let prior = i.checked_sub(1).map_or(&main, |j| &cars[j].head);
        let projected = bases.get(i).filter(|base| *base != prior);
        for base in std::iter::once(prior).chain(projected) {
            if has_build_at_base(gate.bus, gate.repo, &cars[i], &names, base, Some(&trees)).await? {
                return Ok(i + 1);
            }
        }
    }
    Ok(fixed)
}

/// With no requester this is the dry run. Reserve slots in the local snapshot
/// in the same order as dispatch would consume them, including the front.
pub(super) async fn schedule(gate: &GateAdapter<'_, impl Gh>) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    let train = super::read(gate.bus, gate.repo).await?.train;
    let rules = gate.settings.gate_rules(gate.repo);
    if train.cars.len() < 2 || rules.verdicts.is_empty() {
        return Ok(lines);
    }
    let mut free = crate::builds::free_builders(gate.bus, &rules.verdicts).await?;
    if free.is_empty() {
        return Ok(lines);
    }
    let main = crate::gate::main_head(gate.gh, gate.settings, gate.repo).await?;
    let mut heads = Vec::new();
    for car in &train.cars {
        if car.rebuild
            || car.asked.is_some()
            || train.pending.as_ref().is_some_and(|p| {
                p.pr == car.pr && !matches!(p.op, Operation::Merge | Operation::Review)
            })
        {
            break;
        }
        heads.push((car.pr, car.head.clone()));
    }
    if heads.len() < 2 {
        return Ok(lines);
    }
    let mut project =
        history::Projection::fetch(gate.url, &main, &heads, gate.gh.git_read_token()).await?;
    for (index, (pr, head)) in heads.iter().enumerate() {
        let car = &train.cars[index];
        if predecessor_head(gate.gh, gate.settings, gate.repo, car)
            .await?
            .is_none()
            || !matches!(gate.auto_land_block(car).await, Ok(None))
        {
            break;
        }
        if project.parts.len() > hgl_ai_proto::build::MAX_TRAIN_BASE {
            break;
        }
        if index > 0 || gate.builds.is_none() {
            let position = BuildPosition {
                base: &project.base,
                url: project.url()?,
                prefix: Some(Prefix {
                    main: &main,
                    cars: &train.cars[..index],
                }),
                synthetic: !project.parts.is_empty(),
            };
            let scoped = gate
                .builds
                .map(|(builds, lock)| (builds.ahead(&project.parts), lock));
            let outcome = gate
                .evaluate_position(
                    *pr,
                    head,
                    position,
                    scoped.as_ref().map(|(b, lock)| (b, *lock)),
                )
                .await?;
            if (!super::admits(&outcome) && !outcome.retry)
                || outcome.kind() == crate::gate::Kind::Conflict
            {
                break;
            }
            if gate.builds.is_some() {
                free = crate::builds::free_builders(gate.bus, &rules.verdicts).await?;
            } else if !outcome.missing_platforms.is_empty() {
                if position.conflicts(gate.gh.git_read_token(), head).await? {
                    break;
                }
                for platform in outcome.missing_platforms {
                    let eligible = free
                        .iter()
                        .filter(|b| b.ready() && (!position.synthetic || b.projected_bases))
                        .cloned()
                        .collect::<Vec<_>>();
                    let slot = hgl_ai_proto::build::ChangeSlot::of(gate.repo, *pr, head);
                    if let Some(chosen) =
                        hgl_ai_build_client::request::choose(&eligible, platform, None, Some(&slot))
                    {
                        free.iter_mut()
                            .find(|b| b.label == chosen.label)
                            .expect("chosen free builder")
                            .busy += 1;
                        if index > 0 {
                            lines.push(format!("#{pr}: would build ahead on {platform} at {head} on proposed main {}", position.base));
                        }
                    }
                }
            }
            if !free.iter().any(|b| b.ready()) {
                break;
            }
        }
        if matches!(
            project.advance(head).await?,
            history::Prediction::Conflict(_)
        ) {
            break;
        }
    }
    Ok(lines)
}
