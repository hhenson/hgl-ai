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
use std::{collections::BTreeMap, path::Path};

fn message(v: &Value) -> Message {
    Message::decode(&serde_json::to_vec(v).unwrap(), Place::new("examples", 1)).unwrap()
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
fn worker(dir: &Path) -> Worker {
    let cfg=serde_json::from_value(json!({"host":"test-a","root":dir,"contracts":"unused","tree":Path::new("tests/support/tree").canonicalize().unwrap()})).unwrap();
    Worker::new(Lane::new(cfg).unwrap())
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
            let reply = if let Some(bytes) = files.get(path) {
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
[[step]]
name="integration"
run="tests/check second"
parser="cargo"
needs=["step:unit"]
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
first) touch ran ;;
second) test -f ran ;;
night) echo "test night ... FAILED"; exit 1;;
esac
echo "test $1 ... ok"
"#;
    let mut recipe = tests.to_vec();
    recipe.resize(65540, b' ');
    let files = BTreeMap::from([
        ("artifacts/pack/tests.toml".into(), recipe),
        ("artifacts/pack/tests/check".into(), program.to_vec()),
    ]);
    built["body"]["steps"] =
        json!([{"name":"pack","status":"pass","artifacts":files.keys().collect::<Vec<_>>()}]);
    built["body"]["platform"] = std::env::consts::OS.into();
    built["body"]["arch"] = std::env::consts::ARCH.into();
    let serving = builder(&p, files).await;
    let add = |v: &Value| {
        let h = p.connect("builder");
        let b = v["body"].clone();
        async move {
            h.doc_create(
                &format!("doc.builder.build.{}", b["id"].as_str().unwrap()),
                b,
            )
            .await
            .unwrap();
        }
    };
    add(&built).await;
    for _ in 0..2 {
        assert_eq!(tester.handle(&ctx, &message(&built)).await, Handled::Done);
    }
    w.drained().await;
    let verdicts = events(&p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 1, "{:?}", events(&p, "evt.tester.not_run"));
    let pass = &verdicts[0].body;
    assert_eq!(pass["status"], "pass", "{pass}");
    assert_eq!(pass["build"], built["body"]["id"]);
    assert_eq!(pass["steps"].as_array().unwrap().len(), 2);
    assert_eq!(pass["tests"]["passed"], 2);
    assert_eq!(events(&p, "evt.tester.progress").len(), 5);
    assert_eq!(events(&p, "req.builder.artifact").len(), 3);
    let mut other = built.clone();
    other["env"]["id"] = "another-build".into();
    other["body"]["id"] = "20261219-090501-ab12cd".into();
    other["body"]["reused"] = json!({"from":pass["build"],"host":"host-a","how":"pass"});
    add(&other).await;
    assert_eq!(tester.handle(&ctx, &message(&other)).await, Handled::Done);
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
    add(&missing).await;
    assert_eq!(tester.handle(&ctx, &message(&missing)).await, Handled::Done);
    w.drained().await;
    assert_eq!(events(&p, "evt.tester.not_run").len(), 1);
    assert_eq!(events(&p, "evt.tester.verdict").len(), 3);
    assert_eq!(events(&p, "note.test").len(), 1);
    assert_eq!(events(&p, "evt.tester.run").len(), 9);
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
    add(&artifact).await;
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
