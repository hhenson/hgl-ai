//! The `scheduler` hub service: runs under `doc.scheduler.lease`, watches `doc.rules.rules`
//! for schedules, publishes `evt.scheduler.tick.v1` and `doc.scheduler.heartbeat.v1`, and
//! answers `req.scheduler.trigger.v1` (plus the kit's `health` and `override`).

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, TimeZone, Utc};
use futures::StreamExt;
use hgl_ai_kit::{
    Check, Ctx, Hub, HubError, Message, Reply, Revisions, Running, Service, Time, Unit, hub,
    redact, way,
};
use tokio::sync::{Mutex, Notify, watch};

use crate::rules::desired_from_def;
use crate::runner::{HubSchedulerBackend, SchedulerBackend, SchedulerEngine};
use crate::schedule::Secs;
use crate::schema;
use crate::store::{
    QueuedTrigger, StoppedLease, StoreError, TimerStore, put_trigger, read_rules_schedules,
    schedule_get, trigger_accepted,
};
use crate::wire::{
    LEASE_DOC, RULES_DOC, TRIGGER_DOC_PREFIX, TRIGGER_KIND, TriggerBody, TriggerRequest,
    normalize_instance, secs_to_stamp,
};

struct Active {
    backend: HubSchedulerBackend,
    engine: SchedulerEngine,
    last_wakeup: Option<Secs>,
}

#[derive(Default)]
struct Generator {
    active: Option<Active>,
    stopped: Option<StoppedLease>,
    last_error: Option<String>,
}

impl Generator {
    async fn acquire(&mut self, hub: &Arc<dyn Hub>, instance: &str) -> Result<(), StoreError> {
        let store = TimerStore::acquire(hub.clone(), instance, &mut self.stopped).await?;
        self.active = Some(Active {
            backend: HubSchedulerBackend::new(hub.clone(), store),
            engine: SchedulerEngine::new(instance),
            last_wakeup: None,
        });
        Ok(())
    }

    async fn step(&mut self, now: Secs) -> Result<(), StoreError> {
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        match active.engine.step(&mut active.backend, now).await {
            Ok(summary) => {
                active.last_wakeup = summary.next_wakeup;
                self.last_error = None;
                Ok(())
            }
            Err(e) => {
                self.last_error = Some(redact::escape(&redact::redact(&e.to_string())));
                let store = active.backend.store();
                if store.is_stopped() || e.is_lease_lost() {
                    self.stopped = Some(StoppedLease::new(store.lease_record()));
                    self.active = None;
                }
                Err(e)
            }
        }
    }
}

struct Shared {
    instance: String,
    state: Mutex<Generator>,
    wake: Notify,
    stop: watch::Sender<bool>,
}

impl Shared {
    fn new(instance: String, state: Generator) -> Arc<Self> {
        let (stop, _) = watch::channel(false);
        Arc::new(Self {
            instance,
            state: Mutex::new(state),
            wake: Notify::new(),
            stop,
        })
    }
}

struct SchedulerUnit {
    shared: Arc<Shared>,
}

impl Drop for SchedulerUnit {
    fn drop(&mut self) {
        let _ = self.shared.stop.send(true);
    }
}

#[async_trait]
impl Unit for SchedulerUnit {
    async fn checks(&self, _ctx: &Ctx) -> Vec<Check> {
        let guard = self.shared.state.lock().await;
        let mut checks = match guard.active.as_ref() {
            Some(active) => vec![
                Check::ok(
                    "lease",
                    format!("held (generation {})", active.backend.lease_generation()),
                ),
                Check::ok(
                    "schedules",
                    format!("{} registered", active.backend.store().states().len()),
                ),
            ],
            None => vec![Check::ok("lease", "standby: waiting for generator lease")],
        };
        if let Some(error) = &guard.last_error {
            checks.push(Check::warn("step", error, "check the scheduler log"));
        }
        checks
    }

    async fn request(&self, ctx: &Ctx, msg: &Message) -> Reply {
        if msg.env.kind != TRIGGER_KIND
            || msg.env.v != 1
            || !schema::accepts("req.scheduler.trigger.v1", &msg.body)
        {
            return Reply::refused("invalid req.scheduler.trigger.v1");
        }
        if (msg.env.sender == "bridge" || msg.env.sender.starts_with("bridge."))
            && msg.env.role.as_deref() != Some("controller")
        {
            return Reply::refused("only the controller role may trigger via a bridge");
        }
        let Ok(body) = serde_json::from_value::<TriggerBody>(msg.body.clone()) else {
            return Reply::refused("invalid req.scheduler.trigger.v1");
        };
        if let Err(why) = body.check() {
            return Reply::refused(why);
        }
        let now = ctx.hub.clock().now().timestamp();
        let req_at = msg.env.time.timestamp();
        let req = TriggerRequest {
            id: msg.env.id.clone(),
            by: body.by,
            at: secs_to_stamp(req_at),
        };
        if let Err(why) = req.check() {
            return Reply::refused(why);
        }

        let mut guard = self.shared.state.lock().await;
        let hub = ctx.hub.as_ref();
        match trigger_accepted(hub, &body.schedule, &req.id).await {
            Ok(true) => return Reply::accepted().repeated(),
            Ok(false) => {}
            Err(e) => return Reply::refused(format!("cannot verify trigger {}: {e}", req.id)),
        }
        let snapshot = match read_rules_schedules(hub).await {
            Ok(snapshot) => snapshot,
            Err(e) => return Reply::refused(format!("reading schedules failed: {e}")),
        };
        let Some(def) = snapshot.valid.iter().find(|def| def.name == body.schedule) else {
            return Reply::refused(format!("no such schedule `{}`", body.schedule));
        };
        if desired_from_def(def)
            .registered_at
            .is_some_and(|registered| req_at < registered)
        {
            return Reply::refused("stale: trigger predates schedule registration");
        }
        let mut state = match schedule_get(hub, &body.schedule).await {
            Ok(state) => state,
            Err(e) => return Reply::refused(format!("reading schedule generation failed: {e}")),
        };
        if state.as_ref().is_none_or(|state| state.generation == 0) && guard.active.is_some() {
            if let Err(e) = guard.step(now).await {
                self.shared.wake.notify_one();
                return Reply::refused(format!("registering schedule failed: {e}"));
            }
            state = match schedule_get(hub, &body.schedule).await {
                Ok(state) => state,
                Err(e) => {
                    return Reply::refused(format!("reading schedule generation failed: {e}"));
                }
            };
        }
        let Some(state) = state.filter(|state| state.generation != 0) else {
            return Reply::refused(
                "schedule registration is pending; try again after it is reconciled",
            );
        };
        if state.created_at > req_at {
            return Reply::refused("stale: trigger predates schedule registration");
        }
        let entry = QueuedTrigger {
            request: req,
            registration: Some(state.generation),
        };
        let id = &entry.request.id;
        match put_trigger(hub, &body.schedule, &entry).await {
            Ok(_) => {}
            Err(e @ HubError::Unreachable { .. }) => {
                tracing::warn!(error = %e, "trigger queue write was unanswered");
                self.shared.wake.notify_one();
                return match trigger_accepted(hub, &body.schedule, id).await {
                    Ok(true) => Reply::accepted(),
                    _ => Reply::refused(format!(
                        "could not confirm enqueue for {id}; outcome unknown"
                    )),
                };
            }
            Err(e) => return Reply::refused(format!("queueing trigger failed: {e}")),
        }
        if guard.active.is_none() {
            self.shared.wake.notify_one();
        } else if let Err(e) = guard.step(now).await {
            tracing::warn!(error = %e, "processing queued trigger failed");
            self.shared.wake.notify_one();
        }
        Reply::accepted()
    }
}

/// Handle to the scheduler's background tick loop. Call [`Driver::stop`] after
/// stopping [`Running`] to await clean lease release.
pub struct Driver {
    shared: Arc<Shared>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Driver {
    /// Stop the tick loop and wait for `doc.scheduler.lease` to be released.
    pub async fn stop(mut self) -> hub::Result<()> {
        let _ = self.shared.stop.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        Ok(())
    }
}

/// Build the default `<host>:<pid>` instance identifier (clamped to 1..=128 chars).
pub fn default_instance() -> String {
    let host = way::host().unwrap_or_else(|| "scheduler".to_string());
    normalize_instance(&format!("{host}:{}", std::process::id()))
}

/// Start the scheduler service on `hub` using the default `<host>:<pid>` instance name.
pub async fn start(hub: Arc<dyn Hub>) -> hub::Result<Running> {
    let (running, _driver) = start_with(hub, default_instance()).await?;
    Ok(running)
}

/// Start the scheduler service on `hub` with an explicit instance name, returning both
/// the kit [`Running`] handle and the background [`Driver`].
pub async fn start_with(hub: Arc<dyn Hub>, instance: String) -> hub::Result<(Running, Driver)> {
    let instance = normalize_instance(&instance);
    let mut generator = Generator::default();
    match generator.acquire(&hub, &instance).await {
        Ok(()) => {
            if let Err(e) = generator.step(hub.clock().now().timestamp()).await {
                tracing::warn!(error = %e, "initial scheduler step failed");
            }
        }
        Err(e) if e.is_held() => {}
        Err(e) => return Err(HubError::Invalid(e.to_string())),
    }

    let shared = Shared::new(instance, generator);
    let unit = SchedulerUnit {
        shared: shared.clone(),
    };
    let running = Service::new("scheduler", env!("CARGO_PKG_VERSION"), hub.clone())
        .start(unit)
        .await?;
    let task = tokio::spawn(drive(hub, shared.clone()));
    let driver = Driver {
        shared,
        task: Some(task),
    };
    Ok((running, driver))
}

async fn open_watch(hub: &Arc<dyn Hub>, name: &str) -> Option<Revisions> {
    match hub.doc_watch(name).await {
        Ok(stream) => Some(stream),
        Err(e) => {
            tracing::warn!(doc = %name, error = %e, "could not open document watch");
            None
        }
    }
}

async fn open_watch_all(hub: &Arc<dyn Hub>, prefix: &str) -> Option<Revisions> {
    match hub.doc_watch_all(prefix).await {
        Ok(stream) => Some(stream),
        Err(e) => {
            tracing::warn!(prefix = %prefix, error = %e, "could not open prefix watch");
            None
        }
    }
}

async fn next_rev(watch: &mut Option<Revisions>) -> Option<()> {
    match watch.as_mut() {
        Some(stream) => match stream.next().await {
            Some(Ok(_)) => Some(()),
            Some(Err(e)) => {
                tracing::warn!(error = %e, "document watch ended with error");
                None
            }
            None => None,
        },
        None => std::future::pending().await,
    }
}

fn secs_to_time(secs: Secs) -> Time {
    Utc.timestamp_opt(secs, 0)
        .single()
        .unwrap_or(DateTime::<Utc>::MIN_UTC)
}

async fn drive(hub: Arc<dyn Hub>, shared: Arc<Shared>) {
    let mut stop_rx = shared.stop.subscribe();
    let mut rules_watch = open_watch(&hub, RULES_DOC).await;
    let mut triggers_watch = open_watch_all(&hub, TRIGGER_DOC_PREFIX).await;
    let mut lease_watch = open_watch(&hub, LEASE_DOC).await;

    // Recheck after opening the watches in case a deadline passed during startup.
    let mut skip_initial_wait = true;

    loop {
        if *stop_rx.borrow() {
            break;
        }
        if !skip_initial_wait {
            let (standby, wake_at) = {
                let guard = shared.state.lock().await;
                let now = hub.clock().now().timestamp();
                match guard.active.as_ref() {
                    Some(active) => {
                        let maint = active.engine.next_maintenance_at(now);
                        let next = active.last_wakeup.map_or(maint, |w| w.min(maint));
                        (false, secs_to_time(next.max(now + 1)))
                    }
                    None => (true, hub.clock().now() + Duration::seconds(1)),
                }
            };

            let clock = hub.clock();
            if standby {
                tokio::select! {
                    biased;
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            break;
                        }
                    }
                    () = shared.wake.notified() => {}
                    ev = next_rev(&mut lease_watch) => {
                        if ev.is_none() {
                            lease_watch = None;
                        }
                    }
                    () = clock.until(wake_at) => {}
                }
            } else {
                tokio::select! {
                    biased;
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            break;
                        }
                    }
                    () = shared.wake.notified() => {}
                    ev = next_rev(&mut rules_watch) => {
                        if ev.is_none() {
                            rules_watch = None;
                        }
                    }
                    ev = next_rev(&mut triggers_watch) => {
                        if ev.is_none() {
                            triggers_watch = None;
                        }
                    }
                    () = clock.until(wake_at) => {}
                }
            }
        }
        if *stop_rx.borrow() {
            break;
        }

        skip_initial_wait = drive_once(&hub, &shared).await;
    }

    let active = shared.state.lock().await.active.take();
    if let Some(active) = active {
        let store = active.backend.into_store();
        if !store.is_stopped() {
            let _ = store.release().await;
        }
    }
}

async fn drive_once(hub: &Arc<dyn Hub>, shared: &Shared) -> bool {
    let mut guard = shared.state.lock().await;
    if guard.active.is_none() {
        match guard.acquire(hub, &shared.instance).await {
            Ok(()) => {
                tracing::info!(instance = %shared.instance, "scheduler acquired generator lease")
            }
            Err(e) if e.is_held() => {
                tracing::debug!(instance = %shared.instance, "scheduler lease held: {e}");
                return false;
            }
            Err(e) => {
                tracing::warn!(instance = %shared.instance, "lease acquire failed: {e}");
                return false;
            }
        }
    }

    if let Err(e) = guard.step(hub.clock().now().timestamp()).await {
        tracing::warn!(instance = %shared.instance, "scheduler step failed: {e}");
        // Re-attempt immediately on lease loss, including clock jumps.
        return e.is_lease_lost();
    }
    false
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use futures::StreamExt;
    use hgl_ai_kit::hub::Deliveries;
    use hgl_ai_kit::hub::memory::{MemoryClient, MemoryHub};
    use hgl_ai_kit::{Answer, Clock, Draft, Level, Reply, ScriptedClock, State};
    use serde::Deserialize;
    use serde_json::{Value, json};

    use super::*;
    use crate::store::{schedule_list, scheduler_hb};
    use crate::wire::{HB_DOC, LEASE_TTL, TICK_KIND, TRIGGER_MAX_AGE, TickEvent, TimerName};

    fn fleet_rules_example() -> Value {
        json!({
            "schedules": {
                "watch": {
                    "name": "watch",
                    "spec": {
                        "schedule": { "every": { "period": 300, "offset": 0 } },
                        "not_after": 300,
                        "grace": 300
                    },
                    "by": "seat-ctl",
                    "at": "20261206T120000Z"
                },
                "nightly": {
                    "name": "nightly",
                    "spec": {
                        "schedule": { "cron": { "expr": "0 2 * * *", "tz": "UTC" } },
                        "not_after": 3600,
                        "grace": 7200
                    },
                    "by": "owner",
                    "at": "20261206T120000Z"
                }
            }
        })
    }

    async fn seeded_hub() -> (MemoryHub, ScriptedClock, MemoryClient, Deliveries) {
        let (memory, clock) = MemoryHub::scripted();
        let rules = memory.connect("rules");
        rules
            .doc_create(RULES_DOC, fleet_rules_example())
            .await
            .unwrap();

        let reader = memory.connect("watcher");
        let ticks = reader
            .consume("watcher", &[TICK_KIND.to_string()])
            .await
            .unwrap();

        (memory, clock, reader, ticks)
    }

    async fn stopped_generator() -> (MemoryHub, ScriptedClock, Ctx, SchedulerUnit) {
        let (memory, clock, _, _) = seeded_hub().await;
        let ctx = Ctx {
            unit: "scheduler".into(),
            hub: Arc::new(memory.connect("scheduler")),
        };
        let unit = SchedulerUnit {
            shared: Shared::new("primary".into(), Generator::default()),
        };
        // Allow acquisition, then lose the first schedule write.
        memory.cut(LEASE_DOC, 1);
        drive_once(&ctx.hub, &unit.shared).await;
        (memory, clock, ctx, unit)
    }

    #[tokio::test]
    async fn generator_recovers_after_unanswered_write_before_expiry() {
        let (memory, _, ctx, unit) = stopped_generator().await;
        let reader = memory.connect("watcher");
        let failed = reader.doc_get(LEASE_DOC).await.unwrap().unwrap();
        let warning = unit.checks(&ctx).await;
        assert!(
            warning
                .iter()
                .any(|c| c.level == Level::Warn && c.detail.contains(LEASE_DOC))
        );
        memory.cut(LEASE_DOC, 0);
        drive_once(&ctx.hub, &unit.shared).await;
        assert_eq!(unit.checks(&ctx).await, warning);
        drive_once(&ctx.hub, &unit.shared).await;
        let hb = scheduler_hb(&reader).await.unwrap().unwrap();
        assert!(hb.lease > failed.revision.0);
        assert_eq!(hb.schedules, 2);
        assert!(unit.checks(&ctx).await.iter().all(|c| c.level == Level::Ok));
    }

    #[tokio::test]
    async fn generator_recovers_when_takeover_commits_without_a_reply() {
        let (memory, _, ctx, unit) = stopped_generator().await;
        let gate = memory.gate(&format!("wrote:{LEASE_DOC}"));
        tokio::select! {
            _ = drive_once(&ctx.hub, &unit.shared) => panic!("unexpected takeover reply"),
            () = gate.reached() => {}
        }
        let committed = ctx.hub.doc_get(LEASE_DOC).await.unwrap().unwrap();
        drive_once(&ctx.hub, &unit.shared).await;
        let hb = scheduler_hb(ctx.hub.as_ref()).await.unwrap().unwrap();
        assert!(hb.lease > committed.revision.0);
        assert!(unit.checks(&ctx).await.iter().all(|c| c.level == Level::Ok));
    }

    #[tokio::test]
    async fn startup_survives_a_failed_first_heartbeat() {
        let (memory, _, _, _) = seeded_hub().await;
        let hub: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
        memory.cut(HB_DOC, 0);
        let (running, driver) = start_with(hub, "primary".into()).await.unwrap();
        running.stop().await.unwrap();
        driver.stop().await.unwrap();
    }

    #[tokio::test]
    async fn health_reports_last_failed_step_until_success() {
        let (memory, _, _, _) = seeded_hub().await;
        let ctx = Ctx {
            unit: "scheduler".into(),
            hub: Arc::new(memory.connect("scheduler")),
        };
        let unit = SchedulerUnit {
            shared: Shared::new("primary".into(), Generator::default()),
        };
        memory.cut(HB_DOC, 0);
        drive_once(&ctx.hub, &unit.shared).await;
        assert!(
            unit.checks(&ctx)
                .await
                .iter()
                .any(|c| { c.level == Level::Warn && c.detail.contains(HB_DOC) })
        );
        drive_once(&ctx.hub, &unit.shared).await;
        assert!(unit.checks(&ctx).await.iter().all(|c| c.level == Level::Ok));
    }

    #[tokio::test]
    async fn standby_is_healthy_and_respects_another_acquisition() {
        let (memory, clock, ctx, unit) = stopped_generator().await;
        // Leave a pending attempt whose write never reached the hub.
        memory.cut(LEASE_DOC, 0);
        drive_once(&ctx.hub, &unit.shared).await;
        clock.advance(Duration::seconds(LEASE_TTL));
        // A restarted instance can have the same name but a different record.
        let successor = TimerStore::try_acquire(ctx.hub.clone(), "primary")
            .await
            .unwrap();
        drive_once(&ctx.hub, &unit.shared).await;
        assert_eq!(
            hgl_ai_kit::lock_get(ctx.hub.as_ref(), LEASE_DOC)
                .await
                .unwrap()
                .as_ref(),
            Some(successor.lease_record())
        );
        let standby = SchedulerUnit {
            shared: Shared::new("standby".into(), Generator::default()),
        };
        drive_once(&ctx.hub, &standby.shared).await;
        assert_eq!(
            standby.checks(&ctx).await,
            vec![Check::ok("lease", "standby: waiting for generator lease")]
        );
    }

    /// Proof from #2393: on paused/scripted time every schedule of an example rules
    /// document fires, and a tick missed while the scheduler was down fires once.
    #[tokio::test]
    async fn every_schedule_fires_and_missed_tick_while_down_fires_once() {
        let (memory, clock, reader, mut ticks) = seeded_hub().await;

        // Start at 2026-12-18T00:00:00Z. `watch` is due at 00:05:00Z, `nightly` at 02:00:00Z.
        let sched_hub: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
        let (running, driver) = start_with(sched_hub, "host-1:1".into()).await.unwrap();

        // Heartbeat and both schedules are recorded immediately.
        let hb = scheduler_hb(&reader).await.unwrap().unwrap();
        assert_eq!(hb.schedules, 2);
        assert_eq!(hb.armed, 2);
        assert_eq!(hb.overdue, 0);
        assert_eq!(schedule_list(&reader).await.unwrap().len(), 2);

        // Advance to 00:05:00Z -> `watch` fires.
        clock.advance(Duration::minutes(5));
        let d1 = ticks.next().await.unwrap().unwrap();
        let ev1: TickEvent = TickEvent::deserialize(&d1.message.as_ref().unwrap().body).unwrap();
        d1.ack().await.unwrap();
        assert_eq!(ev1.schedule, "watch");
        assert_eq!(ev1.seq, 1);
        assert_eq!(ev1.due, "20261218T000500Z");
        assert!(!ev1.manual);

        // Advance to 02:00:00Z -> both `watch` (catch-up) and `nightly` fire.
        clock.advance(Duration::minutes(115));
        let mut fired = BTreeSet::new();
        for _ in 0..2 {
            let d = ticks.next().await.unwrap().unwrap();
            let ev: TickEvent = TickEvent::deserialize(&d.message.as_ref().unwrap().body).unwrap();
            d.ack().await.unwrap();
            let val = serde_json::to_value(&ev).unwrap();
            assert!(schema::accepts("evt.scheduler.tick.v1", &val));
            fired.insert(ev.schedule);
        }
        assert!(fired.contains("watch"));
        assert!(fired.contains("nightly"));

        // Stop the scheduler, simulate an outage across 3 missed `watch` slots (02:05, 02:10,
        // 02:15), and restart at 02:16:00Z (1 min after 02:15 <= 5 min grace).
        running.stop().await.unwrap();
        driver.stop().await.unwrap();

        clock.advance(Duration::minutes(16));
        let sched_hub2: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
        let (running2, driver2) = start_with(sched_hub2, "host-1:2".into()).await.unwrap();

        // Missed `watch` fires ONCE for the newest missed slot (02:15:00Z), counting 2 misses.
        let d = ticks.next().await.unwrap().unwrap();
        let catchup: TickEvent = TickEvent::deserialize(&d.message.as_ref().unwrap().body).unwrap();
        d.ack().await.unwrap();
        assert_eq!(catchup.schedule, "watch");
        assert_eq!(catchup.due, "20261218T021500Z");
        assert!(!catchup.manual);
        let watch = TimerName::new("watch").unwrap();
        let st = schedule_get(&reader, &watch).await.unwrap().unwrap();
        assert_eq!(st.next, Some(clock.now().timestamp() + 240));
        assert!(st.misses >= 2);

        running2.stop().await.unwrap();
        driver2.stop().await.unwrap();
    }

    #[tokio::test]
    async fn manual_trigger_coalesces_deduplicates_and_refuses_unknown_schedule() {
        let (memory, clock, _, mut ticks) = seeded_hub().await;
        memory.only(TRIGGER_KIND, &["operator"]);

        let sched_hub: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
        let (running, driver) = start_with(sched_hub, "host-1:1".into()).await.unwrap();
        let op = memory.connect("operator");
        let deadline = clock.now() + Duration::seconds(TRIGGER_MAX_AGE);

        // Two triggers arriving at the same instant coalesce into one manual tick.
        let a = op
            .request(
                Draft::new(TRIGGER_KIND, json!({ "schedule": "watch", "by": "owner" }))
                    .id("trig-same-1"),
                deadline,
            )
            .await
            .unwrap();
        let b = op
            .request(
                Draft::new(TRIGGER_KIND, json!({ "schedule": "watch", "by": "owner" }))
                    .id("trig-same-2"),
                deadline,
            )
            .await
            .unwrap();
        for ans in [a, b] {
            let Answer::Reply(m) = ans else {
                panic!("expected reply")
            };
            assert_eq!(Reply::of(&m.body).unwrap().1.state, State::Accepted);
        }

        let d1 = ticks.next().await.unwrap().unwrap();
        let ev1: TickEvent = TickEvent::deserialize(&d1.message.as_ref().unwrap().body).unwrap();
        d1.ack().await.unwrap();
        assert_eq!(ev1.schedule, "watch");
        assert!(ev1.manual);
        assert_eq!(ev1.seq, 1);

        // Replaying the taken id later produces no second tick.
        clock.advance(Duration::seconds(10));
        let deadline2 = clock.now() + Duration::seconds(TRIGGER_MAX_AGE);
        let replay = op
            .request(
                Draft::new(TRIGGER_KIND, json!({ "schedule": "watch", "by": "owner" }))
                    .id("trig-same-1"),
                deadline2,
            )
            .await
            .unwrap();
        let Answer::Reply(m) = replay else {
            panic!("expected reply")
        };
        assert_eq!(Reply::of(&m.body).unwrap().1.state, State::Accepted);

        // A fresh trigger at a later second fires seq=2 (proving only 1 tick came before it).
        let fresh = op
            .request(
                Draft::new(TRIGGER_KIND, json!({ "schedule": "watch", "by": "owner" }))
                    .id("trig-later-3"),
                deadline2,
            )
            .await
            .unwrap();
        let Answer::Reply(m) = fresh else {
            panic!("expected reply")
        };
        assert_eq!(Reply::of(&m.body).unwrap().1.state, State::Accepted);
        let d2 = ticks.next().await.unwrap().unwrap();
        let ev2: TickEvent = TickEvent::deserialize(&d2.message.as_ref().unwrap().body).unwrap();
        d2.ack().await.unwrap();
        assert_eq!(ev2.seq, 2);
        assert!(ev2.manual);

        // Unknown schedule is refused.
        let missing = op
            .request(
                Draft::new(TRIGGER_KIND, json!({ "schedule": "nope", "by": "owner" }))
                    .id("trig-missing"),
                deadline2,
            )
            .await
            .unwrap();
        let Answer::Reply(m) = missing else {
            panic!("expected reply")
        };
        assert_eq!(Reply::of(&m.body).unwrap().1.state, State::Refused);

        running.stop().await.unwrap();
        driver.stop().await.unwrap();
    }

    async fn step_active(unit: &SchedulerUnit, clock: &ScriptedClock) {
        unit.shared
            .state
            .lock()
            .await
            .step(clock.now().timestamp())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn delayed_standby_delivery_coalesces_and_removed_schedule_repeats_its_answer() {
        let (memory, clock, reader, _) = seeded_hub().await;
        let ctx = Ctx {
            unit: "scheduler".into(),
            hub: Arc::new(memory.connect("scheduler")),
        };
        let mut generator = Generator::default();
        generator.acquire(&ctx.hub, "primary").await.unwrap();
        let active = SchedulerUnit {
            shared: Shared::new("primary".into(), generator),
        };
        let standby = SchedulerUnit {
            shared: Shared::new("standby".into(), Generator::default()),
        };
        let request = |id: &str, seq| {
            let (env, body) =
                Draft::new(TRIGGER_KIND, json!({"schedule": "watch", "by": "operator"}))
                    .id(id)
                    .stamp("operator", &clock);
            Message {
                env,
                body,
                place: hub::Place::new("REQ", seq),
            }
        };
        let first = request("first", 1);
        let delayed = request("delayed", 2);
        memory.reads("limited", &[]);
        let limited = Ctx {
            unit: "scheduler".into(),
            hub: Arc::new(memory.connect("limited")),
        };
        let failure = standby.request(&limited, &first).await;
        assert_eq!(failure.state, State::Refused);
        assert!(failure.reason.unwrap().contains("cannot verify trigger"));

        clock.advance(Duration::seconds(1));
        assert_eq!(active.request(&ctx, &first).await.state, State::Accepted);
        let next_second = request("next-second", 3);
        clock.advance(Duration::seconds(1));
        assert_eq!(standby.request(&ctx, &delayed).await.state, State::Accepted);
        let watch = TimerName::new("watch").unwrap();
        memory.cut(&crate::wire::schedule_trigger_doc(&watch), 0);
        let failure = standby.request(&ctx, &next_second).await;
        assert_eq!(failure.state, State::Refused);
        assert!(
            failure
                .reason
                .unwrap()
                .contains("could not confirm enqueue")
        );
        assert_eq!(
            standby.request(&ctx, &next_second).await.state,
            State::Accepted
        );

        let rules = memory.connect("rules");
        let mut doc = rules.doc_get(RULES_DOC).await.unwrap().unwrap();
        doc.value["schedules"]["watch"]["at"] = json!(secs_to_stamp(clock.now().timestamp()));
        doc.value["schedules"]["watch"]["spec"]["grace"] = json!(301);
        rules
            .doc_update(RULES_DOC, doc.value, doc.revision)
            .await
            .unwrap();
        step_active(&active, &clock).await;
        assert_eq!(schedule_get(&reader, &watch).await.unwrap().unwrap().seq, 2);

        let mut doc = rules.doc_get(RULES_DOC).await.unwrap().unwrap();
        doc.value["schedules"]
            .as_object_mut()
            .unwrap()
            .remove("watch");
        rules
            .doc_update(RULES_DOC, doc.value, doc.revision)
            .await
            .unwrap();
        step_active(&active, &clock).await;
        assert!(schedule_get(&reader, &watch).await.unwrap().is_none());
        for (unit, req) in [(&active, &first), (&standby, &delayed)] {
            let reply = unit.request(&ctx, req).await;
            assert_eq!(reply.state, State::Accepted);
            assert!(reply.repeated);
        }
    }

    #[tokio::test]
    async fn standby_cannot_queue_for_a_schedule_replaced_before_first_reconciliation() {
        let (memory, clock, reader, _) = seeded_hub().await;
        let ctx = Ctx {
            unit: "scheduler".into(),
            hub: Arc::new(memory.connect("scheduler")),
        };
        let standby = SchedulerUnit {
            shared: Shared::new("standby".into(), Generator::default()),
        };
        let (env, body) = Draft::new(TRIGGER_KIND, json!({"schedule": "watch", "by": "operator"}))
            .id("before-replacement")
            .stamp("operator", &clock);
        let request = Message {
            env,
            body,
            place: hub::Place::new("REQ", 1),
        };
        let reply = standby.request(&ctx, &request).await;
        assert_eq!(reply.state, State::Refused);
        assert!(reply.reason.unwrap().contains("registration is pending"));

        let rules = memory.connect("rules");
        let mut doc = rules.doc_get(RULES_DOC).await.unwrap().unwrap();
        let mut watch_row = doc.value["schedules"]
            .as_object_mut()
            .unwrap()
            .remove("watch")
            .unwrap();
        rules
            .doc_update(RULES_DOC, doc.value.clone(), doc.revision)
            .await
            .unwrap();
        clock.advance(Duration::seconds(1));
        watch_row["at"] = json!(secs_to_stamp(clock.now().timestamp()));
        watch_row["spec"]["schedule"]["every"]["period"] = json!(600);
        doc.value["schedules"]["watch"] = watch_row;
        let revision = rules.doc_get(RULES_DOC).await.unwrap().unwrap().revision;
        rules
            .doc_update(RULES_DOC, doc.value, revision)
            .await
            .unwrap();

        let (running, driver) = start_with(ctx.hub.clone(), "primary".into()).await.unwrap();
        let watch = TimerName::new("watch").unwrap();
        assert_eq!(schedule_get(&reader, &watch).await.unwrap().unwrap().seq, 0);
        let replay = standby.request(&ctx, &request).await;
        assert_eq!(replay.state, State::Refused);
        assert!(
            replay
                .reason
                .unwrap()
                .contains("predates schedule registration")
        );
        running.stop().await.unwrap();
        driver.stop().await.unwrap();
    }

    #[tokio::test]
    async fn standby_takes_over_when_first_instance_releases_lease() {
        let (memory, clock) = MemoryHub::scripted();
        let rules = memory.connect("rules");
        rules
            .doc_create(RULES_DOC, fleet_rules_example())
            .await
            .unwrap();

        let h1: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
        let h2: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
        let (r1, d1) = start_with(h1, "host-1:1".into()).await.unwrap();
        let (r2, d2) = start_with(h2.clone(), "host-2:2".into()).await.unwrap();

        let hb1 = scheduler_hb(h2.as_ref()).await.unwrap().unwrap();
        assert_eq!(hb1.instance, "host-1:1");

        // Stop instance 1 cleanly; instance 2 observes lease release and takes over.
        let mut hb_watch = h2.doc_watch(HB_DOC).await.unwrap();
        let _ = hb_watch.next().await;
        r1.stop().await.unwrap();
        d1.stop().await.unwrap();
        clock.advance(Duration::seconds(LEASE_TTL));

        let next_hb = hb_watch.next().await.unwrap().unwrap();
        assert_eq!(next_hb.value["instance"], "host-2:2");
        assert!(next_hb.value["lease"].as_u64().unwrap() > hb1.lease);

        r2.stop().await.unwrap();
        d2.stop().await.unwrap();
    }
}
