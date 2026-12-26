//! Read-only fleet diagnostics moved from v2 (`crates/build-client/src/fleet_health.rs`,
//! `crates/build-client/src/fleet_health/priority.rs`, `crates/gh/src/fleet_priority.rs`).
//!
//! All limits are injected from `doc.rules.v2`; none is kept in code.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use hgl_ai_kit::About;
use hgl_ai_kit::clock::{parse_stamp, utc_stamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::rules::{FleetRules, Holds, Limits, Rules};
use crate::stall::{Stall, limit_secs, single_line};

/// Limits for [`evaluate`], taken from `doc.rules.v2`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HealthLimits {
    pub heartbeat_limit: Option<TimeDelta>,
    pub drain_limit: Option<TimeDelta>,
    pub requeue_window: Option<TimeDelta>,
    pub queue_limit: Option<TimeDelta>,
    pub turn_timeout: Option<Duration>,
    pub priority_idle: Option<TimeDelta>,
    pub nightly: Option<TimeDelta>,
}

impl From<&Limits> for HealthLimits {
    fn from(limits: &Limits) -> Self {
        Self {
            heartbeat_limit: limits.stale_bridge,
            drain_limit: limits.stuck_bridge,
            requeue_window: limits.shutdown_requeues,
            queue_limit: limits.queued_build,
            turn_timeout: limits.turn_timeout.and_then(|d| d.to_std().ok()),
            priority_idle: limits.priority_idle,
            nightly: limits.nightly,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NightlyProblem {
    Failed,
    NotRun,
    MissingStart,
    MissingResult,
}

impl NightlyProblem {
    fn class(self) -> &'static str {
        match self {
            Self::Failed => "failed",
            Self::NotRun => "not-run",
            Self::MissingStart | Self::MissingResult => "missing",
        }
    }

    fn wire(self) -> &'static str {
        match self {
            Self::Failed => "failed",
            Self::NotRun => "not-run",
            Self::MissingStart => "missing-start",
            Self::MissingResult => "missing-result",
        }
    }
}

impl fmt::Display for NightlyProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MissingStart => "missing start after 24 hours",
            Self::MissingResult => "missing result after 24 hours",
            _ => self.class(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Linux,
    Macos,
    Windows,
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Linux => "linux",
            Self::Macos => "macos",
            Self::Windows => "windows",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TaskKey {
    pub repo: String,
    pub issue: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum Power {
    #[default]
    Awake,
    Sleeping {
        since: i64,
        grace_until: i64,
    },
    PresumedAsleep {
        since: i64,
        grace_until: i64,
    },
}

impl Power {
    pub fn awake(&self) -> bool {
        matches!(self, Self::Awake)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeInstance {
    #[serde(default)]
    pub running_version: String,
    #[serde(default)]
    pub running_commit: Option<String>,
    #[serde(default)]
    pub started_at: String,
    pub id: String,
    pub pid: u32,
    #[serde(default)]
    pub upgrading: bool,
    #[serde(default)]
    pub draining_since: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatTurn {
    #[serde(default)]
    pub task: Option<TaskKey>,
    #[serde(default)]
    pub review: bool,
    pub started_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatHeld {
    #[serde(default)]
    pub id: Option<u64>,
    pub reason: String,
    #[serde(default)]
    pub queued: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatActivity {
    pub observed_since: String,
    #[serde(default)]
    pub last_turn_ended_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatRecord {
    pub seat: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub turn: Option<SeatTurn>,
    #[serde(default)]
    pub held: Option<SeatHeld>,
    #[serde(default)]
    pub activity: Option<SeatActivity>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRecord {
    pub host: String,
    #[serde(default)]
    pub main_node: bool,
    #[serde(default)]
    pub power: Power,
    #[serde(default)]
    pub bridge: Option<BridgeInstance>,
    #[serde(default)]
    pub seats: Vec<SeatRecord>,
    #[serde(default)]
    pub memcap_gb: u64,
    #[serde(default)]
    pub work_root_free_gb: u64,
    #[serde(default)]
    pub min_free_gb: Option<u64>,
    #[serde(default)]
    pub free_measured: bool,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "manager", rename_all = "lowercase")]
pub enum BuilderRestarts {
    Systemd { unit: String, nrestarts: u64 },
    Launchd { label: String, runs: u64 },
}

impl BuilderRestarts {
    pub fn count(&self) -> u64 {
        match self {
            Self::Systemd { nrestarts, .. } => *nrestarts,
            Self::Launchd { runs, .. } => *runs,
        }
    }
}

impl fmt::Display for BuilderRestarts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Systemd { unit, nrestarts } => {
                write!(f, "{} NRestarts={nrestarts}", single_line(unit, 100))
            }
            Self::Launchd { label, runs } => {
                write!(f, "{} runs={runs}", single_line(label, 100))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartWindow {
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
}

impl RestartWindow {
    pub fn expects_outage(self, now: DateTime<Utc>) -> bool {
        now >= self.starts_at && now < self.ends_at
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutgoingBuilder {
    pub pid: u32,
    pub jobs: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuilderRecord {
    pub label: String,
    #[serde(default)]
    pub reachable: bool,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub image_digest: Option<String>,
    #[serde(default)]
    pub outgoing: Option<OutgoingBuilder>,
    #[serde(default)]
    pub restart_window: Option<RestartWindow>,
    #[serde(default)]
    pub restarts: Option<BuilderRestarts>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BuildStatus {
    Queued,
    Running,
    Pass,
    Fail,
    NotRun,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub id: String,
    #[serde(default)]
    pub repo: String,
    pub host: String,
    pub status: BuildStatus,
    pub started_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShutdownRequeue {
    pub builder: String,
    pub build_id: String,
    pub at: DateTime<Utc>,
}

/// One current implementor assignment of an open owner-priority task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PriorityAssignment {
    pub task: TaskKey,
    pub seat: String,
    pub priority: String,
    pub assignment: String,
    pub assigned_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waits: Vec<String>,
}

/// A record the priority join needed and could not read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EvidenceGap {
    pub reference: String,
    pub detail: String,
}

#[derive(Debug, Default)]
pub struct Snapshot {
    pub bridges: Vec<HostRecord>,
    pub builders: Vec<BuilderRecord>,
    pub runs: Vec<Summary>,
    pub local_run_timeouts: BTreeMap<String, Duration>,
    pub awaiting_intake: BTreeMap<String, (String, String)>,
    pub truncated_waits: BTreeSet<String>,
    pub shutdown_requeues: Vec<ShutdownRequeue>,
    pub priority: Vec<PriorityAssignment>,
    pub priority_gaps: Vec<EvidenceGap>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Finding {
    Nightly {
        repo: String,
        due: i64,
        platform: Platform,
        head: Option<String>,
        build_id: Option<String>,
        problem: NightlyProblem,
        refusal: Option<String>,
    },
    MissingBridge {
        host: String,
        unserved_seats: Vec<String>,
    },
    StaleBridge {
        host: String,
        last_heartbeat: DateTime<Utc>,
        unserved_seats: Vec<String>,
    },
    StuckBridge {
        host: String,
        instance: String,
        upgrading: bool,
        since: DateTime<Utc>,
        last_heartbeat: DateTime<Utc>,
        unserved_seats: Vec<String>,
    },
    UnreachableBuilder {
        builder: String,
    },
    NonActiveBuilder {
        builder: String,
        state: String,
    },
    BuilderRestarts {
        builder: String,
        evidence: BuilderRestarts,
    },
    ShutdownRequeues {
        builder: String,
        build_ids: Vec<String>,
    },
    QueuedBuild {
        builder: String,
        build_id: String,
        elapsed_secs: u64,
    },
    OverdueBuild {
        builder: String,
        build_id: String,
        elapsed_secs: u64,
        timeout_secs: u64,
    },
    IdlePrioritySeat {
        incident: String,
        task: TaskKey,
        seat: String,
        host: String,
        priority: String,
        assigned_at: DateTime<Utc>,
        #[serde(skip_serializing_if = "Option::is_none")]
        last_turn_ended_at: Option<DateTime<Utc>>,
        idle_since: DateTime<Utc>,
        elapsed_secs: u64,
        threshold_secs: u64,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        waits: Vec<String>,
    },
    PriorityActivityUnknown {
        incident: String,
        task: TaskKey,
        seat: String,
        host: String,
        priority: String,
        assigned_at: DateTime<Utc>,
        elapsed_secs: u64,
        threshold_secs: u64,
        reason: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        waits: Vec<String>,
    },
    PriorityEvidenceUnavailable {
        reference: String,
        detail: String,
    },
}

fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

impl Finding {
    pub fn overdue_build_key(host: &str, build_id: &str) -> String {
        format!(
            "overdue-build:{}:{}",
            single_line(host, 100),
            single_line(build_id, 100)
        )
    }

    pub fn incident_key(&self) -> String {
        let clean = |s: &str| single_line(s, 100);
        match self {
            Self::Nightly {
                repo,
                due,
                platform,
                problem,
                ..
            } => format!(
                "nightly:{}:{due}:{platform}:{}",
                clean(repo),
                problem.class()
            ),
            Self::MissingBridge { host, .. } => format!("missing-bridge:{}", clean(host)),
            Self::StaleBridge { host, .. } => format!("stale-bridge:{}", clean(host)),
            Self::StuckBridge { host, instance, .. } => {
                format!("stuck-bridge:{}:{}", clean(host), clean(instance))
            }
            Self::UnreachableBuilder { builder } => {
                format!("unreachable-builder:{}", clean(builder))
            }
            Self::NonActiveBuilder { builder, .. } => {
                format!("non-active-builder:{}", clean(builder))
            }
            Self::BuilderRestarts { builder, .. } => {
                format!("builder-restarts:{}", clean(builder))
            }
            Self::ShutdownRequeues { builder, .. } => {
                format!("shutdown-requeues:{}", clean(builder))
            }
            Self::QueuedBuild { build_id, .. } => format!("queued-build:{}", clean(build_id)),
            Self::OverdueBuild {
                builder, build_id, ..
            } => Self::overdue_build_key(builder, build_id),
            Self::IdlePrioritySeat { incident, .. }
            | Self::PriorityActivityUnknown { incident, .. } => single_line(incident, 300),
            Self::PriorityEvidenceUnavailable { reference, .. } => {
                format!("priority-evidence:{}", clean(reference))
            }
        }
    }

    /// Convert to an `evt.watcher.stall.v2` [`Stall`].
    pub fn to_stall(&self, limits: &HealthLimits, now: DateTime<Utc>) -> Stall {
        let key = self.incident_key();
        let summary = self.to_string();
        let (about, body) = match self {
            Self::Nightly {
                repo,
                due,
                platform,
                head,
                build_id,
                problem,
                refusal,
            } => {
                let since = DateTime::from_timestamp(*due, 0).unwrap_or(now);
                let lim = limits
                    .nightly
                    .map_or_else(|| json!({"name": "nightly"}), |d| limit_secs("nightly", d));
                (
                    Some(About {
                        repo: Some(repo.clone()),
                        head: head.clone(),
                        ..About::default()
                    }),
                    json!({
                        "kind": "nightly",
                        "repo": repo,
                        "due": due,
                        "platform": platform.to_string(),
                        "head": head,
                        "build_id": build_id,
                        "problem": problem.wire(),
                        "refusal": refusal,
                        "since": utc_stamp(since),
                        "limit": lim,
                    }),
                )
            }
            Self::MissingBridge {
                host,
                unserved_seats,
            } => (
                None,
                json!({
                    "kind": "missing_bridge",
                    "host": host,
                    "unserved_seats": unserved_seats,
                }),
            ),
            Self::StaleBridge {
                host,
                last_heartbeat,
                unserved_seats,
            } => {
                let lim = limits.heartbeat_limit.map_or_else(
                    || json!({"name": "stale_bridge"}),
                    |d| limit_secs("stale_bridge", d),
                );
                (
                    None,
                    json!({
                        "kind": "stale_bridge",
                        "host": host,
                        "last_heartbeat": rfc3339(*last_heartbeat),
                        "unserved_seats": unserved_seats,
                        "since": utc_stamp(*last_heartbeat),
                        "limit": lim,
                    }),
                )
            }
            Self::StuckBridge {
                host,
                instance,
                upgrading,
                since,
                last_heartbeat,
                unserved_seats,
            } => {
                let lim = limits.drain_limit.map_or_else(
                    || json!({"name": "stuck_bridge"}),
                    |d| limit_secs("stuck_bridge", d),
                );
                (
                    None,
                    json!({
                        "kind": "stuck_bridge",
                        "host": host,
                        "instance": instance,
                        "upgrading": upgrading,
                        "since": rfc3339(*since),
                        "last_heartbeat": rfc3339(*last_heartbeat),
                        "unserved_seats": unserved_seats,
                        "limit": lim,
                    }),
                )
            }
            Self::UnreachableBuilder { builder } => (
                None,
                json!({
                    "kind": "unreachable_builder",
                    "builder": builder,
                }),
            ),
            Self::NonActiveBuilder { builder, state } => (
                None,
                json!({
                    "kind": "non_active_builder",
                    "builder": builder,
                    "state": state,
                }),
            ),
            Self::BuilderRestarts { builder, evidence } => (
                None,
                json!({
                    "kind": "builder_restarts",
                    "builder": builder,
                    "evidence": evidence,
                }),
            ),
            Self::ShutdownRequeues { builder, build_ids } => {
                let mut body = json!({
                    "kind": "shutdown_requeues",
                    "builder": builder,
                    "build_ids": build_ids,
                });
                if let Some(d) = limits.requeue_window {
                    body["limit"] = limit_secs("shutdown_requeues", d);
                }
                (None, body)
            }
            Self::QueuedBuild {
                builder,
                build_id,
                elapsed_secs,
            } => {
                let since = now - TimeDelta::seconds(*elapsed_secs as i64);
                let lim = limits.queue_limit.map_or_else(
                    || json!({"name": "queued_build"}),
                    |d| limit_secs("queued_build", d),
                );
                (
                    None,
                    json!({
                        "kind": "queued_build",
                        "builder": builder,
                        "build_id": build_id,
                        "elapsed_secs": elapsed_secs,
                        "since": utc_stamp(since),
                        "limit": lim,
                    }),
                )
            }
            Self::OverdueBuild {
                builder,
                build_id,
                elapsed_secs,
                timeout_secs,
            } => {
                let since = now - TimeDelta::seconds(*elapsed_secs as i64);
                (
                    None,
                    json!({
                        "kind": "overdue_build",
                        "builder": builder,
                        "build_id": build_id,
                        "elapsed_secs": elapsed_secs,
                        "timeout_secs": timeout_secs,
                        "since": utc_stamp(since),
                    }),
                )
            }
            Self::IdlePrioritySeat {
                incident,
                task,
                seat,
                host,
                priority,
                assigned_at,
                last_turn_ended_at,
                idle_since,
                elapsed_secs,
                threshold_secs,
                waits,
            } => {
                let mut body = json!({
                    "kind": "idle_priority_seat",
                    "incident": single_line(incident, 300),
                    "task": task,
                    "seat": seat,
                    "host": host,
                    "priority": priority,
                    "assigned_at": rfc3339(*assigned_at),
                    "idle_since": rfc3339(*idle_since),
                    "elapsed_secs": elapsed_secs,
                    "threshold_secs": threshold_secs,
                    "since": utc_stamp(*idle_since),
                    "limit": {
                        "name": "priority_idle_minutes",
                        "seconds": (*threshold_secs).max(1),
                    },
                });
                if let Some(last) = last_turn_ended_at {
                    body["last_turn_ended_at"] = json!(rfc3339(*last));
                }
                if !waits.is_empty() {
                    body["waits"] = json!(waits);
                }
                (
                    Some(About {
                        repo: Some(task.repo.clone()),
                        issue: Some(task.issue),
                        ..About::default()
                    }),
                    body,
                )
            }
            Self::PriorityActivityUnknown {
                incident,
                task,
                seat,
                host,
                priority,
                assigned_at,
                elapsed_secs,
                threshold_secs,
                reason,
                waits,
            } => {
                let mut body = json!({
                    "kind": "priority_activity_unknown",
                    "incident": single_line(incident, 300),
                    "task": task,
                    "seat": seat,
                    "host": host,
                    "priority": priority,
                    "assigned_at": rfc3339(*assigned_at),
                    "elapsed_secs": elapsed_secs,
                    "threshold_secs": threshold_secs,
                    "reason": reason,
                    "since": utc_stamp(*assigned_at),
                    "limit": {
                        "name": "priority_idle_minutes",
                        "seconds": (*threshold_secs).max(1),
                    },
                });
                if !waits.is_empty() {
                    body["waits"] = json!(waits);
                }
                (
                    Some(About {
                        repo: Some(task.repo.clone()),
                        issue: Some(task.issue),
                        ..About::default()
                    }),
                    body,
                )
            }
            Self::PriorityEvidenceUnavailable { reference, detail } => (
                None,
                json!({
                    "kind": "priority_evidence_unavailable",
                    "reference": reference,
                    "detail": detail,
                }),
            ),
        };
        Stall::simple(key, about, body, summary)
    }
}

/// The incident key shared by every assigned-seat inactivity check.
pub fn assigned_idle_incident(seat: &str, task: &TaskKey, assignment: &str) -> String {
    format!(
        "assigned-idle:{seat}:{}#{}:{assignment}",
        task.repo, task.issue
    )
}

/// A fresh, awake heartbeat of a bridge that is not draining: its seats are served.
pub fn serves(record: &HostRecord, heartbeat_limit: Option<TimeDelta>, now: DateTime<Utc>) -> bool {
    let draining = record
        .bridge
        .as_ref()
        .is_some_and(|b| b.upgrading || b.draining_since.is_some());
    let fresh = parse_stamp(&record.updated_at)
        .is_some_and(|at| heartbeat_limit.is_none_or(|limit| now - at < limit));
    fresh && !draining && record.power.awake()
}

/// Evaluate one snapshot against the fleet rules and injected limits at `now`.
pub fn evaluate(
    policy: &FleetRules,
    limits: &HealthLimits,
    snapshot: &Snapshot,
    now: DateTime<Utc>,
) -> Vec<Finding> {
    let mut findings = Vec::new();
    check_bridges(policy, limits, &snapshot.bridges, now, &mut findings);
    for record in &snapshot.builders {
        check_builder(policy, record, now, &mut findings);
    }
    if let Some(requeue_window) = limits.requeue_window {
        let mut requeues = BTreeMap::<_, BTreeSet<_>>::new();
        for event in &snapshot.shutdown_requeues {
            let age = now - event.at;
            if (TimeDelta::zero()..=requeue_window).contains(&age) {
                requeues
                    .entry(&event.builder)
                    .or_default()
                    .insert(&event.build_id);
            }
        }
        for (builder, ids) in requeues {
            if ids.len() >= 2 {
                findings.push(Finding::ShutdownRequeues {
                    builder: builder.clone(),
                    build_ids: ids.into_iter().cloned().collect(),
                });
            }
        }
    }
    let recorded = snapshot
        .runs
        .iter()
        .map(|r| (&r.id, &r.host, &r.started_at, r.status));
    let pending = snapshot
        .awaiting_intake
        .iter()
        .map(|(id, (host, stamp))| (id, host, stamp, BuildStatus::Queued));
    for (id, host, stamp, status) in recorded.chain(pending) {
        let Some(started) = parse_stamp(stamp) else {
            continue;
        };
        let age = now - started;
        match status {
            BuildStatus::Queued => {
                if let Some(limit) = limits.queue_limit
                    && age > limit
                {
                    findings.push(Finding::QueuedBuild {
                        builder: host.clone(),
                        build_id: id.clone(),
                        elapsed_secs: age.num_seconds() as u64,
                    });
                }
            }
            BuildStatus::Running => {
                let run_timeout = snapshot
                    .local_run_timeouts
                    .get(id)
                    .copied()
                    .or(limits.turn_timeout);
                if let Some(timeout) = run_timeout
                    && age.to_std().is_ok_and(|d| d > timeout)
                {
                    findings.push(Finding::OverdueBuild {
                        builder: host.clone(),
                        build_id: id.clone(),
                        elapsed_secs: age.num_seconds() as u64,
                        timeout_secs: timeout.as_secs(),
                    });
                }
            }
            _ => {}
        }
    }
    check_priority(limits, snapshot, now, &mut findings);
    findings
}

pub fn check_bridges(
    policy: &FleetRules,
    limits: &HealthLimits,
    records: &[HostRecord],
    now: DateTime<Utc>,
    findings: &mut Vec<Finding>,
) {
    let mut by_host = BTreeMap::<_, Vec<_>>::new();
    let mut serving = BTreeSet::new();
    for record in records {
        if record.bridge.is_none() && record.seats.is_empty() && record.memcap_gb == 0 {
            continue;
        }
        let Some(at) = parse_stamp(&record.updated_at) else {
            continue;
        };
        by_host
            .entry(record.host.as_str())
            .or_default()
            .push((record, at));
        if serves(record, limits.heartbeat_limit, now) {
            serving.extend(record.seats.iter().map(|seat| seat.seat.as_str()));
        }
    }
    for (host, expected) in &policy.bridge_hosts {
        let host_records = by_host.get(host.as_str()).map_or(&[][..], Vec::as_slice);
        let unserved = || {
            expected
                .iter()
                .filter(|s| !serving.contains(s.as_str()))
                .cloned()
                .collect::<Vec<_>>()
        };
        match host_records.iter().map(|(_, at)| *at).max() {
            None => findings.push(Finding::MissingBridge {
                host: host.clone(),
                unserved_seats: unserved(),
            }),
            Some(last_heartbeat) => {
                if let Some(limit) = limits.heartbeat_limit
                    && now - last_heartbeat >= limit
                {
                    findings.push(Finding::StaleBridge {
                        host: host.clone(),
                        last_heartbeat,
                        unserved_seats: unserved(),
                    });
                }
            }
        }
        if let Some(drain_limit) = limits.drain_limit {
            for (record, last_heartbeat) in host_records {
                if let Some(bridge) = &record.bridge
                    && let Some(since) = bridge.draining_since.as_deref().and_then(parse_stamp)
                    && since <= *last_heartbeat
                    && now - since > drain_limit
                {
                    findings.push(Finding::StuckBridge {
                        host: host.clone(),
                        instance: bridge.id.clone(),
                        upgrading: bridge.upgrading,
                        since,
                        last_heartbeat: *last_heartbeat,
                        unserved_seats: unserved(),
                    });
                }
            }
        }
    }
    // In v3, a draining bridge in `doc.state.host` is still reported even without bridge_hosts.
    if let Some(drain_limit) = limits.drain_limit {
        for (host, host_records) in &by_host {
            if policy.bridge_hosts.contains_key(*host) {
                continue;
            }
            for (record, last_heartbeat) in host_records {
                if let Some(bridge) = &record.bridge
                    && let Some(since) = bridge.draining_since.as_deref().and_then(parse_stamp)
                    && since <= *last_heartbeat
                    && now - since > drain_limit
                {
                    let unserved = record
                        .seats
                        .iter()
                        .filter(|s| !serving.contains(s.seat.as_str()))
                        .map(|s| s.seat.clone())
                        .collect();
                    findings.push(Finding::StuckBridge {
                        host: (*host).to_owned(),
                        instance: bridge.id.clone(),
                        upgrading: bridge.upgrading,
                        since,
                        last_heartbeat: *last_heartbeat,
                        unserved_seats: unserved,
                    });
                }
            }
        }
    }
}

pub fn check_builder(
    policy: &FleetRules,
    record: &BuilderRecord,
    now: DateTime<Utc>,
    findings: &mut Vec<Finding>,
) {
    if !record.reachable && !record.restart_window.is_some_and(|w| w.expects_outage(now)) {
        findings.push(Finding::UnreachableBuilder {
            builder: record.label.clone(),
        });
    }
    let expected = match record.state.as_str() {
        "active" | "retired" => true,
        "comparison" => record.image_digest.is_some(),
        "draining" => {
            record.restart_window.is_some()
                || record.outgoing.is_some()
                || policy.builder_drains.contains_key(&record.label)
        }
        _ => false,
    };
    if !expected {
        findings.push(Finding::NonActiveBuilder {
            builder: record.label.clone(),
            state: record.state.clone(),
        });
    }
    if let Some(evidence) = &record.restarts
        && evidence.count() >= 2
    {
        findings.push(Finding::BuilderRestarts {
            builder: record.label.clone(),
            evidence: evidence.clone(),
        });
    }
}

enum SeatClock {
    Running,
    Idle(DateTime<Utc>, Option<DateTime<Utc>>),
    Unknown(String),
}

fn seat_clock(served: &[(&HostRecord, &SeatRecord)], assigned_at: DateTime<Utc>) -> SeatClock {
    if served.iter().any(|(_, seat)| seat.turn.is_some()) {
        return SeatClock::Running;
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
        return SeatClock::Unknown("the serving bridge does not advertise turn activity".into());
    }
    let last = evidence.iter().filter_map(|(_, last)| *last).max();
    let covered = evidence.iter().any(|(since, _)| *since <= assigned_at);
    match last {
        Some(last) => SeatClock::Idle(last.max(assigned_at), Some(last)),
        None if covered => SeatClock::Idle(assigned_at, None),
        None => {
            let since = evidence
                .iter()
                .map(|(since, _)| *since)
                .min()
                .expect("not empty");
            SeatClock::Unknown(format!(
                "the serving bridge has observed the seat only since {}, after the assignment",
                utc_stamp(since)
            ))
        }
    }
}

fn check_priority(
    limits: &HealthLimits,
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
    let Some(threshold) = limits.priority_idle else {
        return;
    };
    let secs = |d: TimeDelta| d.to_std().map_or(0, |d| d.as_secs());
    for a in &snapshot.priority {
        let served: Vec<_> = snapshot
            .bridges
            .iter()
            .filter(|record| serves(record, limits.heartbeat_limit, now))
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
        match seat_clock(&served, a.assigned_at) {
            SeatClock::Running => {}
            SeatClock::Idle(since, last_turn_ended_at) => {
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
            SeatClock::Unknown(reason) => {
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

/// Pure join moved from v2 `crates/gh/src/fleet_priority.rs`.
pub mod priority_join {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TreeInfo {
        pub host: String,
        pub seat: String,
        pub task: TaskKey,
        pub review: bool,
        pub created_at: String,
        pub seq: Option<u64>,
        pub handoff_seq: Option<u64>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct EndedInfo {
        pub seq: u64,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct SequencePriority {
        pub level: String,
        pub source: String,
    }

    #[derive(Debug, Clone, Default)]
    pub struct TaskRecords {
        pub ended: Option<EndedInfo>,
        pub open_issue: bool,
        pub priority_labels: Vec<String>,
        pub sequence: Option<SequencePriority>,
        pub handoff_at: Option<String>,
        pub waits: Vec<String>,
    }

    pub struct Shared<'a> {
        pub controller: &'a str,
        pub hosts: &'a [HostRecord],
        pub holds: &'a Holds,
    }

    fn gap(reference: impl Into<String>, detail: &str) -> EvidenceGap {
        EvidenceGap {
            reference: reference.into(),
            detail: detail.into(),
        }
    }

    pub fn join(
        shared: &Shared<'_>,
        tree: &TreeInfo,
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
        if !records.open_issue {
            return Ok(None);
        }
        let mut priority: Vec<String> = records
            .priority_labels
            .iter()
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
        .ok_or_else(|| {
            gap(
                format!("{}#{}", task.repo, task.issue),
                "the assignment has no readable time",
            )
        })?;
        let assignment = handoff.map_or_else(
            || format!("tree {}", single_line(&tree.created_at, 32)),
            |seq| format!("note #{seq}"),
        );
        let hold = shared
            .hosts
            .iter()
            .filter(|h| h.seats.iter().any(|s| s.seat == tree.seat))
            .find_map(|h| shared.holds.holding(&h.host, &tree.seat, shared.controller))
            .map(|h| single_line(&h.describe(), 300));
        Ok(Some(PriorityAssignment {
            task: task.clone(),
            seat: tree.seat.clone(),
            priority: priority.join("; "),
            assignment,
            assigned_at,
            hold,
            waits: records.waits,
        }))
    }
}

/// Build a [`Snapshot`] from v3 `doc.state.host.*`, `doc.state.task.*`, `doc.state.seat.*`
/// and `doc.rules.v2`.
pub fn snapshot_from_state(
    hosts: &[Value],
    tasks: &[Value],
    seats: &[Value],
    rules: &Rules,
) -> Snapshot {
    let seat_docs: BTreeMap<String, SeatRecord> = seats
        .iter()
        .filter_map(|v| {
            let name = v["seat"].as_str()?;
            serde_json::from_value::<SeatRecord>(v.clone())
                .ok()
                .map(|r| (name.to_owned(), r))
        })
        .collect();
    let mut bridges = Vec::new();
    for v in hosts {
        let Ok(mut record) = serde_json::from_value::<HostRecord>(v.clone()) else {
            continue;
        };
        for s in &mut record.seats {
            if let Some(doc) = seat_docs.get(&s.seat) {
                if s.turn.is_none() {
                    s.turn = doc.turn.clone();
                }
                if s.held.is_none() {
                    s.held = doc.held.clone();
                }
                if s.activity.is_none() {
                    s.activity = doc.activity.clone();
                }
            }
        }
        // Attach standalone `doc.state.seat` entries that name this host and are not inline.
        for v_seat in seats {
            let Some(host_name) = v_seat["host"].as_str() else {
                continue;
            };
            if host_name != record.host {
                continue;
            }
            let Some(name) = v_seat["seat"].as_str() else {
                continue;
            };
            if record.seats.iter().any(|s| s.seat == name) {
                continue;
            }
            if let Ok(sr) = serde_json::from_value::<SeatRecord>(v_seat.clone()) {
                record.seats.push(sr);
            }
        }
        bridges.push(record);
    }
    let shared = priority_join::Shared {
        controller: rules.controller_name(),
        hosts: &bridges,
        holds: &rules.dispatch_hold,
    };
    let mut priority = Vec::new();
    let mut priority_gaps = Vec::new();
    for task_doc in tasks {
        if task_doc["closed_at"].is_string() || task_doc["landed"].is_object() {
            continue;
        }
        if task_doc["priority"].as_bool() != Some(true) {
            continue;
        }
        let (Some(repo), Some(issue)) = (task_doc["repo"].as_str(), task_doc["issue"].as_u64())
        else {
            continue;
        };
        let Some(trees) = task_doc["trees"].as_array() else {
            continue;
        };
        // Pick the current implementor tree: highest handoff seq, tie-break by created_at.
        let current = trees
            .iter()
            .filter(|t| t["review"].as_bool() != Some(true))
            .max_by(|a, b| {
                let sa = a["handoff"]["seq"].as_u64().unwrap_or(0);
                let sb = b["handoff"]["seq"].as_u64().unwrap_or(0);
                sa.cmp(&sb)
                    .then_with(|| a["created_at"].as_str().cmp(&b["created_at"].as_str()))
            });
        let Some(tree_val) = current else {
            continue;
        };
        let (Some(host), Some(seat), Some(created_at)) = (
            tree_val["host"].as_str(),
            tree_val["seat"].as_str(),
            tree_val["created_at"].as_str(),
        ) else {
            continue;
        };
        let tree = priority_join::TreeInfo {
            host: host.to_owned(),
            seat: seat.to_owned(),
            task: TaskKey {
                repo: repo.to_owned(),
                issue,
            },
            review: false,
            created_at: created_at.to_owned(),
            seq: tree_val["handoff"]["seq"].as_u64(),
            handoff_seq: tree_val["handoff"]["seq"].as_u64(),
        };
        let mut waits = Vec::new();
        if let Some(on) = task_doc["waits"]["on"].as_str() {
            let detail = task_doc["waits"]["detail"].as_str().unwrap_or("");
            if detail.is_empty() {
                waits.push(format!("waiting on {on}"));
            } else {
                waits.push(format!("waiting on {on}: {}", single_line(detail, 80)));
            }
        }
        let records = priority_join::TaskRecords {
            ended: None,
            open_issue: true,
            priority_labels: vec!["priority".into()],
            sequence: None,
            handoff_at: tree_val["handoff"]["at"].as_str().map(str::to_owned),
            waits,
        };
        match priority_join::join(&shared, &tree, records) {
            Ok(Some(a)) => priority.push(a),
            Ok(None) => {}
            Err(gap) => priority_gaps.push(gap),
        }
    }
    Snapshot {
        bridges,
        priority,
        priority_gaps,
        ..Snapshot::default()
    }
}

fn seats_text(seats: &[String]) -> String {
    if seats.is_empty() {
        "none".into()
    } else {
        seats.join(", ")
    }
}

fn waits_text(waits: &[String]) -> String {
    if waits.is_empty() {
        "none known".into()
    } else {
        waits
            .iter()
            .map(|w| single_line(w, 100))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let clean = |s: &str| single_line(s, 100);
        match self {
            Self::Nightly {
                repo,
                due,
                platform,
                head,
                build_id,
                problem,
                refusal,
            } => {
                let due_stamp =
                    DateTime::from_timestamp(*due, 0).map_or_else(|| due.to_string(), utc_stamp);
                write!(
                    f,
                    "nightly {} {due_stamp} {platform}: {problem}",
                    clean(repo)
                )?;
                if let Some(head) = head {
                    write!(f, ", commit {}", clean(head))?;
                }
                if let Some(id) = build_id {
                    write!(f, ", build {}", clean(id))?;
                }
                if let Some(reason) = refusal {
                    write!(f, ", {}", clean(reason))?;
                }
                Ok(())
            }
            Self::MissingBridge {
                host,
                unserved_seats,
            } => write!(
                f,
                "bridge {} has no heartbeat; unserved seats: {}",
                clean(host),
                seats_text(unserved_seats)
            ),
            Self::StaleBridge {
                host,
                last_heartbeat,
                unserved_seats,
            } => write!(
                f,
                "bridge {} heartbeat stale (last heartbeat {}, unserved seats: {})",
                clean(host),
                utc_stamp(*last_heartbeat),
                seats_text(unserved_seats)
            ),
            Self::StuckBridge {
                host,
                instance,
                upgrading,
                since,
                last_heartbeat,
                unserved_seats,
            } => write!(
                f,
                "bridge {} instance {} {} since {} (last heartbeat {}, unserved seats: {})",
                clean(host),
                clean(instance),
                if *upgrading { "upgrading" } else { "draining" },
                utc_stamp(*since),
                utc_stamp(*last_heartbeat),
                seats_text(unserved_seats)
            ),
            Self::UnreachableBuilder { builder } => {
                write!(f, "builder {} is unreachable", clean(builder))
            }
            Self::NonActiveBuilder { builder, state } => {
                write!(f, "builder {} is {}", clean(builder), clean(state))
            }
            Self::BuilderRestarts { builder, evidence } => write!(
                f,
                "builder {} has repeated service restarts ({evidence})",
                clean(builder)
            ),
            Self::ShutdownRequeues { builder, build_ids } => write!(
                f,
                "builder {} requeued {} builds on shutdown ({})",
                clean(builder),
                build_ids.len(),
                build_ids
                    .iter()
                    .map(|id| clean(id))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::QueuedBuild {
                builder,
                build_id,
                elapsed_secs,
            } => write!(
                f,
                "build {} on {} queued for {elapsed_secs}s",
                clean(build_id),
                clean(builder)
            ),
            Self::OverdueBuild {
                builder,
                build_id,
                elapsed_secs,
                timeout_secs,
            } => write!(
                f,
                "build {} on {} running for {elapsed_secs}s (timeout {timeout_secs}s)",
                clean(build_id),
                clean(builder)
            ),
            Self::IdlePrioritySeat {
                task,
                seat,
                host,
                priority,
                idle_since,
                elapsed_secs,
                threshold_secs,
                waits,
                ..
            } => write!(
                f,
                "priority task {}#{} ({}) on {} ({}) idle since {} \
                 ({elapsed_secs}s >= {threshold_secs}s); waits: {}",
                clean(&task.repo),
                task.issue,
                clean(priority),
                clean(seat),
                clean(host),
                utc_stamp(*idle_since),
                waits_text(waits)
            ),
            Self::PriorityActivityUnknown {
                task,
                seat,
                host,
                priority,
                elapsed_secs,
                threshold_secs,
                reason,
                waits,
                ..
            } => write!(
                f,
                "priority task {}#{} ({}) on {} ({}) activity unknown \
                 ({}, {elapsed_secs}s >= {threshold_secs}s); waits: {}",
                clean(&task.repo),
                task.issue,
                clean(priority),
                clean(seat),
                clean(host),
                clean(reason),
                waits_text(waits)
            ),
            Self::PriorityEvidenceUnavailable { reference, detail } => write!(
                f,
                "owner-priority evidence unavailable at {}: {}",
                clean(reference),
                clean(detail)
            ),
        }
    }
}
