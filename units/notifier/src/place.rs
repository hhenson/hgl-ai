//! The line that a standing role moved, waits or serves again (hgl-ai#7268). The controller's
//! own moves are told here alone: no note tells of them.

use hgl_ai_kit::{Message, clock::parse_stamp};
use serde_json::Value;

use crate::{item::shown, notify::Priority};

pub const KIND: &str = "evt.coordinator.place";

/// The line, and how much it presses: a role that waits does no work. The reason is last,
/// so that a cut takes it first.
pub fn message(msg: &Message, max: usize) -> (String, Priority) {
    let b = &msg.body;
    let (seat, reason) = (text(&b["seat"]), text(&b["reason"]));
    let (line, priority) = match text(&b["state"]) {
        "moved" => {
            let (from, to) = (place(&b["from"]), place(&b["to"]));
            (
                format!("{seat} moved from {from} to {to}"),
                Priority::Normal,
            )
        }
        "waits" => {
            let (first, at) = (first(&b["first"]), place(&b["at_place"]));
            let line = format!("{seat} waits. Room first: {first}. It is at {at}");
            (line, Priority::High)
        }
        _ => {
            let at = place(&b["at_place"]);
            (format!("{seat} serves again at {at}"), Priority::Normal)
        }
    };
    (shown(&format!("{line}: {reason}"), max), priority)
}

/// A move can change the host alone, so it is named too.
fn place(v: &Value) -> String {
    let [account, model, host] = ["account", "model", "host"].map(|field| text(&v[field]));
    format!("{account} ({model}, {host})")
}

fn first(v: &Value) -> String {
    let when = match v["until"].as_str() {
        // The pattern of the contract also takes a stamp that is no time.
        Some(until) => parse_stamp(until).map_or_else(
            || format!("at {until}"),
            |at| at.format("at %Y-%m-%d %H:%M UTC").to_string(),
        ),
        None => "at an unknown time".into(),
    };
    format!("{} ({}) {when}", text(&v["account"]), text(&v["model"]))
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
