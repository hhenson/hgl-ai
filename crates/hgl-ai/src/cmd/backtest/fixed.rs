//! The fixed list of hgl-ai#1751, applied before scoring as it is live: the table is
//! `hgl_ai_proto::screen::fixed`, the one the first stage checks.
//!
//! What a replay can not read: items 5 and 6 need the pull request's author and review
//! rounds (the live table marks them pending, hgl-ai#1764), so they are not applied. Item 7
//! (a second note on a handled matter) is applied by the scorer in corpus order, from the
//! actions the answers took. The archive keeps no broker subject: a note from a `builder-`
//! seat is read as arriving on its builder subject; a coordinator build-recovery notice is
//! read as an ordinary coordinator note.

use hgl_ai_config::Config;
use hgl_ai_proto::screen::fixed::{Facts, ITEMS, first};
use hgl_ai_proto::{Note, Seat};

/// A model with no decision in this long fails open (hgl-ai#1751, item 8).
pub(super) const DECISION_MS: u64 = 2 * 60 * 1000;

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

    /// The 1-based number of the first item that sends `note` to the main controller.
    /// `handled_before`: the first stage already handled an earlier note on its matter.
    pub(super) fn check(&self, note: &Note, handled_before: bool) -> Option<usize> {
        let subject = if note.sender.as_str().starts_with("builder-") {
            note.recipient.builder_subject()
        } else {
            note.recipient.subject()
        };
        first(&Facts {
            note,
            subject: &subject,
            coord_seat: &self.coordinator,
            operators: &self.operators,
            handled_before,
            owner_pr: false,
            contested: false,
        })
    }
}

/// The items the replay can not check, with the issue that will, as one line. Item 8 is
/// not listed: the replay applies its 2-minute clause to the recorded turn times.
pub(super) fn not_applied() -> String {
    ITEMS
        .iter()
        .enumerate()
        .take(7)
        .filter_map(|(i, item)| {
            item.pending
                .map(|issue| format!("item {} ({issue})", i + 1))
        })
        .collect::<Vec<_>>()
        .join(", ")
}
