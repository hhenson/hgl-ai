//! Deterministic ticks-only scheduler engine (moved from v2
//! `crates/bus/src/scheduler.rs` at `96f595fd`).
//!
//! Separated into a backend trait ([`SchedulerBackend`]) and deterministic step engine
//! ([`SchedulerEngine`]) so every restart, grace/catch-up, manual-trigger and watcher
//! visibility case is verified under scripted time in the unit tier without wall clocks
//! or real hubs, and against a real NATS JetStream hub in the integration tier.

use std::collections::BTreeMap;
use std::sync::Arc;

use hgl_ai_kit::{Hub, SendReceipt};

use crate::engine::{
    DesiredSchedule, DueOutcome, PendingTick, ScheduleState, TickSource, allocate_tick, build_hb,
    next_wakeup, reconcile_schedule, step_accepted_trigger, step_due_with_cap, step_manual_trigger,
};
use crate::rules::{ScheduleDefsSnapshot, SchedulerSettings, desired_from_def};
use crate::schedule::Secs;
use crate::schema;
use crate::store::{
    QueuedTrigger, Result, StoreError, TimerStore, delete_trigger_if_same, list_triggers,
    manual_outcome, read_rules_schedules, record_manual_outcome, record_trigger_group,
    trigger_group_taken,
};
use crate::wire::{Attribution, Created, Hb, TimerName, TriggerRequest};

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
    /// Monotonically increasing per-registration generation so removing and recreating
    /// a schedule under the same name never collides with prior tick event ids.
    fn next_generation(&self) -> u64;
    async fn list_states(&mut self) -> Result<Vec<ScheduleState>>;
    async fn put_state(&mut self, state: &ScheduleState) -> Result<()>;
    async fn delete_state(&mut self, name: &TimerName) -> Result<()>;
    async fn put_hb(&mut self, hb: &Hb) -> Result<()>;
    async fn list_schedules(&mut self) -> Result<ScheduleDefsSnapshot>;
    async fn list_triggers(&mut self) -> Result<Vec<(TimerName, QueuedTrigger)>>;
    async fn clear_trigger(&mut self, _name: &TimerName, _id: &str) -> Result<()> {
        Ok(())
    }
    async fn group_taken(&mut self, _state: &ScheduleState, _req: &TriggerRequest) -> Result<bool> {
        Ok(false)
    }
    async fn record_group(&mut self, _state: &ScheduleState, _req: &TriggerRequest) -> Result<()> {
        Ok(())
    }
    async fn publish_tick(
        &mut self,
        schedule: &TimerName,
        tick: &PendingTick,
    ) -> Result<SendReceipt>;
    async fn refresh_lease(&mut self) -> Result<()>;
}

/// Live hub backend backed by a fenced [`TimerStore`] and [`Hub`].
pub struct HubSchedulerBackend {
    hub: Arc<dyn Hub>,
    store: TimerStore,
}

impl HubSchedulerBackend {
    pub fn new(hub: Arc<dyn Hub>, store: TimerStore) -> Self {
        Self { hub, store }
    }

    pub fn into_store(self) -> TimerStore {
        self.store
    }

    pub fn store(&self) -> &TimerStore {
        &self.store
    }

    pub fn hub(&self) -> &Arc<dyn Hub> {
        &self.hub
    }

    /// Only the named registration. Leave other timers, requests and the service
    /// heartbeat alone, even when they are overdue.
    async fn tick_named(
        &mut self,
        name: &TimerName,
        now: Secs,
        audit: Attribution,
    ) -> Result<SendReceipt> {
        let def = self
            .list_schedules()
            .await?
            .valid
            .into_iter()
            .find(|def| def.name == *name)
            .ok_or_else(|| StoreError::Invalid(format!("no such schedule `{name}`")))?;
        let mut existing = self.store.state(name);
        // A repeat must not flush an unrelated pending tick. If only our own
        // final state write failed, finish it without another publish.
        if let Some(receipt) = manual_outcome(self.hub.as_ref(), &audit.manual_id).await? {
            if let Some(st) = &mut existing
                && st.pending_tick.as_ref().is_some_and(|p| p.id == receipt.id)
            {
                st.pending_tick = None;
                self.put_state(st).await?;
            }
            return Ok(receipt);
        }
        if let Some(st) = &mut existing
            && let Some(tick) = st.pending_tick.take()
        {
            // Finish the original commit with its own attribution and id.
            let receipt = self.publish_tick(name, &tick).await?;
            self.put_state(st).await?;
            if tick.operator.as_ref() == Some(&audit) {
                return Ok(receipt);
            }
        }
        let want = desired_from_def(&def);
        let (mut st, _) = reconcile_schedule(existing, &want, self.next_generation(), now);
        let tick = allocate_tick(
            &mut st,
            self.timers_identity(),
            now,
            TickSource::Operator(audit),
        );
        publish_allocated(self, &mut st, &tick).await
    }
}

/// Take one turn as generator. A live service or another operator keeps its lease.
pub(crate) async fn tick_once(
    hub: Arc<dyn Hub>,
    name: &TimerName,
    now: Secs,
    audit: Attribution,
) -> Result<SendReceipt> {
    let store = TimerStore::try_acquire(hub.clone(), &crate::default_instance()).await?;
    let mut backend = HubSchedulerBackend::new(hub, store);
    let result = backend.tick_named(name, now, audit).await;
    let release = backend.into_store().release().await;
    let tick = result?;
    release?;
    Ok(tick)
}

/// Commit before publishing so recovery reuses the same id and body.
async fn publish_allocated<B: SchedulerBackend>(
    backend: &mut B,
    st: &mut ScheduleState,
    tick: &PendingTick,
) -> Result<SendReceipt> {
    backend.put_state(st).await?;
    let receipt = backend.publish_tick(&st.name, tick).await?;
    if receipt.duplicate {
        return Err(StoreError::Invalid(format!(
            "fresh tick {} unexpectedly deduplicated by broker",
            tick.id
        )));
    }
    st.pending_tick = None;
    backend.put_state(st).await?;
    Ok(receipt)
}

impl SchedulerBackend for HubSchedulerBackend {
    fn timers_identity(&self) -> Created {
        self.store.timers_identity()
    }

    fn lease_generation(&self) -> u64 {
        self.store.generation()
    }

    fn next_generation(&self) -> u64 {
        self.store.next_generation()
    }

    async fn list_states(&mut self) -> Result<Vec<ScheduleState>> {
        Ok(self.store.states())
    }

    async fn put_state(&mut self, state: &ScheduleState) -> Result<()> {
        self.store.put_state(state).await?;
        Ok(())
    }

    async fn delete_state(&mut self, name: &TimerName) -> Result<()> {
        self.store.delete_state(name).await?;
        Ok(())
    }

    async fn put_hb(&mut self, hb: &Hb) -> Result<()> {
        self.store.put_hb(hb).await?;
        Ok(())
    }

    async fn list_schedules(&mut self) -> Result<ScheduleDefsSnapshot> {
        read_rules_schedules(self.hub.as_ref()).await
    }

    async fn list_triggers(&mut self) -> Result<Vec<(TimerName, QueuedTrigger)>> {
        Ok(list_triggers(self.hub.as_ref()).await?)
    }

    async fn clear_trigger(&mut self, name: &TimerName, id: &str) -> Result<()> {
        Ok(delete_trigger_if_same(self.hub.as_ref(), name, id).await?)
    }

    async fn group_taken(&mut self, state: &ScheduleState, req: &TriggerRequest) -> Result<bool> {
        Ok(trigger_group_taken(self.hub.as_ref(), state, req).await?)
    }

    async fn record_group(&mut self, state: &ScheduleState, req: &TriggerRequest) -> Result<()> {
        Ok(record_trigger_group(self.hub.as_ref(), state, req).await?)
    }

    async fn publish_tick(
        &mut self,
        schedule: &TimerName,
        tick: &PendingTick,
    ) -> Result<SendReceipt> {
        let draft = tick.to_draft(schedule);
        if !schema::accepts("evt.scheduler.tick.v1", &draft.body) {
            return Err(StoreError::Invalid(format!(
                "tick {} failed evt.scheduler.tick.v1 schema",
                tick.id
            )));
        }
        // A recovering service can also finish an interrupted operator call.
        // Record the receipt before the fenced write clears pending_tick.
        if let Some(audit) = &tick.operator {
            if let Some(receipt) = manual_outcome(self.hub.as_ref(), &audit.manual_id).await? {
                return Ok(receipt);
            }
            let receipt = self.hub.publish(draft).await?;
            record_manual_outcome(self.hub.as_ref(), &audit.manual_id, &receipt).await?;
            return Ok(receipt);
        }
        Ok(self.hub.publish(draft).await?)
    }

    async fn refresh_lease(&mut self) -> Result<()> {
        self.store.refresh().await
    }
}

/// Deterministic ticks-only scheduler engine.
pub struct SchedulerEngine {
    instance: String,
    last_hb_at: Option<Secs>,
    last_hb_schedules: Option<u64>,
    last_refresh_at: Option<Secs>,
    pub(crate) settings: SchedulerSettings,
}

impl SchedulerEngine {
    pub fn new(instance: impl Into<String>) -> Self {
        Self {
            instance: instance.into(),
            last_hb_at: None,
            last_hb_schedules: None,
            last_refresh_at: None,
            settings: SchedulerSettings::default(),
        }
    }

    /// Next instant at which lease refresh or heartbeat will be due.
    pub fn next_maintenance_at(&self, now: Secs) -> Secs {
        let refresh_at = self
            .last_refresh_at
            .map_or(now + i64::from(self.settings.lease_refresh_every), |t| {
                t + i64::from(self.settings.lease_refresh_every)
            });
        let hb_at = self
            .last_hb_at
            .map_or(now + i64::from(self.settings.hb_every), |t| {
                t + i64::from(self.settings.hb_every)
            });
        refresh_at.min(hb_at)
    }

    /// Run one full scheduler pass at instant `now`:
    /// 1. Refresh lease if due.
    /// 2. Flush any `pending_tick` persisted before a prior crash/restart.
    /// 3. Reconcile schedules from `doc.rules.rules` against stored states.
    /// 4. Evaluate due schedules (catch-up at most one within grace, count misses).
    /// 5. Evaluate manual trigger requests.
    /// 6. Update `doc.scheduler.heartbeat` if due.
    pub async fn step<B: SchedulerBackend>(
        &mut self,
        backend: &mut B,
        now: Secs,
    ) -> Result<StepSummary> {
        self.step_inner(backend, now, None).await
    }

    pub(crate) async fn refresh_if_due<B: SchedulerBackend>(
        &mut self,
        backend: &mut B,
        now: Secs,
    ) -> Result<()> {
        if self
            .last_refresh_at
            .is_some_and(|t| now - t >= i64::from(self.settings.lease_refresh_every))
        {
            backend.refresh_lease().await?;
            self.last_refresh_at = Some(now);
        } else if self.last_refresh_at.is_none() {
            self.last_refresh_at = Some(now);
        }

        Ok(())
    }

    pub(crate) async fn step_with_schedules<B: SchedulerBackend>(
        &mut self,
        backend: &mut B,
        now: Secs,
        schedules: Result<ScheduleDefsSnapshot>,
    ) -> Result<StepSummary> {
        self.step_inner(backend, now, Some(schedules)).await
    }

    async fn step_inner<B: SchedulerBackend>(
        &mut self,
        backend: &mut B,
        now: Secs,
        schedules: Option<Result<ScheduleDefsSnapshot>>,
    ) -> Result<StepSummary> {
        self.refresh_if_due(backend, now).await?;
        let mut summary = StepSummary::default();
        let created = backend.timers_identity();
        let existing_list = backend.list_states().await?;
        let mut states: BTreeMap<TimerName, ScheduleState> = existing_list
            .into_iter()
            .map(|st| (st.name.clone(), st))
            .collect();

        // 1. Recover any pending_tick persisted before a crash/restart.
        let pending_names: Vec<TimerName> = states
            .iter()
            .filter(|(_, st)| st.pending_tick.is_some())
            .map(|(n, _)| n.clone())
            .collect();
        for name in pending_names {
            if let Some(st) = states.get_mut(&name)
                && let Some(pending) = st.pending_tick.clone()
            {
                backend.publish_tick(&st.name, &pending).await?;
                st.pending_tick = None;
                backend.put_state(st).await?;
                if pending.manual {
                    summary.manual_ticks_published += 1;
                } else {
                    summary.ticks_published += 1;
                }
            }
        }

        // 2. Reconcile schedules from `doc.rules.rules`.
        let rules_defs = match schedules {
            Some(schedules) => schedules?,
            None => backend.list_schedules().await?,
        };
        let mut desired: BTreeMap<TimerName, DesiredSchedule> = BTreeMap::new();
        for def in rules_defs.valid {
            let d = desired_from_def(&def);
            desired.insert(d.name.clone(), d);
        }

        // Remove schedules that are no longer desired; preserve any schedule whose row is
        // still present in `doc.rules.schedules` but currently malformed so a bad write
        // cannot delete its state or reset its sequence.
        let stale: Vec<TimerName> = states
            .keys()
            .filter(|name| !desired.contains_key(*name) && !rules_defs.malformed.contains(*name))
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
            match step_due_with_cap(st, created, now, self.settings.slot_cap) {
                DueOutcome::Idle => {}
                DueOutcome::Skipped { missed } => {
                    backend.put_state(st).await?;
                    summary.missed_slots += missed;
                }
                DueOutcome::TickAllocated { tick, missed } => {
                    publish_allocated(backend, st, &tick).await?;
                    summary.ticks_published += 1;
                    summary.missed_slots += missed;
                }
            }
        }

        // 4. Evaluate manual triggers.
        for (name, entry) in backend.list_triggers().await? {
            let req = entry.request;
            let Some(st) = states.get_mut(&name) else {
                backend.clear_trigger(&name, &req.id).await?;
                continue;
            };
            let registration = entry.registration.filter(|generation| *generation != 0);
            if registration.is_some_and(|generation| generation != st.generation)
                || backend.group_taken(st, &req).await?
            {
                backend.clear_trigger(&name, &req.id).await?;
                continue;
            }
            let tick = if registration.is_some() {
                step_accepted_trigger(st, &req, created, now)
            } else {
                step_manual_trigger(st, &req, created, now)
            };
            if let Some(tick) = tick {
                backend.put_state(st).await?;
                let receipt = backend.publish_tick(&st.name, &tick).await?;
                if receipt.duplicate {
                    return Err(StoreError::Invalid(format!(
                        "fresh manual tick {} unexpectedly deduplicated by broker",
                        tick.id
                    )));
                }
                st.pending_tick = None;
                backend.put_state(st).await?;
                summary.manual_ticks_published += 1;
            }
            if st.took_trigger(&req.id) {
                backend.record_group(st, &req).await?;
            }
            backend.clear_trigger(&name, &req.id).await?;
        }

        // 5. Heartbeat when due, on first step, or whenever schedule count changes.
        let state_slice: Vec<ScheduleState> = states.values().cloned().collect();
        let count = state_slice.len() as u64;
        if self
            .last_hb_at
            .is_none_or(|t| now - t >= i64::from(self.settings.hb_every))
            || self.last_hb_schedules != Some(count)
        {
            let hb = build_hb(
                &self.instance,
                backend.lease_generation(),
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    use hgl_ai_kit::{HubError, Place};

    use super::*;
    use crate::schedule::Schedule;
    use crate::wire::{
        ScheduleDef, ScheduleSource, ScheduleSpec, TickEvent, secs_to_stamp, tick_event_id,
    };

    #[derive(Debug, Clone)]
    struct PublishedTick {
        id: String,
        body: TickEvent,
    }

    /// Shared in-memory hub for scripted-time unit tests: survives scheduler restarts
    /// and deduplicates `evt.scheduler.tick` by `id` just like NATS JetStream.
    #[derive(Default, Clone)]
    struct FakeHub {
        inner: Arc<Mutex<FakeHubInner>>,
    }

    #[derive(Default)]
    struct FakeHubInner {
        created: Created,
        lease_gen: u64,
        timers_seq: u64,
        states: BTreeMap<TimerName, ScheduleState>,
        hb: Option<Hb>,
        rules_defs: BTreeMap<TimerName, ScheduleDef>,
        malformed_defs: BTreeSet<TimerName>,
        triggers: BTreeMap<TimerName, TriggerRequest>,
        events: Vec<PublishedTick>,
        seen_ids: BTreeSet<String>,
        publish_attempts: u64,
        fail_next_publish: bool,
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

        fn events(&self) -> Vec<PublishedTick> {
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

        fn add_schedule(&self, def: ScheduleDef) {
            let mut g = self.inner.lock().unwrap();
            g.malformed_defs.remove(&def.name);
            g.rules_defs.insert(def.name.clone(), def);
        }

        fn set_malformed(&self, name: &str) {
            let key = TimerName::new(name).unwrap();
            let mut g = self.inner.lock().unwrap();
            g.rules_defs.remove(&key);
            g.malformed_defs.insert(key);
        }

        fn remove_schedule(&self, name: &str) {
            let key = TimerName::new(name).unwrap();
            let mut g = self.inner.lock().unwrap();
            g.rules_defs.remove(&key);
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
                return Err(StoreError::Hub(HubError::Unreachable {
                    url: "fake".into(),
                    reason: "simulated crash after publish".into(),
                }));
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

        async fn list_schedules(&mut self) -> Result<ScheduleDefsSnapshot> {
            let g = self.hub.inner.lock().unwrap();
            Ok(ScheduleDefsSnapshot {
                valid: g.rules_defs.values().cloned().collect(),
                malformed: g.malformed_defs.clone(),
            })
        }

        async fn list_triggers(&mut self) -> Result<Vec<(TimerName, QueuedTrigger)>> {
            Ok(self
                .hub
                .inner
                .lock()
                .unwrap()
                .triggers
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        QueuedTrigger {
                            request: v.clone(),
                            registration: None,
                        },
                    )
                })
                .collect())
        }

        async fn publish_tick(
            &mut self,
            schedule: &TimerName,
            tick: &PendingTick,
        ) -> Result<SendReceipt> {
            let body = tick.to_tick_event(schedule);
            assert!(schema::accepts(
                "evt.scheduler.tick.v1",
                &serde_json::to_value(&body).unwrap()
            ));
            let mut g = self.hub.inner.lock().unwrap();
            g.publish_attempts += 1;
            if g.fail_next_publish {
                g.fail_next_publish = false;
                return Err(StoreError::Hub(HubError::Unreachable {
                    url: "fake".into(),
                    reason: "simulated crash before publish".into(),
                }));
            }
            g.just_published = true;
            if g.seen_ids.insert(tick.id.clone()) {
                g.events.push(PublishedTick {
                    id: tick.id.clone(),
                    body,
                });
                Ok(SendReceipt {
                    id: tick.id.clone(),
                    place: Place::new("EVT", g.events.len() as u64),
                    duplicate: false,
                })
            } else {
                Ok(SendReceipt {
                    id: tick.id.clone(),
                    place: Place::new("EVT", g.events.len() as u64),
                    duplicate: true,
                })
            }
        }

        async fn refresh_lease(&mut self) -> Result<()> {
            Ok(())
        }
    }

    fn def(name: &str, period: Secs, grace: Secs, not_after: Secs, at: Secs) -> ScheduleDef {
        ScheduleDef {
            name: TimerName::new(name).unwrap(),
            spec: ScheduleSpec {
                schedule: Schedule::Every { period, offset: 0 },
                not_after,
                grace,
            },
            by: "owner".into(),
            at: secs_to_stamp(at),
        }
    }

    /// Acceptance 1: due gives one tick; last_ran and next are kept.
    #[tokio::test]
    async fn due_gives_one_tick_and_records_last_and_next() {
        let hub = FakeHub::new();
        hub.add_schedule(def("watch", 300, 120, 60, 100));
        let mut backend = hub.backend();
        let mut engine = SchedulerEngine::new("host-1:1");

        let s = engine.step(&mut backend, 100).await.unwrap();
        assert_eq!(s.ticks_published, 0);
        assert_eq!(s.next_wakeup, Some(300));
        assert!(hub.events().is_empty());

        let s = engine.step(&mut backend, 299).await.unwrap();
        assert_eq!(s.ticks_published, 0);

        let s = engine.step(&mut backend, 300).await.unwrap();
        assert_eq!(s.ticks_published, 1);
        assert_eq!(s.next_wakeup, Some(600));
        let events = hub.events();
        assert_eq!(events.len(), 1);
        let tick = &events[0].body;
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

    /// Acceptance 2: hub/scheduler restart at every boundary loses none and doubles none.
    #[tokio::test]
    async fn restart_at_every_boundary_loses_none_and_doubles_none() {
        let hub = FakeHub::new();
        hub.add_schedule(def("watch", 300, 120, 60, 100));

        // Instance 1 registers watch at t=100, then stops cleanly before due.
        {
            let mut b1 = hub.backend();
            let mut e1 = SchedulerEngine::new("host-1:1");
            e1.step(&mut b1, 100).await.unwrap();
        }

        // Instance 2 starts at t=300, writes pending_tick, then crashes BEFORE publish.
        {
            hub.inner.lock().unwrap().fail_next_publish = true;
            let mut b2 = hub.backend();
            let mut e2 = SchedulerEngine::new("host-1:2");
            assert!(e2.step(&mut b2, 300).await.is_err());
            assert!(hub.events().is_empty(), "publish had failed");
            assert!(
                hub.state("watch").unwrap().pending_tick.is_some(),
                "pending tick persisted before publish"
            );
        }

        // Instance 3 restarts at t=305: recovers pending_tick, publishes it, then crashes
        // AFTER publish and BEFORE clearing pending_tick.
        {
            hub.inner.lock().unwrap().fail_put_after_publish = true;
            let mut b3 = hub.backend();
            let mut e3 = SchedulerEngine::new("host-1:3");
            assert!(e3.step(&mut b3, 305).await.is_err());
            assert_eq!(hub.events().len(), 1, "tick was published on recovery");
            assert!(
                hub.state("watch").unwrap().pending_tick.is_some(),
                "pending tick still set after crash"
            );
        }

        // Instance 4 restarts at t=310: republishes the exact same id (deduped by
        // JetStream), clears pending_tick, and produces NO second event.
        {
            let mut b4 = hub.backend();
            let mut e4 = SchedulerEngine::new("host-1:4");
            let error = e4
                .step_with_schedules(
                    &mut b4,
                    310,
                    Err(StoreError::Invalid("rules unavailable".into())),
                )
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "rules unavailable");
            assert_eq!(hub.events().len(), 1, "no duplicate tick after restart");
            assert_eq!(hub.state("watch").unwrap().pending_tick, None);
            assert_eq!(hub.state("watch").unwrap().next, Some(600));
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
        hub.add_schedule(def("digest", 300, 60, 120, 100));
        hub.add_schedule(def("report", 300, 120, 120, 100));
        let mut backend = hub.backend();
        let mut engine = SchedulerEngine::new("host-1:1");

        engine.step(&mut backend, 100).await.unwrap();
        engine.step(&mut backend, 300).await.unwrap();
        assert_eq!(hub.events().len(), 2);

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
        let catchup = &events[2].body;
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
        hub.add_schedule(def("watch", 300, 60, 120, 100));

        {
            let mut b1 = hub.backend();
            let mut e1 = SchedulerEngine::new("host-1:1");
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
        let tick = &events[0].body;
        assert_eq!(tick.schedule, "watch");
        assert!(tick.manual);
        assert_eq!(tick.due, secs_to_stamp(150));
        assert_eq!(tick.not_after, secs_to_stamp(270));
        assert_eq!(hub.state("watch").unwrap().next, Some(300));

        // Restart with the same trigger still present: must NOT double-fire.
        {
            let mut b2 = hub.backend();
            let mut e2 = SchedulerEngine::new("host-1:2");
            let s = e2.step(&mut b2, 160).await.unwrap();
            assert_eq!(s.manual_ticks_published, 0);
            assert_eq!(hub.events().len(), 1);
        }
    }

    /// Dynamic add/remove via `doc.rules` and watcher visibility (`last_ran`, `next`, heartbeat).
    #[tokio::test]
    async fn dynamic_schedules_and_watcher_visibility_of_missed_schedule() {
        let hub = FakeHub::new();
        hub.add_schedule(def("watch", 300, 60, 60, 100));
        let mut backend = hub.backend();
        let mut engine = SchedulerEngine::new("host-1:1");

        engine.step(&mut backend, 100).await.unwrap();
        assert!(hub.state("watch").is_some());

        hub.add_schedule(def("custom", 60, 30, 30, 110));
        engine.step(&mut backend, 110).await.unwrap();
        let custom = hub.state("custom").unwrap();
        assert_eq!(custom.source, ScheduleSource::Rules);
        assert_eq!(custom.next, Some(120));
        assert_eq!(custom.last_ran, None);

        assert!(custom.is_overdue(125));
        assert_eq!(hub.hb().unwrap().schedules, 2);

        hub.remove_schedule("custom");
        engine.step(&mut backend, 115).await.unwrap();
        assert!(hub.state("custom").is_none());
        assert_eq!(hub.hb().unwrap().schedules, 1);
    }

    /// Removing and recreating a schedule under the same name allocates a strictly higher
    /// generation so new ticks never collide with earlier event ids within JetStream's
    /// dedup window.
    #[tokio::test]
    async fn remove_and_readd_allocates_fresh_generation_and_publishes_distinct_ticks() {
        let hub = FakeHub::new();
        let mut backend = hub.backend();
        let mut engine = SchedulerEngine::new("host-1:1");

        hub.add_schedule(def("watch", 60, 60, 60, 10));
        engine.step(&mut backend, 10).await.unwrap();
        let g1 = hub.state("watch").unwrap().generation;
        let s = engine.step(&mut backend, 60).await.unwrap();
        assert_eq!(s.ticks_published, 1);
        assert_eq!(hub.events().len(), 1);
        let id1 = hub.events()[0].id.clone();

        hub.remove_schedule("watch");
        engine.step(&mut backend, 70).await.unwrap();
        assert!(hub.state("watch").is_none());

        hub.add_schedule(def("watch", 60, 60, 60, 70));
        engine.step(&mut backend, 70).await.unwrap();
        let g2 = hub.state("watch").unwrap().generation;
        assert!(
            g2 > g1,
            "recreated schedule must advance generation: g1={g1}, g2={g2}"
        );

        let s = engine.step(&mut backend, 120).await.unwrap();
        assert_eq!(s.ticks_published, 1);
        let events = hub.events();
        assert_eq!(
            events.len(),
            2,
            "recreated schedule's tick must not be dropped by dedup"
        );
        assert_eq!(events[1].body.seq, 1);
        assert_ne!(id1, events[1].id);
    }

    /// A malformed schedule row in `doc.rules.schedules` does not delete the existing
    /// schedule state or reset its generation/seq.
    #[tokio::test]
    async fn malformed_dynamic_def_preserves_state_and_generation_until_repaired() {
        let hub = FakeHub::new();
        let mut backend = hub.backend();
        let mut engine = SchedulerEngine::new("host-1:1");

        let watch = def("watch", 60, 60, 60, 10);
        hub.add_schedule(watch.clone());
        engine.step(&mut backend, 10).await.unwrap();
        engine.step(&mut backend, 60).await.unwrap();
        let st_before = hub.state("watch").unwrap();
        assert_eq!(st_before.seq, 1);
        assert_eq!(hub.events().len(), 1);

        hub.set_malformed("watch");
        engine.step(&mut backend, 70).await.unwrap();
        let st_during = hub
            .state("watch")
            .expect("existing state preserved on malformed def");
        assert_eq!(st_during.generation, st_before.generation);
        assert_eq!(st_during.seq, 1);

        hub.add_schedule(watch);
        let s = engine.step(&mut backend, 120).await.unwrap();
        assert_eq!(s.ticks_published, 1);
        let st_after = hub.state("watch").unwrap();
        assert_eq!(st_after.generation, st_before.generation);
        assert_eq!(st_after.seq, 2);
        assert_eq!(hub.events().len(), 2);
    }

    /// An unexpected broker duplicate receipt on a freshly allocated tick surfaces as an
    /// error instead of silently clearing `pending_tick`.
    #[tokio::test]
    async fn unexpected_duplicate_on_fresh_publish_returns_error() {
        let hub = FakeHub::new();
        hub.add_schedule(def("watch", 300, 120, 60, 100));
        let mut backend = hub.backend();
        let mut engine = SchedulerEngine::new("host-1:1");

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

    /// A lingering trigger request left behind across schedule remove/re-add does not
    /// fire, and two concurrent triggers between steps coalesce via last-writer-wins.
    #[tokio::test]
    async fn stale_trigger_after_recreate_is_ignored_and_concurrent_triggers_coalesce() {
        let hub = FakeHub::new();
        let mut backend = hub.backend();
        let mut engine = SchedulerEngine::new("host-1:1");

        hub.add_schedule(def("watch", 3600, 60, 60, 100));
        engine.step(&mut backend, 100).await.unwrap();
        hub.put_trigger(
            "watch",
            TriggerRequest {
                id: "trig-old".into(),
                by: "owner".into(),
                at: secs_to_stamp(150),
            },
        );
        hub.remove_schedule("watch");
        engine.step(&mut backend, 200).await.unwrap();
        assert!(hub.state("watch").is_none());

        hub.add_schedule(def("watch", 3600, 60, 60, 250));
        let s = engine.step(&mut backend, 250).await.unwrap();
        assert_eq!(s.manual_ticks_published, 0);
        assert!(hub.events().is_empty());

        hub.remove_schedule("watch");
        engine.step(&mut backend, 300).await.unwrap();
        hub.add_schedule(def("watch", 3600, 60, 60, 86_500));
        let s = engine.step(&mut backend, 86_500).await.unwrap();
        assert_eq!(s.manual_ticks_published, 0);
        assert!(hub.events().is_empty());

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
