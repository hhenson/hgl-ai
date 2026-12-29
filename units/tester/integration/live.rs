//! Execute packed programs with the builder played over the kit's hub.
use crate::{
    examples::Examples,
    lane::Lane,
    service::{Tester, Worker},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::StreamExt;
use hgl_ai_kit::{
    Ctx, Handled, Message, Override, Place, Reply, State, Unit, WayOutcome,
    testing::player::{Contracts, Player, UnitToml},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, os::unix::fs::PermissionsExt, path::Path, sync::Arc};

mod repeat;

fn message(v: &Value) -> Message {
    Message::decode(&serde_json::to_vec(v).unwrap(), Place::new("examples", 1)).unwrap()
}
/// Even with direct delivery to the handler the first publication must be
/// available to the tester's lookup by event id.
async fn built_event(p: &mut Player, built: &Value) -> Message {
    let place = p.give_raw("evt.builder.built.v1", built).unwrap();
    p.connect("tester").read_at(&place).await.unwrap().unwrap()
}
fn events(p: &Player, kind: &str) -> Vec<Message> {
    p.hub
        .stored()
        .iter()
        .filter_map(|s| s.decode().ok())
        .filter(|m| m.env.kind == kind)
        .collect()
}
fn fixture(p: &Player, id: &str, name: &str) -> Value {
    p.contracts
        .examples(id)
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.file.ends_with(name))
        .unwrap()
        .value
}
/// The builder's record of the build that `event` reports.
fn build_doc(p: &Player, event: &Value) -> Value {
    let (mut doc, ask) = (event["body"].clone(), &event["env"]["about"]["ask"]);
    let of = |name| fixture(p, "doc.builder.build.v2", name)["asked"].clone();
    doc["asked"] = of("gate-pass-replaced.json");
    if event["env"]["about"].is_object() {
        doc["asked"]["request"]["env"]["about"] = event["env"]["about"].clone();
    }
    if ask.is_string() {
        doc["asked"] = of("ready-worker.json");
        let body = &mut doc["asked"]["request"]["body"];
        for k in ["purpose", "unit", "test", "for", "head"] {
            if let Some(v) = event["body"].get(k) {
                body[k] = v.clone();
            }
        }
        for k in ["repo", "issue"] {
            body[k] = event["env"]["about"][k].clone();
        }
        let env = doc["asked"]["request"]["env"].as_object_mut().unwrap();
        env.insert("id".into(), ask.clone());
        let mut about = event["env"]["about"].clone();
        about.as_object_mut().unwrap().remove("ask");
        env.insert("about".into(), about);
        env.remove("seat_parts");
        for (seat, at) in [("notify", "seat"), ("notify_parts", "seat_parts")] {
            if let Some(v) = event["body"].get(seat) {
                env.insert(at.into(), v.clone());
            }
        }
    }
    doc
}
fn lane(dir: &Path) -> Lane {
    let cfg = serde_json::from_value(json!({"host":"test-a","root":dir})).unwrap();
    Lane::new(cfg).unwrap()
}
fn worker(dir: &Path) -> Worker {
    Worker::new(lane(dir))
}

async fn builder(p: &Player, files: BTreeMap<String, Vec<u8>>) -> tokio::task::JoinHandle<()> {
    let hub = p.connect("builder");
    let mut taken = hub.requests("builder").await.unwrap();
    tokio::spawn(async move {
        while let Some(delivery) = taken.next().await {
            let d = delivery.unwrap();
            let m = d.message.as_ref().unwrap();
            assert_eq!(m.env.kind, "req.builder.artifact");
            let (from, to) = m.body["bytes"].as_str().unwrap().split_once('-').unwrap();
            let path = m.body["step"].as_str().unwrap();
            // A file of one build, or the same file of every build.
            let own = format!("{}:{path}", m.body["id"].as_str().unwrap());
            let reply = if let Some(bytes) = files.get(&own).or_else(|| files.get(path)) {
                let part =
                    &bytes[from.parse::<usize>().unwrap()..bytes.len().min(to.parse().unwrap())];
                Reply::value(
                    json!({"size":bytes.len(),"mode":if path.ends_with(".toml"){0o644}else{0o755},"data":STANDARD.encode(part)}),
                )
            } else {
                Reply::refused("artifact gone")
            };
            hub.answer(m, reply.body(&m.env.id)).await.unwrap();
            d.ack().await.unwrap();
        }
    })
}

/// hgl-ai#3897: the builder's limit can be higher than what a tester takes.
#[tokio::test]
async fn a_build_larger_than_the_tester_takes_is_refused_by_size_and_limit() {
    let e = Examples::new();
    let p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cfg = json!({"host":"test-a","root":dir.path(),"build_artifacts_gib":1});
    let w = Worker::new(Lane::new(serde_json::from_value(cfg).unwrap()).unwrap());
    let ctx = Ctx {
        unit: "tester".into(),
        hub: p.connect("tester"),
    };
    w.start(ctx.hub.clone()).await.unwrap();
    let tester = Tester::new(Contracts::open(&e.roots()).unwrap(), w.clone());
    let mut built = fixture(&p, "evt.builder.built.v1", "gate-task.json");
    built["body"]["steps"] =
        json!([{"name":"pack","status":"pass","artifacts":["artifacts/build/tests.tar"]}]);
    built["body"]["platform"] = std::env::consts::OS.into();
    built["body"]["arch"] = std::env::consts::ARCH.into();
    let hub = p.connect("builder");
    let mut taken = hub.requests("builder").await.unwrap();
    let serving = tokio::spawn(async move {
        while let Some(delivery) = taken.next().await {
            let d = delivery.unwrap();
            let m = d.message.as_ref().unwrap();
            let (from, to) = m.body["bytes"].as_str().unwrap().split_once('-').unwrap();
            let part = to.parse::<usize>().unwrap() - from.parse::<usize>().unwrap();
            let data = STANDARD.encode(vec![0; part]);
            let reply = Reply::value(json!({"size":3u64 << 29,"mode":0o644,"data":data}));
            hub.answer(m, reply.body(&m.env.id)).await.unwrap();
            d.ack().await.unwrap();
        }
    });
    let b = build_doc(&p, &built);
    let name = format!("doc.builder.build.{}", b["id"].as_str().unwrap());
    p.connect("builder").doc_create(&name, b).await.unwrap();
    assert_eq!(tester.handle(&ctx, &message(&built)).await, Handled::Done);
    w.drained().await;
    let ended = events(&p, "evt.tester.not_run");
    assert_eq!(ended.len(), 1);
    let why = ended[0].body["reason"].as_str().unwrap();
    let want = "artifacts/build/tests.tar (1.5G): this tester takes 1G of one build \
                (tester.build_artifacts_gib)";
    assert!(why.contains(want), "{why}");
    // Refused at the first part.
    assert_eq!(events(&p, "req.builder.artifact").len(), 1);
    serving.abort();
}

#[tokio::test]
async fn packed_release_reuse_replacement_and_named_runs() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let w = worker(dir.path());
    let ctx = Ctx {
        unit: "tester".into(),
        hub: p.connect("tester"),
    };
    w.start(ctx.hub.clone()).await.unwrap();
    let tester = Tester::new(Contracts::open(&e.roots()).unwrap(), w.clone());
    let mut built = fixture(&p, "evt.builder.built.v1", "gate-task.json");
    let tests = br#"repo="demo"
unit="builder"
[[step]]
name="unit"
run="tests/check first"
parser="cargo"
terminal=true
[[step]]
name="integration"
run="tests/check second"
parser="cargo"
needs=["step:unit"]
sockets=true
[[step]]
name="night"
on=["nightly"]
run="tests/check night"
parser="cargo"
"#;
    let program = br#"#!/bin/sh
set -eu
test ! -e .git
case "$1" in
first) touch ran; test ! -e "$TMPDIR/sockets"; test -e "$HOME/terminal" ;;
second) test -f ran; test -e "$TMPDIR/sockets"; test ! -e "$HOME/terminal" ;;
night) echo "test night ... FAILED"; exit 1;;
esac
echo "test $1 ... ok"
"#;
    let mut recipe = tests.to_vec();
    recipe.resize((512 << 10) + 4, b' ');
    let files = BTreeMap::from([
        ("artifacts/pack/tests.toml".into(), recipe),
        ("artifacts/pack/tests/check".into(), program.to_vec()),
    ]);
    built["body"]["steps"] =
        json!([{"name":"pack","status":"pass","artifacts":files.keys().collect::<Vec<_>>()}]);
    built["body"]["platform"] = std::env::consts::OS.into();
    built["body"]["arch"] = std::env::consts::ARCH.into();
    let serving = builder(&p, files).await;
    let add = |p: &Player, v: &Value| {
        let h = p.connect("builder");
        let b = build_doc(p, v);
        async move {
            h.doc_create(
                &format!("doc.builder.build.{}", b["id"].as_str().unwrap()),
                b,
            )
            .await
            .unwrap();
        }
    };
    add(&p, &built).await;
    let event = built_event(&mut p, &built).await;
    // Both sends in the job fail. Recovery must finish publication
    // without a restart or another delivery of the build event.
    p.hub.cut("evt.tester.verdict", 0);
    p.hub.cut("evt.tester.verdict", 0);
    for _ in 0..2 {
        assert_eq!(tester.handle(&ctx, &event).await, Handled::Done);
    }
    w.drained().await;
    assert!(events(&p, "evt.tester.verdict").is_empty());
    let run = events(&p, "evt.tester.run")[0].body["run"].clone();
    let name = format!("doc.tester.run.{}", run.as_str().unwrap());
    let writes = ctx.hub.doc_watch(&name).await.unwrap();
    p.clock.advance(chrono::Duration::seconds(1));
    let published = writes
        .filter(|row| std::future::ready(row.as_ref().unwrap().value["published"] == true))
        .next()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(published.value["sent_verdict"], true);
    let verdicts = events(&p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 1, "{:?}", events(&p, "evt.tester.not_run"));
    let pass = &verdicts[0].body;
    assert_eq!(pass["status"], "pass", "{pass}");
    assert_eq!(pass["build"], built["body"]["id"]);
    assert_eq!(pass["steps"].as_array().unwrap().len(), 2);
    assert_eq!(pass["tests"]["passed"], 2);
    let progress = events(&p, "evt.tester.progress");
    assert_eq!(progress.len(), 5);
    let left = &progress[0].body["fields"][2];
    assert_eq!(
        left,
        &json!({"name":"suites_left","value":2,"unit":"suites"})
    );
    assert_eq!(events(&p, "req.builder.artifact").len(), 3);
    let mut other = built.clone();
    other["env"]["id"] = "another-build".into();
    other["body"]["id"] = "20261219-090501-ab12cd".into();
    other["body"]["reused"] = json!({"from":pass["build"],"host":"host-a","how":"pass"});
    add(&p, &other).await;
    let event = built_event(&mut p, &other).await;
    assert_eq!(tester.handle(&ctx, &event).await, Handled::Done);
    w.drained().await;
    assert_eq!(
        events(&p, "evt.tester.verdict")[1].body["reused"]["from"],
        pass["id"]
    );
    assert_eq!(events(&p, "req.builder.artifact").len(), 3);
    let mut ov = fixture(&p, "override.tester.v2", "fresh.json");
    ov["body"]["item"]["id"] = pass["id"].clone();
    let way: Override = serde_json::from_value(ov["body"].clone()).unwrap();
    let WayOutcome::Done(changed) = tester.way(&ctx, &message(&ov), &way).await else {
        panic!("fresh refused")
    };
    w.drained().await;
    let fresh = changed.after.unwrap()["id"].clone();
    let latest = events(&p, "evt.tester.verdict");
    assert_eq!(latest[2].body["replaces"], pass["id"]);
    assert_eq!(latest[2].body["id"], fresh);
    let mut request = p
        .contracts
        .examples("req.tester.run.v1")
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.value["env"]["seat"] == "seat-a")
        .unwrap()
        .value;
    request["env"]["about"] = built["env"]["about"].clone();
    request["body"]["repo"] = "demo".into();
    request["body"]["build"] = pass["build"].clone();
    request["body"]["steps"] = json!(["unit"]);
    request["body"]["times"] = 3.into();
    let reply = tester.request(&ctx, &message(&request)).await;
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    w.drained().await;
    let notes = events(&p, "note.test");
    assert_eq!(notes.len(), 1, "{:?}", events(&p, "evt.tester.not_run"));
    assert_eq!(notes[0].body["tests"]["passed"], 3);
    assert_eq!(
        notes[0].env.about.as_ref().unwrap().ask.as_deref(),
        request["env"]["id"].as_str()
    );
    assert_eq!(events(&p, "evt.tester.verdict").len(), 3);
    let mut missing = built.clone();
    missing["env"]["id"] = "missing".into();
    missing["body"]["id"] = "20261219-090502-ab12cd".into();
    missing["body"]["steps"][0]["artifacts"] = json!(["artifacts/pack/absent"]);
    add(&p, &missing).await;
    let event = built_event(&mut p, &missing).await;
    assert_eq!(tester.handle(&ctx, &event).await, Handled::Done);
    w.drained().await;
    assert_eq!(events(&p, "evt.tester.not_run").len(), 1);
    assert_eq!(events(&p, "evt.tester.verdict").len(), 3);
    assert_eq!(events(&p, "note.test").len(), 1);
    let runs = events(&p, "evt.tester.run");
    // Four runs started and ended. The fifth started and was not run.
    assert_eq!(runs.len(), 9);
    assert_eq!(runs[8].body["event"], "started");
    assert_eq!(
        runs[8].body["run"],
        events(&p, "evt.tester.not_run")[0].body["id"]
    );
    let mut again = fixture(&p, "req.tester.again.v1", "deploy.json");
    again["body"]["id"] = events(&p, "evt.tester.not_run")[0].body["id"].clone();
    assert_eq!(
        tester.request(&ctx, &message(&again)).await.state,
        State::Accepted
    );
    w.drained().await;
    assert_eq!(events(&p, "evt.tester.not_run").len(), 2);
    let mut artifact = built.clone();
    artifact["body"]["purpose"] = "artifact".into();
    artifact["body"]["id"] = "20261219-090503-ab12cd".into();
    artifact["body"]["base_sha"] = artifact["body"]["head"].clone();
    add(&p, &artifact).await;
    let mut tick = fixture(&p, "evt.scheduler.tick.v1", "slot.json");
    tick["body"]["schedule"] = "nightly".into();
    assert_eq!(tester.handle(&ctx, &message(&tick)).await, Handled::Done);
    w.drained().await;
    let results = events(&p, "evt.tester.verdict");
    assert_eq!(results.len(), 4, "{:?}", events(&p, "evt.tester.not_run"));
    assert_eq!(results[3].body["purpose"], "nightly");
    assert_eq!(results[3].body["status"], "fail");
    assert_eq!(results[3].body["steps"].as_array().unwrap().len(), 1);
    assert_eq!(results[3].body["steps"][0]["name"], "night");
    let mut closed = fixture(&p, "evt.coordinator.decision.v2", "assign.json");
    closed["env"]["about"] = built["env"]["about"].clone();
    closed["body"]["action"] = "landed".into();
    assert_eq!(tester.handle(&ctx, &message(&closed)).await, Handled::Done);
    let record = ctx
        .hub
        .doc_get(&format!("doc.tester.run.{}", fresh.as_str().unwrap()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.value["gone"], true);
    assert_eq!(record.value["status"], "pass");
    serving.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn reports_are_per_attempt_and_shared_results_are_redacted() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    // Each attempt has its own workspace, so the script keeps its marks here.
    let marks = tempfile::tempdir().unwrap();
    let mut lane = lane(dir.path());
    // This test inspects failure output from all five steps in one run.
    lane.set_step_figures(json!({"after_failure": "go-on"}))
        .unwrap();
    lane.launcher.marks.push(marks.path().into());
    // A step cannot write to the pack. Change it from outside once the step has
    // named its build directory, before the tester reads the attempt's result.
    let change = marks.path().join("change");
    lane.launcher.before_result = Some(Arc::new(move |_| {
        if let Ok(build) = std::fs::read_to_string(&change) {
            // By name: the directory is gone once that step has ended.
            let run = Path::new(build.trim()).ancestors().nth(3).unwrap();
            let input = run.join("work/artifacts/pack/tests.toml");
            std::fs::set_permissions(input, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }));
    let w = Worker::new(lane);
    let ctx = Ctx {
        unit: "tester".into(),
        hub: p.connect("tester"),
    };
    w.start(ctx.hub.clone()).await.unwrap();
    let tester = Tester::new(Contracts::open(&e.roots()).unwrap(), w.clone());
    let mut built = fixture(&p, "evt.builder.built.v1", "ready-pass-asked.json");
    let tests = br#"repo="demo"
unit="demo"
[[step]]
name="retry"
run="tests/check retry"
parser="junit"
artifacts=["retry*.xml"]
[[step]]
name="repeat"
run="tests/check repeat"
parser="junit"
artifacts=["repeat.xml"]
[[step]]
name="collision-with-long-report-filename-test"
run="tests/check collision"
parser="junit"
artifacts=["left/*.xml","right/*.xml"]
[[step]]
name="changed"
run="tests/check change"
[[step]]
name="plain"
run="tests/check plain"
"#;
    let program = r#"#!/bin/sh
set -eu
marks=MARKS
bad='<testsuite><testcase name="password=hiddenname"><failure message="token=hiddenbody">first occurrence</failure></testcase></testsuite>'
good='<testsuite><testcase name="second"/></testsuite>'
case "$1" in
retry)
    if ! mkdir "$marks/retry" 2>/dev/null; then
        echo '<testsuite><testcase name="password=hiddenname"/></testsuite>' >retry2.xml
    else
        echo "$bad" >retry1.xml
    fi ;;
repeat)
    test ! -e repeat.xml
    if test -e "$marks/repeat" && test ! -e "$marks/retry"; then echo "$good" >repeat.xml; else mkdir -p "$marks/repeat"; echo "$bad" >repeat.xml; exit 127; fi ;;
collision)
    mkdir -p left right
    name=$(printf '%0251d.xml' 0)
    echo "$bad" >"left/$name"
    echo "$good" >"right/$name" ;;
change)
    echo "$HGL_AI_BUILD_DIR" >"$marks/change"
    exit 126 ;;
plain)
    echo 'test good ... ok'
    echo 'test bad ... FAILED'
    echo '---- bad stdout ----'
    echo 'token=hiddenbody 41 is not 42'
    exit 101 ;;
esac
"#
    .replace("MARKS", &marks.path().display().to_string());
    let files = BTreeMap::from([
        ("artifacts/pack/tests.toml".to_owned(), tests.to_vec()),
        (
            "artifacts/pack/tests/check".to_owned(),
            program.into_bytes(),
        ),
    ]);
    built["body"]["steps"] =
        json!([{"name":"pack","status":"pass","artifacts":files.keys().collect::<Vec<_>>()}]);
    built["body"]["platform"] = std::env::consts::OS.into();
    built["body"]["arch"] = std::env::consts::ARCH.into();
    let serving = builder(&p, files).await;
    p.connect("builder")
        .doc_create(
            &format!(
                "doc.builder.build.{}",
                built["body"]["id"].as_str().unwrap()
            ),
            build_doc(&p, &built),
        )
        .await
        .unwrap();
    let event = built_event(&mut p, &built).await;
    assert_eq!(tester.handle(&ctx, &event).await, Handled::Done);
    w.drained().await;
    let verdicts = events(&p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 1, "{:?}", events(&p, "evt.tester.not_run"));
    let verdict = &verdicts[0].body;
    let key = format!("doc.tester.run.{}", verdict["id"].as_str().unwrap());
    let record = ctx.hub.doc_get(&key).await.unwrap().unwrap().value;
    let notes = events(&p, "note.test");
    assert_eq!(notes.len(), 1);
    for shared in [&record, verdict, &notes[0].body] {
        assert_eq!(shared["status"], "fail", "{shared}");
        assert_eq!(shared["steps"][0]["flaky"], true, "{shared}");
        assert_eq!(shared["steps"][1]["exit"], 127);
        assert_eq!(shared["steps"][2]["exit"], 0);
        assert_eq!(shared["steps"][2]["status"], "fail");
        assert_eq!(shared["steps"][3]["exit"], 126);
        assert!(
            shared["steps"][3]["reason"]
                .as_str()
                .unwrap()
                .contains("retry refused")
        );
        assert!(!shared.to_string().contains("hidden"));
        assert!(shared.to_string().contains("[redacted]"));
        // The recipe does not say what these two print.
        let of = |step: &str| {
            let failures = shared["tests"]["failures"].as_array().unwrap();
            failures.iter().find(|f| f["step"] == step).unwrap()
        };
        assert_eq!(of("plain")["name"], "bad");
        let message = of("plain")["message"].as_str().unwrap();
        assert!(message.ends_with("[redacted] 41 is not 42"), "{message}");
        assert_eq!(of("changed")["name"], "changed");
    }
    // The next run starts without the marks of this one.
    std::fs::remove_dir_all(marks.path()).unwrap();
    std::fs::create_dir(marks.path()).unwrap();
    let mut req = p
        .contracts
        .examples("req.tester.run.v1")
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.value["env"]["seat"] == "seat-a")
        .unwrap()
        .value;
    req["env"]["about"] = built["env"]["about"].clone();
    req["body"]["repo"] = "demo".into();
    req["body"]["build"] = built["body"]["id"].clone();
    req["body"]["steps"] = json!(["repeat"]);
    req["body"]["times"] = 2.into();
    let reply = tester.request(&ctx, &message(&req)).await;
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    w.drained().await;
    let notes = events(&p, "note.test");
    let answer = &notes[1].body;
    assert_eq!(answer["tests"]["failed"], 1, "{answer}");
    assert_eq!(answer["tests"]["passed"], 1);
    let collision = verdict["tests"]["failures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["step"] == "collision-with-long-report-filename-test")
        .unwrap();
    let reference = collision["source"].as_str().unwrap();
    assert!(reference.starts_with("artifacts/@"), "{reference}");
    assert!(reference.len() <= crate::client::summary::HUB_MESSAGE);
    for shared in [&record, &notes[0].body] {
        assert_eq!(shared["tests"]["failures"], verdict["tests"]["failures"]);
    }
    for (result, failure) in [
        (verdict, collision),
        (answer, &answer["tests"]["failures"][0]),
    ] {
        let mut log = fixture(&p, "req.tester.log.v1", "step.json");
        log["body"] = json!({"id":result["id"],"step":failure["source"],"bytes":format!("{}-{}",failure["start"],failure["end"])});
        let log = tester.request(&ctx, &message(&log)).await;
        assert_eq!(log.state, State::Done, "{log:?}");
        let bytes = STANDARD
            .decode(log.value.unwrap()["data"].as_str().unwrap())
            .unwrap();
        let excerpt = String::from_utf8(bytes).unwrap();
        assert!(excerpt.contains("first occurrence"), "{excerpt}");
        assert!(!excerpt.contains("hidden"));
    }
    let mut renewed = req.clone();
    renewed["env"]["reply"] = "_INBOX.new.1".into();
    renewed["env"]["id"] = "renewed-request".into();
    let reply = tester.request(&ctx, &message(&renewed)).await;
    assert!(reply.repeated, "{reply:?}");
    assert_eq!(events(&p, "note.test").len(), 2);
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
    serving.abort();
}
