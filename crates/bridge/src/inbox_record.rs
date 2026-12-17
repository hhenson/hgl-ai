//! What a headless controller's bridge tells the inbox watchdog (hgl-ai#731) and its
//! durable, authenticated release decisions and pending notices (hgl-ai#764).
//!
//! The watchdog record ([`InboxHeld`]) lists, from the seat loop's state, the deliveries
//! held for the tick (`held`), those owed a turn (`owed`), and a tick's batch while it is
//! acknowledged (`settling`). Before a handled delivery leaves `owed` or is acknowledged
//! or terminated, its decision (and any pending notice, stored in its
//! own signed reusable KV slot `inbox.release.<seat>.n.<slot>` with a stable message ID)
//! is persisted to the fenced, CAS-updated release index ([`InboxRelease`]). Every slot
//! put is preceded by a durable reservation in [`InboxRelease::reserved_slots`] and both
//! puts and subject-rollup purges are CAS-fenced on the slot's expected KV revision so a
//! displaced predecessor cannot overwrite or purge a reused slot and every interrupted
//! payload write is durably recoverable across crashes and restarts.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{
    BusError, DeliveryStamp, InboxHeld, InboxRelease, PendingNotice, RELEASE_ADMIT_LIMIT,
    ReleaseDecision, ReleaseEntry, ReleaseFence, SlotAllocator, encoded_inbox_release_size,
};
use hgl_ai_proto::{Kind, Seat, seat_lock_key};
use tokio::time::Instant;

use crate::{Bridge, BusApi, DeliveryApi, SeatRt, SeatState, lock};

/// Writes tried before acknowledging what the record lists.
pub(crate) const SETTLE_TRIES: usize = 3;

/// Room the bridge leaves under the KV value limit when it adds a hold, so a
/// restarted bridge can always rewrite the record.
const RECORD_HEADROOM: usize = 4096;

/// Owed deliveries the record lists, oldest first. The watchdog reads at most 64 as
/// evidence; the cap keeps room in the record for a restart's adoption however large the
/// backlog grows.
const MAX_OWED_RECORDED: usize = 1024;

/// How long an adopted restart date waits for its delivery to come back. A delivery
/// still pending after this is overdue from either date.
const ADOPTED_RETENTION: chrono::TimeDelta = chrono::TimeDelta::hours(6);

/// How long an unconfirmed release decision is kept before pruning: stream retention plus
/// one day, matching [`crate::failures::KEEP`].
const RELEASE_RETENTION: chrono::TimeDelta =
    chrono::TimeDelta::seconds(hgl_ai_bus::NOTES_MAX_AGE.as_secs() as i64 + 86_400);

/// Maximum recovery interval for reconciling prior notice publication from `HGL_NOTES`.
const NOTICE_RETENTION: chrono::TimeDelta =
    chrono::TimeDelta::seconds(hgl_ai_bus::NOTES_MAX_AGE.as_secs() as i64);

/// Exact upper-bound byte delta inside `ReleaseEnvelope.payload` (which JSON-escapes the
/// inner JSON string) for adding one map entry `,"<key>":<val_json>`.
fn escaped_entry_delta(key: &str, val_json: &str) -> usize {
    let raw = format!(",\"{key}\":{val_json}");
    serde_json::to_string(&raw)
        .map(|s| s.len().saturating_sub(2))
        .unwrap_or(raw.len() * 2)
}

struct PlannedChunk {
    next: InboxRelease,
    indices: Vec<usize>,
    /// Slot -> notice payload to write in Phase 2 (ordered by slot number).
    notices_to_put: BTreeMap<u64, Arc<PendingNotice>>,
}

struct AddedDecision {
    seq: u64,
    notice: Option<(String, u64)>,
}

/// Build the largest chunk of unpersisted `(seq, decision, optional notice)` items that
/// fits within [`RELEASE_ADMIT_LIMIT`] (leaving headroom for future fence generations and
/// JetStream CAS headers) using O(1)-amortized slot allocation and O(1) incremental
/// sizing per item, then verify the exact final signed envelope size once per chunk.
fn plan_release_chunk<D: DeliveryApi>(
    seat: &Seat,
    base: &InboxRelease,
    releasing: &[PendingRelease<D>],
    now: DateTime<Utc>,
) -> hgl_ai_bus::Result<PlannedChunk> {
    let mut next = base.clone();
    let mut est_bytes = encoded_inbox_release_size(seat, &next)?;
    let mut allocator = SlotAllocator::from_release(&next);
    let mut chunk: Vec<usize> = Vec::new();
    let mut added_decisions: Vec<AddedDecision> = Vec::new();
    let mut notices_to_put: BTreeMap<u64, Arc<PendingNotice>> = BTreeMap::new();

    for (idx, item) in releasing.iter().enumerate() {
        if item.persisted {
            continue;
        }
        let seq = item.delivery.seq();
        let entry = ReleaseEntry {
            decision: item.decision.clone(),
            decided_at: now,
        };
        let mut delta = 0usize;
        let adding_decision = !next.decisions.contains_key(&seq);
        if adding_decision {
            let val_json = serde_json::to_string(&entry)
                .map_err(|e| BusError::Nats(format!("encoding release decision: {e}")))?;
            delta += escaped_entry_delta(&seq.to_string(), &val_json);
        }
        let new_notice = item
            .notice
            .as_ref()
            .filter(|n| !next.notices.contains_key(&n.id));
        let allocated_meta = if let Some(notice) = new_notice {
            let slot = allocator.next_slot();
            // Estimate with a 20-digit `slot_rev` upper bound so Phase 3 never grows over
            // `RELEASE_ADMIT_LIMIT` once Phase 2 fills in the real broker revision.
            let est_meta = notice.meta(slot, u64::MAX);
            let val_json = serde_json::to_string(&est_meta)
                .map_err(|e| BusError::Nats(format!("encoding pending notice meta: {e}")))?;
            delta += escaped_entry_delta(&notice.id, &val_json);
            Some((slot, notice.meta(slot, 0), Arc::clone(notice)))
        } else {
            None
        };

        if est_bytes + delta > RELEASE_ADMIT_LIMIT && !chunk.is_empty() {
            break;
        }
        let mut added_notice = None;
        if let Some((slot, meta, notice)) = allocated_meta {
            let id = notice.id.clone();
            next.notices.insert(id.clone(), meta);
            notices_to_put.insert(slot, notice);
            added_notice = Some((id, slot));
        }
        if adding_decision {
            next.decisions.insert(seq, entry);
        }
        est_bytes += delta;
        chunk.push(idx);
        added_decisions.push(AddedDecision {
            seq,
            notice: added_notice,
        });
    }

    // Verify the exact final signed envelope size once per chunk; trim from the tail if
    // needed so we never exceed `RELEASE_ADMIT_LIMIT`.
    while !chunk.is_empty() && encoded_inbox_release_size(seat, &next)? > RELEASE_ADMIT_LIMIT {
        if chunk.len() == 1 {
            return Err(BusError::Nats(format!(
                "state {} exceeds the release admission limit of {RELEASE_ADMIT_LIMIT} bytes",
                hgl_ai_bus::inbox_release_key(seat)
            )));
        }
        let Some(AddedDecision {
            seq,
            notice: added_notice,
        }) = added_decisions.pop()
        else {
            break;
        };
        chunk.pop();
        if !base.decisions.contains_key(&seq) {
            next.decisions.remove(&seq);
        }
        if let Some((id, slot)) = added_notice {
            let still_referenced = chunk
                .iter()
                .any(|&i| releasing[i].notice.as_ref().is_some_and(|n| n.id == id));
            if !still_referenced && !base.notices.contains_key(&id) {
                next.notices.remove(&id);
                notices_to_put.remove(&slot);
            }
        }
    }
    Ok(PlannedChunk {
        next,
        indices: chunk,
        notices_to_put,
    })
}

/// One delivery waiting to be acknowledged or terminated once its release decision is
/// persisted and the watchdog record no longer lists it.
pub(crate) struct PendingRelease<D> {
    pub delivery: Arc<D>,
    pub decision: ReleaseDecision,
    /// Shared notice to persist alongside this decision (one `Arc` shared across a
    /// cannot-start group so memory stays linear in batch size).
    pub notice: Option<Arc<PendingNotice>>,
    /// Whether `decision` (and any `notice`) has been confirmed written to `InboxRelease`.
    pub persisted: bool,
}

impl<D> PendingRelease<D> {
    pub(crate) fn ack(delivery: Arc<D>) -> Self {
        Self {
            delivery,
            decision: ReleaseDecision::Ack,
            notice: None,
            persisted: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn dead_letter(delivery: Arc<D>, notice: Option<Arc<PendingNotice>>) -> Self {
        let decision = ReleaseDecision::DeadLetter {
            notice_id: notice.as_ref().map(|n| n.id.clone()),
        };
        Self {
            delivery,
            decision,
            notice,
            persisted: false,
        }
    }

    pub(crate) fn cannot_start(delivery: Arc<D>, notice: Arc<PendingNotice>) -> Self {
        let decision = ReleaseDecision::CannotStart {
            notice_id: notice.id.clone(),
        };
        Self {
            delivery,
            decision,
            notice: Some(notice),
            persisted: false,
        }
    }

    pub(crate) fn saved(delivery: Arc<D>, decision: ReleaseDecision) -> Self {
        Self {
            delivery,
            decision,
            notice: None,
            persisted: true,
        }
    }
}

/// The bridge's side of the watchdog record, beside the seat loop's own state.
#[derive(Default)]
pub(crate) struct WatchRecord {
    /// Owed from the time given: a tick's batch while it is acknowledged (kept while an
    /// ack is unconfirmed), or deliveries the previous bridge held.
    pub settling: BTreeMap<u64, DateTime<Utc>>,
    /// Deliveries the previous bridge listed as owed, with the time this bridge adopted
    /// them, until they reach this one or [`ADOPTED_RETENTION`] passes.
    pub adopted_owed: BTreeMap<u64, DateTime<Utc>>,
    /// Whether the previous bridge's record has been read and adopted.
    adopted: bool,
    /// Sequences whose ack or term the hub confirmed, with the deliveries received by
    /// then and whether it was a term, oldest first: kept until no handle buffered before
    /// settlement can still arrive.
    settled: std::collections::VecDeque<(DeliveryStamp, u64, bool)>,
    /// Deliveries taken from the inbox so far.
    received: u64,

    /// The record last confirmed written; `None` when unknown.
    written: Option<InboxHeld>,
}

impl WatchRecord {
    /// The hub confirmed the ack of `seq`.
    pub(crate) fn confirmed(&mut self, stamp: DeliveryStamp) {
        self.confirmed_settlement(stamp, false);
    }

    /// The hub confirmed the ack (`is_term == false`) or term (`is_term == true`) of `seq`.
    pub(crate) fn confirmed_settlement(&mut self, stamp: DeliveryStamp, is_term: bool) {
        self.settling.remove(&stamp.seq);
        self.settled.push_back((stamp, self.received, is_term));
    }

    /// Move every settling date not of this bridge's tick batch to the latest of them.
    pub(crate) fn coarsen_adopted<D>(&mut self, batch: &BTreeMap<u64, Arc<D>>) {
        let Some(latest) = self
            .settling
            .iter()
            .filter(|(s, _)| !batch.contains_key(s))
            .map(|(_, at)| *at)
            .max()
        else {
            return;
        };
        for (seq, at) in self.settling.iter_mut() {
            if !batch.contains_key(seq) {
                *at = latest;
            }
        }
    }

    /// A delivery was taken from the inbox. A handle fetched before settlement reaches
    /// the loop within `drain` deliveries of it (the channel and one fetch); older ones
    /// are forgotten.
    pub(crate) fn received(&mut self, drain: u64) {
        self.received += 1;
        while self
            .settled
            .front()
            .is_some_and(|(_, at, _)| self.received - at > drain)
        {
            self.settled.pop_front();
        }
    }

    /// Whether `seq` was settled here: `Some(true)` if terminated, `Some(false)` if acked.
    pub(crate) fn was_settled(&self, stamp: DeliveryStamp) -> Option<bool> {
        self.settled
            .iter()
            .find(|(s, _, _)| *s == stamp)
            .map(|(_, _, is_term)| *is_term)
    }

    #[cfg(test)]
    pub(crate) fn was_acked(&self, seq: u64) -> bool {
        self.was_settled(DeliveryStamp {
            seq,
            stream_created: 0,
        }) == Some(false)
    }
}

/// The bridge's side of the durable release record, beside [`WatchRecord`].
#[derive(Default)]
pub(crate) struct ReleaseRecord {
    /// Pending release decisions, pending notice metadata, slot reservations, and slots
    /// awaiting purge.
    pub state: InboxRelease,
    /// Last confirmed KV revision of `inbox.release.<seat>` (for CAS updates).
    pub revision: u64,
    /// Seat lease generation claimed by this bridge on startup.
    pub fence: Option<ReleaseFence>,
    /// Whether the previous bridge's release record has been read, merged, and fenced.
    pub adopted: bool,
    /// The release record last confirmed written (or adopted); `None` when unknown.
    written: Option<InboxRelease>,
    /// In-memory cache of pending notice payloads keyed by notice ID.
    notice_bodies: BTreeMap<String, Arc<PendingNotice>>,
    /// Notice IDs that must check `HGL_NOTES` retention before publishing (loaded on
    /// restart or retried after an uncertain/failed send).
    reconcile_notices: BTreeSet<String>,
    /// Next time to retry flushing release state, reconciling `ack_floor`, sending
    /// notices, or purging slots.
    pub retry_at: Option<Instant>,
}

impl ReleaseRecord {
    /// Whether in-memory release state differs from what was last confirmed on the hub.
    pub(crate) fn dirty(&self) -> bool {
        self.adopted && self.written.as_ref() != Some(&self.state)
    }

    /// Whether any notice is ready to send (every delivery it waits on is terminated).
    pub(crate) fn has_ready_notices(&self) -> bool {
        self.state.notices.values().any(|n| n.wait_for.is_empty())
    }

    /// Whether any sequence still awaits consumer settlement evidence (in `decisions` or
    /// any pending notice's `wait_for` set).
    pub(crate) fn has_pending_settlements(&self) -> bool {
        self.state.has_pending_settlements()
    }

    /// Mark `seq` settled on the hub: retire its decision and remove it from any notice's
    /// `wait_for` set. Returns whether anything changed.
    pub(crate) fn mark_settled(&mut self, stamp: DeliveryStamp) -> bool {
        if stamp.stream_created != self.state.notes_stream.unwrap_or_default() {
            return false;
        }
        let seq = stamp.seq;
        let mut changed = self.state.decisions.remove(&seq).is_some();
        for notice in self.state.notices.values_mut() {
            if notice.wait_for.remove(&seq) {
                changed = true;
            }
        }
        changed
    }

    /// Prune expired decisions and notices beyond the stream retention recovery interval.
    /// Fresh notices (including a multi-chunk `CannotStart` group whose suffix is waiting
    /// in `wait_for` between chunks) are never pruned until `NOTICE_RETENTION` expires.
    /// Pruned notices enqueue their `(slot, slot_rev)` into `purge_slots` so storage is
    /// reclaimed via CAS purge.
    pub(crate) fn prune_expired(&mut self, now: DateTime<Utc>) -> bool {
        let decision_cutoff = now - RELEASE_RETENTION;
        let notice_cutoff = now - NOTICE_RETENTION;
        let before_d = self.state.decisions.len();
        self.state
            .decisions
            .retain(|_, entry| entry.decided_at > decision_cutoff);
        let expired_notices: Vec<(String, u64, u64)> = self
            .state
            .notices
            .iter()
            .filter(|(_, notice)| notice.created_at <= notice_cutoff)
            .map(|(id, notice)| (id.clone(), notice.slot, notice.slot_rev))
            .collect();
        let before_n = self.state.notices.len();
        for (id, slot, slot_rev) in expired_notices {
            self.state.notices.remove(&id);
            self.state.purge_slots.insert(slot, slot_rev);
        }
        let kept = &self.state.notices;
        self.notice_bodies.retain(|id, _| kept.contains_key(id));
        self.reconcile_notices.retain(|id| kept.contains_key(id));
        self.state.decisions.len() != before_d || self.state.notices.len() != before_n
    }
}

impl<D: DeliveryApi> SeatState<D> {
    /// A release index covers one stream. A newer delivery or consumer
    /// retires old decisions even at floor zero. Never apply an old ACK or
    /// TERM to a replacement, or publish notices for unconfirmed terms.
    pub(crate) fn observe_release_stream(&mut self, stream: i128) -> bool {
        let state = &mut self.release.state;
        let previous = state.notes_stream;
        if stream <= previous.unwrap_or_default() {
            return stream == previous.unwrap_or_default();
        }
        // A legacy, unstamped index can only describe current work if
        // the decision was made after this stream came into existence.
        let current = |at: DateTime<Utc>| {
            previous.is_none()
                && at
                    .timestamp_nanos_opt()
                    .is_some_and(|n| i128::from(n) >= stream)
        };
        state.decisions.retain(|_, e| current(e.decided_at));
        state.notices.retain(|id, notice| {
            if notice.wait_for.is_empty() || current(notice.created_at) {
                return true;
            }
            state.purge_slots.insert(notice.slot, notice.slot_rev);
            self.release.notice_bodies.remove(id);
            self.release.reconcile_notices.remove(id);
            false
        });
        state.notes_stream = Some(stream);
        self.retire_old_handles(stream);
        true
    }

    fn retire_old_handles(&mut self, stream: i128) {
        self.releasing
            .retain(|r| r.delivery.stamp().stream_created >= stream);
        self.pending
            .retain(|d| d.note().kind != Kind::Tick || d.stamp().stream_created >= stream);
        self.tick_batch.retain(|seq, d| {
            if d.stamp().stream_created >= stream {
                return true;
            }
            self.watch.settling.remove(seq);
            self.watch.adopted_owed.remove(seq);
            self.resolved_receipts.remove(seq);
            false
        });
    }

    /// The watchdog record as the loop's state stands. Deliveries whose release decision
    /// is not yet confirmed persisted stay listed as `owed`.
    pub(crate) fn watch_record(&self) -> InboxHeld {
        let held: BTreeSet<u64> = self
            .tick_batch
            .keys()
            .filter(|s| !self.watch.settling.contains_key(s))
            .copied()
            .collect();
        let running: Vec<u64> = self
            .running
            .as_ref()
            .map(|r| lock(&r.deliveries).iter().map(|d| d.seq()).collect())
            .unwrap_or_default();
        let unpersisted_releasing = self
            .releasing
            .iter()
            .filter(|r| !r.persisted)
            .map(|r| r.delivery.seq());
        let owed = self
            .pending
            .iter()
            .map(|d| d.seq())
            .chain(self.deferred.iter().map(|(d, _)| d.seq()))
            .chain(running)
            .chain(unpersisted_releasing)
            .chain(self.watch.adopted_owed.keys().copied())
            .filter(|s| !self.tick_batch.contains_key(s))
            .collect::<BTreeSet<u64>>()
            .into_iter()
            .take(MAX_OWED_RECORDED)
            .collect();
        InboxHeld {
            held,
            settling: self.watch.settling.clone(),
            owed,
        }
    }

    /// Whether the loop holds a delivery of `seq` anywhere but the tick batch.
    fn has_delivery(&self, seq: u64) -> bool {
        self.pending.iter().any(|d| d.seq() == seq)
            || self.deferred.iter().any(|(d, _)| d.seq() == seq)
            || self.releasing.iter().any(|r| r.delivery.seq() == seq)
            || self
                .running
                .as_ref()
                .is_some_and(|r| lock(&r.deliveries).iter().any(|d| d.seq() == seq))
    }

    /// Retire entries adopted from the previous bridge one delivery at a time: each goes
    /// when its delivery is acked, held again or reaches this bridge, and the rest only
    /// after [`ADOPTED_RETENTION`]. Settling entries of this bridge's deliveries stay
    /// while those are in the loop (an unconfirmed ack, or a former hold now owed).
    pub(crate) fn retire_adopted(&mut self) {
        let expired = Utc::now() - ADOPTED_RETENTION;
        let keep: BTreeSet<u64> = self
            .watch
            .settling
            .iter()
            .filter(|(s, at)| {
                self.tick_batch.contains_key(s) || self.has_delivery(**s) || **at > expired
            })
            .map(|(s, _)| *s)
            .collect();
        self.watch.settling.retain(|s, _| keep.contains(s));
        self.watch.adopted_owed.retain(|_, at| *at > expired);
    }

    /// Whether the record could take one more hold and still be rewritten by a restarted
    /// bridge within the KV value limit.
    pub(crate) fn room_for_hold(&self, seq: u64) -> bool {
        let mut rec = self.watch_record();
        rec.held.insert(seq);
        serde_json::to_string(&rec)
            .is_ok_and(|text| text.len() + RECORD_HEADROOM <= hgl_ai_bus::MAX_VALUE_BYTES)
    }

    /// Whether the last record written may list `seq` as owed or held.
    pub(crate) fn watch_lists(&self, seq: u64) -> bool {
        self.watch
            .written
            .as_ref()
            .is_none_or(|w| w.owed.contains(&seq) || w.held.contains(&seq))
    }
}

impl<B: BusApi> Bridge<B> {
    /// Schedule the release retry timer whenever durable release work still needs hub
    /// confirmation, reconciliation, notice delivery, or payload slot purging.
    fn schedule_release_retry(&self, seat: &Arc<SeatRt>, st: &mut SeatState<B::Delivery>) {
        if !seat.cfg.headless || *seat.lost.borrow() {
            return;
        }
        if st.release.retry_at.is_none()
            && (!st.release.adopted
                || st.release.dirty()
                || !st.releasing.is_empty()
                || st.release.has_pending_settlements()
                || st.release.has_ready_notices()
                || !st.release.state.reserved_slots.is_empty()
                || !st.release.state.purge_slots.is_empty())
        {
            st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
        }
    }

    /// Read and adopt the previous bridge's watchdog record, once. What it held is owed
    /// from now until this bridge holds it again; its settling dates stand.
    pub(crate) async fn adopt_watch_record(
        &self,
        seat: &Seat,
        st: &mut SeatState<B::Delivery>,
    ) -> hgl_ai_bus::Result<()> {
        if st.watch.adopted {
            return Ok(());
        }
        let previous = self.bus.inbox_held_get(seat).await?;
        let now = Utc::now();
        for (seq, at) in previous.settling {
            st.watch.settling.entry(seq).or_insert(at);
        }
        for seq in previous.held {
            st.watch.settling.entry(seq).or_insert(now);
        }
        for seq in previous.owed {
            st.watch.adopted_owed.entry(seq).or_insert(now);
        }
        st.watch.adopted = true;
        Ok(())
    }

    /// Read, merge, and claim ownership of `inbox.release.<seat>` under this bridge's
    /// active seat lease generation.
    ///
    /// Ordering (read -> confirm lease -> CAS):
    /// - Takeover before `confirm_seat_lease` fails with `LeaseLost` before any write.
    /// - Takeover after `confirm_seat_lease` advances the revision so CAS fails with
    ///   `Conflict`, and re-confirming the lease stops this bridge immediately.
    pub(crate) async fn adopt_release_record(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) -> hgl_ai_bus::Result<()> {
        if st.release.adopted {
            return Ok(());
        }
        let (previous, rev) = self.bus.inbox_release_get(seat.name()).await?;
        let token = self.confirm_seat_lease(seat).await?;
        let mut merged = st.release.state.clone();
        merged.notes_stream = previous.notes_stream;
        for (seq, entry) in &previous.decisions {
            merged
                .decisions
                .entry(*seq)
                .or_insert_with(|| entry.clone());
        }
        for (id, notice) in &previous.notices {
            merged
                .notices
                .entry(id.clone())
                .or_insert_with(|| notice.clone());
        }
        for (&slot, &slot_rev) in &previous.reserved_slots {
            merged.reserved_slots.entry(slot).or_insert(slot_rev);
        }
        for (&slot, &slot_rev) in &previous.purge_slots {
            merged.purge_slots.entry(slot).or_insert(slot_rev);
        }
        if let Some(existing_fence) = &previous.fence
            && existing_fence.lease_token == token
        {
            merged.fence = Some(existing_fence.clone());
            for id in previous.notices.keys() {
                st.release.reconcile_notices.insert(id.clone());
            }
            st.release.state = merged;
            st.release.revision = rev;
            st.release.fence = Some(existing_fence.clone());
            st.release.written = Some(previous);
            st.release.adopted = true;
            return Ok(());
        }
        let generation = previous
            .fence
            .as_ref()
            .map_or(1, |f| f.generation.saturating_add(1));
        let my_fence = ReleaseFence {
            generation,
            lease_token: token,
        };
        merged.fence = Some(my_fence.clone());
        match self
            .bus
            .inbox_release_update(seat.name(), &merged, rev)
            .await
        {
            Ok(new_rev) => {
                for id in previous.notices.keys() {
                    st.release.reconcile_notices.insert(id.clone());
                }
                st.release.state = merged.clone();
                st.release.revision = new_rev;
                st.release.fence = Some(my_fence);
                st.release.written = Some(merged);
                st.release.adopted = true;
                Ok(())
            }
            Err(BusError::Conflict { key, expected }) => {
                self.confirm_seat_lease(seat).await?;
                Err(BusError::Conflict { key, expected })
            }
            Err(e) => Err(e),
        }
    }

    /// Reconcile any pending settlements (explicit `decisions` and `notices[*].wait_for`)
    /// whose stream sequence is now at or below the consumer's `ack_floor`.
    async fn reconcile_settled_decisions(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) -> bool {
        if !seat.cfg.headless
            || !st.release.adopted
            || *seat.lost.borrow()
            || !st.release.has_pending_settlements()
        {
            return false;
        }
        let progress = match self.bus.inbox_progress(seat.name()).await {
            Ok(progress) => progress,
            Err(e) => {
                tracing::warn!(
                    target: "hgl_ai_bridge",
                    seat = %seat.name(),
                    "could not read inbox consumer ack floor: {e}"
                );
                st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
                return false;
            }
        };
        let previous = st.release.state.notes_stream;
        if !st.observe_release_stream(progress.stream_created) {
            return false;
        }
        let floor = progress.seq;
        let mut settled: BTreeMap<u64, bool> = BTreeMap::new();
        for (s, e) in &st.release.state.decisions {
            if *s <= floor {
                settled.insert(*s, !matches!(e.decision, ReleaseDecision::Ack));
            }
        }
        for notice in st.release.state.notices.values() {
            for &s in &notice.wait_for {
                if s <= floor {
                    settled.entry(s).or_insert(true);
                }
            }
        }
        let mut changed = previous != st.release.state.notes_stream;
        for (seq, is_term) in settled {
            let stamp = DeliveryStamp { seq, ..progress };
            st.watch.confirmed_settlement(stamp, is_term);
            st.releasing.retain(|r| r.delivery.stamp() != stamp);
            changed |= st.release.mark_settled(stamp);
        }
        changed
    }

    /// Reconcile `ack_floor` after any settlement, persist updates, flush ready notices,
    /// and reclaim any completed or interrupted payload slots.
    async fn reconcile_and_flush_releases(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) {
        if !seat.cfg.headless || !st.release.adopted || *seat.lost.borrow() {
            return;
        }
        if !self.ensure_release_reconciled(seat, st).await {
            return;
        }
        let changed = self.reconcile_settled_decisions(seat, st).await;
        if (changed || st.release.dirty())
            && self
                .sync_release_tries(seat, st, SETTLE_TRIES)
                .await
                .is_err()
        {
            st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
        }
        self.flush_pending_notices(seat, st).await;
        self.flush_purge_slots(seat, st).await;
        self.schedule_release_retry(seat, st);
    }

    /// Verify that our claimed fence still owns `inbox.release.<seat>` and our seat lease
    /// is still held; rejects older lagged revisions before checking the fence, and stops
    /// the seat immediately if displaced.
    async fn confirm_fence_ownership(
        &self,
        seat: &Arc<SeatRt>,
        st: &SeatState<B::Delivery>,
    ) -> hgl_ai_bus::Result<()> {
        let lock_name = seat_lock_key(seat.name());
        let (remote, remote_rev) = self.bus.inbox_release_get(seat.name()).await?;
        self.confirm_seat_lease(seat).await?;
        if remote_rev < st.release.revision {
            return Err(BusError::Nats(format!(
                "stale release record read at rev {remote_rev} (local rev {})",
                st.release.revision
            )));
        }
        if remote.fence != st.release.fence {
            self.mark_seat_displaced(
                seat,
                format!(
                    "release record fence moved from {:?} to {:?}",
                    st.release.fence.as_ref().map(|f| f.generation),
                    remote.fence.as_ref().map(|f| f.generation)
                ),
            )
            .await;
            return Err(BusError::LeaseLost { name: lock_name });
        }
        Ok(())
    }

    /// When a prior index write failed with an uncertain outcome (`written == None`), read
    /// back the hub's `InboxRelease` before touching `reserved_slots` so a Phase 3 commit
    /// whose reply was lost is adopted instead of mistakenly purging its committed notice
    /// slots. Returns how many `st.releasing` entries were newly confirmed persisted.
    async fn reconcile_uncertain_release_write(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) -> hgl_ai_bus::Result<usize> {
        if !st.release.adopted || st.release.written.is_some() {
            return Ok(0);
        }
        let lock_name = seat_lock_key(seat.name());
        let (remote, remote_rev) = self.bus.inbox_release_get(seat.name()).await?;
        self.confirm_seat_lease(seat).await?;
        if remote_rev < st.release.revision {
            return Err(BusError::Nats(format!(
                "stale release record read at rev {remote_rev} (local rev {})",
                st.release.revision
            )));
        }
        if remote.fence != st.release.fence {
            self.mark_seat_displaced(
                seat,
                format!(
                    "release record fence moved from {:?} to {:?}",
                    st.release.fence.as_ref().map(|f| f.generation),
                    remote.fence.as_ref().map(|f| f.generation)
                ),
            )
            .await;
            return Err(BusError::LeaseLost { name: lock_name });
        }
        let mut newly_persisted = 0usize;
        if remote_rev > st.release.revision {
            for id in remote.notices.keys() {
                if !st.release.state.notices.contains_key(id)
                    && !st.release.notice_bodies.contains_key(id)
                {
                    st.release.reconcile_notices.insert(id.clone());
                }
            }
            let stream = st.release.state.notes_stream.max(remote.notes_stream);
            st.release.state = remote.clone();
            if stream == remote.notes_stream {
                st.retire_old_handles(stream.unwrap_or_default());
            } else {
                st.observe_release_stream(stream.unwrap_or_default());
            }
            st.release.revision = remote_rev;
            for item in &mut st.releasing {
                if !item.persisted
                    && item.delivery.stamp().stream_created
                        == remote.notes_stream.unwrap_or_default()
                    && remote.decision_for(item.delivery.seq()).is_some()
                {
                    item.persisted = true;
                    newly_persisted += 1;
                }
            }
        }
        st.release.written = Some(remote);
        Ok(newly_persisted)
    }

    /// Move any `reserved_slots` into `purge_slots` via a linearizable index CAS at
    /// `st.release.revision` before purging any slot payload.
    ///
    /// A direct-get read (`inbox_release_get`) can return a lagged reservation revision
    /// even after Phase 3 committed the decision and notice on the broker leader. Claiming
    /// cleanup with an index CAS at the observed reservation revision either:
    /// - succeeds, advancing the index revision so no prior Phase 3 write can commit and
    ///   giving `purge_slots` exclusive durable ownership of those slots; or
    /// - conflicts against a committed Phase 3 (or takeover), in which case we reread and
    ///   adopt the committed notice (or stop on `LeaseLost`) without purging the payload.
    ///
    /// Returns `true` only when every slot in `purge_slots` is durably owned for cleanup
    /// on the broker index and `reserved_slots` is empty.
    async fn claim_cleanup_slots(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) -> bool {
        if st.release.state.reserved_slots.is_empty() {
            if st.release.dirty()
                && self
                    .sync_release_tries(seat, st, SETTLE_TRIES)
                    .await
                    .is_err()
            {
                if !*seat.lost.borrow() {
                    st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
                }
                return false;
            }
            return !st.release.state.purge_slots.is_empty();
        }
        let prev_rev = st.release.revision;
        let mut claim = st.release.state.clone();
        claim.fence = st.release.fence.clone();
        for (slot, rev) in std::mem::take(&mut claim.reserved_slots) {
            claim.purge_slots.insert(slot, rev);
        }
        match self.put_release_record(seat, st, claim.clone()).await {
            Ok(()) => {
                st.release.state = claim;
                !st.release.state.purge_slots.is_empty()
            }
            Err(BusError::LeaseLost { .. }) => false,
            Err(BusError::Conflict { .. }) => {
                match self.reconcile_uncertain_release_write(seat, st).await {
                    Ok(_) if st.release.revision == prev_rev => {
                        // Reread was still lagged at the reservation revision despite the
                        // leader returning `Conflict`: keep state uncertain and retry later
                        // without purging any slot.
                        st.release.written = None;
                        st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
                        false
                    }
                    Ok(_) if st.release.state.reserved_slots.is_empty() => {
                        !st.release.state.purge_slots.is_empty() && !st.release.dirty()
                    }
                    Ok(_) => {
                        st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
                        false
                    }
                    Err(BusError::LeaseLost { .. }) => false,
                    Err(e) => {
                        tracing::warn!(
                            target: "hgl_ai_bridge",
                            seat = %seat.name(),
                            "could not reread release record after cleanup-claim conflict: {e}"
                        );
                        st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
                        false
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    target: "hgl_ai_bridge",
                    seat = %seat.name(),
                    "could not claim reserved notice slots for cleanup: {e}"
                );
                st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
                false
            }
        }
    }

    /// If the prior release index write had an uncertain outcome (`written == None`),
    /// reconcile against the hub before mutating, syncing, or purging local state.
    /// Returns `true` when reconciled (or already known), `false` if displaced or if the
    /// hub could not be read (scheduling a retry).
    async fn ensure_release_reconciled(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) -> bool {
        if !st.release.adopted || st.release.written.is_some() {
            return true;
        }
        match self.reconcile_uncertain_release_write(seat, st).await {
            Ok(_) => true,
            Err(BusError::LeaseLost { .. }) => false,
            Err(e) => {
                tracing::warn!(
                    target: "hgl_ai_bridge",
                    seat = %seat.name(),
                    "could not reconcile uncertain release state: {e}"
                );
                st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
                false
            }
        }
    }

    /// CAS-purge every finished or interrupted notice payload slot listed in
    /// `purge_slots` / `reserved_slots` via subject rollup (`KV-Operation: PURGE`,
    /// `Nats-Rollup: sub`), advancing the slot's revision to fence any delayed
    /// predecessor put and immediately reclaiming payload history from `KV_HGL_STATE`.
    async fn flush_purge_slots(&self, seat: &Arc<SeatRt>, st: &mut SeatState<B::Delivery>) {
        if !seat.cfg.headless
            || !st.release.adopted
            || *seat.lost.borrow()
            || (st.release.state.purge_slots.is_empty()
                && st.release.state.reserved_slots.is_empty())
        {
            return;
        }
        if !self.ensure_release_reconciled(seat, st).await {
            return;
        }
        if st.release.state.purge_slots.is_empty() && st.release.state.reserved_slots.is_empty() {
            return;
        }
        if !self.claim_cleanup_slots(seat, st).await {
            return;
        }
        let work: BTreeMap<u64, u64> = st.release.state.purge_slots.clone();
        let mut purged_any = false;
        let mut failed_any = false;
        for (slot, expected_rev) in work {
            if *seat.lost.borrow() {
                return;
            }
            match self
                .bus
                .inbox_release_notice_purge(seat.name(), slot, expected_rev)
                .await
            {
                Ok(_) => {
                    st.release.state.purge_slots.remove(&slot);
                    purged_any = true;
                }
                Err(BusError::Conflict { .. }) => {
                    // Read the candidate slot revision BEFORE confirming ownership, then
                    // CAS-purge only that exact revision:
                    // - Takeover before or during ownership confirmation fails
                    //   `confirm_fence_ownership` (`LeaseLost`) before any purge.
                    // - Takeover after ownership confirmation advances the slot revision
                    //   before reusing the slot, so the CAS purge at `cur_rev` conflicts.
                    let (live, cur_rev) =
                        match self.bus.inbox_release_notice_state(seat.name(), slot).await {
                            Ok(state) => state,
                            Err(e) => {
                                tracing::warn!(
                                    target: "hgl_ai_bridge",
                                    seat = %seat.name(),
                                    slot,
                                    "could not inspect release notice slot after conflict: {e}"
                                );
                                failed_any = true;
                                continue;
                            }
                        };
                    match self.confirm_fence_ownership(seat, st).await {
                        Ok(()) => {}
                        Err(BusError::LeaseLost { .. }) => return,
                        Err(e) => {
                            tracing::warn!(
                                target: "hgl_ai_bridge",
                                seat = %seat.name(),
                                slot,
                                "could not confirm release fence after slot purge conflict: {e}"
                            );
                            failed_any = true;
                            continue;
                        }
                    }
                    if !live && cur_rev > expected_rev {
                        st.release.state.purge_slots.remove(&slot);
                        purged_any = true;
                        continue;
                    }
                    match self
                        .bus
                        .inbox_release_notice_purge(seat.name(), slot, cur_rev)
                        .await
                    {
                        Ok(_) => {
                            st.release.state.purge_slots.remove(&slot);
                            purged_any = true;
                        }
                        Err(BusError::Conflict { .. }) => {
                            if matches!(
                                self.confirm_fence_ownership(seat, st).await,
                                Err(BusError::LeaseLost { .. })
                            ) {
                                return;
                            }
                            failed_any = true;
                        }
                        Err(e) => {
                            tracing::warn!(
                                target: "hgl_ai_bridge",
                                seat = %seat.name(),
                                slot,
                                "could not purge release notice slot at rev {cur_rev}: {e}"
                            );
                            failed_any = true;
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        target: "hgl_ai_bridge",
                        seat = %seat.name(),
                        slot,
                        "could not purge completed release notice slot: {e}"
                    );
                    failed_any = true;
                }
            }
        }
        if purged_any
            && self
                .sync_release_tries(seat, st, SETTLE_TRIES)
                .await
                .is_err()
        {
            failed_any = true;
        }
        if failed_any && !*seat.lost.borrow() {
            st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
        }
    }

    /// Adopt previous release state at startup, claim this bridge's lease fence,
    /// reconcile any deliveries already settled on `ack_floor`, prune expired entries,
    /// send ready notices, and CAS-purge any interrupted or finished payload slots.
    pub(crate) async fn recover_release_state(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) {
        if !seat.cfg.headless || *seat.lost.borrow() {
            return;
        }
        if let Err(e) = self.adopt_release_record(seat, st).await {
            tracing::warn!(seat = %seat.name(), "could not adopt durable release record: {e}");
            if !*seat.lost.borrow() {
                st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
            }
            return;
        }
        let _ = self.reconcile_settled_decisions(seat, st).await;
        st.release.prune_expired(Utc::now());
        if st.release.dirty()
            && self
                .sync_release_tries(seat, st, SETTLE_TRIES)
                .await
                .is_err()
        {
            st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
        }
        self.flush_pending_notices(seat, st).await;
        self.flush_purge_slots(seat, st).await;
        self.schedule_release_retry(seat, st);
    }

    /// Compare-and-set write of `rec` bound to our claimed lease generation and KV
    /// revision. On conflict, verifies the remote fence before confirming the seat lease
    /// and stops the seat immediately if another bridge generation took over.
    async fn put_release_record(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        mut rec: InboxRelease,
    ) -> hgl_ai_bus::Result<()> {
        let lock_name = seat_lock_key(seat.name());
        if *seat.lost.borrow() {
            return Err(BusError::LeaseLost { name: lock_name });
        }
        let Some(my_fence) = st.release.fence.clone() else {
            return Err(BusError::Nats(
                "release record write before lease fence adoption".into(),
            ));
        };
        rec.fence = Some(my_fence.clone());
        if st.release.written.as_ref() == Some(&rec) {
            return Ok(());
        }
        // A failed put may have committed: what the hub holds is unknown until confirmed.
        st.release.written = None;
        match self
            .bus
            .inbox_release_update(seat.name(), &rec, st.release.revision)
            .await
        {
            Ok(new_rev) => {
                st.release.revision = new_rev;
                st.release.written = Some(rec);
                Ok(())
            }
            Err(BusError::Conflict { .. }) => {
                let (remote, remote_rev) = self.bus.inbox_release_get(seat.name()).await?;
                self.confirm_seat_lease(seat).await?;
                if remote_rev <= st.release.revision {
                    // The leader just rejected our CAS at `st.release.revision`, so any
                    // read at or below `st.release.revision` is lagged (including an older
                    // generation's revision). Reject the stale read before interpreting
                    // any fence mismatch and keep state uncertain for reconciliation.
                    return Err(BusError::Conflict {
                        key: hgl_ai_bus::inbox_release_key(seat.name()),
                        expected: st.release.revision,
                    });
                }
                if remote.fence.as_ref() != Some(&my_fence) {
                    self.mark_seat_displaced(
                        seat,
                        format!(
                            "release record fence changed from generation {} to {:?}",
                            my_fence.generation,
                            remote.fence.as_ref().map(|f| f.generation)
                        ),
                    )
                    .await;
                    return Err(BusError::LeaseLost { name: lock_name });
                }
                if remote == rec {
                    st.release.revision = remote_rev;
                    st.release.written = Some(rec);
                    return Ok(());
                }
                // Our fence owns a different committed revision (e.g., an earlier Phase 3
                // write whose reply was lost). Refuse to overwrite it blindly; callers
                // reconcile via `reconcile_uncertain_release_write` first.
                Err(BusError::Conflict {
                    key: hgl_ai_bus::inbox_release_key(seat.name()),
                    expected: st.release.revision,
                })
            }
            Err(e) => Err(e),
        }
    }

    async fn sync_release_tries(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        tries: usize,
    ) -> hgl_ai_bus::Result<()> {
        let mut last = None;
        for attempt in 0..tries {
            if *seat.lost.borrow() {
                return Err(BusError::LeaseLost {
                    name: seat_lock_key(seat.name()),
                });
            }
            if attempt > 0 {
                tokio::time::sleep(self.opts.nak_delay).await;
            }
            let written = match self.adopt_release_record(seat, st).await {
                Ok(()) => {
                    let rec = st.release.state.clone();
                    self.put_release_record(seat, st, rec).await
                }
                Err(e) => Err(e),
            };
            match written {
                Ok(()) => return Ok(()),
                Err(e @ BusError::LeaseLost { .. }) => return Err(e),
                Err(e) => last = Some(e),
            }
        }
        let e = last.expect("an attempt");
        tracing::warn!(seat = %seat.name(), "could not update the durable release record: {e}");
        Err(e)
    }

    /// Persist a bounded chunk of unpersisted decisions (and their individual signed
    /// notice payloads in durably reserved, CAS-fenced reusable slots) before dropping
    /// those deliveries from `InboxHeld` or settling them.
    async fn persist_pending_releases(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        tries: usize,
    ) -> hgl_ai_bus::Result<usize> {
        let mut last = None;
        for attempt in 0..tries {
            if *seat.lost.borrow() {
                return Err(BusError::LeaseLost {
                    name: seat_lock_key(seat.name()),
                });
            }
            if attempt > 0 {
                tokio::time::sleep(self.opts.nak_delay).await;
            }
            if let Err(e) = self.adopt_release_record(seat, st).await {
                if matches!(e, BusError::LeaseLost { .. }) {
                    return Err(e);
                }
                last = Some(e);
                continue;
            }
            if st.release.written.is_none() {
                match self.reconcile_uncertain_release_write(seat, st).await {
                    Ok(newly) if newly > 0 => return Ok(newly),
                    Ok(_) => {}
                    Err(e @ BusError::LeaseLost { .. }) => return Err(e),
                    Err(e) => {
                        last = Some(e);
                        continue;
                    }
                }
            }
            // Clear any interrupted slot reservations before allocating new ones.
            if !st.release.state.reserved_slots.is_empty() {
                self.flush_purge_slots(seat, st).await;
                if *seat.lost.borrow() {
                    return Err(BusError::LeaseLost {
                        name: seat_lock_key(seat.name()),
                    });
                }
                if !st.release.state.reserved_slots.is_empty() {
                    last = Some(BusError::Nats(
                        "previous notice slot reservations still await purge".into(),
                    ));
                    continue;
                }
            }
            if let Some(stream) = st
                .releasing
                .iter()
                .map(|r| r.delivery.stamp().stream_created)
                .max()
            {
                st.observe_release_stream(stream);
                st.releasing.retain(|r| {
                    r.delivery.stamp().stream_created
                        == st.release.state.notes_stream.unwrap_or_default()
                });
            }
            let mut base = st.release.state.clone();
            base.fence = st.release.fence.clone();
            let PlannedChunk {
                mut next,
                indices: chunk,
                notices_to_put,
            } = match plan_release_chunk(seat.name(), &base, &st.releasing, Utc::now()) {
                Ok(planned) => planned,
                Err(e) => {
                    last = Some(e);
                    continue;
                }
            };
            if chunk.is_empty() {
                return Ok(0);
            }
            if !notices_to_put.is_empty() {
                // Phase 1: read-only inspection of each allocated slot, then durably
                // reserve every slot in `InboxRelease.reserved_slots` via index CAS
                // BEFORE mutating any slot payload (so a displaced bridge fails the index
                // CAS and stops without ever touching a replacement's live slot).
                let mut reservations: BTreeMap<u64, u64> = BTreeMap::new();
                let mut stale_live: BTreeMap<u64, u64> = BTreeMap::new();
                let mut inspect_err = None;
                for &slot in notices_to_put.keys() {
                    match self.bus.inbox_release_notice_state(seat.name(), slot).await {
                        Ok((true, live_rev)) => {
                            stale_live.insert(slot, live_rev);
                        }
                        Ok((false, rev)) => {
                            reservations.insert(slot, rev);
                        }
                        Err(e) => {
                            inspect_err = Some(e);
                            break;
                        }
                    }
                }
                if let Some(e) = inspect_err {
                    last = Some(e);
                    continue;
                }
                if !stale_live.is_empty() {
                    let mut reclaim_index = st.release.state.clone();
                    reclaim_index.fence = st.release.fence.clone();
                    reclaim_index.purge_slots.extend(stale_live);
                    match self
                        .put_release_record(seat, st, reclaim_index.clone())
                        .await
                    {
                        Ok(()) => {
                            st.release.state = reclaim_index;
                            self.flush_purge_slots(seat, st).await;
                            if *seat.lost.borrow() {
                                return Err(BusError::LeaseLost {
                                    name: seat_lock_key(seat.name()),
                                });
                            }
                            last = Some(BusError::Nats(
                                "reclaimed unexpected live notice slot; retrying chunk".into(),
                            ));
                            continue;
                        }
                        Err(e @ BusError::LeaseLost { .. }) => return Err(e),
                        Err(e) => {
                            last = Some(e);
                            continue;
                        }
                    }
                }
                let mut reserve_index = st.release.state.clone();
                reserve_index.fence = st.release.fence.clone();
                reserve_index
                    .reserved_slots
                    .extend(reservations.iter().map(|(&s, &r)| (s, r)));
                match self
                    .put_release_record(seat, st, reserve_index.clone())
                    .await
                {
                    Ok(()) => {
                        st.release.state = reserve_index;
                    }
                    Err(e @ BusError::LeaseLost { .. }) => return Err(e),
                    Err(e) => {
                        last = Some(e);
                        continue;
                    }
                }

                // Phase 2: CAS-write each notice payload at its reserved slot revision.
                let mut notice_err = None;
                for (&slot, notice) in &notices_to_put {
                    let expected_slot_rev = reservations[&slot];
                    match self
                        .bus
                        .inbox_release_notice_put(seat.name(), slot, expected_slot_rev, notice)
                        .await
                    {
                        Ok(written_rev) => {
                            if let Some(meta) = next.notices.get_mut(&notice.id) {
                                meta.slot_rev = written_rev;
                            }
                            st.release
                                .notice_bodies
                                .insert(notice.id.clone(), Arc::clone(notice));
                        }
                        Err(BusError::Conflict { .. }) => {
                            match self.confirm_fence_ownership(seat, st).await {
                                Ok(()) => {
                                    notice_err = Some(BusError::Conflict {
                                        key: hgl_ai_bus::inbox_release_notice_slot_key(
                                            seat.name(),
                                            slot,
                                        ),
                                        expected: expected_slot_rev,
                                    });
                                }
                                Err(e @ BusError::LeaseLost { .. }) => return Err(e),
                                Err(e) => notice_err = Some(e),
                            }
                            break;
                        }
                        Err(e) => {
                            notice_err = Some(e);
                            break;
                        }
                    }
                }
                if let Some(e) = notice_err {
                    last = Some(e);
                    continue;
                }
            }

            // Phase 3: CAS-commit decisions + notices (with their exact `slot_rev`) and
            // clear the reservations atomically.
            match self.put_release_record(seat, st, next.clone()).await {
                Ok(()) => {
                    st.release.state = next;
                    for &idx in &chunk {
                        st.releasing[idx].persisted = true;
                    }
                    return Ok(chunk.len());
                }
                Err(e @ BusError::LeaseLost { .. }) => return Err(e),
                Err(e) => last = Some(e),
            }
        }
        let e = last.expect("an attempt");
        tracing::warn!(seat = %seat.name(), "could not persist release decisions: {e}");
        Err(e)
    }

    /// Write `rec` unless it is what was confirmed written last.
    async fn put_watch_record(
        &self,
        seat: &Seat,
        st: &mut SeatState<B::Delivery>,
        rec: InboxHeld,
    ) -> hgl_ai_bus::Result<()> {
        if st.watch.written.as_ref() == Some(&rec) {
            return Ok(());
        }
        let mut rec = rec;
        let size = |rec: &InboxHeld| serde_json::to_string(rec).map_or(usize::MAX, |t| t.len());
        if size(&rec) > hgl_ai_bus::MAX_VALUE_BYTES {
            tracing::warn!(%seat, "the inbox watchdog record is over the KV limit; merging adopted settling dates");
            st.watch.coarsen_adopted(&st.tick_batch);
            rec = st.watch_record();
        }
        if size(&rec) > hgl_ai_bus::MAX_VALUE_BYTES {
            tracing::warn!(%seat, "the inbox watchdog record is still over the KV limit; dropping adopted settling dates");
            let batch = &st.tick_batch;
            st.watch.settling.retain(|s, _| batch.contains_key(s));
            rec = st.watch_record();
        }
        st.watch.written = None;
        self.bus.inbox_held(seat, &rec).await?;
        st.watch.written = Some(rec);
        Ok(())
    }

    /// Bring the record up to the loop's state, trying [`SETTLE_TRIES`] times.
    pub(crate) async fn sync_watch_record(
        &self,
        seat: &Seat,
        st: &mut SeatState<B::Delivery>,
    ) -> hgl_ai_bus::Result<()> {
        self.sync_watch_tries(seat, st, SETTLE_TRIES).await
    }

    /// After each step of a headless seat loop: one attempt, so a hub outage does not
    /// stall the loop. Additions may lag; removals were confirmed before their acks.
    pub(crate) async fn refresh_watch_record(&self, seat: &Seat, st: &mut SeatState<B::Delivery>) {
        if st.watch.written.as_ref() != Some(&st.watch_record()) {
            let _ = self.sync_watch_tries(seat, st, 1).await;
        }
    }

    async fn sync_watch_tries(
        &self,
        seat: &Seat,
        st: &mut SeatState<B::Delivery>,
        tries: usize,
    ) -> hgl_ai_bus::Result<()> {
        let mut last = None;
        for attempt in 0..tries {
            if attempt > 0 {
                tokio::time::sleep(self.opts.nak_delay).await;
            }
            let written = match self.adopt_watch_record(seat, st).await {
                Ok(()) => {
                    let rec = st.watch_record();
                    self.put_watch_record(seat, st, rec).await
                }
                Err(e) => Err(e),
            };
            match written {
                Ok(()) => return Ok(()),
                Err(e) => last = Some(e),
            }
        }
        let e = last.expect("an attempt");
        tracing::warn!(%seat, "could not update the inbox watchdog record: {e}");
        Err(e)
    }

    /// Bring the record up to date on a headless seat before acknowledging deliveries
    /// that have left the loop's state. Whether the record no longer lists them.
    pub(crate) async fn release_watch(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) -> bool {
        !seat.cfg.headless || self.sync_watch_record(seat.name(), st).await.is_ok()
    }

    /// Acknowledge a delivery directly (a moot or ending note the record no longer
    /// lists). A confirmed ack retires its adopted watchdog entries and reconciles any
    /// out-of-order release decisions unpinned by the consumer's `ack_floor`.
    pub(crate) async fn ack_direct(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        d: &B::Delivery,
    ) {
        if d.ack().await.is_ok() && seat.cfg.headless {
            st.watch.confirmed(d.stamp());
            if st.release.has_pending_settlements() {
                self.reconcile_and_flush_releases(seat, st).await;
            }
        }
    }

    /// Persist release decisions, drop the deliveries from the watchdog record, and
    /// acknowledge or terminate them. Until persisted and dropped, they wait in
    /// `releasing`, kept alive, where no turn can start them.
    pub(crate) async fn release(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        ds: impl IntoIterator<Item = PendingRelease<B::Delivery>>,
    ) {
        for item in ds {
            let seq = item.delivery.seq();
            st.resolved_receipts.remove(&seq);
            if let Some(existing) = st
                .releasing
                .iter_mut()
                .find(|r| r.delivery.same_delivery(&item.delivery))
            {
                existing.delivery = item.delivery;
                existing.persisted |= item.persisted;
            } else {
                st.releasing.push(item);
            }
        }
        self.flush_releasing(seat, st, SETTLE_TRIES).await;
    }

    /// Settle what waits in `releasing` once its release decision is persisted and the
    /// watchdog record drops it, draining already-persisted settlements FIRST so a full
    /// index frees room before persisting new items, and draining chunk by chunk if needed.
    pub(crate) async fn flush_releasing(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        tries: usize,
    ) {
        while !st.releasing.is_empty() && !*seat.lost.borrow() {
            if seat.cfg.headless {
                if st.release.adopted && !self.ensure_release_reconciled(seat, st).await {
                    return;
                }
                if !st.releasing.iter().any(|r| r.persisted)
                    && self
                        .persist_pending_releases(seat, st, tries)
                        .await
                        .is_err()
                {
                    self.schedule_release_retry(seat, st);
                    return;
                }
                if self.sync_watch_tries(seat.name(), st, tries).await.is_err() {
                    self.schedule_release_retry(seat, st);
                    return;
                }
            }
            let mut ready_to_settle = Vec::new();
            let mut still_unpersisted = Vec::new();
            for item in std::mem::take(&mut st.releasing) {
                if !seat.cfg.headless || item.persisted {
                    ready_to_settle.push(item);
                } else {
                    still_unpersisted.push(item);
                }
            }
            st.releasing = still_unpersisted;
            if ready_to_settle.is_empty() {
                self.schedule_release_retry(seat, st);
                return;
            }
            let mut tells: Vec<(Arc<PendingNotice>, bool)> = Vec::new();
            let mut release_changed = false;
            for item in ready_to_settle {
                if *seat.lost.borrow() {
                    return;
                }
                if seat.cfg.headless
                    && item.delivery.stamp().stream_created
                        != st.release.state.notes_stream.unwrap_or_default()
                {
                    continue;
                }
                let seq = item.delivery.seq();
                let is_term = !matches!(item.decision, ReleaseDecision::Ack);
                let done = if is_term {
                    item.delivery.term().await
                } else {
                    item.delivery.ack().await
                };
                if !seat.cfg.headless {
                    if let Some(notice) = item.notice {
                        match tells.iter_mut().find(|(n, _)| n.id == notice.id) {
                            Some((_, ok)) => *ok &= done.is_ok(),
                            None => tells.push((notice, done.is_ok())),
                        }
                    }
                    continue;
                }
                if let Err(e) = done {
                    tracing::warn!(
                        target: "hgl_ai_bridge",
                        seat = %seat.name(),
                        seq,
                        action = ?item.decision,
                        "release failed; decision kept for redelivery: {e}"
                    );
                    continue;
                }
                st.watch
                    .confirmed_settlement(item.delivery.stamp(), is_term);
                release_changed |= st.release.mark_settled(item.delivery.stamp());
            }
            if !seat.cfg.headless {
                if let Ok(to) = self.cfg.controller() {
                    for (notice, ok) in tells {
                        if ok {
                            let _ = self.send_pending_notice(&to, &notice).await;
                        }
                    }
                }
                return;
            }
            if st.release.has_pending_settlements() {
                release_changed |= self.reconcile_settled_decisions(seat, st).await;
            }
            if release_changed
                && self
                    .sync_release_tries(seat, st, SETTLE_TRIES)
                    .await
                    .is_err()
            {
                st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
            }
            self.flush_pending_notices(seat, st).await;
            self.flush_purge_slots(seat, st).await;
            self.schedule_release_retry(seat, st);
        }
    }

    /// Send every pending notice whose deliveries have all been terminated, reconciling
    /// prior publication against `HGL_NOTES` retention beyond the duplicate window,
    /// moving finished `(slot, slot_rev)` into `purge_slots`, and CAS-purging them.
    pub(crate) async fn flush_pending_notices(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) {
        if !seat.cfg.headless || !st.release.adopted || *seat.lost.borrow() {
            return;
        }
        if !self.ensure_release_reconciled(seat, st).await {
            return;
        }
        let ready: Vec<(String, u64, u64)> = st
            .release
            .state
            .notices
            .values()
            .filter(|n| n.wait_for.is_empty())
            .map(|n| (n.id.clone(), n.slot, n.slot_rev))
            .collect();
        if ready.is_empty() {
            return;
        }
        let to = match self.cfg.controller() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    target: "hgl_ai_bridge",
                    seat = %seat.name(),
                    "pending notices not sent: {e}"
                );
                st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
                return;
            }
        };
        let mut index_changed = false;
        let mut failed_any = false;
        for (id, slot, slot_rev) in ready {
            if *seat.lost.borrow() {
                return;
            }
            let notice = if let Some(cached) = st.release.notice_bodies.get(&id) {
                Arc::clone(cached)
            } else {
                match self
                    .bus
                    .inbox_release_notice_get(seat.name(), slot, &id)
                    .await
                {
                    Ok((_, observed_rev)) if observed_rev < slot_rev => {
                        tracing::warn!(
                            target: "hgl_ai_bridge",
                            seat = %seat.name(),
                            id = %id,
                            slot,
                            observed_rev,
                            slot_rev,
                            "pending notice payload read lagged behind indexed slot_rev; retaining notice for retry"
                        );
                        failed_any = true;
                        continue;
                    }
                    Ok((Some(loaded), _)) => {
                        let loaded = Arc::new(loaded);
                        st.release
                            .notice_bodies
                            .insert(id.clone(), Arc::clone(&loaded));
                        loaded
                    }
                    Ok((None, observed_rev)) => {
                        tracing::warn!(
                            target: "hgl_ai_bridge",
                            seat = %seat.name(),
                            id = %id,
                            slot,
                            observed_rev,
                            slot_rev,
                            "dropping pending notice whose signed payload is missing or invalid"
                        );
                        st.release.state.notices.remove(&id);
                        st.release.reconcile_notices.remove(&id);
                        st.release.state.purge_slots.insert(slot, slot_rev);
                        index_changed = true;
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(
                            target: "hgl_ai_bridge",
                            seat = %seat.name(),
                            id = %id,
                            slot,
                            "could not read pending notice payload: {e}"
                        );
                        failed_any = true;
                        continue;
                    }
                }
            };
            if st.release.reconcile_notices.contains(&id) {
                let from = notice.after_seq.saturating_add(1).max(1);
                match self.bus.retained_note(&to, from, &notice.id).await {
                    Ok(Some(seq)) => {
                        tracing::info!(
                            target: "hgl_ai_bridge",
                            seat = %seat.name(),
                            id = %id,
                            seq,
                            "reconciled prior pending notice publication in HGL_NOTES"
                        );
                        st.release.state.notices.remove(&id);
                        st.release.notice_bodies.remove(&id);
                        st.release.reconcile_notices.remove(&id);
                        st.release.state.purge_slots.insert(slot, slot_rev);
                        index_changed = true;
                        continue;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!(
                            target: "hgl_ai_bridge",
                            seat = %seat.name(),
                            id = %id,
                            "could not check prior notice publication in HGL_NOTES: {e}"
                        );
                        failed_any = true;
                        continue;
                    }
                }
            }
            st.release.reconcile_notices.insert(id.clone());
            if self.send_pending_notice(&to, &notice).await {
                st.release.state.notices.remove(&id);
                st.release.notice_bodies.remove(&id);
                st.release.reconcile_notices.remove(&id);
                st.release.state.purge_slots.insert(slot, slot_rev);
                index_changed = true;
            } else {
                failed_any = true;
            }
        }
        if index_changed {
            match self.sync_release_tries(seat, st, SETTLE_TRIES).await {
                Ok(()) => self.flush_purge_slots(seat, st).await,
                Err(_) => failed_any = true,
            }
        }
        if failed_any && !*seat.lost.borrow() {
            st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
        }
    }

    /// Retry pending release recovery, `ack_floor` reconciliation, dirty release writes,
    /// unsent ready notices, or interrupted notice slot purges.
    pub(crate) async fn tick_release_retry(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) {
        if !seat.cfg.headless || *seat.lost.borrow() {
            return;
        }
        st.release.retry_at = None;
        if !st.release.adopted {
            self.recover_release_state(seat, st).await;
            return;
        }
        if !self.ensure_release_reconciled(seat, st).await {
            return;
        }
        let reconciled = self.reconcile_settled_decisions(seat, st).await;
        let pruned = st.release.prune_expired(Utc::now());
        if (reconciled || pruned || st.release.dirty())
            && self.sync_release_tries(seat, st, 1).await.is_err()
        {
            st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
        }
        self.flush_releasing(seat, st, 1).await;
        self.flush_pending_notices(seat, st).await;
        self.flush_purge_slots(seat, st).await;
        self.schedule_release_retry(seat, st);
    }

    async fn send_pending_notice(&self, to: &Seat, notice: &PendingNotice) -> bool {
        let mut n = hgl_ai_proto::Note::new(
            notice.from.clone(),
            to.clone(),
            Kind::Note,
            notice.body.clone(),
        );
        if let Some(t) = &notice.task {
            n.repo = Some(t.repo.clone());
            n.issue = t.issue;
        }
        match self.bus.send_with_id(&n, &notice.id).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(
                    target: "hgl_ai_bridge",
                    id = %notice.id,
                    reason = ?notice.reason,
                    "sending pending notice to {}: {e}",
                    n.recipient
                );
                false
            }
        }
    }

    /// Acknowledge only the deliveries selected when the tick started, after the record moves
    /// it from held to settling under the tick's time. Without that write nothing is
    /// acknowledged and the batch stays held. An ack left unconfirmed stays settling (it
    /// may have been accepted) and is tried again with the next tick. Whether every
    /// delivery of the batch was acknowledged.
    pub(crate) async fn settle_tick_batch(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        batch: &[DeliveryStamp],
        ds: &[Arc<B::Delivery>],
    ) -> bool {
        let Some(first) = batch.first() else {
            return true;
        };
        let stream = first.stream_created;
        if stream != st.release.state.notes_stream.unwrap_or_default()
            || batch
                .iter()
                .any(|s| st.tick_batch.get(&s.seq).is_none_or(|d| d.stamp() != *s))
        {
            return false;
        }
        let since = ds
            .iter()
            .filter(|d| d.note().kind == Kind::Tick && d.stamp().stream_created == stream)
            .map(|d| d.published_at())
            .max()
            .unwrap_or_else(Utc::now);
        let before: BTreeMap<u64, DateTime<Utc>> = batch
            .iter()
            .filter_map(|s| st.watch.settling.get(&s.seq).map(|at| (s.seq, *at)))
            .collect();
        for s in batch {
            st.watch.settling.entry(s.seq).or_insert(since);
        }
        if self.sync_watch_record(seat.name(), st).await.is_err() {
            for s in batch {
                st.watch.settling.remove(&s.seq);
            }
            st.watch.settling.extend(before);
            return false;
        }
        let mut complete = true;
        let mut acked_any = false;
        // A replacement can exist before the seat has received its first
        // delivery. An old ACK subject can still reach the new consumer.
        for s in batch {
            let Ok(current) = self.bus.inbox_stream(seat.name()).await else {
                return false;
            };
            if !st.observe_release_stream(current) || current != s.stream_created {
                return false;
            }
            if st.tick_batch[&s.seq].ack().await.is_ok() {
                st.watch.confirmed(*s);
                st.tick_batch.remove(&s.seq);
                acked_any = true;
            } else {
                complete = false;
            }
        }
        st.retire_adopted();
        if acked_any && seat.cfg.headless && st.release.has_pending_settlements() {
            self.reconcile_and_flush_releases(seat, st).await;
        }
        complete
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::Utc;
    use hgl_ai_bus::{
        InboxRelease, NoticeReason, PendingNotice, RELEASE_ADMIT_LIMIT, RELEASE_VALUE_LIMIT,
        ReleaseFence, encoded_inbox_release_size,
    };
    use hgl_ai_proto::{Kind, Note, Seat};

    use super::{PendingRelease, WatchRecord, plan_release_chunk};
    use crate::Target;
    use crate::completion::{MAX_CANNOT_START_GROUP, cannot_start_releases};

    /// r6 6158102452: a confirmed ack is remembered however many follow it, until enough
    /// deliveries have arrived that no handle fetched before it can still be queued.
    #[test]
    fn an_ack_is_remembered_until_buffered_handles_drain() {
        let drain = 73;
        let mut w = WatchRecord::default();
        let stamp = |seq| hgl_ai_bus::DeliveryStamp {
            seq,
            stream_created: 0,
        };
        w.confirmed(stamp(2));
        assert_eq!(
            w.was_settled(hgl_ai_bus::DeliveryStamp {
                seq: 2,
                stream_created: 1
            }),
            None
        );
        for seq in 3..5_000 {
            w.confirmed(stamp(seq));
        }
        assert!(w.was_acked(2), "a large tick does not evict it");
        for _ in 0..drain {
            w.received(drain);
        }
        assert!(
            w.was_acked(2),
            "a handle fetched before the ack may still arrive"
        );
        w.received(drain);
        assert!(!w.was_acked(2));
        assert!(w.settled.is_empty(), "memory drains with deliveries");
    }

    /// r5 6163723246 & 6164097737 (P2 · incremental chunk planning & O(N) slot
    /// allocation & generation headroom): planning 1,000 ACKs and 1,000 distinct
    /// dead-letter notices allocates unique slots in one pass and leaves headroom for a
    /// generation-width growth (`9 -> u64::MAX`) under `RELEASE_VALUE_LIMIT`.
    #[test]
    fn incremental_chunk_planning_scales_linearly_and_respects_cas_limit() {
        let seat = Seat::new("claude").unwrap();
        let now = Utc::now();
        let ack_items: Vec<PendingRelease<hgl_ai_bus::Delivery>> = (1..=1_000u64)
            .map(|seq| {
                let n = Note::new(seat.clone(), seat.clone(), Kind::Note, "ok");
                PendingRelease::ack(Arc::new(hgl_ai_bus::Delivery::detached(seq, 1, n)))
            })
            .collect();
        let planned = plan_release_chunk(&seat, &InboxRelease::default(), &ack_items, now).unwrap();
        assert_eq!(planned.indices.len(), 1_000);
        assert!(planned.notices_to_put.is_empty());
        assert_eq!(planned.next.decisions.len(), 1_000);
        assert!(encoded_inbox_release_size(&seat, &planned.next).unwrap() <= RELEASE_ADMIT_LIMIT);

        // 1,000 distinct dead-letter notices allocate slots 0..1000 via SlotAllocator.
        let dl_items: Vec<PendingRelease<hgl_ai_bus::Delivery>> = (1..=1_000u64)
            .map(|seq| {
                let n = Note::new(seat.clone(), seat.clone(), Kind::Note, "boom");
                let notice = Arc::new(PendingNotice {
                    id: hgl_ai_proto::dead_letter_notice_id(&seat, seq),
                    reason: NoticeReason::DeadLetter,
                    wait_for: [seq].into(),
                    after_seq: seq,
                    from: seat.clone(),
                    task: None,
                    body: format!("[bridge] Dead letter: seq {seq}"),
                    created_at: now,
                });
                PendingRelease::dead_letter(
                    Arc::new(hgl_ai_bus::Delivery::detached(seq, 1, n)),
                    Some(notice),
                )
            })
            .collect();
        let base = InboxRelease {
            notes_stream: None,
            fence: Some(ReleaseFence {
                generation: 9,
                lease_token: "0123456789abcdef0123456789abcdef".into(),
            }),
            ..Default::default()
        };
        let planned_dl = plan_release_chunk(&seat, &base, &dl_items, now).unwrap();
        assert_eq!(planned_dl.indices.len(), 1_000);
        assert_eq!(planned_dl.notices_to_put.len(), 1_000);
        let slots: Vec<u64> = planned_dl.notices_to_put.keys().copied().collect();
        assert_eq!(slots, (0..1_000u64).collect::<Vec<_>>());
        // Growing generation from 9 to u64::MAX still fits below RELEASE_VALUE_LIMIT.
        let mut next_gen = planned_dl.next;
        next_gen.fence.as_mut().unwrap().generation = u64::MAX;
        let next_size = encoded_inbox_release_size(&seat, &next_gen).unwrap();
        assert!(
            next_size <= RELEASE_VALUE_LIMIT,
            "{next_size} > {RELEASE_VALUE_LIMIT}"
        );
    }

    /// r5 6164097737 (P2 · bound group membership in the first chunk): 131,000 seven-digit
    /// deliveries split into bounded `CannotStart` groups of at most
    /// `MAX_CANNOT_START_GROUP` so the first chunk commits cleanly within
    /// `RELEASE_ADMIT_LIMIT`.
    #[test]
    fn large_cannot_start_batch_splits_into_bounded_groups_for_first_chunk() {
        let seat = Seat::new("claude").unwrap();
        let now = Utc::now();
        let ds: Vec<Arc<hgl_ai_bus::Delivery>> = (1_000_000..1_131_000u64)
            .map(|seq| {
                let n = Note::new(seat.clone(), seat.clone(), Kind::Note, "x");
                Arc::new(hgl_ai_bus::Delivery::detached(seq, 1, n))
            })
            .collect();
        let releases = cannot_start_releases(
            "host",
            &seat,
            &Target::Inbox,
            "missing bin",
            ds,
            Some(MAX_CANNOT_START_GROUP),
        );
        assert_eq!(releases.len(), 131_000);
        assert!(
            releases
                .iter()
                .all(|r| r.notice.as_ref().unwrap().wait_for.len() <= MAX_CANNOT_START_GROUP)
        );
        let planned = plan_release_chunk(&seat, &InboxRelease::default(), &releases, now).unwrap();
        assert!(
            !planned.indices.is_empty() && planned.indices.len() < releases.len(),
            "first chunk commits a bounded prefix: {}",
            planned.indices.len()
        );
        let size = encoded_inbox_release_size(&seat, &planned.next).unwrap();
        assert!(
            size <= RELEASE_ADMIT_LIMIT,
            "first chunk fits within RELEASE_ADMIT_LIMIT: {size}"
        );

        // Ordinary seats pass `max_group = None` and keep one shared notice across the
        // 256/257 boundary.
        let ordinary_ds: Vec<Arc<hgl_ai_bus::Delivery>> = (1..=257u64)
            .map(|seq| {
                let n = Note::new(seat.clone(), seat.clone(), Kind::Note, "x");
                Arc::new(hgl_ai_bus::Delivery::detached(seq, 1, n))
            })
            .collect();
        let ordinary = cannot_start_releases(
            "host",
            &seat,
            &Target::Inbox,
            "missing bin",
            ordinary_ds,
            None,
        );
        assert_eq!(ordinary.len(), 257);
        let first_id = &ordinary[0].notice.as_ref().unwrap().id;
        assert!(
            ordinary
                .iter()
                .all(|r| &r.notice.as_ref().unwrap().id == first_id),
            "ordinary seat shares one notice across 257 deliveries"
        );
    }
}
