//! `hgl-ai fleet idle` (hgl-ai#2467): the implementor seats free to take work, each capped
//! repository's open pull requests against its cap, and the seat/repository pairs that
//! could be dispatched now. A snapshot: read-only, deterministic, nothing reserved.
//!
//! A seat is idle when it is a live implementor of the enabled pool with no turn, no
//! dispatch hold and fewer held tasks than `max_active`. What it holds is what
//! `worker::round_limit` counts (trees and assignments as `cap::observe` leaves them), so
//! the report agrees with `pick-worker` and dispatch. A seat whose held tasks are all
//! labelled blocked is listed apart as parked: it is a candidate only with
//! `--second-task`, never a dispatchable pair.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use chrono::{DateTime, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_config::WorkLabel;
use hgl_ai_proto::capacity::{self, Assignment};
use hgl_ai_proto::{Family, Seat, TaskKey, TreeRecord};
use serde::Serialize;

use super::evidence::{Fleet, Seats};
use crate::forge::{Forge, IssueSummary};
use crate::routing::worker;
use crate::{Result, Settings};

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    /// Hub `mode` is `drain`: nothing new is taken, so no pair is dispatchable.
    pub draining: bool,
    pub idle: Vec<IdleSeat>,
    /// Seats holding only blocked tasks: a candidate with `--second-task`, not a pair.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parked: Vec<ParkedSeat>,
    pub busy: Vec<BusySeat>,
    /// Idle seats whose only holds are closed issues of a repository the snapshot has not
    /// reconciled: dispatch still counts them, so they get no pair until it does.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unsettled: Vec<UnsettledSeat>,
    pub repos: Vec<RepoSlots>,
    pub pairs: Vec<Pair>,
    /// Pairs that paused feature intake alone holds back.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub withheld: Vec<Pair>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct IdleSeat {
    pub seat: Seat,
    pub family: Family,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ParkedSeat {
    pub seat: Seat,
    pub family: Family,
    pub holds: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct UnsettledSeat {
    pub seat: Seat,
    pub closed: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct BusySeat {
    pub seat: Seat,
    pub why: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct RepoSlots {
    pub repo: String,
    pub cap: u32,
    /// Open pull requests and counted tasks; absent when the count could not be read.
    pub open: Option<usize>,
    pub free: usize,
    /// Feature intake is paused: dispatch refuses ordinary assignments, so no slot is offered.
    /// Set only for a count that was read.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    /// Why the count is unusable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Pair {
    pub seat: Seat,
    pub repo: String,
}

/// A task a seat holds: a tree's task, or an assignment that has no tree yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub task: TaskKey,
    pub assigned_only: bool,
    /// The open pull request an assignment with no tree is counted through, when the
    /// observation of its repository paired them (`bind_pulls`).
    pub pr: Option<u64>,
}

impl Held {
    fn name(&self) -> String {
        let mark = match (self.assigned_only, self.pr) {
            (true, Some(pr)) => format!(" (PR #{pr})"),
            (true, None) => " (assigned)".to_owned(),
            (false, _) => String::new(),
        };
        format!("{}#{}{mark}", self.task.repo, self.task.issue)
    }
}

/// The tasks each seat holds, as `worker::round_limit` counts them: the current owner's
/// implementor trees, plus assignments with no tree. No filter of its own.
pub fn held_tasks(trees: &[TreeRecord], pending: &[Assignment]) -> BTreeMap<Seat, Vec<Held>> {
    let mut held = BTreeMap::<Seat, Vec<Held>>::new();
    let seats: BTreeSet<&Seat> = trees
        .iter()
        .filter(|t| !t.review)
        .map(|t| &t.seat)
        .collect();
    for seat in seats {
        for task in worker::assigned_tasks(seat, trees).into_keys() {
            held.entry(seat.clone()).or_default().push(Held {
                task: task.clone(),
                assigned_only: false,
                pr: None,
            });
        }
    }
    for a in pending {
        let list = held.entry(a.seat.clone()).or_default();
        if !list.iter().any(|h| h.task == a.task) {
            list.push(Held {
                task: a.task.clone(),
                assigned_only: true,
                pr: None,
            });
        }
    }
    for list in held.values_mut() {
        list.sort_by_key(Held::name);
    }
    held
}

/// Why `seat` holds work: the pool's `max_active` against the tasks it holds.
fn limit(s: &Settings, held: &BTreeMap<Seat, Vec<Held>>, seat: &Seat) -> Option<String> {
    let pool = &s.implementor_pool;
    if pool.max_active == 0 {
        return Some("disabled by max_active".into());
    }
    let tasks = held.get(seat).map_or(&[][..], Vec::as_slice);
    (tasks.len() >= pool.max_active).then(|| {
        let names: Vec<_> = tasks.iter().map(Held::name).collect();
        format!("holds {}", names.join(", "))
    })
}

/// The row the snapshot keeps for `repo`: keyed by the lower-cased name, as dispatch does.
fn row_of<'a>(repos: &'a BTreeMap<String, capacity::Row>, repo: &str) -> Option<&'a capacity::Row> {
    repos.get(&hgl_ai_proto::repo_key(repo))
}

fn slots(repo: &str, cap: u32, row: Option<&capacity::Row>, paused: bool) -> RepoSlots {
    let (open, unread) = match row {
        None => (None, Some(capacity::missing_row(repo))),
        Some(row) => match capacity::cap_mismatch(repo, Some(cap), row.cap) {
            Some(why) => (None, Some(why)),
            None => (Some(row.count), None),
        },
    };
    RepoSlots {
        repo: repo.to_owned(),
        cap,
        open,
        free: open.map_or(0, |n| (cap as usize).saturating_sub(n)),
        // A missing or mismatched row says nothing about intake (cf. `policy_refusal`).
        paused: paused && open.is_some(),
        unread,
    }
}

/// Seats that `limit` holds back only through blocked tasks they hold by a tree.
fn parkable<'a>(
    s: &Settings,
    held: &'a BTreeMap<Seat, Vec<Held>>,
    blocked: &BTreeSet<TaskKey>,
) -> BTreeSet<&'a Seat> {
    held.iter()
        .filter(|(seat, tasks)| {
            limit(s, held, seat).is_some()
                && s.implementor_pool.max_active > 0
                && tasks
                    .iter()
                    .all(|h| !h.assigned_only && blocked.contains(&h.task))
        })
        .map(|(seat, _)| seat)
        .collect()
}

/// Assemble the report from what was read. Pure, so fixtures decide every case.
pub(super) fn assemble(
    s: &Settings,
    fleet: &Fleet,
    held: &BTreeMap<Seat, Vec<Held>>,
    blocked: &BTreeSet<TaskKey>,
    unsettled: &BTreeMap<Seat, Vec<String>>,
    repos: Vec<RepoSlots>,
    draining: bool,
) -> Report {
    let parkable = parkable(s, held, blocked);
    let seats: Seats = fleet.seats_with(s, None, |seat| {
        if parkable.contains(seat) {
            None
        } else {
            limit(s, held, seat)
        }
    });
    let mut idle = Vec::new();
    let mut parked = Vec::new();
    for (seat, family) in &seats.free {
        if parkable.contains(seat) {
            parked.push(ParkedSeat {
                seat: seat.clone(),
                family: *family,
                holds: held[seat]
                    .iter()
                    .map(|h| format!("blocked {}", h.name()))
                    .collect(),
            });
        } else {
            idle.push(IdleSeat {
                seat: seat.clone(),
                family: *family,
            });
        }
    }
    let busy = seats
        .not_free()
        .into_iter()
        .map(|(seat, why)| BusySeat {
            seat: seat.clone(),
            why: hgl_ai_proto::redact::single_line(why, 160),
        })
        .collect();
    let mut pairs = Vec::new();
    let mut withheld = Vec::new();
    if !draining {
        for repo in repos.iter().filter(|r| r.free > 0) {
            let allowed = s.intake_seats.get(&repo.repo);
            for seat in idle
                .iter()
                .map(|i| &i.seat)
                .filter(|seat| !unsettled.contains_key(*seat))
            {
                if allowed.is_none_or(|a| a.contains(seat)) {
                    let pair = Pair {
                        seat: seat.clone(),
                        repo: repo.repo.clone(),
                    };
                    if repo.paused {
                        withheld.push(pair);
                    } else {
                        pairs.push(pair);
                    }
                }
            }
        }
    }
    let unsettled = idle
        .iter()
        .filter_map(|i| {
            unsettled.get(&i.seat).map(|closed| UnsettledSeat {
                seat: i.seat.clone(),
                closed: closed.clone(),
            })
        })
        .collect();
    Report {
        draining,
        idle,
        parked,
        busy,
        unsettled,
        repos,
        pairs,
        withheld,
    }
}

/// Whether the forge's answer for a held task's issue says it is open and labelled blocked.
/// Only a label read: it never decides whether the task is held. An unread or closed
/// issue is not blocked, so its seat stays plainly busy.
fn is_blocked(found: Result<Option<IssueSummary>>, labels: &hgl_ai_config::WorkLabels) -> bool {
    found.ok().flatten().is_some_and(|item| {
        item.state == "open"
            && item
                .labels
                .iter()
                .any(|l| labels.kind(l) == Some(WorkLabel::Blocked))
    })
}

/// Whether the forge's answer for a task's issue says it is closed. An unread or missing
/// issue is not closed: its task keeps holding the seat.
fn is_closed(found: Result<Option<IssueSummary>>, issue: u64) -> bool {
    found
        .ok()
        .flatten()
        .is_some_and(|item| item.number == issue && item.state == "closed")
}

/// The assignments with no tree whose repository the snapshot did not reconcile, once each.
/// Where it did, a closed one left over is paired with an open pull request and holds the
/// seat as `round_limit` counts it, so it needs no lookup.
fn unreconciled(
    held: &BTreeMap<Seat, Vec<Held>>,
    reconciled: &BTreeMap<String, Vec<PullRef>>,
) -> BTreeSet<TaskKey> {
    held.values()
        .flatten()
        .filter(|h| {
            h.assigned_only && !reconciled.contains_key(&hgl_ai_proto::repo_key(&h.task.repo))
        })
        .map(|h| h.task.clone())
        .collect()
}

/// Drop assignments that have no tree and whose issue is in `closed` (hgl-ai#2597). Only
/// repositories the snapshot did not reconcile are looked up: where it did, a closed
/// assignment left over is paired with an open pull request, which holds the seat as
/// `round_limit` counts it. Trees stay for the same reason.
///
/// Dispatch counts the dropped assignments until a round reconciles them, so the seats they
/// still limit are returned with them: listed idle, offered no pair.
fn settle(
    s: &Settings,
    mut held: BTreeMap<Seat, Vec<Held>>,
    closed: &BTreeSet<TaskKey>,
) -> (BTreeMap<Seat, Vec<Held>>, BTreeMap<Seat, Vec<String>>) {
    let before = held.clone();
    for list in held.values_mut() {
        list.retain(|h| !(h.assigned_only && closed.contains(&h.task)));
    }
    held.retain(|_, list| !list.is_empty());
    let mut unsettled = BTreeMap::new();
    for (seat, tasks) in &before {
        if limit(s, &before, seat).is_some() && limit(s, &held, seat).is_none() {
            let names = tasks
                .iter()
                .filter(|h| h.assigned_only && closed.contains(&h.task))
                .map(|h| format!("{}#{}", h.task.repo, h.task.issue))
                .collect();
            unsettled.insert(seat.clone(), names);
        }
    }
    (held, unsettled)
}

/// An open pull request that is not the owner's, as `Work::recount` pairs tasks with it.
#[derive(Debug, PartialEq, Eq)]
struct PullRef {
    number: u64,
    branch: Option<String>,
}

/// The trees and assignments the held-task rule reads, each as the observation of its own
/// repository reconciled them (ended trees, displaced handoffs, closed tasks).
#[derive(Default)]
struct Observed {
    trees: Vec<TreeRecord>,
    pending: Vec<Assignment>,
    seen: bool,
    /// Repositories whose snapshot row an observation read and reconciled, with its pulls.
    rows: BTreeMap<String, Vec<PullRef>>,
}

impl Observed {
    /// Take the tasks of `repo` from its own observation, and from the first one also
    /// those of repositories with no cap, which no observation refreshes. `rows` is that
    /// observation's snapshot: the rows it reconciled are the ones whose tasks are settled.
    fn absorb(
        &mut self,
        s: &Settings,
        repo: &str,
        trees: &[TreeRecord],
        pending: &[Assignment],
        rows: &BTreeMap<String, capacity::Row>,
    ) {
        let first = !self.seen;
        self.seen = true;
        let capped = |name: &str| s.open_pr_caps.keys().any(|r| r.eq_ignore_ascii_case(name));
        let take =
            |task: &TaskKey| task.repo.eq_ignore_ascii_case(repo) || (first && !capped(&task.repo));
        self.trees
            .extend(trees.iter().filter(|t| take(&t.task)).cloned());
        self.pending
            .extend(pending.iter().filter(|a| take(&a.task)).cloned());
        let own = row_of(rows, repo).filter(|row| {
            capacity::cap_mismatch(repo, s.open_pr_caps.get(repo).copied(), row.cap).is_none()
        });
        let uncapped = rows
            .iter()
            .filter(|(name, row)| first && !capped(name) && row.cap.is_none());
        for (name, row) in own
            .map(|row| (hgl_ai_proto::repo_key(repo), row))
            .into_iter()
            .chain(uncapped.map(|(name, row)| (hgl_ai_proto::repo_key(name), row)))
        {
            let pulls = row
                .pulls
                .iter()
                .filter(|p| !p.owner)
                .map(|p| PullRef {
                    number: p.number,
                    branch: p.branch.clone(),
                })
                .collect();
            self.rows.insert(name, pulls);
        }
    }
}

/// The pairing `Work::recount` makes between a repository's tasks and its open pull
/// requests, issue to pull number. A pull takes the task of its own number first; otherwise
/// it pairs by a branch that exactly one task names (every admitted tree and queued
/// assignment of the task counted, an in-flight one only while the task is not admitted)
/// and exactly one pull carries.
fn paired_pulls(
    repo: &str,
    trees: &[TreeRecord],
    pending: &[Assignment],
    pulls: &[PullRef],
) -> BTreeMap<u64, u64> {
    let mut tasks = BTreeMap::<u64, BTreeSet<&str>>::new();
    let mut admitted = BTreeSet::new();
    let queued = pending.iter().filter(|a| !a.in_flight);
    for (task, branch) in trees
        .iter()
        .map(|t| (&t.task, t.branch.as_deref()))
        .chain(queued.map(|a| (&a.task, a.branch.as_deref())))
    {
        if task.repo.eq_ignore_ascii_case(repo) {
            admitted.insert(task);
            let names = tasks.entry(task.issue).or_default();
            names.extend(branch.filter(|b| !b.is_empty()));
        }
    }
    for a in pending.iter().filter(|a| a.in_flight) {
        if a.task.repo.eq_ignore_ascii_case(repo) && !admitted.contains(&a.task) {
            tasks
                .entry(a.task.issue)
                .or_default()
                .extend(a.branch.as_deref().filter(|b| !b.is_empty()));
        }
    }
    let mut paired = BTreeMap::new();
    let mut branches = BTreeMap::<&str, Vec<u64>>::new();
    for p in pulls {
        if tasks.remove(&p.number).is_some() {
            paired.insert(p.number, p.number);
        } else if let Some(branch) = p.branch.as_deref() {
            branches.entry(branch).or_default().push(p.number);
        }
    }
    for (branch, numbers) in branches {
        let mut candidates = tasks.iter().filter(|(_, names)| names.contains(branch));
        if let Some((&issue, names)) = candidates.next()
            && candidates.next().is_none()
            && names.len() == 1
            && let [number] = numbers[..]
        {
            paired.insert(issue, number);
        }
    }
    paired
}

/// Name the open pull request each assignment with no tree is counted through.
fn bind_pulls(
    held: &mut BTreeMap<Seat, Vec<Held>>,
    trees: &[TreeRecord],
    pending: &[Assignment],
    rows: &BTreeMap<String, Vec<PullRef>>,
) {
    let mut cache = BTreeMap::<String, BTreeMap<u64, u64>>::new();
    for h in held.values_mut().flatten().filter(|h| h.assigned_only) {
        let key = hgl_ai_proto::repo_key(&h.task.repo);
        let Some(pulls) = rows.get(&key) else {
            continue;
        };
        let paired = cache
            .entry(key)
            .or_insert_with(|| paired_pulls(&h.task.repo, trees, pending, pulls));
        h.pr = paired.get(&h.task.issue).copied();
    }
}

fn ensure_caps(s: &Settings) -> Result<()> {
    if s.open_pr_caps.is_empty() {
        return Err(crate::invalid("no [fleet.open_prs] caps configured"));
    }
    Ok(())
}

/// Read the fleet, the forge and the hub, and build the report. Writes nothing.
pub async fn read<F: Forge>(
    forge_for: &impl Fn(&str) -> Result<F>,
    bus: &Bus,
    s: &Settings,
    now: DateTime<Utc>,
) -> Result<Report> {
    let fleet = Fleet::read(bus, s, now).await?;
    let draining = bus
        .state_get("mode")
        .await?
        .is_some_and(|m| m.value.trim() == "drain");
    ensure_caps(s)?;
    let mut repos = Vec::new();
    let mut observed = Observed::default();
    for (repo, &cap) in &s.open_pr_caps {
        let key = hgl_ai_proto::repo_key(repo);
        // A hub read failure is an error, not an empty list: forge failures are
        // already in-band, as an unavailable repository.
        let (snapshot, work, _) =
            crate::cap::observe(forge_for, bus, s, &fleet.hosts, &key).await?;
        observed.absorb(s, repo, &work.trees, &work.pending, &snapshot.repos);
        repos.push(slots(
            repo,
            cap,
            row_of(&snapshot.repos, repo),
            !snapshot.feature_intake,
        ));
    }
    let mut held = held_tasks(&observed.trees, &observed.pending);
    bind_pulls(
        &mut held,
        &observed.trees,
        &observed.pending,
        &observed.rows,
    );
    // The snapshot is only as fresh as its last round. Where an observation read a
    // repository's row (capped or not), it already dropped the closed tasks; elsewhere read
    // the forge for each assignment that has no tree before it can hold a seat.
    let mut closed = BTreeSet::new();
    for task in unreconciled(&held, &observed.rows) {
        let found = match forge_for(&task.repo) {
            Ok(forge) => forge.issue(&task.repo, task.issue).await,
            Err(e) => Err(e),
        };
        if is_closed(found, task.issue) {
            closed.insert(task);
        }
    }
    let (held, unsettled) = settle(s, held, &closed);
    // Labels only, and only where they could park a seat: one issue read for each task
    // of a seat whose limit is reached by tree tasks alone.
    let mut blocked = BTreeSet::new();
    for (seat, tasks) in &held {
        if limit(s, &held, seat).is_none() || tasks.iter().any(|h| h.assigned_only) {
            continue;
        }
        for h in tasks {
            let found = match forge_for(&h.task.repo) {
                Ok(forge) => forge.issue(&h.task.repo, h.task.issue).await,
                Err(e) => Err(e),
            };
            if is_blocked(found, s.work_labels(&h.task.repo)) {
                blocked.insert(h.task.clone());
            }
        }
    }
    Ok(assemble(
        s, &fleet, &held, &blocked, &unsettled, repos, draining,
    ))
}

impl fmt::Display for Report {
    /// Lines the controller puts in its tick's decision or status.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let list = |items: Vec<String>| {
            if items.is_empty() {
                "none".to_owned()
            } else {
                items.join(", ")
            }
        };
        writeln!(
            f,
            "idle seats: {}",
            list(
                self.idle
                    .iter()
                    .map(|i| format!("{} ({})", i.seat, i.family))
                    .collect()
            )
        )?;
        if !self.parked.is_empty() {
            writeln!(
                f,
                "parked seats (needs --second-task): {}",
                list(
                    self.parked
                        .iter()
                        .map(|p| format!("{} ({}) holds {}", p.seat, p.family, p.holds.join(", ")))
                        .collect()
                )
            )?;
        }
        if !self.unsettled.is_empty() {
            writeln!(
                f,
                "idle but unpaired (closed, not yet reconciled): {}",
                list(
                    self.unsettled
                        .iter()
                        .map(|u| format!("{} {}", u.seat, u.closed.join(", ")))
                        .collect()
                )
            )?;
        }
        writeln!(
            f,
            "busy seats: {}",
            list(
                self.busy
                    .iter()
                    .map(|b| format!("{} {}", b.seat, b.why))
                    .collect()
            )
        )?;
        writeln!(
            f,
            "open PRs: {}",
            list(
                self.repos
                    .iter()
                    .map(|r| match (&r.open, &r.unread) {
                        (Some(open), _) => format!(
                            "{} {open}/{} ({} free{})",
                            r.repo,
                            r.cap,
                            r.free,
                            if r.paused { ", intake paused" } else { "" }
                        ),
                        (None, why) => format!(
                            "{} ?/{} ({})",
                            r.repo,
                            r.cap,
                            why.as_deref().unwrap_or("unread")
                        ),
                    })
                    .collect()
            )
        )?;
        if self.draining {
            return writeln!(f, "dispatchable now: none (mode drain)");
        }
        if self.pairs.is_empty() && !self.withheld.is_empty() {
            return writeln!(f, "dispatchable now: none (feature intake paused)");
        }
        let mut by_repo = BTreeMap::<&str, Vec<&str>>::new();
        for p in &self.pairs {
            by_repo.entry(&p.repo).or_default().push(p.seat.as_str());
        }
        writeln!(
            f,
            "dispatchable now: {}",
            list(
                by_repo
                    .into_iter()
                    .map(|(repo, seats)| format!("{repo} <- {}", seats.join(" ")))
                    .collect()
            )
        )
    }
}

#[cfg(test)]
mod tests;
