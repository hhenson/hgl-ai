//! A pull request's stage times, from records the fleet already writes (hgl-ai#1740): the
//! forge, retained notes, turn records and build records. Read-only; each time names its
//! record, a stage with no record is `unknown`, and nothing is estimated.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use chrono::{DateTime, SecondsFormat, Utc};
use hgl_ai_bus::StreamNote;
use hgl_ai_proto::build::{BuildJob, BuildStatus, Summary, check_build_id, is_builder_inbox};
use hgl_ai_proto::turns::{TurnRecord, TurnTarget};
use hgl_ai_proto::{
    Kind, Note, ReceiptKind, Role, Seat, Verdict, check_head, parse_stamp, repo_key,
};
use serde::Serialize;

use crate::{Settings, land::queue, state};

mod day;
mod read;
pub use day::DayReport;
pub use read::{day, pull, status_section};

/// The stages, in the order a pull request passes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    IssueOpened,
    Assigned,
    ImplementorTurnStarted,
    PullRequestOpened,
    Ready,
    ReviewAsked,
    ReviewTurnStarted,
    Receipt,
    SignOff,
    GateQueued,
    GateStarted,
    GateEnded,
    LandAsked,
    Merged,
}

impl Stage {
    pub const ALL: [Stage; 14] = [
        Stage::IssueOpened,
        Stage::Assigned,
        Stage::ImplementorTurnStarted,
        Stage::PullRequestOpened,
        Stage::Ready,
        Stage::ReviewAsked,
        Stage::ReviewTurnStarted,
        Stage::Receipt,
        Stage::SignOff,
        Stage::GateQueued,
        Stage::GateStarted,
        Stage::GateEnded,
        Stage::LandAsked,
        Stage::Merged,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Stage::IssueOpened => "issue opened",
            Stage::Assigned => "assigned",
            Stage::ImplementorTurnStarted => "implementor turn started",
            Stage::PullRequestOpened => "pull request opened",
            Stage::Ready => "Ready",
            Stage::ReviewAsked => "review asked",
            Stage::ReviewTurnStarted => "review turn started",
            Stage::Receipt => "receipt",
            Stage::SignOff => "sign-off",
            Stage::GateQueued => "gate queued",
            Stage::GateStarted => "gate started",
            Stage::GateEnded => "gate ended",
            Stage::LandAsked => "Land asked",
            Stage::Merged => "merged",
        }
    }
}

/// One line of a timeline. A stage that happened more than once has a line each time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Line {
    pub stage: Stage,
    /// `None`: no record.
    pub at: Option<DateTime<Utc>>,
    /// Seconds since the nearest line above that has a time.
    pub gap_s: Option<i64>,
    /// The record the time came from, or why there is none.
    pub record: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Timeline {
    pub repo: String,
    pub pr: u64,
    pub task: Option<u64>,
    pub changed_lines: Option<u64>,
    pub merged_at: Option<DateTime<Utc>>,
    pub stages: Vec<Line>,
}

/// What the forge says about one pull request and its task issue.
#[derive(Debug, Clone, Default)]
pub struct Pull {
    pub repo: String,
    pub number: u64,
    pub head: String,
    pub task: Option<u64>,
    pub task_opened: Option<DateTime<Utc>>,
    pub opened: Option<DateTime<Utc>>,
    pub merged: Option<DateTime<Utc>>,
    pub changed_lines: Option<u64>,
    /// The repository's gate needs a sign-off.
    pub signoff_required: bool,
}

/// The retained notes by repository and number, so a day's pull requests do not each scan
/// the whole stream.
#[derive(Debug, Default)]
pub struct Notes(BTreeMap<(String, u64), Vec<StreamNote>>);

impl Notes {
    pub fn push(&mut self, item: StreamNote) {
        if let Some(repo) = &item.note.repo {
            let key = (repo_key(repo), item.note.issue);
            self.0.entry(key).or_default().push(item);
        }
    }

    /// The notes addressed to `repo#number`; number 0 is a note naming only a repository.
    fn of(&self, repo: &str, number: u64) -> &[StreamNote] {
        self.0
            .get(&(repo_key(repo), number))
            .map_or(&[], Vec::as_slice)
    }

    /// Every note of `repo`.
    fn repo<'a>(&'a self, repo: &str) -> impl Iterator<Item = &'a StreamNote> {
        let repo = repo_key(repo);
        self.0
            .range((repo.clone(), 0)..=(repo, u64::MAX))
            .flat_map(|(_, notes)| notes)
    }
}

impl FromIterator<StreamNote> for Notes {
    fn from_iter<I: IntoIterator<Item = StreamNote>>(items: I) -> Self {
        let mut notes = Notes::default();
        items.into_iter().for_each(|item| notes.push(item));
        notes
    }
}

/// The hub's retained records, read once for any number of pull requests.
#[derive(Debug, Default)]
pub struct Records {
    pub notes: Notes,
    pub turns: Vec<TurnRecord>,
    /// Why there are no turn records, when the stream could not be read.
    pub turns_unread: bool,
    /// `HGL_BUILD/run.<id>` of the gate jobs ([`gate_jobs`]) still kept.
    pub runs: BTreeMap<String, Summary>,
    pub architects: BTreeSet<Seat>,
}

/// The first body line without a leading `[runtime]` tag or `(seat)`.
fn headline(note: &Note) -> &str {
    let mut line = note.body.lines().next().unwrap_or("").trim();
    for (open, close) in [('[', ']'), ('(', ')')] {
        if let Some(rest) = line.strip_prefix(open)
            && let Some((_, rest)) = rest.split_once(close)
        {
            line = rest.trim_start();
        }
    }
    line
}

/// The numbers `line` gives as `repo#N` (with or without an owner).
fn references(line: &str, repo: &str) -> Vec<u64> {
    line.split_whitespace()
        .filter_map(|word| {
            let (name, number) = word.split_once('#')?;
            let name = name.rsplit('/').next()?.trim_start_matches(['(', '[']);
            let digits: String = number.chars().take_while(char::is_ascii_digit).collect();
            (repo_key(name) == repo_key(repo))
                .then(|| digits.parse().ok())
                .flatten()
        })
        .collect()
}

/// A Ready, as the `ready` kind or as a forge-era note whose first line says so.
fn is_ready(note: &Note) -> bool {
    note.kind == Kind::Ready || (note.kind == Kind::Note && headline(note).starts_with("Ready:"))
}

/// The task a Ready names for pull request `pr`: its own issue when its first line refers
/// to the pull request.
pub(crate) fn task_of_ready(notes: &Notes, repo: &str, pr: u64) -> Option<u64> {
    notes.repo(repo).map(|item| &item.note).find_map(|note| {
        (is_ready(note)
            && note.issue != 0
            && note.issue != pr
            && references(headline(note), repo).contains(&pr))
        .then_some(note.issue)
    })
}

/// The candidate gate builds of a pull request: builder jobs naming it that merge onto a base
/// or write a verdict. Each id once, with the note that queued it. A job with a base alone
/// may be an iteration run (hgl-ai#1698); the timeline keeps it only on positive evidence.
pub fn gate_jobs<'a>(notes: &'a Notes, repo: &str, pr: u64) -> Vec<(BuildJob, &'a StreamNote)> {
    let mut seen = BTreeSet::new();
    notes
        .of(repo, pr)
        .iter()
        .filter(|item| item.note.kind == Kind::Build)
        .filter_map(|item| {
            let job: BuildJob = serde_json::from_str(&item.note.body).ok()?;
            let gate = job.issue == pr
                && repo_key(&job.repo) == repo_key(repo)
                && !job.worktree
                && (job.base.is_some() || job.verdict.is_some());
            (gate && check_build_id(&job.id).is_ok() && seen.insert(job.id.clone()))
                .then_some((job, item))
        })
        .collect()
}

/// Whether a kept record shows a build that ran every step of its recipe in full: it lists a
/// step, the build ended judged (`pass` or `fail`), and no step was chosen by path. An empty
/// record, a build still running and one that ran nothing (`not-run`) show no such thing.
fn ran_every_step(run: &Summary) -> bool {
    !run.steps.is_empty()
        && matches!(run.status, BuildStatus::Pass | BuildStatus::Fail)
        && run.ran_full()
}

/// A builder's own receipt for build `id`: what is left once the run record is trimmed.
fn receipt_summary(notes: &[StreamNote], id: &str) -> Option<(u64, Summary)> {
    notes
        .iter()
        .filter(|item| item.note.kind == Kind::Receipt && is_builder_inbox(&item.note.sender))
        .find_map(|item| {
            let summary: Summary = serde_json::from_str(&item.note.body).ok()?;
            (summary.id == id).then_some((item.seq, summary))
        })
}

struct Build<'a> {
    pull: &'a Pull,
    records: &'a Records,
    /// Lines with the time that places them among the others.
    lines: Vec<(Option<DateTime<Utc>>, Line)>,
}

impl Build<'_> {
    fn add(&mut self, stage: Stage, at: Option<DateTime<Utc>>, record: String) {
        self.place(stage, at, at, record);
    }

    fn place(
        &mut self,
        stage: Stage,
        at: Option<DateTime<Utc>>,
        anchor: Option<DateTime<Utc>>,
        record: String,
    ) {
        let line = Line {
            stage,
            at,
            gap_s: None,
            record,
        };
        self.lines.push((anchor, line));
    }

    /// Whether a record written at `at` belongs to the pull request's life.
    fn before_merge(&self, at: DateTime<Utc>) -> bool {
        self.pull.merged.is_none_or(|merged| at <= merged)
    }

    /// Notes on the pull request, its task or only its repository, written before the
    /// merge, oldest first. A builder's receipts are build records, not review ones.
    fn notes(&self) -> Vec<(DateTime<Utc>, &StreamNote)> {
        let pull = self.pull;
        let numbers = BTreeSet::from([0, pull.number, pull.task.unwrap_or(0)]);
        let mut notes: Vec<_> = numbers
            .into_iter()
            .flat_map(|number| self.records.notes.of(&pull.repo, number))
            .filter(|item| !is_builder_inbox(&item.note.sender))
            .filter_map(|item| Some((parse_stamp(&item.note.created_at)?, item)))
            .filter(|(at, _)| self.before_merge(*at))
            .collect();
        notes.sort_by_key(|(at, item)| (*at, item.seq));
        notes
    }

    fn about_pull(&self, note: &Note) -> bool {
        note.issue == self.pull.number || Some(note.issue) == self.pull.task
    }

    /// Turn records of `role` in `issue`'s tree, and an `unknown` line for each asking note
    /// (`asks`: time, sequences, seat) that no record names as its trigger.
    fn turns(
        &mut self,
        stage: Stage,
        role: Role,
        issue: u64,
        asks: &[(DateTime<Utc>, Vec<u64>, Seat)],
    ) {
        let repo = repo_key(&self.pull.repo);
        let found: Vec<_> = self
            .records
            .turns
            .iter()
            .filter(|turn| {
                // The seat's role, or an ask to a seat of another role (a designer's
                // assignment, an architect's review).
                let asked = turn
                    .trigger
                    .iter()
                    .any(|t| asks.iter().any(|(_, seqs, _)| seqs.contains(&t.seq)));
                (turn.role == role || asked)
                    && matches!(&turn.target, TurnTarget::Tree { repo: r, issue: i, review }
                        if repo_key(r) == repo && *i == issue
                            && *review == (stage == Stage::ReviewTurnStarted))
            })
            .filter_map(|turn| Some((parse_stamp(&turn.started_at)?, turn)))
            .filter(|(at, _)| self.before_merge(*at))
            .collect();
        let why = if self.records.turns_unread {
            "turn records could not be read"
        } else {
            "no turn record"
        };
        for (at, seqs, seat) in asks {
            let recorded = found
                .iter()
                .any(|(_, turn)| turn.trigger.iter().any(|t| seqs.contains(&t.seq)));
            if !recorded {
                self.place(stage, None, Some(*at), format!("{why} for {seat}"));
            }
        }
        for (at, turn) in found {
            self.add(stage, Some(at), format!("turn {} ({})", turn.id, turn.seat));
        }
    }

    fn assignments(&mut self) {
        let Some(task) = self.pull.task else { return };
        let mut asks = Vec::new();
        for (at, item) in self.notes() {
            let note = &item.note;
            if note.kind == Kind::Assign && note.issue == task {
                asks.push((at, vec![item.seq], note.recipient.clone()));
            }
        }
        for (at, seqs, seat) in &asks {
            let record = format!("note {} (to {seat})", seqs[0]);
            self.add(Stage::Assigned, Some(*at), record);
        }
        self.turns(
            Stage::ImplementorTurnStarted,
            Role::Implementor,
            task,
            &asks,
        );
    }

    /// One line for each head a Ready named: its first Ready note.
    fn readies(&mut self, s: &Settings) -> BTreeSet<String> {
        let pull = self.pull;
        let mut heads = BTreeSet::new();
        let mut found = Vec::new();
        for (at, item) in self.notes() {
            let note = &item.note;
            if !is_ready(note) || note.sender == s.controller || note.sender == s.coord_seat {
                continue;
            }
            let named = references(headline(note), &pull.repo);
            let this = named.contains(&pull.number);
            // Another pull request of the same task.
            let other = !this && named.iter().any(|n| Some(*n) != pull.task);
            if !(this || (!other && self.about_pull(note))) {
                continue;
            }
            let head = note.head.clone().unwrap_or_else(|| at.to_string());
            if heads.insert(head) {
                found.push((at, format!("note {} (from {})", item.seq, note.sender)));
            }
        }
        for (at, record) in found {
            self.add(Stage::Ready, Some(at), record);
        }
        heads
    }

    fn reviews(&mut self, s: &Settings, ready_heads: &BTreeSet<String>) {
        let pull = self.pull;
        let mut heads = ready_heads.clone();
        heads.insert(pull.head.clone());
        let notes = self.notes();
        heads.extend(
            notes
                .iter()
                .filter(|(_, item)| item.note.issue == pull.number)
                .filter_map(|(_, item)| item.note.head.clone()),
        );
        // A forwarded or routed copy keeps its time; its sequence may trigger the turn.
        let mut asks: BTreeMap<(DateTime<Utc>, Seat, Option<String>), Vec<u64>> = BTreeMap::new();
        for (at, item) in notes {
            let note = &item.note;
            let named = note.issue == pull.number
                || (Some(note.issue) == pull.task
                    && note.head.as_ref().is_some_and(|h| heads.contains(h)));
            // The controller also asks with a plain note, as forge-era notes do.
            let asks_review = note.kind == Kind::Review
                || (note.kind == Kind::Note && headline(note).starts_with("Review request"));
            if asks_review && named && (note.sender == s.controller || note.sender == s.coord_seat)
            {
                asks.entry((at, note.recipient.clone(), note.head.clone()))
                    .or_default()
                    .push(item.seq);
            }
        }
        let asks: Vec<_> = asks
            .into_iter()
            .map(|((at, seat, _), seqs)| (at, seqs, seat))
            .collect();
        for (at, seqs, seat) in &asks {
            let record = format!("note {} (to {seat})", seqs[0]);
            self.add(Stage::ReviewAsked, Some(*at), record);
        }
        self.turns(Stage::ReviewTurnStarted, Role::Reviewer, pull.number, &asks);
    }

    /// Review receipts and sign-offs, in either the typed or the forge-era form.
    fn verdicts(&mut self, s: &Settings) {
        let pull = self.pull;
        let mut seen = BTreeSet::new();
        let mut found = Vec::new();
        for (at, item) in self.notes() {
            let note = &item.note;
            let architect = self.records.architects.contains(&note.sender);
            let line = headline(note);
            let named = references(line, &pull.repo).contains(&pull.number);
            let (stage, head, said) = if let Some(receipt) =
                state::bound_receipt(&s.owner, note, false)
            {
                let direct = receipt.reviewer == note.sender || note.sender == s.controller;
                if receipt.pr != pull.number
                    || repo_key(&receipt.repo) != repo_key(&pull.repo)
                    || !direct
                {
                    continue;
                }
                let verdict = match receipt.verdict {
                    Verdict::Clean => "clean",
                    Verdict::Findings => "findings",
                };
                let stage = match receipt.kind {
                    ReceiptKind::Review => Stage::Receipt,
                    ReceiptKind::Signoff => Stage::SignOff,
                };
                let said = format!("{} {verdict}", receipt.reviewer);
                (stage, Some(receipt.head), said)
            } else if note.kind == Kind::Note && named && line.starts_with("Receipt:") {
                (Stage::Receipt, note.head.clone(), note.sender.to_string())
            } else if note.kind == Kind::Note && named && line.starts_with("Signoff:") && architect
            {
                (Stage::SignOff, note.head.clone(), note.sender.to_string())
            } else {
                continue;
            };
            let head = head.filter(|h| check_head(h).is_ok());
            if seen.insert((stage, head, said.clone(), at)) {
                found.push((stage, at, format!("note {} ({said})", item.seq)));
            }
        }
        for (stage, at, record) in found {
            self.add(stage, Some(at), record);
        }
    }

    fn gates(&mut self) {
        let pull = self.pull;
        let records = self.records;
        for (job, item) in gate_jobs(&records.notes, &pull.repo, pull.number) {
            let Some(queued) = parse_stamp(&item.note.created_at) else {
                continue;
            };
            if !self.before_merge(queued) {
                continue;
            }
            let id = &job.id;
            let to = &item.note.recipient;
            let kept = records.runs.get(id).map(|run| {
                let from = format!("build {id} run record ({})", run.status.as_str());
                (run.clone(), from)
            });
            let run = kept.or_else(|| {
                let notes = records.notes.of(&pull.repo, pull.number);
                let (seq, run) = receipt_summary(notes, id)?;
                let from = format!("build {id} receipt note {seq} ({})", run.status.as_str());
                Some((run, from))
            });
            // A verdict or a full job is a gate. A job with a base alone is one only when it
            // named no steps and its kept record ran every step in full: since hgl-ai#1698
            // such a job is an iteration run that may choose its tests by path, and a `steps`
            // subset that passed in full is still a subset. No gate stage counts either.
            let gate = job.verdict.is_some()
                || job.full
                || (job.steps.is_none()
                    && run.as_ref().is_some_and(|(run, _)| ran_every_step(run)));
            if !gate {
                continue;
            }
            let record = format!("build {id} job note {} (to {to})", item.seq);
            self.add(Stage::GateQueued, Some(queued), record);
            let Some((run, from)) = run else {
                let why = format!("build {id}: no run record or receipt kept");
                self.place(Stage::GateStarted, None, Some(queued), why.clone());
                self.place(Stage::GateEnded, None, Some(queued), why);
                continue;
            };
            let waiting = matches!(run.status, BuildStatus::Queued | BuildStatus::Paused);
            let started = parse_stamp(&run.started_at).filter(|_| !waiting);
            let ended = run
                .ended_at
                .as_deref()
                .filter(|_| run.status.is_final())
                .and_then(parse_stamp);
            self.place(
                Stage::GateStarted,
                started,
                started.or(Some(queued)),
                from.clone(),
            );
            self.place(
                Stage::GateEnded,
                ended,
                ended.or(started).or(Some(queued)),
                from,
            );
        }
    }

    fn land_asks(&mut self, s: &Settings) {
        let pull = self.pull;
        let operator = Seat::new("operator").expect("valid operator seat");
        let mut seen = BTreeSet::new();
        let mut found = Vec::new();
        for (at, item) in self.notes() {
            if let Some(ask) = queue::ask(&item.note, &s.controller, &operator)
                && ask.pr == pull.number
                && ask.repo == repo_key(&pull.repo)
                && seen.insert((ask.head.clone(), at))
            {
                found.push((at, format!("note {} (to {operator})", item.seq)));
            }
        }
        for (at, record) in found {
            self.add(Stage::LandAsked, Some(at), record);
        }
    }

    /// An `unknown` line for each stage without one, then the order and the gaps.
    fn finish(mut self) -> Vec<Line> {
        for stage in Stage::ALL {
            let optional = stage == Stage::SignOff && !self.pull.signoff_required;
            if optional || self.lines.iter().any(|(_, line)| line.stage == stage) {
                continue;
            }
            // After the last line of an earlier stage that is no later than the merge.
            let anchor = self
                .lines
                .iter()
                .filter(|(_, line)| line.stage < stage)
                .filter_map(|(anchor, _)| *anchor)
                .filter(|at| self.before_merge(*at))
                .max();
            self.place(stage, None, anchor, "no record".into());
        }
        self.lines
            .sort_by_key(|(anchor, line)| (*anchor, line.stage));
        let mut previous: Option<DateTime<Utc>> = None;
        self.lines
            .into_iter()
            .map(|(_, mut line)| {
                if let Some(at) = line.at {
                    line.gap_s = previous.map(|before| (at - before).num_seconds());
                    previous = Some(at);
                }
                line
            })
            .collect()
    }
}

/// Put one pull request's lines together from what was read.
pub fn assemble(s: &Settings, pull: &Pull, records: &Records) -> Timeline {
    let mut build = Build {
        pull,
        records,
        lines: Vec::new(),
    };
    match (pull.task, pull.task_opened) {
        (Some(task), Some(at)) => build.add(
            Stage::IssueOpened,
            Some(at),
            format!("forge issue #{task} created_at"),
        ),
        (task, _) => {
            let why = task.map_or_else(
                || "no task issue named".to_owned(),
                |task| format!("forge issue #{task} gave no time"),
            );
            build.place(Stage::IssueOpened, None, None, why);
        }
    }
    if let Some(at) = pull.opened {
        let record = format!("forge pull #{} created_at", pull.number);
        build.add(Stage::PullRequestOpened, Some(at), record);
    }
    if let Some(at) = pull.merged {
        let record = format!("forge pull #{} merged_at", pull.number);
        build.add(Stage::Merged, Some(at), record);
    }
    build.assignments();
    let heads = build.readies(s);
    build.reviews(s, &heads);
    build.verdicts(s);
    build.gates();
    build.land_asks(s);
    Timeline {
        repo: pull.repo.clone(),
        pr: pull.number,
        task: pull.task,
        changed_lines: pull.changed_lines,
        merged_at: pull.merged,
        stages: build.finish(),
    }
}

/// `45s`, `12m`, `3.4h`, `2.1d`.
pub(crate) fn duration(seconds: i64) -> String {
    let abs = seconds.unsigned_abs();
    let sign = if seconds < 0 { "-" } else { "" };
    match abs {
        0..60 => format!("{sign}{abs}s"),
        60..3600 => format!("{sign}{}m", (abs + 30) / 60),
        3600..172_800 => format!("{sign}{:.1}h", abs as f64 / 3600.),
        _ => format!("{sign}{:.1}d", abs as f64 / 86_400.),
    }
}

impl Timeline {
    pub fn render(&self) -> String {
        let task = self
            .task
            .map_or_else(|| "unknown".to_owned(), |n| format!("#{n}"));
        let size = self
            .changed_lines
            .map_or_else(|| "unknown".to_owned(), |n| n.to_string());
        let mut out = format!(
            "{}#{} (task {task}), changed lines: {size}\n",
            self.repo, self.pr
        );
        for line in &self.stages {
            let at = line.at.map_or_else(
                || "unknown".to_owned(),
                |at| at.to_rfc3339_opts(SecondsFormat::Secs, true),
            );
            let gap = line
                .gap_s
                .map_or_else(|| "-".to_owned(), |s| format!("+{}", duration(s)));
            writeln!(
                out,
                "{:<24}  {at:<20}  {gap:>7}  {}",
                line.stage.name(),
                line.record
            )
            .expect("writing to a string");
        }
        out
    }
}

#[cfg(test)]
mod tests;
