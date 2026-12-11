//! The fixed list of hgl-ai#1751 (design note, "Always the main controller, at once"): notes
//! that go to the main controller whatever the model says. Applied in code before scoring,
//! as it will be live.
//!
//! Only what one note decides is here (items 1 to 4, and 8 for a note with no usable
//! answer). Items 5 to 7 need the forge or the state of earlier notes: a pull request the
//! owner wrote, a third round of findings, a second note on a handled matter. They are not
//! applied, and the scorecard says so.

use hgl_ai_config::Config;
use hgl_ai_proto::{Kind, Note, Seat};

use super::corpus::cut;

/// A model with no decision in this long fails open (hgl-ai#1751, shape 5).
pub(super) const DECISION_MS: u64 = 2 * 60 * 1000;
const MAX_BODY: usize = 8 * 1024;

/// What the fixed list can not decide from a note alone.
pub(super) const NOT_APPLIED: &str = "items 5 to 7 (an owner-written pull request, a third round of findings or a dispute, a second note on a handled matter) need the forge or earlier decisions";

/// Words of item 4: a ruling, a permission, a credential, a deploy, a release, a force-merge,
/// anything marked security.
const ASKS: [&str; 9] = [
    "ruling",
    "permission",
    "credential",
    "deploy",
    "release",
    "force-merge",
    "force merge",
    "security",
    "secret",
];

/// Words of item 3, in a note from a bridge, builder or the coordinator.
const ALERTS: [&str; 6] = [
    "failed run",
    "soft limit",
    "soft-limit",
    "escalat",
    "refus",
    "recover",
];

#[derive(Debug, Clone, Default)]
pub(super) struct Fixed {
    pub operators: Vec<Seat>,
    pub coordinator: String,
}

impl Fixed {
    pub(super) fn from_config(cfg: &Config) -> Self {
        Self {
            operators: cfg.controller.operators.clone(),
            coordinator: cfg.github.coord_seat.clone(),
        }
    }

    /// Why `note` goes to the main controller at once, or `None`.
    pub(super) fn check(&self, note: &Note) -> Option<&'static str> {
        if note.sender.is_reserved() || self.operators.contains(&note.sender) {
            return Some("owner, console or operator");
        }
        if matches!(
            note.kind,
            Kind::Question | Kind::Blocked | Kind::Answer | Kind::Unknown
        ) {
            return Some("question, blocked or answer");
        }
        let body = cut(&note.body, MAX_BODY).to_ascii_lowercase();
        let from_machine = hgl_ai_proto::build::is_build_address(&note.sender)
            || note.sender.as_str() == self.coordinator;
        if body.contains("failed run")
            || body.contains("soft limit")
            || body.contains("soft-limit")
            || from_machine && ALERTS.iter().any(|w| body.contains(w))
        {
            return Some("failed run, soft limit, escalation or refusal");
        }
        if ASKS.iter().any(|w| body.contains(w)) {
            return Some("ruling, permission, credential, deploy, release or security");
        }
        None
    }
}
