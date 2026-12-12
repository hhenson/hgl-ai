//! One receipt-ordered queue per repository. Hold H1's lease from reading
//! the candidates through recording a completed replacement. An interrupted
//! replacement resumes through H1's durable dispatch IDs.
use hgl_ai_proto::{Seat, build::VerdictWord};
use serde::{Deserialize, Serialize};

use super::*;
use crate::builds::{at_ready, tree_verdicts};
use crate::land::check::{Candidate, Candidates};

#[derive(Default)]
pub struct Coordinator {
    candidates: Candidates,
}

#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Snapshot {
    main: String,
    recipe: u64,
    targets: Vec<Target>,
    /// The buildable prefix, excluding path skips. A landing can change
    /// every base commit without changing any of these trees.
    trees: BTreeMap<u64, String>,
    failed: BTreeMap<u64, Failure>,
    /// A single initial candidate needs no ahead build. A single survivor
    /// of a replacement can need one on a different base.
    active: bool,
}

#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Failure {
    head: String,
    through: u64,
    seen: BTreeSet<String>,
}

fn key(repo: &str) -> String {
    format!("coord.ahead.{repo}")
}

async fn load(bus: &Bus, repo: &str) -> Result<(Snapshot, u64)> {
    let (entry, rev) = bus.state_last(&key(repo)).await?;
    let saved = entry
        .map(|e| serde_json::from_str(&e.value))
        .transpose()
        .map_err(|_| invalid("invalid coordinator ahead record"))?
        .unwrap_or_default();
    Ok((saved, rev))
}

pub(in crate::builds) async fn managed(bus: &Bus, repo: &str, pr: u64, head: &str) -> Result<bool> {
    let (saved, _) = load(bus, repo).await?;
    Ok(saved
        .targets
        .iter()
        .any(|t| t.pr == pr && t.expected.as_deref() == Some(head))
        || saved.failed.get(&pr).is_some_and(|f| f.head == head))
}

impl Coordinator {
    pub async fn look(
        &mut self,
        forge: &impl Forge,
        s: &Settings,
        bus: &Bus,
        sender: &Seat,
        repo: &str,
    ) -> Result<()> {
        if !s.gate_ahead(repo) {
            return Ok(());
        }
        let lock = LandLock::acquire_named(
            bus,
            &format!("lock.gate.ahead.{repo}"),
            sender.as_str(),
            Duration::ZERO,
        )
        .await?;
        let result = async {
            let (old, revision) = load(bus, repo).await?;
            let main = forge.main_head(repo).await?;
            let list = self.candidates.read(forge, s, bus, repo, &main).await?;
            if list.is_empty() && old.targets.is_empty() && old.failed.is_empty() {
                return Ok(());
            }
            let builds = GateBuilds::at_ready(sender.clone(), format!("{sender}, ahead"));
            let request = Replacement {
                bus,
                repo,
                lock: &lock,
                builds: &builds,
                recipe: recipe(bus, repo).await?,
                names: s.gate_rules(repo).verdicts,
            };
            let next = Box::pin(request.reconcile(forge, s, main, &list, &old)).await?;
            if next != old {
                lock.confirm("record clean queue").await?;
                bus.state_replace(
                    &key(repo),
                    &serde_json::to_string(&next).expect("queue encodes"),
                    revision,
                )
                .await?;
            }
            Ok(())
        }
        .await;
        lock.release().await;
        result
    }
}

impl Replacement<'_> {
    async fn reconcile(
        &self,
        forge: &impl Forge,
        s: &Settings,
        main: String,
        list: &[Candidate],
        old: &Snapshot,
    ) -> Result<Snapshot> {
        let repo = self.repo;
        let mut next = Snapshot {
            main,
            recipe: self.recipe,
            failed: old.failed.clone(),
            ..Snapshot::default()
        };
        // Keep a refusal across a transient hold or a missing sign-off.
        for &pr in old.failed.keys() {
            if !list.iter().any(|c| c.pr == pr) {
                let p = forge.land_pull(repo, pr).await?;
                if p.merged || p.state != "open" {
                    next.failed.remove(&pr);
                }
            }
        }
        for c in list {
            if let Some(f) = next.failed.get(&c.pr)
                && c.seq <= f.through
            {
                continue;
            }
            next.targets.push(Target {
                pr: c.pr,
                expected: Some(c.head.clone()),
            });
        }
        // A failure changes every following projection. Always start over
        // before considering another failure, even in the same look.
        loop {
            let changed =
                old.main != next.main || old.targets != next.targets || old.recipe != next.recipe;
            let mut report = if changed {
                let mut projection = project(forge, s, repo, &next.main, &next.targets).await?;
                revalidate(forge, repo, &next.main, &mut projection).await?;
                next.trees = projection
                    .positions
                    .iter()
                    .filter(|p| !p.skip)
                    .map(|p| (p.pr, p.tree.clone()))
                    .collect();
                projection
            } else {
                next.trees.clone_from(&old.trees);
                Report::default()
            };
            if let Some(pr) = self.failure(forge, s, list, &mut next).await? {
                next.targets.retain(|t| t.pr != pr);
                continue;
            }
            next.active = next.targets.len() >= 2 || (old.active && !next.targets.is_empty());
            if changed
                && (old.active || next.active)
                && !only_landing(forge, repo, old, &next).await?
            {
                revalidate(forge, repo, &next.main, &mut report).await?;
                Box::pin(Queue::default().replace(self, &next.targets, &mut report)).await?;
                for id in report.still_running {
                    tracing::info!(repo, id, "superseded ahead build still running");
                }
            }
            return Ok(next);
        }
    }

    async fn failure(
        &self,
        forge: &impl Forge,
        s: &Settings,
        list: &[Candidate],
        next: &mut Snapshot,
    ) -> Result<Option<u64>> {
        let repo = self.repo;
        for target in &next.targets {
            let pr = target.pr;
            let Some(tree) = next.trees.get(&pr) else {
                continue;
            };
            let c = list.iter().find(|c| c.pr == pr).expect("target from list");
            for name in &self.names {
                let want = Want {
                    repo,
                    pr,
                    name,
                    head: &c.head,
                    main: &next.main,
                    recipe: self.recipe,
                };
                for (raw, v) in tree_verdicts(self.bus, &want, true).await? {
                    if v.word != VerdictWord::Fail
                        || v.head != c.head
                        || v.tree.as_ref() != Some(tree)
                    {
                        continue;
                    }
                    let id = v.id.unwrap_or_else(|| raw.clone());
                    if next.failed.get(&pr).is_some_and(|f| f.seen.contains(&id)) {
                        continue;
                    }
                    // A verdict can arrive long after the projection. Recheck
                    // the entire prefix before telling anyone or dropping a PR.
                    for pin in next
                        .targets
                        .iter()
                        .take_while(|t| t.pr != pr)
                        .chain([target])
                    {
                        if let Head::Blocked(why) =
                            current_head(forge, repo, pin.pr, pin.expected.as_deref()).await?
                        {
                            return Err(Error::Locked(why));
                        }
                    }
                    if forge.main_head(repo).await? != next.main {
                        return Err(Error::Locked(format!("{repo}: main moved")));
                    }
                    self.lock.confirm("report ahead failure").await?;
                    if let Some(author) = &c.author(self.bus, repo).await? {
                        let failure = at_ready::Failure {
                            author,
                            head: &c.head,
                            main: &v.main,
                        };
                        at_ready::tell(self.bus, s, repo, pr, name, &failure, &raw).await?;
                    }
                    let f = next.failed.entry(pr).or_default();
                    f.head.clone_from(&c.head);
                    f.through = c.seq;
                    f.seen.insert(id);
                    return Ok(Some(pr));
                }
            }
        }
        Ok(None)
    }
}

async fn only_landing(
    forge: &impl Forge,
    repo: &str,
    old: &Snapshot,
    next: &Snapshot,
) -> Result<bool> {
    let Some((first, rest)) = old.targets.split_first() else {
        return Ok(false);
    };
    if old.main == next.main
        || old.recipe != next.recipe
        || rest != next.targets
        || rest
            .iter()
            .any(|t| old.trees.get(&t.pr) != next.trees.get(&t.pr))
    {
        return Ok(false);
    }
    let landed = forge.land_pull(repo, first.pr).await?;
    Ok(landed.merged && first.expected.as_ref() == Some(&landed.head))
}
