//! The owner-priority join for the fleet health check (hgl-ai#1467). Each current
//! implementor assignment is joined to its open parent and the parent's recorded owner
//! priority: the repository's configured priority label, or a task sequence's explicit
//! priority. A stale tree (its assignment ended), a closed parent, an old note or a word
//! in a title never makes one. The shared evaluator (`hgl_ai_build_client::fleet_health`) judges
//! the result against the seats' heartbeats; a periodic subscriber (hgl-ai#1423) calls
//! the same pair.
//!
//! Read-only: nothing here writes to the hub or Forge.

use std::collections::BTreeSet;
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_build_client::fleet_health::{EvidenceGap, PriorityAssignment};
use hgl_ai_bus::Bus;
use hgl_ai_config::WorkLabel;
use hgl_ai_owner::{Thread, matching_question_label};
use hgl_ai_proto::dispatch_hold::{self, Holds};
use hgl_ai_proto::redact::single_line;
use hgl_ai_proto::usage_dispatch::{self, Policy};
use hgl_ai_proto::{EndedRecord, HostRecord, Seat, TaskKey, TreeRecord, parse_stamp};

use crate::forge::{Forge, IssueSummary};
use crate::{Settings, sequence, state};

/// What one task's join read.
#[derive(Debug, Default)]
pub struct TaskRecords {
    /// The seat's `HGL_ENDED` record for the task.
    pub ended: Option<EndedRecord>,
    /// The parent as Forge holds it now; none when Forge has no such issue.
    pub parent: Option<IssueSummary>,
    /// A registered sequence's explicit priority.
    pub sequence: Option<sequence::Priority>,
    /// When the handoff note was sent, while the stream still holds it.
    pub handoff_at: Option<String>,
    /// Known usage waits of the seat's bound account.
    pub usage: Vec<String>,
}

/// What every task's join shares.
pub struct Shared<'a> {
    pub settings: &'a Settings,
    pub hosts: &'a [HostRecord],
    pub holds: &'a Holds,
    /// Open owner questions; none when `HGL_THREADS` could not be read.
    pub threads: Option<&'a [Thread]>,
}

fn gap(reference: impl Into<String>, detail: &str) -> EvidenceGap {
    EvidenceGap {
        reference: reference.into(),
        detail: detail.into(),
    }
}

fn task_ref(task: &TaskKey) -> String {
    format!("{}#{}", task.repo, task.issue)
}

/// Join one current implementor tree. `Ok(None)`: not an open owner-priority assignment.
pub fn join(
    shared: &Shared<'_>,
    tree: &TreeRecord,
    records: TaskRecords,
) -> Result<Option<PriorityAssignment>, EvidenceGap> {
    let task = &tree.task;
    let handoff = tree.handoff_seq.max(tree.seq);
    if records
        .ended
        .as_ref()
        .is_some_and(|ended| handoff.is_none_or(|seq| ended.seq >= seq))
    {
        return Ok(None);
    }
    let Some(parent) = records
        .parent
        .filter(|p| p.number == task.issue && !p.is_pull_request && p.state == "open")
    else {
        return Ok(None);
    };
    let labels = shared.settings.work_labels(&task.repo);
    let mut priority: Vec<String> = parent
        .labels
        .iter()
        .filter(|name| labels.kind(name) == Some(WorkLabel::Priority))
        .map(|name| format!("label {}", single_line(name, 64)))
        .collect();
    if let Some(p) = &records.sequence {
        priority.push(format!(
            "sequence {} ({})",
            p.level,
            single_line(&p.source, 200)
        ));
    }
    if priority.is_empty() {
        return Ok(None);
    }
    let assigned_at = [
        Some(tree.created_at.as_str()),
        records.handoff_at.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter_map(parse_stamp)
    .max()
    .ok_or_else(|| gap(task_ref(task), "the assignment has no readable time"))?;
    let assignment = handoff.map_or_else(
        || format!("tree {}", single_line(&tree.created_at, 32)),
        |seq| format!("note #{seq}"),
    );
    let hold = shared
        .hosts
        .iter()
        .filter(|h| h.seats.iter().any(|s| s.seat == tree.seat))
        .find_map(|h| {
            shared
                .holds
                .holding(&h.host, &tree.seat, &shared.settings.controller)
        })
        .map(|h| single_line(&h.describe(), 300));
    let mut waits = Vec::new();
    match shared.threads {
        Some(threads) => {
            let full = shared.settings.full(&task.repo).to_ascii_lowercase();
            for thread in threads {
                if thread.open_question_issue(|repo| shared.settings.full(repo))
                    == Some((full.clone(), task.issue))
                {
                    waits.push(format!(
                        "owner question {} open since {}",
                        single_line(&thread.id, 64),
                        single_line(&thread.created_at, 32)
                    ));
                }
            }
        }
        None => waits.push("owner questions unreadable (HGL_THREADS)".into()),
    }
    let question_labels = shared.settings.gate_rules(&task.repo).owner_question_labels;
    if let Some(label) = matching_question_label(&parent.labels, &question_labels) {
        waits.push(format!("owner-question label {}", single_line(label, 64)));
    }
    waits.extend(records.usage);
    Ok(Some(PriorityAssignment {
        task: task.clone(),
        seat: tree.seat.clone(),
        priority: priority.join("; "),
        assignment,
        assigned_at,
        hold,
        waits,
    }))
}

/// Usage waits of the account the policy binds to `seat`: a reached limit or a known reset
/// still ahead. Informational, so an unreadable record adds nothing.
async fn usage_waits(
    bus: &Bus,
    policy: Option<&Policy>,
    seat: &Seat,
    now: DateTime<Utc>,
) -> Vec<String> {
    let Some(guard) = policy.and_then(|p| p.guards.get(seat)) else {
        return Vec::new();
    };
    let Ok(Some(record)) = bus.usage_observation(guard.runtime, &guard.account).await else {
        return Vec::new();
    };
    let mut waits = Vec::new();
    if let Some(limit) = &record.limit_reached {
        waits.push(format!(
            "usage limit {} reached (observed {})",
            single_line(limit, 64),
            single_line(&record.observed_at, 32)
        ));
    }
    for spent in &record.exhaustion {
        if parse_stamp(&spent.resets_at).is_some_and(|reset| reset > now) {
            waits.push(format!(
                "usage {}/{} exhausted until {}",
                single_line(&spent.scope, 32),
                single_line(&spent.window, 32),
                single_line(&spent.resets_at, 32)
            ));
        }
    }
    waits
}

/// Read and join every current implementor assignment of a configured repository.
/// `port` gives the Forge port of a task's repository. Never fails: a record that cannot
/// be read is an [`EvidenceGap`], which the evaluator reports.
pub async fn read<F, P>(
    bus: &Bus,
    settings: &Settings,
    hosts: &[HostRecord],
    now: DateTime<Utc>,
    port: P,
) -> (Vec<PriorityAssignment>, Vec<EvidenceGap>)
where
    F: Forge,
    P: Fn(&TaskKey) -> Result<F, String>,
{
    let mut gaps = Vec::new();
    let (trees, holds, threads, policy) = tokio::join!(
        bus.trees_strict(),
        bus.state_get(dispatch_hold::KEY),
        bus.threads_strict::<Thread>(),
        bus.state_get(usage_dispatch::KEY),
    );
    let Ok(trees) = trees else {
        return (
            Vec::new(),
            vec![gap("HGL_TREES", "could not read the task trees")],
        );
    };
    let holds = match holds
        .map_err(|_| ())
        .and_then(|e| Holds::parse(e.as_ref().map(|e| e.value.as_str())).map_err(|_| ()))
    {
        Ok(holds) => holds,
        Err(()) => {
            gaps.push(gap(
                format!("HGL_STATE/{}", dispatch_hold::KEY),
                "could not read the dispatch holds",
            ));
            Holds::default()
        }
    };
    let threads = threads.ok();
    let policy = policy
        .ok()
        .flatten()
        .and_then(|e| serde_json::from_str::<Policy>(&e.value).ok());
    let shared = Shared {
        settings,
        hosts,
        holds: &holds,
        threads: threads.as_deref(),
    };
    let tasks: BTreeSet<&TaskKey> = trees
        .iter()
        .filter(|t| !t.review && t.task.issue != 0)
        .filter(|t| {
            settings
                .repos
                .iter()
                .any(|r| r.eq_ignore_ascii_case(&t.task.repo))
        })
        .map(|t| &t.task)
        .collect();
    let mut found = Vec::new();
    for task in tasks {
        let Some(tree) = state::current_implementor(&trees, &task.repo, task.issue) else {
            continue;
        };
        match gather(bus, settings, tree, now, policy.as_ref(), &port).await {
            Ok(records) => match join(&shared, tree, records) {
                Ok(Some(assignment)) => found.push(assignment),
                Ok(None) => {}
                Err(g) => gaps.push(g),
            },
            Err(g) => gaps.push(g),
        }
    }
    (found, gaps)
}

async fn gather<F, P>(
    bus: &Bus,
    settings: &Settings,
    tree: &TreeRecord,
    now: DateTime<Utc>,
    policy: Option<&Policy>,
    port: &P,
) -> Result<TaskRecords, EvidenceGap>
where
    F: Forge,
    P: Fn(&TaskKey) -> Result<F, String>,
{
    let task = &tree.task;
    let ended = bus.ended_get(&tree.seat, task).await.map_err(|_| {
        gap(
            format!("HGL_ENDED {} {}", tree.seat, task_ref(task)),
            "could not read the assignment's end",
        )
    })?;
    let handoff = tree.handoff_seq.max(tree.seq);
    if ended
        .as_ref()
        .is_some_and(|e| handoff.is_none_or(|seq| e.seq >= seq))
    {
        return Ok(TaskRecords {
            ended,
            ..TaskRecords::default()
        });
    }
    let forge = port(task).map_err(|_| gap(task_ref(task), "no Forge port for the repository"))?;
    let parent = forge
        .issue(&task.repo, task.issue)
        .await
        .map_err(|_| gap(task_ref(task), "could not read the parent issue"))?;
    let sequence = match bus.state_get(&sequence::key(task)).await {
        Ok(None) => None,
        Ok(Some(entry)) => Some(
            sequence::recorded_priority(task, &entry.value)
                .map_err(|_| gap(sequence::key(task), "unreadable task sequence"))?,
        ),
        Err(_) => return Err(gap(sequence::key(task), "could not read the task sequence")),
    };
    let labels = settings.work_labels(&task.repo);
    let candidate = parent.as_ref().is_some_and(|p| {
        p.state == "open"
            && (sequence.is_some()
                || p.labels
                    .iter()
                    .any(|name| labels.kind(name) == Some(WorkLabel::Priority)))
    });
    if !candidate {
        return Ok(TaskRecords {
            ended,
            parent,
            sequence,
            ..TaskRecords::default()
        });
    }
    let handoff_at = match handoff {
        Some(seq) => bus
            .read_notes(std::slice::from_ref(&tree.seat), seq, 1, Duration::ZERO)
            .await
            .ok()
            .and_then(|notes| notes.into_iter().next())
            .filter(|n| n.seq == seq)
            .map(|n| n.note.created_at),
        None => None,
    };
    Ok(TaskRecords {
        ended,
        parent,
        sequence,
        handoff_at,
        usage: usage_waits(bus, policy, &tree.seat, now).await,
    })
}

#[cfg(test)]
mod tests;
