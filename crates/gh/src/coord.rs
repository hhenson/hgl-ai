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

use std::io::Write;
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_proto::{Kind, Note, utc_now_stamp};
use serde_json::Value;
use tracing::Instrument;

use crate::backlog::{self, BACKLOG_EVERY};
use crate::exec::{self, Gh};
use crate::meter;
use crate::routing;
use crate::table::{self, Alert, HoldChange, PrInfo, RateLimit, Row, Table};
use crate::{Error, Result, Settings, intake, state, store};

mod alerts;
mod conflicts;
mod harvest;
mod idle;
mod tiers;

/// The shortest interval between rounds (docs/protocol.md §8).
pub const MIN_INTERVAL: Duration = Duration::from_secs(300);
/// `HGL_STATE` key of the alerts not sent yet: a JSON array of their notes.
pub const KEY_UNSENT: &str = "coord.alerts";

#[derive(Debug, Clone)]
pub struct CoordOpts {
    pub once: bool,
    /// Print the planned writes and notes without changing hub state.
    pub dry_run: bool,
    pub interval: Duration,
}

/// One round's read: the pull requests, the allowance, and repositories with no answer.
pub async fn round<G: Gh>(gh: &G, s: &Settings) -> Result<(Vec<PrInfo>, RateLimit, Vec<String>)> {
    parse_batch(s, &read_batch(gh, s).await?)
}

async fn read_batch(gh: &impl Gh, s: &Settings) -> Result<Value> {
    let q = table::batch_query(s.repos.len());
    let mut vars = vec![("owner".to_string(), s.owner.clone())];
    for (i, r) in s.repos.iter().enumerate() {
        vars.push((format!("r{i}"), r.clone()));
    }
    let vars: Vec<(&str, String)> = vars.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let mut pages = exec::graphql_pages(gh, &q, &vars, false, Some(s.hold_below)).await?;
    let mut batch = pages.remove(0);
    let mut cost = table::parse_rate(&batch["data"])?.cost;
    for (i, repo) in s.repos.iter().enumerate() {
        if !s.train_allowed(repo) {
            continue;
        }
        let path = format!("/data/r{i}/pullRequests");
        let Some(prs) = batch.pointer(&path) else {
            continue;
        };
        if prs
            .pointer("/pageInfo/hasNextPage")
            .and_then(Value::as_bool)
            != Some(true)
        {
            continue;
        }
        table::parse_rate(&batch["data"])?.before_next_page(s.hold_below)?;
        let cursor = prs
            .pointer("/pageInfo/endCursor")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Invalid("missing open PR page cursor".into()))?;
        let vars = [
            ("owner", s.owner.clone()),
            ("r0", repo.clone()),
            ("endCursor", cursor.into()),
        ];
        let pages =
            exec::graphql_pages(gh, &table::batch_query(1), &vars, true, Some(s.hold_below))
                .await?;
        for page in pages {
            let next = page
                .pointer("/data/r0/pullRequests/nodes")
                .and_then(Value::as_array)
                .ok_or_else(|| Error::Invalid("missing open PR page".into()))?;
            let nodes = batch
                .pointer_mut(&path)
                .and_then(|prs| prs["nodes"].as_array_mut())
                .ok_or_else(|| Error::Invalid("missing open PR list".into()))?;
            nodes.extend_from_slice(next);
            batch["data"][format!("r{i}")]["pullRequests"]["pageInfo"] =
                page["data"]["r0"]["pullRequests"]["pageInfo"].clone();
            cost += table::parse_rate(&page["data"])?.cost;
            batch["data"]["rateLimit"] = page["data"]["rateLimit"].clone();
        }
    }
    batch["data"]["rateLimit"]["cost"] = cost.into();
    Ok(batch)
}

fn parse_batch(s: &Settings, batch: &Value) -> Result<(Vec<PrInfo>, RateLimit, Vec<String>)> {
    table::parse_batch(
        batch,
        &s.repos,
        &s.review_bot,
        &s.note_authors,
        &s.owner,
        &utc_now_stamp(),
    )
}

/// The GraphQL reset time from the REST `rate_limit` endpoint (it costs nothing), when a
/// round was refused and gave none.
pub async fn graphql_reset<G: Gh>(gh: &G) -> Option<DateTime<Utc>> {
    let v: Value = exec::get(gh, "rate_limit").await.ok()?;
    let epoch = v.pointer("/resources/graphql/reset")?.as_i64()?;
    Utc.timestamp_opt(epoch, 0).single()
}

fn alert_note(s: &Settings, a: &Alert) -> Note {
    let mut body = a.body();
    if let Some(task) = a.task {
        body.push_str(&format!(
            "https://github.com/{}/{}/issues/{task}\n",
            s.owner, a.repo
        ));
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
async fn write_hold(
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
    batch: &Value,
    pending: &mut Vec<alerts::Entry>,
) -> Result<()> {
    let (previous_table, revision) = b
        .state_get(state::KEY_PRS)
        .await?
        .map_or_else(Default::default, |e| (e.value, e.revision));
    let prev = Table::parse(&previous_table).rows;
    let trees = b.trees().await?;
    let queue = alerts::stage(
        b,
        s,
        pending,
        &table::alerts(&prev, infos, &trees),
        revision,
    )
    .await?;
    let mut rendered = t.render();
    for (repo, issue, pr) in table::task_prs(&trees, infos) {
        rendered.push_str(&format!("# taskpr\t{repo}\t{issue}\t{pr}\n"));
    }
    for (index, repo) in s
        .repos
        .iter()
        .enumerate()
        .filter(|(_, repo)| s.train_allowed(repo))
    {
        // Only a complete observation may suppress the next idle train tick.
        let prs = &batch["data"][format!("r{index}")]["pullRequests"];
        if prs["pageInfo"]["hasNextPage"] == false
            && prs["nodes"].as_array().is_some_and(|nodes| {
                let rows = infos.iter().filter(|i| &i.row.repo == repo);
                rows.clone().count() == nodes.len()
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
            let current = car.zip(info).is_some_and(|(car, info)| {
                car.head == info.row.head
                    && info.ready_at.is_some()
                    && matches!(
                        info.note,
                        Some(crate::bot::NoteState::Ready | crate::bot::NoteState::Approved)
                    )
            });
            let status = if car.is_some_and(|car| car.asked.is_some()) {
                "conflict"
            } else if current {
                "ready"
            } else if info.is_some_and(|info| {
                info.ready_at.is_some()
                    && matches!(
                        info.note,
                        Some(crate::bot::NoteState::Ready | crate::bot::NoteState::Approved)
                    )
            }) {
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
    match Box::pin(crate::pipeline::lines(b, s, infos, batch, &previous_table)).await {
        Ok(lines) => rendered.push_str(&lines),
        Err(e) => {
            tracing::warn!("the landing pipeline stays as it was: {e}");
            rendered.push_str(&crate::pipeline::carried(&previous_table, s));
        }
    }
    b.state_update(state::KEY_PRS, &rendered, revision).await?;
    queue.drain(b, s).await
}

async fn retry_alerts(bus: Option<&Bus>, s: &Settings) -> Result<()> {
    if let Some(b) = bus {
        alerts::Queue::load(b).await?.drain(b, s).await?;
    }
    Ok(())
}

/// A refused round: `hold` until the reset time (written, or printed in a dry run).
async fn on_rate_limit<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: Option<&Bus>,
    last_rate: Option<&RateLimit>,
    msg: &str,
    now: DateTime<Utc>,
    out: &mut impl Write,
) -> String {
    let v = table::hold_on_limit(graphql_reset(gh).await, last_rate, now);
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
async fn hold_incomplete(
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
    let r = match backlog::read(gh, s, now).await {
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
    let reading = match intake::read(gh, s, from).await {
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
    if let Err(auth) = exec::check_auth(gh).await {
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
    let mut last_rate: Option<RateLimit> = None;
    let mut last_backlog: Option<Instant> = None;
    let mut last_intake: Option<Instant> = None;
    loop {
        let now = Utc::now();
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
            if let Err(e) = retry_alerts(bus, s).await {
                if o.once {
                    return Err(e);
                }
                tracing::warn!("retrying coordinator alerts: {e}");
            }
            if o.once {
                return Ok(());
            }
            let until = table::parse_time(h.split_whitespace().next().unwrap_or(""))
                .and_then(|t| (t - now).to_std().ok())
                .unwrap_or(o.interval);
            tokio::time::sleep(until.min(o.interval).max(Duration::from_secs(30))).await;
            continue;
        }
        let read = async {
            let batch = meter::stage("batch", read_batch(gh, s)).await?;
            let (infos, rate, missing) = parse_batch(s, &batch)?;
            Ok((batch, infos, rate, missing))
        }
        .await;
        if read.is_err()
            && let Err(e) = retry_alerts(bus, s).await
        {
            tracing::warn!("retrying coordinator alerts: {e}");
        }
        match read {
            Ok((batch, infos, rate, missing)) => {
                for m in &missing {
                    tracing::warn!("{}: no answer for this repository", s.full(m));
                }
                let change = table::hold_after(&rate, s.hold_below, hold.as_deref(), now);
                let mut scan_error = None;
                let conflicts = if matches!(change, HoldChange::Set(_)) {
                    None
                } else {
                    match meter::stage(
                        "conflicts",
                        conflicts::survey(gh, s, &batch, &mut conflict_cache),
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
                        let published = publish(b, s, &t, &infos, &batch, &mut pending).await;
                        let held = write_hold(b, s, &change, &rate, hold.as_deref()).await;
                        let res = published.and(held);
                        if let Err(e) = res {
                            if o.once {
                                return Err(e);
                            }
                            tracing::warn!("writing the round to the hub: {e}");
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
                if let Some(Error::RateLimited(m)) = scan_error {
                    hold = Some(
                        on_rate_limit(gh, s, bus, last_rate.as_ref(), &m, Utc::now(), out).await,
                    );
                    if o.once {
                        return Err(Error::RateLimited(m));
                    }
                } else if let Some(error) = scan_error {
                    tracing::warn!("checking PR conflicts: {error}");
                }
                if let Some(b) = bus
                    && !hold
                        .as_deref()
                        .is_some_and(|h| table::hold_active(h, Utc::now()))
                {
                    match meter::stage("tiers", tiers::round(gh, s, b, &infos)).await {
                        Err(Error::RateLimited(m)) => {
                            hold = Some(
                                on_rate_limit(gh, s, bus, last_rate.as_ref(), &m, Utc::now(), out)
                                    .await,
                            );
                            if o.once {
                                return Err(Error::RateLimited(m));
                            }
                        }
                        Err(m @ Error::Held { .. }) => tracing::info!("{m}"),
                        Err(e) if o.once => return Err(e),
                        Err(e) => tracing::warn!("applying Ready review tiers: {e}"),
                        Ok(()) => {}
                    }
                }
                if let Some(b) = bus
                    && !hold
                        .as_deref()
                        .is_some_and(|h| table::hold_active(h, Utc::now()))
                {
                    match meter::stage(
                        "routing",
                        Box::pin(routing::round_with(gh, s, b, &infos, judgement)).instrument(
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
                                return Err(Error::RateLimited(m));
                            }
                        }
                        Err(e) if o.once => return Err(e),
                        Err(e) => tracing::warn!("routing review notes: {e}"),
                        Ok(()) => {}
                    }
                }
                if bus.is_some()
                    && !hold
                        .as_deref()
                        .is_some_and(|h| table::hold_active(h, Utc::now()))
                {
                    meter::stage("train", train()).await;
                }
            }
            Err(Error::GraphqlReserve(rate)) => {
                hold = Some(hold_incomplete(bus, s, &rate, out).await?);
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
                match meter::stage(
                    "backlog",
                    backlog_round(gh, s, bus, &mut hold, &mut last_rate, out),
                )
                .await
                {
                    Ok(()) => last_backlog = Some(started),
                    Err(e @ Error::Auth(_)) => return Err(e),
                    Err(e) if o.once => return Err(e),
                    Err(e) => tracing::warn!("backlog round failed: {e}"),
                }
            }
        }
        let now = Utc::now();
        if let Some(b) = bus
            && let Err(e) = idle::round(
                b,
                s,
                now,
                o.interval,
                !hold.as_deref().is_some_and(|h| table::hold_active(h, now)),
            )
            .await
        {
            if o.once {
                return Err(e);
            }
            tracing::warn!("checking for idle implementation seats: {e}");
        }
        let started = Instant::now();
        if backlog::due(last_intake, started, BACKLOG_EVERY)
            && !hold
                .as_deref()
                .is_some_and(|h| table::hold_active(h, Utc::now()))
        {
            match meter::stage(
                "intake",
                intake_round(gh, s, bus, &mut hold, &mut last_rate, out),
            )
            .await
            {
                Ok(true) => last_intake = Some(started),
                Ok(false) => {}
                Err(e @ Error::Auth(_)) => return Err(e),
                Err(e) if o.once => return Err(e),
                Err(e) => tracing::warn!("intake round failed: {e}"),
            }
        }
        if let Some(b) = bus
            && !hold
                .as_deref()
                .is_some_and(|h| table::hold_active(h, Utc::now()))
            && let Err(e) = harvest::round(b, s, Utc::now()).await
        {
            if o.once {
                return Err(e);
            }
            tracing::warn!("scheduling the pre-check harvest: {e}");
        }
        meter::log_report(12);
        if o.once {
            return Ok(());
        }
        tokio::time::sleep(o.interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::fake::FakeGh;
    use crate::testutil::{empty_intake, fixture, settings};

    fn three() -> Settings {
        let mut s = settings();
        s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
        s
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
    async fn dry_run_once_prints_the_table() {
        let s = three();
        let gh = crate::exec::ReadOnly(both(&fixture("coord-batch.json")));
        let mut out = Vec::new();
        run(&gh, &s, None, &ONCE_DRY, &mut out).await.unwrap();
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
        assert_eq!(got.rate, want.rate);
        let call = &gh.0.calls()[1];
        assert!(
            call.contains("-f owner=hhenson") && call.contains("-f r2=gamma"),
            "{call}"
        );
    }

    #[tokio::test]
    async fn dry_run_once_prints_the_backlog_and_samples() {
        let s = three();
        let gh = crate::exec::ReadOnly(both(&fixture("coord-batch.json")));
        let mut out = Vec::new();
        run(&gh, &s, None, &ONCE_DRY, &mut out).await.unwrap();
        let text = String::from_utf8(out).unwrap();
        let calls = gh.0.calls();
        assert_eq!(calls.len(), 4, "{calls:?}");
        assert!(calls[2].contains("query=query Backlog("), "{}", calls[2]);
        assert!(calls[3].contains("query=query Intake("), "{}", calls[3]);
        assert!(!text.contains("[coord] Intake"), "{text}");
        let today = Utc::now().format("%Y-%m-%d").to_string();
        assert!(
            calls[2].contains(&format!(
                "-f opened1=repo:hhenson/beta is:issue created:{today}"
            )) && calls[2].contains(&format!(
                "-f closed2=repo:hhenson/gamma is:issue closed:{today}"
            )),
            "{}",
            calls[2]
        );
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
    async fn a_failed_backlog_round_fails_once() {
        let s = three();
        let gh = FakeGh::default()
            .on("auth status", "")
            .on(
                "query Backlog",
                "{\"errors\":[{\"message\":\"Something went wrong\"}]}",
            )
            .on("graphql", &fixture("coord-batch.json"));
        let e = run(&gh, &s, None, &ONCE_DRY, &mut Vec::new())
            .await
            .unwrap_err();
        assert!(matches!(&e, Error::Response { .. }), "{e}");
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
