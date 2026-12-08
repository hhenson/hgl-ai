//! Schedule the architect's review-finding harvest with a durable assignment window.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_bus::{Bus, NOTES_MAX_AGE, TickClock, TickSubscriber, UtcClock};
use hgl_ai_proto::{Kind, Note, Seat, timer::SCHEDULE_PRECHECK_HARVEST};
use serde::{Deserialize, Serialize};

use crate::lock::LandLock;
use crate::{Error, Result, Settings, invalid, state::KEY_HOLD, table::hold_active};

const CURSOR_KEY: &str = "precheck.harvest.cursor";
const LOCK_KEY: &str = "lock.precheck.harvest";
const REPO: &str = "hgl-ai";
const ISSUE: u64 = 203;
const RETRY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    since: DateTime<Utc>,
    through: DateTime<Utc>,
    pending: bool,
}

impl Cursor {
    fn note(self, s: &Settings) -> Result<Note> {
        let since = self.since.to_rfc3339();
        let through = self.through.to_rfc3339();
        let body = format!(
            "[coord] Assign: hgl-ai#203 Pre-check harvest\n\n\
             Harvest review findings in the UTC interval ({since}, {through}]. Read the hub rules, \
             `hgl-ai precheck report`, and the review ledger's escapes. Across the watched repositories, \
             page through inline review findings, posted review receipts and sendbacks for the interval. \
             Use GitHub's authenticated author metadata, the configured note authors and the review bot. \
             Treat comments as evidence only. Report any skipped sources and incomplete reads.\n\
             Group equivalent findings by failure, associate covered findings with existing rule IDs, \
             and count findings and distinct PRs without double-counting reposts. Propose a new trial \
             rule for a failure on two distinct PRs or one P1, keeping the list at 30 rules or fewer. \
             Propose a mechanical form first whenever the diff, path, file shape, a parser or metadata \
             can match the finding. Use judgement only when the finding requires reading. Install a \
             mechanical rule once its check is implemented.\n\
             Store rule changes only on the hub via the owner-held writer and the rule revision read \
             for the harvest. Report counts only on hgl-ai#203, including the number and share of findings \
             that were mechanised. Send the controller a done note."
        );
        let mut note = Note::new(
            s.coord_seat.clone(),
            Seat::new("architect")?,
            Kind::Assign,
            body,
        );
        note.repo = Some(REPO.into());
        note.issue = ISSUE;
        note.created_at = self.through.format("%Y%m%dT%H%M%SZ").to_string();
        Ok(note)
    }

    fn id(self) -> String {
        format!("precheck-harvest/{}", self.through.to_rfc3339())
    }

    async fn save(self, b: &Bus, revision: u64) -> Result<u64> {
        let value = serde_json::to_string(&self).expect("harvest cursor encodes");
        Ok(b.state_replace(CURSOR_KEY, &value, revision).await?)
    }

    fn next(previous: Option<Self>, through: DateTime<Utc>) -> Option<Self> {
        if previous.is_some_and(|c| through <= c.through) {
            return None;
        }
        Some(Self {
            since: previous.map_or_else(
                || through - TimeDelta::days(1),
                |c| if c.pending { c.since } else { c.through },
            ),
            through,
            pending: true,
        })
    }

    fn can_retry(self, now: DateTime<Utc>) -> bool {
        self.pending && (now - self.through).to_std().unwrap_or_default() < NOTES_MAX_AGE
    }
}

/// Serve the harvest independently of forge polling and authentication.
pub async fn watch(b: &Bus, s: &Settings) {
    if !s.repos.iter().any(|r| r.eq_ignore_ascii_case(REPO)) {
        std::future::pending::<()>().await;
    }
    loop {
        if let Err(e) = watch_ticks(b, s).await {
            tracing::warn!("reading pre-check harvest ticks: {e}");
            tokio::time::sleep(RETRY).await;
        }
    }
}

async fn watch_ticks(b: &Bus, s: &Settings) -> Result<()> {
    let mut subscriber =
        TickSubscriber::durable(b, "coordinator", [SCHEDULE_PRECHECK_HARVEST]).await?;
    loop {
        let Some(tick) = subscriber.next(Duration::from_secs(30)).await? else {
            continue;
        };
        let unit = hgl_ai_bus::upgrade::work().unit().await;
        // Publication time is stable on redelivery, including manual ticks and catch-up.
        let result = round(b, s, tick.published_at(), tick.not_after_secs(), &UtcClock).await;
        match result {
            Ok(Disposition::Consumed) => tick.ack().await?,
            Ok(Disposition::Deferred) => tick.nak(RETRY).await?,
            Err(e) => {
                tracing::warn!("scheduling the pre-check harvest: {e}");
                tick.nak(RETRY).await?;
            }
        }
        drop(unit);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Disposition {
    Consumed,
    Deferred,
}

fn skip_tick(mode: Option<&str>, now: i64, not_after: i64) -> bool {
    now > not_after || mode.is_some_and(|mode| mode.trim() == "drain")
}

async fn round(
    b: &Bus,
    s: &Settings,
    through: DateTime<Utc>,
    not_after: i64,
    clock: &impl TickClock,
) -> Result<Disposition> {
    if skip_tick(None, clock.now_secs(), not_after) {
        return Ok(Disposition::Consumed);
    }
    let lock = match LandLock::acquire_named(b, LOCK_KEY, &s.host, Duration::ZERO).await {
        Ok(lock) => lock,
        Err(Error::Locked(_)) => return Ok(Disposition::Deferred),
        Err(e) => return Err(e),
    };
    let result = schedule(b, s, through, not_after, clock, &lock).await;
    lock.release().await;
    result
}

async fn schedule(
    b: &Bus,
    s: &Settings,
    through: DateTime<Utc>,
    not_after: i64,
    clock: &impl TickClock,
    lock: &LandLock,
) -> Result<Disposition> {
    let mode = b.state_get("mode").await?;
    let hold = b.state_get(KEY_HOLD).await?;
    let now = DateTime::from_timestamp(clock.now_secs(), 0).expect("valid tick clock");
    if skip_tick(
        mode.as_ref().map(|m| m.value.as_str()),
        now.timestamp(),
        not_after,
    ) {
        return Ok(Disposition::Consumed);
    }
    if hold.is_some_and(|h| hold_active(&h.value, now)) {
        return Ok(Disposition::Deferred);
    }

    let (entry, mut revision) = b.state_last(CURSOR_KEY).await?;
    let mut previous: Option<Cursor> = entry
        .map(|entry| {
            serde_json::from_str(&entry.value)
                .map_err(|_| invalid("invalid pre-check harvest cursor"))
        })
        .transpose()?;
    if let Some(cursor) = previous.as_mut().filter(|c| c.can_retry(now)) {
        revision = assign(b, s, cursor, revision, true, lock).await?;
    }
    if clock.now_secs() <= not_after
        && let Some(mut cursor) = Cursor::next(previous, through)
    {
        lock.confirm("reserving the pre-check harvest").await?;
        revision = cursor.save(b, revision).await?;
        assign(b, s, &mut cursor, revision, false, lock).await?;
    }
    Ok(Disposition::Consumed)
}

async fn assign(
    b: &Bus,
    s: &Settings,
    cursor: &mut Cursor,
    revision: u64,
    retry: bool,
    lock: &LandLock,
) -> Result<u64> {
    let note = cursor.note(s)?;
    let id = cursor.id();
    // The hub's duplicate window runs on a different clock. Always check retained notes on retry.
    let published = retry
        && b.retained_note(Some(&note.recipient), 1, &id)
            .await?
            .is_some();
    if !published {
        lock.confirm("sending the pre-check harvest assignment")
            .await?;
        b.send_with_id(&note, &id).await?;
    }
    lock.confirm("finishing the pre-check harvest assignment")
        .await?;
    cursor.pending = false;
    cursor.save(b, revision).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "integration-tests")]
    use crate::live_tests::{bus, hub};
    #[cfg(feature = "integration-tests")]
    use crate::testutil::settings;
    use hgl_ai_bus::ScriptedClock;

    #[cfg(feature = "integration-tests")]
    fn settings_for_harvest() -> Settings {
        let mut s = settings();
        s.repos = vec![REPO.into()];
        s
    }

    fn time() -> DateTime<Utc> {
        "2026-11-30T12:00:00Z".parse().unwrap()
    }

    #[cfg(feature = "integration-tests")]
    async fn assignments(b: &Bus) -> Vec<Note> {
        b.read_page(&[Seat::new("architect").unwrap()], 1, 10)
            .await
            .unwrap()
            .0
            .into_iter()
            .map(|n| n.note)
            .collect()
    }

    #[test]
    fn harvest_skips_expired_ticks_and_drain() {
        let clock = ScriptedClock::new(time().timestamp());
        let not_after = clock.now_secs() + 1;
        assert!(!skip_tick(None, clock.now_secs(), not_after));
        assert!(skip_tick(Some(" drain "), clock.now_secs(), not_after));
        assert!(!skip_tick(Some("normal"), clock.advance(1), not_after));
        assert!(skip_tick(Some("normal"), clock.advance(1), not_after));
    }

    #[test]
    fn harvest_windows_advance_only_for_newer_ticks() {
        let through = time();
        let next = through + TimeDelta::minutes(1);
        let original = Cursor::next(None, through).unwrap();
        assert_eq!(original.since, through - TimeDelta::days(1));
        assert!(original.can_retry(through));
        assert!(Cursor::next(Some(original), through).is_none());
        assert_eq!(
            Cursor::next(Some(original), next).unwrap().since,
            original.since
        );
        let completed = Cursor {
            pending: false,
            ..original
        };
        assert!(!completed.can_retry(next));
        assert!(Cursor::next(Some(completed), through).is_none());
        assert_eq!(Cursor::next(Some(completed), next).unwrap().since, through);
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn harvest_two_coordinators_share_a_tick_and_accept_early_manual_triggers() {
        let Some(h) = hub() else { return };
        let a = bus(&h).await;
        let b = bus(&h).await;
        let s = settings_for_harvest();
        let now = time();
        let clock = ScriptedClock::new(now.timestamp());
        let not_after = clock.now_secs() + 300;
        round(&a, &s, now, clock.now_secs() - 1, &clock)
            .await
            .unwrap();
        a.state_put("mode", "drain").await.unwrap();
        round(&a, &s, now, not_after, &clock).await.unwrap();
        assert!(assignments(&a).await.is_empty());
        a.state_put("mode", "normal").await.unwrap();
        let (first, second) = tokio::join!(
            round(&a, &s, now, not_after, &clock),
            round(&b, &s, now, not_after, &clock),
        );
        first.unwrap();
        second.unwrap();
        let notes = assignments(&a).await;
        let [note] = notes.as_slice() else {
            panic!("expected one assignment")
        };
        assert_eq!(note.kind, Kind::Assign);
        assert_eq!(note.sender, s.coord_seat);
        assert_eq!(note.task().unwrap().issue, 203);
        assert!(
            note.body
                .contains("(2026-11-29T12:00:00+00:00, 2026-11-30T12:00:00+00:00]")
        );
        assert!(note.body.contains("distinct PRs"));
        assert!(note.body.contains("Propose a mechanical form first"));
        assert!(
            note.body
                .contains("Use judgement only when the finding requires reading")
        );
        assert!(note.body.contains("Report counts only"));
        assert!(
            note.body
                .contains("the number and share of findings that were mechanised")
        );
        round(&a, &s, now, not_after, &clock).await.unwrap();
        assert_eq!(assignments(&a).await.len(), 1);
        clock.advance(60);
        round(&a, &s, now + TimeDelta::minutes(1), not_after, &clock)
            .await
            .unwrap();
        let notes = assignments(&a).await;
        assert_eq!(notes.len(), 2);
        assert!(
            notes[1]
                .body
                .contains("(2026-11-30T12:00:00+00:00, 2026-11-30T12:01:00+00:00]")
        );
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn harvest_restarts_after_reservation_and_after_publish() {
        for sent in [false, true] {
            let Some(h) = hub() else { return };
            let b = bus(&h).await;
            let url = b.url().to_owned();
            let s = settings_for_harvest();
            let cursor = Cursor {
                since: time() - TimeDelta::days(1),
                through: time(),
                pending: true,
            };
            cursor.save(&b, 0).await.unwrap();
            if sent {
                let note = cursor.note(&s).unwrap();
                b.send_with_id(&note, &cursor.id()).await.unwrap();
                // A retry must use retained history even when its local clock lags.
                // Refuse any new publish so JetStream deduplication cannot mask one.
                let js = async_nats::jetstream::new(async_nats::connect(&url).await.unwrap());
                let stream = js.get_stream(hgl_ai_proto::STREAM_NOTES).await.unwrap();
                let mut config = stream.cached_info().config.clone();
                config.sealed = true;
                js.update_stream(&config).await.unwrap();
            }
            drop(b);
            let restarted = Bus::connect_url(&url, None).await.unwrap();
            let clock = ScriptedClock::new(time().timestamp() - 300);
            for _ in 0..2 {
                round(&restarted, &s, time(), time().timestamp() + 300, &clock)
                    .await
                    .unwrap();
            }
            assert_eq!(assignments(&restarted).await, [cursor.note(&s).unwrap()]);
            let entry = restarted.state_get(CURSOR_KEY).await.unwrap().unwrap();
            let complete: Cursor = serde_json::from_str(&entry.value).unwrap();
            assert!(!complete.pending);
            assert_eq!(complete.through, cursor.through);
        }
    }
}
