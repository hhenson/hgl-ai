//! Build a clean prefix on successive proposed bases without touching the train
//! or any branches. The only authority for a pass remains the ordinary gate.
use std::collections::BTreeSet;
use std::time::Duration;

use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::build::{BuildStatus, MAX_TRAIN_BASE, check_build_id, verdict_platform};

use super::{Dispatch, GateBuilds, LandingTrees, Requests, Want, store, store_err, verdict_for};
use crate::forge::{self, Forge};
use crate::train::history::{self, GitRead, Prediction, Projection};
use crate::{Error, Result, Settings, gate::VerdictResult, invalid, lock::LandLock};

#[derive(Clone, Debug)]
pub struct Target {
    pr: u64,
    expected: Option<String>,
}

impl std::str::FromStr for Target {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self> {
        let bad = || invalid("give a positive PR number or PR@HEAD with a full commit ID");
        let (number, expected) = match input.split_once('@') {
            Some((n, head)) => {
                hgl_ai_proto::check_head(head).map_err(|_| bad())?;
                (n, Some(head.to_string()))
            }
            None => (input, None),
        };
        let pr = number.parse().ok().filter(|n| *n > 0).ok_or_else(bad)?;
        Ok(Self { pr, expected })
    }
}

#[derive(Debug)]
pub struct Position {
    pub pr: u64,
    pub head: String,
    pub base: String,
    pub tree: String,
    pub states: Vec<VerdictResult>,
    parts: Vec<String>,
    skip: bool,
}

impl Position {
    fn want<'a>(&'a self, repo: &'a str, name: &'a str, recipe: u64) -> Want<'a> {
        Want {
            repo,
            pr: self.pr,
            name,
            head: &self.head,
            main: &self.base,
            recipe,
        }
    }
}

#[derive(Default, Debug)]
pub struct Report {
    pub positions: Vec<Position>,
    pub stopped: Option<String>,
    /// Obsolete builds that already started and will finish (hgl-ai#1755).
    pub still_running: Vec<String>,
}

async fn project(
    forge: &impl Forge,
    s: &Settings,
    repo: &str,
    targets: &[Target],
) -> Result<Report> {
    let main = forge.main_head(repo).await?;
    let mut report = Report::default();
    let mut heads = Vec::new();
    let mut seen = BTreeSet::new();
    for target in targets {
        let pr = target.pr;
        let p = forge.fetch_pr(repo, pr).await?;
        let reason = if !seen.insert(pr) {
            Some("listed twice")
        } else if p.merged || p.state != "open" {
            Some("not open")
        } else if p.draft {
            Some("draft")
        } else if target.expected.as_ref().is_some_and(|h| *h != p.head) {
            Some("head changed")
        } else {
            None
        };
        if let Some(reason) = reason {
            report.stopped = Some(format!("{repo} #{pr}: {reason}"));
            break;
        }
        heads.push((pr, p.head));
    }
    if heads.is_empty() {
        return Ok(report);
    }
    let header;
    let auth = if s.github_serves(repo) {
        GitRead::Github(forge.git_read_token())
    } else {
        header = forge::git_read_header(s, repo)?;
        GitRead::Header(&header)
    };
    let mut projection = Projection::fetch_as(&s.clone_url_for(repo), &main, &heads, auth).await?;
    let patterns = s.gate_rules(repo).verdicts_skip_paths;
    for (pr, head) in heads {
        if projection.parts.len() > MAX_TRAIN_BASE {
            report.stopped = Some(format!(
                "{repo} #{pr}: projected base exceeds {MAX_TRAIN_BASE} parts"
            ));
            break;
        }
        let base = projection.base.clone();
        let parts = projection.parts.clone();
        let conflict = || format!("{repo} #{pr}: merge conflict on {base}");
        let Some(tree) = projection.landing_tree(&head).await? else {
            report.stopped = Some(conflict());
            break;
        };
        if matches!(projection.advance(&head).await?, Prediction::Conflict(_)) {
            report.stopped = Some(conflict());
            break;
        }
        let skip = history::skips_paths(projection.url()?, &base, &head, &patterns).await?;
        report.positions.push(Position {
            pr,
            head,
            base,
            tree,
            parts,
            skip,
            states: Vec::new(),
        });
    }
    Ok(report)
}

/// The last queue this command saw. A sleeping --wait must never put back a
/// queue a newer invocation replaced.
#[derive(Default)]
pub struct Queue {
    revision: Option<u64>,
}

impl Queue {
    pub async fn poll(
        &mut self,
        forge: &impl Forge,
        s: &Settings,
        bus: &Bus,
        builds: &GateBuilds,
        repo: &str,
        targets: &[Target],
    ) -> Result<Report> {
        let names = s.gate_rules(repo).verdicts;
        if names.is_empty() {
            return Err(invalid(format!("{repo} names no local build verdicts")));
        }
        // Serialize replacements, never landings. Release between --wait polls.
        let lock = LandLock::acquire_named(
            bus,
            &format!("lock.gate.ahead.{repo}"),
            builds.sender.as_str(),
            Duration::from_secs(120),
        )
        .await?;
        let result = async {
            let key = format!("gate.ahead.{repo}");
            let (entry, revision) = bus.state_last(&key).await?;
            if self.revision.is_some_and(|r| r != revision) {
                return Err(Error::Locked(format!("{repo}: --ahead queue replaced")));
            }
            let previous: BTreeSet<String> = entry
                .map(|e| serde_json::from_str(&e.value))
                .transpose()
                .map_err(|_| invalid("unreadable build queue"))?
                .unwrap_or_default();
            let mut report = project(forge, s, repo, targets).await?;
            let recipe = store::recipe_get(bus, repo, None)
                .await
                .map_err(store_err)?
                .ok_or_else(|| invalid(format!("no recipe for {repo} on the hub")))?
                .revision;
            let mut pairs = BTreeSet::new();
            for pos in report.positions.iter().filter(|p| !p.skip) {
                for name in &names {
                    if let Some(platform) = verdict_platform(name) {
                        pairs.insert(pos.want(repo, name, recipe).pair(platform));
                    }
                }
            }
            // Cancel before forgetting, record before sending. After interruption
            // the next call retries cancellations and resumes each dispatch by ID.
            for pair in previous.difference(&pairs) {
                if let Some(id) = cancel_obsolete(bus, repo, pair, &lock).await? {
                    report.still_running.push(id);
                }
            }
            lock.confirm("replace build queue").await?;
            self.revision = Some(if previous == pairs {
                revision
            } else {
                bus.state_replace(
                    &key,
                    &serde_json::to_string(&pairs).expect("pairs encode"),
                    revision,
                )
                .await?
            });
            for pos in report.positions.iter_mut().filter(|p| !p.skip) {
                let mut scoped = builds.ahead(&pos.parts);
                scoped.at_ready = true;
                scoped.asked = builds.asked.clone();
                let trees = LandingTrees::new(String::new(), None);
                trees
                    .seen
                    .lock()
                    .unwrap()
                    .insert((pos.head.clone(), pos.base.clone()), Some(pos.tree.clone()));
                for name in &names {
                    let state = Box::pin(verdict_for(
                        bus,
                        Requests::Ahead(&scoped, &lock),
                        Some(&trees),
                        &pos.want(repo, name, recipe),
                    ))
                    .await?;
                    pos.states.push((name.clone(), state));
                }
            }
            Ok(report)
        }
        .await;
        lock.release().await;
        result
    }
}

/// Only a queued job owned by this repository's --ahead request may be
/// cancelled. If the builder wins the start CAS, report its ID instead.
async fn cancel_obsolete(
    bus: &Bus,
    repo: &str,
    pair: &str,
    lock: &LandLock,
) -> Result<Option<String>> {
    for _ in 0..16 {
        let Some(entry) = bus.state_get(pair).await? else {
            return Ok(None);
        };
        let d: Dispatch = serde_json::from_str(&entry.value)
            .map_err(|_| invalid("unreadable gate build request"))?;
        if !d.asked_ahead || d.repo.as_deref() != Some(repo) {
            return Ok(None);
        }
        let id = d.asked.id;
        check_build_id(&id)?;
        let Some(run) = store::run_get(bus, &id).await.map_err(store_err)? else {
            return Ok(None);
        };
        if run.status.is_final() {
            return Ok(None);
        }
        if run.repo != repo
            || run.head.as_ref() != Some(&d.asked.head)
            || run.base.as_ref() != Some(&d.asked.main)
            || run.issue != d.pr
        {
            return Err(invalid(format!("build {id} differs from its dispatch")));
        }
        // A landing may have taken over an interrupted dispatch while we
        // read the run. Recheck ownership before acting on that job ID.
        if bus
            .state_get(pair)
            .await?
            .is_none_or(|e| e.revision != entry.revision)
        {
            continue;
        }
        if run.status != BuildStatus::Queued {
            return Ok(Some(id));
        }
        lock.confirm("cancel obsolete queued build").await?;
        match store::cancel_queued(bus, &id).await {
            Ok(_) => return Ok(None),
            Err(
                store::StoreError::Bus(BusError::Conflict { .. }) | store::StoreError::Other(_),
            ) => continue,
            Err(e) => return Err(store_err(e)),
        }
    }
    Err(invalid("gate build kept changing during queue replacement"))
}
