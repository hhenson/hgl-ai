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

/// Confirmed acks remembered, so a duplicate handle buffered before one is recognised.
const ACKED_REMEMBERED: usize = 4096;

/// What a delivery that has left the loop's state is waiting to receive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Release {
    Ack,
    Term,
}

/// The bridge's side of the record, beside the seat loop's own state.
#[derive(Default)]
pub(crate) struct WatchRecord {
    /// Owed from the time given: a tick's batch while it is acknowledged (kept while an
    /// ack is unconfirmed), or deliveries the previous bridge held.
    pub settling: BTreeMap<u64, DateTime<Utc>>,
    /// Deliveries the previous bridge listed as owed, until they reach this one.
    pub adopted_owed: BTreeSet<u64>,
    /// Whether the previous bridge's record has been read and adopted.
    adopted: bool,
    /// Sequences whose ack the hub confirmed, oldest first, bounded.
    acked: std::collections::VecDeque<u64>,
    /// The record last confirmed written; `None` when unknown.
    written: Option<InboxHeld>,
}

impl WatchRecord {
    /// The hub confirmed the ack of `seq`.
    pub(crate) fn confirmed(&mut self, seq: u64) {
        self.settling.remove(&seq);
        self.acked.push_back(seq);
        if self.acked.len() > ACKED_REMEMBERED {
            self.acked.pop_front();
        }
    }

    /// Whether `seq` was acknowledged here: any later handle of it is a stale duplicate.
    pub(crate) fn was_acked(&self, seq: u64) -> bool {
        self.acked.contains(&seq)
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
            .chain(self.watch.adopted_owed.iter().copied())
            .filter(|s| !self.tick_batch.contains_key(s))
            .collect();
        InboxHeld {
            held,
            settling: self.watch.settling.clone(),
            owed,
        }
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
        st.watch.adopted_owed.extend(previous.owed);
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
        for (d, how) in std::mem::take(&mut st.releasing) {
            let done = match how {
                Release::Ack => d.ack().await,
                Release::Term => d.term().await,
            };
            if done.is_ok() && seat.cfg.headless {
                st.watch.confirmed(d.seq());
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
        // What the previous bridge held or owed has reached this one by now: held
        // again, or owed as any other note. Unconfirmed acks stay settling.
        let batch = &st.tick_batch;
        st.watch.settling.retain(|s, _| batch.contains_key(s));
        st.watch.adopted_owed.clear();
        complete
    }
}
