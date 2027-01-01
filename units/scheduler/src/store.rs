//! Fenced scheduler store backed by the kit's lease (`doc.scheduler.lease`) and hub
//! documents (`doc.scheduler.schedule.<name>`, `doc.scheduler.heartbeat`,
//! `doc.scheduler.trigger.<name>`). Adapted from v2 `crates/bus/src/timers.rs` at
//! `96f595fd`.
//!
//! All schedule state mutations commit through [`hgl_ai_kit::lease::fenced_write`] on
//! `doc.scheduler.lease`, which enforces single-writer revision fencing against stale
//! holders. The CLI reads the fenced state. Legacy per-schedule documents are
//! retained as mirrors and as a migration source.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use chrono::Duration;
use hgl_ai_kit::{
    Clock, Hub, HubError, Lease, LeaseError, LockRecord, Revision, SendReceipt, fenced_write, hub,
    lock_acquire, lock_get, lock_take_over,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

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

/// A takeover can commit without returning the kit's new token. Keep a
/// unique holder for this recovery so a retry can identify its own write.
pub(crate) struct StoppedLease {
    record: LockRecord,
    attempt: Option<String>,
}

impl StoppedLease {
    pub(crate) fn new(record: &LockRecord) -> Self {
        Self {
            record: record.clone(),
            attempt: None,
        }
    }
}

impl TimerStore {
    /// Try once to acquire `doc.scheduler.lease`. Fails with `StoreError::Lease(LeaseError::Held)`
    /// when another scheduler currently holds it.
    pub async fn try_acquire(hub: Arc<dyn Hub>, holder: &str) -> Result<Self> {
        Self::acquire(hub, holder, Duration::seconds(LEASE_TTL), &mut None).await
    }

    /// Only a record saved by this generator can authorize a takeover.
    pub(crate) async fn acquire(
        hub: Arc<dyn Hub>,
        holder: &str,
        ttl: Duration,
        stopped: &mut Option<StoppedLease>,
    ) -> Result<Self> {
        let lease = match stopped.as_mut() {
            Some(stopped) => {
                if let Some(attempt) = &stopped.attempt
                    && let Some(record) = lock_get(hub.as_ref(), LEASE_DOC).await?
                    && record.holder == *attempt
                {
                    stopped.record = record;
                }
                let attempt = stopped
                    .attempt
                    .get_or_insert_with(|| format!("{holder}:{}", hub::new_id()));
                lock_take_over(hub.clone(), LEASE_DOC, attempt, ttl, &stopped.record).await?
            }
            None => lock_acquire(hub.clone(), LEASE_DOC, holder, ttl).await?,
        };
        // Keep the acquisition recoverable if setup fails and release errors.
        *stopped = Some(StoppedLease::new(lease.record()));
        match Self::load_state(hub.as_ref(), &lease).await {
            Ok((timers_identity, vault)) => {
                *stopped = None;
                Ok(Self {
                    hub,
                    lease,
                    timers_identity,
                    vault,
                    stopped: false,
                })
            }
            Err(error) => {
                match lease.release().await {
                    Ok(_) => *stopped = None,
                    Err(release_error) => {
                        tracing::warn!(error = %release_error, "could not release scheduler lease after initialization failed");
                    }
                }
                Err(error)
            }
        }
    }

    async fn load_state(hub: &dyn Hub, lease: &Lease) -> Result<(Created, FencedVault)> {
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
            for st in schedule_list(hub).await? {
                vault.next_gen = vault.next_gen.max(st.generation);
                vault.states.insert(st.name.clone(), st);
            }
        }
        Ok((timers_identity, vault))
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

    pub(crate) fn state(&self, name: &TimerName) -> Option<ScheduleState> {
        self.vault.states.get(name).cloned()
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
        let key = schedule_state_doc(&state.name);
        let mirror = self.hub.doc_get(&key).await;
        let rev = self.commit_vault(next_vault).await?;
        let value = serde_json::to_value(state)
            .map_err(|e| StoreError::Invalid(format!("encoding schedule state: {e}")))?;
        let result = match mirror {
            Ok(Some(doc)) => self.hub.doc_update(&key, value, doc.revision).await,
            Ok(None) => self.hub.doc_create(&key, value).await,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            tracing::warn!(doc = %key, error = %e, "could not mirror fenced state");
        }
        Ok(rev)
    }

    /// Fenced removal of one schedule's state, deleting its per-schedule mirror.
    pub async fn delete_state(&mut self, name: &TimerName) -> Result<Revision> {
        if self.stopped {
            return Err(self.lost());
        }
        let mut next_vault = self.vault.clone();
        next_vault.states.remove(name);
        next_vault.next_gen = self.next_generation();
        let key = schedule_state_doc(name);
        let mirror = self.hub.doc_get(&key).await;
        let rev = self.commit_vault(next_vault).await?;
        let result = match mirror {
            Ok(Some(doc)) => self.hub.doc_delete(&key, doc.revision).await,
            Ok(None) => Ok(()),
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            tracing::warn!(doc = %key, error = %e, "could not remove schedule mirror");
        }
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
        for _ in 0..8 {
            let current = self.hub.doc_get(HB_DOC).await?;
            if self.hub.clock().now() >= self.lease.record().until
                || current.as_ref().is_some_and(|doc| {
                    doc.value["lease"]
                        .as_u64()
                        .is_some_and(|token| token > hb.lease)
                })
            {
                self.stopped = true;
                return Err(self.lost());
            }
            let result = match current {
                Some(doc) => {
                    self.hub
                        .doc_update(HB_DOC, value.clone(), doc.revision)
                        .await
                }
                None => self.hub.doc_create(HB_DOC, value.clone()).await,
            };
            match result {
                Ok(revision) => return Ok(revision),
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(HubError::Conflict {
            key: HB_DOC.into(),
            expected: 0,
        }
        .into())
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

/// Read one schedule from the fenced vault or its legacy mirror before migration.
pub async fn schedule_get(
    hub: &dyn Hub,
    name: &TimerName,
) -> hgl_ai_kit::hub::Result<Option<ScheduleState>> {
    if let Some(mut vault) = read_vault(hub).await? {
        return Ok(vault.states.remove(name));
    }
    let key = schedule_state_doc(name);
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok(None);
    };
    serde_json::from_value(doc.value)
        .map(Some)
        .map_err(|e| HubError::Invalid(format!("decoding {key}: {e}")))
}

async fn read_vault(hub: &dyn Hub) -> hgl_ai_kit::hub::Result<Option<FencedVault>> {
    let Some(doc) = hub.doc_get(LEASE_DOC).await? else {
        return Ok(None);
    };
    if doc.value.get("states").is_none() {
        return Ok(None);
    }
    serde_json::from_value(doc.value)
        .map(Some)
        .map_err(|e| HubError::Invalid(format!("decoding {LEASE_DOC}: {e}")))
}

/// List fenced schedule state, falling back to the per-schedule docs before migration.
pub async fn schedule_list(hub: &dyn Hub) -> hgl_ai_kit::hub::Result<Vec<ScheduleState>> {
    if let Some(vault) = read_vault(hub).await? {
        return Ok(vault.states.into_values().collect());
    }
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedTrigger {
    #[serde(flatten)]
    pub request: TriggerRequest,
    // Missing and zero generations use the legacy timestamp check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration: Option<u64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredTriggers {
    Queue(Vec<QueuedTrigger>),
    Single(QueuedTrigger),
}

fn decode_triggers(value: Value) -> hgl_ai_kit::hub::Result<Vec<QueuedTrigger>> {
    match serde_json::from_value(value) {
        Ok(StoredTriggers::Queue(requests)) => Ok(requests),
        Ok(StoredTriggers::Single(request)) => Ok(vec![request]),
        Err(e) => Err(HubError::Invalid(format!("decoding trigger queue: {e}"))),
    }
}

fn trigger_outcome_doc(id: &str) -> String {
    format!("doc.scheduler.trigger-outcome.{:x}", Sha256::digest(id))
}

/// An operator call keeps the first event's receipt, even across intervening calls.
pub(crate) async fn manual_outcome(hub: &dyn Hub, id: &str) -> Result<Option<SendReceipt>> {
    let Some(doc) = hub.doc_get(&format!("doc.scheduler.manual.{id}")).await? else {
        return Ok(None);
    };
    let (id, place) = serde_json::from_value(doc.value)
        .map_err(|e| StoreError::Invalid(format!("decoding manual tick outcome: {e}")))?;
    Ok(Some(SendReceipt {
        id,
        place,
        duplicate: true,
    }))
}

pub(crate) async fn record_manual_outcome(
    hub: &dyn Hub,
    id: &str,
    receipt: &SendReceipt,
) -> Result<()> {
    let key = format!("doc.scheduler.manual.{id}");
    let body = serde_json::json!([receipt.id, receipt.place]);
    match hub.doc_create(&key, body).await {
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn trigger_group_doc(state: &ScheduleState, req: &TriggerRequest) -> String {
    format!(
        "doc.scheduler.trigger-group.{}.{}.{}",
        state.name, state.generation, req.at
    )
}

pub async fn trigger_accepted(
    hub: &dyn Hub,
    name: &TimerName,
    id: &str,
) -> hgl_ai_kit::hub::Result<bool> {
    // Completion writes the outcome before removing the request from the queue.
    if let Some(doc) = hub.doc_get(&schedule_trigger_doc(name)).await?
        && decode_triggers(doc.value)?
            .iter()
            .any(|entry| entry.request.id == id)
    {
        return Ok(true);
    }
    Ok(hub.doc_get(&trigger_outcome_doc(id)).await?.is_some())
}

pub async fn trigger_group_taken(
    hub: &dyn Hub,
    state: &ScheduleState,
    req: &TriggerRequest,
) -> hgl_ai_kit::hub::Result<bool> {
    Ok(hub.doc_get(&trigger_group_doc(state, req)).await?.is_some())
}

pub async fn record_trigger_group(
    hub: &dyn Hub,
    state: &ScheduleState,
    req: &TriggerRequest,
) -> hgl_ai_kit::hub::Result<()> {
    create_marker(hub, &trigger_group_doc(state, req)).await
}

async fn create_marker(hub: &dyn Hub, key: &str) -> hgl_ai_kit::hub::Result<()> {
    match hub.doc_create(key, serde_json::json!({})).await {
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Queue each accepted id for the schedule, retaining earlier requests for coalescing.
pub async fn put_trigger(
    hub: &dyn Hub,
    name: &TimerName,
    entry: &QueuedTrigger,
) -> hgl_ai_kit::hub::Result<()> {
    let req = &entry.request;
    req.check().map_err(HubError::Invalid)?;
    let key = schedule_trigger_doc(name);
    for _ in 0..8 {
        let current = hub.doc_get(&key).await?;
        let (mut requests, revision) = match current {
            Some(doc) => (decode_triggers(doc.value)?, Some(doc.revision)),
            None => (Vec::new(), None),
        };
        if requests.iter().any(|pending| pending.request.id == req.id)
            || hub.doc_get(&trigger_outcome_doc(&req.id)).await?.is_some()
        {
            return Ok(());
        }
        requests.push(entry.clone());
        let value = encode_triggers(&requests)?;
        let result = match revision {
            Some(rev) => hub.doc_update(&key, value, rev).await,
            None => hub.doc_create(&key, value).await,
        };
        match result {
            Err(HubError::Conflict { .. }) => continue,
            result => return result.map(|_| ()),
        }
    }
    Err(HubError::Conflict { key, expected: 0 })
}

fn encode_triggers(requests: &[QueuedTrigger]) -> hgl_ai_kit::hub::Result<Value> {
    serde_json::to_value(requests)
        .map_err(|e| HubError::Invalid(format!("encoding trigger queue: {e}")))
}

/// List queued manual triggers in schedule order and in insertion order for each schedule.
pub async fn list_triggers(
    hub: &dyn Hub,
) -> hgl_ai_kit::hub::Result<Vec<(TimerName, QueuedTrigger)>> {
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
            match decode_triggers(doc.value) {
                Ok(requests) => out.extend(requests.into_iter().filter_map(|entry| {
                    entry.request.check().is_ok().then(|| (name.clone(), entry))
                })),
                Err(e) => {
                    tracing::warn!(key = %key, error = %e, "skipping malformed trigger queue")
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Remove only the processed id, leaving requests that other instances have queued.
pub async fn delete_trigger_if_same(
    hub: &dyn Hub,
    name: &TimerName,
    id: &str,
) -> hgl_ai_kit::hub::Result<()> {
    create_marker(hub, &trigger_outcome_doc(id)).await?;
    let key = schedule_trigger_doc(name);
    for _ in 0..8 {
        let Some(doc) = hub.doc_get(&key).await? else {
            return Ok(());
        };
        let mut requests = decode_triggers(doc.value)?;
        let count = requests.len();
        requests.retain(|entry| entry.request.id != id);
        if requests.len() == count {
            return Ok(());
        }
        let result = if requests.is_empty() {
            hub.doc_delete(&key, doc.revision).await
        } else {
            hub.doc_update(&key, encode_triggers(&requests)?, doc.revision)
                .await
                .map(|_| ())
        };
        match result {
            Err(HubError::Conflict { .. }) => continue,
            result => return result,
        }
    }
    Err(HubError::Conflict { key, expected: 0 })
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
    async fn taking_one_trigger_preserves_every_other_queued_id() {
        let (memory, clock) = MemoryHub::scripted();
        let hub = memory.connect("scheduler");
        let name = TimerName::new("watch").unwrap();
        let first = TriggerRequest {
            id: "first".into(),
            by: "operator".into(),
            at: hgl_ai_kit::clock::utc_stamp(clock.now()),
        };
        let second = TriggerRequest {
            id: "second".into(),
            ..first.clone()
        };
        let first = QueuedTrigger {
            request: first,
            registration: Some(1),
        };
        let second = QueuedTrigger {
            request: second,
            registration: Some(1),
        };
        // The kit's post-write gate applies to updates. Seed the queue first.
        put_trigger(&hub, &name, &second).await.unwrap();
        let gate = memory.gate(&format!("wrote:{}", schedule_trigger_doc(&name)));
        tokio::select! {
            result = put_trigger(&hub, &name, &first) => panic!("unexpected queue reply: {result:?}"),
            () = gate.reached() => {}
        }
        assert!(
            trigger_accepted(&hub, &name, &first.request.id)
                .await
                .unwrap()
        );
        put_trigger(&hub, &name, &first).await.unwrap();
        assert_eq!(list_triggers(&hub).await.unwrap().len(), 2);
        delete_trigger_if_same(&hub, &name, &first.request.id)
            .await
            .unwrap();
        assert!(
            trigger_accepted(&hub, &name, &first.request.id)
                .await
                .unwrap()
        );
        put_trigger(&hub, &name, &first).await.unwrap();
        assert_eq!(list_triggers(&hub).await.unwrap(), vec![(name, second)]);
    }

    #[tokio::test]
    async fn initialization_failure_releases_lease_for_standby() {
        let (memory, _) = MemoryHub::scripted();
        let hub: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
        memory.cut("stream:KV_doc_scheduler", 0);

        let error = TimerStore::try_acquire(hub.clone(), "first")
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            StoreError::Hub(HubError::Unreachable { reason, .. })
                if reason == "cut at stream:KV_doc_scheduler"
        ));

        let standby = TimerStore::try_acquire(hub, "standby").await.unwrap();
        assert!(standby.release().await.unwrap());
    }

    #[tokio::test]
    async fn initialization_failure_with_failed_release_keeps_lease_recoverable() {
        let (memory, _) = MemoryHub::scripted();
        let hub: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
        memory.cut("stream:KV_doc_scheduler", 0);
        memory.cut(LEASE_DOC, 1);
        let mut stopped = None;

        let ttl = Duration::seconds(LEASE_TTL);
        let error = TimerStore::acquire(hub.clone(), "first", ttl, &mut stopped)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            StoreError::Hub(HubError::Unreachable { reason, .. })
                if reason == "cut at stream:KV_doc_scheduler"
        ));

        let recovered = TimerStore::acquire(hub, "first", ttl, &mut stopped)
            .await
            .unwrap();
        assert!(stopped.is_none());
        assert!(recovered.release().await.unwrap());
    }

    #[tokio::test]
    async fn unanswered_write_preserves_committed_state_and_stops_the_holder() {
        let (memory, _) = MemoryHub::scripted();
        let hub: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
        let mut store = TimerStore::try_acquire(hub.clone(), "old").await.unwrap();
        let state = sample_state("watch", 1);
        let gate = memory.gate(&format!("wrote:{LEASE_DOC}"));
        tokio::select! {
            result = store.put_state(&state) => panic!("unexpected write reply: {result:?}"),
            () = gate.reached() => {}
        }

        let later = sample_state("later", 2);
        assert!(store.put_state(&later).await.unwrap_err().is_lease_lost());
        assert!(store.is_stopped());
        assert_eq!(
            schedule_list(hub.as_ref()).await.unwrap(),
            vec![state.clone()]
        );

        let mut stopped = Some(StoppedLease::new(store.lease_record()));
        let recovered = TimerStore::acquire(hub, "old", Duration::seconds(LEASE_TTL), &mut stopped)
            .await
            .unwrap();
        assert!(stopped.is_none());
        assert!(recovered.generation() > store.generation());
        assert_eq!(recovered.states(), vec![state]);
    }

    #[tokio::test]
    async fn delayed_refresh_reply_cannot_restore_a_writer_after_takeover() {
        let (memory, clock) = MemoryHub::scripted();
        let hub: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
        let mut old = TimerStore::try_acquire(hub.clone(), "old").await.unwrap();
        clock.advance(Duration::seconds(1));
        let gate = memory.gate(&format!("wrote:{LEASE_DOC}"));
        {
            let refresh = old.refresh();
            tokio::pin!(refresh);
            tokio::select! {
                result = &mut refresh => panic!("unexpected refresh reply: {result:?}"),
                () = gate.reached() => {}
            }
            clock.advance(Duration::seconds(LEASE_TTL));
            let successor = TimerStore::try_acquire(hub, "new").await.unwrap();
            gate.open();
            assert!(refresh.await.unwrap_err().is_lease_lost());
            assert!(successor.states().is_empty());
        }
        assert!(
            old.put_state(&sample_state("watch", 1))
                .await
                .unwrap_err()
                .is_lease_lost()
        );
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
