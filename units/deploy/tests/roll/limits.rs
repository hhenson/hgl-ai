//! Both documents stay small, and what was dropped cannot come back.
use super::*;
use hgl_ai_deploy::proto::{Operation, Order};
use hgl_ai_kit::{Ctx, Place, Unit};

const NEXT: &str = "3333333333333333333333333333333333333333";
const LIMIT: usize = hgl_ai_kit::hub::nats::MAX_DOC_BYTES;

fn size(v: &Value) -> usize {
    serde_json::to_vec(v).unwrap().len()
}

// The results of `count` landings, each with a build that was not run, its
// retry, and a failed run before the passing one.
struct History {
    landed: Value,
    built: Value,
    missing: Value,
    verdict: Value,
    n: u64,
}
impl History {
    fn new() -> Self {
        let mut built = example("builder/evt.builder.built.v1.examples/ok/gate-pass-retried");
        let mut missing = example("builder/evt.builder.not_run.v1.examples/ok/no-builder");
        let mut verdict = example("tester/evt.tester.verdict.v1.examples/ok/gate-pass");
        for m in [&mut built, &mut missing, &mut verdict] {
            m["body"]["purpose"] = json!("artifact");
            m["body"]["arch"] = json!("x86_64");
        }
        Self {
            landed: example("lander/evt.lander.landed.v1.examples/ok/by-rules"),
            built,
            missing,
            verdict,
            n: 0,
        }
    }
    fn feed(p: &mut Plan, m: &Value) {
        let m = Message {
            env: serde_json::from_value(m["env"].clone()).unwrap(),
            body: m["body"].clone(),
            place: Place::new("EVT", p.seq),
        };
        p.ingest(&m, "hgl-ai");
    }
    fn land(&mut self, p: &mut Plan, unit: &str) {
        self.n += 1;
        let version = format!("{:040x}", self.n);
        let id = |k: u64| format!("20261217-{:06}-{:06x}", self.n, k);
        self.landed["body"]["merge"]["resulting_main"] = json!(version);
        self.landed["body"]["units"] = json!([{"unit":unit,"platforms":["linux-x86_64"]}]);
        Self::feed(p, &self.landed);
        for m in [&mut self.built, &mut self.missing] {
            m["body"]["unit"] = json!(unit);
            m["body"]["version"] = json!(version);
            m["body"]["head"] = json!(version);
        }
        self.missing["body"]["id"] = json!(id(1));
        Self::feed(p, &self.missing);
        p.retries.remove(&id(1));
        p.retried.insert(id(1), id(2));
        self.built["body"]["id"] = json!(id(2));
        Self::feed(p, &self.built);
        self.verdict["body"]["unit"] = json!(unit);
        self.verdict["body"]["build"] = json!(id(2));
        for (run, status) in [(3, "fail"), (4, "pass")] {
            self.verdict["body"]["id"] = json!(id(run));
            self.verdict["body"]["status"] = json!(status);
            Self::feed(p, &self.verdict);
        }
    }
    // Between two ticks. The service is idle, so this is the only writer.
    async fn run(&mut self, f: &Fleet, unit: &str, count: usize) {
        let hub = f.hub("deploy");
        let (mut p, rev) = Plan::load(hub).await.unwrap();
        let kept = p.wanted.get(unit).cloned();
        for _ in 0..count {
            self.land(&mut p, unit);
        }
        if let Some(kept) = kept {
            p.wanted.insert(unit.into(), kept.clone());
            p.main_versions.insert(unit.into(), kept);
        }
        p.save(hub, rev).await.unwrap();
    }
}

async fn set(f: &Fleet) -> Value {
    f.hub("deploy").doc_get(SET).await.unwrap().unwrap().value
}

// Land one version with the documents that its proof needs.
async fn land_next(f: &Fleet, unit: &str, build: &str, run: &str) {
    let dir = f.dir.path().join(NEXT).join(unit);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        f.dir.path().join(MAIN).join(unit).join("unit.toml"),
        dir.join("unit.toml"),
    )
    .unwrap();
    let mut landed = example("lander/evt.lander.landed.v1.examples/ok/by-rules");
    landed["body"]["merge"]["resulting_main"] = json!(NEXT);
    landed["body"]["units"] = json!([{"unit":unit,"platforms":["linux-x86_64"]}]);
    f.hub("lander")
        .publish(
            Draft::new("evt.lander.landed", landed["body"].clone())
                .about(serde_json::from_value(landed["env"]["about"].clone()).unwrap()),
        )
        .await
        .unwrap();
    let mut b = f.work("builder", "build", BUILD).await;
    let mut v = f.work("tester", "run", RUN).await;
    for doc in [&mut b, &mut v] {
        for key in ["version", "head", "base_sha"] {
            if doc.get(key).is_some() {
                doc[key] = json!(NEXT);
            }
        }
    }
    b["id"] = json!(build);
    v["id"] = json!(run);
    v["build"] = json!(build);
    v["asked"]["event"]["build"] = json!(build);
    f.result(b).await;
    f.result(v).await;
}

#[tokio::test(start_paused = true)]
async fn thousands_of_landings_with_retries_keep_the_set_small() {
    let (f, running) = memory().await;
    f.seed().await;
    f.pin(&["builder", "deploy"]).await;
    let mut history = History::new();
    let mut sizes = vec![];
    for _ in 0..6 {
        history.run(&f, "scheduler", 600).await;
        history.run(&f, "builder", 100).await;
        f.tick().await;
        sizes.push(size(&set(&f).await));
    }
    assert!(sizes.iter().all(|n| *n < 16 * 1024), "{sizes:?}");
    assert!(sizes[5] <= sizes[0] + 256, "still growing: {sizes:?}");
    f.pin(&["deploy"]).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().build, BUILD);
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["build"], BUILD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_kept_prior_version_and_a_packed_input_outlive_their_successors() {
    let (f, running) = memory().await;
    f.seed_with_package(
        "tester",
        Some(json!([{
            "unit":"tester","version":MAIN,"platform":"linux","arch":"x86_64","build":BUILD
        }])),
    )
    .await;
    f.pin(&["deploy", "release"]).await;
    let mut history = History::new();
    let helper = Fake::new(false);
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().build, BUILD);
    f.apply(&p, &helper).await.unwrap();
    let (build, run) = ("20261219-100000-aaaaaa", "20261219-100001-aaaaaa");
    land_next(&f, "tester", build, run).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().build, build);
    f.apply(&p, &helper).await.unwrap();
    let report = f.report().await;
    assert_eq!(report["units"]["tester"]["prior"], MAIN);

    history.run(&f, "tester", 400).await;
    let p = f.tick().await;
    assert!(p.flight.is_none(), "{:?}", p.flight);
    assert!(p.landed["tester"].len() == 2, "{:?}", p.landed["tester"]);

    // The package still packs tester@MAIN, with that build's own tests.
    f.pin(&["deploy"]).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().build, PACKAGE);
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["release"]["build"], PACKAGE);

    history.run(&f, "tester", 400).await;
    f.tick().await;
    let hub = f.hub("deploy");
    let args = ["deploy", "rollback", "tester"].map(String::from);
    hgl_ai_deploy::command(hub, &args).await.unwrap();
    let p = f.tick().await;
    let op = p.flight.as_ref().unwrap().op();
    assert_eq!((op.version.as_str(), op.build.as_str()), (MAIN, BUILD));
    f.apply(&p, &helper).await.unwrap();
    let report = f.report().await;
    assert_eq!(report["units"]["tester"]["build"], BUILD);
    assert_eq!(report["units"]["tester"]["prior"], NEXT);

    // A version that is gone is refused. It must not hold up the others.
    refuse_roll(&f, "tester", &format!("{:040x}", 7)).await;
    assert!(f.tick().await.asks.is_empty());
    running.stop().await.unwrap();
}

async fn refuse_roll(f: &Fleet, unit: &str, version: &str) {
    let hub = f.hub("deploy");
    let answer = hub
        .request(
            Draft::new("req.deploy.roll", json!({"unit":unit,"version":version})),
            hub.clock().now() + chrono::Duration::seconds(30),
        )
        .await
        .unwrap();
    let hgl_ai_kit::Answer::Reply(reply) = answer else {
        panic!()
    };
    let reply = Reply::of(&reply.body).unwrap().1;
    assert_eq!(reply.state, hgl_ai_kit::State::Refused);
    assert!(reply.reason.unwrap().contains("no longer kept"));
}

#[tokio::test(start_paused = true)]
async fn a_roll_of_a_unit_that_never_landed_does_not_hold_up_the_others() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    refuse_roll(&f, "bulider", MAIN).await;
    let p = f.tick().await;
    assert!(p.asks.is_empty());
    assert_eq!(p.flight.as_ref().unwrap().op().build, BUILD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_host_whose_report_was_deleted_no_longer_blocks_the_prune() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    f.pin(&["builder"]).await;
    let hub = f.hub("deploy");
    let mut other = f.report().await;
    other["units"]["builder"]["installed"] = json!(NEXT);
    let rev = hub
        .doc_create("doc.deploy.host.retired", other)
        .await
        .unwrap();
    let mut history = History::new();
    history.run(&f, "scheduler", 600).await;
    assert!(f.tick().await.health.active.contains_key("retired"));
    history.run(&f, "scheduler", 600).await;
    hub.doc_delete("doc.deploy.host.retired", rev)
        .await
        .unwrap();
    f.pin(&[]).await;
    let p = f.tick().await;
    assert!(size(&set(&f).await) < 16 * 1024);
    assert_eq!(p.health.active.keys().collect::<Vec<_>>(), ["demo"]);
    assert_eq!(p.flight.as_ref().unwrap().op().build, BUILD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_dropped_build_or_verdict_cannot_return() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    f.pin(&["builder"]).await;
    let mut build = f.work("builder", "build", BUILD).await;
    let mut run = f.work("tester", "run", RUN).await;
    for doc in [&mut build, &mut run] {
        doc.as_object_mut().unwrap().remove("asked");
        doc["status"] = json!("fail");
    }
    let mut events = vec![];
    for n in 0..20 {
        build["id"] = json!(format!("20261218-1800{n:02}-abcdef"));
        f.publish("builder", "built", build.clone()).await;
        events.push(("builder", "built", build.clone()));
    }
    let (artifact, pass) = fresh_pair(&f).await;
    f.result(artifact).await;
    run["build"] = json!(FRESH_BUILD);
    run["word"] = json!("fail");
    for n in 0..20 {
        run["id"] = json!(format!("20261218-1801{n:02}-abcdef"));
        f.publish("tester", "verdict", run.clone()).await;
        events.push(("tester", "verdict", run.clone()));
    }
    f.result(pass).await;
    let p = f.tick().await;
    assert!(p.builds.len() < 20 && p.verdicts.len() < 20);
    for (unit, event, body) in &events {
        f.publish(unit, event, body.clone()).await;
    }
    f.pin(&[]).await;
    let p = f.tick().await;
    assert_eq!(p.runs[FRESH_BUILD], FRESH_RUN);
    assert_eq!(p.flight.as_ref().unwrap().op().build, FRESH_BUILD);
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["build"], FRESH_BUILD);
    running.stop().await.unwrap();
}

async fn replay(f: &Fleet, p: &Plan) -> Reply {
    let signed = &p.flight.as_ref().unwrap().signed;
    let mut body = json!(signed.order.operation);
    body["signature"] = json!(signed.signature);
    body["signer"] = json!(signed.signer);
    let hub = f.hub("deploy");
    let draft = Draft::new("req.deploy.roll", body).id(&signed.order.id);
    let answer = hub
        .request(draft, hub.clock().now() + chrono::Duration::seconds(30))
        .await
        .unwrap();
    let hgl_ai_kit::Answer::Reply(reply) = answer else {
        panic!()
    };
    Reply::of(&reply.body).unwrap().1
}

#[tokio::test(start_paused = true)]
async fn an_order_is_refused_after_its_outcome_was_dropped() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let helper = Fake::new(false);
    let first = f.tick().await;
    f.apply(&first, &helper).await.unwrap();
    let (build, run) = ("20261219-100000-aaaaaa", "20261219-100001-aaaaaa");
    land_next(&f, "builder", build, run).await;
    let second = f.tick().await;
    assert_eq!(second.flight.as_ref().unwrap().op().build, build);
    f.apply(&second, &helper).await.unwrap();
    assert!(f.tick().await.flight.is_none());

    let old = first.flight.as_ref().unwrap();
    let report = f.report().await;
    let journal = &report["units"]["builder"]["journal"];
    assert!(journal["results"].get(old.id()).is_none());
    assert!(!set(&f).await.to_string().contains(old.id()));
    // The version it names as prior is installed again, so only the fence
    // stands between the copy and the helper.
    let hub = f.hub("deploy");
    let mut d = hub.doc_get(HOST).await.unwrap().unwrap();
    let unit = &mut d.value["units"]["builder"];
    unit["installed"] = json!(OLD);
    unit["build"] = json!(BASE);
    hub.doc_update(HOST, d.value, d.revision).await.unwrap();
    let again = Fake::new(false);
    let error = f.apply(&first, &again).await.unwrap_err();
    assert!(error.to_string().contains("repeated completed order"));
    assert!(again.calls.lock().unwrap().is_empty());

    let reply = replay(&f, &first).await;
    assert_eq!(reply.state, hgl_ai_kit::State::Refused);
    assert!(reply.reason.unwrap().contains("inactive signed order"));
    assert!(set(&f).await["asks"].as_object().unwrap().is_empty());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_full_journal_of_finished_orders_makes_room_for_the_next() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let p = f.tick().await;
    let hub = f.hub("deploy");
    let mut d = hub.doc_get(HOST).await.unwrap().unwrap();
    let op = json!(p.flight.as_ref().unwrap().op());
    let mut results = serde_json::Map::new();
    let mut dirty = vec![];
    for n in 0..2600 {
        let id = format!("{n:064x}");
        results.insert(
            id.clone(),
            json!({"state":"running","signer":format!("install/{}", f.opts.keys.install[0]),
                   "operation":op,"repeated":false}),
        );
        dirty.push(id);
    }
    d.value["units"]["builder"]["journal"] =
        json!({"change":null,"results":results,"refusals":{},"dirty":dirty});
    assert!(size(&d.value) > 1024 * 1024 - 16384);
    hub.doc_update(HOST, d.value, d.revision).await.unwrap();
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let report = f.report().await;
    assert_eq!(report["units"]["builder"]["build"], BUILD);
    assert!(size(&report) < 128 * 1024, "{}", size(&report));
    // An order of the older service stays refused on its own ID.
    let mut old = f.tick().await;
    assert!(old.flight.is_none());
    let mut flight = p.flight.clone().unwrap();
    flight.signed.order = Order {
        id: format!("{:064x}", 7),
        operation: Operation {
            prior: MAIN.into(),
            ..flight.op().clone()
        },
    };
    let key = Credential::generate("signer").unwrap();
    flight.signed = flight.signed.order.clone().sign(&key.keypair()).unwrap();
    old.flight = Some(flight);
    let mut opts = f.opts.keys.clone();
    opts.install.push(key.public_key());
    let mut again = Fleet::new(f.clients.values().cloned().collect(), key.public_key());
    again.opts.keys = opts;
    let error = again.apply(&old, &Fake::new(false)).await.unwrap_err();
    assert!(
        error.to_string().contains("repeated completed order"),
        "{error}"
    );
    running.stop().await.unwrap();
}

// A set as the older service left it, just under the hub's limit.
fn full_set() -> Value {
    let mut p = Plan::default();
    let mut history = History::new();
    let mut old = json!(p);
    while size(&old) < LIMIT - 4096 {
        for _ in 0..((LIMIT - size(&old)) / 2048).max(1) {
            history.land(&mut p, "scheduler");
        }
        old = json!(p);
        for key in ["fences", "orders"] {
            old.as_object_mut().unwrap().remove(key);
        }
    }
    // The stream of this hub is new.
    old["seq"] = json!(0);
    assert!(size(&old) < LIMIT);
    old
}

async fn start(f: &Fleet, key: &Credential) -> hgl_ai_kit::Running {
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
    Deploy::new(opts, key.keypair())
        .unwrap()
        .start(f.clients["deploy"].clone(), parse_stamp(BOOT).unwrap())
        .await
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_start_reduces_a_full_set_unless_a_host_is_unreadable() {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    running.stop().await.unwrap();
    let hub = f.hub("deploy");
    // The service may have handled its own start before it stopped.
    let mut old = full_set();
    match hub.doc_get(SET).await.unwrap() {
        Some(d) => {
            old["seq"] = d.value["seq"].clone();
            hub.doc_update(SET, old, d.revision).await.unwrap();
        }
        None => {
            hub.doc_create(SET, old).await.unwrap();
        }
    }
    // Nothing tells which versions this host still runs.
    let bad = hub.doc_create(HOST, json!({"units":1})).await.unwrap();
    start(&f, &key).await.stop().await.unwrap();
    assert!(size(&set(&f).await) > LIMIT - 8192);
    let deploy = Deploy::new(
        Options {
            contracts: f.opts.contracts.clone(),
            repo: f.opts.repo.clone(),
            host: f.opts.host.clone(),
            keys: f.opts.keys.clone(),
            manifests: PathBuf::new(),
            hub: String::new(),
            credential: PathBuf::new(),
            agent: None,
            signer: None,
        },
        key.keypair(),
    )
    .unwrap();
    let ctx = Ctx {
        unit: "deploy".into(),
        hub: f.clients["deploy"].clone(),
    };
    let names = |checks: Vec<hgl_ai_kit::Check>| -> Vec<String> {
        checks.into_iter().map(|c| c.name).collect()
    };
    assert!(names(deploy.checks(&ctx).await).contains(&"set-size".into()));
    hub.doc_delete(HOST, bad).await.unwrap();
    let running = start(&f, &key).await;
    assert!(size(&set(&f).await) < 16 * 1024);
    assert!(names(deploy.checks(&ctx).await).is_empty());
    running.stop().await.unwrap();
}

#[cfg(feature = "integration")]
#[tokio::test]
async fn a_full_set_is_reduced_and_rolls_on_jetstream() {
    jetstream_from(Some(full_set()), async |f| {
        f.seed_builder().await;
        let p = f.tick().await;
        assert_eq!(p.flight.as_ref().unwrap().op().build, BUILD);
        f.apply(&p, &Fake::new(false)).await.unwrap();
        assert!(f.tick().await.flight.is_none());
        override_builder(f, MAIN).await.unwrap();
        assert!(size(&set(f).await) < 32 * 1024);
    })
    .await;
}
