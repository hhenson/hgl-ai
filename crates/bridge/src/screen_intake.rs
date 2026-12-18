//! Persist the screen's intake decision in the controller delivery state.

use hgl_ai_proto::screen::{ScreenAction, ScreenLog, ScreenMode};

use crate::{Bridge, BusApi, DeliveryApi, SeatState};

impl<B: BusApi> Bridge<B> {
    fn intake_log(seq: u64, rule: Option<&str>) -> ScreenLog {
        ScreenLog {
            seq,
            action: if rule.is_some() {
                ScreenAction::Defer
            } else {
                ScreenAction::Wake
            },
            rule: rule.map(str::to_owned),
            mode: ScreenMode::Act,
            model: "none".into(),
            reply: String::new(),
        }
    }

    /// Whether to hold `d` for the next tick (the audit records the decision first). The
    /// watchdog record lists it as held from before the hold. A write that fails leaves
    /// the record unknown: the delivery is held all the same, which the record may list
    /// or not but never lists as anything else, and the next write repeats it.
    pub(crate) async fn defer_delivery(
        &self,
        st: &mut SeatState<B::Delivery>,
        d: &B::Delivery,
    ) -> bool {
        let seq = d.seq();
        let rule = self.roles.defer_rule(self, d).await;
        if let Err(e) = self.bus.screen_delivery(&Self::intake_log(seq, rule)).await {
            tracing::warn!(
                seq,
                "could not audit controller intake; waking the controller: {e}"
            );
            return false;
        }
        if rule.is_none() {
            return false;
        }
        // Exact redeliveries were coalesced on intake. A different stream's
        // handle must not overwrite a batch item at the same sequence.
        if st.tick_batch.contains_key(&seq) || !st.room_for_hold(seq) {
            // A restarted bridge must be able to rewrite the watchdog record.
            tracing::warn!(
                seq,
                "the inbox watchdog record is full; waking the controller"
            );
            if let Err(e) = self.bus.screen_delivery(&Self::intake_log(seq, None)).await {
                tracing::warn!(seq, "could not correct the intake audit to forward: {e}");
            }
            return false;
        }
        st.watch.settling.remove(&seq);
        st.watch.adopted_owed.remove(&seq);
        true
    }
}
