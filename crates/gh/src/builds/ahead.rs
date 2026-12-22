//! Build a clean prefix on successive proposed bases without touching the train
//! or any branches. The only authority for a pass remains the ordinary gate.
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::build::{
    BuildStatus, MAX_TRAIN_BASE, Platform, check_build_id, verdict_platform,
};

use super::{Dispatch, GateBuilds, LandingTrees, Requests, Want, store, store_err, verdict_for};
use crate::forge::{self, Forge};
use crate::land::history::{self, GitRead, Prediction, Projection};
use crate::{Error, Result, Settings, gate::VerdictResult, invalid, lock::LandLock};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Target {
    pr: u64,
    expected: Option<String>,
}

impl From<u64> for Target {
    fn from(pr: u64) -> Self {
        Self { pr, expected: None }
    }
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

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Part {
    pub pr: u64,
    pub head: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Position {
    pub pr: u64,
    pub head: String,
    pub base: String,
    pub tree: String,
    /// Root tree of `base` (hgl-ai#2932). Absent from a position saved before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_tree: Option<String>,
    #[serde(skip)]
    pub states: Vec<VerdictResult>,
    parts: Vec<String>,
    #[serde(default)]
    pub(super) base_main: Option<String>,
    #[serde(default)]
    pub(super) ahead: Vec<Part>,
    skip: bool,
    /// Whether this landing tree is a release cut, read where its projection was at hand
    /// (hgl-ai#2441): the position's reader has no Git remote. A path exemption never
    /// stands for a cut or for a change that could not be classified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) release: Option<crate::gate::release::Cut>,
}

impl Position {
    fn trees(&self) -> LandingTrees {
        let trees = LandingTrees::local(String::new());
        trees.seen.lock().unwrap().insert(
            (self.head.clone(), self.base.clone()),
            Some(self.tree.clone()),
        );
        trees.remember_base(&self.base, self.base_tree.clone());
        if let Some(cut) = &self.release {
            trees.seed_cut(&self.head, &self.base, cut.clone());
        }
        trees
    }

    /// The state of a verdict of this position as the gate accepts it (hgl-ai#2441): a
    /// reduced pass is none of a release cut. A position saved before its classification
    /// was kept stands as no cut.
    fn judge(&self, state: super::VerdictState) -> super::VerdictState {
        match &self.release {
            Some(cut) => crate::gate::release::judge(state, cut),
            None => state,
        }
    }

    /// Keep of the judged `found` values of this position's tree the passes it accepts.
    fn passes_held(&self, found: &mut Vec<(String, hgl_ai_proto::build::VerdictValue)>) {
        if let Some(cut) = &self.release {
            super::passes_held(found, cut);
        }
    }

    fn want<'a>(&'a self, repo: &'a str, name: &'a str, recipe: u64) -> Want<'a> {
        Want {
            forge: None,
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
    pub messages: Vec<String>,
    pub positions: Vec<Position>,
    pub stopped: Option<String>,
    /// The coordinator can refresh stale pins or refill work on a later look.
    pub awaiting_refill: bool,
    /// The approved landing order this report was read against.
    pub order: Vec<u64>,
    pin_changed: bool,
    /// Obsolete builds that already started and will finish (hgl-ai#1755).
    pub still_running: Vec<String>,
}

enum Head {
    Current {
        head: String,
        draft: bool,
        held: bool,
    },
    Blocked(String),
}

impl Head {
    /// A held PR can still request a standalone check, but it cannot
    /// contribute to the base of a coordinator gate.
    fn prefix_block(self, repo: &str, pr: u64) -> Option<String> {
        match self {
            Self::Blocked(reason) => Some(reason),
            Self::Current { held: true, .. } => Some(format!("{repo} #{pr}: held")),
            Self::Current { .. } => None,
        }
    }
}

/// Missing, closed, draft and moved PRs end the prefix. A failed read
/// leaves the previous queue intact.
async fn current_head(
    forge: &impl Forge,
    repo: &str,
    pr: u64,
    expected: Option<&str>,
    allow_draft: bool,
) -> Result<Head> {
    let reason = match forge.fetch_pr(repo, pr).await {
        Err(e) if crate::land::queue::missing(&e) => "not found",
        Err(e) => return Err(e),
        Ok(p) if p.merged || p.state != "open" => "not open",
        Ok(p) if p.draft && !allow_draft => "draft",
        Ok(p) if expected.is_some_and(|h| h != p.head) => "head changed",
        Ok(p) => {
            return Ok(Head::Current {
                head: p.head,
                draft: p.draft,
                held: p.held,
            });
        }
    };
    Ok(Head::Blocked(format!("{repo} #{pr}: {reason}")))
}

async fn fetch_projection(
    forge: &impl Forge,
    s: &Settings,
    repo: &str,
    main: &str,
    heads: &[(u64, String)],
) -> Result<Projection> {
    let header;
    let auth = if s.github_serves(repo) {
        GitRead::Github(forge.git_read_token())
    } else {
        header = forge::git_read_header(s, repo)?;
        GitRead::Header(&header)
    };
    Projection::fetch_as(&s.clone_url_for(repo), main, heads, auth).await
}

async fn project(
    forge: &impl Forge,
    bus: &Bus,
    s: &Settings,
    repo: &str,
    main: &str,
    targets: &[Target],
    recipe: u64,
) -> Result<Report> {
    let mut report = Report::default();
    let mut heads = Vec::new();
    let mut seen = BTreeSet::new();
    for target in targets {
        let pr = target.pr;
        if !seen.insert(pr) {
            report.stopped = Some(format!("{repo} #{pr}: listed twice"));
            break;
        }
        match current_head(forge, repo, pr, target.expected.as_deref(), false).await? {
            Head::Current { head, .. } => heads.push((pr, head)),
            Head::Blocked(reason) => {
                report.pin_changed = true;
                report.stopped = Some(reason);
                break;
            }
        }
    }
    if heads.is_empty() {
        return Ok(report);
    }
    let mut projection = fetch_projection(forge, s, repo, main, &heads).await?;
    let patterns = s.gate_rules(repo).verdicts_skip_paths;
    let mut ahead: Vec<Part> = Vec::new();
    let mut heads = heads.into_iter().peekable();
    while let Some((pr, head)) = heads.next() {
        if projection.parts.len() > MAX_TRAIN_BASE {
            report.stopped = Some(format!(
                "{repo} #{pr}: projected base exceeds {MAX_TRAIN_BASE} parts"
            ));
            break;
        }
        let base = projection.base.clone();
        let parts = projection.parts.clone();
        let Some(tree) = projection.landing_tree(&head).await? else {
            report.stopped = Some(format!("{repo} #{pr}: merge conflict on {base}"));
            break;
        };
        // Only a proof for reuse: unread, the ordinary gate still judges the position.
        let base_tree = projection.landing_tree(&base).await.ok().flatten();
        let url = projection.url()?;
        let cut = crate::gate::release::position_cut(bus, url, repo, &head, &base, recipe).await?;
        let skip = cut == crate::gate::release::Cut::No
            && history::skips_paths(url, &base, &head, &patterns).await?;
        let pos = Position {
            pr,
            head,
            base,
            tree,
            base_tree,
            parts,
            base_main: (!ahead.is_empty()).then(|| main.to_owned()),
            ahead: ahead.clone(),
            skip,
            release: Some(cut),
            states: Vec::new(),
        };
        // The builder replays predecessor merges head-first. Even a clean
        // replay can differ from the base-first landing (e.g. merge=union).
        // Keep this PR's build but never give that base to a follower.
        if let Some((next, _)) = heads.peek() {
            let agrees = match projection.advance(&pos.head).await? {
                Prediction::Contained => true,
                Prediction::Clean(projected) => projected == pos.tree,
                Prediction::Conflict(_) => false,
            };
            if !agrees {
                report.stopped = Some(format!(
                    "{repo} #{next}: projected base after #{pr} differs from its landing tree"
                ));
                report.positions.push(pos);
                break;
            }
        }
        ahead.push(Part {
            pr,
            head: pos.head.clone(),
        });
        report.positions.push(pos);
    }
    Ok(report)
}

/// Git fetch and projection can take long enough for a push, closure or
/// draft conversion. Even unpinned targets must still have the projected HEAD.
async fn revalidate(
    forge: &impl Forge,
    repo: &str,
    main: &str,
    report: &mut Report,
    coordinator: bool,
) -> Result<()> {
    for (i, pos) in report.positions.iter().enumerate() {
        let current = current_head(forge, repo, pos.pr, Some(&pos.head), false).await?;
        let reason = match current {
            Head::Current { .. } if !coordinator => None,
            other => other.prefix_block(repo, pos.pr),
        };
        if let Some(reason) = reason {
            report.pin_changed = true;
            report.positions.truncate(i);
            report.stopped = Some(reason);
            break;
        }
    }
    confirm_main(forge, repo, main).await
}

async fn confirm_main(forge: &impl Forge, repo: &str, main: &str) -> Result<()> {
    if forge.main_head(repo).await? != main {
        return Err(Error::Locked(format!(
            "{repo}: main moved during projection"
        )));
    }
    Ok(())
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Record {
    #[serde(default)]
    coordinator: bool,
    /// Include pins and blocked followers, even when the buildable prefix
    /// has exactly the same pairs as a different request.
    #[serde(default)]
    targets: Vec<Target>,
    /// Keep the tree at each place in the same revision as its head,
    /// including path skips and jobs shared across exact pairs.
    #[serde(default)]
    position_trees: BTreeMap<u64, String>,
    pairs: BTreeSet<String>,
    /// Projected trees, including queued jobs with no checkout yet.
    #[serde(default)]
    trees: BTreeMap<String, String>,
    /// Superseded pair -> build ID. Keep these recoverable even if dispatch
    /// fails after the replacement or the client exits before printing.
    running: BTreeMap<String, String>,
}

/// The last queue this command saw. A sleeping --wait must never put back a
/// queue a newer invocation replaced.
#[derive(Default)]
pub struct Queue {
    revision: Option<u64>,
}

/// Only the coordinator has inspected both the original and live bases.
struct Refill<'a> {
    active: &'a active::Active,
    missing: BTreeMap<(u64, Platform), Position>,
    /// Even identical pins need a new H1 revision to commit a return.
    readmitting: bool,
    /// Main moved: stop running jobs that left the projection (hgl-ai#2617).
    /// Their trees are on a superseded main and can never be landed.
    superseded_main: bool,
    /// The previous projection's pairs that still have a live job. A queue
    /// that never recorded them (a lone reused Ready gate) still retires them.
    stale: BTreeSet<String>,
}

#[cfg(all(test, feature = "integration-tests"))]
tokio::task_local! {
    pub(crate) static RELEASE_AFTER_LEADER: std::cell::Cell<Option<hgl_ai_bus::Lease>>;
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
            let main = forge.main_head(repo).await?;
            let request = Replacement::new(bus, repo, builds, &lock, names).await?;
            if s.gate_ahead(repo) {
                return Box::pin(request.join(forge, s, &main, targets)).await;
            }
            let mut report = project(forge, bus, s, repo, &main, targets, request.recipe).await?;
            revalidate(forge, repo, &main, &mut report, false).await?;
            self.replace(forge, &request, targets, &mut report, None)
                .await?;
            Ok(report)
        }
        .await;
        lock.release().await;
        result
    }

    async fn replace(
        &mut self,
        forge: &dyn super::OpenHead,
        request: &Replacement<'_>,
        targets: &[Target],
        report: &mut Report,
        refill: Option<&Refill<'_>>,
    ) -> Result<()> {
        let Replacement {
            bus,
            repo,
            builds,
            lock,
            ref names,
            recipe,
            ..
        } = *request;
        let key = format!("gate.ahead.{repo}");
        let (entry, revision) = bus.state_last(&key).await?;
        if self.revision.is_some_and(|r| r != revision) {
            return Err(Error::Locked(format!("{repo}: --ahead queue replaced")));
        }
        let previous: Record = entry
            .map(|e| serde_json::from_str(&e.value))
            .transpose()
            .map_err(|_| invalid("unreadable build queue"))?
            .unwrap_or_default();
        let mut pairs = BTreeSet::new();
        let mut projected = BTreeMap::new();
        let mut building = BTreeMap::new();
        for pos in report.positions.iter().filter(|p| !p.skip) {
            for name in names {
                if let Some(platform) = verdict_platform(name) {
                    let position = refill
                        .and_then(|r| r.missing.get(&(pos.pr, platform)))
                        .unwrap_or(pos);
                    let want = position.want(repo, name, recipe);
                    let mut pair = want.pair(platform);
                    if let Some((original, id)) =
                        refill.and_then(|r| r.active.matching(&want, platform, &pos.tree))
                    {
                        building.insert((pos.pr, platform, pos.tree.clone()), id.to_string());
                        pair = original.to_owned();
                    }
                    projected.insert(pair.clone(), pos.tree.clone());
                    pairs.insert(pair);
                }
            }
        }
        // Cancel before forgetting, record before sending. After interruption
        // the next call retries cancellations and resumes each dispatch by ID.
        let stale = refill.map(|r| &r.stale);
        let removed = previous
            .pairs
            .iter()
            .chain(
                stale
                    .into_iter()
                    .flatten()
                    .filter(|p| !previous.pairs.contains(*p)),
            )
            .filter(|pair| !pairs.contains(*pair))
            .map(|pair| (pair, None));
        let pending = previous
            .running
            .iter()
            .filter(|(pair, _)| !pairs.contains(*pair))
            .map(|(pair, id)| (pair, Some(id.as_str())));
        let mut running = BTreeMap::new();
        let stop = refill.is_some_and(|r| r.superseded_main) && builds.at_ready;
        let stop = stop.then_some(builds);
        for (pair, expected) in removed.chain(pending) {
            if let Some(id) =
                cancel_obsolete(bus, repo, pair, expected, lock, builds.at_ready, stop).await?
            {
                report.still_running.push(id.clone());
                running.insert(pair.clone(), id);
            }
        }
        lock.confirm("replace build queue").await?;
        let position_trees = report
            .positions
            .iter()
            .map(|p| (p.pr, p.tree.clone()))
            .collect();
        self.revision = Some(
            if !refill.is_some_and(|r| r.readmitting)
                && previous.targets == targets
                && previous.position_trees == position_trees
                && previous.pairs == pairs
                && previous.trees == projected
                && previous.running == running
                && previous.coordinator == builds.at_ready
            {
                revision
            } else {
                bus.state_replace(
                    &key,
                    &serde_json::to_string(&Record {
                        coordinator: builds.at_ready,
                        targets: targets.to_vec(),
                        position_trees,
                        pairs,
                        trees: projected,
                        running,
                    })
                    .expect("queue encodes"),
                    revision,
                )
                .await?
            },
        );
        let mut deferred = BTreeSet::new();
        for pos in report.positions.iter_mut().filter(|p| !p.skip) {
            for name in names {
                let platform = verdict_platform(name);
                if platform.is_some_and(|p| deferred.contains(&p)) {
                    continue;
                }
                let key = platform.map(|platform| (pos.pr, platform, pos.tree.clone()));
                if let Some(id) = key.as_ref().and_then(|k| building.get(k)) {
                    pos.states
                        .push((name.clone(), super::VerdictState::Building(id.clone())));
                    continue;
                }
                let position = match refill {
                    Some(r) => match platform.and_then(|p| r.missing.get(&(pos.pr, p))) {
                        Some(position) => position,
                        None => continue,
                    },
                    None => &*pos,
                };
                let mut scoped = builds.ahead(&position.parts);
                // An explicit --ahead without a coordinator can still queue.
                scoped.spare_only = refill.is_some();
                scoped.at_ready = true;
                scoped.asked = builds.asked.clone();
                let trees = position.trees();
                let state = Box::pin(super::try_verdict_for(
                    bus,
                    Requests::Ahead(&scoped, lock),
                    Some(&trees),
                    &Want {
                        forge: Some(forge),
                        ..position.want(repo, name, recipe)
                    },
                ))
                .await?;
                #[cfg(all(test, feature = "integration-tests"))]
                if let Ok(Some(lease)) = RELEASE_AFTER_LEADER.try_with(std::cell::Cell::take) {
                    assert!(lease.release().await.unwrap());
                }
                let Some(state) = state else {
                    deferred.insert(platform.expect("platform lease"));
                    continue;
                };
                if refill.is_some()
                    && let Some(key) = key
                    && let super::VerdictState::Building(id) = &state
                {
                    building.insert(key, id.clone());
                }
                pos.states.push((name.clone(), state));
            }
        }
        Ok(())
    }
}

pub(super) struct Replacement<'a> {
    bus: &'a Bus,
    repo: &'a str,
    builds: &'a GateBuilds,
    lock: &'a LandLock,
    names: Vec<String>,
    recipe: u64,
    base_required: BTreeSet<Platform>,
}

impl<'a> Replacement<'a> {
    pub(super) async fn new(
        bus: &'a Bus,
        repo: &'a str,
        builds: &'a GateBuilds,
        lock: &'a LandLock,
        names: Vec<String>,
    ) -> Result<Self> {
        let stored = store::recipe_get(bus, repo, None)
            .await
            .map_err(store_err)?
            .ok_or_else(|| invalid(format!("no recipe for {repo} on the hub")))?;
        let base_required = names
            .iter()
            .filter_map(|name| verdict_platform(name))
            .filter(|&p| super::requires_base(&stored.recipe, Some(p)))
            .collect();
        Ok(Self {
            bus,
            repo,
            builds,
            lock,
            names,
            recipe: stored.revision,
            base_required,
        })
    }

    /// Manual and Ready admission each hold the queue lease. Order the
    /// scan after any previous owner's last possible delivery, including
    /// an in-flight send to a different builder (GateBuilds::dispatch).
    async fn admission_scan(&self, forge: &impl Forge, record: &Record) -> Result<active::Active> {
        self.bus.reserve_note_position().await?;
        active::Active::read(self.bus, forge, None, self, record).await
    }

    /// A manual request may already have sent this tree for a different pair.
    /// Keep Ready on actual main and leave exact-pair recovery to the gate.
    pub(super) async fn ready(
        &self,
        forge: &impl Forge,
        trees: &LandingTrees,
        pr: u64,
        head: &str,
        main: &str,
    ) -> Result<Vec<VerdictResult>> {
        let (bus, repo, recipe) = (self.bus, self.repo, self.recipe);
        let requests = Requests::Ready(self.builds, self.lock);
        let active = Box::pin(self.admission_scan(forge, &Record::default())).await?;
        let mut states = Vec::new();
        for name in &self.names {
            let want = Want {
                forge: Some(forge),
                repo,
                pr,
                name,
                head,
                main,
                recipe,
            };
            let state = if let Some((id, source)) = active.other_pair(&want, trees).await {
                match Box::pin(verdict_for(bus, Requests::InspectAhead, Some(trees), &want)).await?
                {
                    super::VerdictState::Missing(_) => {
                        self.builds
                            .reused
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(name.clone(), source.clone());
                        super::VerdictState::Building(id.into())
                    }
                    state => state,
                }
            } else {
                Box::pin(verdict_for(bus, requests, Some(trees), &want)).await?
            };
            states.push((name.clone(), state));
        }
        Ok(states)
    }
}

mod active;
mod coordinator;
pub use coordinator::Coordinator;
pub(super) use coordinator::{defer_ready, managed};

/// Only a queued job owned by this repository's --ahead request may be
/// cancelled. If the builder wins the start CAS, report its ID instead.
/// With `stop`, also ask the builder to stop a running coordinator job: its
/// tree was projected on a main that has since moved (hgl-ai#2617).
async fn cancel_obsolete(
    bus: &Bus,
    repo: &str,
    pair: &str,
    expected_id: Option<&str>,
    lock: &LandLock,
    coordinator: bool,
    stop: Option<&GateBuilds>,
) -> Result<Option<String>> {
    for _ in 0..16 {
        let Some(entry) = bus.state_get(pair).await? else {
            return Ok(None);
        };
        let d: Dispatch = serde_json::from_str(&entry.value)
            .map_err(|_| invalid("unreadable gate build request"))?;
        if d.repo.as_deref() != Some(repo) {
            return Ok(None);
        }
        // On a superseded main, also a running Ready job the queue reused.
        // A landing that adopted either kind clears its ownership.
        let owned = stop.and_then(|_| d.owned());
        if !d.asked_ahead && owned.is_none() {
            return Ok(None);
        }
        let id = d.asked.id.clone();
        if expected_id.is_some_and(|expected| expected != id) {
            return Ok(None);
        }
        check_build_id(&id)?;
        let Some((run, revision)) = store::run_revision(bus, &id).await.map_err(store_err)? else {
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
        if run.status == BuildStatus::Running
            && let (Some(builds), Some(attempt)) = (stop, &owned)
        {
            let retire = Retire {
                pair,
                dispatch: &d,
                dispatch_revision: entry.revision,
                attempt,
                run_revision: revision,
            };
            if retire.stop(bus, lock, builds, &run).await? {
                continue;
            }
            return Ok(Some(id));
        }
        if run.status == BuildStatus::Queued
            && !d.asked_ahead
            && let (Some(_), Some(attempt)) = (stop, &owned)
        {
            // A queued Ready delivery the queue reused. As a Ready
            // supersession does, fence unsent adoption, then compete with
            // the builder's claim on exactly the queued revision.
            if !d.sent {
                let fenced = Dispatch {
                    sent: true,
                    recover_send: true,
                    ..d.clone()
                };
                match super::save_dispatch(bus, pair, &fenced, entry.revision, Some(lock)).await {
                    Ok(_) => {}
                    Err(Error::Bus(BusError::Conflict { .. })) => continue,
                    Err(e) => return Err(e),
                }
            }
            lock.confirm("cancel obsolete queued Ready build").await?;
            debug_assert_eq!(attempt.id, id);
            match store::cancel_queued_revision_for(bus, run, revision, store::SUPERSEDED).await {
                Ok(_) => return Ok(None),
                Err(store::StoreError::Bus(BusError::Conflict { .. })) => continue,
                Err(e) => return Err(store_err(e)),
            }
        }
        if run.status != BuildStatus::Queued || !d.asked_ahead {
            return Ok((run.status != BuildStatus::Queued).then_some(id));
        }
        lock.confirm("cancel obsolete queued build").await?;
        let reason = if coordinator {
            store::SUPERSEDED
        } else {
            store::CANCELLED
        };
        match store::cancel_queued_revision_for(bus, run, revision, reason).await {
            Ok(_) => return Ok(None),
            Err(store::StoreError::Bus(BusError::Conflict { .. })) => continue,
            Err(e) => return Err(store_err(e)),
        }
    }
    Err(invalid("gate build kept changing during queue replacement"))
}

/// A running coordinator job on a superseded main (hgl-ai#2617).
struct Retire<'a> {
    pair: &'a str,
    dispatch: &'a Dispatch,
    dispatch_revision: u64,
    attempt: &'a super::Attempt,
    run_revision: u64,
}

#[cfg(all(test, feature = "integration-tests"))]
tokio::task_local! {
    /// Runs between the retirement fence and the stop.
    pub(crate) static AFTER_RETIRING_FENCE:
        std::cell::Cell<Option<futures::future::BoxFuture<'static, ()>>>;
}

impl Retire<'_> {
    /// Fence the dispatch as retiring before asking the builder to stop, as a
    /// Ready supersession does. A landing that adopts first moves the dispatch
    /// and the fence fails. A landing after the fence must restore the
    /// retirement, which rewrites the run, and the stop fails on its
    /// revision. Either way the caller rereads (true). A refused stop (an
    /// older builder) keeps the job tracked; a bus or lease fault propagates,
    /// so the look checkpoints no new main and retries the stop.
    async fn stop(
        &self,
        bus: &Bus,
        lock: &LandLock,
        builds: &GateBuilds,
        run: &hgl_ai_proto::build::Summary,
    ) -> Result<bool> {
        if store::cancelling(run) {
            return Ok(false);
        }
        // Reacquire even an existing mark from an interrupted stop: a
        // restoration may have rewritten the run and not yet cleared it.
        let mut fenced = self.dispatch.clone();
        fenced.retiring = true;
        match super::save_dispatch(bus, self.pair, &fenced, self.dispatch_revision, Some(lock))
            .await
        {
            Ok(_) => {}
            Err(Error::Bus(BusError::Conflict { .. })) => return Ok(true),
            Err(e) => return Err(e),
        }
        #[cfg(all(test, feature = "integration-tests"))]
        if let Ok(Some(hook)) = AFTER_RETIRING_FENCE.try_with(std::cell::Cell::take) {
            hook.await;
        }
        lock.confirm("stop build on a superseded main").await?;
        let reason = format!("cancelled by {}", builds.sender);
        let attempt = self.attempt;
        let result = store::cancel_checked(
            bus,
            &attempt.id,
            Some(self.run_revision),
            Some(&reason),
            |run, _| {
                std::future::ready(Ok(super::at_ready::coordinator_run(&fenced, attempt, run)))
            },
        )
        .await;
        match result {
            Ok(_) => Ok(false),
            Err(store::StoreError::Bus(BusError::Conflict { .. })) => Ok(true),
            Err(store::StoreError::Other(e)) => {
                tracing::info!(id = attempt.id, "superseded ahead build not stopped: {e}");
                Ok(false)
            }
            Err(e) => Err(store_err(e)),
        }
    }
}
