//! The controller's hourly gate-speed report, run by the coordinator.

use std::{num::NonZeroU32, time::Duration};

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_bus::{Bus, TickSubscriber};
use hgl_ai_owner::event::{EVENT_VERSION, GateSpeedAlert, Status};
use hgl_ai_proto::build::check_repo;
use hgl_ai_proto::timer::{SCHEDULE_GATE_SPEED, TimerName};
use hgl_ai_proto::{GATE_SPEED_CONSOLE, GATE_SPEED_PAGE, utc_stamp};
use serde::{Deserialize, Serialize};

use crate::build_speed::{self, Windows};
use crate::exec::{GhCli, GhLaunch};
use crate::forge::write::CommentOutcome;
use crate::forge::{self, Comment, ForgeWrite, IssueCommentPage};
use crate::guard::Guard;
use crate::lock::LandLock;
use crate::tier::LANDING_REPO as REPO;
use crate::{Result, Settings, invalid};

const ISSUE: u64 = 1794;
const PAGE_KEY: &str = "coord.gate-speed.lift";
const CURSOR_KEY: &str = "coord.gate-speed.through";
const REPORT_PREFIX: &str = "coord.gate-speed.report.";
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
    let result = drive(bus, settings, end, Utc::now(), &lock).await;
    lock.release().await;
    result
}

async fn drive(
    bus: &Bus,
    settings: &Settings,
    end: DateTime<Utc>,
    now: DateTime<Utc>,
    lock: &LandLock,
) -> Result<()> {
    let upgraded = bus
        .state_get(GATE_SPEED_CONSOLE)
        .await?
        .is_some_and(|entry| {
            (0..=180).contains(&now.timestamp().saturating_sub(entry.created))
                && entry.value == "ready"
        });
    if !upgraded {
        return Err(invalid("gate speed awaits the upgraded console owner feed"));
    }
    // Neither a forge hold nor a lost POST blocks evaluation or the page.
    let evaluated = evaluate(bus, settings, end, now, lock).await;
    let page = publish_page(bus, settings, lock).await;
    let reports = post_reports(bus, settings, lock).await;
    evaluated.and(page).and(reports)
}

async fn evaluate(
    bus: &Bus,
    settings: &Settings,
    end: DateTime<Utc>,
    now: DateTime<Utc>,
    lock: &LandLock,
) -> Result<()> {
    let (entry, mut revision) = bus.state_last(CURSOR_KEY).await?;
    let mut through = if let Some(entry) = entry {
        hgl_ai_proto::parse_stamp(&entry.value)
            .ok_or_else(|| invalid("invalid gate-speed cursor"))?
    } else {
        // Recover even if the first tick expired while the coordinator was down.
        let Some(schedule) = bus
            .schedule_get(&TimerName::new(SCHEDULE_GATE_SPEED)?)
            .await?
        else {
            return Ok(());
        };
        let Some(first) = schedule.spec.schedule.slot_after(schedule.created_at) else {
            return Ok(());
        };
        let start = hour_ending(first)? - TimeDelta::hours(1);
        lock.confirm("initializing the gate-speed cursor").await?;
        revision = bus
            .state_replace(CURSOR_KEY, &utc_stamp(start), revision)
            .await?;
        start
    };
    for hour in pending_hours(through, end) {
        let stamp = utc_stamp(hour);
        let key = format!("{REPORT_PREFIX}{stamp}");
        let (entry, rev) = bus.state_last(&key).await?;
        if entry.is_none() {
            let report = build_speed::read(
                bus,
                Windows::new(hour, Duration::from_secs(HOUR))?,
                now,
                &settings.release.repo,
            )
            .await?;
            if report.awaiting_completions() {
                return Err(invalid(
                    "gate speed awaits terminal run records for a completed hour",
                ));
            }
            if report.freeze_lift() {
                reserve_page(bus, lock, hour, &settings.release.repo).await?;
            }
            let queued = ReportPost {
                body: format!(
                    "<!-- gate-speed {stamp} -->\nHourly gate speed\n\n{}",
                    report.markdown()
                ),
                writer: None,
                prepared: false,
                scan: None,
            };
            save_post(bus, lock, &key, rev, &queued).await?;
        }
        lock.confirm("advancing the gate-speed cursor").await?;
        revision = bus.state_replace(CURSOR_KEY, &stamp, revision).await?;
        through = hour;
    }
    if through < end {
        return Err(invalid("gate speed has more UTC hours to recover"));
    }
    Ok(())
}

fn pending_hours(
    through: DateTime<Utc>,
    end: DateTime<Utc>,
) -> impl Iterator<Item = DateTime<Utc>> {
    (1..=24)
        .filter_map(move |n| through.checked_add_signed(TimeDelta::hours(n)))
        .take_while(move |hour| *hour <= end)
}

#[derive(Deserialize, Serialize)]
struct ReportPost {
    body: String,
    /// The credential for this attempt, retained across a rotation.
    writer: Option<String>,
    /// Preparation can be replayed. Once dispatched, the write can still commit even
    /// if its reply was lost. Older records with a writer are in that latter state.
    #[serde(default)]
    prepared: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scan: Option<CommentScan>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
struct CommentScan {
    since: DateTime<Utc>,
    page: NonZeroU32,
    #[serde(default)]
    tail_reads: u8,
}

impl CommentScan {
    fn begin(started_at: i64) -> Result<Self> {
        let since = DateTime::from_timestamp(started_at.saturating_sub(300), 0)
            .ok_or_else(|| invalid("invalid gate-speed report dispatch time"))?;
        Ok(Self {
            since,
            page: NonZeroU32::MIN,
            tail_reads: 0,
        })
    }

    fn after_page(mut self, page: &IssueCommentPage) -> Result<Self> {
        if page.has_more {
            self.page = self
                .page
                .checked_add(1)
                .ok_or_else(|| invalid("gate-speed comment page number overflow"))?;
            self.tail_reads = 0;
        } else if page.comments.is_empty() && self.page.get() > 1 {
            // Deletions or an exactly full last page can leave this page empty.
            self.page = NonZeroU32::new(self.page.get() - 1).expect("page above one");
            self.tail_reads = 0;
        } else {
            // Follow the tail for late commits, and occasionally revisit earlier pages
            // in case a deletion or edit shifted comments behind the page cursor.
            self.tail_reads = self.tail_reads.saturating_add(1);
            if self.tail_reads >= 24 {
                self.page = NonZeroU32::MIN;
                self.tail_reads = 0;
            }
        }
        Ok(self)
    }
}

impl ReportPost {
    fn action(&self, comments: &[Comment], current_writer: &str) -> PostAction {
        let writer = self.writer.as_deref().unwrap_or(current_writer);
        if comments.iter().any(|comment| {
            comment.body.lines().next() == self.body.lines().next()
                && crate::bot::is_note_author(&comment.author, &[writer.to_owned()])
        }) {
            PostAction::Recorded
        } else if self.needs_reconciliation() {
            PostAction::Reconcile
        } else {
            PostAction::Post
        }
    }

    fn needs_reconciliation(&self) -> bool {
        self.writer.is_some() && !self.prepared
    }

    fn observe_refusal(&mut self, result: &Result<CommentOutcome>) -> bool {
        if matches!(
            result,
            Ok(CommentOutcome::Declined) | Err(crate::Error::RateLimited(_))
        ) {
            self.prepared = true;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PostAction {
    Recorded,
    Reconcile,
    Post,
}

async fn save_post(
    bus: &Bus,
    lock: &LandLock,
    key: &str,
    revision: u64,
    post: &ReportPost,
) -> Result<u64> {
    let value = serde_json::to_string(post).expect("gate-speed report encodes");
    lock.confirm("saving the gate-speed report intent").await?;
    Ok(bus.state_replace(key, &value, revision).await?)
}

async fn post_reports(bus: &Bus, settings: &Settings, lock: &LandLock) -> Result<()> {
    let Some(cursor) = bus.state_get(CURSOR_KEY).await? else {
        return Ok(());
    };
    let keys: Vec<_> = bus
        .state_keys(REPORT_PREFIX)
        .await?
        .into_iter()
        .filter(|key| {
            key.strip_prefix(REPORT_PREFIX)
                .is_some_and(|stamp| stamp <= cursor.value.as_str())
        })
        .collect();
    if keys.is_empty() {
        return Ok(());
    }
    let gh = GhCli::for_repo(settings, REPO, GhLaunch::Unattended)?;
    let forge = forge::for_repo(&gh, settings, REPO)?;
    let guard = Guard::new(Some(bus), Some(lock));
    guard.check("reading the gate-speed comment writer").await?;
    let writer = forge.comment_writer().await?;
    let mut posted = 0;
    let mut more_to_scan = false;
    for key in keys {
        let Some(entry) = bus.state_get(&key).await? else {
            continue;
        };
        let mut post: ReportPost = serde_json::from_str(&entry.value)
            .map_err(|_| invalid("invalid gate-speed report intent"))?;
        let action = if post.needs_reconciliation() {
            match reconcile_page(&forge, bus, lock, &key, &entry, &mut post).await {
                Ok(ScanResult::Recorded) => PostAction::Recorded,
                Ok(ScanResult::Unresolved { more, .. }) => {
                    more_to_scan |= more;
                    PostAction::Reconcile
                }
                Err(e) => {
                    tracing::warn!(key, "reading gate-speed report reconciliation: {e}");
                    continue;
                }
            }
        } else {
            PostAction::Post
        };
        match action {
            PostAction::Recorded => {}
            PostAction::Reconcile => {
                // An absent comment does not settle an ambiguous write. Keep looking on each
                // round and let newer hours proceed. Only a definite refusal permits a replay.
                tracing::warn!(key, "gate-speed report awaiting ambiguous forge commit");
                continue;
            }
            PostAction::Post => {
                if posted == 24 {
                    continue;
                }
                posted += 1;
                post.writer = Some(writer.clone());
                post.prepared = true;
                post.scan = None;
                let prepared = save_post(bus, lock, &key, entry.revision, &post).await?;
                guard.check("posting gate-speed report").await?;
                post.prepared = false;
                let revision = save_post(bus, lock, &key, prepared, &post).await?;
                let result = forge
                    .post_comment_unless_declined(REPO, ISSUE, &post.body)
                    .await;
                if post.observe_refusal(&result) {
                    save_post(bus, lock, &key, revision, &post).await?;
                    return result.and(Err(invalid("forge declined the gate-speed report")));
                }
                match result {
                    Ok(CommentOutcome::Posted(_)) => {}
                    Ok(CommentOutcome::Declined) => unreachable!("a definite refusal was saved"),
                    Err(e) => {
                        tracing::warn!(key, "gate-speed report write outcome unknown: {e}");
                        continue;
                    }
                }
            }
        }
        lock.confirm("retiring a posted gate-speed report").await?;
        bus.state_del(&key).await?;
    }
    if more_to_scan {
        Err(invalid("gate speed has more comment pages to reconcile"))
    } else {
        Ok(())
    }
}

enum ScanResult {
    Recorded,
    Unresolved { more: bool, revision: u64 },
}

async fn reconcile_page<G: crate::exec::Gh>(
    forge: &forge::Adapter<'_, G>,
    bus: &Bus,
    lock: &LandLock,
    key: &str,
    entry: &hgl_ai_bus::StateEntry,
    post: &mut ReportPost,
) -> Result<ScanResult> {
    let scan = post
        .scan
        .map_or_else(|| CommentScan::begin(entry.created), Ok)?;
    Guard::new(Some(bus), Some(lock))
        .check("reconciling a gate-speed report")
        .await?;
    let page = forge
        .issue_comment_page_since(REPO, ISSUE, scan.since, scan.page)
        .await?;
    let writer = post
        .writer
        .as_deref()
        .ok_or_else(|| invalid("gate-speed attempt has no writer"))?;
    if post.action(&page.comments, writer) == PostAction::Recorded {
        return Ok(ScanResult::Recorded);
    }
    post.scan = Some(scan.after_page(&page)?);
    let revision = save_post(bus, lock, key, entry.revision, post).await?;
    Ok(ScanResult::Unresolved {
        more: page.has_more,
        revision,
    })
}

/// Retry an indeterminate dispatch after the operator has independently established
/// that its original sender stopped and that the request did not reach the forge.
pub async fn retry_confirmed_unsent(bus: &Bus, settings: &Settings, end: &str) -> Result<()> {
    let end = hgl_ai_proto::parse_stamp(end)
        .filter(|at| at.timestamp().rem_euclid(HOUR as i64) == 0)
        .ok_or_else(|| invalid("gate-speed retry needs a UTC hour end (YYYYMMDDTHH0000Z)"))?;
    let key = format!("{REPORT_PREFIX}{}", utc_stamp(end));
    let lock =
        LandLock::acquire_named(bus, "lock.gate-speed", &settings.host, Duration::ZERO).await?;
    let result = async {
        let mut entry = bus
            .state_get(&key)
            .await?
            .ok_or_else(|| invalid("no outstanding gate-speed report for that hour"))?;
        let mut post: ReportPost = serde_json::from_str(&entry.value)
            .map_err(|_| invalid("invalid gate-speed report intent"))?;
        if !post.needs_reconciliation() {
            return Err(invalid(
                "the outstanding gate-speed report is already retryable",
            ));
        }
        let gh = GhCli::for_repo(settings, REPO, GhLaunch::Unattended)?;
        let forge = forge::for_repo(&gh, settings, REPO)?;
        loop {
            match reconcile_page(&forge, bus, &lock, &key, &entry, &mut post).await? {
                ScanResult::Recorded => {
                    lock.confirm("retiring the recorded gate-speed report")
                        .await?;
                    bus.state_del(&key).await?;
                    return Ok(());
                }
                ScanResult::Unresolved {
                    more: true,
                    revision,
                } => entry.revision = revision,
                ScanResult::Unresolved {
                    more: false,
                    revision,
                } => {
                    post.prepared = true;
                    post.scan = None;
                    save_post(bus, &lock, &key, revision, &post).await?;
                    return Ok(());
                }
            }
        }
    }
    .await;
    lock.release().await;
    result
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

async fn reserve_page(bus: &Bus, lock: &LandLock, end: DateTime<Utc>, repo: &str) -> Result<()> {
    let (entry, revision) = bus.state_last(PAGE_KEY).await?;
    if entry.is_none() {
        let page = Page {
            end,
            repo: repo.to_owned(),
            sent: false,
        };
        lock.confirm("reserving the first qualifying gate-speed hour")
            .await?;
        page.save(bus, revision).await?;
    }
    Ok(())
}

async fn publish_page(bus: &Bus, settings: &Settings, lock: &LandLock) -> Result<()> {
    let Some(entry) = bus.state_get(PAGE_KEY).await? else {
        return Ok(());
    };
    let mut page = serde_json::from_str::<Page>(&entry.value)
        .map_err(|_| invalid("invalid gate-speed page record"))?;
    if page.sent {
        return Ok(());
    }
    check_repo(&page.repo).map_err(|_| invalid("invalid repository in gate-speed page record"))?;

    let stamp = utc_stamp(page.end);
    // The protected subject has only this one page. The CAS is also the fence if
    // the original publish is still in flight when the next coordinator recovers.
    let previous = bus.owner_event_last(GATE_SPEED_PAGE).await?;
    if let Some(message) = previous {
        let alert = serde_json::from_slice::<GateSpeedAlert>(&message.payload)
            .map_err(|_| invalid("invalid protected gate-speed page"))?;
        if alert.status.v != EVENT_VERSION || alert.gate_speed_lift != stamp {
            return Err(invalid(
                "protected gate-speed page differs from its reservation",
            ));
        }
    } else {
        let payload = serde_json::to_vec(&GateSpeedAlert {
            status: Status {
                v: EVENT_VERSION,
                sender: settings.coord_seat.clone(),
                at: stamp.clone(),
                body: format!("Freeze-lift test passed for {} on Linux and macOS for the hour ending {stamp}. See {REPO}#{ISSUE}.", page.repo),
                review_checkpoint: None,
            },
            gate_speed_lift: stamp.clone(),
        }).expect("gate-speed page encodes");
        lock.confirm("publishing the gate-speed page").await?;
        bus.publish_event_after_with_id(
            GATE_SPEED_PAGE,
            &payload,
            0,
            Some(&format!("gate-speed-lift-{stamp}")),
        )
        .await?;
    }
    page.sent = true;
    lock.confirm("recording the gate-speed page publication")
        .await?;
    page.save(bus, entry.revision).await?;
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

    #[test]
    fn recovers_every_unevaluated_hour_through_the_new_tick() {
        let through = parse_stamp("20261215T080000Z").unwrap();
        let end = parse_stamp("20261215T110000Z").unwrap();
        let recovered: Vec<_> = pending_hours(through, end).map(utc_stamp).collect();
        assert_eq!(
            recovered,
            ["20261215T090000Z", "20261215T100000Z", "20261215T110000Z"]
        );
        assert_eq!(pending_hours(end, end).count(), 0);
    }

    #[test]
    fn a_lost_reply_waits_for_the_original_writer_even_after_rotation() {
        let marker = "<!-- gate-speed 20261215T080000Z -->";
        let mut post = ReportPost {
            body: format!("{marker}\nReport"),
            writer: None,
            prepared: false,
            scan: None,
        };
        let comment = |author: &str| Comment {
            author: author.into(),
            body: marker.into(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        assert_eq!(
            post.action(&[comment("unrelated")], "maker"),
            PostAction::Post
        );
        assert_eq!(
            post.action(&[comment("Maker[bot]")], "maker"),
            PostAction::Recorded
        );
        post.writer = Some("maker".into());
        post.prepared = true;
        let mut post: ReportPost =
            serde_json::from_str(&serde_json::to_string(&post).unwrap()).unwrap();
        assert_eq!(post.action(&[], "replacement"), PostAction::Post);
        post.prepared = false;
        assert_eq!(post.action(&[], "replacement"), PostAction::Reconcile);
        assert_eq!(
            post.action(&[comment("replacement")], "replacement"),
            PostAction::Reconcile
        );
        assert_eq!(
            post.action(&[comment("Maker[bot]")], "replacement"),
            PostAction::Recorded
        );
        assert!(post.observe_refusal(&Err(crate::Error::RateLimited("comment".into()))));
        assert_eq!(post.action(&[], "replacement"), PostAction::Post);
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn gate_speed_resumes_a_comment_scan_and_accepts_a_marker_before_the_tail() {
        use std::sync::Arc;

        use crate::exec::fake::FakeGh;
        use crate::forge::forgejo::ForgejoForge;
        use crate::forge::http::scripted::Scripted;

        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let lock = LandLock::acquire_named(&bus, "lock.gate-speed", "test", Duration::ZERO)
            .await
            .unwrap();
        let marker = "<!-- gate-speed 20261215T080000Z -->";
        let key = format!("{REPORT_PREFIX}20261215T080000Z");
        let pending = ReportPost {
            body: format!("{marker}\nReport"),
            writer: Some("maker".into()),
            prepared: false,
            scan: None,
        };
        save_post(&bus, &lock, &key, 0, &pending).await.unwrap();
        let entry = bus.state_get(&key).await.unwrap().unwrap();
        let since = CommentScan::begin(entry.created)
            .unwrap()
            .since
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let api = crate::testutil::FORGEJO_API;
        let d = tempfile::tempdir().unwrap();
        let mut settings = crate::testutil::settings();
        crate::testutil::on_forgejo(&mut settings, REPO, d.path());
        let full = settings.full(REPO);
        let path = |page| {
            format!("repos/{full}/issues/{ISSUE}/comments?limit=20&since={since}&page={page}")
        };
        let marker_body =
            serde_json::json!([{ "body": marker, "user": { "login": "Maker[bot]" } }]).to_string();
        let script = Arc::new(
            Scripted::new(api)
                .page(
                    &path(1),
                    r#"[{"body":"unrelated","user":{"login":"another"}}]"#,
                    250_000,
                    Some(&format!("{api}/{}", path(2))),
                )
                .page(
                    &path(2),
                    &marker_body,
                    250_000,
                    Some(&format!("{api}/{}", path(3))),
                )
                .status(&path(3), 500),
        );
        let forge: forge::Adapter<'_, FakeGh> = forge::Adapter::Forgejo(
            ForgejoForge::with_transport(
                script.clone(),
                settings.resolved_repo(REPO),
                settings.role_credential_for(REPO),
            )
            .unwrap(),
        );
        let mut post = pending;
        assert!(matches!(
            reconcile_page(&forge, &bus, &lock, &key, &entry, &mut post)
                .await
                .unwrap(),
            ScanResult::Unresolved { more: true, .. }
        ));
        let saved = bus.state_get(&key).await.unwrap().unwrap();
        let mut recovered: ReportPost = serde_json::from_str(&saved.value).unwrap();
        assert_eq!(recovered.scan.unwrap().page.get(), 2);
        assert!(matches!(
            reconcile_page(&forge, &bus, &lock, &key, &saved, &mut recovered)
                .await
                .unwrap(),
            ScanResult::Recorded
        ));
        assert_eq!(script.calls(), [path(1), path(2)]);
        lock.release().await;
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn live_gate_speed_recovers_the_outbox_and_replays_the_page_once() {
        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let settings = crate::testutil::settings();
        let through = "20261215T080000Z";
        let later = "20261215T100000Z";
        let end = parse_stamp(later).unwrap();
        let lock = LandLock::acquire_named(&bus, "lock.gate-speed", "test", Duration::ZERO)
            .await
            .unwrap();
        bus.state_put(CURSOR_KEY, through).await.unwrap();
        for _ in 0..2 {
            evaluate(&bus, &settings, end, end, &lock).await.unwrap();
        }
        assert_eq!(
            bus.state_get(CURSOR_KEY).await.unwrap().unwrap().value,
            later
        );
        assert_eq!(bus.state_keys(REPORT_PREFIX).await.unwrap().len(), 2);

        reserve_page(&bus, &lock, end, &settings.release.repo)
            .await
            .unwrap();
        publish_page(&bus, &settings, &lock).await.unwrap();
        let first = bus
            .owner_event_last(GATE_SPEED_PAGE)
            .await
            .unwrap()
            .unwrap();
        // The ordinary durable can move past the page while the pre-upgrade console is
        // running. Reopen the dedicated consumer only after the ordinary event is acked.
        let ordinary_subject = hgl_ai_owner::event::status_subject();
        let mut old_console = bus
            .owner_feed(
                hgl_ai_owner::FEED,
                vec!["hgl.console.>".into(), "hgl.owner.>".into()],
            )
            .await
            .unwrap();
        let later_status = bus
            .publish_event(&ordinary_subject, b"{}", "after-protected-page")
            .await
            .unwrap();
        let ordinary = old_console
            .next(Duration::from_secs(30))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ordinary.seq, later_status.seq);
        ordinary.ack().await.unwrap();
        drop(old_console);
        let mut upgraded_console = bus.gate_speed_feed().await.unwrap();
        let delivered = upgraded_console
            .next(Duration::from_secs(30))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivered.seq, first.seq);
        delivered.ack().await.unwrap();
        let pending = Page {
            end,
            repo: settings.release.repo.clone(),
            sent: false,
        };
        bus.state_put(PAGE_KEY, &serde_json::to_string(&pending).unwrap())
            .await
            .unwrap();
        publish_page(&bus, &settings, &lock).await.unwrap();
        assert_eq!(
            bus.owner_event_last(GATE_SPEED_PAGE)
                .await
                .unwrap()
                .unwrap()
                .seq,
            first.seq
        );
        assert_eq!(
            bus.owner_event_last(&ordinary_subject)
                .await
                .unwrap()
                .unwrap()
                .seq,
            later_status.seq
        );
        lock.release().await;
    }
}
