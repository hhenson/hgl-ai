//! Hourly gate speed from retained run summaries and the requests that identify gates.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use futures::{StreamExt, TryStreamExt, stream};
use hgl_ai_build_client::store;
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::build::{
    BUILD_VERSION, BuildCompletion, BuildJob, BuildStatus, CompletionProvenance, Platform,
    RunRecord, Summary, builder_label, check_repo, completion_delivery_key, completion_digest,
    is_builder_inbox, run_key, verdict_platform,
};
use hgl_ai_proto::{
    Kind, Note, STREAM_NOTES, SUBJECT_PREFIX, Seat, check_publisher, parse_stamp, utc_stamp,
};
use serde::Serialize;

use crate::tier::LANDING_REPO;
use crate::{Result, invalid};

const PLATFORMS: [Platform; 2] = [Platform::Linux, Platform::Macos];
const TARGET_MS: u64 = 15 * 60 * 1_000;
const REQUEST_GRACE: TimeDelta = TimeDelta::minutes(5);

#[derive(Clone, Copy, Debug)]
pub struct Windows {
    previous_start: DateTime<Utc>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
}

impl Windows {
    pub fn new(end: DateTime<Utc>, since: Duration) -> Result<Self> {
        let width = TimeDelta::from_std(since)
            .ok()
            .filter(|d| !d.is_zero())
            .ok_or_else(|| invalid("--since must be a positive duration"))?;
        let start = end.checked_sub_signed(width);
        let previous_start = start.and_then(|t| t.checked_sub_signed(width));
        match (start, previous_start) {
            (Some(start), Some(previous_start)) => Ok(Self {
                previous_start,
                start,
                end,
            }),
            _ => Err(invalid("--since exceeds the timestamp range")),
        }
    }

    // A completion exactly on an hour boundary belongs to the hour ending there.
    fn contains(self, ended: DateTime<Utc>) -> bool {
        self.previous_start < ended && ended <= self.end
    }
}

#[derive(Debug, Serialize)]
pub struct Report {
    previous_start: DateTime<Utc>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    target_ms: u64,
    coverage: Coverage,
    freeze_lift: Option<bool>,
    rows: Vec<Row>,
}

#[derive(Debug, Default, Serialize)]
struct Coverage {
    unreadable_rows: usize,
    missing_requests: usize,
    missing_runs: usize,
    legacy_runs: usize,
    pending_runs: usize,
    historical_gap: bool,
    scan_changed: bool,
    complete: bool,
}

#[derive(Debug, Serialize)]
struct Row {
    repo: String,
    platform: Platform,
    current: Stats,
    previous: Stats,
}

#[derive(Debug, Default, Serialize)]
struct Stats {
    count: usize,
    median_ms: Option<f64>,
    p90_ms: Option<u64>,
    hosts: BTreeSet<String>,
}

fn repositories(release_repo: &str) -> Vec<&str> {
    let mut repos = vec![release_repo];
    if !release_repo.eq_ignore_ascii_case(LANDING_REPO) {
        repos.push(LANDING_REPO);
    }
    repos
}

fn row_index(run: &Summary, repos: &[&str]) -> Option<usize> {
    let repo = repos
        .iter()
        .position(|repo| repo.eq_ignore_ascii_case(&run.repo))?;
    let platform = PLATFORMS.iter().position(|&p| p == run.platform)?;
    Some(repo * PLATFORMS.len() + platform)
}

fn completion(run: &Summary) -> Option<DateTime<Utc>> {
    (run.builder_job
        && run.reused.is_none()
        && matches!(run.status, BuildStatus::Pass | BuildStatus::Fail))
    .then(|| run.ended_at.as_deref().and_then(parse_stamp))
    .flatten()
}

fn build_job(note: &Note) -> Option<BuildJob> {
    if note.kind != Kind::Build || !is_builder_inbox(&note.recipient) {
        return None;
    }
    let job: BuildJob = serde_json::from_str(&note.body).ok()?;
    job.check(note).is_ok().then_some(job)
}

fn matches_run(job: &BuildJob, run: &Summary) -> bool {
    job.repo == run.repo
        && Some(job.issue) == run.issue
        && Some(job.head.as_str()) == run.head.as_deref()
        && job.base == run.base
        && job
            .verdict
            .as_deref()
            .is_none_or(|name| verdict_platform(name) == Some(run.platform))
}

fn submitted_at(id: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(id.get(..15)?, "%Y%m%d-%H%M%S")
        .ok()
        .map(|t| t.and_utc())
}

fn possible_gate_run(run: &Summary) -> bool {
    run.base.is_some() && run.issue.is_some_and(|issue| issue > 0) && run.reused.is_none()
}

fn malformed_could_matter(bytes: &[u8], repos: &[&str], windows: Windows) -> bool {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return true;
    };
    v["repo"]
        .as_str()
        .is_none_or(|name| repos.iter().any(|r| r.eq_ignore_ascii_case(name)))
        && v["platform"].as_str() != Some("windows")
        && v["builder_job"].as_bool() != Some(false)
        && v["ended_at"]
            .as_str()
            .and_then(parse_stamp)
            .is_none_or(|end| windows.contains(end))
}

/// The surviving run CAS binds the completion bytes to this execution. An orphan completion
/// from a run that lost the publication race cannot establish gate provenance.
async fn proved_completion(
    bus: &Bus,
    id: &str,
    proof: &CompletionProvenance,
) -> hgl_ai_bus::Result<Option<BuildCompletion>> {
    let Some(entry) = bus
        .build_get(&completion_delivery_key(proof.delivery))
        .await?
    else {
        return Ok(None);
    };
    if entry.revision != proof.completion_rev || completion_digest(&entry.value) != proof.digest {
        return Ok(None);
    }
    let Ok(completion) = serde_json::from_slice::<BuildCompletion>(&entry.value) else {
        return Ok(None);
    };
    if completion.delivery != proof.delivery
        || completion.check().is_err()
        || completion.job.id != id
        || completion.summary.v != BUILD_VERSION
        || !matches_run(&completion.job, &completion.summary)
        || bus.build_movement(id).await?.is_some_and(|movement| {
            !movement.owns_delivery(&completion.job, &completion.summary.host, proof.delivery)
        })
    {
        return Ok(None);
    }
    Ok(Some(completion))
}

struct Delivery {
    job: BuildJob,
    inbox: Seat,
    seq: u64,
    at: DateTime<Utc>,
}

/// A retained request can identify builder evidence independently of the run row.
/// Only the owning delivery's execution can supply a timing sample.
async fn delivered_run<'a>(
    bus: &Bus,
    windows: Windows,
    deliveries: &'a [Delivery],
) -> Result<Option<(Summary, &'a Delivery)>> {
    let mut outside_window = None;
    for delivery in deliveries.iter().rev() {
        let Some(host) = builder_label(&delivery.inbox) else {
            continue;
        };
        if let Some((run, _)) = store::completion_result(bus, host, &delivery.job, delivery.seq)
            .await
            .map_err(crate::store_err)?
            && run.v == BUILD_VERSION
            && possible_gate_run(&run)
            && run.builder_job
            && !run.worktree
            && matches!(run.status, BuildStatus::Pass | BuildStatus::Fail)
            && matches_run(&delivery.job, &run)
        {
            if completion(&run).is_none_or(|end| windows.contains(end)) {
                return Ok(Some((run, delivery)));
            }
            outside_window.get_or_insert((run, delivery));
        }
    }
    Ok(outside_window)
}

/// A builder binds its refusal before publishing the run or ACKing the request.
/// The create-once result rules out a recoverable sample for this delivery even
/// when an older delivery keeps the durable's contiguous ACK floor behind it.
async fn refused(bus: &Bus, delivery: &Delivery, label: &str) -> hgl_ai_bus::Result<bool> {
    let completion = bus
        .build_get(&completion_delivery_key(delivery.seq))
        .await?
        .and_then(|entry| serde_json::from_slice::<BuildCompletion>(&entry.value).ok());
    Ok(completion.is_some_and(|completion| {
        completion.delivery == delivery.seq
            && completion.job == delivery.job
            && completion.summary.host == label
            && completion.summary.builder_job
            && completion.summary.status == BuildStatus::NotRun
            && matches_run(&delivery.job, &completion.summary)
            && completion.check().is_ok()
    }))
}

async fn builder_ack_floor(
    bus: &Bus,
    inbox: &Seat,
    ack_floors: &mut HashMap<Seat, u64>,
) -> hgl_ai_bus::Result<u64> {
    if let Some(&floor) = ack_floors.get(inbox) {
        return Ok(floor);
    }
    let floor = match bus.inbox_info(inbox).await {
        Ok(info) if info.filter_subjects.contains(&inbox.subject()) => info.ack_floor,
        Ok(_) | Err(BusError::ConsumerNotFound(_)) => 0,
        Err(e) => return Err(e),
    };
    ack_floors.insert(inbox.clone(), floor);
    Ok(floor)
}

/// A request in retained history can already have been ACKed. A builder durable's
/// floor and builder-bound refusal are independent evidence about recovery.
async fn can_recover(
    bus: &Bus,
    id: &str,
    orphan: bool,
    oldest: DateTime<Utc>,
    deliveries: &[&Delivery],
    ack_floors: &mut HashMap<Seat, u64>,
) -> hgl_ai_bus::Result<bool> {
    if deliveries.is_empty() {
        return Ok(false);
    }
    let movement = bus.build_movement(id).await?;
    for delivery in deliveries {
        let Some(label) = builder_label(&delivery.inbox) else {
            continue;
        };
        if delivery.at < oldest
            || movement
                .as_ref()
                .is_some_and(|m| !m.owns_delivery(&delivery.job, label, delivery.seq))
        {
            continue;
        }
        if !orphan {
            return Ok(true);
        }
        let floor = builder_ack_floor(bus, &delivery.inbox, ack_floors).await?;
        if delivery.seq > floor && !refused(bus, delivery, label).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Read the same retained run records as `build list`. Look up the actual gate jobs:
/// a base and a PR number also occur on non-gating iteration builds.
pub async fn read(
    bus: &Bus,
    windows: Windows,
    observed_at: DateTime<Utc>,
    release_repo: &str,
) -> Result<Report> {
    check_repo(release_repo)
        .map_err(|_| invalid("invalid [github.release].repo for gate speed"))?;
    let repos = repositories(release_repo);
    let keys = bus.build_keys("run.").await?;
    let oldest_request = observed_at - hgl_ai_bus::NOTES_MAX_AGE;
    let mut coverage = Coverage {
        historical_gap: oldest_request > windows.previous_start
            || (keys.len() >= store::RUN_RETENTION
                && keys
                    .get(keys.len().saturating_sub(store::RUN_RETENTION))
                    .and_then(|k| submitted_at(k.trim_start_matches("run.")))
                    .is_none_or(|first| first > windows.previous_start)),
        complete: true,
        ..Coverage::default()
    };
    let mut reads = stream::iter(keys.iter().map(|key| async move {
        let id = key.strip_prefix("run.").expect("run inventory key prefix");
        let Some(entry) = bus.build_get(key).await? else {
            return Ok((id, None));
        };
        let record = serde_json::from_slice::<RunRecord>(&entry.value).ok();
        let reference = match &record {
            Some(record) => record.completion.clone(),
            None => serde_json::from_slice::<serde_json::Value>(&entry.value)
                .ok()
                .and_then(|v| serde_json::from_value(v["completion"].clone()).ok()),
        };
        let proof = match reference {
            Some(reference) => proved_completion(bus, id, &reference).await,
            None => Ok(None),
        };
        Ok::<_, BusError>((id, Some((entry, record, proof))))
    }))
    .buffer_unordered(32);
    // A usable row can account for a retained request without contributing a sample.
    let mut inventory = HashMap::new();
    let mut unproved = BTreeMap::new();
    let mut unreadable = BTreeSet::new();
    let mut runs = Vec::new();
    while let Some((id, evidence)) = reads.try_next().await? {
        let Some((entry, record, proof)) = evidence else {
            coverage.scan_changed = true;
            continue;
        };
        let proved = match proof {
            Ok(proved) => proved,
            Err(BusError::InvalidBuildMovement { .. }) => {
                coverage.unreadable_rows += usize::from(unreadable.insert(id));
                coverage.complete &= !malformed_could_matter(&entry.value, &repos, windows);
                None
            }
            Err(e) => return Err(e.into()),
        };
        if proved.is_none() {
            unproved.insert(id, entry.revision);
        }
        if let Some(BuildCompletion { summary, job, .. }) = proved {
            let relevant =
                row_index(&summary, &repos).is_some() && summary.builder_job && !summary.worktree;
            let in_window = completion(&summary).is_none_or(|end| windows.contains(end));
            if record.is_none_or(|r| r.summary != summary || r.handoff.is_some()) {
                coverage.unreadable_rows += usize::from(unreadable.insert(id));
                coverage.complete &= !(relevant && job.verdict.is_some() && in_window
                    || malformed_could_matter(&entry.value, &repos, windows));
            }
            if relevant {
                if in_window {
                    include_gate(&mut runs, &mut coverage, summary.clone(), &job, true);
                }
                inventory.insert(id, (summary, true));
            }
        } else if let Some(record) =
            record.filter(|r| id == r.summary.id && r.summary.v == BUILD_VERSION)
        {
            let run = record.summary;
            if row_index(&run, &repos).is_some() && run.builder_job && !run.worktree {
                inventory.insert(id, (run, false));
            }
        } else {
            coverage.unreadable_rows += usize::from(unreadable.insert(id));
            coverage.complete &= !malformed_could_matter(&entry.value, &repos, windows);
        }
    }
    let mut candidates = HashMap::new();
    for (&id, (run, proved)) in &inventory {
        if *proved || !possible_gate_run(run) {
            continue;
        }
        // A saved result of this execution can predate the confirmed orphan stop.
        // Later windows cannot contain such a result, even if the stop row survives.
        if store::is_orphan_stop(run)
            && run
                .ended_at
                .as_deref()
                .and_then(parse_stamp)
                .is_some_and(|stop| stop <= windows.previous_start)
        {
            continue;
        }
        let pending = awaiting_terminal(run);
        if pending && parse_stamp(&run.started_at).is_some_and(|at| at > windows.end) {
            continue;
        }
        if !pending && !matches!(run.status, BuildStatus::Pass | BuildStatus::Fail) {
            continue;
        }
        if !pending && completion(run).is_some_and(|ended| !windows.contains(ended)) {
            continue;
        }
        candidates.insert(id, run);
    }
    // A delivery can carry an in-window completion even when its run row claims
    // otherwise. Look back to submission for unproved rows before trusting their timing.
    let mut missing_deliveries = HashMap::new();
    let mut deliveries: HashMap<String, Vec<Delivery>> = HashMap::new();
    let mut legacy_jobs = HashMap::new();
    let since = (unproved
        .keys()
        .find_map(|id| submitted_at(id))
        .map_or(windows.previous_start, |at| at.min(windows.previous_start))
        - REQUEST_GRACE)
        .max(oldest_request);
    let request_cutoff = windows.end + REQUEST_GRACE;
    bus.history_find(
        STREAM_NOTES,
        &format!("{SUBJECT_PREFIX}.*"),
        since,
        |message| {
            if message.time > request_cutoff {
                return true;
            }
            if let Ok(note) = serde_json::from_slice::<Note>(&message.payload)
                && message.subject == note.recipient.subject()
                && let Some(job) = build_job(&note)
            {
                let gate = repos.iter().any(|r| r.eq_ignore_ascii_case(&job.repo))
                    && job
                        .verdict
                        .as_deref()
                        .and_then(verdict_platform)
                        .is_some_and(|p| PLATFORMS.contains(&p));
                if gate && unproved.contains_key(job.id.as_str()) {
                    deliveries
                        .entry(job.id.clone())
                        .or_default()
                        .push(Delivery {
                            inbox: note.recipient,
                            seq: message.seq,
                            at: message.time,
                            job: job.clone(),
                        });
                }
                if inventory
                    .get(job.id.as_str())
                    .is_some_and(|(run, _)| matches_run(&job, run))
                {
                    if candidates
                        .get(job.id.as_str())
                        .is_some_and(|run| !awaiting_terminal(run) || job.verdict.is_none())
                    {
                        candidates.remove(job.id.as_str());
                        legacy_jobs.insert(job.id.clone(), job);
                    }
                } else if windows.contains(message.time) && gate {
                    missing_deliveries.insert(message.seq, job.id);
                }
            }
            false
        },
    )
    .await?;
    let mut ack_floors = HashMap::new();
    let mut recovered =
        stream::iter(deliveries.iter().map(|(id, known)| async move {
            (id.as_str(), delivered_run(bus, windows, known).await)
        }))
        .buffer_unordered(32);
    while let Some((id, result)) = recovered.next().await {
        let (run, delivery) = match result {
            Ok(Some(recovered)) => recovered,
            Ok(None) => continue,
            Err(crate::Error::Bus(BusError::InvalidBuildMovement { .. })) => {
                coverage.unreadable_rows += usize::from(unreadable.insert(id));
                coverage.complete = false;
                continue;
            }
            Err(e) => return Err(e),
        };
        let in_window = completion(&run).is_none_or(|end| windows.contains(end));
        let publishing = (in_window || candidates.contains_key(id))
            && inventory.get(id).is_some_and(|(saved, _)| {
                awaiting_terminal(saved) && matches_run(&delivery.job, saved)
            })
            && delivery.at >= oldest_request
            && delivery.seq > builder_ack_floor(bus, &delivery.inbox, &mut ack_floors).await?;
        // The builder stores its proof before the run CAS and ACKs afterward.
        // Recheck the scanned revision after observing the delivery's settlement.
        if bus.build_revision(&run_key(id)).await? != unproved[id] {
            coverage.scan_changed = true;
            continue;
        }
        let candidate = candidates.remove(id).is_some();
        let legacy = legacy_jobs.remove(id).is_some();
        if publishing {
            coverage.pending_runs += 1;
            continue;
        }
        // A different request with the same build ID can still be missing.
        let missing = missing_deliveries.remove(&delivery.seq).is_some();
        if (in_window || candidate || legacy || missing)
            && inventory.get(id).is_none_or(|(saved, _)| *saved != run)
        {
            coverage.unreadable_rows += usize::from(unreadable.insert(id));
            coverage.complete = false;
        }
        if in_window {
            // The builder's timing is usable. Without the run CAS binding, it
            // still cannot establish complete coverage for a freeze lift.
            include_gate(&mut runs, &mut coverage, run, &delivery.job, false);
        }
    }
    for (id, job) in legacy_jobs {
        include_gate(
            &mut runs,
            &mut coverage,
            inventory[id.as_str()].0.clone(),
            &job,
            false,
        );
    }
    let mut missing_runs: BTreeSet<_> = missing_deliveries.into_values().collect();
    for (id, run) in candidates {
        if !awaiting_terminal(run) {
            coverage.missing_requests += 1;
            continue;
        }
        let orphan = store::is_orphan_stop(run);
        let known: Vec<_> = deliveries
            .get(id)
            .into_iter()
            .flatten()
            .filter(|delivery| matches_run(&delivery.job, run))
            .collect();
        match can_recover(bus, id, orphan, oldest_request, &known, &mut ack_floors).await {
            Ok(true) => {
                coverage.pending_runs += 1;
                continue;
            }
            Ok(false) => {}
            Err(BusError::InvalidBuildMovement { .. }) => {
                coverage.unreadable_rows += usize::from(unreadable.insert(id));
                coverage.complete = false;
            }
            Err(e) => return Err(e.into()),
        }
        let last_request = known
            .iter()
            .map(|delivery| delivery.at)
            .max()
            .or_else(|| submitted_at(id))
            .or_else(|| parse_stamp(&run.started_at));
        if !orphan
            && known.is_empty()
            && observed_at < request_cutoff
            && last_request.is_some_and(|at| at > oldest_request)
            && windows.end >= oldest_request
        {
            // Recheck a possibly late request without blocking this hour indefinitely.
            coverage.pending_runs += 1;
            continue;
        }
        if orphan && !known.is_empty() && bus.build_revision(&run_key(id)).await? != unproved[id] {
            // A recovered result can have been written before its delivery was ACKed.
            coverage.scan_changed = true;
        }
        if !orphan
            && last_request
                .is_some_and(|at| at <= windows.previous_start - hgl_ai_bus::NOTES_MAX_AGE)
        {
            continue;
        }
        if known.is_empty() {
            coverage.missing_requests += 1;
        } else {
            missing_runs.insert(id.to_owned());
        }
    }
    // Read the archive after the live inventory. Trim archives an execution by completion
    // hour before removing its run, even if it started before both report windows.
    let archived = hgl_ai_build_client::flakes::archived_gate_ids(
        bus,
        windows.previous_start,
        windows.end,
        observed_at,
        |repo, platform| {
            repos.iter().any(|r| r.eq_ignore_ascii_case(repo)) && PLATFORMS.contains(&platform)
        },
    )
    .await
    .map_err(crate::store_err)?;
    let included: BTreeSet<_> = runs.iter().map(|run| run.id.as_str()).collect();
    coverage.historical_gap |= !archived.covers_window;
    missing_runs.extend(
        archived
            .ids
            .into_iter()
            .filter(|id| !included.contains(id.as_str())),
    );
    coverage.missing_runs = missing_runs.len();
    coverage.complete &= !coverage.historical_gap
        && !coverage.scan_changed
        && coverage.missing_requests == 0
        && coverage.missing_runs == 0
        && coverage.legacy_runs == 0
        && coverage.pending_runs == 0;
    let mut report = aggregate(windows, release_repo, &runs);
    if !coverage.complete {
        report.freeze_lift = None;
    }
    report.coverage = coverage;
    Ok(report)
}

fn awaiting_terminal(run: &Summary) -> bool {
    store::active(run.status) || store::is_orphan_stop(run)
}

fn include_gate(
    runs: &mut Vec<Summary>,
    coverage: &mut Coverage,
    run: Summary,
    job: &BuildJob,
    proved: bool,
) {
    if job.verdict.is_none() {
        return;
    }
    if awaiting_terminal(&run) && !proved {
        coverage.pending_runs += 1;
    } else if matches!(run.status, BuildStatus::Pass | BuildStatus::Fail) {
        if let Some(ended) = completion(&run) {
            if parse_stamp(&run.started_at).is_none_or(|start| start > ended) {
                coverage.complete = false;
                coverage.unreadable_rows += 1;
            }
            if !proved {
                coverage.legacy_runs += 1;
            }
            runs.push(run);
        } else {
            coverage.complete = false;
            coverage.unreadable_rows += 1;
        }
    }
}

fn summarize(runs: &[&Summary]) -> Stats {
    let mut times: Vec<_> = runs.iter().map(|r| r.wall_ms).collect();
    times.sort_unstable();
    let count = times.len();
    Stats {
        count,
        median_ms: (count > 0)
            .then(|| (times[(count - 1) / 2] as f64 + times[count / 2] as f64) / 2.0),
        // Nearest rank: ceil(0.9 * count), one-based.
        p90_ms: (count > 0).then(|| times[count - count / 10 - 1]),
        hosts: runs
            .iter()
            .map(|r| &r.host)
            .filter(|h| check_publisher(h).is_ok())
            .cloned()
            .collect(),
    }
}

fn aggregate(windows: Windows, release_repo: &str, runs: &[Summary]) -> Report {
    let repos = repositories(release_repo);
    let mut samples = vec![[Vec::new(), Vec::new()]; repos.len() * PLATFORMS.len()];
    for run in runs {
        if let Some(index) = row_index(run, &repos)
            && let Some(ended) = completion(run).filter(|&ended| windows.contains(ended))
        {
            samples[index][usize::from(ended <= windows.start)].push(run);
        }
    }
    let rows: Vec<_> = repos
        .iter()
        .copied()
        .flat_map(|repo| PLATFORMS.map(|platform| (repo, platform)))
        .zip(samples)
        .map(|((repo, platform), [current, previous])| Row {
            repo: repo.to_owned(),
            platform,
            current: summarize(&current),
            previous: summarize(&previous),
        })
        .collect();
    Report {
        previous_start: windows.previous_start,
        start: windows.start,
        end: windows.end,
        target_ms: TARGET_MS,
        coverage: Coverage {
            complete: true,
            ..Coverage::default()
        },
        freeze_lift: (windows.end - windows.start == TimeDelta::hours(1)).then(|| {
            rows.iter()
                .filter(|row| row.repo == release_repo)
                .all(|row| {
                    row.current
                        .median_ms
                        .is_some_and(|median| median < TARGET_MS as f64)
                })
        }),
        rows,
    }
}

impl Report {
    pub(crate) fn awaiting_completions(&self) -> bool {
        self.coverage.scan_changed || self.coverage.pending_runs != 0
    }

    pub fn freeze_lift(&self) -> bool {
        self.freeze_lift == Some(true)
    }

    pub fn markdown(&self) -> String {
        let mut body = format!(
            "{}–{} UTC, compared with {}–{} UTC. Target <15 min.\n\n\
             | Repository | Platform | Runs | Median | p90 | Hosts | Previous runs | Previous median | Previous p90 | Previous hosts |\n\
             | --- | --- | ---: | ---: | ---: | --- | ---: | ---: | ---: | --- |\n",
            utc_stamp(self.start),
            utc_stamp(self.end),
            utc_stamp(self.previous_start),
            utc_stamp(self.start),
        );
        let time = |ms: Option<f64>| {
            ms.map_or_else(
                || "—".into(),
                |ms| {
                    let comparison = if ms < TARGET_MS as f64 {
                        ""
                    } else {
                        " (≥15)"
                    };
                    format!("{:.2} min{comparison}", ms / 60_000.)
                },
            )
        };
        let hosts = |stats: &Stats| stats.hosts.iter().cloned().collect::<Vec<_>>().join(", ");
        for Row {
            repo,
            platform,
            current,
            previous,
        } in &self.rows
        {
            writeln!(
                body,
                "| {repo} | {platform} | {} | {} | {} | {} | {} | {} | {} | {} |",
                current.count,
                time(current.median_ms),
                time(current.p90_ms.map(|ms| ms as f64)),
                hosts(current),
                previous.count,
                time(previous.median_ms),
                time(previous.p90_ms.map(|ms| ms as f64)),
                hosts(previous),
            )
            .expect("writing to a String");
        }
        if !self.coverage.complete || self.coverage.unreadable_rows != 0 {
            writeln!(body, "\nCoverage {}. Unreadable rows {}, unidentified requests {}, missing runs {}, legacy runs {}, pending runs {}, historical gap {}, inventory changed {}.",
                if self.coverage.complete { "complete for these repositories" } else { "partial" },
                self.coverage.unreadable_rows, self.coverage.missing_requests, self.coverage.missing_runs, self.coverage.legacy_runs,
                self.coverage.pending_runs, self.coverage.historical_gap, self.coverage.scan_changed).expect("writing to a String");
        }
        if let Some(pass) = self.freeze_lift {
            body.push_str(if pass {
                "\nRelease repository freeze-lift test passed on Linux and macOS.\n"
            } else {
                "\nRelease repository freeze-lift test pending.\n"
            });
        }
        body
    }
}

#[cfg(test)]
mod tests;
