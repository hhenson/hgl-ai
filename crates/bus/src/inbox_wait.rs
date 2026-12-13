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

/// Owed entries one check reads as evidence.
const MAX_EVIDENCE: usize = 64;

/// Time one check may spend on stream lookups: owed evidence first, then the listing.
/// Past it, what was found stands and the listing is cut short. The watchdog gives a
/// whole check 20 seconds.
pub const CHECK_BUDGET: std::time::Duration = std::time::Duration::from_secs(12);

/// The `HGL_STATE` key holding [`InboxHeld`] for `seat`.
pub fn inbox_held_key(seat: &Seat) -> String {
    format!("inbox.held.{seat}")
}

/// What a seat's bridge knows of its unacknowledged deliveries, for the watchdog. The
/// bridge removes an entry before it acknowledges the delivery, so `held` and `owed`
/// list only unacknowledged deliveries; `settling` may also list acknowledged ones.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxHeld {
    /// Held unacknowledged for the next tick: not owed.
    #[serde(default)]
    pub held: BTreeSet<u64>,
    /// Owed, but not before the time given: a tick's batch while it is acknowledged, or
    /// deliveries an earlier bridge held. Stored grouped by time, so a record that fits
    /// still fits once its holds settle under one restart time.
    #[serde(default, with = "grouped")]
    pub settling: BTreeMap<u64, DateTime<Utc>>,
    /// Delivered and not yet acknowledged, not held: each one is owed a turn.
    #[serde(default)]
    pub owed: BTreeSet<u64>,
}

impl InboxHeld {
    pub fn is_empty(&self) -> bool {
        self.held.is_empty() && self.settling.is_empty() && self.owed.is_empty()
    }
}

/// `settling` on the wire: `[[time, [first, gap, gap, ...]], ...]`, each group's
/// sequences as gaps from the previous one. Settling a held list therefore takes less
/// room than holding it, so adoption can always rewrite a record that fit.
mod grouped {
    use std::collections::{BTreeMap, BTreeSet};

    use chrono::{DateTime, Utc};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(
        map: &BTreeMap<u64, DateTime<Utc>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        let mut by_time: BTreeMap<DateTime<Utc>, BTreeSet<u64>> = BTreeMap::new();
        for (seq, at) in map {
            by_time.entry(*at).or_default().insert(*seq);
        }
        by_time
            .into_iter()
            .map(|(at, seqs)| {
                let mut last = 0;
                let gaps: Vec<u64> = seqs
                    .into_iter()
                    .map(|seq| {
                        let gap = seq - last;
                        last = seq;
                        gap
                    })
                    .collect();
                (at, gaps)
            })
            .collect::<Vec<_>>()
            .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<u64, DateTime<Utc>>, D::Error> {
        let groups = Vec::<(DateTime<Utc>, Vec<u64>)>::deserialize(d)?;
        let mut map = BTreeMap::new();
        for (at, gaps) in groups {
            let mut seq = 0u64;
            for gap in gaps {
                seq = seq.saturating_add(gap);
                let held: &mut DateTime<Utc> = map.entry(seq).or_insert(at);
                *held = (*held).max(at);
            }
        }
        Ok(map)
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

    /// The record `seat`'s bridge last wrote, and the revision of the key's newest
    /// message, a deletion included (0: none ever). An unreadable record holds nothing,
    /// so every unacknowledged delivery stays accountable.
    pub async fn inbox_held(&self, seat: &Seat) -> Result<(InboxHeld, u64)> {
        let (entry, revision) = self.state_last(&inbox_held_key(seat)).await?;
        let rec = entry
            .and_then(|e| serde_json::from_str(&e.value).ok())
            .unwrap_or_default();
        Ok((rec, revision))
    }

    /// The note whose age bounds how long `seat`'s inbox has owed a turn.
    pub async fn oldest_waiting_note(&self, seat: &Seat) -> Result<Option<InboxNote>> {
        self.oldest_waiting_note_listing(seat, MAX_LISTED).await
    }

    /// [`Bus::oldest_waiting_note`], listing at most `max_listed` delivered notes.
    pub async fn oldest_waiting_note_listing(
        &self,
        seat: &Seat,
        max_listed: usize,
    ) -> Result<Option<InboxNote>> {
        self.oldest_waiting_note_between(seat, max_listed, CHECK_BUDGET, async || {}, async || {})
            .await
    }

    /// [`Bus::oldest_waiting_note_listing`], spending at most `budget` on stream
    /// lookups, running `between` just before and just after each consumer read and
    /// `lookup` before each stream lookup (tests race a bridge, and slow the hub, there).
    ///
    /// Undelivered notes are owed from their publish time. Of the delivered ones, the
    /// count left after `held` is owed. A delivery listed as `owed` is known unread.
    /// Otherwise the candidates are the delivered notes not held, each dated no earlier
    /// than its `settling` time, and the bound is the latest date that `owed`
    /// candidates could all share, so it never makes an unread note look older than it
    /// is. The record must be unchanged across the consumer read; if it keeps changing,
    /// the check fails rather than guess. Uses stream lookups alone.
    #[doc(hidden)]
    pub async fn oldest_waiting_note_between(
        &self,
        seat: &Seat,
        max_listed: usize,
        budget: std::time::Duration,
        between: impl AsyncFn(),
        lookup: impl AsyncFn(),
    ) -> Result<Option<InboxNote>> {
        let deadline = WallDeadline::after(budget);
        self.oldest_waiting_note_until(seat, max_listed, &deadline, between, lookup)
            .await
    }

    /// [`Bus::oldest_waiting_note_between`], with the stream lookups cut at `deadline`
    /// rather than a span of the wall clock: a test ends it from `lookup` to decide
    /// which lookups fit, whatever the hub's latency (hgl-ai#1375).
    #[doc(hidden)]
    pub async fn oldest_waiting_note_until(
        &self,
        seat: &Seat,
        max_listed: usize,
        deadline: &impl Deadline,
        between: impl AsyncFn(),
        lookup: impl AsyncFn(),
    ) -> Result<Option<InboxNote>> {
        let (stream, info, rec) = {
            let mut tries = 0;
            loop {
                let (rec, revision) = self.inbox_held(seat).await?;
                between().await;
                let (stream, info) = self.inbox_consumer(seat).await?;
                between().await;
                tries += 1;
                // A record written during the consumer read may describe a later state.
                if self.inbox_held(seat).await?.1 == revision {
                    break (stream, info, rec);
                }
                if tries >= SNAPSHOT_TRIES {
                    return Err(nats(
                        "reading the inbox watchdog record",
                        "it kept changing during the inbox read",
                    ));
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
            // Known evidence first, so a slow listing cannot cost the check its answer.
            let evidence = self
                .owed_evidence(
                    &stream,
                    &subjects,
                    &rec,
                    (floor, delivered, owed),
                    deadline,
                    &lookup,
                )
                .await?;
            let mut listed = Vec::new();
            let mut complete = true;
            'subjects: for (subject, since) in &subjects {
                let mut seq = floor + 1;
                while seq <= delivered {
                    if listed.len() >= max_listed {
                        complete = false;
                        break 'subjects;
                    }
                    let read = within(deadline, async {
                        lookup().await;
                        self.stream_raw(STREAM_NOTES, &stream, seq, Some(subject))
                            .await
                    })
                    .await?;
                    let Some(read) = read else {
                        complete = false;
                        break 'subjects;
                    };
                    let Some(m) = read else {
                        break;
                    };
                    if m.sequence > delivered {
                        break;
                    }
                    if !rec.held.contains(&m.sequence) && since.is_none_or(|start| m.time >= start)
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
            let bound = if complete {
                owed_bound(listed, owed)
            } else {
                // Unlisted notes may be newer than any listed one, or settle later: date
                // from the latest of either.
                let latest_settling = rec
                    .settling
                    .range(floor + 1..=delivered)
                    .map(|(_, at)| *at)
                    .max();
                // Out of time, no bound stands: what was found alone answers.
                let Some(newest) = self
                    .newest_inbox_note(&stream, &subjects, deadline, &lookup)
                    .await?
                else {
                    // Owed work is pending and the deadline left it undated. Without
                    // evidence or an undelivered note, say so rather than report clear.
                    if evidence.is_none() && undelivered.is_none() {
                        return Err(nats(
                            "reading the controller inbox",
                            "the check ran out of time before it could date pending work",
                        ));
                    }
                    return Ok([undelivered, evidence]
                        .into_iter()
                        .flatten()
                        .min_by_key(|n| (n.published_at, !n.known)));
                };
                newest.map(|n| InboxNote {
                    published_at: latest_settling
                        .map_or(n.published_at, |at| at.max(n.published_at)),
                    ..n
                })
            };
            [bound, evidence]
                .into_iter()
                .flatten()
                .min_by_key(|n| (n.published_at, !n.known))
        };
        Ok([undelivered, in_flight]
            .into_iter()
            .flatten()
            .min_by_key(|n| (n.published_at, !n.known)))
    }

    /// The oldest delivery the record lists as owed: known unread, since the bridge drops
    /// an entry before its ack. A record listing more owed deliveries than are pending
    /// is out of date and proves nothing.
    async fn owed_evidence(
        &self,
        stream: &async_nats::jetstream::stream::Stream<()>,
        subjects: &[(String, Option<time::OffsetDateTime>)],
        rec: &InboxHeld,
        (floor, delivered, owed): (u64, u64, usize),
        deadline: &impl Deadline,
        lookup: &impl AsyncFn(),
    ) -> Result<Option<InboxNote>> {
        let listed: Vec<u64> = rec
            .owed
            .range(floor + 1..=delivered)
            .filter(|s| !rec.held.contains(s))
            .copied()
            .collect();
        if listed.is_empty() || listed.len() > owed {
            return Ok(None);
        }
        let mut oldest: Option<InboxNote> = None;
        for seq in listed.into_iter().take(MAX_EVIDENCE) {
            // Each entry is known unread: past the deadline, the oldest found stands.
            let read = within(deadline, async {
                lookup().await;
                self.stream_raw(STREAM_NOTES, stream, seq, None).await
            })
            .await?;
            let Some(read) = read else {
                break;
            };
            let Some(m) = read else {
                continue;
            };
            let on_inbox = subjects.iter().any(|(subject, since)| {
                m.subject.as_str() == subject && since.is_none_or(|start| m.time >= start)
            });
            if !on_inbox {
                continue;
            }
            // Owed no earlier than a settling time: time held for a tick is not waiting.
            let published_at = raw_time(&m);
            let since = rec
                .settling
                .get(&seq)
                .map_or(published_at, |at| published_at.max(*at));
            let note = InboxNote {
                seq,
                published_at: since,
                known: since == published_at,
            };
            if oldest.is_none_or(|o| (note.published_at, !note.known) < (o.published_at, !o.known))
            {
                oldest = Some(note);
            }
        }
        Ok(oldest)
    }

    /// The newest note on any of `subjects`, delivered or not; `None` if the deadline
    /// passed before every subject was read.
    async fn newest_inbox_note(
        &self,
        stream: &async_nats::jetstream::stream::Stream<()>,
        subjects: &[(String, Option<time::OffsetDateTime>)],
        deadline: &impl Deadline,
        lookup: &impl AsyncFn(),
    ) -> Result<Option<Option<InboxNote>>> {
        let mut newest: Option<InboxNote> = None;
        for (subject, _) in subjects {
            let read = within(deadline, async {
                lookup().await;
                self.guarded(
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
                .await
            })
            .await?;
            let Some(m) = read else {
                return Ok(None);
            };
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
        Ok(Some(newest))
    }
}

/// `read` if it finishes before `deadline`; `None` once the deadline has passed.
async fn within<T>(
    deadline: &impl Deadline,
    read: impl std::future::Future<Output = Result<T>>,
) -> Result<Option<T>> {
    if deadline.passed() {
        return Ok(None);
    }
    deadline.cut(read).await.transpose()
}

/// When a check's stream lookups must stop (hgl-ai#1375): a lookup is not started once
/// it has passed, and one in flight is cut when it passes.
#[doc(hidden)]
pub trait Deadline: Sync {
    /// Whether the deadline has passed.
    fn passed(&self) -> bool;
    /// `read`, or `None` if the deadline passes first. A read ready when first polled
    /// stands.
    fn cut<F: std::future::Future>(
        &self,
        read: F,
    ) -> impl std::future::Future<Output = Option<F::Output>>;
}

/// A [`Deadline`] on the wall clock: the one a check keeps in service.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct WallDeadline(std::time::Instant);

impl WallDeadline {
    /// `budget` from now.
    pub fn after(budget: std::time::Duration) -> Self {
        Self(std::time::Instant::now() + budget)
    }
}

impl Deadline for WallDeadline {
    fn passed(&self) -> bool {
        std::time::Instant::now() >= self.0
    }

    async fn cut<F: std::future::Future>(&self, read: F) -> Option<F::Output> {
        tokio::time::timeout_at(self.0.into(), read).await.ok()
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
        let at = DateTime::<Utc>::UNIX_EPOCH + chrono::Duration::nanoseconds(1_234_567_891);
        let rec = InboxHeld {
            held: [4].into(),
            settling: [(3, at), (9, at), (1_000_000, DateTime::<Utc>::UNIX_EPOCH)].into(),
            owed: [5].into(),
        };
        let text = serde_json::to_string(&rec).unwrap();
        assert_eq!(serde_json::from_str::<InboxHeld>(&text).unwrap(), rec);
        // A record from the previous revision may carry release decisions: they are
        // dropped on read, so nothing acts on them (hgl-ai#740, r6 6159253333).
        let old = r#"{"owed":[5],"released":{"5":"ack","6":"term"}}"#;
        let read: InboxHeld = serde_json::from_str(old).unwrap();
        assert_eq!(
            read,
            InboxHeld {
                owed: [5].into(),
                ..Default::default()
            }
        );
        assert_eq!(
            serde_json::from_str::<InboxHeld>("{}").unwrap(),
            InboxHeld::default()
        );
    }

    /// r6 6158102452: a record of holds at the KV limit still fits once its holds all
    /// settle under one restart time, as a restarted bridge adopts them.
    #[test]
    fn a_full_record_of_holds_fits_once_adopted() {
        // Ten-digit sequences, each costing 11 bytes in the held list: fill to the limit.
        let empty = serde_json::to_string(&InboxHeld {
            held: [1_000_000_000].into(),
            ..Default::default()
        })
        .unwrap()
        .len();
        let count = (crate::MAX_VALUE_BYTES - empty) / 11 + 1;
        let held = InboxHeld {
            held: (0..count as u64).map(|i| 1_000_000_000 + 3 * i).collect(),
            ..Default::default()
        };
        let held_len = serde_json::to_string(&held).unwrap().len();
        assert!(held_len > crate::MAX_VALUE_BYTES - 16, "{held_len}");
        let restart = Utc::now();
        let adopted = InboxHeld {
            settling: held.held.iter().map(|s| (*s, restart)).collect(),
            ..Default::default()
        };
        let adopted_len = serde_json::to_string(&adopted).unwrap().len();
        assert!(adopted_len < held_len / 2, "{adopted_len} vs {held_len}");
    }
}
