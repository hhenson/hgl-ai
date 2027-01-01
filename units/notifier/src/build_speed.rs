//! How long gates took, by repository and platform, in one hour and the hour before it. From
//! v2's `crates/gh/src/coord/build_speed.rs`. A gate is two records here: the builder's
//! `doc.builder.build` and, once that passed, the tester's release run of it. Its time is the
//! two `wall_ms` together, without the waits between them, and its end is the end of the last.

use std::{
    collections::{BTreeSet, HashMap},
    fmt::Write as _,
};

use chrono::{Duration, NaiveDateTime};
use hgl_ai_kit::{HeldKeys, Hub, Time, clock::utc_stamp, hub};
use serde::Deserialize;
use serde_json::Value;

const BUILDS: &str = "doc.builder.build.";
const RUNS: &str = "doc.tester.run.";
const PLATFORMS: [&str; 2] = ["linux", "macos"];

/// A gate asked longer than this before both hours is not looked for.
const LOOKBACK: Duration = Duration::days(1);
/// How long after it was asked a gate without a result is waited for. One that a builder or
/// a tester left behind holds no hour that ends later than that.
const PATIENCE: Duration = Duration::hours(6);

/// The hour that ends at `end` and the one before it. Each includes its end and not its start.
#[derive(Clone, Copy, Debug)]
pub struct Windows {
    previous_start: Time,
    start: Time,
    end: Time,
}

impl Windows {
    pub fn hour(end: Time) -> Self {
        Self {
            previous_start: end - Duration::hours(2),
            start: end - Duration::hours(1),
            end,
        }
    }

    fn contains(&self, at: Time) -> bool {
        self.previous_start < at && at <= self.end
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Status {
    Queued,
    Paused,
    Running,
    Pass,
    Fail,
    NotRun,
    Stopped,
}

impl Status {
    fn active(self) -> bool {
        matches!(self, Self::Queued | Self::Paused | Self::Running)
    }

    fn finished(self) -> bool {
        matches!(self, Self::Pass | Self::Fail)
    }
}

/// What this needs of a build's or a run's record.
#[derive(Clone, Debug, Deserialize)]
struct Record {
    id: String,
    repo: String,
    platform: String,
    host: String,
    status: Status,
    #[serde(default)]
    purpose: Option<String>,
    #[serde(default, with = "hgl_ai_kit::clock::compact::option")]
    ended_at: Option<Time>,
    #[serde(default)]
    wall_ms: Option<u64>,
    /// It states another's work.
    #[serde(default)]
    reused: Option<Value>,
    /// A build with a step left out, which is no proof.
    #[serde(default)]
    without: Option<String>,
    /// A run: `release`, `rehearsal` or `custom`, and the build it tested.
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    build: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct Sample {
    repo: String,
    platform: String,
    host: String,
    ended: Time,
    wall_ms: u64,
}

#[derive(Debug, PartialEq)]
enum Gate {
    Took(Sample),
    /// Its records are not final yet.
    Pending,
    /// It gives no time: stopped, not run, or it states the work of another.
    None,
    Unreadable,
}

/// What the gate of `build` took, by the release runs `tests` of it.
fn gate(build: &Record, tests: &[Record]) -> Gate {
    let sample = |last: &Record, wall_ms: Option<u64>| match (last.ended_at, wall_ms) {
        (Some(ended), Some(wall_ms)) => Gate::Took(Sample {
            repo: build.repo.clone(),
            platform: build.platform.clone(),
            host: build.host.clone(),
            ended,
            wall_ms,
        }),
        _ => Gate::Unreadable,
    };
    if build.reused.is_some() || build.without.is_some() {
        return Gate::None;
    }
    match build.status {
        status if status.active() => Gate::Pending,
        Status::Fail => sample(build, build.wall_ms),
        Status::Pass => {
            let own = tests.iter().filter(|t| t.reused.is_none());
            // Its first result: a run asked again later changes no hour that is over.
            let first = own
                .filter(|t| t.status.finished())
                .min_by_key(|t| (t.ended_at, t.id.clone()));
            match first {
                Some(run) => {
                    let both = build.wall_ms.zip(run.wall_ms);
                    let both = both.and_then(|(a, b)| a.checked_add(b));
                    sample(run, both)
                }
                None if tests.is_empty() || tests.iter().any(|t| t.status.active()) => {
                    Gate::Pending
                }
                None => Gate::None,
            }
        }
        _ => Gate::None,
    }
}

#[derive(Debug, Default)]
struct Coverage {
    unreadable: usize,
    /// Gates that can still get their result.
    pending: usize,
    /// Gates that got none in their time, which this hour was part of.
    lost: usize,
    /// An unreadable record can be one of these repositories' gates.
    doubt: bool,
}

impl Coverage {
    fn complete(&self) -> bool {
        !self.doubt && self.pending + self.lost == 0
    }
}

#[derive(Debug)]
struct Row {
    repo: String,
    platform: &'static str,
    current: Stats,
    previous: Stats,
}

#[derive(Debug, Default)]
struct Stats {
    count: usize,
    median_ms: Option<f64>,
    p90_ms: Option<u64>,
    hosts: BTreeSet<String>,
}

#[derive(Debug)]
pub struct Report {
    windows: Windows,
    target_ms: u32,
    coverage: Coverage,
    /// `None`: not known, as the records are not complete.
    freeze_lift: Option<bool>,
    rows: Vec<Row>,
}

/// When the build or run `id` was asked: `YYYYMMDD-HHMMSS-<hex>`.
fn asked_at(id: &str) -> Option<Time> {
    let at = NaiveDateTime::parse_from_str(id.get(..15)?, "%Y%m%d-%H%M%S");
    at.ok().map(|at| at.and_utc())
}

fn malformed_could_matter(v: &Value, repos: &[String]) -> bool {
    v["repo"].as_str().is_none_or(|name| ours(repos, name))
        && v["platform"].as_str() != Some("windows")
        && v["purpose"].as_str().is_none_or(|p| p == "gate")
}

fn ours(repos: &[String], name: &str) -> bool {
    repos.iter().any(|r| r.eq_ignore_ascii_case(name))
}

/// One hour's history. Held names catch up through each read, including
/// releases created after their build passed. Completed records are immutable.
#[derive(Default)]
pub(crate) struct History {
    end: Option<Time>,
    repos: Vec<String>,
    builds: Records,
    runs: Records,
}

#[derive(Default)]
struct Records {
    names: Option<HeldKeys>,
    fixed: HashMap<String, Option<Record>>,
    active: HashMap<String, Record>,
}

impl Records {
    async fn read(
        &mut self,
        hub: &dyn Hub,
        prefix: &str,
        (from, to): (Time, Time),
        repos: &[String],
        coverage: &mut Coverage,
    ) -> hub::Result<Vec<Record>> {
        if self.names.is_none() {
            self.names = Some(hub.doc_hold_keys(prefix).await?);
        }
        let names = self.names.as_ref().expect("opened above").newest().await?;
        let mut found = Vec::new();
        let first = format!("{prefix}{}", from.format("%Y%m%d-%H%M%S"));
        for name in names.range(first..) {
            let id = name.strip_prefix(prefix).unwrap_or_default();
            if asked_at(id).is_none_or(|at| at <= from || at > to) {
                continue;
            }
            if let Some(cached) = self.fixed.get(name) {
                found.extend(cached.iter().cloned());
                continue;
            }
            if let Some(record) = self.active.get(name) {
                found.push(record.clone());
                continue;
            }
            let Some(doc) = hub.doc_get(name).await? else {
                continue;
            };
            let doubt = malformed_could_matter(&doc.value, repos);
            match serde_json::from_value::<Record>(doc.value) {
                Ok(r) => {
                    let relevant = r.purpose.as_deref() == Some("gate")
                        && ours(repos, &r.repo)
                        && PLATFORMS.contains(&r.platform.as_str())
                        && (prefix == BUILDS || r.kind.as_deref() == Some("release"));
                    if !relevant {
                        self.fixed.insert(name.clone(), None);
                        continue;
                    }
                    if r.status.active() {
                        self.active.insert(name.clone(), r.clone());
                    } else {
                        self.fixed.insert(name.clone(), Some(r.clone()));
                    }
                    found.push(r);
                }
                Err(e) => {
                    tracing::warn!(record = name, "not readable for the gate-speed report: {e}");
                    coverage.unreadable += 1;
                    coverage.doubt |= doubt;
                }
            }
        }
        Ok(found)
    }
}

/// The gates of `repos`. The first is the release repository.
pub async fn read(
    hub: &dyn Hub,
    windows: Windows,
    now: Time,
    repos: &[String],
) -> hub::Result<Report> {
    History::default()
        .read(
            hub,
            windows,
            now,
            repos,
            crate::settings::Tuning::default().target_ms,
        )
        .await
}

impl History {
    pub(crate) async fn read(
        &mut self,
        hub: &dyn Hub,
        windows: Windows,
        now: Time,
        repos: &[String],
        target_ms: u32,
    ) -> hub::Result<Report> {
        if self.end != Some(windows.end) || self.repos != repos {
            *self = Self {
                end: Some(windows.end),
                repos: repos.to_vec(),
                ..Self::default()
            };
        }
        let mut coverage = Coverage::default();
        let from = windows.previous_start - LOOKBACK;
        let records: hub::Result<_> = async {
            let builds = self
                .builds
                .read(hub, BUILDS, (from, windows.end), repos, &mut coverage)
                .await?;
            let runs = self
                .runs
                .read(hub, RUNS, (from, now), repos, &mut coverage)
                .await?;
            Ok((builds, runs))
        }
        .await;
        let (builds, runs) = records.inspect_err(|_| {
            self.builds.active.clear();
            self.runs.active.clear();
        })?;
        let mut pending = BTreeSet::new();
        let mut tests: HashMap<String, Vec<Record>> = HashMap::new();
        for run in runs {
            if let Some(build) = run.build.clone() {
                tests.entry(build).or_default().push(run);
            }
        }
        let mut samples = Vec::new();
        for build in &builds {
            let tests = tests.get(&build.id).map_or(&[][..], Vec::as_slice);
            match gate(build, tests) {
                Gate::Took(sample) => samples.push(sample),
                Gate::Pending => {
                    let until = asked_at(&build.id).map(|at| at + PATIENCE);
                    if until.is_some_and(|until| now < until) {
                        pending.insert(&build.id);
                        coverage.pending += 1;
                    } else if until.is_some_and(|until| windows.end < until) {
                        coverage.lost += 1;
                    }
                }
                Gate::None => {}
                Gate::Unreadable => {
                    coverage.unreadable += 1;
                    coverage.doubt = true;
                }
            }
        }
        // Only reread active work that can still change this hour.
        self.builds.active.retain(|_, b| !pending.contains(&b.id));
        self.runs
            .active
            .retain(|_, r| r.build.as_ref().is_none_or(|id| !pending.contains(id)));
        Ok(aggregate(windows, repos, &samples, coverage, target_ms))
    }
}

fn summarize(samples: &[&Sample]) -> Stats {
    let mut times: Vec<_> = samples.iter().map(|s| s.wall_ms).collect();
    times.sort_unstable();
    let count = times.len();
    Stats {
        count,
        median_ms: (count > 0)
            .then(|| (times[(count - 1) / 2] as f64 + times[count / 2] as f64) / 2.0),
        // Nearest rank: ceil(0.9 * count), one-based.
        p90_ms: (count > 0).then(|| times[count - count / 10 - 1]),
        hosts: samples.iter().map(|s| s.host.clone()).collect(),
    }
}

fn aggregate(
    windows: Windows,
    repos: &[String],
    samples: &[Sample],
    coverage: Coverage,
    target_ms: u32,
) -> Report {
    let mut rows: Vec<Row> = Vec::new();
    for repo in repos {
        if rows.iter().any(|row| row.repo.eq_ignore_ascii_case(repo)) {
            continue;
        }
        for platform in PLATFORMS {
            let (current, previous): (Vec<_>, Vec<_>) = samples
                .iter()
                .filter(|s| s.repo.eq_ignore_ascii_case(repo) && s.platform == platform)
                .filter(|s| windows.contains(s.ended))
                .partition(|s| s.ended > windows.start);
            rows.push(Row {
                repo: repo.clone(),
                platform,
                current: summarize(&current),
                previous: summarize(&previous),
            });
        }
    }
    let fast = |row: &Row| {
        row.current
            .median_ms
            .is_some_and(|m| m < f64::from(target_ms))
    };
    let lift = !rows.is_empty() && rows.iter().take(PLATFORMS.len()).all(fast);
    Report {
        windows,
        target_ms,
        freeze_lift: coverage.complete().then_some(lift),
        coverage,
        rows,
    }
}

impl Report {
    /// Whether to read the hour again later: a gate can still get its result.
    pub fn awaiting(&self) -> bool {
        self.coverage.pending > 0
    }

    pub fn freeze_lift(&self) -> bool {
        self.freeze_lift == Some(true)
    }

    pub fn markdown(&self) -> String {
        let w = &self.windows;
        let target = if self.target_ms.is_multiple_of(60_000) {
            format!("{} min", self.target_ms / 60_000)
        } else {
            format!("{} ms", self.target_ms)
        };
        let mut body = format!(
            "{}–{} UTC, compared with {}–{} UTC. Target <{target}.\n\n\
             | Repository | Platform | Runs | Median | p90 | Hosts | Previous runs | Previous median | Previous p90 | Previous hosts |\n\
             | --- | --- | ---: | ---: | ---: | --- | ---: | ---: | ---: | --- |\n",
            utc_stamp(w.start),
            utc_stamp(w.end),
            utc_stamp(w.previous_start),
            utc_stamp(w.start),
        );
        let time = |ms: Option<f64>| {
            ms.map_or_else(
                || "—".into(),
                |ms| {
                    let minutes = ms / 60_000.;
                    if ms < f64::from(self.target_ms) {
                        format!("{minutes:.2} min")
                    } else {
                        let limit = target.strip_suffix(" min").unwrap_or(&target);
                        format!("{minutes:.2} min (≥{limit})")
                    }
                },
            )
        };
        let stats = |s: &Stats| {
            let hosts: Vec<_> = s.hosts.iter().map(String::as_str).collect();
            format!(
                "{} | {} | {} | {}",
                s.count,
                time(s.median_ms),
                time(s.p90_ms.map(|ms| ms as f64)),
                hosts.join(", ")
            )
        };
        for row in &self.rows {
            writeln!(
                body,
                "| {} | {} | {} | {} |",
                row.repo,
                row.platform,
                stats(&row.current),
                stats(&row.previous)
            )
            .expect("writing to a String");
        }
        let c = &self.coverage;
        if !c.complete() || c.unreadable != 0 {
            writeln!(
                body,
                "\nCoverage {}. Unreadable records {}, gates without a result {}.",
                match c.complete() {
                    true => "complete for these repositories",
                    false => "partial",
                },
                c.unreadable,
                c.pending + c.lost
            )
            .expect("writing to a String");
        }
        if let Some(pass) = self.freeze_lift {
            body.push_str(match pass {
                true => "\nRelease repository freeze-lift test passed on Linux and macOS.\n",
                false => "\nRelease repository freeze-lift test pending.\n",
            });
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::clock::parse_stamp;
    use serde_json::json;

    const TARGET_MS: u32 = 900_000;
    const RELEASE_REPO: &str = "release-target";
    const OTHER_REPO: &str = "automation";

    fn at(stamp: &str) -> Time {
        parse_stamp(stamp).unwrap()
    }

    fn repos() -> Vec<String> {
        vec![RELEASE_REPO.into(), OTHER_REPO.into()]
    }

    fn record(
        id: usize,
        repo: &str,
        platform: &str,
        status: &str,
        ended: &str,
        min: u64,
    ) -> Record {
        serde_json::from_value(json!({
            "id": format!("20261215-050000-{id:06x}"), "repo": repo, "platform": platform,
            "host": format!("worker-{}", id % 2), "status": status, "purpose": "gate",
            "ended_at": ended, "wall_ms": min * 60_000,
        }))
        .unwrap()
    }

    /// The gates that failed in the build, which need no tests, or `status` as it is.
    fn samples(records: &[Record]) -> Vec<Sample> {
        let took = |r: &Record| match gate(r, &[]) {
            Gate::Took(sample) => Some(sample),
            _ => None,
        };
        records.iter().filter_map(took).collect()
    }

    /// v2's test of this name.
    #[test]
    fn uses_completion_windows_and_reports_both_platforms() {
        let windows = Windows::hour(at("20261215T080000Z"));
        let runs = samples(&[
            record(0, RELEASE_REPO, "linux", "fail", "20261215T080000Z", 10),
            record(1, RELEASE_REPO, "linux", "fail", "20261215T074200Z", 16),
            record(3, RELEASE_REPO, "linux", "fail", "20261215T070000Z", 20),
            record(4, RELEASE_REPO, "linux", "fail", "20261215T060000Z", 99),
            record(5, RELEASE_REPO, "macos", "fail", "20261215T070001Z", 14),
            record(2, RELEASE_REPO, "linux", "stopped", "20261215T075900Z", 60),
            record(6, OTHER_REPO, "macos", "fail", "20261215T075900Z", 30),
            record(7, OTHER_REPO, "macos", "fail", "20261215T080001Z", 1),
            record(8, OTHER_REPO, "windows", "fail", "20261215T075900Z", 1),
            record(9, "other", "linux", "fail", "20261215T075900Z", 1),
            record(10, RELEASE_REPO, "macos", "not-run", "20261215T075900Z", 60),
        ]);
        let of = |samples: &[Sample]| {
            aggregate(windows, &repos(), samples, Coverage::default(), TARGET_MS)
        };
        let report = of(&runs);
        let linux = &report.rows[0];
        assert_eq!(linux.repo, RELEASE_REPO);
        assert_eq!(linux.current.count, 2);
        assert_eq!(linux.current.median_ms, Some(780_000.0));
        assert_eq!(linux.current.p90_ms, Some(960_000));
        let hosts: BTreeSet<String> = BTreeSet::from(["worker-0".into(), "worker-1".into()]);
        assert_eq!(linux.current.hosts, hosts);
        assert_eq!(linux.previous.count, 1);
        assert_eq!(linux.previous.median_ms, Some(1_200_000.0));
        assert_eq!(report.rows[2].current.median_ms, None);
        assert_eq!(report.rows[3].current.count, 1);
        assert!(report.freeze_lift());
        assert!(report.markdown().contains("16.00 min (≥15)"));
        let stricter = aggregate(windows, &repos(), &runs, Coverage::default(), 800_000);
        assert!(!stricter.freeze_lift());
        assert!(stricter.markdown().contains("Target <800000 ms."));

        // Linux alone, and macOS at the target itself.
        assert!(!of(&runs[..4]).freeze_lift());
        let mut at_target = runs[4].clone();
        at_target.wall_ms = TARGET_MS.into();
        assert!(!of(&[runs[0].clone(), at_target]).freeze_lift());
        // What is not known to be complete lifts nothing.
        let doubt = Coverage {
            pending: 1,
            ..Coverage::default()
        };
        let partial = aggregate(windows, &repos(), &runs, doubt, TARGET_MS);
        assert!(!partial.freeze_lift());
        assert!(partial.markdown().contains("Coverage partial."));
    }

    /// v2's test of this name.
    #[test]
    fn a_release_for_the_automation_repo_reports_it_once() {
        let twice = [OTHER_REPO.to_owned(), OTHER_REPO.to_owned()];
        let windows = Windows::hour(at("20261215T080000Z"));
        let report = aggregate(windows, &twice, &[], Coverage::default(), TARGET_MS);
        assert_eq!(report.rows.len(), PLATFORMS.len());
        assert!(!report.freeze_lift());
    }

    /// v3 splits what v2 timed as one run: a fast build alone is no fast gate.
    #[test]
    fn a_passed_gate_is_its_build_and_its_tests() {
        let build = record(1, RELEASE_REPO, "linux", "pass", "20261215T071000Z", 8);
        let tests = |status, ended, min| record(2, RELEASE_REPO, "linux", status, ended, min);
        assert_eq!(gate(&build, &[]), Gate::Pending);
        let running = tests("running", "20261215T072000Z", 1);
        assert_eq!(gate(&build, std::slice::from_ref(&running)), Gate::Pending);
        let failed = tests("fail", "20261215T072000Z", 9);
        let mut again = tests("pass", "20261215T075000Z", 1);
        again.id = "20261215-074900-000003".into();
        let Gate::Took(sample) = gate(&build, &[again, failed, running]) else {
            panic!("no time")
        };
        assert_eq!(sample.wall_ms, 17 * 60_000);
        assert_eq!(sample.ended, at("20261215T072000Z"));
        let mut corrupt = tests("pass", "20261215T072000Z", 1);
        corrupt.wall_ms = Some(u64::MAX);
        assert_eq!(gate(&build, &[corrupt]), Gate::Unreadable);
        let stopped = tests("stopped", "20261215T072000Z", 1);
        assert_eq!(gate(&build, &[stopped]), Gate::None);
        let mut partial = build.clone();
        partial.without = Some("clippy".into());
        assert_eq!(gate(&partial, &[]), Gate::None);
        let mut untimed = record(1, RELEASE_REPO, "linux", "fail", "20261215T071000Z", 8);
        untimed.wall_ms = None;
        assert_eq!(gate(&untimed, &[]), Gate::Unreadable);
    }

    /// v2's `an_unpublished_gate_delays_the_hour_and_a_malformed_foreign_row_does_not`.
    #[test]
    fn a_malformed_foreign_record_does_not_matter() {
        let could = |v: Value| malformed_could_matter(&v, &repos());
        assert!(!could(json!({ "repo": "other" })));
        assert!(!could(json!({ "repo": RELEASE_REPO, "purpose": "ready" })));
        assert!(could(json!({ "status": "broken" })));
    }
}
