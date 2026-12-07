//! First-stage rules run on the controller's original delivery.
use hgl_ai_config::screen::Source;
use hgl_ai_proto::{
    Kind, Note, Seat,
    routing::RoutingEvent,
    screen::{ScreenAction, ScreenLog, ScreenMode},
};

use crate::{Bridge, BusApi, DeliveryApi, SeatState};

fn automatically_routed(event: &RoutingEvent, coord: &str, controller: &str) -> bool {
    event.by == coord
        && event.state == "applied"
        && event.to.as_deref() != Some(controller)
        && matches!(
            event.action.as_str(),
            "review" | "sendback" | "candidate" | "superseded"
        )
}

fn bridge_notice(note: &Note) -> bool {
    let Some((host, body)) = note
        .body
        .strip_prefix("[bridge] ")
        .and_then(|s| s.split_once(": "))
    else {
        return false;
    };
    host == note.sender.as_str()
        && ([
            "disk clear, ",
            "disk low, ",
            "disk critical, ",
            "mode is drain;",
            "work_root has ",
            "work_root uses ",
        ]
        .iter()
        .any(|prefix| body.starts_with(prefix))
            || body.trim_end() == "taking new work again.")
}

impl<B: BusApi> Bridge<B> {
    async fn defer_rule(&self, d: &B::Delivery) -> Option<&str> {
        let note = d.note();
        let cfg = &self.cfg.controller;
        if note.sender.is_owner()
            || note.sender == Seat::console()
            || note.sender.as_str() == self.cfg.github.controller
            || cfg.operators.contains(&note.sender)
            || cfg.wake.contains(&note.kind)
            || hgl_ai_proto::build::is_build_address(&note.sender)
            || hgl_ai_proto::is_protected_build_subject(d.subject())
            || note.body.starts_with("[coord] Escalated to controller:")
        {
            return None;
        }
        let coord = note.sender.as_str() == self.cfg.github.coord_seat;
        if !cfg.defer.iter().any(|rule| rule.kind == note.kind) {
            return None;
        }
        let source = match note.kind {
            Kind::Ready | Kind::Receipt => {
                let event = self.bus.routing_last(d.seq()).await.ok()??;
                if !automatically_routed(
                    &event,
                    &self.cfg.github.coord_seat,
                    &self.cfg.github.controller,
                ) {
                    return None;
                }
                Some(Source::Routed)
            }
            _ if coord && note.body.starts_with("[coord] Review routing\n") => {
                Some(Source::CoordinatorDigest)
            }
            _ if note.sender.is_screen() && note.body.starts_with("[screen] Shadow digest\n") => {
                Some(Source::ScreenDigest)
            }
            _ if bridge_notice(note) => Some(Source::BridgeNotice),
            _ if coord || note.sender.is_reserved() || note.body.starts_with("[bridge]") => {
                return None;
            }
            _ => None,
        };

        let mut rules = cfg
            .defer
            .iter()
            .filter(|r| r.kind == note.kind && r.source == source);
        let role = if rules.clone().any(|r| r.role.is_some()) {
            match self.cfg.seat(note.sender.as_str()) {
                Some(seat) => Some(seat.role),
                None => self
                    .bus
                    .hosts()
                    .await
                    .ok()
                    .and_then(|hosts| super::advertised_role(&hosts, &note.sender, None)),
            }
        } else {
            None
        };
        rules
            .find(|r| r.role.is_none() || r.role == role)
            .map(|r| r.id.as_str())
    }

    fn intake_log(seq: u64, rule: Option<&str>) -> ScreenLog {
        ScreenLog {
            seq,
            action: if rule.is_some() {
                ScreenAction::Defer
            } else {
                ScreenAction::Forward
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
        let rule = self.defer_rule(d).await;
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
        if !st.room_for_hold(seq) {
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
