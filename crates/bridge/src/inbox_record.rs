//! What a headless controller's bridge tells the inbox watchdog (hgl-ai#731) and its
//! durable, authenticated release decisions and pending notices (hgl-ai#764).
//!
//! The watchdog record ([`InboxHeld`]) lists, from the seat loop's state, the deliveries
//! held for the tick (`held`), those owed a turn (`owed`), and a tick's batch while it is
//! acknowledged (`settling`). Before a handled delivery leaves `owed` or is acknowledged
//! or terminated, its decision (and any dead-letter or cannot-start notice, with a stable
//! message ID) is persisted to the authenticated release record ([`InboxRelease`]). Once
//! persisted, the delivery is dropped from `InboxHeld` and acknowledged or terminated. A
//! failed ack or terminate keeps its decision pending for redelivery or restart; a pending
//! notice stays persisted across termination and restart until its send is confirmed.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{InboxHeld, InboxRelease, PendingNotice, ReleaseDecision, ReleaseEntry};
use hgl_ai_proto::{Kind, Seat};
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

/// One delivery waiting to be acknowledged or terminated once its release decision is
/// persisted and the watchdog record no longer lists it.
pub(crate) struct PendingRelease<D> {
    pub delivery: Arc<D>,
    pub decision: ReleaseDecision,
    /// Notice to persist alongside this decision (for a new dead-letter or cannot-start).
    pub notice: Option<PendingNotice>,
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

    pub(crate) fn dead_letter(delivery: Arc<D>, notice: Option<PendingNotice>) -> Self {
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

    pub(crate) fn cannot_start(delivery: Arc<D>, notice: PendingNotice) -> Self {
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
    /// Pending release decisions and pending notices for this headless seat.
    pub state: InboxRelease,
    /// Whether the previous bridge's release record has been read and adopted.
    pub adopted: bool,
    /// The release record last confirmed written (or adopted); `None` when unknown.
    written: Option<InboxRelease>,
    /// Next time to retry flushing release state or ready notices.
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

    /// Prune decisions (and unready notices tied exclusively to expired decisions) older
    /// than [`RELEASE_RETENTION`]. Ready notices are kept until send confirmation.
    pub(crate) fn prune_expired(&mut self, now: DateTime<Utc>) -> bool {
        let cutoff = now - RELEASE_RETENTION;
        let before_d = self.state.decisions.len();
        self.state
            .decisions
            .retain(|_, entry| entry.decided_at > cutoff);
        let decisions = &self.state.decisions;
        let before_n = self.state.notices.len();
        self.state.notices.retain(|_, notice| {
            notice.wait_for.is_empty()
                || notice.created_at > cutoff
                || notice.wait_for.iter().any(|s| decisions.contains_key(s))
        });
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

    /// Read and adopt the previous bridge's authenticated release record, once.
    pub(crate) async fn adopt_release_record(
        &self,
        seat: &Seat,
        st: &mut SeatState<B::Delivery>,
    ) -> hgl_ai_bus::Result<()> {
        if st.release.adopted {
            return Ok(());
        }
        let previous = self.bus.inbox_release_get(seat).await?;
        for (seq, entry) in &previous.decisions {
            st.release
                .state
                .decisions
                .entry(*seq)
                .or_insert_with(|| entry.clone());
        }
        for (id, notice) in &previous.notices {
            st.release
                .state
                .notices
                .entry(id.clone())
                .or_insert_with(|| notice.clone());
        }
        st.release.written = Some(previous);
        st.release.adopted = true;
        Ok(())
    }

    /// Adopt previous release state at startup, reconcile any deliveries already settled
    /// on the consumer's `ack_floor`, prune expired entries, and send ready notices.
    pub(crate) async fn recover_release_state(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) {
        if !seat.cfg.headless {
            return;
        }
        if let Err(e) = self.adopt_release_record(seat.name(), st).await {
            tracing::warn!(seat = %seat.name(), "could not read durable release record: {e}");
            st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
            return;
        }
        if !st.release.state.decisions.is_empty()
            && let Ok(Some(floor)) = self.bus.inbox_settled_through(seat.name()).await
        {
            let settled: Vec<u64> = st
                .release
                .state
                .decisions
                .keys()
                .copied()
                .filter(|s| *s <= floor)
                .collect();
            for seq in settled {
                st.release.mark_settled(seq);
                lock(&seat.failures).clear(seq);
            }
        }
        st.release.prune_expired(Utc::now());
        if st.release.dirty()
            && self
                .sync_release_tries(seat.name(), st, SETTLE_TRIES)
                .await
                .is_err()
        {
            st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
        }
        self.flush_pending_notices(seat, st).await;
    }

    /// Write `rec` unless it is what was confirmed written last.
    async fn put_release_record(
        &self,
        seat: &Seat,
        st: &mut SeatState<B::Delivery>,
        rec: InboxRelease,
    ) -> hgl_ai_bus::Result<()> {
        if st.release.written.as_ref() == Some(&rec) {
            return Ok(());
        }
        // A failed put may have committed: what the hub holds is unknown until confirmed.
        st.release.written = None;
        self.bus.inbox_release_put(seat, &rec).await?;
        st.release.written = Some(rec);
        Ok(())
    }

    async fn sync_release_tries(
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
            let written = match self.adopt_release_record(seat, st).await {
                Ok(()) => {
                    let rec = st.release.state.clone();
                    self.put_release_record(seat, st, rec).await
                }
                Err(e) => Err(e),
            };
            match written {
                Ok(()) => return Ok(()),
                Err(e) => last = Some(e),
            }
        }
        let e = last.expect("an attempt");
        tracing::warn!(%seat, "could not update the durable release record: {e}");
        Err(e)
    }

    /// Persist every unpersisted decision (and notice) in `st.releasing` to
    /// `InboxRelease` before dropping those deliveries from `InboxHeld` or settling them.
    async fn persist_pending_releases(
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
            if let Err(e) = self.adopt_release_record(seat, st).await {
                last = Some(e);
                continue;
            }
            let now = Utc::now();
            let mut next = st.release.state.clone();
            for item in st.releasing.iter().filter(|r| !r.persisted) {
                let seq = item.delivery.seq();
                next.decisions.entry(seq).or_insert_with(|| ReleaseEntry {
                    decision: item.decision.clone(),
                    decided_at: now,
                });
                if let Some(notice) = &item.notice {
                    next.notices
                        .entry(notice.id.clone())
                        .or_insert_with(|| notice.clone());
                }
            }
            match self.put_release_record(seat, st, next.clone()).await {
                Ok(()) => {
                    st.release.state = next;
                    for item in &mut st.releasing {
                        item.persisted = true;
                    }
                    return Ok(());
                }
                Err(e) => last = Some(e),
            }
        }
        let e = last.expect("an attempt");
        tracing::warn!(%seat, "could not persist release decisions: {e}");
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
            // Only a record left near the limit by an earlier bridge gets here. First
            // move every adopted settling date to the latest of them: one group instead
            // of several, each date only later, so an alert can only come later.
            tracing::warn!(%seat, "the inbox watchdog record is over the KV limit; merging adopted settling dates");
            st.watch.coarsen_adopted(&st.tick_batch);
            rec = st.watch_record();
        }
        if size(&rec) > hgl_ai_bus::MAX_VALUE_BYTES {
            // Still over: drop the adopted dates so the loop can make progress. Those
            // deliveries are then dated from their publication.
            tracing::warn!(%seat, "the inbox watchdog record is still over the KV limit; dropping adopted settling dates");
            let batch = &st.tick_batch;
            st.watch.settling.retain(|s, _| batch.contains_key(s));
            rec = st.watch_record();
        }
        // A failed put may have committed: what the hub holds is unknown until a write
        // is confirmed.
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
    /// lists). A confirmed ack retires its adopted watchdog entries; an unconfirmed one
    /// leaves them, as the delivery may still be outstanding.
    pub(crate) async fn ack_direct(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        d: &B::Delivery,
    ) {
        if d.ack().await.is_ok() && seat.cfg.headless {
            st.watch.confirmed(d.seq());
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
            } else {
                st.releasing.push(item);
            }
        }
        self.flush_releasing(seat, st, SETTLE_TRIES).await;
    }

    /// Settle what waits in `releasing` once its release decision is persisted and the
    /// watchdog record drops it.
    pub(crate) async fn flush_releasing(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        tries: usize,
    ) {
        if st.releasing.is_empty() {
            return;
        }
        if seat.cfg.headless {
            if st.releasing.iter().any(|r| !r.persisted)
                && self
                    .persist_pending_releases(seat.name(), st, tries)
                    .await
                    .is_err()
            {
                st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
                return;
            }
            if self.sync_watch_tries(seat.name(), st, tries).await.is_err() {
                return;
            }
        }
        let mut tells: Vec<(PendingNotice, bool)> = Vec::new();
        let mut release_changed = false;
        for item in std::mem::take(&mut st.releasing) {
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
                // Keep the persisted release decision (and any notice waiting on `seq`)
                // so redelivery or restart retries the exact ack or terminate without
                // running the note again.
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
            for (notice, ok) in tells {
                if ok {
                    let _ = self.send_pending_notice(&notice).await;
                }
            }
            return;
        }
        if release_changed
            && self
                .sync_release_tries(seat.name(), st, SETTLE_TRIES)
                .await
                .is_err()
        {
            st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
        }
        self.flush_pending_notices(seat, st).await;
    }

    /// Send every pending notice whose deliveries have all been terminated, removing
    /// each from the durable record only after the hub confirms publication.
    pub(crate) async fn flush_pending_notices(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) {
        if !seat.cfg.headless || !st.release.adopted {
            return;
        }
        let ready: Vec<PendingNotice> = st
            .release
            .state
            .notices
            .values()
            .filter(|n| n.wait_for.is_empty())
            .cloned()
            .collect();
        if ready.is_empty() {
            return;
        }
        let mut sent_any = false;
        let mut failed_any = false;
        for notice in ready {
            if self.send_pending_notice(&notice).await {
                st.release.state.notices.remove(&notice.id);
                sent_any = true;
            } else {
                failed_any = true;
            }
        }
        if sent_any
            && self
                .sync_release_tries(seat.name(), st, SETTLE_TRIES)
                .await
                .is_err()
        {
            failed_any = true;
        }
        if failed_any {
            st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
        }
    }

    /// Retry pending release recovery, dirty release writes, or unsent ready notices.
    pub(crate) async fn tick_release_retry(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
    ) {
        if !seat.cfg.headless {
            return;
        }
        st.release.retry_at = None;
        if !st.release.adopted {
            self.recover_release_state(seat, st).await;
            return;
        }
        if st.release.dirty() && self.sync_release_tries(seat.name(), st, 1).await.is_err() {
            st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
        }
        self.flush_releasing(seat, st, 1).await;
        self.flush_pending_notices(seat, st).await;
        if st.release.retry_at.is_none()
            && (st.release.dirty()
                || st.releasing.iter().any(|r| !r.persisted)
                || st.release.has_ready_notices())
        {
            st.release.retry_at = Some(Instant::now() + self.opts.hub_retry);
        }
    }

    async fn send_pending_notice(&self, notice: &PendingNotice) -> bool {
        let to = match self.cfg.controller() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    target: "hgl_ai_bridge",
                    id = %notice.id,
                    reason = ?notice.reason,
                    "pending notice not sent: {e}"
                );
                return false;
            }
        };
        let mut n =
            hgl_ai_proto::Note::new(notice.from.clone(), to, Kind::Note, notice.body.clone());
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
        for seq in tick_seqs {
            if st.tick_batch[seq].ack().await.is_ok() {
                st.tick_batch.remove(seq);
                st.watch.confirmed(*seq);
            } else {
                complete = false;
            }
        }
        st.retire_adopted();
        complete
    }
}

#[cfg(test)]
mod tests {
    use super::WatchRecord;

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
}
