//! The tables of `[release]` that are read again at each use, so that a change needs no
//! restart ([`Live`]): `prepare` here, whose releases the unit prepares and every figure it
//! goes by, `sync` in [`crate::sync`], and `public` in [`crate::github::figures`]. A table that cannot be taken changes
//! nothing: the last good one stays in force, and `health` says so with what is in force.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Mutex, PoisonError},
};

use anyhow::{Context as _, Result, anyhow, ensure};
use chrono::Duration;
use hgl_ai_kit::{
    settings::{self, parse_duration},
    way::Check,
};
use serde::{Deserialize, Serialize};

use crate::list::{Entry, List, Prepare};

/// Whether a release whose proofs all hold needs the owner's yes (hgl-ai#4354).
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Approval {
    /// Every proof there: goes out without a question.
    #[default]
    None,
    /// Every proof there: one question to the owner first.
    Owner,
}

impl Approval {
    pub fn word(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Owner => "owner",
        }
    }
}

/// The table as it is written. Each key may be left out.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Table {
    serves: Vec<String>,
    approval: BTreeMap<String, String>,
    every_days: BTreeMap<String, u64>,
    timeout: BTreeMap<String, String>,
    fetch_wait: Option<String>,
    ask_wait: Option<String>,
    retry_every: Option<String>,
    retry_for: Option<String>,
    look_every: Option<String>,
    max_changes: Option<usize>,
    max_title: Option<usize>,
    max_note_bytes: Option<usize>,
    gate: BTreeMap<String, Vec<String>>,
    status_by: Vec<String>,
    status_wait: Option<String>,
    landed_wait: Option<String>,
    max_issues: Option<usize>,
    keep_receipts: Option<String>,
    max_findings: Option<usize>,
    stop_wait: Option<String>,
    watch_every: Option<String>,
    start_wait: Option<String>,
    reruns: Option<u64>,
}

/// What is in force.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Figures {
    /// The repositories whose releases the unit prepares: those that v3's lander serves,
    /// since their landings and receipts are on v3's hub only from then.
    pub serves: Vec<String>,
    /// Whether each repository needs the owner's yes (`owner`) or goes out once every proof
    /// holds (`none`, the default).
    approval: BTreeMap<String, Approval>,
    every_days: BTreeMap<String, u64>,
    timeout: BTreeMap<String, String>,
    /// How long one command of git, or one read of the forge, may take.
    pub fetch_wait: Duration,
    /// How long the forge adaptor, the builder or the coordinator has to answer.
    pub ask_wait: Duration,
    /// When a step that failed is tried again, and for how long before the run stops.
    pub retry_every: Duration,
    pub retry_for: Duration,
    /// How often a run that waits is looked at when no event comes, and how long after a
    /// request for a review that came to nothing it is asked again.
    pub look_every: Duration,
    /// The most landings of one release, characters of a headline and bytes of a note.
    pub max_changes: usize,
    pub max_title: usize,
    pub max_note_bytes: usize,
    /// The platforms of each repository's gate, as the landing settings have them. Those are
    /// the lander's to read, so they are said here again. Without a row nothing is proven.
    gate: BTreeMap<String, Vec<String>>,
    /// The forge logins whose commit status counts as a proof.
    pub status_by: Vec<String>,
    /// How long a commit status may be missing before an issue asks for it.
    pub status_wait: Duration,
    /// How long the lander has to say what a landing was, once an issue is closed.
    pub landed_wait: Duration,
    /// The most issues that a run has open at once for what is missing.
    pub max_issues: usize,
    /// How long a receipt is kept whose pull request has not landed.
    pub keep_receipts: Duration,
    /// The most characters of a review's findings on the issue that asked for it.
    pub max_findings: usize,
    /// How long a run may be held by what can go by itself, such as a need that nothing brings
    /// yet or a label that is missing, before the operator is told.
    pub stop_wait: Duration,
    /// How often a workflow that is under way at GitHub is looked at.
    pub watch_every: Duration,
    /// How long GitHub may take to show a workflow that was started, before it is started again;
    /// and one that a tag or a release page starts by itself, before the run stops.
    pub start_wait: Duration,
    /// How often the failed jobs of a release's workflow run again by themselves.
    pub reruns: u64,
}

impl Default for Figures {
    fn default() -> Self {
        Self {
            serves: Vec::new(),
            approval: BTreeMap::new(),
            every_days: BTreeMap::new(),
            timeout: BTreeMap::new(),
            fetch_wait: Duration::minutes(10),
            ask_wait: Duration::minutes(1),
            retry_every: Duration::minutes(1),
            retry_for: Duration::hours(1),
            look_every: Duration::hours(1),
            max_changes: 1000,
            max_title: 200,
            max_note_bytes: 131_072,
            gate: BTreeMap::new(),
            status_by: Vec::new(),
            status_wait: Duration::hours(3),
            landed_wait: Duration::minutes(15),
            max_issues: 10,
            keep_receipts: Duration::days(30),
            max_findings: 20_000,
            stop_wait: Duration::minutes(15),
            watch_every: Duration::minutes(1),
            start_wait: Duration::minutes(10),
            reruns: 1,
        }
    }
}

/// A table that [`Live`] keeps. Its default is in force until one was taken.
pub trait Kept: Clone + Default {
    /// Its key in `[release]`, and the name of its check in `health`.
    const NAME: &'static str;

    /// From the whole of `[release]`. No error shows a value.
    fn of(release: &mut toml::Table, list: &List) -> Result<Self>;

    /// What is in force, in one line.
    fn line(&self, list: &List) -> String;
}

/// Take one table of `[release]`. Without it, each key of it is left out.
pub(crate) fn table<T: Default + serde::de::DeserializeOwned>(
    release: &mut toml::Table,
    key: &str,
) -> Result<T> {
    match release.remove(key) {
        None => Ok(T::default()),
        Some(table) => table
            .try_into()
            .map_err(|e: toml::de::Error| anyhow!("{}", e.message())),
    }
}

pub(crate) fn wait(key: &str, value: Option<String>, default: Duration) -> Result<Duration> {
    match value {
        None => Ok(default),
        Some(text) => parse_duration(&text)
            .filter(|d| !d.is_zero())
            .and_then(|d| Duration::from_std(d).ok())
            .filter(|d| *d <= Duration::days(30))
            .with_context(|| format!("{key} is not a duration of at most 30 days")),
    }
}

pub(crate) fn count(key: &str, value: Option<usize>, default: usize, most: usize) -> Result<usize> {
    let value = value.unwrap_or(default);
    ensure!((1..=most).contains(&value), "{key} is not from 1 to {most}");
    Ok(value)
}

impl Kept for Figures {
    const NAME: &'static str = "prepare";

    fn of(release: &mut toml::Table, list: &List) -> Result<Self> {
        let table: Table = table(release, Self::NAME)?;
        for repo in table.serves.iter().chain(table.timeout.keys()) {
            ensure!(
                list.release(repo).is_some(),
                "{repo} is not a released repository of the list"
            );
        }
        for (repo, days) in &table.every_days {
            let by_days = |r: &Entry| matches!(r.prepare, Some(Prepare::EveryDays(_)));
            ensure!(
                list.release(repo).is_some_and(by_days),
                "every_days.{repo}: the list does not prepare it by days"
            );
            ensure!(
                (1..=3650).contains(days),
                "every_days.{repo} is not from 1 to 3650"
            );
        }
        for (repo, limit) in &table.timeout {
            wait(
                &format!("timeout.{repo}"),
                Some(limit.clone()),
                Duration::zero(),
            )?;
        }
        for (repo, platforms) in &table.gate {
            ensure!(
                list.release(repo).is_some(),
                "gate.{repo}: not a released repository of the list"
            );
            let known: BTreeSet<_> = platforms.iter().collect();
            ensure!(
                !known.is_empty()
                    && known.len() == platforms.len()
                    && known.iter().all(|p| crate::proof::is_platform(p)),
                "gate.{repo} is not a list of platforms such as linux-x86_64, each once"
            );
        }
        let mut approval = BTreeMap::new();
        for (repo, value) in &table.approval {
            ensure!(
                list.release(repo).is_some(),
                "approval.{repo}: not a released repository of the list"
            );
            let mode = match value.as_str() {
                "none" => Approval::None,
                "owner" => Approval::Owner,
                _ => anyhow::bail!("approval.{repo} is not none or owner"),
            };
            approval.insert(repo.clone(), mode);
        }
        let login = |s: &String| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic());
        ensure!(
            table.status_by.iter().all(login),
            "status_by is not a list of forge logins"
        );
        let d = Self::default();
        let reruns = table.reruns.unwrap_or(d.reruns);
        ensure!(reruns <= 10, "reruns is not from 0 to 10");
        Ok(Self {
            reruns,
            serves: table.serves,
            approval,
            gate: table.gate,
            status_by: table.status_by,
            status_wait: wait("status_wait", table.status_wait, d.status_wait)?,
            landed_wait: wait("landed_wait", table.landed_wait, d.landed_wait)?,
            max_issues: count("max_issues", table.max_issues, d.max_issues, 1000)?,
            keep_receipts: wait("keep_receipts", table.keep_receipts, d.keep_receipts)?,
            max_findings: count("max_findings", table.max_findings, d.max_findings, 60_000)?,
            stop_wait: wait("stop_wait", table.stop_wait, d.stop_wait)?,
            watch_every: wait("watch_every", table.watch_every, d.watch_every)?,
            start_wait: wait("start_wait", table.start_wait, d.start_wait)?,
            every_days: table.every_days,
            timeout: table.timeout,
            fetch_wait: wait("fetch_wait", table.fetch_wait, d.fetch_wait)?,
            ask_wait: wait("ask_wait", table.ask_wait, d.ask_wait)?,
            retry_every: wait("retry_every", table.retry_every, d.retry_every)?,
            retry_for: wait("retry_for", table.retry_for, d.retry_for)?,
            look_every: wait("look_every", table.look_every, d.look_every)?,
            // A document of the hub has at most 1 MiB, and these three fill it.
            max_changes: count("max_changes", table.max_changes, d.max_changes, 2500)?,
            max_title: count("max_title", table.max_title, d.max_title, 200)?,
            max_note_bytes: count(
                "max_note_bytes",
                table.max_note_bytes,
                d.max_note_bytes,
                262_144,
            )?,
        })
    }

    fn line(&self, list: &List) -> String {
        let serves = match self.serves.is_empty() {
            true => "no repository ([release.prepare] serves)".into(),
            false => self.serves.join(", "),
        };
        let of = |value: &dyn Fn(&Entry) -> Option<String>| {
            let rows = list.releases.iter();
            let rows = rows.filter_map(|r| Some(format!("{} {}", r.repo, value(r)?)));
            rows.collect::<Vec<_>>().join(", ")
        };
        format!(
            "prepares {serves}; approval: {}; every_days: {}; timeout: {}; fetch_wait {}s, \
             ask_wait {}s, retry_every {}s, retry_for {}s, look_every {}s, max_changes {}, \
             max_title {}, max_note_bytes {}, gate: {}; status_by {}, status_wait {}s, \
             landed_wait {}s, max_issues {}, keep_receipts {}s, max_findings {}, stop_wait {}s, \
             watch_every {}s, start_wait {}s, reruns {}",
            of(&|r| Some(self.approval(&r.repo).word().to_owned())),
            of(&|r| self.every_days(r).map(|d| d.to_string())),
            of(&|r| self.timeout(r).map(str::to_owned)),
            self.fetch_wait.num_seconds(),
            self.ask_wait.num_seconds(),
            self.retry_every.num_seconds(),
            self.retry_for.num_seconds(),
            self.look_every.num_seconds(),
            self.max_changes,
            self.max_title,
            self.max_note_bytes,
            of(&|r| Some(self.gate(r).map_or("not set".into(), |g| g.join(" ")))),
            match self.status_by.is_empty() {
                true => "nobody".into(),
                false => self.status_by.join(" "),
            },
            self.status_wait.num_seconds(),
            self.landed_wait.num_seconds(),
            self.max_issues,
            self.keep_receipts.num_seconds(),
            self.max_findings,
            self.stop_wait.num_seconds(),
            self.watch_every.num_seconds(),
            self.start_wait.num_seconds(),
            self.reruns,
        )
    }
}

impl Figures {
    pub fn serves(&self, repo: &str) -> bool {
        self.serves.iter().any(|r| r == repo)
    }

    /// Whether a release of `repo` needs the owner's yes once every proof holds. No row means
    /// `none`.
    pub fn approval(&self, repo: &str) -> Approval {
        self.approval.get(repo).copied().unwrap_or(Approval::None)
    }

    /// The platforms of its gate. `None`: nobody has said them.
    pub fn gate(&self, r: &Entry) -> Option<&[String]> {
        self.gate.get(&r.repo).map(Vec::as_slice)
    }

    /// Every how many days a release is prepared: the setting, or else the list's figure.
    pub fn every_days(&self, r: &Entry) -> Option<u64> {
        match r.prepare {
            Some(Prepare::EveryDays(days)) => {
                Some(self.every_days.get(&r.repo).copied().unwrap_or(days))
            }
            _ => None,
        }
    }

    /// The limit of the release's workflows: the setting, or else the list's figure.
    pub fn timeout<'a>(&'a self, r: &'a Entry) -> Option<&'a str> {
        self.timeout
            .get(&r.repo)
            .map(String::as_str)
            .or_else(|| r.how.timeout())
    }

    /// That limit as a time.
    pub fn limit(&self, r: &Entry) -> Result<Duration> {
        let limit = self.timeout(r).context("its workflows have no limit")?;
        wait("timeout", Some(limit.to_owned()), Duration::zero())
    }
}

/// One table of one host file.
pub struct Live<T = Figures> {
    file: Option<PathBuf>,
    /// The last good one, whether a table was read well once, and why the file's is not in force.
    held: Mutex<(T, bool, Option<String>)>,
}

impl<T: Kept> Live<T> {
    /// `None`: the default, for [`Figures`] with no repository served.
    pub fn new(file: Option<PathBuf>) -> Self {
        Self {
            file,
            held: Mutex::new((T::default(), false, None)),
        }
    }

    /// These figures, which no file changes.
    pub fn fixed(figures: T) -> Self {
        Self {
            file: None,
            held: Mutex::new((figures, false, None)),
        }
    }

    /// Whether a table was read well at least once. Until then, no release goes out.
    pub fn taken(&self) -> bool {
        self.held.lock().unwrap_or_else(PoisonError::into_inner).1
    }

    /// Read again.
    pub fn now(&self, list: &List) -> T {
        let read = self.read(list);
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let read = read.map(|read| read.unwrap_or_else(|| held.0.clone()));
        let refused = match read {
            Ok(figures) => {
                held.0 = figures;
                held.1 = true;
                None
            }
            Err(why) => Some(format!("{why:#}")),
        };
        if held.2 != refused {
            match &refused {
                Some(why) => tracing::warn!(%why, "[release.{}] is not taken", T::NAME),
                None => tracing::info!("[release.{}] is taken again", T::NAME),
            }
            held.2 = refused;
        }
        held.0.clone()
    }

    /// `None`: there is no file, so what is held stays.
    fn read(&self, list: &List) -> Result<Option<T>> {
        let Some(file) = &self.file else {
            return Ok(None);
        };
        // The errors' own texts quote the file, which names more than these figures.
        let mut table: toml::Table = settings::load_from(file, "release")
            .map_err(|_| anyhow!("the host file cannot be read as TOML"))?;
        T::of(&mut table, list).map(Some)
    }

    /// What is in force, for `health`.
    pub fn check(&self, list: &List) -> Check {
        let line = self.now(list).line(list);
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        match (&held.2, held.1) {
            (None, _) => Check::ok(T::NAME, line),
            (Some(why), true) => Check::warn(
                T::NAME,
                format!(
                    "[release.{}] is not taken: {why}. In force: {line}",
                    T::NAME
                ),
                format!(
                    "mend [release.{}] of the host file; it needs no restart",
                    T::NAME
                ),
            ),
            (Some(why), false) => Check::warn(
                T::NAME,
                format!(
                    "[release.{}] is not taken: {why}. No table has been read yet",
                    T::NAME
                ),
                format!(
                    "mend [release.{}] of the host file; it needs no restart",
                    T::NAME
                ),
            ),
        }
    }
}
