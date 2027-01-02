//! A forge and a GitHub in memory, and the unit's preparer and sync on them. No repository, address
//! or credential is real.
#![allow(dead_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

use async_trait::async_trait;
use chrono::Duration;
use hgl_ai_kit::{
    Clock as _, Ctx, Hub, Message, Reply, Running, Service, Time, Unit,
    adaptor::stamp::sha256_hex,
    clock::ScriptedClock,
    hub::memory::{MemoryClient, MemoryHub},
    testing::hub_process::OwnedDir,
};
use hgl_ai_release::{
    List,
    assets::Asset,
    figures::Live,
    installed::Installed,
    intake::Intake,
    list::Entry,
    prepare::{Act, Asked, Preparer, Started},
    published::{self, IndexFile, Indexed, Page, PageFile, Sum},
    revoked::Rules,
    run, schema, service,
    sources::{
        Answered, At, Extra, Foreign, Forge, Github, Landing, Opened, Pin, Publisher, Seen, Tagged,
        Unanswered, WorkflowRun, wrong, wrong_by,
    },
    sync::Syncer,
    tap::{Changed, Checked, Pull},
};
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore};

use super::inputs::CONTRACTS;

#[derive(Clone)]
struct Commit {
    landing: Landing,
    files: BTreeMap<String, String>,
    pins: Vec<Pin>,
}

#[derive(Default)]
struct Repo {
    line: Vec<Commit>,
    tags: Vec<String>,
    /// The commit of each tag of the forge that was put there with it.
    forge_tags: BTreeMap<String, String>,
    /// The tags of the forge as the last [`Forge::look`] saw them (matches `Fleet::own_tag`).
    seen_tags: BTreeMap<String, String>,
    public: BTreeMap<String, Tagged>,
    /// The commits that GitHub's `main` has.
    pushed: BTreeSet<String>,
    titles: BTreeMap<u64, String>,
    /// The commit that only the side has which a sync brings up.
    own: Option<String>,
    /// Where GitHub's `main` is, of what changes there first.
    first: Option<String>,
    /// When that commit was made. `None`: long ago.
    own_at: Option<Time>,
    /// Why a sync of this repository fails, while it does.
    down: Option<String>,
    /// What is wrong with GitHub's `main`: the cause and what it names.
    wrong: Option<(&'static str, Option<String>)>,
    /// The status by which GitHub refuses a push.
    refuses: Option<u16>,
    /// The one read that fails: `pins`, `is_synced` or `on_main`; or `after`, that after a push.
    fails: Option<&'static str>,
    /// Every landing is on GitHub's `main`.
    whole: bool,
    /// GitHub does not show what its `main` has, while this holds.
    lags: bool,
    /// The copy is new, and has nothing until the forge is looked at.
    bare: bool,
    gate: Option<Arc<Gate>>,
    /// Holds each fetch from the forge.
    fetches: Option<Arc<Gate>>,
    rehearsals: Rehearsals,
    out: Out,
    /// What the public has open on GitHub.
    opened: Vec<Opened>,
}

impl Repo {
    /// GitHub gets the tag, on this commit of the forge.
    fn tag(&mut self, tag: &str, commit: &str, at: Time) {
        let on = self.line.iter().find(|c| c.landing.commit == commit);
        let tagged = Tagged {
            commit: commit.into(),
            tree: on.unwrap().landing.tree.clone(),
            parents: Vec::new(),
            at,
        };
        self.public.insert(tag.into(), tagged);
    }
}

/// Holds each push of a sync, or each fetch, until it is let on.
pub struct Gate {
    came: Semaphore,
    open: Semaphore,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            came: Semaphore::new(0),
            open: Semaphore::new(0),
        }
    }
}

impl Gate {
    /// Wait until one has come, which is then held.
    pub async fn came(&self) {
        self.came.acquire().await.unwrap().forget();
    }

    /// Let one push on.
    pub fn open(&self) {
        self.open.add_permits(1);
    }

    /// Let all on from now on.
    pub fn stay_open(&self) {
        self.open.add_permits(Semaphore::MAX_PERMITS / 2);
    }

    async fn pass(&self) -> anyhow::Result<()> {
        self.came.add_permits(1);
        self.open.acquire().await?.forget();
        Ok(())
    }
}

/// What GitHub has of the workflows of one repository.
#[derive(Default)]
pub struct Rehearsals {
    /// Each commit has a run that ended well, which somebody started before.
    pub there: bool,
    /// How each run that is started from now on ends. `None`: it goes on.
    pub ends: Option<&'static str>,
    /// Each that was started: its workflow, its branch, its commit and its end.
    pub runs: Vec<(String, String, String, Option<&'static str>)>,
    /// Every commit that a branch was at, in order.
    pub branches: Vec<(String, String)>,
    /// GitHub refuses each start with this status, while there is one; 429 is the limit of
    /// requests.
    pub refuses: Option<u16>,
    /// The answer to a start is lost, while this holds.
    pub loses: bool,
    /// GitHub takes a start and nothing comes of it, while this holds.
    pub drops: bool,
    /// How often one was asked to start.
    pub asked: usize,
}

/// One run of a workflow on a tag. Its place in the list is its number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnTag {
    pub workflow: String,
    pub event: &'static str,
    pub tag: String,
    pub commit: String,
    pub attempt: u64,
    /// `None`: it goes on.
    pub ends: Option<&'static str>,
}

/// What a release does on GitHub once it was let out.
#[derive(Default)]
pub struct Out {
    /// Each change that was asked for and came to GitHub, in order.
    pub calls: Vec<String>,
    /// The workflow that a tag (`push`) or a release page (`release`) starts by itself.
    pub starts: Option<(&'static str, &'static str)>,
    /// How the next attempts end, in order. Without one it goes on.
    pub ends: Vec<&'static str>,
    pub runs: Vec<OnTag>,
    /// The release pages by their tag: the commit, the title and the note.
    pub pages: BTreeMap<String, (String, String, String)>,
    /// GitHub takes no change and says this, while there is one.
    pub refuses: Option<&'static str>,
    /// The answer to the next change is lost, though it is done.
    pub loses: bool,
    /// The next look at a workflow takes so long.
    pub slow: Option<(ScriptedClock, Duration)>,
    /// What comes before the next request to a workflow takes so long.
    pub slow_ask: Option<(ScriptedClock, Duration)>,
    /// The runs that GitHub has no more.
    pub deleted: BTreeSet<u64>,
    /// The next start, or the next run of failed jobs, is taken and nothing comes of it.
    pub drops: bool,
    /// The files of the release page by their name: the text of each, and whether GitHub gives
    /// another checksum for it than that of the text.
    pub files: BTreeMap<String, (String, bool)>,
    /// The package index by package, for any version: the name and the text of each file.
    pub index: BTreeMap<String, Vec<(String, String)>>,
    /// The versions that the Marketplace has.
    pub market: BTreeSet<String>,
    /// Of a tap: its pull requests, the files that each changes, the text of each file by the
    /// commit, or `main`, and its path, and the checks.
    pub pulls: Vec<Pull>,
    pub changed: Vec<Changed>,
    /// The first commit of each pull request. `None`: its head.
    pub first_commit: Option<String>,
    pub texts: BTreeMap<(String, String), String>,
    pub checks: Vec<Checked>,
    /// At the look at the release page after so many more, the tap of this name gets this check.
    pub starts_at_page: Option<(usize, &'static str, Checked)>,
    /// After so many more looks at the tag GitHub has it no more.
    pub tag_goes: Option<usize>,
}

impl Out {
    /// A change comes to GitHub.
    fn takes(&mut self, call: String) -> anyhow::Result<()> {
        if let Some(why) = self.refuses {
            anyhow::bail!("{why}");
        }
        self.calls.push(call);
        Ok(())
    }

    /// The next attempt's end.
    fn end(&mut self) -> Option<&'static str> {
        (!self.ends.is_empty()).then(|| self.ends.remove(0))
    }

    fn run(&mut self, workflow: &str, event: &'static str, tag: &str, commit: &str) {
        let ends = self.end();
        self.runs.push(OnTag {
            workflow: workflow.into(),
            event,
            tag: tag.into(),
            commit: commit.into(),
            attempt: 1,
            ends,
        });
    }

    /// What `event` starts by itself.
    fn starts(&mut self, event: &str, tag: &str, commit: &str) {
        if let Some((by, workflow)) = self.starts
            && by == event
        {
            self.run(workflow, by, tag, commit);
        }
    }

    fn answers(&mut self) -> anyhow::Result<()> {
        match std::mem::take(&mut self.loses) {
            true => Err(anyhow::anyhow!("it broke off").context(Unanswered)),
            false => Ok(()),
        }
    }
}

#[derive(Default)]
struct State {
    repos: BTreeMap<String, Repo>,
    count: u64,
    /// Why each read fails, while one does.
    down: Option<String>,
    /// The titles that were read, in order.
    titles_read: Vec<u64>,
    /// The repositories whose `main` was moved, in order.
    synced: Vec<String>,
    moved: Arc<Notify>,
}

#[derive(Clone, Default)]
pub struct World(Arc<Mutex<State>>);

impl World {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    /// Land a change of `files` on `main`; every other file stays.
    pub fn land(&self, repo: &str, subject: &str, files: &[(&str, &str)]) -> String {
        let mut state = self.lock();
        state.count += 1;
        let commit = format!("{:040x}", state.count);
        let landing = Landing {
            commit: commit.clone(),
            tree: format!("{:040x}", 0xa000_0000 + state.count),
            second: None,
            subject: subject.into(),
        };
        let line = &mut state.repos.entry(repo.into()).or_default().line;
        let (mut kept, pins) = line
            .last()
            .map(|c| (c.files.clone(), c.pins.clone()))
            .unwrap_or_default();
        kept.extend(files.iter().map(|(p, t)| ((*p).into(), (*t).into())));
        line.push(Commit {
            landing,
            files: kept,
            pins,
        });
        commit
    }

    /// The last landing is a merge of `head`.
    pub fn merged(&self, repo: &str, head: &str) {
        let mut state = self.lock();
        let line = &mut state.repos.get_mut(repo).unwrap().line;
        line.last_mut().unwrap().landing.second = Some(head.into());
    }

    /// Give the last landing a submodule.
    pub fn pin(&self, repo: &str, path: &str, url: Option<&str>, commit: &str) {
        let mut state = self.lock();
        let line = &mut state.repos.get_mut(repo).unwrap().line;
        line.last_mut().unwrap().pins.push(Pin {
            path: path.into(),
            commit: commit.into(),
            url: url.map(str::to_owned),
        });
    }

    /// The last landing pins nothing, whatever the one before did.
    pub fn unpin(&self, repo: &str) {
        let mut state = self.lock();
        let line = &mut state.repos.get_mut(repo).unwrap().line;
        line.last_mut().unwrap().pins.clear();
    }

    /// GitHub has the tag, on `commit` of the forge.
    pub fn publish(&self, repo: &str, tag: &str, commit: &str, at: Time) {
        let mut state = self.lock();
        let repo = state.repos.get_mut(repo).unwrap();
        repo.tag(tag, commit, at);
    }

    /// The forge never had the commit.
    pub fn forget(&self, repo: &str, commit: &str) {
        let mut state = self.lock();
        let line = &mut state.repos.get_mut(repo).unwrap().line;
        line.retain(|c| c.landing.commit != commit);
    }

    /// GitHub has the tag on a commit of its own, as v2 made them, with the tree of `of`.
    pub fn publish_sync(&self, repo: &str, tag: &str, of: &str, at: Time) {
        self.publish(repo, tag, of, at);
        let mut state = self.lock();
        let public = &mut state.repos.get_mut(repo).unwrap().public;
        public.get_mut(tag).unwrap().commit = "f".repeat(40);
    }

    /// The commit that the tag is on names these parents.
    pub fn parents(&self, repo: &str, tag: &str, parents: &[&str]) {
        let mut state = self.lock();
        let public = &mut state.repos.get_mut(repo).unwrap().public;
        let parents = parents.iter().map(|p| (*p).to_owned()).collect();
        public.get_mut(tag).unwrap().parents = parents;
    }

    /// The last landing has the tree of `of`, as a revert to it has.
    pub fn like(&self, repo: &str, of: &str) {
        let mut state = self.lock();
        let line = &mut state.repos.get_mut(repo).unwrap().line;
        let tree = line.iter().find(|c| c.landing.commit == of);
        let tree = tree.unwrap().landing.tree.clone();
        line.last_mut().unwrap().landing.tree = tree;
    }

    /// The last landing has the tree that GitHub's tag has.
    pub fn like_tag(&self, repo: &str, tag: &str) {
        let mut state = self.lock();
        let repo = state.repos.get_mut(repo).unwrap();
        let tree = repo.public[tag].tree.clone();
        repo.line.last_mut().unwrap().landing.tree = tree;
    }

    /// GitHub's tag is moved to another commit of its own, with the same tree.
    pub fn move_tag(&self, repo: &str, tag: &str, to: &str) {
        let mut state = self.lock();
        let public = &mut state.repos.get_mut(repo).unwrap().public;
        public.get_mut(tag).unwrap().commit = to.into();
    }

    /// The forge gets the tag: the release is out.
    pub fn forge_tag(&self, repo: &str, tag: &str) {
        let mut state = self.lock();
        let repo = state.repos.entry(repo.into()).or_default();
        repo.tags.push(tag.into());
    }

    /// The forge has the tag on this commit.
    pub fn forge_tag_at(&self, repo: &str, tag: &str, commit: &str) {
        self.forge_tag(repo, tag);
        let mut state = self.lock();
        let tags = &mut state.repos.get_mut(repo).unwrap().forge_tags;
        tags.insert(tag.into(), commit.into());
    }

    /// GitHub's `main` gets the commit.
    pub fn push(&self, repo: &str, commit: &str) {
        let mut state = self.lock();
        let repo = state.repos.entry(repo.into()).or_default();
        repo.pushed.insert(commit.into());
    }

    pub fn title(&self, repo: &str, pr: u64, title: &str) {
        let mut state = self.lock();
        let repo = state.repos.get_mut(repo).unwrap();
        repo.titles.insert(pr, title.into());
    }

    pub fn down(&self, why: Option<&str>) {
        self.lock().down = why.map(str::to_owned);
    }

    /// One side has a commit of its own, or no longer.
    pub fn own(&self, repo: &str, commit: Option<&str>) {
        let mut state = self.lock();
        let repo = state.repos.get_mut(repo).unwrap();
        repo.own = commit.map(str::to_owned);
    }

    /// The time of that commit.
    pub fn own_at(&self, repo: &str, at: Time) {
        self.lock().repos.get_mut(repo).unwrap().own_at = Some(at);
    }

    /// GitHub's `main` of what changes there first is at a new commit.
    pub fn first(&self, repo: &str, commit: &str) {
        let mut state = self.lock();
        state.repos.get_mut(repo).unwrap().first = Some(commit.into());
    }

    /// A sync of this repository alone fails.
    pub fn down_for(&self, repo: &str, why: Option<&str>) {
        let mut state = self.lock();
        state.repos.get_mut(repo).unwrap().down = why.map(str::to_owned);
    }

    /// Something is wrong with GitHub's `main`, or no longer.
    pub fn wrong(&self, repo: &str, cause: Option<(&'static str, Option<&str>)>) {
        let cause = cause.map(|(cause, of)| (cause, of.map(str::to_owned)));
        self.lock().repos.get_mut(repo).unwrap().wrong = cause;
    }

    /// This one read fails, or none does.
    pub fn fails(&self, repo: &str, read: Option<&'static str>) {
        self.lock().repos.get_mut(repo).unwrap().fails = read;
    }

    fn can(&self, repo: &str, read: &str) -> anyhow::Result<()> {
        match self.of(repo, |r| r.fails == Some(read))? {
            true => anyhow::bail!("{read} failed"),
            false => Ok(()),
        }
    }

    /// GitHub refuses each push, or no longer.
    pub fn refuses(&self, repo: &str, status: Option<u16>) {
        self.lock().repos.get_mut(repo).unwrap().refuses = status;
    }

    /// GitHub's `main` has every landing, and each cut was rehearsed there.
    pub fn rehearsed(&self, repo: &str) {
        self.lock().repos.get_mut(repo).unwrap().whole = true;
        self.rehearsals(repo, |r| r.there = true);
    }

    pub fn lags(&self, repo: &str, lags: bool) {
        self.lock().repos.get_mut(repo).unwrap().lags = lags;
    }

    /// The copy of the repository is made anew.
    pub fn bare(&self, repo: &str) {
        let mut state = self.lock();
        let of = state.repos.get_mut(repo).unwrap();
        of.bare = true;
        of.seen_tags.clear();
    }

    /// What the public has open on GitHub from now on.
    pub fn opened(&self, repo: &str, opened: Vec<Opened>) {
        let mut state = self.lock();
        state.repos.entry(repo.into()).or_default().opened = opened;
    }

    /// Hold each push of a sync of this repository from now on.
    pub fn gate(&self, repo: &str) -> Arc<Gate> {
        let gate = Arc::new(Gate::default());
        self.lock().repos.get_mut(repo).unwrap().gate = Some(gate.clone());
        gate
    }

    /// Hold each fetch of this repository from the forge from now on.
    pub fn hold_fetches(&self, repo: &str) -> Arc<Gate> {
        let gate = Arc::new(Gate::default());
        self.lock().repos.get_mut(repo).unwrap().fetches = Some(gate.clone());
        gate
    }

    /// Wait until a workflow of the repository was started.
    pub async fn until_rehearsed(&self, repo: &str) {
        let moved = self.lock().moved.clone();
        loop {
            let next = moved.notified();
            if self.rehearsals(repo, |r| !r.runs.is_empty()) {
                return;
            }
            next.await;
        }
    }

    pub fn rehearsals<T>(&self, repo: &str, with: impl FnOnce(&mut Rehearsals) -> T) -> T {
        with(&mut self.lock().repos.get_mut(repo).unwrap().rehearsals)
    }

    /// Whether a request is sent before its limit, after what comes before it.
    fn in_time(&self, repo: &str, until: Option<Time>) -> anyhow::Result<()> {
        if let Some((clock, by)) = self.out(repo, |out| out.slow_ask.take()) {
            clock.advance(by);
            anyhow::ensure!(until.is_none_or(|until| clock.now() < until), "too late");
        }
        Ok(())
    }

    pub fn out<T>(&self, repo: &str, with: impl FnOnce(&mut Out) -> T) -> T {
        with(&mut self.lock().repos.get_mut(repo).unwrap().out)
    }

    /// What was synced since the last time.
    pub fn synced(&self) -> Vec<String> {
        std::mem::take(&mut self.lock().synced)
    }

    /// Wait until these were synced since the last [`Self::synced`], and take them.
    pub async fn until_synced(&self, repos: &[&str]) {
        let moved = self.lock().moved.clone();
        loop {
            let next = moved.notified();
            if self.lock().synced == repos {
                break;
            }
            next.await;
        }
        self.synced();
    }

    pub fn main(&self, repo: &str) -> String {
        let state = self.lock();
        let last = state.repos[repo].line.last().unwrap();
        last.landing.commit.clone()
    }

    fn copied(&self, repo: &str) -> anyhow::Result<()> {
        match self.of(repo, |r| r.bare)? {
            true => anyhow::bail!("the copy of {repo} has no such commit"),
            false => Ok(()),
        }
    }

    fn up(&self, repo: &str) -> anyhow::Result<()> {
        match self.of(repo, |r| r.down.clone())? {
            Some(why) => anyhow::bail!("{why}"),
            None => Ok(()),
        }
    }

    pub fn titles_read(&self) -> Vec<u64> {
        self.lock().titles_read.clone()
    }

    fn of<T>(&self, repo: &str, read: impl FnOnce(&Repo) -> T) -> anyhow::Result<T> {
        let state = self.lock();
        if let Some(why) = &state.down {
            anyhow::bail!("{why}");
        }
        let repo = state.repos.get(repo);
        repo.map(read)
            .ok_or_else(|| anyhow::anyhow!("there is no such repository"))
    }
}

#[async_trait]
impl Forge for World {
    async fn look(&self, repo: &str) -> anyhow::Result<Seen> {
        if let Some(gate) = self.of(repo, |r| r.fetches.clone())? {
            gate.pass().await?;
        }
        let seen = self.of(repo, |r| Seen {
            main: r.line.last().unwrap().landing.commit.clone(),
            tags: r.tags.clone(),
        })?;
        let mut state = self.lock();
        let of = state.repos.get_mut(repo).unwrap();
        of.bare = false;
        of.seen_tags = of.forge_tags.clone();
        Ok(seen)
    }
    async fn line(&self, repo: &str, upto: &str) -> anyhow::Result<Vec<Landing>> {
        self.copied(repo)?;
        self.of(repo, |r| {
            let at = r.line.iter().position(|c| c.landing.commit == upto);
            let line = r.line[..=at.unwrap()].iter();
            line.map(|c| c.landing.clone()).collect()
        })
    }
    async fn texts(
        &self,
        repo: &str,
        files: &[(&str, &str)],
    ) -> anyhow::Result<Vec<Option<String>>> {
        self.copied(repo)?;
        self.of(repo, |r| {
            let text = |(at, path): &(&str, &str)| {
                let commit = r.line.iter().find(|c| c.landing.commit == *at);
                commit.unwrap().files.get(*path).cloned()
            };
            files.iter().map(text).collect()
        })
    }
    async fn pins(&self, repo: &str, commit: &str) -> anyhow::Result<Vec<Pin>> {
        self.can(repo, "pins")?;
        self.of(repo, |r| {
            let at = r.line.iter().find(|c| c.landing.commit == commit);
            at.unwrap().pins.clone()
        })
    }
    async fn own_tag(&self, repo: &str, tag: &str) -> anyhow::Result<Option<String>> {
        self.of(repo, |r| r.seen_tags.get(tag).cloned())
    }
    async fn push_tag(&self, repo: &str, tag: &str, commit: &str) -> anyhow::Result<()> {
        self.up(repo)?;
        let mut state = self.lock();
        let of = state.repos.get_mut(repo).unwrap();
        let old = of.forge_tags.insert(tag.into(), commit.into());
        assert!(old.is_none(), "a tag on the forge was pushed over");
        of.tags.push(tag.into());
        let answer = of.out.answers();
        // In the order of all that came to the forge.
        state.synced.push(format!("{repo} {tag} {commit}"));
        answer
    }
    async fn title(&self, repo: &str, pr: u64) -> anyhow::Result<String> {
        let title = self.of(repo, |r| r.titles.get(&pr).cloned())?;
        self.lock().titles_read.push(pr);
        title.ok_or_else(|| anyhow::anyhow!("there is no such pull request"))
    }
    async fn beyond(&self, repo: &str, _: &str, _: &str) -> anyhow::Result<Vec<Extra>> {
        let own = self.of(repo, |r| r.own.clone())?;
        let extra = |commit| Extra {
            commit,
            tree: "a".repeat(40),
            at: Time::UNIX_EPOCH,
            second: None,
        };
        Ok(own.into_iter().map(extra).collect())
    }
    async fn push_main(&self, repo: &str, commit: &str, from: &str) -> anyhow::Result<()> {
        self.up(repo)?;
        assert_eq!(self.main(repo), from);
        let mut state = self.lock();
        let line = &mut state.repos.get_mut(repo).unwrap().line;
        let mut next = line.last().unwrap().clone();
        next.landing.commit = commit.into();
        line.push(next);
        state.synced.push(repo.into());
        state.moved.notify_waiters();
        Ok(())
    }
}

#[async_trait]
impl Github for World {
    async fn tags(&self, repo: &str) -> anyhow::Result<Vec<String>> {
        self.of(repo, |r| r.public.keys().cloned().collect())
    }
    async fn tagged(&self, repo: &str, tag: &str) -> anyhow::Result<Tagged> {
        self.of(repo, |r| r.public[tag].clone())
    }
    async fn on_main(&self, repo: &str, commit: &str) -> anyhow::Result<bool> {
        self.can(repo, "on_main")?;
        self.of(repo, |r| !r.lags && (r.whole || r.pushed.contains(commit)))
    }
    async fn is_synced(&self, repo: &str, main: &str) -> anyhow::Result<bool> {
        self.can(repo, "is_synced")?;
        if let Some((cause, of)) = self.of(repo, |r| r.wrong.clone())? {
            return Err(wrong_by(cause, of.as_deref(), "GitHub's main is wrong"));
        }
        self.on_main(repo, main).await
    }
    async fn bring_up(&self, repo: &str, main: &str, _: &str) -> anyhow::Result<String> {
        self.up(repo)?;
        if let Some(gate) = self.of(repo, |r| r.gate.clone())? {
            gate.pass().await?;
        }
        let mut state = self.lock();
        let of = state.repos.get_mut(repo).unwrap();
        if let Some(commit) = of.own.clone() {
            let at = of.own_at.unwrap_or(Time::UNIX_EPOCH);
            return Err(Foreign { commit, at }.into());
        }
        if let Some(status) = of.refuses {
            let why = format!("GitHub answered {status}");
            return At::Push.of(Err(Answered { status, why }.into()));
        }
        if of.fails == Some("after") {
            return Err(wrong_by("no_main", None, "GitHub has no main").context(At::After));
        }
        let line = of.line.iter().map(|c| c.landing.commit.clone());
        of.pushed.extend(line);
        state.synced.push(repo.into());
        state.moved.notify_waiters();
        Ok(main.into())
    }
    async fn take_main(&self, repo: &str) -> anyhow::Result<String> {
        self.up(repo)?;
        self.of(repo, |r| r.first.clone().unwrap())
    }
    async fn branch(&self, repo: &str, branch: &str, commit: &str) -> anyhow::Result<()> {
        self.can(repo, "branch")?;
        self.copied(repo)?;
        self.rehearsals(repo, |r| {
            let at = (branch.to_owned(), commit.to_owned());
            if r.branches.iter().rfind(|(name, _)| name == branch) != Some(&at) {
                r.branches.push(at);
            }
        });
        Ok(())
    }
    async fn rehearsal(
        &self,
        repo: &str,
        workflow: &str,
        branch: &str,
        commit: &str,
    ) -> anyhow::Result<Option<WorkflowRun>> {
        self.can(repo, "rehearsal")?;
        self.of(repo, |r| {
            let mut all = r.rehearsals.runs.iter().enumerate();
            let its = |(_, (w, b, c, _)): &(usize, &(String, String, String, _))| {
                w == workflow && b == branch && c == commit
            };
            let run = |id: usize, ends: Option<&str>| WorkflowRun {
                id: id as u64,
                attempt: 1,
                url: format!("https://pages.example/runs/{id}"),
                over: ends.map(|ends| match ends {
                    "success" => Ok(()),
                    _ => Err(format!("the workflow {workflow} ended with {ends}")),
                }),
            };
            let newest = all.rfind(its);
            let newest = newest.map(|(at, (_, _, _, ends))| run(at + 1, *ends));
            newest.or_else(|| r.rehearsals.there.then(|| run(1, Some("success"))))
        })
    }
    async fn rehearse(&self, repo: &str, workflow: &str, branch: &str) -> anyhow::Result<()> {
        self.of(repo, |_| ())?;
        self.rehearsals(repo, |r| {
            r.asked += 1;
            if let Some(status) = r.refuses {
                let why = format!("GitHub answered {status}");
                // As the client has it: the limit of requests is no `Answered`.
                return Err(match status {
                    429 => anyhow::anyhow!(why),
                    _ => Answered { status, why }.into(),
                });
            }
            if r.drops {
                return Ok(());
            }
            let at = r.branches.iter().rfind(|(name, _)| name == branch);
            let commit = at.expect("the branch is there").1.clone();
            r.runs
                .push((workflow.into(), branch.into(), commit, r.ends));
            match r.loses {
                true => Err(anyhow::anyhow!("it broke off").context(Unanswered)),
                false => Ok(()),
            }
        })?;
        self.lock().moved.notify_waiters();
        Ok(())
    }
    async fn opened(&self, repo: &str, from: Time) -> anyhow::Result<Vec<Opened>> {
        self.can(repo, "opened")?;
        let mut opened = self.of(repo, |r| r.opened.clone())?;
        opened.retain(|item| item.at >= from);
        Ok(opened)
    }
}

#[async_trait]
impl Publisher for World {
    async fn tag_at(&self, repo: &str, tag: &str) -> anyhow::Result<Option<String>> {
        self.of(repo, |_| ())?;
        let is_gone = self.out(repo, |out| {
            let is_gone = out.tag_goes == Some(0);
            out.tag_goes = out.tag_goes.map(|looks| looks.saturating_sub(1));
            is_gone
        });
        if is_gone {
            return Ok(None);
        }
        self.of(repo, |r| r.public.get(tag).map(|t| t.commit.clone()))
    }
    async fn put_tag(&self, repo: &str, tag: &str, commit: &str) -> anyhow::Result<()> {
        self.copied(repo)?;
        let mut state = self.lock();
        let of = state.repos.get_mut(repo).unwrap();
        if let Some(held) = of.public.get(tag) {
            return match held.commit == commit {
                true => Ok(()),
                false => Err(wrong("the tag is at another commit")),
            };
        }
        of.out.takes(format!("tag {tag} {commit}"))?;
        of.tag(tag, commit, Time::UNIX_EPOCH);
        of.out.starts("push", tag, commit);
        of.out.answers()
    }
    async fn has_page(&self, repo: &str, tag: &str, commit: &str) -> anyhow::Result<bool> {
        match self.of(repo, |r| r.out.pages.get(tag).cloned())? {
            Some((at, ..)) if at != commit => Err(wrong("the release page is for another commit")),
            page => Ok(page.is_some()),
        }
    }
    async fn make_page(
        &self,
        repo: &str,
        tag: &str,
        commit: &str,
        title: &str,
        note: &str,
    ) -> anyhow::Result<()> {
        self.of(repo, |_| ())?;
        self.out(repo, |out| {
            out.takes(format!("page {tag}"))?;
            let page = (commit.to_owned(), title.to_owned(), note.to_owned());
            assert!(out.pages.insert(tag.into(), page).is_none(), "made twice");
            out.starts("release", tag, commit);
            out.answers()
        })
    }
    async fn run_of(
        &self,
        repo: &str,
        workflow: &str,
        event: &str,
        tag: &str,
        commit: &str,
    ) -> anyhow::Result<Option<WorkflowRun>> {
        if let Some((clock, by)) = self.out(repo, |out| out.slow.take()) {
            clock.advance(by);
        }
        self.of(repo, |r| {
            let mut all = r.out.runs.iter().enumerate();
            let its = |(at, run): &(usize, &OnTag)| {
                !r.out.deleted.contains(&(*at as u64 + 1))
                    && (run.workflow.as_str(), run.event) == (workflow, event)
                    && (run.tag.as_str(), run.commit.as_str()) == (tag, commit)
            };
            all.rfind(its).map(|(at, run)| WorkflowRun {
                id: at as u64 + 1,
                attempt: run.attempt,
                url: format!("https://pages.example/runs/{}", at + 1),
                over: run.ends.map(|ends| match ends {
                    "success" => Ok(()),
                    _ => Err(format!("the workflow {workflow} ended with {ends}")),
                }),
            })
        })
    }
    async fn has_run(&self, repo: &str, run: u64) -> anyhow::Result<bool> {
        self.of(repo, |r| {
            run as usize <= r.out.runs.len() && !r.out.deleted.contains(&run)
        })
    }
    async fn start_on_tag(
        &self,
        repo: &str,
        workflow: &str,
        tag: &str,
        until: Option<Time>,
    ) -> anyhow::Result<()> {
        self.in_time(repo, until)?;
        let commit = self.tag_at(repo, tag).await?.expect("the tag is there");
        self.out(repo, |out| {
            out.takes(format!("start {workflow}"))?;
            if !std::mem::take(&mut out.drops) {
                out.run(workflow, "workflow_dispatch", tag, &commit);
            }
            out.answers()
        })
    }
    async fn rerun_failed(&self, repo: &str, run: u64, until: Option<Time>) -> anyhow::Result<()> {
        self.in_time(repo, until)?;
        self.of(repo, |_| ())?;
        self.out(repo, |out| {
            out.takes(format!("rerun {run}"))?;
            if !std::mem::take(&mut out.drops) {
                let ends = out.end();
                let run = &mut out.runs[run as usize - 1];
                assert!(
                    run.ends.is_some_and(|e| e != "success"),
                    "it has not failed"
                );
                (run.attempt, run.ends) = (run.attempt + 1, ends);
            }
            out.answers()
        })
    }
    fn can_check(&self, r: &Entry) -> anyhow::Result<()> {
        published::can_check(r)
    }
    async fn released(&self, repo: &str, tag: &str) -> anyhow::Result<Option<Page>> {
        self.of(repo, |_| ())?;
        match self.out(repo, |out| out.starts_at_page.take()) {
            Some((0, tap, check)) => self.out(tap, |out| out.checks.push(check)),
            Some((looks, tap, check)) => self.out(repo, |out| {
                out.starts_at_page = Some((looks - 1, tap, check));
            }),
            None => {}
        }
        self.of(repo, |r| {
            let files = r.out.files.iter().enumerate();
            let files = files.map(|(at, (name, (text, is_other)))| {
                let sum = match is_other {
                    true => sha256_hex(b"another"),
                    false => sha256_hex(text.as_bytes()),
                };
                PageFile {
                    asset: Asset {
                        id: at as u64 + 1,
                        name: name.clone(),
                        state: "uploaded".into(),
                        size: text.len() as u64,
                        digest: Some(format!("sha256:{sum}")),
                    },
                    url: format!(
                        "https://pages.example/some/{repo}/releases/download/{tag}/{name}"
                    ),
                }
            });
            let files: Vec<_> = files.collect();
            let is_there = !files.is_empty() || r.out.pages.contains_key(tag);
            is_there.then(|| Page {
                url: format!("https://pages.example/some/{repo}/releases/tag/{tag}"),
                slug: format!("some/{repo}"),
                files,
            })
        })
    }
    async fn file(&self, repo: &str, id: u64) -> anyhow::Result<Sum> {
        self.of(repo, |r| {
            let text = r.out.files.values().nth(id as usize - 1);
            sum(&text.unwrap().0)
        })
    }
    async fn indexed(&self, package: &str, version: &str) -> anyhow::Result<Option<Indexed>> {
        let files = self.of("hgraph", |r| r.out.index.get(package).cloned())?;
        Ok(files.map(|files| Indexed {
            page: format!("https://index.example/{package}/{version}"),
            files: files
                .into_iter()
                .map(|(name, text)| IndexFile {
                    url: format!("https://files.example/{package}/{name}"),
                    name,
                    size: text.len() as u64,
                    sha256: sha256_hex(text.as_bytes()),
                    yanked: false,
                })
                .collect(),
        }))
    }
    async fn index_file(&self, file: &IndexFile) -> anyhow::Result<Sum> {
        self.of("hgraph", |r| {
            let mut all = r.out.index.values().flatten();
            sum(&all.find(|(name, _)| *name == file.name).unwrap().1)
        })
    }
    async fn marketed(&self, plugin: &str, version: &str) -> anyhow::Result<Option<String>> {
        self.of("hgl_jetbrains_plugin", |r| {
            let has = r.out.market.contains(version);
            has.then(|| format!("https://market.example/plugin/{plugin}"))
        })
    }
    async fn pulls(&self, tap: &str, _: &str) -> anyhow::Result<Vec<Pull>> {
        self.of(tap, |r| r.out.pulls.clone())
    }
    async fn changed(&self, tap: &str, _: &Pull) -> anyhow::Result<Vec<Changed>> {
        self.of(tap, |r| r.out.changed.clone())
    }
    async fn first_commit(&self, tap: &str, number: u64) -> anyhow::Result<String> {
        self.of(tap, |r| {
            let pull = r.out.pulls.iter().find(|p| p.number == number).unwrap();
            let first = r.out.first_commit.as_ref();
            first.unwrap_or(&pull.head).clone()
        })
    }
    async fn text(&self, tap: &str, path: &str, at: &str) -> anyhow::Result<Option<String>> {
        let key = (at.to_owned(), path.to_owned());
        self.of(tap, |r| r.out.texts.get(&key).cloned())
    }
    async fn checked(&self, tap: &str, _: &str) -> anyhow::Result<Vec<Checked>> {
        self.of(tap, |r| r.out.checks.clone())
    }
    async fn merge(&self, tap: &str, number: u64, head: &str) -> anyhow::Result<()> {
        self.of(tap, |_| ())?;
        let mut state = self.lock();
        let of = state.repos.get_mut(tap).unwrap();
        let out = &mut of.out;
        let at = out.pulls.iter().position(|p| p.number == number).unwrap();
        if out.pulls[at].merged.is_some() {
            return Ok(());
        }
        if out.pulls[at].head != head {
            return Err(wrong("the pull request is at another head"));
        }
        out.takes(format!("merge {number} {head}"))?;
        let merge = "e".repeat(40);
        out.pulls[at].merged = Some(merge.clone());
        for ((at, path), text) in out.texts.clone() {
            if at == head {
                out.texts
                    .insert((merge.clone(), path.clone()), text.clone());
                out.texts.insert(("main".into(), path), text);
            }
        }
        let answer = out.answers();
        of.first = Some(merge.clone());
        of.pushed.insert(merge);
        answer
    }
}

/// What the unit finds when it reads a file with this text.
fn sum(text: &str) -> Sum {
    Sum {
        sha256: sha256_hex(text.as_bytes()),
        size: text.len() as u64,
        text: Some(text.into()),
    }
}

/// The forge adaptor: it makes one issue for a key, as `req.forge.write.v2` says.
#[derive(Clone, Default)]
pub struct Issues(Arc<Mutex<Vec<Value>>>, Arc<Mutex<Vec<Value>>>, Arc<Notify>);

impl Issues {
    pub fn all(&self) -> Vec<Value> {
        self.0.lock().unwrap().clone()
    }

    /// Wait until there are so many.
    pub async fn until(&self, count: usize) {
        loop {
            let next = self.2.notified();
            if self.0.lock().unwrap().len() >= count {
                return;
            }
            next.await;
        }
    }

    /// The comments, each as it was asked.
    pub fn comments(&self) -> Vec<Value> {
        self.1.lock().unwrap().clone()
    }
}

/// What `req.forge.read` answers from: the open issues with their labels, and the statuses
/// of each commit.
#[derive(Default)]
pub struct Board {
    pub open: BTreeMap<u64, (String, Vec<String>)>,
    /// Each as the contract has it, by commit.
    pub statuses: BTreeMap<String, Vec<Value>>,
    /// The statuses cannot be read, while this holds.
    pub no_statuses: bool,
    /// No comment is answered with what came of it, while this holds.
    pub no_comments: bool,
    /// Every comment is refused with this reason, while there is one.
    pub refuses_comments: Option<String>,
    /// The forge declines a new comment, while this holds.
    pub declines_comments: bool,
    /// An issue is filed and the reply is lost, while this holds.
    pub no_number: bool,
    /// The labels that the repository does not have.
    pub no_label: Vec<String>,
}

struct Adaptor(Issues, Option<String>, Arc<Mutex<Board>>);

impl Adaptor {
    fn read(&self, body: &Value) -> Reply {
        let board = self.2.lock().unwrap();
        let mut value = json!({ "repo": body["repo"], "as_of": "20261224T060000Z" });
        if body["op"] == "commit_statuses" && board.no_statuses {
            return Reply::refused("the forge did not answer");
        }
        if body["op"] == "commit_statuses" {
            let commit = body["commit"].as_str().unwrap();
            value["commit"] = json!(commit);
            value["statuses"] = json!(board.statuses.get(commit).cloned().unwrap_or_default());
            return Reply::value(value);
        }
        let label = body["label"].as_str().unwrap();
        if board.no_label.iter().any(|l| l == label) {
            return Reply::refused(format!("the repository has no label {label}"));
        }
        let open = board.open.iter();
        let open = open.filter(|(_, (_, labels))| labels.iter().any(|l| l == label));
        let row = |(n, (title, labels)): (&u64, &(String, Vec<String>))| {
            json!({
                "issue": n, "title": title, "labels": labels,
                "updated_at": "20261224T041000Z",
            })
        };
        value["label"] = json!(label);
        value["issues"] = open.map(row).collect();
        Reply::value(value)
    }
}

#[async_trait]
impl Unit for Adaptor {
    async fn request(&self, _ctx: &Ctx, msg: &Message) -> Reply {
        if let Some(why) = &self.1 {
            return Reply::refused(why.clone());
        }
        if msg.env.kind == "req.forge.read" {
            return self.read(&msg.body);
        }
        if msg.body["op"] == "post_comment" {
            let board = self.2.lock().unwrap();
            if board.no_comments {
                return Reply::accepted();
            }
            if let Some(why) = &board.refuses_comments {
                return Reply::refused(why.clone());
            }
            let outcome = match board.declines_comments {
                true => "declined",
                false => "posted",
            };
            if outcome == "posted" {
                self.0.1.lock().unwrap().push(msg.body.clone());
            }
            return Reply::value(json!({
                "op": "post_comment", "key": msg.body["key"], "outcome": outcome,
            }));
        }
        let mut issues = self.0.0.lock().unwrap();
        let known = issues.iter().position(|i| i["key"] == msg.body["key"]);
        let at = known.unwrap_or_else(|| {
            issues.push(msg.body.clone());
            self.0.2.notify_waiters();
            issues.len() - 1
        });
        if msg.env.v != 2 || issues[at] != msg.body {
            return Reply::refused("the key names another write");
        }
        if self.2.lock().unwrap().no_number {
            return Reply::accepted();
        }
        Reply::value(json!({
            "op": "create_issue", "key": msg.body["key"], "number": 800 + at,
            "created": known.is_none(),
        }))
    }
}

/// What the coordinator says to a new request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Says {
    Asked,
    NotYet,
    /// Not yet, since the issue is closed.
    Closed,
    Refused,
    /// It is a version that does not serve the request.
    NotServed,
}

/// The coordinator, as far as `req.coordinator.review` goes: an id gets its first answer
/// again, unless the kit refused it.
#[derive(Clone)]
pub struct Reviews {
    pub says: Arc<Mutex<Says>>,
    /// Each request that was taken: its id, its `about` and its body.
    taken: Arc<Mutex<Vec<(String, Value, Value)>>>,
    /// What each id was answered.
    answers: Arc<Mutex<BTreeMap<String, Reply>>>,
}

impl Reviews {
    pub fn taken(&self) -> Vec<(String, Value, Value)> {
        self.taken.lock().unwrap().clone()
    }

    pub fn say(&self, says: Says) {
        *self.says.lock().unwrap() = says;
    }
}

#[async_trait]
impl Unit for Reviews {
    async fn request(&self, _ctx: &Ctx, msg: &Message) -> Reply {
        let says = *self.says.lock().unwrap();
        if says == Says::NotServed {
            return Reply::refused("req.coordinator.review does not match a contract here");
        }
        let body = &msg.body;
        assert!(schema::accepts("req.coordinator.review.v1", body), "{body}");
        let about = json!(msg.env.about);
        let mut answers = self.answers.lock().unwrap();
        if let Some(first) = answers.get(&msg.env.id) {
            return first.clone();
        }
        let mut taken = self.taken.lock().unwrap();
        taken.push((msg.env.id.clone(), about, body.clone()));
        let refused = |why: &str, again: bool| Reply {
            value: Some(json!({ "again": again })),
            ..Reply::refused(why)
        };
        let answer = match says {
            Says::Asked => Reply {
                value: Some(json!({ "id": format!("review-{}", taken.len()) })),
                ..Reply::accepted()
            },
            Says::NotYet => refused("no reviewer is free", true),
            Says::Closed => refused(
                "hgraph#800 is closed: open it again, and the review is asked for",
                true,
            ),
            _ => refused("the writers of the pull request are not known", false),
        };
        answers.insert(msg.env.id.clone(), answer.clone());
        answer
    }
}

pub struct Bench {
    pub bus: MemoryHub,
    pub clock: ScriptedClock,
    pub world: World,
    pub issues: Issues,
    pub board: Arc<Mutex<Board>>,
    pub list: Arc<List>,
    pub reviews: Reviews,
    dir: OwnedDir,
}

impl Bench {
    /// The unit's own list, each of its releases served.
    pub fn new() -> Self {
        Self::of(List::own().unwrap())
    }

    pub fn of(list: List) -> Self {
        let (bus, clock) = MemoryHub::scripted();
        // The rights that the contracts give, so a request that they do not allow fails.
        for (name, text) in CONTRACTS.iter() {
            if name.ends_with("/hub.toml") {
                bus.rights(&toml::from_str(text).unwrap());
            }
        }
        let bench = Self {
            bus,
            clock,
            world: World::default(),
            issues: Issues::default(),
            board: Arc::default(),
            list: Arc::new(list),
            reviews: Reviews {
                says: Arc::new(Mutex::new(Says::Asked)),
                taken: Arc::default(),
                answers: Arc::default(),
            },
            dir: OwnedDir::new("release-prepare").unwrap(),
        };
        bench.settings("");
        bench.revoked("");
        bench
    }

    pub fn file(&self) -> PathBuf {
        self.dir.path().join("host.toml")
    }

    /// `[release.prepare]` with every release served, and `more`.
    pub fn settings(&self, more: &str) {
        let served: Vec<_> = self.list.releases.iter().map(|r| r.repo.clone()).collect();
        let landing = self.landing();
        let text = format!(
            "[release]\nlanding = {landing:?}\n[release.prepare]\nserves = {served:?}\n{more}\n"
        );
        fs::write(self.file(), text).unwrap();
    }

    /// The lander's settings.
    pub fn landing(&self) -> PathBuf {
        self.dir.path().join("landing.toml")
    }

    /// The lander's settings with these rows of `landing.revoked`.
    pub fn revoked(&self, rows: &str) {
        let text = format!("[github.gate]\n[landing]\noverriders = []\nrevoked = [{rows}]\n");
        fs::write(self.landing(), text).unwrap();
    }

    pub fn now(&self) -> Time {
        self.unit().clock().now()
    }

    pub fn pass(&self, days: i64) {
        self.clock.advance(Duration::days(days));
    }

    pub fn unit(&self) -> MemoryClient {
        self.bus.connect("release")
    }

    /// The unit as it is after a start: nothing is left of an earlier one but the hub.
    pub fn preparer(&self) -> Preparer {
        Preparer::new(
            Arc::new(self.unit()),
            self.list.clone(),
            Arc::new(Live::new(Some(self.file()))),
            Arc::new(self.world.clone()),
            Arc::new(self.world.clone()),
            Rules::new(Some(self.file())),
        )
    }

    /// The same, which may tag and publish.
    pub fn publisher(&self) -> Preparer {
        self.preparer().publishing(Arc::new(self.world.clone()))
    }

    /// The sync as it is after a start.
    pub fn syncer(&self) -> Syncer {
        Syncer::new(
            Arc::new(self.unit()),
            self.list.clone(),
            Arc::new(Live::new(Some(self.file()))),
            Arc::new(self.world.clone()),
            Arc::new(self.world.clone()),
        )
    }

    /// The intake as it is after a start.
    pub fn intake(&self) -> Intake {
        Intake::new(
            Arc::new(self.unit()),
            self.list.clone(),
            Arc::new(Live::new(Some(self.file()))),
            Arc::new(self.world.clone()),
        )
    }

    /// The whole service.
    pub async fn start(&self) -> Running {
        let hub = Arc::new(self.unit());
        let (preparer, syncer) = (self.preparer(), self.syncer());
        service::start(hub, preparer, syncer, self.intake(), self.installed())
            .await
            .unwrap()
    }

    /// Drive a request to a running service whose forge or GitHub reads run off the handler and
    /// defer the delivery until the next retry on the scripted clock.
    pub async fn ask_service<T>(
        &self,
        running: &mut Running,
        ask: impl std::future::Future<Output = T>,
    ) -> T {
        let mut ask = Box::pin(ask);
        let mut seen = running.status().deferred.len();
        loop {
            let more = running.wait(|s| s.deferred.len() > seen);
            tokio::select! {
                done = &mut ask => return done,
                status = more => {
                    seen = status.deferred.len();
                    self.clock.advance(Duration::seconds(30));
                }
            }
        }
    }

    pub fn installed(&self) -> Installed {
        Installed::new(Some(self.file()))
    }

    /// `[release.sync]` alone, with these repositories and `more`.
    pub fn sync_settings(&self, serves: &[&str], more: &str) {
        let text = format!("[release.sync]\nserves = {serves:?}\n{more}\n");
        fs::write(self.file(), text).unwrap();
    }

    /// `[release.intake]` alone, with these repositories and `more`.
    pub fn intake_settings(&self, serves: &[&str], more: &str) {
        let text = format!("[release.intake]\nserves = {serves:?}\n{more}\n");
        fs::write(self.file(), text).unwrap();
    }

    /// Serve the forge adaptor; with `refuses` it refuses every write.
    pub async fn adaptor(&self, refuses: Option<&str>) -> Running {
        let refuses = refuses.map(str::to_owned);
        let unit = Adaptor(self.issues.clone(), refuses, self.board.clone());
        let hub = Arc::new(self.bus.connect("forge"));
        Service::new("forge", "0.1.0", hub)
            .start(unit)
            .await
            .unwrap()
    }

    /// Serve the coordinator.
    pub async fn coordinator(&self) -> Running {
        let hub = Arc::new(self.bus.connect("coordinator"));
        let service = Service::new("coordinator", "0.1.0", hub);
        service.start(self.reviews.clone()).await.unwrap()
    }

    /// The operator's `prepare REPO`, and the run as far as it goes.
    pub async fn prepare(&self, repo: &str, id: &str) -> Value {
        let unit = self.preparer();
        let started = unit.start(repo, id, None).await.unwrap();
        assert_eq!(started, Started::Yes);
        unit.advance_all().await;
        self.run(repo).await
    }

    /// The operator's request `id` on the open run, which is done.
    pub async fn act(&self, id: &str, repo: &str, act: Act<'_>) {
        let asked = Asked {
            id,
            repo,
            run: None,
            version: None,
            reason: Some("by the test"),
            act,
        };
        let went = self.preparer().act(&asked).await.unwrap();
        assert_eq!(went, Started::Yes, "{id}");
    }

    /// Why the operator's `prepare` starts nothing.
    pub async fn refused(&self, repo: &str, version: Option<&str>) -> String {
        match self
            .preparer()
            .start(repo, "refused", version)
            .await
            .unwrap()
        {
            Started::No(why) => why,
            Started::Yes => panic!("a run was started"),
        }
    }

    /// Wait until `doc.release.run.<repo>` has been written with `id`.
    pub async fn wait_run_id(&self, repo: &str, id: &str) {
        let key = run::key(repo).unwrap();
        let id = id.to_owned();
        self.bus
            .until(move |hub| {
                hub.writes()
                    .iter()
                    .rfind(|w| w.name == key)
                    .is_some_and(|w| w.value["id"] == id)
            })
            .await;
    }

    /// The run's document, which its contract accepts.
    pub async fn run(&self, repo: &str) -> Value {
        let doc = run::of(&self.unit(), repo).await.unwrap().unwrap();
        doc.run.unwrap();
        doc.value
    }

    /// Each alert that is on the hub, in its order: its id, its repository and its body.
    pub fn alerts(&self) -> Vec<(String, String, Value)> {
        let stored = self.bus.stored().into_iter();
        let stored = stored.filter(|m| m.subject == "evt.release.stopped");
        let alerts = stored.map(|m| {
            let m = m.decode().unwrap();
            let body = m.body;
            assert!(schema::accepts("evt.release.stopped.v1", &body), "{body}");
            (m.env.id, m.env.about.unwrap().repo.unwrap(), body)
        });
        alerts.collect()
    }

    /// The cause of each, and what it names.
    pub fn causes(&self) -> Vec<String> {
        let alerts = self.alerts().into_iter();
        let word = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let cause =
            |(_, _, body): (_, _, Value)| format!("{} {}", word(&body["cause"]), word(&body["of"]));
        alerts
            .map(|alert| cause(alert).trim_end().to_owned())
            .collect()
    }

    /// Change the run's document, as a later piece of the unit or another version would.
    pub async fn change(&self, repo: &str, with: impl FnOnce(&mut Value)) {
        let doc = run::of(&self.unit(), repo).await.unwrap().unwrap();
        let mut value = doc.value;
        with(&mut value);
        run::Run::read(value.clone()).unwrap();
        let key = run::key(repo).unwrap();
        let unit = self.unit();
        unit.doc_update(&key, value, doc.revision).await.unwrap();
    }
}

/// The state of a step of the run.
pub fn step<'a>(run: &'a Value, name: &str) -> &'a Value {
    let mut steps = run["steps"].as_array().unwrap().iter();
    steps.find(|s| s["name"] == name).unwrap()
}
