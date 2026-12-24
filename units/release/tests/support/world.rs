//! A forge and a GitHub in memory, and the unit's preparer on them. No repository, address
//! or credential is real.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

use async_trait::async_trait;
use chrono::Duration;
use hgl_ai_kit::{
    Ctx, Hub, Message, Reply, Running, Service, Time, Unit,
    clock::ScriptedClock,
    hub::memory::{MemoryClient, MemoryHub},
    testing::hub_process::OwnedDir,
};
use hgl_ai_release::{
    List,
    figures::Live,
    prepare::{Preparer, Started},
    run,
    sources::{Forge, Github, Landing, Pin, Seen, Tagged},
};
use serde_json::{Value, json};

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
    public: BTreeMap<String, Tagged>,
    /// The commits that GitHub's `main` has.
    pushed: BTreeSet<String>,
    titles: BTreeMap<u64, String>,
}

#[derive(Default)]
struct State {
    repos: BTreeMap<String, Repo>,
    count: u64,
    /// Why each read fails, while one does.
    down: Option<String>,
    /// The titles that were read, in order.
    titles_read: Vec<u64>,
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

    /// GitHub has the tag, on `commit` of the forge.
    pub fn publish(&self, repo: &str, tag: &str, commit: &str, at: Time) {
        let mut state = self.lock();
        let repo = state.repos.get_mut(repo).unwrap();
        let on = repo.line.iter().find(|c| c.landing.commit == commit);
        let tree = on.unwrap().landing.tree.clone();
        let commit = commit.into();
        repo.public.insert(tag.into(), Tagged { commit, tree, at });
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

    /// The forge gets the tag: the release is out.
    pub fn forge_tag(&self, repo: &str, tag: &str) {
        let mut state = self.lock();
        let repo = state.repos.entry(repo.into()).or_default();
        repo.tags.push(tag.into());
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
        self.of(repo, |r| Seen {
            main: r.line.last().unwrap().landing.commit.clone(),
            tags: r.tags.clone(),
        })
    }
    async fn line(&self, repo: &str, upto: &str) -> anyhow::Result<Vec<Landing>> {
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
        self.of(repo, |r| {
            let text = |(at, path): &(&str, &str)| {
                let commit = r.line.iter().find(|c| c.landing.commit == *at);
                commit.unwrap().files.get(*path).cloned()
            };
            files.iter().map(text).collect()
        })
    }
    async fn pins(&self, repo: &str, commit: &str) -> anyhow::Result<Vec<Pin>> {
        self.of(repo, |r| {
            let at = r.line.iter().find(|c| c.landing.commit == commit);
            at.unwrap().pins.clone()
        })
    }
    async fn title(&self, repo: &str, pr: u64) -> anyhow::Result<String> {
        let title = self.of(repo, |r| r.titles.get(&pr).cloned())?;
        self.lock().titles_read.push(pr);
        title.ok_or_else(|| anyhow::anyhow!("there is no such pull request"))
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
        self.of(repo, |r| r.pushed.contains(commit))
    }
}

/// The forge adaptor: it makes one issue for a key, as `req.forge.write.v2` says.
#[derive(Clone, Default)]
pub struct Issues(Arc<Mutex<Vec<Value>>>);

impl Issues {
    pub fn all(&self) -> Vec<Value> {
        self.0.lock().unwrap().clone()
    }
}

struct Adaptor(Issues, Option<String>);

#[async_trait]
impl Unit for Adaptor {
    async fn request(&self, _ctx: &Ctx, msg: &Message) -> Reply {
        if let Some(why) = &self.1 {
            return Reply::refused(why.clone());
        }
        let mut issues = self.0.0.lock().unwrap();
        let known = issues.iter().position(|i| i["key"] == msg.body["key"]);
        let at = known.unwrap_or_else(|| {
            issues.push(msg.body.clone());
            issues.len() - 1
        });
        if msg.env.v != 2 || issues[at] != msg.body {
            return Reply::refused("the key names another write");
        }
        Reply::value(json!({
            "op": "create_issue", "key": msg.body["key"], "number": 800 + at,
            "created": known.is_none(),
        }))
    }
}

pub struct Bench {
    pub bus: MemoryHub,
    pub clock: ScriptedClock,
    pub world: World,
    pub issues: Issues,
    pub list: Arc<List>,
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
            list: Arc::new(list),
            dir: OwnedDir::new("release-prepare").unwrap(),
        };
        bench.settings("");
        bench
    }

    pub fn file(&self) -> PathBuf {
        self.dir.path().join("host.toml")
    }

    /// `[release.prepare]` with every release served, and `more`.
    pub fn settings(&self, more: &str) {
        let served: Vec<_> = self.list.releases.iter().map(|r| r.repo.clone()).collect();
        let text = format!("[release.prepare]\nserves = {served:?}\n{more}\n");
        fs::write(self.file(), text).unwrap();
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
        )
    }

    /// Serve the forge adaptor; with `refuses` it refuses every write.
    pub async fn adaptor(&self, refuses: Option<&str>) -> Running {
        let unit = Adaptor(self.issues.clone(), refuses.map(str::to_owned));
        let hub = Arc::new(self.bus.connect("forge"));
        Service::new("forge", "0.1.0", hub)
            .start(unit)
            .await
            .unwrap()
    }

    /// The operator's `prepare REPO`, and the run as far as it goes.
    pub async fn prepare(&self, repo: &str, id: &str) -> Value {
        let unit = self.preparer();
        let started = unit.start(repo, id, None).await.unwrap();
        assert_eq!(started, Started::Yes);
        unit.advance_all().await;
        self.run(repo).await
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

    /// The run's document, which its contract accepts.
    pub async fn run(&self, repo: &str) -> Value {
        let doc = run::of(&self.unit(), repo).await.unwrap().unwrap();
        doc.run.unwrap();
        doc.value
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
