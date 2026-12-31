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
        let merge = &mut self.landed["body"]["merge"];
        // The one before it, in this history.
        merge["previous_main"] = match self.n {
            1 => json!(MAIN),
            _ => merge["resulting_main"].take(),
        };
        for key in ["merge_commit", "resulting_main"] {
            merge[key] = json!(version);
        }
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

// Write `[deploy.limits]` as an operator does, while the programs run.
pub(super) fn write_limits(f: &Fleet, limits: &str) {
    let path = f.opts.file.as_ref().unwrap();
    let mut file: toml::Table = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let limits = limits.parse::<toml::Table>().unwrap();
    file["deploy"]
        .as_table_mut()
        .unwrap()
        .insert("limits".into(), limits.into());
    std::fs::write(path, toml::to_string(&file).unwrap()).unwrap();
}

// Passing builds of the landed version, each newer than the one before.
async fn more_builds(f: &Fleet, count: usize) {
    let mut build = f.work("builder", "build", BUILD).await;
    build.as_object_mut().unwrap().remove("asked");
    for n in 0..count {
        build["id"] = json!(format!("20261218-1800{n:02}-abcdef"));
        f.publish("builder", "built", build.clone()).await;
    }
}

pub(super) async fn ask_roll(f: &Fleet) -> Reply {
    let hub = f.hub("deploy");
    let draft = Draft::new("req.deploy.roll", json!({"unit":"builder","version":MAIN}));
    let until = hub.clock().now() + chrono::Duration::seconds(30);
    let hgl_ai_kit::Answer::Reply(reply) = hub.request(draft, until).await.unwrap() else {
        panic!()
    };
    Reply::of(&reply.body).unwrap().1
}

async fn checks(f: &Fleet) -> Vec<hgl_ai_kit::Check> {
    let key = Credential::generate("signer").unwrap();
    let mut keys = f.opts.keys.clone();
    keys.install.push(key.public_key());
    let opts = Options {
        repo: f.opts.repo.clone(),
        host: f.opts.host.clone(),
        keys,
        manifests: PathBuf::new(),
        taken: None,
        hub: String::new(),
        credential: PathBuf::new(),
        agent: None,
        held: false,
        signer: None,
        installer: std::env::current_exe().ok(),
        file: None,
    };
    let ctx = Ctx {
        unit: "deploy".into(),
        hub: f.clients["deploy"].clone(),
    };
    let deploy = Deploy::new(opts, key.keypair()).unwrap();
    deploy.checks(&ctx).await
}

async fn set(f: &Fleet) -> Value {
    f.hub("deploy").doc_get(SET).await.unwrap().unwrap().value
}

// Land one version with the documents that its proof needs.
pub(super) async fn land_next(f: &Fleet, unit: &str, build: &str, run: &str) {
    let dir = f.dir.path().join(NEXT).join(unit);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        f.dir.path().join(MAIN).join(unit).join("unit.toml"),
        dir.join("unit.toml"),
    )
    .unwrap();
    let mut landed = example("lander/evt.lander.landed.v1.examples/ok/by-rules");
    landed["body"]["merge"]["resulting_main"] = json!(NEXT);
    landed["body"]["merge"]["merge_commit"] = json!(NEXT);
    landed["body"]["merge"]["previous_main"] = json!(MAIN);
    landed["body"]["units"] = json!([{"unit":unit,"platforms":["linux-x86_64"]}]);
    f.hub("lander")
        .publish(
            Draft::new("evt.lander.landed", landed["body"].clone())
                .id(LANDED_NEXT)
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
    // The first prune drops no version that an earlier one knew.
    assert!(sizes[5] <= sizes[1] + 256, "still growing: {sizes:?}");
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
    // Those in use, the two that landed last, and what the installed release can pack.
    let landed = &p.landed["tester"];
    assert!([OLD, MAIN, NEXT].iter().all(|v| landed.contains_key(*v)));
    assert!(landed.len() == 5, "{landed:?}");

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

#[tokio::test(start_paused = true)]
async fn an_impossible_order_sequence_names_its_report() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    edit_builder(&f, |unit| unit["journal"]["floor"] = json!(u64::MAX)).await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    let why = p.blocked.unwrap();
    assert!(
        why.contains("journal of builder in doc.deploy.host.demo"),
        "{why}"
    );
    running.stop().await.unwrap();
}

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Sink {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn an_event_ignored_at_a_fence_is_logged() {
    let mut p = Plan::default();
    let mut history = History::new();
    history.land(&mut p, "builder");
    let version = p.wanted["builder"].clone();
    let build = p.runs.keys().next().unwrap().clone();
    let mut old = json!(p);
    for key in ["builds", "runs", "verdicts", "retries", "retried"] {
        old[key] = json!({});
    }
    let (late_build, late_run) = ("20261217-000001-00000a", "20261217-000001-00000b");
    let fence = "20261217-000009-000000";
    old["fences"]["builds"] = json!({format!("builder@{version}/linux-x86_64"): fence});
    old["fences"]["runs"] = json!({build.clone(): fence});
    let mut p: Plan = serde_json::from_value(old).unwrap();
    for m in [&mut history.built, &mut history.missing] {
        m["body"]["id"] = json!(late_build);
    }
    history.verdict["body"]["id"] = json!(late_run);
    let mut not_run = example("tester/evt.tester.not_run.v1.examples/ok/no-tester");
    for (key, value) in [
        ("id", late_run),
        ("build", build.as_str()),
        ("purpose", "artifact"),
        ("kind", "release"),
    ] {
        not_run["body"][key] = json!(value);
    }
    for (event, id) in [
        (&history.built, late_build),
        (&history.missing, late_build),
        (&history.verdict, late_run),
        (&not_run, late_run),
    ] {
        let sink = Sink::default();
        let writer = sink.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || History::feed(&mut p, event));
        let log = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("WARN") && log.contains("ignored a"), "{log}");
        assert!(log.contains(id) && log.contains(fence), "{log}");
    }
    assert!(p.builds.is_empty() && p.verdicts.is_empty() && p.retries.is_empty());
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

// Roll two versions in turn. `edit` changes the unit's report in between.
async fn two_rolls(f: &Fleet, edit: impl FnOnce(&mut Value)) -> Plan {
    f.seed_builder().await;
    let helper = Fake::new(false);
    let first = f.tick().await;
    f.apply(&first, &helper).await.unwrap();
    edit_builder(f, edit).await;
    let (build, run) = ("20261219-100000-aaaaaa", "20261219-100001-aaaaaa");
    land_next(f, "builder", build, run).await;
    let second = f.tick().await;
    assert_eq!(second.flight.as_ref().unwrap().op().build, build);
    f.apply(&second, &helper).await.unwrap();
    assert!(f.tick().await.flight.is_none());
    first
}

async fn edit_builder(f: &Fleet, edit: impl FnOnce(&mut Value)) {
    let hub = f.hub("deploy");
    let mut d = hub.doc_get(HOST).await.unwrap().unwrap();
    edit(&mut d.value["units"]["builder"]);
    hub.doc_update(HOST, d.value, d.revision).await.unwrap();
}

// The version it names as prior is installed again, so only the journal
// stands between the copy and the helper.
async fn refuse_copy(f: &Fleet, first: &Plan) {
    edit_builder(f, |unit| {
        unit["installed"] = json!(OLD);
        unit["build"] = json!(BASE);
    })
    .await;
    let again = Fake::new(false);
    let error = f.apply(first, &again).await.unwrap_err();
    assert!(error.to_string().contains("repeated completed order"));
    assert!(again.calls.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_rollback_of_deploy_still_refuses_every_finished_order() {
    let (f, running) = memory().await;
    let first = two_rolls(&f, |_| {}).await;
    // The older agent saves the journal without the fields it does not know.
    // It refuses an order only by its outcome.
    edit_builder(&f, |unit| {
        let journal = unit["journal"].as_object_mut().unwrap();
        journal.remove("floor");
        journal.remove("spent");
        assert_eq!(journal["results"].as_object().unwrap().len(), 2);
    })
    .await;
    refuse_copy(&f, &first).await;
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_order_is_refused_after_its_outcome_was_dropped() {
    let (f, running) = memory().await;
    let first = two_rolls(&f, |unit| {
        unit["failed"][OLD] = json!("x".repeat(LIMIT / 2));
    })
    .await;
    let old = first.flight.as_ref().unwrap();
    let report = f.report().await;
    let journal = &report["units"]["builder"]["journal"];
    assert!(journal["results"].get(old.id()).is_none());
    assert!(!set(&f).await.to_string().contains(old.id()));
    refuse_copy(&f, &first).await;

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
    assert!(size(&report) < LIMIT / 8 * 3, "{}", size(&report));
    let journal = &report["units"]["builder"]["journal"];
    assert!(journal["results"].as_object().unwrap().len() > 200);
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

pub(super) async fn start(f: &Fleet, key: &Credential) -> hgl_ai_kit::Running {
    let opts = Options {
        repo: f.opts.repo.clone(),
        host: f.opts.host.clone(),
        keys: f.opts.keys.clone(),
        manifests: f.opts.manifests.clone(),
        taken: f.opts.taken.clone(),
        hub: String::new(),
        credential: PathBuf::new(),
        agent: None,
        held: false,
        signer: None,
        installer: None,
        file: f.opts.file.clone(),
    };
    deploy(opts, key)
        .start(
            f.clients["deploy"].clone(),
            parse_stamp(BOOT).unwrap(),
            None,
        )
        .await
        .unwrap()
}

// The prune at a start follows `runs`. Before this, an older set named a
// pending attempt only in `retries`, or in `retried` once it was dispatched.
#[tokio::test(start_paused = true)]
async fn a_start_keeps_a_pending_attempt_that_only_an_older_set_names() {
    let (missing, next) = ("20261218-181000-010101", "20261218-181500-101010");
    for dispatched in [false, true] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = signed_memory(&key).await;
        restore_pre_upgrade(&f, false).await;
        let reserved = f.tick().await;
        assert_eq!(reserved.flight.as_ref().unwrap().op().build, BUILD);
        running.stop().await.unwrap();
        let pending = if dispatched {
            legacy_dispatch(&f, next).await;
            next
        } else {
            install_legacy_retry(&f, missing).await;
            missing
        };
        let running = start(&f, &key).await;
        let p = set(&f).await;
        assert_eq!(p["runs"][BUILD], pending, "{dispatched}");
        assert_eq!(p["retries"].get(pending).is_some(), !dispatched);

        // The agent of the reserved order asks for fresh proof as well.
        let local = Fake::new(false);
        f.apply(&reserved, &local).await.unwrap();
        assert!(local.calls.lock().unwrap().is_empty());
        assert_eq!(f.report().await["units"]["builder"]["build"], BASE);
        // This tick only closes the cancelled order.
        assert!(f.tick().await.flight.is_none());
        if !dispatched {
            let (p, retry) = tokio::join!(
                f.tick(),
                f.answer("tester", "req.tester.again", json!({"id":next}))
            );
            assert_eq!(retry.body["id"], missing);
            assert!(p.flight.is_none());
        }
        let p = f.tick().await;
        assert!(p.flight.is_none(), "{:?}", p.flight);
        assert_eq!(p.runs[BUILD], next);
        running.stop().await.unwrap();
    }
}

async fn remove_report(f: &Fleet) -> Value {
    let hub = f.hub("deploy");
    let report = hub.doc_get(HOST).await.unwrap().unwrap();
    hub.doc_delete(HOST, report.revision).await.unwrap();
    report.value
}

#[tokio::test(start_paused = true)]
async fn a_signed_order_for_a_dropped_build_does_not_hold_up_the_others() {
    for reported in [true, false] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = signed_memory(&key).await;
        f.seed().await;
        f.pin(&["builder", "deploy"]).await;
        let old = f.work("builder", "build", BUILD).await;
        more_builds(&f, 8).await;
        let p = f.tick().await;
        assert!(p.builds.len() == 9 && !p.builds.contains_key(BUILD));
        let report = match reported {
            true => None,
            false => Some(remove_report(&f).await),
        };
        let (_, reply) = signed_roll(&f, &key, "builder", BUILD).await;
        assert_eq!(reply.state, hgl_ai_kit::State::Refused);
        let why = reply.reason.unwrap();
        assert!(
            why.contains(BUILD) && why.contains("no longer kept"),
            "{why}"
        );
        if let Some(report) = report {
            f.hub("deploy").doc_create(HOST, report).await.unwrap();
        }
        let mut old = old;
        old.as_object_mut().unwrap().remove("asked");
        f.publish("builder", "built", old).await;
        f.pin(&["builder"]).await;
        let p = f.tick().await;
        assert!(p.asks.is_empty() && !p.builds.contains_key(BUILD));
        assert_eq!(p.flight.as_ref().unwrap().op().build, DEPLOY_BUILD);
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn an_order_without_a_place_goes_once_a_fence_covers_its_build() {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    f.seed().await;
    f.pin(&["builder", "deploy"]).await;
    f.tick().await;
    let report = remove_report(&f).await;
    request_signed_roll(&f, &key, "builder", "20261218-175900-abcdef").await;
    more_builds(&f, 12).await;
    assert_eq!(f.tick().await.asks.len(), 1);
    f.hub("deploy").doc_create(HOST, report).await.unwrap();
    f.pin(&["builder"]).await;
    let p = f.tick().await;
    assert!(p.asks.is_empty());
    assert_eq!(p.flight.as_ref().unwrap().op().build, DEPLOY_BUILD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_build_that_a_signed_order_awaits_is_taken_after_newer_ones_were_dropped() {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    f.seed_builder().await;
    let (mut late, pass) = fresh_pair(&f).await;
    let id = "20261218-175900-abcdef";
    late["id"] = json!(id);
    let mut run = pass;
    run["build"] = json!(id);
    run["asked"]["event"]["build"] = json!(id);
    request_signed_roll(&f, &key, "builder", id).await;
    more_builds(&f, 12).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.builds.len() < 12);
    f.result(late).await;
    f.result(run).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().build, id);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_running_service_takes_new_limits_and_keeps_the_last_good_ones() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    f.pin(&["builder"]).await;
    more_builds(&f, 12).await;
    assert_eq!(f.tick().await.builds.len(), 8);
    let shown = async |level| {
        let checks = checks(&f).await;
        let check = checks.iter().find(|c| c.name == "set-limits").unwrap();
        assert_eq!(check.level, level, "{}", check.detail);
        check.detail.clone()
    };
    assert!(shown(hgl_ai_kit::Level::Ok).await.contains("attempts 8"));

    write_limits(&f, "attempts = 3\nasks = 1\noverrides = 1");
    assert_eq!(f.tick().await.builds.len(), 3);
    assert!(shown(hgl_ai_kit::Level::Ok).await.contains("attempts 3"));
    assert_eq!(ask_roll(&f).await.state, hgl_ai_kit::State::Accepted);
    let why = ask_roll(&f).await.reason.unwrap();
    assert!(why.contains("limit asks is 1"), "{why}");

    // Each figure is fine, but not beside the others.
    write_limits(&f, "attempts = 2\nretire = 0.6");
    let p = f.tick().await;
    assert_eq!((p.builds.len(), p.limits.attempts), (3, 3));
    let why = shown(hgl_ai_kit::Level::Warn).await;
    assert!(why.contains("retire 0.6 < warn 0.5"), "{why}");
    assert!(why.contains("attempts 3"), "{why}");

    write_limits(&f, "attempts = 2\nretire = 0.6\nwarn = 0.7");
    let p = f.tick().await;
    assert_eq!((p.builds.len(), p.limits.attempts), (2, 2));
    assert!(shown(hgl_ai_kit::Level::Ok).await.contains("warn 0.7"));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_refused_request_keeps_the_limit_that_refused_it() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    f.pin(&["builder"]).await;
    f.tick().await;
    assert_eq!(ask_roll(&f).await.state, hgl_ai_kit::State::Accepted);
    let asks = set(&f).await["asks"].clone();
    // No event comes between these requests.
    write_limits(&f, "asks = 1");
    let why = ask_roll(&f).await.reason.unwrap();
    assert!(why.contains("limit asks is 1"), "{why}");
    assert_eq!(set(&f).await["limits"]["asks"], 1);
    write_limits(&f, "asks = 0");
    let why = ask_roll(&f).await.reason.unwrap();
    assert!(why.contains("limit asks is 1"), "{why}");
    let now = set(&f).await;
    assert_eq!(now["limits"]["asks"], 1);
    let refused = now["limits"]["refused"].as_str().unwrap();
    assert!(refused.contains("asks must be at least 1"), "{refused}");
    assert_eq!(now["asks"], asks);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_start_keeps_changed_limits_also_when_it_cannot_prune() {
    for readable in [true, false] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = signed_memory(&key).await;
        f.seed_builder().await;
        f.pin(&["builder"]).await;
        f.tick().await;
        running.stop().await.unwrap();
        if !readable {
            let hub = f.hub("deploy");
            let report = hub.doc_get(HOST).await.unwrap().unwrap();
            hub.doc_update(HOST, json!({"units":1}), report.revision)
                .await
                .unwrap();
        }
        write_limits(&f, "attempts = 5");
        let running = start(&f, &key).await;
        assert_eq!(set(&f).await["limits"]["attempts"], 5, "{readable}");
        running.stop().await.unwrap();
    }
}

// The host file changes while the start waits for a report that it then cannot read.
#[tokio::test(start_paused = true)]
async fn a_start_that_cannot_prune_keeps_the_limits_that_it_read_first() {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    f.seed_builder().await;
    f.pin(&["builder"]).await;
    f.tick().await;
    assert_eq!(ask_roll(&f).await.state, hgl_ai_kit::State::Accepted);
    running.stop().await.unwrap();
    let before = set(&f).await;
    assert_eq!(before["limits"]["asks"], 64);
    let hub = f.hub("deploy");
    let report = hub.doc_get(HOST).await.unwrap().unwrap();
    hub.doc_update(HOST, json!({"units":1}), report.revision)
        .await
        .unwrap();
    write_limits(&f, "asks = 1");
    let gate = f.memory.as_ref().unwrap().0.gate(&format!("get:{HOST}"));
    let (running, ()) = tokio::join!(start(&f, &key), async {
        gate.reached().await;
        write_limits(&f, "asks = 0");
        gate.open();
    });
    let now = set(&f).await;
    assert_eq!(now["limits"]["asks"], 1);
    // Nothing else of the failed prune is saved.
    assert_eq!(now["asks"], before["asks"]);
    let why = ask_roll(&f).await.reason.unwrap();
    assert!(why.contains("limit asks is 1"), "{why}");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_time_for_an_inspection_is_a_setting_of_a_running_agent() {
    let seconds = std::time::Duration::from_secs;
    for (refused, expected, most) in [(false, 20, 3), (true, 150, 31)] {
        let (f, running) = memory().await;
        f.seed_builder().await;
        let p = f.tick().await;
        // The second file is refused, and the defaults stay.
        write_limits(
            &f,
            match refused {
                false => "inspect_seconds = 20\ninspect_every_seconds = 10",
                true => "inspect_seconds = 20\ninspect_every_seconds = 21",
            },
        );
        let local = Fake::new(false);
        *local.unavailable.lock().unwrap() = (1000, false);
        let start = tokio::time::Instant::now();
        f.apply(&p, &local).await.unwrap();
        let spent = start.elapsed();
        assert!(
            (seconds(expected)..seconds(expected + 1)).contains(&spent),
            "{spent:?}"
        );
        let asked = 1000 - local.unavailable.lock().unwrap().0;
        assert!((2..=most).contains(&asked), "{asked}");
        let report = f.report().await;
        assert_eq!(report["units"]["builder"]["state"], "broken");
        assert_eq!(report["limits"]["inspect_seconds"], expected);
        assert_eq!(!report["limits"]["refused"].is_null(), refused);
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_changed_limit_retires_finished_orders_of_a_small_report() {
    let (f, running) = memory().await;
    write_limits(&f, "retire = 0.0002\nrest = 0.0001");
    let first = two_rolls(&f, |_| {}).await;
    let report = f.report().await;
    let journal = &report["units"]["builder"]["journal"];
    let old = first.flight.as_ref().unwrap();
    assert!(journal["results"].get(old.id()).is_none(), "{journal}");
    // This order fails before the agent saves its report.
    write_limits(&f, "restarts = 5");
    refuse_copy(&f, &first).await;
    assert_eq!(f.report().await["limits"]["restarts"], 5);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_running_agent_takes_new_limits_and_keeps_the_last_good_ones() {
    let (hub, _) = MemoryHub::scripted();
    let deploy = Arc::new(hub.connect("deploy"));
    let rules = hub.connect("rules");
    let mut f = Fleet::new(vec![deploy.clone()], String::new());
    f.opts.agent = Some(hgl_ai_deploy::local::Config {
        platform: "linux-x86_64".into(),
        units: Default::default(),
        observed: Default::default(),
        reboot: PathBuf::from("disabled"),
        lock: f.dir.path().join("agent.lock"),
    });
    let mut reports = deploy.doc_watch(HOST).await.unwrap();
    let mut report = async |found: &dyn Fn(&Value) -> bool| {
        loop {
            let limits = &reports.next().await.unwrap().unwrap().value["limits"];
            if found(limits) {
                return limits.clone();
            }
        }
    };
    let story = async {
        report(&|limits| limits["restarts"] == 16).await;
        write_limits(&f, "restarts = 5");
        let rev = rules.doc_create(RULES, json!({})).await.unwrap();
        report(&|limits| limits["restarts"] == 5).await;
        write_limits(&f, "restarts = 0");
        rules.doc_update(RULES, json!({}), rev).await.unwrap();
        let limits = report(&|limits| !limits["refused"].is_null()).await;
        assert_eq!(limits["restarts"], 5);
        let checks = checks(&f).await;
        assert!(checks.iter().any(|c| c.name == "set-limits"));
    };
    let boot = BOOT.to_owned().into();
    tokio::select! {
        end = hgl_ai_deploy::serve(deploy.clone(), &f.opts, &boot) => panic!("{end:?}"),
        () = story => {}
    }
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
    let names = |checks: Vec<hgl_ai_kit::Check>| -> Vec<String> {
        let bad = |c: &hgl_ai_kit::Check| c.level != hgl_ai_kit::Level::Ok;
        checks.into_iter().filter(bad).map(|c| c.name).collect()
    };
    assert!(names(checks(&f).await).contains(&"set-size".into()));
    hub.doc_delete(HOST, bad).await.unwrap();
    let running = start(&f, &key).await;
    assert!(size(&set(&f).await) < 16 * 1024);
    assert!(names(checks(&f).await).is_empty());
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
        // The real process reads its host file again.
        write_limits(f, "attempts = 5");
        assert_eq!(f.tick().await.limits.attempts, 5);
        write_limits(f, "attempts = 0");
        let limits = f.tick().await.limits;
        assert_eq!(limits.attempts, 5);
        assert!(
            limits
                .refused
                .unwrap()
                .contains("attempts must be at least 1")
        );
    })
    .await;
}
