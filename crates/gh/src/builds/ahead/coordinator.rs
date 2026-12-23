//! One persistent queue per repository. Hold H1's lease from reading
//! the candidates through recording a completed replacement. An interrupted
//! replacement resumes through H1's durable dispatch IDs.
use hgl_ai_proto::{
    Seat,
    build::{VerdictValue, VerdictWord},
};
use serde::{Deserialize, Serialize};

use super::*;
use crate::builds::{VerdictState, at_ready, reuse, tree_verdicts};
use crate::gate::order::Preference;
use crate::land::check::{Candidate, Candidates, WAITING_TO_JOIN};
use crate::meter::Spans;

mod manual;
mod order;

#[derive(Default)]
pub struct Coordinator {
    candidates: Candidates,
}

#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Snapshot {
    main: String,
    /// Manual gates must not borrow a projection from before an order edit.
    order_revision: u64,
    train_revision: u64,
    /// Whether the coordinator read the train. Manual gates follow this, not
    /// their own config, so a caller with a different `train` flag cannot
    /// disagree with the projection (hgl-ai#2463).
    train: bool,
    recipe: u64,
    targets: Vec<Target>,
    /// The buildable prefix, excluding path skips. A landing can change
    /// every base commit without changing any of these trees.
    positions: Vec<Position>,
    /// After a landing we can have two exact keys for one tree: the
    /// retained dispatch's base and the base the gate now sees.
    live_bases: BTreeMap<u64, String>,
    #[serde(default)]
    live_positions: Vec<Position>,
    /// Parts for every projected base whose tree is still active, so
    /// delayed failures from earlier projections can still name main and
    /// the preceding PR heads.
    #[serde(default)]
    bases: BTreeMap<String, BaseParts>,
    names: Vec<String>,
    skip_paths: Vec<String>,
    queue_revision: u64,
    failed: BTreeMap<u64, Failure>,
    /// Only the builder can stop its steps and publish the terminal result.
    stopping: BTreeSet<String>,
    /// A lone candidate joins when the coordinator claims its first build.
    /// Once active the queue owns all survivors until it empties.
    active: bool,
}

#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Failure {
    /// Keep handled IDs after admission without making every later main
    /// advance require another standalone pass.
    readmitted: bool,
    /// H1 revision observed when recording the failure, before eviction.
    ejected_at: Option<u64>,
    /// Recheck the verdict without projecting this same rejected tail again.
    rejected: Option<Position>,
    stream: String,
    pending: BTreeMap<String, Notice>,
    head: String,
    through: u64,
    seen: BTreeSet<String>,
}

#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct BaseParts {
    trees: BTreeSet<String>,
    main: String,
    ahead: Vec<Part>,
}

fn record_bases(bases: &mut BTreeMap<String, BaseParts>, positions: &[Position]) {
    for pos in positions {
        let Some(main) = &pos.base_main else {
            continue;
        };
        if pos.ahead.is_empty() {
            continue;
        }
        let entry = bases.entry(pos.base.clone()).or_insert_with(|| BaseParts {
            trees: BTreeSet::new(),
            main: main.clone(),
            ahead: pos.ahead.clone(),
        });
        entry.trees.insert(pos.tree.clone());
        entry.main.clone_from(main);
        entry.ahead.clone_from(&pos.ahead);
    }
}

#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Notice {
    name: String,
    raw: String,
    base: String,
    tree: String,
    base_main: Option<String>,
    ahead: Vec<Part>,
}

fn key(repo: &str) -> String {
    format!("coord.ahead.{repo}")
}

/// The preference can include held, unreviewed or ejected PRs. Name the
/// first discrepancy in the log before admission and in manual gate output.
fn divergence(preferred: &[u64], positions: &[Position]) -> Option<String> {
    let (i, pr) = preferred
        .iter()
        .enumerate()
        .find(|(i, pr)| positions.get(*i).map(|p| p.pr) != Some(**pr))?;
    let actual = positions.get(i).map_or_else(
        || "the buildable queue ends here".to_owned(),
        |pos| format!("the coordinator projects #{}", pos.pr),
    );
    Some(format!(
        "Approved order has #{pr} at position {} but {actual}",
        i + 1
    ))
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

impl Snapshot {
    fn matches_order(&self, order: &Preference) -> bool {
        self.order_revision == order.revision && self.train_revision == order.train_revision
    }
}

/// Both the resume hint and the decision under the queue lease must defer
/// on an unreadable or changing local projection. Bus failures still propagate.
pub(in crate::builds) async fn defer_ready(
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
    train: bool,
) -> Result<bool> {
    match projected_or_dropped(bus, repo, pr, head, train).await {
        Err(e @ (Error::Invalid(_) | Error::Locked(_))) => {
            tracing::warn!(
                repo,
                pr,
                "deferring Ready until the projection is readable: {e}"
            );
            Ok(true)
        }
        result => result,
    }
}

/// H1 can precede the coordinator checkpoint. Ejected heads outside both
/// projections still need standalone proof. The controller's order supplies
/// membership (hgl-ai#2617), so an ordered PR waits for its stacked gate even
/// before the projection catches up with an order edit.
async fn projected_or_dropped(
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
    train: bool,
) -> Result<bool> {
    let preference = Preference::for_gate(bus, repo, train).await?;
    if (train && preference.dropped(pr, head)) || preference.prs.contains(&pr) {
        return Ok(true);
    }
    let (saved, _) = load(bus, repo).await?;
    let matches = |t: &Target| t.pr == pr && t.expected.as_deref() == Some(head);
    let (entry, revision) = bus.state_last(&format!("gate.ahead.{repo}")).await?;
    if revision != saved.queue_revision
        && let Some(entry) = entry
    {
        let record: Record =
            serde_json::from_str(&entry.value).map_err(|_| invalid("unreadable build queue"))?;
        if record.coordinator {
            return Ok(record.targets.iter().any(matches));
        }
    }
    Ok(saved.targets.iter().any(matches))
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
        // Every few seconds: log only what takes a second or more.
        let spans = Spans::new("gate builds ahead", Duration::from_secs(1));
        let result = async {
            let (mut old, revision) = load(bus, repo).await?;
            let main = forge.main_head(repo).await?;
            let preference = Preference::for_gate(bus, repo, s.train_allowed(repo)).await?;
            if !old.matches_order(&preference)
                && !old.positions.is_empty()
                && let Some(message) = divergence(&preference.prs, &old.positions)
            {
                tracing::warn!(
                    repo,
                    order_revision = preference.revision,
                    "Replacing stale projection. {message}"
                );
            }
            let read = self
                .candidates
                .read(forge, s, bus, repo, &main, &preference);
            let list = spans.time("candidates", repo, Box::pin(read)).await?;
            let (entry, queue_revision) = bus.state_last(&format!("gate.ahead.{repo}")).await?;
            let record = entry
                .map(|e| serde_json::from_str::<Record>(&e.value))
                .transpose()
                .map_err(|_| invalid("unreadable build queue"))?;
            // H1 can commit before we checkpoint. Even a return to the old
            // list (including an empty one) must retire the intervening jobs.
            let mut record = record.unwrap_or_default();
            let drift =
                queue_revision != old.queue_revision && (old.active || !record.targets.is_empty());
            // A failed first dispatch can leave a recorded queue inactive.
            let recorded =
                record.coordinator && (!record.targets.is_empty() || !record.running.is_empty());
            if !drift
                && old.matches_order(&preference)
                // A flipped train flag needs one save even with revision 0 on both sides.
                && old.train == s.train_allowed(repo)
                && list.is_empty()
                && old.targets.is_empty()
                && old.failed.is_empty()
                && old.stopping.is_empty()
                && !recorded
            {
                return Ok(());
            }
            let builds = GateBuilds::at_ready(sender.clone(), format!("{sender}, ahead"));
            let request =
                Replacement::new(bus, repo, &builds, &lock, s.gate_rules(repo).verdicts).await?;
            // A queue saved before #1988 has no per-pair trees.
            for pos in old.positions.iter().chain(&old.live_positions) {
                for name in &old.names {
                    if let Some(platform) = verdict_platform(name) {
                        record.trees.insert(
                            pos.want(repo, name, old.recipe).pair(platform),
                            pos.tree.clone(),
                        );
                    }
                }
            }
            let active = Box::pin(active::Active::read(
                bus,
                forge,
                Some((&lock, &self.candidates.open)),
                &request,
                &record,
            ))
            .await?;
            let mut round = Round {
                revision,
                forge,
                s,
                preference,
                list: &list,
                stream: self.candidates.stream().to_owned(),
                candidates: &mut self.candidates,
                recorded,
                queue_revision,
                interrupted: (drift && record.coordinator).then_some(&record),
                pins: BTreeMap::new(),
                spans: &spans,
            };
            let next =
                Box::pin(request.reconcile(&mut round, main, &mut old, drift, active)).await?;
            if next != old {
                round.confirm_order(bus, repo).await?;
                request.save(&next, &mut round.revision).await?;
            }
            Ok(())
        }
        .await;
        lock.release().await;
        result
    }
}

struct Round<'a, F> {
    revision: u64,
    forge: &'a F,
    s: &'a Settings,
    preference: Preference,
    list: &'a [Candidate],
    stream: String,
    candidates: &'a mut Candidates,
    recorded: bool,
    queue_revision: u64,
    interrupted: Option<&'a Record>,
    /// The pins this look has read for its projections.
    pins: BTreeMap<Target, String>,
    spans: &'a Spans,
}

impl<F: Forge> Round<'_, F> {
    /// Project `targets` in the checkout the candidates were judged in, which holds main
    /// and every open head.
    async fn project(
        &mut self,
        request: &Replacement<'_>,
        main: &str,
        targets: &[Target],
    ) -> Result<Report> {
        let repo = request.repo;
        let (heads, mut report) = pins(self.forge, repo, targets, &mut self.pins).await?;
        if heads.is_empty() {
            return Ok(report);
        }
        let patterns = self.s.gate_rules(repo).verdicts_skip_paths;
        let (dir, walked) = self
            .candidates
            .walked(repo)
            .ok_or_else(|| invalid("no checkout of the queue"))?;
        let scratch = Scratch {
            path: dir.path(),
            bus: request.bus,
            repo,
            recipe: request.recipe,
            patterns: &patterns,
        };
        walked
            .under(request.recipe, &patterns)
            .walk(&scratch, repo, main, heads, &mut report)
            .await?;
        Ok(report)
    }

    async fn confirm_order(&self, bus: &Bus, repo: &str) -> Result<()> {
        if Preference::for_gate(bus, repo, self.s.train_allowed(repo)).await? != self.preference {
            return Err(Error::Locked(format!(
                "{repo}: landing order changed during projection"
            )));
        }
        Ok(())
    }

    /// Holds, receipt changes and loss of sign-off need no head change.
    async fn confirm(&mut self, bus: &Bus, repo: &str, main: &str) -> Result<()> {
        let read = self
            .candidates
            .read(self.forge, self.s, bus, repo, main, &self.preference);
        let fresh = self
            .spans
            .time("confirmation", repo, Box::pin(read))
            .await?;
        if fresh != self.list
            || self.candidates.stream() != self.stream
            || self.forge.main_head(repo).await? != main
        {
            return Err(Error::Locked(format!("{repo}: clean queue changed")));
        }
        self.confirm_order(bus, repo).await
    }
}

impl Replacement<'_> {
    async fn save(&self, snapshot: &Snapshot, revision: &mut u64) -> Result<()> {
        self.lock.confirm("record clean queue").await?;
        *revision = self
            .bus
            .state_replace(
                &key(self.repo),
                &serde_json::to_string(snapshot).expect("queue encodes"),
                *revision,
            )
            .await?;
        Ok(())
    }

    async fn reconcile(
        &self,
        round: &mut Round<'_, impl Forge>,
        main: String,
        old: &mut Snapshot,
        drift: bool,
        mut active: active::Active,
    ) -> Result<Snapshot> {
        let repo = self.repo;
        let forge = round.forge;
        let spans = round.spans;
        let mut next = Snapshot {
            main,
            order_revision: round.preference.revision,
            train_revision: round.preference.train_revision,
            train: round.s.train_allowed(repo),
            recipe: self.recipe,
            names: self.names.clone(),
            skip_paths: round
                .s
                .gate_rules(repo)
                .verdicts_skip_paths
                .iter()
                .map(ToString::to_string)
                .collect(),
            queue_revision: old.queue_revision,
            failed: old.failed.clone(),
            stopping: std::mem::take(&mut active.stopping),
            bases: old.bases.clone(),
            ..Snapshot::default()
        };
        record_bases(&mut next.bases, &old.positions);
        record_bases(&mut next.bases, &old.live_positions);
        for &pr in old.failed.keys() {
            if !round.list.iter().any(|c| c.pr == pr) {
                let p = forge.land_pull(repo, pr).await?;
                if p.merged || p.state != "open" {
                    next.failed.remove(&pr);
                }
            }
        }
        // H1 records its order before dispatch. Recover that order if the
        // lease expired before we could checkpoint the completed projection.
        let mut order = order::Order::new(&old.targets, &old.positions, round.interrupted);
        order.recover(&mut next.failed, &old.targets, round.queue_revision);
        Box::pin(self.admit(round, &mut next, &mut order)).await?;
        // Reproject a retained pre-upgrade queue even if main has not moved
        // again. A marked platform must dispatch against the live base.
        let policy_changed = (!self.base_required.is_empty() && !old.live_bases.is_empty())
            || old.recipe != next.recipe
            || old.names != next.names
            || old.skip_paths != next.skip_paths;
        if policy_changed {
            for f in next.failed.values_mut() {
                f.rejected = None;
            }
        }
        let mut rejected = Vec::new();
        // Reproject the suffix after each eviction. A pending notice can
        // temporarily reinsert a failed member solely to recheck its tree.
        loop {
            order.arrange(&mut next.targets, round.list, &round.preference);
            // Inspect even a cached rejection in prefix order. Any earlier
            // failure invalidates this tree and all other rejected followers.
            let cached = if !drift && old.main == next.main {
                old.rejected_follower(&next).cloned()
            } else {
                None
            };
            let changed = cached.is_none()
                && (policy_changed || old.main != next.main || old.targets != next.targets);
            let mut report = if !changed {
                let mut positions = old.positions.clone();
                positions.extend(cached.iter().cloned());
                Report {
                    positions,
                    ..Report::default()
                }
            } else {
                let walk = round.project(self, &next.main, &next.targets);
                spans.time("projection", repo, Box::pin(walk)).await?
            };
            if report.pin_changed {
                return Err(Error::Locked(report.stopped.unwrap_or_default()));
            }
            if cached.is_none() && order.moved(&next.targets, &report) {
                continue;
            }
            let landing = changed
                && !policy_changed
                && !drift
                // Positions are shared across platforms. Reproject on a landing
                // if any needs the new base. Others may still reuse by tree.
                && self.base_required.is_empty()
                && only_landing(forge, repo, old, &next, &report).await?;
            next.live_bases = if landing {
                report
                    .positions
                    .iter()
                    .map(|p| (p.pr, p.base.clone()))
                    .collect()
            } else if changed {
                BTreeMap::new()
            } else {
                old.live_bases.clone()
            };
            next.live_positions = if landing {
                report.positions.clone()
            } else if changed {
                Vec::new()
            } else {
                old.live_positions.clone()
            };
            for p in &mut next.live_positions {
                p.states.clear();
            }
            if landing {
                // Keep following the original dispatches, including for lost
                // builders and exact-pair failures after the first PR lands.
                report.positions = old.positions.iter().skip(1).cloned().collect();
            }
            record_bases(&mut next.bases, &report.positions);
            record_bases(&mut next.bases, &next.live_positions);
            let trees = round.candidates.trees(
                repo,
                LandingTrees::for_repo(round.s, repo, forge.git_read_token()),
            );
            // A first or lost snapshot has no main to compare.
            let superseded_main = !old.main.is_empty() && old.main != next.main;
            // A Ready the old projection reused by tree needs its tree even
            // when the new main leaves its PR without a position (a conflict).
            let recover: Vec<Position> = if superseded_main {
                report
                    .positions
                    .iter()
                    .chain(&old.positions)
                    .chain(&old.live_positions)
                    .cloned()
                    .collect()
            } else {
                report.positions.clone()
            };
            active
                .recover_ready(&recover, round.candidates.checkout(repo), &trees)
                .await;
            let mut stale = BTreeSet::new();
            if superseded_main {
                for pos in old.positions.iter().chain(&old.live_positions) {
                    for name in old.names.iter().filter(|_| !pos.skip) {
                        // The job may hold an earlier main's pair that the
                        // projection reused by tree, never recording it.
                        if let Some(platform) = verdict_platform(name)
                            && let Some((pair, _)) = active.matching(
                                &pos.want(repo, name, old.recipe),
                                platform,
                                &pos.tree,
                            )
                        {
                            stale.insert(pair.to_owned());
                        }
                    }
                }
            }
            let mut refill = Refill {
                active: &active,
                missing: BTreeMap::new(),
                readmitting: false,
                superseded_main,
                stale,
            };
            let mut evict = None;
            let limit = cached
                .as_ref()
                .map_or(next.targets.len(), |_| old.targets.len() + 1);
            for target in &next.targets[..limit] {
                let pr = target.pr;
                let c = round
                    .list
                    .iter()
                    .find(|c| c.pr == pr)
                    .expect("target from list");
                let pos = report.positions.iter().find(|p| p.pr == pr && !p.skip);
                let live = next.live_positions.iter().find(|p| p.pr == pr);
                let notices = if let Some(pos) = pos {
                    Box::pin(self.inspect(
                        pos,
                        next.live_bases.get(&pr).map(String::as_str),
                        live,
                        &next.bases,
                        &mut refill,
                    ))
                    .await?
                } else {
                    BTreeMap::new()
                };
                let prior = next.failed.get(&pr);
                let excluded = order.waiting.contains(&pr) || !notices.is_empty();
                if !excluded && prior.is_none_or(|f| f.pending.is_empty()) {
                    continue;
                }
                // A later projection can return to an already reported
                // failing tree. Eject again without repeating the notice.
                let new_failure = notices
                    .keys()
                    .any(|id| prior.is_none_or(|f| f.readmitted || !f.seen.contains(id)));
                if !new_failure
                    && excluded
                    && (prior.is_some_and(|f| f.pending.is_empty())
                        || c.author(self.bus, repo, &round.s.branch_prefix)
                            .await?
                            .is_none())
                {
                    evict = Some(pr);
                    break;
                }
                Box::pin(round.confirm(self.bus, repo, &next.main)).await?;
                self.lock.confirm("report ahead failure").await?;
                let f = next.failed.entry(pr).or_default();
                if f.head != c.head {
                    f.pending.clear();
                }
                if new_failure {
                    f.readmitted = false;
                    f.ejected_at = Some(round.queue_revision);
                    f.rejected = None;
                    f.head.clone_from(&c.head);
                    f.stream.clone_from(&round.stream);
                    f.through = c.seq;
                    for (id, notice) in notices {
                        if f.seen.insert(id.clone()) {
                            f.pending.insert(id, notice);
                        }
                    }
                }
                f.pending
                    .retain(|_, n| pos.is_some_and(|p| p.tree == n.tree));
                if new_failure {
                    // Commit the original cutoff, IDs and outbox before the
                    // author can reply. Keep the last completed H1 projection
                    // until the replacement succeeds, even on a lost lease.
                    old.failed.insert(pr, f.clone());
                    self.save(old, &mut round.revision).await?;
                }
                if let Some(author) = c.author(self.bus, repo, &round.s.branch_prefix).await? {
                    for n in f.pending.values() {
                        let failure = at_ready::Failure {
                            author: &author,
                            head: &c.head,
                            main: &n.base,
                            base_parts: n
                                .base_main
                                .as_deref()
                                .filter(|_| !n.ahead.is_empty())
                                .map(|main| (main, n.ahead.as_slice())),
                        };
                        at_ready::tell(self.bus, round.s, repo, pr, &n.name, &failure, &n.raw)
                            .await?;
                    }
                    f.pending.clear();
                }
                if excluded {
                    evict = Some(pr);
                    break;
                }
            }
            if let Some(pr) = evict {
                if let Some(f) = next.failed.get_mut(&pr) {
                    f.rejected = report.positions.iter().find(|p| p.pr == pr).cloned();
                }
                if cached.as_ref().is_some_and(|p| p.pr == pr) {
                    rejected.push(next.targets.remove(old.targets.len()));
                } else {
                    next.targets.retain(|t| t.pr != pr);
                    if old.targets.iter().any(|t| t.pr == pr) {
                        next.targets.append(&mut rejected);
                    }
                }
                continue;
            }
            if let Some(p) = cached {
                // A cleared rejection needs a full projection of the suffix
                // before any dispatch or checkpoint.
                next.failed.get_mut(&p.pr).expect("cached failure").rejected = None;
                continue;
            }
            // Each coordinator look samples capacity even without a new
            // receipt. Recheck under the platform lease at dispatch. Never
            // delay replacing obsolete jobs while the builders are full.
            let available = !refill.missing.is_empty()
                && crate::builds::free_builders(self.bus, &self.names)
                    .await?
                    .iter()
                    .any(|b| {
                        refill.missing.iter().any(|((_, platform), p)| {
                            *platform == b.platform && (p.parts.is_empty() || b.projected_bases)
                        })
                    });
            next.active = next.targets.len() >= 2
                || (old.active && next.targets.iter().any(|t| old.targets.contains(t)));
            // Even an empty queue must forget completed superseded IDs.
            let cleanup = round.recorded && next.targets.is_empty();
            refill.readmitting = next
                .targets
                .iter()
                .any(|t| next.failed.get(&t.pr).is_some_and(|f| !f.readmitted));
            if (changed || drift || available || old.order_revision != next.order_revision)
                && let Some(message) = divergence(&round.preference.prs, &report.positions)
            {
                tracing::warn!(repo, order_revision = next.order_revision, "{message}");
            }
            if drift
                || cleanup
                || available
                || refill.readmitting
                || !refill.stale.is_empty()
                || ((round.recorded || next.active) && changed && !landing)
            {
                Box::pin(round.confirm(self.bus, repo, &next.main)).await?;
                revalidate(forge, repo, &next.main, &mut report, true).await?;
                if report.pin_changed {
                    return Err(Error::Locked(report.stopped.unwrap_or_default()));
                }
                round.confirm_order(self.bus, repo).await?;
                let mut queue = Queue::default();
                let replace = queue.replace(forge, self, &next.targets, &mut report, Some(&refill));
                spans.time("dispatch", repo, Box::pin(replace)).await?;
                next.queue_revision = queue.revision.expect("replaced queue");
                // A free slot can still lose the lease or lack the SDK.
                // The queue record precedes dispatch, so even after a crash
                // only an actual ahead claim can take over a lone manual gate.
                if !next.active
                    && let [pos] = report.positions.as_slice()
                {
                    next.active = self.claimed(pos).await?;
                }
                for id in report.still_running {
                    tracing::info!(repo, id, "superseded ahead build still running");
                }
            }
            next.positions = report.positions;
            for t in &next.targets {
                if let Some(f) = next.failed.get_mut(&t.pr) {
                    f.readmitted = true;
                    f.rejected = None;
                }
            }
            for p in &mut next.positions {
                p.states.clear();
            }
            let active_trees: BTreeSet<&str> = next
                .positions
                .iter()
                .chain(&next.live_positions)
                .map(|p| p.tree.as_str())
                .collect();
            for b in next.bases.values_mut() {
                b.trees.retain(|t| active_trees.contains(t.as_str()));
            }
            next.bases.retain(|_, b| !b.trees.is_empty());
            return Ok(next);
        }
    }

    async fn claimed(&self, pos: &Position) -> Result<bool> {
        for (name, state) in &pos.states {
            if let VerdictState::Building(_) = state
                && let Some(platform) = verdict_platform(name)
                && let Some(entry) = self
                    .bus
                    .state_get(&pos.want(self.repo, name, self.recipe).pair(platform))
                    .await?
            {
                let dispatch: Dispatch = serde_json::from_str(&entry.value)
                    .map_err(|_| invalid("unreadable gate build request"))?;
                if dispatch.asked_ahead && dispatch.pr == Some(pos.pr) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Read the same exact pair (including legacy and shared dispatches)
    /// as the gate. Also consider earlier projections of this very tree.
    async fn inspect(
        &self,
        pos: &Position,
        live_base: Option<&str>,
        live: Option<&Position>,
        bases: &BTreeMap<String, BaseParts>,
        refill: &mut Refill<'_>,
    ) -> Result<BTreeMap<String, Notice>> {
        let mut notices = BTreeMap::new();
        for name in &self.names {
            let want = pos.want(self.repo, name, self.recipe);
            let mut found = tree_verdicts(self.bus, &pos.trees(), &want, true).await?;
            // A reduced pass of a release cut is no pass of it (hgl-ai#2441).
            pos.passes_held(&mut found);
            let mut missing = true;
            for base in std::iter::once(want.main).chain(live_base.filter(|b| *b != want.main)) {
                let pair = Want { main: base, ..want };
                let exact = pos.judge(
                    Box::pin(verdict_for(self.bus, Requests::InspectAhead, None, &pair)).await?,
                );
                missing &= matches!(exact, VerdictState::Missing(_));
                if let VerdictState::Fail(raw) = exact
                    && let Some(v) = VerdictValue::parse(&raw)
                {
                    found.push((raw, v));
                }
            }
            if missing
                && let Some(platform) = verdict_platform(name)
                && refill.active.matching(&want, platform, &pos.tree).is_none()
                && reuse(&found, &pos.tree).is_none()
            {
                // Inspect both bases, but keep dispatch and retry history
                // on the pair the queue holds, even after a landing.
                refill.missing.insert((pos.pr, platform), pos.clone());
            }
            for (raw, v) in found {
                if v.word == VerdictWord::Fail
                    && v.head == pos.head
                    && v.tree.as_ref() == Some(&pos.tree)
                {
                    let (base_main, ahead) = if v.main == pos.base {
                        (pos.base_main.clone(), pos.ahead.clone())
                    } else if let Some(lp) = live.filter(|lp| v.main == lp.base) {
                        (lp.base_main.clone(), lp.ahead.clone())
                    } else if let Some(bp) =
                        bases.get(&v.main).filter(|bp| bp.trees.contains(&pos.tree))
                    {
                        (Some(bp.main.clone()), bp.ahead.clone())
                    } else {
                        (None, Vec::new())
                    };
                    let id = v.id.unwrap_or_else(|| raw.clone());
                    notices.insert(
                        id,
                        Notice {
                            name: name.clone(),
                            raw,
                            base: v.main,
                            tree: pos.tree.clone(),
                            base_main,
                            ahead,
                        },
                    );
                }
            }
        }
        Ok(notices)
    }
}

async fn only_landing(
    forge: &impl Forge,
    repo: &str,
    old: &Snapshot,
    next: &Snapshot,
    report: &Report,
) -> Result<bool> {
    let Some((first, rest)) = old.targets.split_first() else {
        return Ok(false);
    };
    let identity = |p: &Position| (p.pr, p.tree.clone(), p.skip, p.release.clone());
    if old.main == next.main
        || rest != next.targets
        || !old
            .positions
            .iter()
            .skip(1)
            .map(identity)
            .eq(report.positions.iter().map(identity))
    {
        return Ok(false);
    }
    let landed = forge.land_pull(repo, first.pr).await?;
    Ok(landed.merged && first.expected.as_ref() == Some(&landed.head))
}
