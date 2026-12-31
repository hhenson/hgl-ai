//! The sync of GitHub with the forge (hgl-ai#4350; the design on hgl-ai#4341, section 2):
//! on the tick `github-sync`, at the operator's `sync REPO` and at each start of the
//! service, GitHub's `main` of each repository that the settings name is brought up to the
//! forge's. What changes on GitHub first, the tap, comes to the forge instead. It asks
//! nobody.
//!
//! A repository goes after those whose commits it pins. One that cannot be synced is tried
//! again until its limit, and then stops with its reason; the others go on. Each sync reads
//! both sides first and does only what is missing, so one that was cut off anywhere is right
//! after the next. How each stands is in the unit's `health`, which `hgl-ai release status`
//! shows. Written down are only the stops that the operator was told of ([`crate::stops`]).

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context as _, Result, anyhow, ensure};
use chrono::Duration;
use hgl_ai_kit::{Hub, Time, clock::utc_stamp, way::Check};
use serde::Deserialize;
use tokio::sync::Notify;

use crate::{
    cut,
    figures::{Kept, Live, table, wait},
    git::is_person,
    issue::{self, Issue},
    list::{From, List},
    redact::line,
    sources::{Answered, At, Foreign, Forge, Github, Wrong, wrong},
    stops::{self, Of, Stop, When},
};

/// Of the check of each repository, before its name.
pub const CHECK: &str = "sync-";

/// `[release.sync]` as it is written. Each key may be left out.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Table {
    serves: Vec<String>,
    committer: Option<String>,
    ask_wait: Option<String>,
    retry_every: Option<String>,
    retry_for: Option<String>,
}

/// What is in force.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Figures {
    /// The repositories that are synced, in their order. One that another pins goes before
    /// it all the same.
    pub serves: Vec<String>,
    /// Who makes the sync commit: `NAME <ADDRESS>`.
    pub committer: String,
    /// How long the forge adaptor has to answer.
    pub ask_wait: Duration,
    /// When a repository that failed is tried again, and for how long before it stops.
    pub retry_every: Duration,
    pub retry_for: Duration,
}

impl Default for Figures {
    fn default() -> Self {
        Self {
            serves: Vec::new(),
            committer: "hgl-ai release <release@example.invalid>".into(),
            ask_wait: Duration::minutes(1),
            retry_every: Duration::minutes(1),
            retry_for: Duration::hours(1),
        }
    }
}

impl Figures {
    pub fn serves(&self, repo: &str) -> bool {
        self.serves.iter().any(|r| r == repo)
    }
}

fn listed(list: &List, repo: &str) -> bool {
    list.release(repo).is_some() || list.synced(repo).is_some()
}

impl Kept for Figures {
    const NAME: &'static str = "sync";

    fn of(release: &mut toml::Table, list: &List) -> Result<Self> {
        let table: Table = table(release, Self::NAME)?;
        let mut seen = BTreeSet::new();
        for repo in &table.serves {
            ensure!(listed(list, repo), "{repo} is not in the release list");
            ensure!(seen.insert(repo), "serves names {repo} twice");
        }
        let d = Self::default();
        let committer = table.committer.unwrap_or(d.committer);
        ensure!(is_person(&committer), "committer is not NAME <ADDRESS>");
        Ok(Self {
            serves: table.serves,
            committer,
            ask_wait: wait("ask_wait", table.ask_wait, d.ask_wait)?,
            retry_every: wait("retry_every", table.retry_every, d.retry_every)?,
            retry_for: wait("retry_for", table.retry_for, d.retry_for)?,
        })
    }

    fn line(&self, list: &List) -> String {
        let serves = match self.serves.is_empty() {
            true => "no repository ([release.sync] serves)".into(),
            false => self.serves.join(", "),
        };
        let all = list.releases.iter().map(|r| &r.repo);
        let all = all.chain(list.sync.iter().map(|s| &s.repo));
        let rest: Vec<_> = all.filter(|r| !self.serves(r)).cloned().collect();
        let rest = match rest.is_empty() {
            true => String::new(),
            false => format!("; of the list not {}", rest.join(", ")),
        };
        format!(
            "syncs {serves}{rest}; committer {}; ask_wait {}s, retry_every {}s, retry_for {}s",
            self.committer,
            self.ask_wait.num_seconds(),
            self.retry_every.num_seconds(),
            self.retry_for.num_seconds(),
        )
    }
}

/// A sync that is wanted.
#[derive(Clone, Debug)]
struct Due {
    /// When it is tried.
    at: Time,
    /// Its limit, from the first try that failed, and how many did, with why the last did.
    failed: Option<(Time, u64, String)>,
}

/// How the last sync that is over ended.
#[derive(Clone, Debug)]
enum End {
    /// Both sides are right, with the side that was brought up at this commit.
    Synced(Time, String),
    /// It goes on when it is asked again, or at the next tick.
    Stopped {
        at: Time,
        reason: String,
        command: String,
    },
}

#[derive(Clone, Debug, Default)]
struct Stand {
    due: Option<Due>,
    end: Option<End>,
    /// The number of the try that ended so.
    ended: u64,
    /// What each try found, until it is written down.
    news: Vec<News>,
    /// Since something was, not every event of its stops has gone out.
    unsent: bool,
}

/// What keeps a sync from passing, as `evt.release.stopped` knows it: the cause and what it
/// names.
type Cause = (String, Option<String>);

/// What a try found, for the stops that the operator is told of.
#[derive(Clone, Debug)]
struct News {
    way: Way,
    /// The sync stopped there.
    stop: Option<Stop>,
}

/// How far a try came. A check is a word, or where there is one for each of several things,
/// that word and the thing.
#[derive(Clone, Debug, Default)]
struct Way {
    /// It passed.
    whole: bool,
    past: BTreeSet<&'static str>,
    /// Of those that are one for each: the things that did not pass. Any other did, or is not
    /// there any more.
    left: BTreeMap<&'static str, BTreeSet<String>>,
}

impl Way {
    fn is_past(&self, check: &str) -> bool {
        let (word, thing) = check.split_once(' ').unwrap_or((check, ""));
        let left = self.left.get(word);
        self.whole || self.past.contains(word) || left.is_some_and(|left| !left.contains(thing))
    }
}

/// The checks of each act, in their order.
mod checks {
    pub const LOOK: &[&str] = &["look"];
    /// `Github::is_synced`. [`At`](crate::sources::At) says where it failed.
    pub const SYNCED: &[&str] = &["read", "main", "range", "tree-read", "tree"];
    pub const PINS: &[&str] = &["pins", "modules"];
    pub const PINNED: &[&str] = &["read-of"];
    pub const TAKE: &[&str] = &["read", "main", "fetch"];
    pub const PUSH: &[&str] = &["read-both", "foreign", "push", "after", "tree"];
}

/// A try that is under way.
struct Try {
    act: &'static str,
    checks: &'static [&'static str],
    /// The repository whose turn it is, of the pinned ones.
    of: Option<String>,
    way: Way,
}

impl Try {
    fn new() -> Self {
        Self {
            act: act::READ_FORGE,
            checks: checks::LOOK,
            of: None,
            way: Way::default(),
        }
    }

    fn goes_to(&mut self, act: &'static str, checks: &'static [&'static str]) {
        (self.act, self.checks, self.of) = (act, checks, None);
    }

    fn done(&mut self) {
        self.way.past.extend(self.checks);
    }

    /// What it failed at: the cause, and the check. Those of the act before that one are past.
    fn failed(&mut self, error: &anyhow::Error) -> (Cause, String) {
        let (cause, of) = cause_of(error, self.act);
        let word = match (cause.as_str(), error.downcast_ref::<At>()) {
            ("foreign_commit", _) => "foreign",
            ("no_main", _) => "main",
            ("other_tree", _) => "tree",
            ("submodule", _) => "modules",
            (_, Some(At::Range)) => "range",
            (_, Some(At::Tree)) => "tree-read",
            (_, Some(At::Fetch)) => "fetch",
            (_, Some(At::Push)) => "push",
            (_, Some(At::After)) => "after",
            (_, None) => self.checks[0],
        };
        if error.downcast_ref() == Some(&At::After) {
            self.way.past.extend(["read-both", "foreign", "push"]);
        }
        if let Some(at) = self.checks.iter().position(|check| *check == word) {
            self.way.past.extend(&self.checks[..at]);
        }
        let check = match (cause.as_str(), &of, &self.of) {
            ("other_tree", Some(commit), _) => {
                // GitHub's `main` is there now, and at no other.
                let left = BTreeSet::from([commit.clone()]);
                self.way.left.insert("tree", left);
                format!("tree {commit}")
            }
            (word @ ("pin" | "submodule"), Some(of), _) => format!("{word} {of}"),
            (_, _, Some(repo)) => format!("{word} {repo}"),
            _ => word.to_owned(),
        };
        ((cause, of), check)
    }
}

/// What a sync does when it fails.
mod act {
    pub const READ_FORGE: &str = "read-forge";
    pub const READ_GITHUB: &str = "read-github";
    pub const PUSH_FORGE: &str = "push-forge";
    pub const PUSH_GITHUB: &str = "push-github";
}

/// The cause of an error of `act`. Never by its wording, which can differ from try to try.
fn cause_of(error: &anyhow::Error, act: &str) -> Cause {
    let of = |cause: &str, of: Option<String>| (cause.to_owned(), of);
    if let Some(foreign) = error.downcast_ref::<Foreign>() {
        return of("foreign_commit", Some(foreign.commit.clone()));
    }
    if let Some(pinned) = error.downcast_ref::<Pinned>() {
        return of("pin", Some(pinned.repo.clone()));
    }
    if let Some(wrong) = error.downcast_ref::<Wrong>() {
        return match &wrong.cause {
            Some((cause, names)) => of(cause, names.clone()),
            None => of("wrong", Some(act.into())),
        };
    }
    let status = error.downcast_ref::<Answered>().map(|a| a.status);
    match status.filter(|status| (400..500).contains(status)) {
        Some(status) => of("limit", Some(format!("{act}:{status}"))),
        None => of("limit", Some(act.into())),
    }
}

/// A commit that a repository pins is not on GitHub's `main` of the other one.
#[derive(Debug)]
struct Pinned {
    repo: String,
    commit: String,
    /// Whether the settings have that one synced.
    served: bool,
}

impl std::fmt::Display for Pinned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { repo, commit, .. } = self;
        write!(
            f,
            "it pins {commit} of {repo}, which is not on GitHub's main"
        )?;
        match self.served {
            true => Ok(()),
            false => f.write_str(", and `serves` of [release.sync] does not name that one"),
        }
    }
}

impl std::error::Error for Pinned {}

/// How a sync stands for a run that waits for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Since {
    /// Nobody asked for one.
    Unasked,
    Open,
    Passed,
    /// It tells of its own stop.
    Stopped,
}

/// How far [`follow`] came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Past {
    /// The forge was read.
    Look,
    /// GitHub's `main` is in the copy, and is another one.
    Take,
    /// The forge's `main` holds no commit of its own.
    Own,
}

/// Move the forge's `main` of a repository that changes on GitHub first forward to GitHub's, and
/// say where it is then. [`Foreign`]: it holds a commit that GitHub's lacks, and stays.
pub async fn follow(
    forge: &dyn Forge,
    github: &dyn Github,
    repo: &str,
    past: &mut (dyn FnMut(Past) + Send),
) -> Result<String> {
    let look = async || {
        let seen = forge.look(repo).await;
        anyhow::Ok(seen.context("the forge cannot be read")?.main)
    };
    let from = look().await?;
    past(Past::Look);
    let main = github.take_main(repo).await?;
    if from == main {
        return Ok(main);
    }
    past(Past::Take);
    if let Some(own) = forge.beyond(repo, &from, &main).await?.first() {
        let (commit, at) = (own.commit.clone(), own.at);
        return Err(Foreign { commit, at }.into());
    }
    past(Past::Own);
    let pushed = forge.push_main(repo, &main, &from).await;
    // The answer to a push can be lost: what counts is what is there.
    let there = look().await?;
    if there != main {
        pushed.context("the forge did not take main")?;
        return Err(anyhow!("the forge's main is at {there}, not at {main}"));
    }
    Ok(main)
}

pub struct Syncer {
    hub: Arc<dyn Hub>,
    list: Arc<List>,
    figures: Arc<Live<Figures>>,
    forge: Arc<dyn Forge>,
    github: Arc<dyn Github>,
    stands: Mutex<BTreeMap<String, Stand>>,
    /// Counts the wishes and the tries, in one order.
    count: AtomicU64,
    wake: Notify,
    ended: Notify,
}

impl Syncer {
    pub fn new(
        hub: Arc<dyn Hub>,
        list: Arc<List>,
        figures: Arc<Live<Figures>>,
        forge: Arc<dyn Forge>,
        github: Arc<dyn Github>,
    ) -> Self {
        Self {
            hub,
            list,
            figures,
            forge,
            github,
            stands: Mutex::default(),
            count: AtomicU64::new(0),
            wake: Notify::new(),
            ended: Notify::new(),
        }
    }

    fn now(&self) -> Time {
        self.hub.clock().now()
    }

    fn figures(&self) -> Figures {
        self.figures.now(&self.list)
    }

    fn stands(&self) -> MutexGuard<'_, BTreeMap<String, Stand>> {
        self.stands.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // --- Wanting one --------------------------------------------------------------------

    /// Sync this repository now, with a new limit. The number of the wish, for [`Self::since`];
    /// an error says why it is not synced here.
    pub fn ask(&self, repo: &str) -> Result<u64, String> {
        if !listed(&self.list, repo) {
            return Err(format!("{repo} is not in the release list"));
        }
        if !self.figures().serves(repo) {
            return Err(format!(
                "the unit does not sync {repo}: `serves` of [release.sync] does not name it"
            ));
        }
        Ok(self.want([repo.to_owned()]))
    }

    /// Sync every repository that the settings name.
    pub fn ask_all(&self) {
        self.want(self.figures().serves);
    }

    fn want(&self, repos: impl IntoIterator<Item = String>) -> u64 {
        let at = self.now();
        let mut stands = self.stands();
        let asked = self.number();
        for repo in repos {
            stands.entry(repo).or_default().due = Some(Due { at, failed: None });
        }
        drop(stands);
        self.wake.notify_one();
        asked
    }

    /// The next number. It is taken with `stands` locked, so a try that takes a wish has a
    /// higher one than the wish.
    fn number(&self) -> u64 {
        self.count.fetch_add(1, Ordering::Relaxed) + 1
    }

    // --- Doing it -----------------------------------------------------------------------

    /// Sync what is wanted, when it is wanted, from the start of the service on: one that a
    /// stop of the service cut off is done now, and `health` can say how each stands.
    pub async fn drive(self: Arc<Self>) {
        self.ask_all();
        let clock = self.hub.clock();
        loop {
            let next = self.pass().await;
            let later = async {
                match next {
                    Some(at) => clock.until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = self.wake.notified() => {}
                () = later => {}
            }
        }
    }

    /// Try each repository whose time has come, once. When the next one is to be tried.
    pub async fn pass(&self) -> Option<Time> {
        let figures = self.figures();
        let now = self.now();
        let is_due = |stand: &Stand| stand.due.as_ref().is_some_and(|due| due.at <= now);
        let due: Vec<_> = {
            let mut stands = self.stands();
            // What the settings no longer name is not synced, and nothing is said of it.
            stands.retain(|repo, _| figures.serves(repo));
            let due = |repo: &&String| stands.get(*repo).is_some_and(is_due);
            figures.serves.iter().filter(due).cloned().collect()
        };
        let mut tried = BTreeSet::new();
        for repo in &due {
            if !tried.contains(repo) {
                self.try_one(repo, &figures, &mut tried).await;
                self.tell().await;
            }
        }
        // Also what could not be told at an earlier pass.
        let told = self.tell().await;
        let stands = self.stands();
        let next = stands.values().filter_map(|s| Some(s.due.as_ref()?.at));
        let again = (!told).then(|| self.now() + figures.retry_every);
        next.chain(again).min()
    }

    /// Tell the operator of each stop, once. Whether all could be.
    async fn tell(&self) -> bool {
        let repos: Vec<_> = self.stands().keys().cloned().collect();
        let mut told = true;
        for repo in repos {
            if let Err(e) = self.tell_of(&repo).await {
                let why = line(&format!("{e:#}"));
                tracing::warn!(%repo, %why, "a stop of its sync is not told of yet");
                told = false;
            }
        }
        told
    }

    /// All that the tries found is written down first, in their order. So a restart loses none
    /// of it while an event cannot go out.
    async fn tell_of(&self, repo: &str) -> Result<()> {
        let (hub, of) = (self.hub.as_ref(), Of { repo, run: None });
        let next = || self.stands().get(repo)?.news.first().cloned();
        while let Some(news) = next() {
            let past = |check: &str| news.way.is_past(check);
            stops::keep(hub, &of, news.stop.as_slice(), past).await?;
            if let Some(stand) = self.stands().get_mut(repo) {
                stand.news.remove(0);
                stand.unsent = true;
            }
        }
        let unsent = self.stands().get(repo).is_some_and(|stand| stand.unsent);
        if unsent {
            stops::send(hub, &of).await?;
            if let Some(stand) = self.stands().get_mut(repo) {
                stand.unsent = false;
            }
        }
        Ok(())
    }

    /// Whether the sync brings what `repo` lacks on GitHub since `since`, or tells why not. It
    /// does not where one passed since then, and before `before`, and it is still not there.
    pub fn brings(&self, repo: &str, since: Time, before: Time) -> bool {
        let passed = |stand: &Stand| match (&stand.due, &stand.end) {
            (None, Some(End::Synced(at, _))) => since <= *at && *at < before,
            _ => false,
        };
        self.figures().serves(repo) && !self.stands().get(repo).is_some_and(passed)
    }

    /// How the sync of `repo` has gone that was asked for with the number `asked`. One that was
    /// under way at that time may have read the forge before, and says nothing.
    pub fn since(&self, repo: &str, asked: u64) -> Since {
        match self.stands().get(repo) {
            None => Since::Unasked,
            Some(Stand { due: Some(_), .. }) => Since::Open,
            Some(Stand { end, ended, .. }) => match end {
                Some(End::Synced(..)) if *ended > asked => Since::Passed,
                Some(End::Stopped { .. }) if *ended > asked => Since::Stopped,
                // It is under way.
                _ => Since::Open,
            },
        }
    }

    /// Wait until a sync has passed or stopped since the last time.
    pub async fn ended(&self) {
        self.ended.notified().await;
    }

    /// Sync a repository, and note how that went.
    async fn try_one(&self, repo: &str, figures: &Figures, tried: &mut BTreeSet<String>) {
        tried.insert(repo.to_owned());
        // A wish that comes from now on is another one.
        let (was, number) = {
            let mut stands = self.stands();
            let was = stands.entry(repo.to_owned()).or_default().due.take();
            (was, self.number())
        };
        let mut now = Try::new();
        let went = match self
            .list
            .synced(repo)
            .is_some_and(|s| s.from == From::Github)
        {
            true => self.to_forge(repo, &mut now).await,
            false => self.to_github(repo, figures, tried, &mut now).await,
        };
        now.way.whole = went.is_ok();
        let met = went.as_ref().err().map(|e| now.failed(e));
        let way = now.way;
        let went = match went {
            Err(e) if e.is::<Foreign>() => Err(self.report(repo, e, figures).await),
            went => went,
        };
        let now = self.now();
        let failed = was.and_then(|due| due.failed);
        let mut stands = self.stands();
        let stand = stands.entry(repo.to_owned()).or_default();
        let error = match went {
            Ok(commit) => {
                tracing::info!(%repo, %commit, "synced");
                (stand.end, stand.ended) = (Some(End::Synced(now, commit)), number);
                stand.news.push(News { way, stop: None });
                self.ended.notify_one();
                return;
            }
            Err(e) => e,
        };
        let reason = line(&format!("{error:#}"));
        let (until, tries) = match failed {
            Some((until, tries, _)) => (until, tries + 1),
            None => (now + figures.retry_for, 1),
        };
        if !error.is::<Wrong>() && now < until {
            tracing::warn!(%repo, tries, why = %reason, "not synced, tried again later");
            let at = (now + figures.retry_every).min(until);
            let failed = Some((until, tries, reason));
            // One that was asked for meanwhile comes sooner, and has its own limit.
            stand.due.get_or_insert(Due { at, failed });
            stand.news.push(News { way, stop: None });
            return;
        }
        tracing::warn!(%repo, why = %reason, "the sync stops");
        // The one that it waits for has to go first.
        let first = error.downcast_ref::<Pinned>().filter(|p| p.served);
        let first = first.map_or(repo, |p| p.repo.as_str());
        let limit = match error.is::<Wrong>() {
            true => "",
            false => " (tried until the limit)",
        };
        let reason = format!("{reason}{limit}");
        let command = format!("hgl-ai release sync {first}");
        let stop = met.map(|((cause, of), check)| Stop {
            cause,
            of,
            step: None,
            reason: reason.clone(),
            command: Some(command.clone()),
            check,
            id: None,
            at: Some(utc_stamp(now)),
            when: When::Now,
        });
        stand.news.push(News { way, stop });
        stand.end = Some(End::Stopped {
            at: now,
            reason,
            command,
        });
        stand.ended = number;
        self.ended.notify_one();
    }

    /// GitHub's `main` up to the forge's.
    async fn to_github(
        &self,
        repo: &str,
        figures: &Figures,
        tried: &mut BTreeSet<String>,
        now: &mut Try,
    ) -> Result<String> {
        let (forge, github) = (self.forge.as_ref(), self.github.as_ref());
        let seen = forge.look(repo).await;
        let main = seen.context("the forge cannot be read")?.main;
        now.done();
        now.goes_to(act::READ_GITHUB, checks::SYNCED);
        if github.is_synced(repo, &main).await? {
            return Ok(main);
        }
        // GitHub's does not hold it, so no tree was read, and none is wrong.
        now.way.past.extend(["read", "main", "range", "tree"]);
        now.goes_to(act::READ_FORGE, checks::PINS);
        let all = forge.pins(repo, &main).await?;
        now.done();
        let unnamed = all.iter().filter(|pin| pin.url.is_none());
        let unnamed = unnamed.map(|pin| line(&pin.path)).collect();
        now.way.left.insert("submodule", unnamed);
        let pins = cut::listed(&self.list, &main, &all)?;
        let repos: BTreeSet<_> = pins.iter().map(|(of, _)| of.clone()).collect();
        now.way.left.insert("read-of", repos.clone());
        now.way.left.insert("pin", repos);
        for (at, (of, commit)) in pins.iter().enumerate() {
            now.goes_to(act::READ_GITHUB, checks::PINNED);
            now.of = Some(of.clone());
            // It can be pinned at two commits.
            let last = !pins[at + 1..].iter().any(|(next, _)| next == of);
            let mut passes = |check: &str| {
                if let Some(left) = now.way.left.get_mut(check).filter(|_| last) {
                    left.remove(of);
                }
            };
            let there = async || {
                let there = github.on_main(of, commit).await;
                there.with_context(|| format!("GitHub's main of {of} cannot be read"))
            };
            let mut held = there().await?;
            // One that waits for this repository itself, or was tried just now, is not again.
            if !held && figures.serves(of) && !tried.contains(of) {
                Box::pin(self.try_one(of, figures, tried)).await;
                held = there().await?;
            }
            passes("read-of");
            if !held {
                return Err(Pinned {
                    repo: of.clone(),
                    commit: commit.clone(),
                    served: figures.serves(of),
                }
                .into());
            }
            passes("pin");
        }
        now.goes_to(act::PUSH_GITHUB, checks::PUSH);
        github.bring_up(repo, &main, &figures.committer).await?;
        Ok(main)
    }

    /// The forge's `main` forward to GitHub's.
    async fn to_forge(&self, repo: &str, now: &mut Try) -> Result<String> {
        let mut past = |past| match past {
            Past::Look => {
                now.done();
                now.goes_to(act::READ_GITHUB, checks::TAKE);
            }
            Past::Take => {
                now.done();
                now.goes_to(act::PUSH_FORGE, checks::PUSH);
            }
            Past::Own => {
                now.way.past.extend(["read-both", "foreign"]);
                now.goes_to(act::PUSH_FORGE, &["push"]);
            }
        };
        follow(self.forge.as_ref(), self.github.as_ref(), repo, &mut past).await
    }

    /// File the one issue for a commit that only the side has which is brought up. The
    /// error that the sync ends with.
    async fn report(&self, repo: &str, error: anyhow::Error, figures: &Figures) -> anyhow::Error {
        let Some(Foreign { commit, at }) = error.downcast_ref::<Foreign>() else {
            return error;
        };
        let from_github = self
            .list
            .synced(repo)
            .is_some_and(|s| s.from == From::Github);
        let (has, lacks) = match from_github {
            true => ("The forge", "GitHub"),
            false => ("GitHub", "the forge"),
        };
        let what = format!("{has}'s main holds {commit}, which {lacks}'s lacks");
        let way = match from_github {
            true => format!(
                "`{repo}` changes on GitHub first, and the forge's `main` only follows. Make \
                 the change on GitHub: merge the commit itself there, not a copy of it."
            ),
            false => format!(
                "Bring it to the forge as an ordinary change: a branch that merges the commit \
                 itself (`git merge {commit}`), not a copy of it, so that `main` holds it \
                 afterwards."
            ),
        };
        let issue = Issue {
            key: format!("sync:{repo}:{}", &commit[..12]),
            repo,
            title: format!("Sync with GitHub stops: {has}'s main holds a commit of its own"),
            body: format!(
                "{what}, and it is no sync commit. The release unit pushes nothing over it.\n\n\
                 {way}\n\nThe next sync then passes; `hgl-ai release sync {repo}` does it at \
                 once.\n"
            ),
            // Only what stays the same for this commit, since the key goes with the whole
            // body. One that is still to come hides nothing: the adaptor looks from its own
            // first try, if that was earlier.
            first: *at,
        };
        match issue::file(self.hub.as_ref(), &issue, figures.ask_wait).await {
            Ok(n) => wrong(format!("{what}. Issue {repo}#{n} says how to put it right")),
            Err(e) => e.context(format!("{what}, and the issue for it is not filed")),
        }
    }

    // --- Saying how it stands -----------------------------------------------------------

    /// For `health`: the settings in force, and each repository that they name.
    pub fn checks(&self) -> Vec<Check> {
        let mut checks = vec![self.figures.check(&self.list)];
        let stands = self.stands();
        for repo in &self.figures().serves {
            let name = format!("{CHECK}{repo}");
            let stand = stands.get(repo).cloned().unwrap_or_default();
            checks.push(match (stand.due, stand.end) {
                (Some(due), end) => Check::ok(name, waits(&due, end.as_ref())),
                (
                    None,
                    Some(End::Stopped {
                        at,
                        reason,
                        command,
                    }),
                ) => Check::warn(name, format!("{reason}. Since {}", utc_stamp(at)), command),
                (None, Some(end)) => Check::ok(name, ended(&end)),
                (None, None) => Check::ok(name, "under way, or not asked for since the start"),
            });
        }
        checks
    }
}

fn ended(end: &End) -> String {
    match end {
        End::Synced(at, commit) => format!("in sync with {commit}, seen {}", utc_stamp(*at)),
        End::Stopped { at, reason, .. } => format!("stopped {}: {reason}", utc_stamp(*at)),
    }
}

fn waits(due: &Due, end: Option<&End>) -> String {
    let before = end.map_or_else(String::new, |end| format!("; before: {}", ended(end)));
    match &due.failed {
        None => format!("asked for{before}"),
        Some((until, tries, reason)) => format!(
            "not synced: {reason}; tries: {tries}, until {}{before}",
            utc_stamp(*until)
        ),
    }
}
