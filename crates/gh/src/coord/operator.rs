//! Operator inbox progress and one urgent owner status per silent Land ask (#2110).
//! Use the coordinator's open PR snapshot and the same note fold as `land pending`.
use std::collections::BTreeSet;

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_owner::event::{EVENT_VERSION, LandAskId, OperatorAlert, Status, status_subject};
use hgl_ai_proto::{Seat, parse_stamp, utc_stamp};
use serde::{Deserialize, Serialize};

use crate::forge::Forge;
use crate::land::queue::{self, LandAsk};
use crate::table::PrInfo;
use crate::{Error, Result, Settings, short};

pub const KEY: &str = hgl_ai_proto::KEY_COORD_OPERATOR;
const SILENT_AFTER: TimeDelta = TimeDelta::minutes(20);

/// Check freshness and the current notes stream, inbox and PR before acting
/// on this observation.
#[derive(Serialize, Deserialize)]
pub struct OperatorInbox {
    pub stream: String,
    pub checked_at: DateTime<Utc>,
    pub ack_floor: u64,
    pub last_ack_at: Option<DateTime<Utc>>,
    pub open: Vec<OpenAsk>,
    /// Asks an exact PR read found closed or at another head. A later scan
    /// that omits their PR does not revive them.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub resolved: BTreeSet<u64>,
    #[serde(default, skip_serializing_if = "queue::Origins::is_empty")]
    origins: queue::Origins,
}

#[derive(Serialize, Deserialize)]
pub struct OpenAsk {
    pub seq: u64,
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub asked_at: DateTime<Utc>,
    pub acknowledged: bool,
    pub alerted: bool,
}

/// What the scan says about an ask's PR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seen {
    /// Open at the asked head.
    Current,
    /// Listed at another head.
    Moved,
    /// Not in the scan: a missing repository, a partial page or no read at all.
    Unknown,
}

impl OperatorInbox {
    fn observe(
        notes: queue::Refreshed,
        checked_at: DateTime<Utc>,
        (ack_floor, last_ack_at): (u64, Option<DateTime<Utc>>),
        seen: impl Fn(&LandAsk) -> Seen,
        previous: Option<&Self>,
    ) -> Self {
        let queue::Refreshed {
            stream,
            origins,
            asks,
        } = notes;
        let previous = previous.filter(|p| p.stream == stream);
        let last_ack_at = last_ack_at.or_else(|| {
            previous
                .filter(|p| p.ack_floor == ack_floor)
                .and_then(|p| p.last_ack_at)
        });
        let prior = previous.into_iter().flat_map(|p| &p.open);
        let alerted: BTreeSet<_> = prior.filter(|a| a.alerted).map(|a| a.seq).collect();
        let known: BTreeSet<_> = asks.iter().map(|a| a.seq).collect();
        let mut resolved: BTreeSet<u64> = previous
            .into_iter()
            .flat_map(|p| &p.resolved)
            .copied()
            .filter(|seq| known.contains(seq))
            .collect();
        let open = asks
            .into_iter()
            .filter(|ask| match seen(ask) {
                Seen::Current => {
                    resolved.remove(&ask.seq);
                    true
                }
                Seen::Moved => false,
                Seen::Unknown => !resolved.contains(&ask.seq),
            })
            .filter_map(|ask| {
                Some(OpenAsk {
                    asked_at: parse_stamp(&ask.asked_at)?,
                    seq: ask.seq,
                    acknowledged: ask.seq <= ack_floor,
                    alerted: alerted.contains(&ask.seq),
                    repo: ask.repo,
                    pr: ask.pr,
                    head: ask.head,
                })
            })
            .collect();
        Self {
            stream,
            checked_at,
            ack_floor,
            last_ack_at,
            open,
            resolved,
            origins,
        }
    }

    fn due(&self) -> impl Iterator<Item = &OpenAsk> {
        self.open.iter().filter(|a| {
            !a.acknowledged && !a.alerted && self.checked_at - a.asked_at > SILENT_AFTER
        })
    }

    fn recover(&mut self, sender: &Seat, payload: &[u8]) {
        let Ok(report) = serde_json::from_slice::<OperatorAlert>(payload) else {
            return;
        };
        let id = &report.operator_silent;
        if report.status.v != EVENT_VERSION
            || report.status.sender != *sender
            || id.stream != self.stream
        {
            return;
        }
        self.mark_alerted(id.seq);
    }

    fn mark_alerted(&mut self, seq: u64) {
        if let Some(ask) = self.open.iter_mut().find(|ask| ask.seq == seq) {
            ask.alerted = true;
        }
    }

    /// An open ask may have acquired a duplicate during downtime. A closed
    /// one matters only while a known duplicate is still retained.
    fn replay_origins(&self, stream: &str, first: u64) -> queue::Origins {
        if self.stream != stream {
            return queue::Origins::new();
        }
        let mut origins: queue::Origins = self
            .origins
            .range(..first)
            .filter(|(_, o)| o.last >= first)
            .map(|(&seq, o)| (seq, o.clone()))
            .collect();
        for a in self.open.iter().filter(|a| a.seq < first) {
            origins.entry(a.seq).or_insert_with(|| queue::Origin {
                repo: a.repo.clone(),
                pr: a.pr,
                head: a.head.clone(),
                asked_at: utc_stamp(a.asked_at),
                last: a.seq,
            });
        }
        origins
    }

    fn report(&self, sender: &Seat, ask: &OpenAsk) -> OperatorAlert {
        OperatorAlert {
            status: Status {
                v: EVENT_VERSION,
                sender: sender.clone(),
                at: utc_stamp(self.checked_at),
                body: format!(
                    "{} - Land ask {}#{} at {} (seq {}) unacknowledged for over 20 minutes. Asked at {}.",
                    OperatorAlert::REASON,
                    ask.repo,
                    ask.pr,
                    short(&ask.head),
                    ask.seq,
                    utc_stamp(ask.asked_at)
                ),
                review_checkpoint: None,
            },
            operator_silent: LandAskId {
                stream: self.stream.clone(),
                seq: ask.seq,
                repo: Some(ask.repo.clone()),
                pr: Some(ask.pr),
                head: Some(ask.head.clone()),
            },
        }
    }

    async fn save(&self, bus: &Bus, revision: u64) -> Result<u64> {
        let value = serde_json::to_string(self).expect("operator snapshot encodes");
        Ok(bus.state_replace(KEY, &value, revision).await?)
    }

    /// Apply every control that arrived during replay or an exact read.
    /// New asks wait for their own observation and status replay.
    async fn refresh(
        &mut self,
        bus: &Bus,
        settings: &Settings,
        history: &mut queue::History,
    ) -> Result<Option<Vec<LandAsk>>> {
        let notes = history
            .refresh(bus, settings, |stream, first| {
                self.replay_origins(stream, first)
            })
            .await?;
        if notes.stream != self.stream {
            return Ok(None);
        }
        let live: BTreeSet<_> = notes.asks.iter().map(|a| a.seq).collect();
        self.origins = notes.origins;
        self.open.retain(|a| live.contains(&a.seq));
        self.resolved.retain(|seq| live.contains(seq));
        let (floor, at) = bus.inbox_ack(&Seat::new("operator")?).await?;
        if floor > self.ack_floor {
            self.ack_floor = floor;
            self.last_ack_at = at;
            for ask in &mut self.open {
                ask.acknowledged = ask.seq <= floor;
            }
        }
        Ok(Some(notes.asks))
    }

    fn resolve(&mut self, seq: u64) {
        self.resolved.insert(seq);
        self.open.retain(|a| a.seq != seq);
    }

    async fn notify<F: Forge>(
        &mut self,
        bus: &Bus,
        settings: &Settings,
        history: &mut queue::History,
        mut forge_for: impl FnMut(&str) -> std::result::Result<F, Box<Error>>,
        revision: u64,
    ) -> Result<()> {
        let sender = &settings.coord_seat;
        let Some(since) = self.due().map(|a| a.asked_at).min() else {
            return Ok(());
        };
        // Take the append position *before* replay. A concurrent publication after
        // that position conflicts, and the next round recovers it even outside the
        // broker's duplicate window or after a stop between publication and save.
        let subject = status_subject();
        let last = bus.owner_event_last(&subject).await?;
        let mut after = last.as_ref().map_or(0, |m| m.seq);
        let checkpoint = last.and_then(|m| Status::checkpoint(&m.payload));
        bus.owner_window(
            vec![subject.clone()],
            since,
            DateTime::<Utc>::MAX_UTC,
            |m| {
                self.recover(sender, &m.payload);
            },
        )
        .await?;
        let Some(asks) = self.refresh(bus, settings, history).await? else {
            return Ok(());
        };
        let mut failed = None;
        for candidate in asks {
            let seq = candidate.seq;
            if !self.due().any(|a| a.seq == seq) {
                continue;
            }
            match queue::confirm(bus, &candidate, &mut forge_for).await {
                Ok(true) => {}
                Ok(false) => {
                    self.resolve(seq);
                    continue;
                }
                Err(error) => {
                    failed = Some(super::first_error(failed, error));
                    continue;
                }
            }
            // No other forge call between this progress check and publication.
            match self.refresh(bus, settings, history).await {
                Ok(Some(_)) => {}
                Ok(None) => return failed.map_or(Ok(()), Err),
                Err(e) => return Err(super::first_error(failed, e)),
            }
            let Some(ask) = self.due().find(|a| a.seq == seq) else {
                continue;
            };
            let mut report = self.report(sender, ask);
            report.status.review_checkpoint = checkpoint.clone();
            let payload = serde_json::to_vec(&report).expect("operator alert encodes");
            let id = format!("operator-silent/{}/{seq}", self.stream);
            after = bus
                .publish_event_after_with_id(&subject, &payload, after, Some(&id))
                .await
                .map_err(|e| super::first_error(failed.take(), e.into()))?
                .seq;
            self.mark_alerted(seq);
        }
        self.save(bus, revision)
            .await
            .map_err(|e| super::first_error(failed.take(), e))?;
        failed.map_or(Ok(()), Err)
    }
}

/// `prs` is the round's open PR scan; `None` during a hold or after a failed
/// read. Inbox progress is recorded either way. Only a scanned round pages,
/// and only after an exact read of the PR.
pub(crate) async fn check<F: Forge>(
    bus: &Bus,
    settings: &Settings,
    prs: Option<&[PrInfo]>,
    history: &mut queue::History,
    now: impl FnOnce() -> DateTime<Utc>,
    forge_for: impl FnMut(&str) -> std::result::Result<F, Box<Error>>,
) -> Result<()> {
    let (entry, revision) = bus.state_last_bytes(KEY).await?;
    // An unreadable snapshot must not stop every later scan. Replay of the
    // status subject recovers alerts already raised.
    let previous = entry.and_then(|e| {
        serde_json::from_slice::<OperatorInbox>(&e)
            .inspect_err(|e| tracing::warn!("ignoring an invalid {KEY} snapshot: {e}"))
            .ok()
    });
    let notes = history
        .refresh(bus, settings, |stream, first| {
            previous
                .as_ref()
                .map(|p| p.replay_origins(stream, first))
                .unwrap_or_default()
        })
        .await?;
    let ack = bus.inbox_ack(&Seat::new("operator")?).await?;
    let prior: BTreeSet<u64> = previous
        .iter()
        .filter(|p| p.stream == notes.stream)
        .flat_map(|p| &p.open)
        .map(|a| a.seq)
        .collect();
    let mut snapshot = OperatorInbox::observe(
        notes,
        now(),
        ack,
        |a| match prs {
            Some(infos) => match infos
                .iter()
                .find(|i| i.row.repo == a.repo && i.row.number == a.pr)
            {
                Some(i) if i.row.head.eq_ignore_ascii_case(&a.head) => Seen::Current,
                Some(_) => Seen::Moved,
                None => Seen::Unknown,
            },
            // Without a scan, keep exactly the asks the last snapshot kept.
            None if prior.contains(&a.seq) => Seen::Unknown,
            None => Seen::Moved,
        },
        previous.as_ref(),
    );
    let revision = snapshot.save(bus, revision).await?;
    if prs.is_none() {
        return Ok(());
    }
    snapshot
        .notify(bus, settings, history, forge_for, revision)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_bus::StreamNote;
    use hgl_ai_proto::Note;

    const START: &str = "20261206T000000Z";
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn note(seq: u64, body: &str) -> StreamNote {
        let note: Note = serde_json::from_value(serde_json::json!({
            "v": 1, "sender": "controller", "recipient": "operator", "kind": "note",
            "repo": "alpha", "issue": 7, "created_at": START, "body": body
        }))
        .unwrap();
        StreamNote::new(seq, note)
    }

    fn ask(seq: u64) -> StreamNote {
        note(seq, &format!("Land: alpha#7 head {HEAD}\nprivate context"))
    }

    fn sample(
        notes: Vec<StreamNote>,
        seconds: i64,
        floor: u64,
        prior: Option<&OperatorInbox>,
    ) -> OperatorInbox {
        let scan = |a: &LandAsk| {
            if a.head == HEAD {
                Seen::Current
            } else {
                Seen::Moved
            }
        };
        observe_at(notes, seconds, floor, prior, scan)
    }

    fn observe_at(
        notes: Vec<StreamNote>,
        seconds: i64,
        floor: u64,
        prior: Option<&OperatorInbox>,
        seen: impl Fn(&LandAsk) -> Seen,
    ) -> OperatorInbox {
        let start = parse_stamp(START).unwrap();
        let asks = queue::fold(
            notes,
            &Seat::new("controller").unwrap(),
            &Seat::new("operator").unwrap(),
        );
        OperatorInbox::observe(
            queue::Refreshed {
                stream: "stream1".into(),
                origins: queue::Origins::new(),
                asks,
            },
            start + TimeDelta::seconds(seconds),
            (floor, (floor > 0).then_some(start + TimeDelta::minutes(1))),
            seen,
            prior,
        )
    }

    fn restored(saved: &OperatorInbox) -> OperatorInbox {
        serde_json::from_slice(&serde_json::to_vec(saved).unwrap()).unwrap()
    }

    #[test]
    fn an_ask_omitted_from_a_partial_scan_stays_until_an_exact_read_resolves_it() {
        let unknown = |_: &LandAsk| Seen::Unknown;
        let omitted = observe_at(vec![ask(10)], 1201, 0, None, unknown);
        assert_eq!(omitted.due().map(|a| a.seq).collect::<Vec<_>>(), [10]);
        // The exact read found the PR closed: a later partial scan keeps it closed.
        let mut closed = restored(&omitted);
        let ten = BTreeSet::from([10]);
        closed.resolve(10);
        assert_eq!(closed.due().count(), 0);
        let after = observe_at(vec![ask(10)], 1800, 0, Some(&restored(&closed)), unknown);
        assert!(after.open.is_empty());
        assert_eq!(after.resolved, ten);
        let reopened = sample(vec![ask(10)], 1801, 0, Some(&after));
        assert!(reopened.resolved.is_empty());
        let partial = observe_at(vec![ask(10)], 1802, 0, Some(&restored(&reopened)), unknown);
        assert_eq!(partial.due().next().unwrap().seq, 10);
    }

    #[test]
    fn without_a_scan_the_snapshot_keeps_only_the_asks_it_had() {
        let scanned = sample(vec![ask(10)], 60, 0, None);
        let prior: BTreeSet<u64> = scanned.open.iter().map(|a| a.seq).collect();
        let mut other = note(12, &format!("Land: alpha#8 head {HEAD}"));
        other.note.issue = 8;
        let held = observe_at(
            vec![ask(10), other],
            1201,
            10,
            Some(&restored(&scanned)),
            |a| {
                if prior.contains(&a.seq) {
                    Seen::Unknown
                } else {
                    Seen::Moved
                }
            },
        );
        assert_eq!(held.open.iter().map(|a| a.seq).collect::<Vec<_>>(), [10]);
        assert_eq!(held.ack_floor, 10);
        assert!(held.open[0].acknowledged);
    }

    #[test]
    fn only_after_twenty_minutes_and_only_beyond_the_confirmed_floor() {
        let at = sample(vec![ask(10)], 1200, 9, None);
        assert_eq!(at.due().count(), 0);
        let overdue = sample(vec![ask(10), ask(11)], 1201, 9, Some(&at));
        assert_eq!(overdue.due().map(|a| a.seq).collect::<Vec<_>>(), [10]);

        let ack = sample(vec![ask(10)], 60, 10, None);
        assert_eq!(ack.last_ack_at, parse_stamp("20261206T000100Z"));
        assert!(ack.open[0].acknowledged);
        let later = sample(vec![ask(10), ask(11)], 1800, 10, Some(&ack));
        assert_eq!(later.due().count(), 0);
        let mut other = note(12, &format!("Land: alpha#8 head {HEAD}"));
        other.note.issue = 8;
        let mixed = sample(vec![ask(10), other], 1800, 10, Some(&ack));
        assert_eq!(mixed.due().map(|a| a.seq).collect::<Vec<_>>(), [12]);
    }

    #[test]
    fn resolution_before_threshold_cancels_the_alert() {
        let mut notes = vec![ask(10), note(11, "Land update: alpha#7 withdrawn")];
        let resolved = sample(notes.clone(), 600, 0, None);
        assert!(resolved.open.is_empty());
        assert_eq!(
            sample(notes.clone(), 1201, 0, Some(&resolved))
                .due()
                .count(),
            0
        );
        notes.push(ask(12));
        let renewed = sample(notes, 1201, 0, Some(&resolved));
        assert_eq!(renewed.due().next().unwrap().seq, 12);
        let moved = note(13, &format!("Land: alpha#7 head {}", "b".repeat(40)));
        assert!(sample(vec![ask(10), moved], 1201, 0, None).open.is_empty());
    }

    #[test]
    fn replay_recovers_a_published_status_before_or_after_the_final_save() {
        let coord = Seat::new("coord").unwrap();
        let before = sample(vec![ask(10)], 1201, 0, None);
        let report = before.report(&coord, before.due().next().unwrap());
        assert!(report.status.body.starts_with("operator silent"));
        assert!(!report.status.body.contains("private context"));
        let payload = serde_json::to_vec(&report).unwrap();
        let restart = |saved: &OperatorInbox| {
            let bytes = serde_json::to_vec(saved).unwrap();
            let previous = serde_json::from_slice(&bytes).unwrap();
            sample(vec![ask(10)], 90_000, 0, Some(&previous))
        };
        let mut replay = restart(&before);
        replay.recover(&Seat::new("worker").unwrap(), &payload);
        assert_eq!(replay.due().count(), 1);
        replay.recover(&coord, &payload);
        assert_eq!(replay.due().count(), 0);
        assert_eq!(restart(&replay).due().count(), 0);
        let next = sample(vec![ask(11)], 90_000, 0, Some(&replay));
        assert_eq!(next.due().next().unwrap().seq, 11);
    }
}
