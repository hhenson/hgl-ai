//! What a headless controller's bridge tells the inbox watchdog (hgl-ai#731) and its
//! durable, authenticated release decisions and pending notices (hgl-ai#764).
//!
//! The watchdog record ([`InboxHeld`]) lists, from the seat loop's state, the deliveries
//! held for the tick (`held`), those owed a turn (`owed`), and a tick's batch while it is
//! acknowledged (`settling`). Before a handled delivery leaves `owed` or is acknowledged
//! or terminated, its decision (and any dead-letter or cannot-start notice, stored in its
//! own signed reusable KV slot `inbox.release.<seat>.n.<slot>` with a stable message ID)
//! is persisted to the fenced, CAS-updated release index ([`InboxRelease`]). Once
//! persisted, the delivery is dropped from `InboxHeld` and acknowledged or terminated
//! with consumer confirmation. A failed or unconfirmed ack/terminate keeps its decision
//! pending for redelivery, restart, or consumer `ack_floor` reconciliation; a pending
//! notice stays persisted across termination and restart until publication is confirmed
//! (reconciling prior publication via `HGL_NOTES` retention beyond the duplicate window),
//! after which its payload slot is purged via subject rollup to reclaim stream storage.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{
    BusError, InboxHeld, InboxRelease, PendingNotice, RELEASE_VALUE_LIMIT, ReleaseDecision,
    ReleaseEntry, ReleaseFence, encoded_inbox_release_size,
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
    notices_to_put: BTreeMap<String, (u64, Arc<PendingNotice>)>,
}

/// Build the largest chunk of unpersisted `(seq, decision, optional notice)` items that
/// fits within [`RELEASE_VALUE_LIMIT`] using O(1) incremental sizing per item, then
/// verify the exact final signed envelope size once per chunk.
fn plan_release_chunk<D: DeliveryApi>(
    seat: &Seat,
    base: &InboxRelease,
    releasing: &[PendingRelease<D>],
    now: DateTime<Utc>,
) -> hgl_ai_bus::Result<PlannedChunk> {
    let mut next = base.clone();
    let mut est_bytes = encoded_inbox_release_size(seat, &next)?;
    let mut chunk: Vec<usize> = Vec::new();
    let mut added_decisions: Vec<(usize, u64, Option<String>)> = Vec::new();
    let mut notices_to_put: BTreeMap<String, (u64, Arc<PendingNotice>)> = BTreeMap::new();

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
            let slot = next.allocate_slot();
            let meta = notice.meta(slot);
            let val_json = serde_json::to_string(&meta)
                .map_err(|e| BusError::Nats(format!("encoding pending notice meta: {e}")))?;
            delta += escaped_entry_delta(&notice.id, &val_json);
            Some((slot, meta, Arc::clone(notice)))
        } else {
            None
        };

        if est_bytes + delta > RELEASE_VALUE_LIMIT && !chunk.is_empty() {
            break;
        }
        let mut added_notice_id = None;
        if let Some((slot, meta, notice)) = allocated_meta {
            let id = notice.id.clone();
            next.notices.insert(id.clone(), meta);
            notices_to_put.insert(id.clone(), (slot, notice));
            added_notice_id = Some(id);
        }
        if adding_decision {
            next.decisions.insert(seq, entry);
        }
        est_bytes += delta;
        chunk.push(idx);
        added_decisions.push((idx, seq, added_notice_id));
    }

    // Verify the exact final signed envelope size once per chunk; trim from the tail if
    // needed so we never attempt an oversized broker CAS.
    while !chunk.is_empty() && encoded_inbox_release_size(seat, &next)? > RELEASE_VALUE_LIMIT {
        if chunk.len() == 1 {
            return Err(BusError::Nats(format!(
                "state {} exceeds the release limit of {RELEASE_VALUE_LIMIT} bytes",
                hgl_ai_bus::inbox_release_key(seat)
            )));
        }
        let Some((_, seq, added_notice_id)) = added_decisions.pop() else {
            break;
        };
        chunk.pop();
        if !base.decisions.contains_key(&seq) {
            next.decisions.remove(&seq);
        }
        if let Some(id) = added_notice_id {
            let still_referenced = chunk
                .iter()
                .any(|&i| releasing[i].notice.as_ref().is_some_and(|n| n.id == id));
            if !still_referenced && !base.notices.contains_key(&id) {
                next.notices.remove(&id);
                notices_to_put.remove(&id);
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
    /// cannot-start batch so memory stays linear in batch size).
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
    settled: std::collections::VecDeque<(u64, u64, bool)>,
    /// Deliveries taken from the inbox so far.
    received: u64,

    /// The record last confirmed written; `None` when unknown.
    written: Option<InboxHeld>,
}

impl WatchRecord {
    /// The hub confirmed the ack of `seq`.
    pub(crate) fn confirmed(&mut self, seq: u64) {
        self.confirmed_settlement(seq, false);
    }

    /// The hub confirmed the ack (`is_term == false`) or term (`is_term == true`) of `seq`.
    pub(crate) fn confirmed_settlement(&mut self, seq: u64, is_term: bool) {
        self.settling.remove(&seq);
        self.settled.push_back((seq, self.received, is_term));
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
    pub(crate) fn was_settled(&self, seq: u64) -> Option<bool> {
        self.settled
            .iter()
            .find(|(s, _, _)| *s == seq)
            .map(|(_, _, is_term)| *is_term)
    }

    #[cfg(test)]
    pub(crate) fn was_acked(&self, seq: u64) -> bool {
        self.was_settled(seq) == Some(false)
    }
}

/// The bridge's side of the durable release record, beside [`WatchRecord`].
#[derive(Default)]
pub(crate) struct ReleaseRecord {
    /// Pending release decisions, pending notice metadata, and slots pending purge.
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
    /// Next time to retry flushing release state, reconciling `ack_floor`, or sending notices.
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
    pub(crate) fn mark_settled(&mut self, seq: u64) -> bool {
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
    /// Pruned notices enqueue their payload slot into `purge_slots` so storage is reclaimed.
    pub(crate) fn prune_expired(&mut self, now: DateTime<Utc>) -> bool {
        let decision_cutoff = now - RELEASE_RETENTION;
        let notice_cutoff = now - NOTICE_RETENTION;
        let before_d = self.state.decisions.len();
        self.state
            .decisions
            .retain(|_, entry| entry.decided_at > decision_cutoff);
        let expired_notices: Vec<(String, u64)> = self
            .state
            .notices
            .iter()
            .filter(|(_, notice)| notice.created_at <= notice_cutoff)
            .map(|(id, notice)| (id.clone(), notice.slot))
            .collect();
        let before_n = self.state.notices.len();
        for (id, slot) in expired_notices {
            self.state.notices.remove(&id);
            self.state.purge_slots.insert(slot);
        }
        let kept = &self.state.notices;
        self.notice_bodies.retain(|id, _| kept.contains_key(id));
        self.reconcile_notices.retain(|id| kept.contains_key(id));
        self.state.decisions.len() != before_d || self.state.notices.len() != before_n
    }
}

impl<D: DeliveryApi> SeatState<D> {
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
    /// - If another bridge took over BEFORE `confirm_seat_lease`, `confirm_seat_lease`
    ///   fails with `LeaseLost` and stops this bridge before any CAS write.
    /// - If another bridge took over AFTER `confirm_seat_lease` and claimed the index,
    ///   CAS at `rev` fails with `Conflict`, and re-confirming the lease fails with
    ///   `LeaseLost` and stops this bridge without erasing the replacement's fence.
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
        merged
            .purge_slots
            .extend(previous.purge_slots.iter().copied());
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
    /// whose stream sequence is now at or below the consumer's `ack_floor` (e.g. after a
    /// crash post-TERM, a lost TERM reply, a startup consumer-info error, or an earlier
    /// held sequence finally acknowledging).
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
        let floor = match self.bus.inbox_settled_through(seat.name()).await {
            Ok(Some(floor)) => floor,
            Ok(None) => return false,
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
        if settled.is_empty() {
            return false;
        }
        let mut changed = false;
        for (seq, is_term) in settled {
            st.watch.confirmed_settlement(seq, is_term);
            lock(&seat.failures).clear(seq);
            st.releasing.retain(|r| r.delivery.seq() != seq);
            changed |= st.release.mark_settled(seq);
        }
        changed
    }

    /// Reconcile `ack_floor` after any settlement, persist updates, flush ready notices,
    /// and reclaim any completed payload slots.
    async fn reconcile_and_flush_releases(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) {
        if !seat.cfg.headless || !st.release.adopted || *seat.lost.borrow() {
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

    /// Purge any orphaned notice payload slots left behind by a crash between
    /// `inbox_release_notice_put` and the subsequent index CAS commit.
    async fn sweep_orphan_notice_slots(&self, seat: &Arc<SeatRt>, st: &SeatState<B::Delivery>) {
        if !seat.cfg.headless || !st.release.adopted || *seat.lost.borrow() {
            return;
        }
        let mut active: BTreeSet<u64> = st.release.state.purge_slots.clone();
        for n in st.release.state.notices.values() {
            active.insert(n.slot);
        }
        let max_active = active.last().copied().unwrap_or(0);
        let limit = max_active.saturating_add(64);
        let mut slot = 0u64;
        while slot <= limit {
            if *seat.lost.borrow() {
                return;
            }
            if active.contains(&slot) {
                slot += 1;
                continue;
            }
            match self
                .bus
                .inbox_release_notice_has_live(seat.name(), slot)
                .await
            {
                Ok(true) => {
                    tracing::info!(
                        target: "hgl_ai_bridge",
                        seat = %seat.name(),
                        slot,
                        "purging orphaned release notice payload slot after restart"
                    );
                    let _ = self.bus.inbox_release_notice_purge(seat.name(), slot).await;
                    slot += 1;
                }
                Ok(false) => {
                    if slot >= max_active {
                        break;
                    }
                    slot += 1;
                }
                Err(e) => {
                    tracing::warn!(
                        target: "hgl_ai_bridge",
                        seat = %seat.name(),
                        slot,
                        "could not inspect release notice slot: {e}"
                    );
                    break;
                }
            }
        }
    }

    /// Purge every finished notice payload slot listed in `InboxRelease.purge_slots` via
    /// subject rollup (`KV-Operation: PURGE`, `Nats-Rollup: sub`), then remove the purged
    /// slots from `InboxRelease`.
    async fn flush_purge_slots(&self, seat: &Arc<SeatRt>, st: &mut SeatState<B::Delivery>) {
        if !seat.cfg.headless
            || !st.release.adopted
            || *seat.lost.borrow()
            || st.release.state.purge_slots.is_empty()
        {
            return;
        }
        let slots: Vec<u64> = st.release.state.purge_slots.iter().copied().collect();
        let mut purged_any = false;
        let mut failed_any = false;
        for slot in slots {
            if *seat.lost.borrow() {
                return;
            }
            match self.bus.inbox_release_notice_purge(seat.name(), slot).await {
                Ok(()) => {
                    st.release.state.purge_slots.remove(&slot);
                    purged_any = true;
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
    /// sweep orphaned payload slots, send ready notices, and finish pending slot purges.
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
        self.sweep_orphan_notice_slots(seat, st).await;
        self.flush_pending_notices(seat, st).await;
        self.flush_purge_slots(seat, st).await;
        self.schedule_release_retry(seat, st);
    }

    /// Compare-and-set write of `rec` bound to our claimed lease generation and KV
    /// revision. On conflict, verifies the seat lease and remote fence and stops the seat
    /// immediately if another bridge generation took over.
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
                // Read remote revision BEFORE confirming lease so we cannot read a
                // replacement's state and reuse a stale lease check.
                let (remote, remote_rev) = self.bus.inbox_release_get(seat.name()).await?;
                self.confirm_seat_lease(seat).await?;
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
                st.release.revision = remote_rev;
                if remote == rec {
                    st.release.written = Some(rec);
                    return Ok(());
                }
                match self
                    .bus
                    .inbox_release_update(seat.name(), &rec, remote_rev)
                    .await
                {
                    Ok(new_rev) => {
                        st.release.revision = new_rev;
                        st.release.written = Some(rec);
                        Ok(())
                    }
                    Err(BusError::Conflict { .. }) => {
                        let (remote2, _) = self.bus.inbox_release_get(seat.name()).await?;
                        self.confirm_seat_lease(seat).await?;
                        if remote2.fence.as_ref() != Some(&my_fence) {
                            self.mark_seat_displaced(
                                seat,
                                format!(
                                    "release record fence changed from generation {} to {:?}",
                                    my_fence.generation,
                                    remote2.fence.as_ref().map(|f| f.generation)
                                ),
                            )
                            .await;
                            return Err(BusError::LeaseLost { name: lock_name });
                        }
                        Err(BusError::Conflict {
                            key: hgl_ai_bus::inbox_release_key(seat.name()),
                            expected: remote_rev,
                        })
                    }
                    Err(e) => Err(e),
                }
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
    /// notice payloads in reusable slots) to `HGL_STATE/inbox.release.>` before dropping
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
            let mut base = st.release.state.clone();
            base.fence = st.release.fence.clone();
            let PlannedChunk {
                next,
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
            let mut notice_err = None;
            for (id, (slot, notice)) in &notices_to_put {
                if let Err(e) = self
                    .bus
                    .inbox_release_notice_put(seat.name(), *slot, notice)
                    .await
                {
                    notice_err = Some(e);
                    break;
                }
                st.release
                    .notice_bodies
                    .insert(id.clone(), Arc::clone(notice));
            }
            if let Some(e) = notice_err {
                last = Some(e);
                continue;
            }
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
            st.watch.confirmed(d.seq());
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
            if let Some(existing) = st.releasing.iter_mut().find(|r| r.delivery.seq() == seq) {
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
                // Settle already-persisted items BEFORE trying to persist new ones so a
                // full index can drain saved settlements and free room for new work.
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
                    if done.is_ok() {
                        lock(&seat.failures).clear(seq);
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
                st.watch.confirmed_settlement(seq, is_term);
                lock(&seat.failures).clear(seq);
                release_changed |= st.release.mark_settled(seq);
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
    /// moving finished slots into `purge_slots`, and purging them via subject rollup.
    pub(crate) async fn flush_pending_notices(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) {
        if !seat.cfg.headless || !st.release.adopted || *seat.lost.borrow() {
            return;
        }
        let ready: Vec<(String, u64)> = st
            .release
            .state
            .notices
            .values()
            .filter(|n| n.wait_for.is_empty())
            .map(|n| (n.id.clone(), n.slot))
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
        for (id, slot) in ready {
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
                    Ok(Some(loaded)) => {
                        let loaded = Arc::new(loaded);
                        st.release
                            .notice_bodies
                            .insert(id.clone(), Arc::clone(&loaded));
                        loaded
                    }
                    Ok(None) => {
                        tracing::warn!(
                            target: "hgl_ai_bridge",
                            seat = %seat.name(),
                            id = %id,
                            slot,
                            "dropping pending notice whose signed payload is missing or invalid"
                        );
                        st.release.state.notices.remove(&id);
                        st.release.reconcile_notices.remove(&id);
                        st.release.state.purge_slots.insert(slot);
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
                        st.release.state.purge_slots.insert(slot);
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
            // Any future retry after an uncertain send outcome must check HGL_NOTES first.
            st.release.reconcile_notices.insert(id.clone());
            if self.send_pending_notice(&to, &notice).await {
                st.release.state.notices.remove(&id);
                st.release.notice_bodies.remove(&id);
                st.release.reconcile_notices.remove(&id);
                st.release.state.purge_slots.insert(slot);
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

    /// Acknowledge a tick's batch, `tick_seqs` from `tick_batch`, after the record moves
    /// it from held to settling under the tick's time. Without that write nothing is
    /// acknowledged and the batch stays held. An ack left unconfirmed stays settling (it
    /// may have been accepted) and is tried again with the next tick. Whether every
    /// delivery of the batch was acknowledged.
    pub(crate) async fn settle_tick_batch(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        tick_seqs: &[u64],
        ds: &[Arc<B::Delivery>],
    ) -> bool {
        if tick_seqs.is_empty() {
            return true;
        }
        let since = ds
            .iter()
            .filter(|d| d.note().kind == Kind::Tick)
            .map(|d| d.published_at())
            .max()
            .unwrap_or_else(Utc::now);
        let before: BTreeMap<u64, DateTime<Utc>> = tick_seqs
            .iter()
            .filter_map(|s| st.watch.settling.get(s).map(|at| (*s, *at)))
            .collect();
        for seq in tick_seqs {
            st.watch.settling.entry(*seq).or_insert(since);
        }
        if self.sync_watch_record(seat.name(), st).await.is_err() {
            for seq in tick_seqs {
                st.watch.settling.remove(seq);
            }
            st.watch.settling.extend(before);
            return false;
        }
        let mut complete = true;
        let mut acked_any = false;
        for seq in tick_seqs {
            if st.tick_batch[seq].ack().await.is_ok() {
                st.tick_batch.remove(seq);
                st.watch.confirmed(*seq);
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
    use hgl_ai_bus::{InboxRelease, RELEASE_VALUE_LIMIT, encoded_inbox_release_size};
    use hgl_ai_proto::{Kind, Note, Seat};

    use super::{PendingRelease, WatchRecord, plan_release_chunk};

    /// r6 6158102452: a confirmed ack is remembered however many follow it, until enough
    /// deliveries have arrived that no handle fetched before it can still be queued.
    #[test]
    fn an_ack_is_remembered_until_buffered_handles_drain() {
        let drain = 73;
        let mut w = WatchRecord::default();
        w.confirmed(2);
        for seq in 3..5_000 {
            w.confirmed(seq);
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

    /// r5 6163723246 (P2 · incremental chunk sizing): planning 1,000 deliveries does not
    /// re-encode the growing index per delivery and stays within `RELEASE_VALUE_LIMIT`.
    #[test]
    fn incremental_chunk_planning_scales_linearly_and_respects_cas_limit() {
        let seat = Seat::new("claude").unwrap();
        let now = Utc::now();
        let items: Vec<PendingRelease<hgl_ai_bus::Delivery>> = (1..=1_000u64)
            .map(|seq| {
                let n = Note::new(seat.clone(), seat.clone(), Kind::Note, "ok");
                PendingRelease::ack(Arc::new(hgl_ai_bus::Delivery::detached(seq, 1, n)))
            })
            .collect();
        let planned = plan_release_chunk(&seat, &InboxRelease::default(), &items, now).unwrap();
        assert_eq!(planned.indices.len(), 1_000);
        assert!(planned.notices_to_put.is_empty());
        assert_eq!(planned.next.decisions.len(), 1_000);
        let exact = encoded_inbox_release_size(&seat, &planned.next).unwrap();
        assert!(
            exact <= RELEASE_VALUE_LIMIT,
            "{exact} > {RELEASE_VALUE_LIMIT}"
        );
    }
}
