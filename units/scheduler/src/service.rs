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
use serde_json::Value;
use tokio::sync::{Mutex, Notify, watch};

use crate::rules::{
    ScheduleDefsSnapshot, SchedulerSettings, desired_from_def, snapshot_from_rules,
};
use crate::runner::{HubSchedulerBackend, SchedulerBackend, SchedulerEngine};
use crate::schedule::Secs;
use crate::schema;
use crate::store::{
    QueuedTrigger, StoppedLease, StoreError, TimerStore, put_trigger, schedule_get,
    trigger_accepted,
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
struct LiveSettings {
    effective: SchedulerSettings,
    error: Option<String>,
}

impl LiveSettings {
    async fn reload(&mut self, hub: &dyn Hub) -> hub::Result<Option<Value>> {
        let doc = hub.doc_get(RULES_DOC).await;
        match &doc {
            Ok(doc) => self.apply(doc.as_ref().map(|doc| &doc.value)),
            Err(e) => self.error = Some(format!("reading scheduler rules: {e}")),
        }
        doc.map(|doc| doc.map(|doc| doc.value))
    }

    fn apply(&mut self, value: Option<&Value>) {
        match value.map_or(
            Ok(SchedulerSettings::default()),
            SchedulerSettings::from_rules,
        ) {
            Ok(settings) => {
                self.effective = settings;
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn check(&self) -> Check {
        let values = format!("{:?}", self.effective);
        match &self.error {
            Some(error) => Check::warn(
                "scheduler rules",
                format!("{error}; using {values}"),
                "Correct the scheduler rules",
            ),
            None => Check::ok("scheduler rules", values),
        }
    }
}

fn schedules_from_doc(doc: Option<&Value>) -> hub::Result<ScheduleDefsSnapshot> {
    doc.map(snapshot_from_rules)
        .transpose()
        .map(|snapshot| snapshot.unwrap_or_default())
        .map_err(HubError::Invalid)
}

#[derive(Default)]
struct Generator {
    active: Option<Active>,
    stopped: Option<StoppedLease>,
    last_error: Option<String>,
    settings: LiveSettings,
    standby_deadline: Option<Time>,
}

impl Generator {
    async fn acquire(&mut self, hub: &Arc<dyn Hub>, instance: &str) -> Result<(), StoreError> {
        let ttl = Duration::seconds(i64::from(self.settings.effective.lease_ttl));
        let store = TimerStore::acquire(hub.clone(), instance, ttl, &mut self.stopped).await?;
        let mut engine = SchedulerEngine::new(instance);
        engine.settings = self.settings.effective;
        self.active = Some(Active {
            backend: HubSchedulerBackend::new(hub.clone(), store),
            engine,
            last_wakeup: None,
        });
        Ok(())
    }

    async fn release_for_ttl_change(&mut self, settings: SchedulerSettings) {
        // The kit captures TTL at acquisition. A competing scheduler may win the next lease.
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.engine.settings.lease_ttl != settings.lease_ttl)
            && let Some(active) = self.active.take()
        {
            let store = active.backend.into_store();
            let stopped = StoppedLease::new(store.lease_record());
            if let Err(e) = store.release().await {
                self.stopped = Some(stopped);
                tracing::warn!(error = %e, "could not release scheduler lease for TTL change");
            }
        }
    }

    fn step_failed(&mut self, error: &StoreError) {
        self.last_error = Some(redact::escape(&redact::redact(&error.to_string())));
        if let Some(active) = &self.active {
            let store = active.backend.store();
            if store.is_stopped() || error.is_lease_lost() {
                self.stopped = Some(StoppedLease::new(store.lease_record()));
                self.active = None;
            }
        }
    }

    async fn step(
        &mut self,
        now: Secs,
        schedules: Result<ScheduleDefsSnapshot, StoreError>,
    ) -> Result<(), StoreError> {
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        match active
            .engine
            .step_with_schedules(&mut active.backend, now, schedules)
            .await
        {
            Ok(summary) => {
                active.last_wakeup = summary.next_wakeup;
                self.last_error = None;
                Ok(())
            }
            Err(e) => {
                self.step_failed(&e);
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
        checks.push(guard.settings.check());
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
        let doc = match hub.doc_get(RULES_DOC).await {
            Ok(doc) => doc,
            Err(e) => return Reply::refused(format!("reading schedules failed: {e}")),
        };
        let value = doc.as_ref().map(|doc| &doc.value);
        guard.settings.apply(value);
        let settings = guard.settings.effective;
        let max_age = i64::from(settings.trigger_max_age);
        if now.saturating_sub(req_at) >= max_age {
            return Reply::refused("stale: trigger exceeds scheduler.trigger_max_age");
        }
        let snapshot = match schedules_from_doc(value) {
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
        let settings_changed = guard
            .active
            .as_ref()
            .is_some_and(|active| active.engine.settings != settings);
        if settings_changed {
            self.shared.wake.notify_one();
            guard.release_for_ttl_change(settings).await;
            if guard.active.is_none() {
                match guard.acquire(&ctx.hub, &self.shared.instance).await {
                    Ok(()) => {}
                    Err(e) if e.is_held() => {}
                    Err(e) => {
                        return Reply::refused(format!("renewing scheduler ownership failed: {e}"));
                    }
                }
            }
            if let Some(active) = guard.active.as_mut() {
                active.engine.settings = settings;
            }
        }
        let mut state = match schedule_get(hub, &body.schedule).await {
            Ok(state) => state,
            Err(e) => return Reply::refused(format!("reading schedule generation failed: {e}")),
        };
        if state.as_ref().is_none_or(|state| state.generation == 0) && guard.active.is_some() {
            if let Err(e) = guard.step(now, Ok(snapshot.clone())).await {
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
        } else if let Err(e) = guard.step(now, Ok(snapshot)).await {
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
    let schedules = generator
        .settings
        .reload(hub.as_ref())
        .await
        .and_then(|doc| schedules_from_doc(doc.as_ref()));
    match schedules {
        Ok(schedules) => match generator.acquire(&hub, &instance).await {
            Ok(()) => {
                if let Err(e) = generator
                    .step(hub.clock().now().timestamp(), Ok(schedules))
                    .await
                {
                    tracing::warn!(error = %e, "initial scheduler step failed");
                }
            }
            Err(e) if e.is_held() => {}
            Err(e) => return Err(HubError::Invalid(e.to_string())),
        },
        Err(error) => generator.step_failed(&error.into()),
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
    let mut watch_retry_at = None;

    loop {
        if *stop_rx.borrow() {
            break;
        }
        if !skip_initial_wait {
            let (standby, mut wake_at) = {
                let guard = shared.state.lock().await;
                let clock_now = hub.clock().now();
                let now = clock_now.timestamp();
                match guard.active.as_ref() {
                    Some(active) => {
                        let maint = active.engine.next_maintenance_at(now);
                        let next = active.last_wakeup.map_or(maint, |w| w.min(maint));
                        (false, secs_to_time(next.max(now + 1)))
                    }
                    None => {
                        let poll = guard.settings.effective.generator_poll;
                        let retry_at = clock_now + Duration::seconds(i64::from(poll));
                        (
                            true,
                            guard
                                .standby_deadline
                                .map_or(retry_at, |expiry: Time| expiry.min(retry_at)),
                        )
                    }
                }
            };

            let clock = hub.clock();
            let recovering = rules_watch.is_none()
                || (standby && lease_watch.is_none())
                || (!standby && triggers_watch.is_none());
            if recovering {
                let retry_at =
                    *watch_retry_at.get_or_insert_with(|| clock.now() + Duration::seconds(1));
                wake_at = wake_at.min(retry_at);
            } else {
                watch_retry_at = None;
            }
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
                ev = next_rev(&mut lease_watch), if standby => {
                    if ev.is_none() {
                        lease_watch = None;
                    }
                }
                ev = next_rev(&mut triggers_watch), if !standby => {
                    if ev.is_none() {
                        triggers_watch = None;
                    }
                }
                () = clock.until(wake_at) => {}
            }
            if watch_retry_at.is_some_and(|deadline| clock.now() >= deadline) {
                watch_retry_at = None;
                if rules_watch.is_none() {
                    rules_watch = open_watch(&hub, RULES_DOC).await;
                }
                if standby && lease_watch.is_none() {
                    lease_watch = open_watch(&hub, LEASE_DOC).await;
                }
                if !standby && triggers_watch.is_none() {
                    triggers_watch = open_watch_all(&hub, TRIGGER_DOC_PREFIX).await;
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
    if let Some(active) = guard.active.as_mut()
        && let Err(e) = active
            .engine
            .refresh_if_due(&mut active.backend, hub.clock().now().timestamp())
            .await
    {
        tracing::warn!(error = %e, "scheduler lease refresh failed");
        guard.step_failed(&e);
        return guard.active.is_none();
    }

    let schedules = guard
        .settings
        .reload(hub.as_ref())
        .await
        .and_then(|doc| schedules_from_doc(doc.as_ref()))
        .map_err(StoreError::from);
    let settings = guard.settings.effective;
    if schedules.is_ok() {
        guard.release_for_ttl_change(settings).await;
    } else if guard.active.is_none()
        && let Err(error) = &schedules
    {
        guard.step_failed(error);
        guard.standby_deadline = Some(hub.clock().now() + Duration::seconds(1));
        return false;
    }
    if guard.active.is_none() {
        guard.standby_deadline = None;
        match guard.acquire(hub, &shared.instance).await {
            Ok(()) => {
                tracing::info!(instance = %shared.instance, "scheduler acquired generator lease")
            }
            Err(e) if e.is_held() => {
                tracing::debug!(instance = %shared.instance, "scheduler lease held: {e}");
                match hgl_ai_kit::lock_get(hub.as_ref(), LEASE_DOC).await {
                    Ok(Some(lease)) => guard.standby_deadline = Some(lease.until),
                    Ok(None) => return true,
                    Err(error) => {
                        tracing::warn!(%error, "could not read scheduler lease expiry");
                        guard.standby_deadline = Some(hub.clock().now() + Duration::seconds(1));
                    }
                }
                return false;
            }
            Err(e) => {
                tracing::warn!(instance = %shared.instance, "lease acquire failed: {e}");
                if guard.stopped.is_some() {
                    guard.standby_deadline = Some(hub.clock().now() + Duration::seconds(1));
                }
                return false;
            }
        }
    }

    if schedules.is_ok()
        && let Some(active) = guard.active.as_mut()
    {
        active.engine.settings = settings;
    }
    if let Err(e) = guard.step(hub.clock().now().timestamp(), schedules).await {
        tracing::warn!(instance = %shared.instance, "scheduler step failed: {e}");
        return guard.active.is_none();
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

    #[tokio::test]
    async fn invalid_schedule_document_at_startup_leaves_lease_free_until_repaired() {
        let (memory, _) = MemoryHub::scripted();
        let rules = memory.connect("rules");
        let rev = rules
            .doc_create(RULES_DOC, json!({"schedules": []}))
            .await
            .unwrap();
        let hub: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
        let mut heartbeats = hub.doc_watch(HB_DOC).await.unwrap();
        let (running, driver) = start_with(hub.clone(), "primary".into()).await.unwrap();
        let guard = driver.shared.state.lock().await;
        assert!(
            guard
                .last_error
                .as_deref()
                .unwrap()
                .contains("doc.rules.schedules")
        );
        assert!(
            hgl_ai_kit::lock_get(hub.as_ref(), LEASE_DOC)
                .await
                .unwrap()
                .is_none()
        );
        drop(guard);

        rules
            .doc_update(RULES_DOC, fleet_rules_example(), rev)
            .await
            .unwrap();
        let heartbeat = heartbeats.next().await.unwrap().unwrap();
        assert_eq!(heartbeat.value["schedules"], 2);
        running.stop().await.unwrap();
        driver.stop().await.unwrap();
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
        let (memory, clock, ctx, unit) = stopped_generator().await;
        let reader = memory.connect("watcher");
        let failed = reader.doc_get(LEASE_DOC).await.unwrap().unwrap();
        let rules = memory.connect("rules");
        let mut doc = rules.doc_get(RULES_DOC).await.unwrap().unwrap();
        doc.value["scheduler"] = json!({"generator_poll": 3600});
        rules
            .doc_update(RULES_DOC, doc.value, doc.revision)
            .await
            .unwrap();
        let warning = unit.checks(&ctx).await;
        assert!(
            warning
                .iter()
                .any(|c| c.level == Level::Warn && c.detail.contains(LEASE_DOC))
        );
        memory.cut(LEASE_DOC, 0);
        drive_once(&ctx.hub, &unit.shared).await;
        let guard = unit.shared.state.lock().await;
        assert_eq!(guard.settings.effective.generator_poll, 3600);
        assert_eq!(
            guard.standby_deadline,
            Some(clock.now() + Duration::seconds(1))
        );
        assert!(guard.last_error.is_some());
        drop(guard);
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
            vec![
                Check::ok("lease", "standby: waiting for generator lease"),
                LiveSettings::default().check()
            ]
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

    async fn step_active(unit: &SchedulerUnit, _clock: &ScriptedClock) {
        let hub = {
            let guard = unit.shared.state.lock().await;
            guard.active.as_ref().unwrap().backend.hub().clone()
        };
        assert!(!drive_once(&hub, &unit.shared).await);
    }

    struct TriggerFixture {
        memory: MemoryHub,
        clock: ScriptedClock,
        reader: MemoryClient,
        ctx: Ctx,
        unit: SchedulerUnit,
    }

    impl TriggerFixture {
        async fn new() -> Self {
            let (memory, clock, reader, _) = seeded_hub().await;
            let ctx = Ctx {
                unit: "scheduler".into(),
                hub: Arc::new(memory.connect("scheduler")),
            };
            let mut generator = Generator::default();
            generator.acquire(&ctx.hub, "primary").await.unwrap();
            let unit = SchedulerUnit {
                shared: Shared::new("primary".into(), generator),
            };
            step_active(&unit, &clock).await;
            Self {
                memory,
                clock,
                reader,
                ctx,
                unit,
            }
        }

        async fn edit_rules(&self, edit: impl FnOnce(&mut Value)) {
            let rules = self.memory.connect("rules");
            let mut doc = rules.doc_get(RULES_DOC).await.unwrap().unwrap();
            edit(&mut doc.value);
            rules
                .doc_update(RULES_DOC, doc.value, doc.revision)
                .await
                .unwrap();
        }

        async fn trigger(&self, schedule: &str, id: &str) -> Reply {
            let (env, body) = Draft::new(
                TRIGGER_KIND,
                json!({"schedule": schedule, "by": "operator"}),
            )
            .id(id)
            .stamp("operator", &self.clock);
            let msg = Message {
                env,
                body,
                place: hub::Place::new("REQ", 1),
            };
            self.unit.request(&self.ctx, &msg).await
        }
    }

    #[tokio::test]
    async fn trigger_reconciles_a_new_schedule_with_its_settings_before_driver_wakes() {
        let fixture = TriggerFixture::new().await;
        fixture
            .edit_rules(|doc| {
                let mut def = doc["schedules"]["watch"].clone();
                def["name"] = json!("new");
                doc["schedules"]["new"] = def;
                doc["scheduler"] = json!({"hb_every": 20, "lease_ttl": 40});
            })
            .await;

        assert_eq!(
            fixture.trigger("new", "trigger-new").await.state,
            State::Accepted
        );
        let state = schedule_get(&fixture.reader, &TimerName::new("new").unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.seq, 1);
    }

    #[tokio::test]
    async fn trigger_for_registered_schedule_queues_before_failing_engine_step() {
        let fixture = TriggerFixture::new().await;
        fixture
            .edit_rules(|doc| doc["scheduler"] = json!({"hb_every": 20}))
            .await;
        fixture
            .clock
            .advance(Duration::seconds(crate::wire::LEASE_REFRESH_EVERY));
        fixture.memory.cut(LEASE_DOC, 0);

        assert_eq!(
            fixture.trigger("watch", "trigger-registered").await.state,
            State::Accepted
        );
        let name = TimerName::new("watch").unwrap();
        assert!(
            trigger_accepted(&fixture.reader, &name, "trigger-registered")
                .await
                .unwrap()
        );
        let state = schedule_get(&fixture.reader, &name).await.unwrap().unwrap();
        assert_eq!(state.seq, 0);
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
    async fn rules_watch_changes_and_restores_lease_ttl() {
        let (memory, clock, reader, _) = seeded_hub().await;
        let rules = memory.connect("rules");
        let hub: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
        let (running, driver) = start_with(hub.clone(), "primary".into()).await.unwrap();
        let mut heartbeats = reader.doc_watch(HB_DOC).await.unwrap();
        let mut generation = heartbeats.next().await.unwrap().unwrap().value["lease"]
            .as_u64()
            .unwrap();

        for (overrides, ttl) in [(Some(json!({"lease_ttl": 40})), 40), (None, LEASE_TTL)] {
            let mut doc = rules.doc_get(RULES_DOC).await.unwrap().unwrap();
            let rules_obj = doc.value.as_object_mut().unwrap();
            if let Some(overrides) = overrides {
                memory.cut(LEASE_DOC, 0);
                rules_obj.insert("scheduler".into(), overrides);
            } else {
                rules_obj.remove("scheduler");
            }
            rules
                .doc_update(RULES_DOC, doc.value, doc.revision)
                .await
                .unwrap();

            let heartbeat = heartbeats.next().await.unwrap().unwrap();
            let new_generation = heartbeat.value["lease"].as_u64().unwrap();
            assert!(new_generation > generation);
            generation = new_generation;
            let lease = hgl_ai_kit::lock_get(hub.as_ref(), LEASE_DOC)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(lease.until, clock.now() + Duration::seconds(ttl));
            assert!(
                TimerStore::try_acquire(hub.clone(), "standby")
                    .await
                    .unwrap_err()
                    .is_held()
            );
        }

        running.stop().await.unwrap();
        driver.stop().await.unwrap();
    }

    #[tokio::test]
    async fn settings_reload_keeps_last_usable_values_and_reports_bad_timing() {
        let (memory, _) = MemoryHub::scripted();
        let rules = memory.connect("rules");
        let hub = memory.connect("scheduler");
        let mut live = LiveSettings::default();
        let good = json!({"scheduler": {
            "hb_every": 20, "lease_ttl": 50, "lease_refresh_every": 5,
            "trigger_max_age": 25, "generator_poll": 3, "slot_cap": 8
        }});
        let rev = rules.doc_create(RULES_DOC, good).await.unwrap();
        live.reload(&hub).await.unwrap();
        let applied = live.effective;
        assert_eq!(
            applied,
            SchedulerSettings {
                hb_every: 20,
                lease_ttl: 50,
                lease_refresh_every: 5,
                trigger_max_age: 25,
                generator_poll: 3,
                slot_cap: 8,
            }
        );
        let rev = rules
            .doc_update(RULES_DOC, json!({"scheduler": {"lease_ttl": 10}}), rev)
            .await
            .unwrap();
        live.reload(&hub).await.unwrap();
        assert_eq!(live.effective, applied);
        assert!(
            live.check()
                .detail
                .contains("lease_refresh_every must be less")
        );
        rules.doc_update(RULES_DOC, json!({}), rev).await.unwrap();
        live.reload(&hub).await.unwrap();
        assert_eq!(live.effective, SchedulerSettings::default());
        assert!(live.error.is_none());
    }

    #[tokio::test]
    async fn standby_wakes_at_lease_expiry_even_with_a_long_retry_interval() {
        struct ObservedClock {
            clock: ScriptedClock,
            waits: tokio::sync::mpsc::UnboundedSender<Time>,
        }

        #[async_trait]
        impl Clock for ObservedClock {
            fn now(&self) -> Time {
                self.clock.now()
            }

            async fn until(&self, time: Time) {
                let _ = self.waits.send(time);
                self.clock.until(time).await;
            }
        }

        let (waits, mut deadlines) = tokio::sync::mpsc::unbounded_channel();
        let clock = ScriptedClock::at_epoch();
        let memory = MemoryHub::new(Arc::new(ObservedClock {
            clock: clock.clone(),
            waits,
        }));
        let hub: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
        let lease = hgl_ai_kit::lock_acquire(
            hub.clone(),
            LEASE_DOC,
            "crashed",
            Duration::seconds(LEASE_TTL),
        )
        .await
        .unwrap();
        let expiry = lease.record().until;
        drop(lease);
        memory
            .connect("rules")
            .doc_create(RULES_DOC, json!({"scheduler": {"generator_poll": 3600}}))
            .await
            .unwrap();

        let mut heartbeats = hub.doc_watch(HB_DOC).await.unwrap();
        let (running, driver) = start_with(hub, "standby".into()).await.unwrap();
        assert_eq!(deadlines.recv().await.unwrap(), expiry);
        clock.set(expiry);
        let heartbeat = heartbeats.next().await.unwrap().unwrap();
        assert_eq!(heartbeat.value["instance"], "standby");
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
