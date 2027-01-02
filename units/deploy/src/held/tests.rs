//! A service on a hub in memory, with a history that was there before it started.
use super::*;
use futures::{FutureExt, StreamExt};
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
    /// `main` after each landing. One that is given again is where it was.
    main: Mutex<Vec<String>>,
}

impl Farm {
    async fn new(held: bool) -> Self {
        let (hub, clock) = MemoryHub::scripted();
        let farm = Self {
            hub,
            clock,
            dir: tempfile::tempdir().unwrap(),
            installer: Arc::default(),
            main: Mutex::new(vec!["f".repeat(40)]),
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
    /// The host has carried out the order.
    async fn completed(&self, p: &Plan) {
        let op = p.flight.as_ref().unwrap().op();
        let hub = self.as_("deploy");
        let key = format!("doc.deploy.host.{}", op.host);
        let doc = hub.doc_get(&key).await.unwrap().unwrap();
        let mut host: Host = serde_json::from_value(doc.value).unwrap();
        let r = host.units.get_mut(&op.unit).unwrap();
        r.prior = r.installed.replace(op.version.clone());
        r.prior_build = Some(std::mem::replace(&mut r.build, op.build.clone()));
        r.completed = Some(p.flight.as_ref().unwrap().id().into());
        put(&hub, &key, json!(host), doc.revision).await.unwrap();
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
        self.passes(unit, n).await;
    }
    /// The release tests of its build.
    async fn passes(&self, unit: &str, n: u32) {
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
    /// The owner merges by hand, and the lander does not know what `main` was before.
    async fn gap(&self, n: u32) {
        let mut body = example("lander/evt.lander.landed.v1.examples/ok/by-rules");
        let head = version(n);
        let mut landed = body["body"].take();
        landed["mark"] = json!("owner");
        landed["units"] = json!([]);
        landed["merge"] = json!({"merge_commit":head,"resulting_main":head});
        let schemas = Schemas::built().unwrap();
        schemas.check("evt.lander.landed.v1", &landed).unwrap();
        let draft = Draft::new("evt.lander.landed", landed);
        let draft = draft.about(serde_json::from_value(body["env"]["about"].take()).unwrap());
        self.as_("lander").publish(draft).await.unwrap();
        self.main.lock().unwrap().push(head);
    }
    /// The hub gives this event once more, with its ID and body.
    async fn again(&self, m: &Message) -> u64 {
        let copy = Draft::new("evt.lander.landed", m.body.clone());
        let copy = copy.id(&m.env.id).about(m.env.about.clone().unwrap());
        let place = self.as_("lander").publish(copy).await.unwrap().place;
        assert_ne!(place, m.place);
        place.seq
    }
    async fn landing_at(&self, unit: &str, n: u32) -> hgl_ai_kit::SendReceipt {
        let rows = json!([{"unit":unit,"platforms":[PLATFORM]}]);
        let previous = {
            let (mut main, head) = (self.main.lock().unwrap(), version(n));
            let at = main.iter().position(|known| *known == head);
            let at = at.unwrap_or_else(|| {
                main.push(head);
                main.len() - 1
            });
            main[at - 1].clone()
        };
        let (body, about) = results::landed(&previous, &version(n), rows);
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

#[tokio::test(start_paused = true)]
async fn a_gap_in_the_landings_waits_for_a_request() {
    // Neither the older version goes, nor the newer one.
    for (installed, wanted) in [(1, 2), (2, 1)] {
        let farm = Farm::new(false).await;
        farm.land("builder", 1).await;
        farm.gap(7).await;
        farm.land("builder", 2).await;
        farm.installed(&[("builder", installed)]).await;
        let running = farm.start().await;
        farm.tick().await;
        running.stop().await.unwrap();
        if wanted == 1 {
            without_the_landing(&farm).await;
        }

        let running = farm.start().await;
        let p = farm.tick().await;
        assert_eq!(p.wanted["builder"], version(wanted));
        assert!(p.flight.is_none() && p.ways.is_empty(), "{:?}", p.ways);
        let why = &p.stalled["builder"];
        assert!(why.starts_with("cannot tell if "), "{why}");
        assert!(why.contains("do not connect the two"), "{why}");
        let line = format!(
            "deploy override roll builder@{} --reason now",
            version(wanted)
        );
        farm.command(&line).await.unwrap();
        assert_eq!(ordered(&farm.tick().await).1, version(wanted));
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn an_installed_build_without_a_record_waits_for_one_or_for_a_request() {
    for recorded in [true, false] {
        let farm = Farm::new(false).await;
        // The version is an earlier commit than its landing, and only its build says so.
        let event = farm.landing("builder", 3).await;
        farm.land("builder", 2).await;
        farm.installed(&[("builder", 9)]).await;
        // The archive has the landing, never the version's own commit.
        farm.manifest("builder", 3, "");
        let running = farm.start().await;
        let p = farm.tick().await;
        let why = &p.stalled["builder"];
        assert!(p.flight.is_none() && why.contains("missing doc.builder.build."));
        if recorded {
            let id = build("builder", 9);
            let mut record = results::built("builder", &version(3), &id, &event);
            record["version"] = json!(version(9));
            let hub = farm.as_("builder");
            let key = format!("doc.builder.build.{id}");
            hub.doc_create(&key, record).await.unwrap();
        } else {
            let line = format!("deploy override roll builder@{} --reason now", version(2));
            farm.command(&line).await.unwrap();
        }
        let p = farm.tick().await;
        assert_eq!(ordered(&p).1, version(2));
        if recorded {
            assert_eq!(p.heads["builder"][&version(9)], version(3));
        }
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_set_without_steps_takes_them_from_the_wanted_landing_alone() {
    let farm = Farm::new(true).await;
    farm.landing("builder", 1).await;
    farm.manifest("builder", 1, "");
    farm.land("builder", 2).await;
    // Its build has no record.
    farm.installed(&[("builder", 1)]).await;
    let running = farm.start().await;
    farm.tick().await;
    running.stop().await.unwrap();
    // As an older service left it.
    let hub = farm.as_("deploy");
    let mut set = hub.doc_get(SET).await.unwrap().unwrap();
    assert!(set.value.as_object_mut().unwrap().remove("line").is_some());
    hub.doc_update(SET, set.value, set.revision).await.unwrap();

    farm.set("held = false");
    let running = farm.start().await;
    assert_eq!(ordered(&farm.tick().await).1, version(2));
    running.stop().await.unwrap();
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

async fn stays_newer(farm: &Farm, built: bool) {
    let running = farm.start().await;
    let p = farm.tick().await;
    // By its place, the older one landed last.
    assert_eq!(p.wanted["builder"], version(1));
    assert!(p.landing("builder", &version(1)) > p.landing("builder", &version(2)));
    assert!(
        p.flight.is_none() && p.ways.is_empty(),
        "{built} {:?}",
        p.ways
    );
    let why = &p.stalled["builder"];
    assert!(why.starts_with("installed is newer: "), "{built} {why}");
    assert_eq!(json!(p.health)["behind"], json!({}), "{built}");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_builder_that_first_takes_a_copy_makes_no_version_newer() {
    for built in [true, false] {
        let farm = Farm::new(false).await;
        farm.manifest("builder", 1, "");
        let first = farm.landing_at("builder", 1).await;
        farm.land("builder", 2).await;
        farm.installed(&[("builder", 2)]).await;
        let hub = farm.as_("deploy");
        let landed = hub.read_at(&first.place).await.unwrap().unwrap();
        // The builder missed that one. The hub takes an ID again after a day.
        farm.hub.remove(&first.place);
        farm.clock.advance(chrono::Duration::days(2));
        let copy = farm.again(&landed).await;
        if built {
            let id = build("builder", 1);
            let mut record = results::built("builder", &version(1), &id, &first.id);
            record["landing_seq"] = json!(copy);
            // As the builder does, its event leaves the place out.
            let event = results::sent(&record).body;
            assert!(event["landing_seq"].is_null());
            let hub = farm.as_("builder");
            let key = format!("doc.builder.build.{id}");
            hub.doc_create(&key, record).await.unwrap();
            let event = Draft::new("evt.builder.built", event);
            hub.publish(event).await.unwrap();
            farm.passes("builder", 1).await;
        }
        stays_newer(&farm, built).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_landing_at_its_old_place_in_a_new_stream_makes_no_version_newer() {
    for built in [true, false] {
        let farm = Farm::new(false).await;
        for _ in 0..10 {
            farm.landing("tester", 3).await;
        }
        farm.manifest("builder", 1, "");
        let first = farm.landing_at("builder", 1).await;
        if built {
            let id = build("builder", 1);
            let record = results::built("builder", &version(1), &id, &first.id);
            farm.result(record).await;
            farm.passes("builder", 1).await;
        }
        farm.installed(&[("builder", 1)]).await;
        let landed = farm.as_("deploy").read_at(&first.place).await;
        let landed = landed.unwrap().unwrap();
        let running = farm.start().await;
        let old = farm.tick().await;
        running.stop().await.unwrap();

        farm.hub.remake_stream("EVT");
        farm.land("builder", 2).await;
        farm.installed(&[("builder", 2)]).await;
        let mut next = farm.landing_at("tester", 3).await.place.seq + 1;
        while next < first.place.seq {
            next = farm.landing_at("tester", 3).await.place.seq + 1;
        }
        let copy = Draft::new("evt.lander.landed", landed.body.clone());
        let copy = copy
            .id(&landed.env.id)
            .about(landed.env.about.clone().unwrap());
        let copy = farm.as_("lander").publish(copy).await.unwrap();
        assert_eq!(copy.place, first.place);
        // A tick counts from a later place than that of the last one.
        for _ in 0..old.seq {
            farm.landing("tester", 3).await;
        }
        stays_newer(&farm, built).await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_unbuilt_version_of_unknown_age_makes_no_installed_one_newer() {
    let farm = Farm::new(false).await;
    for _ in 0..10 {
        farm.landing("tester", 3).await;
    }
    farm.land("builder", 1).await;
    farm.gap(7).await;
    farm.installed(&[("builder", 1)]).await;
    let running = farm.start().await;
    let p = farm.tick().await;
    running.stop().await.unwrap();

    // Only the record of a package gave its place, so it is not wanted by itself.
    let hub = farm.as_("deploy");
    let mut set = hub.doc_get(SET).await.unwrap().unwrap();
    set.value["places"]["found"] = json!({"builder":[version(1)]});
    set.value["landed"]["builder"] = json!({});
    hub.doc_update(SET, set.value, set.revision).await.unwrap();

    // The later landing has a lower place, in a new stream.
    farm.hub.remake_stream("EVT");
    let new = farm.landing_at("builder", 2).await.place.seq;
    assert!(new < p.landing("builder", &version(1)).unwrap());
    // A tick counts from a later place than that of the last one.
    for _ in 0..p.seq {
        farm.landing("tester", 3).await;
    }
    let running = farm.start().await;
    let p = farm.tick().await;
    assert_eq!(p.wanted["builder"], version(2));
    assert!(p.flight.is_none());
    let said = json!([p.stalled, p.blocked]).to_string();
    assert!(!said.contains("installed is newer"), "{said}");
    // It still counts as behind.
    assert_ne!(json!(p.health)["behind"], json!({}));
    running.stop().await.unwrap();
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
    for request in ["none", "satisfied", "completed"] {
        let by_request = request == "completed";
        let farm = Farm::new(false).await;
        farm.land("tester", 3).await;
        for _ in 0..10 {
            farm.landing("tester", 3).await;
        }
        farm.land("builder", 1).await;
        farm.installed(&[("builder", 1)]).await;
        if by_request {
            farm.land("builder", 4).await;
            farm.installed(&[("builder", 4)]).await;
        }
        let running = farm.start().await;
        let mut old = farm.tick().await;
        if by_request {
            // The only host goes back, and the request ends with that.
            let body = json!({"unit":"builder","version":version(1),"prior":version(4)});
            let draft = Draft::new("req.deploy.roll", body);
            let hub = farm.as_("operator");
            ask(&hub, Duration::from_secs(30), draft).await.unwrap();
            let p = farm.tick().await;
            assert_eq!(ordered(&p).1, version(1));
            farm.completed(&p).await;
            old = farm.tick().await;
            assert!(old.flight.is_none() && old.asks.is_empty());
            assert_eq!(old.roll_of("builder").unwrap().0, version(1));
        }
        if request == "satisfied" {
            // The only host has that version, so the request ends in the round that takes it.
            let body = json!({"unit":"builder","version":version(1)});
            let draft = Draft::new("req.deploy.roll", body);
            let hub = farm.as_("operator");
            ask(&hub, Duration::from_secs(30), draft).await.unwrap();
            old = farm.tick().await;
            assert!(old.flight.is_none() && old.asks.is_empty());
            assert_eq!(old.roll_of("builder").unwrap().0, version(1));
        }
        running.stop().await.unwrap();

        farm.hub.remake_stream("EVT");
        farm.land("builder", 2).await;
        farm.installed(&[("builder", 2), ("tester", 3)]).await;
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
        if by_request {
            // Another request has its turn first, and it needs no order. This one is about
            // a version that the host no longer has.
            let hub = farm.as_("operator");
            for (id, body) in [
                ("a", json!({"unit":"tester","version":version(3)})),
                (
                    "b",
                    json!({"unit":"builder","version":version(1),"prior":version(4)}),
                ),
            ] {
                let draft = Draft::new("req.deploy.roll", body).id(id);
                ask(&hub, Duration::from_secs(30), draft).await.unwrap();
            }
            let p = farm.tick().await;
            assert!(p.flight.is_none() && !p.asks.contains_key("a"));
            assert!(p.asks["b"].set_at.is_none());
            let why = &p.stalled["builder"];
            assert!(why.starts_with("installed is newer: "), "{why}");
            let p = farm.tick().await;
            assert_eq!(p.closed.last().unwrap().reason, "wrong prior version");
            assert!(p.flight.is_none() && farm.tick().await.flight.is_none());
        }
        running.stop().await.unwrap();
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Ends {
    /// It waited for too long.
    Expired,
    /// The same, and another request for that version names a prior one that no host has.
    Refused,
    /// It finds another version than it names.
    WrongPrior,
}

#[tokio::test(start_paused = true)]
async fn a_request_that_ended_takes_back_only_the_prior_version_that_it_named() {
    const OTHER: &str = "doc.deploy.host.other";
    const LIMITS: &str = "limits = { landings = 5 }";
    for (ends, left) in [
        (Ends::Expired, 4),
        (Ends::Expired, 2),
        (Ends::Refused, 4),
        (Ends::Refused, 2),
        (Ends::WrongPrior, 4),
        (Ends::WrongPrior, 2),
    ] {
        let farm = Farm::new(false).await;
        farm.set(LIMITS);
        for n in [1, 2, 4] {
            farm.land("builder", n).await;
        }
        farm.installed(&[("builder", 4)]).await;
        farm.host(OTHER, &[("builder", 4)]).await;
        let running = farm.start().await;
        farm.tick().await;
        let hub = farm.as_("operator");
        let request = async |prior| {
            let body = json!({"unit":"builder","version":version(1),"prior":version(prior)});
            let draft = Draft::new("req.deploy.roll", body);
            ask(&hub, Duration::from_secs(30), draft).await.unwrap();
        };
        request(4).await;
        let p = farm.tick().await;
        assert_eq!((ordered(&p).1, ordered(&p).2), (&*version(1), "demo"));
        farm.completed(&p).await;
        farm.set(&format!("held = true\n{LIMITS}"));
        if ends == Ends::WrongPrior {
            farm.host(OTHER, &[("builder", 2)]).await;
        } else {
            let p = farm.tick().await;
            assert!(p.asks.values().all(|r| r.adopted) && p.asks.len() == 1);
            farm.clock.advance(chrono::Duration::days(30));
        }
        let mut p = farm.tick().await;
        assert!(p.asks.is_empty() && p.closed.len() == 1, "{ends:?}");
        if ends == Ends::Refused {
            // Not the version of any host.
            request(3).await;
            p = farm.tick().await;
            assert!(p.asks.is_empty() && p.closed.len() == 2);
        }
        let last = p.closed.last().unwrap();
        let wrong = last.reason == "wrong prior version";
        assert_eq!(wrong, ends != Ends::Expired, "{}", last.reason);

        farm.host(OTHER, &[("builder", left)]).await;
        farm.set(LIMITS);
        let p = farm.tick().await;
        assert_eq!(p.wanted["builder"], version(1));
        if left == 4 {
            assert_eq!((ordered(&p).1, ordered(&p).2), (&*version(1), "other"));
        } else {
            assert!(p.flight.is_none(), "{ends:?}");
            let why = &p.stalled["builder"];
            assert!(why.starts_with("installed is newer: "), "{ends:?} {why}");
        }
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn requests_that_end_together_leave_the_prior_version_of_the_last_roll() {
    const LIMITS: &str = "limits = { landings = 5 }";
    const THIRD: &str = "doc.deploy.host.third";
    // A third request can come once the second one has ended, and move no host.
    for (left, third) in [(4, false), (2, false), (4, true), (2, true)] {
        let farm = Farm::new(false).await;
        let hold = || farm.set(&format!("held = true\n{LIMITS}"));
        farm.set(LIMITS);
        for n in [1, 2, 4] {
            farm.land("builder", n).await;
        }
        for host in [HOST, "doc.deploy.host.other", THIRD] {
            farm.host(host, &[("builder", 4)]).await;
        }
        let running = farm.start().await;
        farm.tick().await;
        let hub = farm.as_("operator");
        let request = async |id: &str, body| {
            let draft = Draft::new("req.deploy.roll", body).id(id);
            ask(&hub, Duration::from_secs(30), draft).await.unwrap();
        };
        request("z", json!({"unit":"builder","version":version(1)})).await;
        let p = farm.tick().await;
        assert_eq!(ordered(&p).2, "demo");
        farm.completed(&p).await;
        hold();
        let body = json!({"unit":"builder","version":version(1),"prior":version(4)});
        request("a", body).await;
        let p = farm.tick().await;
        assert!(p.asks["a"].set_at > p.asks["z"].set_at);
        farm.set(LIMITS);
        let p = farm.tick().await;
        assert_eq!(ordered(&p).2, "other");
        farm.completed(&p).await;
        hold();
        let p = farm.tick().await;
        assert!(p.asks["a"].adopted && p.asks["z"].adopted);
        let last = p.roll_of("builder").cloned();
        if third {
            farm.host(THIRD, &[("builder", 2)]).await;
            let p = farm.tick().await;
            assert!(p.asks.keys().eq(["z"]), "the prior version is wrong");
            farm.host(THIRD, &[("builder", 4)]).await;
            let body = json!({"unit":"builder","version":version(1),"prior":version(4)});
            request("b", body).await;
            let p = farm.tick().await;
            assert!(p.asks["b"].set_at > last.as_ref().map(|(_, at)| *at));
            assert!(!p.asks["b"].adopted);
        }
        farm.clock.advance(chrono::Duration::days(30));
        let p = farm.tick().await;
        assert!(p.asks.is_empty() && p.closed.len() == 2 + usize::from(third));
        assert_eq!(p.roll_of("builder"), last.as_ref());
        assert_eq!(p.prior_of("builder"), Some(&version(4)));

        farm.host(THIRD, &[("builder", left)]).await;
        farm.set(LIMITS);
        let p = farm.tick().await;
        if left == 4 {
            assert_eq!(ordered(&p).2, "third");
        } else {
            assert!(p.flight.is_none());
            let why = &p.stalled["builder"];
            assert!(why.starts_with("installed is newer: "), "{why}");
        }
        running.stop().await.unwrap();
    }
}

#[test]
fn the_last_roll_keeps_its_own_prior_version_whichever_request_ends_first() {
    // The first request has moved a host. The second one did too, or it did not.
    for (first, second) in [("a", "z"), ("z", "a")] {
        for (one, two) in [(None, Some(4)), (Some(4), None), (Some(4), Some(3))] {
            for moved in [true, false] {
                let mut p = Plan::default();
                let platforms = Map::from([(version(1), vec![PLATFORM.into()])]);
                p.landed.insert("builder".into(), platforms);
                for (id, seq, prior, adopted) in [(first, 5, one, true), (second, 7, two, moved)] {
                    let roll = proof::Roll {
                        unit: "builder".into(),
                        version: version(1),
                        prior: prior.map(version),
                        since: BOOT.into(),
                        ..Default::default()
                    };
                    p.asks.insert(id.into(), roll);
                    p.seq = seq;
                    p.set_target(id);
                    p.asks.get_mut(id).unwrap().adopted = adopted;
                }
                let now = parse_stamp(BOOT).unwrap() + chrono::Duration::days(30);
                p.close_requests(&Map::new(), now);
                assert!(p.asks.is_empty() && p.closed[0].id == "a");
                // One that moved no host leaves the roll before it.
                let (last, at) = if moved { (two, 7) } else { (one, 5) };
                assert_eq!(p.roll_of("builder"), Some(&(version(1), at)));
                for n in [2, 3, 4] {
                    let goes = p.rolling("builder", &version(1), &version(n));
                    let named = last.is_none_or(|last| last == n);
                    assert_eq!(goes, named, "{first} {one:?} {two:?} {moved} {n}");
                }
                // A landing between the two is given late, as by `unskip`.
                let rows = json!([{"unit":"builder","platforms":[PLATFORM]}]);
                let (body, about) = results::landed(&version(1), &version(2), rows);
                let env = json!({"id":"late","kind":"evt.lander.landed","v":1,"time":BOOT,
                    "sender":"lander","about":about});
                let landing = Message {
                    env: serde_json::from_value(env).unwrap(),
                    body,
                    place: hgl_ai_kit::Place::new("EVT", 6),
                };
                p.ingest(&landing, "hgl-ai");
                let wanted = version(if moved { 1 } else { 2 });
                assert_eq!(p.wanted["builder"], wanted, "{first} {moved}");
            }
        }
    }
}

#[test]
fn a_roll_goes_back_to_the_last_request_that_still_waits() {
    for order in [["c", "b"], ["b", "c"]] {
        let mut p = Plan::default();
        for (id, seq, prior) in [("a", 5, Some(4)), ("b", 6, None), ("c", 7, Some(3))] {
            let roll = proof::Roll {
                unit: "builder".into(),
                version: version(1),
                prior: prior.map(version),
                ..Default::default()
            };
            p.asks.insert(id.into(), roll);
            p.seq = seq;
            p.set_target(id);
        }
        // Two end and moved no host. Then the first one moves one, and ends.
        for id in order {
            p.close(id, "late", "now");
            let last = p.asks.values().max_by_key(|r| r.set_at).unwrap();
            assert_eq!(p.prior_of("builder"), last.prior.as_ref(), "{id}");
            assert_eq!(p.roll_of("builder").map(|(_, at)| *at), last.set_at);
        }
        p.asks.get_mut("a").unwrap().adopted = true;
        p.close("a", "late", "now");
        let goes = |n| p.rolling("builder", &version(1), &version(n));
        assert_eq!([2, 3, 4].map(goes), [false, false, true], "{order:?}");
    }
}

#[test]
fn a_roll_that_comes_back_still_names_what_it_was_to_replace() {
    let mut p = Plan {
        seq: 7,
        ..Default::default()
    };
    p.set_roll("builder", Some((version(1), 5)), Some(version(4)));
    let rolls = |p: &Plan, n| p.rolling("builder", &version(1), &version(n));
    for (wanted, prior) in [(0, None), (1, None), (1, Some(3))] {
        let roll = proof::Roll {
            unit: "builder".into(),
            version: version(wanted),
            prior: prior.map(version),
            ..Default::default()
        };
        p.asks.insert("later".into(), roll);
        p.set_target("later");
        assert_eq!(rolls(&p, 2), wanted == 1 && prior.is_none());
        // It moved no host.
        p.close("later", "late", "now");
        assert!(rolls(&p, 4) && !rolls(&p, 2), "{wanted} {prior:?}");
    }
}

#[test]
fn a_roll_takes_a_newer_host_back_until_every_host_has_had_it() {
    let hosts = |all: &[u32]| {
        let host = |(at, n): (usize, &u32)| {
            let mut r = Record {
                build: build("builder", *n),
                ..Default::default()
            };
            r.installed = Some(version(*n));
            let units = Map::from([("builder".into(), r)]);
            let host = Host {
                units,
                ..Default::default()
            };
            (at.to_string(), host)
        };
        all.iter().enumerate().map(host).collect::<Map<_, _>>()
    };
    let mut p = Plan::default();
    p.set_roll("builder", Some((version(1), 5)), None);
    let newer = |p: &Plan| p.keeps("builder", Some(&version(2)), "", &version(1));
    for some in [&[][..], &[1, 2]] {
        p.finish_rolls(&hosts(some));
        assert!(!newer(&p), "{some:?}");
    }
    p.finish_rolls(&hosts(&[1, 1]));
    assert!(newer(&p));
    // Another request, though no event came since. It waits, and then it is withdrawn.
    let roll = proof::Roll {
        unit: "builder".into(),
        version: version(1),
        ..Default::default()
    };
    p.asks.insert("again".into(), roll);
    // Nobody has compared its prior version yet.
    assert!(newer(&p));
    for (prior, stays) in [(None, false), (Some(2), false), (Some(4), true)] {
        let roll = p.asks.get_mut("again").unwrap();
        (roll.set_at, roll.prior) = (Some(5), prior.map(version));
        assert_eq!(newer(&p), stays, "{prior:?}");
    }
    p.asks.clear();
    assert!(newer(&p));
    // A later one that ends without its roll leaves the finished one as it was.
    p.set_roll("builder", Some((version(0), 9)), None);
    p.set_roll("builder", Some((version(1), 5)), None);
    assert!(newer(&p));
    p.set_roll("builder", Some((version(1), 9)), None);
    assert!(!newer(&p));
    p.set_roll("builder", Some((version(1), 9)), Some(version(4)));
    assert!(newer(&p));
}

#[tokio::test(start_paused = true)]
async fn a_retry_of_a_build_that_did_not_run_rolls() {
    let farm = Farm::new(false).await;
    farm.land("builder", 1).await;
    farm.installed(&[("builder", 1)]).await;
    farm.manifest("builder", 2, "");
    let landing = farm.landing("builder", 2).await;
    // As the builder writes it where no builder could take it: no version is known.
    let first = build("builder", 2);
    let passed = results::built("builder", &version(2), &first, &landing);
    let mut missed = json!({"status":"not-run","not_run_cause":"no-builder",
        "reason":"no eligible builder","steps":[],"log_dir":"","builder_job":true});
    for key in [
        "v",
        "repo",
        "id",
        "unit",
        "purpose",
        "host",
        "platform",
        "arch",
        "executor",
        "head",
        "started_at",
        "ended_at",
        "asked",
    ] {
        missed[key] = passed[key].clone();
    }
    results::take(&farm.as_("lander"), &mut missed).await;
    assert!(missed["landing_seq"].is_u64() && missed["version"].is_null());
    let schemas = Schemas::built().unwrap();
    schemas.check("doc.builder.build.v2", &missed).unwrap();
    let hub = farm.as_("builder");
    let event = Draft::new("evt.builder.not_run", results::sent(&missed).body);
    let key = |id: &str| format!("doc.builder.build.{id}");
    hub.doc_create(&key(&first), missed).await.unwrap();
    hub.publish(event).await.unwrap();

    // The other attempt has no place.
    let again = "20261218-190000-2b3c4d";
    let mut retry = results::built("builder", &version(2), again, &landing);
    retry["retry_of"] = json!(first);
    let event = Draft::new("evt.builder.built", results::sent(&retry).body);
    schemas.check("doc.builder.build.v2", &retry).unwrap();
    hub.doc_create(&key(again), retry).await.unwrap();
    hub.publish(event).await.unwrap();
    let run = results::tested("builder", &version(2), again, "20261218-191000-9c04ee");
    farm.result(run).await;
    let running = farm.start().await;
    assert_eq!(ordered(&farm.tick().await).3, again);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn each_round_writes_unit_conclusions_across_waiting_rolling_and_rolled() {
    let farm = Farm::new(false).await;
    farm.land("builder", 1).await;
    farm.host(HOST, &[("builder", 1)]).await;
    farm.host("doc.deploy.host.other", &[("builder", 1)]).await;
    let running = farm.start().await;

    let read = |unit: &str| {
        let hub = farm.as_("deploy");
        let key = format!("doc.deploy.unit.{unit}");
        async move {
            let doc = hub.doc_get(&key).await.unwrap().unwrap();
            Schemas::built()
                .unwrap()
                .check("doc.deploy.unit.v1", &doc.value)
                .unwrap();
            serde_json::from_value::<UnitConclusion>(doc.value).unwrap()
        }
    };

    // Initially both hosts are on version 1 -> rolled.
    farm.tick().await;
    let doc = read("builder").await;
    assert_eq!(doc.state, RollState::Rolled);
    assert_eq!(doc.wanted.as_deref(), Some(version(1).as_str()));
    assert_eq!(doc.hosts["demo"].state, RollState::Rolled);
    assert_eq!(doc.hosts["other"].state, RollState::Rolled);

    // Land version 2 without release tests -> waiting for release tests.
    farm.manifest("builder", 2, "");
    farm.land_untested("builder", 2).await;
    farm.tick().await;
    let doc = read("builder").await;
    assert_eq!(doc.state, RollState::Waiting);
    assert_eq!(doc.wanted.as_deref(), Some(version(2).as_str()));
    assert!(
        doc.reason
            .as_deref()
            .is_some_and(|r| r.contains("waiting for release tests"))
    );

    // Release tests pass -> demo starts rolling, other waits for demo.
    farm.passes("builder", 2).await;
    let plan = farm.tick().await;
    let first_order = plan.flight.as_ref().unwrap().id().to_owned();
    let doc = read("builder").await;
    assert_eq!(doc.state, RollState::Rolling);
    assert_eq!(doc.order.as_deref(), Some(first_order.as_str()));
    assert_eq!(doc.hosts["demo"].state, RollState::Rolling);
    assert_eq!(
        doc.hosts["demo"].order.as_deref(),
        Some(first_order.as_str())
    );
    assert_eq!(doc.hosts["other"].state, RollState::Waiting);
    assert_eq!(
        doc.hosts["other"].reason.as_deref(),
        Some("waiting for demo")
    );

    // demo finishes -> demo is rolled, other starts rolling.
    farm.completed(&plan).await;
    let plan = farm.tick().await;
    let second_order = plan.flight.as_ref().unwrap().id().to_owned();
    let doc = read("builder").await;
    assert_eq!(doc.state, RollState::Rolling);
    assert_eq!(doc.order.as_deref(), Some(second_order.as_str()));
    assert_eq!(doc.hosts["demo"].state, RollState::Rolled);
    assert_eq!(doc.hosts["other"].state, RollState::Rolling);

    // other finishes -> both hosts and unit are rolled.
    farm.completed(&plan).await;
    farm.tick().await;
    let doc = read("builder").await;
    assert_eq!(doc.state, RollState::Rolled);
    assert!(doc.reason.is_none() && doc.way.is_none() && doc.order.is_none());
    assert_eq!(doc.hosts["demo"].state, RollState::Rolled);
    assert_eq!(doc.hosts["other"].state, RollState::Rolled);

    running.stop().await.unwrap();
}
