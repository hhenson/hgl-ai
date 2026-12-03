//! Turn capture scope (hgl-ai#728 phase 3). The bridge publishes a turn record for every
//! controller, architect and triage turn; `seats` names additional seats to capture.

use hgl_ai_proto::Seat;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Turns {
    /// Additional seats whose turns are captured, beside the controller, architect and
    /// triage roles.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub seats: Vec<Seat>,
}

impl Turns {
    pub fn is_default(&self) -> bool {
        self.seats.is_empty()
    }

    /// Whether `seat` with `role` is captured: the three agent roles, or a listed seat.
    pub fn captures(&self, seat: &Seat, role: hgl_ai_proto::Role) -> bool {
        matches!(
            role,
            hgl_ai_proto::Role::Controller
                | hgl_ai_proto::Role::Architect
                | hgl_ai_proto::Role::Triage
        ) || self.seats.contains(seat)
    }

    pub fn validate(&self) -> Result<(), String> {
        let mut seen = std::collections::BTreeSet::new();
        for seat in &self.seats {
            if !seen.insert(seat) {
                return Err(format!("turns.seats: duplicate seat {seat}"));
            }
        }
        Ok(())
    }
}
