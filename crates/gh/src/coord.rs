//! The coordinator service, `gh coord run`: one batched GraphQL read per round (at most one
//! every five minutes) into `HGL_STATE/prs`; `hold` while the GraphQL allowance is spent
//! (and no round while a `hold` holds, whoever wrote it); and an immediate `note` to the
//! controller when a `ready` or `approved` pull request gains a bot finding or a failing
//! check between rounds. Each round compares with the table on the hub. Every
//! [`backlog::BACKLOG_EVERY`], the backlog round: `HGL_STATE/backlog` and the day's
//! `HGL_METRICS` samples. Intake for triage runs on the same cadence and under the same
//! `hold`, with its own cursor in `HGL_STATE/coord.intake`.
//! The round also applies the review tier of an hgl-ai pull request at Ready.
//!
//! Alerts are stored in `HGL_STATE/coord.alerts` before the table advances. Delivery
//! is retried even while GitHub reads are paused or failing.

use std::future::Future;
use std::io::Write;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_proto::{Kind, Note, utc_now_stamp};
use tracing::Instrument;

use crate::backlog::{self, BACKLOG_EVERY};
use crate::exec::Gh;
use crate::forge::{self, FleetReads, Round};
use crate::meter;
use crate::routing;
use crate::table::{self, Alert, HoldChange, PrInfo, RateLimit, Row, Table};
use crate::{Error, Result, Settings, intake, state, store};

mod alerts;
pub mod build_speed;
mod conflicts;
pub(crate) mod fleet_health;
mod gate_speed;
mod harvest;
mod idle;
pub(crate) mod nightly;
pub mod operator;
mod repo_idle;
pub(crate) mod superseded;
mod tiers;
mod unread_ready;

pub use fleet_health::watch as watch_fleet_health;
pub use gate_speed::retry_confirmed_unsent as retry_gate_speed_report;
pub use harvest::watch as watch_harvest;
pub use repo_idle::report as idle_report;

/// The shortest interval between rounds (docs/protocol.md §8).
pub const MIN_INTERVAL: Duration = Duration::from_secs(300);
/// `HGL_STATE` key of the alerts not sent yet: a JSON array of their notes.
pub const KEY_UNSENT: &str = "coord.alerts";

fn phase<F: Future>(name: &'static str, work: F) -> impl Future<Output = F::Output> {
    let work = Box::pin(work);
    async move {
        let started = Instant::now();
        let result = meter::stage(name, work).await;
        tracing::info!(
            target: "hgl_ai_gh::meter",
            phase = name,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "coordinator round phase"
        );
        result
    }
}

#[derive(Debug, Clone)]
pub struct CoordOpts {
    pub once: bool,
    /// Print the planned writes and notes without changing hub state.
    pub dry_run: bool,
    pub interval: Duration,
}

/// One round's read: the pull requests, the allowance, and repositories with no answer.
pub async fn round<G: Gh>(gh: &G, s: &Settings) -> Result<(Vec<PrInfo>, RateLimit, Vec<String>)> {
    let round = forge::for_fleet(gh, s)?.open_pull_requests().await?;
    let infos = rows(s, &round);
    Ok((infos, round.allowance, round.missing))
}

/// The table rows of a round, read now.
fn rows(s: &Settings, round: &Round) -> Vec<PrInfo> {
    table::rows(
        round,
        &s.review_bot,
        &s.note_authors,
        &s.owner,
        &utc_now_stamp(),
    )
}

/// When the forge's reads may resume after a refused round, if it says.
pub async fn read_resume_at<G: Gh>(gh: &G, s: &Settings) -> Option<DateTime<Utc>> {
    forge::for_fleet(gh, s).ok()?.read_resume_at().await
}

fn alert_note(s: &Settings, a: &Alert) -> Note {
    let mut body = a.body();
    if let Some(task) = a.task {
        body.push_str(&format!("{}\n", forge::issue_url(s, &a.repo, task)));
    }
    let mut n = Note::new(s.coord_seat.clone(), s.controller.clone(), Kind::Note, body);
    n.repo = Some(a.repo.clone());
    n.issue = a.number;
    n.head = Some(a.head.clone()).filter(|h| hgl_ai_proto::check_head(h).is_ok());
    n
}

async fn budget_hold(b: &Bus, s: &Settings, until: &str, reason: String) -> Result<()> {
    let entry = alerts::Entry::report(
        s,
        format!("[coord] GraphQL budget: {reason}. Pausing scans until {until}."),
    );
    let queue = alerts::stage(b, s, &mut vec![entry], &[], 0).await;
    // Even a failing alert queue must not prevent backoff.
    store::put_latest(b, state::KEY_HOLD, until).await?;
    queue?.drain(b, s).await
}

/// Write what a round's allowance means for `hold`.
pub(crate) async fn write_hold(
    b: &Bus,
    s: &Settings,
    change: &HoldChange,
    rate: &RateLimit,
    hold: Option<&str>,
) -> Result<()> {
    match change {
        HoldChange::Set(v) => {
            budget_hold(
                b,
                s,
                v,
                format!("{} of {} points remain", rate.remaining, rate.limit),
            )
            .await?;
        }
        HoldChange::Clear => {
            if store::clear_if(b, state::KEY_HOLD, hold.unwrap_or_default()).await? {
                tracing::info!("hold cleared");
            }
        }
        HoldChange::Keep => {}
    }
    Ok(())
}

/// Commit the comparison table after its alerts are durable, then try sending the queue.
async fn publish(
    b: &Bus,
    s: &Settings,
    t: &Table,
    infos: &[PrInfo],
    round: &Round,
    pending: &mut Vec<alerts::Entry>,
) -> Result<()> {
    let (previous_table, revision) = b
        .state_get(state::KEY_PRS)
        .await?
        .map_or_else(Default::default, |e| (e.value, e.revision));
    let prev = Table::parse(&previous_table).rows;
    let trees = b.trees().await?;
    let unread = unread_ready::reports(s, &previous_table, infos, pending);
    pending.extend(unread);
    let queue = alerts::stage(
        b,
        s,
        pending,
        &table::alerts(&prev, infos, &trees),
        revision,
    )
    .await?;
    let mut rendered = t.render();
    rendered.push_str(&unread_ready::lines(&previous_table, infos, round));
    for (repo, issue, pr) in table::task_prs(&trees, infos) {
        rendered.push_str(&format!("# taskpr\t{repo}\t{issue}\t{pr}\n"));
    }
    for repo in s.repos.iter().filter(|repo| s.train_allowed(repo)) {
        // Only a complete observation may suppress the next idle train tick.
        if let Some(read) = round.repo(repo)
            && read.complete
            && read.pulls.is_some()
            && ({
                let rows = infos.iter().filter(|i| &i.row.repo == repo);
                rows.clone().count() == read.listed
                    && rows
                        .filter(|i| !i.row.draft)
                        .all(|i| i.ready_at.is_none() && i.train_merge.is_none())
            })
        {
            rendered.push_str(&format!("# train-idle\t{repo}\n"));
        }
        let order = match crate::train::preferred_order(b, repo).await {
            Ok(order) => order,
            Err(Error::Invalid(_)) => {
                tracing::warn!("invalid preferred train order for {repo}");
                continue;
            }
            Err(e) => return Err(e),
        };
        let train = match crate::train::read(b, repo).await {
            Ok(train) => train,
            Err(Error::Invalid(_)) => {
                tracing::warn!("invalid train state for {repo}");
                continue;
            }
            Err(e) => return Err(e),
        };
        for (position, number) in order.into_iter().enumerate() {
            let car = train.train.cars.iter().find(|car| car.pr == number);
            let info = infos
                .iter()
                .find(|info| info.row.repo == *repo && info.row.number == number);
            let current = car
                .zip(info)
                .is_some_and(|(car, info)| car.head == info.row.head && info.ready_or_approved());
            let status = if car.is_some_and(|car| car.asked.is_some()) {
                "conflict"
            } else if current {
                "ready"
            } else if info.is_some_and(PrInfo::ready_or_approved) {
                "waiting-review"
            } else {
                "author-working"
            };
            rendered.push_str(&format!(
                "# train\t{repo}\t{number}\t{}\t{status}\n",
                position + 1
            ));
        }
    }
    // Written with the table, before this round's train pass moves anything.
    match Box::pin(crate::pipeline::lines(b, s, infos, round, &previous_table)).await {
        Ok(lines) => rendered.push_str(&lines),
        Err(e) => {
            tracing::warn!("the landing pipeline stays as it was: {e}");
            rendered.push_str(&crate::pipeline::carried(&previous_table, s));
        }
    }
    b.state_update(state::KEY_PRS, &rendered, revision).await?;
    queue.drain(b, s).await
}

/// Record operator inbox progress and page for silent Land asks (#2110).
async fn operator_round<F: forge::Forge>(
    s: &Settings,
    bus: Option<&Bus>,
    prs: Option<&[PrInfo]>,
    history: &mut crate::land::queue::History,
    forge_for: impl FnMut(&str) -> std::result::Result<F, Box<Error>>,
) -> Result<()> {
    let Some(b) = bus else {
        return Ok(());
    };
    Box::pin(operator::check(b, s, prs, history, Utc::now, forge_for)).await
}

async fn retry_alerts(bus: Option<&Bus>, s: &Settings) -> Result<()> {
    if let Some(b) = bus {
        alerts::Queue::load(b).await?.drain(b, s).await?;
    }
    Ok(())
}

/// A refused round: `hold` until the reset time (written, or printed in a dry run).
pub(crate) async fn on_rate_limit<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: Option<&Bus>,
    last_rate: Option<&RateLimit>,
    msg: &str,
    now: DateTime<Utc>,
    out: &mut impl Write,
) -> String {
    let v = table::hold_on_limit(read_resume_at(gh, s).await, last_rate, now);
    tracing::warn!("rate limited ({msg}): hold until {v}");
    match bus {
        Some(b) => {
            if let Err(e) = budget_hold(b, s, &v, "GitHub refused a rate-limited read".into()).await
            {
                tracing::warn!("writing {}: {e}", state::KEY_HOLD);
            }
        }
        None => {
            let _ = writeln!(out, "rate limited: would hold until {v}");
        }
    }
    v
}

/// Apply the same coordinator hold when its independent shadow worker is throttled.
pub async fn hold_shadow_on_rate_limit(gh: &impl Gh, s: &Settings, bus: &Bus) {
    on_rate_limit(
        gh,
        s,
        Some(bus),
        None,
        "shadow judgement",
        Utc::now(),
        &mut std::io::sink(),
    )
    .await;
}

/// Preserve the previous complete table when a multi-page discovery stops at the reserve.
pub(crate) async fn hold_incomplete(
    bus: Option<&Bus>,
    s: &Settings,
    rate: &RateLimit,
    out: &mut impl Write,
) -> Result<String> {
    let until = table::hold_on_limit(None, Some(rate), Utc::now());
    if let Some(b) = bus {
        write_hold(b, s, &HoldChange::Set(until.clone()), rate, None).await?;
    } else {
        writeln!(out, "GraphQL reserve reached: would hold until {until}")
            .map_err(crate::io_err("writing dry run"))?;
    }
    Ok(until)
}

/// The backlog round: read every repository's issues, then write `backlog` and the day's
/// samples (or print them in a dry run). `hold` and `last_rate` follow its allowance.
async fn backlog_round<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: Option<&Bus>,
    hold: &mut Option<String>,
    last_rate: &mut Option<RateLimit>,
    out: &mut impl Write,
) -> Result<()> {
    let now = Utc::now();
    let r = match forge::for_fleet(gh, s)?.backlog(now).await {
        Ok(r) => r,
        Err(Error::GraphqlReserve(rate)) => {
            *hold = Some(hold_incomplete(bus, s, &rate, out).await?);
            return Ok(());
        }
        Err(Error::RateLimited(m)) => {
            *hold = Some(on_rate_limit(gh, s, bus, last_rate.as_ref(), &m, now, out).await);
            return Err(Error::RateLimited(m));
        }
        Err(e) => return Err(e),
    };
    for m in &r.missing {
        tracing::warn!("{}: no backlog answer for this repository", s.full(m));
    }
    let change = table::hold_after(&r.rate, s.hold_below, hold.as_deref(), now);
    match bus {
        None => {
            let _ = out.write_all(r.dry_run().as_bytes());
            let _ = out.flush();
        }
        Some(b) => {
            backlog::publish(b, &r).await?;
            write_hold(b, s, &change, &r.rate, hold.as_deref()).await?;
            tracing::info!(
                "backlog: {} claimable, {} samples, cost {}, {} left",
                r.backlog.queue.len(),
                r.samples.len(),
                r.rate.cost,
                r.rate.remaining
            );
        }
    }
    match change {
        HoldChange::Set(v) => *hold = Some(v),
        HoldChange::Clear => *hold = None,
        HoldChange::Keep => {}
    }
    *last_rate = Some(r.rate);
    Ok(())
}

async fn intake_round<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: Option<&Bus>,
    hold: &mut Option<String>,
    last_rate: &mut Option<RateLimit>,
    out: &mut impl Write,
) -> Result<bool> {
    let now = Utc::now();
    let round = intake::Round::load(bus, now).await?;
    let Some(from) = round.from() else {
        if let Some(b) = bus {
            round.retry(b).await?;
        }
        return Ok(true);
    };
    let reading = match forge::for_fleet(gh, s)?.changed_since(from).await {
        Ok(reading) => reading,
        Err(Error::GraphqlReserve(rate)) => {
            *hold = Some(hold_incomplete(bus, s, &rate, out).await?);
            return Ok(false);
        }
        Err(Error::RateLimited(m)) => {
            *hold = Some(on_rate_limit(gh, s, bus, last_rate.as_ref(), &m, now, out).await);
            return Err(Error::RateLimited(m));
        }
        Err(e) => return Err(e),
    };
    let change = table::hold_after(&reading.rate, s.hold_below, hold.as_deref(), now);
    if let Some(b) = bus {
        write_hold(b, s, &change, &reading.rate, hold.as_deref()).await?;
    }
    match change {
        HoldChange::Set(v) => *hold = Some(v),
        HoldChange::Clear => *hold = None,
        HoldChange::Keep => {}
    }
    *last_rate = Some(reading.rate);
    let Some(items) = reading.items else {
        tracing::info!("intake paused before all pages were read");
        return Ok(false);
    };
    round.finish(bus, s, items, out).await?;
    Ok(true)
}

/// Run rounds until stopped (or once). Dry-run output goes to `out`. Fails at
/// once when `gh` cannot run or is not signed in. A failed round or hub write is
/// logged and tried again at the next interval.
pub async fn run<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: Option<&Bus>,
    o: &CoordOpts,
    out: &mut impl Write,
) -> Result<()> {
    run_with_judgement(gh, s, bus, o, out, &()).await
}

pub async fn run_with_judgement<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: Option<&Bus>,
    o: &CoordOpts,
    out: &mut impl Write,
    judgement: &impl routing::Judgement,
) -> Result<()> {
    run_with_hook(gh, s, bus, o, out, judgement, || async {}).await
}

/// A round may need to continue after an error. Keep the original failure
/// for its caller while reporting the stop reason as well.
fn first_error(first: Option<Error>, later: Error) -> Error {
    if let Some(first) = first {
        tracing::warn!("later coordinator failure: {later}");
        first
    } else {
        later
    }
}

/// Invoke the supplied train driver after each successful, unheld coordinator round.
pub async fn run_with_hook<G: Gh, F, Fut>(
    gh: &G,
    s: &Settings,
    bus: Option<&Bus>,
    o: &CoordOpts,
    out: &mut impl Write,
    judgement: &impl routing::Judgement,
    mut train: F,
) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let bus = if o.dry_run { None } else { bus };
    let access = match forge::for_fleet(gh, s) {
        Ok(fleet) => fleet.check_access().await,
        Err(e) => Err(e),
    };
    if let Err(auth) = access {
        if let (Error::Unsupported(why), Some(b)) = (&auth, bus) {
            alert_fleet_unsupported_once(s, b, why).await;
        }
        if let Err(e) = retry_alerts(bus, s).await {
            tracing::warn!("retrying coordinator alerts: {e}");
        }
        return Err(auth);
    }
    let mut prev: Vec<Row> = Vec::new();
    let mut pending = Vec::new();
    if bus.is_some() {
        eprintln!(
            "coordinator: {} repositories of {} every {:?} into {st}/{}, every {:?} into {st}/{} and {}",
            s.repos.len(),
            s.owner,
            o.interval,
            state::KEY_PRS,
            BACKLOG_EVERY,
            state::KEY_BACKLOG,
            hgl_ai_proto::KV_METRICS,
            st = hgl_ai_proto::KV_STATE,
        );
    }
    let mut conflict_cache = conflicts::Cache::default();
    let mut land_asks = crate::land::queue::History::default();
    let mut capacity = crate::cap::History::default();
    let mut previous_round_work = Duration::ZERO;
    let mut last_rate: Option<RateLimit> = None;
    let mut last_backlog: Option<Instant> = None;
    let mut last_intake: Option<Instant> = None;
    loop {
        // A round finishes before a stop for a replaced binary (hgl-ai#1136).
        let unit = hgl_ai_bus::upgrade::work().unit().await;
        let round_started = Instant::now();
        let now = Utc::now();
        // A one-shot run reports an operator-check failure only after the rest of its
        // round (table publication, alerts) has run.
        let mut operator_error = None;
        let mut hold = match bus {
            Some(b) => match b.state_get(state::KEY_HOLD).await {
                Ok(e) => e.map(|e| e.value),
                Err(e) => {
                    tracing::warn!("reading {}: {e}", state::KEY_HOLD);
                    None
                }
            },
            None => None,
        };
        if let Some(h) = hold.as_deref().filter(|h| table::hold_active(h, now)) {
            tracing::info!("hold until {}: no round", h.trim());
            if let Some(b) = bus
                && let Err(e) = idle::round(b, s, now, o.interval, false).await
            {
                tracing::warn!("observing idle implementation seats: {e}");
            }
            if let Some(b) = bus
                && let Err(e) =
                    repo_idle::round(b, s, None, &hgl_ai_bus::UtcClock, o.interval, |repo| {
                        forge::for_repo(gh, s, repo)
                    })
                    .await
            {
                tracing::warn!("clearing idle intake during a hold: {e}");
            }
            if let Err(e) = retry_alerts(bus, s).await {
                if o.once {
                    return Err(e);
                }
                tracing::warn!("retrying coordinator alerts: {e}");
            }
            // A hold still records operator inbox progress; it never pages.
            if let Err(e) = operator_round(s, bus, None, &mut land_asks, |repo| {
                forge::for_repo(gh, s, repo).map_err(Box::new)
            })
            .await
            {
                tracing::warn!("checking operator Land asks: {e}");
                operator_error.get_or_insert(e);
            }
            if o.once {
                return operator_error.map_or(Ok(()), Err);
            }
            let until = table::parse_time(h.split_whitespace().next().unwrap_or(""))
                .and_then(|t| (t - now).to_std().ok())
                .unwrap_or(o.interval);
            drop(unit);
            tokio::time::sleep(until.min(o.interval).max(Duration::from_secs(30))).await;
            continue;
        }
        // A missing notes stream must not stop table publication or durable
        // alert staging. Surface the read failure at the routing stage.
        let through = match bus {
            Some(b) => phase("notes_cursor", b.notes_tail())
                .await
                .map(|(_, seq)| seq),
            None => Ok(0),
        };
        let read = async {
            let round = phase("batch", forge::for_fleet(gh, s)?.open_pull_requests()).await?;
            let infos = phase("parse_rows", async { rows(s, &round) }).await;
            let (rate, missing) = (round.allowance.clone(), round.missing.clone());
            Ok((round, infos, rate, missing))
        }
        .await;
        if read.is_err()
            && let Err(e) = phase("retry_alerts", retry_alerts(bus, s)).await
        {
            tracing::warn!("retrying coordinator alerts: {e}");
        }
        // A failed scan still records operator inbox progress.
        if read.is_err()
            && let Err(e) = phase(
                "operator",
                operator_round(s, bus, None, &mut land_asks, |repo| {
                    forge::for_repo(gh, s, repo).map_err(Box::new)
                }),
            )
            .await
        {
            tracing::warn!("checking operator Land asks: {e}");
            operator_error.get_or_insert(e);
        }
        let mut published_caps = None;
        let mut capacity_error = None;
        match read {
            Ok((round, infos, rate, missing)) => {
                if let Err(e) = phase(
                    "operator",
                    operator_round(s, bus, Some(&infos), &mut land_asks, |repo| {
                        forge::for_repo(gh, s, repo).map_err(Box::new)
                    }),
                )
                .await
                {
                    tracing::warn!("checking operator Land asks: {e}");
                    operator_error.get_or_insert(e);
                }
                for m in &missing {
                    tracing::warn!("{}: no answer for this repository", s.full(m));
                }
                let change = table::hold_after(&rate, s.hold_below, hold.as_deref(), now);
                let mut scan_error = None;
                let conflicts = if matches!(change, HoldChange::Set(_)) {
                    None
                } else {
                    match phase(
                        "conflicts",
                        conflicts::survey(gh, s, &round, &mut conflict_cache),
                    )
                    .await
                    {
                        Ok(counts) => counts,
                        Err(error) => {
                            scan_error = Some(error);
                            None
                        }
                    }
                };
                let t = Table {
                    read: infos
                        .first()
                        .map(|i| i.row.updated.clone())
                        .unwrap_or_else(utc_now_stamp),
                    rate: Some(rate.clone()),
                    rows: infos.iter().map(|i| i.row.clone()).collect(),
                    conflicts,
                };
                let mut write_error = None;
                match bus {
                    None => {
                        let _ = out.write_all(t.render().as_bytes());
                        for a in table::alerts(&prev, &infos, &[]) {
                            let _ = write!(out, "would alert {}: {}", s.controller, a.body());
                        }
                        let _ = out.flush();
                        prev = t.rows;
                    }
                    Some(b) => {
                        let published = phase(
                            "publish_prs",
                            publish(b, s, &t, &infos, &round, &mut pending),
                        )
                        .await;
                        let held = phase(
                            "write_hold",
                            write_hold(b, s, &change, &rate, hold.as_deref()),
                        )
                        .await;
                        let res = match (published, held) {
                            (Err(first), Err(later)) => Err(first_error(Some(first), later)),
                            (published, held) => published.and(held),
                        };
                        if let Err(e) = res {
                            // Finish the earlier survey's rate-limit handling before stopping.
                            if o.once {
                                write_error = Some(e);
                            } else {
                                tracing::warn!("writing the round to the hub: {e}");
                            }
                        } else {
                            tracing::info!(
                                "{} open pull requests, cost {}, {} left",
                                t.rows.len(),
                                rate.cost,
                                rate.remaining
                            );
                        }
                    }
                }
                last_rate = Some(rate);
                match change {
                    HoldChange::Set(v) => hold = Some(v),
                    HoldChange::Clear => hold = None,
                    HoldChange::Keep => {}
                }
                if scan_error.is_none()
                    && let Some(b) = bus
                    && !hold
                        .as_deref()
                        .is_some_and(|h| table::hold_active(h, Utc::now()))
                    && let Err(e) = phase(
                        "superseded",
                        superseded::tasks(forge::by_repo(gh, s, b), s, b, &infos),
                    )
                    .await
                {
                    if matches!(e, Error::RateLimited(_)) {
                        scan_error = Some(e);
                    } else {
                        tracing::warn!("checking superseded task builds: {e}");
                    }
                }
                if let Some(Error::RateLimited(m)) = scan_error {
                    hold = Some(
                        on_rate_limit(gh, s, bus, last_rate.as_ref(), &m, Utc::now(), out).await,
                    );
                    if o.once {
                        let first = first_error(operator_error, Error::RateLimited(m));
                        return Err(match write_error {
                            Some(later) => first_error(Some(first), later),
                            None => first,
                        });
                    }
                } else if let Some(error) = scan_error {
                    tracing::warn!("checking PR conflicts: {error}");
                }
                if let Some(error) = write_error {
                    return Err(first_error(operator_error, error));
                }
                if let Some(b) = bus
                    && !hold
                        .as_deref()
                        .is_some_and(|h| table::hold_active(h, Utc::now()))
                {
                    match phase("tiers", tiers::round(gh, s, b, &infos)).await {
                        Err(Error::RateLimited(m)) => {
                            hold = Some(
                                on_rate_limit(gh, s, bus, last_rate.as_ref(), &m, Utc::now(), out)
                                    .await,
                            );
                            if o.once {
                                return Err(first_error(operator_error, Error::RateLimited(m)));
                            }
                        }
                        Err(m @ Error::Held { .. }) => tracing::info!("{m}"),
                        Err(e) if o.once => return Err(first_error(operator_error, e)),
                        Err(e) => tracing::warn!("applying Ready review tiers: {e}"),
                        Ok(()) => {}
                    }
                }
                // Before routing and the train, whose work has no bound: seats wait for this
                // row after a cap change or a restart (hgl-ai#3047).
                if let Some(b) = bus
                    && !hold
                        .as_deref()
                        .is_some_and(|h| table::hold_active(h, Utc::now()))
                {
                    match phase(
                        "capacity",
                        capacity.publish(
                            &crate::forge::by_repo(gh, s, b),
                            b,
                            s,
                            &round,
                            |preparation| {
                                crate::cap::capacity_cadence_secs(
                                    o.interval,
                                    round_started.elapsed(),
                                    previous_round_work,
                                    preparation,
                                )
                            },
                        ),
                    )
                    .await
                    {
                        Ok(caps) => published_caps = caps,
                        // A one-shot run still routes, then reports it.
                        Err(e) if o.once => capacity_error = Some(e),
                        Err(e) => tracing::warn!("reading dispatch capacity: {e}"),
                    }
                }
                if let Some(b) = bus
                    && !hold
                        .as_deref()
                        .is_some_and(|h| table::hold_active(h, Utc::now()))
                {
                    match phase(
                        "routing",
                        async {
                            let router = routing::Coordinator::new(gh, s, b, judgement);
                            router.route_through(&infos, Utc::now(), through?).await
                        }
                        .instrument(
                            tracing::info_span!(target: "hgl_ai_gh::budget", "review_routing"),
                        ),
                    )
                    .await
                    {
                        Err(Error::RateLimited(m)) => {
                            hold = Some(
                                on_rate_limit(gh, s, bus, last_rate.as_ref(), &m, Utc::now(), out)
                                    .await,
                            );
                            if o.once {
                                return Err(first_error(operator_error, Error::RateLimited(m)));
                            }
                        }
                        Err(e) if o.once => return Err(first_error(operator_error, e)),
                        Err(e) => tracing::warn!("routing review notes: {e}"),
                        Ok(_) => {}
                    }
                }
                if bus.is_some()
                    && !hold
                        .as_deref()
                        .is_some_and(|h| table::hold_active(h, Utc::now()))
                {
                    phase("train", train()).await;
                }
            }
            Err(Error::GraphqlReserve(rate)) => {
                hold = Some(match hold_incomplete(bus, s, &rate, out).await {
                    Ok(until) => until,
                    Err(e) if o.once => return Err(first_error(operator_error, e)),
                    Err(e) => return Err(e),
                });
            }
            Err(Error::RateLimited(m)) => {
                hold = Some(on_rate_limit(gh, s, bus, last_rate.as_ref(), &m, now, out).await);
                if o.once {
                    return Err(Error::RateLimited(m));
                }
            }
            Err(e @ Error::Auth(_)) => return Err(e),
            Err(e) if o.once => return Err(e),
            Err(e) => tracing::warn!("round failed: {e}"),
        }
        if backlog::due(last_backlog, Instant::now(), BACKLOG_EVERY) {
            if let Some(h) = hold
                .as_deref()
                .filter(|h| table::hold_active(h, Utc::now()))
            {
                tracing::info!("hold until {}: no backlog round", h.trim());
            } else {
                let started = Instant::now();
                match phase(
                    "backlog",
                    backlog_round(gh, s, bus, &mut hold, &mut last_rate, out),
                )
                .await
                {
                    Ok(()) => last_backlog = Some(started),
                    Err(e) if o.once => return Err(first_error(operator_error, e)),
                    Err(e @ Error::Auth(_)) => return Err(e),
                    Err(e) => tracing::warn!("backlog round failed: {e}"),
                }
            }
        }
        let now = Utc::now();
        if let Some(b) = bus
            && let Err(e) = phase(
                "idle_seats",
                idle::round(
                    b,
                    s,
                    now,
                    o.interval,
                    !hold.as_deref().is_some_and(|h| table::hold_active(h, now)),
                ),
            )
            .await
        {
            if o.once {
                return Err(first_error(operator_error, e));
            }
            tracing::warn!("checking for idle implementation seats: {e}");
        }
        let started = Instant::now();
        if backlog::due(last_intake, started, BACKLOG_EVERY)
            && !hold
                .as_deref()
                .is_some_and(|h| table::hold_active(h, Utc::now()))
        {
            match phase(
                "intake",
                intake_round(gh, s, bus, &mut hold, &mut last_rate, out),
            )
            .await
            {
                Ok(true) => last_intake = Some(started),
                Ok(false) => {}
                Err(e) if o.once => return Err(first_error(operator_error, e)),
                Err(e @ Error::Auth(_)) => return Err(e),
                Err(e) => tracing::warn!("intake round failed: {e}"),
            }
        }
        if let Some(b) = bus {
            if let Some(e) = capacity_error {
                return Err(first_error(operator_error, e));
            }
            // An uncapped publisher also needs current coordinator policy. Routing and the
            // train ran since the row was published: count their work, and let a hold set
            // meanwhile clear idle intake.
            let published = published_caps.filter(|_| {
                !hold
                    .as_deref()
                    .is_some_and(|h| table::hold_active(h, Utc::now()))
            });
            let caps = match published {
                // Idle intake judges capped repositories only.
                Some(caps) if s.open_pr_caps.is_empty() => Some(caps),
                Some((row, _)) => {
                    let forges = crate::forge::by_repo(gh, s, b);
                    match Box::pin(capacity.refresh(&forges, b, s, row)).await {
                        Ok(caps) => caps,
                        Err(e) if o.once => return Err(first_error(operator_error, e)),
                        Err(e) => {
                            tracing::warn!("counting work for idle intake: {e}");
                            None
                        }
                    }
                }
                None => None,
            };
            if let Err(e) = phase(
                "idle_repos",
                repo_idle::round(
                    b,
                    s,
                    caps.as_ref(),
                    &hgl_ai_bus::UtcClock,
                    o.interval,
                    |repo| forge::for_repo(gh, s, repo),
                ),
            )
            .await
            {
                if o.once {
                    return Err(first_error(operator_error, e));
                }
                tracing::warn!("checking repository intake: {e}");
            }
            if caps.is_some() {
                previous_round_work = round_started.elapsed();
            }
        }
        let work = round_started.elapsed();
        tracing::info!(
            target: "hgl_ai_gh::meter",
            elapsed_ms = work.as_millis() as u64,
            "coordinator round finished"
        );
        meter::log_report(12);
        if o.once {
            return operator_error.map_or(Ok(()), Err);
        }
        drop(unit);
        tokio::time::sleep(o.interval).await;
    }
}

/// Emit one deduplicated controller alert when the fleet's reads cannot be satisfied
/// (FORGE-2): `why` names the provider, the entry and its repositories. Best-effort: bus
/// errors are logged and never mask the refusal.
async fn alert_fleet_unsupported_once(s: &Settings, bus: &Bus, why: &str) {
    let why_clean = hgl_ai_proto::redact::single_line(why.trim(), 200);
    let why_id: String = why_clean
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':') {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    let id = format!("forge-unsupported/fleet/{why_id}");
    match bus.retained_note(Some(&s.controller), 1, &id).await {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(e) => {
            tracing::warn!("checking retained fleet unsupported alert: {e}");
            return;
        }
    }
    let note = hgl_ai_proto::Note::new(
        s.controller.clone(),
        s.controller.clone(),
        hgl_ai_proto::Kind::Note,
        format!(
            "[{}] Alert: forge cannot satisfy the fleet's reads: {why_clean}; coordinator stopped.",
            s.controller_runtime,
        ),
    );
    if let Err(e) = bus.send_with_id(&note, &id).await {
        tracing::warn!("sending fleet unsupported alert: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::fake::FakeGh;
    use crate::forge::github::round::read_batch;
    #[cfg(feature = "integration-tests")]
    use crate::forge::http::{Method, Reply};
    #[cfg(feature = "integration-tests")]
    use crate::testutil::forgejo::{Fixture, Hook, Repo};
    use crate::testutil::{empty_intake, fixture, settings};
    #[cfg(feature = "integration-tests")]
    use serde_json::{Value, json};

    fn three() -> Settings {
        let mut s = settings();
        s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
        s
    }

    /// The three repositories on Forgejo.
    #[cfg(feature = "integration-tests")]
    fn forgejo_three() -> Fixture {
        Fixture::new(&["alpha", "beta", "gamma"])
    }

    /// The open pull requests of `coord-batch.json` as Forgejo serves them; gamma does not
    /// answer the round's first read.
    #[cfg(feature = "integration-tests")]
    fn coord_batch(fx: &Fixture) {
        let bot = fx.s.review_bot.clone();
        let state = |head: &str, findings: Value, status: &str| {
            format!(
                "<!-- codex-pull-request-review-summary -->\n<!-- codex-review-state:v1 {} -->\n",
                json!({"code_review":{"commit_sha":head,"has_any_findings":findings,
                    "has_unresolved_findings":findings,"status":status},
                    "security_review":{"commit_sha":null,"has_any_findings":null,
                    "has_unresolved_findings":null,"status":null}})
            )
        };
        let comment = |id: u64, login: &str, body: String, at: &str| json!({"id":id,"user":{"login":login},"body":body,"created_at":at,"updated_at":at});
        let review = |id: u64, login: &str, head: &str| {
            json!({"id":id,"state":"COMMENT","user":{"login":login},"commit_id":head,
                "comments_count":0,"body":""})
        };
        let status =
            |id: u64, state: &str| json!({"id":id,"context":format!("c{id}"),"status":state});
        let pull =
            |r: &mut Repo, n: u64, head: &str, comments: Vec<Value>, statuses: Vec<Value>| {
                r.pull(n, head).branch = Some(format!("codex/{n}-x"));
                r.issue(n).comments = comments;
                if !statuses.is_empty() {
                    r.statuses.insert(head.into(), statuses);
                }
            };
        let (h11, h12, h13, h14) = (
            "1".repeat(40),
            "2".repeat(40),
            "3".repeat(40),
            "4".repeat(40),
        );
        fx.api.set(|r| {
            pull(
                r,
                11,
                &h11,
                vec![
                    comment(
                        101,
                        "octo",
                        "[codex] (worker 1) Ready: alpha#11 at 11111111\n\nAll checks pass.".into(),
                        "2026-01-05T09:00:00Z",
                    ),
                    comment(
                        102,
                        &bot,
                        state(&h11, Value::Null, "completed"),
                        "2026-01-05T09:01:00Z",
                    ),
                ],
                vec![
                    status(1, "success"),
                    status(2, "success"),
                    status(3, "success"),
                ],
            );
            r.reviews.push((11, review(8, &bot, &h11), Value::Null));
            r.reviews.push((11, review(7, "octo", &h11), Value::Null));
            pull(
                r,
                12,
                &h12,
                vec![
                    comment(
                        104,
                        &bot,
                        state(&h12, false.into(), "completed"),
                        "2026-01-05T09:02:00Z",
                    ),
                    comment(
                        103,
                        "octo",
                        "[claude] Approved at 22222222.".into(),
                        "2026-01-05T09:30:00Z",
                    ),
                ],
                vec![
                    status(1, "success"),
                    status(2, "failure"),
                    status(3, "success"),
                ],
            );
            r.reviews.push((12, review(9, &bot, &h12), Value::Null));
            pull(
                r,
                13,
                &h13,
                vec![comment(
                    105,
                    &bot,
                    state(&h13, true.into(), "completed"),
                    "2026-01-05T09:03:00Z",
                )],
                vec![status(1, "pending")],
            );
            pull(r, 14, &h14, Vec::new(), Vec::new());
            r.pulls.get_mut(&14).unwrap().draft = true;
        });
        let (h3, h5) = ("a3".repeat(20), "b5".repeat(20));
        {
            let r = &mut *fx.api.repo(&fx.s.full("beta"));
            pull(r, 3, &h3, vec![
                comment(106, &bot, state(&"9".repeat(40), false.into(), "completed"), "2026-01-05T08:00:00Z"),
                comment(107, &bot, "You have reached your Codex usage limits for code reviews. You can see your limits in the Codex usage dashboard.".into(), "2026-01-05T08:05:00Z"),
            ], vec![status(1, "success")]);
            pull(
                r,
                5,
                &h5,
                vec![comment(
                    108,
                    &bot,
                    state(&h5, Value::Null, "running"),
                    "2026-01-05T10:00:00Z",
                )],
                vec![status(1, "pending")],
            );
        }
        fx.api.on(
            Method::Get,
            &format!("repos/{}", fx.s.full("gamma")),
            1,
            Hook::Fail(Reply::new(404, r#"{"message":"not found"}"#)),
        );
    }

    const ONCE_DRY: CoordOpts = CoordOpts {
        once: true,
        dry_run: true,
        interval: MIN_INTERVAL,
    };

    /// GitHub answering all scheduled queries.
    fn both(prs: &str) -> FakeGh {
        FakeGh::default()
            .on("auth status", "")
            .on("query Backlog", &fixture("backlog-batch.json"))
            .on("query Intake", &empty_intake(3).to_string())
            .on("graphql", prs)
    }

    #[tokio::test]
    async fn batched_train_pages_keep_the_final_cursor_and_all_nodes() {
        use serde_json::json;
        let mut s = three();
        s.gates.entry("alpha".into()).or_default().train = true;
        let page = |number, more, cursor| {
            json!({"data":{"rateLimit":{"cost":7,"remaining":3000},"r0":{
                "pullRequests":{"nodes":[{"number":number}], "pageInfo":{"hasNextPage":more,"endCursor":cursor}}
            }}})
        };
        let gh = FakeGh::default()
            .on("endCursor=second", &page(2, false, "end").to_string())
            .on("api graphql", &page(1, true, "second").to_string());
        let batch = read_batch(&gh, &s).await.unwrap();
        let prs = &batch["data"]["r0"]["pullRequests"];
        assert_eq!(prs["nodes"], json!([{"number":1},{"number":2}]));
        assert_eq!(
            prs["pageInfo"],
            json!({"hasNextPage":false,"endCursor":"end"})
        );
        assert_eq!(batch["data"]["rateLimit"]["cost"], 14);
        assert_eq!(gh.calls().len(), 2);
        let mut low = page(1, true, "second");
        low["data"]["rateLimit"]["remaining"] = 999.into();
        let gh = FakeGh::default().on("api graphql", &low.to_string());
        assert!(matches!(
            read_batch(&gh, &s).await,
            Err(Error::GraphqlReserve(_))
        ));
        assert_eq!(
            gh.calls().len(),
            1,
            "do not consume more pages or publish partial rows"
        );
    }

    #[tokio::test]
    async fn publication_tap_is_absent_from_fleet_reads_and_explicit_landing() {
        let mut cfg = hgl_ai_config::Config::new("test");
        cfg.github.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
        cfg.github.tap.repo = "packages".into();
        cfg.validate().unwrap();
        let s = Settings::from_config(&cfg).unwrap();
        let gh = crate::exec::ReadOnly(both(&fixture("coord-batch.json")));
        run(&gh, &s, None, &ONCE_DRY, &mut Vec::new())
            .await
            .unwrap();
        let calls = gh.0.calls();
        assert!(calls.iter().any(|c| c.contains("query Intake")));
        assert!(calls.iter().all(|c| !c.contains(&s.tap.repo)));
        assert!(!s.train_allowed(&s.tap.repo));
        assert!(
            crate::gate::fetch_pr(&gh, &s, &s.tap.repo, 7)
                .await
                .is_err()
        );
        assert!(
            crate::land::plan(
                &gh,
                &s,
                None,
                "Packages",
                7,
                &"a".repeat(40),
                &Default::default()
            )
            .await
            .is_err()
        );
        assert_eq!(gh.0.calls(), calls);
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn dry_run_once_prints_the_table() {
        let fx = forgejo_three();
        coord_batch(&fx);
        let gh = crate::exec::ReadOnly(fx.gh.clone());
        let mut out = Vec::new();
        fx.run(Box::pin(run(&gh, &fx.s, None, &ONCE_DRY, &mut out)))
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        let want = Table::parse(&fixture("coord-batch.prs"));
        let got = Table::parse(&text);
        assert_eq!(
            got.rows
                .iter()
                .map(|r| (&r.repo, r.number, r.bot, r.checks))
                .collect::<Vec<_>>(),
            want.rows
                .iter()
                .map(|r| (&r.repo, r.number, r.bot, r.checks))
                .collect::<Vec<_>>()
        );
        // Forgejo meters no reads: the table publishes no allowance.
        assert_eq!(got.rate, None);
        // Every configured repository was asked, gamma included.
        let gamma = format!("repos/{}", fx.s.full("gamma"));
        assert!(
            fx.api
                .calls()
                .iter()
                .any(|c| c.method == Method::Get && c.path == gamma),
            "{:?}",
            fx.api.calls().iter().map(|c| &c.url).collect::<Vec<_>>()
        );
    }

    /// The open issues of `backlog-batch.json` as Forgejo serves them, with beta's three
    /// issues closed on `today`.
    #[cfg(feature = "integration-tests")]
    fn backlog_batch(fx: &Fixture, today: &str) {
        type Row = (u64, &'static str, &'static str, &'static [&'static str]);
        let issues: [(&str, &[Row]); 3] = [
            (
                "alpha",
                &[
                    (
                        101,
                        "Fix the parser\tfor tabs",
                        "2026-01-01T10:00:00Z",
                        &["codex"],
                    ),
                    (
                        102,
                        "Claimed already",
                        "2026-01-02T09:00:00Z",
                        &["codex", "codex-claimed"],
                    ),
                    (
                        105,
                        "Priority work",
                        "2026-01-03T08:00:00Z",
                        &["codex-priority", "codex"],
                    ),
                    (
                        107,
                        "Document the loop",
                        "2026-01-04T12:00:00Z",
                        &["codex", "documentation"],
                    ),
                    (108, "First", "2026-01-04T13:00:00Z", &["good first issue"]),
                    (109, "Second", "2026-01-04T14:00:00Z", &["good first issue"]),
                    (110, "Unlabelled", "2026-01-04T15:00:00Z", &[]),
                    (111, "Unlabelled", "2026-01-04T15:00:00Z", &[]),
                    (112, "Unlabelled", "2026-01-04T15:00:00Z", &[]),
                ],
            ),
            (
                "beta",
                &[
                    (
                        3,
                        "Opened with alpha 101",
                        "2026-01-01T10:00:00Z",
                        &["codex"],
                    ),
                    (
                        4,
                        "Waits on another issue",
                        "2026-01-02T00:00:00Z",
                        &["codex", "codex-blocked"],
                    ),
                    (
                        6,
                        "Waits on the owner",
                        "2026-01-05T00:00:00Z",
                        &["codex-priority", "needs-owner"],
                    ),
                    (
                        8,
                        "Priority without codex",
                        "2026-01-06T00:00:00Z",
                        &["codex-priority"],
                    ),
                    (9, "Unlabelled", "2026-01-04T15:00:00Z", &[]),
                ],
            ),
            (
                "gamma",
                &[
                    (
                        20,
                        "Ready at a head",
                        "2025-12-31T23:00:00Z",
                        &["codex", "codex-ready"],
                    ),
                    (
                        21,
                        "Line one\r\nline two",
                        "2026-01-01T10:00:00Z",
                        &["codex"],
                    ),
                    (22, "Unlabelled", "2026-01-04T15:00:00Z", &[]),
                ],
            ),
        ];
        for (repo, list) in issues {
            let mut r = fx.api.repo(&fx.s.full(repo));
            for &(n, title, created, labels) in list {
                let mut ids = Vec::new();
                for name in labels {
                    let id = match r.labels.iter().find(|(_, l)| l == name) {
                        Some((id, _)) => *id,
                        None => {
                            let id = r.labels.len() as u64 + 1;
                            r.labels.insert(id, (*name).into());
                            id
                        }
                    };
                    ids.push(id);
                }
                let issue = r.issue(n);
                issue.title = title.into();
                issue.created = Some(created.into());
                issue.labels = ids;
            }
            if repo == "beta" {
                for n in [30, 31, 32] {
                    let issue = r.issue(n);
                    issue.created = Some("2026-01-04T15:00:00Z".into());
                    issue.closed_at = Some(format!("{today}T00:00:00Z"));
                }
            }
        }
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn dry_run_once_prints_the_backlog_and_samples() {
        let fx = forgejo_three();
        coord_batch(&fx);
        // A number is a pull request or an issue on one forge: beta#3 is the issue here.
        fx.api.repo(&fx.s.full("beta")).pulls.remove(&3);
        let today = Utc::now().format("%Y-%m-%d").to_string();
        backlog_batch(&fx, &today);
        let gh = crate::exec::ReadOnly(fx.gh.clone());
        let mut out = Vec::new();
        fx.run(Box::pin(run(&gh, &fx.s, None, &ONCE_DRY, &mut out)))
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        // The backlog's issue lists, then intake's.
        let calls: Vec<String> = fx
            .api
            .calls()
            .into_iter()
            .filter(|c| c.path.ends_with("/issues"))
            .map(|c| c.url)
            .collect();
        let intake = calls
            .iter()
            .position(|u| u.contains("state=open&type=issues&since="))
            .unwrap_or_else(|| panic!("{calls:?}"));
        assert!(
            calls[..intake]
                .iter()
                .any(|u| u.contains("state=open&type=issues") && !u.contains("since=")),
            "{calls:?}"
        );
        assert!(!text.contains("[coord] Intake"), "{text}");
        for repo in ["beta", "gamma"] {
            let day = format!(
                "repos/{}/issues?state=all&type=issues&since={today}T00:00:00Z",
                fx.s.full(repo)
            );
            assert!(
                calls[..intake].iter().any(|u| u.contains(&day)),
                "{calls:?}"
            );
        }
        let want = backlog::Backlog::parse(&fixture("backlog-batch.backlog"));
        let got = backlog::Backlog::parse(&text);
        assert_eq!(
            (&got.open, &got.labels, &got.queue),
            (&want.open, &want.labels, &want.queue)
        );
        let samples: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("would write HGL_METRICS/"))
            .collect();
        assert_eq!(samples.len(), 3, "{text}");
        let day = today.replace('-', "");
        assert_eq!(
            samples[1],
            format!("would write HGL_METRICS/beta.{day}: open 5 opened 0 closed 3")
        );
        // The table comes first, then the backlog.
        assert!(text.find("\tdraft\t").unwrap() < text.find("\tpriority\t").unwrap());
    }

    #[tokio::test]
    async fn a_low_allowance_skips_the_backlog() {
        let s = three();
        let low = fixture("coord-batch.json")
            .replace("\"remaining\": 4945", "\"remaining\": 40")
            .replace("2026-01-05T12:55:49Z", "2100-01-01T00:00:00Z");
        let gh = both(&low);
        let mut out = Vec::new();
        run(&gh, &s, None, &ONCE_DRY, &mut out).await.unwrap();
        assert!(
            !gh.calls()
                .iter()
                .any(|c| c.contains("query Backlog") || c.contains("query Intake")),
            "the pull request round set hold: {:?}",
            gh.calls()
        );
        // The allowance is enough for both scheduled scans.
        let gh = both(&fixture("coord-batch.json"));
        run(&gh, &s, None, &ONCE_DRY, &mut Vec::new())
            .await
            .unwrap();
        assert!(gh.calls().iter().any(|c| c.contains("query Backlog")));
        assert!(gh.calls().iter().any(|c| c.contains("query Intake")));
    }

    #[tokio::test]
    async fn a_rate_limited_backlog_round() {
        let s = three();
        let gh = FakeGh::default()
            .on("auth status", "")
            .fail(
                "query Backlog",
                "gh: API rate limit exceeded for user ID 1.",
            )
            .on("graphql", &fixture("coord-batch.json"))
            .on(
                "rate_limit",
                "{\"resources\":{\"graphql\":{\"reset\":4102444800}}}",
            );
        let mut out = Vec::new();
        assert!(matches!(
            run(&gh, &s, None, &ONCE_DRY, &mut out).await,
            Err(Error::RateLimited(_))
        ));
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.ends_with("rate limited: would hold until 2100-01-01T00:00:00Z\n"),
            "{text}"
        );
        assert_eq!(Table::parse(&text).rows.len(), 6, "the table came first");
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn a_failed_backlog_round_fails_once() {
        let fx = forgejo_three();
        coord_batch(&fx);
        fx.api.on(
            Method::Get,
            "issues",
            1,
            Hook::Fail(Reply::new(500, r#"{"message":"Something went wrong"}"#)),
        );
        let e = fx
            .run(Box::pin(run(
                &fx.gh,
                &fx.s,
                None,
                &ONCE_DRY,
                &mut Vec::new(),
            )))
            .await
            .unwrap_err();
        assert!(matches!(&e, Error::Response { .. }), "{e}");
        let backlog = format!("repos/{}/issues", fx.s.full("alpha"));
        assert_eq!(
            fx.api.calls().iter().filter(|c| c.path == backlog).count(),
            1,
            "the round fails at its first backlog read"
        );

        // GitHub fails the same round on a GraphQL `errors` body inside a successful command
        // (a different parse path; hgl-ai#1782).
        let gh = FakeGh::default()
            .on("auth status", "")
            .on(
                "query Backlog",
                "{\"errors\":[{\"message\":\"Something went wrong\"}]}",
            )
            .on("graphql", &fixture("coord-batch.json"));
        let e = Box::pin(run(&gh, &three(), None, &ONCE_DRY, &mut Vec::new()))
            .await
            .unwrap_err();
        assert!(matches!(&e, Error::Response { .. }), "{e}");
        assert_eq!(
            gh.calls()
                .iter()
                .filter(|c| c.contains("query Backlog"))
                .count(),
            1,
            "the round fails at its first backlog read"
        );
    }

    #[tokio::test]
    async fn rate_limited_round() {
        let s = settings();
        let gh = FakeGh::default()
            .on("auth status", "")
            .fail("graphql", "gh: API rate limit exceeded for user ID 1.")
            .on(
                "rate_limit",
                "{\"resources\":{\"graphql\":{\"reset\":4102444800}}}",
            );
        let mut out = Vec::new();
        assert!(matches!(
            run(&gh, &s, None, &ONCE_DRY, &mut out).await,
            Err(Error::RateLimited(_))
        ));
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "rate limited: would hold until 2100-01-01T00:00:00Z\n"
        );
    }

    #[tokio::test]
    async fn signed_out_gh_fails_first() {
        let s = settings();
        let gh = FakeGh::default().fail("auth status", "You are not logged into any GitHub hosts.");
        let o = CoordOpts {
            once: false,
            dry_run: true,
            interval: MIN_INTERVAL,
        };
        let e = run(&gh, &s, None, &o, &mut Vec::new()).await.unwrap_err();
        assert!(
            matches!(&e, Error::Auth(m) if m.contains("gh auth login")),
            "{e}"
        );
        assert_eq!(gh.calls().len(), 1);
    }

    #[test]
    fn alert_notes_validate() {
        let s = settings();
        let a = Alert {
            repo: "alpha".into(),
            number: 11,
            task: Some(7),
            head: "1".repeat(40),
            note: crate::bot::NoteState::Ready,
            finding: true,
            failing: false,
            url: "https://github.com/o/alpha/pull/11".into(),
        };
        let n = alert_note(&s, &a);
        n.validate().unwrap();
        assert_eq!(
            (n.sender.as_str(), n.recipient.as_str(), n.kind),
            ("coord", "controller", Kind::Note)
        );
        assert_eq!((n.repo.as_deref(), n.issue), (Some("alpha"), 11));
        assert!(
            n.body
                .starts_with("[coord] Alert: alpha#7 → PR #11 at 11111111 (ready)")
        );
        assert!(
            n.body
                .contains(&format!("https://github.com/{}/alpha/issues/7", s.owner))
        );
    }
}
