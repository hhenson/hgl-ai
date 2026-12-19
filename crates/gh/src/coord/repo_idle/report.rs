//! `hgl-ai fleet idle` (hgl-ai#2467): the implementor seats free to take work, each capped
//! repository's open pull requests against its cap, and the seat/repository pairs that
//! could be dispatched now. A snapshot: read-only, deterministic, nothing reserved.
//!
//! A seat is idle when it is a live implementor of the enabled pool with no turn, no
//! dispatch hold and no held task. A tree holds a task only while its issue is open and
//! not labelled blocked; a tree on a retired `hub.` host never holds one.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use chrono::{DateTime, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_config::WorkLabel;
use hgl_ai_proto::capacity::{self, Assignment};
use hgl_ai_proto::{Family, Seat, TaskKey, TreeRecord};
use serde::Serialize;

use super::evidence::{Fleet, Seats};
use crate::forge::Forge;
use crate::routing::worker;
use crate::{Result, Settings};

/// Hosts with this prefix are retired; their trees are leftovers, not work.
const RETIRED_HOST_PREFIX: &str = "hub.";

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    /// Hub `mode` is `drain`: nothing new is taken, so no pair is dispatchable.
    pub draining: bool,
    pub idle: Vec<IdleSeat>,
    pub busy: Vec<BusySeat>,
    pub repos: Vec<RepoSlots>,
    pub pairs: Vec<Pair>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct IdleSeat {
    pub seat: Seat,
    pub family: Family,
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
    /// Why the count is unusable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Pair {
    pub seat: Seat,
    pub repo: String,
}

/// What the forge says of a task a tree holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Open,
    Blocked,
    Closed,
    /// The forge could not be read; the task stays held rather than guessed free.
    Unread,
}

impl TaskState {
    fn holds(self) -> bool {
        matches!(self, Self::Open | Self::Unread)
    }
}

/// The tasks each seat holds, as `repo#issue` (marked when unread or only assigned).
/// `state` answers for every task of a non-review tree; `pending` adds assignments
/// that have no tree yet.
pub fn held_tasks(
    trees: &[TreeRecord],
    pending: &[Assignment],
    state: impl Fn(&TaskKey) -> TaskState,
) -> BTreeMap<Seat, Vec<String>> {
    let live: Vec<TreeRecord> = trees
        .iter()
        .filter(|t| !t.host.starts_with(RETIRED_HOST_PREFIX))
        .cloned()
        .collect();
    let seats: BTreeSet<&Seat> = live.iter().filter(|t| !t.review).map(|t| &t.seat).collect();
    let mut held = BTreeMap::<Seat, Vec<String>>::new();
    let mut tasks = BTreeMap::<Seat, BTreeSet<&TaskKey>>::new();
    for seat in seats {
        for task in worker::assigned_tasks(seat, &live).into_keys() {
            tasks.entry(seat.clone()).or_default().insert(task);
            let (holds, mark) = match state(task) {
                s if !s.holds() => (false, ""),
                TaskState::Unread => (true, " (unreadable)"),
                _ => (true, ""),
            };
            if holds {
                held.entry(seat.clone())
                    .or_default()
                    .push(format!("{}#{}{mark}", task.repo, task.issue));
            }
        }
    }
    for a in pending {
        let known = tasks.get(&a.seat).is_some_and(|t| t.contains(&a.task));
        let list = held.entry(a.seat.clone()).or_default();
        let name = format!("{}#{} (assigned)", a.task.repo, a.task.issue);
        if !known && !list.contains(&name) {
            list.push(name);
        }
    }
    for list in held.values_mut() {
        list.sort();
    }
    held.retain(|_, list| !list.is_empty());
    held
}

/// Why `seat` holds work: the pool's `max_active` against the tasks it holds.
fn limit(s: &Settings, held: &BTreeMap<Seat, Vec<String>>, seat: &Seat) -> Option<String> {
    let pool = &s.implementor_pool;
    if pool.max_active == 0 {
        return Some("disabled by max_active".into());
    }
    let tasks = held.get(seat).map_or(&[][..], Vec::as_slice);
    (tasks.len() >= pool.max_active).then(|| format!("holds {}", tasks.join(", ")))
}

fn slots(repo: &str, cap: u32, row: Option<&capacity::Row>) -> RepoSlots {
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
        unread,
    }
}

/// Assemble the report from what was read. Pure, so fixtures decide every case.
pub(super) fn assemble(
    s: &Settings,
    fleet: &Fleet,
    held: &BTreeMap<Seat, Vec<String>>,
    repos: Vec<RepoSlots>,
    draining: bool,
) -> Report {
    let seats: Seats = fleet.seats_with(s, None, |seat| limit(s, held, seat));
    let idle: Vec<IdleSeat> = seats
        .free
        .iter()
        .map(|(seat, family)| IdleSeat {
            seat: seat.clone(),
            family: *family,
        })
        .collect();
    let busy = seats
        .not_free()
        .into_iter()
        .map(|(seat, why)| BusySeat {
            seat: seat.clone(),
            why: hgl_ai_proto::redact::single_line(why, 160),
        })
        .collect();
    let mut pairs = Vec::new();
    if !draining {
        for repo in repos.iter().filter(|r| r.free > 0) {
            let allowed = s.intake_seats.get(&repo.repo);
            for seat in idle.iter().map(|i| &i.seat) {
                if allowed.is_none_or(|a| a.contains(seat)) {
                    pairs.push(Pair {
                        seat: seat.clone(),
                        repo: repo.repo.clone(),
                    });
                }
            }
        }
    }
    Report {
        draining,
        idle,
        busy,
        repos,
        pairs,
    }
}

/// The task's state on the forge. A closed or missing issue, or one labelled blocked,
/// holds nothing.
async fn task_state<F: Forge>(forge: &F, s: &Settings, task: &TaskKey) -> TaskState {
    let item = match forge.issue(&task.repo, task.issue).await {
        Ok(Some(item)) => item,
        Ok(None) => return TaskState::Closed,
        Err(_) => return TaskState::Unread,
    };
    if item.state != "open" {
        return TaskState::Closed;
    }
    let labels = s.work_labels(&task.repo);
    if item
        .labels
        .iter()
        .any(|l| labels.kind(l) == Some(WorkLabel::Blocked))
    {
        return TaskState::Blocked;
    }
    TaskState::Open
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
    let mut repos = Vec::new();
    let mut pending = Vec::new();
    for (repo, &cap) in &s.open_pr_caps {
        let key = hgl_ai_proto::repo_key(repo);
        match crate::cap::observe(forge_for, bus, s, &fleet.hosts, &key).await {
            Ok((snapshot, work, _)) => {
                if pending.is_empty() {
                    pending = work.pending.clone();
                }
                repos.push(slots(repo, cap, snapshot.repos.get(repo)));
            }
            Err(e) => repos.push(RepoSlots {
                repo: repo.clone(),
                cap,
                open: None,
                free: 0,
                unread: Some(hgl_ai_proto::redact::single_line(&e.to_string(), 160)),
            }),
        }
    }
    let mut states = BTreeMap::<TaskKey, TaskState>::new();
    let tasks: BTreeSet<&TaskKey> = fleet
        .trees
        .iter()
        .filter(|t| !t.review && !t.host.starts_with(RETIRED_HOST_PREFIX))
        .map(|t| &t.task)
        .collect();
    for task in tasks {
        let state = match forge_for(&task.repo) {
            Ok(forge) => task_state(&forge, s, task).await,
            Err(_) => TaskState::Unread,
        };
        states.insert(task.clone(), state);
    }
    let held = held_tasks(&fleet.trees, &pending, |t| {
        states.get(t).copied().unwrap_or(TaskState::Unread)
    });
    Ok(assemble(s, &fleet, &held, repos, draining))
}

impl fmt::Display for Report {
    /// Four lines the controller pastes into its tick note.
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
                        (Some(open), _) => format!("{} {open}/{} ({} free)", r.repo, r.cap, r.free),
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
