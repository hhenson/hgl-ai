//! The idle priority-seat exception (hgl-ai#1467): an assigned seat that holds an open
//! owner-priority task and has had no turn for `[fleet] priority_idle_minutes`.
//!
//! The reader that joins assignments to their parents and priorities needs Forge, so it
//! lives with the Forge port (`hgl_ai_gh::fleet_priority`) and fills
//! [`Snapshot::priority`]. This part is pure: it reads the seats' heartbeats from the same
//! snapshot and decides at an injected time.

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_config::Fleet;
use hgl_ai_proto::{HostRecord, Seat, SeatRecord, TaskKey, parse_stamp};
use serde::Serialize;

use super::{Finding, Snapshot, serves};

/// One current implementor assignment of an open owner-priority task, as the reader joined
/// it. A stale tree, an ended assignment or a closed parent never becomes one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PriorityAssignment {
    pub task: TaskKey,
    pub seat: Seat,
    /// The record that makes the task an owner priority: the repository's configured
    /// priority label, or a task sequence's explicit priority and its source.
    pub priority: String,
    /// The assignment's identity: its handoff note (`note #N`), or the tree's creation.
    pub assignment: String,
    pub assigned_at: DateTime<Utc>,
    /// A dispatch hold covering the seat, as `HGL_STATE/dispatch.hold` describes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold: Option<String>,
    /// Known reasons the seat may wait: an owner question, a usage reset.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waits: Vec<String>,
}

/// A record the priority join needed and could not read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EvidenceGap {
    pub reference: String,
    pub detail: String,
}

/// The incident key shared by every assigned-seat inactivity check (hgl-ai#1467,
/// hgl-ai#1019): one seat's one assignment of one task. A delivery path alerts once per
/// key until the condition clears.
pub fn assigned_idle_incident(seat: &Seat, task: &TaskKey, assignment: &str) -> String {
    format!(
        "assigned-idle:{seat}:{}#{}:{assignment}",
        task.repo, task.issue
    )
}

/// What the serving heartbeats say about the seat's turns.
enum Clock {
    /// A turn is running now.
    Running,
    /// Idle since this time; the last turn's end, if one ended since the assignment.
    Idle(DateTime<Utc>, Option<DateTime<Utc>>),
    /// No reliable end-time evidence covers the assignment.
    Unknown(String),
}

fn clock(served: &[(&HostRecord, &SeatRecord)], assigned_at: DateTime<Utc>) -> Clock {
    if served.iter().any(|(_, seat)| seat.turn.is_some()) {
        return Clock::Running;
    }
    let evidence: Vec<_> = served
        .iter()
        .filter_map(|(_, seat)| seat.activity.as_ref())
        .filter_map(|a| {
            let since = parse_stamp(&a.observed_since)?;
            let last = match a.last_turn_ended_at.as_deref() {
                Some(end) => Some(parse_stamp(end)?),
                None => None,
            };
            Some((since, last))
        })
        .collect();
    if evidence.is_empty() {
        return Clock::Unknown("the serving bridge does not advertise turn activity".into());
    }
    let last = evidence.iter().filter_map(|(_, last)| *last).max();
    let covered = evidence.iter().any(|(since, _)| *since <= assigned_at);
    match last {
        Some(last) => Clock::Idle(last.max(assigned_at), Some(last)),
        None if covered => Clock::Idle(assigned_at, None),
        None => {
            let since = evidence
                .iter()
                .map(|(since, _)| *since)
                .min()
                .expect("not empty");
            Clock::Unknown(format!(
                "the serving bridge has observed the seat only since {}, after the assignment",
                hgl_ai_proto::utc_stamp(since)
            ))
        }
    }
}

pub(super) fn check(
    policy: &Fleet,
    snapshot: &Snapshot,
    now: DateTime<Utc>,
    findings: &mut Vec<Finding>,
) {
    for gap in &snapshot.priority_gaps {
        findings.push(Finding::PriorityEvidenceUnavailable {
            reference: gap.reference.clone(),
            detail: gap.detail.clone(),
        });
    }
    let threshold = TimeDelta::minutes(i64::from(policy.priority_idle_minutes.get()));
    for a in &snapshot.priority {
        // An unserved seat is the bridge-coverage finding's.
        let served: Vec<_> = snapshot
            .bridges
            .iter()
            .filter(|record| serves(record, now))
            .flat_map(|record| {
                record
                    .seats
                    .iter()
                    .filter(|s| s.seat == a.seat)
                    .map(move |s| (record, s))
            })
            .collect();
        let Some((host, _)) = served.first() else {
            continue;
        };
        if a.hold.is_some() || served.iter().any(|(_, s)| s.held.is_some()) {
            continue;
        }
        let incident = assigned_idle_incident(&a.seat, &a.task, &a.assignment);
        let secs = |d: TimeDelta| d.to_std().map_or(0, |d| d.as_secs());
        match clock(&served, a.assigned_at) {
            Clock::Running => {}
            Clock::Idle(since, last_turn_ended_at) => {
                let elapsed = now - since;
                if elapsed >= threshold {
                    findings.push(Finding::IdlePrioritySeat {
                        incident,
                        task: a.task.clone(),
                        seat: a.seat.clone(),
                        host: host.host.clone(),
                        priority: a.priority.clone(),
                        assigned_at: a.assigned_at,
                        last_turn_ended_at,
                        idle_since: since,
                        elapsed_secs: secs(elapsed),
                        threshold_secs: secs(threshold),
                        waits: a.waits.clone(),
                    });
                }
            }
            Clock::Unknown(reason) => {
                // Before N has passed since the assignment the seat cannot have been idle
                // that long, whatever the evidence.
                let elapsed = now - a.assigned_at;
                if elapsed >= threshold {
                    findings.push(Finding::PriorityActivityUnknown {
                        incident,
                        task: a.task.clone(),
                        seat: a.seat.clone(),
                        host: host.host.clone(),
                        priority: a.priority.clone(),
                        assigned_at: a.assigned_at,
                        elapsed_secs: secs(elapsed),
                        threshold_secs: secs(threshold),
                        reason,
                        waits: a.waits.clone(),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
