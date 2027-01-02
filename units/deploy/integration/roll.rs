//! Real service loop with the builder, tester and rules played from examples.
use anyhow::Result;
use futures::StreamExt;
use hgl_ai_deploy::{
    Deploy, Host, Options, Plan, Record, Schemas,
    local::{Helper, Image, Inspection, Report, Settled},
    proto::HostKeys,
    rights::{Given, Installer},
    round::Store,
};
use hgl_ai_kit::{
    Draft, Hub, Message, Reply,
    clock::parse_stamp,
    hub::{cred::Credential, memory::MemoryHub},
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[path = "../tests/support/results.rs"]
mod results;
use results::example;

#[path = "roll/admission.rs"]
mod admission;
#[path = "roll/alive.rs"]
mod alive;
#[path = "roll/attempts.rs"]
mod attempts;
#[path = "roll/cancelled.rs"]
mod cancelled;
#[path = "roll/ends.rs"]
mod ends;
#[path = "roll/evidence.rs"]
mod evidence;
#[path = "roll/files.rs"]
mod files;
#[path = "roll/guard.rs"]
#[cfg(feature = "integration")]
mod guard;
#[path = "roll/hand_over.rs"]
mod hand_over;
#[path = "roll/inputs.rs"]
mod inputs;
#[path = "roll/landings.rs"]
mod landings;
#[path = "roll/limits.rs"]
mod limits;
#[path = "roll/marker.rs"]
mod marker;
#[path = "roll/overrides.rs"]
mod overrides;
#[path = "roll/platforms.rs"]
mod platforms;
#[path = "roll/providers.rs"]
mod providers;
#[path = "roll/ready.rs"]
#[cfg(all(feature = "integration", target_os = "linux"))]
mod ready;
#[path = "roll/refusals.rs"]
mod refusals;
#[path = "roll/replay.rs"]
mod replay;
#[path = "roll/requests.rs"]
mod requests;
#[path = "roll/restarts.rs"]
mod restarts;
#[path = "roll/restores.rs"]
mod restores;
#[path = "roll/retries.rs"]
mod retries;
#[path = "roll/rights.rs"]
mod rights;
#[path = "roll/stopped.rs"]
#[cfg(feature = "integration")]
mod stopped;
#[path = "roll/supervised.rs"]
#[cfg(feature = "integration")]
mod supervised;
#[path = "roll/units.rs"]
mod units;
#[path = "roll/versions.rs"]
mod versions;
#[path = "roll/ways.rs"]
mod ways;

// `main` before OLD landed.
const FIRST_MAIN: &str = "9999999999999999999999999999999999999999";
const OLD: &str = "1111111111111111111111111111111111111111";
const MAIN: &str = "2222222222222222222222222222222222222222";
const BASE: &str = "20261218-160000-000000";
// The landing of OLD, which asked for that build, an earlier one, and that of NEXT.
const LANDED_OLD: &str = "01JFH000000000000000000110";
const FIRST: &str = "01JFH000000000000000000100";
const LANDED_NEXT: &str = "01JFH000000000000000000130";
// The event that asked for each artifact, by the builder's example.
const LANDED: &str = "01JFH000000000000000000120";
const BUILD: &str = "20261218-161000-2b3c4d";
const DEPLOY_BUILD: &str = "20261218-161010-aaaaaa";
const PACKAGE: &str = "20261218-161020-123456";
const RUN: &str = "20261218-172233-9c04ee";
const HOST: &str = "doc.deploy.host.demo";
const SET: &str = "doc.deploy.set";
const BOOT: &str = "20261218T020000Z";
const RULES: &str = "doc.rules.rules";
const IDS: [&str; 6] = [
    "deploy",
    "builder",
    "tester",
    "rules",
    "lander",
    "scheduler",
];

struct Fleet {
    memory: Option<(MemoryHub, hgl_ai_kit::clock::ScriptedClock)>,
    clients: std::collections::BTreeMap<String, Arc<dyn Hub>>,
    opts: Options,
    schemas: Schemas,
    dir: tempfile::TempDir,
    // Beside the archive, which is `dir`.
    _taken: tempfile::TempDir,
}

enum LateVerdict {
    Failure,
    ReusedPass,
}

impl Fleet {
    fn new(clients: Vec<Arc<dyn Hub>>, key: String) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let taken = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        std::fs::write(&file, "[deploy]\nhost = 'demo'\n").unwrap();
        let opts = Options {
            repo: "hgl-ai".into(),
            host: "demo".into(),
            keys: HostKeys {
                install: vec![key],
                restart: vec![],
            },
            manifests: dir.path().to_owned(),
            taken: Some(taken.path().to_owned()),
            hub: String::new(),
            credential: PathBuf::new(),
            signer: None,
            installer: None,
            agent: None,
            held: false,
            file: Some(file),
        };
        Self {
            memory: None,
            clients: clients
                .into_iter()
                // By unit: one with an identity for each host has the name before the dot.
                .map(|h| (h.identity().split('.').next().unwrap().to_owned(), h))
                .collect(),
            opts,
            schemas: Schemas::built().unwrap(),
            dir,
            _taken: taken,
        }
    }
    fn opts(&self) -> Options {
        Options {
            repo: self.opts.repo.clone(),
            host: self.opts.host.clone(),
            keys: self.opts.keys.clone(),
            manifests: self.opts.manifests.clone(),
            taken: self.opts.taken.clone(),
            hub: String::new(),
            credential: PathBuf::new(),
            agent: None,
            held: false,
            signer: None,
            installer: None,
            file: self.opts.file.clone(),
        }
    }
    fn hub(&self, name: &str) -> &dyn Hub {
        self.clients[name].as_ref()
    }
    fn check(&self, id: &str, value: &Value) {
        if self.schemas.check(id, value).is_err() {
            let mut contracts = hgl_ai_kit::testing::player::Contracts::built().unwrap();
            panic!("{id} {:?}", contracts.check_value(id, value));
        }
    }
    async fn publish(&self, unit: &str, event: &str, b: Value) {
        self.check(&format!("evt.{unit}.{event}.v1"), &b);
        self.hub(unit)
            .publish(Draft::new(format!("evt.{unit}.{event}"), b))
            .await
            .unwrap();
    }
    async fn seed(&self) {
        self.seed_with_package("builder", None).await;
    }
    async fn seed_builder(&self) {
        self.seed_platforms("builder", None, &["linux-x86_64"], false)
            .await;
    }

    // Keep unrelated, eligible units available for a later step of a story.
    async fn pin(&self, units: &[&str]) {
        let h = self.hub("rules");
        let d = h.doc_get(RULES).await.unwrap().unwrap();
        let mut rules = json!({"pins":{}});
        for unit in units {
            rules["pins"][unit] =
                json!({"version":OLD, "reason":"hold", "by":"operator", "at":BOOT});
        }
        self.check("doc.rules.v2", &rules);
        h.doc_update(RULES, rules, d.revision).await.unwrap();
    }

    fn builder_platforms(&self, platforms: &[&str]) {
        std::fs::write(
            self.opts.manifests.join(MAIN).join("builder/unit.toml"),
            format!("name = 'builder'\njob = 'demo'\nplatforms = {platforms:?}\n"),
        )
        .unwrap();
    }
    async fn seed_with_package(&self, input_unit: &str, packed: Option<Value>) {
        self.seed_platforms(input_unit, packed, &["linux-x86_64"], true)
            .await;
    }
    async fn seed_platforms(
        &self,
        input_unit: &str,
        packed: Option<Value>,
        platforms: &[&str],
        include_deploy: bool,
    ) {
        let mut host = Host {
            running_version: "1".into(),
            started_at: BOOT.into(),
            updated_at: BOOT.into(),
            platform: "linux-x86_64".into(),
            boot: BOOT.into(),
            ..Default::default()
        };
        self.hub("rules")
            .doc_create(RULES, json!({}))
            .await
            .unwrap();
        let mut units = vec![(input_unit, BUILD, RUN)];
        if include_deploy {
            units.push(("deploy", DEPLOY_BUILD, "20261218-172234-bbbbbb"));
        }
        if packed.is_some() {
            units.push(("release", PACKAGE, "20261218-172235-123456"));
        }
        let mut rows = vec![];
        for (name, _, _) in &units {
            let gate = if *name == input_unit {
                platforms
            } else {
                &["linux-x86_64"]
            };
            rows.push(json!({"unit":name,"platforms":gate}));
            let mut r = Record {
                build: BASE.into(),
                ..Default::default()
            };
            r.installed = Some(OLD.into());
            r.last_round = BOOT.into();
            host.units.insert(name.to_string(), r);
            for version in [OLD, MAIN] {
                let dir = self.dir.path().join(version).join(name);
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(
                    dir.join("unit.toml"),
                    format!("name = '{name}'\njob = 'demo'\nplatforms = {gate:?}\n"),
                )
                .unwrap();
            }
        }
        self.check("doc.deploy.host.v1", &json!(host));
        self.hub("deploy")
            .doc_create(HOST, json!(host))
            .await
            .unwrap();
        for (previous, version, id) in [(FIRST_MAIN, OLD, LANDED_OLD), (OLD, MAIN, LANDED)] {
            let (landed, about) = results::landed(previous, version, json!(rows));
            self.check("evt.lander.landed.v1", &landed);
            self.hub("lander")
                .publish(
                    Draft::new("evt.lander.landed", landed)
                        .id(id)
                        .about(serde_json::from_value(about).unwrap()),
                )
                .await
                .unwrap();
        }
        // An older set does not know that landing. The record does.
        self.record(input_unit, OLD, BASE, LANDED_OLD).await;
        for (unit, build, run) in units {
            let mut b = results::built(unit, MAIN, build, LANDED);
            if unit == "release" {
                b["packed"] = packed.clone().unwrap();
                let mut list =
                    example("release/file.release.release.v1.examples/ok/with-the-lists");
                list["release"][0]["platform"][0]["units"] = json!([input_unit, "release"]);
                let path = self.dir.path().join(MAIN).join("release/release.toml");
                std::fs::write(path, toml::to_string(&list).unwrap()).unwrap();
            }
            self.result(b).await;
            self.result(results::tested(unit, MAIN, build, run)).await;
        }
    }

    /// The record of a build alone, whose events the service has long read.
    async fn record(&self, unit: &str, version: &str, build: &str, landing: &str) {
        let mut doc = results::built(unit, version, build, landing);
        results::take(self.hub("lander"), &mut doc).await;
        self.check("doc.builder.build.v2", &doc);
        let key = format!("doc.builder.build.{build}");
        self.hub("builder").doc_create(&key, doc).await.unwrap();
    }
    async fn work(&self, unit: &str, kind: &str, id: &str) -> Value {
        self.hub(unit)
            .doc_get(&format!("doc.{unit}.{kind}.{id}"))
            .await
            .unwrap()
            .unwrap()
            .value
    }
    /// Those that are staged for its landing.
    fn add_files(&self, doc: &mut Value) {
        let (unit, head) = (doc["unit"].as_str().unwrap(), doc["head"].as_str().unwrap());
        let staged = self.dir.path().join(head).join(unit);
        let mut files = json!({});
        for name in ["unit.toml", "release.toml"] {
            if let Ok(text) = std::fs::read_to_string(staged.join(name)) {
                files[format!("units/{unit}/{name}")] = json!(text);
            }
        }
        doc["files"] = files;
    }
    async fn result(&self, mut doc: Value) {
        // The program goes by the files of the record. The played installer needs none.
        let built = doc["purpose"] == "artifact" && doc["kind"] != "release";
        if self.memory.is_none() && built {
            self.add_files(&mut doc);
        }
        if built {
            if doc["head"] == landings::NEXT {
                doc["asked"]["event"]["id"] = json!(LANDED_NEXT);
                for key in ["id", "unit", "head"] {
                    doc["asked"]["event"]["body"][key] = doc[key].clone();
                }
            }
            results::take(self.hub("lander"), &mut doc).await;
        }
        let sent = results::sent(&doc);
        self.check(sent.schema, &doc);
        let hub = self.hub(sent.unit);
        hub.doc_create(&sent.name, doc).await.unwrap();
        self.publish(sent.unit, sent.event, sent.body).await;
    }

    async fn tick(&self) -> Plan {
        let b = example("scheduler/evt.scheduler.tick.v1.examples/ok/slot")["body"].clone();
        let tick = self
            .hub("scheduler")
            .publish(Draft::new("evt.scheduler.tick", b))
            .await
            .unwrap();
        let updates = self.hub("deploy").doc_watch(SET).await.unwrap();
        let doc = updates
            .filter(|d| std::future::ready(d.as_ref().unwrap().value["tick"] == tick.id))
            .next()
            .await
            .unwrap()
            .unwrap();
        self.check("doc.deploy.set.v1", &doc.value);
        assert!(doc.value.get("rehearsal").is_none());
        serde_json::from_value(doc.value).unwrap()
    }

    async fn answer(&self, unit: &str, kind: &str, value: Value) -> Message {
        self.reply(unit, kind, Reply::value(value)).await
    }

    async fn reply(&self, unit: &str, kind: &str, reply: Reply) -> Message {
        let h = self.hub(unit);
        let mut reqs = h.requests(unit).await.unwrap();
        let req = reqs.next().await.unwrap().unwrap();
        let m = req.message.as_ref().unwrap();
        assert_eq!(m.env.kind, kind);
        self.check(&format!("{kind}.v{}", m.env.v), &m.body);
        // The stories' {"changed":N} shorthand plays a committed pin.
        // Explicit wire replies can also exercise missing or wrong writes.
        let reply = if kind == "req.rules.set"
            && let Some(unit) = m.body["key"].as_str().unwrap().strip_prefix("pins.")
            && reply
                .value
                .as_ref()
                .is_some_and(|v| v["changed"].is_number())
        {
            let mut d = h.doc_get(RULES).await.unwrap().unwrap();
            assert_eq!(m.body["if_revision"], d.revision.0);
            d.value["pins"][unit] = m.body["value"].clone();
            self.check("doc.rules.v2", &d.value);
            let rev = h.doc_update(RULES, d.value, d.revision).await.unwrap();
            Reply::value(json!({"state":"changed","revision":rev}))
        } else {
            reply
        };
        h.answer(m, reply.body(&m.env.id)).await.unwrap();
        req.ack().await.unwrap();
        m.clone()
    }

    // Played peers only produce the dependent work in response to an
    // authorized fresh request. Repack from the current input records,
    // then run the release tests for exactly the build the builder hands on.
    async fn play_fresh(&self, unit: &str, late: Option<LateVerdict>) -> String {
        let h = self.hub(unit);
        let mut stream = h.requests(unit).await.unwrap();
        let request = stream.next().await.unwrap().unwrap();
        let m = request.message.as_ref().unwrap();
        assert_eq!(m.env.kind, format!("req.{unit}.override"));
        assert_eq!(m.env.v, 2);
        self.check(&format!("override.{unit}.v2"), &m.body);
        assert_eq!(m.env.sender, "operator");
        assert_eq!(m.body["way"], "fresh");
        assert_eq!(m.body["reason"], "replaced dependency");
        let id = m.body["item"]["id"].as_str().unwrap();
        let kind = if unit == "builder" { "build" } else { "run" };
        let mut work = self.work(unit, kind, id).await;
        let maker = work["reused"]["from"].as_str().unwrap_or(id);
        let mut leader = h
            .doc_get(&format!("doc.{unit}.{kind}.{maker}"))
            .await
            .unwrap()
            .unwrap();
        assert!(leader.value["replaced"].is_null());
        let fresh = "20261218-191003-abcdef";
        leader.value["replaced"] = json!({"by":fresh,"override":m.env.id});
        if unit == "builder" {
            assert_eq!(m.env.host.as_deref(), leader.value["host"].as_str());
        }
        h.doc_update(&leader.name, leader.value, leader.revision)
            .await
            .unwrap();
        h.answer(m, Reply::done().body(&m.env.id)).await.unwrap();
        request.ack().await.unwrap();
        drop(stream);
        work.as_object_mut().unwrap().remove("reused");
        work["id"] = json!(fresh);
        if unit == "builder" {
            let (p, _) = Plan::load(h).await.unwrap();
            for row in work["packed"].as_array_mut().unwrap() {
                let (input, _) = p
                    .artifact(
                        row["unit"].as_str().unwrap(),
                        row["version"].as_str().unwrap(),
                        "linux-x86_64",
                        None,
                    )
                    .unwrap();
                assert!(self.work("builder", "build", input).await["replaced"].is_null());
                row["build"] = json!(input);
            }
            assert_eq!(work["test"]["release"], true);
            self.result(work).await;
            let mut run = self.work("tester", "run", "20261218-172235-123456").await;
            run["id"] = json!("20261218-191004-abcdef");
            run["build"] = json!(fresh);
            run["asked"]["event"]["build"] = json!(fresh);
            self.result(run).await;
        } else if let Some(late) = late {
            // Deploy can issue again between the replacement marker and
            // the operator's fresh verdict.
            let older = "20261218-191005-abcdef";
            let p = self.tick().await;
            assert_eq!(p.retries.keys().collect::<Vec<_>>(), [id]);
            let (p, retry) = tokio::join!(
                self.tick(),
                self.answer("tester", "req.tester.again", json!({"id":older}))
            );
            assert_eq!(retry.body["id"], id);
            assert_eq!(p.runs[work["build"].as_str().unwrap()], older);
            assert!(p.flight.is_none());
            let mut delayed = match late {
                LateVerdict::Failure => {
                    let mut failed = work.clone();
                    failed["status"] = json!("fail");
                    failed
                }
                LateVerdict::ReusedPass => self.work("tester", "run", id).await,
            };
            delayed["id"] = json!(older);
            self.result(work).await;
            self.result(delayed.clone()).await;
            delayed.as_object_mut().unwrap().remove("asked");
            delayed["word"] = delayed["status"].clone();
            self.publish("tester", "verdict", delayed).await;
        } else {
            self.result(work).await;
        }
        id.into()
    }

    async fn recover(&self, unit: &str, id: &str, late: Option<LateVerdict>) {
        let call = self
            .opts
            .recover(self.hub("operator"), id, "replaced dependency");
        let (_, requested) =
            tokio::try_join!(call, async { Ok(self.play_fresh(unit, late).await) }).unwrap();
        assert_eq!(requested, id);
    }

    async fn apply(&self, p: &Plan, helper: &Fake) -> Result<()> {
        Store::load(self.hub("deploy"), &self.opts.host)
            .await?
            .apply(p, &self.opts, &self.schemas, helper)
            .await
    }
    async fn report(&self) -> Value {
        let d = self.hub("deploy").doc_get(HOST).await.unwrap().unwrap();
        self.check("doc.deploy.host.v1", &d.value);
        d.value
    }

    async fn story(&self) {
        self.seed().await;
        let p = self.tick().await;
        assert!(p.flight.is_some(), "{:?}", p.blocked);
        let f = p.flight.as_ref().unwrap();
        assert_eq!(f.op().unit, "builder");
        assert!(f.force.is_none() && f.request.is_none());
        f.signed.verify("demo", &self.opts.keys).unwrap();
        assert_eq!(self.tick().await.flight.unwrap().id(), f.id());
        let first = Fake::new(false);
        self.apply(&p, &first).await.unwrap();
        assert_eq!(self.report().await["units"]["builder"]["installed"], MAIN);
        self.apply(&p, &first).await.unwrap();
        assert_eq!(*first.calls.lock().unwrap(), ["check", "install", "health"]);
        let p = self.tick().await;
        assert_eq!(p.flight.as_ref().unwrap().op().unit, "deploy");
        let second = Fake::new(true);
        let ((), pin) = tokio::join!(
            async { self.apply(&p, &second).await.unwrap() },
            self.answer("rules", "req.rules.set", json!({"changed":1}))
        );

        assert_eq!(pin.body["key"], "pins.deploy");
        assert_eq!(pin.body["value"]["version"], OLD);
        assert_eq!(pin.body["value"]["build"], BASE);
        assert_eq!(
            *second.calls.lock().unwrap(),
            ["check", "install", "health", "rollback", "health"]
        );
        let report = self.report().await;
        assert_eq!(report["units"]["deploy"]["installed"], OLD);
        assert_eq!(report["units"]["deploy"]["state"], "idle");
        assert_eq!(report["units"]["deploy"]["build"], BASE);
        assert!(self.tick().await.flight.is_none());
    }
}

struct Fake {
    image: Mutex<Inspection>,
    calls: Mutex<Vec<&'static str>>,
    fail: bool,
    replace: Option<(Arc<dyn Hub>, String)>,
    remove_manifest: Option<PathBuf>,
    refuse: bool,
    broken: bool,
    stage: Option<tokio::sync::Barrier>,
    // The same, once the install is done.
    installed: Option<tokio::sync::Barrier>,
    // The same, in the hand-over, before the incoming slot would start.
    handing: Option<tokio::sync::Barrier>,
    // The same, after the look at the set of the hand-over, before the slot would start.
    authorised: Option<tokio::sync::Barrier>,
    stop: Option<tokio::sync::Notify>,
    busy: bool,
    // It ends after this many more looks.
    busy_looks: Mutex<usize>,
    unavailable: Mutex<(usize, bool)>,
    // The agent still runs the program that this helper replaced.
    replaced: bool,
    // For each removal of the marker, if the disk then fails to take it. Later ones work.
    unsynced: Mutex<Vec<bool>>,
    // The agent is killed right after a removal of the marker.
    killed: bool,
    // The install gives up halfway.
    halfway: bool,
    install_timeout: bool,
    // How often the service cannot be put back.
    unsettled: Mutex<usize>,
    // The helper saw only the process of the version put back.
    alone: bool,
    // How often a process still works that was told to stop.
    pending: Mutex<usize>,
    // How often the old process was asked to hand over: by the switch, and again.
    drains: Mutex<[usize; 2]>,
    // The old process works on this host after the switch.
    old_works: bool,
    // The process that the drain has to keep.
    proved: Mutex<Option<u32>>,
    // The helper gives no status before an install.
    mute: bool,
    // When each inspection with a deadline began, and that deadline.
    looks: Mutex<Vec<[tokio::time::Instant; 2]>>,
    // The health command of MAIN: it was asked, and it answers.
    answer: Option<[tokio::sync::Notify; 2]>,
}
impl Fake {
    fn new(fail: bool) -> Self {
        Self {
            image: Mutex::new(Inspection::Complete {
                installed: Image {
                    version: OLD.into(),
                    build: BASE.into(),
                },
                previous: None,
            }),
            calls: Mutex::new(vec![]),
            fail,
            replace: None,
            remove_manifest: None,
            refuse: false,
            broken: false,
            stage: None,
            installed: None,
            handing: None,
            authorised: None,
            stop: None,
            busy: false,
            busy_looks: Mutex::new(0),
            unavailable: Mutex::new((0, false)),
            replaced: false,
            unsynced: Mutex::new(vec![]),
            killed: false,
            halfway: false,
            install_timeout: false,
            unsettled: Mutex::new(0),
            alone: false,
            pending: Mutex::new(0),
            drains: Mutex::default(),
            old_works: true,
            proved: Mutex::new(None),
            mute: false,
            looks: Mutex::new(vec![]),
            answer: None,
        }
    }
    fn log(&self, what: &'static str) {
        self.calls.lock().unwrap().push(what);
    }
}
#[async_trait::async_trait]
impl Helper for Fake {
    async fn inspect_before(&self, deadline: tokio::time::Instant) -> Result<Inspection> {
        let look = [tokio::time::Instant::now(), deadline];
        self.looks.lock().unwrap().push(look);
        anyhow::ensure!(!self.mute, "no status");
        let done = |what| self.calls.lock().unwrap().contains(&what);
        let (installed, restored) = (done("install"), done("rollback"));
        let mut probe = self.unavailable.lock().unwrap();
        // The look before an install does not count.
        if installed && probe.1 == restored && probe.0 > 0 {
            probe.0 -= 1;
            anyhow::bail!("busy");
        }
        Ok(self.image.lock().unwrap().clone())
    }
    async fn inspect(&self) -> Result<Inspection> {
        anyhow::ensure!(!self.mute, "no status");
        Ok(self.image.lock().unwrap().clone())
    }
    async fn check(
        &self,
        _: &dyn Hub,
        _: &Value,
        main: &Image,
        base: &Image,
        _: &mut dyn Report,
    ) -> Result<()> {
        self.log("check");
        anyhow::ensure!(!self.refuse, "refused");
        if let Some(stage) = &self.stage {
            stage.wait().await;
            stage.wait().await;
        }
        if let Some((hub, key)) = &self.replace {
            replace(hub.as_ref(), key).await;
        }
        if let Some(path) = &self.remove_manifest {
            std::fs::remove_file(path)?;
        }
        *self.image.lock().unwrap() = Inspection::Complete {
            installed: base.clone(),
            previous: Some(main.clone()),
        };
        Ok(())
    }
    async fn install(&self) -> Result<()> {
        self.log("install");
        if self.install_timeout {
            return Err(
                std::io::Error::new(std::io::ErrorKind::TimedOut, "at /stage/program").into(),
            );
        }
        if let Some(n) = &self.stop {
            n.notify_one();
            std::future::pending::<()>().await;
        }
        let Inspection::Complete {
            installed,
            previous,
        } = self.inspect().await?
        else {
            unreachable!()
        };
        if self.halfway {
            *self.image.lock().unwrap() = Inspection::Incomplete {
                candidate: previous.unwrap(),
                prior: installed,
            };
            anyhow::bail!("no space");
        }
        *self.image.lock().unwrap() = Inspection::Complete {
            installed: previous.unwrap(),
            previous: Some(installed),
        };
        if let Some(stage) = &self.installed {
            stage.wait().await;
            stage.wait().await;
        }
        Ok(())
    }
    fn install_in_flight(&self) -> Result<bool> {
        let mut looks = self.busy_looks.lock().unwrap();
        if *looks > 0 {
            *looks -= 1;
            return Ok(true);
        }
        Ok(self.busy)
    }
    fn runs_here(&self) -> bool {
        !self.replaced
    }
    fn unmark(&self, marker: &std::path::Path) -> Result<()> {
        // What an agent does: this helper only adds what goes wrong.
        let real: hgl_ai_deploy::local::Local = serde_json::from_value(json!({
            "helper": "none", "stage": "none", "binary": "none",
            "artifact": "none", "service": true,
        }))?;
        real.unmark(marker)?;
        assert!(!self.killed, "killed once the marker is gone");
        let mut plan = self.unsynced.lock().unwrap();
        anyhow::ensure!(plan.is_empty() || !plan.remove(0), "not synced");
        Ok(())
    }
    async fn rollback(&self) -> Result<()> {
        self.log("rollback");
        if self.broken {
            anyhow::bail!("failed");
        }
        let (installed, previous) = match self.inspect().await? {
            Inspection::Complete {
                installed,
                previous,
            } => (installed, previous.unwrap()),
            Inspection::Incomplete { candidate, prior } => (candidate, prior),
        };
        *self.image.lock().unwrap() = Inspection::Complete {
            installed: previous,
            previous: Some(installed),
        };
        Ok(())
    }
    async fn hand_over(&self, report: &mut dyn Report) -> Result<()> {
        if let Some(stage) = &self.handing {
            stage.wait().await;
            stage.wait().await;
        }
        report.before_start().await?;
        let authority = report.authority()?;
        // The start waits in a queue, as `invoke` does, and asks again where it starts.
        if let Some(stage) = &self.authorised {
            stage.wait().await;
            stage.wait().await;
        }
        authority.permit()?;
        Ok(())
    }
    async fn prove(&self, pid: u32) -> Result<()> {
        *self.proved.lock().unwrap() = Some(pid);
        Ok(())
    }
    async fn settle(&self, success: bool) -> Result<Settled> {
        self.drains.lock().unwrap()[0] += usize::from(success);
        if success && self.old_works {
            return Ok(Settled::Pending);
        }
        let mut works = self.pending.lock().unwrap();
        if !success && *works > 0 {
            *works -= 1;
            return Ok(Settled::Pending);
        }
        let mut left = self.unsettled.lock().unwrap();
        if !success && *left > 0 {
            *left -= 1;
            anyhow::bail!("switch in progress");
        }
        Ok(match self.alone && !success {
            true => Settled::Alone,
            false => Settled::Done,
        })
    }
    async fn ask_again(&self) -> Result<Settled> {
        self.drains.lock().unwrap()[1] += 1;
        self.old_works().await
    }
    async fn old_works(&self) -> Result<Settled> {
        Ok(match self.old_works {
            true => Settled::Pending,
            false => Settled::Done,
        })
    }
    async fn command_health(&self) -> Result<Value> {
        self.log("health");
        let Inspection::Complete { installed, .. } = self.inspect().await? else {
            unreachable!()
        };
        if let Some([asked, answers]) = self.answer.as_ref().filter(|_| installed.version == MAIN) {
            asked.notify_one();
            answers.notified().await;
        }
        let name = if self.fail && installed.version == MAIN {
            "a-failed-check"
        } else {
            "no-checks"
        };
        Ok(example(&format!("common/health.v1.examples/ok/{name}")))
    }
}

/// An installer that has the files of each version, and gives every right.
struct Generous;
#[async_trait::async_trait]
impl Installer for Generous {
    async fn give(&self, request: &Value, _: &hgl_ai_deploy::limits::Limits) -> Result<Given> {
        let units = request["in_use"].as_object().unwrap().values();
        let versions = units.flat_map(|v| v.as_array().unwrap());
        Ok(Given {
            read: versions.map(|v| v.as_str().unwrap().into()).collect(),
            ..Default::default()
        })
    }
}
fn deploy(opts: Options, key: &Credential) -> Deploy {
    let deploy = Deploy::new(opts, key.keypair()).unwrap();
    deploy.with_installer(Arc::new(Generous))
}

async fn memory() -> (Fleet, hgl_ai_kit::Running) {
    signed_memory(&Credential::generate("signer").unwrap()).await
}
async fn signed_memory(key: &Credential) -> (Fleet, hgl_ai_kit::Running) {
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.deploy.roll", &["deploy", "owner", "operator"]);
    for subject in [
        "req.rules.set",
        "req.builder.again",
        "req.tester.again",
        "req.builder.health",
    ] {
        hub.only(subject, &["deploy"]);
    }
    hub.only("req.deploy.override", &["operator"]);
    hub.only("req.builder.override", &["operator"]);
    hub.only("req.tester.override", &["operator"]);
    let mut f = Fleet::new(
        IDS.iter()
            .chain(["operator", "owner"].iter())
            .map(|name| Arc::new(hub.connect(name)) as Arc<dyn Hub>)
            .collect(),
        key.public_key(),
    );
    f.memory = Some((hub, clock));
    let opts = f.opts();
    let running = deploy(opts, key)
        .start(
            f.clients["deploy"].clone(),
            parse_stamp(BOOT).unwrap(),
            None,
        )
        .await
        .unwrap();
    (f, running)
}

#[tokio::test(start_paused = true)]
async fn only_fresh_main_and_a_matching_ticket_install() {
    let (f, running) = memory().await;
    f.story().await;
    running.stop().await.unwrap();
}

// Snapshot after the first tick of 472e8cc7's rehearsal retry fixture,
// omitting only the service heartbeat. No result events follow the restore.
async fn restore_pre_upgrade(f: &Fleet, pending_retry: bool) {
    f.seed().await;
    f.pin(&["deploy"]).await;
    let mut old: Value =
        serde_json::from_str(include_str!("../tests/fixtures/pre-upgrade.json")).unwrap();
    old["seq"] = json!(f.tick().await.seq);
    if pending_retry {
        let run = old["rehearsal"]["run"].as_str().unwrap().to_owned();
        old["retries"][run] = json!("tester");
        // An earlier rehearsal can outlive its pointer. The old writer
        // also queued artifact test retries without checking their kind.
        for fixture in ["queued-rehearsal", "custom-from-built"] {
            let doc = example(&format!("tester/doc.tester.run.v1.examples/ok/{fixture}"));
            let id = doc["id"].as_str().unwrap();
            old["retries"][id] = json!("tester");
            f.hub("tester")
                .doc_create(&format!("doc.tester.run.{id}"), doc)
                .await
                .unwrap();
        }
    }
    f.check("doc.deploy.set.v1", &old);
    let h = f.hub("deploy");
    let rev = h.doc_get(SET).await.unwrap().unwrap().revision;
    h.doc_update(SET, old, rev).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn pre_upgrade_proofs_roll_without_replaying_result_events() {
    let (f, running) = memory().await;
    restore_pre_upgrade(&f, false).await;
    let p = f.tick().await;
    assert_eq!(p.blocked, None);
    assert_eq!(p.flight.as_ref().unwrap().op().build, BUILD);
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["build"], BUILD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn legacy_pending_attempt_requires_fresh_proof_before_signing() {
    let (f, running) = memory().await;
    restore_pre_upgrade(&f, false).await;
    let missing = "20261218-181000-010101";
    install_legacy_retry(&f, missing).await;
    let tick = f.tick();
    tokio::pin!(tick);
    let retry = tokio::select! {
        p = &mut tick => panic!("no retry for ambiguous proof: {:?}", p.flight),
        retry = f.reply("tester", "req.tester.again", Reply::refused("unavailable")) => retry,
    };
    let p = tick.await;
    assert!(p.flight.is_none());
    assert_eq!(retry.body["id"], missing);
    assert_eq!(p.runs[BUILD], missing);
    let fresh = "20261218-181500-101010";
    let (waiting, _) = tokio::join!(
        f.tick(),
        f.answer("tester", "req.tester.again", json!({"id":fresh}))
    );
    assert!(waiting.flight.is_none());
    assert!(f.tick().await.flight.is_none());
    let mut pass = f.work("tester", "run", RUN).await;
    pass["id"] = json!(fresh);
    f.result(pass).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().build, BUILD);
    assert_eq!(p.release.units["builder"].runs["linux-x86_64"], fresh);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn legacy_pending_attempt_invalidates_a_saved_order_on_the_agent() {
    let (f, running) = memory().await;
    restore_pre_upgrade(&f, false).await;
    let p = f.tick().await;
    install_legacy_retry(&f, "20261218-181000-010101").await;
    let local = Fake::new(false);
    f.apply(&p, &local).await.unwrap();
    assert!(local.calls.lock().unwrap().is_empty());
    assert_eq!(f.report().await["units"]["builder"]["build"], BASE);
    running.stop().await.unwrap();
}

async fn install_legacy_retry(f: &Fleet, id: &str) {
    // The old writer queued not_run without changing runs or verdicts.
    // Restore that state directly, with the cursor past the event.
    store_not_run(f, id).await;
    let h = f.hub("deploy");
    let mut doc = h.doc_get(SET).await.unwrap().unwrap();
    assert_eq!(doc.value["runs"][BUILD], RUN);
    doc.value["retries"][id] = json!("tester");
    f.check("doc.deploy.set.v1", &doc.value);
    h.doc_update(SET, doc.value, doc.revision).await.unwrap();
}

async fn legacy_dispatch(f: &Fleet, next: &str) {
    let missing = "20261218-181000-010101";
    store_not_run(f, missing).await;
    // The old service removed the retry on acceptance without moving runs.
    let h = f.hub("deploy");
    let mut doc = h.doc_get(SET).await.unwrap().unwrap();
    assert_eq!(doc.value["runs"][BUILD], RUN);
    assert_eq!(doc.value["retries"], json!({}));
    doc.value["retried"][missing] = json!(next);
    f.check("doc.deploy.set.v1", &doc.value);
    h.doc_update(SET, doc.value, doc.revision).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn legacy_dispatch_waits_for_fresh_proof_and_does_not_mask_a_new_pass() {
    for independent in [false, true] {
        let (f, running) = memory().await;
        restore_pre_upgrade(&f, false).await;
        let next = "20261218-181500-101010";
        legacy_dispatch(&f, next).await;
        let h = f.hub("tester");
        let key = format!("doc.tester.run.{next}");
        let mut queued = f.work("tester", "run", RUN).await;
        queued["id"] = json!(next);
        queued["status"] = json!("queued");
        queued["steps"] = json!([]);
        f.check("doc.tester.run.v1", &queued);
        let rev = h.doc_create(&key, queued).await.unwrap();
        for _ in 0..2 {
            assert!(f.tick().await.flight.is_none());
        }
        let mut pass = f.work("tester", "run", RUN).await;
        let fresh = if independent {
            "20261218-181600-202020"
        } else {
            next
        };
        pass["id"] = json!(fresh);
        if independent {
            f.result(pass).await;
        } else {
            h.doc_update(&key, pass.clone(), rev).await.unwrap();
            assert!(f.tick().await.flight.is_none());
            pass.as_object_mut().unwrap().remove("asked");
            pass["word"] = json!("pass");
            f.publish("tester", "verdict", pass).await;
        }
        let p = f.tick().await;
        assert_eq!(p.release.units["builder"].runs["linux-x86_64"], fresh);
        f.apply(&p, &Fake::new(false)).await.unwrap();
        assert_eq!(f.report().await["units"]["builder"]["build"], BUILD);
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn legacy_dispatch_blocks_a_saved_flight_on_the_agent() {
    let (f, running) = memory().await;
    restore_pre_upgrade(&f, false).await;
    let p = f.tick().await;
    // The dispatch is durable even before the queued document appears.
    legacy_dispatch(&f, "20261218-181500-101010").await;
    let local = Fake::new(false);
    f.apply(&p, &local).await.unwrap();
    assert!(local.calls.lock().unwrap().is_empty());
    assert_eq!(f.report().await["units"]["builder"]["build"], BASE);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn pre_upgrade_proofs_still_reject_changed_work() {
    for (unit, kind, id) in [("builder", "build", BUILD), ("tester", "run", RUN)] {
        let (f, running) = memory().await;
        restore_pre_upgrade(&f, false).await;
        let h = f.hub(unit);
        let key = format!("doc.{unit}.{kind}.{id}");
        let mut d = h.doc_get(&key).await.unwrap().unwrap();
        d.value["recipe_rev"] = json!(99);
        h.doc_update(&key, d.value, d.revision).await.unwrap();
        let p = f.tick().await;
        assert!(p.flight.is_none() && p.blocked.unwrap().contains(id));
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn pre_upgrade_non_release_retries_are_discarded_before_the_next_request() {
    let (f, running) = memory().await;
    restore_pre_upgrade(&f, true).await;
    let p = tokio::select! {
        p = f.tick() => p,
        _ = f.answer("tester", "req.tester.again", Value::Null) => panic!("retried unrelated run"),
    };
    assert!(p.retries.is_empty() && p.retried.is_empty());
    assert_eq!(p.flight.unwrap().op().build, BUILD);
    running.stop().await.unwrap();
}

#[cfg(feature = "integration")]
#[tokio::test]
async fn deploy_program_on_jetstream() {
    jetstream(Fleet::story).await;
}

#[cfg(feature = "integration")]
#[tokio::test]
async fn dependent_recovery_on_jetstream() {
    // The live service is the sole writer of the plan. Use a current
    // input here and exercise restored snapshots on the scripted hub.
    // An override goes to the builder of the host that made the build.
    jetstream_on("lab1", None, async |f| {
        f.seed_with_package(
            "tester",
            Some(json!([{
                "unit":"tester","version":MAIN,"platform":"linux","arch":"x86_64","build":BUILD
            }])),
        )
        .await;
        f.pin(&["deploy", "tester"]).await;
        replace(f.hub("builder"), &format!("doc.builder.build.{BUILD}")).await;
        assert_eq!(f.tick().await.retries[BUILD], "builder");
        let (_, retry) = tokio::join!(
            f.tick(),
            f.answer("builder", "req.builder.again", json!({"id":FRESH_BUILD}))
        );
        assert_eq!(retry.body["id"], BUILD);
        let (input, pass) = fresh_pair(f).await;
        f.result(input).await;
        f.result(pass).await;
        assert_eq!(f.tick().await.waiting[PACKAGE], BUILD);
        f.recover("builder", PACKAGE, None).await;
        f.pin(&[]).await;
        let p = f.tick().await;
        assert_eq!(
            p.release.units["release"].builds["linux-x86_64"],
            "20261218-191003-abcdef"
        );
        assert_eq!(p.flight.as_ref().unwrap().op().unit, "deploy");
    })
    .await;
    jetstream(async |f| recover_side_build(f, "gate", false, None).await).await;
    jetstream(async |f| recover_side_build(f, "ready", false, Some(LateVerdict::ReusedPass)).await)
        .await;
}

#[cfg(feature = "integration")]
fn program() -> &'static str {
    match std::path::Path::new("./hgl-ai-deploy").is_file() {
        true => "./hgl-ai-deploy",
        false => env!("CARGO_BIN_EXE_hgl-ai-deploy"),
    }
}

#[cfg(feature = "integration")]
async fn jetstream(story: impl AsyncFnOnce(&Fleet)) {
    jetstream_from(None, story).await;
}

#[cfg(feature = "integration")]
async fn jetstream_from(set: Option<Value>, story: impl AsyncFnOnce(&Fleet)) {
    jetstream_on("demo", set, story).await;
}

/// `host` has the played builder and tester, where their rows give each host its own.
#[cfg(feature = "integration")]
async fn jetstream_on(host: &str, set: Option<Value>, story: impl AsyncFnOnce(&Fleet)) {
    let (_hub, f, mut service) = served(host, set).await;
    tokio::select! {
        status=service.wait()=>panic!("deploy stopped {status:?}"),
        ()=story(&f)=>{}
    }
    service.kill().await.unwrap();
}

/// The hub, its clients and `deploy serve` as a process, which ends with its handle.
#[cfg(feature = "integration")]
async fn served(
    host: &str,
    set: Option<Value>,
) -> (
    hgl_ai_kit::testing::layout::LaidOut,
    Fleet,
    tokio::process::Child,
) {
    served_by(host, set, tokio::process::Command::new(program()), &[]).await
}

/// `command` is the program to serve with, and `limits` go into `[deploy.limits]`.
#[cfg(feature = "integration")]
async fn served_by(
    host: &str,
    set: Option<Value>,
    mut command: tokio::process::Command,
    limits: &[(&str, u64)],
) -> (
    hgl_ai_kit::testing::layout::LaidOut,
    Fleet,
    tokio::process::Child,
) {
    use hgl_ai_kit::testing::layout::{LaidOut, Layout};
    let layout = Layout::read(std::path::Path::new("../../contracts")).unwrap();
    let per_host = |id: &str| layout.units.iter().any(|u| u.unit == id && u.per_host);
    let ids: Vec<_> = IDS
        .iter()
        .chain(&["operator"])
        .map(|id| match per_host(id) {
            true => format!("{id}.{host}"),
            false => id.to_string(),
        })
        .collect();
    let ids: Vec<_> = ids.iter().map(String::as_str).collect();
    let hub = LaidOut::start(&layout, &ids).await;
    let mut clients = vec![];
    for id in ids {
        clients.push(Arc::new(
            hub.connect(id, Arc::new(hgl_ai_kit::UtcClock))
                .await
                .unwrap(),
        ) as Arc<dyn Hub>);
    }
    let key = Credential::generate("signer").unwrap();
    let f = Fleet::new(clients, key.public_key());
    let dir = f.dir.path();
    std::fs::write(dir.join("conn"), hub.credential("deploy").render()).unwrap();
    std::fs::write(dir.join("sign"), key.render()).unwrap();
    let said = r#"{"ok":true,"messages":[],"left_out":[]}"#;
    let text = format!("#!/bin/sh\ncat > /dev/null\necho '{said}'\n");
    std::fs::write(dir.join("installer"), text).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    std::fs::set_permissions(dir.join("installer"), mode).unwrap();
    let mut settings = json!({"deploy":{"repo":"hgl-ai","host":"demo","keys":f.opts.keys,"manifests":dir,"taken":f.opts.taken,"credential":dir.join("conn"),"signer":dir.join("sign"),"hub":hub.url(),"installer":dir.join("installer")}});
    for (name, value) in limits {
        settings["deploy"]["limits"][*name] = json!(value);
    }
    let path = dir.join("host.toml");
    std::fs::write(&path, toml::to_string(&settings).unwrap()).unwrap();
    if let Some(set) = set {
        f.hub("deploy").doc_create(SET, set).await.unwrap();
    }
    let service = command
        .arg("serve")
        .env("HGL_AI_HOST_FILE", path)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    (hub, f, service)
}
async fn replace(h: &dyn Hub, key: &str) {
    let mut d = h.doc_get(key).await.unwrap().unwrap();
    d.value["replaced"] =
        json!({"by":"20261218-190000-1f2e3d","override":"01JFHC00000000000000000020"});
    h.doc_update(key, d.value, d.revision).await.unwrap();
}
#[tokio::test(start_paused = true)]
async fn run_replaced_after_staging_cancels_install() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    let mut local = Fake::new(false);
    local.replace = Some((f.clients["tester"].clone(), format!("doc.tester.run.{RUN}")));
    f.apply(&p, &local).await.unwrap();
    assert_eq!(*local.calls.lock().unwrap(), ["check"]);
    let r = f.report().await;
    assert_eq!(r["units"]["builder"]["build"], BASE);
    assert!(
        r["units"]["builder"]["reason"]
            .as_str()
            .unwrap()
            .contains(RUN)
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn build_replaced_after_staging_cancels_install() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let p = f.tick().await;
    let mut local = Fake::new(false);
    local.replace = Some((
        f.clients["builder"].clone(),
        format!("doc.builder.build.{BUILD}"),
    ));
    f.apply(&p, &local).await.unwrap();
    assert_eq!(*local.calls.lock().unwrap(), ["check"]);
    let r = f.report().await;
    assert!(
        r["units"]["builder"]["reason"]
            .as_str()
            .unwrap()
            .contains("replaced")
    );
    assert!(f.tick().await.flight.is_none());
    let p = f.tick().await;
    assert!(p.blocked.unwrap().contains(BUILD));
    let (_, m) = tokio::join!(
        f.tick(),
        f.answer("builder", "req.builder.again", json!({"id":BUILD}))
    );
    assert_eq!(m.body["id"], BUILD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn replaced_release_run_prevents_an_order() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    replace(f.hub("tester"), &format!("doc.tester.run.{RUN}")).await;
    let p = f.tick().await;
    assert!(p.blocked.unwrap().contains(RUN));
    assert!(p.flight.is_none());
    let (_, m) = tokio::join!(
        f.tick(),
        f.answer("tester", "req.tester.again", json!({"id":RUN}))
    );
    assert_eq!(m.body["id"], RUN);
    running.stop().await.unwrap();
}

async fn land_during_roll(f: &Fleet, unit: &str) {
    let mut landed = example("lander/evt.lander.landed.v1.examples/ok/by-rules");
    landed["body"]["merge"]["previous_main"] = json!(MAIN);
    landed["body"]["units"][0] = json!({"unit":unit,"platforms":["linux-x86_64"]});
    let seq = f
        .hub("lander")
        .publish(
            Draft::new("evt.lander.landed", landed["body"].clone())
                .about(serde_json::from_value(landed["env"]["about"].clone()).unwrap()),
        )
        .await
        .unwrap()
        .place
        .seq;
    assert!(f.tick().await.seq > seq);
}

async fn during_staging(
    f: &Fleet,
    p: &Plan,
    change: impl Future<Output = ()>,
) -> Vec<&'static str> {
    let mut local = Fake::new(false);
    local.stage = Some(tokio::sync::Barrier::new(2));
    let stage = local.stage.as_ref().unwrap();
    let apply = f.apply(p, &local);
    tokio::pin!(apply);
    tokio::select! {
        result = &mut apply => panic!("never staged: {result:?}"),
        _ = stage.wait() => {}
    }
    change.await;
    stage.wait().await;
    apply.await.unwrap();
    local.calls.lock().unwrap().clone()
}

#[tokio::test(start_paused = true)]
async fn ordinary_roll_rechecks_only_the_reserved_unit_during_staging() {
    for unit in ["deploy", "builder"] {
        let (f, running) = memory().await;
        f.seed().await;
        let p = f.tick().await;
        assert_eq!(p.flight.as_ref().unwrap().op().unit, "builder");
        let calls = during_staging(&f, &p, land_during_roll(&f, unit)).await;
        let report = f.report().await;
        let record = &report["units"]["builder"];
        if unit == "deploy" {
            assert_eq!(calls, ["check", "install", "health"]);
            assert_eq!(record["build"], BUILD);
        } else {
            assert_eq!(calls, ["check"]);
            assert_eq!(record["build"], BASE);
        }
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_changed_reservation_or_new_passing_run_cancels_the_staged_order() {
    for change_flight in [true, false] {
        let (f, running) = memory().await;
        f.seed().await;
        let p = f.tick().await;
        let calls = during_staging(&f, &p, async {
            if change_flight {
                let h = f.hub("deploy");
                let (mut active, rev) = Plan::load(h).await.unwrap();
                active.flight.as_mut().unwrap().prior_build = DEPLOY_BUILD.into();
                active.save(h, rev).await.unwrap();
            } else {
                let mut pass = f.work("tester", "run", RUN).await;
                pass["id"] = json!(FRESH_RUN);
                f.result(pass).await;
                assert_eq!(f.tick().await.runs[BUILD], FRESH_RUN);
            }
        })
        .await;
        assert_eq!(calls, ["check"]);
        let report = f.report().await;
        let record = &report["units"]["builder"];
        assert_eq!(record["build"], BASE);
        assert_eq!(
            record["reason"],
            if change_flight {
                "lost reservation"
            } else {
                "release set changed"
            }
        );
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn rewriting_the_selected_result_and_event_together_cannot_change_staged_proof() {
    for (unit, kind, event, id) in [
        ("builder", "build", "built", BUILD),
        ("tester", "run", "verdict", RUN),
    ] {
        let (f, running) = memory().await;
        f.seed().await;
        let p = f.tick().await;
        let calls = during_staging(&f, &p, async {
            let h = f.hub(unit);
            let key = format!("doc.{unit}.{kind}.{id}");
            let mut d = h.doc_get(&key).await.unwrap().unwrap();
            d.value["recipe_rev"] = json!(99);
            h.doc_update(&key, d.value.clone(), d.revision)
                .await
                .unwrap();
            d.value.as_object_mut().unwrap().remove("asked");
            if unit == "tester" {
                d.value["word"] = json!("pass");
            }
            f.publish(unit, event, d.value).await;
            assert_eq!(f.tick().await.release, p.release);
        })
        .await;
        assert_eq!(calls, ["check"]);
        let report = f.report().await;
        let record = &report["units"]["builder"];
        assert_eq!(record["build"], BASE);
        assert!(record["reason"].as_str().unwrap().contains(id));
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn intervening_landing_or_lost_revision_prevents_install() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    let local = Fake::new(false);
    let hub = f.hub("deploy");
    let mut stale = Store::load(hub, "demo").await.unwrap();
    let d = hub.doc_get(HOST).await.unwrap().unwrap();
    hub.doc_update(HOST, d.value, d.revision).await.unwrap();
    assert!(stale.apply(&p, &f.opts, &f.schemas, &local).await.is_err());
    assert!(local.calls.lock().unwrap().is_empty());
    land_during_roll(&f, "builder").await;
    f.apply(&p, &local).await.unwrap();
    assert!(local.calls.lock().unwrap().is_empty());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn interrupted_helper_recovers_without_forge_and_failed_restore_stays_broken() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    let mut helper = Fake::new(true);
    helper.broken = true;
    f.apply(&p, &helper).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["state"], "broken");
    f.apply(&p, &helper).await.unwrap();
    assert_eq!(
        *helper.calls.lock().unwrap(),
        ["check", "install", "health", "rollback"]
    );
    assert!(f.tick().await.blocked.unwrap().contains("broken"));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn provider_waits_for_both_installed_and_kept_consumers() {
    let (f, running) = memory().await;
    f.seed().await;
    for (unit, text) in [
        ("builder", "provides = ['evt.builder.old.v1']"),
        ("deploy", "consumes = ['evt.builder.old.v1']"),
    ] {
        let path = f.dir.path().join(OLD).join(unit).join("unit.toml");
        let orig = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, format!("{orig}{text}\n")).unwrap();
    }
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().unit, "deploy");
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert!(p.blocked.unwrap().contains("still consumes"));
    let way = format!("hgl-ai deploy override roll builder@{MAIN} --reason TEXT");
    assert_eq!(p.ways["builder"], way);
    running.stop().await.unwrap();
}

async fn interrupted(f: &Fleet) -> (Plan, Fake) {
    f.seed().await;
    let p = f.tick().await;
    let mut local = Fake::new(false);
    local.stop = Some(tokio::sync::Notify::new());
    tokio::select! {
        _=local.stop.as_ref().unwrap().notified()=>{},
        r=f.apply(&p,&local)=>panic!("expected interrupted install {r:?}")
    }
    local.stop = None;
    assert_eq!(f.report().await["units"]["builder"]["state"], "installing");
    (p, local)
}

fn pair() -> (Image, Image) {
    (
        Image {
            version: MAIN.into(),
            build: BUILD.into(),
        },
        Image {
            version: OLD.into(),
            build: BASE.into(),
        },
    )
}

#[tokio::test(start_paused = true)]
async fn a_late_privileged_install_keeps_its_intent_until_release_or_switch() {
    let (f, running) = memory().await;
    let (p, mut local) = interrupted(&f).await;
    local.busy = true;
    f.apply(&p, &local).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["state"], "installing");
    local.busy = false;
    let (candidate, prior) = pair();
    *local.image.lock().unwrap() = Inspection::Complete {
        installed: candidate,
        previous: Some(prior),
    };
    f.apply(&p, &local).await.unwrap();
    assert_eq!(*local.calls.lock().unwrap(), ["check", "install", "health"]);
    assert_eq!(f.report().await["units"]["builder"]["installed"], MAIN);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn restart_over_the_baseline_discards_the_ticket_and_rechecks() {
    let (f, running) = memory().await;
    let (p, local) = interrupted(&f).await;
    f.apply(&p, &local).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["installed"], OLD);
    assert!(f.tick().await.flight.is_none());
    let retry = f.tick().await;
    assert_ne!(retry.flight.as_ref().unwrap().id(), p.flight.unwrap().id());
    f.apply(&retry, &local).await.unwrap();
    assert_eq!(
        *local.calls.lock().unwrap(),
        ["check", "install", "check", "install", "health"]
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn ambiguous_incomplete_slot_never_authorizes_rollback() {
    let (f, running) = memory().await;
    let (p, local) = interrupted(&f).await;
    let (candidate, mut prior) = pair();
    prior.build = BUILD.into();
    *local.image.lock().unwrap() = Inspection::Incomplete { candidate, prior };
    f.apply(&p, &local).await.unwrap();
    assert_eq!(*local.calls.lock().unwrap(), ["check", "install"]);
    assert_eq!(f.report().await["units"]["builder"]["state"], "broken");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_restart_within_the_install_takes_it_back_and_the_version_did_not_fail() {
    let (f, running) = memory().await;
    let (p, local) = interrupted(&f).await;
    let (candidate, prior) = pair();
    *local.image.lock().unwrap() = Inspection::Incomplete { candidate, prior };
    tokio::select! {
        ended = f.apply(&p, &local) => ended.unwrap(),
        _ = f.answer("rules", "req.rules.set", json!({"changed":1})) => panic!("pinned"),
    }
    f.apply(&p, &local).await.unwrap();
    let record = f.report().await["units"]["builder"].clone();
    assert_eq!(record["installed"], OLD);
    assert_eq!(record["reason"], "interrupted install");
    assert_eq!(
        (&record["failed"], &record["failed_builds"]),
        (&json!({}), &json!([]))
    );
    // Else the other unit goes first now.
    f.pin(&["deploy"]).await;
    assert!(f.tick().await.flight.is_none());
    let retry = f.tick().await;
    assert_ne!(retry.flight.as_ref().unwrap().id(), p.flight.unwrap().id());
    f.apply(&retry, &local).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["installed"], MAIN);
    assert_eq!(
        *local.calls.lock().unwrap(),
        [
            "check", "install", "rollback", "health", "check", "install", "health"
        ]
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn install_timeout_survives_a_busy_reservation_only_until_the_journal_decides() {
    for (busy, committed) in [(false, false), (true, false), (true, true)] {
        timed_out_install(busy, committed).await;
    }
}

async fn timed_out_install(busy: bool, committed: bool) {
    let (f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    let mut local = Fake::new(false);
    local.install_timeout = true;
    *local.busy_looks.lock().unwrap() = usize::from(busy);
    f.apply(&p, &local).await.unwrap();
    if busy {
        let pending = f.report().await["units"]["builder"].clone();
        assert_eq!(pending["state"], "installing");
        assert_eq!(pending["install_failure"], "install timed out");
        if committed {
            let (candidate, prior) = pair();
            *local.image.lock().unwrap() = Inspection::Complete {
                installed: candidate,
                previous: Some(prior),
            };
        }
        f.apply(&p, &local).await.unwrap();
    }
    let record = f.report().await["units"]["builder"].clone();
    assert!(record["install_failure"].is_null());
    if committed {
        assert_eq!(record["installed"], MAIN);
        assert!(record["reason"].is_null());
    } else {
        assert_eq!(record["installed"], OLD);
        assert_eq!(
            record["reason"],
            "install did not commit: install timed out"
        );
    }
    running.stop().await.unwrap();
}

/// The helper itself gave up, so the next order would end the same way.
#[tokio::test(start_paused = true)]
async fn an_install_that_fails_halfway_is_a_failed_version() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    let mut local = Fake::new(false);
    local.halfway = true;
    let ((), pin) = tokio::join!(
        async { f.apply(&p, &local).await.unwrap() },
        f.answer("rules", "req.rules.set", json!({"changed":1}))
    );
    assert_eq!(pin.body["value"]["reason"], "incomplete transaction");
    let record = f.report().await["units"]["builder"].clone();
    assert_eq!(record["failed"][MAIN], "incomplete transaction");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn heartbeat_proof_binds_the_slot_the_bytes_and_the_switch() {
    let (f, running) = memory().await;
    f.seed().await;
    let h = f.hub("deploy");
    let mut doc = h.doc_get(HOST).await.unwrap().unwrap();
    doc.value["services"] = json!(["builder"]);
    h.doc_update(HOST, doc.value, doc.revision).await.unwrap();
    let mut up = example("common/up.v1.examples/ok/started")["body"].clone();
    up["running_commit"] = json!(MAIN);
    up["boot"] = json!(BOOT);
    up["host"] = json!("demo");
    let builder = f.hub("builder");
    builder
        .publish(Draft::new("evt.builder.up", up.clone()))
        .await
        .unwrap();
    let p = f.tick().await;
    let local = Fake::new(false);
    f.apply(&p, &local).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["state"], "verifying");
    let mut wrong = up.clone();
    wrong["boot"] = json!("20261217T020000Z");
    builder
        .publish(Draft::new("evt.builder.up", wrong))
        .await
        .unwrap();
    f.apply(&f.tick().await, &local).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["state"], "verifying");
    f.check("up.v1", &up);
    builder
        .publish(Draft::new("evt.builder.up", up))
        .await
        .unwrap();
    let p = f.tick().await;
    assert_eq!(p.up["demo"]["builder"]["running_commit"], MAIN);
    let ((), _) = tokio::join!(async { f.apply(&p, &local).await.unwrap() }, async {
        let mut stream = builder.requests("builder").await.unwrap();
        let delivery = stream.next().await.unwrap().unwrap();
        let m = delivery.message.as_ref().unwrap();
        assert_eq!(m.env.kind, "req.builder.health");
        assert_eq!(m.env.host.as_deref(), Some("demo"));
        let mut health = example("common/health.v1.examples/ok/healthy");
        health["id"] = p.up["demo"]["builder"]["id"].clone();
        builder
            .answer(m, Reply::value(health).body(&m.env.id))
            .await
            .unwrap();
        delivery.ack().await.unwrap();
    });
    assert_eq!(f.report().await["units"]["builder"]["state"], "idle");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn gate_work_replaced_under_a_restated_build() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let maker = "20261218-160005-100005";
    let h = f.hub("builder");
    let key = format!("doc.builder.build.{BUILD}");
    let mut d = h.doc_get(&key).await.unwrap().unwrap();
    let mut source = d.value.clone();
    source["id"] = json!(maker);
    source["purpose"] = json!("gate");
    source.as_object_mut().unwrap().remove("version");
    let original = format!("doc.builder.build.{maker}");
    f.check("doc.builder.build.v2", &source);
    h.doc_create(&original, source).await.unwrap();
    replace(h, &original).await;
    d.value["reused"] = json!({"from":maker,"how":"pass","host":"demo"});
    let mut b = d.value.clone();
    b.as_object_mut().unwrap().remove("asked");
    h.doc_update(&key, d.value, d.revision).await.unwrap();
    f.publish("builder", "built", b).await;
    let p = f.tick().await;
    assert!(p.blocked.unwrap().contains(maker));
    assert!(p.flight.is_none());
    let (_, m) = tokio::join!(
        f.tick(),
        f.answer("builder", "req.builder.again", json!({"id":BUILD}))
    );
    assert_eq!(m.body["id"], BUILD);
    let p = f.tick().await;
    assert!(p.retries.is_empty());
    assert!(p.blocked.unwrap().contains(maker));
    running.stop().await.unwrap();
}

async fn override_builder(f: &Fleet, version: &str) -> Result<()> {
    hgl_ai_deploy::command(
        f.hub("operator"),
        &[
            "deploy",
            "override",
            "roll",
            &format!("builder@{version}"),
            "--reason",
            "release tests unavailable",
        ]
        .map(String::from),
    )
    .await?;
    Ok(())
}

async fn override_then_ordinary(f: &Fleet) {
    f.seed().await;
    f.pin(&["deploy"]).await;
    // The latest builder artifact has no ordinary release verdict.
    let (artifact, _) = fresh_pair(f).await;
    f.result(artifact).await;
    let pending = f.tick().await;
    assert!(pending.flight.is_none() && !pending.runs.contains_key(FRESH_BUILD));
    override_builder(f, MAIN).await.unwrap();
    let forced = f.tick().await;
    assert!(forced.flight.as_ref().unwrap().force.is_some());
    f.apply(&forced, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["build"], FRESH_BUILD);
    assert!(f.tick().await.asks.is_empty());

    f.pin(&[]).await;
    let p = f.tick().await;
    let flight = p.flight.as_ref().unwrap();
    assert!(flight.force.is_none() && flight.request.is_none());
    assert_eq!(flight.op().build, DEPLOY_BUILD);
    assert!(!p.release.units.contains_key("builder"));
    assert_eq!(p.wanted["builder"], MAIN);
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let report = f.report().await;
    assert_eq!(report["units"]["deploy"]["build"], DEPLOY_BUILD);
    assert_eq!(report["units"]["builder"]["build"], FRESH_BUILD);
}

#[tokio::test(start_paused = true)]
async fn an_override_without_tests_does_not_block_an_unrelated_ordinary_roll() {
    let (f, running) = memory().await;
    override_then_ordinary(&f).await;
    running.stop().await.unwrap();
}

#[cfg(feature = "integration")]
#[tokio::test]
async fn independent_rolls_on_jetstream() {
    jetstream(async |f| override_then_ordinary(f).await).await;
}

#[tokio::test(start_paused = true)]
async fn refused_retry_of_a_packed_build_does_not_mark_its_successor_stalled() {
    let (f, running) = memory().await;
    let packed = json!([{
        "unit":"builder","version":MAIN,"platform":"linux","arch":"x86_64","build":BUILD
    }]);
    f.seed_platforms("builder", Some(packed), &["linux-x86_64"], false)
        .await;
    f.pin(&["builder"]).await;
    let (artifact, pass) = fresh_pair(&f).await;
    f.result(artifact).await;
    f.result(pass).await;
    replace(f.hub("tester"), &format!("doc.tester.run.{RUN}")).await;
    let pending = f.tick().await;
    assert!(pending.flight.is_none());
    assert_eq!(pending.retries[RUN], "tester");

    f.pin(&[]).await;
    let (p, retry) = tokio::join!(
        f.tick(),
        f.reply("tester", "req.tester.again", Reply::refused("unavailable"))
    );
    assert_eq!(retry.body["id"], RUN);
    assert_eq!(p.flight.as_ref().unwrap().op().build, FRESH_BUILD);
    assert!(!p.stalled.contains_key("builder"));
    assert_eq!(p.stalled["release"], "req.tester.again refused");
    assert_eq!(f.tick().await.stalled, p.stalled);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_refused_retry_cannot_block_an_unrelated_ordinary_roll() {
    let (f, running) = memory().await;
    f.seed().await;
    f.pin(&["deploy"]).await;
    replace(f.hub("tester"), &format!("doc.tester.run.{RUN}")).await;
    assert_eq!(f.tick().await.retries[RUN], "tester");
    f.pin(&[]).await;
    let (p, retry) = tokio::join!(
        f.tick(),
        f.reply("tester", "req.tester.again", Reply::refused("unavailable"))
    );
    assert_eq!(retry.body["id"], RUN);
    assert_eq!(p.retries[RUN], "tester");
    assert_eq!(p.stalled["builder"], "req.tester.again refused");
    assert_eq!(p.flight.as_ref().unwrap().op().build, DEPLOY_BUILD);
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["deploy"]["build"], DEPLOY_BUILD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn explicit_override_still_requires_a_landing_and_build() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    assert!(override_builder(&f, OLD).await.is_err());
    replace(f.hub("tester"), &format!("doc.tester.run.{RUN}")).await;
    assert!(f.tick().await.flight.is_none());
    override_builder(&f, MAIN).await.unwrap();
    let p = tokio::select! {
        p = f.tick() => p,
        _ = f.reply("tester", "req.tester.again", Reply::refused("unavailable")) =>
            panic!("override waited for release tests"),
    };
    assert_eq!(p.retries[RUN], "tester");
    let order = p.flight.as_ref().unwrap();
    assert!(order.force.is_some());
    assert_eq!(order.op().build, BUILD);
    let local = Fake::new(false);
    f.apply(&p, &local).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["build"], BUILD);
    // The override ends, and the round goes on to the tests.
    let (p, retry) = tokio::join!(
        f.tick(),
        f.answer("tester", "req.tester.again", json!({"id":RUN}))
    );
    assert_eq!(retry.body["id"], RUN);
    assert!(p.retries.is_empty() && p.asks.is_empty() && p.closed.is_empty());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn override_checks_the_target_platform_at_request_signing_and_install() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    replace(f.hub("tester"), &format!("doc.tester.run.{RUN}")).await;
    assert!(f.tick().await.flight.is_none());
    f.builder_platforms(&["macos-arm64"]);
    assert!(override_builder(&f, MAIN).await.is_err());
    f.builder_platforms(&["linux-x86_64"]);
    override_builder(&f, MAIN).await.unwrap();
    f.builder_platforms(&["macos-arm64"]);
    let blocked = f.tick().await;
    assert!(blocked.flight.is_none() && blocked.blocked.unwrap().contains("unsupported platform"));
    f.builder_platforms(&["linux-x86_64"]);
    let p = f.tick().await;
    assert!(p.flight.as_ref().unwrap().force.is_some());
    let mut local = Fake::new(false);
    local.remove_manifest = Some(f.opts.manifests.join(MAIN).join("builder/unit.toml"));
    f.apply(&p, &local).await.unwrap();
    assert_eq!(*local.calls.lock().unwrap(), ["check"]);
    assert_eq!(f.report().await["units"]["builder"]["build"], BASE);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn override_cannot_install_outside_the_landed_platforms() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    replace(f.hub("tester"), &format!("doc.tester.run.{RUN}")).await;
    assert!(f.tick().await.flight.is_none());
    override_builder(&f, MAIN).await.unwrap();
    let h = f.hub("deploy");
    let (mut plan, rev) = Plan::load(h).await.unwrap();
    plan.landed
        .get_mut("builder")
        .unwrap()
        .insert(MAIN.into(), vec!["macos-arm64".into()]);
    plan.save(h, rev).await.unwrap();
    let blocked = f.tick().await;
    assert!(blocked.flight.is_none() && blocked.blocked.unwrap().contains("not landed"));
    let (mut plan, rev) = Plan::load(h).await.unwrap();
    plan.landed
        .get_mut("builder")
        .unwrap()
        .insert(MAIN.into(), vec!["linux-x86_64".into()]);
    plan.save(h, rev).await.unwrap();
    let mut p = f.tick().await;
    assert!(p.flight.as_ref().unwrap().force.is_some());
    p.landed
        .get_mut("builder")
        .unwrap()
        .insert(MAIN.into(), vec!["macos-arm64".into()]);
    p.save(h, h.doc_get(SET).await.unwrap().unwrap().revision)
        .await
        .unwrap();
    let local = Fake::new(false);
    f.apply(&p, &local).await.unwrap();
    assert!(local.calls.lock().unwrap().is_empty());
    assert_eq!(f.report().await["units"]["builder"]["build"], BASE);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn idle_with_identified_incomplete_slots_restores_the_journal_pair() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    let local = Fake::new(false);
    let (candidate, prior) = pair();
    *local.image.lock().unwrap() = Inspection::Incomplete { candidate, prior };
    tokio::select! {
        ended = f.apply(&p, &local) => ended.unwrap(),
        _ = f.answer("rules", "req.rules.set", json!({"changed":1})) => panic!("pinned"),
    }
    let report = f.report().await;
    assert_eq!(report["units"]["builder"]["installed"], OLD);
    assert_eq!(report["units"]["builder"]["state"], "idle");
    assert_eq!(report["units"]["builder"]["failed_builds"], json!([]));
    assert_eq!(*local.calls.lock().unwrap(), ["rollback", "health"]);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn idle_without_resolvable_slots_stops_before_rollback_or_build() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    let local = Fake::new(false);
    let (candidate, mut prior) = pair();
    prior.build = BUILD.into();
    *local.image.lock().unwrap() = Inspection::Incomplete { candidate, prior };
    f.apply(&p, &local).await.unwrap();
    let report = f.report().await;
    assert!(report["units"]["builder"]["installed"].is_null());
    assert_eq!(report["units"]["builder"]["state"], "broken");
    assert!(local.calls.lock().unwrap().is_empty());
    running.stop().await.unwrap();
}

async fn history(f: &Fleet, bytes: usize) -> Plan {
    f.seed().await;
    let p = f.tick().await;
    let h = f.hub("deploy");
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    d.value["units"]["builder"]["failed"][OLD] = json!("x".repeat(bytes));
    h.doc_update(HOST, d.value, d.revision).await.unwrap();
    p
}

#[tokio::test(start_paused = true)]
async fn full_history_stops_before_work_and_reconciles_its_alert_once() {
    let (f, running) = memory().await;
    let p = history(&f, 1024 * 1024 - 16384).await;
    let local = Fake::new(false);
    f.apply(&p, &local).await.unwrap();
    f.apply(&p, &local).await.unwrap();
    let report = f.report().await;
    assert_eq!(
        report["units"]["builder"]["reason"],
        hgl_ai_deploy::proto::DEPLOY_HISTORY_FULL
    );
    assert!(local.calls.lock().unwrap().is_empty());
    for _ in 0..2 {
        assert!(f.tick().await.health.active["demo"].contains(&format!("broken-{MAIN}")));
    }
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn last_admitted_change_can_save_a_broken_restoration_and_alert() {
    let (f, running) = memory().await;
    let p = history(&f, 1024 * 1024 - 20000).await;
    let mut local = Fake::new(true);
    local.broken = true;
    f.apply(&p, &local).await.unwrap();
    let report = f.report().await;
    assert_eq!(report["units"]["builder"]["reason"], "rollback failed");
    assert!(serde_json::to_vec(&report).unwrap().len() < 1024 * 1024);
    assert!(f.tick().await.health.active["demo"].contains(&format!("broken-{MAIN}")));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn restart_reports_a_bridge_that_did_not_stop() {
    let (f, running) = memory().await;
    f.seed().await;
    let h = f.hub("deploy");
    let rules = f.hub("rules");
    let rev = rules.doc_get(RULES).await.unwrap().unwrap().revision;
    rules
        .doc_update(RULES, json!({"dispatch_hold":{"next":0}}), rev)
        .await
        .unwrap();
    let args = ["restart".into(), "demo".into()];
    let (result, ()) = tokio::join!(hgl_ai_deploy::command(h, &args), async {
        let hold = f
            .answer("rules", "req.rules.set", json!({"changed":2}))
            .await;
        assert_eq!(hold.body["key"], "dispatch_hold.0");
        assert!(hold.body["value"]["until"].is_null());
        let mut d = h.doc_get(HOST).await.unwrap().unwrap();
        d.value["restarts"]["0"] = json!("Refused");
        h.doc_update(HOST, d.value, d.revision).await.unwrap();
    });
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("bridge did not stop")
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn busy_status_can_clear_before_or_after_rollback_but_has_a_limit() {
    for (attempts, after_rollback) in [
        (2, false),
        (2, true),
        (usize::MAX, false),
        (usize::MAX, true),
    ] {
        let (f, running) = memory().await;
        let (p, local) = interrupted(&f).await;
        let (candidate, prior) = pair();
        *local.image.lock().unwrap() = Inspection::Incomplete { candidate, prior };
        *local.unavailable.lock().unwrap() = (attempts, after_rollback);
        let stuck = attempts == usize::MAX;
        f.apply(&p, &local).await.unwrap();
        let r = f.report().await;
        let record = &r["units"]["builder"];
        assert_eq!(record["state"], if stuck { "broken" } else { "idle" });
        assert_eq!(record["installed"].as_str(), (!stuck).then_some(OLD));
        assert_eq!(
            local
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| **call == "rollback")
                .count(),
            usize::from(!stuck || after_rollback)
        );
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn an_ordinary_landing_needs_no_deploy_artifact() {
    let (f, running) = memory().await;
    f.seed_platforms("builder", None, &["linux-x86_64"], false)
        .await;
    f.builder_platforms(&["linux-x86_64", "macos-arm64"]);
    let h = f.hub("deploy");
    let mut host = h.doc_get(HOST).await.unwrap().unwrap();
    host.value["units"]["deploy"] = host.value["units"]["builder"].clone();
    h.doc_update(HOST, host.value, host.revision).await.unwrap();
    let dir = f.dir.path().join(OLD).join("deploy");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("unit.toml"),
        "name = 'deploy'\njob = 'demo'\nplatforms = ['linux-x86_64']\n",
    )
    .unwrap();
    let p = f.tick().await;
    assert_eq!(p.release.units.len(), 1);
    assert_eq!(p.release.units["builder"].builds.len(), 1);
    assert_eq!(p.release.units["builder"].runs.len(), 1);
    assert_eq!(p.flight.as_ref().unwrap().op().build, BUILD);
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["build"], BUILD);
    assert_eq!(f.report().await["units"]["deploy"]["build"], BASE);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn target_manifest_is_required_at_signing_and_on_both_sides_of_staging() {
    for after_stage in [false, true] {
        let (f, running) = memory().await;
        f.seed_platforms("builder", None, &["linux-x86_64"], false)
            .await;
        f.builder_platforms(&["macos-arm64"]);
        let blocked = f.tick().await;
        assert!(blocked.flight.is_none());
        assert!(blocked.blocked.unwrap().contains("unsupported platform"));

        f.builder_platforms(&["linux-x86_64"]);
        let p = f.tick().await;
        let mut local = Fake::new(false);
        if after_stage {
            local.remove_manifest = Some(f.opts.manifests.join(MAIN).join("builder/unit.toml"));
        } else {
            f.builder_platforms(&["macos-arm64"]);
        }
        f.apply(&p, &local).await.unwrap();
        let report = f.report().await;
        let record = &report["units"]["builder"];
        assert_eq!(record["build"], BASE);
        let reason = record["reason"].as_str().unwrap();
        if after_stage {
            assert!(reason.contains("missing manifest"));
            assert_eq!(*local.calls.lock().unwrap(), ["check"]);
        } else {
            assert!(reason.contains("unsupported platform"));
            assert!(local.calls.lock().unwrap().is_empty());
        }
        running.stop().await.unwrap();
    }
}

async fn store_missing_build(f: &Fleet) -> Value {
    let mut b = example("builder/evt.builder.not_run.v1.examples/ok/no-builder")["body"].clone();
    let id = b["id"].as_str().unwrap().to_owned();
    b["purpose"] = json!("artifact");
    b["head"] = json!(MAIN);
    b["arch"] = json!("x86_64");
    let mut doc = b.clone();
    doc["asked"] = f.work("builder", "build", BUILD).await["asked"].clone();
    doc["asked"]["event"]["body"]["id"] = json!(id);
    f.check("doc.builder.build.v2", &doc);
    f.hub("builder")
        .doc_create(&format!("doc.builder.build.{id}"), doc)
        .await
        .unwrap();
    b
}

#[tokio::test(start_paused = true)]
async fn ordinary_roll_still_retries_missing_builds_after_upgrade() {
    for legacy in [false, true] {
        let (f, running) = memory().await;
        restore_pre_upgrade(&f, false).await;
        let b = store_missing_build(&f).await;
        let id = b["id"].as_str().unwrap().to_owned();
        if legacy {
            let h = f.hub("deploy");
            let (mut p, rev) = Plan::load(h).await.unwrap();
            p.builds.remove(BUILD);
            p.retries.insert(id.clone(), "builder".into());
            p.save(h, rev).await.unwrap();
        } else {
            f.publish("builder", "not_run", b).await;
        }
        let tick = f.tick();
        tokio::pin!(tick);
        let retry = tokio::select! {
            p = &mut tick => panic!("no build retry: {:?}", p.blocked),
            retry = f.answer("builder", "req.builder.again", json!({"id":"20261218-181500-101010"})) => retry,
        };
        assert_eq!(retry.body["id"], id);
        assert!(tick.await.flight.is_none());
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn legacy_replacement_chain_retries_until_a_new_build_supersedes_it() {
    let (f, running) = memory().await;
    restore_pre_upgrade(&f, false).await;
    replace(f.hub("builder"), &format!("doc.builder.build.{BUILD}")).await;
    let missing = store_missing_build(&f).await;
    let id = missing["id"].as_str().unwrap();
    let h = f.hub("deploy");
    let (mut p, rev) = Plan::load(h).await.unwrap();
    p.retried.insert(BUILD.into(), id.into());
    p.retries.insert(id.into(), "builder".into());
    p.save(h, rev).await.unwrap();
    let refuse = || {
        f.reply(
            "builder",
            "req.builder.again",
            Reply::refused("unavailable"),
        )
    };
    for _ in 0..2 {
        let tick = f.tick();
        tokio::pin!(tick);
        let retry = tokio::select! {
            p = &mut tick => panic!("lost replacement retry: {:?}", p.blocked),
            retry = refuse() => retry,
        };
        assert_eq!(retry.body["id"], id);
        let p = tick.await;
        assert!(p.flight.is_none() && p.retries.contains_key(id));
    }
    let (b, run) = fresh_pair(&f).await;
    f.result(b.clone()).await;
    f.result(run).await;
    let p = tokio::select! {
        p = f.tick() => p,
        _ = refuse() => panic!("superseded build retry"),
    };
    assert_eq!(p.flight.unwrap().op().build, b["id"]);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn ordinary_roll_defers_tests_of_a_replaced_artifact() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let missing = "20261218-181000-010101";
    queue_not_run(&f, missing).await;
    let (p, _) = tokio::join!(
        f.tick(),
        f.reply("tester", "req.tester.again", Reply::refused("unavailable"))
    );
    assert!(p.flight.is_none() && p.retries.contains_key(missing));
    let replacement = "20261218-190000-1f2e3d";
    replace(f.hub("builder"), &format!("doc.builder.build.{BUILD}")).await;
    let mut b = f.work("builder", "build", BUILD).await;
    b.as_object_mut().unwrap().remove("replaced");
    b["id"] = json!(replacement);
    b["asked"]["event"]["body"]["id"] = json!(replacement);
    f.result(b).await;
    let mut pass = f.work("tester", "run", RUN).await;
    pass["id"] = json!("20261218-191000-101010");
    pass["build"] = json!(replacement);
    pass["asked"]["event"]["build"] = json!(replacement);
    f.result(pass).await;
    let p = tokio::select! {
        p = f.tick() => p,
        _ = f.reply("tester", "req.tester.again", Reply::refused("unavailable")) =>
            panic!("retried tests of the replaced artifact"),
    };
    assert_eq!(p.flight.as_ref().unwrap().op().build, replacement);
    assert!(p.retries.contains_key(missing));
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["build"], replacement);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn replay_cannot_promote_an_older_pass_over_a_failed_build() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let mut original = f.work("builder", "build", BUILD).await;
    let mut failed = original.clone();
    failed["id"] = json!("20261218-181000-abc123");
    failed["asked"]["event"]["body"]["id"] = failed["id"].clone();
    failed["status"] = json!("fail");
    f.result(failed).await;
    original.as_object_mut().unwrap().remove("asked");
    f.publish("builder", "built", original).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.blocked.unwrap().contains("failed"));
    running.stop().await.unwrap();
}

const FRESH_BUILD: &str = "20261218-181001-aabbcc";
const FRESH_RUN: &str = "20261218-181002-aabbcc";

async fn fresh_pair(f: &Fleet) -> (Value, Value) {
    let mut build = f.work("builder", "build", BUILD).await;
    build.as_object_mut().unwrap().remove("replaced");
    build["id"] = json!(FRESH_BUILD);
    build["asked"]["event"]["body"]["id"] = build["id"].clone();
    let mut run = f.work("tester", "run", RUN).await;
    run["id"] = json!(FRESH_RUN);
    run["build"] = build["id"].clone();
    run["asked"]["event"]["build"] = run["build"].clone();
    (build, run)
}

async fn short_result(f: &Fleet, mut doc: Value) {
    doc["total_steps"] = json!(doc["steps"].as_array().unwrap().len() + 1);
    f.result(doc).await;
}

async fn remove_short_count(f: &Fleet, unit: &str, id: &str) -> String {
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert_eq!(p.blocked.unwrap(), format!("incomplete work at {id}"));
    let (kind, schema) = if unit == "builder" {
        ("build", "doc.builder.build.v2")
    } else {
        ("run", "doc.tester.run.v1")
    };
    let key = format!("doc.{unit}.{kind}.{id}");
    let h = f.hub(unit);
    let mut d = h.doc_get(&key).await.unwrap().unwrap();
    d.value
        .as_object_mut()
        .unwrap()
        .remove("total_steps")
        .unwrap();
    f.check(schema, &d.value);
    h.doc_update(&key, d.value, d.revision).await.unwrap();
    key
}

async fn check_short_source(unit: &str) {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let (mut build, mut run) = fresh_pair(&f).await;
    let restatement = if unit == "builder" {
        &mut build
    } else {
        &mut run
    };
    let source = "20261218-181000-ccddff";
    let mut original = restatement.clone();
    original["id"] = json!(source);
    if unit == "builder" {
        original["asked"]["event"]["body"]["id"] = json!(source);
    }
    restatement.as_object_mut().unwrap().remove("total_steps");
    restatement["reused"] = json!({"from":source,"how":"pass","host":original["host"]});
    short_result(&f, original).await;
    f.result(build).await;
    f.result(run).await;
    remove_short_count(&f, unit, source).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.blocked.unwrap().contains(source));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_restatement_cannot_hide_a_short_builder_event() {
    check_short_source("builder").await;
}

#[tokio::test(start_paused = true)]
async fn a_restatement_cannot_hide_a_short_tester_event() {
    check_short_source("tester").await;
}

const INPUT: &str = "20261218-181000-ccddff";

async fn indirect_build(f: &Fleet, key: &Credential, packed: bool, arch: &str) {
    let inputs = packed.then(|| {
        json!([{
            "unit":"builder","version":MAIN,"platform":"linux","arch":"x86_64","build":INPUT
        }])
    });
    f.seed_platforms("builder", inputs, &["linux-x86_64"], false)
        .await;
    let (mut artifact, run) = fresh_pair(f).await;
    artifact["tree"] = run["tree"].clone();
    let mut source = artifact.clone();
    source["id"] = json!(INPUT);
    source["asked"]["event"]["body"]["id"] = json!(INPUT);
    source["arch"] = json!(arch);
    f.result(source).await;
    if packed {
        let mut pass = run;
        pass["build"] = json!(INPUT);
        pass["asked"]["event"]["build"] = json!(INPUT);
        f.result(pass).await;
        request_signed_roll(f, key, "release", PACKAGE).await;
    } else {
        artifact["reused"] = json!({"from":INPUT,"how":"pass","host":artifact["host"]});
        f.result(artifact).await;
        f.result(run).await;
    }
}

async fn check_indirect_platform(packed: bool) {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    indirect_build(&f, &key, packed, "aarch64").await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.blocked.unwrap().contains(INPUT));
    assert_eq!(p.builds[INPUT].platform, "linux-arm64");
    let h = f.hub("builder");
    let path = format!("doc.builder.build.{INPUT}");
    let mut d = h.doc_get(&path).await.unwrap().unwrap();
    d.value["arch"] = json!("x86_64");
    f.check("doc.builder.build.v2", &d.value);
    h.doc_update(&path, d.value, d.revision).await.unwrap();
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.blocked.unwrap().contains(INPUT));
    let mut event = f.work("builder", "build", INPUT).await;
    event.as_object_mut().unwrap().remove("asked");
    f.publish("builder", "built", event).await;
    let p = f.tick().await;
    assert_eq!(p.builds[INPUT].platform, "linux-x86_64");
    let helper = Fake::new(false);
    f.apply(&p, &helper).await.unwrap();
    assert_eq!(
        *helper.calls.lock().unwrap(),
        ["check", "install", "health"]
    );
    running.stop().await.unwrap();
}

async fn check_indirect_unit_after_signing(packed: bool) {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    indirect_build(&f, &key, packed, "x86_64").await;
    let p = f.tick().await;
    let order = p.flight.as_ref().unwrap();
    let mut event = f.work("builder", "build", INPUT).await;
    event.as_object_mut().unwrap().remove("asked");
    event["unit"] = json!("tester");
    f.publish("builder", "built", event).await;
    let latest = f.tick().await;
    assert_eq!(latest.flight.unwrap().id(), order.id());
    assert_eq!(latest.builds[INPUT].unit, "tester");
    let helper = Fake::new(false);
    f.apply(&p, &helper).await.unwrap();
    assert!(helper.calls.lock().unwrap().is_empty());
    assert_eq!(f.report().await["units"][&order.op().unit]["build"], BASE);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn restated_source_keeps_its_indexed_platform() {
    check_indirect_platform(false).await;
}

#[tokio::test(start_paused = true)]
async fn packed_input_keeps_its_indexed_platform() {
    check_indirect_platform(true).await;
}

#[tokio::test(start_paused = true)]
async fn agent_rechecks_indexed_unit_for_restated_source() {
    check_indirect_unit_after_signing(false).await;
}

#[tokio::test(start_paused = true)]
async fn agent_rechecks_indexed_unit_for_packed_input() {
    check_indirect_unit_after_signing(true).await;
}

#[tokio::test(start_paused = true)]
async fn a_shared_tree_does_not_replace_the_indexed_artifact_identity() {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    indirect_build(&f, &key, false, "x86_64").await;
    let h = f.hub("builder");
    let path = format!("doc.builder.build.{INPUT}");
    let original = h.doc_get(&path).await.unwrap().unwrap();
    let mut rev = original.revision;
    for (field, value) in [
        ("purpose", "gate"),
        ("version", OLD),
        ("head", OLD),
        ("base_sha", OLD),
    ] {
        let mut d = original.value.clone();
        d[field] = json!(value);
        f.check("doc.builder.build.v2", &d);
        rev = h.doc_update(&path, d, rev).await.unwrap();
        let p = f.tick().await;
        assert!(
            p.flight.is_none() && p.blocked.unwrap().contains(INPUT),
            "{field}"
        );
    }
    h.doc_update(&path, original.value, rev).await.unwrap();
    assert!(f.tick().await.flight.is_some());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn signed_release_rejects_a_short_packed_input_event() {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    f.seed_with_package(
        "builder",
        Some(json!([{
            "unit":"builder","version":MAIN,"platform":"linux","arch":"x86_64","build":FRESH_BUILD
        }])),
    )
    .await;
    let (build, _) = fresh_pair(&f).await;
    short_result(&f, build).await;
    request_signed_roll(&f, &key, "release", PACKAGE).await;
    remove_short_count(&f, "builder", FRESH_BUILD).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.blocked.unwrap().contains(FRESH_BUILD));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn override_without_a_build_rejects_a_short_artifact_event() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let (build, run) = fresh_pair(&f).await;
    short_result(&f, build).await;
    f.result(run).await;
    remove_short_count(&f, "builder", FRESH_BUILD).await;
    assert!(override_builder(&f, MAIN).await.is_err());
    assert!(f.tick().await.flight.is_none());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn override_rechecks_a_short_build_event_at_signing_and_on_the_agent() {
    for signed in [false, true] {
        let (f, running) = memory().await;
        f.seed_builder().await;
        replace(f.hub("tester"), &format!("doc.tester.run.{RUN}")).await;
        assert!(f.tick().await.flight.is_none());
        override_builder(&f, MAIN).await.unwrap();
        let signed_order = if signed {
            let p = f.tick().await;
            assert!(p.flight.as_ref().unwrap().force.is_some());
            Some(p)
        } else {
            None
        };
        let mut event = f.work("builder", "build", BUILD).await;
        event.as_object_mut().unwrap().remove("asked");
        event["total_steps"] = json!(event["steps"].as_array().unwrap().len() + 1);
        f.publish("builder", "built", event).await;
        let latest = f.tick().await;
        if let Some(p) = signed_order {
            assert_eq!(latest.flight.unwrap().id(), p.flight.as_ref().unwrap().id());
            let helper = Fake::new(false);
            f.apply(&p, &helper).await.unwrap();
            assert!(helper.calls.lock().unwrap().is_empty());
            assert_eq!(f.report().await["units"]["builder"]["build"], BASE);
        } else {
            assert!(latest.flight.is_none() && latest.blocked.unwrap().contains(BUILD));
        }
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn removing_the_declared_count_cannot_repair_an_incomplete_event() {
    for (unit, id) in [("builder", FRESH_BUILD), ("tester", FRESH_RUN)] {
        let (f, running) = memory().await;
        f.seed_builder().await;
        let (build, run) = fresh_pair(&f).await;
        if unit == "builder" {
            short_result(&f, build).await;
            f.result(run).await;
        } else {
            f.result(build).await;
            short_result(&f, run).await;
        }
        let key = remove_short_count(&f, unit, id).await;
        assert!(f.tick().await.flight.is_none(), "{unit}");
        let h = f.hub(unit);
        let mut d = h.doc_get(&key).await.unwrap().unwrap();
        d.value["total_steps"] = json!(d.value["steps"].as_array().unwrap().len());
        h.doc_update(&key, d.value, d.revision).await.unwrap();
        assert!(f.tick().await.flight.is_none(), "{unit}");
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_pass_requires_complete_final_steps_in_both_records() {
    for builder in [true, false] {
        for status in [
            "running", "fail", "not-run", "stopped", "short", "skipped", "left-out",
        ] {
            let (f, running) = memory().await;
            f.seed_builder().await;
            let (mut build, mut run) = fresh_pair(&f).await;
            // The fixture's successful compile includes a failed first attempt.
            let doc = if builder { &mut build } else { &mut run };
            let n = doc["steps"].as_array().unwrap().len();
            doc["total_steps"] = json!(n);
            if status == "short" {
                doc["steps"] = json!([]);
            } else if status == "left-out" {
                doc["steps"][n - 1]["status"] = json!("skipped");
                doc["steps"][n - 1]["trigger_skip"] = json!("release-only");
            } else {
                doc["steps"][n - 1]["status"] = json!(status);
            }
            f.result(build).await;
            f.result(run).await;
            let p = f.tick().await;
            // Only a build has a row for a step that its trigger leaves out.
            let whole = builder && status == "left-out";
            assert_eq!(
                p.flight.is_some(),
                whole,
                "builder={builder} {status} {:?}",
                p.blocked
            );
            if !whole {
                assert!(p.blocked.unwrap().contains("incomplete work"));
            }
            running.stop().await.unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_agent_rechecks_step_counts_on_reused_work() {
    for (unit, kind, id) in [("builder", "build", BUILD), ("tester", "run", RUN)] {
        let (f, running) = memory().await;
        f.seed().await;
        let source = "20261218-161005-100005";
        let mut original = f.work(unit, kind, id).await;
        original["id"] = json!(source);
        let h = f.hub(unit);
        let key = format!("doc.{unit}.{kind}.{source}");
        let rev = h.doc_create(&key, original.clone()).await.unwrap();
        let mut b = f.work("builder", "build", BUILD).await;
        let mut run = f.work("tester", "run", RUN).await;
        run["id"] = json!("20261218-181002-aabbcc");
        let reuse = json!({"from":source,"how":"pass","host":original["host"]});
        if unit == "builder" {
            b["id"] = json!("20261218-181001-aabbcc");
            b["asked"]["event"]["body"]["id"] = b["id"].clone();
            b["reused"] = reuse;
            run["build"] = b["id"].clone();
            run["asked"]["event"]["build"] = run["build"].clone();
            f.result(b).await;
        } else {
            run["reused"] = reuse;
        }
        f.result(run).await;
        let p = f.tick().await;
        assert!(p.flight.is_some(), "{:?}", p.blocked);
        original["total_steps"] = json!(original["steps"].as_array().unwrap().len() + 1);
        h.doc_update(&key, original, rev).await.unwrap();
        let local = Fake::new(false);
        f.apply(&p, &local).await.unwrap();
        assert!(local.calls.lock().unwrap().is_empty());
        assert_eq!(f.report().await["units"]["builder"]["build"], BASE);
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn reused_release_tests_must_trace_to_the_same_build_work() {
    const GATE: &str = "20261218-160005-100005";
    const TEST: &str = "20261218-161005-100005";
    for (shared, mismatch) in [
        (false, None),
        (true, None),
        (true, Some("head")),
        (true, Some("base_sha")),
        (true, Some("builder")),
    ] {
        let (f, running) = memory().await;
        f.seed_builder().await;
        let mut gate = f.work("builder", "build", BUILD).await;
        gate["id"] = json!(GATE);
        gate["purpose"] = json!("gate");
        gate["head"] = json!(OLD);
        gate["base_sha"] = json!("3333333333333333333333333333333333333333");
        gate.as_object_mut().unwrap().remove("version");
        if !shared {
            // A gate is whole without the steps for `main`.
            let last = gate["steps"].as_array_mut().unwrap().last_mut().unwrap();
            last["status"] = json!("skipped");
            last["trigger_skip"] = json!("main-only");
        }
        let mut source = f.work("tester", "run", RUN).await;
        let mut run = source.clone();
        gate["tree"] = source["tree"].clone();
        source["id"] = json!(TEST);
        source["head"] = gate["head"].clone();
        source["base_sha"] = gate["base_sha"].clone();
        f.result(gate).await;
        if let Some(field) = mismatch {
            source[field] = if field == "builder" {
                json!("another")
            } else {
                json!(MAIN)
            };
        }
        for (key, value) in [("build", GATE), ("purpose", "gate")] {
            source[key] = json!(value);
            source["asked"]["event"][key] = json!(value);
        }
        f.result(source).await;
        if shared {
            let mut artifact = f.work("builder", "build", BUILD).await;
            artifact["tree"] = run["tree"].clone();
            artifact["id"] = json!("20261218-181001-aabbcc");
            artifact["asked"]["event"]["body"]["id"] = artifact["id"].clone();
            artifact["reused"] = json!({"from":GATE,"how":"pass","host":"lab1"});
            run["build"] = artifact["id"].clone();
            run["asked"]["event"]["build"] = run["build"].clone();
            f.result(artifact).await;
        }
        run["id"] = json!("20261218-181002-aabbcc");
        run["reused"] = json!({"from":TEST,"how":"pass","host":"test-a"});
        f.result(run).await;
        let p = f.tick().await;
        assert_eq!(
            p.flight.is_some(),
            shared && mismatch.is_none(),
            "{mismatch:?} {:?}",
            p.blocked
        );
        if !shared {
            assert!(p.blocked.unwrap().contains("different artifact"));
        } else if mismatch.is_some() {
            assert!(p.blocked.unwrap().contains(TEST));
        }
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn builder_reuse_without_tree_requires_both_commits_to_match() {
    for mismatch in [None, Some("head"), Some("base_sha")] {
        let (f, running) = memory().await;
        f.seed_builder().await;
        let mut gate = f.work("builder", "build", BUILD).await;
        assert!(gate["tree"].is_null());
        gate["id"] = json!("20261218-160005-100005");
        gate["purpose"] = json!("gate");
        gate.as_object_mut().unwrap().remove("version");
        if let Some(field) = mismatch {
            gate[field] = json!(OLD);
        }
        let mut artifact = f.work("builder", "build", BUILD).await;
        artifact["reused"] = json!({"from":gate["id"],"how":"pass","host":"lab1"});
        artifact["id"] = json!("20261218-181001-aabbcc");
        artifact["asked"]["event"]["body"]["id"] = artifact["id"].clone();
        let mut run = f.work("tester", "run", RUN).await;
        run["id"] = json!("20261218-181002-aabbcc");
        run["build"] = artifact["id"].clone();
        run["asked"]["event"]["build"] = run["build"].clone();
        f.result(gate).await;
        f.result(artifact).await;
        f.result(run).await;
        let p = f.tick().await;
        assert_eq!(p.flight.is_some(), mismatch.is_none(), "{:?}", p.blocked);
        if mismatch.is_some() {
            assert!(p.blocked.unwrap().contains("different work"));
        }
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn replaced_build_under_reused_tests_recovers_the_build_before_fresh_tests() {
    for purpose in ["gate", "ready"] {
        let (f, running) = memory().await;
        recover_side_build(&f, purpose, true, None).await;
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_late_tester_failure_cannot_displace_the_operator_pass() {
    let (f, running) = memory().await;
    recover_side_build(&f, "gate", false, Some(LateVerdict::Failure)).await;
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_late_reused_verdict_cannot_displace_the_operator_pass() {
    let (f, running) = memory().await;
    recover_side_build(&f, "ready", false, Some(LateVerdict::ReusedPass)).await;
    running.stop().await.unwrap();
}

async fn recover_side_build(f: &Fleet, purpose: &str, legacy: bool, late: Option<LateVerdict>) {
    f.seed().await;
    f.pin(&["deploy"]).await;
    let side = "20261218-161005-100005";
    let (mut artifact, mut run) = fresh_pair(f).await;
    let gate = maker_record(side, purpose, &run["tree"]);
    f.result(gate.clone()).await;
    artifact["tree"] = run["tree"].clone();
    artifact["reused"] = json!({"from":side,"how":"pass","host":"lab1"});
    f.result(artifact.clone()).await;
    let mut source = run.clone();
    source["id"] = json!("20261218-172005-100005");
    source["head"] = gate["head"].clone();
    source["base_sha"] = gate["base_sha"].clone();
    if purpose == "ready" {
        source.as_object_mut().unwrap().remove("base_sha");
        source["notify"] = gate["notify"].clone();
        source["asked"]["event"]["notify"] = gate["notify"].clone();
        source["asked"]["event"]["ask"] = gate["asked"]["request"]["env"]["id"].clone();
    }
    for (key, value) in [("build", side), ("purpose", purpose)] {
        source[key] = json!(value);
        source["asked"]["event"][key] = json!(value);
    }
    run["reused"] = json!({"from":source["id"],"how":"pass","host":"test-a"});
    f.result(source).await;
    f.result(run.clone()).await;
    // Both builds share a maker. Prove that the reused verdict admits
    // this artifact before replacing the side build during staging.
    let before = f.tick().await;
    assert_eq!(
        before.release.units["builder"].runs["linux-x86_64"],
        FRESH_RUN
    );
    assert_eq!(before.flight.as_ref().unwrap().op().build, FRESH_BUILD);
    let mut local = Fake::new(false);
    local.replace = Some((
        f.clients["builder"].clone(),
        format!("doc.builder.build.{side}"),
    ));
    f.apply(&before, &local).await.unwrap();
    assert_eq!(*local.calls.lock().unwrap(), ["check"]);
    assert_eq!(f.report().await["units"]["builder"]["build"], BASE);
    assert!(f.tick().await.flight.is_none());

    // Replacing the common maker invalidates the artifact first.
    let rebuilt = "20261218-182000-aabbcc";
    let artifact_run = "20261218-182001-aabbcc";
    let p = f.tick().await;
    assert_eq!(p.retries.keys().collect::<Vec<_>>(), [FRESH_BUILD]);
    let (p, retry) = tokio::join!(
        f.tick(),
        f.answer("builder", "req.builder.again", json!({"id":rebuilt}))
    );
    assert_eq!(retry.body["id"], FRESH_BUILD);
    assert!(p.flight.is_none());
    artifact.as_object_mut().unwrap().remove("reused");
    artifact["id"] = json!(rebuilt);
    artifact["asked"]["event"]["body"]["id"] = json!(rebuilt);
    f.result(artifact).await;
    // A restatement of the previously admissible tests on the rebuilt
    // artifact still names the replaced side build through its source.
    run["id"] = json!(artifact_run);
    run["build"] = json!(rebuilt);
    run["asked"]["event"]["build"] = json!(rebuilt);
    f.result(run.clone()).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.blocked.unwrap().contains(side));
    assert_eq!(p.retries.keys().collect::<Vec<_>>(), [side]);
    assert_eq!(p.retries[side], "builder");
    // Resume an old writer's queue, which targeted the artifact run.
    if legacy {
        let h = f.hub("deploy");
        let (mut saved, rev) = Plan::load(h).await.unwrap();
        saved.retries.clear();
        saved.retries.insert(artifact_run.into(), "tester".into());
        saved.save(h, rev).await.unwrap();
        let p = tokio::select! {
            p = f.tick() => p,
            _ = f.reply("tester", "req.tester.again", Reply::refused("run is still in force")) =>
                panic!("retried the test before its side build"),
        };
        assert_eq!(p.retries.keys().collect::<Vec<_>>(), [side]);
    }
    let next = "20261218-190000-101010";
    let (p, retry) = tokio::join!(
        f.tick(),
        f.answer("builder", "req.builder.again", json!({"id":next}))
    );
    assert_eq!(retry.body["id"], side);
    assert!(p.retries.is_empty() && p.flight.is_none());
    assert_eq!(p.waiting[artifact_run], side);
    assert!(
        f.opts
            .recover(f.hub("operator"), artifact_run, "early")
            .await
            .is_err()
    );
    let mut missing =
        example("builder/evt.builder.not_run.v1.examples/ok/no-builder")["body"].clone();
    missing["purpose"] = json!(purpose);
    missing["arch"] = json!("x86_64");
    missing["head"] = gate["head"].clone();
    f.publish("builder", "not_run", missing.clone()).await;
    missing["id"] = json!(next);
    f.publish("builder", "not_run", missing.clone()).await;
    f.pin(&[]).await;
    let successor = "20261218-190003-101010";
    let (p, retry) = tokio::join!(
        f.tick(),
        f.answer("builder", "req.builder.again", json!({"id":successor}))
    );
    assert_eq!(retry.body["id"], next);
    assert!(p.retries.is_empty() && !p.builds.contains_key(next));
    assert_eq!(p.retried[next], successor);
    assert_eq!(p.flight.as_ref().unwrap().op().unit, "deploy");
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let mut repaired = f.work("builder", "build", side).await;
    repaired.as_object_mut().unwrap().remove("replaced");
    repaired["id"] = json!(successor);
    f.result(repaired).await;
    missing["id"] = json!(successor);
    f.publish("builder", "not_run", missing).await;
    // A new ID restating the same stale verdict is no better.
    run["id"] = json!("20261218-190001-101010");
    f.result(run).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.blocked.unwrap().contains(side));
    assert!(p.retries.is_empty());
    assert!(
        f.opts
            .recover(f.hub("operator"), artifact_run, "superseded")
            .await
            .is_err()
    );
    let concurrent = late.is_some();
    f.recover("tester", "20261218-190001-101010", late).await;
    let p = f.tick().await;
    assert_eq!(p.runs[rebuilt], "20261218-191003-abcdef");
    if concurrent {
        assert!(p.verdicts.contains_key("20261218-191005-abcdef"));
    }
    assert!(p.retries.is_empty());
    assert_eq!(p.flight.as_ref().unwrap().op().build, rebuilt);
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["build"], rebuilt);
}

#[tokio::test(start_paused = true)]
async fn still_in_force_retires_only_the_refused_attempt() {
    let (f, running) = memory().await;
    f.seed().await;
    f.pin(&["deploy"]).await;
    replace(f.hub("tester"), &format!("doc.tester.run.{RUN}")).await;
    assert_eq!(f.tick().await.retries[RUN], "tester");
    f.pin(&[]).await;
    let refuse = || {
        f.reply(
            "tester",
            "req.tester.again",
            Reply::refused(format!(
                "run is still in force: `hgl-ai test override fresh {RUN} --reason TEXT`"
            )),
        )
    };
    let (p, retry) = tokio::join!(f.tick(), refuse());
    assert_eq!(retry.body["id"], RUN);
    assert!(p.retries.is_empty() && p.retried.is_empty());
    assert_eq!(p.waiting[RUN], RUN);
    assert_eq!(p.flight.as_ref().unwrap().op().unit, "deploy");
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let p = tokio::select! {
        p = f.tick() => p,
        _ = refuse() => panic!("retried a permanent refusal"),
    };
    assert!(p.flight.is_none() && p.retries.is_empty());
    assert_eq!(f.report().await["units"]["builder"]["build"], BASE);
    let mut fresh = f.work("tester", "run", RUN).await;
    fresh.as_object_mut().unwrap().remove("replaced");
    fresh["id"] = json!(FRESH_RUN);
    f.result(fresh).await;
    assert_eq!(f.tick().await.flight.unwrap().op().build, BUILD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn mixed_gates_wait_for_the_mac_build_and_its_own_full_release_pass() {
    mixed_gates(true, false).await;
    mixed_gates(false, false).await;
    mixed_gates(false, true).await;
}

async fn mixed_gates(install_mac: bool, replace_mac: bool) {
    const MAC: &str = "macos-arm64";
    const MAC_BUILD: &str = "20261218-162020-123456";
    const MAC_RUN: &str = "20261218-172255-123456";
    let (mut f, running) = memory().await;
    f.seed_platforms("builder", None, &["linux-x86_64", MAC], true)
        .await;
    f.pin(&["deploy"]).await;
    if !install_mac {
        // Even without permission to install on Mac, the gate requires its proof.
        f.builder_platforms(&["linux-x86_64"]);
    }
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.blocked.unwrap().contains(MAC));

    let mut b = f.work("builder", "build", BUILD).await;
    b["id"] = json!(MAC_BUILD);
    b["platform"] = json!("macos");
    b["arch"] = json!("aarch64");
    for k in ["id", "platform", "arch"] {
        b["asked"]["event"]["body"][k] = b[k].clone();
    }
    f.result(b).await;
    let mut late =
        example("tester/evt.tester.verdict.v1.examples/ok/rehearsal-fail")["body"].clone();
    late["status"] = json!("pass");
    late["word"] = json!("pass");
    late["steps"][0]["status"] = json!("pass");
    late["steps"][0]["exit"] = json!(0);
    late.as_object_mut().unwrap().remove("reason");
    f.publish("tester", "verdict", late.clone()).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.blocked.unwrap().contains(MAC_BUILD));
    assert!(!p.verdicts.contains_key(late["id"].as_str().unwrap()));

    // The Mac host runs only builder. Its Linux peer also runs deploy.
    if install_mac {
        let mut mac = f.report().await;
        mac["platform"] = json!(MAC);
        mac["units"].as_object_mut().unwrap().remove("deploy");
        f.hub("deploy")
            .doc_create("doc.deploy.host.apple", mac)
            .await
            .unwrap();
    }
    let mut v = f.work("tester", "run", RUN).await;
    v["build"] = json!(MAC_BUILD);
    v["asked"]["event"]["build"] = json!(MAC_BUILD);
    v["id"] = json!("20261218-172254-123456");
    f.result(v.clone()).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.blocked.unwrap().contains("wrong release tests"));
    v["id"] = json!(MAC_RUN);
    v["platform"] = json!("macos");
    v["arch"] = json!("aarch64");
    f.result(v).await;
    f.pin(&[]).await;
    let p = f.tick().await;
    let flight = p.flight.as_ref().unwrap();
    assert_eq!(p.release.units["builder"].runs[MAC], MAC_RUN);
    assert_eq!(p.release.units["deploy"].runs.len(), 1);
    if install_mac {
        assert_eq!(flight.op().host, "apple");
        assert_eq!(flight.op().build, MAC_BUILD);
        f.opts.host = "apple".into();
    } else {
        assert_eq!(flight.op().host, "demo");
        assert_eq!(flight.op().build, BUILD);
    }
    let mut local = Fake::new(false);
    if replace_mac {
        local.replace = Some((
            f.clients["tester"].clone(),
            format!("doc.tester.run.{MAC_RUN}"),
        ));
    }
    f.apply(&p, &local).await.unwrap();
    if replace_mac {
        assert_eq!(*local.calls.lock().unwrap(), ["check"]);
        assert_eq!(f.report().await["units"]["builder"]["build"], BASE);
    } else {
        assert_eq!(*local.calls.lock().unwrap(), ["check", "install", "health"]);
    }
    if install_mac {
        let linux = f.tick().await.flight.unwrap();
        assert_eq!(linux.op().host, "demo");
        assert_eq!(linux.op().build, BUILD);
    }
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn failed_partial_stale_and_unrelated_runs_cannot_authorize_a_roll() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let original = f.work("tester", "run", RUN).await;
    for (n, (field, value)) in [
        ("status", json!("fail")),
        ("full", json!(false)),
        ("head", json!(OLD)),
        ("base_sha", json!(OLD)),
        ("unit", json!("deploy")),
        ("builder", json!("another")),
    ]
    .into_iter()
    .enumerate()
    {
        let mut v = original.clone();
        v["id"] = json!(format!("20261218-181000-{n:06x}"));
        v[field] = value;
        v["asked"]["event"]["unit"] = v["unit"].clone();
        f.result(v).await;
        let p = f.tick().await;
        assert!(p.flight.is_none() && p.blocked.is_some(), "{field}");
    }
    let mut replay = original;
    replay.as_object_mut().unwrap().remove("asked");
    replay["word"] = json!("pass");
    f.publish("tester", "verdict", replay).await;
    assert!(f.tick().await.flight.is_none());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn retry_of_reused_tests_names_the_artifact_run_and_waits_for_its_answer() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let maker = "20261218-164000-aabbcc";
    let h = f.hub("tester");
    let key = format!("doc.tester.run.{RUN}");
    let mut d = h.doc_get(&key).await.unwrap().unwrap();
    let mut source = d.value.clone();
    source["id"] = json!(maker);
    source["purpose"] = json!("gate");
    let original = format!("doc.tester.run.{maker}");
    h.doc_create(&original, source).await.unwrap();
    replace(h, &original).await;
    d.value["reused"] = json!({"from":maker,"how":"pass","host":"demo"});
    f.check("doc.tester.run.v1", &d.value);
    h.doc_update(&key, d.value, d.revision).await.unwrap();
    let p = f.tick().await;
    assert!(
        p.blocked.as_deref().unwrap().contains(maker),
        "{:?}",
        p.blocked
    );
    let new = "20261218-181000-010101";
    let (p, retry) = tokio::join!(
        f.tick(),
        f.answer("tester", "req.tester.again", json!({"id":new}))
    );
    assert_eq!(retry.body["id"], RUN);
    assert!(p.retries.is_empty());
    assert_eq!(f.tick().await.retried[RUN], new);
    queue_not_run(&f, new).await;
    let (mut pending, retry) = tokio::join!(
        f.tick(),
        f.reply("tester", "req.tester.again", Reply::refused("unavailable"))
    );
    assert_eq!(retry.body["id"], new);
    assert_eq!(pending.runs[BUILD], new);
    assert!(pending.flight.is_none());

    // Before not-run attempts were indexed, this retry survived a restart
    // with runs[BUILD] still pointing at the replaced original verdict.
    pending.runs.insert(BUILD.into(), RUN.into());
    let deploy = f.hub("deploy");
    let rev = deploy.doc_get(SET).await.unwrap().unwrap().revision;
    pending.save(deploy, rev).await.unwrap();
    let (p, retry) = tokio::join!(
        f.tick(),
        f.answer(
            "tester",
            "req.tester.again",
            json!({"id":"20261218-181500-101010"})
        )
    );
    assert_eq!(retry.body["id"], new);
    assert!(p.retries.is_empty());
    running.stop().await.unwrap();
}

async fn queue_not_run(f: &Fleet, id: &str) {
    let missing = store_not_run(f, id).await;
    f.publish("tester", "not_run", missing).await;
}

async fn store_not_run(f: &Fleet, id: &str) -> Value {
    let mut missing = example("tester/evt.tester.not_run.v1.examples/ok/no-tester")["body"].clone();
    missing["id"] = json!(id);
    missing["head"] = json!(MAIN);
    missing["purpose"] = json!("artifact");
    missing["build"] = json!(BUILD);
    let mut record = missing.clone();
    record["asked"] = f.work("tester", "run", RUN).await["asked"].clone();
    f.check("doc.tester.run.v1", &record);
    f.hub("tester")
        .doc_create(&format!("doc.tester.run.{id}"), record)
        .await
        .unwrap();
    missing
}

#[tokio::test(start_paused = true)]
async fn provider_order_follows_manifests_and_allows_self_consumption() {
    let (f, running) = memory().await;
    f.seed().await;
    for (name, extra) in [
        (
            "builder",
            "provides = ['evt.deploy.question.v1']\nconsumes = ['evt.deploy.question.v1','note.assign.v1']",
        ),
        ("deploy", "provides = ['note.assign.v1']"),
    ] {
        let path = f.dir.path().join(MAIN).join(name).join("unit.toml");
        let orig = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, format!("{orig}{extra}\n")).unwrap();
    }
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().unit, "deploy");
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().unit, "builder");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn failed_rebuild_at_the_same_version_does_not_block_other_units() {
    let (f, running) = memory().await;
    f.seed().await;
    let h = f.hub("deploy");
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    d.value["units"]["builder"]["installed"] = json!(MAIN);
    d.value["units"]["builder"]["failed_builds"] = json!([BUILD]);
    h.doc_update(HOST, d.value, d.revision).await.unwrap();
    let p = f.tick().await;
    assert_eq!(
        p.flight.as_ref().map(|f| f.op().unit.as_str()),
        Some("deploy"),
        "{:?}",
        p.blocked
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_exact_build_on_one_host_keeps_a_partial_roll_exclusive() {
    let (f, running) = memory().await;
    f.seed().await;
    let h = f.hub("deploy");
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    let mut other = d.value.clone();
    other["units"]["builder"]["installed"] = json!(MAIN);
    other["units"]["builder"]["build"] = json!(BUILD);
    h.doc_create("doc.deploy.host.other", other).await.unwrap();
    d.value["units"]["builder"]["failed_builds"] = json!([BUILD]);
    h.doc_update(HOST, d.value, d.revision).await.unwrap();
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert!(p.blocked.unwrap().contains("failed before"));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn old_build_at_the_same_version_has_no_partial_roll_priority() {
    let (f, running) = memory().await;
    f.seed().await;
    let h = f.hub("deploy");
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    d.value["units"]["deploy"]["installed"] = json!(MAIN);
    h.doc_update(HOST, d.value, d.revision).await.unwrap();
    assert_eq!(f.tick().await.flight.unwrap().op().unit, "builder");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_legacy_report_cannot_supply_an_unknown_rollback_build() {
    for landing_known in [true, false] {
        let (f, running) = memory().await;
        f.seed().await;
        let h = f.hub("deploy");
        if !landing_known {
            f.tick().await;
            let mut set = h.doc_get(SET).await.unwrap().unwrap();
            set.value["flight"] = Value::Null;
            for map in ["/landed/builder", "/places/landings/builder"] {
                let map = set.value.pointer_mut(map).unwrap();
                assert!(map.as_object_mut().unwrap().remove(OLD).is_some());
            }
            h.doc_update(SET, set.value, set.revision).await.unwrap();
        }
        let mut d = h.doc_get(HOST).await.unwrap().unwrap();
        for record in d.value["units"].as_object_mut().unwrap().values_mut() {
            record.as_object_mut().unwrap().remove("build");
        }
        h.doc_update(HOST, d.value, d.revision).await.unwrap();
        let p = f.tick().await;
        assert!(p.flight.is_none());
        assert!(p.blocked.unwrap().contains("prior build"));
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn same_version_new_build_clears_rollback_and_idle_replay_reports_liveness() {
    let (f, running) = memory().await;
    f.seed().await;
    let h = f.hub("deploy");
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    d.value["units"]["builder"]["rollback"] =
        json!({"version":MAIN,"build":"20261218-100005-010101","reason":"failed"});
    h.doc_update(HOST, d.value, d.revision).await.unwrap();
    let p = f.tick().await;
    let local = Fake::new(false);
    f.apply(&p, &local).await.unwrap();
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    assert!(d.value["units"]["builder"]["rollback"].is_null());
    d.value["units"]["builder"]["last_round"] = json!("20010101T000000Z");
    h.doc_update(HOST, d.value, d.revision).await.unwrap();
    f.apply(&p, &local).await.unwrap();
    let report = f.report().await;
    assert_eq!(
        report["units"]["builder"]["last_round"],
        report["updated_at"]
    );
    assert_eq!(*local.calls.lock().unwrap(), ["check", "install", "health"]);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn rollback_requires_a_known_installed_version() {
    let (f, running) = memory().await;
    f.seed().await;
    let h = f.hub("deploy");
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    d.value["units"]["builder"]["prior"] = json!(OLD);
    d.value["units"]["builder"]["installed"] = Value::Null;
    h.doc_update(HOST, d.value, d.revision).await.unwrap();
    let error = hgl_ai_deploy::command(h, &["deploy".into(), "rollback".into(), "builder".into()])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("unknown installed version"));
    running.stop().await.unwrap();
}

async fn packed_pair(f: &Fleet) -> (Value, Value) {
    f.seed_with_package(
        "builder",
        Some(json!([{
            "unit":"builder","version":MAIN,"platform":"linux","arch":"x86_64","build":INPUT
        }])),
    )
    .await;
    let (mut artifact, run) = fresh_pair(f).await;
    artifact["asked"]["event"]["body"]["cold"] = json!(false);
    artifact["tree"] = run["tree"].clone();
    (artifact, run)
}

#[tokio::test(start_paused = true)]
async fn a_passing_package_needs_the_packed_builds_own_platform_verdict() {
    for failed in [false, true] {
        let (f, running) = memory().await;
        let packed = json!([{
            "unit":"builder","version":MAIN,"platform":"linux","arch":"x86_64","build":FRESH_BUILD
        }]);
        f.seed_with_package("builder", Some(packed)).await;
        // BUILD passed at the very same landing, but isn't the packed artifact.
        let (artifact, pass) = fresh_pair(&f).await;
        f.result(artifact).await;
        if failed {
            let mut failure = pass.clone();
            failure["id"] = json!("20261218-181003-aabbcc");
            failure["status"] = json!("fail");
            f.result(failure).await;
        }
        let p = f.tick().await;
        assert_eq!(p.flight.as_ref().unwrap().op().build, DEPLOY_BUILD);
        assert!(!p.release.units.contains_key("release"));
        let reason = if failed {
            "did not pass"
        } else {
            "waiting for release tests"
        };
        for unit in ["builder", "release"] {
            assert!(p.stalled[unit].contains(reason));
        }
        assert_eq!(f.tick().await.stalled, p.stalled);
        f.apply(&p, &Fake::new(false)).await.unwrap();
        let pending = f.tick().await;
        assert!(pending.flight.is_none());
        // A verdict for another platform cannot authorize this input.
        let mut other = pass.clone();
        other["id"] = json!("20261218-181004-aabbcc");
        other["platform"] = json!("macos");
        other["arch"] = json!("aarch64");
        f.result(other).await;
        assert!(f.tick().await.flight.is_none());

        f.pin(&["builder"]).await;
        f.result(pass).await;
        let p = f.tick().await;
        assert!(!p.stalled.contains_key("release"));
        assert_eq!(p.flight.as_ref().unwrap().op().build, PACKAGE);
        f.apply(&p, &Fake::new(false)).await.unwrap();
        assert_eq!(f.report().await["units"]["release"]["build"], PACKAGE);
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn package_uses_only_its_platform_and_keeps_the_selected_input_run() {
    let (f, running) = memory().await;
    let packed = json!([{
        "unit":"builder","version":MAIN,"platform":"linux","arch":"x86_64","build":BUILD
    }]);
    // Builder itself still lacks a Mac build. Release packs only Linux.
    f.seed_platforms(
        "builder",
        Some(packed),
        &["linux-x86_64", "macos-arm64"],
        false,
    )
    .await;
    let p = f.tick().await;
    assert!(p.stalled["builder"].contains("macos-arm64"));
    assert_eq!(p.flight.as_ref().unwrap().op().build, PACKAGE);
    let calls = during_staging(&f, &p, async {
        let mut newer = f.work("tester", "run", RUN).await;
        newer["id"] = json!(FRESH_RUN);
        f.result(newer).await;
        assert_eq!(f.tick().await.runs[BUILD], FRESH_RUN);
    })
    .await;
    assert_eq!(calls, ["check"]);
    assert_eq!(f.report().await["units"]["release"]["build"], BASE);
    assert!(f.tick().await.flight.is_none());
    let fresh = f.tick().await;
    f.apply(&fresh, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["release"]["build"], PACKAGE);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn staged_proof_rejects_rewritten_packed_and_reused_work() {
    for packed in [true, false] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = signed_memory(&key).await;
        indirect_build(&f, &key, packed, "x86_64").await;
        let p = f.tick().await;
        let calls = during_staging(&f, &p, async {
            let h = f.hub("builder");
            let path = format!("doc.builder.build.{INPUT}");
            let mut d = h.doc_get(&path).await.unwrap().unwrap();
            d.value["steps"][0]["wall_ms"] = json!(12345);
            h.doc_update(&path, d.value.clone(), d.revision)
                .await
                .unwrap();
            d.value.as_object_mut().unwrap().remove("asked");
            f.publish("builder", "built", d.value).await;
            assert_ne!(
                f.tick().await.builds[INPUT].evidence,
                p.builds[INPUT].evidence
            );
        })
        .await;
        assert_eq!(calls, ["check"], "packed={packed}");
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn directly_packed_artifact_predating_the_index_survives_restatement() {
    for restated in [false, true] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = signed_memory(&key).await;
        let (mut artifact, mut pass) = packed_pair(&f).await;
        pass["build"] = json!(INPUT);
        pass["asked"]["event"]["build"] = json!(INPUT);
        f.result(pass).await;
        // Only the document survives for the build named in the package.
        let mut direct = artifact.clone();
        direct["id"] = json!(INPUT);
        direct["asked"]["event"]["body"]["id"] = json!(INPUT);
        f.check("doc.builder.build.v2", &direct);
        f.hub("builder")
            .doc_create(&format!("doc.builder.build.{INPUT}"), direct)
            .await
            .unwrap();
        if restated {
            artifact["reused"] = json!({"from":INPUT,"host":artifact["host"],"how":"pass"});
            f.result(artifact).await;
        }
        request_signed_roll(&f, &key, "release", PACKAGE).await;
        let p = f.tick().await;
        assert!(!p.builds.contains_key(INPUT));
        assert_eq!(p.builds.contains_key(FRESH_BUILD), restated);
        assert!(p.flight.is_some(), "restated={restated} {:?}", p.blocked);
        f.apply(&p, &Fake::new(false)).await.unwrap();
        assert_eq!(f.report().await["units"]["release"]["build"], PACKAGE);
        running.stop().await.unwrap();
    }
}

// resolve_packages writes work(artifact), even though the version belongs
// to the landed artifact. Ready work has no merge base at all.
async fn packed_reuse(f: &Fleet, purpose: &str) -> (Value, Value) {
    let (mut artifact, run) = packed_pair(f).await;
    let maker = maker_record(INPUT, purpose, &run["tree"]);
    artifact["reused"] = json!({"from":INPUT,"host":maker["host"],"how":"pass"});
    f.result(maker).await;
    (artifact, run)
}

fn maker_record(id: &str, purpose: &str, tree: &Value) -> Value {
    let mut maker = example("builder/doc.builder.build.v2.examples/ok/gate-pass-replaced");
    maker.as_object_mut().unwrap().remove("replaced");
    maker["id"] = json!(id);
    maker["purpose"] = json!(purpose);
    maker["test"] = json!({"release":true});
    maker["tree"] = tree.clone();
    if purpose == "ready" {
        maker.as_object_mut().unwrap().remove("base_sha");
        maker.as_object_mut().unwrap().remove("base");
        let mut ask = example("builder/req.builder.run.v2.examples/ok/ready");
        for field in ["repo", "head"] {
            ask["env"]["about"][field] = maker[field].clone();
            ask["body"][field] = maker[field].clone();
        }
        ask["body"]["unit"] = maker["unit"].clone();
        maker["notify"] = ask["body"]["notify"].clone();
        maker["asked"]["request"] = ask;
    }
    maker["asked"]["request"]["body"]["id"] = json!(id);
    maker
}

#[tokio::test(start_paused = true)]
async fn packed_gate_and_ready_work_prove_the_landed_version() {
    for purpose in ["gate", "ready"] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = signed_memory(&key).await;
        let (artifact, run) = packed_reuse(&f, purpose).await;
        f.result(artifact).await;
        f.result(run).await;
        if purpose == "ready" {
            request_signed_roll(&f, &key, "release", PACKAGE).await;
        }
        let p = f.tick().await;
        assert!(p.flight.is_some(), "{purpose} {:?}", p.blocked);
        let (unit, build) = if purpose == "gate" {
            ("builder", FRESH_BUILD)
        } else {
            ("release", PACKAGE)
        };
        let helper = Fake::new(false);
        f.apply(&p, &helper).await.unwrap();
        assert_eq!(f.report().await["units"][unit]["build"], build);
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn packed_work_requires_the_exact_landed_restatement() {
    for (mismatch, reason) in [
        ("maker", "no landed artifact for packed work"),
        ("tree", "different work at"),
        ("version", "no landed artifact for packed work"),
        ("host", "invalid packed maker"),
        ("evidence", "no landed artifact for packed work"),
    ] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = signed_memory(&key).await;
        let (mut artifact, _) = packed_reuse(&f, "gate").await;
        match mismatch {
            "maker" => {
                // Another passing build of the same tree is not the packed one.
                let mut other = f.work("builder", "build", INPUT).await;
                other["id"] = json!("20261218-160005-100005");
                other["asked"]["request"]["body"]["id"] = other["id"].clone();
                artifact["reused"]["from"] = other["id"].clone();
                f.result(other).await;
            }
            "tree" => artifact["tree"] = json!(OLD),
            "host" => artifact["reused"]["host"] = json!("other"),
            "version" => {
                for field in ["version", "head", "base_sha"] {
                    artifact[field] = json!(OLD);
                }
            }
            _ => {}
        }
        f.result(artifact).await;
        if mismatch == "evidence" {
            let h = f.hub("builder");
            let path = format!("doc.builder.build.{FRESH_BUILD}");
            let mut d = h.doc_get(&path).await.unwrap().unwrap();
            d.value["steps"][0]["wall_ms"] = json!(1);
            h.doc_update(&path, d.value, d.revision).await.unwrap();
        }
        request_signed_roll(&f, &key, "release", PACKAGE).await;
        let p = f.tick().await;
        assert!(p.flight.is_none(), "{mismatch}");
        assert_eq!(p.blocked, Some(format!("{reason} {INPUT}")), "{mismatch}");
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn packed_maker_requires_a_gate_with_base_or_ready_without_base() {
    for (purpose, field, value) in [
        ("ready", "purpose", Some("custom")),
        ("ready", "base_sha", Some(OLD)),
        ("gate", "base_sha", None),
        ("gate", "head", None),
    ] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = signed_memory(&key).await;
        let (artifact, _) = packed_reuse(&f, purpose).await;
        f.result(artifact).await;
        // The document schema permits these shapes. Deploy must reject
        // them when rechecking the work under the landed artifact.
        let h = f.hub("builder");
        let path = format!("doc.builder.build.{INPUT}");
        let mut maker = h.doc_get(&path).await.unwrap().unwrap();
        if let Some(value) = value {
            maker.value[field] = json!(value);
        } else {
            maker.value.as_object_mut().unwrap().remove(field);
        }
        f.check("doc.builder.build.v2", &maker.value);
        h.doc_update(&path, maker.value, maker.revision)
            .await
            .unwrap();
        request_signed_roll(&f, &key, "release", PACKAGE).await;
        let p = f.tick().await;
        assert!(p.flight.is_none(), "{purpose} {field}");
        assert_eq!(
            p.blocked,
            Some(format!("invalid packed maker {INPUT}")),
            "{purpose} {field}"
        );
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn replaced_packed_maker_retries_the_landed_ask_and_waits_for_repacking() {
    check_signed_repack(Reply::refused("build is still in force")).await;
    // As the builder says it now.
    let why = format!(
        "build is still in force; `hgl-ai build override fresh {PACKAGE} --reason TEXT` replaces it"
    );
    check_signed_repack(Reply::refused(why)).await;
    check_signed_repack(Reply::value(json!({"id":"20261218-191002-abcdef"}))).await;
}

async fn check_signed_repack(response: Reply) {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    let (artifact, _) = packed_reuse(&f, "gate").await;
    f.result(artifact).await;
    request_signed_roll(&f, &key, "release", PACKAGE).await;
    replace(f.hub("builder"), &format!("doc.builder.build.{INPUT}")).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.blocked.unwrap().contains(INPUT));
    assert_eq!(p.retries.keys().collect::<Vec<_>>(), [FRESH_BUILD]);
    let next = "20261218-191001-abcdef";
    let (p, retry) = tokio::join!(
        f.tick(),
        f.answer("builder", "req.builder.again", json!({"id":next}))
    );
    assert_eq!(retry.body["id"], FRESH_BUILD);
    assert!(p.flight.is_none());
    let mut replacement = f.work("builder", "build", BUILD).await;
    replacement["id"] = json!(next);
    f.result(replacement).await;
    // The previous deploy queued the package even though only its input
    // was replaced. Loading that queue must not ask for the package.
    let h = f.hub("deploy");
    let (mut saved, rev) = Plan::load(h).await.unwrap();
    saved.retries.insert(PACKAGE.into(), "builder".into());
    saved.save(h, rev).await.unwrap();
    let p = tokio::select! {
        p = f.tick() => p,
        _ = f.reply("builder", "req.builder.again", Reply::refused("build is still in force")) =>
            panic!("retried the still-current package"),
    };
    assert!(p.flight.is_none());
    assert!(p.retries.is_empty());
    assert_eq!(p.waiting[PACKAGE], FRESH_BUILD);
    // Now a fresh override replaced the package itself. It is finally
    // eligible for again. A signed order cannot change to the new build.
    replace(f.hub("builder"), &format!("doc.builder.build.{PACKAGE}")).await;
    let p = f.tick().await;
    assert_eq!(p.retries.keys().collect::<Vec<_>>(), [PACKAGE]);
    let accepted = response.state != hgl_ai_kit::State::Refused;
    let (p, retry) = tokio::join!(f.tick(), f.reply("builder", "req.builder.again", response));
    assert_eq!(retry.body["id"], PACKAGE);
    assert!(p.flight.is_none() && p.retries.is_empty());
    if accepted {
        let mut package = f.work("builder", "build", PACKAGE).await;
        package.as_object_mut().unwrap().remove("replaced");
        package["id"] = json!(p.retried[PACKAGE]);
        package["packed"][0]["build"] = json!(next);
        f.result(package).await;
        let mut verdict = f.work("tester", "run", "20261218-172235-123456").await;
        verdict["id"] = json!("20261218-191003-abcdef");
        verdict["build"] = json!(p.retried[PACKAGE]);
        verdict["asked"]["event"]["build"] = verdict["build"].clone();
        f.result(verdict).await;
    } else {
        assert_eq!(p.waiting[PACKAGE], PACKAGE);
    }
    let mut pass = f.work("tester", "run", RUN).await;
    pass["id"] = json!(FRESH_RUN);
    pass["build"] = json!(next);
    pass["asked"]["event"]["build"] = json!(next);
    f.result(pass).await;
    let p = tokio::select! {
        p = f.tick() => p,
        _ = f.reply("builder", "req.builder.again", Reply::refused("build is still in force")) =>
            panic!("a signed package retry blocked another rollout"),
    };
    let flight = p.flight.as_ref().unwrap();
    assert_eq!(flight.op().build, next);
    assert!(flight.request.is_none());
    // The order still names the old package. Once that has a successor, the
    // order has ended.
    if accepted {
        assert!(p.asks.is_empty());
        assert_eq!(p.closed[0].id, "signed-roll");
        assert!(p.closed[0].reason.contains(PACKAGE));
    } else {
        let signed = p.asks["signed-roll"].signed.as_ref().unwrap();
        assert_eq!(signed.order.operation.build, PACKAGE);
    }
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["release"]["build"], BASE);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn agent_rechecks_both_ends_of_packed_reuse_after_staging() {
    for id in [FRESH_BUILD, INPUT] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = signed_memory(&key).await;
        let (artifact, pass) = packed_reuse(&f, "ready").await;
        f.result(artifact).await;
        f.result(pass).await;
        request_signed_roll(&f, &key, "release", PACKAGE).await;
        let p = f.tick().await;
        assert!(p.flight.is_some(), "{:?}", p.blocked);
        let mut local = Fake::new(false);
        local.replace = Some((
            f.clients["builder"].clone(),
            format!("doc.builder.build.{id}"),
        ));
        f.apply(&p, &local).await.unwrap();
        assert_eq!(*local.calls.lock().unwrap(), ["check"]);
        assert_eq!(f.report().await["units"]["release"]["build"], BASE);
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn package_rechecks_the_packed_artifacts_and_their_gate_work() {
    let (f, running) = memory().await;
    let input = "20261218-161002-abcdef";
    let maker = "20261218-161001-aabbcc";
    f.seed_with_package("builder", Some(
        json!([{"unit":"builder","version":MAIN,"platform":"linux","arch":"x86_64","build":input}]),
    ))
    .await;
    f.pin(&["builder", "deploy"]).await;
    let builder = f.hub("builder");
    let mut d = builder
        .doc_get(&format!("doc.builder.build.{BUILD}"))
        .await
        .unwrap()
        .unwrap()
        .value;
    d["id"] = json!(maker);
    let source = format!("doc.builder.build.{maker}");
    builder.doc_create(&source, d.clone()).await.unwrap();
    d["id"] = json!(input);
    d["reused"] = json!({"from":maker,"host":"demo","how":"pass"});
    let key = format!("doc.builder.build.{input}");
    let mut marked = d.clone();
    marked["without"] = json!("fmt");
    let rev = builder.doc_create(&key, marked).await.unwrap();
    let blocked = f.tick().await.blocked.unwrap();
    assert!(
        blocked.contains("different work") || blocked.contains("invalid packed"),
        "{blocked}"
    );
    builder.doc_update(&key, d, rev).await.unwrap();
    replace(builder, &source).await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert!(p.blocked.unwrap().contains(maker));
    assert!(p.retries.is_empty());
    assert_eq!(p.waiting[PACKAGE], input);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn retry_the_only_packed_artifact_before_repacking() {
    retry_packed_input(false).await;
    retry_packed_input(true).await;
}

async fn retry_packed_input(signed: bool) {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    // "tester" sorts after "release". Its only artifact is also the package input.
    f.seed_with_package(
        "tester",
        Some(json!([{
            "unit":"tester","version":MAIN,"platform":"linux","arch":"x86_64","build":BUILD
        }])),
    )
    .await;
    f.pin(&["deploy"]).await;
    let builder = f.hub("builder");
    replace(builder, &format!("doc.builder.build.{BUILD}")).await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert_eq!(p.retries.keys().collect::<Vec<_>>(), [BUILD]);
    if signed {
        request_signed_roll(&f, &key, "release", PACKAGE).await;
    }
    let replacement = "20261218-191000-abcdef";
    let (p, retry) = tokio::join!(
        f.tick(),
        f.answer("builder", "req.builder.again", json!({"id":replacement}))
    );
    assert_eq!(retry.body["id"], BUILD);
    assert!(p.retries.is_empty());
    assert!(p.flight.is_none());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn retry_the_packed_version_even_after_the_unit_moves_on() {
    retry_historical_input(PACKAGE).await;
}

#[tokio::test(start_paused = true)]
async fn a_missing_unrelated_verdict_cannot_hide_a_replaced_packed_input() {
    retry_historical_input(DEPLOY_BUILD).await;
}

async fn retry_historical_input(missing_verdict: &str) {
    let (f, running) = memory().await;
    let (pass, _) = hold_historical_package(&f, missing_verdict).await;
    repack_historical_input(&f, pass["id"].as_str().unwrap()).await;
    running.stop().await.unwrap();
}

async fn hold_historical_package(f: &Fleet, missing_verdict: &str) -> (Value, Value) {
    // The deployment now targets MAIN, but the release tree still packs OLD.
    let input = "20261218-160001-123456";
    f.seed_with_package(
        "tester",
        Some(json!([{
            "unit":"tester","version":OLD,"platform":"linux","arch":"x86_64","build":input
        }])),
    )
    .await;
    f.pin(&["tester", "deploy"]).await;
    let builder = f.hub("builder");
    let key = format!("doc.builder.build.{input}");
    let mut old = builder
        .doc_get(&format!("doc.builder.build.{BUILD}"))
        .await
        .unwrap()
        .unwrap()
        .value;
    old["id"] = json!(input);
    for field in ["version", "head", "base_sha"] {
        old[field] = json!(OLD);
    }
    builder.doc_create(&key, old.clone()).await.unwrap();
    old.as_object_mut().unwrap().remove("asked");
    f.publish("builder", "built", old.clone()).await;
    replace(builder, &key).await;
    let p = f.tick().await;
    assert!(p.blocked.unwrap().contains("wrong packed input"));
    let hub = f.hub("deploy");
    let (mut p, rev) = Plan::load(hub).await.unwrap();
    // MAIN of the unit landed only after the release.
    let mut set = json!(p);
    let landings = &mut set["places"]["landings"];
    let release = landings["release"][MAIN].as_u64().unwrap();
    landings["tester"] = json!({OLD:release,MAIN:release + 1});
    p = serde_json::from_value(set).unwrap();
    p.landed
        .get_mut("tester")
        .unwrap()
        .insert(OLD.into(), vec!["linux-x86_64".into()]);
    // Exercise both a gap in the package gate and a gap in another unit.
    let missing_run = p.runs.remove(missing_verdict).unwrap();
    p.verdicts.remove(&missing_run).unwrap();
    if missing_verdict == DEPLOY_BUILD {
        assert!(p.verdicts.contains_key(&p.runs[PACKAGE]));
    }
    assert!(p.retries.is_empty());
    p.save(hub, rev).await.unwrap();
    let p = f.tick().await;
    assert_eq!(p.retries.keys().collect::<Vec<_>>(), [input]);
    let replacement = "20261218-191001-abcdef";
    let (p, retry) = tokio::join!(
        f.tick(),
        f.answer("builder", "req.builder.again", json!({"id":replacement}))
    );
    assert_eq!(retry.body["id"], input);
    assert!(p.retries.is_empty());
    let mut missing =
        example("builder/evt.builder.not_run.v1.examples/ok/no-builder")["body"].clone();
    for field in ["unit", "purpose", "version", "head", "arch"] {
        missing[field] = old[field].clone();
    }
    missing["id"] = json!(replacement);
    f.publish("builder", "not_run", missing.clone()).await;
    let next = "20261218-191002-abcdef";
    retry_without_install(f, replacement, next).await;
    old["id"] = json!(next);
    old["asked"] = f.work("builder", "build", input).await["asked"].clone();
    f.result(old.clone()).await;
    f.pin(&["tester"]).await;
    let p = f.tick().await;
    assert!(p.retries.is_empty());
    assert_eq!(p.waiting[PACKAGE], input);
    let p = if missing_verdict == DEPLOY_BUILD {
        assert!(p.flight.is_none());
        let mut pass = f.work("tester", "run", &missing_run).await;
        pass.as_object_mut().unwrap().remove("asked");
        pass["word"] = pass["status"].clone();
        f.publish("tester", "verdict", pass).await;
        f.tick().await
    } else {
        p
    };
    assert_eq!(p.flight.as_ref().unwrap().op().unit, "deploy");
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["release"]["build"], BASE);
    f.pin(&[]).await;
    (old, missing)
}

async fn retry_without_install(f: &Fleet, expected: &str, next: &str) {
    let tick = f.tick();
    tokio::pin!(tick);
    let retry = tokio::select! {
        p = &mut tick => panic!("lost packed input retry: {:?}", p.blocked),
        retry = f.answer("builder", "req.builder.again", json!({"id":next})) => retry,
    };
    assert_eq!(retry.body["id"], expected);
    let p = tick.await;
    assert!(p.flight.is_none());
    assert_eq!(p.retried[expected], next);
}

#[tokio::test(start_paused = true)]
async fn waiting_for_repack_follows_a_second_replacement_of_the_historical_input() {
    second_replacement(ConcurrentRetry::Undiscovered).await;
    second_replacement(ConcurrentRetry::FailsBeforePass).await;
}

#[tokio::test(start_paused = true)]
async fn a_late_retry_failure_cannot_displace_the_passing_fresh_input() {
    second_replacement(ConcurrentRetry::FailsAfterPass).await;
    second_replacement(ConcurrentRetry::NotRunAfterPass).await;
}

#[tokio::test(start_paused = true)]
async fn a_fresh_not_run_retires_the_queued_historical_input_before_dispatch() {
    second_replacement(ConcurrentRetry::Queued).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConcurrentRetry {
    Undiscovered,
    Queued,
    FailsBeforePass,
    FailsAfterPass,
    NotRunAfterPass,
}

async fn second_replacement(concurrent: ConcurrentRetry) {
    let (f, running) = memory().await;
    let (mut pass, mut missing) = hold_historical_package(&f, DEPLOY_BUILD).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().unit, "tester");
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.retries.is_empty());
    assert!(p.waiting.contains_key(PACKAGE));

    let prior = pass["id"].as_str().unwrap();
    let fresh = "20261218-191004-abcdef";
    let builder = f.hub("builder");
    let key = format!("doc.builder.build.{prior}");
    let mut d = builder.doc_get(&key).await.unwrap().unwrap();
    d.value["replaced"] = json!({"by":fresh,"override":"01JFHC00000000000000000021"});
    builder.doc_update(&key, d.value, d.revision).await.unwrap();
    if concurrent != ConcurrentRetry::Undiscovered {
        let p = f.tick().await;
        assert!(p.flight.is_none());
        assert_eq!(p.retries.keys().collect::<Vec<_>>(), [prior]);
    }
    let older = "20261218-191005-abcdef";
    if !matches!(
        concurrent,
        ConcurrentRetry::Undiscovered | ConcurrentRetry::Queued
    ) {
        retry_without_install(&f, prior, older).await;
    }
    // The producer's fresh attempt is independent of deploy's again chain.
    missing["id"] = json!(fresh);
    f.publish("builder", "not_run", missing.clone()).await;
    let retry = "20261218-191006-abcdef";
    retry_without_install(&f, fresh, retry).await;
    assert!(f.tick().await.flight.is_none());
    assert!(
        f.opts
            .recover(f.hub("operator"), PACKAGE, "early")
            .await
            .is_err()
    );
    missing["id"] = json!(retry);
    f.publish("builder", "not_run", missing.clone()).await;
    let current = "20261218-191007-abcdef";
    retry_without_install(&f, retry, current).await;
    let mut failed = pass.clone();
    failed["id"] = json!(older);
    failed["status"] = json!("fail");
    if concurrent == ConcurrentRetry::FailsBeforePass {
        // An ordinary failure on the concurrent dispatch must stay terminal.
        f.result(failed.clone()).await;
        let p = f.tick().await;
        assert!(p.retries.is_empty() && p.flight.is_none());
    }
    pass["id"] = json!(current);
    f.result(pass).await;
    if concurrent == ConcurrentRetry::FailsAfterPass {
        assert!(f.tick().await.flight.is_none());
        f.result(failed).await;
    } else if concurrent == ConcurrentRetry::NotRunAfterPass {
        missing["id"] = json!(older);
        f.publish("builder", "not_run", missing).await;
    }
    let p = tokio::select! {
        p = f.tick() => p,
        _ = f.answer("builder", "req.builder.again", Value::Null) => panic!("retried superseded build"),
    };
    assert!(p.flight.is_none());
    assert!(p.retries.is_empty() && p.build_dispatches.is_empty());
    assert_eq!(
        p.artifact("tester", OLD, "linux-x86_64", None).unwrap().0,
        current
    );
    assert!(p.waiting.contains_key(PACKAGE));
    assert_eq!(f.report().await["units"]["release"]["build"], BASE);
    repack_historical_input(&f, current).await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert!(p.retries.is_empty(), "stale retries: {:?}", p.retries);
    running.stop().await.unwrap();
}

async fn repack_historical_input(f: &Fleet, current: &str) {
    // Only a new package naming the fresh input and its own verdict
    // permit the release. Replaying the old package cannot change that.
    let repacked = "20261218-191003-abcdef";
    let mut replay = f.work("builder", "build", PACKAGE).await;
    assert!(
        f.opts
            .recover(f.hub("deploy"), PACKAGE, "no authority")
            .await
            .is_err()
    );
    f.recover("builder", PACKAGE, None).await;
    let package = f.work("builder", "build", repacked).await;
    assert_eq!(package["packed"][0]["build"], current);
    replay.as_object_mut().unwrap().remove("asked");
    f.publish("builder", "built", replay).await;
    // The pass for tester@MAIN must not stand in for the packed tester@OLD.
    f.pin(&["tester"]).await;
    let pending = f.tick().await;
    assert!(pending.flight.is_none() && pending.stalled["release"].contains(current));
    let mut pass = f.work("tester", "run", RUN).await;
    pass["head"] = json!(OLD);
    pass["base_sha"] = json!(OLD);
    pass["id"] = json!(FRESH_RUN);
    pass["build"] = json!(current);
    pass["asked"]["event"]["build"] = json!(current);
    f.result(pass.clone()).await;
    replace(f.hub("tester"), &format!("doc.tester.run.{FRESH_RUN}")).await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert_eq!(p.retries[FRESH_RUN], "tester");
    let fresh = "20261218-191008-abcdef";
    let tick = f.tick();
    tokio::pin!(tick);
    let retry = tokio::select! {
        p = &mut tick => panic!("lost historical verdict retry: {:?}", p.blocked),
        retry = f.answer("tester", "req.tester.again", json!({"id":fresh})) => retry,
    };
    assert_eq!(retry.body["id"], FRESH_RUN);
    assert!(tick.await.flight.is_none());
    pass["id"] = json!(fresh);
    f.result(pass).await;
    f.pin(&[]).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().build, repacked);
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["release"]["build"], repacked);
}

#[tokio::test(start_paused = true)]
async fn an_untouched_installed_alternative_can_supply_the_contract() {
    let (f, running) = memory().await;
    f.seed().await;
    for (version, name, field) in [
        (MAIN, "builder", "consumes"),
        (MAIN, "deploy", "provides"),
        (OLD, "tester", "provides"),
    ] {
        let dir = f.dir.path().join(version).join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("unit.toml"), format!(
            "name = '{name}'\njob = 'demo'\nplatforms = ['linux-x86_64']\n{field} = ['evt.roles.done.v2']\n"
        )).unwrap();
    }
    let h = f.hub("deploy");
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    let units = d.value["units"].as_object_mut().unwrap();
    let record = units.remove("deploy").unwrap();
    units.insert("tester".into(), record);
    h.doc_update(HOST, d.value, d.revision).await.unwrap();
    let p = f.tick().await;
    assert_eq!(p.blocked, None);
    assert_eq!(p.flight.unwrap().op().unit, "builder");
    assert!(!p.wanted.contains_key("tester"));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_consumer_needs_one_installed_alternative_and_all_installed_ones_ready() {
    let (f, running) = memory().await;
    f.seed_with_package(
        "builder",
        Some(json!([{
            "unit":"builder","version":MAIN,"platform":"linux","arch":"x86_64","build":BUILD
        }])),
    )
    .await;
    for (version, name, field) in [
        (MAIN, "builder", "consumes"),
        (MAIN, "deploy", "provides"),
        (OLD, "deploy", "provides"),
        (MAIN, "release", "provides"),
    ] {
        let path = f.dir.path().join(version).join(name).join("unit.toml");
        let orig = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, format!("{orig}{field} = ['evt.roles.done.v2']\n")).unwrap();
    }
    let h = f.hub("deploy");
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    let units = d.value["units"].as_object_mut().unwrap();
    let deploy = units.remove("deploy").unwrap();
    let release = units.remove("release").unwrap();
    let rev = h
        .doc_update(HOST, d.value.clone(), d.revision)
        .await
        .unwrap();
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert!(p.blocked.unwrap().contains("missing provider"));
    d.value["units"]["deploy"] = deploy;
    d.value["units"]["release"] = release;
    h.doc_update(HOST, d.value, rev).await.unwrap();
    let p = f.tick().await;
    // Both are installed, but the old release doesn't yet offer the contract.
    assert_ne!(p.flight.as_ref().unwrap().op().unit, "builder");
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    d.value["units"].as_object_mut().unwrap().remove("release");
    h.doc_update(HOST, d.value, d.revision).await.unwrap();
    let p = f.tick().await;
    assert_eq!(
        p.flight.as_ref().map(|f| f.op().unit.as_str()),
        Some("builder"),
        "{:?}",
        p.blocked
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn package_requires_the_whole_platform_list() {
    let (f, running) = memory().await;
    f.seed_with_package("builder", Some(json!([]))).await;
    f.pin(&["builder", "deploy"]).await;
    let p = f.tick().await;
    assert!(
        p.blocked
            .as_deref()
            .unwrap()
            .contains("missing packed units"),
        "{:?}",
        p.blocked
    );
    assert!(p.flight.is_none());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn signed_roll_defers_an_unrelated_refused_retry_until_completion() {
    defer_unrelated_retry("tester", "run", "20261218-172234-bbbbbb").await;
    defer_unrelated_retry("builder", "build", "20261218-161010-aaaaaa").await;
}

async fn defer_unrelated_retry(unit: &str, kind: &str, unrelated: &str) {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    f.seed().await;
    f.pin(&["builder"]).await;
    replace(f.hub(unit), &format!("doc.{unit}.{kind}.{unrelated}")).await;
    let queued = f.tick().await;
    assert_eq!(queued.retries[unrelated], unit);
    let again = format!("req.{unit}.again");
    let refuse = || f.reply(unit, &again, Reply::refused("unavailable"));
    let (blocked, retry) = tokio::join!(f.tick(), refuse());
    assert_eq!(retry.body["id"], unrelated);
    assert_eq!(blocked.blocked, Some(format!("{again} refused")));
    assert_eq!(blocked.retries, queued.retries);

    f.pin(&[]).await;
    let signed = request_signed_roll(&f, &key, "builder", BUILD).await;
    let p = tokio::select! {
        p = f.tick() => p,
        _ = refuse() => panic!("retried unrelated work before the signed roll"),
    };
    assert_eq!(p.blocked, None);
    assert_eq!(p.flight.as_ref().unwrap().op(), &signed.order.operation);
    assert_eq!(p.retries, queued.retries);
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["build"], BUILD);

    let (p, retry) = tokio::join!(
        f.tick(),
        f.answer(unit, &again, json!({"id":"20261218-190000-101010"}))
    );
    assert_eq!(retry.body["id"], unrelated);
    assert!(p.retries.is_empty() && p.asks.is_empty());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn signed_roll_uses_the_new_pass_after_a_refused_not_run_retry() {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    f.seed().await;
    let missing = "20261218-181000-010101";
    queue_not_run(&f, missing).await;
    let signed = request_signed_roll(&f, &key, "builder", BUILD).await;
    let refuse = || f.reply("tester", "req.tester.again", Reply::refused("unavailable"));
    let (blocked, retry) = tokio::join!(f.tick(), refuse());
    assert_eq!(retry.body["id"], missing);
    assert!(blocked.flight.is_none() && blocked.retries.contains_key(missing));

    let newer = "20261218-181500-101010";
    let mut pass = f.work("tester", "run", RUN).await;
    pass["id"] = json!(newer);
    f.result(pass).await;
    let p = tokio::select! {
        p = f.tick() => p,
        _ = refuse() => panic!("retried obsolete not-run attempt"),
    };
    assert_eq!(p.blocked, None);
    assert_eq!(p.flight.as_ref().unwrap().op(), &signed.order.operation);
    assert_eq!(p.release.units["builder"].runs["linux-x86_64"], newer);
    assert!(!p.retries.contains_key(missing));
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["build"], BUILD);
    let mut replay = f.work("tester", "run", missing).await;
    replay.as_object_mut().unwrap().remove("asked");
    f.publish("tester", "not_run", replay).await;
    let next = tokio::select! {
        p = f.tick() => p,
        _ = refuse() => panic!("obsolete retry survived the signed roll"),
    };
    assert!(next.asks.is_empty() && next.retries.is_empty());
    assert_eq!(next.runs[BUILD], newer);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn signed_roll_still_retries_its_own_replaced_release_run() {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    f.seed_builder().await;
    queue_not_run(&f, "20261218-181000-010101").await;
    let newer = "20261218-181500-101010";
    let mut pass = f.work("tester", "run", RUN).await;
    pass["id"] = json!(newer);
    f.result(pass).await;
    replace(f.hub("tester"), &format!("doc.tester.run.{newer}")).await;
    let queued = tokio::select! {
        p = f.tick() => p,
        _ = f.reply("tester", "req.tester.again", Reply::refused("unavailable")) =>
            panic!("older retry masked the replacement"),
    };
    assert!(queued.flight.is_none());
    assert_eq!(queued.retries.keys().collect::<Vec<_>>(), [newer]);
    request_signed_roll(&f, &key, "builder", BUILD).await;
    let (p, retry) = tokio::join!(
        f.tick(),
        f.reply("tester", "req.tester.again", Reply::refused("unavailable"))
    );
    assert_eq!(retry.body["id"], newer);
    assert_eq!(p.blocked.as_deref(), Some("req.tester.again refused"));
    assert!(p.flight.is_none() && p.retries.contains_key(newer));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn signed_roll_selects_only_its_host_and_its_proven_build() {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    f.seed().await;
    f.pin(&["deploy"]).await;
    let hub = f.hub("deploy");
    let mut other = f.report().await;
    other["platform"] = json!("macos-arm64");
    other["units"].as_object_mut().unwrap().remove("deploy");
    other["units"]["builder"]["installed"] = json!("3333333333333333333333333333333333333333");
    hub.doc_create("doc.deploy.host.another", other)
        .await
        .unwrap();
    let automatic = f.tick().await;
    assert!(automatic.flight.is_none());
    assert!(
        automatic
            .blocked
            .unwrap()
            .contains("missing platform build")
    );
    let mut latest = f
        .hub("builder")
        .doc_get(&format!("doc.builder.build.{BUILD}"))
        .await
        .unwrap()
        .unwrap()
        .value;
    latest.as_object_mut().unwrap().remove("asked");
    latest["id"] = json!("20261218-182200-cceeff");
    f.publish("builder", "built", latest).await;
    replace(f.hub("tester"), "doc.tester.run.20261218-172234-bbbbbb").await;

    let signed = request_signed_roll(&f, &key, "builder", BUILD).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op(), &signed.order.operation);
    // The old service saved the rest of the fleet alongside a signed order.
    // Its unrelated (now replaced) run must not cancel the host's install.
    let old: Value =
        serde_json::from_str(include_str!("../tests/fixtures/pre-upgrade.json")).unwrap();
    let mut saved = hub.doc_get(SET).await.unwrap().unwrap();
    saved.value["units"]["deploy"] = old["units"]["deploy"].clone();
    hub.doc_update(SET, saved.value, saved.revision)
        .await
        .unwrap();
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["build"], BUILD);
    let p = f.tick().await;
    assert!(p.asks.is_empty());
    assert!(p.seen.contains(&signed.order.id));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn signed_roll_needs_only_the_selected_landed_platform_and_rechecks_it() {
    for (gate, replaced) in [
        (&["macos-arm64"][..], false),
        (&["linux-x86_64", "macos-arm64"][..], false),
        (&["linux-x86_64", "macos-arm64"][..], true),
    ] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = signed_memory(&key).await;
        f.seed_platforms("builder", None, gate, true).await;
        f.builder_platforms(&["linux-x86_64"]);
        let mut pending = f.work("builder", "build", "20261218-161010-aaaaaa").await;
        pending["id"] = json!("20261218-182200-cceeff");
        pending["asked"]["event"]["body"]["id"] = pending["id"].clone();
        f.result(pending).await;
        request_signed_roll(&f, &key, "builder", BUILD).await;
        let p = f.tick().await;
        if !gate.contains(&"linux-x86_64") {
            assert!(p.flight.is_none() && p.blocked.unwrap().contains("linux-x86_64"));
        } else {
            assert_eq!(p.blocked, None);
            assert_eq!(p.flight.as_ref().unwrap().op().build, BUILD);
            let mut local = Fake::new(false);
            if replaced {
                local.replace =
                    Some((f.clients["tester"].clone(), format!("doc.tester.run.{RUN}")));
            }
            f.apply(&p, &local).await.unwrap();
            assert_eq!(
                f.report().await["units"]["builder"]["build"],
                if replaced { BASE } else { BUILD }
            );
            if replaced {
                assert_eq!(*local.calls.lock().unwrap(), ["check"]);
            }
        }
        running.stop().await.unwrap();
    }
}

async fn request_signed_roll(
    f: &Fleet,
    key: &Credential,
    unit: &str,
    build: &str,
) -> hgl_ai_deploy::proto::SignedOrder {
    let (signed, reply) = signed_roll(f, key, unit, build).await;
    assert_eq!(reply.state, hgl_ai_kit::State::Accepted);
    signed
}

async fn signed_roll(
    f: &Fleet,
    key: &Credential,
    unit: &str,
    build: &str,
) -> (hgl_ai_deploy::proto::SignedOrder, Reply) {
    use hgl_ai_deploy::proto::{Operation, Order};
    let hub = f.hub("deploy");
    // An order for a landing that deploy has not read yet is refused.
    hub.doc_watch(SET)
        .await
        .unwrap()
        .filter(|d| std::future::ready(!d.as_ref().unwrap().value["landed"][unit][MAIN].is_null()))
        .next()
        .await
        .unwrap()
        .unwrap();
    let signed = Order {
        id: "signed-roll".into(),
        operation: Operation {
            host: "demo".into(),
            unit: unit.into(),
            prior: OLD.into(),
            version: MAIN.into(),
            build: build.into(),
        },
    }
    .sign(&key.keypair())
    .unwrap();
    let mut body = json!(signed.order.operation);
    body["signature"] = json!(signed.signature);
    body["signer"] = json!(signed.signer);
    let draft = Draft::new("req.deploy.roll", body).id(&signed.order.id);
    let answer = hub
        .request(draft, hub.clock().now() + chrono::Duration::seconds(30))
        .await
        .unwrap();
    let hgl_ai_kit::Answer::Reply(reply) = answer else {
        panic!()
    };
    (signed, Reply::of(&reply.body).unwrap().1)
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn rules_wake_a_bridgeless_agent_without_a_release_set() {
    let (mem, _) = MemoryHub::scripted();
    let deploy = Arc::new(mem.connect("deploy"));
    let rules = mem.connect("rules");
    let dir = tempfile::tempdir().unwrap();
    // An invalid path stops at the helper boundary without starting a process.
    let opts = Options {
        held: false,
        repo: "hgl-ai".into(),
        host: "demo".into(),
        manifests: PathBuf::new(),
        taken: None,
        keys: Default::default(),
        hub: String::new(),
        credential: PathBuf::new(),
        signer: None,
        installer: None,
        agent: Some(hgl_ai_deploy::local::Config {
            platform: "linux-x86_64".into(),
            units: Default::default(),
            observed: Default::default(),
            reboot: PathBuf::from("disabled"),
            lock: dir.path().join("agent.lock"),
        }),
        file: None,
    };
    let mut reports = deploy.doc_watch(HOST).await.unwrap();
    let booted = format!("{BOOT} its-id").into();
    let (agent, ()) = tokio::join!(
        hgl_ai_deploy::serve(deploy.clone(), &opts, &booted),
        async {
            let bootstrap = reports.next().await.unwrap().unwrap();
            assert_eq!(bootstrap.value["boot"], BOOT);
            assert_eq!(bootstrap.value["boot_id"], "its-id");
            assert!(deploy.doc_get(SET).await.unwrap().is_none());
            rules
                .doc_create(
                    RULES,
                    json!({"dispatch_hold":{"holds":[{"id":0,"host":"demo","restart":true}]}}),
                )
                .await
                .unwrap();
        }
    );
    assert!(
        agent
            .unwrap_err()
            .to_string()
            .contains("helper must be absolute")
    );
    assert_eq!(
        deploy.doc_get(HOST).await.unwrap().unwrap().value["restarts"]["0"]["Rebooting"],
        format!("{BOOT} its-id")
    );
}
