//! The service against played peers: a coordinator asks, a builder and a
//! tester answer its gate, and a bare Git forge takes the push.
use super::*;
use async_trait::async_trait;
use futures::StreamExt;
use hgl_ai_kit::{
    About, Answer, Draft, Reply, Running, ScriptedClock, Service, State as Said,
    clock::{Clock, utc_stamp},
    hub::{
        memory::{Ev, Gate},
        nats::NatsHub,
    },
};
use hgl_ai_lander::{
    service::{Lander, RISK_RETRY, ROUND_REST, Site},
    settings::{Live, Settings, seconds},
};
use std::{collections::BTreeSet, sync::Mutex};

mod ahead;
mod attempt;
mod byhand;
mod check_rules;
mod follow;
mod loss;
mod matrix;
mod merge;
mod queue_renew;
mod read_paths;
mod renew;
mod repository;
mod skip;
mod unread;
mod wide;

pub(super) const LANDED: &str = "evt.lander.landed";
pub(super) const REFUSED: &str = "evt.lander.refused";
pub(super) const STATUS: &str = "evt.lander.status";
const GATE: &str = "req.builder.run";
const VISITS: &str = "doc.lander.visits.demo";
const QUEUE: &str = "doc.lander.queue.demo";
/// No other wait of the service has this length.
pub(super) const RETRY: u32 = 31;

/// A commit of `units/<dir>/` with these files, or of the root without `dir`.
async fn unit_commit(
    ws: &GitWorkspace,
    parents: &[&str],
    dir: &str,
    files: &[(&str, &str)],
) -> Result<String> {
    let mut rows = String::new();
    for (name, text) in files {
        let blob = ws
            .run_checked(
                &["hash-object", "-w", "--stdin"],
                None,
                Some(text.as_bytes()),
            )
            .await?;
        rows += &format!("100644 blob {}\t{name}\n", blob.trim());
    }
    let mut mode = "";
    let up = [dir, "units", ""];
    for name in &up[if dir.is_empty() { 2 } else { 0 }..] {
        let tree = ws
            .run_checked(&["mktree"], None, Some(format!("{mode}{rows}").as_bytes()))
            .await?;
        rows = format!("040000 tree {}\t{name}\n", tree.trim());
        mode = "";
        if name.is_empty() {
            let who = CommitIdentity {
                name: "test".into(),
                email: "test@example.invalid".into(),
            };
            return ws
                .commit_tree(tree.trim(), parents, dir, &who, Time::UNIX_EPOCH)
                .await;
        }
    }
    unreachable!()
}

const TESTS: &str = "repo = \"demo\"\n";

async fn unit_rig() -> Result<Rig> {
    let mut r = Rig::new().await?;
    let ws = r.primary.clone();
    let base = [("a", "1\n"), ("tests.toml", TESTS)];
    let main = unit_commit(&ws, &[], "demo", &base).await?;
    let head = [("a", "1\n"), ("b", "2\n"), ("tests.toml", TESTS)];
    let head = unit_commit(&ws, &[&main], "demo", &head).await?;
    for (name, to) in [(MAIN, &main), (SOURCE, &head), ("refs/pull/34/head", &head)] {
        ws.run_checked(&["update-ref", name, to], None, None)
            .await?;
    }
    r.staged = r.remote.stage(34, &main, &head, Time::UNIX_EPOCH).await?;
    Ok(r)
}

/// The played forge and its second host.
struct Played(GitEndpoint, GitEndpoint);

#[async_trait]
impl Site for Played {
    async fn remotes(
        &self,
        _: &str,
        _: &Settings,
        held: Option<&Remotes>,
    ) -> Result<Option<Remotes>> {
        match held {
            Some(_) => Ok(None),
            None => Remotes::new(self.0.clone(), self.1.clone()).await.map(Some),
        }
    }
}

/// Its second look at the settings fails. Counts its looks and its workspaces.
struct Faulty(Played, Arc<Mutex<(u32, u32)>>);

#[async_trait]
impl Site for Faulty {
    async fn remotes(
        &self,
        repo: &str,
        s: &Settings,
        held: Option<&Remotes>,
    ) -> Result<Option<Remotes>> {
        let looks = {
            let mut seen = self.1.lock().unwrap();
            seen.0 += 1;
            seen.0
        };
        anyhow::ensure!(looks != 2, "cannot read a Git credential");
        let new = self.0.remotes(repo, s, held).await?;
        self.1.lock().unwrap().1 += u32::from(new.is_some());
        Ok(new)
    }
}

/// How the played builder and tester answer.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Work {
    Pass,
    BuildFails,
    TestsFail,
    NotRun,
    Refused,
    /// Refuses its first request for this reason, and passes the next.
    Once(&'static str),
    /// Accepted, and nothing after that.
    Silent,
    /// Each build is recorded and does not end.
    Queued,
    /// Answers for Linux alone, and says x86_64 whatever was asked for.
    LinuxAsX86,
    /// Passes by this plan of this `tests.toml`: each step, and whether its
    /// `on` leaves it out.
    Planned(&'static str, &'static [(&'static str, bool)]),
    /// Passes all but this target on this system, which stays silent.
    Without(&'static str, &'static str),
    /// Passes all, and none before it was asked for this many.
    Together(usize),
    /// Passes all but this target, whose build is recorded and does not end.
    Slow(&'static str),
    /// Passes all but this target, whose requests always come too late.
    Late(&'static str),
    /// The first target is as in `Late`, the second as in `Slow`.
    LateAndSlow(&'static str, &'static str),
    /// First two requests for this unit are late; later retries record and emit a passing
    /// build event without tests.
    LateThenBuilt(&'static str),
    /// First two requests for this unit are late; later retries record a queued build and
    /// lose their replies.
    LateThenLost(&'static str),
    /// Requests for this unit receive no reply and record no build; other units pass.
    SilentUnit(&'static str),
    /// First unit receives no reply and records no build; second unit's first request records
    /// as queued and does not end, while later requests pass.
    SilentAndSlow(&'static str, &'static str),
    /// First two requests for the first unit receive no reply and record no build; later
    /// retries of the first unit and the second unit's first request record as queued and do
    /// not end, while later requests for the second unit pass.
    DelayedReply(&'static str, &'static str),
    /// As `DelayedReply`, but the first unit's later requests for another system than Linux
    /// come too late.
    DelayedMixed(&'static str, &'static str),
    /// Holds this unit's requests (no reply, no record yet) until another unit's request
    /// arrives, then finishes recording the held builds as queued after answering the other.
    DelayedRecord(&'static str),
    /// Gives this unit's requests for the first head no reply until another head asks. `true`:
    /// their builds are recorded and running all the while. Then those pass first, each is
    /// tested unless the lander has stopped it, and the other head's builds reuse them.
    Replaced(&'static str, bool),
    /// Passes all but this target. Its build is recorded, no reply about it can be read,
    /// and it has no verdict. `true`: the build passes.
    Lost(&'static str, bool),
    /// Passes all but this target. Its requests for another system than Linux come too late.
    /// The build for Linux is recorded and does not end, and the first reply about it cannot
    /// be read.
    LateAndLost(&'static str),
    /// Linux stays queued, macOS is late once and then passes.
    LateMacOnce,
    /// Passes, with another test recipe for this target.
    Swapped(&'static str),
    /// Passes, and states the events of the gate before it answers the request.
    EventsFirst,
}

pub(super) type Connect = Box<dyn Fn(&str) -> Arc<dyn Hub>>;

pub(super) struct Fleet {
    pub connect: Connect,
    pub clock: ScriptedClock,
    pub rig: Rig,
    pub dir: tempfile::TempDir,
    gates: Arc<Mutex<Vec<Message>>>,
    builder: tokio::task::JoinHandle<()>,
    pub adaptor: adaptor::Adaptor,
    _playing: adaptor::Playing,
}

impl Drop for Fleet {
    fn drop(&mut self) {
        self.builder.abort();
    }
}

fn memory(clock: impl Clock + 'static) -> MemoryHub {
    let hub = MemoryHub::new(Arc::new(clock));
    let builder = include_str!("../../../../contracts/builder/hub.toml");
    let tester = include_str!("../../../../contracts/tester/hub.toml");
    for text in [
        &jetstream::scoped(builder, false),
        &jetstream::scoped(tester, false),
        include_str!("../../../../contracts/common/hub.toml"),
        include_str!("../../../../contracts/lander/hub.toml"),
        include_str!("../../../../contracts/coordinator/hub.toml"),
        include_str!("../../../../contracts/rules/hub.toml"),
        include_str!("../../../../contracts/forge/hub.toml"),
        include_str!("../../../../contracts/bridge/hub.toml"),
        include_str!("../../../../contracts/owner/hub.toml"),
    ] {
        hub.rights(&toml::from_str(text).unwrap());
    }
    hub
}

impl Fleet {
    pub async fn on_memory(work: Work) -> Result<(Self, MemoryHub)> {
        let clock = ScriptedClock::at_epoch();
        let hub = memory(clock.clone());
        let of = hub.clone();
        let connect: Connect = Box::new(move |who| Arc::new(of.connect(who)));
        Ok((Self::new(connect, clock, work).await?, hub))
    }

    /// Its clock tells when a loop waits to try again after an error.
    pub async fn watched(work: Work) -> Result<(Self, MemoryHub, Arc<Idle>)> {
        Self::watched_for(work, RETRY).await
    }

    /// Its clock tells when a loop waits for just this many seconds.
    pub async fn watched_for(work: Work, wait: u32) -> Result<(Self, MemoryHub, Arc<Idle>)> {
        let clock = ScriptedClock::at_epoch();
        let idle = Arc::new(Idle::default());
        let hub = memory(Watched(clock.clone(), seconds(wait), idle.clone()));
        let (fleet, hub) = Self::with_watched(work, clock, hub).await?;
        Ok((fleet, hub, idle))
    }

    /// Its clock tells of both an error retry wait and a quiet wait of [QUIET] seconds.
    async fn watched_both(work: Work) -> Result<(Self, MemoryHub, Arc<Idle>, Arc<Idle>)> {
        let clock = ScriptedClock::at_epoch();
        let retry = Arc::new(Idle::default());
        let quiet = Arc::new(Idle::default());
        let watched = Watched(
            Watched(clock.clone(), seconds(RETRY), retry.clone()),
            seconds(QUIET),
            quiet.clone(),
        );
        let (fleet, hub) = Self::with_watched(work, clock, memory(watched)).await?;
        Ok((fleet, hub, retry, quiet))
    }

    async fn with_watched(
        work: Work,
        clock: ScriptedClock,
        hub: MemoryHub,
    ) -> Result<(Self, MemoryHub)> {
        let of = hub.clone();
        let connect: Connect = Box::new(move |who| Arc::new(of.connect(who)));
        let fleet = Self::new(connect, clock, work).await?;
        fleet.figures(&format!("retry_seconds={RETRY}"))?;
        Ok((fleet, hub))
    }

    pub fn figures(&self, figures: &str) -> Result<()> {
        let file = self.dir.path().join("host.toml");
        let text = std::fs::read_to_string(&file)?;
        let text = text.split("[lander.figures]").next().unwrap();
        std::fs::write(&file, format!("{text}[lander.figures]\n{figures}\n"))?;
        Ok(())
    }

    /// Have the lander write the marks that name each task.
    pub fn scoped(&self) -> Result<()> {
        self.lander("write_scoped=true")
    }

    /// The same, and v9 for a repository train of one.
    pub fn scoped_one(&self) -> Result<()> {
        self.lander("write_scoped=true\nwrite_v9_repositories=['demo']")
    }

    /// Put these lines first in `[lander]`.
    pub fn lander(&self, lines: &str) -> Result<()> {
        let file = self.dir.path().join("host.toml");
        let text = std::fs::read_to_string(&file)?;
        let text = text.replacen("[lander]\n", &format!("[lander]\n{lines}\n"), 1);
        Ok(std::fs::write(&file, text)?)
    }

    pub fn wide(&self, wide: &str) -> Result<()> {
        let file = self.dir.path().join("host.toml");
        let text = std::fs::read_to_string(&file)?;
        let (head, figures) = match text.split_once("[lander.figures]") {
            Some((head, tail)) => (head, format!("[lander.figures]{tail}")),
            None => (text.as_str(), String::new()),
        };
        let head = head.split("[lander.wide]").next().unwrap();
        std::fs::write(&file, format!("{head}[lander.wide]\n{wide}\n{figures}"))?;
        Ok(())
    }

    async fn new(connect: Connect, clock: ScriptedClock, work: Work) -> Result<Self> {
        let rig = unit_rig().await?;
        let units = "[github.gate.demo.units.demo]\nverdicts=['linux-x86_64']\n";
        Self::of(connect, clock, work, rig, units).await
    }

    /// With the owner's rows of its units.
    fn rows(dir: &std::path::Path, units: &str) -> Result<()> {
        let text = format!(
            "[landing]\noverriders=['operator']\n[github.gate.demo]\ntier3_paths=[]\n{units}"
        );
        Ok(std::fs::write(dir.join("landing.toml"), text)?)
    }

    async fn of(
        connect: Connect,
        clock: ScriptedClock,
        work: Work,
        rig: Rig,
        units: &str,
    ) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        Self::rows(dir.path(), units)?;
        std::fs::write(
            dir.path().join("host.toml"),
            format!(
                "[lander]\nlanding='{}'\nfull_name='acme/{{repo}}'\nhub={{url='nats://hub',credential='seed'}}\n\
                 forge={{url='https://forge/{{repo}}'}}\nmirror={{url='https://second/{{repo}}'}}\n",
                dir.path().join("landing.toml").display()
            ),
        )?;
        connect("rules")
            .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
            .await?;
        // As the lander saves it when it first sees each head.
        let lander = connect("lander");
        let made = lander.stream_state("evt.forge.pr").await?.created;
        let seen =
            |pr| json!({"visit":visit_of(&rig.visit, pr),"after":0,"made":made,"told":u64::MAX});
        // Its head is there before any other document. The next start adds the time of the seats.
        let head = json!({"made":made,"through":0,"missing":[],"pages":[],"facts":0});
        lander.doc_create(EVIDENCE, head).await?;
        lander
            .doc_create(VISITS, json!({"seen":{"34":seen(34),"35":seen(35)}}))
            .await?;
        let gates = Arc::new(Mutex::new(Vec::new()));
        let play = play_gate(
            connect("builder"),
            connect("tester"),
            work,
            gates.clone(),
            rig.primary.clone(),
        );
        let builder = tokio::spawn(async move { play.await.expect("played gate") });
        let (adaptor, _playing) = adaptor::Adaptor::play(connect("forge"), adaptor::Events::Hub);
        Ok(Self {
            adaptor,
            _playing,
            connect,
            clock,
            rig,
            dir,
            gates,
            builder,
        })
    }

    pub fn hub(&self, who: &str) -> Arc<dyn Hub> {
        (self.connect)(who)
    }

    /// The forge, bridge and review events of a change ready to land.
    pub async fn facts(&self) -> Result<Vec<Message>> {
        let (spare, _) = MemoryHub::scripted();
        let (_, _, peers) = dispatch_inputs(&self.rig, &spare).await?;
        let mut facts = peers.events;
        facts.retain(|m| !matches!(m.env.sender.as_str(), "builder" | "tester"));
        Ok(facts)
    }

    pub async fn publish(&self, facts: &[Message]) -> Result<()> {
        for m in facts {
            let hub = self.hub(&m.env.sender);
            hub.publish(jetstream::draft(m)).await?;
        }
        // The adaptor reads the forge again after what it published.
        let mut heads = std::collections::BTreeMap::new();
        for m in facts
            .iter()
            .filter(|m| m.env.kind.starts_with("evt.forge."))
        {
            if let Some((pr, head)) = m.env.about.as_ref().and_then(|a| a.pr.zip(a.head.as_ref())) {
                heads.insert(pr, head);
            }
        }
        for (pr, head) in heads {
            self.adaptor.refresh(pr, head, None).await?;
        }
        Ok(())
    }

    pub fn landing(&self) -> Draft {
        self.landing_of("land-34", 34, &self.rig.staged.head)
    }

    fn landing_of(&self, id: &str, pr: u64, head: &str) -> Draft {
        Draft::new("req.lander.land", json!({}))
            .id(id)
            .about(About {
                repo: Some("demo".into()),
                pr: Some(pr),
                issue: (pr == 34).then_some(12),
                head: Some(head.into()),
                ..Default::default()
            })
    }

    pub async fn ask(&self, who: &str, request: Draft) -> Result<Reply> {
        let until = self.clock.now() + seconds(300);
        match self.hub(who).request(request, until).await? {
            Answer::Reply(m) => Ok(Reply::of(&m.body).unwrap().1),
            Answer::NoAnswer { id } => anyhow::bail!("no answer to {id}"),
        }
    }

    pub fn site(&self) -> Box<dyn Site> {
        let r = &self.rig.remote;
        Box::new(Played(r.forge.clone(), r.mirror.clone()))
    }

    pub async fn start(&self, site: Box<dyn Site>) -> Result<(Arc<Lander>, Running)> {
        let hub = self.hub("lander");
        let live = Live::open(&self.dir.path().join("host.toml"))?;
        let lander = Lander::open(hub.clone(), site, live).await?;
        let boot = self.clock.now();
        let service = Service::new("lander", "test", hub).boot(boot, None);
        let running = lander.start(service).await?;
        Ok((lander, running))
    }

    pub async fn on(&self, name: &str) -> Result<String> {
        self.rig.primary.resolve_commit(name).await
    }

    async fn asks(&self) -> Result<Value> {
        let doc = self
            .hub("operator")
            .doc_get("doc.lander.queue.demo")
            .await?;
        Ok(doc.map_or(json!([]), |d| d.value["asks"].clone()))
    }
}

pub(super) fn stated(hub: &MemoryHub, kind: &str) -> Vec<Message> {
    hub.stored()
        .iter()
        .filter_map(|s| s.decode().ok())
        .filter(|m| m.env.kind == kind)
        .collect()
}

pub(super) fn row(m: &Message, item: usize) -> (&str, &str) {
    let line = &m.body["lines"][item - 1];
    let text = |k: &str| line[k].as_str().unwrap();
    (text("status"), text("record"))
}

/// The attempt is saved, before its second check and the push.
pub(super) fn saved(hub: &MemoryHub) -> bool {
    hub.writes()
        .iter()
        .any(|w| w.name == KEY && w.value["attempt"].is_object())
}

/// Run the landing loops until `done`, then drop them as a crash would.
pub(super) async fn until(
    lander: &Arc<Lander>,
    hub: &MemoryHub,
    done: impl Fn(&MemoryHub) -> bool,
) {
    tokio::select! {
        biased;
        () = hub.until(done) => {}
        ended = lander.work() => panic!("{ended:?}"),
    }
}

/// One read of the risk that the lander asked for: when the hub took the request, until when the
/// lander waits for the answer, its ID, and each status stated from then to the next request.
/// The first is the decision of its attempt.
pub(super) struct Try {
    pub at: Time,
    pub until: Option<Time>,
    pub id: String,
    pub said: Vec<Message>,
}

pub(super) fn tries(hub: &MemoryHub) -> Vec<Try> {
    let mut tries: Vec<Try> = Vec::new();
    for stored in hub.stored() {
        let Ok(m) = stored.decode() else { continue };
        match (m.env.kind.as_str(), tries.last_mut()) {
            ("req.forge.refresh-risk", _) => tries.push(Try {
                at: stored.accepted_at,
                until: m.env.until,
                id: m.env.id,
                said: Vec::new(),
            }),
            (STATUS, Some(last)) => last.said.push(m),
            _ => {}
        }
    }
    tries
}

/// With [Work::EventsFirst]: the gate is answered once the lander has read every event. So the
/// next round begins after the last news, and none ends a later rest before its time.
pub(super) async fn answer_after_the_news(hub: &MemoryHub) {
    let verdict = hub.gate("publish:evt.tester.verdict");
    verdict.reached().await;
    // The request is there by now, and its answer comes after the verdict.
    let to = stated(hub, GATE).pop().expect("a gate request").env.reply;
    let answer = hub.gate(&format!("answer:{}", to.expect("a reply subject")));
    verdict.open();
    answer.reached().await;
    let read = |hub: &MemoryHub| {
        let last = stated(hub, "evt.tester.verdict").pop();
        last.is_some_and(|m| hub.events(&m.place).contains(&Ev::Ack))
    };
    hub.until(read).await;
    answer.open();
}

/// More waits than any of these tests has. None of them ends without this bound.
const WAITS: usize = 50;

/// [until], where each wait after an error is over at once.
async fn retried(
    fleet: &Fleet,
    lander: &Arc<Lander>,
    hub: &MemoryHub,
    idle: &Idle,
    done: impl Fn(&MemoryHub) -> bool,
) {
    let act = async {
        for _ in 0..WAITS {
            tokio::select! {
                biased;
                () = hub.until(&done) => return,
                () = idle.notified() => fleet.clock.advance(seconds(RETRY)),
            }
        }
        let last = stated(hub, STATUS).pop().map(|m| m.body);
        let health = health(fleet).await;
        panic!("not done: {health:?}, the last status is {last:?}")
    };
    tokio::select! {
        biased;
        () = act => {}
        ended = lander.work() => panic!("{ended:?}"),
    }
}

/// With this document the played builder takes a cancellation and never answers it.
pub(super) const MUTE: &str = "doc.builder.mute";

async fn play_gate(
    builder: Arc<dyn Hub>,
    tester: Arc<dyn Hub>,
    work: Work,
    gates: Arc<Mutex<Vec<Message>>>,
    ws: Arc<GitWorkspace>,
) -> Result<()> {
    let mut requests = builder.requests("builder").await?;
    let mut waiting = Vec::new();
    let mut delayed: Vec<Message> = Vec::new();
    let mut replaced: Vec<Message> = Vec::new();
    let mut dropped = 0usize;
    let mut slowed = false;
    while let Some(delivery) = requests.next().await {
        let delivery = delivery?;
        let m = delivery.message.clone().unwrap();
        // It comes too late here: the build goes on to its end.
        if m.env.kind == "req.builder.cancel" {
            if builder.doc_get(MUTE).await?.is_some() {
                delivery.ack().await?;
                continue;
            }
            let body = Reply::accepted().body(&m.env.id);
            builder.answer(&m, body).await?;
            delivery.ack().await?;
            continue;
        }
        let nth = {
            let mut gates = gates.lock().unwrap();
            gates.push(m.clone());
            gates.len()
        };
        if matches!(
            work,
            Work::SilentUnit(unit) | Work::SilentAndSlow(unit, _) if m.body["unit"] == unit
        ) {
            delivery.ack().await?;
            continue;
        }
        if matches!(
            work,
            Work::DelayedReply(unit, _) | Work::DelayedMixed(unit, _)
                if m.body["unit"] == unit && dropped < 2
        ) {
            dropped += 1;
            delivery.ack().await?;
            continue;
        }
        let mut reused = None;
        if let Work::Replaced(unit, recorded) = work
            && m.body["unit"] == unit
        {
            let old = replaced.first().map(|old| old.body["head"].clone());
            if old.is_none_or(|old| old == m.body["head"]) {
                if !replaced.iter().any(|old| old.body["id"] == m.body["id"]) {
                    if recorded {
                        let id = m.body["id"].as_str().unwrap();
                        let mut running = m.body.clone();
                        running["host"] = json!("build-a");
                        running["status"] = json!("running");
                        running["asked"] = json!({"request":m.to_json()});
                        let key = format!("doc.builder.build.{id}");
                        builder.doc_create(&key, running).await?;
                    }
                    replaced.push(m);
                }
                delivery.ack().await?;
                continue;
            }
            for old in &replaced {
                let [id, base, head] = ["id", "base", "head"].map(|k| old.body[k].as_str());
                let (id, base, head) = (id.unwrap(), base.unwrap(), head.unwrap());
                let key = format!("doc.builder.build.{id}");
                let built = builder.doc_get(&key).await?;
                if built.is_some_and(|b| b.value["status"] == "pass") {
                    continue;
                }
                let tree = ws.merge_tree(base, head).await?.unwrap();
                let stop = tester.doc_get(&format!("doc.lander.cancel.{id}")).await?;
                let play = match stop {
                    Some(_) => Work::LateThenBuilt(unit),
                    None => Work::Pass,
                };
                answer_gate(builder.as_ref(), tester.as_ref(), play, old, id, &tree).await?;
            }
            let same = |old: &&Message| old.body["platform"] == m.body["platform"];
            let from = replaced.iter().find(same).expect("the build to reuse");
            reused = from.body["id"].as_str().map(str::to_owned);
        }
        if matches!(work, Work::DelayedRecord(unit) if m.body["unit"] == unit) {
            let id = m.body["id"].as_str().unwrap().to_owned();
            let known = builder
                .doc_get(&format!("doc.builder.build.{id}"))
                .await?
                .is_some();
            if !known {
                delayed.push(m);
                delivery.ack().await?;
                continue;
            }
        }
        let refusal = match work {
            Work::Refused => Some("no builder of the platform"),
            Work::Once(why) if nth == 1 => Some(why),
            Work::Late(unit) | Work::LateAndSlow(unit, _) if m.body["unit"] == unit => {
                Some("late: received after its until")
            }
            Work::LateAndLost(unit) | Work::DelayedMixed(unit, _)
                if m.body["unit"] == unit && m.body["platform"] != "linux" =>
            {
                Some("late: received after its until")
            }
            Work::LateMacOnce if m.body["platform"] == "macos" && dropped == 0 => {
                dropped += 1;
                Some("late: received after its until")
            }
            Work::LateThenBuilt(unit) | Work::LateThenLost(unit)
                if m.body["unit"] == unit && nth <= 2 =>
            {
                Some("late: received after its until")
            }
            _ => None,
        };
        if let Some(why) = refusal {
            let body = Reply::refused(why).body(&m.env.id);
            builder.answer(&m, body).await?;
            delivery.ack().await?;
            continue;
        }
        let id = m.body["id"].as_str().unwrap().to_owned();
        let mut reply = Reply::accepted();
        reply.value = Some(json!({"id":id}));
        let known = builder.doc_get(&format!("doc.builder.build.{id}")).await?;
        // As the builder does: a taken ID stays with the work that has it.
        let taken = |doc: &hgl_ai_kit::hub::Doc| doc.value["asked"]["request"]["body"] != m.body;
        if known.as_ref().is_some_and(taken) {
            let body = Reply::refused("build id is already taken").body(&m.env.id);
            builder.answer(&m, body).await?;
            delivery.ack().await?;
            continue;
        }
        let known = known.is_some();
        let slow = match work {
            Work::Queued => true,
            Work::LateMacOnce => m.body["platform"] == "linux",
            Work::Slow(unit)
            | Work::LateAndSlow(_, unit)
            | Work::Lost(unit, _)
            | Work::LateAndLost(unit)
            | Work::LateThenLost(unit)
            | Work::DelayedRecord(unit) => m.body["unit"] == unit,
            Work::SilentAndSlow(_, second) => {
                let first_second = m.body["unit"] == second && !slowed;
                slowed |= first_second;
                first_second
            }
            Work::DelayedReply(first, second) | Work::DelayedMixed(first, second) => {
                let first_second = m.body["unit"] == second && !slowed;
                slowed |= first_second;
                m.body["unit"] == first || first_second
            }
            _ => false,
        };
        // As the builder does, before its answer.
        if slow && !known {
            let queued = json!({"id":id,"status":"queued","asked":{"request":m.to_json()}});
            let key = format!("doc.builder.build.{id}");
            builder.doc_create(&key, queued).await?;
        }
        let silent = match work {
            Work::Silent | Work::Queued => true,
            Work::Slow(_)
            | Work::LateAndSlow(..)
            | Work::SilentAndSlow(..)
            | Work::DelayedReply(..)
            | Work::DelayedMixed(..)
            | Work::LateAndLost(_)
            | Work::LateMacOnce
            | Work::LateThenLost(_)
            | Work::DelayedRecord(_) => slow,
            Work::Lost(_, built) => slow && !built,
            Work::Without(unit, os) => m.body["unit"] == unit && m.body["platform"] == os,
            Work::LinuxAsX86 => m.body["platform"] != "linux",
            _ => false,
        };
        // Git runs before the answer, so that the events follow that at once.
        let tree = match known || silent {
            true => None,
            false => {
                let [base, head] = ["base", "head"].map(|k| m.body[k].as_str().unwrap());
                ws.merge_tree(base, head).await?
            }
        };
        let body = match work {
            // It states no outcome, so the lander knows as much as without a reply.
            Work::Lost(..) | Work::LateThenLost(_) if slow => json!({"id":m.env.id}),
            Work::LateAndLost(_) if slow && !known => json!({"id":m.env.id}),
            _ => reply.body(&m.env.id),
        };
        let (early, tree) = match work {
            Work::EventsFirst => (tree, None),
            _ => (None, tree),
        };
        if let Some(tree) = early {
            answer_gate(builder.as_ref(), tester.as_ref(), work, &m, &id, &tree).await?;
        }
        builder.answer(&m, body).await?;
        delivery.ack().await?;
        if let Some(tree) = tree {
            waiting.push((m, id, tree, reused));
        }
        if matches!(work, Work::Together(all) if nth < all) {
            continue;
        }
        for (m, id, tree, reused) in waiting.drain(..) {
            let (from, tree) = (reused.as_deref(), tree.as_str());
            answer_gate_from(builder.as_ref(), tester.as_ref(), work, &m, &id, tree, from).await?;
        }
        for held in delayed.drain(..) {
            let id = held.body["id"].as_str().unwrap().to_owned();
            let key = format!("doc.builder.build.{id}");
            if builder.doc_get(&key).await?.is_none() {
                let queued = json!({"id":id,"status":"queued","asked":{"request":held.to_json()}});
                builder.doc_create(&key, queued).await?;
            }
        }
    }
    Ok(())
}

async fn answer_gate(
    builder: &dyn Hub,
    tester: &dyn Hub,
    work: Work,
    m: &Message,
    id: &str,
    tree: &str,
) -> Result<()> {
    answer_gate_from(builder, tester, work, m, id, tree, None).await
}

/// A build stated by the scripted builder, based on the gate event contract.
fn gate_build_body(m: &Message, host: Option<&str>) -> Result<Value> {
    let example: Value = serde_json::from_str(include_str!(
        "../../../../contracts/builder/evt.builder.built.v2.examples/ok/gate.json"
    ))?;
    let mut built = example["body"].clone();
    for k in ["id", "repo", "head", "unit", "platform", "arch"] {
        built[k] = m.body[k].clone();
    }
    if let Some(host) = host {
        built["host"] = json!(host);
    }
    built["base_sha"] = m.body["base"].clone();
    Ok(built)
}

/// `from`: the build that this one restates. Its tests are its own.
async fn answer_gate_from(
    builder: &dyn Hub,
    tester: &dyn Hub,
    work: Work,
    m: &Message,
    id: &str,
    tree: &str,
    from: Option<&str>,
) -> Result<()> {
    let about = m.env.about.clone().unwrap();
    if work == Work::NotRun {
        let mut event: Value = serde_json::from_str(include_str!(
            "../../../../contracts/builder/evt.builder.not_run.v1.examples/ok/ended.json"
        ))?;
        let body = &mut event["body"];
        for k in ["id", "repo", "head", "unit"] {
            body[k] = m.body[k].clone();
        }
        let event = Draft::new("evt.builder.not_run", event["body"].take());
        builder
            .publish(event.id(format!("not-run-{id}")).about(about))
            .await?;
        return Ok(());
    }
    let mut built = gate_build_body(m, builder.host())?;
    if let Some(from) = from {
        built["reused"] = json!({"from":from,"host":built["host"],"how":"pass"});
    }
    if work == Work::LinuxAsX86 {
        built["arch"] = json!("x86_64");
    }
    built["tree"] = json!(tree);
    // As the builder states it for a release list without packed units.
    if built["unit"] == "release" {
        built["packed"] = json!([]);
    }
    if m.body["unit"] == "repository" && matches!(work, Work::BuildFails | Work::TestsFail) {
        built["compared"] = m.body["base"].clone();
    }
    if work == Work::BuildFails {
        built["status"] = json!("fail");
        built["steps"][0]["status"] = json!("fail");
        built.as_object_mut().unwrap().remove("test");
    }
    let mut tests = TESTS;
    let mut ran = None;
    if let Work::Planned(text, plan) = work {
        tests = text;
        let rows = |word: fn(bool) -> Value| -> Value {
            let row = |(name, out): &(&str, bool)| {
                let mut row = word(*out);
                row["name"] = json!(name);
                if *out {
                    row["trigger_skip"] = json!("trigger-mismatch");
                }
                row
            };
            plan.iter().map(row).collect()
        };
        built["compared"] = built["base_sha"].clone();
        built["test_plan"] = rows(|_| json!({}));
        ran = Some(rows(
            |out| json!({"status":if out { "skipped" } else { "pass" }}),
        ));
    }
    let mut build = built.clone();
    build["asked"] = json!({"request":m.to_json()});
    let key = format!("doc.builder.build.{id}");
    match builder.doc_get(&key).await? {
        Some(queued) => {
            if let Some(moved) = queued.value.get("moved") {
                build["moved"] = moved.clone();
            }
            builder.doc_update(&key, build, queued.revision).await?
        }
        None => builder.doc_create(&key, build).await?,
    };
    let event = Draft::new("evt.builder.built", built.clone()).v(2);
    let event = event.id(format!("built-{id}")).about(about.clone());
    builder.publish(event).await?;
    let untested = matches!(
        work,
        Work::Lost(unit, _) | Work::LateThenBuilt(unit) if m.body["unit"] == unit
    );
    if untested || work == Work::BuildFails {
        return Ok(());
    }
    let mut run: Value = serde_json::from_str(include_str!(
        "../../../../contracts/tester/doc.tester.run.v2.examples/ok/gate.json"
    ))?;
    let run_id = format!(
        "{}-{:06x}",
        &id[..15],
        0xffffff ^ u32::from_str_radix(&id[16..], 16)?
    );
    run["id"] = json!(run_id);
    run["build"] = json!(id);
    run["builder"] = built["host"].clone();
    if let Some(host) = tester.host() {
        run["host"] = json!(host);
    }
    run["asked"]["event"]["build"] = json!(id);
    run["asked"]["event"]["unit"] = built["unit"].clone();
    run["asked"]["event"]["id"] = json!(format!("built-{id}"));
    for k in [
        "repo", "head", "unit", "base_sha", "tree", "platform", "arch",
    ] {
        run[k] = built[k].clone();
    }
    run["recipe_rev"] = json!(recipe_rev(tests));
    if let Work::Swapped(unit) = work
        && run["unit"] == unit
    {
        run["recipe_rev"] = json!(recipe_rev("another recipe"));
    }
    if let Some(rows) = ran {
        run["steps"] = rows;
        run["test_plan"] = built["test_plan"].clone();
    }
    if work == Work::TestsFail {
        run["status"] = json!("fail");
        run["steps"][0]["status"] = json!("fail");
    }
    let mut verdict = run.clone();
    // The tester's record has these, its verdict does not.
    for k in ["asked", "test_plan"] {
        verdict.as_object_mut().unwrap().remove(k);
    }
    verdict["word"] = run["status"].clone();
    tester
        .doc_create(&format!("doc.tester.run.{run_id}"), run)
        .await?;
    let event = Draft::new("evt.tester.verdict", verdict);
    tester
        .publish(event.id(format!("verdict-{run_id}")).about(about))
        .await?;
    Ok(())
}

// The tester's own formula, not the lander's copy of it.
fn recipe_rev(text: &str) -> u64 {
    use sha2::{Digest, Sha256};
    u64::from_be_bytes(Sha256::digest(text)[..8].try_into().unwrap()) >> 1
}

#[tokio::test]
async fn an_ask_lands_through_its_gate_on_jetstream() -> Result<()> {
    lands_through_its_gate(false).await
}

/// hgl-ai#3839: the build of one host, tested on another.
#[tokio::test]
async fn an_ask_lands_through_the_gate_of_two_hosts_on_jetstream() -> Result<()> {
    lands_through_its_gate(true).await
}

async fn lands_through_its_gate(per_host: bool) -> Result<()> {
    let live = jetstream::start_as(per_host).await?;
    let clock = ScriptedClock::at_epoch();
    let mut hubs = std::collections::BTreeMap::<String, Arc<NatsHub>>::new();
    for who in [
        "lander",
        "operator",
        "coordinator",
        "rules",
        "builder",
        "tester",
        "forge",
        "bridge.host-a",
    ] {
        let id = jetstream::identity(who, per_host);
        let hub = live.connect(&id, Arc::new(clock.clone())).await?;
        assert_eq!(hub.identity(), id);
        hubs.insert(who.into(), Arc::new(hub));
    }
    let connect: Connect = Box::new(move |who| hubs[who].clone());
    let fleet = Fleet::new(connect, clock, Work::Pass).await?;
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    // The first status is judged by what was read before the ask.
    running.wait(|s| s.handled.len() >= facts.len()).await;
    let mut events = fleet
        .hub("coordinator")
        .consume("landings", &["evt.lander.>".into()])
        .await?;
    let landing = async {
        let reply = fleet.ask("coordinator", fleet.landing()).await?;
        assert_eq!(reply.state, Said::Accepted, "{reply:?}");
        let mut statuses = Vec::new();
        loop {
            let delivery = events.next().await.unwrap()?;
            let m = delivery.message.clone().unwrap();
            delivery.ack().await?;
            match m.env.kind.as_str() {
                STATUS => statuses.push(m),
                LANDED => return Ok::<_, anyhow::Error>((statuses, m)),
                REFUSED => panic!("{:?}", m.body),
                _ => {}
            }
        }
    };
    let (statuses, landed) = tokio::select! {
        ended = lander.work() => panic!("{ended:?}"),
        landing = landing => landing?,
    };
    let s = &fleet.rig.staged;
    assert_eq!(fleet.on(MAIN).await?, landed.body["merge"]["merge_commit"]);
    assert_eq!(landed.body["merge"]["previous_main"], s.main);
    assert_eq!(landed.env.about.as_ref().unwrap().issue, Some(12));
    assert_eq!(landed.body["units"][0]["unit"], "demo");
    let first = &statuses[0];
    assert_eq!(first.body["outcome"], "not_ready", "{}", first.body);
    assert_eq!(
        first.body["summary"],
        format!(
            "demo#34 at {}: missing: gate. New trains: figures.batch 16 (host)",
            &s.head[..12]
        )
    );
    assert_eq!(first.body["queue"], json!({"place":1,"of":1}));
    let last = statuses.last().unwrap();
    assert_eq!(last.body["outcome"], "ready");
    let gates = fleet.gates.lock().unwrap().clone();
    assert_eq!(gates.len(), 1);
    let about = gates[0].env.about.as_ref().unwrap();
    assert_eq!((about.pr, about.issue), (Some(34), Some(12)));
    assert_eq!(gates[0].body["base"], s.main);
    running.stop().await?;
    Ok(())
}

pub(super) fn landed(hub: &MemoryHub) -> bool {
    !stated(hub, LANDED).is_empty() && emptied(hub)
}

fn emptied(hub: &MemoryHub) -> bool {
    let last = hub.writes().into_iter().rfind(|w| w.name == QUEUE);
    last.is_some_and(|w| w.value["asks"] == json!([]))
}

/// The wait of a landing loop after a look without trouble: a share of the lease. After an
/// error it waits for [RETRY], and no other timer has this length.
const QUIET: u32 = 40;

/// Once the change has landed and the lander is at rest with nothing left to clean up. The
/// outcome is stated and the queue is empty before the journal is saved for the last time.
/// Each look deletes one staged ref, so a rest that still owes one is over at once.
async fn settled(fleet: &Fleet, hub: &MemoryHub, quiet: &Idle) {
    loop {
        quiet.notified().await;
        if !landed(hub) {
            continue;
        }
        let owed = &queue_renew::last_of(hub, KEY)["unstage"];
        if owed.as_array().is_none_or(Vec::is_empty) {
            return;
        }
        fleet.clock.advance(seconds(QUIET));
    }
}

/// How a write of the lander is interrupted.
#[derive(Clone, Copy, Debug)]
enum Cut {
    /// The lander is gone before it, and nothing follows.
    Gone,
    /// It fails, and the lander goes on until it rests or has settled.
    Fails,
}

/// Once the lander is held before its write at `point` that has `after` others before it.
/// `write`: the gate of the next such write, all the time.
async fn held_before(hub: &MemoryHub, point: &str, after: usize, write: &mut Gate) {
    for _ in 0..after {
        write.reached().await;
        // The next one is held too, before this one goes on.
        let next = hub.gate(point);
        std::mem::replace(write, next).open();
    }
    write.reached().await;
}

/// The lander stops at each write of a landing in turn, and the next lander lands the change
/// once. At its gate request it stops with the answer unread. Gives how many writes it
/// was stopped at.
async fn stopped_at(point: &str) -> Result<usize> {
    let mut cuts = 0;
    // A lander that settled had no such write left.
    while cut_at(point, cuts, Cut::Gone).await? {
        cuts += 1;
        if point == GATE {
            return Ok(cuts);
        }
    }
    // It can try a failed write again at once, so a landing does not say that none failed.
    for after in 0..cuts {
        cut_at(point, after, Cut::Fails).await?;
    }
    Ok(cuts)
}

/// Whether the lander was interrupted before it was [settled]. A failing write that the first
/// lander never reached can still fire on the next lander.
async fn cut_at(point: &str, after: usize, cut: Cut) -> Result<bool> {
    let (fleet, hub, retry, quiet) = Fleet::watched_both(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    assert_eq!(reply.state, Said::Accepted);
    if matches!(cut, Cut::Fails) {
        hub.cut(point, after);
    }
    let call = if point.starts_with("doc.") {
        "put"
    } else {
        "publish"
    };
    let held = format!("{call}:{point}");
    let mut write = match cut {
        Cut::Gone if point != GATE => Some(hub.gate(&held)),
        _ => None,
    };
    let interrupted = async {
        match (cut, &mut write) {
            (Cut::Gone, Some(write)) => held_before(&hub, &held, after, write).await,
            (Cut::Gone, None) => hub.until(|h| !stated(h, GATE).is_empty()).await,
            (Cut::Fails, _) => retry.notified().await,
        }
    };
    let stopped = tokio::select! {
        biased;
        () = interrupted => true,
        () = settled(&fleet, &hub, &quiet) => false,
        ended = lander.work() => panic!("{ended:?}"),
    };
    running.stop().await?;
    drop(lander);
    // Where no such write was left, its gate must not hold the next lander.
    if let Some(write) = write {
        write.open();
    }
    let at = format!("{point} {after} {cut:?}");
    let taken = |hub: &MemoryHub| hub.writes().iter().filter(|w| w.name == KEY).count();
    let before = taken(&hub);
    fleet.clock.advance(seconds(600));
    let (lander, running) = fleet.start(fleet.site()).await?;
    // It can have settled before the restart. So the next lander has a whole quiet round
    // after that, with the journal in its hands, before anything is counted. If a failing
    // write was never reached before the restart, it can trigger one retry first.
    let restart = async {
        let mut leftover = matches!(cut, Cut::Fails) && !stopped;
        loop {
            tokio::select! {
                biased;
                () = settled(&fleet, &hub, &quiet) => return,
                () = retry.notified(), if leftover => {
                    leftover = false;
                    fleet.clock.advance(seconds(RETRY));
                }
            }
        }
    };
    tokio::select! {
        biased;
        () = restart => {}
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert!(taken(&hub) > before, "{at}: no round after the restart");
    let health = attempt::health(&fleet, "landing").await?.to_string();
    assert!(health.contains("no landing deferred"), "{at}: {health}");
    running.stop().await?;
    let events = stated(&hub, LANDED);
    assert_eq!(events.len(), 1, "{at}");
    assert!(stated(&hub, REFUSED).is_empty(), "{at}");
    let merge = &events[0].body["merge"];
    assert_eq!(fleet.on(MAIN).await?, merge["merge_commit"], "{at}");
    assert_eq!(merge["previous_main"], fleet.rig.staged.main, "{at}");
    // Each push that reached the forge is counted, and only one landed.
    let counted = attempt::counted(&hub);
    assert_eq!(counted.last(), Some(&json!("landed")), "{at}");
    assert!(counted.len() >= attempts(&fleet.rig.primary).len(), "{at}");
    let landings = counted.iter().filter(|c| **c == "landed");
    assert_eq!(landings.count(), 1, "{at}");
    Ok(stopped)
}

#[tokio::test]
async fn a_lander_stopped_at_a_journal_write_still_lands_once() -> Result<()> {
    // Take, attempt, settlement and end, with the refreshes between them.
    let cuts = stopped_at(KEY).await?;
    assert!(cuts >= 8, "{cuts}");
    Ok(())
}

#[tokio::test]
async fn a_lander_stopped_at_any_other_write_still_lands_once() -> Result<()> {
    for (point, least) in [(QUEUE, 3), (STATUS, 3), (LANDED, 1), (GATE, 1)] {
        let cuts = stopped_at(point).await?;
        assert!(cuts >= least, "{point} {cuts}");
    }
    Ok(())
}

/// Hold the first dispatch document write after Git moved main. Arm
/// the next barrier before resuming a worker on another runtime thread.
async fn after_push(fleet: &Fleet, hub: &MemoryHub) -> Result<()> {
    let point = format!("put:{KEY}");
    let mut refresh = hub.gate(&point);
    loop {
        refresh.reached().await;
        if saved(hub) && fleet.on(MAIN).await? != fleet.rig.staged.main {
            let latest = fleet.hub("lander").doc_get(KEY).await?.unwrap();
            assert_eq!(latest.value["attempt"]["state"], "Dispatched");
            return Ok(());
        }
        let next = hub.gate(&point);
        refresh.open();
        refresh = next;
    }
}

/// The lander is gone after the push, before it saved that it landed, and
/// again before the outcome is stated.
#[tokio::test]
async fn a_push_whose_answer_or_outcome_was_lost_is_settled_from_git() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    tokio::select! {
        biased;
        done = after_push(&fleet, &hub) => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    let merge = fleet.on(MAIN).await?;
    assert_ne!(merge, fleet.rig.staged.main);
    assert!(stated(&hub, LANDED).is_empty());
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));
    hub.cut(LANDED, 0);
    let (lander, running) = fleet.start(fleet.site()).await?;
    // Saved as landed, then its lease let go as the outcome failed.
    let unstated = |hub: &MemoryHub| {
        hub.writes()
            .iter()
            .rfind(|w| w.name == KEY)
            .is_some_and(|w| w.value["attempt"]["state"] == "Landed" && w.value["_lease"].is_null())
    };
    until(&lander, &hub, unstated).await;
    assert!(stated(&hub, LANDED).is_empty());
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| !stated(hub, LANDED).is_empty()).await;
    let landed = stated(&hub, LANDED);
    assert_eq!(landed.len(), 1);
    assert_eq!(landed[0].body["merge"]["merge_commit"], merge);
    assert_eq!(fleet.on(MAIN).await?, merge);
    // Recovery publishes the decision it was made on, without a new proof.
    assert_eq!(fleet.adaptor.asked(), 1);
    running.stop().await?;
    Ok(())
}

/// Tells when a loop waits for a time this far ahead, and takes that back once the wait ends:
/// whoever hears of it finds the loop at rest. The timer of the risk rechecks does not count.
#[derive(Clone)]
struct Watched<C>(C, chrono::Duration, Arc<Idle>);

#[async_trait]
impl<C: Clock> Clock for Watched<C> {
    fn now(&self) -> Time {
        self.0.now()
    }
    async fn until(&self, time: Time) {
        let wait = time - self.now();
        // It runs while a round is at work.
        let beside = RISK_RETRY.try_with(|()| ()).is_ok();
        // Service fixtures that advance on errors also cover refused pushes.
        let paused = wait == self.1 || (self.1 == seconds(RETRY) && wait == seconds(3));
        let _rest = (paused && !beside).then(|| self.2.begin());
        let round = ROUND_REST.try_with(|()| ()).is_ok();
        let _round = round.then(|| self.2.begin_round(time));
        self.0.until(time).await;
    }
}

/// The waits that [Watched] tells of, while they last and until somebody has heard of them.
#[derive(Default)]
pub(super) struct Idle(tokio::sync::watch::Sender<Rests>);

#[derive(Default)]
struct Rests {
    begun: u64,
    unheard: BTreeSet<u64>,
    /// The rest of the landing loop now, of any length. These tests have one loop.
    round: Option<RoundRest>,
}

/// A rest of the landing loop between two rounds, and when it is to end.
#[derive(Clone, Copy, Debug)]
pub(super) struct RoundRest {
    pub id: u64,
    pub end: Time,
}

impl Idle {
    /// Once a loop rests that nobody has heard of. It looks when it is polled: a rest that
    /// woke it and is over by then does not count.
    pub async fn notified(&self) {
        let mut rests = self.0.subscribe();
        let rest = rests.wait_for(|rests| !rests.unheard.is_empty()).await;
        drop(rest.expect("its sender is here"));
        self.0.send_modify(|rests| rests.unheard.clear());
    }

    /// Once the landing loop rests, whatever for and however long, in a rest after this one.
    pub async fn round_after(&self, last: u64) -> RoundRest {
        let mut rests = self.0.subscribe();
        let newer = |rests: &Rests| rests.round.filter(|round| round.id > last);
        let rest = rests.wait_for(|rests| newer(rests).is_some()).await;
        newer(&rest.expect("its sender is here")).expect("a rest")
    }

    fn begin_round(&self, end: Time) -> RoundGuard<'_> {
        self.0.send_modify(|rests| {
            rests.begun += 1;
            let id = rests.begun;
            rests.round = Some(RoundRest { id, end });
        });
        RoundGuard(self)
    }

    fn begin(&self) -> Rest<'_> {
        let mut id = 0;
        self.0.send_modify(|rests| {
            rests.begun += 1;
            id = rests.begun;
            rests.unheard.insert(id);
        });
        Rest(self, id)
    }
}

struct RoundGuard<'a>(&'a Idle);

impl Drop for RoundGuard<'_> {
    fn drop(&mut self) {
        self.0.0.send_modify(|rests| rests.round = None);
    }
}

struct Rest<'a>(&'a Idle, u64);

impl Drop for Rest<'_> {
    fn drop(&mut self) {
        let Self(idle, id) = self;
        idle.0.send_modify(|rests| {
            rests.unheard.remove(id);
        });
    }
}

#[tokio::test]
async fn a_rest_that_ended_before_it_was_heard_is_none() {
    use futures::poll;
    use std::pin::pin;
    let idle = Arc::new(Idle::default());
    let clock = Watched(ScriptedClock::at_epoch(), seconds(RETRY), idle.clone());
    let next = clock.now() + seconds(RETRY);
    let mut heard = pin!(idle.notified());
    assert!(poll!(&mut heard).is_pending());
    {
        // News ends the wait after that woke the one who listens.
        let mut wait = pin!(clock.until(next));
        assert!(poll!(&mut wait).is_pending());
    }
    assert!(poll!(&mut heard).is_pending());
    let mut risk = pin!(RISK_RETRY.scope((), clock.until(next)));
    assert!(poll!(&mut risk).is_pending());
    assert!(poll!(&mut heard).is_pending());
    let mut wait = pin!(clock.until(next));
    assert!(poll!(&mut wait).is_pending());
    assert!(poll!(&mut heard).is_ready());
    // Each is heard once.
    assert!(poll!(pin!(idle.notified())).is_pending());
    // A rest of the landing loop is told whatever its length, while it lasts.
    let end = clock.now() + seconds(RETRY - 1);
    {
        let mut round = pin!(ROUND_REST.scope((), clock.until(end)));
        assert!(poll!(&mut round).is_pending());
        let rest = idle.round_after(0).await;
        assert_eq!(rest.end, end);
        assert!(poll!(pin!(idle.round_after(rest.id))).is_pending());
    }
    assert!(poll!(pin!(idle.round_after(0))).is_pending());
}

#[tokio::test]
async fn a_fact_that_cannot_be_saved_stops_the_landing_without_a_busy_loop() -> Result<()> {
    let clock = ScriptedClock::at_epoch();
    let idle = Arc::new(Idle::default());
    let hub = memory(Watched(clock.clone(), seconds(40), idle.clone()));
    let of = hub.clone();
    let connect: Connect = Box::new(move |who| Arc::new(of.connect(who)));
    let fleet = Fleet::new(connect, clock, Work::Pass).await?;
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let mut late = facts.last().unwrap().clone();
    late.env.id = "late".into();
    late.body["blocking"] = json!(1);
    late.body["unresolved"] = json!(1);
    tokio::select! {
        biased;
        done = async {
            hub.until(saved).await;
            for _ in 0..20 {
                hub.cut("doc.lander.evidence", 0);
            }
            fleet.publish(&[late]).await?;
            // The failed attempt is settled. The next look finds the fact.
            let settled = |hub: &MemoryHub| {
                hub.writes().iter().rfind(|w| w.name == KEY).is_some_and(|w| {
                    w.value["attempt"]["state"] == "Missed"
                })
            };
            hub.until(settled).await;
            let _ = futures::FutureExt::now_or_never(idle.notified());
            fleet.clock.advance(seconds(30));
            idle.notified().await;
            // Each later look finds it too, and has nothing new to tell.
            let told = stated(&hub, STATUS).len();
            for _ in 0..3 {
                fleet.clock.advance(seconds(40));
                idle.notified().await;
            }
            assert_eq!(stated(&hub, STATUS).len(), told);
            Ok::<_, anyhow::Error>(())
        } => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    assert!(stated(&hub, LANDED).is_empty() && stated(&hub, REFUSED).is_empty());
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn an_ask_without_evidence_holds_up_no_other() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let s = &fleet.rig.staged;
    let other = [("a", "3\n"), ("tests.toml", TESTS)];
    let other = unit_commit(&fleet.rig.primary, &[&s.main], "demo", &other).await?;
    fleet
        .rig
        .primary
        .run_checked(&["update-ref", "refs/pull/35/head", &other], None, None)
        .await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet
        .ask("coordinator", fleet.landing_of("land-35", 35, &other))
        .await?;
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    assert_eq!(
        reply.value,
        Some(json!({"request":"land-34","place":2,"of":2}))
    );
    until(&lander, &hub, |hub| !stated(hub, LANDED).is_empty()).await;
    assert_eq!(
        stated(&hub, LANDED)[0].env.about.as_ref().unwrap().pr,
        Some(34)
    );
    let asks = fleet.asks().await?;
    assert!(asks.as_array().unwrap().iter().any(|a| a["pr"] == 35));
    let waits = stated(&hub, STATUS);
    let waits = waits.iter().find(|m| m.body["pr"] == 35).unwrap();
    assert_eq!(waits.body["outcome"], "not_ready");
    // Its gate is not asked for: `main` moves under it first.
    assert!(
        fleet
            .gates
            .lock()
            .unwrap()
            .iter()
            .all(|m| m.body["issue"] == 34)
    );
    running.stop().await?;
    Ok(())
}

fn ended(hub: &MemoryHub) -> bool {
    !stated(hub, REFUSED).is_empty() && emptied(hub)
}

/// The refusal, the statuses and the id of the build that the gate asked for.
async fn refusal(work: Work) -> Result<(Message, Vec<Message>, Option<String>)> {
    let (fleet, hub, idle) = Fleet::watched(work).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    retried(&fleet, &lander, &hub, &idle, ended).await;
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    // A refusal counts once the builder repeats it.
    let sent = if work == Work::Refused { 2 } else { 1 };
    assert_eq!(fleet.gates.lock().unwrap().len(), sent);
    let mut refused = stated(&hub, REFUSED);
    assert_eq!(refused.len(), 1);
    running.stop().await?;
    let id = fleet.gates.lock().unwrap()[0].body["id"]
        .as_str()
        .map(Into::into);
    Ok((refused.remove(0), stated(&hub, STATUS), id))
}

#[tokio::test]
async fn a_gate_that_did_not_pass_ends_the_ask_with_its_reason() -> Result<()> {
    for (work, failure, status, said) in [
        (Work::BuildFails, "build_failed", "fails", "build failed"),
        (Work::TestsFail, "build_failed", "fails", "tests failed"),
        (Work::NotRun, "build_not_run", "missing", "build not run: "),
        (
            Work::Refused,
            "build_not_run",
            "missing",
            "not run: no builder of the platform",
        ),
    ] {
        let (m, statuses, gate_id) = refusal(work).await?;
        assert_eq!(m.body["failure"], failure);
        assert_eq!(m.body["kind"], "BLOCKED");
        assert_eq!(m.body["retry"], false);
        assert_eq!(m.body["request"], "land-34");
        let line = m.body["line"].as_str().unwrap();
        assert!(line.contains(said), "{line}");
        let last = statuses.last().unwrap();
        assert_eq!(row(last, 5).0, status);
        assert!(row(last, 5).1.contains(said), "{:?}", row(last, 5));
        // The build that was not run, by the id its own record has.
        let named = m.body.get("ids").map(|ids| ids[0].as_str().unwrap());
        assert_eq!(named.is_some(), work == Work::NotRun, "{}", m.body);
        if let Some(id) = named {
            assert_eq!(gate_id.as_deref(), Some(id));
        }
    }
    Ok(())
}

/// hgl-ai#3325: neither a late answer nor a short fault of the builder says
/// anything of the change.
#[tokio::test]
async fn a_gate_that_the_builder_did_not_take_is_asked_for_again() -> Result<()> {
    for why in ["late: received after its until", "hub unreachable at x: y"] {
        let (fleet, hub, idle) = Fleet::watched(Work::Once(why)).await?;
        fleet.publish(&fleet.facts().await?).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        let over = |hub: &MemoryHub| ended(hub) || landed(hub);
        retried(&fleet, &lander, &hub, &idle, over).await;
        assert!(stated(&hub, REFUSED).is_empty(), "{why}");
        let gates = fleet.gates.lock().unwrap().clone();
        assert_eq!(gates.len(), 2, "{why}");
        assert_ne!(gates[0].env.id, gates[1].env.id);
        assert_ne!(gates[0].body["id"], gates[1].body["id"]);
        running.stop().await?;
    }
    Ok(())
}

/// A fact of the change wakes the lander while the builder's fault can last.
#[tokio::test]
async fn news_does_not_shorten_the_wait_after_a_refusal() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Once("hub unreachable at x: y")).await?;
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let sent = || fleet.gates.lock().unwrap().len();
    let act = async {
        hub.until(|hub| !stated(hub, GATE).is_empty()).await;
        idle.notified().await;
        fleet.publish(&[threads(&facts, "news", 0)]).await?;
        idle.notified().await;
        assert_eq!(sent(), 1);
        let shown = health(&fleet).await?;
        assert!(shown.contains("did not take the gate request"), "{shown}");
        loop {
            fleet.clock.advance(seconds(RETRY));
            tokio::select! {
                biased;
                () = hub.until(|hub| ended(hub) || landed(hub)) => return Ok::<_, anyhow::Error>(()),
                () = idle.notified() => {}
            }
        }
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert!(stated(&hub, REFUSED).is_empty());
    assert_eq!(sent(), 2);
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_landed_change_leaves_no_staged_ref_on_the_second_host() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    // The wait after a look without an error is a third of the lease.
    let lease = 3 * RETRY;
    fleet.figures(&format!("retry_seconds={RETRY}\nlease_seconds={lease}"))?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let remote = &fleet.rig.remote;
    let staged = async || {
        let name = "refs/landing/34";
        remote.ws.remote_ref(&remote.mirror, name).await
    };
    assert!(staged().await?.is_some());
    let act = async {
        hub.until(landed).await;
        // The end of the next look, which comes after the landing is done with.
        let _ = futures::FutureExt::now_or_never(idle.notified());
        idle.notified().await;
    };
    tokio::select! {
        biased;
        () = act => {}
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(staged().await?, None);
    running.stop().await?;
    Ok(())
}

/// #3406: the merge is on `main`, so nothing is to wait for the second host.
#[tokio::test]
async fn a_landing_is_stated_while_the_second_host_is_down() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    // It goes down as the push moves `main`.
    let up = fleet.rig._mirror.path().to_owned();
    let down = up.with_extension("down");
    let hook = fleet.rig.primary.path().join("hooks/post-receive");
    let (from, to) = (up.display(), down.display());
    let script = format!("#!/bin/sh\nif grep -q {MAIN}; then mv '{from}' '{to}'; fi\n");
    std::fs::write(&hook, script)?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let act = async {
        hub.until(landed).await;
        let _ = futures::FutureExt::now_or_never(idle.notified());
        idle.notified().await;
        assert!(down.exists() && !up.exists());
        let shown = health(&fleet).await?;
        assert!(
            shown.contains("the second host lacks the last landing"),
            "{shown}"
        );
        std::fs::rename(&down, &up)?;
        // The next look brings it up before it judges an ask.
        let other = fleet.landing_of("land-35", 35, &"b".repeat(40));
        fleet.ask("coordinator", other).await?;
        let judged = |m: &Message| m.env.about.as_ref().is_some_and(|a| a.pr == Some(35));
        hub.until(|hub| stated(hub, STATUS).iter().any(judged))
            .await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(attempts(&fleet.rig.primary).len(), 1);
    assert_eq!(stated(&hub, LANDED).len(), 1);
    let main = fleet.on(MAIN).await?;
    assert_eq!(fleet.rig._mirror.resolve_commit(MAIN).await?, main);
    let remote = &fleet.rig.remote;
    assert_eq!(
        remote
            .ws
            .remote_ref(&remote.mirror, "refs/landing/34")
            .await?,
        None
    );
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_failed_read_of_the_credential_keeps_the_workspace() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let r = &fleet.rig.remote;
    let seen = Arc::new(Mutex::new((0, 0)));
    let site = Faulty(Played(r.forge.clone(), r.mirror.clone()), seen.clone());
    let (lander, running) = fleet.start(Box::new(site)).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    retried(&fleet, &lander, &hub, &idle, landed).await;
    let (looks, made) = *seen.lock().unwrap();
    assert!(looks > 2, "{looks}");
    assert_eq!(made, 1);
    running.stop().await?;
    Ok(())
}

/// The first of two waiting asks takes most of the lease. No status changes, so
/// nothing else refreshes it before the second.
#[tokio::test]
async fn the_lease_is_kept_while_waiting_asks_are_judged() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Silent).await?;
    // The wait between two looks is a third of it.
    let lease = 3 * RETRY;
    fleet.figures(&format!("retry_seconds={RETRY}\nlease_seconds={lease}"))?;
    let mut facts = fleet.facts().await?;
    facts.retain(|m| m.env.kind != "evt.roles.receipt");
    fleet.publish(&facts).await?;
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    running.wait(|s| s.handled.len() >= facts.len()).await;
    fleet.ask("coordinator", fleet.landing()).await?;
    let mut other = fleet.landing_of("land-35", 35, &fleet.rig.staged.head);
    other.about.as_mut().unwrap().issue = Some(13);
    fleet.ask("coordinator", other).await?;
    let whole = |hub: &MemoryHub| {
        let last = hub.writes().into_iter().rfind(|w| w.name == KEY);
        let lease_end =
            last.and_then(|w| w.value["_lease"]["until"].as_str()?.parse::<Time>().ok());
        lease_end.is_some_and(|t| t - fleet.clock.now() == seconds(lease))
    };
    let act = async {
        let told = |hub: &MemoryHub, pr: u64| {
            let all = stated(hub, STATUS);
            all.iter().any(|m| m.body["pr"] == pr)
        };
        hub.until(|hub| told(hub, 34) && told(hub, 35)).await;
        idle.notified().await;
        let judging = hub.gate("get:doc.rules.rules");
        fleet.clock.advance(seconds(RETRY));
        judging.reached().await;
        let statuses = stated(&hub, STATUS).len();
        fleet.clock.advance(seconds(RETRY + 1));
        assert!(!whole(&hub));
        judging.open();
        hub.until(whole).await;
        assert_eq!(stated(&hub, STATUS).len(), statuses);
    };
    tokio::select! {
        biased;
        () = act => {}
        ended = lander.work() => panic!("{ended:?}"),
    }
    running.stop().await?;
    Ok(())
}

/// #3389: the reply names the entry that a later ask joined, also once that
/// entry has left the queue.
#[tokio::test]
async fn the_reply_names_the_entry_that_took_the_ask() -> Result<()> {
    let (fleet, _) = Fleet::on_memory(Work::Silent).await?;
    let ask = async |who: &str, id: &str| fleet.ask(who, fleet.landing().id(id)).await;
    fleet.publish(&fleet.facts().await?).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let own = json!({"request":"owner-1","place":1,"of":1});
    assert_eq!(ask("owner", "owner-1").await?.value, Some(own.clone()));
    assert_eq!(ask("coordinator", "land-34").await?.value, Some(own));
    // The second ask renewed the entry.
    let item = json!({"repo":"demo","pr":34,"head":fleet.rig.staged.head,"at":2,"id":"owner-1"});
    let body = json!({"way":"drop","item":item,"reason":"stuck"});
    let drop = Draft::new("req.lander.override", body).id("drop-1");
    assert_eq!(fleet.ask("operator", drop).await?.state, Said::Done);
    // The same request sent again, whose answer was lost.
    let again = ask("coordinator", "land-34").await?;
    assert_eq!(again.value, Some(json!({"request":"owner-1"})));
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_moved_head_and_a_conflict_are_refused_without_a_gate() -> Result<()> {
    for (conflict, kind) in [(false, "BLOCKED"), (true, "CONFLICT")] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        fleet.publish(&fleet.facts().await?).await?;
        let s = &fleet.rig.staged;
        let ws = &fleet.rig.primary;
        let files = [("a", "1\n"), ("b", "other\n"), ("tests.toml", TESTS)];
        let next = unit_commit(ws, &[&s.main], "demo", &files).await?;
        let name = if conflict { MAIN } else { "refs/pull/34/head" };
        ws.run_checked(&["update-ref", name, &next], None, None)
            .await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        until(&lander, &hub, |hub| !stated(hub, REFUSED).is_empty()).await;
        let refused = stated(&hub, REFUSED);
        assert_eq!(refused[0].body["kind"], kind, "{}", refused[0].body);
        assert!(fleet.gates.lock().unwrap().is_empty());
        running.stop().await?;
    }
    Ok(())
}

/// An ask at the owner's word, with its thread (hgl-ai#3972).
fn worded(fleet: &Fleet) -> Draft {
    let mut ask = fleet.landing();
    ask.body = json!({"thread":"q-9c8d7e6f"});
    ask
}

fn says_word(m: &Message, sender: &str) {
    let (status, record) = row(m, 8);
    assert_eq!(status, "holds");
    let word = format!(" by land-34, at the owner's word from {sender}, thread q-9c8d7e6f");
    assert!(record.contains(&word), "{record}");
}

#[tokio::test]
async fn the_owners_ask_lands_with_all_evidence_and_is_recorded() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let reply = fleet.ask("owner", worded(&fleet)).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    until(&lander, &hub, landed).await;
    let landing = &stated(&hub, LANDED)[0];
    assert_eq!(fleet.on(MAIN).await?, landing.body["merge"]["merge_commit"]);
    // The same gate, asked for once.
    assert_eq!(fleet.gates.lock().unwrap().len(), 1);
    let last = stated(&hub, STATUS).pop().unwrap();
    assert_eq!(last.body["outcome"], "ready");
    says_word(&last, "owner");
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn the_owners_word_stands_for_no_missing_review() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let mut facts = fleet.facts().await?;
    facts.retain(|m| m.env.kind != "evt.roles.receipt");
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("owner", worded(&fleet)).await?;
    let judged = |hub: &MemoryHub| {
        let last = stated(hub, STATUS).pop();
        last.is_some_and(|m| row(&m, 4).0 == "holds")
    };
    until(&lander, &hub, judged).await;
    let last = stated(&hub, STATUS).pop().unwrap();
    assert_eq!(last.body["outcome"], "not_ready");
    assert_eq!(row(&last, 2).0, "missing");
    says_word(&last, "owner");
    assert!(stated(&hub, LANDED).is_empty());
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn the_owners_ask_ends_at_a_head_that_has_moved() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let s = &fleet.rig.staged;
    let ws = &fleet.rig.primary;
    let files = [("a", "1\n"), ("b", "other\n"), ("tests.toml", TESTS)];
    let next = unit_commit(ws, &[&s.main], "demo", &files).await?;
    ws.run_checked(&["update-ref", "refs/pull/34/head", &next], None, None)
        .await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("owner", worded(&fleet)).await?;
    until(&lander, &hub, ended).await;
    assert_eq!(stated(&hub, REFUSED)[0].body["kind"], "BLOCKED");
    let last = stated(&hub, STATUS).pop().unwrap();
    says_word(&last, "owner");
    // It would be refused too.
    assert!(!row(&last, 8).1.contains("override merge"), "{}", last.body);
    assert!(fleet.gates.lock().unwrap().is_empty());
    assert_eq!(fleet.on(MAIN).await?, s.main);
    running.stop().await?;
    Ok(())
}

/// The hub refuses them. One that is on the hub all the same is refused here.
#[tokio::test]
async fn console_and_slack_cannot_ask() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    for sender in ["console", "slack"] {
        assert!(fleet.ask(sender, worded(&fleet)).await.is_err());
        let mut wire: Value = serde_json::from_str(include_str!(
            "../../../../contracts/lander/req.lander.land.v1.examples/ok/owner-word.json"
        ))?;
        let id = format!("land-{sender}");
        wire["env"]["id"] = json!(id);
        wire["env"]["sender"] = json!(sender);
        wire["env"]["reply"] = json!(format!("_INBOX.{sender}.{id}"));
        wire["env"]["about"] = json!(fleet.landing().about);
        hub.inject("req.lander.land", serde_json::to_vec(&wire)?);
        let answer = |hub: &MemoryHub| {
            let mut all = hub.replies().into_iter();
            all.find_map(|(_, m)| Reply::of(&m.body).filter(|(of, _)| *of == id))
        };
        hub.until(|hub| answer(hub).is_some()).await;
        let (_, reply) = answer(&hub).unwrap();
        assert_eq!(reply.state, Said::Refused, "{reply:?}");
        assert_eq!(reply.reason.as_deref(), Some("unauthorized Land sender"));
    }
    assert_eq!(fleet.asks().await?, json!([]));
    running.stop().await?;
    Ok(())
}

/// An earlier lander took it from the console.
#[tokio::test]
async fn a_queued_ask_of_the_console_lands_after_a_restart() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("owner", worded(&fleet)).await?;
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));
    let own = fleet.hub("lander");
    let mut saved = own.doc_get(KEY).await?.unwrap();
    saved.value["accepted"]["land-34"]["fixed"]["sender"] = json!("console");
    own.doc_update(KEY, saved.value, saved.revision).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, landed).await;
    assert_eq!(stated(&hub, LANDED).len(), 1);
    assert!(stated(&hub, REFUSED).is_empty());
    says_word(&stated(&hub, STATUS).pop().unwrap(), "console");
    running.stop().await?;
    Ok(())
}

/// The head's change in commits with these messages, on a `main` with one
/// more commit if it has a message.
async fn reworded(fleet: &mut Fleet, main: Option<&str>, messages: &[&[u8]]) -> Result<()> {
    let (ws, s) = (fleet.rig.primary.clone(), fleet.rig.staged.clone());
    let write = async |tree: &str, parent: &str, message: &[u8]| {
        let who = "test <test@example.invalid> 0 +0000";
        let head = format!("tree {tree}\nparent {parent}\nauthor {who}\ncommitter {who}\n\n");
        let commit = [head.as_bytes(), message].concat();
        let args = ["hash-object", "-t", "commit", "-w", "--stdin"];
        let id = ws.run_checked(&args, None, Some(&commit)).await?;
        Ok::<_, anyhow::Error>(id.trim().to_owned())
    };
    let mut base = s.main.clone();
    if let Some(message) = main {
        base = write(&ws.tree_of(&base).await?, &base, message.as_bytes()).await?;
    }
    let (tree, mut head) = (ws.tree_of(&s.head).await?, base.clone());
    for message in messages {
        head = write(&tree, &head, message).await?;
    }
    for (name, to) in [(MAIN, &base), (SOURCE, &head), ("refs/pull/34/head", &head)] {
        ws.run_checked(&["update-ref", name, to], None, None)
            .await?;
    }
    let remote = &fleet.rig.remote;
    fleet.rig.staged = remote.stage(34, &base, &head, Time::UNIX_EPOCH).await?;
    Ok(())
}

/// hgl-ai#3446: the forge closes what a commit names once `main` has it. The
/// ask ends, whatever else it lacks, and no gate is asked for.
#[tokio::test]
async fn a_commit_may_close_the_task_and_no_other_issue() -> Result<()> {
    let fixes: &[u8] = b"Fix the parser. Fixes #99";
    for (main, messages, said) in [
        (
            None,
            vec![fixes],
            Some("would close #99, which is not the task: \"Fixes #99\""),
        ),
        (None, vec![fixes, b"Fixes #12"], Some("would close #99")),
        (
            None,
            vec![b"does not close #12"],
            Some("would close #12 by a negated keyword"),
        ),
        (None, vec![b"reopens #12"], Some("would reopen #12")),
        (
            None,
            vec![b"not UTF-8: \xff\n\nFixes #99"],
            Some("would close #99"),
        ),
        (None, vec![b"Fixes #12"], None),
        // What is on `main` already closes nothing any more.
        (Some("Fixes #99"), vec![b"Fixes #12"], None),
    ] {
        let (mut fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        reworded(&mut fleet, main, &messages).await?;
        let s = fleet.rig.staged.clone();
        let first = format!("{}~{}", s.head, messages.len() - 1);
        let named = fleet.rig.primary.resolve_commit(&first).await?;
        fleet.publish(&fleet.facts().await?).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        until(&lander, &hub, |hub| ended(hub) || landed(hub)).await;
        let refused = stated(&hub, REFUSED);
        let Some(said) = said else {
            assert!(refused.is_empty() && landed(&hub));
            running.stop().await?;
            continue;
        };
        let body = &refused[0].body;
        assert_eq!(
            (&body["failure"], &body["kind"]),
            (&json!("blocked"), &json!("BLOCKED"))
        );
        assert_eq!(body["retry"], false);
        let line = body["line"].as_str().unwrap();
        assert!(
            line.contains(&format!("commit {} {said}", &named[..12])),
            "{line}"
        );
        assert_eq!(row(&stated(&hub, STATUS).pop().unwrap(), 1).0, "fails");
        assert!(fleet.gates.lock().unwrap().is_empty());
        assert_eq!(fleet.on(MAIN).await?, s.main);
        running.stop().await?;
    }
    Ok(())
}

/// hgl-ai#3325: v2's hygiene lines. The ask ends before a gate is asked for.
#[tokio::test]
async fn a_generated_file_or_a_local_path_does_not_land() -> Result<()> {
    // In two parts, so that this file passes the check itself.
    let local = concat!("see /ho", "me/someone/x\n");
    for (name, text, said) in [
        (
            "x.pyc",
            "1\n",
            "files that do not belong in Git: units/demo/x.pyc",
        ),
        (
            "notes",
            local,
            "lines with a local path: units/demo/notes:1",
        ),
    ] {
        let (mut fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        let (ws, main) = (fleet.rig.primary.clone(), fleet.rig.staged.main.clone());
        let files = [("a", "1\n"), (name, text), ("tests.toml", TESTS)];
        let head = unit_commit(&ws, &[&main], "demo", &files).await?;
        for to in [SOURCE, "refs/pull/34/head"] {
            ws.run_checked(&["update-ref", to, &head], None, None)
                .await?;
        }
        let remote = &fleet.rig.remote;
        fleet.rig.staged = remote.stage(34, &main, &head, Time::UNIX_EPOCH).await?;
        fleet.publish(&fleet.facts().await?).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        until(&lander, &hub, |hub| ended(hub) || landed(hub)).await;
        let body = &stated(&hub, REFUSED)[0].body;
        assert_eq!(body["failure"], "blocked");
        assert!(body["line"].as_str().unwrap().contains(said), "{body}");
        assert_eq!(row(&stated(&hub, STATUS).pop().unwrap(), 1).0, "fails");
        assert!(fleet.gates.lock().unwrap().is_empty());
        running.stop().await?;
    }
    Ok(())
}

/// hgl-ai#5308: change-sized Git outputs are bounded; past the limit line 1 fails and
/// the ask waits without requesting a gate.
#[tokio::test]
async fn oversize_diff_log_or_path_list_fails_line_one() -> Result<()> {
    let huge_diff = format!("{}\n", "a".repeat(4 << 20));
    let huge_msg = "m".repeat((1 << 20) + 1);
    for (case, why) in [
        (
            "diff",
            "the change's diff exceeds 4194304 bytes, and the lander reads 4194304 at most",
        ),
        (
            "log",
            "the change's commit log exceeds 1048576 bytes, and the lander reads 1048576 at most",
        ),
        (
            "paths",
            "the change's path list exceeds 1048576 bytes, and the lander reads 1048576 at most",
        ),
    ] {
        let (mut fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        let (ws, main) = (fleet.rig.primary.clone(), fleet.rig.staged.main.clone());
        let head = match case {
            "diff" => {
                let big = huge_diff.as_str();
                let files = [("a", "1\n"), ("big", big), ("tests.toml", TESTS)];
                unit_commit(&ws, &[&main], "demo", &files).await?
            }
            "log" => {
                let files = [("a", "1\n"), ("b", "2\n"), ("tests.toml", TESTS)];
                let commit = unit_commit(&ws, &[&main], "demo", &files).await?;
                let tree = ws.tree_of(&commit).await?;
                let who = CommitIdentity {
                    name: "test".into(),
                    email: "test@example.invalid".into(),
                };
                ws.commit_tree(&tree, &[&main], &huge_msg, &who, Time::UNIX_EPOCH)
                    .await?
            }
            "paths" => {
                let empty = ws
                    .run_checked(&["hash-object", "-w", "--stdin"], None, Some(b""))
                    .await?;
                let empty = empty.trim();
                let tests = ws
                    .run_checked(
                        &["hash-object", "-w", "--stdin"],
                        None,
                        Some(TESTS.as_bytes()),
                    )
                    .await?;
                let mut rows = format!("100644 blob {}\ttests.toml\n", tests.trim());
                let pad = "p".repeat(200);
                for n in 0..5000_u32 {
                    rows += &format!("100644 blob {empty}\t{pad}-{n:04}\n");
                }
                let demo = ws
                    .run_checked(&["mktree"], None, Some(rows.as_bytes()))
                    .await?;
                let units = ws
                    .run_checked(
                        &["mktree"],
                        None,
                        Some(format!("040000 tree {}\tdemo\n", demo.trim()).as_bytes()),
                    )
                    .await?;
                let root = ws
                    .run_checked(
                        &["mktree"],
                        None,
                        Some(format!("040000 tree {}\tunits\n", units.trim()).as_bytes()),
                    )
                    .await?;
                let who = CommitIdentity {
                    name: "test".into(),
                    email: "test@example.invalid".into(),
                };
                ws.commit_tree(root.trim(), &[&main], "demo", &who, Time::UNIX_EPOCH)
                    .await?
            }
            _ => unreachable!(),
        };
        for to in [SOURCE, "refs/pull/34/head"] {
            ws.run_checked(&["update-ref", to, &head], None, None)
                .await?;
        }
        let remote = &fleet.rig.remote;
        fleet.rig.staged = remote.stage(34, &main, &head, Time::UNIX_EPOCH).await?;
        fleet.publish(&fleet.facts().await?).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        until(&lander, &hub, |hub| {
            landed(hub)
                || ended(hub)
                || stated(hub, STATUS)
                    .last()
                    .is_some_and(|m| row(m, 1) == ("fails", why))
        })
        .await;
        assert!(!landed(&hub) && !ended(&hub), "{case}");
        assert!(fleet.gates.lock().unwrap().is_empty(), "{case}");
        assert_eq!(fleet.on(MAIN).await?, main, "{case}");
        running.stop().await?;
    }
    Ok(())
}

/// hgl-ai#5308: a large nested `units/` tree without many top-level units does not
/// trip the inventory limit when checking for `unit.toml`.
#[tokio::test]
async fn large_nested_units_directory_does_not_trip_inventory_limit() -> Result<()> {
    let ws = GitWorkspace::new().await?;
    let empty = ws
        .run_checked(&["hash-object", "-w", "--stdin"], None, Some(b""))
        .await?;
    let empty = empty.trim();
    let mut rows = String::new();
    let pad = "p".repeat(200);
    for n in 0..5000_u32 {
        rows += &format!("100644 blob {empty}\t{pad}-{n:04}\n");
    }
    let misc = ws
        .run_checked(&["mktree"], None, Some(rows.as_bytes()))
        .await?;
    let units = ws
        .run_checked(
            &["mktree"],
            None,
            Some(format!("040000 tree {}\tmisc\n", misc.trim()).as_bytes()),
        )
        .await?;
    let root = ws
        .run_checked(
            &["mktree"],
            None,
            Some(format!("040000 tree {}\tunits\n", units.trim()).as_bytes()),
        )
        .await?;
    let who = CommitIdentity {
        name: "test".into(),
        email: "test@example.invalid".into(),
    };
    let commit = ws
        .commit_tree(root.trim(), &[], "nested", &who, Time::UNIX_EPOCH)
        .await?;
    assert_eq!(ws.first_unit(&commit).await?, None);

    // Adding a real unit.toml is still discovered cleanly.
    let demo = ws
        .run_checked(
            &["mktree"],
            None,
            Some(format!("100644 blob {empty}\tunit.toml\n").as_bytes()),
        )
        .await?;
    let both = format!(
        "040000 tree {}\tdemo\n040000 tree {}\tmisc\n",
        demo.trim(),
        misc.trim()
    );
    let units = ws
        .run_checked(&["mktree"], None, Some(both.as_bytes()))
        .await?;
    let root = ws
        .run_checked(
            &["mktree"],
            None,
            Some(format!("040000 tree {}\tunits\n", units.trim()).as_bytes()),
        )
        .await?;
    let commit = ws
        .commit_tree(root.trim(), &[&commit], "unit", &who, Time::UNIX_EPOCH)
        .await?;
    assert_eq!(
        ws.first_unit(&commit).await?.as_deref(),
        Some("units/demo/unit.toml")
    );

    // A gitlink named unit.toml whose target commit is absent locally is still detected.
    let absent = "1".repeat(40);
    let sub = ws
        .run_checked(
            &["mktree"],
            None,
            Some(format!("160000 commit {absent}\tunit.toml\n").as_bytes()),
        )
        .await?;
    let units = ws
        .run_checked(
            &["mktree"],
            None,
            Some(format!("040000 tree {}\tsub\n", sub.trim()).as_bytes()),
        )
        .await?;
    let root = ws
        .run_checked(
            &["mktree"],
            None,
            Some(format!("040000 tree {}\tunits\n", units.trim()).as_bytes()),
        )
        .await?;
    let commit = ws
        .commit_tree(root.trim(), &[&commit], "sub", &who, Time::UNIX_EPOCH)
        .await?;
    assert_eq!(
        ws.first_unit(&commit).await?.as_deref(),
        Some("units/sub/unit.toml")
    );
    Ok(())
}

/// The event arrives after the attempt is saved, before the forge accepts.
async fn during_dispatch(concerns: bool) -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let mut late = facts.last().unwrap().clone();
    assert_eq!(late.env.kind, "evt.forge.review");
    late.env.id = "late".into();
    late.body["blocking"] = json!(1);
    late.body["unresolved"] = json!(1);
    if !concerns {
        let about = late.env.about.as_mut().unwrap();
        (about.pr, about.issue) = (Some(99), Some(98));
    }
    let act = async {
        hub.until(saved).await;
        fleet.publish(&[late]).await
    };
    let kind = if concerns { REFUSED } else { LANDED };
    tokio::select! {
        biased;
        ended = async {
            act.await?;
            hub.until(|hub| !stated(hub, kind).is_empty()).await;
            Ok::<_, anyhow::Error>(())
        } => ended?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    let s = &fleet.rig.staged;
    if concerns {
        let refused = stated(&hub, REFUSED);
        assert_eq!(refused[0].body["failure"], "unresolved");
        assert_eq!(fleet.on(MAIN).await?, s.main);
        assert!(stated(&hub, LANDED).is_empty());
        // It never pushed, so there is nothing to count.
        assert!(attempt::counted(&hub).is_empty());
    } else {
        assert_ne!(fleet.on(MAIN).await?, s.main);
        // At the first attempt.
        let missed = |w: &Value| w["attempt"]["state"] == "Missed";
        assert!(!hub.writes().iter().any(|w| missed(&w.value)));
        assert_eq!(
            hub.sent_calls().iter().filter(|(k, _)| k == LANDED).count(),
            1
        );
    }
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_late_finding_stops_the_push_and_other_work_does_not() -> Result<()> {
    during_dispatch(true).await?;
    during_dispatch(false).await
}

#[tokio::test]
async fn only_a_named_overrider_drops_an_ask_or_merges() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let head = &fleet.rig.staged.head;
    let request = |way: &str, id: &str| {
        let mut item = json!({"repo":"demo","pr":34,"head":head});
        if way == "drop" {
            item["at"] = json!(1);
            item["id"] = json!("land-34");
        }
        let body = json!({"way":way,"item":item,"reason":"stuck"});
        Draft::new("req.lander.override", body).id(id)
    };
    let landing = fleet.dir.path().join("landing.toml");
    let text = std::fs::read_to_string(&landing)?;
    std::fs::write(&landing, text.replace("['operator']", "[]"))?;
    for (way, id) in [("drop", "drop-1"), ("merge", "merge-1")] {
        let denied = fleet.ask("operator", request(way, id)).await?;
        assert_eq!(denied.state, Said::Refused);
        assert!(denied.reason.unwrap().contains("do not name this sender"));
    }
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    assert_eq!(fleet.asks().await?.as_array().unwrap().len(), 1);
    std::fs::write(&landing, text)?;
    let dropped = fleet.ask("operator", request("drop", "drop-2")).await?;
    assert_eq!(dropped.state, Said::Done, "{dropped:?}");
    assert_eq!(fleet.asks().await?, json!([]));
    drop(lander);
    assert!(stated(&hub, REFUSED).is_empty());
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_forge_without_a_receiver_gets_no_gate_no_mark_and_no_push() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    std::fs::remove_file(fleet.rig.primary.path().join("hooks/pre-receive"))?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let judged = |hub: &MemoryHub| {
        stated(hub, STATUS)
            .last()
            .is_some_and(|m| row(m, 2).0 == "holds")
    };
    until(&lander, &hub, judged).await;
    let last = stated(&hub, STATUS).pop().unwrap();
    assert_eq!(
        row(&last, 6),
        ("missing", "the forge has no receiver that checks a landing")
    );
    for item in [1, 2, 3, 4, 7, 8, 9] {
        assert_eq!(row(&last, item).0, "holds", "{}", last.body);
    }
    assert!(fleet.gates.lock().unwrap().is_empty());
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    assert_eq!(fleet.on(MARK).await?, fleet.rig.mark);
    assert_eq!(fleet.asks().await?.as_array().unwrap().len(), 1);
    running.stop().await?;
    Ok(())
}

/// The gate has passed and the forge refuses each new mark (#3406).
#[tokio::test]
async fn a_ready_ask_without_a_fence_waits_and_the_trouble_stays() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let no_fence = fleet.rig.primary.path().join("hooks/no-fence");
    std::fs::write(&no_fence, "")?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let unfenced = |hub: &MemoryHub| {
        let said = stated(hub, STATUS);
        let line = |m: &&Message| row(m, 1).1.contains("no unused mark");
        said.iter().filter(line).count()
    };
    let act = async {
        // News of the gate ends the waits before the ask is ready.
        while unfenced(&hub) == 0 {
            idle.notified().await;
        }
        for _ in 0..3 {
            let said = health(&fleet).await?;
            assert!(said.contains("demo: no new mark on the forge: "), "{said}");
            fleet.clock.advance(seconds(RETRY));
            idle.notified().await;
        }
        let last = stated(&hub, STATUS).pop().unwrap();
        assert_eq!(last.body["outcome"], "not_ready", "{}", last.body);
        assert_eq!(row(&last, 5).0, "holds", "{}", last.body);
        assert_eq!(unfenced(&hub), 1);
        assert_eq!(fleet.on(MARK).await?, fleet.rig.mark);
        assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
        // It lands by itself once the forge takes a mark.
        std::fs::remove_file(&no_fence)?;
        loop {
            fleet.clock.advance(seconds(RETRY));
            tokio::select! {
                biased;
                () = hub.until(landed) => return Ok::<_, anyhow::Error>(()),
                () = idle.notified() => {}
            }
        }
    };
    tokio::select! {
        biased;
        done = act => done?,
        () = hub.until(|hub| stated(hub, STATUS).len() > 20) => panic!("a busy loop"),
        ended = lander.work() => panic!("{ended:?}"),
    }
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn an_ask_that_names_no_task_or_an_unserved_repository_is_refused() -> Result<()> {
    let (fleet, _) = Fleet::on_memory(Work::Pass).await?;
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    let (_, mut running) = fleet.start(fleet.site()).await?;
    running.wait(|s| s.handled.len() >= facts.len()).await;
    let mut unnamed = fleet.landing().id("unnamed");
    unnamed.about.as_mut().unwrap().issue = None;
    let mut unserved = fleet.landing().id("unserved");
    unserved.about.as_mut().unwrap().repo = Some("elsewhere".into());
    let mut headless = fleet.landing().id("headless");
    headless.about.as_mut().unwrap().head = None;
    for (request, why) in [
        (unnamed, "about.issue: 12"),
        (unserved, "no landing settings"),
        (headless, "no full head"),
    ] {
        let reply = fleet.ask("coordinator", request).await?;
        assert_eq!(reply.state, Said::Refused);
        assert!(reply.reason.as_ref().unwrap().contains(why), "{reply:?}");
        assert_eq!(reply.value, None, "{reply:?}");
    }
    assert_eq!(fleet.asks().await?, json!([]));
    // The intake time of the ask, not a clock reading of the lander.
    fleet.ask("coordinator", fleet.landing()).await?;
    let asked = fleet.asks().await?[0]["asked_at"].clone();
    assert_eq!(asked, utc_stamp(fleet.clock.now()));
    running.stop().await?;
    Ok(())
}

/// The refusal says that the ask can be taken later.
fn not_now(reply: &Reply, why: &str) {
    assert_eq!(reply.state, Said::Refused, "{reply:?}");
    assert_eq!(reply.value, Some(json!({"again":true})), "{reply:?}");
    assert!(reply.reason.as_ref().unwrap().contains(why), "{reply:?}");
}

/// hgl-ai#3407: the coordinator would take a plain refusal as the end of the task.
#[tokio::test]
async fn a_fault_of_the_lander_is_no_refusal_of_the_change() -> Result<()> {
    // The lease cannot be taken. Or the ask is not saved, that lease is let go
    // and the next one cannot be taken.
    for cuts in [&[0][..], &[1, 1]] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        let (_, running) = fleet.start(fleet.site()).await?;
        for after in cuts {
            hub.cut(KEY, *after);
        }
        not_now(&fleet.ask("coordinator", fleet.landing()).await?, "hub");
        assert_eq!(fleet.asks().await?, json!([]));
        // The hub keeps the answer to an id, so the next ask has its own.
        fleet.clock.advance(seconds(600));
        let next = fleet.landing().id("land-34-2");
        let taken = fleet.ask("coordinator", next).await?;
        assert_eq!(taken.state, Said::Accepted, "{cuts:?} {taken:?}");
        assert_eq!(fleet.asks().await?[0]["request"], "land-34-2");
        running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn unusable_landing_settings_are_no_refusal_of_the_change() -> Result<()> {
    let (fleet, _) = Fleet::on_memory(Work::Pass).await?;
    let (_, running) = fleet.start(fleet.site()).await?;
    let file = fleet.dir.path().join("landing.toml");
    let good = std::fs::read_to_string(&file)?;
    std::fs::write(&file, "[landing")?;
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    not_now(&reply, "invalid landing TOML");
    std::fs::write(&file, good)?;
    let next = fleet.landing().id("land-34-2");
    let taken = fleet.ask("coordinator", next).await?;
    assert_eq!(taken.state, Said::Accepted, "{taken:?}");
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn an_ask_during_a_push_is_to_be_asked_again() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, saved).await;
    let mut other = fleet.landing_of("land-35", 35, &fleet.rig.staged.head);
    other.about.as_mut().unwrap().issue = Some(13);
    let reply = fleet.ask("coordinator", other).await?;
    not_now(&reply, "settle the pending push first");
    assert_eq!(fleet.asks().await?.as_array().unwrap().len(), 1);
    running.stop().await?;
    Ok(())
}

/// The thread snapshot of the facts, with this many threads blocking.
fn threads(facts: &[Message], id: &str, blocking: u64) -> Message {
    let mut m = facts.last().unwrap().clone();
    assert_eq!(m.env.kind, "evt.forge.review");
    m.env.id = id.into();
    m.body["blocking"] = json!(blocking);
    m.body["unresolved"] = json!(blocking);
    m
}

/// Each write of a refusal fails in turn. Its reason is cleared as soon as it
/// is decided. `false`: no write failed.
async fn refused_despite(point: &str, after: usize) -> Result<bool> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    let mut facts = fleet.facts().await?;
    let clear = threads(&facts, "clear", 0);
    *facts.last_mut().unwrap() = threads(&facts, "blocked", 2);
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    hub.cut(point, after);
    let decided = |h: &MemoryHub| h.writes().iter().any(|w| w.value["refusal"].is_object());
    let (mut cleared, mut failed) = (false, false);
    let act = async {
        loop {
            tokio::select! {
                biased;
                () = hub.until(decided), if !cleared => {
                    cleared = true;
                    fleet.publish(std::slice::from_ref(&clear)).await?;
                }
                () = hub.until(ended) => return Ok::<_, anyhow::Error>(()),
                () = idle.notified() => {
                    failed = true;
                    fleet.clock.advance(seconds(RETRY));
                }
            }
        }
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    let refused = stated(&hub, REFUSED);
    assert_eq!(refused.len(), 1, "{point} {after}");
    assert_eq!(refused[0].body["failure"], "unresolved");
    assert!(stated(&hub, LANDED).is_empty());
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    running.stop().await?;
    Ok(failed)
}

#[tokio::test]
async fn a_refusal_once_decided_stands_whatever_fails_or_changes_after_it() -> Result<()> {
    for (point, least) in [(REFUSED, 1), (KEY, 3), (QUEUE, 2)] {
        let mut after = 0;
        while refused_despite(point, after).await? {
            after += 1;
        }
        assert!(after >= least, "{point} {after}");
    }
    Ok(())
}

#[tokio::test]
async fn an_unrelated_message_under_the_refusal_id_is_not_the_refusal() -> Result<()> {
    let id = hgl_ai_lander::standing::refused_id("land-34");
    for event in [false, true] {
        let (fleet, hub, idle) = Fleet::watched(Work::BuildFails).await?;
        let facts = fleet.facts().await?;
        fleet.publish(&facts).await?;
        if event {
            fleet.publish(&[threads(&facts, &id, 0)]).await?;
        } else {
            let seat = hgl_ai_kit::Seat::from_key("worker.impl.demo.12").unwrap();
            let note = Draft::new("note.note", json!({"text":"hello"})).id(&id);
            fleet.hub("coordinator").send_note_to(&seat, note).await?;
        }
        let (lander, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        tokio::select! {
            biased;
            () = hub.until(ended) => assert!(!event),
            () = idle.notified() => assert!(event),
            ended = lander.work() => panic!("{ended:?}"),
        }
        // Without its own event the entry stays, and cannot land.
        assert_eq!(stated(&hub, REFUSED).len(), usize::from(!event));
        assert_eq!(
            fleet.asks().await?.as_array().unwrap().len(),
            usize::from(event)
        );
        running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_drop_is_answered_by_what_the_journal_kept() -> Result<()> {
    for point in [QUEUE, KEY] {
        let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
        let (_, mut running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        hub.cut(point, 0);
        let item = json!({"repo":"demo","pr":34,"head":fleet.rig.staged.head,
            "at":1,"id":"land-34"});
        let body = json!({"way":"drop","item":item,"reason":"stuck"});
        let request = Draft::new("req.lander.override", body).id("drop-1");
        let (dropped, shown) = tokio::join!(fleet.ask("operator", request), async {
            running.wait(|s| s.deferred.len() == 1).await;
            // Answered after the drop was put off.
            let shown = health(&fleet).await;
            fleet.clock.advance(seconds(30));
            shown
        });
        shown?;
        assert_eq!(dropped?.state, Said::Done, "{point}");
        assert_eq!(fleet.asks().await?, json!([]));
        running.stop().await?;
    }
    Ok(())
}

/// Another instance holds the lease: the drop is put off, not refused, and
/// other requests are answered meanwhile.
#[tokio::test]
async fn a_drop_that_waits_for_the_lease_holds_up_no_other_request() -> Result<()> {
    let (fleet, _) = Fleet::on_memory(Work::Silent).await?;
    let (_lander, mut running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    fleet.clock.advance(seconds(600));
    let hub = fleet.hub("lander");
    let other = hgl_ai_kit::lock_acquire(hub, KEY, "other", seconds(200)).await?;
    let item = json!({"repo":"demo","pr":34,"head":fleet.rig.staged.head,"at":1,"id":"land-34"});
    let body = json!({"way":"drop","item":item,"reason":"stuck"});
    let request = Draft::new("req.lander.override", body).id("drop-1");
    let act = async {
        for tries in 1..=2 {
            running.wait(|s| s.deferred.len() == tries).await;
            health(&fleet).await?;
            if tries == 1 {
                fleet.clock.advance(seconds(30));
            }
        }
        assert_eq!(fleet.asks().await?.as_array().unwrap().len(), 1);
        assert!(other.release().await?);
        fleet.clock.advance(seconds(30));
        Ok::<_, anyhow::Error>(())
    };
    let (dropped, done) = tokio::join!(fleet.ask("operator", request), act);
    done?;
    assert_eq!(dropped?.state, Said::Done);
    assert_eq!(fleet.asks().await?, json!([]));
    running.stop().await?;
    Ok(())
}

/// Drop the one entry that this request made.
async fn dropped(fleet: &Fleet, request: &str, id: &str) -> Result<()> {
    dropped_at(fleet, &fleet.rig.staged.head, request, id).await
}

async fn dropped_at(fleet: &Fleet, head: &str, request: &str, id: &str) -> Result<()> {
    let item = json!({"repo":"demo","pr":34,"head":head,"at":1,"id":request});
    let body = json!({"way":"drop","item":item,"reason":"stuck"});
    let drop = Draft::new("req.lander.override", body).id(id);
    let reply = fleet.ask("operator", drop).await?;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    assert_eq!(fleet.asks().await?, json!([]));
    Ok(())
}

#[tokio::test]
async fn a_late_gate_completion_leaves_a_dropped_ask_retired() -> Result<()> {
    use futures::FutureExt;

    let clock = ScriptedClock::at_epoch();
    let idle = Arc::new(Idle::default());
    // Watch the repository loop's lease refresh wait at the end of a clean round.
    let hub = memory(Watched(clock.clone(), seconds(41), idle.clone()));
    hub.unit("builder", "builder", true);
    let of = hub.clone();
    let connect: Connect = Box::new(move |who| Arc::new(of.connect(who)));
    let fleet = Fleet::new(connect, clock, Work::Slow("demo")).await?;
    fleet.figures("lease_seconds=123\nlease_refreshes=3")?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, |hub| {
        hub.writes()
            .iter()
            .any(|w| w.name.starts_with("doc.builder.build.") && w.value["status"] == "queued")
    })
    .await;
    let request = fleet.gates.lock().unwrap()[0].clone();
    let id = request.body["id"].as_str().unwrap();
    let key = format!("doc.builder.build.{id}");
    let original = fleet.hub("builder");
    let replacement = fleet.hub("builder.build-b");
    let queued = original.doc_get(&key).await?.unwrap();
    let mut row = queued.value;
    row["host"] = json!("build-a");
    let revision = original
        .doc_update(&key, row.clone(), queued.revision)
        .await?;
    row["host"] = json!("build-b");
    row["moved"] = json!([{"from":"build-a","at":utc_stamp(fleet.clock.now())}]);
    replacement.doc_update(&key, row, revision).await?;
    dropped(&fleet, "land-34", "drop-1").await?;

    let requests = || {
        hub.sent_calls()
            .iter()
            .filter(|(subject, _)| subject.starts_with("req.builder.run"))
            .count()
    };
    let count = requests();
    assert_eq!(count, 1);
    let tester = fleet.hub("tester");
    answer_gate(
        &*replacement,
        &*tester,
        Work::Pass,
        &request,
        id,
        &fleet.rig.staged.tree,
    )
    .await?;
    let completed = stated(&hub, "evt.builder.built").pop().unwrap();
    assert_eq!(completed.env.sender, "builder.build-b");
    assert_eq!(completed.body["id"], id);
    assert_eq!(completed.body["host"], "build-b");
    let finished = replacement.doc_get(&key).await?.unwrap().value;
    assert_eq!(finished["moved"][0]["from"], "build-a");
    assert_eq!(finished["asked"]["request"], request.to_json());
    let through = stated(&hub, "evt.tester.verdict").last().unwrap().place.seq;
    hub.until(|hub| {
        hub.writes().iter().any(|w| {
            w.name == EVIDENCE
                && w.value["through"]
                    .as_u64()
                    .is_some_and(|seq| seq >= through)
        })
    })
    .await;
    // Discard any wait reported before the completion was read.
    let _ = idle.notified().now_or_never();
    tokio::select! {
        biased;
        ended = lander.work() => panic!("{ended:?}"),
        () = idle.notified() => {}
    }
    assert_eq!(fleet.asks().await?, json!([]));
    assert_eq!(requests(), count);
    assert!(stated(&hub, LANDED).is_empty());
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    running.stop().await?;
    Ok(())
}

/// #3384: a request that was on its way when the operator dropped the head.
#[tokio::test]
async fn a_dropped_head_comes_back_only_by_a_person_or_a_new_push() -> Result<()> {
    let (fleet, _) = Fleet::on_memory(Work::Silent).await?;
    let ask = async |who: &str, id: &str| fleet.ask(who, fleet.landing().id(id)).await;
    let refused = |reply: Reply| {
        assert_eq!(reply.state, Said::Refused, "{reply:?}");
        let why = reply.reason.unwrap();
        assert!(why.contains("an operator dropped this head"), "{why}");
    };
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    ask("owner", "owner-1").await?;
    dropped(&fleet, "owner-1", "drop-1").await?;
    refused(ask("coordinator", "late-1").await?);
    running.stop().await?;
    drop(lander);
    // The next run reads what the first one saved.
    fleet.clock.advance(seconds(3600));
    let (_lander, running) = fleet.start(fleet.site()).await?;
    refused(ask("coordinator", "late-2").await?);
    // A person's word admits it, and theirs alone.
    assert_eq!(ask("owner", "owner-2").await?.state, Said::Accepted);
    refused(ask("coordinator", "late-3").await?);
    assert_eq!(fleet.asks().await?[0]["request"], "owner-2");
    assert_eq!(fleet.asks().await?[0]["revision"], 1);
    dropped(&fleet, "owner-2", "drop-2").await?;
    // The branch leaves the head and comes back.
    let forge = fleet.hub("forge");
    let push = async |n: u64, head: &str| {
        let about = About {
            head: Some(head.into()),
            ..fleet.landing().about.unwrap()
        };
        let body = json!({"kind":"pull-request-synchronized","push":n});
        let event = Draft::new("evt.forge.pr", body).id(format!("push-{n}"));
        forge.publish(event.about(about)).await
    };
    push(1001, &fleet.rig.staged.main).await?;
    refused(ask("coordinator", "late-4").await?);
    push(1002, &fleet.rig.staged.head).await?;
    let reply = ask("coordinator", "land-again").await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    assert_eq!(fleet.asks().await?[0]["request"], "land-again");
    running.stop().await?;
    Ok(())
}

/// #3468: the second drop is of a head that the branch has left before.
#[tokio::test]
async fn a_drop_of_a_stale_head_keeps_the_drop_of_the_live_one() -> Result<()> {
    let (fleet, _) = Fleet::on_memory(Work::Silent).await?;
    let (live, stale) = (&fleet.rig.staged.head, &fleet.rig.staged.main);
    let ask = async |who: &str, head: &str, id: &str| {
        let about = About {
            head: Some(head.into()),
            ..fleet.landing().about.unwrap()
        };
        fleet.ask(who, fleet.landing().id(id).about(about)).await
    };
    let refused = |reply: Reply| {
        assert_eq!(reply.state, Said::Refused, "{reply:?}");
        let why = reply.reason.unwrap();
        assert!(why.contains("an operator dropped this head"), "{why}");
    };
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let reply = ask("coordinator", live, "live-1").await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    dropped_at(&fleet, live, "live-1", "drop-1").await?;
    let reply = ask("coordinator", stale, "stale-1").await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    dropped_at(&fleet, stale, "stale-1", "drop-2").await?;
    refused(ask("coordinator", live, "live-2").await?);
    refused(ask("coordinator", stale, "stale-2").await?);
    running.stop().await?;
    drop(lander);
    // Both drops are saved.
    fleet.clock.advance(seconds(3600));
    let (_lander, running) = fleet.start(fleet.site()).await?;
    refused(ask("coordinator", live, "live-3").await?);
    refused(ask("coordinator", stale, "stale-3").await?);
    let reply = ask("owner", live, "live-4").await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_drop_for_another_task_refuses_no_ask_for_the_right_one() -> Result<()> {
    let (fleet, _) = Fleet::on_memory(Work::Silent).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let mut wrong = fleet.landing().id("wrong");
    wrong.about.as_mut().unwrap().issue = Some(13);
    fleet.ask("owner", wrong).await?;
    dropped(&fleet, "wrong", "drop-1").await?;
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn an_ask_for_the_wrong_task_ends_and_the_right_one_lands() -> Result<()> {
    for working in [false, true] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        let (lander, mut running) = fleet.start(fleet.site()).await?;
        // Forge has not named the task yet.
        let mut wrong = fleet.landing().id("wrong");
        wrong.about.as_mut().unwrap().issue = Some(13);
        let reply = fleet.ask("coordinator", wrong).await?;
        assert_eq!(reply.state, Said::Accepted);
        let facts = fleet.facts().await?;
        fleet.publish(&facts).await?;
        running.wait(|s| s.handled.len() > facts.len()).await;
        let mut known = fleet.landing().id("known-wrong");
        known.about.as_mut().unwrap().issue = Some(13);
        let reply = fleet.ask("coordinator", known).await?;
        assert!(reply.reason.unwrap().contains("about.issue: 12"));
        if working {
            until(&lander, &hub, ended).await;
        }
        let reply = fleet.ask("coordinator", fleet.landing()).await?;
        assert_eq!(reply.state, Said::Accepted, "{reply:?}");
        until(&lander, &hub, landed).await;
        let refused = stated(&hub, REFUSED);
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].body["request"], "wrong");
        assert_eq!(
            stated(&hub, LANDED)[0].env.about.as_ref().unwrap().issue,
            Some(12)
        );
        running.stop().await?;
    }
    Ok(())
}

/// The lander's copy has the task that Forge named first. The one it names now
/// is on EVT alone, as the copy cannot be saved.
#[tokio::test]
async fn an_ask_is_not_refused_for_a_task_that_the_copy_alone_has() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let facts = fleet.facts().await?;
    let named = facts.iter().find(|m| m.env.kind == "evt.forge.pr");
    let mut early = named.unwrap().clone();
    early.env.id = "early".into();
    early.env.about.as_mut().unwrap().issue = Some(13);
    fleet.publish(&[early]).await?;
    let (_lander, mut running) = fleet.start(fleet.site()).await?;
    running
        .wait(|s| s.handled.iter().any(|(_, id, _)| id == "early"))
        .await;
    for _ in 0..20 {
        hub.cut("doc.lander.evidence", 0);
    }
    fleet.publish(&facts).await?;
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    let mut wrong = fleet.landing().id("wrong");
    wrong.about.as_mut().unwrap().issue = Some(13);
    let reply = fleet.ask("coordinator", wrong).await?;
    assert_eq!(reply.state, Said::Refused, "{reply:?}");
    assert!(stated(&hub, REFUSED).is_empty());
    running.stop().await?;
    Ok(())
}

/// The wrong ask was taken before Forge named a task. That is on EVT by now,
/// and not in the copy.
#[tokio::test]
async fn the_right_ask_is_taken_though_the_copy_has_no_task_yet() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let mut wrong = fleet.landing().id("wrong");
    wrong.about.as_mut().unwrap().issue = Some(13);
    let reply = fleet.ask("coordinator", wrong).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    for _ in 0..20 {
        hub.cut("doc.lander.evidence", 0);
    }
    fleet.publish(&fleet.facts().await?).await?;
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    let refused = stated(&hub, REFUSED);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].body["request"], "wrong");
    assert_eq!(fleet.asks().await?[0]["request"], "land-34");
    running.stop().await?;
    Ok(())
}

/// The lander stops with the ask saved and not answered. The next one gets the
/// ask again and cannot take the lease.
#[tokio::test]
async fn a_saved_ask_that_comes_again_is_not_refused() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let act = async {
        loop {
            let written = hub.gate(&format!("wrote:{KEY}"));
            written.reached().await;
            let last = hub.writes().into_iter().rfind(|w| w.name == KEY);
            if last.is_some_and(|w| w.value["asks"][0]["request"] == "land-34") {
                break;
            }
            written.open();
        }
        assert!(running.stop_unless(async {}).await.is_none());
        // The lease ends, and the asker still waits.
        fleet.clock.advance(seconds(200));
        hub.cut(KEY, 0);
        let next = fleet.start(fleet.site()).await?;
        let all = hub.stored();
        let mut asks = all.iter().filter_map(|s| s.decode().ok());
        let ask = asks.find(|m| m.env.id == "land-34").unwrap();
        hub.redeliver(&ask.place);
        Ok::<_, anyhow::Error>(next)
    };
    let (reply, next) = tokio::join!(fleet.ask("coordinator", fleet.landing()), act);
    let (_lander, running) = next?;
    let reply = reply?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    assert_eq!(reply.value.unwrap()["request"], "land-34");
    running.stop().await?;
    Ok(())
}

/// The drop is saved and not answered. By the time the next lander gets it, its
/// sender may not override any more.
#[tokio::test]
async fn a_saved_drop_is_answered_after_a_restart_whatever_the_settings_say() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (_lander, mut running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    // The journal is written, and its public view fails.
    hub.cut(QUEUE, 0);
    let item = json!({"repo":"demo","pr":34,"head":fleet.rig.staged.head,"at":1,"id":"land-34"});
    let body = json!({"way":"drop","item":item,"reason":"stuck"});
    let request = Draft::new("req.lander.override", body).id("drop-1");
    let act = async {
        running.wait(|s| s.deferred.len() == 1).await;
        running.stop().await?;
        let landing = fleet.dir.path().join("landing.toml");
        let text = std::fs::read_to_string(&landing)?;
        std::fs::write(&landing, text.replace("['operator']", "[]"))?;
        let next = fleet.start(fleet.site()).await?;
        fleet.clock.advance(seconds(30));
        Ok::<_, anyhow::Error>(next)
    };
    let (reply, next) = tokio::join!(fleet.ask("operator", request), act);
    let (_lander, running) = next?;
    let reply = reply?;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    running.stop().await?;
    Ok(())
}

/// A push is not settled and the refusal of another ask is saved. While the
/// push cannot be settled, no gate is asked for and that refusal is not stated.
#[tokio::test]
async fn a_push_that_cannot_be_settled_stops_the_look_beside_a_saved_refusal() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let s = &fleet.rig.staged;
    let ws = &fleet.rig.primary;
    let files = [("a", "3\n"), ("tests.toml", TESTS)];
    let other = unit_commit(ws, &[&s.main], "demo", &files).await?;
    ws.run_checked(&["update-ref", "refs/pull/35/head", &other], None, None)
        .await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let first = fleet.landing_of("land-35", 35, &other);
    fleet.ask("coordinator", first).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, saved).await;
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));
    // As the lander saves it before it states it.
    let own = fleet.hub("lander");
    let doc = own.doc_get(KEY).await?.unwrap();
    let mut value = doc.value;
    assert_eq!(value["attempt"]["state"], "Dispatched");
    let asks = value["asks"].as_array().unwrap();
    let ask = asks.iter().find(|a| a["pr"] == 35).unwrap().clone();
    value["refusal"] = json!({"ask":ask,"body":{"failure":"blocked","kind":"BLOCKED",
        "line":"demo#35: stopped BLOCKED","retry":false,"request":"land-35"}});
    own.doc_update(KEY, value, doc.revision).await?;
    // Without its receiver the forge cannot say who it is.
    let hook = ws.path().join("hooks/pre-receive");
    let off = ws.path().join("hooks/pre-receive.off");
    std::fs::rename(&hook, &off)?;
    let gates = stated(&hub, GATE).len();
    let _ = futures::FutureExt::now_or_never(idle.notified());
    let (lander, running) = fleet.start(fleet.site()).await?;
    let act = async {
        for _ in 0..2 {
            idle.notified().await;
            assert_eq!(stated(&hub, GATE).len(), gates);
            assert!(stated(&hub, REFUSED).is_empty());
            fleet.clock.advance(seconds(RETRY));
        }
        std::fs::rename(&off, &hook)?;
        loop {
            tokio::select! {
                biased;
                () = hub.until(|hub| !stated(hub, REFUSED).is_empty()) => {
                    return Ok::<_, anyhow::Error>(());
                }
                () = idle.notified() => fleet.clock.advance(seconds(RETRY)),
            }
        }
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(stated(&hub, REFUSED)[0].body["request"], "land-35");
    running.stop().await?;
    Ok(())
}

/// The first platform of the first ask is being built. The build of its second
/// says another platform, so that gate cannot be planned.
#[tokio::test]
async fn a_later_platform_that_cannot_be_planned_leaves_the_turn_to_the_next() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::LinuxAsX86).await?;
    let units = "[github.gate.demo.units.demo]\nverdicts=['macos-arm64','linux-arm64']\n";
    Fleet::rows(fleet.dir.path(), units)?;
    // The turn of one alone.
    fleet.figures("gates_ahead=1")?;
    let s = &fleet.rig.staged;
    let ws = &fleet.rig.primary;
    let files = [("a", "3\n"), ("tests.toml", TESTS)];
    let other = unit_commit(ws, &[&s.main], "demo", &files).await?;
    ws.run_checked(&["update-ref", "refs/pull/35/head", &other], None, None)
        .await?;
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    fleet.publish(&for_35(&facts, &s.head, &other)).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let mut first = fleet.landing_of("land-35", 35, &other);
    first.about.as_mut().unwrap().issue = Some(13);
    fleet.ask("coordinator", first).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let gated = |hub: &MemoryHub, pr: u64| {
        let all = stated(hub, GATE);
        all.iter().any(|m| m.body["issue"] == pr)
    };
    until(&lander, &hub, |hub| gated(hub, 34)).await;
    assert!(gated(&hub, 35));
    let told = stated(&hub, STATUS);
    let unplanned = |m: &Message| row(m, 5).1.contains("a gate built on another platform");
    assert!(told.iter().any(|m| m.body["pr"] == 35 && unplanned(m)));
    running.stop().await?;
    Ok(())
}

/// The facts of PR 34 and task 12, as those of PR 35 and task 13.
fn for_35(facts: &[Message], from: &str, head: &str) -> Vec<Message> {
    for_other(facts, from, head, 1)
}

/// The same, as those of the pull request and the task this many after them.
fn for_other(facts: &[Message], from: &str, head: &str, n: u64) -> Vec<Message> {
    let (pr, task) = (34 + n, 12 + n);
    let one = |m: &Message| {
        let mut v = m.to_json();
        v["env"]["id"] = json!(format!("{}-other-{n}", m.env.id));
        let text = v.to_string().replace(from, head);
        let text = text
            .replace("\"pr\":34", &format!("\"pr\":{pr}"))
            .replace("\"issue\":12", &format!("\"issue\":{task}"));
        let text = text.replace("\"number\":12", &format!("\"number\":{task}"));
        let text = text
            .replace("\"request\":20", &format!("\"request\":{}", 20 + n))
            .replace("-demo-12", &format!("-demo-{task}"));
        Message::decode(text.as_bytes(), m.place.clone()).unwrap()
    };
    facts.iter().map(one).collect()
}

#[tokio::test]
async fn an_ask_whose_gate_cannot_be_planned_leaves_the_turn_to_the_next() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let s = &fleet.rig.staged;
    let ws = &fleet.rig.primary;
    let bare = unit_commit(ws, &[&s.main], "demo", &[("a", "1\n")]).await?;
    ws.run_checked(&["update-ref", "refs/pull/35/head", &bare], None, None)
        .await?;
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    fleet.publish(&for_35(&facts, &s.head, &bare)).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let mut first = fleet.landing_of("land-35", 35, &bare);
    first.about.as_mut().unwrap().issue = Some(13);
    fleet.ask("coordinator", first).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, |hub| !stated(hub, LANDED).is_empty()).await;
    let waits = stated(&hub, STATUS);
    let waits = waits.iter().find(|m| m.body["pr"] == 35).unwrap();
    // The gate alone is open, so it had the first claim to the turn.
    assert_eq!(
        waits.body["summary"].as_str().unwrap().split(": ").nth(1),
        Some("missing")
    );
    assert_eq!(
        row(waits, 5),
        ("missing", "missing tests.toml in the merge")
    );
    for item in [1, 2, 3, 4, 6, 7] {
        assert_eq!(row(waits, item).0, "holds", "{}", waits.body);
    }
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_drop_while_an_ask_is_judged_sends_no_build_and_no_status() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let judging = hub.gate("get:doc.rules.rules");
    let item = json!({"repo":"demo","pr":34,"head":fleet.rig.staged.head,"at":1,"id":"land-34"});
    let body = json!({"way":"drop","item":item,"reason":"stuck"});
    let act = async {
        judging.reached().await;
        let request = Draft::new("req.lander.override", body).id("drop-1");
        let dropped = fleet.ask("operator", request).await?;
        assert_eq!(dropped.state, Said::Done, "{dropped:?}");
        judging.open();
        // The next ask is judged after the dropped one is done with.
        let again = hub.gate("get:doc.rules.rules");
        fleet.ask("owner", fleet.landing().id("land-34-2")).await?;
        again.reached().await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert!(stated(&hub, STATUS).is_empty() && stated(&hub, GATE).is_empty());
    running.stop().await?;
    Ok(())
}

/// #3359: the forge is asked to read the risk again, and does not answer.
#[tokio::test]
async fn a_drop_is_answered_while_the_proof_of_the_risk_is_waited_for() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    fleet.adaptor.on_reply(|reply| *reply = None);
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let act = async {
        hub.until(|hub| !stated(hub, "req.forge.refresh-risk").is_empty())
            .await;
        // No time passes, so the wait is not over.
        dropped(&fleet, "land-34", "drop-1").await?;
        assert!(!saved(&hub));
        fleet.adaptor.on_reply(|_| {});
        fleet.clock.advance(seconds(60));
        // The loop goes on with the next ask.
        fleet.ask("owner", fleet.landing().id("land-34-2")).await?;
        hub.until(landed).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(attempts(&fleet.rig.primary).len(), 1);
    assert_eq!(stated(&hub, LANDED).len(), 1);
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_change_that_is_over_is_refused_though_it_cannot_be_staged() -> Result<()> {
    for closed in [true, false] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        let mut facts = fleet.facts().await?;
        let s = &fleet.rig.staged;
        let git = if closed {
            let mut close = facts[3].clone();
            assert_eq!(close.body["kind"], "pull-request-read");
            close.env.id = "close".into();
            close.body = json!({"kind":"pull-request-closed"});
            facts.push(close);
            vec!["update-ref", "-d", "refs/pull/34/head"]
        } else {
            vec!["update-ref", MAIN, &s.head]
        };
        fleet.rig.primary.run_checked(&git, None, None).await?;
        fleet.publish(&facts).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        until(&lander, &hub, ended).await;
        let line = stated(&hub, REFUSED)[0].body["line"].clone();
        let why = if closed {
            "PR closed"
        } else {
            "already on main"
        };
        assert!(line.as_str().unwrap().contains(why), "{line}");
        running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_freeze_is_shown_beside_a_missing_review() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let rules = fleet.hub("rules");
    let old = rules.doc_get("doc.rules.rules").await?.unwrap().revision;
    rules
        .doc_update("doc.rules.rules", frozen_rules()?, old)
        .await?;
    let mut facts = fleet.facts().await?;
    facts.retain(|m| m.env.kind != "evt.roles.receipt");
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let judged = |hub: &MemoryHub| {
        let last = stated(hub, STATUS).pop();
        last.is_some_and(|m| row(&m, 4).0 == "holds")
    };
    until(&lander, &hub, judged).await;
    let last = stated(&hub, STATUS).pop().unwrap();
    assert_eq!(row(&last, 2).0, "missing");
    let (status, why) = row(&last, 7);
    assert_eq!(status, "missing");
    assert!(why.starts_with("repository frozen at rules r"), "{why}");
    running.stop().await?;
    Ok(())
}

/// The coordinator orders another review for a receipt that is missing, and
/// waits where line 1 is unmet too (units/coordinator/src/lander.rs).
#[tokio::test]
async fn a_review_that_cannot_be_judged_is_not_shown_as_a_missing_one() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let mut facts = fleet.facts().await?;
    let clean = facts.iter().find(|m| m.env.kind == "evt.roles.receipt");
    let clean = clean.unwrap();
    let request = clean.body["receipt_checkout"]["request"].as_u64().unwrap();
    facts.push(second_review(clean, "other-answer", request, "clean")?);
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let why = format!("conflicting review answers for checkout {request}");
    until(&lander, &hub, |hub| {
        let last = stated(hub, STATUS).pop();
        last.is_some_and(|m| row(&m, 2) == ("missing", why.as_str()))
    })
    .await;
    let last = stated(&hub, STATUS).pop().unwrap();
    let unjudged = format!("the review is not judged: {why}");
    assert_eq!(row(&last, 1), ("missing", unjudged.as_str()));
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_review_under_unusable_rules_is_not_shown_as_a_missing_one() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let rules = fleet.hub("rules");
    let old = rules.doc_get("doc.rules.rules").await?.unwrap().revision;
    rules.doc_update("doc.rules.rules", json!({}), old).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, |hub| {
        let last = stated(hub, STATUS).pop();
        last.is_some_and(|m| row(&m, 4).0 == "holds")
    })
    .await;
    let last = stated(&hub, STATUS).pop().unwrap();
    assert_eq!(row(&last, 2).0, "missing", "{}", last.body);
    let (status, why) = row(&last, 1);
    assert_eq!(status, "missing");
    assert!(why.starts_with("the review is not judged: "), "{why}");
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_shorter_review_text_acts_on_the_running_lander() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let rules = fleet.hub("rules");
    let old = rules.doc_get("doc.rules.rules").await?.unwrap().revision;
    let mut doc = earlier_credit_rules()?;
    let stage = &mut doc["review"]["rule"][0]["path"][0]["stage"][0];
    stage["reviewer"] = json!({"model":["a-model-that-nobody-runs"]});
    rules.doc_update("doc.rules.rules", doc, old).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let review = |hub: &MemoryHub, text: &str| {
        let last = stated(hub, STATUS).pop();
        last.is_some_and(|m| {
            let (status, why) = row(&m, 2);
            status == "missing" && why.contains(text)
        })
    };
    until(&lander, &hub, |hub| {
        review(hub, "is not one of a-model-that-nobody-runs")
    })
    .await;

    fleet.figures("review_value_bytes=16")?;
    assert!(health(&fleet).await?.contains("review_value_bytes 16,"));
    fleet.clock.advance(seconds(40));
    // The status is ASCII: a space stands for the mark of the cut.
    until(&lander, &hub, |hub| {
        review(hub, "is not one of a-model-that- ")
    })
    .await;
    assert!(stated(&hub, REFUSED).is_empty());
    running.stop().await?;
    Ok(())
}

/// Two stages and a receipt for each need two assignments.
#[tokio::test]
async fn a_raised_search_limit_lets_the_running_lander_land() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let rules = fleet.hub("rules");
    let old = rules.doc_get("doc.rules.rules").await?.unwrap().revision;
    let mut doc = earlier_credit_rules()?;
    let stages = &mut doc["review"]["rule"][0]["path"][0]["stage"];
    let mut second = stages[0].clone();
    second["id"] = json!("second");
    stages.as_array_mut().unwrap().push(second);
    rules.doc_update("doc.rules.rules", doc, old).await?;
    let mut facts = fleet.facts().await?;
    let clean = facts.iter().find(|m| m.env.kind == "evt.roles.receipt");
    let other = second_review(clean.unwrap(), "other-clean", 21, "clean")?;
    facts.push(other);
    fleet.publish(&facts).await?;
    fleet.figures("review_search_limit=1")?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, |hub| {
        let last = stated(hub, STATUS).pop();
        last.is_some_and(|m| {
            let (status, why) = row(&m, 2);
            status == "missing" && why.contains("search limit of 1 assignments")
        })
    })
    .await;
    assert!(health(&fleet).await?.contains("review_search_limit 1,"));

    fleet.figures("review_search_limit=2")?;
    assert!(health(&fleet).await?.contains("review_search_limit 2,"));
    fleet.clock.advance(seconds(40));
    until(&lander, &hub, |hub| ended(hub) || landed(hub)).await;
    assert!(stated(&hub, REFUSED).is_empty());
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_writers_own_clean_receipt_answers_no_finding() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let mut facts = fleet.facts().await?;
    let at = facts
        .iter()
        .position(|m| m.env.kind == "evt.roles.receipt")
        .unwrap();
    let mut own = facts[at].clone();
    own.env.id = "own".into();
    own.env.model = Some("gpt-writer".into());
    own.body["model"] = json!("gpt-writer");
    own.body["family"] = json!("gpt");
    own.body["receipt_checkout"]["request"] = json!(21);
    facts[at].body["verdict"] = json!("findings");
    facts.insert(at + 1, own);
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, ended).await;
    assert_eq!(stated(&hub, REFUSED)[0].body["failure"], "findings");
    running.stop().await?;
    Ok(())
}

/// The earlier clean receipt still fills the only stage (#3388), and only a later one
/// that the rule takes answers the finding (#3508, #3526).
#[tokio::test]
async fn a_finding_during_the_gate_stops_a_queued_head_until_a_later_clean() -> Result<()> {
    let counts = json!({"writer_family_counts":true});
    let excluded = json!({"writer_family_counts":true,"family_not_in":["authors"]});
    let models = json!({"reviewer":{"model":["gemini-4-neon"]}});
    let mut efforts = counts.clone();
    efforts["reviewer"] = json!({"effort":["high"]});
    let (neon, carbon, writer) = ("gemini-4-neon", "gemini-4-carbon", "gpt-writer");
    let (none, independent) = (None, Some((neon, "review-alt", "high")));
    let own = Some((writer, "review", "high"));
    let own_elsewhere = Some((writer, "review-alt", "high"));
    for (stage, clean_by, answered) in [
        (json!({}), none, false),
        (json!({}), independent, true),
        (excluded.clone(), own, false),
        (excluded, independent, true),
        (counts.clone(), own, true),
        // The rule has no stage of this role.
        (counts, own_elsewhere, false),
        // The only stage refuses the model or the effort of the later clean.
        (models.clone(), Some((carbon, "review-alt", "high")), false),
        (models, independent, true),
        (efforts.clone(), Some((writer, "review", "low")), false),
        (efforts.clone(), Some((neon, "review-alt", "low")), false),
        (efforts, own, true),
    ] {
        let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
        let rules = fleet.hub("rules");
        let old = rules.doc_get("doc.rules.rules").await?.unwrap().revision;
        let mut doc = earlier_credit_rules()?;
        for (key, value) in stage.as_object().unwrap() {
            doc["review"]["rule"][0]["path"][0]["stage"][0][key] = value.clone();
        }
        rules.doc_update("doc.rules.rules", doc, old).await?;
        let mut facts = fleet.facts().await?;
        let clean = facts.iter_mut().find(|m| m.env.kind == "evt.roles.receipt");
        clean.unwrap().body["receipt_effort"] = json!("high");
        fleet.publish(&facts).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        until(&lander, &hub, |hub| {
            let last = stated(hub, STATUS).pop();
            last.is_some_and(|m| row(&m, 2).0 == "holds" && row(&m, 4).0 == "holds")
                && !fleet.gates.lock().unwrap().is_empty()
        })
        .await;

        // The lander does not work while the finding and the pass arrive.
        let clean = facts.iter().find(|m| m.env.kind == "evt.roles.receipt");
        let clean = clean.unwrap();
        let mut later = vec![second_review(clean, "finding", 21, "findings")?];
        if let Some((model, role, effort)) = clean_by {
            let mut fresh = second_review(clean, "fresh-clean", 22, "clean")?;
            fresh.env.model = Some(model.into());
            fresh.body["model"] = json!(model);
            fresh.body["family"] = json!(model.split('-').next());
            fresh.body["receipt_effort"] = json!(effort);
            fresh.body["reviewer"]["role"] = json!(role);
            fresh.env.seat_parts = Some(serde_json::from_value(fresh.body["reviewer"].clone())?);
            later.push(fresh);
        }
        fleet.publish(&later).await?;
        let gate = fleet.gates.lock().unwrap()[0].clone();
        let id = gate.body["id"].as_str().unwrap();
        let (builder, tester) = (fleet.hub("builder"), fleet.hub("tester"));
        let tree = &fleet.rig.staged.tree;
        answer_gate(&*builder, &*tester, Work::Pass, &gate, id, tree).await?;
        let over = |hub: &MemoryHub| ended(hub) || !stated(hub, LANDED).is_empty();
        until(&lander, &hub, over).await;
        let landed = stated(&hub, LANDED).len();
        assert_eq!(landed, usize::from(answered), "{stage} {clean_by:?}");
        let refused = stated(&hub, REFUSED);
        if answered {
            assert!(refused.is_empty());
        } else {
            assert_eq!(refused[0].body["failure"], "findings");
            assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
        }
        running.stop().await?;
    }
    Ok(())
}

/// #3526: a later clean that saw another `main` answers no finding where the stage needs
/// the current one. The status shows the review as missing (#3551), and the ask waits for
/// the next one.
#[tokio::test]
async fn a_finding_answered_on_another_main_waits_for_a_review_of_this_one() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let rules = fleet.hub("rules");
    let old = rules.doc_get("doc.rules.rules").await?.unwrap().revision;
    rules
        .doc_update("doc.rules.rules", earlier_credit_rules()?, old)
        .await?;
    let mut facts = fleet.facts().await?;
    let clean = facts.iter().find(|m| m.env.kind == "evt.roles.receipt");
    let clean = clean.unwrap().clone();
    let mut other = second_review(&clean, "other-main", 22, "clean")?;
    other.body["main"] = json!(fleet.rig.staged.head);
    other.body["receipt_checkout"]["main"] = other.body["main"].clone();
    facts.push(second_review(&clean, "finding", 21, "findings")?);
    facts.push(other);
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, |hub| {
        let last = stated(hub, STATUS).pop();
        last.is_some_and(|m| row(&m, 2).1.contains("after the findings at EVT "))
    })
    .await;
    let last = stated(&hub, STATUS).pop().unwrap();
    // With line 1 unmet too, the coordinator takes the review as not judged.
    assert_eq!(row(&last, 1).0, "holds", "{}", last.body);
    assert_eq!(row(&last, 2).0, "missing", "{}", last.body);
    let (status, why) = row(&last, 4);
    assert_eq!(status, "missing");
    assert!(why.starts_with("review findings at EVT "), "{why}");
    assert!(stated(&hub, REFUSED).is_empty());

    let fresh = second_review(&clean, "fresh-clean", 23, "clean")?;
    fleet.publish(&[fresh]).await?;
    until(&lander, &hub, |hub| {
        ended(hub) || !stated(hub, LANDED).is_empty()
    })
    .await;
    assert!(stated(&hub, REFUSED).is_empty());
    assert_eq!(stated(&hub, LANDED).len(), 1);
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_new_lease_length_acts_on_the_running_lander_and_is_shown() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let held = |hub: &MemoryHub, most: i64| {
        let last = hub.writes().into_iter().rfind(|w| w.name == KEY);
        let lease = last.map(|w| w.value["_lease"].clone()).unwrap_or_default();
        let until = lease["until"].as_str().and_then(|t| t.parse::<Time>().ok());
        until.is_some_and(|t| t - fleet.clock.now() == chrono::Duration::seconds(most))
    };
    until(&lander, &hub, |hub| held(hub, 120)).await;
    assert!(
        health(&fleet)
            .await?
            .contains("demo holds a lease of 120 s")
    );
    fleet.figures("lease_seconds=300")?;
    // The new figure is configured, and this lease is still the old one.
    let now = health(&fleet).await?;
    assert!(now.contains("lease_seconds 300") && now.contains("a lease of 120 s"));
    fleet.clock.advance(seconds(40));
    until(&lander, &hub, |hub| held(hub, 300)).await;
    assert!(
        health(&fleet)
            .await?
            .contains("demo holds a lease of 300 s")
    );
    running.stop().await?;
    Ok(())
}

pub(super) async fn health(fleet: &Fleet) -> Result<String> {
    let health = Draft::new("req.lander.health", json!({}));
    let until = fleet.clock.now() + seconds(300);
    let answer = fleet.hub("operator").request(health, until).await?;
    let Answer::Reply(m) = answer else {
        anyhow::bail!("no health")
    };
    Ok(m.body.to_string())
}

const REMADE: &str = "EVT was made again at";
const EVIDENCE: &str = "doc.lander.evidence";

#[tokio::test]
async fn standby_serves_health_then_finishes_the_upgrade_and_lands() -> Result<()> {
    use hgl_ai_lander::history::History;

    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    fleet.figures("decision_recovery_tries=1")?;
    let active = fleet.hub("lander");
    History::open(active.clone(), &Default::default()).await?;
    let doc = active.doc_get(EVIDENCE).await?.unwrap();
    let mut legacy = doc.value;
    legacy.as_object_mut().unwrap().remove("writer_decisions");
    let revision = active
        .doc_update(EVIDENCE, legacy.clone(), doc.revision)
        .await?;
    let gate = hub.gate(&format!("put:{EVIDENCE}"));
    let writer = async {
        gate.reached().await;
        fleet.clock.advance(chrono::Duration::milliseconds(3));
        active.doc_update(EVIDENCE, legacy, revision).await?;
        gate.open();
        Ok::<_, anyhow::Error>(())
    };
    let ((lander, running), ()) = tokio::try_join!(fleet.start(fleet.site()), writer)?;
    assert!(
        health(&fleet)
            .await?
            .contains("writer decision recovery deferred")
    );
    fleet.publish(&fleet.facts().await?).await?;
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    assert_eq!(reply.state, Said::Accepted);
    until(&lander, &hub, landed).await;
    let saved = active.doc_get(EVIDENCE).await?.unwrap();
    assert_eq!(saved.value["writer_decisions"], true);
    assert!(
        !health(&fleet)
            .await?
            .contains("writer decision recovery deferred")
    );
    assert_eq!(stated(&hub, LANDED).len(), 1);
    running.stop().await?;
    Ok(())
}

/// The ask lacks one fact. The EVT made again gives it at the very next
/// place, so by the places alone the evidence would be complete. This run
/// takes nothing of it and ends, for the next one to begin anew (`loss.rs`).
#[tokio::test]
async fn a_lander_ends_once_evt_is_made_again() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let mut facts = fleet.facts().await?;
    let last = facts.pop().unwrap();
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, |hub| !stated(hub, STATUS).is_empty()).await;
    let through = fleet.hub("lander").events_tail().await?.seq;
    hub.until(|hub| {
        let mut w = hub.writes().into_iter();
        w.any(|w| w.name == EVIDENCE && w.value["through"] == through)
    })
    .await;
    assert!(!health(&fleet).await?.contains(REMADE));
    let kept = fleet.hub("lander").doc_get(EVIDENCE).await?;

    hub.remake_stream("EVT");
    for _ in 0..through {
        let filler = Draft::new("evt.forge.comment", json!({}));
        fleet.hub("forge").publish(filler).await?;
    }
    let forge = fleet.hub(&last.env.sender);
    forge.publish(jetstream::draft(&last)).await?;
    let shown = health(&fleet).await?;
    assert!(shown.contains(REMADE), "{shown}");
    let ended = lander.work().await.unwrap_err().to_string();
    assert!(ended.contains(REMADE), "{ended}");
    // The remake took what was stated before. Nothing was judged since.
    for kind in [STATUS, GATE, REFUSED, LANDED] {
        assert!(stated(&hub, kind).is_empty(), "{kind}");
    }
    assert_eq!(fleet.hub("lander").doc_get(EVIDENCE).await?, kept);
    assert_eq!(fleet.asks().await?.as_array().unwrap().len(), 1);
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    running.stop().await?;
    Ok(())
}

/// The last judgement reads the tail after the attempt is saved.
#[tokio::test]
async fn an_evt_made_again_after_the_attempt_was_saved_stops_the_push() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let act = async {
        loop {
            let written = hub.gate(&format!("wrote:{KEY}"));
            written.reached().await;
            let done = saved(&hub);
            if done {
                hub.remake_stream("EVT");
            }
            written.open();
            if done {
                return idle.notified().await;
            }
        }
    };
    tokio::select! {
        biased;
        () = act => {}
        ended = lander.work() => {
            let ended = ended.unwrap_err().to_string();
            assert!(ended.contains(REMADE), "{ended}");
        }
    }
    assert!(stated(&hub, LANDED).is_empty());
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    assert!(health(&fleet).await?.contains(REMADE));
    running.stop().await?;
    Ok(())
}

/// hgl-ai#5255: every other request waits behind an ask, so it does not wait for the lease of
/// another holder.
#[tokio::test]
async fn an_ask_does_not_wait_for_the_lease_of_another() -> Result<()> {
    let (fleet, _) = Fleet::on_memory(Work::Silent).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let hub = fleet.hub("lander");
    let other = hgl_ai_kit::lock_acquire(hub, KEY, "other", seconds(200)).await?;
    // The clock stands still.
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    not_now(&reply, "is held by other");
    assert!(other.release().await?);
    let next = fleet.landing().id("land-34-2");
    let reply = fleet.ask("coordinator", next).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    running.stop().await?;
    Ok(())
}

/// hgl-ai#5255: the drop could not begin, and the repository is followed when the kit asks
/// again. A dispatch document would say that this lander had served it.
#[tokio::test]
async fn a_drop_that_did_nothing_makes_no_queue_of_a_repository_followed_since() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (_lander, mut running) = fleet.start(fleet.site()).await?;
    hub.cut(KEY, 0);
    let item = json!({"repo":"demo","pr":34,"head":fleet.rig.staged.head,"at":1,"id":"land-34"});
    let body = json!({"way":"drop","item":item,"reason":"stuck"});
    let request = Draft::new("req.lander.override", body).id("drop-1");
    let (reply, changed) = tokio::join!(fleet.ask("operator", request), async {
        running.wait(|s| s.deferred.len() == 1).await;
        let changed = follow::settings(&fleet, "followed=true");
        fleet.clock.advance(seconds(30));
        changed
    });
    changed?;
    let reply = reply?;
    assert_eq!(reply.state, Said::Refused, "{reply:?}");
    assert!(reply.reason.unwrap().contains("another lander"));
    assert_eq!(fleet.hub("lander").doc_get(KEY).await?, None);
    assert!(!health(&fleet).await?.contains("holds a lease"));
    running.stop().await?;
    Ok(())
}

/// hgl-ai#5255: the save of an ask fails, and so does letting go of the lease. That is this
/// lander's own lease, so the ask does not wait for its end.
#[tokio::test]
async fn an_ask_takes_back_the_lease_that_its_own_lander_could_not_let_go() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Silent).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    let writes = || hub.writes().into_iter().filter(|w| w.name == KEY);
    let token = |w: hgl_ai_kit::Doc| w.value["_lease"]["token"].clone();
    let before = fleet.hub("lander").doc_get(KEY).await?.map(token);
    let known = writes().count();
    // The save, then the release.
    hub.cut(KEY, 0);
    hub.cut(KEY, 0);
    let next = fleet.landing().id("land-34-2");
    // The clock stands still.
    let reply = tokio::select! {
        biased;
        reply = fleet.ask("coordinator", next) => reply?,
        () = idle.notified() => panic!("the ask waits for its own lease"),
    };
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    let after = fleet.hub("lander").doc_get(KEY).await?.map(token);
    assert_ne!(after, before);
    // No write let the lease go.
    assert!(writes().skip(known).all(|w| w.value["_lease"].is_object()));
    running.stop().await?;
    Ok(())
}

/// hgl-ai#5255: a dropped head whose fence cannot be read is met after EVT was made again. The
/// copy of the old EVT cannot say whether the branch came back since, so nothing is decided.
#[tokio::test]
async fn a_lost_fence_is_not_judged_by_the_evidence_of_another_evt() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let ask = async |who: &str, id: &str| fleet.ask(who, fleet.landing().id(id)).await;
    ask("owner", "owner-1").await?;
    dropped(&fleet, "owner-1", "drop-1").await?;
    // Its save moves the fence to its document.
    assert_eq!(ask("owner", "owner-2").await?.state, Said::Accepted);
    let head = &fleet.rig.staged.head;
    let fence = format!("doc.lander.fence.demo.34.12.{head}");
    unread::spoil(&fleet, &fence, &json!("text")).await?;
    hub.remake_stream("EVT");
    let reply = ask("coordinator", "late-1").await?;
    not_now(&reply, "not known to be of this EVT");
    assert_eq!(fleet.asks().await?[0]["request"], "owner-2");
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn an_unreachable_mirror_reports_role_and_exit_without_the_url() -> Result<()> {
    let rig = Rig::new().await?;
    let mut mirror = rig.remote.mirror;
    mirror.url.push_str("-missing");
    let remote = Remotes::new(rig.remote.forge, mirror).await?;
    let error = remote
        .ws
        .remote_ref(&remote.mirror, MAIN)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("mirror") && error.contains("exit status"),
        "{error}"
    );
    assert!(!error.contains(&remote.mirror.url));
    Ok(())
}

#[tokio::test]
async fn an_atomic_push_to_a_missing_forge_reports_no_url() -> Result<()> {
    let rig = Rig::new().await?;
    let mut forge = rig.remote.forge;
    forge.url.push_str("-private-missing");
    let remote = Remotes::new(forge, rig.remote.mirror).await?;
    let error = remote.identity().await.unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("git push failed on forge") && message.contains("exit status"),
        "{message}"
    );
    assert!(!message.contains("private-missing"));
    Ok(())
}

/// The first repository needs a cold page for its visit. Keep that read
/// suspended through the other repository's gate, dispatch and atomic push.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cold_repository_does_not_delay_a_push_and_restart_settles_it_once() -> Result<()> {
    use hgl_ai_lander::{history::History, settings::Figures};

    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    Fleet::rows(
        fleet.dir.path(),
        "[github.gate.demo.units.demo]\nverdicts=['linux-x86_64']\n[github.gate.cold]\ntier3_paths=[]\n",
    )?;
    fleet.figures("repository_rounds=2")?;
    let own = fleet.hub("lander");
    let figures = Figures {
        page_bytes: 1,
        evidence_head_pages: 1,
        evidence_batch: 1,
        ..Figures::default()
    };
    let mut history = History::open(own.clone(), &figures).await?;
    let forge = fleet.hub("forge");
    let open = Draft::new("evt.forge.pr", json!({"kind":"pull-request-opened"})).about(About {
        repo: Some("cold".into()),
        pr: Some(34),
        ..Default::default()
    });
    let place = forge.publish(open).await?.place;
    history
        .take(&own.read_at(&place).await?.unwrap(), &figures)
        .await?;
    let head = own.doc_get(EVIDENCE).await?.unwrap().value;
    let id = head["pages"][0].as_str().unwrap();
    let next = forge
        .publish(Draft::new("evt.forge.comment", json!({})).about(About {
            repo: Some("cold".into()),
            issue: Some(12),
            ..Default::default()
        }))
        .await?
        .place;
    history
        .take(&own.read_at(&next).await?.unwrap(), &figures)
        .await?;
    drop(history);

    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let cold = hub.gate(&format!("get:doc.lander.evidence.page.{id}"));
    let act = async {
        cold.reached().await;
        // Arm the first barrier before the request can trigger dispatch.
        let ((), reply) = tokio::try_join!(biased;
            after_push(&fleet, &hub),
            fleet.ask("coordinator", fleet.landing()),
        )?;
        assert_eq!(reply.state, Said::Accepted);
        assert_eq!(attempts(&fleet.rig.primary).len(), 1);
        assert!(stated(&hub, LANDED).is_empty());
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        result = act => result?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, landed).await;
    running.stop().await?;
    assert_eq!(attempts(&fleet.rig.primary).len(), 1);
    let events = stated(&hub, LANDED);
    assert_eq!(events.len(), 1);
    assert_eq!(
        fleet.on(MAIN).await?,
        events[0].body["merge"]["merge_commit"]
    );
    Ok(())
}

#[tokio::test]
async fn a_held_lease_leaves_the_only_round_free_for_another_repository() -> Result<()> {
    let clock = ScriptedClock::at_epoch();
    let waiting = Arc::new(Idle::default());
    // Only the other holder's lease expires at this instant.
    let ttl = seconds(197);
    let hub = memory(Watched(clock.clone(), ttl, waiting.clone()));
    let of = hub.clone();
    let connect: Connect = Box::new(move |who| Arc::new(of.connect(who)));
    let fleet = Fleet::new(connect, clock, Work::Pass).await?;
    Fleet::rows(
        fleet.dir.path(),
        "[github.gate.demo.units.demo]\nverdicts=['linux-x86_64']\n[github.gate.busy]\ntier3_paths=[]\n",
    )?;
    fleet.figures("repository_rounds=1")?;
    let held = hgl_ai_kit::lock_acquire(
        fleet.hub("lander"),
        "doc.lander.dispatch.busy",
        "other",
        ttl,
    )
    .await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let act = async {
        waiting.notified().await;
        let reply = fleet.ask("coordinator", fleet.landing()).await?;
        assert_eq!(reply.state, Said::Accepted);
        hub.until(landed).await;
        assert!(held.release().await?);
        hub.until(|h| {
            h.writes().iter().any(|w| {
                w.name == "doc.lander.dispatch.busy"
                    && w.value["_lease"]["holder"]
                        .as_str()
                        .is_some_and(|holder| holder != "other")
            })
        })
        .await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        result = act => result?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    running.stop().await?;
    Ok(())
}
