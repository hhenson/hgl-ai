//! The watcher service: reads `doc.rules.v2`, `doc.scheduler.heartbeat.v1`, and
//! `doc.state.*` on each tick (and checks `doc.scheduler.heartbeat` on `doc.state.host.*`
//! changes) and publishes `evt.watcher.stall.v2` via its durable ledger.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use hgl_ai_kit::clock::utc_stamp;
use hgl_ai_kit::{Check, Ctx, Handled, Hub, HubError, Message, Running, Service, Unit};
use serde_json::Value;

use crate::checks::{
    self, FirstSeen, check_forge_aside, check_not_run_wait, check_ready_stalled,
    check_restart_and_reboot, check_scheduler_stale, check_schedules_missed, check_unread_inbox,
    check_v3_workers, idle,
};
use crate::disk::{self, HostTree};
use crate::fleet_health::{self, HealthLimits};
use crate::ledger::{self, Ledger};
use crate::rules::{RULES_KEY, Rules};
use crate::schema;
use crate::stall::Stall;

pub const TICK_KIND: &str = "evt.scheduler.tick";
pub const HEARTBEAT_KEY: &str = "doc.scheduler.heartbeat";
const HOST_PREFIX: &str = "doc.state.host.";
const SEAT_PREFIX: &str = "doc.state.seat.";
const TASK_PREFIX: &str = "doc.state.task.";
const PR_PREFIX: &str = "doc.state.pr.";

/// Schedules whose ticks trigger a full watcher scan.
const WATCH_SCHEDULES: [&str; 3] = ["watch", "watcher", "fleet-health"];

/// Everything read from the hub for one evaluation round.
#[derive(Debug, Default)]
pub struct Picture {
    pub rules: Rules,
    pub heartbeat: Option<Value>,
    pub host_keys: Vec<String>,
    pub hosts: Vec<Value>,
    pub seats: Vec<Value>,
    pub tasks: Vec<Value>,
    pub prs: Vec<Value>,
    pub forge_unit: Option<Value>,
}

impl Picture {
    /// Largest trees and over-budget trees across all hosts, from `doc.state.host.trees`.
    pub fn tree_sizes(&self) -> Vec<HostTree> {
        self.hosts.iter().flat_map(disk::trees_from_host).collect()
    }
}

/// Read every consumed document from `hub`. Fails on hub errors or missing/invalid rules.
pub async fn read_picture(hub: &dyn Hub) -> Result<Picture, HubError> {
    let rules_doc = hub
        .doc_get(RULES_KEY)
        .await?
        .ok_or_else(|| HubError::Invalid(format!("{RULES_KEY} is not there")))?;
    let rules = Rules::from_value(&rules_doc.value).map_err(HubError::Invalid)?;
    let heartbeat = hub
        .doc_get(HEARTBEAT_KEY)
        .await?
        .map(|d| d.value)
        .filter(|v| schema::accepts("doc.scheduler.heartbeat.v1", v));
    let (host_keys, hosts) = read_prefixed(hub, HOST_PREFIX, "doc.state.host.v1").await?;
    let (_, seats) = read_prefixed(hub, SEAT_PREFIX, "doc.state.seat.v2").await?;
    let (_, tasks) = read_prefixed(hub, TASK_PREFIX, "doc.state.task.v1").await?;
    let (_, prs) = read_prefixed(hub, PR_PREFIX, "doc.state.pr.v1").await?;
    let forge_unit = ledger::read_unit_doc(hub, "forge").await?;
    Ok(Picture {
        rules,
        heartbeat,
        host_keys,
        hosts,
        seats,
        tasks,
        prs,
        forge_unit,
    })
}

async fn read_prefixed(
    hub: &dyn Hub,
    prefix: &str,
    contract_id: &str,
) -> Result<(Vec<String>, Vec<Value>), HubError> {
    let keys = hub.doc_keys(prefix).await?;
    let mut docs = Vec::with_capacity(keys.len());
    for key in &keys {
        let Some(doc) = hub.doc_get(key).await? else {
            continue;
        };
        if schema::accepts(contract_id, &doc.value) {
            docs.push(doc.value);
        } else {
            tracing::warn!(key, contract_id, "ignoring unreadable state document");
        }
    }
    Ok((keys, docs))
}

/// Evaluate all watcher checks on `picture` at `now`, updating `ledger.first_seen` and
/// `ledger.idle` in place.
pub fn evaluate_picture(picture: &Picture, ledger: &mut Ledger, now: DateTime<Utc>) -> Vec<Stall> {
    let limits = picture.rules.limits();
    let health_limits = HealthLimits::from(&limits);
    let snapshot = fleet_health::snapshot_from_state(
        &picture.hosts,
        &picture.tasks,
        &picture.seats,
        &picture.rules,
    );
    let mut stalls = Vec::new();
    for finding in fleet_health::evaluate(&picture.rules.fleet, &health_limits, &snapshot, now) {
        stalls.push(finding.to_stall(&health_limits, now));
    }
    stalls.extend(disk::check_hosts(&picture.hosts, &limits, now));
    stalls.extend(check_ready_stalled(&picture.prs, &limits, now));
    stalls.extend(check_not_run_wait(
        &picture.seats,
        &picture.prs,
        &limits,
        now,
    ));
    if let Some(s) = check_scheduler_stale(
        picture.heartbeat.as_ref(),
        &limits,
        now,
        &mut ledger.first_seen,
    ) {
        stalls.push(s);
    }
    stalls.extend(check_schedules_missed(
        &picture.rules,
        &limits,
        &ledger.schedules,
        now,
    ));
    stalls.extend(check_restart_and_reboot(
        &picture.rules,
        &picture.hosts,
        &limits,
        now,
        &mut ledger.first_seen,
    ));
    stalls.extend(check_forge_aside(
        picture.forge_unit.as_ref(),
        &limits,
        now,
        &mut ledger.first_seen,
    ));
    stalls.extend(check_unread_inbox(
        &picture.seats,
        &picture.tasks,
        &picture.rules,
        &limits,
        now,
    ));
    stalls.extend(check_v3_workers(
        &picture.tasks,
        &picture.seats,
        &picture.rules,
        &limits,
        now,
        &mut ledger.first_seen,
    ));
    stalls.extend(idle::check_dispatch_idle(
        &mut ledger.idle,
        &snapshot.bridges,
        &picture.tasks,
        &picture.rules,
        &limits,
        now,
    ));
    stalls
}

/// Read-only evaluation for `hgl-ai watcher check`: publishes nothing and writes no ledger.
pub async fn check_once(hub: &dyn Hub) -> Result<(Vec<Stall>, Picture), HubError> {
    let now = hub.clock().now();
    let picture = read_picture(hub).await?;
    let mut ledger = ledger::load(hub).await.map(|(l, _)| l).unwrap_or_default();
    let stalls = evaluate_picture(&picture, &mut ledger, now);
    Ok((stalls, picture))
}

/// Validate one consumed document by its hub key, for the contract document tests.
pub async fn read_doc(hub: Arc<dyn Hub>, name: String) -> Result<(), String> {
    let doc = hub
        .doc_get(&name)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{name} is not there"))?;
    let id = if name == RULES_KEY || name.starts_with("doc.rules.") {
        "doc.rules.v2"
    } else if name == HEARTBEAT_KEY || name.starts_with("doc.scheduler.heartbeat.") {
        "doc.scheduler.heartbeat.v1"
    } else if name.starts_with(TASK_PREFIX) {
        "doc.state.task.v1"
    } else if name.starts_with(PR_PREFIX) {
        "doc.state.pr.v1"
    } else if name.starts_with(SEAT_PREFIX) {
        "doc.state.seat.v2"
    } else if name.starts_with(HOST_PREFIX) {
        "doc.state.host.v1"
    } else if name.starts_with("doc.state.unit.") {
        "doc.state.unit.v1"
    } else {
        return Err(format!("{name} is not consumed by watcher"));
    };
    if !schema::accepts(id, &doc.value) {
        return Err(format!("{name} is not {id}"));
    }
    if id == "doc.rules.v2" {
        Rules::from_value(&doc.value)?;
    }
    Ok(())
}

/// Manages `doc_watch` tasks on known `doc.state.host.*` keys so a stopped scheduler is
/// noticed on any bridge write (`evt.watcher.stall.v2`, `scheduler_stale`).
struct HostWatches {
    tasks: Mutex<BTreeMap<String, tokio::task::JoinHandle<()>>>,
}

impl HostWatches {
    fn new() -> Self {
        Self {
            tasks: Mutex::new(BTreeMap::new()),
        }
    }

    async fn ensure(
        &self,
        hub: &Arc<dyn Hub>,
        lock: &Arc<tokio::sync::Mutex<()>>,
        keys: &[String],
    ) {
        for key in keys {
            let already = self
                .tasks
                .lock()
                .expect("host watches lock")
                .contains_key(key);
            if already {
                continue;
            }
            let Ok(mut stream) = hub.doc_watch(key).await else {
                continue;
            };
            let initial_rev = hub.doc_get(key).await.ok().flatten().map(|d| d.revision);
            let hub = Arc::clone(hub);
            let lock = Arc::clone(lock);
            let watch_key = key.clone();
            let handle = tokio::spawn(async move {
                let mut skipped_initial = initial_rev.is_none();
                while let Some(Ok(doc)) = stream.next().await {
                    if !skipped_initial && Some(doc.revision) == initial_rev {
                        skipped_initial = true;
                        continue;
                    }
                    skipped_initial = true;
                    if doc.is_deleted() {
                        continue;
                    }
                    let _guard = lock.lock().await;
                    if let Err(e) = check_heartbeat_only(hub.as_ref()).await {
                        tracing::warn!(key = watch_key, "scheduler_stale host-change check: {e}");
                    }
                }
            });
            let mut map = self.tasks.lock().expect("host watches lock");
            if let Some(old) = map.insert(key.clone(), handle) {
                old.abort();
            }
        }
    }
}

impl Drop for HostWatches {
    fn drop(&mut self) {
        if let Ok(mut map) = self.tasks.lock() {
            for (_, handle) in map.drain(..) {
                handle.abort();
            }
        }
    }
}

/// Run only the `scheduler_stale` check on a `doc.state.host.*` revision without disturbing
/// other active incidents in the ledger.
async fn check_heartbeat_only(hub: &dyn Hub) -> Result<(), HubError> {
    let now = hub.clock().now();
    let Some(rules_doc) = hub.doc_get(RULES_KEY).await? else {
        return Ok(());
    };
    let Ok(rules) = Rules::from_value(&rules_doc.value) else {
        return Ok(());
    };
    let limits = rules.limits();
    if limits.scheduler_stale.is_none() {
        return Ok(());
    }
    let heartbeat = hub
        .doc_get(HEARTBEAT_KEY)
        .await?
        .map(|d| d.value)
        .filter(|v| schema::accepts("doc.scheduler.heartbeat.v1", v));
    let (mut ledger, revision) = ledger::load(hub).await?;
    let mut first_seen: FirstSeen = ledger.first_seen.clone();
    let stall = check_scheduler_stale(heartbeat.as_ref(), &limits, now, &mut first_seen);
    let subset: Vec<_> = stall.into_iter().collect();
    // Preserve non-scheduler entries in the ledger while updating only scheduler-stale keys.
    let saved_other: BTreeMap<String, ledger::Fault> = ledger
        .active
        .iter()
        .filter(|(k, _)| !k.starts_with("scheduler-stale:"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    ledger
        .active
        .retain(|k, _| k.starts_with("scheduler-stale:"));
    let changed_fs = first_seen != ledger.first_seen;
    ledger.first_seen = first_seen;
    let reconciled = ledger.reconcile(&subset, now);
    ledger.active.extend(saved_other);
    if !reconciled && !changed_fs {
        return Ok(());
    }
    let revision = ledger::save(hub, &ledger, revision).await?;
    let mut published = 0;
    let stamp = utc_stamp(now);
    for stall in &subset {
        if let Some(fault) = ledger.active.get_mut(&stall.key)
            && !fault.notified
            && schema::accepts("evt.watcher.stall.v2", &stall.body)
        {
            let draft = hgl_ai_kit::Draft::new("evt.watcher.stall", stall.body.clone())
                .v(2)
                .id(&fault.event_id);
            hub.publish(draft).await?;
            fault.notified = true;
            fault.notified_at = Some(stamp.clone());
            published += 1;
        }
    }
    if published > 0 {
        let _ = ledger::save(hub, &ledger, revision).await?;
    }
    Ok(())
}

/// The watcher [`Unit`] implementation.
pub struct Watcher {
    round_lock: Arc<tokio::sync::Mutex<()>>,
    host_watches: HostWatches,
}

impl Default for Watcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Watcher {
    pub fn new() -> Self {
        Self {
            round_lock: Arc::new(tokio::sync::Mutex::new(())),
            host_watches: HostWatches::new(),
        }
    }

    async fn run_tick(&self, ctx: &Ctx, body: &Value) -> Result<(), HubError> {
        let _guard = self.round_lock.lock().await;
        let hub = ctx.hub.as_ref();
        let now = hub.clock().now();
        let schedule = body["schedule"].as_str().unwrap_or("");
        let due_stamp = body["due"].as_str().unwrap_or("");
        let (mut ledger, revision) = ledger::load(hub).await?;
        let mut meta_changed = false;
        if !schedule.is_empty() && !due_stamp.is_empty() {
            let prev = ledger.schedules.get(schedule).map(String::as_str);
            if prev.is_none_or(|p| p < due_stamp) {
                ledger
                    .schedules
                    .insert(schedule.to_owned(), due_stamp.to_owned());
                meta_changed = true;
            }
        }
        if !WATCH_SCHEDULES.contains(&schedule) {
            if meta_changed {
                let _ = ledger::save(hub, &ledger, revision).await?;
            }
            return Ok(());
        }
        let picture = read_picture(hub).await?;
        self.host_watches
            .ensure(&ctx.hub, &self.round_lock, &picture.host_keys)
            .await;
        let before_meta = (ledger.first_seen.clone(), ledger.idle.clone());
        let stalls = evaluate_picture(&picture, &mut ledger, now);
        let state_changed = ledger.first_seen != before_meta.0 || ledger.idle != before_meta.1;
        let force_save = meta_changed || state_changed;
        let _ =
            ledger::publish_stalls(hub, &mut ledger, revision, &stalls, now, force_save).await?;
        Ok(())
    }
}

#[async_trait]
impl Unit for Watcher {
    async fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        let mut out = Vec::new();
        match ctx.hub.doc_get(RULES_KEY).await {
            Ok(Some(doc)) => match Rules::from_value(&doc.value) {
                Ok(_) => out.push(Check::ok("rules", "doc.rules.rules loaded")),
                Err(why) => out.push(Check::warn("rules", why, "see hgl-ai rules show")),
            },
            Ok(None) => out.push(Check::warn(
                "rules",
                "doc.rules.rules is not there",
                "start the rules service",
            )),
            Err(e) => out.push(Check::fail(
                "rules",
                e.to_string(),
                "check hub connectivity",
            )),
        }
        match ledger::load(ctx.hub.as_ref()).await {
            Ok((ledger, _)) => out.push(Check::ok(
                "ledger",
                format!("{} active stall(s)", ledger.active.len()),
            )),
            Err(e) => out.push(Check::warn(
                "ledger",
                e.to_string(),
                "inspect doc.watcher.ledger",
            )),
        }
        out
    }

    async fn handle(&self, ctx: &Ctx, msg: &Message) -> Handled {
        if msg.env.kind != TICK_KIND {
            return Handled::Refused(format!("{} is not read here", msg.env.kind));
        }
        if msg.env.v != 1 || !schema::accepts("evt.scheduler.tick.v1", &msg.body) {
            return Handled::Refused("not evt.scheduler.tick.v1".into());
        }
        match self.run_tick(ctx, &msg.body).await {
            Ok(()) => Handled::Done,
            Err(HubError::Conflict { .. }) => Handled::Stuck("ledger revision conflict".into()),
            Err(e) => Handled::Stuck(e.to_string()),
        }
    }
}

/// Start the watcher service on `hub`.
pub async fn start(hub: Arc<dyn Hub>) -> hgl_ai_kit::hub::Result<Running> {
    let watcher = Watcher::new();
    if let Ok(keys) = hub.doc_keys(HOST_PREFIX).await {
        watcher
            .host_watches
            .ensure(&hub, &watcher.round_lock, &keys)
            .await;
    }
    Service::new("watcher", env!("CARGO_PKG_VERSION"), hub)
        .consume(&[TICK_KIND])
        .start(watcher)
        .await
}

/// Re-export for unit tests that validate helper functions directly.
pub fn parse_stamp_str(s: &str) -> Option<DateTime<Utc>> {
    checks::parse_time(s)
}
