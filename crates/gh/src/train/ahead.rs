//! Build approved followers on the complete clean prefix without changing PR branches.
use super::{BuildPosition, Car, GateAdapter, Inspect, Operation, history, predecessor_head};
use crate::{Result, Settings, exec::Gh};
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
        gh: &impl Gh,
        s: &Settings,
        repo: &str,
        main: &str,
    ) -> Result<bool> {
        if main != self.main {
            return Ok(false);
        }
        for car in self.cars {
            if predecessor_head(gh, s, repo, car).await?.is_none() {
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
                if position.conflicts(gate.gh, head).await? {
                    break;
                }
                for platform in outcome.missing_platforms {
                    let eligible = free
                        .iter()
                        .filter(|b| b.ready() && (!position.synthetic || b.projected_bases))
                        .cloned()
                        .collect::<Vec<_>>();
                    if let Some(chosen) = hgl_ai_build::request::choose(&eligible, platform, None) {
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
            project.advance(head, index == 0).await?,
            history::Prediction::Conflict(_)
        ) {
            break;
        }
    }
    Ok(lines)
}
