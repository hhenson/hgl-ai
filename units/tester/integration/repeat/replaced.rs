//! A newer gate build of the same pull request (hgl-ai#4606).
use super::stated::{CHECK, Gate, another, run_of, runs_unit, start_gated, until};
use super::*;

/// A later gate build of `built`, on another `main`, asked for at `time`.
async fn gate_build(p: &Player, built: &Value, id: &str, time: &str, pr: u64) -> Value {
    let mut other = built.clone();
    other["env"]["id"] = format!("built-{id}").into();
    other["env"]["about"]["pr"] = pr.into();
    other["body"]["id"] = id.into();
    other["body"]["base_sha"] = "a".repeat(40).into();
    let mut doc = build_doc(p, &other);
    doc["asked"]["request"]["env"]["time"] = time.into();
    let name = format!("doc.builder.build.{id}");
    p.connect("builder").doc_create(&name, doc).await.unwrap();
    other
}

async fn row(h: &dyn Hub, build: &Value) -> Value {
    let name = run_of(h, &build["body"]["id"]).await;
    h.doc_get(&name).await.unwrap().unwrap().value
}

#[tokio::test]
async fn a_queued_run_ends_without_a_verdict_once_a_newer_build_of_its_gate_passes() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let mut gate = Gate::new();
    let own = BTreeMap::from([(CHECK.to_owned(), gate.program.clone())]);
    let (built, server) = pack_with(&p, own).await;
    let h = p.connect("tester");
    let (w, mut service) = start_gated(&p, &e, dir.path(), &[&gate]).await;

    // It has the only place, and is for no pull request.
    let holder = another(&p, &built, "20261219-090503-ab12cd", |b| {
        b["purpose"] = "artifact".into();
        b["base_sha"] = b["head"].clone();
        b["version"] = b["head"].clone();
    });
    let holder = holder.await;
    deliver_build(&mut p, &mut service, &holder).await;
    let holds = run_of(h.as_ref(), &holder["body"]["id"]).await;
    let mut holds = h.doc_watch(&holds).await.unwrap();
    until(&mut holds, runs_unit).await;

    let pr = built["env"]["about"]["pr"].as_u64().unwrap();
    let id = "20261219-090504-ab12cd";
    let newer = gate_build(&p, &built, id, "20261219T090000Z", pr).await;
    let id = "20261219-090505-ab12cd";
    let other = gate_build(&p, &built, id, "20261219T091000Z", pr + 1).await;
    for build in [&built, &other] {
        deliver_build(&mut p, &mut service, build).await;
    }
    // Another pull request's build replaces nothing.
    assert_eq!(row(h.as_ref(), &built).await["status"], "queued");
    deliver_build(&mut p, &mut service, &newer).await;

    let dropped = row(h.as_ref(), &built).await;
    assert_eq!(dropped["status"], "not-run", "{dropped}");
    let why = "replaced: build 20261219-090504-ab12cd of the same pull request is newer";
    assert_eq!(dropped["reason"], why);
    assert!(dropped["queue_position"].is_null() && dropped["not_run_cause"].is_null());
    assert_eq!(dropped["published"], true);
    let ended = events(&p, "evt.tester.not_run");
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].body["id"], dropped["id"]);
    // The older event again, as after a lost acknowledgement, changes nothing.
    let tester = Tester::new(Contracts::open(&e.roots()).unwrap(), w.clone());
    let ctx = Ctx {
        unit: "tester".into(),
        hub: h.clone(),
    };
    assert_eq!(tester.handle(&ctx, &message(&built)).await, Handled::Done);
    for build in [&newer, &other] {
        assert_eq!(row(h.as_ref(), build).await["status"], "queued");
    }

    // An older build that finishes after the newer one is not tested either.
    let id = "20261219-090506-ab12cd";
    let late = gate_build(&p, &built, id, "20261219T080000Z", pr).await;
    deliver_build(&mut p, &mut service, &late).await;
    let last = run_of(h.as_ref(), &late["body"]["id"]).await;
    let mut last = h.doc_watch(&last).await.unwrap();
    let last = until(&mut last, |r| r["published"] == true).await;
    assert_eq!(last["status"], "not-run", "{last}");
    assert_eq!(last["reason"], why);
    assert_eq!(row(h.as_ref(), &newer).await["status"], "queued");

    for _ in 0..3 {
        gate.open();
    }
    w.drained().await;
    for build in [&holder, &newer, &other] {
        let r = row(h.as_ref(), build).await;
        assert_eq!(r["status"], "pass", "{r}");
    }
    let verdicts = events(&p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 3);
    for run in [&dropped, &last] {
        assert!(verdicts.iter().all(|m| m.body["id"] != run["id"]));
    }
    assert_eq!(events(&p, "evt.tester.not_run").len(), 2);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn a_run_that_has_begun_finishes_beside_a_newer_build_of_its_gate() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut gate = Gate::new();
    let own = BTreeMap::from([(CHECK.to_owned(), gate.program.clone())]);
    let (built, server) = pack_with(&p, own).await;
    let h = p.connect("tester");
    let (w, mut service) = start_gated(&p, &e, dir.path(), &[&gate]).await;
    deliver_build(&mut p, &mut service, &built).await;
    let first = run_of(h.as_ref(), &built["body"]["id"]).await;
    let mut first = h.doc_watch(&first).await.unwrap();
    until(&mut first, runs_unit).await;

    let pr = built["env"]["about"]["pr"].as_u64().unwrap();
    let id = "20261219-090504-ab12cd";
    let newer = gate_build(&p, &built, id, "20261219T090000Z", pr).await;
    deliver_build(&mut p, &mut service, &newer).await;
    assert_eq!(row(h.as_ref(), &built).await["status"], "running");
    for _ in 0..2 {
        gate.open();
    }
    w.drained().await;
    for build in [&built, &newer] {
        let r = row(h.as_ref(), build).await;
        assert_eq!(r["status"], "pass", "{r}");
    }
    assert_eq!(events(&p, "evt.tester.verdict").len(), 2);
    assert!(events(&p, "evt.tester.not_run").is_empty());
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}
