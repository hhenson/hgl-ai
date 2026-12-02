//! What a seat's inbox owes a turn, as the controller inbox watchdog sees it.
//!
//! A headless controller's bridge holds some deliveries unacknowledged until its next
//! tick (hgl-ai#727). JetStream reports only how many deliveries are unacknowledged, not
//! which, so the bridge records what it knows under [`inbox_held_key`] ([`InboxHeld`]),
//! and the watchdog dates the remainder conservatively: an alert may come late, never
//! early.

use std::collections::{BTreeMap, BTreeSet};

use async_nats::jetstream::stream::LastRawMessageErrorKind;
use chrono::{DateTime, Utc};
use hgl_ai_proto::{STREAM_NOTES, Seat};
use serde::{Deserialize, Serialize};

use crate::{Bus, InboxNote, Result, feed::raw_time, nats};

/// Stream lookups one check may spend listing delivered notes.
pub const MAX_LISTED: usize = 1024;

/// Record reads around the consumer read before the watchdog accepts a snapshot.
const SNAPSHOT_TRIES: usize = 3;

/// The `HGL_STATE` key holding [`InboxHeld`] for `seat`.
pub fn inbox_held_key(seat: &Seat) -> String {
    format!("inbox.held.{seat}")
}

/// What a seat's bridge knows of its unacknowledged deliveries, for the watchdog. Each
/// entry is written only while true: `held` before a delivery is held and until it moves
/// to `settling`, `acked` after the hub confirms the ack.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxHeld {
    /// Held unacknowledged for the next tick: not owed.
    #[serde(default)]
    pub held: BTreeSet<u64>,
    /// Owed, but not before the time given: a tick's batch while it is acknowledged, or
    /// deliveries an earlier bridge held.
    #[serde(default)]
    pub settling: BTreeMap<u64, DateTime<Utc>>,
    /// Acknowledged while an older delivery was not.
    #[serde(default)]
    pub acked: BTreeSet<u64>,
}

impl InboxHeld {
    pub fn is_empty(&self) -> bool {
        self.held.is_empty() && self.settling.is_empty() && self.acked.is_empty()
    }
}

impl Bus {
    /// Record `rec` for `seat`; an empty record deletes the key.
    pub async fn inbox_held_put(&self, seat: &Seat, rec: &InboxHeld) -> Result<()> {
        let value = if rec.is_empty() {
            String::new()
        } else {
            serde_json::to_string(rec).expect("record encodes")
        };
        self.state_put(&inbox_held_key(seat), &value).await?;
        Ok(())
    }

    /// The record `seat`'s bridge last wrote, and its revision (0: none). An unreadable
    /// record holds nothing, so every unacknowledged delivery stays accountable.
    pub async fn inbox_held(&self, seat: &Seat) -> Result<(InboxHeld, u64)> {
        Ok(match self.state_get(&inbox_held_key(seat)).await? {
            Some(e) => (
                serde_json::from_str(&e.value).unwrap_or_default(),
                e.revision,
            ),
            None => (InboxHeld::default(), 0),
        })
    }

    /// The note whose age bounds how long `seat`'s inbox has owed a turn.
    pub async fn oldest_waiting_note(&self, seat: &Seat) -> Result<Option<InboxNote>> {
        self.oldest_waiting_note_listing(seat, MAX_LISTED).await
    }

    /// [`Bus::oldest_waiting_note`], listing at most `max_listed` delivered notes.
    ///
    /// Undelivered notes are owed from their publish time. Of the delivered ones, the
    /// count left after `held` is owed; the candidates are the delivered notes neither
    /// held nor acknowledged, each dated no earlier than its `settling` time. The bound
    /// is the latest date that `owed` candidates could all share, so it never makes an
    /// unread note look older than it is. Uses stream lookups alone.
    pub async fn oldest_waiting_note_listing(
        &self,
        seat: &Seat,
        max_listed: usize,
    ) -> Result<Option<InboxNote>> {
        let (stream, info, rec) = {
            let mut tries = 0;
            loop {
                let (rec, revision) = self.inbox_held(seat).await?;
                let (stream, info) = self.inbox_consumer(seat).await?;
                tries += 1;
                // A record written during the consumer read may describe a later state.
                if tries >= SNAPSHOT_TRIES || self.inbox_held(seat).await?.1 == revision {
                    break (stream, info, rec);
                }
            }
        };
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
        let held_now = if floor < delivered {
            rec.held.range(floor + 1..=delivered).count()
        } else {
            0
        };
        let owed = info.num_ack_pending.saturating_sub(held_now);
        let in_flight = if owed == 0 || floor >= delivered {
            None
        } else {
            let subjects = Self::inbox_subjects(seat, Some(&info));
            let mut listed = Vec::new();
            let mut complete = true;
            'subjects: for (subject, since) in &subjects {
                let mut seq = floor + 1;
                while seq <= delivered {
                    if listed.len() >= max_listed {
                        complete = false;
                        break 'subjects;
                    }
                    let Some(m) = self
                        .stream_raw(STREAM_NOTES, &stream, seq, Some(subject))
                        .await?
                    else {
                        break;
                    };
                    if m.sequence > delivered {
                        break;
                    }
                    if !rec.held.contains(&m.sequence)
                        && !rec.acked.contains(&m.sequence)
                        && since.is_none_or(|start| m.time >= start)
                    {
                        let published_at = raw_time(&m);
                        let since = rec
                            .settling
                            .get(&m.sequence)
                            .map_or(published_at, |at| published_at.max(*at));
                        listed.push(InboxNote {
                            seq: m.sequence,
                            published_at: since,
                            known: since == published_at,
                        });
                    }
                    seq = m.sequence + 1;
                }
            }
            if complete {
                owed_bound(listed, owed)
            } else {
                // Unlisted notes may be newer than any listed one: date from the newest.
                self.newest_inbox_note(&stream, &subjects).await?
            }
        };
        Ok([undelivered, in_flight]
            .into_iter()
            .flatten()
            .min_by_key(|n| n.published_at))
    }

    /// The newest note on any of `subjects`, delivered or not.
    async fn newest_inbox_note(
        &self,
        stream: &async_nats::jetstream::stream::Stream<()>,
        subjects: &[(String, Option<time::OffsetDateTime>)],
    ) -> Result<Option<InboxNote>> {
        let mut newest: Option<InboxNote> = None;
        for (subject, _) in subjects {
            let m = self
                .guarded(
                    &self.api_subject(&format!("STREAM.MSG.GET.{STREAM_NOTES}")),
                    async {
                        match stream.get_last_raw_message_by_subject(subject).await {
                            Ok(m) => Ok(Some(m)),
                            Err(e) if e.kind() == LastRawMessageErrorKind::NoMessageFound => {
                                Ok(None)
                            }
                            Err(e) => Err(nats("reading the newest inbox note", e)),
                        }
                    },
                )
                .await?;
            if let Some(m) = m
                && newest.is_none_or(|n| m.sequence > n.seq)
            {
                newest = Some(InboxNote {
                    seq: m.sequence,
                    published_at: raw_time(&m),
                    known: false,
                });
            }
        }
        Ok(newest)
    }
}

/// Of `listed` (every delivered candidate), the one whose date bounds the oldest of
/// `owed` unacknowledged candidates from above: the `owed`-th latest date. With fewer
/// candidates than owed deliveries the record lags the consumer, and the oldest stands.
fn owed_bound(mut listed: Vec<InboxNote>, owed: usize) -> Option<InboxNote> {
    if owed == 0 {
        return None;
    }
    // Only when every candidate is owed is the chosen one known to be unread.
    let exact = listed.len() == owed;
    listed.sort_by_key(|n| std::cmp::Reverse((n.published_at, n.seq)));
    listed
        .get(owed - 1)
        .or_else(|| listed.last())
        .map(|n| InboxNote {
            known: n.known && exact,
            ..*n
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(seq: u64, minute: i64) -> InboxNote {
        InboxNote {
            seq,
            published_at: DateTime::<Utc>::UNIX_EPOCH + chrono::Duration::minutes(minute),
            known: true,
        }
    }

    fn bound(seq: u64, minute: i64) -> InboxNote {
        InboxNote {
            known: false,
            ..n(seq, minute)
        }
    }

    #[test]
    fn the_bound_takes_the_latest_dates_that_could_be_owed() {
        let listed = vec![n(11, 11), n(12, 12), n(50, 50)];
        assert_eq!(owed_bound(listed.clone(), 0), None, "all held");
        assert_eq!(owed_bound(listed.clone(), 1), Some(bound(50, 50)));
        assert_eq!(owed_bound(listed.clone(), 2), Some(bound(12, 12)));
        assert_eq!(
            owed_bound(listed.clone(), 3),
            Some(n(11, 11)),
            "every candidate owed: known unread"
        );
        assert_eq!(owed_bound(listed, 9), Some(bound(11, 11)));
        assert_eq!(owed_bound(vec![], 1), None);
        // A settling note carries its tick's later date, out of sequence order.
        let settling = vec![bound(3, 90), n(11, 11), n(50, 50)];
        assert_eq!(owed_bound(settling.clone(), 1), Some(bound(3, 90)));
        assert_eq!(owed_bound(settling.clone(), 2), Some(bound(50, 50)));
        assert_eq!(owed_bound(settling, 3), Some(n(11, 11)));
    }

    #[test]
    fn held_key_is_a_state_key_and_the_record_round_trips() {
        let key = inbox_held_key(&Seat::new("controller").unwrap());
        assert_eq!(key, "inbox.held.controller");
        crate::check_state_key(&key).unwrap();
        let rec = InboxHeld {
            held: [4].into(),
            settling: [(3, DateTime::<Utc>::UNIX_EPOCH)].into(),
            acked: [5].into(),
        };
        let text = serde_json::to_string(&rec).unwrap();
        assert_eq!(serde_json::from_str::<InboxHeld>(&text).unwrap(), rec);
        assert_eq!(
            serde_json::from_str::<InboxHeld>("{}").unwrap(),
            InboxHeld::default()
        );
    }
}
