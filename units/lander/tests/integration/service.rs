//! The service against played peers: a coordinator asks, a builder and a
//! tester answer its gate, and a bare Git forge takes the push.
use super::*;
use async_trait::async_trait;
use futures::StreamExt;
use hgl_ai_kit::{
    About, Answer, Draft, Reply, Running, ScriptedClock, Service, State as Said,
    clock::{Clock, utc_stamp},
    hub::nats::NatsHub,
};
use hgl_ai_lander::{
    service::{Lander, Site},
    settings::{Live, Settings, seconds},
};
use std::sync::Mutex;

const LANDED: &str = "evt.lander.landed";
const REFUSED: &str = "evt.lander.refused";
const STATUS: &str = "evt.lander.status";

/// A commit of `units/demo/` with these files.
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
    for name in [dir, "units", ""] {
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
    for (name, to) in [
        (MAIN, &main),
        (Remotes::TEST_SOURCE, &head),
        ("refs/pull/34/head", &head),
    ] {
        ws.run_checked(&["update-ref", name, to], None, None)
            .await?;
    }
    r.staged = r.remote.stage(34, &main, &head, Time::UNIX_EPOCH).await?;
    Ok(r)
}

/// The played forge, bound to pull request 34.
struct Played(std::sync::Arc<GitWorkspace>, GitEndpoint, String);

#[async_trait]
impl Site for Played {
    async fn remotes(&self, _: &str, _: &Settings, held: Option<Remotes>) -> Result<Remotes> {
        match held {
            Some(held) => Ok(held),
            None => Remotes::simulated(self.0.clone(), self.1.clone(), 34, self.2.clone()).await,
        }
    }
}

/// A forge that no one has proven to verify a head at acceptance.
struct Unproven(GitEndpoint, GitEndpoint);

#[async_trait]
impl Site for Unproven {
    async fn remotes(&self, _: &str, _: &Settings, _: Option<Remotes>) -> Result<Remotes> {
        Remotes::new(self.0.clone(), self.1.clone()).await
    }
}

/// How the played builder and tester answer.
#[derive(Clone, Copy, PartialEq)]
enum Work {
    Pass,
    BuildFails,
    TestsFail,
    NotRun,
    Refused,
    /// Accepted, and nothing after that.
    Silent,
}

type Connect = Box<dyn Fn(&str) -> Arc<dyn Hub>>;

struct Fleet {
    connect: Connect,
    clock: ScriptedClock,
    rig: Rig,
    dir: tempfile::TempDir,
    gates: Arc<Mutex<Vec<Message>>>,
    builder: tokio::task::JoinHandle<()>,
}

impl Drop for Fleet {
    fn drop(&mut self) {
        self.builder.abort();
    }
}

fn memory(clock: impl Clock + 'static) -> MemoryHub {
    let hub = MemoryHub::new(Arc::new(clock));
    for text in [
        include_str!("../../../../contracts/common/hub.toml"),
        include_str!("../../../../contracts/lander/hub.toml"),
        include_str!("../../../../contracts/coordinator/hub.toml"),
        include_str!("../../../../contracts/rules/hub.toml"),
        include_str!("../../../../contracts/builder/hub.toml"),
        include_str!("../../../../contracts/tester/hub.toml"),
        include_str!("../../../../contracts/forge/hub.toml"),
        include_str!("../../../../contracts/bridge/hub.toml"),
    ] {
        hub.rights(&toml::from_str(text).unwrap());
    }
    hub
}

impl Fleet {
    async fn on_memory(work: Work) -> Result<(Self, MemoryHub)> {
        let clock = ScriptedClock::at_epoch();
        let hub = memory(clock.clone());
        let of = hub.clone();
        let connect: Connect = Box::new(move |who| Arc::new(of.connect(who)));
        Ok((Self::new(connect, clock, work).await?, hub))
    }

    async fn new(connect: Connect, clock: ScriptedClock, work: Work) -> Result<Self> {
        let rig = unit_rig().await?;
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("landing.toml"),
            "[landing]\noverriders=['operator']\n[github.gate.demo]\ntier3_paths=[]\n\
             [github.gate.demo.units.demo]\nverdicts=['linux-x86_64']\n",
        )?;
        std::fs::write(
            dir.path().join("host.toml"),
            format!(
                "[lander]\nlanding='{}'\nhub={{url='nats://hub',credential='seed'}}\n\
                 forge={{url='https://forge/{{repo}}'}}\nmirror={{url='https://second/{{repo}}'}}\n",
                dir.path().join("landing.toml").display()
            ),
        )?;
        connect("rules")
            .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
            .await?;
        let gates = Arc::new(Mutex::new(Vec::new()));
        let play = play_gate(
            connect("builder"),
            connect("tester"),
            work,
            gates.clone(),
            rig.staged.tree.clone(),
        );
        let builder = tokio::spawn(async move { play.await.expect("played gate") });
        Ok(Self {
            connect,
            clock,
            rig,
            dir,
            gates,
            builder,
        })
    }

    fn hub(&self, who: &str) -> Arc<dyn Hub> {
        (self.connect)(who)
    }

    /// The forge, bridge and review events of a change ready to land.
    async fn facts(&self) -> Result<Vec<Message>> {
        let (spare, _) = MemoryHub::scripted();
        let (_, _, peers) = dispatch_inputs(&self.rig, &spare).await?;
        let mut facts = peers.events;
        facts.retain(|m| !matches!(m.env.sender.as_str(), "builder" | "tester"));
        Ok(facts)
    }

    async fn publish(&self, facts: &[Message]) -> Result<()> {
        for m in facts {
            let hub = self.hub(&m.env.sender);
            hub.publish(jetstream::draft(m)).await?;
        }
        Ok(())
    }

    fn landing(&self) -> Draft {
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

    async fn ask(&self, who: &str, request: Draft) -> Result<Reply> {
        let until = self.clock.now() + seconds(300);
        match self.hub(who).request(request, until).await? {
            Answer::Reply(m) => Ok(Reply::of(&m.body).unwrap().1),
            Answer::NoAnswer { id } => anyhow::bail!("no answer to {id}"),
        }
    }

    fn site(&self) -> Box<dyn Site> {
        Box::new(Played(
            self.rig.primary.clone(),
            self.rig.remote.mirror.clone(),
            self.rig.visit.clone(),
        ))
    }

    async fn start(&self, site: Box<dyn Site>) -> Result<(Arc<Lander>, Running)> {
        let hub = self.hub("lander");
        let live = Live::open(&self.dir.path().join("host.toml"))?;
        let lander = Lander::open(hub.clone(), site, live).await?;
        let boot = self.clock.now();
        let service = Service::new("lander", "test", hub).boot(boot, None);
        let running = lander.start(service).await?;
        Ok((lander, running))
    }

    async fn on(&self, name: &str) -> Result<String> {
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

fn stated(hub: &MemoryHub, kind: &str) -> Vec<Message> {
    hub.stored()
        .iter()
        .filter_map(|s| s.decode().ok())
        .filter(|m| m.env.kind == kind)
        .collect()
}

fn row(m: &Message, item: usize) -> (&str, &str) {
    let line = &m.body["lines"][item - 1];
    let text = |k: &str| line[k].as_str().unwrap();
    (text("status"), text("record"))
}

/// The attempt is saved, before its second check and the push.
fn saved(hub: &MemoryHub) -> bool {
    hub.writes()
        .iter()
        .any(|w| w.name == KEY && w.value["attempt"].is_object())
}

/// Run the landing loops until `done`, then drop them as a crash would.
async fn until(lander: &Lander, hub: &MemoryHub, done: impl Fn(&MemoryHub) -> bool) {
    tokio::select! {
        biased;
        () = hub.until(done) => {}
        ended = lander.work() => panic!("{ended:?}"),
    }
}

async fn play_gate(
    builder: Arc<dyn Hub>,
    tester: Arc<dyn Hub>,
    work: Work,
    gates: Arc<Mutex<Vec<Message>>>,
    tree: String,
) -> Result<()> {
    let mut requests = builder.requests("builder").await?;
    while let Some(delivery) = requests.next().await {
        let delivery = delivery?;
        let m = delivery.message.clone().unwrap();
        gates.lock().unwrap().push(m.clone());
        if work == Work::Refused {
            let body = Reply::refused("no builder of the platform").body(&m.env.id);
            builder.answer(&m, body).await?;
            delivery.ack().await?;
            continue;
        }
        let id = m.body["id"].as_str().unwrap().to_owned();
        let mut reply = Reply::accepted();
        reply.value = Some(json!({"id":id}));
        let known = builder
            .doc_get(&format!("doc.builder.build.{id}"))
            .await?
            .is_some();
        builder.answer(&m, reply.body(&m.env.id)).await?;
        delivery.ack().await?;
        if !known && work != Work::Silent {
            answer_gate(builder.as_ref(), tester.as_ref(), work, &m, &id, &tree).await?;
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
    let example: Value = serde_json::from_str(include_str!(
        "../../../../contracts/builder/evt.builder.built.v2.examples/ok/gate.json"
    ))?;
    let mut built = example["body"].clone();
    for k in ["id", "repo", "head", "unit"] {
        built[k] = m.body[k].clone();
    }
    built["base_sha"] = m.body["base"].clone();
    built["tree"] = json!(tree);
    if work == Work::BuildFails {
        built["status"] = json!("fail");
        built["steps"][0]["status"] = json!("fail");
        built.as_object_mut().unwrap().remove("test");
    }
    let mut build = built.clone();
    build["asked"] = json!({"request":m.to_json()});
    builder
        .doc_create(&format!("doc.builder.build.{id}"), build)
        .await?;
    let event = Draft::new("evt.builder.built", built.clone()).v(2);
    let event = event.id(format!("built-{id}")).about(about.clone());
    builder.publish(event).await?;
    if work == Work::BuildFails {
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
    run["asked"]["event"]["build"] = json!(id);
    run["asked"]["event"]["id"] = json!(format!("built-{id}"));
    for k in ["repo", "head", "unit", "base_sha", "tree"] {
        run[k] = built[k].clone();
    }
    run["recipe_rev"] = json!(recipe_rev(TESTS));
    if work == Work::TestsFail {
        run["status"] = json!("fail");
        run["steps"][0]["status"] = json!("fail");
    }
    let mut verdict = run.clone();
    verdict.as_object_mut().unwrap().remove("asked");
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
    let live = jetstream::start().await?;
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
        let hub = live.connect(who, Arc::new(clock.clone())).await?;
        hubs.insert(who.into(), Arc::new(hub));
    }
    let connect: Connect = Box::new(move |who| hubs[who].clone());
    let fleet = Fleet::new(connect, clock, Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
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
        format!("demo#34 at {}: missing: gate", &s.head[..12])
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

/// Stop the lander after each of its hub writes in turn, with its lease held
/// and its last write's outcome unread. The next one lands the change once.
#[tokio::test]
async fn a_lander_stopped_after_any_write_still_lands_once() -> Result<()> {
    let writes = |hub: &MemoryHub| {
        let own = |s: &str| s.contains(".lander.");
        hub.sent_calls().iter().filter(|(s, _)| own(s)).count()
            + hub.writes().iter().filter(|w| own(&w.name)).count()
    };
    let mut stopped = 0;
    for after in 1.. {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        fleet.publish(&fleet.facts().await?).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        let reply = fleet.ask("coordinator", fleet.landing()).await?;
        assert_eq!(reply.state, Said::Accepted);
        let start = writes(&hub);
        let landed = |hub: &MemoryHub| {
            !stated(hub, LANDED).is_empty()
                && hub
                    .writes()
                    .iter()
                    .rfind(|w| w.name == "doc.lander.queue.demo")
                    .is_some_and(|w| w.value["asks"] == json!([]))
        };
        until(&lander, &hub, |hub| {
            landed(hub) || writes(hub) >= start + after
        })
        .await;
        let done = landed(&hub);
        if !done {
            stopped += 1;
            running.stop().await?;
            drop(lander);
            fleet.clock.advance(seconds(600));
            let (lander, running) = fleet.start(fleet.site()).await?;
            until(&lander, &hub, landed).await;
            running.stop().await?;
        }
        let events = stated(&hub, LANDED);
        assert_eq!(events.len(), 1, "stopped after {after} writes");
        assert!(stated(&hub, REFUSED).is_empty());
        let merge = &events[0].body["merge"];
        assert_eq!(fleet.on(MAIN).await?, merge["merge_commit"], "{after}");
        assert_eq!(merge["previous_main"], fleet.rig.staged.main);
        if done {
            break;
        }
    }
    assert!(stopped > 10, "{stopped}");
    Ok(())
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
        done = async {
            hub.until(saved).await;
            // The first lease refresh after the push.
            loop {
                let refresh = hub.gate(&format!("put:{KEY}"));
                refresh.reached().await;
                if fleet.on(MAIN).await? != fleet.rig.staged.main {
                    return Ok::<_, anyhow::Error>(());
                }
                refresh.open();
            }
        } => done?,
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
    running.stop().await?;
    Ok(())
}

/// Tells when somebody waits for a time this far ahead.
#[derive(Clone)]
struct Watched(ScriptedClock, chrono::Duration, Arc<tokio::sync::Notify>);

#[async_trait]
impl Clock for Watched {
    fn now(&self) -> Time {
        self.0.now()
    }
    async fn until(&self, time: Time) {
        if time - self.now() == self.1 {
            self.2.notify_one();
        }
        self.0.until(time).await;
    }
}

#[tokio::test]
async fn a_fact_that_cannot_be_saved_stops_the_landing_without_a_busy_loop() -> Result<()> {
    let clock = ScriptedClock::at_epoch();
    let idle = Arc::new(tokio::sync::Notify::new());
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
    assert_eq!(reply.value, Some(json!({"place":2,"of":2})));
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

async fn refusal(work: Work) -> Result<(Message, Vec<Message>)> {
    let (fleet, hub) = Fleet::on_memory(work).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, |hub| {
        !stated(hub, REFUSED).is_empty()
            && hub
                .writes()
                .iter()
                .rfind(|w| w.name == "doc.lander.queue.demo")
                .is_some_and(|w| w.value["asks"] == json!([]))
    })
    .await;
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    assert_eq!(fleet.gates.lock().unwrap().len(), 1);
    let mut refused = stated(&hub, REFUSED);
    assert_eq!(refused.len(), 1);
    running.stop().await?;
    Ok((refused.remove(0), stated(&hub, STATUS)))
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
        let (m, statuses) = refusal(work).await?;
        assert_eq!(m.body["failure"], failure);
        assert_eq!(m.body["kind"], "BLOCKED");
        assert_eq!(m.body["retry"], false);
        assert_eq!(m.body["request"], "land-34");
        let line = m.body["line"].as_str().unwrap();
        assert!(line.contains(said), "{line}");
        let last = statuses.last().unwrap();
        assert_eq!(row(last, 5).0, status);
        assert!(row(last, 5).1.contains(said), "{:?}", row(last, 5));
    }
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
async fn only_a_named_overrider_drops_an_ask_and_merge_stays_closed() -> Result<()> {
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
    let merge = fleet.ask("operator", request("merge", "merge-1")).await?;
    assert_eq!(merge.state, Said::Refused);
    assert!(merge.reason.unwrap().contains("#2962"));
    let landing = fleet.dir.path().join("landing.toml");
    let text = std::fs::read_to_string(&landing)?;
    std::fs::write(&landing, text.replace("['operator']", "[]"))?;
    let denied = fleet.ask("operator", request("drop", "drop-1")).await?;
    assert_eq!(denied.state, Said::Refused);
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
async fn an_unproven_forge_gets_no_gate_no_mark_and_no_push() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let site = Unproven(
        fleet.rig.remote.forge.clone(),
        fleet.rig.remote.mirror.clone(),
    );
    let (lander, running) = fleet.start(Box::new(site)).await?;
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
        ("missing", "forge lacks atomic PR head verification")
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
    }
    assert_eq!(fleet.asks().await?, json!([]));
    // The intake time of the ask, not a clock reading of the lander.
    fleet.ask("coordinator", fleet.landing()).await?;
    let asked = fleet.asks().await?[0]["asked_at"].clone();
    assert_eq!(asked, utc_stamp(fleet.clock.now()));
    running.stop().await?;
    Ok(())
}
