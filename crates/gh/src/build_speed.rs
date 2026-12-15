//! Hourly gate speed from retained run summaries and the requests that identify gates.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use futures::{StreamExt, TryStreamExt, stream};
use hgl_ai_build_client::store;
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{
    BuildJob, BuildStatus, Platform, Summary, check_repo, is_builder_inbox, verdict_platform,
};
use hgl_ai_proto::{
    Kind, Note, STREAM_NOTES, SUBJECT_PREFIX, check_publisher, parse_stamp, utc_stamp,
};
use serde::Serialize;

use crate::tier::LANDING_REPO;
use crate::{Result, invalid};

const PLATFORMS: [Platform; 2] = [Platform::Linux, Platform::Macos];
const TARGET_MS: u64 = 15 * 60 * 1_000;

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
    freeze_lift: Option<bool>,
    rows: Vec<Row>,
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

fn gate_job(note: &Note) -> Option<BuildJob> {
    if note.kind != Kind::Build || !is_builder_inbox(&note.recipient) {
        return None;
    }
    let job: BuildJob = serde_json::from_str(&note.body).ok()?;
    (job.verdict.is_some() && job.check(note).is_ok()).then_some(job)
}

fn matches_run(job: &BuildJob, run: &Summary) -> bool {
    job.repo == run.repo
        && Some(job.issue) == run.issue
        && Some(job.head.as_str()) == run.head.as_deref()
        && job.verdict.as_deref().and_then(verdict_platform) == Some(run.platform)
}

fn take_gate(note: &Note, candidates: &mut HashMap<String, Summary>) -> Option<Summary> {
    let job = gate_job(note)?;
    if matches_run(&job, candidates.get(&job.id)?) {
        candidates.remove(&job.id)
    } else {
        None
    }
}

/// Read the same retained run records as `build list`. Look up the actual gate jobs:
/// a base and a PR number also occur on non-gating iteration builds.
pub async fn read(bus: &Bus, windows: Windows, release_repo: &str) -> Result<Report> {
    check_repo(release_repo)
        .map_err(|_| invalid("invalid [github.release].repo for gate speed"))?;
    let repos = repositories(release_repo);
    let keys = bus.build_keys("run.").await?;
    let mut reads = stream::iter(
        keys.iter()
            .filter_map(|key| key.strip_prefix("run."))
            .map(|id| store::run_get(bus, id)),
    )
    .buffer_unordered(32);
    let mut candidates = HashMap::new();
    while let Some(run) = reads.try_next().await.map_err(crate::builds::store_err)? {
        if let Some(run) = run
            && row_index(&run, &repos).is_some()
            && completion(&run).is_some_and(|ended| windows.contains(ended))
        {
            candidates.insert(run.id.clone(), run);
        }
    }
    let mut runs = Vec::new();
    // Start at the oldest candidate's submission, including builds queued before either window.
    if let Some(id) = candidates.keys().min() {
        let since = id
            .get(..15)
            .and_then(|s| NaiveDateTime::parse_from_str(s, "%Y%m%d-%H%M%S").ok())
            .map(|t| t.and_utc() - TimeDelta::minutes(5))
            .unwrap_or(DateTime::UNIX_EPOCH);
        bus.history_find(
            STREAM_NOTES,
            &format!("{SUBJECT_PREFIX}.*"),
            since,
            |message| {
                if let Ok(note) = serde_json::from_slice::<Note>(&message.payload)
                    && message.subject == note.recipient.subject()
                {
                    runs.extend(take_gate(&note, &mut candidates));
                }
                candidates.is_empty()
            },
        )
        .await?;
    }
    Ok(aggregate(windows, release_repo, &runs))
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
