//! Reading the records. Nothing here writes: no hub state, no note, no forge comment.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, NaiveDate, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_owner::Status;
use hgl_ai_proto::build::{Summary, run_key};
use hgl_ai_proto::turns::{TURNS_MAX_AGE, TURNS_PREFIX, TurnRecord};
use hgl_ai_proto::{Role, STREAM_TURNS, Seat, parse_stamp, repo_key};

use super::{
    DayReport, Notes, Pull, Records, Timeline, assemble, day as table, gate_jobs, task_of_ready,
};
use crate::forge::closing::{ClosingKind, find_closing_matches};
use crate::forge::{Forge, Guarded};
use crate::guard::Guard;
use crate::table::{hold_active, parse_time};
use crate::{Error, Result, Settings, invalid, state};

const PAGE: usize = 1000;
/// More turn records, or status reports of two days, than either stream holds.
const READ_ALL: usize = 200_000;

async fn notes(bus: &Bus) -> Result<Notes> {
    let mut notes = Notes::default();
    let mut from = 1;
    while let (page, Some(last)) = bus.read_note_history_page(from, PAGE).await? {
        page.into_iter().for_each(|item| notes.push(item));
        from = last + 1;
    }
    Ok(notes)
}

/// Everything read once. A hub user that may not read the turn records still gets the rest,
/// with those stages `unknown`.
async fn hub(bus: &Bus) -> Result<Records> {
    let since = Utc::now() - TURNS_MAX_AGE - chrono::Duration::days(1);
    let turns = bus
        .history(STREAM_TURNS, &format!("{TURNS_PREFIX}.>"), since, READ_ALL)
        .await;
    let turns_unread = turns.is_err();
    let turns = turns
        .unwrap_or_default()
        .iter()
        .filter_map(|m| serde_json::from_slice::<TurnRecord>(&m.payload).ok())
        .collect();
    let architects: BTreeSet<Seat> = bus
        .hosts()
        .await?
        .into_iter()
        .flat_map(|host| host.seats)
        .filter(|seat| seat.role == Role::Architect)
        .map(|seat| seat.seat)
        .collect();
    Ok(Records {
        notes: notes(bus).await?,
        turns,
        turns_unread,
        runs: BTreeMap::new(),
        architects,
    })
}

/// The task issue a task branch names: `<prefix>q<issue>-…` or the older `<prefix><issue>-…`.
pub(super) fn task_of_branch(prefix: &str, branch: &str) -> Option<u64> {
    let rest = branch.strip_prefix(prefix)?;
    let rest = rest.strip_prefix('q').unwrap_or(rest);
    let (issue, _) = rest.split_once('-')?;
    issue.parse().ok().filter(|n| *n > 0)
}

/// The first issue of this repository that the description closes.
pub(super) fn task_of_body(full: &str, body: &str) -> Option<u64> {
    find_closing_matches(full, body)
        .into_iter()
        .find(|m| {
            m.kind == ClosingKind::Close
                && !m.negated
                && m.issue.full_repo.eq_ignore_ascii_case(full)
        })
        .map(|m| m.issue.number)
}

/// What the forge says about `repo#number`.
async fn forge_pull<F: Forge>(
    forge: &F,
    s: &Settings,
    records: &Records,
    repo: &str,
    number: u64,
) -> Result<Pull> {
    let pr = forge.pull_times(repo, number).await?;
    let task = task_of_branch(&s.branch_prefix, &pr.branch)
        .or_else(|| task_of_ready(&records.notes, repo, number))
        .or_else(|| task_of_body(&s.full(repo), &pr.body));
    let task_opened = match task {
        Some(issue) => forge
            .issue(repo, issue)
            .await?
            .and_then(|issue| issue.created_at)
            .as_deref()
            .and_then(parse_time),
        None => None,
    };
    Ok(Pull {
        repo: repo.to_owned(),
        number,
        head: pr.head,
        task,
        task_opened,
        opened: pr.created_at,
        merged: pr.merged_at,
        changed_lines: pr.changed_lines,
        signoff_required: s.gate_rules(repo).owner_bar,
    })
}

/// Read the kept run records of a pull request's gate builds into `records`.
async fn gate_runs(bus: &Bus, records: &mut Records, repo: &str, pr: u64) -> Result<()> {
    let ids: Vec<String> = gate_jobs(&records.notes, repo, pr)
        .into_iter()
        .map(|(job, _)| job.id)
        .collect();
    for id in ids {
        if let Some(entry) = bus.build_get(&run_key(&id)).await?
            && let Ok(run) = serde_json::from_slice::<Summary>(&entry.value)
            && run.id == id
        {
            records.runs.insert(id, run);
        }
    }
    Ok(())
}

async fn timeline<F: Forge>(
    bus: &Bus,
    forge: &F,
    s: &Settings,
    records: &mut Records,
    repo: &str,
    number: u64,
) -> Result<Timeline> {
    let forge = Guarded::new(forge, Guard::new(Some(bus), None));
    let pull = forge_pull(&forge, s, records, repo, number).await?;
    gate_runs(bus, records, repo, number).await?;
    Ok(assemble(s, &pull, records))
}

/// One pull request's stage times.
pub async fn pull<F: Forge>(
    bus: &Bus,
    forge: &F,
    s: &Settings,
    repo: &str,
    number: u64,
) -> Result<Timeline> {
    let mut records = hub(bus).await?;
    timeline(bus, forge, s, &mut records, repo, number).await
}

/// The pull requests `landed.log` has within a day of `day`: the forge's merge time then
/// decides which merged on it.
pub(super) fn landed_near(
    log: &str,
    repos: &[String],
    day: NaiveDate,
    date: impl Fn(DateTime<Utc>) -> NaiveDate,
) -> Vec<(String, u64)> {
    let mut seen = BTreeSet::new();
    log.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let at = parse_stamp(fields.next()?)?;
            let repo = fields.next()?;
            let pr: u64 = fields.next()?.strip_prefix('#')?.parse().ok()?;
            let configured = repos.iter().find(|r| repo_key(r) == repo_key(repo))?;
            ((date(at) - day).num_days().abs() <= 1 && pr > 0).then(|| (configured.clone(), pr))
        })
        .filter(|pull| seen.insert(pull.clone()))
        .collect()
}

/// The table for the pull requests merged on `day`, a date in the owner's time zone.
pub async fn day<F: Forge>(
    bus: &Bus,
    forge_for: impl Fn(&str) -> std::result::Result<F, Box<Error>>,
    s: &Settings,
    zone: hgl_ai_config::OwnerTimeZone,
    day: NaiveDate,
) -> Result<DayReport> {
    let log = bus
        .state_get(state::KEY_LANDED)
        .await?
        .map(|entry| entry.value)
        .unwrap_or_default();
    let landed = landed_near(&log, &s.repos, day, |at| zone.date(at));
    let mut records = hub(bus).await?;
    let mut timelines = Vec::new();
    let mut unread = Vec::new();
    for (repo, number) in landed {
        let found = match forge_for(&repo) {
            Ok(forge) => timeline(bus, &forge, s, &mut records, &repo, number).await,
            Err(e) => Err(*e),
        };
        match found {
            Ok(t) if t.merged_at.is_some_and(|at| zone.date(at) == day) => timelines.push(t),
            Ok(_) => {}
            Err(
                e @ (Error::Bus(_) | Error::Auth(_) | Error::Held { .. } | Error::RateLimited(_)),
            ) => return Err(e),
            Err(_) => unread.push(format!("{repo}#{number}")),
        }
    }
    if timelines.is_empty() && !unread.is_empty() {
        // A forge that answers for none of them: no table, so a later report tries again.
        return Err(invalid("no pull request of that day could be read"));
    }
    let mut report = table::report(day, zone.name(), &timelines, unread);
    report.admission = hgl_ai_build_client::store::admission_stats(bus, |at| zone.date(at) == day)
        .await
        .ok();
    let window = hgl_ai_build_client::flakes::Window::ThroughDay(day, zone);
    if !window.covered(Utc::now()) {
        report.flake_notice = Some("Step flake rates incomplete for this seven-day window.");
    } else {
        let included = |name: &str| s.repos.iter().any(|repo| repo_key(repo) == repo_key(name));
        match hgl_ai_build_client::flakes::rates_where(bus, window, included).await {
            Ok(rows) => {
                report.flaky_steps = rows.into_iter().filter(|r| r.move_to_integration).collect()
            }
            Err(_) => report.flake_notice = Some("Step flake rates unavailable."),
        }
    }
    Ok(report)
}

/// Whether one of `reports` is the controller's and already has the table for `day`.
pub(super) fn carried(reports: &[(u64, Status)], controller: &Seat, day: NaiveDate) -> bool {
    let heading = DayReport::heading(day);
    reports.iter().any(|(_, report)| {
        report.sender == *controller && report.body.lines().any(|line| line.starts_with(&heading))
    })
}

/// Yesterday's table for the controller's status report, when no report since carries it
/// (hgl-ai#1740). `None`: already carried, or the forge is held. A table is carried once,
/// so one missing any pull request is an error: the next report reads the day again.
pub async fn status_section<F: Forge>(
    bus: &Bus,
    forge_for: impl Fn(&str) -> std::result::Result<F, Box<Error>>,
    s: &Settings,
    zone: hgl_ai_config::OwnerTimeZone,
    now: DateTime<Utc>,
) -> Result<Option<String>> {
    let yesterday = zone
        .date(now)
        .pred_opt()
        .ok_or_else(|| invalid("no day before today"))?;
    // A table for yesterday can only have been posted today.
    let since = now - chrono::Duration::days(2);
    let reports = hgl_ai_owner::statuses(bus, since, READ_ALL)
        .await
        .map_err(|_| invalid("could not read the earlier status reports"))?;
    let held = bus
        .state_get(state::KEY_HOLD)
        .await?
        .is_some_and(|hold| hold_active(&hold.value, now));
    if carried(&reports, &s.controller, yesterday) || held {
        return Ok(None);
    }
    let report = day(bus, forge_for, s, zone, yesterday).await?;
    if !report.unread.is_empty() {
        return Err(invalid(format!(
            "not readable: {}",
            report.unread.join(", ")
        )));
    }
    Ok(Some(report.render()))
}
