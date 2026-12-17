//! The coordinator's dispatch snapshot in HGL_STATE/caps. Contains no tree paths.
use crate::{Seat, TaskClass, TaskKey, check_head};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const KEY: &str = "caps";

pub fn missing_row(repo: &str) -> String {
    format!("cap not read: {repo} (no current capacity row)")
}

/// Explain a policy disagreement the same way in dispatch and config check.
pub fn cap_mismatch(repo: &str, local: Option<u32>, coordinator: Option<u32>) -> Option<String> {
    match (local, coordinator) {
        (Some(limit), None) => Some(format!(
            "coordinator has no cap for {repo} (local cap {limit})"
        )),
        (None, Some(cap)) => Some(format!("no local cap for {repo} (coordinator cap {cap})")),
        (Some(limit), Some(cap)) if limit != cap => Some(format!(
            "cap mismatch for {repo} (coordinator cap {cap}, local cap {limit})"
        )),
        _ => None,
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Snapshot {
    /// KV revision observed by this reader, never trusted from the payload.
    #[serde(skip)]
    pub revision: u64,
    /// Only an explicit coordinator decision resumes ordinary feature intake.
    #[serde(default)]
    pub feature_intake: bool,
    pub observed: i64,
    pub cadence_secs: u64,
    /// HGL_NOTES creation time from the broker. A cursor only applies to this stream.
    #[serde(default)]
    pub stream: String,
    /// Notes folded through this stream sequence. Dispatch adds the tail under a lease.
    pub through: u64,
    /// Reservations at the cursor, including active trees and turns. Dispatch
    /// checks for a newer end or a current tree before counting queued work.
    pub pending: Vec<Assignment>,
    /// Notes stream for each observed tree or turn generation. A null value
    /// remembers a matching end until the bridge removes the registration.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub registrations: Registrations,
    pub repos: BTreeMap<String, Row>,
}

pub type Registrations = BTreeMap<String, Option<String>>;

/// Admission follows the checkout across a host relabel, including the
/// interval where both copies are visible. KV origin metadata still uses
/// the physical tree_id below.
pub fn tree_generation(t: &crate::TreeRecord) -> String {
    serde_json::to_string(&(
        "checkout",
        &t.seat,
        &t.task,
        &t.created_at,
        t.created_stream,
        t.seq,
        t.notes_stream,
        t.handoff_seq,
    ))
    .unwrap()
}

/// Stable across heartbeat, repair and size updates. A handoff is a new admission.
pub fn tree_id(t: &crate::TreeRecord) -> String {
    if let Some(stream) = t.notes_stream {
        return serde_json::to_string(&(
            "tree",
            t.key(),
            &t.created_at,
            t.seq,
            t.handoff_seq,
            stream,
        ))
        .unwrap();
    }
    serde_json::to_string(&("tree", t.key(), &t.created_at, t.seq, t.handoff_seq)).unwrap()
}

pub fn turn_id(host: &str, seat: &Seat, turn: &crate::SeatTurn) -> String {
    if let Some(seq) = turn.handoff_seq {
        return serde_json::to_string(&(
            "turn",
            host,
            seat,
            &turn.task,
            &turn.started_at,
            turn.notes_stream,
            seq,
        ))
        .unwrap();
    }
    if let Some(stream) = turn.notes_stream {
        return serde_json::to_string(&("turn", host, seat, &turn.task, &turn.started_at, stream))
            .unwrap();
    }
    serde_json::to_string(&("turn", host, seat, &turn.task, &turn.started_at)).unwrap()
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Assignment {
    /// Original HGL_NOTES generation. Absent on notes from the enclosing snapshot's stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<i128>,
    pub task: TaskKey,
    pub seat: Seat,
    pub seq: u64,
    pub class: Option<TaskClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Only unadmitted inbox notes expire on settlement. Older snapshots
    /// did not distinguish these from admitted work, so retain those until
    /// the next coordinator round or a matching end.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_flight: bool,
    /// A runnable delivery outlived its inbox. Retain the evidence past
    /// marker expiry, without promoting it to an ownership transfer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub buffered: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Row {
    pub cap: Option<u32>,
    pub main: Option<String>,
    pub count: usize,
    pub pulls: Vec<Pull>,
    /// Counted tasks without an open pull request.
    pub tasks: Vec<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Pull {
    pub number: u64,
    pub head: String,
    /// Only local head branches bind an implementor tree.
    pub branch: Option<String>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<Release>,
    pub ready: bool,
    pub clean: bool,
    /// Only confirmed owner-authored PRs are reported separately.
    #[serde(default)]
    pub owner: bool,
    pub reason: String,
}

/// What dispatch can reuse only at an unchanged head and main.
#[derive(Clone, Serialize, Deserialize)]
pub struct Release {
    pub authors: Vec<crate::Family>,
    pub skipped_verdicts: bool,
    /// Absent in older snapshots. A GPT release must name its review rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simple: Option<bool>,
}

impl Row {
    pub fn total(&self) -> usize {
        self.tasks.len() + self.pulls.iter().filter(|p| !p.owner).count()
    }

    pub fn available(&self) -> bool {
        self.cap.is_none_or(|cap| self.count < cap as usize)
    }
}

impl Snapshot {
    pub fn read(text: &str, now: i64) -> Option<Self> {
        let value: Self = serde_json::from_str(text).ok()?;
        let age = u64::try_from(now.checked_sub(value.observed)?).ok()?;
        (value.cadence_secs > 0
            && age <= value.cadence_secs.checked_mul(2)?
            && value.repos.values().all(|r| {
                r.count == r.total()
                    && r.pulls.iter().all(|p| {
                        p.number > 0
                            && (!p.clean
                                || (check_head(&p.head).is_ok()
                                    && r.main.as_deref().is_some_and(|m| check_head(m).is_ok())))
                    })
            }))
        .then_some(value)
    }
}
