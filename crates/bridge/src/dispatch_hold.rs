//! The dispatch hold at the seat loop (hgl-ai#1154). While `HGL_STATE/dispatch.hold`
//! covers a seat, its loop looks at no delivery and starts no turn: a delivery waits in
//! `deferred`, kept alive and unacknowledged, and the notes already queued stay in
//! `pending`. A turn running when the hold is set may finish; one that fails or is killed
//! under the hold spends no delivery and waits for the clear too. Once the hold clears,
//! the kept deliveries are looked at in the order they came, before any later one. A hold
//! that cannot be read holds the seat.

use std::collections::BTreeSet;

use hgl_ai_proto::SeatHeld;
use hgl_ai_proto::dispatch_hold::{self, Holds};
use hgl_ai_proto::redact::single_line;

use super::*;

/// The dispatch hold as a seat loop last read it.
#[derive(Default)]
pub(crate) struct HoldView {
    /// While held: the hold's id (none when it could not be read) and its reason.
    held: Option<(Option<u64>, String)>,
    /// When the reading goes stale; `None` before the first.
    until: Option<Instant>,
}

impl HoldView {
    pub(crate) fn held(&self) -> bool {
        self.held.is_some()
    }

    fn fresh(&self, now: Instant) -> bool {
        self.until.is_some_and(|u| now < u)
    }

    /// When a held seat reads the hold again.
    pub(crate) fn recheck_at(&self) -> Option<Instant> {
        self.held.as_ref().and(self.until)
    }
}

impl<B: BusApi> Bridge<B> {
    /// The hold on `seat` in the hub now: its id and reason. One that cannot be read
    /// holds the seat, unless it is the controller.
    async fn read_hold(&self, seat: &SeatRt) -> Option<(Option<u64>, String)> {
        let controller = self.cfg.controller().expect("validated controller");
        let value = self.bus.state_get(dispatch_hold::KEY).await;
        let holds = match &value {
            Ok(v) => Holds::parse(v.as_deref()),
            Err(e) => Err(format!("the dispatch hold could not be read: {e}")),
        };
        match holds {
            Ok(holds) => holds
                .holding(&self.cfg.host, seat.name(), &controller)
                .map(|h| {
                    (
                        Some(h.id),
                        single_line(&h.reason, dispatch_hold::MAX_REASON),
                    )
                }),
            // The controller is held only when named, so it can still clear it.
            Err(_) if seat.name() == &controller => None,
            Err(why) => Some((None, single_line(&why, dispatch_hold::MAX_REASON))),
        }
    }

    /// Whether `seat` is held: read again when `fresh` is asked or the last reading is
    /// stale. On the clear, every delivery kept for the hold comes due at once.
    pub(super) async fn hold_check(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        fresh: bool,
    ) -> bool {
        if fresh || !st.hold.fresh(Instant::now()) {
            let was = st.hold.held();
            st.hold.held = self.read_hold(seat).await;
            let now = Instant::now();
            st.hold.until = Some(now + self.opts.hold_poll);
            match &st.hold.held {
                Some((id, why)) if !was => {
                    tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), ?id, %why, "dispatch hold: no delivery and no turn until it clears");
                }
                None if was => {
                    tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), kept = st.hold_deferred.len(), "dispatch hold cleared");
                    for (d, at) in st.deferred.iter_mut() {
                        if st.hold_deferred.contains(&d.seq()) {
                            *at = now;
                        }
                    }
                }
                _ => {}
            }
            self.publish_hold(seat, st);
        }
        st.hold.held()
    }

    /// Whether the delivery `d` waits: the seat is held, or deliveries kept for the hold
    /// are still to be looked at and `d` came after them. Kept in `deferred` if so.
    pub(super) async fn hold_back(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        d: &Arc<B::Delivery>,
    ) -> bool {
        let seq = d.seq();
        // Taken out of `deferred` to be looked at now (a redelivery of one still there
        // only swaps its handle, before this).
        let kept = st.hold_deferred.remove(&seq);
        // One that left `deferred` another way (settled, handed back) keeps nothing waiting.
        let deferred: BTreeSet<u64> = st.deferred.iter().map(|(d, _)| d.seq()).collect();
        st.hold_deferred.retain(|s| deferred.contains(s));
        let held = self.hold_check(seat, st, false).await;
        if !held && (kept || st.hold_deferred.is_empty()) {
            return false;
        }
        let at = match st.hold.recheck_at() {
            Some(at) if held => at,
            _ => Instant::now(),
        };
        st.hold_deferred.insert(seq);
        st.deferred.push((d.clone(), at));
        self.publish_hold(seat, st);
        true
    }

    /// Put a held seat's notes back to wait for the clear, unspent; `false` when the seat
    /// is not held (read now).
    pub(super) async fn hold_returned(
        &self,
        seat: &Arc<SeatRt>,
        st: &mut SeatState<B::Delivery>,
        ds: &[Arc<B::Delivery>],
        why: &str,
    ) -> bool {
        if !self.hold_check(seat, st, true).await {
            return false;
        }
        let seqs: Vec<u64> = ds.iter().map(|d| d.seq()).collect();
        tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), ?seqs, %why, "a turn ended under the dispatch hold; its notes wait for the clear");
        st.pending.splice(0..0, newest(ds.to_vec()));
        self.publish_hold(seat, st);
        true
    }

    /// Advertise the hold and the notes it keeps; the heartbeat is written at once when
    /// either changed.
    pub(super) fn publish_hold(&self, seat: &SeatRt, st: &SeatState<B::Delivery>) {
        let next = st.hold.held.as_ref().map(|(id, reason)| SeatHeld {
            id: *id,
            reason: reason.clone(),
            queued: queued(st),
        });
        let mut cur = lock(&seat.held);
        if *cur != next {
            *cur = next;
            self.beat_now.notify_one();
        }
    }
}

/// The notes a seat loop keeps without a turn: pending, deferred, the tick batch and
/// reports waiting for their failed event to be published.
fn queued<D: DeliveryApi>(st: &SeatState<D>) -> u64 {
    let mut seqs: BTreeSet<u64> = st.pending.iter().map(|d| d.seq()).collect();
    seqs.extend(st.deferred.iter().map(|(d, _)| d.seq()));
    seqs.extend(st.tick_batch.keys().copied());
    seqs.extend(
        st.failed_reports
            .iter()
            .flat_map(|r| r.deliveries.iter().map(|d| d.seq())),
    );
    seqs.len() as u64
}
