//! Ticks-only scheduler service runner (design/components/scheduler.md, hgl-ai#1018).
//!
//! Runs under `HGL_LOCKS/timer.generator` with fenced writes to `HGL_TIMERS`, reads
//! configured schedules and dynamic definitions/triggers from `HGL_STATE/schedule.>`,
//! and publishes `EventKind::Tick` events to `HGL_EVENTS`.
//!
//! Separated into a backend trait ([`SchedulerBackend`]) and deterministic step engine
//! ([`SchedulerEngine`]) so every restart, grace/catch-up, manual-trigger and watcher
//! visibility case is verified under scripted time in the unit tier without wall clocks
//! or real hubs, and against a real NATS JetStream hub in the integration tier.

use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

use chrono::Utc;
use hgl_ai_proto::timer::{
    Created, DesiredSchedule, DueOutcome, HB_EVERY, HB_KEY, Hb, ScheduleSource, ScheduleState,
    Secs, TimerName, TriggerRequest, build_hb, next_wakeup, reconcile_schedule, schedule_state_key,
    step_due, step_manual_trigger,
};
use hgl_ai_proto::{Event, parse_stamp};

use crate::timers::{GENERATOR_POLL, ScheduleDefsSnapshot, TimerStore};
use crate::{Bus, BusError, Result, SendReceipt};

/// Default publisher stamp on published `tick` events.
pub const SCHEDULER_PUBLISHER: &str = "scheduler";

/// How often the live loop wakes to check for dynamic schedule additions/removals or
/// manual triggers when no schedule slot is sooner.
const LIVE_POLL: Duration = Duration::from_secs(1);

/// How often the live loop proactively refreshes the `timer.generator` lease (well under
/// the default 60 s `HGL_LOCKS` max_age).
const LEASE_REFRESH_EVERY: Secs = 10;

/// Summary of one deterministic [`SchedulerEngine::step`] invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepSummary {
    /// Scheduled (or recovered pending) ticks published in this step.
    pub ticks_published: u64,
    /// Manual trigger ticks published in this step.
    pub manual_ticks_published: u64,
    /// Missed slots skipped in this step.
    pub missed_slots: u64,
    /// Earliest `next` instant across all schedules after this step.
    pub next_wakeup: Option<Secs>,
}

/// Abstract hub surface used by [`SchedulerEngine`].
#[allow(async_fn_in_trait)]
pub trait SchedulerBackend {
    fn timers_identity(&self) -> Created;
    fn lease_generation(&self) -> u64;
    /// Monotonically increasing per-registration generation (e.g. next `KV_HGL_TIMERS`
    /// stream sequence) so removing and recreating a schedule under the same name never
    /// collides with prior tick event ids.
    fn next_generation(&self) -> u64;
    async fn list_states(&mut self) -> Result<Vec<ScheduleState>>;
    async fn put_state(&mut self, state: &ScheduleState) -> Result<()>;
    async fn delete_state(&mut self, name: &TimerName) -> Result<()>;
    async fn put_hb(&mut self, hb: &Hb) -> Result<()>;
    async fn list_dynamic_defs(&mut self) -> Result<ScheduleDefsSnapshot>;
    async fn list_triggers(&mut self) -> Result<Vec<(TimerName, TriggerRequest)>>;
    async fn publish_tick(&mut self, event: &Event) -> Result<SendReceipt>;
    async fn refresh_lease(&mut self) -> Result<()>;
}

/// Live NATS JetStream backend backed by a fenced [`TimerStore`] and [`Bus`].
pub struct BusSchedulerBackend<'a> {
    bus: &'a Bus,
    store: TimerStore,
}

impl<'a> BusSchedulerBackend<'a> {
    pub fn new(bus: &'a Bus, store: TimerStore) -> Self {
        Self { bus, store }
    }

    pub fn into_store(self) -> TimerStore {
        self.store
    }

    pub fn store(&self) -> &TimerStore {
        &self.store
    }
}

impl SchedulerBackend for BusSchedulerBackend<'_> {
    fn timers_identity(&self) -> Created {
        self.store.timers_identity()
    }

    fn lease_generation(&self) -> u64 {
        self.store.generation()
    }

    fn next_generation(&self) -> u64 {
        self.store.token().unwrap_or(0).saturating_add(1)
    }

    async fn list_states(&mut self) -> Result<Vec<ScheduleState>> {
        self.bus.schedule_list().await
    }

    async fn put_state(&mut self, state: &ScheduleState) -> Result<()> {
        let key = schedule_state_key(&state.name);
        let bytes = serde_json::to_vec(state)
            .map_err(|e| BusError::Nats(format!("encoding schedule state {key}: {e}")))?;
        self.store.put(self.bus, &key, &bytes).await?;
        Ok(())
    }

    async fn delete_state(&mut self, name: &TimerName) -> Result<()> {
        let key = schedule_state_key(name);
        self.store.delete(self.bus, &key).await?;
        Ok(())
    }

    async fn put_hb(&mut self, hb: &Hb) -> Result<()> {
        let bytes = serde_json::to_vec(hb)
            .map_err(|e| BusError::Nats(format!("encoding scheduler heartbeat: {e}")))?;
        self.store.put(self.bus, HB_KEY, &bytes).await?;
        Ok(())
    }

    async fn list_dynamic_defs(&mut self) -> Result<ScheduleDefsSnapshot> {
        self.bus.schedule_defs_snapshot().await
    }

    async fn list_triggers(&mut self) -> Result<Vec<(TimerName, TriggerRequest)>> {
        self.bus.schedule_triggers().await
    }

    async fn publish_tick(&mut self, event: &Event) -> Result<SendReceipt> {
        self.bus.publish_hub_event(event).await
    }

    async fn refresh_lease(&mut self) -> Result<()> {
        self.store.refresh().await
    }
}

/// Deterministic ticks-only scheduler engine.
pub struct SchedulerEngine {
    instance: String,
    publisher: String,
    config_schedules: Vec<DesiredSchedule>,
    last_hb_at: Option<Secs>,
    last_hb_schedules: Option<u64>,
    last_refresh_at: Option<Secs>,
}

impl SchedulerEngine {
    pub fn new(instance: impl Into<String>, config_schedules: Vec<DesiredSchedule>) -> Self {
        Self {
            instance: instance.into(),
            publisher: SCHEDULER_PUBLISHER.to_string(),
            config_schedules,
            last_hb_at: None,
            last_hb_schedules: None,
            last_refresh_at: None,
        }
    }

    /// Run one full scheduler pass at instant `now`:
    /// 1. Refresh lease if due.
    /// 2. Flush any `pending_tick` persisted before a prior crash/restart.
    /// 3. Reconcile configured + dynamic schedules against `HGL_TIMERS/st.*`.
    /// 4. Evaluate due schedules (catch-up at most one within grace, count misses).
    /// 5. Evaluate manual trigger requests (`HGL_STATE/schedule.trigger.*`).
    /// 6. Update heartbeat `HGL_TIMERS/hb` if due.
    pub async fn step<B: SchedulerBackend>(
        &mut self,
        backend: &mut B,
        now: Secs,
    ) -> Result<StepSummary> {
        let mut summary = StepSummary::default();
        if self
            .last_refresh_at
            .is_some_and(|t| now - t >= LEASE_REFRESH_EVERY)
        {
            backend.refresh_lease().await?;
            self.last_refresh_at = Some(now);
        } else if self.last_refresh_at.is_none() {
            self.last_refresh_at = Some(now);
        }

        let created = backend.timers_identity();
        let existing_list = backend.list_states().await?;
        let mut states: BTreeMap<TimerName, ScheduleState> = existing_list
            .into_iter()
            .map(|st| (st.name.clone(), st))
            .collect();

        // 1. Recover any pending_tick persisted before a crash/restart (PC-10).
        let pending_names: Vec<TimerName> = states
            .iter()
            .filter(|(_, st)| st.pending_tick.is_some())
            .map(|(n, _)| n.clone())
            .collect();
        for name in pending_names {
            if let Some(st) = states.get_mut(&name)
                && let Some(pending) = st.pending_tick.clone()
            {
                let event = pending.to_event(&st.name, &self.publisher);
                backend.publish_tick(&event).await?;
                st.pending_tick = None;
                backend.put_state(st).await?;
                if pending.manual {
                    summary.manual_ticks_published += 1;
                } else {
                    summary.ticks_published += 1;
                }
            }
        }

        // 2. Reconcile configured + dynamic schedules.
        let dyn_defs = backend.list_dynamic_defs().await?;
        let mut desired: BTreeMap<TimerName, DesiredSchedule> = BTreeMap::new();
        for d in &self.config_schedules {
            desired.insert(d.name.clone(), d.clone());
        }
        for def in dyn_defs.valid {
            // Config schedules cannot be shadowed by dynamic definitions.
            let registered_at = parse_stamp(&def.at).map(|dt| dt.timestamp());
            desired.entry(def.name.clone()).or_insert(DesiredSchedule {
                name: def.name,
                source: ScheduleSource::Dynamic,
                spec: def.spec,
                registered_at,
            });
        }

        // Remove schedules that are no longer desired; preserve any schedule whose dynamic
        // definition key is still live in `HGL_STATE` but currently malformed so a bad write
        // cannot delete its state or reset its sequence.
        let stale: Vec<TimerName> = states
            .keys()
            .filter(|name| !desired.contains_key(*name) && !dyn_defs.malformed.contains(*name))
            .cloned()
            .collect();
        for name in stale {
            backend.delete_state(&name).await?;
            states.remove(&name);
        }

        // Add or update desired schedules.
        for (name, want) in desired {
            let existing = states.remove(&name);
            let next_gen = backend.next_generation();
            let (st, changed) = reconcile_schedule(existing, &want, next_gen, now);
            if changed {
                backend.put_state(&st).await?;
            }
            states.insert(name, st);
        }

        // 3. Evaluate due scheduled ticks.
        let names: Vec<TimerName> = states.keys().cloned().collect();
        for name in &names {
            let st = states.get_mut(name).unwrap();
            match step_due(st, created, now) {
                DueOutcome::Idle => {}
                DueOutcome::Skipped { missed } => {
                    backend.put_state(st).await?;
                    summary.missed_slots += missed;
                }
                DueOutcome::TickAllocated { tick, missed } => {
                    // Durable commit BEFORE publish so a crash never loses the tick and
                    // uses the exact same `tick.id` on restart (deduped by JetStream).
                    backend.put_state(st).await?;
                    let event = tick.to_event(&st.name, &self.publisher);
                    let receipt = backend.publish_tick(&event).await?;
                    if receipt.duplicate {
                        return Err(BusError::Nats(format!(
                            "fresh tick {} unexpectedly deduplicated by broker",
                            event.id
                        )));
                    }
                    st.pending_tick = None;
                    backend.put_state(st).await?;
                    summary.ticks_published += 1;
                    summary.missed_slots += missed;
                }
            }
        }

        // 4. Evaluate manual triggers (`HGL_STATE/schedule.trigger.*`).
        for (name, req) in backend.list_triggers().await? {
            let Some(st) = states.get_mut(&name) else {
                continue;
            };
            if let Some(tick) = step_manual_trigger(st, &req, created, now) {
                backend.put_state(st).await?;
                let event = tick.to_event(&st.name, &self.publisher);
                let receipt = backend.publish_tick(&event).await?;
                if receipt.duplicate {
                    return Err(BusError::Nats(format!(
                        "fresh manual tick {} unexpectedly deduplicated by broker",
                        event.id
                    )));
                }
                st.pending_tick = None;
                backend.put_state(st).await?;
                summary.manual_ticks_published += 1;
            }
        }

        // 5. Heartbeat every HB_EVERY, on first step, or whenever schedule count changes.
        let state_slice: Vec<ScheduleState> = states.values().cloned().collect();
        let count = state_slice.len() as u64;
        if self.last_hb_at.is_none_or(|t| now - t >= HB_EVERY)
            || self.last_hb_schedules != Some(count)
        {
            let hb = build_hb(
                &self.instance,
                backend.lease_generation(),
                created,
                now,
                &state_slice,
            );
            backend.put_hb(&hb).await?;
            self.last_hb_at = Some(now);
            self.last_hb_schedules = Some(count);
        }

        summary.next_wakeup = next_wakeup(state_slice.iter());
        Ok(summary)
    }
}

/// Run the live scheduler service until `shutdown` resolves or the lease is lost.
///
/// Waits for `HGL_LOCKS/timer.generator` if another scheduler holds it, runs the tick
/// loop, refreshes the lease, and releases the lease cleanly on shutdown.
pub async fn run_service(
    bus: &Bus,
    instance: String,
    config_schedules: Vec<DesiredSchedule>,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    tokio::pin!(shutdown);
    // Acquire the generator lease, retrying while held by another instance.
    let store = loop {
        match TimerStore::try_acquire(bus, &instance).await {
            Ok(s) => break s,
            Err(BusError::Held { holder, .. }) => {
                tracing::info!("scheduler lease held by {holder}; waiting");
                tokio::select! {
                    _ = &mut shutdown => return Ok(()),
                    _ = tokio::time::sleep(GENERATOR_POLL) => {}
                }
            }
            Err(e) => return Err(e),
        }
    };
    tracing::info!(
        instance = %instance,
        generation = store.generation(),
        "scheduler acquired lease"
    );

    let mut backend = BusSchedulerBackend::new(bus, store);
    let mut engine = SchedulerEngine::new(instance, config_schedules);

    let result = loop {
        let now = Utc::now().timestamp();
        let sleep_for = match engine.step(&mut backend, now).await {
            Ok(summary) => {
                let until_next = summary
                    .next_wakeup
                    .map(|w| Duration::from_secs((w - now).max(1) as u64))
                    .unwrap_or(LIVE_POLL);
                until_next.min(LIVE_POLL)
            }
            Err(e @ (BusError::LeaseLost { .. } | BusError::Fenced { .. })) => {
                tracing::error!("scheduler lost lease or fence: {e}");
                break Err(e);
            }
            Err(e) => {
                tracing::warn!("scheduler step failed (will retry): {e}");
                LIVE_POLL
            }
        };
        tokio::select! {
            _ = &mut shutdown => break Ok(()),
            _ = tokio::time::sleep(sleep_for) => {}
        }
    };

    let store = backend.into_store();
    if !store.is_stopped() {
        let _ = store.release().await;
    }
    result
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    use hgl_ai_proto::EventKind;
    use hgl_ai_proto::timer::{Schedule, ScheduleDef, ScheduleSpec, secs_to_stamp, tick_event_id};

    use super::*;

    /// Shared in-memory hub for scripted-time unit tests: survives scheduler restarts
    /// and deduplicates `HGL_EVENTS` by `event.id` just like NATS JetStream.
    #[derive(Default, Clone)]
    struct FakeHub {
        inner: Arc<Mutex<FakeHubInner>>,
    }

    #[derive(Default)]
    struct FakeHubInner {
        created: Created,
        lease_gen: u64,
        /// Monotonic `KV_HGL_TIMERS` stream sequence (advances on epoch install and every write/delete).
        timers_seq: u64,
        states: BTreeMap<TimerName, ScheduleState>,
        hb: Option<Hb>,
        dynamic_defs: BTreeMap<TimerName, ScheduleDef>,
        malformed_defs: BTreeSet<TimerName>,
        triggers: BTreeMap<TimerName, TriggerRequest>,
        events: Vec<Event>,
        seen_ids: BTreeSet<String>,
        publish_attempts: u64,
        /// Fault injection: fail the next publish_tick (simulates crash/network loss BEFORE publish).
        fail_next_publish: bool,
        /// Fault injection: fail the next put_state AFTER publish_tick (simulates crash AFTER publish, BEFORE pending_tick clear).
        fail_put_after_publish: bool,
        just_published: bool,
    }

    impl FakeHub {
        fn new() -> Self {
            let hub = Self::default();
            hub.inner.lock().unwrap().created = 1_700_000_000_000_000_000;
            hub
        }

        fn backend(&self) -> FakeBackend {
            let mut g = self.inner.lock().unwrap();
            g.lease_gen += 1;
            g.timers_seq += 1;
            let lease_gen = g.lease_gen;
            FakeBackend {
                hub: self.clone(),
                lease_gen,
            }
        }

        fn events(&self) -> Vec<Event> {
            self.inner.lock().unwrap().events.clone()
        }

        fn state(&self, name: &str) -> Option<ScheduleState> {
            self.inner
                .lock()
                .unwrap()
                .states
                .get(&TimerName::new(name).unwrap())
                .cloned()
        }

        fn hb(&self) -> Option<Hb> {
            self.inner.lock().unwrap().hb.clone()
        }

        fn add_dynamic(&self, def: ScheduleDef) {
            let mut g = self.inner.lock().unwrap();
            g.malformed_defs.remove(&def.name);
            g.dynamic_defs.insert(def.name.clone(), def);
        }

        fn set_malformed_dynamic(&self, name: &str) {
            let key = TimerName::new(name).unwrap();
            let mut g = self.inner.lock().unwrap();
            g.dynamic_defs.remove(&key);
            g.malformed_defs.insert(key);
        }

        fn remove_dynamic(&self, name: &str) {
            let key = TimerName::new(name).unwrap();
            let mut g = self.inner.lock().unwrap();
            g.dynamic_defs.remove(&key);
            g.malformed_defs.remove(&key);
        }

        fn put_trigger(&self, name: &str, req: TriggerRequest) {
            self.inner
                .lock()
                .unwrap()
                .triggers
                .insert(TimerName::new(name).unwrap(), req);
        }
    }

    struct FakeBackend {
        hub: FakeHub,
        lease_gen: u64,
    }

    impl SchedulerBackend for FakeBackend {
        fn timers_identity(&self) -> Created {
            self.hub.inner.lock().unwrap().created
        }

        fn lease_generation(&self) -> u64 {
            self.lease_gen
        }

        fn next_generation(&self) -> u64 {
            self.hub.inner.lock().unwrap().timers_seq.saturating_add(1)
        }

        async fn list_states(&mut self) -> Result<Vec<ScheduleState>> {
            Ok(self
                .hub
                .inner
                .lock()
                .unwrap()
                .states
                .values()
                .cloned()
                .collect())
        }

        async fn put_state(&mut self, state: &ScheduleState) -> Result<()> {
            let mut g = self.hub.inner.lock().unwrap();
            if g.fail_put_after_publish && g.just_published {
                g.fail_put_after_publish = false;
                g.just_published = false;
                return Err(BusError::Unreachable {
                    url: "fake".into(),
                    reason: "simulated crash after publish".into(),
                });
            }
            g.just_published = false;
            g.timers_seq += 1;
            g.states.insert(state.name.clone(), state.clone());
            Ok(())
        }

        async fn delete_state(&mut self, name: &TimerName) -> Result<()> {
            let mut g = self.hub.inner.lock().unwrap();
            g.timers_seq += 1;
            g.states.remove(name);
            Ok(())
        }

        async fn put_hb(&mut self, hb: &Hb) -> Result<()> {
            let mut g = self.hub.inner.lock().unwrap();
            g.timers_seq += 1;
            g.hb = Some(hb.clone());
            Ok(())
        }

        async fn list_dynamic_defs(&mut self) -> Result<ScheduleDefsSnapshot> {
            let g = self.hub.inner.lock().unwrap();
            Ok(ScheduleDefsSnapshot {
                valid: g.dynamic_defs.values().cloned().collect(),
                malformed: g.malformed_defs.clone(),
            })
        }

        async fn list_triggers(&mut self) -> Result<Vec<(TimerName, TriggerRequest)>> {
            Ok(self
                .hub
                .inner
                .lock()
                .unwrap()
                .triggers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect())
        }

        async fn publish_tick(&mut self, event: &Event) -> Result<SendReceipt> {
            event.check().unwrap();
            let mut g = self.hub.inner.lock().unwrap();
            g.publish_attempts += 1;
            if g.fail_next_publish {
                g.fail_next_publish = false;
                return Err(BusError::Unreachable {
                    url: "fake".into(),
                    reason: "simulated crash before publish".into(),
                });
            }
            g.just_published = true;
            if g.seen_ids.insert(event.id.clone()) {
                g.events.push(event.clone());
                Ok(SendReceipt {
                    seq: g.events.len() as u64,
                    duplicate: false,
                })
            } else {
                Ok(SendReceipt {
                    seq: g.events.len() as u64,
                    duplicate: true,
                })
            }
        }

        async fn refresh_lease(&mut self) -> Result<()> {
            Ok(())
        }
    }

    fn desired(name: &str, period: Secs, grace: Secs, not_after: Secs) -> DesiredSchedule {
        DesiredSchedule {
            name: TimerName::new(name).unwrap(),
            source: ScheduleSource::Config,
            spec: ScheduleSpec {
                schedule: Schedule::Every { period, offset: 0 },
                not_after,
                grace,
            },
            registered_at: None,
        }
    }

    /// Acceptance 1: due gives one tick; last_ran and next are kept.
    #[tokio::test]
    async fn due_gives_one_tick_and_records_last_and_next() {
        let hub = FakeHub::new();
        let mut backend = hub.backend();
        let mut engine = SchedulerEngine::new("hub-1:1", vec![desired("watch", 300, 120, 60)]);

        // Startup at t=100: registers watch with next=300, no tick yet.
        let s = engine.step(&mut backend, 100).await.unwrap();
        assert_eq!(s.ticks_published, 0);
        assert_eq!(s.next_wakeup, Some(300));
        assert!(hub.events().is_empty());

        // Still before due at t=299: no tick.
        let s = engine.step(&mut backend, 299).await.unwrap();
        assert_eq!(s.ticks_published, 0);

        // At t=300: publishes exactly one tick naming `watch`, with not_after=360.
        let s = engine.step(&mut backend, 300).await.unwrap();
        assert_eq!(s.ticks_published, 1);
        assert_eq!(s.next_wakeup, Some(600));
        let events = hub.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::Tick);
        assert_eq!(events[0].by, "scheduler");
        let tick = events[0].tick.as_ref().unwrap();
        assert_eq!(tick.schedule, "watch");
        assert_eq!(tick.seq, 1);
        assert_eq!(tick.due, secs_to_stamp(300));
        assert_eq!(tick.not_after, secs_to_stamp(360));
        assert!(!tick.manual);

        let st = hub.state("watch").unwrap();
        assert_eq!(st.last_ran, Some(300));
        assert_eq!(st.next, Some(600));
        assert_eq!(st.pending_tick, None);
    }

    /// Acceptance 2 (PC-10 Restart): hub/scheduler restart at every boundary loses none
    /// and doubles none.
    #[tokio::test]
    async fn restart_at_every_boundary_loses_none_and_doubles_none() {
        let hub = FakeHub::new();
        let cfg = vec![desired("watch", 300, 120, 60)];

        // Instance 1 registers watch at t=100, then stops cleanly before due.
        {
            let mut b1 = hub.backend();
            let mut e1 = SchedulerEngine::new("hub-1:1", cfg.clone());
            e1.step(&mut b1, 100).await.unwrap();
        }

        // Instance 2 starts at t=300, writes pending_tick, then crashes BEFORE publish.
        {
            hub.inner.lock().unwrap().fail_next_publish = true;
            let mut b2 = hub.backend();
            let mut e2 = SchedulerEngine::new("hub-1:2", cfg.clone());
            assert!(e2.step(&mut b2, 300).await.is_err());
            assert!(hub.events().is_empty(), "publish had failed");
            assert!(
                hub.state("watch").unwrap().pending_tick.is_some(),
                "pending tick persisted before publish"
            );
        }

        // Instance 3 restarts at t=305: recovers pending_tick, publishes it, then crashes
        // AFTER publish and BEFORE clearing pending_tick!
        {
            hub.inner.lock().unwrap().fail_put_after_publish = true;
            let mut b3 = hub.backend();
            let mut e3 = SchedulerEngine::new("hub-1:3", cfg.clone());
            assert!(e3.step(&mut b3, 305).await.is_err());
            assert_eq!(hub.events().len(), 1, "tick was published on recovery");
            assert!(
                hub.state("watch").unwrap().pending_tick.is_some(),
                "pending tick still set after crash"
            );
        }

        // Instance 4 restarts at t=310: republishes the exact same id (deduped by
        // JetStream!), clears pending_tick, and produces NO second event.
        {
            let mut b4 = hub.backend();
            let mut e4 = SchedulerEngine::new("hub-1:4", cfg.clone());
            e4.step(&mut b4, 310).await.unwrap();
            assert_eq!(hub.events().len(), 1, "no duplicate tick after restart");
            assert_eq!(hub.state("watch").unwrap().pending_tick, None);
            assert_eq!(hub.state("watch").unwrap().next, Some(600));
            // Subsequent step before t=600 stays quiet.
            let s = e4.step(&mut b4, 599).await.unwrap();
            assert_eq!(s.ticks_published, 0);
            assert_eq!(hub.events().len(), 1);
        }
    }

    /// Acceptance 3: missed by more than the grace is skipped and counted; within grace
    /// gives at most one catch-up tick.
    #[tokio::test]
    async fn grace_and_catch_up_skip_past_grace_and_emit_at_most_one_within_grace() {
        let hub = FakeHub::new();
        let cfg = vec![
            desired("digest", 300, 60, 120),
            desired("report", 300, 120, 120),
        ];
        let mut backend = hub.backend();
        let mut engine = SchedulerEngine::new("hub-1:1", cfg);

        // Register at t=100 (both next=300), fire cleanly at t=300 (both next=600).
        engine.step(&mut backend, 100).await.unwrap();
        engine.step(&mut backend, 300).await.unwrap();
        assert_eq!(hub.events().len(), 2);

        // Outage until t=990: slots 600 and 900 were due (newest=900, lateness=90s).
        // - `digest` has grace=60 (< 90): BOTH slots skipped and counted (misses=2),
        //   last_ran stays 300, no tick published.
        // - `report` has grace=120 (>= 90): AT MOST ONE catch-up tick (for due=900),
        //   slot 600 counted as missed (misses=1).
        let s = engine.step(&mut backend, 990).await.unwrap();
        assert_eq!(s.ticks_published, 1);
        assert_eq!(s.missed_slots, 3);

        let digest = hub.state("digest").unwrap();
        assert_eq!(digest.misses, 2);
        assert_eq!(digest.last_ran, Some(300));
        assert_eq!(digest.next, Some(1200));

        let report = hub.state("report").unwrap();
        assert_eq!(report.misses, 1);
        assert_eq!(report.last_ran, Some(990));
        assert_eq!(report.last_due, Some(900));
        assert_eq!(report.next, Some(1200));

        let events = hub.events();
        assert_eq!(events.len(), 3);
        let catchup = events[2].tick.as_ref().unwrap();
        assert_eq!(catchup.schedule, "report");
        assert_eq!(catchup.due, secs_to_stamp(900));
        assert_eq!(catchup.not_after, secs_to_stamp(1110));
        assert!(!catchup.manual);
    }

    /// Acceptance 4: a trigger gives a tick marked manual, does not shift next, and
    /// survives restart without doubling.
    #[tokio::test]
    async fn manual_trigger_gives_manual_tick_and_survives_restart() {
        let hub = FakeHub::new();
        let cfg = vec![desired("watch", 300, 60, 120)];

        {
            let mut b1 = hub.backend();
            let mut e1 = SchedulerEngine::new("hub-1:1", cfg.clone());
            e1.step(&mut b1, 100).await.unwrap();

            hub.put_trigger(
                "watch",
                TriggerRequest {
                    id: "trig-1".into(),
                    by: "owner".into(),
                    at: secs_to_stamp(150),
                },
            );
            let s = e1.step(&mut b1, 150).await.unwrap();
            assert_eq!(s.manual_ticks_published, 1);
            assert_eq!(s.ticks_published, 0);
        }

        let events = hub.events();
        assert_eq!(events.len(), 1);
        let tick = events[0].tick.as_ref().unwrap();
        assert_eq!(tick.schedule, "watch");
        assert!(tick.manual);
        assert_eq!(tick.due, secs_to_stamp(150));
        assert_eq!(tick.not_after, secs_to_stamp(270));
        assert_eq!(hub.state("watch").unwrap().next, Some(300));

        // Restart with the same trigger still in HGL_STATE: must NOT double-fire.
        {
            let mut b2 = hub.backend();
            let mut e2 = SchedulerEngine::new("hub-1:2", cfg);
            let s = e2.step(&mut b2, 160).await.unwrap();
            assert_eq!(s.manual_ticks_published, 0);
            assert_eq!(hub.events().len(), 1);
        }
    }

    /// Dynamic add/remove and watcher visibility (`last_ran`, `next`, heartbeat).
    #[tokio::test]
    async fn dynamic_schedules_and_watcher_visibility_of_missed_schedule() {
        let hub = FakeHub::new();
        let cfg = vec![desired("watch", 300, 60, 60)];
        let mut backend = hub.backend();
        let mut engine = SchedulerEngine::new("hub-1:1", cfg);

        engine.step(&mut backend, 100).await.unwrap();
        assert!(hub.state("watch").is_some());

        // Add dynamic schedule `custom` and attempt to shadow config schedule `watch`.
        hub.add_dynamic(ScheduleDef {
            name: TimerName::new("custom").unwrap(),
            spec: ScheduleSpec {
                schedule: Schedule::Every {
                    period: 60,
                    offset: 0,
                },
                not_after: 30,
                grace: 30,
            },
            by: "controller".into(),
            at: secs_to_stamp(110),
        });
        hub.add_dynamic(ScheduleDef {
            name: TimerName::new("watch").unwrap(),
            spec: ScheduleSpec {
                schedule: Schedule::Every {
                    period: 60,
                    offset: 0,
                },
                not_after: 30,
                grace: 30,
            },
            by: "controller".into(),
            at: secs_to_stamp(110),
        });

        engine.step(&mut backend, 110).await.unwrap();
        assert_eq!(
            hub.state("watch").unwrap().source,
            ScheduleSource::Config,
            "config schedule cannot be shadowed by dynamic def"
        );
        let custom = hub.state("custom").unwrap();
        assert_eq!(custom.source, ScheduleSource::Dynamic);
        assert_eq!(custom.next, Some(120));
        assert_eq!(custom.last_ran, None);

        // If scheduler stops before t=120, at t=125 the watcher reads `st.custom` and sees
        // `last_ran == None` and `next == Some(120)` -> `is_overdue(125) == true`.
        assert!(custom.is_overdue(125));
        assert_eq!(hub.hb().unwrap().schedules, 2);

        // Removing dynamic schedule deletes its state on next reconcile.
        hub.remove_dynamic("custom");
        engine.step(&mut backend, 115).await.unwrap();
        assert!(hub.state("custom").is_none());
    }

    /// Finding 1 (P2): removing and recreating a schedule under the same name allocates a
    /// strictly higher generation so new ticks never collide with earlier event ids within
    /// JetStream's 24h dedup window.
    #[tokio::test]
    async fn remove_and_readd_allocates_fresh_generation_and_publishes_distinct_ticks() {
        let hub = FakeHub::new();
        let mut backend = hub.backend();
        let mut engine = SchedulerEngine::new("hub-1:1", Vec::new());

        let make_def = |at: Secs| ScheduleDef {
            name: TimerName::new("watch").unwrap(),
            spec: ScheduleSpec {
                schedule: Schedule::Every {
                    period: 60,
                    offset: 0,
                },
                not_after: 60,
                grace: 60,
            },
            by: "owner".into(),
            at: secs_to_stamp(at),
        };

        // First registration ticks at t=60 (seq=1, generation=g1).
        hub.add_dynamic(make_def(10));
        engine.step(&mut backend, 10).await.unwrap();
        let g1 = hub.state("watch").unwrap().generation;
        let s = engine.step(&mut backend, 60).await.unwrap();
        assert_eq!(s.ticks_published, 1);
        assert_eq!(hub.events().len(), 1);
        let id1 = hub.events()[0].id.clone();

        // Remove and immediately recreate under the same name (even at the same second!).
        hub.remove_dynamic("watch");
        engine.step(&mut backend, 70).await.unwrap();
        assert!(hub.state("watch").is_none());

        hub.add_dynamic(make_def(70));
        engine.step(&mut backend, 70).await.unwrap();
        let g2 = hub.state("watch").unwrap().generation;
        assert!(
            g2 > g1,
            "recreated schedule must advance generation: g1={g1}, g2={g2}"
        );

        // Next due at t=120 has seq=1 again, but distinct gen -> NOT deduplicated!
        let s = engine.step(&mut backend, 120).await.unwrap();
        assert_eq!(s.ticks_published, 1);
        let events = hub.events();
        assert_eq!(
            events.len(),
            2,
            "recreated schedule's tick must not be dropped by dedup"
        );
        assert_eq!(events[1].tick.as_ref().unwrap().seq, 1);
        assert_ne!(id1, events[1].id);
    }

    /// Finding 1 (P2): a malformed dynamic definition in `HGL_STATE/schedule.def.<name>`
    /// does not delete the existing `st.<name>` or reset its generation/seq.
    #[tokio::test]
    async fn malformed_dynamic_def_preserves_state_and_generation_until_repaired() {
        let hub = FakeHub::new();
        let mut backend = hub.backend();
        let mut engine = SchedulerEngine::new("hub-1:1", Vec::new());

        let def = ScheduleDef {
            name: TimerName::new("watch").unwrap(),
            spec: ScheduleSpec {
                schedule: Schedule::Every {
                    period: 60,
                    offset: 0,
                },
                not_after: 60,
                grace: 60,
            },
            by: "owner".into(),
            at: secs_to_stamp(10),
        };
        hub.add_dynamic(def.clone());
        engine.step(&mut backend, 10).await.unwrap();
        engine.step(&mut backend, 60).await.unwrap();
        let st_before = hub.state("watch").unwrap();
        assert_eq!(st_before.seq, 1);
        assert_eq!(hub.events().len(), 1);

        // Corrupt `schedule.def.watch`: scheduler must keep `st.watch` instead of deleting it.
        hub.set_malformed_dynamic("watch");
        engine.step(&mut backend, 70).await.unwrap();
        let st_during = hub
            .state("watch")
            .expect("existing state preserved on malformed def");
        assert_eq!(st_during.generation, st_before.generation);
        assert_eq!(st_during.seq, 1);

        // Repair `schedule.def.watch`: continues seamlessly at seq=2 under the same generation.
        hub.add_dynamic(def);
        let s = engine.step(&mut backend, 120).await.unwrap();
        assert_eq!(s.ticks_published, 1);
        let st_after = hub.state("watch").unwrap();
        assert_eq!(st_after.generation, st_before.generation);
        assert_eq!(st_after.seq, 2);
        assert_eq!(hub.events().len(), 2);
    }

    /// Finding 1 (P2): an unexpected broker duplicate receipt on a freshly allocated tick
    /// surfaces as an error instead of silently clearing `pending_tick` and reporting success,
    /// while crash-recovery retries of an already-persisted `pending_tick` still deduplicate.
    #[tokio::test]
    async fn unexpected_duplicate_on_fresh_publish_returns_error() {
        let hub = FakeHub::new();
        let mut backend = hub.backend();
        let mut engine = SchedulerEngine::new("hub-1:1", vec![desired("watch", 300, 120, 60)]);

        engine.step(&mut backend, 100).await.unwrap();
        let st = hub.state("watch").unwrap();
        let colliding_id = tick_event_id(&st.name, backend.timers_identity(), st.generation, 1);
        hub.inner.lock().unwrap().seen_ids.insert(colliding_id);

        let err = engine.step(&mut backend, 300).await.unwrap_err();
        assert!(
            err.to_string().contains("unexpectedly deduplicated"),
            "unexpected error: {err}"
        );
        assert!(
            hub.state("watch").unwrap().pending_tick.is_some(),
            "pending_tick must not be silently cleared on unexpected fresh duplicate"
        );
        assert!(hub.events().is_empty());
    }

    /// Finding 2 (P3): a lingering trigger request left behind across schedule remove/re-add
    /// (both short-term and day-old) does not fire, and two concurrent triggers between
    /// steps coalesce via last-writer-wins on the single trigger key.
    #[tokio::test]
    async fn stale_trigger_after_recreate_is_ignored_and_concurrent_triggers_coalesce() {
        let hub = FakeHub::new();
        let mut backend = hub.backend();
        let mut engine = SchedulerEngine::new("hub-1:1", Vec::new());

        let make_def = |at: Secs| ScheduleDef {
            name: TimerName::new("watch").unwrap(),
            spec: ScheduleSpec {
                schedule: Schedule::Every {
                    period: 3600,
                    offset: 0,
                },
                not_after: 60,
                grace: 60,
            },
            by: "owner".into(),
            at: secs_to_stamp(at),
        };

        // Add at t=100, queue a trigger at t=150, then remove at t=200 leaving the trigger key behind.
        hub.add_dynamic(make_def(100));
        engine.step(&mut backend, 100).await.unwrap();
        hub.put_trigger(
            "watch",
            TriggerRequest {
                id: "trig-old".into(),
                by: "owner".into(),
                at: secs_to_stamp(150),
            },
        );
        hub.remove_dynamic("watch");
        engine.step(&mut backend, 200).await.unwrap();
        assert!(hub.state("watch").is_none());

        // Recreate 50s later (within TRIGGER_MAX_AGE) -> old trigger still predates created_at!
        hub.add_dynamic(make_def(250));
        let s = engine.step(&mut backend, 250).await.unwrap();
        assert_eq!(s.manual_ticks_published, 0);
        assert!(hub.events().is_empty());

        // Recreate a full day later -> old trigger is also past TRIGGER_MAX_AGE!
        hub.remove_dynamic("watch");
        engine.step(&mut backend, 300).await.unwrap();
        hub.add_dynamic(make_def(86_500));
        let s = engine.step(&mut backend, 86_500).await.unwrap();
        assert_eq!(s.manual_ticks_published, 0);
        assert!(hub.events().is_empty());

        // Two triggers written between steps overwrite the single slot (last-writer-wins).
        hub.put_trigger(
            "watch",
            TriggerRequest {
                id: "trig-first".into(),
                by: "owner".into(),
                at: secs_to_stamp(86_510),
            },
        );
        hub.put_trigger(
            "watch",
            TriggerRequest {
                id: "trig-second".into(),
                by: "controller".into(),
                at: secs_to_stamp(86_511),
            },
        );
        let s = engine.step(&mut backend, 86_512).await.unwrap();
        assert_eq!(s.manual_ticks_published, 1);
        assert_eq!(hub.events().len(), 1);
        assert_eq!(
            hub.state("watch").unwrap().last_trigger_id.as_deref(),
            Some("trig-second")
        );
    }
}
