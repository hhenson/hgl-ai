//! `HGL_STATE/backlog` and the daily `HGL_METRICS` samples (docs/owner.md §3): one batched
//! GraphQL read of the open issues of every configured repository, every 15 minutes, rendered as
//!
//! ```text
//! # read <UTC>
//! # open <repo> <count>
//! # label <repo> <label> <count>
//! # priority <repo> <repo> ...
//! # unassigned <repo> <number>
//! REPO<TAB>NUMBER<TAB>priority|ready<TAB>CREATED<TAB>TITLE
//! ```
//!
//! One `open` line per repository; one `label` line per repository and label with open
//! issues, sorted (a label may contain spaces: the repository is the first word, the count the
//! last). The rows are the claimable queue in order (docs/work.md WORK-1, WORK-3): every issue
//! with the repository’s priority label, then those with its ready label; within each, the repositories of
//! `github.queue_priority` first, in its order, then the rest; then oldest first (ties in the
//! configured order of repositories, then by number). The `priority` line, present when that
//! list is not empty, names it. An issue also
//! marked claimed, blocked, needs-owner or PR-ready is left out.
//! Times are UTC in the compact form of a note's `created_at`. A title has tabs, CR and LF as
//! spaces and at most 200 characters.
//!
//! The same read gives each repository's sample of the UTC day, `HGL_METRICS/<repo>.<YYYYMMDD>`:
//! open issues, issues opened and closed that day, open issues per label. Every round rewrites
//! it, so the day's last round is the day's sample.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_config::{WorkLabel, WorkLabels};
use hgl_ai_proto::{KV_METRICS, MetricsSample, utc_stamp};
use crate::table::RateLimit;
use crate::{Result, state, store};

/// How often the backlog round runs (docs/owner.md §3).
pub const BACKLOG_EVERY: Duration = Duration::from_secs(15 * 60);

/// The longest title a row keeps, in characters.
pub const TITLE_MAX: usize = 200;

/// One claimable issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueRow {
    pub repo: String,
    pub number: u64,
    /// Whether the repository’s priority label is present.
    pub priority: bool,
    /// When the issue was opened, compact UTC.
    pub created: String,
    pub title: String,
}

impl QueueRow {
    /// The row's class column.
    pub fn class(&self) -> &'static str {
        if self.priority {
            WorkLabel::Priority
        } else {
            WorkLabel::Ready
        }
        .default_name()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Backlog {
    pub read: String,
    /// Open issues per repository.
    pub open: BTreeMap<String, u64>,
    /// Open issues per repository and label; a label with none is absent.
    pub labels: BTreeMap<(String, String), u64>,
    /// The claimable queue, in the order it is taken.
    pub queue: Vec<QueueRow>,
    /// `github.queue_priority`: the repositories whose issues come first, in order.
    pub priority: Vec<String>,
    /// Open issues with a complete label list and no security label.
    pub screenable: BTreeSet<(String, u64)>,
    /// Open ready-labelled issues whose GitHub assignee count is zero.
    pub unassigned: BTreeSet<(String, u64)>,
}

/// Tabs, CR and LF as spaces.
fn one_line(s: &str) -> String {
    s.replace(['\t', '\r', '\n'], " ")
}

/// A title as a row keeps it: one line, at most [`TITLE_MAX`] characters.
pub fn clean_title(t: &str) -> String {
    one_line(t).chars().take(TITLE_MAX).collect()
}

impl Backlog {
    pub fn render(&self) -> String {
        let mut s = format!("# read {}\n", self.read);
        for (repo, n) in &self.open {
            s.push_str(&format!("# open {repo} {n}\n"));
        }
        for ((repo, label), n) in self.labels.iter().filter(|(_, n)| **n > 0) {
            s.push_str(&format!("# label {repo} {} {n}\n", one_line(label)));
        }
        if !self.priority.is_empty() {
            s.push_str(&format!("# priority {}\n", self.priority.join(" ")));
        }
        for (repo, number) in &self.screenable {
            s.push_str(&format!("# screen {repo} {number}\n"));
        }
        for (repo, number) in &self.unassigned {
            s.push_str(&format!("# unassigned {repo} {number}\n"));
        }
        for r in &self.queue {
            s.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\n",
                r.repo,
                r.number,
                r.class(),
                r.created,
                clean_title(&r.title)
            ));
        }
        s
    }

    /// Parse a backlog written earlier; lines that do not parse are skipped.
    pub fn parse(text: &str) -> Backlog {
        let mut b = Backlog::default();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("# read ") {
                b.read = rest.trim().to_string();
            } else if let Some(rest) = line.strip_prefix("# open ") {
                if let [repo, n] = rest.split_whitespace().collect::<Vec<_>>()[..]
                    && let Ok(n) = n.parse()
                {
                    b.open.insert(repo.to_string(), n);
                }
            } else if let Some(rest) = line.strip_prefix("# priority ") {
                b.priority = rest.split_whitespace().map(String::from).collect();
            } else if let Some((repo, number)) = line
                .strip_prefix("# screen ")
                .and_then(|s| s.split_once(' '))
                && let Ok(number) = number.parse()
            {
                b.screenable.insert((repo.into(), number));
            } else if let Some((repo, number)) = line
                .strip_prefix("# unassigned ")
                .and_then(|s| s.split_once(' '))
                && hgl_ai_proto::build::check_repo(repo).is_ok()
                && let Ok(number) = number.parse::<u64>()
                && number > 0
            {
                b.unassigned.insert((repo.into(), number));
            } else if let Some(rest) = line.strip_prefix("# label ") {
                if let Some((repo, rest)) = rest.split_once(' ')
                    && let Some((label, n)) = rest.rsplit_once(' ')
                    && !repo.is_empty()
                    && !label.is_empty()
                    && let Ok(n) = n.parse()
                {
                    b.labels.insert((repo.to_string(), label.to_string()), n);
                }
            } else if let [repo, num, class, created, title] =
                line.splitn(5, '\t').collect::<Vec<_>>()[..]
            {
                let priority = match WorkLabels::defaults().kind(class) {
                    Some(WorkLabel::Priority) => true,
                    Some(WorkLabel::Ready) => false,
                    _ => continue,
                };
                let Ok(number) = num.parse() else {
                    continue;
                };
                if repo.is_empty() || created.is_empty() {
                    continue;
                }
                b.queue.push(QueueRow {
                    repo: repo.to_string(),
                    number,
                    priority,
                    created: created.to_string(),
                    title: title.to_string(),
                });
            }
        }
        b
    }
}

/// One round's read: the backlog, each repository's sample of the day, the allowance, and
/// the repositories the response had nothing for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    pub backlog: Backlog,
    pub samples: Vec<MetricsSample>,
    pub rate: RateLimit,
    pub missing: Vec<String>,
}

impl Reading {
    /// What a dry run prints: the backlog, then a line per sample.
    pub fn dry_run(&self) -> String {
        let mut s = self.backlog.render();
        for m in &self.samples {
            s.push_str(&format!(
                "would write {KV_METRICS}/{}: open {} opened {} closed {}\n",
                m.key(),
                m.open,
                m.opened,
                m.closed
            ));
        }
        s
    }
}

pub(crate) type Candidate = (usize, u64, bool, DateTime<Utc>, String);

/// The claimable queue: priority first, then ready, each oldest first across
/// the repositories (ties in configured order, then number); an issue in both classes
/// once, as priority.
pub(crate) fn order(mut queue: Vec<Candidate>, repos: &[String]) -> Vec<QueueRow> {
    queue.sort_by_key(|(i, number, priority, created, _)| (!*priority, *created, *i, *number));
    let mut seen = std::collections::BTreeSet::new();
    queue
        .into_iter()
        .filter(|(i, number, ..)| seen.insert((*i, *number)))
        .map(|(i, number, priority, created, title)| QueueRow {
            repo: repos[i].clone(),
            number,
            priority,
            created: utc_stamp(created),
            title,
        })
        .collect()
}

/// Within each class, the issues of the repositories of `first` first, in its order; the
/// order is otherwise kept.
pub fn prioritise(b: &mut Backlog, first: &[String]) {
    let rank = |repo: &str| first.iter().position(|f| f == repo).unwrap_or(first.len());
    b.queue.sort_by_key(|q| (!q.priority, rank(&q.repo)));
    b.priority = first.to_vec();
}

/// Write a reading to the hub: `backlog`, then each repository's sample of the day.
pub async fn publish(b: &Bus, r: &Reading) -> Result<()> {
    store::put_latest(b, state::KEY_BACKLOG, &r.backlog.render()).await?;
    for m in &r.samples {
        b.metrics_put(m).await?;
    }
    Ok(())
}

/// Whether a backlog round is due at `now`: none has run, or `every` has passed since the last.
pub fn due(last: Option<Instant>, now: Instant, every: Duration) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= every)
}

