//! What a headless controller's bridge tells the inbox watchdog (hgl-ai#731).
//!
//! The record ([`InboxHeld`]) lists, from the seat loop's state, the deliveries held for
//! the tick (`held`), those owed a turn (`owed`), and a tick's batch while it is
//! acknowledged (`settling`). A delivery is acknowledged or terminated only after a
//! confirmed write drops it from `held` and `owed`; until then it waits in
//! `releasing`, where no turn can start it. A tick's batch moves to `settling` first,
//! and an ack left unconfirmed keeps it there. A later handle of a note whose ack was
//! confirmed is a stale duplicate and is not held again. A write that fails may still
//! have committed, so it leaves the record unknown and the next write repeats it in
//! full. No write, and no removal, happens before the previous bridge's record is read
//! and adopted.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use hgl_ai_bus::InboxHeld;
use hgl_ai_proto::{Kind, Seat};

use crate::{Bridge, BusApi, DeliveryApi, SeatRt, SeatState, lock};

/// Writes tried before acknowledging what the record lists.
pub(crate) const SETTLE_TRIES: usize = 3;

/// Room the bridge leaves under the KV value limit when it adds a hold, so a
/// restarted bridge can always rewrite the record.
const RECORD_HEADROOM: usize = 4096;

/// What a delivery that has left the loop's state is waiting to receive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Release {
    Ack,
    /// Terminate, then report the dead letter: `failures` and `why`.
    DeadLetter {
        failures: u32,
        why: String,
    },
    /// Terminate, then send the notice once every delivery sharing it is terminated.
    TermThenTell(Arc<Tell>),
}

/// A notice to the controller that follows termination.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Tell {
    pub task: Option<hgl_ai_proto::TaskKey>,
    pub body: String,
}

/// Owed deliveries the record lists, oldest first. The watchdog reads at most 64 as
/// evidence; the cap keeps room in the record for a restart's adoption however large the
/// backlog grows.
const MAX_OWED_RECORDED: usize = 1024;

/// How long an adopted restart date waits for its delivery to come back. A delivery
/// still pending after this is overdue from either date.
const ADOPTED_RETENTION: chrono::TimeDelta = chrono::TimeDelta::hours(6);

/// The bridge's side of the record, beside the seat loop's own state.
#[derive(Default)]
pub(crate) struct WatchRecord {
    /// Owed from the time given: a tick's batch while it is acknowledged (kept while an
    /// ack is unconfirmed), or deliveries the previous bridge held.
    pub settling: BTreeMap<u64, DateTime<Utc>>,
    /// Deliveries the previous bridge listed as owed, until they reach this one.
    /// Deliveries the previous bridge listed as owed, with the time this bridge adopted
    /// them, until they reach this one or [`ADOPTED_RETENTION`] passes.
    pub adopted_owed: BTreeMap<u64, DateTime<Utc>>,
    /// Whether the previous bridge's record has been read and adopted.
    adopted: bool,
    /// Sequences whose ack the hub confirmed, with the deliveries received by then,
    /// oldest first: kept until no handle buffered before the ack can still arrive.
    acked: std::collections::VecDeque<(u64, u64)>,
    /// Deliveries taken from the inbox so far.
    received: u64,

    /// The record last confirmed written; `None` when unknown.
    written: Option<InboxHeld>,
}

impl WatchRecord {
    /// The hub confirmed the ack of `seq`.
    pub(crate) fn confirmed(&mut self, seq: u64) {
        self.settling.remove(&seq);
        self.acked.push_back((seq, self.received));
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

    /// A delivery was taken from the inbox. A handle fetched before an ack reaches the
    /// loop within `drain` deliveries of it (the channel and one fetch); older acks
    /// are forgotten.
    pub(crate) fn received(&mut self, drain: u64) {
        self.received += 1;
        while self
            .acked
            .front()
            .is_some_and(|(_, at)| self.received - at > drain)
        {
            self.acked.pop_front();
        }
    }

    /// Whether `seq` was acknowledged here: any later handle of it is a stale duplicate.
    pub(crate) fn was_acked(&self, seq: u64) -> bool {
        self.acked.iter().any(|(s, _)| *s == seq)
    }
}

impl<D: DeliveryApi> SeatState<D> {
    /// The record as the loop's state stands.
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
        let owed = self
            .pending
            .iter()
            .map(|d| d.seq())
            .chain(self.deferred.iter().map(|(d, _)| d.seq()))
            .chain(running)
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
            || self.releasing.iter().any(|(d, _)| d.seq() == seq)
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
    /// Read and adopt the previous bridge's record, once. What it held is owed from now
    /// until this bridge holds it again; its settling dates stand.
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

    /// Acknowledge or terminate deliveries that have left the loop's state, once the
    /// record no longer lists them. Until a write confirms that, they wait in
    /// `releasing`, kept alive, where no turn can start them; a stop returns them.
    pub(crate) async fn release(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        ds: impl IntoIterator<Item = (Arc<B::Delivery>, Release)>,
    ) {
        st.releasing.extend(ds);
        self.flush_releasing(seat, st, SETTLE_TRIES).await;
    }

    /// Settle what waits in `releasing` if the record can be brought up to date in
    /// `tries` attempts.
    pub(crate) async fn flush_releasing(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        tries: usize,
    ) {
        if st.releasing.is_empty() {
            return;
        }
        if seat.cfg.headless && self.sync_watch_tries(seat.name(), st, tries).await.is_err() {
            return;
        }
        // A notice goes once all its deliveries are terminated; a failure leaves them to
        // be redelivered and replayed, and the notice unsent.
        let mut tells: Vec<(Arc<Tell>, bool)> = Vec::new();
        for (d, how) in std::mem::take(&mut st.releasing) {
            let done = match how {
                Release::Ack => d.ack().await,
                Release::DeadLetter { .. } | Release::TermThenTell(_) => d.term().await,
            };
            if let Release::TermThenTell(tell) = &how {
                match tells.iter_mut().find(|(t, _)| Arc::ptr_eq(t, tell)) {
                    Some((_, ok)) => *ok &= done.is_ok(),
                    None => tells.push((tell.clone(), done.is_ok())),
                }
            }
            if done.is_err() {
                continue;
            }
            if seat.cfg.headless {
                st.watch.confirmed(d.seq());
            }
            // Reported once the note can no longer run again.
            if let Release::DeadLetter { failures, why } = &how {
                self.dead_letter(seat, &d, *failures, why).await;
            }
        }
        for (tell, ok) in tells {
            if ok {
                self.tell(
                    seat.name(),
                    hgl_ai_proto::Kind::Note,
                    tell.task.as_ref(),
                    tell.body.clone(),
                )
                .await;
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
        assert!(w.acked.is_empty(), "memory drains with deliveries");
    }
}
