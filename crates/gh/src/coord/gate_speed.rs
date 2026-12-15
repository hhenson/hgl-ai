//! The controller's hourly gate-speed report, run by the coordinator.

use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, TickSubscriber};
use hgl_ai_owner::event::{EVENT_VERSION, GateSpeedAlert, Status, status_subject};
use hgl_ai_proto::build::check_repo;
use hgl_ai_proto::timer::SCHEDULE_GATE_SPEED;
use hgl_ai_proto::{STREAM_OWNER, utc_stamp};
use serde::{Deserialize, Serialize};

use crate::build_speed::{self, Windows};
use crate::exec::{GhCli, GhLaunch};
use crate::forge::{self, Forge, Guarded};
use crate::guard::Guard;
use crate::lock::LandLock;
use crate::tier::LANDING_REPO as REPO;
use crate::{Result, Settings, invalid};

const ISSUE: u64 = 1794;
const PAGE_KEY: &str = "coord.gate-speed.lift";
const HOUR: u64 = 3600;

pub(super) async fn serve(bus: &Bus, settings: &Settings) -> Result<()> {
    let mut ticks =
        TickSubscriber::durable(bus, SCHEDULE_GATE_SPEED, [SCHEDULE_GATE_SPEED]).await?;
    loop {
        let Some(tick) = ticks.next(Duration::from_secs(30)).await? else {
            continue;
        };
        let _work = hgl_ai_bus::upgrade::work().unit().await;
        match round(bus, settings, tick.due_secs()).await {
            Ok(()) => tick.ack().await?,
            Err(e) => {
                tracing::warn!("gate-speed report: {e}");
                tick.nak(Duration::from_secs(60)).await?;
            }
        }
    }
}

fn hour_ending(due: i64) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp(due - due.rem_euclid(HOUR as i64), 0)
        .ok_or_else(|| invalid("invalid gate-speed tick time"))
}

async fn round(bus: &Bus, settings: &Settings, due: i64) -> Result<()> {
    let end = hour_ending(due)?;
    let lock =
        LandLock::acquire_named(bus, "lock.gate-speed", &settings.host, Duration::ZERO).await?;
    let result = report_hour(bus, settings, end, &lock).await;
    lock.release().await;
    result
}

async fn report_hour(
    bus: &Bus,
    settings: &Settings,
    end: DateTime<Utc>,
    lock: &LandLock,
) -> Result<()> {
    let stamp = utc_stamp(end);
    let marker = format!("<!-- gate-speed {stamp} -->");
    let gh = GhCli::for_repo(settings, REPO, GhLaunch::Unattended)?;
    let forge = forge::for_repo(&gh, settings, REPO)?;
    let forge = Guarded::new(&forge, Guard::new(Some(bus), Some(lock)));
    let comments = forge.issue_comments(REPO, ISSUE).await?;
    if comments.iter().any(|comment| {
        comment.body.lines().next() == Some(&marker)
            && settings
                .note_authors
                .iter()
                .any(|author| author.eq_ignore_ascii_case(&comment.author))
    }) {
        return Ok(());
    }
    let report = build_speed::read(
        bus,
        Windows::new(end, Duration::from_secs(HOUR))?,
        &settings.release.repo,
    )
    .await?;
    page_once(bus, settings, lock, end, report.freeze_lift()).await?;
    forge
        .post_comment(
            REPO,
            ISSUE,
            &format!("{marker}\nHourly gate speed\n\n{}", report.markdown()),
        )
        .await
}

#[derive(Deserialize, Serialize)]
struct Page {
    end: DateTime<Utc>,
    repo: String,
    sent: bool,
}

impl Page {
    async fn save(&self, bus: &Bus, revision: u64) -> Result<u64> {
        let value = serde_json::to_string(self).expect("page encodes");
        Ok(bus.state_replace(PAGE_KEY, &value, revision).await?)
    }
}

async fn page_once(
    bus: &Bus,
    settings: &Settings,
    lock: &LandLock,
    end: DateTime<Utc>,
    qualifies: bool,
) -> Result<()> {
    let (entry, mut revision) = bus.state_last(PAGE_KEY).await?;
    let mut page = if let Some(entry) = entry {
        serde_json::from_str::<Page>(&entry.value)
            .map_err(|_| invalid("invalid gate-speed page record"))?
    } else if qualifies {
        let page = Page {
            end,
            repo: settings.release.repo.clone(),
            sent: false,
        };
        lock.confirm("recording the first qualifying gate-speed hour")
            .await?;
        revision = page.save(bus, revision).await?;
        page
    } else {
        return Ok(());
    };
    if page.sent {
        return Ok(());
    }
    check_repo(&page.repo).map_err(|_| invalid("invalid repository in gate-speed page record"))?;

    let stamp = utc_stamp(page.end);
    let subject = status_subject();
    // Read the append position before replay. A concurrent status write makes this
    // attempt retry, preserving the review checkpoint and the once-only page.
    let last = bus.owner_event_last(&subject).await?;
    let sent = bus
        .history_find(STREAM_OWNER, &subject, page.end, |message| {
            serde_json::from_slice::<GateSpeedAlert>(&message.payload).is_ok_and(|alert| {
                alert.status.v == EVENT_VERSION
                    && alert.status.sender == settings.coord_seat
                    && alert.gate_speed_lift == stamp
            })
        })
        .await?
        .is_some();
    if !sent {
        let payload = serde_json::to_vec(&GateSpeedAlert {
            status: Status {
                v: EVENT_VERSION,
                sender: settings.coord_seat.clone(),
                at: stamp.clone(),
                body: format!("Freeze-lift test passed for {} on Linux and macOS for the hour ending {stamp}. See {REPO}#{ISSUE}.", page.repo),
                review_checkpoint: last.as_ref().and_then(|m| Status::checkpoint(&m.payload)),
            },
            gate_speed_lift: stamp.clone(),
        }).expect("gate-speed page encodes");
        lock.confirm("publishing the gate-speed page").await?;
        bus.publish_event_after_with_id(
            &subject,
            &payload,
            last.as_ref().map_or(0, |m| m.seq),
            Some(&format!("gate-speed-lift-{stamp}")),
        )
        .await?;
    }
    page.sent = true;
    lock.confirm("recording the gate-speed page publication")
        .await?;
    page.save(bus, revision).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use hgl_ai_proto::parse_stamp;

    use super::*;

    #[test]
    fn tick_uses_the_completed_utc_hour() {
        let at = parse_stamp("20261215T100100Z").unwrap();
        let expected = parse_stamp("20261215T100000Z").unwrap();
        assert_eq!(hour_ending(at.timestamp()).unwrap(), expected);
        assert_eq!(
            hour_ending((at + chrono::TimeDelta::minutes(30)).timestamp()).unwrap(),
            expected
        );
    }
}
