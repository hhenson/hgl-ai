//! What a seat's inbox owes a turn, as the controller inbox watchdog sees it.
//!
//! A headless controller's bridge holds some deliveries unacknowledged until its next
//! tick (hgl-ai#727). It records their sequences under [`inbox_held_key`]. JetStream
//! reports only how many deliveries are unacknowledged, not which, so the watchdog
//! subtracts the held ones from that count and dates what remains conservatively.

use std::collections::BTreeSet;

use hgl_ai_proto::{STREAM_NOTES, Seat};

use crate::{Bus, InboxNote, Result, feed::raw_time};

/// Stream lookups one check may spend listing delivered notes; past it, the oldest is used.
const MAX_LISTED: usize = 256;

/// The `HGL_STATE` key holding the deliveries `seat`'s bridge keeps for its next tick.
pub fn inbox_held_key(seat: &Seat) -> String {
    format!("inbox.held.{seat}")
}

impl Bus {
    /// Record the deliveries `seat`'s bridge holds for its next tick; none deletes the key.
    pub async fn inbox_held_put(&self, seat: &Seat, held: &BTreeSet<u64>) -> Result<()> {
        let value = if held.is_empty() {
            String::new()
        } else {
            serde_json::to_string(held).expect("sequences encode")
        };
        self.state_put(&inbox_held_key(seat), &value).await?;
        Ok(())
    }

    /// The deliveries `seat`'s bridge last recorded as held for its tick. An unreadable
    /// record holds nothing, so every unacknowledged delivery stays accountable.
    pub async fn inbox_held(&self, seat: &Seat) -> Result<BTreeSet<u64>> {
        let key = inbox_held_key(seat);
        Ok(self
            .state_get(&key)
            .await?
            .and_then(|e| serde_json::from_str(&e.value).ok())
            .unwrap_or_default())
    }

    /// The note whose age bounds how long `seat`'s inbox has owed a turn, excluding the
    /// deliveries in `held`. Undelivered notes are owed outright. Among delivered ones,
    /// only the count left after `held` is known, so the bound takes the newest notes
    /// that could make up that count: it may report later than the true oldest, never
    /// earlier. Uses stream lookups alone, like [`Bus::oldest_inbox_note`].
    pub async fn oldest_waiting_note(
        &self,
        seat: &Seat,
        held: &BTreeSet<u64>,
    ) -> Result<Option<InboxNote>> {
        let (stream, info) = self.inbox_consumer(seat).await?;
        let Some(info) = info else {
            // No inbox: nothing was delivered, so nothing is held.
            return self.oldest_inbox_note(seat).await;
        };
        if info.num_ack_pending == 0 && info.num_pending == 0 {
            return Ok(None);
        }
        let floor = info.ack_floor.stream_sequence;
        let delivered = info.delivered.stream_sequence;
        let undelivered = if info.num_pending > 0 {
            self.first_inbox_note(&stream, seat, Some(&info), delivered + 1)
                .await?
        } else {
            None
        };
        let held_now = held.range(floor + 1..=delivered).count();
        let owed = info.num_ack_pending.saturating_sub(held_now);
        let in_flight = if owed == 0 {
            None
        } else {
            let mut listed = Vec::new();
            let mut complete = true;
            'subjects: for (subject, since) in Self::inbox_subjects(seat, Some(&info)) {
                let mut seq = floor + 1;
                while seq <= delivered {
                    if listed.len() >= MAX_LISTED {
                        complete = false;
                        break 'subjects;
                    }
                    let Some(m) = self
                        .stream_raw(STREAM_NOTES, &stream, seq, Some(&subject))
                        .await?
                    else {
                        break;
                    };
                    if m.sequence > delivered {
                        break;
                    }
                    if !held.contains(&m.sequence) && since.is_none_or(|start| m.time >= start) {
                        listed.push(InboxNote {
                            seq: m.sequence,
                            published_at: raw_time(&m),
                        });
                    }
                    seq = m.sequence + 1;
                }
            }
            listed.sort_by_key(|n| n.seq);
            owed_bound(&listed, owed, complete)
        };
        Ok([undelivered, in_flight]
            .into_iter()
            .flatten()
            .min_by_key(|n| n.seq))
    }
}

/// Of `listed` (delivered, unheld notes, oldest first), the one whose age bounds the oldest
/// of `owed` unacknowledged ones from below: the `owed`-th newest. A partial list is
/// bounded by its oldest instead.
fn owed_bound(listed: &[InboxNote], owed: usize, complete: bool) -> Option<InboxNote> {
    if owed == 0 {
        return None;
    }
    let at = if complete {
        listed.len().saturating_sub(owed)
    } else {
        0
    };
    listed.get(at).copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    fn n(seq: u64) -> InboxNote {
        InboxNote {
            seq,
            published_at: DateTime::<Utc>::UNIX_EPOCH + chrono::Duration::minutes(seq as i64),
        }
    }

    #[test]
    fn the_bound_takes_the_newest_notes_that_could_be_owed() {
        let listed = [n(11), n(12), n(50)];
        assert_eq!(owed_bound(&listed, 0, true), None, "all held");
        assert_eq!(owed_bound(&listed, 1, true), Some(n(50)));
        assert_eq!(owed_bound(&listed, 2, true), Some(n(12)));
        assert_eq!(owed_bound(&listed, 3, true), Some(n(11)));
        assert_eq!(owed_bound(&listed, 9, true), Some(n(11)));
        assert_eq!(owed_bound(&listed, 1, false), Some(n(11)), "partial list");
        assert_eq!(owed_bound(&[], 1, true), None);
    }

    #[test]
    fn held_key_is_a_state_key() {
        let key = inbox_held_key(&Seat::new("controller").unwrap());
        assert_eq!(key, "inbox.held.controller");
        crate::check_state_key(&key).unwrap();
    }
}
