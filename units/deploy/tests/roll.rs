//! Real service loop with the builder, tester and rules played from examples.
use anyhow::Result;
use futures::StreamExt;
use hgl_ai_deploy::{
    Deploy, Host, Options, Plan, Record, Schemas,
    local::{Helper, Image, Inspection},
    proto::HostKeys,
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

const OLD: &str = "1111111111111111111111111111111111111111";
const MAIN: &str = "2222222222222222222222222222222222222222";
const BASE: &str = "20261218-160000-000000";
const BUILD: &str = "20261218-161000-2b3c4d";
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

fn example(file: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(format!("../../contracts/{file}.json")).unwrap())
        .unwrap()
}

struct Fleet {
    clients: std::collections::BTreeMap<String, Arc<dyn Hub>>,
    opts: Options,
    schemas: Schemas,
    dir: tempfile::TempDir,
}
impl Fleet {
    fn new(clients: Vec<Arc<dyn Hub>>, key: String) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = PathBuf::from("../../contracts");
        let opts = Options {
            contracts: root.clone(),
            repo: "hgl-ai".into(),
            host: "demo".into(),
            keys: HostKeys {
                install: vec![key],
                restart: vec![],
            },
            manifests: dir.path().to_owned(),
            hub: String::new(),
            credential: PathBuf::new(),
            signer: None,
            agent: None,
        };
        Self {
            clients: clients
                .into_iter()
                .map(|h| (h.identity().to_string(), h))
                .collect(),
            opts,
            schemas: Schemas::open(root).unwrap(),
            dir,
        }
    }
    fn hub(&self, name: &str) -> &dyn Hub {
        self.clients[name].as_ref()
    }
    fn check(&self, id: &str, value: &Value) {
        if self.schemas.check(id, value).is_err() {
            let mut contracts = hgl_ai_kit::testing::player::Contracts::open(std::slice::from_ref(
                &self.opts.contracts,
            ))
            .unwrap();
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
    async fn seed_with_package(&self, input_unit: &str, packed: Option<Value>) {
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
        let mut landed = example("lander/evt.lander.landed.v1.examples/ok/by-override");
        landed["body"]["merge"]["resulting_main"] = json!(MAIN);
        landed["body"]["merge"]["merge_commit"] = json!(MAIN);
        let mut units = vec![
            (input_unit, BUILD, RUN),
            ("deploy", "20261218-161010-aaaaaa", "20261218-172234-bbbbbb"),
        ];
        if packed.is_some() {
            units.push((
                "release",
                "20261218-161020-123456",
                "20261218-172235-123456",
            ));
        }
        landed["body"]["units"] = json!([]);
        for (name, _, _) in &units {
            landed["body"]["units"]
                .as_array_mut()
                .unwrap()
                .push(json!({"unit":name,"platforms":["linux-x86_64"]}));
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
                    format!("name = '{name}'\njob = 'demo'\nplatforms = ['linux-x86_64']\n"),
                )
                .unwrap();
            }
        }
        self.check("doc.deploy.host.v1", &json!(host));
        self.hub("deploy")
            .doc_create(HOST, json!(host))
            .await
            .unwrap();
        self.check("evt.lander.landed.v1", &landed["body"]);
        self.hub("lander")
            .publish(
                Draft::new("evt.lander.landed", landed["body"].clone())
                    .about(serde_json::from_value(landed["env"]["about"].clone()).unwrap()),
            )
            .await
            .unwrap();
        for (unit, build, run) in units {
            let mut b =
                example("builder/evt.builder.built.v1.examples/ok/gate-pass-retried")["body"]
                    .clone();
            b["unit"] = json!(unit);
            b["purpose"] = json!("artifact");
            b["head"] = json!(MAIN);
            b["version"] = json!(MAIN);
            b["base_sha"] = json!(MAIN);
            b["id"] = json!(build);
            if unit == "release" {
                b["packed"] = packed.clone().unwrap();
                let mut list =
                    example("release/file.release.release.v1.examples/ok/with-the-lists");
                list["release"][0]["platform"][0]["units"] = json!([input_unit, "release"]);
                let path = self.dir.path().join(MAIN).join("release/release.toml");
                std::fs::write(path, toml::to_string(&list).unwrap()).unwrap();
            }
            let mut doc = b.clone();
            doc["asked"] = example(
                "builder/doc.builder.build.v2.examples/ok/queued-artifact-from-landed",
            )["asked"]
                .clone();
            for key in ["id", "unit", "head"] {
                doc["asked"]["event"]["body"][key] = b[key].clone();
            }
            self.check("doc.builder.build.v2", &doc);
            self.hub("builder")
                .doc_create(&format!("doc.builder.build.{build}"), doc)
                .await
                .unwrap();
            self.publish("builder", "built", b).await;
            let mut v =
                example("tester/evt.tester.verdict.v1.examples/ok/gate-pass")["body"].clone();
            v["unit"] = json!(unit);
            v["purpose"] = json!("artifact");
            v["head"] = json!(MAIN);
            v["base_sha"] = json!(MAIN);
            v["id"] = json!(run);
            v["build"] = json!(build);
            let mut doc = v.clone();
            doc.as_object_mut().unwrap().remove("word");
            doc["asked"] =
                example("tester/doc.tester.run.v1.examples/ok/release-replaced")["asked"].clone();
            for key in ["unit", "purpose", "build"] {
                doc["asked"]["event"][key] = v[key].clone();
            }
            self.check("doc.tester.run.v1", &doc);
            self.hub("tester")
                .doc_create(&format!("doc.tester.run.{run}"), doc)
                .await
                .unwrap();
            self.publish("tester", "verdict", v).await;
        }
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
        serde_json::from_value(doc.value).unwrap()
    }

    async fn answer(&self, unit: &str, kind: &str, value: Value) -> Message {
        let h = self.hub(unit);
        let mut reqs = h.requests(unit).await.unwrap();
        let req = reqs.next().await.unwrap().unwrap();
        let m = req.message.as_ref().unwrap();
        assert_eq!(m.env.kind, kind);
        self.check(&format!("{kind}.v{}", m.env.v), &m.body);
        h.answer(m, Reply::value(value).body(&m.env.id))
            .await
            .unwrap();
        req.ack().await.unwrap();
        m.clone()
    }

    async fn rehearse(&self) {
        let (p, m) = tokio::join!(
            async {
                let p = self.tick().await;
                assert_eq!(p.blocked, None);
                p
            },
            self.answer("tester", "req.tester.run", Value::Null)
        );
        assert!(p.flight.is_none());
        self.pass_rehearsal(&m, m.body["id"].as_str().unwrap())
            .await;
    }

    async fn pass_rehearsal(&self, m: &Message, id: &str) {
        let mut v =
            example("tester/evt.tester.verdict.v1.examples/ok/rehearsal-fail")["body"].clone();
        v["id"] = json!(id);
        v["set"] = m.body["set"].clone();
        v["word"] = json!("pass");
        v["status"] = json!("pass");
        v["steps"][0]["status"] = json!("pass");
        v["steps"][0]["exit"] = json!(0);
        v.as_object_mut().unwrap().remove("reason");
        let mut doc = v.clone();
        doc.as_object_mut().unwrap().remove("word");
        doc["asked"] = json!({"request":{"env":m.env,"body":m.body}});
        self.check("doc.tester.run.v1", &doc);
        self.hub("tester")
            .doc_create(
                &format!("doc.tester.run.{}", v["id"].as_str().unwrap()),
                doc,
            )
            .await
            .unwrap();
        self.publish("tester", "verdict", v).await;
    }
    async fn apply(&self, p: &Plan, helper: &Fake) -> Result<()> {
        Store::load(self.hub("deploy"), "demo")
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
        self.rehearse().await;
        let p = self.tick().await;
        assert!(p.flight.is_some(), "{:?}", p.blocked);
        let f = p.flight.as_ref().unwrap();
        assert_eq!(f.op().unit, "builder");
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
    replace: Option<Arc<dyn Hub>>,
    broken: bool,
    stop: Option<tokio::sync::Notify>,
    busy: bool,
    unavailable: Mutex<(usize, bool)>,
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
            broken: false,
            stop: None,
            busy: false,
            unavailable: Mutex::new((0, false)),
        }
    }
    fn log(&self, what: &'static str) {
        self.calls.lock().unwrap().push(what);
    }
}
#[async_trait::async_trait]
impl Helper for Fake {
    async fn inspect_before(&self, _: tokio::time::Instant) -> Result<Inspection> {
        let restored = self.calls.lock().unwrap().contains(&"rollback");
        let mut probe = self.unavailable.lock().unwrap();
        if probe.1 == restored && probe.0 > 0 {
            probe.0 -= 1;
            anyhow::bail!("busy");
        }
        Ok(self.image.lock().unwrap().clone())
    }
    async fn inspect(&self) -> Result<Inspection> {
        Ok(self.image.lock().unwrap().clone())
    }
    async fn check(&self, _: &dyn Hub, _: &Value, main: &Image, base: &Image) -> Result<()> {
        self.log("check");
        if let Some(h) = &self.replace {
            replace(h.as_ref(), &format!("doc.builder.build.{BUILD}")).await;
        }
        *self.image.lock().unwrap() = Inspection::Complete {
            installed: base.clone(),
            previous: Some(main.clone()),
        };
        Ok(())
    }
    async fn install(&self) -> Result<()> {
        self.log("install");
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
        *self.image.lock().unwrap() = Inspection::Complete {
            installed: previous.unwrap(),
            previous: Some(installed),
        };
        Ok(())
    }
    fn install_in_flight(&self) -> Result<bool> {
        Ok(self.busy)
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
    async fn hand_over(&self) -> Result<()> {
        Ok(())
    }
    async fn settle(&self, _: bool) -> Result<()> {
        Ok(())
    }
    async fn command_health(&self) -> Result<Value> {
        self.log("health");
        let Inspection::Complete { installed, .. } = self.inspect().await? else {
            unreachable!()
        };
        let name = if self.fail && installed.version == MAIN {
            "a-failed-check"
        } else {
            "no-checks"
        };
        Ok(example(&format!("common/health.v1.examples/ok/{name}")))
    }
}

async fn memory() -> (Fleet, hgl_ai_kit::Running) {
    signed_memory(&Credential::generate("signer").unwrap()).await
}
async fn signed_memory(key: &Credential) -> (Fleet, hgl_ai_kit::Running) {
    let (hub, _) = MemoryHub::scripted();
    for subject in [
        "req.deploy.roll",
        "req.tester.run",
        "req.rules.set",
        "req.builder.again",
        "req.tester.again",
        "req.builder.health",
    ] {
        hub.only(subject, &["deploy"]);
    }
    hub.only("req.deploy.override", &["operator"]);
    let f = Fleet::new(
        IDS.iter()
            .chain(["operator"].iter())
            .map(|name| Arc::new(hub.connect(name)) as Arc<dyn Hub>)
            .collect(),
        key.public_key(),
    );
    let opts = Options {
        contracts: f.opts.contracts.clone(),
        repo: f.opts.repo.clone(),
        host: f.opts.host.clone(),
        keys: f.opts.keys.clone(),
        manifests: f.opts.manifests.clone(),
        hub: String::new(),
        credential: PathBuf::new(),
        agent: None,
        signer: None,
    };
    let running = Deploy::new(opts, key.keypair())
        .unwrap()
        .start(f.clients["deploy"].clone(), parse_stamp(BOOT).unwrap())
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

#[cfg(feature = "integration")]
#[tokio::test]
async fn deploy_program_on_jetstream() {
    use hgl_ai_kit::testing::layout::{LaidOut, Layout};
    let layout = Layout::read(std::path::Path::new("../../contracts")).unwrap();
    let hub = LaidOut::start(&layout, &IDS).await;
    let mut clients = vec![];
    for id in IDS {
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
    let settings = json!({"deploy":{"repo":"hgl-ai","host":"demo","keys":f.opts.keys,"contracts":f.opts.contracts,"manifests":dir,"credential":dir.join("conn"),"signer":dir.join("sign"),"hub":hub.url()}});
    let path = dir.join("host.toml");
    std::fs::write(&path, toml::to_string(&settings).unwrap()).unwrap();
    let program = if std::path::Path::new("./hgl-ai-deploy").is_file() {
        "./hgl-ai-deploy"
    } else {
        env!("CARGO_BIN_EXE_hgl-ai-deploy")
    };
    let mut service = tokio::process::Command::new(program)
        .arg("serve")
        .env("HGL_AI_HOST_FILE", path)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::select! {
        status=service.wait()=>panic!("deploy stopped {status:?}"),
        ()=f.story()=>{}
    }
    service.kill().await.unwrap();
}
async fn replace(h: &dyn Hub, key: &str) {
    let mut d = h.doc_get(key).await.unwrap().unwrap();
    d.value["replaced"] =
        json!({"by":"20261218-190000-1f2e3d","override":"01JFHC00000000000000000020"});
    h.doc_update(key, d.value, d.revision).await.unwrap();
}
#[tokio::test(start_paused = true)]
async fn landing_during_the_install_intent_invalidates_the_ticket() {
    let (f, running) = memory().await;
    f.seed().await;
    f.rehearse().await;
    let p = f.tick().await;
    let mut local = Fake::new(false);
    local.replace = Some(f.clients["builder"].clone());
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
async fn replaced_release_run_prevents_even_a_rehearsal() {
    let (f, running) = memory().await;
    f.seed().await;
    replace(f.hub("tester"), &format!("doc.tester.run.{RUN}")).await;
    let p = f.tick().await;
    assert!(p.blocked.unwrap().contains(RUN));
    assert!(p.flight.is_none() && p.release.rehearsal.is_none());
    let (_, m) = tokio::join!(
        f.tick(),
        f.answer("tester", "req.tester.again", json!({"id":RUN}))
    );
    assert_eq!(m.body["id"], RUN);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn intervening_landing_or_lost_revision_prevents_install() {
    let (f, running) = memory().await;
    f.seed().await;
    f.rehearse().await;
    let p = f.tick().await;
    let local = Fake::new(false);
    let hub = f.hub("deploy");
    let mut stale = Store::load(hub, "demo").await.unwrap();
    let d = hub.doc_get(HOST).await.unwrap().unwrap();
    hub.doc_update(HOST, d.value, d.revision).await.unwrap();
    assert!(stale.apply(&p, &f.opts, &f.schemas, &local).await.is_err());
    assert!(local.calls.lock().unwrap().is_empty());
    let mut landed = example("lander/evt.lander.landed.v1.examples/ok/by-rules");
    landed["body"]["units"][0] = json!({"unit":"builder","platforms":["linux-x86_64"]});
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
    f.apply(&p, &local).await.unwrap();
    assert!(local.calls.lock().unwrap().is_empty());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn interrupted_helper_recovers_without_forge_and_failed_restore_stays_broken() {
    let (f, running) = memory().await;
    f.seed().await;
    f.rehearse().await;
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
    f.rehearse().await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().unit, "deploy");
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert!(p.blocked.unwrap().contains("still consumes"));
    running.stop().await.unwrap();
}

async fn interrupted(f: &Fleet) -> (Plan, Fake) {
    f.seed().await;
    f.rehearse().await;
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
async fn restart_after_each_file_switch_only_verifies_the_active_set() {
    let (f, running) = memory().await;
    let (p, local) = interrupted(&f).await;
    let (candidate, prior) = pair();
    *local.image.lock().unwrap() = Inspection::Incomplete { candidate, prior };
    let ((), _) = tokio::join!(
        async { f.apply(&p, &local).await.unwrap() },
        f.answer("rules", "req.rules.set", json!({"changed":2}))
    );
    f.apply(&p, &local).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["installed"], OLD);
    assert_eq!(
        *local.calls.lock().unwrap(),
        ["check", "install", "rollback", "health"]
    );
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
    f.rehearse().await;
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
        builder
            .answer(
                m,
                Reply::value(example("common/health.v1.examples/ok/healthy")).body(&m.env.id),
            )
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
    f.seed().await;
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
    assert!(p.flight.is_none() && p.release.rehearsal.is_none());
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

#[tokio::test(start_paused = true)]
async fn explicit_override_still_requires_a_landing_and_build() {
    let (f, running) = memory().await;
    f.seed().await;
    f.rehearse().await;
    let h = f.hub("operator");
    let args = |version: &str| {
        [
            "deploy",
            "override",
            "roll",
            &format!("builder@{version}"),
            "--reason",
            "rehearsal unavailable",
        ]
        .map(String::from)
    };
    assert!(hgl_ai_deploy::command(h, &args(OLD)).await.is_err());
    replace(f.hub("tester"), &format!("doc.tester.run.{RUN}")).await;
    hgl_ai_deploy::command(h, &args(MAIN)).await.unwrap();
    let p = f.tick().await;
    let order = p.flight.as_ref().unwrap();
    assert!(order.force.is_some());
    assert_eq!(order.op().build, BUILD);
    let local = Fake::new(false);
    f.apply(&p, &local).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["build"], BUILD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn idle_with_identified_incomplete_slots_restores_the_journal_pair() {
    let (f, running) = memory().await;
    f.seed().await;
    f.rehearse().await;
    let p = f.tick().await;
    let local = Fake::new(false);
    let (candidate, prior) = pair();
    *local.image.lock().unwrap() = Inspection::Incomplete { candidate, prior };
    let (result, pin) = tokio::join!(
        f.apply(&p, &local),
        f.answer("rules", "req.rules.set", json!({"changed":1}))
    );
    result.unwrap();
    assert_eq!(pin.body["value"]["build"], BASE);
    let report = f.report().await;
    assert_eq!(report["units"]["builder"]["installed"], OLD);
    assert_eq!(report["units"]["builder"]["state"], "idle");
    assert_eq!(*local.calls.lock().unwrap(), ["rollback", "health"]);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn idle_without_resolvable_slots_stops_before_rollback_or_build() {
    let (f, running) = memory().await;
    f.seed().await;
    f.rehearse().await;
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
    f.rehearse().await;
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
        if stuck {
            f.apply(&p, &local).await.unwrap();
        } else {
            let (result, _) = tokio::join!(
                f.apply(&p, &local),
                f.answer("rules", "req.rules.set", json!({"changed":1}))
            );
            result.unwrap();
        }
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
async fn rehearsal_without_a_recipe_build_needs_fresh_proof() {
    let (f, running) = memory().await;
    f.seed().await;
    let (_, original) = tokio::join!(f.tick(), f.answer("tester", "req.tester.run", Value::Null));
    let h = f.hub("deploy");
    let mut d = h.doc_get(SET).await.unwrap().unwrap();
    d.value["rehearsal"]
        .as_object_mut()
        .unwrap()
        .remove("deploy_build");
    h.doc_update(SET, d.value, d.revision).await.unwrap();
    let (p, fresh) = tokio::join!(f.tick(), f.answer("tester", "req.tester.run", Value::Null));
    assert!(p.flight.is_none());
    assert_ne!(original.body["id"], fresh.body["id"]);
    assert_eq!(fresh.body["set"], original.body["set"]);
    assert_eq!(
        fresh.body["set"]["deploy"],
        p.release.rehearsal.unwrap().deploy_build
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn retry_of_a_rehearsal_keeps_the_original_request() {
    let (f, running) = memory().await;
    f.seed().await;
    let (p, original) = tokio::join!(f.tick(), f.answer("tester", "req.tester.run", Value::Null));
    let first = p.release.rehearsal.unwrap().run;
    let mut missing = example("tester/evt.tester.not_run.v1.examples/ok/no-tester")["body"].clone();
    for key in ["build", "unit", "purpose", "head"] {
        missing.as_object_mut().unwrap().remove(key);
    }
    missing["id"] = json!(first);
    missing["set"] = original.body["set"].clone();
    missing["kind"] = json!("rehearsal");
    f.publish("tester", "not_run", missing).await;
    let new = "20261218-173100-ccdddd";
    let (p, retry) = tokio::join!(
        f.tick(),
        f.answer("tester", "req.tester.again", json!({"id":new}))
    );
    assert_eq!(retry.body["id"], first);
    assert_eq!(p.release.rehearsal.unwrap().run, new);
    assert!(p.flight.is_none());
    f.pass_rehearsal(&original, new).await;
    let p = f.tick().await;
    assert!(p.flight.is_some(), "{:?}", p.blocked);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn retry_of_reused_tests_names_the_artifact_run_and_waits_for_its_answer() {
    let (f, running) = memory().await;
    f.seed().await;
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
    let mut missing = example("tester/evt.tester.not_run.v1.examples/ok/no-tester")["body"].clone();
    missing["id"] = json!(new);
    missing["purpose"] = json!("artifact");
    missing["build"] = json!(BUILD);
    f.publish("tester", "not_run", missing).await;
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
    f.rehearse().await;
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
    f.rehearse().await;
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
    f.rehearse().await;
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
    f.rehearse().await;
    assert_eq!(f.tick().await.flight.unwrap().op().unit, "builder");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_legacy_report_cannot_supply_an_unknown_rollback_build() {
    let (f, running) = memory().await;
    f.seed().await;
    let h = f.hub("deploy");
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    for record in d.value["units"].as_object_mut().unwrap().values_mut() {
        record.as_object_mut().unwrap().remove("build");
    }
    h.doc_update(HOST, d.value, d.revision).await.unwrap();
    f.rehearse().await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert!(p.blocked.unwrap().contains("prior build"));
    running.stop().await.unwrap();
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
    f.rehearse().await;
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

#[tokio::test(start_paused = true)]
async fn package_rechecks_the_packed_artifacts_and_their_gate_work() {
    let (f, running) = memory().await;
    let input = "20261218-161002-abcdef";
    let maker = "20261218-161001-aabbcc";
    f.seed_with_package("builder", Some(
        json!([{"unit":"builder","version":MAIN,"platform":"linux","arch":"x86_64","build":input}]),
    ))
    .await;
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
    f.rehearse().await;
    replace(builder, &source).await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert!(p.blocked.unwrap().contains(maker));
    assert!(p.retries.contains_key("20261218-161020-123456"));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn retry_the_only_packed_artifact_before_repacking() {
    let (f, running) = memory().await;
    // "tester" sorts after "release". Its only artifact is also the package input.
    f.seed_with_package(
        "tester",
        Some(json!([{
            "unit":"tester","version":MAIN,"platform":"linux","arch":"x86_64","build":BUILD
        }])),
    )
    .await;
    f.rehearse().await;
    let builder = f.hub("builder");
    replace(builder, &format!("doc.builder.build.{BUILD}")).await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert_eq!(p.retries.keys().collect::<Vec<_>>(), [BUILD]);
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
    let (f, running) = memory().await;
    // The deployment now targets MAIN, but the release tree still packs OLD.
    let input = "20261218-160001-123456";
    f.seed_with_package(
        "tester",
        Some(json!([{
            "unit":"tester","version":OLD,"platform":"linux","arch":"x86_64","build":input
        }])),
    )
    .await;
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
    p.release_inputs
        .get_mut(MAIN)
        .unwrap()
        .insert("tester".into(), OLD.into());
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
    old["id"] = json!(replacement);
    f.publish("builder", "built", old).await;
    let p = f.tick().await;
    assert_eq!(
        p.retries.keys().collect::<Vec<_>>(),
        ["20261218-161020-123456"]
    );
    assert!(p.flight.is_none());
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
    f.rehearse().await;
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
    let p = f.tick().await;
    assert!(
        p.blocked
            .as_deref()
            .unwrap()
            .contains("missing packed units"),
        "{:?}",
        p.blocked
    );
    assert!(p.release.rehearsal.is_none());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn signed_roll_selects_only_its_host_and_its_proven_build() {
    use hgl_ai_deploy::proto::{Operation, Order};
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    f.seed().await;
    let hub = f.hub("deploy");
    let mut other = f.report().await;
    other["units"]["builder"]["installed"] = json!("3333333333333333333333333333333333333333");
    hub.doc_create("doc.deploy.host.another", other)
        .await
        .unwrap();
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

    let signed = Order {
        id: "signed-roll".into(),
        operation: Operation {
            host: "demo".into(),
            unit: "builder".into(),
            prior: OLD.into(),
            version: MAIN.into(),
            build: BUILD.into(),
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
    assert_eq!(
        Reply::of(&reply.body).unwrap().1.state,
        hgl_ai_kit::State::Accepted
    );
    f.rehearse().await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op(), &signed.order.operation);
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let p = f.tick().await;
    assert!(p.asks.is_empty());
    assert!(p.seen.contains(&signed.order.id));
    running.stop().await.unwrap();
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
        repo: "hgl-ai".into(),
        host: "demo".into(),
        contracts: PathBuf::from("../../contracts"),
        manifests: PathBuf::new(),
        keys: Default::default(),
        hub: String::new(),
        credential: PathBuf::new(),
        signer: None,
        agent: Some(hgl_ai_deploy::local::Config {
            platform: "linux-x86_64".into(),
            units: Default::default(),
            reboot: PathBuf::from("disabled"),
            lock: dir.path().join("agent.lock"),
        }),
    };
    let mut reports = deploy.doc_watch(HOST).await.unwrap();
    let (agent, ()) = tokio::join!(hgl_ai_deploy::serve(deploy.clone(), &opts, BOOT), async {
        let bootstrap = reports.next().await.unwrap().unwrap();
        assert_eq!(bootstrap.value["boot"], BOOT);
        assert!(deploy.doc_get(SET).await.unwrap().is_none());
        rules
            .doc_create(
                RULES,
                json!({"dispatch_hold":{"holds":[{"id":0,"host":"demo","restart":true}]}}),
            )
            .await
            .unwrap();
    });
    assert!(
        agent
            .unwrap_err()
            .to_string()
            .contains("helper must be absolute")
    );
    assert_eq!(
        deploy.doc_get(HOST).await.unwrap().unwrap().value["restarts"]["0"]["Rebooting"],
        BOOT
    );
}
