//! A service on a hub in memory, with a history that was there before it started.
use super::*;
use futures::{FutureExt, StreamExt};
use hgl_ai_kit::clock::Clock;
use hgl_ai_kit::{
    Running,
    clock::parse_stamp,
    hub::memory::{MemoryClient, MemoryHub},
};
use nkeys::KeyPair;
use rights::{Given, Installer};
use std::sync::Mutex;

#[path = "../../tests/support/results.rs"]
mod results;
use results::example;

const BOOT: &str = "20261218T020000Z";
const PLATFORM: &str = "linux-x86_64";
const HOST: &str = "doc.deploy.host.demo";

fn version(n: u32) -> String {
    // A commit of zeros is none.
    format!("{:x}", if n == 0 { 10 } else { n }).repeat(40)
}
fn number(unit: &str) -> u32 {
    if unit == "builder" { 1 } else { 2 }
}
fn build(unit: &str, n: u32) -> String {
    format!("20261218-1610{}{n}-2b3c4d", number(unit))
}

/// An installer that gives every right, and says how often it was asked.
#[derive(Default)]
struct Asked(Mutex<usize>);
#[async_trait::async_trait]
impl Installer for Asked {
    async fn give(&self, request: &Value, _: &limits::Limits) -> Result<Given> {
        *self.0.lock().unwrap() += 1;
        let units = request["in_use"].as_object().unwrap().values();
        let versions = units.flat_map(|v| v.as_array().unwrap());
        Ok(Given {
            read: versions.map(|v| string(v).into()).collect(),
            ..Default::default()
        })
    }
}

struct Farm {
    hub: MemoryHub,
    clock: hgl_ai_kit::clock::ScriptedClock,
    dir: tempfile::TempDir,
    installer: Arc<Asked>,
}

impl Farm {
    async fn new(held: bool) -> Self {
        let (hub, clock) = MemoryHub::scripted();
        let farm = Self {
            hub,
            clock,
            dir: tempfile::tempdir().unwrap(),
            installer: Arc::default(),
        };
        for (request, who) in [
            ("req.deploy.roll", "operator"),
            ("req.deploy.override", "operator"),
            ("req.builder.again", "deploy"),
        ] {
            farm.hub.only(request, &[who]);
        }
        farm.set(&format!("held = {held}"));
        let rules = farm.as_("rules");
        rules.doc_create(RULES, json!({})).await.unwrap();
        farm
    }
    fn as_(&self, who: &str) -> MemoryClient {
        self.hub.connect(who)
    }
    fn set(&self, line: &str) {
        let text = format!("[deploy]\nhost = 'demo'\n{line}\n");
        std::fs::write(self.dir.path().join("host.toml"), text).unwrap();
    }
    async fn start(&self) -> Running {
        self.start_with(false).await
    }
    /// `held`: what the program read in the file before this start.
    async fn start_with(&self, held: bool) -> Running {
        let signer = KeyPair::new_user();
        let options = Options {
            repo: "hgl-ai".into(),
            host: "demo".into(),
            manifests: self.dir.path().join("archive"),
            taken: Some(self.dir.path().join("taken")),
            keys: proto::HostKeys {
                install: vec![signer.public_key()],
                restart: vec![],
            },
            hub: String::new(),
            credential: PathBuf::new(),
            signer: None,
            installer: None,
            agent: None,
            held,
            file: Some(self.dir.path().join("host.toml")),
        };
        let deploy = Deploy::new(options, signer).unwrap();
        let deploy = deploy.with_installer(self.installer.clone());
        let hub = Arc::new(self.as_("deploy"));
        let boot = parse_stamp(BOOT).unwrap();
        deploy.start(hub, boot, None).await.unwrap()
    }
    /// The host has these versions.
    async fn installed(&self, units: &[(&str, u32)]) {
        self.host(HOST, units).await;
    }
    async fn host(&self, key: &str, units: &[(&str, u32)]) {
        let mut host = Host {
            running_version: "1".into(),
            started_at: BOOT.into(),
            updated_at: BOOT.into(),
            platform: PLATFORM.into(),
            boot: BOOT.into(),
            ..Default::default()
        };
        for (unit, n) in units {
            let mut r = Record {
                build: build(unit, *n),
                ..Default::default()
            };
            r.installed = Some(version(*n));
            r.last_round = BOOT.into();
            host.units.insert((*unit).into(), r);
        }
        let hub = self.as_("deploy");
        let old = hub.doc_get(key).await.unwrap();
        let revision = old.map_or(Revision(0), |d| d.revision);
        put(&hub, key, json!(host), revision).await.unwrap();
    }
    async fn pin(&self, unit: &str, pin: Value) {
        let mut rules = example("rules/doc.rules.v2.examples/ok/empty");
        rules["pins"] = json!({unit: pin});
        let schemas = Schemas::built().unwrap();
        schemas.check("doc.rules.v2", &rules).unwrap();
        let hub = self.as_("rules");
        let old = hub.doc_get(RULES).await.unwrap().unwrap();
        hub.doc_update(RULES, rules, old.revision).await.unwrap();
    }
    fn manifest(&self, unit: &str, n: u32, more: &str) {
        let dir = self.dir.path().join("archive").join(version(n)).join(unit);
        std::fs::create_dir_all(&dir).unwrap();
        let text = format!("name = '{unit}'\njob = 'demo'\nplatforms = ['{PLATFORM}']\n{more}\n");
        std::fs::write(dir.join("unit.toml"), text).unwrap();
    }
    /// A version lands. Its build and its release tests pass.
    async fn land(&self, unit: &str, n: u32) {
        self.manifest(unit, n, "");
        self.land_bare(unit, n).await;
    }
    /// The same, and nobody has its `unit.toml`.
    async fn land_bare(&self, unit: &str, n: u32) {
        self.land_untested(unit, n).await;
        let (head, build) = (version(n), build(unit, n));
        let run = format!("20261218-1722{}{n}-9c04ee", number(unit));
        self.result(results::tested(unit, &head, &build, &run))
            .await;
    }
    /// The landing and its build.
    async fn land_untested(&self, unit: &str, n: u32) {
        let event = self.landing(unit, n).await;
        self.result(results::built(unit, &version(n), &build(unit, n), &event))
            .await;
    }
    /// The landing alone.
    async fn landing(&self, unit: &str, n: u32) -> String {
        self.landing_at(unit, n).await.id
    }
    async fn landing_at(&self, unit: &str, n: u32) -> hgl_ai_kit::SendReceipt {
        let rows = json!([{"unit":unit,"platforms":[PLATFORM]}]);
        let (body, about) = results::landed(&version(n), rows);
        let draft = Draft::new("evt.lander.landed", body);
        let draft = draft.about(serde_json::from_value(about).unwrap());
        self.as_("lander").publish(draft).await.unwrap()
    }
    async fn result(&self, mut doc: Value) {
        if doc["kind"] != "release" {
            results::take(&self.as_("lander"), &mut doc).await;
        }
        let sent = results::sent(&doc);
        let schemas = Schemas::built().unwrap();
        schemas.check(sent.schema, &doc).unwrap();
        let hub = self.as_(sent.unit);
        hub.doc_create(&sent.name, doc).await.unwrap();
        let draft = Draft::new(format!("evt.{}.{}", sent.unit, sent.event), sent.body);
        hub.publish(draft).await.unwrap();
    }
    async fn publish_tick(&self) -> String {
        let b = example("scheduler/evt.scheduler.tick.v1.examples/ok/slot")["body"].clone();
        let draft = Draft::new("evt.scheduler.tick", b);
        self.as_("scheduler").publish(draft).await.unwrap().id
    }
    /// The set after this tick.
    async fn after(&self, tick: &str) -> Plan {
        let mut sets = self.as_("deploy").doc_watch(SET).await.unwrap();
        loop {
            let set = sets.next().await.unwrap().unwrap().value;
            if set["tick"] == tick {
                return serde_json::from_value(set).unwrap();
            }
        }
    }
    async fn tick(&self) -> Plan {
        self.after(&self.publish_tick().await).await
    }
    async fn command(&self, line: &str) -> Result<Value> {
        let args: Vec<String> = line.split(' ').map(String::from).collect();
        command(&self.as_("operator"), &args).await
    }
    async fn status(&self) -> String {
        let filter = status::StatusFilter::default();
        let hub = self.as_("operator");
        status::query_done(&hub, &filter).await.unwrap().text
    }
}

fn ordered(p: &Plan) -> (&str, &str, &str, &str) {
    let op = p.flight.as_ref().expect("an order").op();
    (&op.unit, &op.version, &op.host, &op.build)
}

#[tokio::test(start_paused = true)]
async fn a_first_start_orders_nothing_from_the_past_that_it_reads() {
    let farm = Farm::new(false).await;
    farm.land("builder", 1).await;
    farm.installed(&[("builder", 1)]).await;
    farm.land("builder", 2).await;
    let old = farm.publish_tick().await;
    farm.land("builder", 3).await;
    let running = farm.start().await;
    let p = farm.tick().await;
    assert_ne!(p.tick, old);
    // One order at a time, so none was given for the version that landed first.
    assert_eq!(p.orders, 1);
    assert_eq!(ordered(&p).1, version(3));
    assert!(p.unread.is_none());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_tick_of_the_past_says_what_is_still_to_be_read() {
    let farm = Farm::new(false).await;
    farm.land("builder", 1).await;
    farm.installed(&[("builder", 1)]).await;
    farm.land("builder", 2).await;
    farm.publish_tick().await;
    // Not one of the events that the service takes, and the newest all the same.
    let draft = Draft::new("evt.lander.other", json!({}));
    let newest = farm.as_("lander").publish(draft).await.unwrap().place.seq;
    let running = farm.start().await;
    // Once this one is taken, the tick was too, and no newer tick has come.
    farm.land("tester", 2).await;
    let p = {
        let mut sets = farm.as_("deploy").doc_watch(SET).await.unwrap();
        loop {
            let set = sets.next().await.unwrap().unwrap().value;
            if set["landed"]["tester"].is_object() {
                break serde_json::from_value::<Plan>(set).unwrap();
            }
        }
    };
    assert_eq!(p.unread, Some(newest));
    assert!(p.flight.is_none());
    let text = farm.status().await;
    let line = format!("Reading: no order before event {newest} is read");
    assert!(text.contains(&line), "{text}");
    assert_eq!(ordered(&farm.tick().await).1, version(2));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn held_gives_no_order_and_its_end_gives_the_one_that_status_named() {
    let farm = Farm::new(true).await;
    for unit in ["builder", "tester"] {
        farm.land(unit, 1).await;
        farm.land(unit, 2).await;
    }
    farm.installed(&[("builder", 1), ("tester", 1)]).await;
    let running = farm.start().await;
    // A second look changes nothing.
    farm.tick().await;
    let p = farm.tick().await;
    assert!(p.hold.held && p.flight.is_none() && p.blocked.is_none());
    assert_eq!((p.orders, *farm.installer.0.lock().unwrap()), (0, 0));
    let would = |unit: &str, next| Would {
        version: version(2),
        host: "demo".into(),
        build: build(unit, 2),
        next,
    };
    let expected = [("builder", true), ("tester", false)];
    let expected = expected.map(|(unit, next)| (unit.to_owned(), would(unit, next)));
    assert_eq!(p.would, Some(Map::from(expected)));
    let text = farm.status().await;
    for part in ["Held: ", "Without the hold:", "next", "later"] {
        assert!(text.contains(part), "{part}: {text}");
    }

    // A bad value ends no hold.
    farm.set("held = 'no'");
    let p = farm.tick().await;
    assert!(p.hold.held && p.hold.refused.is_some() && p.flight.is_none());

    farm.set("held = false");
    let p = farm.tick().await;
    let named = &would("builder", true);
    let named = ("builder", &*named.version, &*named.host, &*named.build);
    assert_eq!(ordered(&p), named);
    assert!(p.would.is_none() && !p.hold.held);
    let text = farm.status().await;
    assert!(!text.contains("hold") && !text.contains("Held"), "{text}");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn held_asks_for_no_retry_and_lets_an_override_go() {
    let farm = Farm::new(true).await;
    farm.land("builder", 1).await;
    farm.land("builder", 2).await;
    farm.installed(&[("builder", 1), ("tester", 1)]).await;
    farm.manifest("tester", 1, "");
    // The build of tester did not run, so deploy would ask for another one.
    farm.landing("tester", 2).await;
    let builder = farm.as_("builder");
    let mut not_run =
        example("builder/evt.builder.not_run.v1.examples/ok/no-builder")["body"].clone();
    for (key, value) in [
        ("id", build("tester", 2)),
        ("repo", "hgl-ai".into()),
        ("unit", "tester".into()),
        ("purpose", "artifact".into()),
        ("head", version(2)),
        ("base_sha", version(2)),
        ("platform", "linux".into()),
        ("arch", "x86_64".into()),
    ] {
        not_run[key] = json!(value);
    }
    Schemas::built()
        .unwrap()
        .check("evt.builder.not_run.v1", &not_run)
        .unwrap();
    builder
        .publish(Draft::new("evt.builder.not_run", not_run))
        .await
        .unwrap();
    let mut asked = builder.requests("builder").await.unwrap();
    let running = farm.start().await;
    let p = tokio::select! {
        p = farm.tick() => p,
        _ = asked.next() => panic!("the builder was asked"),
    };
    assert!(p.retries.contains_key(&build("tester", 2)));
    assert!(p.stalled.contains_key("tester"), "{:?}", p.stalled);

    let line = format!("deploy override roll builder@{} --reason now", version(2));
    farm.command(&line).await.unwrap();
    let p = farm.tick().await;
    assert!(p.hold.held && p.flight.as_ref().unwrap().force.is_some());
    assert_eq!(ordered(&p).1, version(2));
    assert!(asked.next().now_or_never().is_none());
    running.stop().await.unwrap();
}

/// As where the landing of version 2 was set aside.
async fn without_the_landing(farm: &Farm) {
    let hub = farm.as_("deploy");
    let doc = hub.doc_get(SET).await.unwrap().unwrap();
    let mut set = doc.value;
    let two = version(2);
    for map in ["/landed/builder", "/places/landings/builder"] {
        let map = set.pointer_mut(map).unwrap().as_object_mut().unwrap();
        assert!(map.remove(&two).is_some());
    }
    for map in ["/wanted", "/main_versions"] {
        set.pointer_mut(map).unwrap()["builder"] = json!(version(1));
    }
    for map in ["/places/wanted", "/places/main_versions"] {
        set.pointer_mut(map).unwrap()["builder"] = json!(1);
    }
    hub.doc_update(SET, set, doc.revision).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_older_version_than_the_installed_one_goes_only_by_request() {
    let farm = Farm::new(false).await;
    farm.land("builder", 1).await;
    farm.land("builder", 2).await;
    farm.installed(&[("builder", 2)]).await;
    let running = farm.start().await;
    assert!(farm.tick().await.flight.is_none());
    running.stop().await.unwrap();
    without_the_landing(&farm).await;

    let running = farm.start().await;
    let p = farm.tick().await;
    assert_eq!(p.wanted["builder"], version(1));
    assert!(p.flight.is_none());
    let why = &p.stalled["builder"];
    assert!(why.starts_with("installed is newer: "), "{why}");
    // The round that found the landing counts no lag either.
    assert_eq!(json!(p.health)["behind"], json!({}));
    // No command that would take it back, and nothing else is wrong.
    assert!(p.ways.is_empty() && p.blocked.is_none());
    assert!(farm.status().await.contains("installed is newer"));

    // A roll-back.
    let body = json!({"unit":"builder","version":version(1),"prior":version(2)});
    let hub = farm.as_("operator");
    let draft = Draft::new("req.deploy.roll", body);
    ask(&hub, Duration::from_secs(30), draft).await.unwrap();
    assert_eq!(ordered(&farm.tick().await).1, version(1));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_older_version_goes_by_an_override() {
    let farm = Farm::new(false).await;
    farm.land("builder", 1).await;
    farm.land("builder", 2).await;
    farm.installed(&[("builder", 2)]).await;
    let running = farm.start().await;
    farm.tick().await;
    let line = format!("deploy override roll builder@{} --reason back", version(1));
    farm.command(&line).await.unwrap();
    assert_eq!(ordered(&farm.tick().await).1, version(1));
    running.stop().await.unwrap();
}

#[test]
fn a_host_with_a_newer_version_does_not_lag_behind() {
    let mut p = Plan::default();
    p.wanted.insert("builder".into(), version(1));
    for (n, age) in [
        (2, proof::Age::Newer),
        (3, proof::Age::Older),
        (4, proof::Age::Unknown(String::new())),
    ] {
        let of = ("builder".into(), version(n), build("builder", n));
        p.ages.insert(of, (version(1), age));
    }
    let host = |installed| {
        let mut r = Record {
            build: build("builder", installed),
            ..Default::default()
        };
        r.installed = Some(version(installed));
        Host {
            units: Map::from([("builder".into(), r)]),
            ..Default::default()
        }
    };
    assert!(p.wanted_on(&host(2)).is_empty());
    // One of unknown age counts as behind: somebody has to look.
    for n in [3, 4] {
        assert_eq!(p.wanted_on(&host(n)), p.wanted);
    }
}

#[tokio::test(start_paused = true)]
async fn an_unknown_manifest_holds_only_who_needs_what_its_unit_is_known_to_provide() {
    let verdict = "evt.tester.verdict.v1";
    for (provides, held) in [("evt.tester.not_run.v1", false), (verdict, true)] {
        let farm = Farm::new(false).await;
        farm.land("builder", 1).await;
        farm.land_bare("tester", 1).await;
        farm.manifest("tester", 1, &format!("provides = ['{provides}']"));
        farm.installed(&[("builder", 1), ("tester", 1)]).await;
        farm.land("builder", 2).await;
        farm.manifest("builder", 2, &format!("consumes = ['{verdict}']"));
        farm.land_bare("tester", 2).await;
        let running = farm.start().await;
        let p = farm.tick().await;
        if held {
            assert!(p.flight.is_none());
            let why = &p.stalled["builder"];
            let named = format!("cannot tell if tester {}", version(2));
            assert!(why.starts_with(&named) && why.contains(verdict), "{why}");
        } else {
            assert!(p.flight.is_some(), "{:?} {:?}", p.stalled, p.blocked);
            assert_eq!(ordered(&p).0, "builder");
        }
        running.stop().await.unwrap();
    }
}

/// Every event but the landings.
fn no_landings() -> Vec<String> {
    let units = ["builder", "tester", "scheduler", "bridge", "deploy"];
    let events = units.map(|unit| format!("evt.{unit}.>"));
    let docs = ["deploy", "builder", "tester", "rules"].map(|unit| format!("doc.{unit}.>"));
    events.into_iter().chain(docs).collect()
}

#[tokio::test(start_paused = true)]
async fn an_order_waits_until_the_installed_versions_landing_can_be_read() {
    let farm = Farm::new(false).await;
    let start = farm.clock.now();
    // The clock was put right between the two: the later landing has the earlier time, and
    // the ID of its build is from before the other landing.
    farm.clock.advance(chrono::Duration::days(2));
    farm.land("builder", 1).await;
    farm.clock.set(start);
    farm.land("builder", 2).await;
    farm.installed(&[("builder", 2)]).await;
    let running = farm.start().await;
    farm.tick().await;
    running.stop().await.unwrap();
    without_the_landing(&farm).await;

    let running = farm.start().await;
    // The hub gives the build's record, and not the event that asked for it.
    farm.hub.reads("deploy", &no_landings());
    let waits = |p: Plan| {
        assert!(p.flight.is_none() && p.ways.is_empty());
        let why = &p.stalled["builder"];
        assert!(why.starts_with("cannot tell if "), "{why}");
    };
    waits(farm.tick().await);
    waits(farm.tick().await);
    assert!(!farm.hub.refused_reads().is_empty());
    farm.hub.reads("deploy", &["evt.lander.>".into()]);
    let p = farm.tick().await;
    assert!(p.flight.is_none());
    let why = &p.stalled["builder"];
    assert!(why.starts_with("installed is newer: "), "{why}");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_installed_build_without_a_record_waits_for_one_or_for_a_request() {
    for recorded in [true, false] {
        let farm = Farm::new(false).await;
        let event = farm.landing("builder", 3).await;
        farm.land("builder", 2).await;
        // Its landing is an earlier one, and the ID of its build does not say so.
        farm.installed(&[("builder", 3)]).await;
        farm.manifest("builder", 3, "");
        let running = farm.start().await;
        farm.tick().await;
        running.stop().await.unwrap();
        forget_landing(&farm, 3).await;

        let running = farm.start().await;
        let p = farm.tick().await;
        let why = &p.stalled["builder"];
        assert!(p.flight.is_none() && why.contains("missing doc.builder.build."));
        if recorded {
            let record = results::built("builder", &version(3), &build("builder", 3), &event);
            farm.result(record).await;
        } else {
            let line = format!("deploy override roll builder@{} --reason now", version(2));
            farm.command(&line).await.unwrap();
        }
        assert_eq!(ordered(&farm.tick().await).1, version(2));
        running.stop().await.unwrap();
    }
}

/// The set no longer knows that this version of builder landed.
async fn forget_landing(farm: &Farm, n: u32) {
    let hub = farm.as_("deploy");
    let doc = hub.doc_get(SET).await.unwrap().unwrap();
    let mut set = doc.value;
    for map in ["/landed/builder", "/places/landings/builder"] {
        let map = set.pointer_mut(map).unwrap().as_object_mut().unwrap();
        assert!(map.remove(&version(n)).is_some());
    }
    set["flight"] = Value::Null;
    hub.doc_update(SET, set, doc.revision).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_older_version_that_is_not_proven_is_no_way_back() {
    for mixed in [false, true] {
        let farm = Farm::new(false).await;
        farm.land("builder", 0).await;
        farm.manifest("builder", 1, "");
        farm.land_untested("builder", 1).await;
        farm.land("builder", 2).await;
        farm.installed(&[("builder", 2)]).await;
        let running = farm.start().await;
        farm.tick().await;
        running.stop().await.unwrap();
        without_the_landing(&farm).await;
        if mixed {
            farm.host("doc.deploy.host.other", &[("builder", 0)]).await;
        }

        let running = farm.start().await;
        let p = farm.tick().await;
        assert!(p.flight.is_none() && p.ways.is_empty(), "{:?}", p.ways);
        let why = &p.stalled["builder"];
        // Only the other host still waits for the proof.
        assert_eq!(p.blocked.is_some(), mixed, "{:?}", p.blocked);
        assert_eq!(why.starts_with("installed is newer: "), !mixed, "{why}");
        assert!(why.contains("installed is newer: "), "{why}");
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn status_knows_no_preview_before_a_look_of_this_start_and_this_hold() {
    const PENDING: &str = "Without the hold: not known yet";
    let farm = Farm::new(true).await;
    farm.land("builder", 1).await;
    farm.land("builder", 2).await;
    farm.installed(&[("builder", 1)]).await;
    let running = farm.start().await;
    let text = farm.status().await;
    assert!(text.contains(PENDING), "{text}");
    assert!(farm.tick().await.has_next());
    assert!(!farm.status().await.contains(PENDING));
    running.stop().await.unwrap();

    let running = farm.start().await;
    let text = farm.status().await;
    assert!(text.contains(PENDING), "{text}");
    farm.set("held = false");
    farm.installed(&[("builder", 2)]).await;
    assert!(farm.tick().await.would.is_none());

    // An event that is no tick begins the hold.
    farm.set("held = true");
    farm.landing("tester", 2).await;
    farm.hub
        .until(|hub| {
            let writes = hub.writes();
            let set = writes.iter().rev().find(|w| w.name == SET).unwrap();
            set.value["hold"]["held"] == true
        })
        .await;
    let text = farm.status().await;
    assert!(text.contains(PENDING), "{text}");
    assert_eq!(farm.tick().await.would, Some(Map::new()));
    assert!(farm.status().await.contains("Without the hold: no order"));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_file_that_goes_bad_at_the_start_keeps_the_hold_that_the_program_read() {
    let farm = Farm::new(true).await;
    farm.land("builder", 1).await;
    farm.land("builder", 2).await;
    farm.installed(&[("builder", 1)]).await;
    std::fs::remove_file(farm.dir.path().join("host.toml")).unwrap();
    let running = farm.start_with(true).await;
    let p = farm.tick().await;
    assert!(p.hold.held && p.hold.refused.is_some() && p.flight.is_none());
    // A later good value is the one to keep.
    farm.set("held = false");
    assert!(farm.tick().await.flight.is_some());
    farm.set("held = 'no'");
    let p = farm.tick().await;
    assert!(!p.hold.held && p.hold.refused.is_some());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_pin_of_the_readme_takes_a_unit_out_of_the_first_orders() {
    let farm = Farm::new(true).await;
    farm.land("builder", 1).await;
    farm.land("builder", 2).await;
    farm.installed(&[("builder", 1)]).await;
    let running = farm.start().await;
    assert!(farm.tick().await.has_next());

    let readme = include_str!("../../README.md");
    let (_, pin) = readme.split_once("rules set pins.UNIT '{").unwrap();
    let (pin, rest) = pin.split_once("}' --reason ").unwrap();
    assert!(rest.starts_with("TEXT"));
    let pin = format!("{{{pin}}}")
        .replace("COMMIT", &version(1))
        .replace("BUILD", &build("builder", 1))
        .replace("YYYYMMDDTHHMMSSZ", BOOT);
    let pin: Value = serde_json::from_str(&pin).unwrap();
    farm.pin("builder", pin).await;

    let p = farm.tick().await;
    assert_eq!(p.would, Some(Map::new()));
    assert_eq!(p.stalled["builder"], "builder pinned");
    let text = farm.status().await;
    assert!(text.contains("Without the hold: no order"), "{text}");
    running.stop().await.unwrap();
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Left {
    /// The hub still has the wanted landing.
    Wanted,
    Neither,
    /// Only a later copy of the wanted one, and the set does not know its place.
    Copy,
    /// The same, and still the installed one.
    CopyAndInstalled,
}

#[tokio::test(start_paused = true)]
async fn only_a_wanted_landing_at_its_first_place_can_be_the_later_one() {
    for left in [
        Left::Wanted,
        Left::Neither,
        Left::Copy,
        Left::CopyAndInstalled,
    ] {
        let farm = Farm::new(false).await;
        farm.land("builder", 1).await;
        farm.land("builder", 2).await;
        farm.installed(&[("builder", 2)]).await;
        let running = farm.start().await;
        let p = farm.tick().await;
        running.stop().await.unwrap();
        without_the_landing(&farm).await;
        let place = |n| hgl_ai_kit::Place::new("EVT", p.landing("builder", &version(n)).unwrap());
        let wanted = farm.hub.connect("deploy").read_at(&place(1)).await;
        let wanted = wanted.unwrap().unwrap();
        if left != Left::CopyAndInstalled {
            farm.hub.remove(&place(2));
        }
        if left != Left::Wanted {
            farm.hub.remove(&place(1));
        }
        if matches!(left, Left::Copy | Left::CopyAndInstalled) {
            forget_landing(&farm, 1).await;
            // The hub takes an ID again after a day.
            farm.clock.advance(chrono::Duration::days(2));
            let copy = Draft::new("evt.lander.landed", wanted.body.clone());
            let copy = copy
                .id(&wanted.env.id)
                .about(wanted.env.about.clone().unwrap());
            let copy = farm.as_("lander").publish(copy).await.unwrap();
            assert!(copy.place.seq > place(2).seq);
        }
        let running = farm.start().await;
        let p = farm.tick().await;
        let why = p.stalled.get("builder");
        assert!(p.flight.is_none() && p.ways.is_empty(), "{left:?}");
        let why = why.unwrap_or_else(|| panic!("{left:?}"));
        let said = match left {
            Left::Wanted => "the hub no longer has the installed landing at its first place",
            Left::Neither | Left::Copy => {
                "the hub does not have the wanted landing at its first place"
            }
            Left::CopyAndInstalled => "installed is newer: ",
        };
        assert!(why.contains(said), "{left:?} {why}");
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_start_that_loses_its_first_save_still_drops_the_old_preview() {
    let farm = Farm::new(true).await;
    farm.land("builder", 1).await;
    farm.land("builder", 2).await;
    farm.installed(&[("builder", 1)]).await;
    let running = farm.start().await;
    assert!(farm.tick().await.has_next());
    running.stop().await.unwrap();

    // Another process saves between the read and the save of this start.
    let gate = farm.hub.gate(&format!("get:{SET}"));
    let (running, ()) = tokio::join!(farm.start(), async {
        gate.reached().await;
        let hub = farm.as_("deploy");
        let doc = hub.doc_watch(SET).await.unwrap().next().await;
        let doc = doc.unwrap().unwrap();
        hub.doc_update(SET, doc.value, doc.revision).await.unwrap();
        gate.open();
    });
    let set = farm.as_("deploy").doc_get(SET).await.unwrap().unwrap();
    assert!(set.value["would"].is_null(), "{}", set.value["would"]);
    assert!(farm.tick().await.has_next());
    running.stop().await.unwrap();

    // The hub refuses one save.
    farm.hub.cut(SET, 0);
    let running = farm.start().await;
    let text = farm.status().await;
    assert!(text.contains("Without the hold: not known yet"), "{text}");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn no_way_back_is_named_in_the_round_that_ends_a_request() {
    let farm = Farm::new(true).await;
    farm.set("held = true\nlimits = { landings = 5 }");
    for n in [0, 1, 2] {
        farm.land("builder", n).await;
    }
    farm.installed(&[("builder", 2)]).await;
    let running = farm.start().await;
    farm.tick().await;
    running.stop().await.unwrap();
    without_the_landing(&farm).await;

    let running = farm.start().await;
    let body = json!({"unit":"builder","version":version(0),"prior":version(2)});
    let hub = farm.as_("operator");
    let draft = Draft::new("req.deploy.roll", body);
    ask(&hub, Duration::from_secs(30), draft).await.unwrap();
    let p = farm.tick().await;
    assert_eq!((p.wanted["builder"].clone(), p.asks.len()), (version(0), 1));
    // It waits for longer than it may, and the target is the older landing again.
    farm.clock.advance(chrono::Duration::days(30));
    let p = farm.tick().await;
    assert_eq!((p.wanted["builder"].clone(), p.asks.len()), (version(1), 0));
    let why = &p.stalled["builder"];
    assert!(why.starts_with("installed is newer: "), "{why}");
    assert!(p.ways.is_empty(), "{:?}", p.ways);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_newer_host_is_named_beside_the_order_or_the_fault_of_another() {
    // The other host comes before the newer one, or after it.
    for other in ["a", "z"] {
        for pinned in [false, true] {
            let farm = Farm::new(true).await;
            for n in [0, 1, 2] {
                farm.land("builder", n).await;
            }
            farm.installed(&[("builder", 2)]).await;
            let running = farm.start().await;
            farm.tick().await;
            running.stop().await.unwrap();
            without_the_landing(&farm).await;
            let key = format!("doc.deploy.host.{other}");
            farm.host(&key, &[("builder", 0)]).await;
            if pinned {
                let pin = json!({"version":version(0),"reason":"hold","by":"operator","at":BOOT});
                farm.pin("builder", pin).await;
            }

            let running = farm.start().await;
            let p = farm.tick().await;
            let why = &p.stalled["builder"];
            assert!(why.contains("installed is newer: "), "{why}");
            assert_eq!(why.starts_with("builder pinned. "), pinned, "{why}");
            assert_eq!(p.has_next(), !pinned);
            if !pinned {
                assert_eq!(p.would.as_ref().unwrap()["builder"].host, other);
            }
            assert!(p.ways.is_empty(), "{:?}", p.ways);
            running.stop().await.unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn each_host_that_keeps_its_version_is_named_whatever_their_order() {
    // Version 3 has no known landing, 2 is newer than the wanted 1, and 0 can roll.
    for hosts in [["a", "b", "c"], ["c", "b", "a"], ["b", "c", "a"]] {
        for proven in [true, false] {
            let farm = Farm::new(true).await;
            farm.land("builder", 0).await;
            farm.manifest("builder", 1, "");
            if proven {
                farm.land("builder", 1).await;
            } else {
                farm.land_untested("builder", 1).await;
            }
            farm.land("builder", 2).await;
            farm.installed(&[("builder", 2)]).await;
            let running = farm.start().await;
            farm.tick().await;
            running.stop().await.unwrap();
            without_the_landing(&farm).await;
            for (host, n) in hosts.iter().zip([3, 2, 0]) {
                let key = format!("doc.deploy.host.{host}");
                farm.host(&key, &[("builder", n)]).await;
            }

            let running = farm.start().await;
            let p = farm.tick().await;
            let why = &p.stalled["builder"];
            let [unknown, newer, _] = hosts;
            for part in [
                format!("installed is newer: {} on {newer} ", version(2)),
                format!("installed is newer: {} on demo ", version(2)),
                format!("cannot tell if {} on {unknown} ", version(3)),
            ] {
                assert!(why.contains(&part), "{part}: {why}");
            }
            assert_eq!(p.has_next(), proven, "{why}");
            assert!(p.ways.is_empty(), "{:?}", p.ways);
            running.stop().await.unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_set_that_the_service_cannot_read_keeps_no_old_preview() {
    let farm = Farm::new(true).await;
    farm.land("builder", 1).await;
    farm.land("builder", 2).await;
    farm.installed(&[("builder", 1)]).await;
    let running = farm.start().await;
    assert!(farm.tick().await.has_next());
    running.stop().await.unwrap();
    let hub = farm.as_("deploy");
    let mut doc = hub.doc_get(SET).await.unwrap().unwrap();
    doc.value["orders"] = json!("many");
    hub.doc_update(SET, doc.value, doc.revision).await.unwrap();
    assert!(Plan::load(&hub).await.is_err());

    let running = farm.start().await;
    let set = hub.doc_get(SET).await.unwrap().unwrap().value;
    assert!(set["would"].is_null());
    // The rest is as it was, for who repairs it.
    assert_eq!(set["orders"], "many");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_place_in_an_earlier_event_stream_makes_no_version_newer() {
    let farm = Farm::new(false).await;
    for _ in 0..10 {
        farm.landing("tester", 3).await;
    }
    farm.land("builder", 1).await;
    farm.installed(&[("builder", 1)]).await;
    let running = farm.start().await;
    let old = farm.tick().await;
    running.stop().await.unwrap();

    farm.hub.remake_stream("EVT");
    farm.land("builder", 2).await;
    farm.installed(&[("builder", 2)]).await;
    // Other landings take the old places, up to that of the last tick.
    for _ in 0..old.seq {
        farm.landing("tester", 3).await;
    }
    let running = farm.start().await;
    let p = farm.tick().await;
    let place = |n| p.landing("builder", &version(n)).unwrap();
    assert!(place(1) > place(2) && p.wanted["builder"] == version(1));
    assert!(p.flight.is_none() && p.ways.is_empty());
    let why = &p.stalled["builder"];
    assert!(why.starts_with("installed is newer: "), "{why}");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn another_attempt_at_a_build_has_the_place_of_the_first_one() {
    for named in [true, false] {
        let farm = Farm::new(false).await;
        farm.land("builder", 1).await;
        farm.manifest("builder", 2, "");
        let landing = farm.landing("builder", 2).await;
        // As the builder writes it: only the first attempt has the place. The set does not
        // know that one.
        let hub = farm.as_("builder");
        let key = |build: &str| format!("doc.builder.build.{build}");
        let first = build("builder", 2);
        let mut record = results::built("builder", &version(2), &first, &landing);
        results::take(&farm.as_("lander"), &mut record).await;
        hub.doc_create(&key(&first), record).await.unwrap();
        let mut doc = hub.doc_get(&key(&first)).await.unwrap().unwrap();
        let again = "20261218-190000-2b3c4d";
        let mut retry = doc.value.clone();
        retry["id"] = json!(again);
        retry["retry_of"] = json!(first);
        retry.as_object_mut().unwrap().remove("landing_seq");
        let sent = results::sent(&retry);
        hub.doc_create(&key(again), retry).await.unwrap();
        let draft = Draft::new("evt.builder.built", sent.body);
        hub.publish(draft).await.unwrap();
        let run = results::tested("builder", &version(2), again, "20261218-191000-9c04ee");
        farm.result(run).await;
        if !named {
            // An older builder recorded no place at all.
            doc.value.as_object_mut().unwrap().remove("landing_seq");
            hub.doc_update(&key(&first), doc.value, doc.revision)
                .await
                .unwrap();
        }
        farm.installed(&[("builder", 1)]).await;
        let running = farm.start().await;
        let p = farm.tick().await;
        if named {
            assert_eq!(ordered(&p).3, again);
        } else {
            let why = &p.stalled["builder"];
            assert!(
                p.flight.is_none() && why.starts_with("cannot tell if "),
                "{why}"
            );
        }
        running.stop().await.unwrap();
    }
}
