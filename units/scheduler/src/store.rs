//! Fenced scheduler store backed by the kit's lease (`doc.scheduler.lease`) and hub
//! documents (`doc.scheduler.schedule.<name>`, `doc.scheduler.heartbeat`,
//! `doc.scheduler.trigger.<name>`). Adapted from v2 `crates/bus/src/timers.rs` at
//! `96f595fd`.
//!
//! All schedule state mutations commit through [`hgl_ai_kit::lease::fenced_write`] on
//! `doc.scheduler.lease`, which enforces single-writer revision fencing against stale
//! holders. Committed schedule states are mirrored to `doc.scheduler.schedule.<name>`
//! for `hgl-ai schedule list`.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use chrono::Duration;
use hgl_ai_kit::{
    Clock, Hub, HubError, Lease, LeaseError, LockRecord, Revision, fenced_write, lock_acquire,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engine::ScheduleState;
use crate::rules::{ScheduleDefsSnapshot, snapshot_from_rules};
use crate::schema;
use crate::wire::{
    Created, HB_DOC, Hb, LEASE_DOC, LEASE_TTL, RULES_DOC, STATE_DOC_PREFIX, TRIGGER_DOC_PREFIX,
    TimerName, TriggerRequest, schedule_state_doc, schedule_trigger_doc,
};

/// Default poll interval while contending for `doc.scheduler.lease`.
pub const GENERATOR_POLL: Duration = Duration::seconds(1);

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Lease(#[from] LeaseError),
    #[error(transparent)]
    Hub(#[from] HubError),
    #[error("{0}")]
    Invalid(String),
}

impl StoreError {
    pub fn is_lease_lost(&self) -> bool {
        matches!(self, Self::Lease(LeaseError::LeaseLost { .. }))
    }

    pub fn is_held(&self) -> bool {
        matches!(self, Self::Lease(LeaseError::Held { .. }))
    }
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// Authoritative scheduler state kept inside `doc.scheduler.lease` under revision fencing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FencedVault {
    #[serde(default)]
    next_gen: u64,
    #[serde(default)]
    states: BTreeMap<TimerName, ScheduleState>,
}

/// Fenced writer handle for scheduler state, backed by `doc.scheduler.lease`.
///
/// Once any fenced write or refresh is refused (`LeaseLost`) or fails unanswered, the
/// handle stops (`is_stopped() == true`) and refuses every subsequent mutation without
/// touching the hub.
pub struct TimerStore {
    hub: Arc<dyn Hub>,
    lease: Lease,
    timers_identity: Created,
    vault: FencedVault,
    stopped: bool,
}

impl std::fmt::Debug for TimerStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TimerStore")
            .field("holder", &self.lease.record().holder)
            .field("generation", &self.lease.generation())
            .field("revision", &self.lease.revision())
            .field("timers_identity", &self.timers_identity)
            .field("stopped", &self.stopped)
            .finish()
    }
}

impl TimerStore {
    /// Try once to acquire `doc.scheduler.lease`. Fails with `StoreError::Lease(LeaseError::Held)`
    /// when another scheduler currently holds it.
    pub async fn try_acquire(hub: Arc<dyn Hub>, holder: &str) -> Result<Self> {
        let ttl = Duration::seconds(LEASE_TTL);
        let lease = lock_acquire(hub.clone(), LEASE_DOC, holder, ttl).await?;
        let stream = hub.stream_state(LEASE_DOC).await?;
        let timers_identity = time_to_nanos(stream.created);
        let has_vault_field = lease
            .value()
            .as_object()
            .is_some_and(|m| m.contains_key("states"));
        let mut vault: FencedVault = if lease.value().as_object().is_some_and(|m| m.is_empty()) {
            FencedVault::default()
        } else {
            serde_json::from_value(lease.value().clone())
                .map_err(|e| StoreError::Invalid(format!("decoding {LEASE_DOC}: {e}")))?
        };
        // If `doc.scheduler.lease` had no vault yet, adopt any existing per-schedule docs.
        if !has_vault_field && vault.states.is_empty() {
            for st in schedule_list(hub.as_ref()).await? {
                vault.next_gen = vault.next_gen.max(st.generation);
                vault.states.insert(st.name.clone(), st);
            }
        }
        Ok(Self {
            hub,
            lease,
            timers_identity,
            vault,
            stopped: false,
        })
    }

    /// Acquire `doc.scheduler.lease`, retrying up to `wait` while another holder owns it.
    pub async fn acquire_with_poll(
        hub: Arc<dyn Hub>,
        holder: &str,
        wait: Duration,
        poll: Duration,
    ) -> Result<Self> {
        let clock = hub.clock();
        let attempt = || Self::try_acquire(hub.clone(), holder);
        Self::retry_held(clock, wait, poll, attempt).await
    }

    async fn retry_held<T, F: Future<Output = Result<T>>>(
        clock: Arc<dyn Clock>,
        wait: Duration,
        poll: Duration,
        mut attempt: impl FnMut() -> F,
    ) -> Result<T> {
        let poll = if poll <= Duration::zero() {
            Duration::milliseconds(50)
        } else {
            poll
        };
        let deadline = clock.now() + wait;
        loop {
            match attempt().await {
                Ok(store) => return Ok(store),
                Err(e) if e.is_held() => {
                    let now = clock.now();
                    if now >= deadline {
                        return Err(e);
                    }
                    let next = (now + poll).min(deadline);
                    clock.until(next).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub fn holder(&self) -> &str {
        &self.lease.record().holder
    }

    /// The revision that created this holder's lease (stable across refreshes and writes).
    pub fn generation(&self) -> u64 {
        self.lease.generation().0
    }

    /// The `doc.scheduler` bucket creation time in nanoseconds.
    pub fn timers_identity(&self) -> Created {
        self.timers_identity
    }

    /// Current fence revision token, or `None` once this handle has stopped.
    pub fn token(&self) -> Option<u64> {
        (!self.stopped).then_some(self.lease.revision().0)
    }

    /// Strictly monotonic per-registration generation for newly registered schedules.
    pub fn next_generation(&self) -> u64 {
        self.vault
            .next_gen
            .max(self.lease.revision().0)
            .saturating_add(1)
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    pub fn lease_record(&self) -> &LockRecord {
        self.lease.record()
    }

    /// Return the authoritative schedule states from the fenced vault.
    pub fn states(&self) -> Vec<ScheduleState> {
        self.vault.states.values().cloned().collect()
    }

    /// Refresh the underlying `doc.scheduler.lease`.
    pub async fn refresh(&mut self) -> Result<()> {
        if self.stopped {
            return Err(self.lost());
        }
        match self.lease.refresh().await {
            Ok(()) => Ok(()),
            Err(e @ LeaseError::LeaseLost { .. }) => {
                self.stopped = true;
                Err(StoreError::Lease(e))
            }
            Err(e) => Err(StoreError::Lease(e)),
        }
    }

    /// Stop this handle and release `doc.scheduler.lease` if it is still ours.
    pub async fn release(mut self) -> Result<bool> {
        self.stopped = true;
        Ok(self.lease.release().await?)
    }

    /// Fenced write of one schedule's runtime state, mirrored to `doc.scheduler.schedule.<name>`.
    pub async fn put_state(&mut self, state: &ScheduleState) -> Result<Revision> {
        if self.stopped {
            return Err(self.lost());
        }
        let mut next_vault = self.vault.clone();
        next_vault.next_gen = next_vault.next_gen.max(state.generation);
        next_vault.states.insert(state.name.clone(), state.clone());
        let rev = self.commit_vault(next_vault).await?;
        let mirror = serde_json::to_value(state)
            .map_err(|e| StoreError::Invalid(format!("encoding schedule state: {e}")))?;
        upsert_doc(self.hub.as_ref(), &schedule_state_doc(&state.name), mirror).await?;
        Ok(rev)
    }

    /// Fenced removal of one schedule's state, deleting `doc.scheduler.schedule.<name>`.
    pub async fn delete_state(&mut self, name: &TimerName) -> Result<Revision> {
        if self.stopped {
            return Err(self.lost());
        }
        let mut next_vault = self.vault.clone();
        next_vault.states.remove(name);
        next_vault.next_gen = self.next_generation();
        let rev = self.commit_vault(next_vault).await?;
        delete_doc_if_present(self.hub.as_ref(), &schedule_state_doc(name)).await?;
        Ok(rev)
    }

    /// Publish `doc.scheduler.heartbeat` after verifying this handle has not stopped or expired.
    pub async fn put_hb(&mut self, hb: &Hb) -> Result<Revision> {
        if self.stopped {
            return Err(self.lost());
        }
        if self.hub.clock().now() >= self.lease.record().until {
            self.stopped = true;
            return Err(self.lost());
        }
        let value = serde_json::to_value(hb)
            .map_err(|e| StoreError::Invalid(format!("encoding heartbeat: {e}")))?;
        if !schema::accepts("doc.scheduler.heartbeat.v1", &value) {
            return Err(StoreError::Invalid(
                "heartbeat failed doc.scheduler.heartbeat.v1 schema".into(),
            ));
        }
        Ok(upsert_doc(self.hub.as_ref(), HB_DOC, value).await?)
    }

    async fn commit_vault(&mut self, next_vault: FencedVault) -> Result<Revision> {
        let encoded = serde_json::to_value(&next_vault)
            .map_err(|e| StoreError::Invalid(format!("encoding {LEASE_DOC}: {e}")))?;
        let token = self.lease.revision();
        match fenced_write(&mut self.lease, token, encoded).await {
            Ok(rev) => {
                self.vault = next_vault;
                Ok(rev)
            }
            Err(e) => {
                self.stopped = true;
                Err(StoreError::Lease(e))
            }
        }
    }

    fn lost(&self) -> StoreError {
        StoreError::Lease(LeaseError::LeaseLost {
            name: LEASE_DOC.to_string(),
        })
    }
}

fn time_to_nanos(t: hgl_ai_kit::Time) -> Created {
    i128::from(t.timestamp()) * 1_000_000_000 + i128::from(t.timestamp_subsec_nanos())
}

/// Create or update a hub document with optimistic CAS retry.
pub async fn upsert_doc(
    hub: &dyn Hub,
    name: &str,
    value: Value,
) -> hgl_ai_kit::hub::Result<Revision> {
    for _ in 0..8 {
        match hub.doc_get(name).await? {
            None => match hub.doc_create(name, value.clone()).await {
                Ok(rev) => return Ok(rev),
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e),
            },
            Some(doc) => match hub.doc_update(name, value.clone(), doc.revision).await {
                Ok(rev) => return Ok(rev),
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e),
            },
        }
    }
    Err(HubError::Conflict {
        key: name.to_string(),
        expected: 0,
    })
}

async fn delete_doc_if_present(hub: &dyn Hub, name: &str) -> hgl_ai_kit::hub::Result<()> {
    for _ in 0..4 {
        let Some(doc) = hub.doc_get(name).await? else {
            return Ok(());
        };
        match hub.doc_delete(name, doc.revision).await {
            Ok(()) => return Ok(()),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Read one schedule's runtime state from `doc.scheduler.schedule.<name>`.
pub async fn schedule_get(
    hub: &dyn Hub,
    name: &TimerName,
) -> hgl_ai_kit::hub::Result<Option<ScheduleState>> {
    let key = schedule_state_doc(name);
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok(None);
    };
    serde_json::from_value(doc.value)
        .map(Some)
        .map_err(|e| HubError::Invalid(format!("decoding {key}: {e}")))
}

/// List all schedules recorded under `doc.scheduler.schedule.*`, sorted by name.
pub async fn schedule_list(hub: &dyn Hub) -> hgl_ai_kit::hub::Result<Vec<ScheduleState>> {
    let keys = hub.doc_keys(STATE_DOC_PREFIX).await?;
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        if let Some(doc) = hub.doc_get(&key).await? {
            match serde_json::from_value::<ScheduleState>(doc.value) {
                Ok(st) => out.push(st),
                Err(e) => {
                    tracing::warn!(key = %key, error = %e, "skipping malformed schedule state");
                }
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Read the scheduler's heartbeat from `doc.scheduler.heartbeat`, if present.
pub async fn scheduler_hb(hub: &dyn Hub) -> hgl_ai_kit::hub::Result<Option<Hb>> {
    let Some(doc) = hub.doc_get(HB_DOC).await? else {
        return Ok(None);
    };
    serde_json::from_value(doc.value)
        .map(Some)
        .map_err(|e| HubError::Invalid(format!("decoding {HB_DOC}: {e}")))
}

/// Read the current `doc.rules.rules` schedule snapshot. Missing `doc.rules.rules` yields empty.
pub async fn read_rules_schedules(hub: &dyn Hub) -> Result<ScheduleDefsSnapshot> {
    let Some(doc) = hub.doc_get(RULES_DOC).await? else {
        return Ok(ScheduleDefsSnapshot::default());
    };
    snapshot_from_rules(&doc.value).map_err(StoreError::Invalid)
}

/// Write a single-slot coalesced manual trigger to `doc.scheduler.trigger.<name>`.
pub async fn put_trigger(
    hub: &dyn Hub,
    name: &TimerName,
    req: &TriggerRequest,
) -> hgl_ai_kit::hub::Result<Revision> {
    req.check().map_err(HubError::Invalid)?;
    let value = serde_json::to_value(req)
        .map_err(|e| HubError::Invalid(format!("encoding trigger request: {e}")))?;
    upsert_doc(hub, &schedule_trigger_doc(name), value).await
}

/// List all queued single-slot manual triggers under `doc.scheduler.trigger.*`, sorted by name.
pub async fn list_triggers(
    hub: &dyn Hub,
) -> hgl_ai_kit::hub::Result<Vec<(TimerName, TriggerRequest)>> {
    let keys = hub.doc_keys(TRIGGER_DOC_PREFIX).await?;
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        let Some(raw_name) = key.strip_prefix(TRIGGER_DOC_PREFIX) else {
            continue;
        };
        let Ok(name) = TimerName::new(raw_name) else {
            continue;
        };
        if let Some(doc) = hub.doc_get(&key).await? {
            match serde_json::from_value::<TriggerRequest>(doc.value) {
                Ok(req) if req.check().is_ok() => out.push((name, req)),
                Ok(_) => tracing::warn!(key = %key, "skipping invalid trigger request"),
                Err(e) => {
                    tracing::warn!(key = %key, error = %e, "skipping malformed trigger request");
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Remove `doc.scheduler.trigger.<name>` only if it still holds `id`, so a newer
/// concurrent trigger written while we were publishing is preserved.
pub async fn delete_trigger_if_same(
    hub: &dyn Hub,
    name: &TimerName,
    id: &str,
) -> hgl_ai_kit::hub::Result<()> {
    let key = schedule_trigger_doc(name);
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok(());
    };
    if doc.value.get("id").and_then(Value::as_str) != Some(id) {
        return Ok(());
    }
    match hub.doc_delete(&key, doc.revision).await {
        Ok(()) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use hgl_ai_kit::ScriptedClock;
    use hgl_ai_kit::hub::memory::MemoryHub;

    use super::*;
    use crate::engine::{DesiredSchedule, reconcile_schedule};
    use crate::schedule::Schedule;
    use crate::wire::{ScheduleSource, ScheduleSpec};

    fn sample_state(name: &str, generation: u64) -> ScheduleState {
        let desired = DesiredSchedule {
            name: TimerName::new(name).unwrap(),
            source: ScheduleSource::Rules,
            spec: ScheduleSpec {
                schedule: Schedule::Every {
                    period: 300,
                    offset: 0,
                },
                not_after: 60,
                grace: 60,
            },
            registered_at: Some(100),
        };
        reconcile_schedule(None, &desired, generation, 100).0
    }

    #[tokio::test]
    async fn contention_retries_at_the_interval_and_at_the_remaining_budget() {
        let clock = Arc::new(ScriptedClock::at_epoch());
        let attempts = std::cell::Cell::new(0);
        let held = || {
            attempts.set(attempts.get() + 1);
            std::future::ready(Err::<(), _>(StoreError::Lease(LeaseError::Held {
                name: LEASE_DOC.into(),
                holder: "first".into(),
                since: clock.now(),
            })))
        };
        let acquire = TimerStore::retry_held(
            clock.clone(),
            Duration::milliseconds(15),
            Duration::milliseconds(10),
            held,
        );
        tokio::pin!(acquire);
        assert!(futures::poll!(&mut acquire).is_pending());
        assert_eq!(attempts.get(), 1);
        clock.advance(Duration::milliseconds(9));
        assert!(futures::poll!(&mut acquire).is_pending());
        assert_eq!(attempts.get(), 1);
        clock.advance(Duration::milliseconds(1));
        assert!(futures::poll!(&mut acquire).is_pending());
        assert_eq!(attempts.get(), 2);
        clock.advance(Duration::milliseconds(4));
        assert!(futures::poll!(&mut acquire).is_pending());
        assert_eq!(attempts.get(), 2);
        clock.advance(Duration::milliseconds(1));
        assert!(matches!(
            futures::poll!(&mut acquire),
            std::task::Poll::Ready(Err(StoreError::Lease(LeaseError::Held { .. })))
        ));
        assert_eq!(attempts.get(), 3);
    }

    #[tokio::test]
    async fn stalled_holder_is_fenced_after_takeover_and_stops() {
        let (memory, clock) = MemoryHub::scripted();
        let hub_a: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
        let hub_b: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));

        let mut store_a = TimerStore::try_acquire(hub_a.clone(), "host-a:1")
            .await
            .unwrap();
        let st1 = sample_state("watch", 1);
        store_a.put_state(&st1).await.unwrap();
        assert_eq!(
            schedule_get(hub_a.as_ref(), &TimerName::new("watch").unwrap())
                .await
                .unwrap(),
            Some(st1.clone())
        );

        // Another instance cannot take over while the lease is still live.
        let err = TimerStore::try_acquire(hub_b.clone(), "host-b:2")
            .await
            .unwrap_err();
        assert!(err.is_held(), "{err}");

        // Lease expires; B takes over and sees A's committed state.
        clock.advance(Duration::seconds(LEASE_TTL));
        let mut store_b = TimerStore::try_acquire(hub_b.clone(), "host-b:2")
            .await
            .unwrap();
        assert!(store_b.generation() > store_a.generation());
        assert_eq!(store_b.states(), vec![st1.clone()]);

        // A's stale write is refused by the fence and permanently stops A.
        let mut stale = st1.clone();
        stale.seq = 99;
        let err = store_a.put_state(&stale).await.unwrap_err();
        assert!(err.is_lease_lost(), "{err}");
        assert!(store_a.is_stopped());
        assert!(store_a.token().is_none());
        assert!(store_a.refresh().await.unwrap_err().is_lease_lost());
        assert!(
            store_a
                .delete_state(&TimerName::new("watch").unwrap())
                .await
                .unwrap_err()
                .is_lease_lost()
        );
        // Mirrored schedule doc was not overwritten by A.
        assert_eq!(
            schedule_get(hub_b.as_ref(), &TimerName::new("watch").unwrap())
                .await
                .unwrap()
                .unwrap()
                .seq,
            0
        );

        // B can delete and release cleanly.
        store_b
            .delete_state(&TimerName::new("watch").unwrap())
            .await
            .unwrap();
        assert!(schedule_list(hub_b.as_ref()).await.unwrap().is_empty());
        assert!(store_b.release().await.unwrap());
    }
}
