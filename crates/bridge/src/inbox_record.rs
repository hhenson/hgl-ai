//! What a headless controller's bridge tells the inbox watchdog (hgl-ai#731).
//!
//! The record ([`InboxHeld`]) states only facts: a sequence is `held` from before it is
//! held until it moves to `settling`, which happens before its ack; `acked` follows a
//! confirmed ack. A held entry therefore never outlives its delivery, even across a
//! crash or a failed write, and the watchdog never takes an owed note for a held one.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use hgl_ai_bus::InboxHeld;
use std::sync::Arc;

use hgl_ai_proto::{Kind, Seat};

use crate::{Bridge, BusApi, DeliveryApi, SeatRt, SeatState};

/// Acknowledged sequences kept for the watchdog, newest first.
const MAX_ACKED: usize = 512;

/// Writes tried before a tick's batch is acknowledged; without one, the batch stays held.
pub(crate) const SETTLE_TRIES: usize = 3;

/// The bridge's side of the record, beside its `tick_batch` (the held deliveries).
#[derive(Default)]
pub(crate) struct WatchRecord {
    /// Owed from the time given: a tick's batch while it is acknowledged, or deliveries
    /// the previous bridge held.
    pub settling: BTreeMap<u64, DateTime<Utc>>,
    pub acked: BTreeSet<u64>,
    /// The record last written; `None` until this bridge has written one.
    written: Option<InboxHeld>,
}

impl<D: DeliveryApi> SeatState<D> {
    /// The hub confirmed the ack of `seq`.
    pub(crate) fn watch_acked(&mut self, seq: u64) {
        self.watch.settling.remove(&seq);
        self.watch.acked.insert(seq);
    }

    /// The record as it stands. Acknowledged sequences matter only above an older
    /// unacknowledged one; the rest are dropped.
    pub(crate) fn watch_record(&self) -> InboxHeld {
        let oldest = self
            .pending
            .iter()
            .map(|d| d.seq())
            .chain(self.deferred.iter().map(|(d, _)| d.seq()))
            .chain(self.tick_batch.keys().copied())
            .chain(self.watch.settling.keys().copied())
            .min();
        let acked = match oldest {
            Some(oldest) => self
                .watch
                .acked
                .range(oldest + 1..)
                .rev()
                .take(MAX_ACKED)
                .copied()
                .collect(),
            None => BTreeSet::new(),
        };
        InboxHeld {
            held: self
                .tick_batch
                .keys()
                .filter(|s| !self.watch.settling.contains_key(s))
                .copied()
                .collect(),
            settling: self.watch.settling.clone(),
            acked,
        }
    }
}

impl<B: BusApi> Bridge<B> {
    /// Write `rec` unless it is what was written last.
    pub(crate) async fn put_watch_record(
        &self,
        seat: &Seat,
        st: &mut SeatState<B::Delivery>,
        rec: InboxHeld,
    ) -> hgl_ai_bus::Result<()> {
        if st.watch.written.as_ref() == Some(&rec) {
            return Ok(());
        }
        self.bus.inbox_held(seat, &rec).await?;
        st.watch.acked.retain(|s| rec.acked.contains(s));
        st.watch.written = Some(rec);
        Ok(())
    }

    /// Bring the record up to date; a failure is logged and the next write catches up.
    /// Until then the record lists no held delivery this bridge has acknowledged.
    pub(crate) async fn sync_watch_record(&self, seat: &Seat, st: &mut SeatState<B::Delivery>) {
        let rec = st.watch_record();
        if let Err(e) = self.put_watch_record(seat, st, rec).await {
            tracing::warn!(%seat, "could not update the inbox watchdog record: {e}");
        }
    }

    /// At the start of a headless controller's seat loop: what the previous bridge held
    /// is owed from now until this bridge holds or acknowledges it again.
    pub(crate) async fn adopt_watch_record(&self, seat: &Seat, st: &mut SeatState<B::Delivery>) {
        let previous = match self.bus.inbox_held_get(seat).await {
            Ok(rec) => rec,
            Err(e) => {
                tracing::warn!(%seat, "could not read the inbox watchdog record: {e}");
                InboxHeld::default()
            }
        };
        let now = Utc::now();
        st.watch.settling = previous.settling;
        for seq in previous.held {
            st.watch.settling.entry(seq).or_insert(now);
        }
        st.watch.acked = previous.acked;
        for attempt in 0..SETTLE_TRIES {
            let rec = st.watch_record();
            match self.put_watch_record(seat, st, rec).await {
                Ok(()) => return,
                Err(e) if attempt + 1 == SETTLE_TRIES => {
                    tracing::warn!(%seat, "could not adopt the inbox watchdog record: {e}");
                }
                Err(_) => tokio::time::sleep(self.opts.nak_delay).await,
            }
        }
    }

    /// Acknowledge a tick's batch, `tick_seqs` from `tick_batch`, after the record moves
    /// it from held to settling under the tick's time. Without that write nothing is
    /// acknowledged and the batch stays held for the next attempt. Whether every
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
        for seq in tick_seqs {
            st.watch.settling.insert(*seq, since);
        }
        let mut moved = false;
        for attempt in 0..SETTLE_TRIES {
            let rec = st.watch_record();
            match self.put_watch_record(seat.name(), st, rec).await {
                Ok(()) => {
                    moved = true;
                    break;
                }
                Err(e) => {
                    tracing::warn!(seat = %seat.name(), attempt, "could not move the tick batch to settling: {e}");
                    if attempt + 1 < SETTLE_TRIES {
                        tokio::time::sleep(self.opts.nak_delay).await;
                    }
                }
            }
        }
        if !moved {
            for seq in tick_seqs {
                st.watch.settling.remove(seq);
            }
            return false;
        }
        let mut complete = true;
        for seq in tick_seqs {
            if st.tick_batch[seq].ack().await.is_ok() {
                st.tick_batch.remove(seq);
                st.watch_acked(*seq);
            } else {
                complete = false;
            }
        }
        // A failed ack returns to held. Deliveries adopted from a previous bridge were
        // redelivered by now: held again, or owed as any other note.
        st.watch.settling.clear();
        complete
    }
}
