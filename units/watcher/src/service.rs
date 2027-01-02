//! The watcher service: reads `doc.rules.v2`, `doc.scheduler.heartbeat.v1`, and
//! `doc.state.*` and `doc.tester.resources.*` on each tick and publishes `evt.watcher.stall` via its durable ledger.
//! Turn ends use the same ledger and are evaluated as they arrive.

mod state;

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hgl_ai_kit::clock::utc_stamp;
use hgl_ai_kit::{Check, Ctx, Handled, Hub, HubError, Message, Running, Service, Unit};
use serde_json::Value;

use crate::buckets::{self, Sizes};
use crate::checks::{
    self, check_forge_aside, check_ready_stalled, check_restart_and_reboot, check_scheduler_stale,
    check_schedules_missed, check_unread_inbox, check_workers_scoped, idle,
};
use crate::disk::{self, HostTree};
use crate::fleet_health::{self, HealthLimits};
use crate::heartbeat::{self, Deadline, HEARTBEAT_KEY};
use crate::hub_store::{self, Absent, Look, Port, Source};
use crate::ledger::{self, Ledger};
use crate::readers::{self, Observations, Placements};
use crate::rules::{RULES_KEY, Rules};
use crate::schema;
use crate::stall::Stall;
use crate::test_queue;
use crate::turns;
use crate::waits;

pub(crate) const TICK_KIND: &str = "evt.scheduler.tick";
const HOST_PREFIX: &str = "doc.state.host.";
const HOST_V2: &str = "doc.state.host.v2";
/// State writes either under one key. Neither names its version, and a value can pass both.
const HOST_CONTRACTS: [&str; 2] = ["doc.state.host.v1", HOST_V2];
const SEAT_PREFIX: &str = "doc.state.seat.";
const TASK_PREFIX: &str = "doc.state.task.";
const PR_PREFIX: &str = "doc.state.pr.";
const TESTER_PREFIX: &str = "doc.tester.resources.";

/// Schedules whose ticks trigger watcher checks.
const WATCH_SCHEDULES: [&str; 3] = ["watch", "watcher", "fleet-health"];

/// Everything read from the hub for one evaluation round.
#[derive(Debug, Default)]
pub struct Picture {
    unknown: state::Unknown,
    pub(crate) rules: Rules,
    pub(crate) heartbeat: Option<Value>,
    pub hosts: Vec<Value>,
    pub(crate) seats: Vec<Value>,
    pub(crate) tasks: Vec<Value>,
    pub(crate) prs: Vec<Value>,
    pub(crate) testers: Vec<Value>,
    pub(crate) waits: waits::Records,
    pub(crate) readers: Observations,
    pub(crate) forge_unit: Option<Value>,
    pub(crate) hub_store: Look,
    /// For `watcher check` alone: the service reads the sizes after its other checks.
    pub(crate) buckets: Sizes,
}

impl Picture {
    /// Every input of the last look that could not be read.
    pub(crate) fn warnings(&self) -> impl Iterator<Item = String> + '_ {
        let store = match &self.hub_store {
            Look::Failed(why) => Some(format!("the hub's store: {why}")),
            Look::Off(_) | Look::Read(_) => None,
        };
        self.state_warnings().chain(store)
    }

    fn state_warnings(&self) -> impl Iterator<Item = String> + '_ {
        self.unknown
            .faults
            .iter()
            .map(|(key, why)| format!("{key}: {why}"))
    }

    /// The trees of each host whose document passes `doc.state.host.v2` and leaves no tree
    /// out, for the largest and the over-budget ones, and a fault for each row that those
    /// lists leave out.
    pub(crate) fn tree_sizes(&self) -> (Vec<HostTree>, Vec<String>) {
        let (mut trees, mut faults) = (Vec::new(), Vec::new());
        for host in &self.hosts {
            if disk::lists_every_tree(host) && schema::accepts(HOST_V2, host) {
                let (rows, bad) = disk::trees_from_host(host);
                trees.extend(rows);
                let doc = format!("{HOST_PREFIX}{}", host["host"].as_str().unwrap_or(""));
                faults.extend(
                    bad.iter()
                        .map(|key| format!("{doc}: tree key {key} names another tree")),
                );
            }
        }
        (trees, faults)
    }
}

async fn read_picture(
    hub: &dyn Hub,
    fallback: &Placements,
    store: Source<'_>,
    cache: &mut state::Cache,
    live: bool,
    now: DateTime<Utc>,
) -> Result<(), HubError> {
    let rules_doc = hub
        .doc_get(RULES_KEY)
        .await?
        .ok_or_else(|| HubError::Invalid(format!("{RULES_KEY} is not there")))?;
    let mut rules = Rules::from_value(&rules_doc.value).map_err(HubError::Invalid)?;
    rules.watcher.with_placement_fallback(fallback);
    let heartbeat = heartbeat::read(hub).await?;
    cache.refresh(hub, live).await;
    let picture = &mut cache.picture;
    let limits = rules.limits();
    picture
        .unknown
        .index_rounds(&picture.tasks, &picture.seats, now, limits.round_end_owed);
    picture.readers = if limits.reader_stopped.is_some() {
        readers::read(hub, &rules.watcher.placements).await
    } else {
        Observations::default()
    };
    picture.rules = rules;
    picture.heartbeat = heartbeat;
    picture.hub_store = Look::take(store).await;
    for warning in picture.warnings() {
        tracing::warn!("incomplete watcher state: {warning}");
    }
    Ok(())
}

/// Evaluate all watcher checks on `picture` at `now`, updating the ledger observations.
pub(crate) fn evaluate_picture(
    picture: &Picture,
    ledger: &mut Ledger,
    now: DateTime<Utc>,
) -> Vec<Stall> {
    let limits = picture.rules.limits();
    let health_limits = HealthLimits::from(&limits);
    let unknown = &picture.unknown;
    let idle_known =
        !unknown.any(TASK_PREFIX) && !unknown.any(SEAT_PREFIX) && !unknown.any(HOST_PREFIX);
    let before = (!unknown.faults.is_empty()).then(|| ledger.first_seen.clone());
    let mut snapshot = fleet_health::snapshot_from_state(
        &picture.hosts,
        &picture.tasks,
        &picture.seats,
        &picture.rules,
    );
    // Any host could serve the assignment. Other tasks cannot change
    // its activity, and only the assigned seat can supply missing fields.
    snapshot
        .priority
        .retain(|a| !unknown.any(HOST_PREFIX) && unknown.seat_known(&a.seat));
    let mut stalls = Vec::new();
    for finding in fleet_health::evaluate(&picture.rules.fleet, &health_limits, &snapshot, now) {
        // A missing input cannot establish that a bridge is missing.
        if !matches!(finding, fleet_health::Finding::MissingBridge { .. })
            || unknown.reconciles(&finding.incident_key())
        {
            stalls.push(finding.to_stall(&health_limits, now));
        }
    }
    stalls.extend(disk::check_hosts(&picture.hosts, &limits, now));
    stalls.extend(test_queue::check(&picture.testers, now));
    stalls.extend(check_ready_stalled(
        picture.prs.iter().filter(|pr| unknown.ready_known(pr)),
        &picture.tasks,
        &picture.rules,
        &limits,
        now,
        &mut ledger.first_seen,
    ));
    stalls.extend(waits::evaluate(&picture.waits, &picture.rules.wait, now));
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
    stalls.extend(check_workers_scoped(
        &picture.tasks,
        &picture.seats,
        &picture.rules,
        &limits,
        now,
        &mut ledger.first_seen,
        |key| unknown.reconciles(key),
    ));
    if idle_known {
        stalls.extend(idle::check_dispatch_idle(
            &mut ledger.idle,
            &snapshot.bridges,
            &picture.tasks,
            &picture.rules,
            &limits,
            now,
        ));
    }
    if let Some(before) = before {
        for (key, stamp) in before {
            if !unknown.reconciles(&key) {
                ledger.first_seen.entry(key).or_insert(stamp);
            }
        }
    }
    stalls.extend(readers::evaluate(
        &picture.readers,
        &mut ledger.readers,
        limits.reader_stopped,
        now,
    ));
    if let Look::Read(reading) = &picture.hub_store {
        let limits = &limits.hub_store;
        ledger.hub_store.add(reading, now, limits.growth_over);
        for alarm in hub_store::evaluate(reading, &ledger.hub_store, limits, now) {
            let open = ledger.active.get(&alarm.key());
            let since = open.map_or_else(|| utc_stamp(now), |fault| fault.since.clone());
            stalls.push(alarm.to_stall(&since));
        }
    }
    stalls
}

/// Read-only evaluation for `hgl-ai watcher check`: publishes nothing and writes no ledger.
pub async fn check_once(hub: &dyn Hub) -> Result<(Vec<Stall>, Picture), HubError> {
    check_once_with(hub, &Placements::new(), Err(Absent::Unnamed)).await
}

pub(crate) async fn check_once_with(
    hub: &dyn Hub,
    fallback: &Placements,
    store: Source<'_>,
) -> Result<(Vec<Stall>, Picture), HubError> {
    let now = hub.clock().now();
    let mut cache = state::Cache::default();
    read_picture(hub, fallback, store, &mut cache, false, now).await?;
    let mut picture = cache.picture;
    let (mut ledger, _) = ledger::load(hub).await?;
    let mut stalls = evaluate_picture(&picture, &mut ledger, now);
    picture.buckets = buckets::read(hub, &ledger).await;
    stalls.extend(buckets::evaluate(&picture.buckets, &picture.rules, &ledger));
    Ok((stalls, picture))
}

/// Validate one consumed document by its hub key, for the contract document tests.
pub async fn read_doc(hub: Arc<dyn Hub>, name: String) -> Result<(), String> {
    let doc = hub
        .doc_get(&name)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{name} is not there"))?;
    if name.split('.').nth(2) == Some("wait") {
        let read = doc.read::<hgl_ai_kit::wait::Wait>();
        return read.map(drop).map_err(|e| e.to_string());
    }
    let ids: &[&str] = if name.split('.').nth(2) == Some("alive") {
        // Consumed for the right that comes with it: to the state of each unit's bucket.
        &["alive.v1"]
    } else if name == RULES_KEY || name.starts_with("doc.rules.") {
        &["doc.rules.v2"]
    } else if name == HEARTBEAT_KEY || name.starts_with("doc.scheduler.heartbeat.") {
        &["doc.scheduler.heartbeat.v1"]
    } else if name.starts_with(TASK_PREFIX) {
        &["doc.state.task.v1"]
    } else if name.starts_with(PR_PREFIX) {
        &["doc.state.pr.v1"]
    } else if name.starts_with(SEAT_PREFIX) {
        &["doc.state.seat.v2"]
    } else if name.starts_with(HOST_PREFIX) {
        &HOST_CONTRACTS
    } else if name.starts_with(TESTER_PREFIX) {
        &["doc.tester.resources.v1"]
    } else if name.starts_with(readers::DEPLOY_PREFIX) {
        &["doc.deploy.host.v1"]
    } else if name.starts_with("doc.state.unit.") {
        &["doc.state.unit.v1"]
    } else {
        return Err(format!("{name} is not consumed by watcher"));
    };
    let Some(id) = schema::first(ids, &doc.value) else {
        return Err(format!("{name} is not {}", ids.join(" or ")));
    };
    if id == "doc.rules.v2" {
        Rules::from_value(&doc.value)?;
    }
    Ok(())
}

/// The watcher [`Unit`] implementation.
struct Watcher {
    placements: Placements,
    store: Option<Arc<dyn Port>>,
    state: tokio::sync::Mutex<state::Cache>,
    /// The last read of the buckets' sizes, held only to take it out or put it in.
    sizes: Mutex<Option<Arc<Sizes>>>,
    /// Held for each round on the ledger: a tick's, and the deadline's.
    round: Arc<tokio::sync::Mutex<()>>,
    _deadline: Deadline,
}

impl Watcher {
    fn source(&self) -> Source<'_> {
        self.store.as_deref().ok_or(Absent::Unnamed)
    }

    /// One round of every check but the buckets' sizes. Gives whether the tick asked for it.
    async fn run_tick(&self, ctx: &Ctx, msg: &Message) -> Result<bool, HubError> {
        let _guard = self.round.lock().await;
        let body = &msg.body;
        let hub = ctx.hub.as_ref();
        let now = hub.clock().now();
        let schedule = body["schedule"].as_str().unwrap_or("");
        let due_stamp = body["due"].as_str().unwrap_or("");
        let (mut ledger, revision) = ledger::open(hub).await?;
        let mut meta_changed = turns::seed(hub, &mut ledger, &msg.place).await?;
        if !schedule.is_empty() && !due_stamp.is_empty() {
            let prev = ledger.schedules.get(schedule).map(String::as_str);
            if prev.is_none_or(|p| p < due_stamp) {
                ledger
                    .schedules
                    .insert(schedule.to_owned(), due_stamp.to_owned());
                meta_changed = true;
            }
        }
        let expired = body["not_after"]
            .as_str()
            .and_then(checks::parse_time)
            .is_some_and(|until| now > until);
        if expired || !WATCH_SCHEDULES.contains(&schedule) {
            if meta_changed {
                let _ = ledger::save(hub, &ledger, revision).await?;
            }
            return Ok(false);
        }
        let mut cache = self.state.lock().await;
        let store = self.source();
        read_picture(hub, &self.placements, store, &mut cache, true, now).await?;
        let picture = &cache.picture;
        let before_meta = (
            ledger.first_seen.clone(),
            ledger.idle.clone(),
            ledger.readers.clone(),
            ledger.hub_store.clone(),
        );
        let stalls = evaluate_picture(picture, &mut ledger, now);
        let state_changed = ledger.first_seen != before_meta.0
            || ledger.idle != before_meta.1
            || ledger.readers != before_meta.2
            || ledger.hub_store != before_meta.3;
        let store_limits = picture.rules.limits().hub_store;
        let store_open = picture
            .hub_store
            .undecided(&ledger.hub_store, &store_limits, now);
        let force_save = meta_changed || state_changed;
        ledger::publish_scoped(
            hub,
            &mut ledger,
            revision,
            &stalls,
            now,
            force_save,
            |key| {
                !key.starts_with(turns::PREFIX)
                    && !key.starts_with(buckets::PREFIX)
                    && !test_queue::goes_on(&picture.testers, key)
                    && picture.unknown.reconciles(key)
                    && picture.readers.reconciles(key)
                    && !store_open.iter().any(|open| open == key)
            },
        )
        .await?;
        Ok(true)
    }

    fn sizes(&self) -> Option<Arc<Sizes>> {
        let last = self.sizes.lock().unwrap_or_else(PoisonError::into_inner);
        last.clone()
    }

    /// Report and clear the sizes of the buckets, where an hour has passed. It comes after
    /// the other checks, and the hub is asked outside the round on the ledger, so a hub that
    /// is slow with these requests holds up neither them nor the scheduler's deadline.
    async fn run_buckets(&self, ctx: &Ctx) -> Result<(), HubError> {
        let hub = ctx.hub.as_ref();
        let (ledger, _) = ledger::load(hub).await?;
        let now = hub.clock().now();
        if !buckets::due(ledger.buckets_read, now) {
            return Ok(());
        }
        // A round that was not written goes on with what it has read.
        let sizes = match self.sizes().filter(|s| !buckets::due(Some(s.at), now)) {
            Some(sizes) => sizes,
            None => {
                let sizes = Arc::new(buckets::read(hub, &ledger).await);
                let mut last = self.sizes.lock().unwrap_or_else(PoisonError::into_inner);
                last.insert(sizes).clone()
            }
        };
        let _guard = self.round.lock().await;
        let (mut ledger, revision) = ledger::open(hub).await?;
        if !buckets::due(ledger.buckets_read, now) {
            return Ok(());
        }
        let cache = self.state.lock().await;
        let stalls = buckets::evaluate(&sizes, &cache.picture.rules, &ledger);
        drop(cache);
        ledger.buckets_read = Some(sizes.at);
        ledger::publish_scoped(hub, &mut ledger, revision, &stalls, sizes.at, true, |key| {
            sizes.reconciles(key)
        })
        .await?;
        Ok(())
    }
}

/// The watcher's own health checks, of the service and of `hgl-ai watcher health`.
pub async fn health_checks_with(
    hub: &dyn Hub,
    fallback: Option<&Placements>,
    store: Source<'_>,
) -> Vec<Check> {
    let mut cache = state::Cache::default();
    cache.refresh(hub, false).await;
    health(hub, fallback, &cache.picture, &Look::take(store).await).await
}

async fn health(
    hub: &dyn Hub,
    fallback: Option<&Placements>,
    picture: &Picture,
    store: &Look,
) -> Vec<Check> {
    let mut out = Vec::new();
    match hub.doc_get(RULES_KEY).await {
        Ok(Some(doc)) => match Rules::from_value(&doc.value) {
            Ok(mut rules) => {
                if let Some(fallback) = fallback {
                    rules.watcher.with_placement_fallback(fallback);
                }
                out.push(Check::ok("rules", "doc.rules.rules loaded"));
                if rules.limits().reader_stopped.is_some()
                    && readers::placements_missing(&rules.watcher.placements)
                {
                    out.push(if fallback.is_some() {
                        Check::fail(
                            "reader-placements",
                            readers::MISSING_PLACEMENTS,
                            "set watcher.placements in doc.rules.rules or the host file",
                        )
                    } else {
                        Check::warn(
                            "reader-placements",
                            "host placement inventory is unavailable through the relay",
                            "supply the Watcher host file with --host-file",
                        )
                    });
                }
            }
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
    match ledger::load(hub).await {
        Ok((ledger, _)) => out.push(Check::ok(
            "ledger",
            format!(
                "{} active stall(s), {} owed event(s)",
                ledger.active.len(),
                ledger.outbox.len()
            ),
        )),
        Err(e) => out.push(Check::warn(
            "ledger",
            e.to_string(),
            "inspect doc.watcher.ledger",
        )),
    }
    out.push(match store {
        Look::Read(reading) => Check::ok("hub-store", reading.to_string()),
        Look::Failed(why) => Check::warn(
            "hub-store",
            why,
            "check that the hub's monitor port answers at [hub_store] monitor of the host file",
        ),
        Look::Off(absent) => Check::warn(
            "hub-store",
            format!("not read: {}", absent.why()),
            absent.fix(),
        ),
    });
    out.extend(picture.state_warnings().map(|warning| {
        Check::warn(
            "state",
            warning,
            "inspect the state document and its publisher",
        )
    }));
    out
}

#[async_trait]
impl Unit for Watcher {
    async fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        // Before the lock, which a tick needs: the port may take seconds.
        let store = Look::take(self.source()).await;
        let cache = self.state.lock().await;
        let hub = ctx.hub.as_ref();
        let mut out = health(hub, Some(&self.placements), &cache.picture, &store).await;
        out.extend(self.sizes().and_then(|s| s.incomplete()).map(|why| {
            let fix = "see that the hub answers and has the watcher's rights of today; \
                       it is asked again an hour after the last time";
            Check::warn("buckets", why, fix)
        }));
        out
    }

    async fn handle(&self, ctx: &Ctx, msg: &Message) -> Handled {
        let contract = match (msg.env.kind.as_str(), msg.env.v) {
            (TICK_KIND, 1) => "evt.scheduler.tick.v1",
            (turns::KIND, 2) => "evt.bridge.turn.v2",
            (turns::KIND, 3) => "evt.bridge.turn.v3",
            _ => {
                return Handled::Refused(format!(
                    "{}.v{} is not read here",
                    msg.env.kind, msg.env.v
                ));
            }
        };
        if !schema::accepts(contract, &msg.body) {
            return Handled::Refused(format!("not {contract}"));
        }
        loop {
            let result = if msg.env.kind == turns::KIND {
                let _guard = self.round.lock().await;
                turns::record(ctx.hub.as_ref(), msg).await
            } else {
                match self.run_tick(ctx, msg).await {
                    Ok(true) => self.run_buckets(ctx).await,
                    done => done.map(drop),
                }
            };
            return match result {
                Ok(()) => Handled::Done,
                // Another instance wrote the ledger first: again, from what it wrote.
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => Handled::Stuck(e.to_string()),
            };
        }
    }
}

/// Start the watcher service on `hub`.
pub async fn start(hub: Arc<dyn Hub>) -> hgl_ai_kit::hub::Result<Running> {
    start_with(hub, Placements::new(), None).await
}

/// Start the service with what the host file gives: the placements, and the port of the hub's
/// store on the hub's host.
pub async fn start_with(
    hub: Arc<dyn Hub>,
    placements: Placements,
    store: Option<Arc<dyn Port>>,
) -> hgl_ai_kit::hub::Result<Running> {
    let round = Arc::new(tokio::sync::Mutex::new(()));
    let watcher = Watcher {
        placements,
        store,
        state: Default::default(),
        sizes: Mutex::default(),
        _deadline: heartbeat::keep(hub.clone(), round.clone()),
        round,
    };
    Service::new("watcher", env!("CARGO_PKG_VERSION"), hub)
        .consume(&[TICK_KIND, turns::KIND])
        .start(watcher)
        .await
}
