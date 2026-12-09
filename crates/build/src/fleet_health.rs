//! Read-only fleet diagnostics shared by the CLI and periodic consumers.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use futures::{StreamExt, TryStreamExt, stream};
use hgl_ai_bus::Bus;
use hgl_ai_config::Fleet;
use hgl_ai_proto::build::{BuildStatus, BuilderRecord, BuilderRestarts, Summary, check_build_id};
use hgl_ai_proto::redact::single_line;
use hgl_ai_proto::{HostRecord, Seat, parse_stamp, utc_stamp};
use serde::Serialize;

use crate::store::{SHUTDOWN_REQUEUE, StoreError};

const HEARTBEAT_LIMIT: TimeDelta = TimeDelta::minutes(5);
const DRAIN_LIMIT: TimeDelta = TimeDelta::minutes(30);
const REQUEUE_WINDOW: TimeDelta = TimeDelta::hours(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Finding {
    MissingBridge {
        host: String,
        unserved_seats: Vec<Seat>,
    },
    StaleBridge {
        host: String,
        last_heartbeat: DateTime<Utc>,
        unserved_seats: Vec<Seat>,
    },
    StuckBridge {
        host: String,
        instance: String,
        upgrading: bool,
        since: DateTime<Utc>,
        last_heartbeat: DateTime<Utc>,
        unserved_seats: Vec<Seat>,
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
    OverdueBuild {
        builder: String,
        build_id: String,
        elapsed_secs: u64,
        timeout_secs: u64,
    },
}

impl Finding {
    /// The incident this finding belongs to. It names the affected host, builder or build,
    /// never evidence that moves while the fault lasts (heartbeat age, restart count,
    /// builds added to a requeue list), so a subscriber can suppress repeats of one
    /// incident and tell a recurrence after clearing from a continuation (hgl-ai#1423).
    /// Names are single-line and bounded so the key is safe in hub state.
    pub fn incident_key(&self) -> String {
        let clean = |s: &str| single_line(s, 100);
        match self {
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
            Self::OverdueBuild {
                builder, build_id, ..
            } => format!("overdue-build:{}:{}", clean(builder), clean(build_id)),
        }
    }
}

#[derive(Debug)]
pub struct ShutdownRequeue {
    pub builder: String,
    pub build_id: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Default)]
pub struct Snapshot {
    pub bridges: Vec<HostRecord>,
    pub builders: Vec<BuilderRecord>,
    pub runs: Vec<Summary>,
    pub shutdown_requeues: Vec<ShutdownRequeue>,
}

/// Read the hub without changing fleet state. Read retained revisions so a build
/// that has already resumed or finished still contributes its shutdown requeue.
pub async fn read(bus: &Bus, now: DateTime<Utc>) -> Result<Snapshot, StoreError> {
    let (bridges, builders, keys) = tokio::try_join!(
        Box::pin(bus.hosts()),
        Box::pin(bus.builders()),
        Box::pin(bus.build_keys("run.")),
    )?;
    let cutoff = (now - REQUEUE_WINDOW).timestamp();
    // The same prefix also contains run.e.<label> builder ownership records.
    let run_keys = keys.iter().filter(|key| {
        key.strip_prefix("run.")
            .is_some_and(|id| check_build_id(id).is_ok())
    });
    let (runs, shutdown_requeues) = stream::iter(run_keys)
        .map(|key| async move { read_run(bus, key, cutoff).await })
        .buffered(16)
        .try_fold(
            (Vec::new(), Vec::new()),
            |(mut runs, mut requeues), read| async {
                if let Some((run, events)) = read {
                    if run.status == BuildStatus::Running {
                        runs.push(run);
                    }
                    requeues.extend(events);
                }
                Ok((runs, requeues))
            },
        )
        .await?;
    Ok(Snapshot {
        bridges,
        builders,
        runs,
        shutdown_requeues,
    })
}

fn decode_run(key: &str, bytes: &[u8]) -> Result<Summary, StoreError> {
    serde_json::from_slice::<Summary>(bytes)
        .ok()
        .filter(|run| key.strip_prefix("run.") == Some(&run.id))
        .ok_or_else(|| StoreError::Other(format!("unreadable run {}", single_line(key, 80))))
}

async fn read_run(
    bus: &Bus,
    key: &str,
    cutoff: i64,
) -> Result<Option<(Summary, Vec<ShutdownRequeue>)>, StoreError> {
    let Some(latest) = bus.build_get(key).await? else {
        return Ok(None);
    };
    let run = decode_run(key, &latest.value)?;
    let mut requeues = Vec::new();
    if latest.created >= cutoff {
        for entry in bus.build_history(key).await? {
            if entry.created < cutoff || entry.revision > latest.revision {
                continue;
            }
            let past = decode_run(key, &entry.value)?;
            if past.status == BuildStatus::Queued
                && past.reason.as_deref() == Some(SHUTDOWN_REQUEUE)
                && let Some(at) = DateTime::from_timestamp(entry.created, 0)
            {
                requeues.push(ShutdownRequeue {
                    builder: past.proxy.unwrap_or(past.host),
                    build_id: past.id,
                    at,
                });
            }
        }
    }
    Ok(Some((run, requeues)))
}

/// Evaluate one snapshot against the fleet policy at an injected time.
pub fn evaluate(
    policy: &Fleet,
    turn_timeout: Duration,
    snapshot: &Snapshot,
    now: DateTime<Utc>,
) -> Vec<Finding> {
    let mut findings = Vec::new();
    check_bridges(policy, &snapshot.bridges, now, &mut findings);
    for record in &snapshot.builders {
        check_builder(policy, record, now, &mut findings);
    }
    let mut requeues = BTreeMap::<_, BTreeSet<_>>::new();
    for event in &snapshot.shutdown_requeues {
        let age = now - event.at;
        if (TimeDelta::zero()..=REQUEUE_WINDOW).contains(&age) {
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
    for run in &snapshot.runs {
        if run.status == BuildStatus::Running
            && let Some(started) = parse_stamp(&run.started_at)
            && let Ok(elapsed) = (now - started).to_std()
            && elapsed > turn_timeout
        {
            findings.push(Finding::OverdueBuild {
                builder: run.host.clone(),
                build_id: run.id.clone(),
                elapsed_secs: elapsed.as_secs(),
                timeout_secs: turn_timeout.as_secs(),
            });
        }
    }
    findings
}

fn check_bridges(
    policy: &Fleet,
    records: &[HostRecord],
    now: DateTime<Utc>,
    findings: &mut Vec<Finding>,
) {
    let mut by_host = BTreeMap::<_, Vec<_>>::new();
    let mut serving = BTreeSet::new();
    for record in records {
        // Bus::hosts also projects main-node monitor rows with no bridge, seats
        // or resources. They can be kept alive by a coordinator on its own.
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
        let draining = record
            .bridge
            .as_ref()
            .is_some_and(|b| b.upgrading || b.draining_since.is_some());
        if now - at < HEARTBEAT_LIMIT && !draining && record.power.awake() {
            serving.extend(record.seats.iter().map(|seat| &seat.seat));
        }
    }
    for (host, expected) in &policy.bridge_hosts {
        let records = by_host.get(host.as_str()).map_or(&[][..], Vec::as_slice);
        let unserved = || {
            expected
                .iter()
                .filter(|s| !serving.contains(s))
                .cloned()
                .collect()
        };
        match records.iter().map(|(_, at)| *at).max() {
            None => findings.push(Finding::MissingBridge {
                host: host.clone(),
                unserved_seats: unserved(),
            }),
            Some(last_heartbeat) if now - last_heartbeat >= HEARTBEAT_LIMIT => {
                findings.push(Finding::StaleBridge {
                    host: host.clone(),
                    last_heartbeat,
                    unserved_seats: unserved(),
                });
            }
            Some(_) => {}
        }
        for (record, last_heartbeat) in records {
            if let Some(bridge) = &record.bridge
                && let Some(since) = bridge.draining_since.as_deref().and_then(parse_stamp)
                && since <= *last_heartbeat
                && now - since > DRAIN_LIMIT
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

fn check_builder(
    policy: &Fleet,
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
        // Retirement is an explicit operator gate. A pinned comparison lane
        // intentionally takes only builds submitted to its specific label.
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

fn seats_text(seats: &[Seat]) -> String {
    if seats.is_empty() {
        "none".into()
    } else {
        seats
            .iter()
            .map(Seat::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let clean = |s| single_line(s, 100);
        match self {
            Self::MissingBridge {
                host,
                unserved_seats,
            } => {
                write!(
                    f,
                    "bridge {host} has no heartbeat (unserved seats: {})",
                    seats_text(unserved_seats)
                )
            }
            Self::StaleBridge {
                host,
                last_heartbeat,
                unserved_seats,
            } => {
                write!(
                    f,
                    "bridge {host} has a stale heartbeat at {} (unserved seats: {})",
                    utc_stamp(*last_heartbeat),
                    seats_text(unserved_seats)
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
                let state = if *upgrading { "upgrading" } else { "draining" };
                write!(
                    f,
                    "bridge {host}/{} stuck {state} since {} (last heartbeat {}, unserved seats: {})",
                    clean(instance),
                    utc_stamp(*since),
                    utc_stamp(*last_heartbeat),
                    seats_text(unserved_seats)
                )
            }
            Self::UnreachableBuilder { builder } => {
                write!(f, "builder {} is unreachable", clean(builder))
            }
            Self::NonActiveBuilder { builder, state } => write!(
                f,
                "builder {} is {} without a documented reason",
                clean(builder),
                clean(state)
            ),
            Self::BuilderRestarts { builder, evidence } => {
                let evidence = match evidence {
                    BuilderRestarts::Systemd { unit, nrestarts } => {
                        format!("{} NRestarts={nrestarts}", clean(unit))
                    }
                    BuilderRestarts::Launchd { label, runs } => {
                        format!("{} runs={runs}", clean(label))
                    }
                };
                write!(
                    f,
                    "builder {} has repeated service restarts ({evidence})",
                    clean(builder)
                )
            }
            Self::ShutdownRequeues { builder, build_ids } => write!(
                f,
                "builder {} requeued builds after shutdown within the last hour ({})",
                clean(builder),
                build_ids
                    .iter()
                    .map(|id| clean(id))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::OverdueBuild {
                builder,
                build_id,
                elapsed_secs,
                timeout_secs,
            } => write!(
                f,
                "orphan build {} on {} has been running for {elapsed_secs}s (turn timeout {timeout_secs}s)",
                clean(build_id),
                clean(builder)
            ),
        }
    }
}

#[cfg(test)]
mod tests;
