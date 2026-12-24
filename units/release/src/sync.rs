//! The sync of GitHub with the forge (hgl-ai#4350; the design on hgl-ai#4341, section 2):
//! on the tick `github-sync`, at the operator's `sync REPO` and at each start of the
//! service, GitHub's `main` of each repository that the settings name is brought up to the
//! forge's. What changes on GitHub first, the tap, comes to the forge instead. It asks
//! nobody.
//!
//! A repository goes after those whose commits it pins. One that cannot be synced is tried
//! again until its limit, and then stops with its reason; the others go on. Nothing is
//! written down: each sync reads both sides first and does only what is missing, so one that
//! was cut off anywhere is right after the next. How each stands is in the unit's `health`,
//! which `hgl-ai release status` shows.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use anyhow::{Context as _, Result, anyhow, ensure};
use chrono::{DateTime, Duration};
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
    sources::{Foreign, Forge, Github, Wrong, wrong},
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

pub struct Syncer {
    hub: Arc<dyn Hub>,
    list: Arc<List>,
    figures: Arc<Live<Figures>>,
    forge: Arc<dyn Forge>,
    github: Arc<dyn Github>,
    stands: Mutex<BTreeMap<String, Stand>>,
    wake: Notify,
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
            wake: Notify::new(),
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

    /// Sync this repository now, with a new limit. An error says why it is not synced here.
    pub fn ask(&self, repo: &str) -> Result<(), String> {
        if !listed(&self.list, repo) {
            return Err(format!("{repo} is not in the release list"));
        }
        if !self.figures().serves(repo) {
            return Err(format!(
                "the unit does not sync {repo}: `serves` of [release.sync] does not name it"
            ));
        }
        self.want([repo.to_owned()]);
        Ok(())
    }

    /// Sync every repository that the settings name.
    pub fn ask_all(&self) {
        self.want(self.figures().serves);
    }

    fn want(&self, repos: impl IntoIterator<Item = String>) {
        let at = self.now();
        for repo in repos {
            self.stands().entry(repo).or_default().due = Some(Due { at, failed: None });
        }
        self.wake.notify_one();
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
            }
        }
        let stands = self.stands();
        let next = stands.values().filter_map(|s| Some(s.due.as_ref()?.at));
        next.min()
    }

    /// Sync a repository, and note how that went.
    async fn try_one(&self, repo: &str, figures: &Figures, tried: &mut BTreeSet<String>) {
        tried.insert(repo.to_owned());
        // A wish that comes from now on is another one.
        let was = self.stands().entry(repo.to_owned()).or_default().due.take();
        let went = match self
            .list
            .synced(repo)
            .is_some_and(|s| s.from == From::Github)
        {
            true => self.to_forge(repo).await,
            false => self.to_github(repo, figures, tried).await,
        };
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
                stand.end = Some(End::Synced(now, commit));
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
        stand.end = Some(End::Stopped {
            at: now,
            reason: format!("{reason}{limit}"),
            command: format!("hgl-ai release sync {first}"),
        });
    }

    /// GitHub's `main` up to the forge's.
    async fn to_github(
        &self,
        repo: &str,
        figures: &Figures,
        tried: &mut BTreeSet<String>,
    ) -> Result<String> {
        let (forge, github) = (self.forge.as_ref(), self.github.as_ref());
        let seen = forge.look(repo).await;
        let main = seen.context("the forge cannot be read")?.main;
        if github.on_main(repo, &main).await? {
            return Ok(main);
        }
        for (of, commit) in cut::pins(forge, &self.list, repo, &main).await? {
            let there = async || {
                let there = github.on_main(&of, &commit).await;
                there.with_context(|| format!("GitHub's main of {of} cannot be read"))
            };
            if there().await? {
                continue;
            }
            // One that waits for this repository itself, or was tried just now, is not again.
            if figures.serves(&of) && !tried.contains(&of) {
                Box::pin(self.try_one(&of, figures, tried)).await;
                if there().await? {
                    continue;
                }
            }
            let served = figures.serves(&of);
            let repo = of;
            return Err(Pinned {
                repo,
                commit,
                served,
            }
            .into());
        }
        github.bring_up(repo, &main, &figures.committer).await?;
        Ok(main)
    }

    /// The forge's `main` forward to GitHub's.
    async fn to_forge(&self, repo: &str) -> Result<String> {
        let (forge, github) = (self.forge.as_ref(), self.github.as_ref());
        let look = async || {
            let seen = forge.look(repo).await;
            anyhow::Ok(seen.context("the forge cannot be read")?.main)
        };
        let from = look().await?;
        let main = github.take_main(repo).await?;
        if from == main {
            return Ok(main);
        }
        if let Some(own) = forge.beyond(repo, &from, &main).await?.first() {
            let (commit, at) = (own.commit.clone(), own.at);
            return Err(Foreign { commit, at }.into());
        }
        let pushed = forge.push_main(repo, &main, &from).await;
        // The answer to a push can be lost: what counts is what is there.
        let there = look().await?;
        if there != main {
            pushed.context("the forge did not take main")?;
            return Err(anyhow!("the forge's main is at {there}, not at {main}"));
        }
        Ok(main)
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
        // Only what stays the same for this commit, since the key goes with the whole body.
        // A time that is still to come would hide the issue from a later try.
        let first = match *at <= self.now() {
            true => *at,
            false => DateTime::UNIX_EPOCH,
        };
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
            first,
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
