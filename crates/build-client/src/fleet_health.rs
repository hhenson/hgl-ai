//! Read-only fleet diagnostics shared by the CLI and periodic consumers.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use futures::{StreamExt, TryStreamExt, stream};
use hgl_ai_bus::{Bus, check_kv_key};
use hgl_ai_config::Fleet;
use hgl_ai_proto::build::{
    BuildStatus, BuilderRecord, BuilderRestarts, Summary, check_build_id, check_repo, recipe_key,
    run_key, verdict_platform,
};
use hgl_ai_proto::redact::single_line;
use hgl_ai_proto::{HostRecord, Seat, TaskKey, parse_stamp, utc_stamp};
use serde::Serialize;

use crate::request::{self, PendingReoffer, REOFFER_PENDING};
use crate::store::{self, SHUTDOWN_REQUEUE, StoreError};

mod priority;
pub use priority::{EvidenceGap, PriorityAssignment, assigned_idle_incident};

const HEARTBEAT_LIMIT: TimeDelta = TimeDelta::minutes(5);
const DRAIN_LIMIT: TimeDelta = TimeDelta::minutes(30);
const REQUEUE_WINDOW: TimeDelta = TimeDelta::hours(1);
const QUEUE_LIMIT: TimeDelta = TimeDelta::minutes(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Finding {
    Nightly {
        repo: String,
        due: i64,
        platform: hgl_ai_proto::build::Platform,
        head: Option<String>,
        build_id: Option<String>,
        problem: NightlyProblem,
        refusal: Option<String>,
    },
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
    /// An assigned seat holding an open owner-priority task has had no turn for the
    /// configured threshold (hgl-ai#1467).
    IdlePrioritySeat {
        incident: String,
        task: TaskKey,
        seat: Seat,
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
    /// The same seat without reliable turn evidence covering its assignment.
    PriorityActivityUnknown {
        incident: String,
        task: TaskKey,
        seat: Seat,
        host: String,
        priority: String,
        assigned_at: DateTime<Utc>,
        elapsed_secs: u64,
        threshold_secs: u64,
        reason: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        waits: Vec<String>,
    },
    /// A record the owner-priority join needed could not be read.
    PriorityEvidenceUnavailable {
        reference: String,
        detail: String,
    },
}

impl Finding {
    /// The incident key of a running build, independent of its age and recipe.
    pub fn overdue_build_key(host: &str, build_id: &str) -> String {
        format!(
            "overdue-build:{}:{}",
            single_line(host, 100),
            single_line(build_id, 100)
        )
    }

    /// The incident this finding belongs to. It names the affected host, builder or build,
    /// never evidence that moves while the fault lasts (heartbeat age, restart count,
    /// builds added to a requeue list), so a subscriber can suppress repeats of one
    /// incident and tell a recurrence after clearing from a continuation (hgl-ai#1423).
    /// Names are single-line and bounded so the key is safe in hub state.
    pub fn incident_key(&self) -> String {
        let clean = |s: &str| single_line(s, 100);
        match self {
            Self::Nightly {
                repo,
                due,
                platform,
                problem,
                ..
            } => {
                format!(
                    "nightly:{}:{due}:{platform}:{}",
                    clean(repo),
                    problem.class()
                )
            }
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
            // A re-offer changes the host, but the same job is still waiting.
            Self::QueuedBuild { build_id, .. } => format!("queued-build:{}", clean(build_id)),
            Self::OverdueBuild {
                builder, build_id, ..
            } => Self::overdue_build_key(builder, build_id),
            // One seat's assignment of one task, whether the clock or only its evidence
            // is missing: the same incident (hgl-ai#1467).
            Self::IdlePrioritySeat { incident, .. }
            | Self::PriorityActivityUnknown { incident, .. } => single_line(incident, 300),
            Self::PriorityEvidenceUnavailable { reference, .. } => {
                format!("priority-evidence:{}", clean(reference))
            }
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
    /// Longest step budget for a local run with a retained recipe revision.
    pub local_run_timeouts: BTreeMap<String, Duration>,
    /// Build ID to (builder, dispatch stamp) before a first run exists.
    pub awaiting_intake: BTreeMap<String, (String, String)>,
    /// Live waits whose start may have fallen out of retained history.
    pub truncated_waits: BTreeSet<String>,
    pub shutdown_requeues: Vec<ShutdownRequeue>,
    /// Current owner-priority assignments, joined by a reader with Forge access.
    pub priority: Vec<PriorityAssignment>,
    /// Records that join could not read.
    pub priority_gaps: Vec<EvidenceGap>,
}

async fn run_keys(bus: &Bus) -> Result<BTreeSet<String>, StoreError> {
    // The same prefix also contains run.e.<label> builder ownership records.
    Ok(bus
        .build_keys("run.")
        .await?
        .into_iter()
        .filter(|key| {
            key.strip_prefix("run.")
                .is_some_and(|id| check_build_id(id).is_ok())
        })
        .collect())
}

/// Read the hub without changing fleet state, including thresholds from pinned recipes.
pub async fn read(bus: &Bus, now: DateTime<Utc>) -> Result<Snapshot, StoreError> {
    let mut snapshot = read_without_recipe_timeouts(bus, now).await?;
    snapshot.local_run_timeouts = local_run_timeouts(bus, &snapshot.runs).await?;
    Ok(snapshot)
}

/// Read fleet state without looking up pinned recipes. Retained run revisions
/// still contribute shutdown requeues after the build resumes or finishes.
pub async fn read_without_recipe_timeouts(
    bus: &Bus,
    now: DateTime<Utc>,
) -> Result<Snapshot, StoreError> {
    let (bridges, builders) = tokio::try_join!(Box::pin(bus.hosts()), Box::pin(bus.builders()))?;
    let cutoff = (now - REQUEUE_WINDOW).timestamp();
    let (_, cursor_revision) = bus.state_last(REOFFER_PENDING).await?;
    let mut keys = run_keys(bus).await?;
    let mut runs = Vec::new();
    let mut awaiting_intake = BTreeMap::new();
    let mut truncated_waits = BTreeSet::new();
    let mut running = Vec::new();
    let mut requeues = BTreeMap::new();
    // Bracket the cursor and inbox observations with the run revision.
    // A move can invalidate even a *missing* delivery. Revisit only changed
    // IDs, including jobs that got their first record during the scan.
    for pass in 0..3 {
        let mut queued = BTreeMap::new();
        let mut reads = stream::iter(&keys)
            .map(|key| async move { Ok::<_, StoreError>((key, read_run(bus, key, cutoff).await?)) })
            .buffered(16);
        while let Some((key, (activity, events))) = reads.try_next().await? {
            match activity {
                Activity::Running(run, revision) => running.push((run, revision)),
                Activity::Queued(q) => {
                    queued.insert(q.run.id.clone(), q);
                }
                Activity::Inactive => {}
            }
            requeues.insert(key.clone(), events);
        }
        drop(reads);
        // Discover jobs without a record on the first pass only.
        let pending =
            match_deliveries(bus, &builders, (pass == 0).then_some(&keys), &mut queued).await?;
        // A move installs the first run before reserving the cursor. The
        // source can then acknowledge before we scan it, even while the peer
        // has no delivery. Include new keys if any move crossed discovery,
        // including one whose cursor has already been cleared.
        if pass == 0 && bus.state_last(REOFFER_PENDING).await?.1 != cursor_revision {
            keys = run_keys(bus).await?.difference(&keys).cloned().collect();
        } else {
            keys.clear();
        }
        for (id, wait) in pending {
            let key = run_key(&id);
            if bus.build_revision(&key).await? == 0 {
                awaiting_intake.insert(id, wait);
            } else {
                keys.insert(key);
            }
        }
        for (id, mut q) in queued {
            let key = run_key(&id);
            if bus.build_revision(&key).await? != q.revision {
                keys.insert(key);
            } else if let (Some(stamp), Some(origin)) = (q.dispatch, q.origin) {
                if matches!(origin, store::QueueOrigin::LowerBound(_)) {
                    truncated_waits.insert(id);
                }
                q.run.started_at = origin.stamp(&stamp).to_owned();
                runs.push(q.run);
            }
        }
        // Running can still be a provisional claim, including on a retry.
        // Confirm it after delivery reconciliation. Progress writes can
        // change its revision without returning the job to the queue.
        if !keys.is_empty() {
            continue;
        }
        let mut confirmed = Vec::new();
        for (mut run, revision) in running {
            let key = run_key(&run.id);
            let Some(latest) = bus.build_get(&key).await? else {
                continue;
            };
            if latest.revision != revision {
                run = decode_run(&key, &latest.value)?;
            }
            match run.status {
                BuildStatus::Running => confirmed.push((run, latest.revision)),
                BuildStatus::Queued => {
                    keys.insert(key);
                }
                _ => {}
            }
        }
        running = confirmed;
        if keys.is_empty() {
            runs.extend(running.into_iter().map(|(run, _)| run));
            return Ok(Snapshot {
                bridges,
                builders,
                runs,
                awaiting_intake,
                truncated_waits,
                shutdown_requeues: requeues.into_values().flatten().collect(),
                ..Snapshot::default()
            });
        }
    }
    // A failed read leaves the incident ledger intact for the next tick.
    Err(StoreError::Other(
        "queued builds changed throughout the fleet health scan".into(),
    ))
}

async fn local_run_timeouts(
    bus: &Bus,
    runs: &[Summary],
) -> Result<BTreeMap<String, Duration>, StoreError> {
    use std::collections::btree_map::Entry;

    let mut recipes = BTreeMap::new();
    let mut timeouts = BTreeMap::new();
    for run in runs.iter().filter(|run| {
        run.status == BuildStatus::Running
            && run.executor == "local"
            && !run.builder_job
            && run.proxy.is_none()
            && check_repo(&run.repo).is_ok()
            && check_kv_key(&recipe_key(&run.repo)).is_ok()
    }) {
        let Some(rev) = run.recipe_rev else { continue };
        let recipe = match recipes.entry((run.repo.as_str(), rev)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let recipe = match store::recipe_get(bus, &run.repo, Some(rev)).await {
                    Ok(recipe) => recipe,
                    Err(e @ StoreError::Bus(_)) => return Err(e),
                    Err(e) => {
                        tracing::warn!(repo = %run.repo, rev, "reading fleet-health recipe: {e}");
                        None
                    }
                };
                entry.insert(recipe)
            }
        };
        if let Some(recipe) = recipe
            && let Ok(steps) = recipe.recipe.plan(run.platform, None)
            && let Some(budget) = steps.into_iter().map(|step| step.budget()).max()
        {
            timeouts.insert(run.id.clone(), budget);
        }
    }
    Ok(timeouts)
}

struct QueuedRun {
    run: Summary,
    revision: u64,
    origin: Option<store::QueueOrigin>,
    /// Present only for a recoverable handoff or a matching live delivery.
    dispatch: Option<String>,
}

async fn match_deliveries(
    bus: &Bus,
    builders: &[BuilderRecord],
    discover: Option<&BTreeSet<String>>,
    queued: &mut BTreeMap<String, QueuedRun>,
) -> Result<BTreeMap<String, (String, String)>, StoreError> {
    // A first delivery can outlive its heartbeat without any run record.
    // On retries only the changed runs need their inboxes scanned again.
    let mut inboxes = if discover.is_some() {
        bus.retained_builder_inboxes().await?
    } else {
        BTreeMap::new()
    };
    let mut platforms: BTreeMap<_, _> = builders
        .iter()
        .map(|b| (b.label.clone(), b.platform))
        .collect();
    for q in queued.values() {
        if let Ok(inbox) = hgl_ai_proto::build::builder_inbox(&q.run.host) {
            inboxes.insert(q.run.host.clone(), inbox);
            platforms
                .entry(q.run.host.clone())
                .or_insert(q.run.platform);
        }
    }
    let mut pending = BTreeMap::new();
    for (label, inbox) in inboxes {
        for d in bus.builder_deliveries(&inbox).await? {
            let job = &d.job;
            // A terminated request can still sit above a held ACK floor.
            if let Some(platform) = platforms.get(label.as_str())
                && job
                    .verdict
                    .as_deref()
                    .is_some_and(|v| verdict_platform(v) != Some(*platform))
            {
                continue;
            }
            if let Some(q) = queued.get_mut(&job.id) {
                if q.dispatch.is_none()
                    && request::matches_queued(&q.run, job, &label)
                    && request::owns_delivery(bus, job, &label, d.seq).await?
                {
                    q.dispatch = Some(d.dispatched_at);
                }
            } else if let Some(known) = discover
                && !known.contains(&run_key(&job.id))
                && request::owns_delivery(bus, job, &label, d.seq).await?
            {
                pending
                    .entry(job.id.clone())
                    .or_insert((label.clone(), d.dispatched_at));
            }
        }
    }
    Ok(pending)
}

fn decode_run(key: &str, bytes: &[u8]) -> Result<Summary, StoreError> {
    serde_json::from_slice::<Summary>(bytes)
        .ok()
        .filter(|run| key.strip_prefix("run.") == Some(&run.id))
        .ok_or_else(|| StoreError::Other(format!("unreadable run {}", single_line(key, 80))))
}

enum Activity {
    Running(Summary, u64),
    Queued(QueuedRun),
    Inactive,
}

async fn read_run(
    bus: &Bus,
    key: &str,
    cutoff: i64,
) -> Result<(Activity, Vec<ShutdownRequeue>), StoreError> {
    let Some(latest) = bus.build_get(key).await? else {
        return Ok((Activity::Inactive, vec![]));
    };
    let run = decode_run(key, &latest.value)?;
    let mut requeues = Vec::new();
    let history = if latest.created >= cutoff || run.status == BuildStatus::Queued {
        bus.build_history(key).await?
    } else {
        vec![]
    };
    if latest.created >= cutoff {
        for entry in &history {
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
    if run.status == BuildStatus::Running {
        return Ok((Activity::Running(run, latest.revision), requeues));
    }
    if run.status == BuildStatus::Queued {
        // Even a revision that fell out of history needs reconciliation.
        let origin = store::queue_origin(latest.revision, &history);
        // Read the cursor after the run and before scanning the inbox. If
        // recovery already cleared it, the replacement has been published.
        let mut dispatch = None;
        if let Ok(record) = serde_json::from_slice::<hgl_ai_proto::build::RunRecord>(&latest.value)
            && let Some(m) = record.handoff
            && m.to.as_ref() == Some(&run.host)
            && request::matches_queued(&run, &m.job, &run.host)
            && let Some(entry) = bus.state_get(REOFFER_PENDING).await?
            && let Ok(p) = serde_json::from_str::<PendingReoffer>(&entry.value)
            && p.matches(&m)
        {
            dispatch = Some(p.note.created_at);
        }
        return Ok((
            Activity::Queued(QueuedRun {
                run,
                revision: latest.revision,
                origin,
                dispatch,
            }),
            requeues,
        ));
    }
    Ok((Activity::Inactive, requeues))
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
        let run_timeout = snapshot
            .local_run_timeouts
            .get(id)
            .copied()
            .unwrap_or(turn_timeout);
        match status {
            BuildStatus::Queued if age > QUEUE_LIMIT => findings.push(Finding::QueuedBuild {
                builder: host.clone(),
                build_id: id.clone(),
                elapsed_secs: age.num_seconds() as u64,
            }),
            BuildStatus::Running if age.to_std().is_ok_and(|d| d > run_timeout) => {
                findings.push(Finding::OverdueBuild {
                    builder: host.clone(),
                    build_id: id.clone(),
                    elapsed_secs: age.num_seconds() as u64,
                    timeout_secs: run_timeout.as_secs(),
                });
            }
            _ => {}
        }
    }
    priority::check(policy, snapshot, now, &mut findings);
    findings
}

/// A fresh, awake heartbeat of a bridge that is not draining: its seats are served.
fn serves(record: &HostRecord, now: DateTime<Utc>) -> bool {
    let draining = record
        .bridge
        .as_ref()
        .is_some_and(|b| b.upgrading || b.draining_since.is_some());
    parse_stamp(&record.updated_at).is_some_and(|at| now - at < HEARTBEAT_LIMIT)
        && !draining
        && record.power.awake()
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
        if serves(record, now) {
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
        let clean = |s| single_line(s, 100);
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
                write!(
                    f,
                    "nightly {} {} {platform}: {problem}",
                    clean(repo),
                    hgl_ai_proto::timer::secs_to_stamp(*due)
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
            Self::QueuedBuild {
                builder,
                build_id,
                elapsed_secs,
            } => write!(
                f,
                "build {} on {} has been queued for {elapsed_secs}s (over 15 minutes)",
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
                "build {} on {} has been running for {elapsed_secs}s (threshold {timeout_secs}s)",
                clean(build_id),
                clean(builder)
            ),
            Self::IdlePrioritySeat {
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
                ..
            } => write!(
                f,
                "seat {seat} on {} holds owner-priority {}#{} ({}) with no turn for {elapsed_secs}s \
                 since {} (assigned {}, last turn ended {}; threshold {threshold_secs}s; waits: {})",
                clean(host),
                clean(&task.repo),
                task.issue,
                clean(priority),
                utc_stamp(*idle_since),
                utc_stamp(*assigned_at),
                last_turn_ended_at.map_or_else(|| "never observed".into(), utc_stamp),
                waits_text(waits),
            ),
            Self::PriorityActivityUnknown {
                task,
                seat,
                host,
                priority,
                assigned_at,
                elapsed_secs,
                threshold_secs,
                reason,
                waits,
                ..
            } => write!(
                f,
                "seat {seat} on {} holds owner-priority {}#{} ({}) assigned {} ({elapsed_secs}s ago) \
                 without turn evidence: {} (threshold {threshold_secs}s; waits: {})",
                clean(host),
                clean(&task.repo),
                task.issue,
                clean(priority),
                utc_stamp(*assigned_at),
                clean(reason),
                waits_text(waits),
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

#[cfg(test)]
mod tests;
