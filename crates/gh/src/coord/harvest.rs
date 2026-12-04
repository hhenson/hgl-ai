//! Schedule the architect's review-finding harvest with a durable assignment window.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_bus::{Bus, NOTES_MAX_AGE};
use hgl_ai_config::parse_duration;
use hgl_ai_proto::{Kind, Note, Seat};
use serde::{Deserialize, Serialize};

use crate::lock::LandLock;
use crate::{Error, Result, Settings, invalid};

const PERIOD_KEY: &str = "precheck.harvest.period";
const CURSOR_KEY: &str = "precheck.harvest.cursor";
const LOCK_KEY: &str = "lock.precheck.harvest";
const REPO: &str = "hgl-ai";
const ISSUE: u64 = 203;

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
}

fn period(value: Option<&str>) -> Result<TimeDelta> {
    value
        .map_or(Some(TimeDelta::days(1)), |value| {
            parse_duration(value)
                .filter(|period| !period.is_zero())
                .and_then(|d| TimeDelta::from_std(d).ok())
        })
        .ok_or_else(|| invalid("precheck.harvest.period must be a positive duration"))
}

pub(super) async fn round(b: &Bus, s: &Settings, now: DateTime<Utc>) -> Result<()> {
    if !s.repos.iter().any(|r| r.eq_ignore_ascii_case(REPO))
        || b.state_get("mode")
            .await?
            .is_some_and(|m| m.value.trim() == "drain")
    {
        return Ok(());
    }
    let lock = match LandLock::acquire_named(b, LOCK_KEY, &s.host, Duration::ZERO).await {
        Ok(lock) => lock,
        Err(Error::Locked(_)) => return Ok(()),
        Err(e) => return Err(e),
    };
    let result = schedule(b, s, now, &lock).await;
    lock.release().await;
    result
}

async fn schedule(b: &Bus, s: &Settings, now: DateTime<Utc>, lock: &LandLock) -> Result<()> {
    let setting = b.state_get(PERIOD_KEY).await?;
    let period = period(setting.as_ref().map(|entry| entry.value.as_str()))?;
    let (entry, revision) = b.state_last(CURSOR_KEY).await?;
    let previous: Option<Cursor> = entry
        .map(|entry| {
            serde_json::from_str(&entry.value)
                .map_err(|_| invalid("invalid pre-check harvest cursor"))
        })
        .transpose()?;
    let age = |through: DateTime<Utc>| (now - through).to_std().unwrap_or_default();
    let (mut cursor, revision, retry) = match previous {
        Some(c) if c.pending && age(c.through) < NOTES_MAX_AGE => (c, revision, true),
        Some(c) if !c.pending && now - c.through < period => return Ok(()),
        previous => {
            let since = match previous {
                Some(c) if c.pending => c.since,
                Some(c) => c.through,
                None => now.checked_sub_signed(period).ok_or_else(|| {
                    invalid("pre-check harvest period exceeds the calendar range")
                })?,
            };
            let cursor = Cursor {
                since,
                through: now,
                pending: true,
            };
            lock.confirm("reserving the pre-check harvest").await?;
            (cursor, cursor.save(b, revision).await?, false)
        }
    };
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
    cursor.save(b, revision).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "integration-tests")]
    use crate::live_tests::{bus, hub};
    #[cfg(feature = "integration-tests")]
    use crate::testutil::settings;

    #[cfg(feature = "integration-tests")]
    fn settings_for_harvest() -> Settings {
        let mut s = settings();
        s.repos = vec![REPO.into()];
        s
    }

    #[cfg(feature = "integration-tests")]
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
    fn harvest_period_defaults_to_daily_and_rejects_invalid_settings() {
        assert_eq!(period(None).unwrap(), TimeDelta::days(1));
        assert_eq!(period(Some("7d")).unwrap(), TimeDelta::days(7));
        for value in ["0", "", "invalid", "18446744073709551615d"] {
            assert!(period(Some(value)).is_err());
        }
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn harvest_two_coordinators_share_one_schedule_and_follow_period_changes() {
        let Some(h) = hub() else { return };
        let a = bus(&h).await;
        let b = bus(&h).await;
        let s = settings_for_harvest();
        let now = time();
        a.state_put("mode", "drain").await.unwrap();
        round(&a, &s, now).await.unwrap();
        assert!(assignments(&a).await.is_empty());
        a.state_put("mode", "normal").await.unwrap();
        let (first, second) = tokio::join!(round(&a, &s, now), round(&b, &s, now));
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
        round(&a, &s, now + TimeDelta::hours(23)).await.unwrap();
        assert_eq!(assignments(&a).await.len(), 1);
        a.state_put(PERIOD_KEY, "3d").await.unwrap();
        round(&a, &s, now + TimeDelta::days(1)).await.unwrap();
        assert_eq!(assignments(&a).await.len(), 1);
        round(&a, &s, now + TimeDelta::days(3)).await.unwrap();
        let notes = assignments(&a).await;
        assert_eq!(notes.len(), 2);
        assert!(
            notes[1]
                .body
                .contains("(2026-11-30T12:00:00+00:00, 2026-12-03T12:00:00+00:00]")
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
            round(&restarted, &s, time() - TimeDelta::minutes(5))
                .await
                .unwrap();
            assert_eq!(assignments(&restarted).await, [cursor.note(&s).unwrap()]);
            let entry = restarted.state_get(CURSOR_KEY).await.unwrap().unwrap();
            let complete: Cursor = serde_json::from_str(&entry.value).unwrap();
            assert!(!complete.pending);
            assert_eq!(complete.through, cursor.through);
        }
    }
}
