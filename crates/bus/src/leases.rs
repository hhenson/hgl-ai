use super::*;
use hgl_ai_proto::capacity::{self, Assignment};

const STARTS: &str = "_dispatch.starts";

fn completion_key(seat: &Seat, task: &TaskKey, stream: i128, seq: u64) -> String {
    format!("{}.assign.{stream}.{seq}.done", ended_key(seat, task))
}

fn buffered_key(seat: &Seat, task: &TaskKey, stamp: DeliveryStamp, token: &str) -> String {
    use sha2::{Digest, Sha256};
    // A delayed writer cannot replace a successor's marker. Keep the
    // acquisition token itself out of keys, logs and watch subjects.
    format!(
        "{}.buffer.{}.{}.{:x}",
        ended_key(seat, task).to_ascii_lowercase(),
        stamp.stream_created,
        stamp.seq,
        Sha256::digest(token)
    )
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredEnd {
    #[serde(flatten)]
    record: EndedRecord,
    /// HGL_NOTES creation time, fixed before the first write attempt.
    #[serde(default)]
    stream: Option<i128>,
}

impl StoredEnd {
    fn origin(&self, entry: &kv::Entry) -> i128 {
        self.stream
            .unwrap_or_else(|| entry.created.unix_timestamp_nanos())
    }
}

/// A headerless completion is evidence only while we can still prove the
/// stream interval. Read the marker first, then verify that the delivery's
/// stream is still live. Bind just that revision before settling the inbox.
pub(super) async fn bind_completion(
    js: &jetstream::Context,
    seat: &Seat,
    task: &TaskKey,
    delivery: DeliveryStamp,
) -> Result<()> {
    let key = format!("{}.assign", ended_key(seat, task));
    let store = js
        .get_key_value(KV_ENDED)
        .await
        .map_err(|e| missing(KV_ENDED, e))?;
    let Some((entry, mut marker)) = unbound_completion(js, &store, &key, delivery).await? else {
        return Ok(());
    };
    marker.stream = Some(delivery.stream_created);
    let bytes = serde_json::to_vec(&marker).map_err(|e| nats("encoding completion", e))?;
    match store.update(&key, bytes.into(), entry.revision).await {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => Ok(()),
        Err(e) => Err(nats("binding assignment completion", e)),
    }
}

/// An older bridge's marker without a stream, for `delivery`'s sequence,
/// written after `delivery`'s stream was created while that stream is still
/// the live one (PROTO §8). A timestamp alone cannot prove the generation.
async fn unbound_completion(
    js: &jetstream::Context,
    store: &kv::Store,
    key: &str,
    delivery: DeliveryStamp,
) -> Result<Option<(kv::Entry, StoredEnd)>> {
    let Some(entry) = live_entry(store, key).await? else {
        return Ok(None);
    };
    let Ok(marker) = serde_json::from_slice::<StoredEnd>(&entry.value) else {
        return Ok(None);
    };
    if marker.stream.is_some()
        || marker.record.seq != delivery.seq
        || entry.created.unix_timestamp_nanos() < delivery.stream_created
    {
        return Ok(None);
    }
    let stream = js
        .get_stream(STREAM_NOTES)
        .await
        .map_err(|e| missing(STREAM_NOTES, e))?;
    if stream.cached_info().created.unix_timestamp_nanos() != delivery.stream_created {
        return Ok(None);
    }
    Ok(Some((entry, marker)))
}

/// Seat and builder lease timing, from `HGL_LOCKS`' `max_age` (PROTO-6): written every `every`
/// (the heartbeat, or a sixth of `max_age` when that is shorter), each attempt bounded by
/// `every`. A lease not refreshed for `deadline` (half of `max_age`) stops its holder
/// before the lease expires.
#[derive(Debug, Clone, Copy)]
pub struct LeaseTiming {
    pub every: Duration,
    pub deadline: Duration,
}

impl LeaseTiming {
    pub fn of(max_age: Duration, heartbeat: Duration) -> LeaseTiming {
        LeaseTiming {
            every: heartbeat.min(max_age / 6).max(Duration::from_millis(50)),
            deadline: max_age / 2,
        }
    }
}

/// The observed generation of a lease. Recovery can only delete that revision.
pub struct LockSnapshot(pub(crate) Lease);

impl LockSnapshot {
    pub fn holder(&self) -> &str {
        &self.0.record.holder
    }

    pub async fn release_unchanged(self) -> Result<bool> {
        self.0.release_revision(false).await
    }
}

/// The landing fence covers both this intent and the train. For a paired
/// edit the train write commits the decision, then the preference follows.
#[derive(serde::Serialize, serde::Deserialize)]
pub enum QueueWrite {
    Train,
    Preference {
        revision: u64,
    },
    Reorder {
        revision: u64,
        order: String,
        /// Recovery first moves the landing fence, retaining the original
        /// intent revision so another restart can still decide the outcome.
        prepared: Option<u64>,
    },
}

impl QueueWrite {
    pub fn key(repo: &str) -> String {
        format!("landing.{repo}.q")
    }
}

impl Bus {
    /// Take the lease `name` for `holder` if nobody holds it (create-if-absent: of
    /// concurrent callers on any host, one wins). Fails with [`BusError::Held`], naming
    /// the holder, when it is held. The caller refreshes it well within the bucket's
    /// `max_age` and releases it when done.
    pub async fn lock_acquire(&self, name: &str, holder: &str) -> Result<Lease> {
        check_kv_key(name)?;
        let store = self.store(&self.locks, KV_LOCKS).await?;
        Box::pin(self.check_reservation(name)).await?;
        let record = LockRecord {
            holder: holder.to_string(),
            acquired_at: utc_now_stamp(),
            token: lease_token(),
        };
        let value: bytes::Bytes = serde_json::to_vec(&record)
            .map_err(|e| nats(&format!("encoding lease {name}"), e))?
            .into();
        let identity = stream_identity(store, &self.url).await?;
        match store.create(name, value.clone()).await {
            Ok(revision) => {
                Box::pin(self.admit_lease(Lease {
                    store: store.clone(),
                    url: self.url.clone(),
                    name: name.to_string(),
                    record,
                    value,
                    generation: revision,
                    revision,
                    identity: same_identity(store, &self.url, name, identity).await?,
                }))
                .await
            }
            Err(e) if e.kind() == kv::CreateErrorKind::AlreadyExists => {
                let held = live_entry(store, name)
                    .await?
                    .and_then(|e| serde_json::from_slice::<LockRecord>(&e.value).ok());
                Err(BusError::Held {
                    name: name.to_string(),
                    holder: held
                        .as_ref()
                        .map_or_else(|| "another holder".to_string(), |r| r.holder.clone()),
                    since: held.map_or_else(|| "just now".to_string(), |r| r.acquired_at),
                })
            }
            Err(e) => Err(nats(&format!("taking lease {name}"), e)),
        }
    }

    /// Take over the lease `name` from `stale`, a holder the caller knows is dead (a
    /// compare-and-set at the revision it holds, so of concurrent callers one wins). Fails
    /// with [`BusError::Held`] when someone other than `stale` holds it; a lease that went
    /// in the meantime is taken as by [`Bus::lock_acquire`].
    pub async fn lock_take_over(&self, name: &str, holder: &str, stale: &str) -> Result<Lease> {
        check_kv_key(name)?;
        let store = self.store(&self.locks, KV_LOCKS).await?;
        let Some(entry) = live_entry(store, name).await? else {
            return self.lock_acquire(name, holder).await;
        };
        let held = serde_json::from_slice::<LockRecord>(&entry.value).ok();
        let held_by = |r: &Option<LockRecord>| BusError::Held {
            name: name.to_string(),
            holder: r
                .as_ref()
                .map_or_else(|| "another holder".to_string(), |r| r.holder.clone()),
            since: r
                .as_ref()
                .map_or_else(|| "just now".to_string(), |r| r.acquired_at.clone()),
        };
        if held.as_ref().map(|r| r.holder.as_str()) != Some(stale) {
            return Err(held_by(&held));
        }
        Box::pin(self.check_reservation(name)).await?;
        let record = LockRecord {
            holder: holder.to_string(),
            acquired_at: utc_now_stamp(),
            token: lease_token(),
        };
        let value: bytes::Bytes = serde_json::to_vec(&record)
            .map_err(|e| nats(&format!("encoding lease {name}"), e))?
            .into();
        let identity = stream_identity(store, &self.url).await?;
        match store.update(name, value.clone(), entry.revision).await {
            Ok(revision) => {
                Box::pin(self.admit_lease(Lease {
                    store: store.clone(),
                    url: self.url.clone(),
                    name: name.to_string(),
                    record,
                    value,
                    generation: revision,
                    revision,
                    identity: same_identity(store, &self.url, name, identity).await?,
                }))
                .await
            }
            Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => {
                let now = live_entry(store, name)
                    .await?
                    .and_then(|e| serde_json::from_slice::<LockRecord>(&e.value).ok());
                Err(held_by(&now))
            }
            Err(e) => Err(nats(&format!("taking over lease {name}"), e)),
        }
    }

    async fn admit_lease(&self, lease: Lease) -> Result<Lease> {
        if let Err(e) = self.check_reservation(lease.name()).await {
            lease.release().await?;
            return Err(e);
        }
        if let Some(repo) = lease
            .name()
            .strip_prefix("lock.gate.ahead.")
            .or_else(|| lease.name().strip_prefix("lock.land."))
            && let Err(e) = self.fence_order_edit(repo).await
        {
            lease.release().await?;
            return Err(e);
        }
        Ok(lease)
    }

    /// Called before either successor can inspect the order. Replacing or
    /// clearing the intent moves the same landing fence as the train write.
    /// A paused writer therefore cannot commit a train behind its successor.
    async fn fence_order_edit(&self, repo: &str) -> Result<()> {
        let key = QueueWrite::key(repo);
        let Some(marker) = self.state_get(&key).await? else {
            return Ok(());
        };
        let pending: QueueWrite =
            serde_json::from_str(&marker.value).map_err(|e| nats("reading queue write", e))?;
        let mut clear = marker.revision;
        let preference = format!("train.order.{repo}");
        match pending {
            QueueWrite::Train => {}
            QueueWrite::Preference { revision } => {
                // No train change. Invalidate an outstanding preference CAS
                // without changing its contents, even after a tombstone.
                let (entry, current) = self.state_last(&preference).await?;
                if current == revision {
                    let value = entry.as_ref().map_or(" ", |e| e.value.as_str());
                    self.state_replace(&preference, value, revision).await?;
                }
            }
            QueueWrite::Reorder {
                revision,
                order,
                prepared,
            } => {
                let start = prepared.unwrap_or(marker.revision);
                if prepared.is_none() {
                    let settling = QueueWrite::Reorder {
                        revision,
                        order: order.clone(),
                        prepared: Some(start),
                    };
                    clear = self
                        .state_replace(
                            &key,
                            &serde_json::to_string(&settling).expect("queue intent encodes"),
                            marker.revision,
                        )
                        .await?;
                }
                // The old train write either preceded the fence or lost it.
                // Only the first outcome can have a pending preference CAS.
                let (_, train) = self.state_last(&format!("landing.{repo}.t")).await?;
                if train > start {
                    // A second recovery could have already aborted this edit
                    // and admitted another train. Bind the observed train to
                    // this intent before attempting the preference CAS.
                    if self.state_last(&key).await?.1 != clear {
                        return Err(BusError::Conflict {
                            key,
                            expected: clear,
                        });
                    }
                    let (entry, current) = self.state_last(&preference).await?;
                    if current == revision {
                        self.state_replace(&preference, &order, revision).await?;
                    } else if entry.is_none_or(|e| e.value != order) {
                        return Err(BusError::Conflict {
                            key: preference,
                            expected: revision,
                        });
                    }
                }
            }
        }
        self.state_update(&key, "", clear).await?;
        Ok(())
    }

    /// The identity of `HGL_LOCKS` now: the creation time of its stream (nanoseconds),
    /// read fresh. A bucket made again (or a fresh store) has another, though its revisions
    /// start again and may repeat a lease's.
    /// No answer in time is the hub unreachable (exit 10).
    pub async fn locks_identity(&self) -> Result<i128> {
        let store = self.store(&self.locks, KV_LOCKS).await?;
        stream_identity(store, &self.url).await
    }

    /// How long a lease in `HGL_LOCKS` lives without a refresh: the bucket's `max_age`,
    /// read fresh from `STREAM.INFO` (preserving `Unreachable` on timeout).
    pub async fn locks_max_age(&self) -> Result<Duration> {
        let store = self.store(&self.locks, KV_LOCKS).await?;
        stream_max_age(store, &self.url).await
    }

    /// Who holds the lease `name` now, if anyone.
    pub async fn lock_get(&self, name: &str) -> Result<Option<LockRecord>> {
        check_kv_key(name)?;
        let store = self.store(&self.locks, KV_LOCKS).await?;
        Ok(live_entry_at(store, &self.url, name).await?.map(|e| {
            serde_json::from_slice(&e.value).unwrap_or_else(|_| LockRecord {
                holder: "another holder".into(),
                acquired_at: "an unknown time".into(),
                token: String::new(),
            })
        }))
    }

    /// Inspect a lease for recovery. Its revision and bucket identity fence the delete.
    pub async fn lock_snapshot(&self, name: &str) -> Result<Option<LockSnapshot>> {
        check_kv_key(name)?;
        let store = self.store(&self.locks, KV_LOCKS).await?;
        let identity = stream_identity(store, &self.url).await?;
        let Some(entry) = live_entry(store, name).await? else {
            return Ok(None);
        };
        let record = serde_json::from_slice(&entry.value)
            .map_err(|_| BusError::Nats("unreadable lease record".into()))?;
        Ok(Some(LockSnapshot(Lease {
            store: store.clone(),
            url: self.url.clone(),
            name: name.to_owned(),
            record,
            value: entry.value,
            generation: entry.revision,
            revision: entry.revision,
            identity: same_identity(store, &self.url, name, identity).await?,
        })))
    }

    /// The live keys of `HGL_ENDED` that start with `prefix`, sorted.
    pub async fn ended_keys(&self, prefix: &str) -> Result<Vec<String>> {
        let store = self.store(&self.ended, KV_ENDED).await?;
        keys(self, store, |key| key.starts_with(prefix)).await
    }

    /// The end of `task` for `seat` recorded in `HGL_ENDED`, if any (within the bucket's
    /// `max_age`).
    pub async fn ended_get(&self, seat: &Seat, task: &TaskKey) -> Result<Option<EndedRecord>> {
        Ok(self
            .end_record(ended_key(seat, task))
            .await?
            .map(|(r, _)| r.record))
    }

    /// Sequence and notes stream creation time (legacy markers use KV write time), for readers reconciling recreated notes streams.
    pub async fn ended_marker(&self, seat: &Seat, task: &TaskKey) -> Result<Option<(u64, i128)>> {
        Ok(self
            .end_record(ended_key(seat, task))
            .await?
            .map(|(r, at)| (r.record.seq, at)))
    }

    /// Whether an older bridge's unstamped completion proves `delivery`: the
    /// same sequence, written after its stream was created, which is still
    /// live. A stamped completion counts only through `completed_in_stream`.
    pub async fn legacy_completion(
        &self,
        seat: &Seat,
        task: &TaskKey,
        delivery: DeliveryStamp,
    ) -> Result<bool> {
        let key = format!("{}.assign", ended_key(seat, task));
        check_kv_key(&key)?;
        let store = self.store(&self.ended, KV_ENDED).await?;
        Ok(unbound_completion(&self.js, store, &key, delivery)
            .await?
            .is_some())
    }

    /// Latest clean assignment, independent of the host and its tree. Task
    /// end keys always end in a numeric issue, so the namespaces are disjoint.
    pub async fn assign_done_get(&self, seat: &Seat, task: &TaskKey) -> Result<Option<u64>> {
        Ok(self
            .assign_done_marker(seat, task)
            .await?
            .map(|(seq, _)| seq))
    }

    /// As for `ended_marker`, but for a completed assignment.
    pub async fn assign_done_marker(
        &self,
        seat: &Seat,
        task: &TaskKey,
    ) -> Result<Option<(u64, i128)>> {
        Ok(self
            .end_record(format!("{}.assign", ended_key(seat, task)))
            .await?
            .map(|(r, at)| (r.record.seq, at)))
    }

    /// Leave evidence before buffering, then verify retention. A capacity
    /// reader that sees the note disappear must already see the marker
    /// for any delivery that became runnable.
    pub async fn buffer_handoff(
        &self,
        seat: &Seat,
        task: &TaskKey,
        stamp: DeliveryStamp,
        token: &str,
    ) -> Result<bool> {
        let key = buffered_key(seat, task, stamp, token);
        self.advance_end_record(key.clone(), stamp.seq, Some(stamp.stream_created), None)
            .await?;
        if self
            .handoff_at(seat, task, stamp.seq, stamp.stream_created)
            .await?
        {
            return Ok(true);
        }
        self.store(&self.ended, KV_ENDED)
            .await?
            .purge(&key)
            .await
            .map_err(|e| nats("retiring unqueued handoff", e))?;
        Ok(false)
    }

    pub async fn buffered_handoff(
        &self,
        seat: &Seat,
        task: &TaskKey,
        stamp: DeliveryStamp,
    ) -> Result<bool> {
        let Some(lease) = self.lock_get(&hgl_ai_proto::seat_lock_key(seat)).await? else {
            return Ok(false);
        };
        Ok(!lease.token.is_empty()
            && self
                .end_record(buffered_key(seat, task, stamp, &lease.token))
                .await?
                .is_some())
    }

    /// Handoffs authorized since the last capacity checkpoint. A reader
    /// must include these even if Notes has lost the original delivery.
    pub async fn handoff_starts(&self) -> Result<(Vec<Assignment>, u64)> {
        let store = self.store(&self.ended, KV_ENDED).await?;
        let Some(entry) = live_entry(store, STARTS).await? else {
            return Ok((Vec::new(), 0));
        };
        let starts =
            serde_json::from_slice(&entry.value).map_err(|e| nats("reading handoff starts", e))?;
        Ok((starts, entry.revision))
    }

    /// Only the coordinator calls this, after storing the checkpoint
    /// containing this batch. A concurrent addition keeps the whole batch.
    pub async fn checkpoint_handoff_starts(&self, revision: u64) -> Result<()> {
        if revision == 0 {
            return Ok(());
        }
        let store = self.store(&self.ended, KV_ENDED).await?;
        match store.purge_expect_revision(STARTS, Some(revision)).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => Ok(()),
            Err(e) => Err(nats("retiring checkpointed handoffs", e)),
        }
    }

    /// A retained message can disappear during the remaining dispatch reads.
    /// Reserve its exact position before planning. If the delivery has already
    /// disappeared, only a prior reservation can authorize the live buffer.
    pub async fn reserve_handoffs(
        &self,
        seat: &Seat,
        token: &str,
        handoffs: Vec<(TaskKey, DeliveryStamp)>,
    ) -> Result<Vec<(TaskKey, DeliveryStamp)>> {
        if token.is_empty()
            || self
                .lock_get(&hgl_ai_proto::seat_lock_key(seat))
                .await?
                .is_none_or(|lease| lease.token != token)
        {
            return Ok(handoffs);
        }
        let mut retired = Vec::new();
        for (task, stamp) in handoffs {
            let key = buffered_key(seat, &task, stamp, token);
            if !Box::pin(self.admission_write(KV_ENDED, |commit| {
                self.reserve_handoff(seat, &task, stamp, &key, commit)
            }))
            .await?
            {
                retired.push((task, stamp));
            }
        }
        Ok(retired)
    }

    async fn reserve_handoff(
        &self,
        seat: &Seat,
        task: &TaskKey,
        stamp: DeliveryStamp,
        key: &str,
        commit: notes::AdmissionCommit,
    ) -> Result<bool> {
        if self.end_record(key.to_owned()).await?.is_none() {
            return Ok(false);
        }
        let matches = |a: &Assignment, origin| {
            a.seat == *seat
                && a.task.issue == task.issue
                && a.task.repo.eq_ignore_ascii_case(&task.repo)
                && a.seq == stamp.seq
                && a.stream.or(origin) == Some(stamp.stream_created)
        };
        // Read the starts first. A concurrent checkpoint can only remove
        // them after its own durable write, never in the opposite order.
        let (mut starts, _) = self.handoff_starts().await?;
        if starts.iter().any(|a| matches(a, None)) {
            return Ok(true);
        }
        if let Some(entry) = self.state_get(capacity::KEY).await? {
            let snapshot: capacity::Snapshot = serde_json::from_str(&entry.value)
                .map_err(|e| nats("reading buffered handoff reservation", e))?;
            let origin = snapshot.stream.parse().ok();
            if snapshot.pending.iter().any(|a| matches(a, origin)) {
                return Ok(true);
            }
        }
        let Some(note) = self
            .retained_handoff(seat, task, stamp.seq, stamp.stream_created)
            .await?
        else {
            // A scan may already have read this note. Remove only our own
            // lease's evidence before discarding the last runnable copy.
            commit.write(self, key, &[]).await?;
            return Ok(false);
        };
        starts.push(Assignment {
            stream: Some(stamp.stream_created),
            task: TaskKey {
                repo: hgl_ai_proto::repo_key(&task.repo),
                issue: task.issue,
            },
            seat: seat.clone(),
            seq: stamp.seq,
            branch: note.branch,
            class: note.class,
            in_flight: true,
        });
        let bytes = serde_json::to_vec(&starts).map_err(|e| nats("encoding handoff starts", e))?;
        commit.write(self, STARTS, &bytes).await?;
        Ok(true)
    }

    /// Across replacement only an identified generation is evidence.
    /// A timestamp between two observations can span unseen streams.
    pub async fn completed_in_stream(
        &self,
        seat: &Seat,
        task: &TaskKey,
        seq: u64,
        stream: i128,
    ) -> Result<bool> {
        let matches = |(r, _): (StoredEnd, i128)| r.record.seq == seq && r.stream == Some(stream);
        // Older bridges wrote only the latest clean handoff. A later
        // Sendback may have advanced it while tree repair was blocked.
        if self
            .end_record(format!("{}.assign", ended_key(seat, task)))
            .await?
            .is_some_and(matches)
        {
            return Ok(true);
        }
        Ok(self
            .end_record(completion_key(seat, task, stream, seq))
            .await?
            .is_some_and(matches))
    }

    async fn end_record(&self, key: String) -> Result<Option<(StoredEnd, i128)>> {
        check_kv_key(&key)?;
        let store = self.store(&self.ended, KV_ENDED).await?;
        match live_entry(store, &key).await? {
            Some(e) => serde_json::from_slice::<StoredEnd>(&e.value)
                .map(|stored| {
                    let origin = stored.origin(&e);
                    Some((stored, origin))
                })
                .map_err(|e| nats(&format!("reading ended task {key}"), e)),
            None => Ok(None),
        }
    }

    /// Record in `HGL_ENDED` that `task` ended for `seat` with the note at stream sequence
    /// `seq` (compare-and-set: an end at a later sequence already recorded stands). Returns
    /// the sequence recorded now.
    pub async fn ended_put(&self, seat: &Seat, task: &TaskKey, seq: u64) -> Result<u64> {
        Box::pin(self.admission_write(KV_ENDED, |commit| {
            self.advance_end_record(ended_key(seat, task), seq, None, Some(commit))
        }))
        .await
    }

    /// A completion survives a handover during registry repair and expires
    /// with the same margin over note retention as a task end.
    pub async fn assign_done_put(&self, seat: &Seat, task: &TaskKey, seq: u64) -> Result<u64> {
        self.advance_end_record(format!("{}.assign", ended_key(seat, task)), seq, None, None)
            .await
    }

    /// Record a delivery's end with its original JetStream generation.
    pub async fn ended_delivery(
        &self,
        seat: &Seat,
        task: &TaskKey,
        delivery: DeliveryStamp,
    ) -> Result<u64> {
        Box::pin(self.admission_write(KV_ENDED, |commit| {
            self.advance_end_record(
                ended_key(seat, task),
                delivery.seq,
                Some(delivery.stream_created),
                Some(commit),
            )
        }))
        .await
    }

    /// Like `ended_delivery`, for a completed assign.
    pub async fn assign_done_delivery(
        &self,
        seat: &Seat,
        task: &TaskKey,
        delivery: DeliveryStamp,
    ) -> Result<u64> {
        // Preserve the exact delivery first. Both writes are idempotent
        // even when a newer handoff wins the shared cursor during repair.
        self.advance_end_record(
            completion_key(seat, task, delivery.stream_created, delivery.seq),
            delivery.seq,
            Some(delivery.stream_created),
            None,
        )
        .await?;
        self.advance_end_record(
            format!("{}.assign", ended_key(seat, task)),
            delivery.seq,
            Some(delivery.stream_created),
            None,
        )
        .await
    }

    async fn advance_end_record(
        &self,
        key: String,
        seq: u64,
        origin: Option<i128>,
        commit: Option<notes::AdmissionCommit>,
    ) -> Result<u64> {
        check_kv_key(&key)?;
        let store = self.store(&self.ended, KV_ENDED).await?;
        // A late first write still ends the original generation. Compare its
        // immutable position with the stored one on every CAS attempt.
        let start = match origin {
            Some(start) => start,
            None => self
                .notes_tail()
                .await?
                .0
                .parse::<i128>()
                .map_err(|_| BusError::Nats("invalid notes stream identity".into()))?,
        };
        let record = StoredEnd {
            record: EndedRecord {
                seq,
                ended_at: utc_now_stamp(),
            },
            stream: Some(start),
        };
        let value: bytes::Bytes = serde_json::to_vec(&record)
            .map_err(|e| nats(&format!("encoding ended task {key}"), e))?
            .into();
        for attempt in 0..APPEND_ATTEMPTS {
            let entry = live_entry(store, &key).await?;
            if let Some(e) = &entry
                && let Ok(h) = serde_json::from_slice::<StoredEnd>(&e.value)
            {
                // Synthetic and legacy callers have no delivery proof. An
                // identical write must remain idempotent across recreation.
                if h.stream.is_some_and(|s| s > start)
                    || (h.origin(e) >= start && h.record.seq >= seq)
                    || (origin.is_none() && h.record.seq == seq)
                {
                    return Ok(h.record.seq);
                }
            }
            if let Some(commit) = commit {
                commit.write(self, &key, &value).await?;
                return Ok(seq);
            }
            let done = match &entry {
                Some(e) => store
                    .update(&key, value.clone(), e.revision)
                    .await
                    .map(drop)
                    .map_err(|e| {
                        (
                            e.kind() == kv::UpdateErrorKind::WrongLastRevision,
                            e.to_string(),
                        )
                    }),
                None => store
                    .create(&key, value.clone())
                    .await
                    .map(drop)
                    .map_err(|e| {
                        (
                            e.kind() == kv::CreateErrorKind::AlreadyExists,
                            e.to_string(),
                        )
                    }),
            };
            match done {
                Ok(()) => return Ok(seq),
                Err((true, _)) => tokio::time::sleep(backoff(attempt)).await,
                Err((false, e)) => return Err(nats(&format!("recording ended task {key}"), e)),
            }
        }
        Err(BusError::Conflict { key, expected: 0 })
    }
}

/// The creation time (nanoseconds), newest stream sequence, and stored message count of a
/// bucket's stream, read fresh (never from `Store::status`'s cached info).
pub(crate) async fn stream_state_with_messages(
    store: &kv::Store,
    url: &str,
) -> Result<(i128, u64, u64)> {
    let info = fresh_stream_info(store, url).await?;
    Ok((
        info.created.unix_timestamp_nanos(),
        info.state.last_sequence,
        info.state.messages,
    ))
}

/// The creation time (nanoseconds) and newest stream sequence of a bucket's stream, read
/// fresh (never from `Store::status`'s cached info).
pub(crate) async fn stream_state(store: &kv::Store, url: &str) -> Result<(i128, u64)> {
    stream_state_with_messages(store, url)
        .await
        .map(|(created, seq, _)| (created, seq))
}

/// The `max_age` of a bucket's stream, read fresh (preserving `Unreachable` on timeout).
pub(crate) async fn stream_max_age(store: &kv::Store, url: &str) -> Result<Duration> {
    let info = fresh_stream_info(store, url).await?;
    Ok(info.config.max_age)
}

async fn fresh_stream_info(store: &kv::Store, url: &str) -> Result<stream::Info> {
    use async_nats::jetstream::context::RequestErrorKind;

    // A request, not `Store::status`, which answers from the info cached at open.
    let mut stream = store.stream.clone();
    let info = stream.info().await.map_err(|e| match e.kind() {
        RequestErrorKind::TimedOut | RequestErrorKind::NoResponders => BusError::Unreachable {
            url: url.to_owned(),
            reason: format!("reading bucket {}: {e}", store.name),
        },
        _ => nats(&format!("reading bucket {}", store.name), e),
    })?;
    Ok(info.clone())
}

/// The creation time of a bucket's stream, read fresh ([`Bus::locks_identity`]).
pub(crate) async fn stream_identity(store: &kv::Store, url: &str) -> Result<i128> {
    stream_state(store, url).await.map(|(created, _)| created)
}

/// `before`, the identity read before a lease was written, still the bucket's after: the
/// write landed in that bucket. Otherwise the bucket was made again meanwhile, and the
/// lease is not known to be ours.
async fn same_identity(store: &kv::Store, url: &str, name: &str, before: i128) -> Result<i128> {
    if stream_identity(store, url).await? == before {
        Ok(before)
    } else {
        Err(BusError::LeaseLost {
            name: name.to_string(),
        })
    }
}

impl Lease {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn record(&self) -> &LockRecord {
        &self.record
    }

    /// The revision that created this lease in `HGL_LOCKS` (its generation): stable across
    /// refreshes; a later holder in the same bucket has a strictly greater generation.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The revision of the lease's last write.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The identity of the `HGL_LOCKS` the lease was taken in ([`Bus::locks_identity`]).
    pub fn identity(&self) -> i128 {
        self.identity
    }

    /// [`Lease::lost`] unless `HGL_LOCKS` is still the bucket the lease was taken in: its
    /// revision, even an equal one, is never ours in another (r6 at a29ab713 on #254).
    async fn same_bucket(&self) -> Result<()> {
        if stream_identity(&self.store, &self.url).await? == self.identity {
            Ok(())
        } else {
            Err(self.lost())
        }
    }

    /// Write the lease again at its revision (compare-and-set), so it lives another
    /// `max_age`. Fails with [`BusError::LeaseLost`] when it expired or was taken.
    ///
    /// Cancellation-safe: a refresh dropped (a caller's timeout) or failed after the hub
    /// committed its write leaves the key a revision ahead of ours. A later refresh that
    /// finds the key moved re-reads it, and when the latest value is still ours (the same
    /// record, token included, which no other lease writes) takes that revision and
    /// writes again; only a value that is not ours, or none, is a lost lease.
    ///
    /// Only in the bucket the lease was taken in: its identity is read before the write and
    /// after it, and another is [`BusError::LeaseLost`].
    pub async fn refresh(&mut self) -> Result<()> {
        let mut adopted = false;
        loop {
            self.same_bucket().await?;
            match self
                .store
                .update(&self.name, self.value.clone(), self.revision)
                .await
            {
                Ok(revision) => {
                    self.same_bucket().await?;
                    self.revision = revision;
                    return Ok(());
                }
                Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision && !adopted => {
                    // Our own write whose answer we never saw: keep the lease.
                    self.revision = self
                        .own_later_revision()
                        .await?
                        .ok_or_else(|| self.lost())?;
                    adopted = true;
                }
                Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => {
                    return Err(self.lost());
                }
                Err(e) if e.kind() == kv::UpdateErrorKind::TimedOut => {
                    return Err(BusError::Unreachable {
                        url: self.url.clone(),
                        reason: format!("refreshing lease {}: {e}", self.name),
                    });
                }
                Err(e) => return Err(nats(&format!("refreshing lease {}", self.name), e)),
            }
        }
    }

    /// Refresh and read the broker timestamp of this exact write. A caller can
    /// compare it with another hub timestamp without using either client's clock.
    pub async fn refresh_timestamp(&mut self) -> Result<i64> {
        self.refresh().await?;
        let entry = live_entry_at(&self.store, &self.url, &self.name)
            .await?
            .filter(|e| e.revision == self.revision && e.value == self.value)
            .ok_or_else(|| self.lost())?;
        Ok(entry.created.unix_timestamp())
    }

    /// The key's latest revision when it is later than ours and still holds our record
    /// (a write of ours whose answer we never saw).
    async fn own_later_revision(&self) -> Result<Option<u64>> {
        let ours = live_entry_at(&self.store, &self.url, &self.name)
            .await?
            .filter(|e| {
                e.revision > self.revision
                    && serde_json::from_slice::<LockRecord>(&e.value).ok().as_ref()
                        == Some(&self.record)
            });
        Ok(ours.map(|e| e.revision))
    }

    /// Delete the lease if it is still ours. `false`: it was no longer ours (it expired,
    /// and perhaps another holder took it), so nothing was deleted. Like
    /// [`Lease::refresh`], it takes the later revision of a write of ours whose answer it
    /// never saw, once.
    pub async fn release(self) -> Result<bool> {
        self.release_revision(true).await
    }

    async fn release_revision(self, adopt_refresh: bool) -> Result<bool> {
        if stream_identity(&self.store, &self.url).await? != self.identity {
            return Ok(false);
        }
        let mut revision = self.revision;
        let mut adopted = false;
        loop {
            match self
                .store
                .purge_expect_revision(&self.name, Some(revision))
                .await
            {
                Ok(()) => return Ok(true),
                Err(e)
                    if e.kind() == kv::UpdateErrorKind::WrongLastRevision
                        && adopt_refresh
                        && !adopted =>
                {
                    match self.own_later_revision().await? {
                        Some(r) => revision = r,
                        None => return Ok(false),
                    }
                    adopted = true;
                }
                Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => return Ok(false),
                Err(e) => return Err(nats(&format!("releasing lease {}", self.name), e)),
            }
        }
    }
}
