//! Fenced `HGL_TIMERS` store and `timer.generator` lease (docs/design.md §10, TIMER-18,
//! TIMER-22).
//!
//! The timer generator is the sole writer of `HGL_TIMERS` (`def`, `st`, `win`, `req`, `act`,
//! `hb`). Taking the `timer.generator` lease in `HGL_LOCKS` establishes a permanent
//! incarnation anchor (`inc.<bucket_id>`) and writes the epoch key (`epoch`) in
//! `HGL_TIMERS`; every subsequent write, delete, and TTL-limited `req` purge asserts both
//! the stream-level `Nats-Expected-Last-Sequence` and the incarnation anchor's subject
//! sequence (`Nats-Expected-Last-Subject-Sequence` on `$KV.HGL_TIMERS.inc.<bucket_id>`).
//! Unlike a whole-bucket subject filter, the stream's last sequence never moves backwards
//! when purge markers expire at the tip, and unlike `Nats-Expected-Last-Msg-Id`, the
//! incarnation anchor survives tip TTL expiry and JetStream restarts while refusing stale
//! writes or delayed epoch installs at commit time in any recreated stream.
//!
//! Purge headers for `req.<requester>.<request_id>` (TIMER-22):
//! - `KV-Operation: PURGE`
//! - `Nats-Rollup: sub` (immediately removes all prior revisions of the key)
//! - `Nats-TTL: <secs>s` (default 3600s = 1 h; requires `allow_message_ttl: true` on
//!   `KV_HGL_TIMERS` with `subject_delete_marker_ttl: None`, so when the purge marker
//!   expires it leaves no subject, no history, and no follow-up marker, while the stream's
//!   `last_sequence` stays at the purge's sequence)
//! - `Nats-Expected-Last-Sequence: <token>`
//! - `Nats-Expected-Last-Subject-Sequence: <inc_seq>`
//! - `Nats-Expected-Last-Subject-Sequence-Subject: $KV.HGL_TIMERS.inc.<bucket_id>`
//! - `Nats-Msg-Id: <next_msg_id>`

use std::collections::BTreeSet;
use std::time::Duration;
use tokio::time::Instant;

use async_nats::jetstream::{kv, stream};
use hgl_ai_proto::timer::{
    HB_KEY, Hb, STATE_PREFIX, ScheduleDef, ScheduleState, TimerName, TriggerRequest,
    schedule_def_key, schedule_state_key, schedule_trigger_key,
};
use hgl_ai_proto::{LockRecord, SCHEDULE_DEF_PREFIX, SCHEDULE_TRIGGER_PREFIX};

use crate::fence::{FenceEpoch, KvWrite, StreamFenceCheckError, format_nats_ttl, stream_msg_id};
use crate::leases::{stream_identity, stream_state};
use crate::{
    Bus, BusError, Lease, MAX_VALUE_BYTES, Result, check_kv_key, check_value_size, kv_read,
    live_entry_at, nats,
};

/// Snapshot of dynamic schedule definitions read from `HGL_STATE/schedule.def.*`.
/// Live keys that fail size, JSON decoding, key/name match or spec validation are kept in
/// `malformed` so scheduler reconciliation preserves their existing `HGL_TIMERS/st.<name>`
/// state instead of deleting it and resetting `seq`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScheduleDefsSnapshot {
    pub valid: Vec<ScheduleDef>,
    pub malformed: BTreeSet<TimerName>,
}

/// The timer generator's KV bucket (`docs/design.md` §10.3).
pub const KV_TIMERS: &str = "HGL_TIMERS";

/// The generator's exclusivity lease in `HGL_LOCKS` (TIMER-1, TIMER-18).
pub const TIMER_GENERATOR_LEASE: &str = "timer.generator";

/// The epoch key written in `HGL_TIMERS` on taking [`TIMER_GENERATOR_LEASE`] (TIMER-18).
pub const TIMER_EPOCH_KEY: &str = "epoch";

/// Scratch key probed by the stream-level fence check; never written on a compliant hub.
pub const TIMER_PROBE_KEY: &str = "epoch.p";

/// Revisions kept per key in `HGL_TIMERS` (`docs/design.md` §10.3).
pub const TIMERS_HISTORY: i64 = 5;

/// How long a `req.<requester>.<id>` purge marker lives before expiring (TIMER-22).
pub const REQ_PURGE_TTL: Duration = Duration::from_secs(3600);

/// Default poll interval while waiting for [`TIMER_GENERATOR_LEASE`].
pub const GENERATOR_POLL: Duration = Duration::from_secs(1);

/// Stream configuration of `KV_HGL_TIMERS` matching `docs/design.md` §10.3: file storage,
/// history 5, per-message TTL allowed for purge markers (`allow_message_ttl: true`), and
/// no automatic delete markers (`subject_delete_marker_ttl: None`) so expiring purge
/// markers leave neither subjects nor follow-up sequence advances.
pub fn bucket_config() -> stream::Config {
    stream::Config {
        name: format!("KV_{KV_TIMERS}"),
        description: Some("hgl-ai hub timers".to_string()),
        subjects: vec![format!("$KV.{KV_TIMERS}.>")],
        max_messages_per_subject: TIMERS_HISTORY,
        max_age: Duration::ZERO,
        max_message_size: MAX_VALUE_BYTES as i32,
        storage: stream::StorageType::File,
        allow_rollup: true,
        deny_delete: true,
        deny_purge: false,
        allow_direct: true,
        discard: stream::DiscardPolicy::New,
        allow_message_ttl: true,
        subject_delete_marker_ttl: None,
        ..Default::default()
    }
}

/// One live record read from `HGL_TIMERS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimerEntry {
    pub value: Vec<u8>,
    pub revision: u64,
    /// Unix seconds of the write, by the hub's clock.
    pub created: i64,
    /// Unix nanoseconds of the write, by the hub's clock.
    pub created_nanos: i128,
}

fn is_internal_key(key: &str) -> bool {
    key == TIMER_EPOCH_KEY || key == TIMER_PROBE_KEY || key == "inc" || key.starts_with("inc.")
}

fn is_req_namespace(key: &str) -> bool {
    key == "req" || key.starts_with("req.")
}

fn check_record_key(key: &str) -> Result<()> {
    check_kv_key(key)?;
    if is_internal_key(key) {
        return Err(BusError::Nats(format!(
            "{KV_TIMERS}/{key} is reserved for the generator fence"
        )));
    }
    Ok(())
}

fn check_deletable_key(key: &str) -> Result<()> {
    check_record_key(key)?;
    if is_req_namespace(key) {
        return Err(BusError::Nats(format!(
            "{KV_TIMERS}/{key}: use purge_req to remove req.* keys with a marker TTL (TIMER-22)"
        )));
    }
    Ok(())
}

fn check_req_key(key: &str) -> Result<()> {
    check_record_key(key)?;
    let valid = key
        .strip_prefix("req.")
        .is_some_and(|rest| rest.contains('.'));
    if !valid {
        return Err(BusError::Nats(format!(
            "{KV_TIMERS}/{key} is not a request result key (expected req.<requester>.<id>)"
        )));
    }
    Ok(())
}

impl Bus {
    async fn timers_store(&self) -> Result<&kv::Store> {
        self.store(&self.timers, KV_TIMERS).await
    }

    /// The creation time (unix nanoseconds) of `KV_HGL_TIMERS`, read fresh.
    pub async fn timers_identity(&self) -> Result<i128> {
        let store = self.timers_store().await?;
        stream_identity(store, &self.url).await
    }

    /// The newest stream sequence of `KV_HGL_TIMERS`, read fresh.
    pub async fn timers_last_sequence(&self) -> Result<u64> {
        let store = self.timers_store().await?;
        stream_state(store, &self.url).await.map(|(_, seq)| seq)
    }

    /// Read a live key from `HGL_TIMERS` by direct get (creates no consumer), preserving
    /// [`BusError::Unreachable`] on timeout (both when opening the bucket and on direct get).
    pub async fn timers_get(&self, key: &str) -> Result<Option<TimerEntry>> {
        check_kv_key(key)?;
        let store = self.timers_store().await?;
        match live_entry_at(store, &self.url, key).await? {
            Some(e) => {
                check_value_size(key, e.value.len())?;
                Ok(Some(TimerEntry {
                    value: e.value.to_vec(),
                    revision: e.revision,
                    created: e.created.unix_timestamp(),
                    created_nanos: e.created.unix_timestamp_nanos(),
                }))
            }
            None => Ok(None),
        }
    }

    /// Read the current generator epoch record from `HGL_TIMERS`, if present and valid.
    pub async fn timers_epoch(&self) -> Result<Option<FenceEpoch>> {
        let Some(entry) = self.timers_get(TIMER_EPOCH_KEY).await? else {
            return Ok(None);
        };
        serde_json::from_slice(&entry.value)
            .map(Some)
            .map_err(|e| BusError::Nats(format!("decoding {KV_TIMERS}/{TIMER_EPOCH_KEY}: {e}")))
    }

    /// List live record keys in `HGL_TIMERS` starting with `prefix`, sorted, without
    /// creating any consumer on `KV_HGL_TIMERS` (TIMER-19: uses `STREAM.INFO` with a
    /// subject filter and direct gets). Internal fence keys (`epoch`, `epoch.p`, `inc.*`)
    /// are omitted.
    pub async fn timers_keys(&self, prefix: &str) -> Result<Vec<String>> {
        let store = self.timers_store().await?;
        let filter = match prefix.strip_suffix('.') {
            Some(base) if !base.is_empty() && check_kv_key(base).is_ok() => format!("{prefix}>"),
            _ => ">".to_string(),
        };
        let mut out = kv_read::keys_by_subject(store, &filter, |key| {
            !is_internal_key(key) && key.starts_with(prefix)
        })
        .await?;
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// Verify that the connected hub server enforces stream-level
    /// `Nats-Expected-Last-Sequence`, combined incarnation subject-sequence assertions,
    /// and `Nats-Expected-Last-Msg-Id` (10070) on `KV_HGL_TIMERS`. Fails closed with
    /// [`BusError::FenceUnsupported`] when a deliberately stale write is accepted or the
    /// server version is below [`crate::FENCE_MIN_SERVER`].
    pub async fn timers_fence_check(&self) -> Result<()> {
        let store = self.timers_store().await?;
        self.stream_fence_check(store, KV_TIMERS, TIMER_PROBE_KEY)
            .await
    }

    pub(crate) async fn timers_fence_check_for(
        &self,
        expected_bucket_id: i128,
    ) -> std::result::Result<(), StreamFenceCheckError> {
        let store = self
            .timers_store()
            .await
            .map_err(StreamFenceCheckError::Other)?;
        self.stream_fence_check_checked(store, KV_TIMERS, TIMER_PROBE_KEY, Some(expected_bucket_id))
            .await
    }

    /// Provision `KV_HGL_TIMERS` idempotently (file-backed, history 5, per-message TTL
    /// enabled). `created` is called once when the bucket is newly made, for `hgl-ai init`'s
    /// grant warning. The former memory stream `HGL_TIMER` and per-registrant consumers
    /// were removed in hgl-ai#1018 (ticks-only scheduler).
    pub async fn provision_timer(&self, mut created: impl FnMut(&'static str)) -> Result<()> {
        // The bucket as its stream config: `allow_message_ttl` and a null
        // `subject_delete_marker_ttl` are stream settings a KV update would turn back
        // (as for the canary, which is also set by its stream).
        let name = format!("KV_{KV_TIMERS}");
        let absent = self.js.get_stream(&name).await.is_err();
        self.js
            .create_or_update_stream(bucket_config())
            .await
            .map_err(|e| nats(&format!("provisioning bucket {KV_TIMERS}"), e))?;
        if absent {
            created(KV_TIMERS);
        }
        Ok(())
    }

    /// Read one schedule's runtime state from `HGL_TIMERS/st.<name>` without creating a
    /// consumer.
    pub async fn schedule_get(&self, name: &TimerName) -> Result<Option<ScheduleState>> {
        let key = schedule_state_key(name);
        let Some(entry) = self.timers_get(&key).await? else {
            return Ok(None);
        };
        serde_json::from_slice(&entry.value)
            .map(Some)
            .map_err(|e| BusError::Nats(format!("decoding {KV_TIMERS}/{key}: {e}")))
    }

    /// List all schedules recorded in `HGL_TIMERS/st.*`, sorted by name, without creating
    /// any consumer.
    pub async fn schedule_list(&self) -> Result<Vec<ScheduleState>> {
        let keys = self.timers_keys(STATE_PREFIX).await?;
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(entry) = self.timers_get(&key).await? {
                match serde_json::from_slice::<ScheduleState>(&entry.value) {
                    Ok(st) => out.push(st),
                    Err(e) => {
                        tracing::warn!("skipping malformed {KV_TIMERS}/{key}: {e}");
                    }
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Read the scheduler's heartbeat from `HGL_TIMERS/hb`, if present.
    pub async fn scheduler_hb(&self) -> Result<Option<Hb>> {
        let Some(entry) = self.timers_get(HB_KEY).await? else {
            return Ok(None);
        };
        serde_json::from_slice(&entry.value)
            .map(Some)
            .map_err(|e| BusError::Nats(format!("decoding {KV_TIMERS}/{HB_KEY}: {e}")))
    }

    /// Read one dynamic schedule definition from `HGL_STATE/schedule.def.<name>` by direct
    /// get (no consumer).
    pub async fn schedule_def_get(&self, name: &TimerName) -> Result<Option<ScheduleDef>> {
        let key = schedule_def_key(name);
        let store = self.store(&self.state, hgl_ai_proto::KV_STATE).await?;
        let Some(entry) = live_entry_at(store, &self.url, &key).await? else {
            return Ok(None);
        };
        check_value_size(&key, entry.value.len())?;
        serde_json::from_slice(&entry.value)
            .map(Some)
            .map_err(|e| BusError::Nats(format!("decoding HGL_STATE/{key}: {e}")))
    }

    /// List all dynamic schedule definitions from `HGL_STATE/schedule.def.*` via
    /// `STREAM.INFO` + direct get (no consumer, works for `Role::Scheduler`), preserving
    /// the names of any live malformed/invalid keys so reconciliation does not delete
    /// existing schedule state.
    pub async fn schedule_defs_snapshot(&self) -> Result<ScheduleDefsSnapshot> {
        let store = self.store(&self.state, hgl_ai_proto::KV_STATE).await?;
        let keys = kv_read::keys_by_subject(store, &format!("{SCHEDULE_DEF_PREFIX}>"), |k| {
            k.starts_with(SCHEDULE_DEF_PREFIX)
        })
        .await?;
        let mut out = ScheduleDefsSnapshot::default();
        for key in keys {
            let Some(raw_name) = key.strip_prefix(SCHEDULE_DEF_PREFIX) else {
                continue;
            };
            let Ok(key_name) = TimerName::new(raw_name) else {
                tracing::warn!("skipping schedule definition with invalid key HGL_STATE/{key}");
                continue;
            };
            if let Some(entry) = live_entry_at(store, &self.url, &key).await? {
                if let Err(e) = check_value_size(&key, entry.value.len()) {
                    tracing::warn!("skipping oversized schedule definition HGL_STATE/{key}: {e}");
                    out.malformed.insert(key_name);
                    continue;
                }
                match serde_json::from_slice::<ScheduleDef>(&entry.value) {
                    Ok(def) if def.name == key_name && def.check().is_ok() => out.valid.push(def),
                    Ok(def) if def.name != key_name => {
                        tracing::warn!(
                            "skipping schedule definition HGL_STATE/{key}: name {:?} does not match key",
                            def.name.as_str()
                        );
                        out.malformed.insert(key_name);
                    }
                    Ok(_) => {
                        tracing::warn!("skipping invalid schedule definition HGL_STATE/{key}");
                        out.malformed.insert(key_name);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "skipping malformed schedule definition HGL_STATE/{key}: {e}"
                        );
                        out.malformed.insert(key_name);
                    }
                }
            }
        }
        out.valid.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// List all valid dynamic schedule definitions from `HGL_STATE/schedule.def.*` via
    /// `STREAM.INFO` + direct get (no consumer, works for `Role::Scheduler`).
    pub async fn schedule_defs(&self) -> Result<Vec<ScheduleDef>> {
        self.schedule_defs_snapshot().await.map(|s| s.valid)
    }

    /// Write a dynamic schedule definition to `HGL_STATE/schedule.def.<name>` (controller,
    /// console/owner, or admin only).
    pub async fn schedule_def_put(&self, def: &ScheduleDef) -> Result<u64> {
        def.check()
            .map_err(|e| BusError::Nats(format!("invalid schedule definition: {e}")))?;
        let key = schedule_def_key(&def.name);
        check_kv_key(&key)?;
        let value = serde_json::to_vec(def)
            .map_err(|e| BusError::Nats(format!("encoding schedule definition: {e}")))?;
        check_value_size(&key, value.len())?;
        let store = self.store(&self.state, hgl_ai_proto::KV_STATE).await?;
        self.guarded(&self.kv_subject(hgl_ai_proto::KV_STATE, &key), async {
            store
                .put(&key, value.into())
                .await
                .map_err(|e| nats(&format!("writing state {key}"), e))
        })
        .await
    }

    /// Remove a dynamic schedule definition from `HGL_STATE/schedule.def.<name>` and clean
    /// up any live trigger request `HGL_STATE/schedule.trigger.<name>` (controller,
    /// console/owner, or admin only).
    pub async fn schedule_def_del(&self, name: &TimerName) -> Result<()> {
        let key = schedule_def_key(name);
        check_kv_key(&key)?;
        let trigger_key = schedule_trigger_key(name);
        check_kv_key(&trigger_key)?;
        let store = self.store(&self.state, hgl_ai_proto::KV_STATE).await?;
        self.guarded(&self.kv_subject(hgl_ai_proto::KV_STATE, &key), async {
            store
                .delete(&key)
                .await
                .map_err(|e| nats(&format!("deleting state {key}"), e))
        })
        .await?;
        if live_entry_at(store, &self.url, &trigger_key)
            .await?
            .is_some()
        {
            let _ = self
                .guarded(
                    &self.kv_subject(hgl_ai_proto::KV_STATE, &trigger_key),
                    async {
                        store
                            .delete(&trigger_key)
                            .await
                            .map_err(|e| nats(&format!("deleting state {trigger_key}"), e))
                    },
                )
                .await;
        }
        Ok(())
    }

    /// List all manual trigger requests from `HGL_STATE/schedule.trigger.*` via
    /// `STREAM.INFO` + direct get (no consumer, works for `Role::Scheduler`).
    pub async fn schedule_triggers(&self) -> Result<Vec<(TimerName, TriggerRequest)>> {
        let store = self.store(&self.state, hgl_ai_proto::KV_STATE).await?;
        let keys = kv_read::keys_by_subject(store, &format!("{SCHEDULE_TRIGGER_PREFIX}>"), |k| {
            k.starts_with(SCHEDULE_TRIGGER_PREFIX)
        })
        .await?;
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            let Some(raw_name) = key.strip_prefix(SCHEDULE_TRIGGER_PREFIX) else {
                continue;
            };
            let Ok(name) = TimerName::new(raw_name) else {
                continue;
            };
            if let Some(entry) = live_entry_at(store, &self.url, &key).await? {
                check_value_size(&key, entry.value.len())?;
                match serde_json::from_slice::<TriggerRequest>(&entry.value) {
                    Ok(req) if req.check().is_ok() => out.push((name, req)),
                    Ok(_) => tracing::warn!("skipping invalid trigger request HGL_STATE/{key}"),
                    Err(e) => {
                        tracing::warn!("skipping malformed trigger request HGL_STATE/{key}: {e}")
                    }
                }
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// Write a manual trigger request to `HGL_STATE/schedule.trigger.<name>` (controller,
    /// console/owner, or admin only).
    ///
    /// Explicit overwrite semantics: there is one trigger slot per schedule, so concurrent
    /// calls before the scheduler's next step overwrite each other (last-writer-wins) and
    /// coalesce into a single manual tick.
    pub async fn schedule_trigger_put(
        &self,
        name: &TimerName,
        req: &TriggerRequest,
    ) -> Result<u64> {
        req.check()
            .map_err(|e| BusError::Nats(format!("invalid trigger request: {e}")))?;
        let key = schedule_trigger_key(name);
        check_kv_key(&key)?;
        let value = serde_json::to_vec(req)
            .map_err(|e| BusError::Nats(format!("encoding trigger request: {e}")))?;
        check_value_size(&key, value.len())?;
        let store = self.store(&self.state, hgl_ai_proto::KV_STATE).await?;
        self.guarded(&self.kv_subject(hgl_ai_proto::KV_STATE, &key), async {
            store
                .put(&key, value.into())
                .await
                .map_err(|e| nats(&format!("writing state {key}"), e))
        })
        .await
    }
}

/// Fenced writer handle for `HGL_TIMERS`, backed by the [`TIMER_GENERATOR_LEASE`] lease
/// and the `HGL_TIMERS` epoch (TIMER-18, TIMER-22).
///
/// Every write, delete, and TTL-limited `req` purge asserts the stream-level
/// `Nats-Expected-Last-Sequence` and the permanent incarnation anchor of `KV_HGL_TIMERS`
/// and advances the token on commit. Once any write is refused ([`BusError::Fenced`]),
/// gets no answer ([`BusError::Unreachable`]), or observes a changed bucket identity or
/// lost lease ([`BusError::LeaseLost`]), the handle stops (`is_stopped() == true`) and
/// refuses every subsequent write without contacting the store. If a confirmation expires
/// or an earlier [`TimerStore::refresh`] was unanswered, subsequent writes reconfirm lease
/// ownership before publishing.
pub struct TimerStore {
    lease: Lease,
    locks_identity: i128,
    timers_identity: i128,
    locks_max_age: Duration,
    generation: u64,
    epoch: FenceEpoch,
    inc_subject: String,
    inc_seq: u64,
    token: Option<u64>,
    lease_confirmed: bool,
    confirmed_until: Option<Instant>,
}

impl std::fmt::Debug for TimerStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TimerStore")
            .field("holder", &self.epoch.holder)
            .field("generation", &self.generation)
            .field("locks_identity", &self.locks_identity)
            .field("timers_identity", &self.timers_identity)
            .field("token", &self.token)
            .field("lease_confirmed", &self.lease_confirmed)
            .finish()
    }
}

impl TimerStore {
    /// Try once to acquire [`TIMER_GENERATOR_LEASE`] and install the `HGL_TIMERS` epoch.
    /// Fails with [`BusError::Held`] when another generator currently holds the lease.
    pub async fn try_acquire(bus: &Bus, holder: &str) -> Result<Self> {
        let lease = bus.lock_acquire(TIMER_GENERATOR_LEASE, holder).await?;
        Self::from_lease(bus, lease).await
    }

    /// Acquire [`TIMER_GENERATOR_LEASE`] and install the `HGL_TIMERS` epoch, waiting up to
    /// `wait` while another generator holds it.
    pub async fn acquire(bus: &Bus, holder: &str, wait: Duration) -> Result<Self> {
        Self::acquire_with_poll(bus, holder, wait, GENERATOR_POLL).await
    }

    /// [`TimerStore::acquire`] with an explicit poll interval while contending on the lease.
    pub async fn acquire_with_poll(
        bus: &Bus,
        holder: &str,
        wait: Duration,
        poll: Duration,
    ) -> Result<Self> {
        Self::retry_held(wait, poll, || Self::try_acquire(bus, holder)).await
    }

    async fn retry_held<T, F: Future<Output = Result<T>>>(
        wait: Duration,
        poll: Duration,
        mut attempt: impl FnMut() -> F,
    ) -> Result<T> {
        let poll = if poll.is_zero() {
            Duration::from_millis(50)
        } else {
            poll
        };
        let start = Instant::now();
        loop {
            match attempt().await {
                Ok(store) => return Ok(store),
                Err(e @ BusError::Held { .. }) => {
                    let elapsed = start.elapsed();
                    if elapsed >= wait {
                        return Err(e);
                    }
                    tokio::time::sleep(poll.min(wait - elapsed)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Install the `HGL_TIMERS` epoch for an already-acquired [`TIMER_GENERATOR_LEASE`]
    /// lease. The epoch's holder is derived from `lease.record().holder`, and `bus` must
    /// point to the same `HGL_LOCKS` bucket holding `lease` before anything is written to
    /// `HGL_TIMERS`. If epoch installation fails, the lease is released (only if still
    /// ours) before returning the error.
    pub async fn from_lease(bus: &Bus, mut lease: Lease) -> Result<Self> {
        if lease.name() != TIMER_GENERATOR_LEASE {
            let name = lease.name().to_string();
            let _ = lease.release().await;
            return Err(BusError::Nats(format!(
                "timer store requires lease {TIMER_GENERATOR_LEASE}, got {name}"
            )));
        }
        let store = match bus.timers_store().await {
            Ok(s) => s,
            Err(e) => {
                let _ = lease.release().await;
                return Err(e);
            }
        };
        match bus
            .install_stream_epoch(
                store,
                KV_TIMERS,
                TIMER_EPOCH_KEY,
                TIMER_PROBE_KEY,
                &mut lease,
            )
            .await
        {
            Ok(installed) => {
                let locks_identity = lease.identity();
                let generation = lease.generation();
                Ok(Self {
                    lease,
                    locks_identity,
                    timers_identity: installed.bucket_identity,
                    locks_max_age: installed.locks_max_age,
                    generation,
                    epoch: installed.epoch,
                    inc_subject: installed.inc_subject,
                    inc_seq: installed.inc_seq,
                    token: Some(installed.seq),
                    lease_confirmed: true,
                    confirmed_until: installed.confirmed_until,
                })
            }
            Err(e) => {
                let _ = lease.release().await;
                Err(e)
            }
        }
    }

    pub fn holder(&self) -> &str {
        &self.epoch.holder
    }

    /// The `HGL_LOCKS` revision that created this holder's lease.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The `HGL_LOCKS` stream identity this handle is bound to.
    pub fn locks_identity(&self) -> i128 {
        self.locks_identity
    }

    /// The `HGL_TIMERS` stream identity this handle is bound to (used for TIMER-4 `gen`).
    pub fn timers_identity(&self) -> i128 {
        self.timers_identity
    }

    pub fn epoch(&self) -> &FenceEpoch {
        &self.epoch
    }

    /// Current stream-sequence fence token, or `None` once the holder has stopped.
    pub fn token(&self) -> Option<u64> {
        self.token
    }

    /// Whether this handle has stopped (fenced out, lease lost, or unanswered write).
    pub fn is_stopped(&self) -> bool {
        self.token.is_none()
    }

    pub fn lease_record(&self) -> &LockRecord {
        self.lease.record()
    }

    /// Refresh the underlying `timer.generator` lease in `HGL_LOCKS`. Fails with
    /// [`BusError::LeaseLost`] if the handle has already stopped, if the lease expired or
    /// was taken, if `HGL_LOCKS` was recreated, or if the refresh reply outlived the
    /// lease's `max_age`. An unanswered refresh (`Unreachable`) clears the confirmed flag
    /// so no write can proceed until ownership is confirmed again.
    pub async fn refresh(&mut self) -> Result<()> {
        if self.is_stopped() {
            return Err(self.lost());
        }
        self.lease_confirmed = false;
        self.confirmed_until = None;
        let started = Instant::now();
        match self.lease.refresh().await {
            Ok(()) => {
                let deadline =
                    (self.locks_max_age > Duration::ZERO).then(|| started + self.locks_max_age);
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    self.stop();
                    return Err(self.lost());
                }
                self.lease_confirmed = true;
                self.confirmed_until = deadline;
                Ok(())
            }
            Err(e @ BusError::LeaseLost { .. }) => {
                self.stop();
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// Stop this handle and release the `timer.generator` lease if it is still ours.
    pub async fn release(mut self) -> Result<bool> {
        self.stop();
        self.lease.release().await
    }

    /// Fenced write of `value` to `key` in `HGL_TIMERS`. Returns the committed stream
    /// sequence (the new revision and next fence token).
    pub async fn put(&mut self, bus: &Bus, key: &str, value: &[u8]) -> Result<u64> {
        check_record_key(key)?;
        check_value_size(key, value.len())?;
        self.fenced_write(bus, key, KvWrite::Put(value)).await
    }

    /// Fenced delete (purge without marker TTL) of a non-`req` key in `HGL_TIMERS` (`def`,
    /// `st`, `win`, etc.). Rejects `req.*` keys: use [`TimerStore::purge_req`] so `req`
    /// markers always carry a TTL (TIMER-22). Returns the committed stream sequence.
    pub async fn delete(&mut self, bus: &Bus, key: &str) -> Result<u64> {
        check_deletable_key(key)?;
        self.fenced_write(bus, key, KvWrite::Purge { marker_ttl: None })
            .await
    }

    /// Fenced purge of a `req.<requester>.<id>` key with the standard 1 h marker TTL
    /// (TIMER-22). Returns the committed stream sequence.
    pub async fn purge_req(&mut self, bus: &Bus, key: &str) -> Result<u64> {
        self.purge_req_with_ttl(bus, key, REQ_PURGE_TTL).await
    }

    /// Fenced purge of a `req.<requester>.<id>` key with an explicit marker TTL (`>= 1s`,
    /// whole seconds).
    pub async fn purge_req_with_ttl(&mut self, bus: &Bus, key: &str, ttl: Duration) -> Result<u64> {
        check_req_key(key)?;
        format_nats_ttl(ttl)?;
        self.fenced_write(
            bus,
            key,
            KvWrite::Purge {
                marker_ttl: Some(ttl),
            },
        )
        .await
    }

    fn confirmation_expired(&self) -> bool {
        !self.lease_confirmed || self.confirmed_until.is_some_and(|d| Instant::now() >= d)
    }

    async fn fenced_write(&mut self, bus: &Bus, key: &str, write: KvWrite<'_>) -> Result<u64> {
        let Some(token) = self.token else {
            return Err(self.lost());
        };
        if self.confirmation_expired() {
            self.refresh().await?;
        }
        if bus.locks_identity().await? != self.locks_identity
            || bus.timers_identity().await? != self.timers_identity
        {
            self.stop();
            return Err(self.lost());
        }
        // Zero network calls on the server already checked; re-verifies after a reconnect
        // to a different server id or on an uncached `Bus` while pinned strictly to this
        // handle's `timers_identity`. Any observed bucket replacement immediately stops
        // this handle and returns `LeaseLost` without a follow-up `STREAM.INFO`.
        match bus.timers_fence_check_for(self.timers_identity).await {
            Ok(()) => {}
            Err(StreamFenceCheckError::BucketReplaced) => {
                self.stop();
                return Err(self.lost());
            }
            Err(StreamFenceCheckError::Other(e)) => return Err(e),
        }
        // Re-check the confirmation deadline after the awaited reads above.
        if self.confirmation_expired() {
            self.refresh().await?;
        }
        let confirmed_until = self.confirmed_until;
        // Clear the token before publishing: a refusal or an unanswered write leaves this
        // holder stopped, so no later write can proceed with an unknown or stale token.
        self.stop();
        let next_msg_id = stream_msg_id(self.timers_identity, self.generation, token + 1);
        let next = match bus
            .stream_fenced_write(
                KV_TIMERS,
                key,
                write,
                token,
                (&self.inc_subject, self.inc_seq),
                &next_msg_id,
            )
            .await
        {
            Ok(seq) => seq,
            Err(e @ BusError::Fenced { .. }) => {
                if matches!(bus.locks_identity().await, Ok(id) if id != self.locks_identity)
                    || matches!(bus.timers_identity().await, Ok(id) if id != self.timers_identity)
                {
                    return Err(self.lost());
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        if bus.locks_identity().await? != self.locks_identity
            || bus.timers_identity().await? != self.timers_identity
        {
            return Err(self.lost());
        }
        self.token = Some(next);
        self.lease_confirmed = true;
        self.confirmed_until = confirmed_until;
        Ok(next)
    }

    fn stop(&mut self) {
        self.token = None;
        self.lease_confirmed = false;
        self.confirmed_until = None;
    }

    fn lost(&self) -> BusError {
        BusError::LeaseLost {
            name: TIMER_GENERATOR_LEASE.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn contention_retries_at_the_interval_and_at_the_remaining_budget() {
        let attempts = std::cell::Cell::new(0);
        let held = || {
            attempts.set(attempts.get() + 1);
            std::future::ready(Err::<(), _>(BusError::Held {
                name: TIMER_GENERATOR_LEASE.into(),
                holder: "first".into(),
                since: "start".into(),
            }))
        };
        let tick = Duration::from_millis(1);
        let acquire = TimerStore::retry_held(15 * tick, 10 * tick, held);
        tokio::pin!(acquire);
        assert!(futures::poll!(&mut acquire).is_pending());
        tokio::time::advance(9 * tick).await;
        assert!(futures::poll!(&mut acquire).is_pending());
        assert_eq!(attempts.get(), 1);
        tokio::time::advance(tick).await;
        assert!(futures::poll!(&mut acquire).is_pending());
        assert_eq!(attempts.get(), 2);
        tokio::time::advance(4 * tick).await;
        assert!(futures::poll!(&mut acquire).is_pending());
        assert_eq!(attempts.get(), 2);
        tokio::time::advance(tick).await;
        assert!(matches!(
            futures::poll!(&mut acquire),
            std::task::Poll::Ready(Err(BusError::Held { .. }))
        ));
        assert_eq!(attempts.get(), 3);
    }

    #[test]
    fn bucket_config_matches_section_10_3() {
        let cfg = bucket_config();
        assert_eq!(cfg.name, "KV_HGL_TIMERS");
        assert_eq!(cfg.subjects, vec!["$KV.HGL_TIMERS.>"]);
        assert_eq!(cfg.storage, stream::StorageType::File);
        assert_eq!(cfg.max_messages_per_subject, 5);
        assert_eq!(cfg.max_age, Duration::ZERO);
        assert!(cfg.allow_rollup);
        assert!(cfg.allow_direct);
        assert!(cfg.allow_message_ttl);
        assert_eq!(cfg.subject_delete_marker_ttl, None);
        assert!(cfg.deny_delete);
        assert!(!cfg.deny_purge);
    }

    #[test]
    fn record_deletable_and_req_key_validation() {
        for ok in [
            "def.coord.train-hgl-ai",
            "st.coord.train-hgl-ai",
            "win.coord.deepseek-peak",
            "req.coord.r-123",
            "act.train-runner",
            "hb",
        ] {
            assert!(check_record_key(ok).is_ok(), "{ok}");
        }
        for bad in [
            "epoch", "epoch.p", "inc", "inc.123", "", ".a", "a.", "a..b", "a*", "a>",
        ] {
            assert!(check_record_key(bad).is_err(), "{bad}");
        }
        // Generic delete accepts non-req keys and rejects req.* keys (TIMER-22).
        for ok in [
            "def.coord.train-hgl-ai",
            "st.coord.train-hgl-ai",
            "win.coord.deepseek-peak",
            "hb",
        ] {
            assert!(check_deletable_key(ok).is_ok(), "{ok}");
        }
        for bad in [
            "req",
            "req.alice",
            "req.alice.r1",
            "epoch",
            "epoch.p",
            "inc",
            "inc.123",
        ] {
            assert!(check_deletable_key(bad).is_err(), "{bad}");
        }
        assert!(check_req_key("req.alice.r1").is_ok());
        assert!(check_req_key("req.alice.r1.part").is_ok());
        for bad in ["req.alice", "req.", "st.alice.t1", "def.alice.t1", "epoch"] {
            assert!(check_req_key(bad).is_err(), "{bad}");
        }
    }
}
