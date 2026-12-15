//! The controller's hourly gate-speed report, run by the coordinator.

use std::time::Duration;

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
use crate::forge::{self, Comment, CommentPosition, CommentProgress, CommentRead, ForgeWrite};
use crate::guard::Guard;
use crate::lock::LandLock;
use crate::tier::LANDING_REPO as REPO;
use crate::{Result, Settings, invalid};

const ISSUE: u64 = 1794;
const PAGE_KEY: &str = "coord.gate-speed.lift";
const CURSOR_KEY: &str = "coord.gate-speed.through";
const REPORT_PREFIX: &str = "coord.gate-speed.report.";
const HOUR: u64 = 3600;
const MAX_RESEND_READS: usize = 8;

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
    let console = bus
        .state_get(GATE_SPEED_CONSOLE)
        .await?
        .filter(|entry| (0..=180).contains(&now.timestamp().saturating_sub(entry.created)));
    match console.as_ref().map(|entry| entry.value.as_str()) {
        Some("ready") => {}
        Some(hgl_ai_proto::GATE_SPEED_NO_CHANNEL) => {
            tracing::warn!("gate-speed pages await console notification configuration");
        }
        _ => return Err(invalid("gate speed awaits the upgraded console owner feed")),
    }
    // Neither a forge hold nor a lost POST blocks evaluation or the page.
    let evaluated = evaluate(bus, settings, end, now, lock).await;
    let page = publish_page(bus, settings, lock).await;
    let reports = post_reports(bus, settings, lock, now).await;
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
    #[serde(default)]
    position: Option<CommentPosition>,
    #[serde(default)]
    tail_reads: u8,
}

impl CommentScan {
    fn begin(started_at: i64) -> Result<Self> {
        let since = DateTime::from_timestamp(started_at.saturating_sub(300), 0)
            .ok_or_else(|| invalid("invalid gate-speed report dispatch time"))?;
        Ok(Self {
            since,
            position: None,
            tail_reads: 0,
        })
    }

    fn restart(self) -> Self {
        Self {
            position: None,
            tail_reads: 0,
            ..self
        }
    }

    fn after_read(mut self, progress: &CommentProgress) -> Self {
        if let CommentProgress::More(position) = progress {
            self.position = Some(*position);
            self.tail_reads = 0;
        } else {
            // Stay on the actual tail, including an empty page after a full page.
            // Revisit earlier pages periodically in case edits changed the offsets.
            self.tail_reads = self.tail_reads.saturating_add(1);
            if self.tail_reads >= 24 {
                return self.restart();
            }
        }
        self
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

async fn post_reports(
    bus: &Bus,
    settings: &Settings,
    lock: &LandLock,
    now: DateTime<Utc>,
) -> Result<()> {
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
    post_report_keys(&forge, bus, lock, keys, now).await
}

async fn post_report_keys<G: crate::exec::Gh>(
    forge: &forge::Adapter<'_, G>,
    bus: &Bus,
    lock: &LandLock,
    keys: Vec<String>,
    now: DateTime<Utc>,
) -> Result<()> {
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
            match reconcile_batch(forge, bus, lock, &key, &entry, &mut post, now).await {
                Ok(CommentCheck::Recorded) => PostAction::Recorded,
                Ok(CommentCheck::Unresolved(progress)) => {
                    more_to_scan |= matches!(progress, CommentProgress::More(_));
                    if matches!(progress, CommentProgress::Incomplete) {
                        tracing::warn!(key, "gate-speed comment read did not establish coverage");
                    }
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
                if !dispatch_report(forge, bus, lock, &key, entry.revision, &mut post).await? {
                    continue;
                }
            }
        }
        lock.confirm("retiring a posted gate-speed report").await?;
        bus.state_del(&key).await?;
    }
    if more_to_scan {
        Err(invalid("gate speed has more comment batches to reconcile"))
    } else {
        Ok(())
    }
}

/// Returns whether the caller can retire the report.
async fn dispatch_report<G: crate::exec::Gh>(
    forge: &forge::Adapter<'_, G>,
    bus: &Bus,
    lock: &LandLock,
    key: &str,
    revision: u64,
    post: &mut ReportPost,
) -> Result<bool> {
    post.prepared = true;
    post.scan = None;
    let prepared = save_post(bus, lock, key, revision, post).await?;
    let guard = Guard::new(Some(bus), Some(lock));
    guard
        .check("preparing to post the gate-speed report")
        .await?;
    post.prepared = false;
    let revision = save_post(bus, lock, key, prepared, post).await?;
    // A hold may arrive while the dispatch intent is being persisted.
    if let Err(e) = guard.check("posting gate-speed report").await {
        post.prepared = true;
        save_post(bus, lock, key, revision, post).await?;
        return Err(e);
    }
    let result = forge
        .post_comment_unless_declined(REPO, ISSUE, &post.body)
        .await;
    if post.observe_refusal(&result) {
        save_post(bus, lock, key, revision, post).await?;
        return result.and(Err(invalid("forge declined the gate-speed report")));
    }
    match result {
        Ok(CommentOutcome::Posted(_)) => Ok(true),
        Ok(CommentOutcome::Declined) => unreachable!("a definite refusal was saved"),
        Err(e) => {
            tracing::warn!(key, "gate-speed report write outcome unknown: {e}");
            Ok(false)
        }
    }
}

enum CommentCheck {
    Recorded,
    Unresolved(CommentProgress),
}

async fn check_comments<G: crate::exec::Gh>(
    forge: &forge::Adapter<'_, G>,
    guard: &Guard<'_>,
    post: &ReportPost,
    scan: CommentScan,
    now: DateTime<Utc>,
    read: CommentRead,
) -> Result<CommentCheck> {
    guard.check("reconciling a gate-speed report").await?;
    let batch = forge
        .issue_comment_batch(REPO, ISSUE, scan.since, now, scan.position, read)
        .await?;
    let writer = post
        .writer
        .as_deref()
        .ok_or_else(|| invalid("gate-speed attempt has no writer"))?;
    if post.action(&batch.comments, writer) == PostAction::Recorded {
        Ok(CommentCheck::Recorded)
    } else {
        Ok(CommentCheck::Unresolved(batch.progress))
    }
}

async fn reconcile_batch<G: crate::exec::Gh>(
    forge: &forge::Adapter<'_, G>,
    bus: &Bus,
    lock: &LandLock,
    key: &str,
    entry: &hgl_ai_bus::StateEntry,
    post: &mut ReportPost,
    now: DateTime<Utc>,
) -> Result<CommentCheck> {
    let scan = post
        .scan
        .map_or_else(|| CommentScan::begin(entry.created), Ok)?;
    let check = check_comments(
        forge,
        &Guard::new(Some(bus), Some(lock)),
        post,
        scan,
        now,
        CommentRead::Reconcile,
    )
    .await?;
    if let CommentCheck::Unresolved(progress) = &check {
        post.scan = Some(scan.after_read(progress));
        save_post(bus, lock, key, entry.revision, post).await?;
    }
    Ok(check)
}

/// Retry an indeterminate dispatch after the operator has independently established
/// that its original sender stopped and that the request did not reach the forge.
pub async fn retry_confirmed_unsent(bus: &Bus, settings: &Settings, end: &str) -> Result<()> {
    let end = hgl_ai_proto::parse_stamp(end)
        .filter(|at| at.timestamp().rem_euclid(HOUR as i64) == 0)
        .ok_or_else(|| invalid("gate-speed retry needs a UTC hour end (YYYYMMDDTHH0000Z)"))?;
    let gh = GhCli::for_repo(settings, REPO, GhLaunch::Unattended)?;
    let forge = forge::for_repo(&gh, settings, REPO)?;
    retry_report(bus, &forge, &settings.host, end, Utc::now()).await
}

async fn retry_report<G: crate::exec::Gh>(
    bus: &Bus,
    forge: &forge::Adapter<'_, G>,
    host: &str,
    end: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<()> {
    let key = format!("{REPORT_PREFIX}{}", utc_stamp(end));
    let entry = bus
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
    // Recheck from the original attempt even if the background scan is near its tail.
    // Keep the lease available to ticks during these reads.
    let mut scan = post.scan.map_or_else(
        || CommentScan::begin(entry.created),
        |scan| Ok(scan.restart()),
    )?;
    let guard = Guard::new(Some(bus), None);
    let mut outcome = None;
    for _ in 0..MAX_RESEND_READS {
        match check_comments(forge, &guard, &post, scan, now, CommentRead::VerifyResend).await? {
            CommentCheck::Recorded => outcome = Some(true),
            CommentCheck::Unresolved(CommentProgress::End) => outcome = Some(false),
            CommentCheck::Unresolved(CommentProgress::More(position)) => {
                scan.position = Some(position);
                continue;
            }
            CommentCheck::Unresolved(CommentProgress::Incomplete) => break,
        }
        break;
    }
    let recorded = outcome
        .ok_or_else(|| invalid("gate-speed comment check incomplete; report is still pending"))?;
    let lock = LandLock::acquire_named(bus, "lock.gate-speed", host, Duration::ZERO).await?;
    let result = async {
        if bus.state_get(&key).await?.map(|current| current.revision) != Some(entry.revision) {
            return Err(invalid("gate-speed report changed during verification"));
        }
        if recorded {
            lock.confirm("retiring the recorded gate-speed report")
                .await?;
            bus.state_del(&key).await?;
        } else {
            post.prepared = true;
            post.scan = None;
            save_post(bus, &lock, &key, entry.revision, &post).await?;
        }
        Ok(())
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
        // Message IDs are deduplicated across the stream, including ordinary subjects.
        bus.publish_event_after(GATE_SPEED_PAGE, &payload, 0)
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
    fn test_report() -> (DateTime<Utc>, String, ReportPost) {
        let end = parse_stamp("20261215T080000Z").unwrap();
        let stamp = utc_stamp(end);
        let pending = ReportPost {
            body: format!("<!-- gate-speed {stamp} -->\nReport"),
            writer: Some("maker".into()),
            prepared: false,
            scan: Some(CommentScan::begin(end.timestamp()).unwrap()),
        };
        (end, format!("{REPORT_PREFIX}{stamp}"), pending)
    }

    #[cfg(feature = "integration-tests")]
    fn test_comment(id: u64, at: DateTime<Utc>, body: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "body": body, "user": { "login": "Maker[bot]" }, "updated_at": at
        })
    }

    #[cfg(feature = "integration-tests")]
    fn window_path(full: &str, from: DateTime<Utc>) -> String {
        let stamp = |at: DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        format!(
            "repos/{full}/issues/{ISSUE}/comments?since={}&before={}",
            stamp(from),
            stamp(from + TimeDelta::days(1)),
        )
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn a_hold_during_the_dispatch_save_leaves_the_report_retryable() {
        use std::sync::Arc;

        use crate::exec::fake::FakeGh;
        use crate::forge::forgejo::ForgejoForge;
        use crate::forge::http::{Method, Reply, scripted::Scripted};
        use crate::guard::KEY_HOLD;

        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let lock = LandLock::acquire_named(&bus, "lock.gate-speed", "test", Duration::ZERO)
            .await
            .unwrap();
        let (end, key, mut post) = test_report();
        post.writer = None;
        let revision = save_post(&bus, &lock, &key, 0, &post).await.unwrap();
        let d = tempfile::tempdir().unwrap();
        let mut settings = crate::testutil::settings();
        crate::testutil::on_forgejo(&mut settings, REPO, d.path());
        let script = Arc::new(Scripted::handler(crate::testutil::FORGEJO_API, |req| {
            assert_eq!(req.method, Method::Post);
            Ok(Reply::new(201, "{}"))
        }));
        let forge: forge::Adapter<'_, FakeGh> = forge::Adapter::Forgejo(
            ForgejoForge::with_transport(
                script.clone(),
                settings.resolved_repo(REPO),
                settings.role_credential_for(REPO),
            )
            .unwrap(),
        );
        post.writer = Some("maker".into());
        let pause = bus.pause_write_fixture(&key, 1);
        let result = {
            let dispatch = dispatch_report(&forge, &bus, &lock, &key, revision, &mut post);
            tokio::pin!(dispatch);
            tokio::select! {
                _ = pause.wait() => {}
                _ = &mut dispatch => panic!("dispatch missed the write barrier"),
            }
            bus.state_put(KEY_HOLD, "operator hold").await.unwrap();
            let (_, result) = tokio::join!(pause.wait(), dispatch);
            result
        };
        assert!(matches!(result, Err(crate::Error::Held { .. })));
        assert!(script.seen().is_empty());
        let saved = bus.state_get(&key).await.unwrap().unwrap();
        let mut recovered: ReportPost = serde_json::from_str(&saved.value).unwrap();
        assert!(recovered.prepared);
        assert!(recovered.scan.is_none());
        assert!(matches!(
            check_comments(
                &forge,
                &Guard::new(Some(&bus), Some(&lock)),
                &recovered,
                CommentScan::begin(saved.created).unwrap(),
                end,
                CommentRead::Reconcile,
            )
            .await,
            Err(crate::Error::Held { .. })
        ));
        assert!(script.seen().is_empty());
        bus.state_del(KEY_HOLD).await.unwrap();
        assert!(
            dispatch_report(&forge, &bus, &lock, &key, saved.revision, &mut recovered)
                .await
                .unwrap()
        );
        assert_eq!(script.seen().len(), 1);
        lock.release().await;
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn github_report_retries_only_after_a_confirmed_http_refusal() {
        use crate::exec::fake::FakeGh;
        use crate::forge::github::GithubForge;

        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let lock = LandLock::acquire_named(&bus, "lock.gate-speed", "test", Duration::ZERO)
            .await
            .unwrap();
        let (end, key, mut post) = test_report();
        post.writer = None;
        post.scan = None;
        for (status, headers, message, rate_limited) in [
            (401, "", "refused", false),
            (403, "", "refused", false),
            (
                403,
                "X-RateLimit-Remaining: 0\n",
                "API rate limit exceeded",
                true,
            ),
            (403, "Retry-After: 60\n", "Forbidden", true),
            (403, "", "You have exceeded a secondary rate limit", true),
            (429, "", "refused", true),
            (503, "", "upstream HTTP 404: API rate limit exceeded", false),
        ] {
            let revision = bus.state_last(&key).await.unwrap().1;
            save_post(&bus, &lock, &key, revision, &post).await.unwrap();
            let gh = FakeGh::default()
                .once("user", r#"{"login":"maker"}"#)
                .on("user", r#"{"login":"replacement"}"#)
                .fail_included_once("-X POST", status, headers, message)
                .on("-X POST", "HTTP/2 201\n\n{}")
                .on("per_page=", "[]");
            let forge = forge::Adapter::Github(GithubForge::new(&gh, "example"));
            let first = post_report_keys(&forge, &bus, &lock, vec![key.clone()], end).await;
            assert_eq!(first.is_ok(), status == 503, "{status}: {first:?}");
            assert_eq!(
                matches!(first, Err(crate::Error::RateLimited(_))),
                rate_limited,
                "{status}: {first:?}"
            );
            let entry = bus.state_get(&key).await.unwrap().unwrap();
            let saved: ReportPost = serde_json::from_str(&entry.value).unwrap();
            assert_eq!(saved.writer.as_deref(), Some("maker"));
            assert_eq!(saved.prepared, status != 503, "{status}");

            post_report_keys(&forge, &bus, &lock, vec![key.clone()], end)
                .await
                .unwrap();
            let pending = bus.state_get(&key).await.unwrap();
            let calls = gh.calls();
            if status == 503 {
                let saved: ReportPost = serde_json::from_str(&pending.unwrap().value).unwrap();
                assert!(saved.needs_reconciliation());
                assert_eq!(saved.writer.as_deref(), Some("maker"));
                assert!(calls.iter().any(|call| call.contains("per_page=")));
                assert_eq!(gh.sent_bodies("-X POST"), [post.body.clone()]);
            } else {
                assert!(pending.is_none(), "{status}");
                assert_eq!(calls.len(), 4);
                assert_eq!(
                    gh.sent_bodies("-X POST"),
                    [post.body.clone(), post.body.clone()]
                );
            }
        }
        lock.release().await;
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn forgejo_comment_windows_resume_and_settle_a_marker_before_the_tail() {
        use crate::exec::fake::FakeGh;
        use crate::forge::forgejo::ForgejoForge;
        use crate::forge::http::scripted::Scripted;
        use std::sync::Arc;

        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let lock = LandLock::acquire_named(&bus, "lock.gate-speed", "test", Duration::ZERO)
            .await
            .unwrap();
        let (end, key, mut post) = test_report();
        save_post(&bus, &lock, &key, 0, &post).await.unwrap();
        let entry = bus.state_get(&key).await.unwrap().unwrap();
        let from = post.scan.unwrap().since;
        let next = from + TimeDelta::days(1) - TimeDelta::seconds(1);
        let now = end + TimeDelta::days(3);
        let d = tempfile::tempdir().unwrap();
        let mut settings = crate::testutil::settings();
        crate::testutil::on_forgejo(&mut settings, REPO, d.path());
        let full = settings.full(REPO);
        let first = window_path(&full, from);
        let second = window_path(&full, next);
        let third = window_path(&full, next + TimeDelta::days(1) - TimeDelta::seconds(1));
        let comments = serde_json::Value::Array(
            (1..=30)
                .map(|id| test_comment(id, end, "unrelated"))
                .collect(),
        )
        .to_string();
        let marker =
            serde_json::json!([test_comment(31, next + TimeDelta::minutes(1), &post.body)]);
        let script = Arc::new(
            Scripted::new(crate::testutil::FORGEJO_API)
                // The deployed endpoint returns all 30 rows with no continuation link.
                .page(&first, &comments, 30, None)
                // A replay of the first response cannot prove coverage of this window.
                .page(&second, &comments, 30, None)
                .page(&second, &marker.to_string(), 1, None)
                .status(&third, 500),
        );
        let forge: forge::Adapter<'_, FakeGh> = forge::Adapter::Forgejo(
            ForgejoForge::with_transport(
                script.clone(),
                settings.resolved_repo(REPO),
                settings.role_credential_for(REPO),
            )
            .unwrap(),
        );
        assert!(matches!(
            reconcile_batch(&forge, &bus, &lock, &key, &entry, &mut post, now).await.unwrap(),
            CommentCheck::Unresolved(CommentProgress::More(CommentPosition::Since(at))) if at == next
        ));
        let saved = bus.state_get(&key).await.unwrap().unwrap();
        let mut recovered: ReportPost = serde_json::from_str(&saved.value).unwrap();
        assert_eq!(
            recovered.scan.unwrap().position,
            Some(CommentPosition::Since(next))
        );
        assert!(matches!(
            reconcile_batch(&forge, &bus, &lock, &key, &saved, &mut recovered, now)
                .await
                .unwrap(),
            CommentCheck::Unresolved(CommentProgress::Incomplete)
        ));
        let saved = bus.state_get(&key).await.unwrap().unwrap();
        assert!(matches!(
            reconcile_batch(&forge, &bus, &lock, &key, &saved, &mut recovered, now)
                .await
                .unwrap(),
            CommentCheck::Recorded
        ));
        assert_eq!(script.calls(), [first, second.clone(), second]);
        lock.release().await;
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn offset_comment_scan_revisits_a_marker_shifted_by_deletion() {
        use crate::exec::fake::FakeGh;
        use crate::forge::github::GithubForge;

        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let lock = LandLock::acquire_named(&bus, "lock.gate-speed", "test", Duration::ZERO)
            .await
            .unwrap();
        let (end, key, mut post) = test_report();
        save_post(&bus, &lock, &key, 0, &post).await.unwrap();
        let comments = serde_json::Value::Array(
            (1..=20)
                .map(|id| test_comment(id, end, "unrelated"))
                .collect(),
        )
        .to_string();
        let moved = serde_json::json!([test_comment(21, end, &post.body)]).to_string();
        let gh = FakeGh::default()
            .once("&page=1", &comments)
            .on("&page=1", &moved)
            .once("&page=2", &comments) // Offset ignored once.
            .on("&page=2", "[]");
        let forge = forge::Adapter::Github(GithubForge::new(&gh, "example"));
        for read in 0..25 {
            let entry = bus.state_get(&key).await.unwrap().unwrap();
            let check = reconcile_batch(&forge, &bus, &lock, &key, &entry, &mut post, end)
                .await
                .unwrap();
            match read {
                0 => assert!(matches!(
                    check,
                    CommentCheck::Unresolved(CommentProgress::More(_))
                )),
                1 => assert!(matches!(
                    check,
                    CommentCheck::Unresolved(CommentProgress::Incomplete)
                )),
                _ => assert!(matches!(
                    check,
                    CommentCheck::Unresolved(CommentProgress::End)
                )),
            }
        }
        assert_eq!(post.scan.unwrap().position, None);
        let entry = bus.state_get(&key).await.unwrap().unwrap();
        assert!(matches!(
            reconcile_batch(&forge, &bus, &lock, &key, &entry, &mut post, end)
                .await
                .unwrap(),
            CommentCheck::Recorded
        ));
        // Leave an offset as if the operator ran before the background rewind.
        post.scan.as_mut().unwrap().position = Some(CommentPosition::Offset {
            page: std::num::NonZeroU32::new(2).unwrap(),
            after_id: 20,
            min_count: 0,
        });
        save_post(&bus, &lock, &key, entry.revision, &post)
            .await
            .unwrap();
        lock.release().await;
        retry_report(&bus, &forge, "test", end, end).await.unwrap();
        assert!(bus.state_get(&key).await.unwrap().is_none());
        let calls = gh.calls();
        assert_eq!(calls.len(), 27);
        assert!(calls[1..25].iter().all(|call| call.contains("&page=2")));
        assert!(calls[25..].iter().all(|call| call.contains("&page=1")));
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn deletion_between_offset_reads_keeps_the_resend_pending() {
        use crate::exec::fake::FakeGh;
        use crate::forge::github::GithubForge;

        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let lock = LandLock::acquire_named(&bus, "lock.gate-speed", "test", Duration::ZERO)
            .await
            .unwrap();
        let (end, key, post) = test_report();
        let revision = save_post(&bus, &lock, &key, 0, &post).await.unwrap();
        lock.release().await;

        let first: Vec<_> = (1..=100)
            .map(|id| test_comment(id, end, "unrelated"))
            .collect();
        // Two deletions move the marker before even the overlapping second page.
        let mut shifted = first[2..].to_vec();
        shifted.push(test_comment(101, end, &post.body));
        shifted.push(test_comment(102, end, "unrelated"));
        let api = crate::exec::GITHUB_API_BASE;
        let url = format!("{api}/repos/example/{REPO}/issues/{ISSUE}/comments");
        let first = serde_json::to_string(&first).unwrap();
        let tail = serde_json::to_string(&shifted[99..]).unwrap();
        let shifted = serde_json::to_string(&shifted).unwrap();
        let gh = FakeGh::default()
            .once(
                "&page=1",
                &format!("HTTP/2 200\nLink: <{url}?per_page=100&page=2>; rel=\"next\"\n\n{first}"),
            )
            .on("&page=1", &format!("HTTP/2 200\n\n{shifted}"))
            .on(
                "&page=2",
                &format!("HTTP/2 200\nLink: <{url}?per_page=99&page=1>; rel=\"prev\"\n\n{tail}"),
            );
        let forge = forge::Adapter::Github(GithubForge::new(&gh, "example"));

        let error = retry_report(&bus, &forge, "operator", end, end)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("check incomplete"));
        let saved = bus.state_get(&key).await.unwrap().unwrap();
        assert_eq!(saved.revision, revision);
        let pending: ReportPost = serde_json::from_str(&saved.value).unwrap();
        assert_eq!(pending.action(&[], "maker"), PostAction::Reconcile);

        retry_report(&bus, &forge, "operator", end, end)
            .await
            .unwrap();
        assert!(bus.state_get(&key).await.unwrap().is_none());
        assert!(
            retry_report(&bus, &forge, "operator", end, end)
                .await
                .is_err()
        );
        assert!(gh.sent_bodies("POST").is_empty());
        let calls = gh.calls();
        assert_eq!(calls.len(), 3);
        assert!(calls[0].contains("&page=1"));
        assert!(calls[1].contains("per_page=99") && calls[1].contains("&page=2"));
        assert!(calls[2].contains("&page=1"));
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn github_resend_requires_verified_coverage_and_can_resend_after_twenty_comments() {
        use crate::exec::fake::FakeGh;
        use crate::forge::github::GithubForge;

        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let lock = LandLock::acquire_named(&bus, "lock.gate-speed", "test", Duration::ZERO)
            .await
            .unwrap();
        let (end, key, post) = test_report();
        let revision = save_post(&bus, &lock, &key, 0, &post).await.unwrap();
        lock.release().await;

        let comments: Vec<_> = (1..=21)
            .map(|id| test_comment(id, end, "unrelated"))
            .collect();
        let body = serde_json::to_string(&comments).unwrap();
        let gh = FakeGh::default()
            .once("per_page=100", &body)
            .on("per_page=100", &format!("HTTP/2 200\n\n{body}"))
            .on("POST", "{}");
        let forge = forge::Adapter::Github(GithubForge::new(&gh, "example"));

        let error = retry_report(&bus, &forge, "operator", end, end)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("check incomplete"));
        assert_eq!(
            bus.state_get(&key).await.unwrap().unwrap().revision,
            revision
        );
        assert!(gh.sent_bodies("POST").is_empty());

        retry_report(&bus, &forge, "operator", end, end)
            .await
            .unwrap();
        let saved = bus.state_get(&key).await.unwrap().unwrap();
        let mut prepared: ReportPost = serde_json::from_str(&saved.value).unwrap();
        assert!(prepared.prepared);
        assert!(prepared.scan.is_none());
        let lock = LandLock::acquire_named(&bus, "lock.gate-speed", "test", Duration::ZERO)
            .await
            .unwrap();
        assert!(
            dispatch_report(&forge, &bus, &lock, &key, saved.revision, &mut prepared)
                .await
                .unwrap()
        );
        assert_eq!(gh.sent_bodies("POST"), [post.body]);
        let calls = gh.calls();
        assert_eq!(calls.len(), 3);
        assert!(
            calls[..2]
                .iter()
                .all(|call| call.contains("per_page=100") && call.contains("--include"))
        );
        lock.release().await;
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn a_verified_101_comment_range_resends_once_across_recovery_calls() {
        use crate::exec::fake::FakeGh;
        use crate::forge::github::GithubForge;

        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let lock = LandLock::acquire_named(&bus, "lock.gate-speed", "test", Duration::ZERO)
            .await
            .unwrap();
        let (end, key, post) = test_report();
        let revision = save_post(&bus, &lock, &key, 0, &post).await.unwrap();
        lock.release().await;

        let comments: Vec<_> = (1..=101)
            .map(|id| test_comment(id, end, "unrelated"))
            .collect();
        let first = serde_json::to_string(&comments[..100]).unwrap();
        let tail = serde_json::to_string(&comments[99..]).unwrap();
        let api = crate::exec::GITHUB_API_BASE;
        let url = format!("{api}/repos/example/{REPO}/issues/{ISSUE}/comments");
        let gh = FakeGh::default()
            .on(
                "per_page=100",
                &format!("HTTP/2 200\nLink: <{url}?per_page=100&page=2>; rel=\"next\"\n\n{first}"),
            )
            .once("per_page=99", &tail)
            .on(
                "per_page=99",
                &format!(
                    "HTTP/2 200\nLink: <{url}?per_page=99&page=1>; rel=\"prev\", <{url}?per_page=99&page=2>; rel=\"last\"\n\n{tail}"
                ),
            )
            .on("user", r#"{"login":"maker"}"#)
            .on("POST", "{}");
        let forge = forge::Adapter::Github(GithubForge::new(&gh, "example"));
        let error = retry_report(&bus, &forge, "operator", end, end)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("check incomplete"));
        assert_eq!(
            bus.state_get(&key).await.unwrap().unwrap().revision,
            revision
        );

        retry_report(&bus, &forge, "operator", end, end)
            .await
            .unwrap();
        let entry = bus.state_get(&key).await.unwrap().unwrap();
        let prepared: ReportPost = serde_json::from_str(&entry.value).unwrap();
        assert!(prepared.prepared);
        assert!(
            retry_report(&bus, &forge, "operator", end, end)
                .await
                .is_err()
        );
        assert!(gh.sent_bodies("POST").is_empty());

        let lock = LandLock::acquire_named(&bus, "lock.gate-speed", "test", Duration::ZERO)
            .await
            .unwrap();
        post_report_keys(&forge, &bus, &lock, vec![key.clone()], end)
            .await
            .unwrap();
        lock.release().await;
        assert!(bus.state_get(&key).await.unwrap().is_none());
        assert!(
            retry_report(&bus, &forge, "operator", end, end)
                .await
                .is_err()
        );
        assert_eq!(gh.sent_bodies("POST"), [post.body]);
        let calls = gh.calls();
        assert_eq!(calls.len(), 6);
        let (reads, _) = calls[..4].as_chunks::<2>();
        for [first, next] in reads {
            assert!(first.contains("per_page=100") && first.contains("&page=1"));
            assert!(next.contains("per_page=99") && next.contains("&page=2"));
        }
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn incomplete_github_pagination_keeps_the_report_pending() {
        use crate::exec::fake::FakeGh;
        use crate::forge::github::GithubForge;

        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let lock = LandLock::acquire_named(&bus, "lock.gate-speed", "test", Duration::ZERO)
            .await
            .unwrap();
        let (end, key, post) = test_report();
        let revision = save_post(&bus, &lock, &key, 0, &post).await.unwrap();
        lock.release().await;

        let mut comments: Vec<_> = (1..=200)
            .map(|id| test_comment(id, end, "unrelated"))
            .collect();
        comments.push(test_comment(201, end, &post.body));
        let first = serde_json::to_string(&comments[..100]).unwrap();
        let second = serde_json::to_string(&comments[99..198]).unwrap();
        let last = serde_json::to_string(&comments[196..]).unwrap();
        let short_last = serde_json::to_string(&comments[196..200]).unwrap();
        let api = crate::exec::GITHUB_API_BASE;
        let url = format!("{api}/repos/example/{REPO}/issues/{ISSUE}/comments");
        let gh = FakeGh::default()
            .once(
                "per_page=100",
                &format!("HTTP/2 200\nLink: <{url}?page=2>; rel=\"next\", <{url}?page=3>; rel=\"last\"\n\n{first}"),
            )
            .once("per_page=100", &format!("HTTP/2 200\n\n{first}"))
            .on(
                "per_page=100",
                &format!("HTTP/2 200\nLink: <{url}?per_page=100&page=2>; rel=\"next\"\n\n{first}"),
            )
            .once("per_page=99", &format!(
                "HTTP/2 200\nLink: <{url}?page=1>; rel=\"prev\"\n\n{second}"
            ))
            .once("per_page=99", &format!("HTTP/2 200\n\n{second}"))
            .once("per_page=99", &format!("HTTP/2 200\n\n{second}"))
            .once(
                "per_page=99",
                &format!(
                    "HTTP/2 200\nLink: <{url}?per_page=99&page=1>; rel=\"prev\", <{url}?per_page=99&page=3>; rel=\"last\"\n\n{second}"
                ),
            )
            .on(
                "per_page=99",
                &format!("HTTP/2 200\nLink: <{url}?per_page=99&page=3>; rel=\"next\"\n\n{second}"),
            )
            .once("per_page=98", &format!(
                "HTTP/2 200\nLink: <{url}?page=2>; rel=\"prev\"\n\n{short_last}"
            ))
            .on(
                "per_page=98",
                &format!("HTTP/2 200\nLink: <{url}?per_page=98&page=2>; rel=\"prev\"\n\n{last}"),
            );
        let forge = forge::Adapter::Github(GithubForge::new(&gh, "example"));

        for calls in [3, 5, 7, 9] {
            let error = retry_report(&bus, &forge, "operator", end, end)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("check incomplete"));
            let saved = bus.state_get(&key).await.unwrap().unwrap();
            assert_eq!(saved.revision, revision);
            let pending: ReportPost = serde_json::from_str(&saved.value).unwrap();
            assert_eq!(pending.action(&[], "maker"), PostAction::Reconcile);
            assert_eq!(gh.calls().len(), calls);
        }

        retry_report(&bus, &forge, "operator", end, end)
            .await
            .unwrap();
        assert!(bus.state_get(&key).await.unwrap().is_none());
        assert!(
            retry_report(&bus, &forge, "operator", end, end)
                .await
                .is_err()
        );
        assert!(gh.sent_bodies("POST").is_empty());
        let calls = gh.calls();
        assert_eq!(calls.len(), 12);
        assert!(calls[11].contains("per_page=98") && calls[11].contains("&page=3"));
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn resend_read_limit_leaves_report_pending_and_the_hourly_lease_available() {
        use crate::exec::fake::FakeGh;
        use crate::forge::forgejo::ForgejoForge;
        use crate::forge::http::scripted::Scripted;
        use std::sync::Arc;

        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let lock = LandLock::acquire_named(&bus, "lock.gate-speed", "test", Duration::ZERO)
            .await
            .unwrap();
        let (end, key, post) = test_report();
        let revision = save_post(&bus, &lock, &key, 0, &post).await.unwrap();
        let d = tempfile::tempdir().unwrap();
        let mut settings = crate::testutil::settings();
        crate::testutil::on_forgejo(&mut settings, REPO, d.path());
        let full = settings.full(REPO);
        let mut from = post.scan.unwrap().since;
        let mut script = Scripted::new(crate::testutil::FORGEJO_API);
        for _ in 0..MAX_RESEND_READS {
            script = script.page(&window_path(&full, from), "[]", 0, None);
            from += TimeDelta::days(1) - TimeDelta::seconds(1);
        }
        let script = Arc::new(script);
        let forge: forge::Adapter<'_, FakeGh> = forge::Adapter::Forgejo(
            ForgejoForge::with_transport(
                script.clone(),
                settings.resolved_repo(REPO),
                settings.role_credential_for(REPO),
            )
            .unwrap(),
        );
        // The operator's reads can finish while another holder owns the hourly lease.
        let now = end + TimeDelta::days(10);
        let error = retry_report(&bus, &forge, "operator", end, now)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("check incomplete"));
        assert_eq!(script.calls().len(), MAX_RESEND_READS);
        assert_eq!(
            bus.state_get(&key).await.unwrap().unwrap().revision,
            revision
        );
        bus.state_put(CURSOR_KEY, &utc_stamp(end)).await.unwrap();
        let later = end + TimeDelta::hours(1);
        evaluate(&bus, &settings, later, now, &lock).await.unwrap();
        assert_eq!(
            bus.state_get(CURSOR_KEY).await.unwrap().unwrap().value,
            utc_stamp(later)
        );
        lock.release().await;
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn a_stream_duplicate_ack_cannot_substitute_for_the_protected_gate_page() {
        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let settings = crate::testutil::settings();
        let end = parse_stamp("20261215T100000Z").unwrap();
        let lock = LandLock::acquire_named(&bus, "lock.gate-speed", "test", Duration::ZERO)
            .await
            .unwrap();
        let old_id = format!("gate-speed-lift-{}", utc_stamp(end));
        let subject = hgl_ai_owner::event::status_subject();
        bus.publish_event(&subject, b"{}", &old_id).await.unwrap();
        let duplicate = bus
            .publish_event_after_with_id(GATE_SPEED_PAGE, b"{}", 0, Some(&old_id))
            .await
            .unwrap();
        assert!(duplicate.duplicate);
        assert!(
            bus.owner_event_last(GATE_SPEED_PAGE)
                .await
                .unwrap()
                .is_none()
        );

        reserve_page(&bus, &lock, end, &settings.release.repo)
            .await
            .unwrap();
        publish_page(&bus, &settings, &lock).await.unwrap();
        let message = bus
            .owner_event_last(GATE_SPEED_PAGE)
            .await
            .unwrap()
            .unwrap();
        let alert: GateSpeedAlert = serde_json::from_slice(&message.payload).unwrap();
        assert_eq!(alert.gate_speed_lift, utc_stamp(end));
        let entry = bus.state_get(PAGE_KEY).await.unwrap().unwrap();
        let page: Page = serde_json::from_str(&entry.value).unwrap();
        assert!(page.sent);
        lock.release().await;
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn an_inflight_terminal_cas_holds_the_cursor_until_the_page_can_be_reserved() {
        use hgl_ai_build_client::{request, store};
        use hgl_ai_proto::build::{
            BUILD_VERSION, BuildJob, BuildStatus, Summary, reply_seat, run_key,
        };
        use serde_json::json;

        let Some(hub) = crate::live_tests::hub() else {
            return;
        };
        let bus = crate::live_tests::bus(&hub).await;
        let writer = crate::live_tests::bus(&hub).await;
        let settings = crate::testutil::settings();
        let end = hour_ending(Utc::now().timestamp()).unwrap() + TimeDelta::hours(1);
        let through = utc_stamp(end - TimeDelta::hours(1));
        let stamp = utc_stamp(end);
        let lock = LandLock::acquire_named(&bus, "lock.gate-speed", "test", Duration::ZERO)
            .await
            .unwrap();
        bus.state_put(CURSOR_KEY, &through).await.unwrap();

        let recipient = hgl_ai_proto::Seat::new("builder-gate-worker").unwrap();
        let mut inbox = bus.inbox(&recipient).await.unwrap();
        let fixture =
            |index: u32, platform: &str| {
                let started = end - TimeDelta::minutes(9);
                let id = format!("{}-{index:06x}", started.format("%Y%m%d-%H%M%S"));
                let job: BuildJob = serde_json::from_value(json!({
                "v": BUILD_VERSION, "id": id, "repo": settings.release.repo,
                "head": "1".repeat(40), "base": "2".repeat(40), "issue": 7,
                "reply_to": reply_seat(&id).unwrap(), "requester": "controller", "verdict": platform
            })).unwrap();
                let run: Summary = serde_json::from_value(json!({
                "v": BUILD_VERSION, "id": id, "repo": job.repo, "head": job.head, "base": job.base,
                "issue": job.issue, "builder_job": true, "executor": "local", "platform": platform,
                "host": "gate-worker", "status": "pass", "started_at": utc_stamp(started),
                "ended_at": utc_stamp(started + TimeDelta::minutes(8)), "wall_ms": 480_000,
                "steps": [], "log_dir": ""
            })).unwrap();
                (job, run)
            };
        let submit = async |job: &BuildJob| {
            let note =
                request::note_to(settings.controller.clone(), recipient.clone(), job).unwrap();
            bus.send(&note).await.unwrap().seq
        };
        let (mac_job, mac) = fixture(1, "macos");
        let seq = submit(&mac_job).await;
        let mac_note = inbox
            .fetch(1, Duration::from_secs(30))
            .await
            .unwrap()
            .remove(0);
        assert_eq!(mac_note.seq, seq);
        assert!(
            store::run_put_claimed(&writer, &mac, &mac_job, seq)
                .await
                .unwrap()
        );
        mac_note.ack().await.unwrap();

        let (job, linux) = fixture(2, "linux");
        let seq = submit(&job).await;
        let linux_note = inbox
            .fetch(1, Duration::from_secs(30))
            .await
            .unwrap()
            .remove(0);
        assert_eq!(linux_note.seq, seq);
        let running = Summary {
            status: BuildStatus::Running,
            ended_at: None,
            wall_ms: 0,
            ..linux.clone()
        };
        store::run_put(&writer, &running).await.unwrap();
        let key = run_key(&job.id);
        let running_revision = bus.build_revision(&key).await.unwrap();
        let assert_waiting = async |result: Result<()>| {
            assert!(
                matches!(&result, Err(crate::Error::Invalid(message)) if message.contains("awaits terminal run records")),
                "{result:?}"
            );
            assert_eq!(
                bus.state_get(CURSOR_KEY).await.unwrap().unwrap().value,
                through
            );
            assert!(bus.state_get(PAGE_KEY).await.unwrap().is_none());
            assert!(bus.state_keys(REPORT_PREFIX).await.unwrap().is_empty());
        };
        assert_waiting(evaluate(&bus, &settings, end, end, &lock).await).await;

        let before_cas = writer.pause_write_fixture(&key, 0);
        let publish = async {
            assert!(
                store::run_put_claimed(&writer, &linux, &job, seq)
                    .await
                    .unwrap()
            );
            linux_note.ack().await.unwrap();
        };
        tokio::pin!(publish);
        tokio::select! {
            _ = before_cas.wait() => {}
            () = &mut publish => panic!("missed terminal run CAS"),
        }
        assert!(
            store::completion_result(&bus, &linux.host, &job, seq)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(bus.build_revision(&key).await.unwrap(), running_revision);
        assert_waiting(evaluate(&bus, &settings, end, end, &lock).await).await;

        // Read the Running revision, then let the terminal CAS and ACK finish before
        // that same evaluation checks whether the delivery can still publish.
        let after_read = bus.pause_write_fixture(&format!("after-read:{key}"), 0);
        let (stale, ()) = tokio::join!(evaluate(&bus, &settings, end, end, &lock), async {
            after_read.wait().await;
            tokio::join!(&mut publish, before_cas.wait());
            assert!(bus.inbox_info(&recipient).await.unwrap().ack_floor >= seq);
            after_read.wait().await;
        });
        assert_waiting(stale).await;

        evaluate(&bus, &settings, end, end, &lock).await.unwrap();
        let reservation = bus.state_get(PAGE_KEY).await.unwrap().unwrap();
        let page: Page = serde_json::from_str(&reservation.value).unwrap();
        assert_eq!(page.end, end);
        assert!(!page.sent);
        assert_eq!(
            bus.state_get(CURSOR_KEY).await.unwrap().unwrap().value,
            stamp
        );
        assert_eq!(
            bus.state_keys(REPORT_PREFIX).await.unwrap(),
            [format!("{REPORT_PREFIX}{stamp}")]
        );
        evaluate(&bus, &settings, end, end, &lock).await.unwrap();
        assert_eq!(
            bus.state_get(PAGE_KEY).await.unwrap().unwrap().revision,
            reservation.revision
        );
        publish_page(&bus, &settings, &lock).await.unwrap();
        let page = bus
            .owner_event_last(GATE_SPEED_PAGE)
            .await
            .unwrap()
            .unwrap();
        publish_page(&bus, &settings, &lock).await.unwrap();
        assert_eq!(
            bus.owner_event_last(GATE_SPEED_PAGE)
                .await
                .unwrap()
                .unwrap()
                .seq,
            page.seq
        );

        // The same unbound row is now settled because its delivery was ACKed.
        store::run_put(&writer, &running).await.unwrap();
        let windows = Windows::new(end, Duration::from_secs(HOUR)).unwrap();
        let report = build_speed::read(&bus, windows, end, &settings.release.repo)
            .await
            .unwrap();
        assert!(!report.awaiting_completions());
        assert!(!report.freeze_lift());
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
