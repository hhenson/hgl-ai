//! Operator inbox progress and one urgent owner status per silent Land ask (#2110).
//! Use the coordinator's open PR snapshot and the same note fold as `land pending`.
use std::collections::BTreeSet;

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_owner::event::{EVENT_VERSION, LandAskId, OperatorAlert, Status, status_subject};
use hgl_ai_proto::{Seat, parse_stamp, utc_stamp};
use serde::{Deserialize, Serialize};

use crate::land::queue::{self, LandAsk};
use crate::table::PrInfo;
use crate::{Result, Settings, invalid, short};

pub const KEY: &str = "coord.operator";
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

impl OperatorInbox {
    fn observe(
        stream: String,
        checked_at: DateTime<Utc>,
        (ack_floor, last_ack_at): (u64, Option<DateTime<Utc>>),
        asks: Vec<LandAsk>,
        current: impl Fn(&LandAsk) -> bool,
        previous: Option<&Self>,
    ) -> Self {
        let previous = previous.filter(|p| p.stream == stream);
        let last_ack_at = last_ack_at.or_else(|| {
            previous
                .filter(|p| p.ack_floor == ack_floor)
                .and_then(|p| p.last_ack_at)
        });
        let alerted: BTreeSet<_> = previous
            .into_iter()
            .flat_map(|p| &p.open)
            .filter(|a| a.alerted)
            .map(|a| a.seq)
            .collect();
        let open = asks
            .into_iter()
            .filter(current)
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
        }
    }

    fn due(&self) -> impl Iterator<Item = &OpenAsk> {
        self.open.iter().filter(|a| {
            !a.acknowledged && !a.alerted && self.checked_at - a.asked_at > SILENT_AFTER
        })
    }

    fn recover(&mut self, sender: &Seat, payload: &[u8]) {
        if let Ok(report) = serde_json::from_slice::<OperatorAlert>(payload)
            && report.status.v == EVENT_VERSION
            && report.status.sender == *sender
            && report.operator_silent.stream == self.stream
            && let Some(ask) = self
                .open
                .iter_mut()
                .find(|a| a.seq == report.operator_silent.seq)
        {
            ask.alerted = true;
        }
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
            },
        }
    }

    async fn save(&self, bus: &Bus, revision: u64) -> Result<u64> {
        let value = serde_json::to_string(self).expect("operator snapshot encodes");
        Ok(bus.state_replace(KEY, &value, revision).await?)
    }

    async fn notify(&mut self, bus: &Bus, sender: &Seat, revision: u64) -> Result<()> {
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
        // Recovery can span a long outage. Recheck progress before paging the owner.
        let (floor, at) = bus.inbox_ack(&Seat::new("operator")?).await?;
        if floor > self.ack_floor {
            self.ack_floor = floor;
            self.last_ack_at = at;
            for ask in &mut self.open {
                ask.acknowledged = ask.seq <= floor;
            }
        }
        let mut sent = BTreeSet::new();
        for ask in self.due() {
            let mut report = self.report(sender, ask);
            report.status.review_checkpoint = checkpoint.clone();
            let payload = serde_json::to_vec(&report).expect("operator alert encodes");
            let id = format!("operator-silent/{}/{}", self.stream, ask.seq);
            after = bus
                .publish_event_after_with_id(&subject, &payload, after, Some(&id))
                .await?
                .seq;
            sent.insert(ask.seq);
        }
        for ask in &mut self.open {
            ask.alerted |= sent.contains(&ask.seq);
        }
        self.save(bus, revision).await?;
        Ok(())
    }
}

pub(super) async fn check(
    bus: &Bus,
    settings: &Settings,
    infos: &[PrInfo],
    history: &mut queue::History,
) -> Result<()> {
    let (entry, revision) = bus.state_last(KEY).await?;
    let previous = entry
        .map(|e| serde_json::from_str::<OperatorInbox>(&e.value))
        .transpose()
        .map_err(|_| invalid("invalid operator inbox snapshot"))?;
    let (stream, asks) = history.refresh(bus, settings).await?;
    let ack = bus.inbox_ack(&Seat::new("operator")?).await?;
    let mut snapshot = OperatorInbox::observe(
        stream,
        Utc::now(),
        ack,
        asks,
        |a| {
            infos.iter().any(|i| {
                i.row.repo == a.repo
                    && i.row.number == a.pr
                    && i.row.head.eq_ignore_ascii_case(&a.head)
            })
        },
        previous.as_ref(),
    );
    let revision = snapshot.save(bus, revision).await?;
    snapshot.notify(bus, &settings.coord_seat, revision).await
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
        let start = parse_stamp(START).unwrap();
        let asks = queue::fold(
            notes,
            &Seat::new("controller").unwrap(),
            &Seat::new("operator").unwrap(),
        );
        OperatorInbox::observe(
            "stream1".into(),
            start + TimeDelta::seconds(seconds),
            (floor, (floor > 0).then_some(start + TimeDelta::minutes(1))),
            asks,
            |a| a.head == HEAD,
            prior,
        )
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
