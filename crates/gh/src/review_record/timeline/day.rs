//! The day's table: the median and 90th percentile of each gap, small changes apart.

use std::collections::BTreeMap;
use std::fmt::Write;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;

use super::{Stage, Timeline, duration};

/// A change of at most this many added plus deleted lines is in the small group.
const SMALL_LINES: u64 = 40;
const SLOWEST: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Spread {
    /// Pull requests that have this gap.
    pub n: usize,
    pub median_s: Option<i64>,
    pub p90_s: Option<i64>,
}

impl Spread {
    /// The median (the mean of the middle two) and the nearest-rank 90th percentile.
    fn of(mut values: Vec<i64>) -> Spread {
        values.sort_unstable();
        let n = values.len();
        Spread {
            n,
            median_s: (n > 0).then(|| (values[(n - 1) / 2] + values[n / 2]) / 2),
            p90_s: (n > 0).then(|| values[(n * 9).div_ceil(10) - 1]),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Row {
    pub gap: String,
    pub small: Spread,
    pub rest: Spread,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Slow {
    pub repo: String,
    pub pr: u64,
    pub whole_s: Option<i64>,
    pub open_to_merged_s: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DayReport {
    pub day: NaiveDate,
    pub timezone: String,
    pub small: usize,
    pub rest: usize,
    /// Merged that day with no line count, so in neither group.
    pub unsized_pulls: usize,
    /// Named by `landed.log` and not readable on the forge.
    pub unread: Vec<String>,
    pub rows: Vec<Row>,
    pub slowest: Vec<Slow>,
    pub admission: Option<hgl_ai_build_client::store::AdmissionStats>,
    pub flaky_steps: Vec<hgl_ai_build_client::flakes::Rate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flake_notice: Option<&'static str>,
}

fn at(timeline: &Timeline, stage: Stage) -> Option<DateTime<Utc>> {
    timeline
        .stages
        .iter()
        .find(|line| line.stage == stage)
        .and_then(|line| line.at)
}

fn since(timeline: &Timeline, stage: Stage) -> Option<i64> {
    Some((timeline.merged_at? - at(timeline, stage)?).num_seconds())
}

/// Seconds spent reaching each stage: its lines' gaps up to the merge, over every round.
fn gaps(timeline: &Timeline) -> BTreeMap<Stage, i64> {
    let mut gaps = BTreeMap::new();
    for line in &timeline.stages {
        if let (Some(at), Some(gap)) = (line.at, line.gap_s)
            && timeline.merged_at.is_none_or(|merged| at <= merged)
        {
            *gaps.entry(line.stage).or_insert(0) += gap;
        }
    }
    gaps
}

pub(super) fn report(
    day: NaiveDate,
    timezone: &str,
    timelines: &[Timeline],
    unread: Vec<String>,
) -> DayReport {
    let size = |small: bool| -> Vec<&Timeline> {
        timelines
            .iter()
            .filter(|t| t.changed_lines.is_some_and(|n| (n <= SMALL_LINES) == small))
            .collect()
    };
    let (small, rest) = (size(true), size(false));
    let row = |gap: &str, value: &dyn Fn(&Timeline) -> Option<i64>| {
        let spread =
            |group: &[&Timeline]| Spread::of(group.iter().filter_map(|t| value(t)).collect());
        Row {
            gap: gap.to_owned(),
            small: spread(&small),
            rest: spread(&rest),
        }
    };
    let mut rows: Vec<_> = Stage::ALL
        .into_iter()
        .skip(1)
        .map(|stage| row(stage.name(), &|t| gaps(t).get(&stage).copied()))
        .collect();
    rows.push(row("pull request open to merged", &|t| {
        since(t, Stage::PullRequestOpened)
    }));
    rows.push(row("whole: issue open to merged", &|t| {
        since(t, Stage::IssueOpened)
    }));
    let mut slowest: Vec<_> = timelines
        .iter()
        .map(|t| Slow {
            repo: t.repo.clone(),
            pr: t.pr,
            whole_s: since(t, Stage::IssueOpened),
            open_to_merged_s: since(t, Stage::PullRequestOpened),
        })
        .collect();
    slowest.sort_by(|a, b| {
        let key = |s: &Slow| s.whole_s.or(s.open_to_merged_s);
        key(b)
            .cmp(&key(a))
            .then_with(|| (&a.repo, a.pr).cmp(&(&b.repo, b.pr)))
    });
    slowest.truncate(SLOWEST);
    DayReport {
        day,
        timezone: timezone.to_owned(),
        small: small.len(),
        rest: rest.len(),
        unsized_pulls: timelines.len() - small.len() - rest.len(),
        unread,
        rows,
        slowest,
        admission: None,
        flaky_steps: Vec::new(),
        flake_notice: None,
    }
}

impl DayReport {
    /// The heading that says a status report already carries this day's table.
    pub(super) fn heading(day: NaiveDate) -> String {
        format!("### Landing times · {day} ")
    }

    pub fn render(&self) -> String {
        let mut out = format!(
            "{}({})\n\nMerged pull requests: {} of {SMALL_LINES} changed lines or fewer, {} of more.",
            Self::heading(self.day),
            self.timezone,
            self.small,
            self.rest
        );
        if self.unsized_pulls > 0 {
            write!(out, " Without a line count: {}.", self.unsized_pulls).expect("a string");
        }
        if !self.unread.is_empty() {
            write!(out, " Not readable: {}.", self.unread.join(", ")).expect("a string");
        }
        if let Some(stats) = &self.admission {
            let wait = stats
                .median_admission_wait_ms
                .map_or_else(|| "unknown".into(), |n| format!("{n} ms"));
            if stats.incomplete {
                out.push_str("\nBuilder admission metrics are incomplete. Late publications or long runs may be missing.");
            }
            write!(out, "\nObserved {} runs with “host out of memory”. Median step admission wait in the sample was {wait}.", stats.host_oom).expect("a string");
        } else {
            out.push_str("\nBuilder admission metrics unavailable.");
        }
        if let Some(notice) = self.flake_notice {
            write!(out, "\n\n{notice}").expect("a string");
        } else if !self.flaky_steps.is_empty() {
            out.push_str("\n\nStep flake rates over seven days\n");
            for r in &self.flaky_steps {
                writeln!(
                    out,
                    "- {} {} `{}` {}/{} ({:.2}%) — move to the integration tier",
                    r.repo,
                    r.platform,
                    r.step,
                    r.flakes,
                    r.runs,
                    r.percent()
                )
                .expect("a string");
            }
        }
        if self.small + self.rest == 0 {
            out.push('\n');
            return out;
        }
        out.push_str(
            "\nEach gap is the time since the recorded line before that stage, summed over rounds; \
             n counts the pull requests with it. Median and 90th percentile.\n\n\
             | Gap ending at | ≤40 n | median | p90 | >40 n | median | p90 |\n\
             | --- | ---: | ---: | ---: | ---: | ---: | ---: |\n",
        );
        let cell = |v: Option<i64>| v.map_or_else(|| "unknown".to_owned(), duration);
        for row in &self.rows {
            let (a, b) = (row.small, row.rest);
            writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} |",
                row.gap,
                a.n,
                cell(a.median_s),
                cell(a.p90_s),
                b.n,
                cell(b.median_s),
                cell(b.p90_s)
            )
            .expect("a string");
        }
        out.push_str("\nSlowest:\n");
        for slow in &self.slowest {
            writeln!(
                out,
                "- {}#{}: issue open to merged {}, pull request open to merged {}",
                slow.repo,
                slow.pr,
                cell(slow.whole_s),
                cell(slow.open_to_merged_s)
            )
            .expect("a string");
        }
        out
    }
}
