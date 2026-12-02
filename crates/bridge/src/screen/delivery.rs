//! First-stage rules run on the controller's original delivery.
use hgl_ai_config::controller::Source;
use hgl_ai_proto::{
    Note, Seat,
    routing::RoutingEvent,
    screen::{ScreenAction, ScreenLog, ScreenMode},
};

use crate::{Bridge, BusApi, DeliveryApi};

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
            || note.body.starts_with("[coord] Escalated to controller:")
        {
            return None;
        }
        let coord = note.sender.as_str() == self.cfg.github.coord_seat;
        if !cfg.defer.iter().any(|rule| rule.kind == note.kind) {
            return None;
        }
        let source = match note.kind {
            hgl_ai_proto::Kind::Ready | hgl_ai_proto::Kind::Receipt => {
                let event = self.bus.routing_last(d.seq()).await.ok()??;
                automatically_routed(
                    &event,
                    &self.cfg.github.coord_seat,
                    &self.cfg.github.controller,
                )
                .then_some(Source::Routed)?
            }
            _ if coord && note.body.starts_with("[coord] Review routing\n") => {
                Source::CoordinatorDigest
            }
            _ if note.sender.is_screen() && note.body.starts_with("[screen] Shadow digest\n") => {
                Source::ScreenDigest
            }
            _ if bridge_notice(note) => Source::BridgeNotice,
            _ if coord || note.sender.is_reserved() || note.body.starts_with("[bridge]") => {
                return None;
            }
            _ => return self.match_delivery_rule(note, None).await,
        };
        self.match_delivery_rule(note, Some(source)).await
    }

    async fn match_delivery_rule(&self, note: &Note, source: Option<Source>) -> Option<&str> {
        let mut role = None;
        for rule in self
            .cfg
            .controller
            .defer
            .iter()
            .filter(|r| r.kind == note.kind && r.source == source)
        {
            if let Some(expected) = rule.role {
                if role.is_none() {
                    role = Some(match self.cfg.seat(note.sender.as_str()) {
                        Some(seat) => seat.role,
                        None => super::advertised_role(
                            &self.bus.hosts().await.ok()?,
                            &note.sender,
                            None,
                        )?,
                    });
                }
                if role != Some(expected) {
                    continue;
                }
            }
            return Some(&rule.id);
        }
        None
    }

    pub(crate) async fn defer_delivery(&self, d: &B::Delivery) -> bool {
        let rule = self.defer_rule(d).await;
        let log = ScreenLog {
            seq: d.seq(),
            action: if rule.is_some() {
                ScreenAction::Defer
            } else {
                ScreenAction::Forward
            },
            rule: rule.map(str::to_owned),
            mode: ScreenMode::Act,
            model: "none".into(),
            reply: String::new(),
        };
        if let Err(e) = self.bus.screen_delivery(&log).await {
            tracing::warn!(
                seq = d.seq(),
                "could not audit controller intake; waking the controller: {e}"
            );
            return false;
        }
        rule.is_some()
    }
}
