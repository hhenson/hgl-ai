//! First-stage rules run on the controller's original delivery.
use hgl_ai_config::screen::Source;
use hgl_ai_proto::{Kind, Note, Seat, routing::RoutingEvent};

use hgl_ai_bridge::{Bridge, BusApi, DeliveryApi};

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

pub(crate) async fn defer_rule<'a, B: BusApi>(
    host: &'a Bridge<B>,
    d: &B::Delivery,
) -> Option<&'a str> {
    let note = d.note();
    let cfg = &host.config().controller;
    if note.sender.is_owner()
        || note.sender == Seat::console()
        || note.sender.as_str() == host.config().github.controller
        || cfg.operators.contains(&note.sender)
        || cfg.wake.contains(&note.kind)
        || hgl_ai_proto::build::is_build_address(&note.sender)
        || hgl_ai_proto::is_protected_build_subject(d.subject())
        || note.body.starts_with("[coord] Escalated to controller:")
    {
        return None;
    }
    let coord = note.sender.as_str() == host.config().github.coord_seat;
    if !cfg.defer.iter().any(|rule| rule.kind == note.kind) {
        return None;
    }
    let source = match note.kind {
        Kind::Ready | Kind::Receipt => {
            let event = host.bus().routing_last(d.seq()).await.ok()??;
            if !automatically_routed(
                &event,
                &host.config().github.coord_seat,
                &host.config().github.controller,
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
        match host.config().seat(note.sender.as_str()) {
            Some(seat) => Some(seat.role),
            None => host
                .bus()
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
