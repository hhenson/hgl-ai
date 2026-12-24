//! Replaced work gives no verdict, wherever the run stands when it is replaced (hgl-ai#2694).
use super::stated::{CHECK, GATE_RUN, Gate, another, run_of, runs_unit, until};
use super::*;

const REUSING: &str = "20261219-090501-ab12cd";
const CARRIER: &str = "20261220-050100-ab0011";

/// Change the builder's record of the build `id`.
async fn change(p: &Player, id: &str, edit: impl Fn(&mut Value)) {
    let h = p.connect("builder");
    let name = format!("doc.builder.build.{id}");
    let mut doc = h.doc_get(&name).await.unwrap().unwrap();
    edit(&mut doc.value);
    h.doc_update(&name, doc.value, doc.revision).await.unwrap();
}

async fn replace(p: &Player, id: &str) {
    let by = json!({"by":"20261219-120000-ffffff","override":"fresh-1"});
    change(p, id, |b| b["replaced"] = by.clone()).await;
}

/// A gate build that states the work of `built`.
async fn reusing(p: &Player, built: &Value) -> Value {
    let from = built["body"]["id"].clone();
    another(p, built, REUSING, |b| {
        b["reused"] = json!({"from":from,"host":"host-a","how":"pass"});
    })
    .await
}

/// A role's build of tests for the packed `tested`, with the builder's record of it.
async fn carrier(p: &Player, tested: &Value) -> Value {
    let mut built = fixture(p, "evt.builder.built.v2", "custom-final-review-x.json");
    built["env"]["about"]["repo"] = tested["body"]["repo"].clone();
    let b = &mut built["body"];
    b["id"] = CARRIER.into();
    b["for"] = tested["body"]["id"].clone();
    b["test"] = json!({"steps":["unit"],"times":1});
    for k in ["repo", "platform", "arch", "steps", "unit"] {
        b[k] = tested["body"][k].clone();
    }
    let name = format!("doc.builder.build.{CARRIER}");
    let doc = build_doc(p, &built);
    p.connect("builder").doc_create(&name, doc).await.unwrap();
    built
}

/// One end without a result, for `why`, and nothing that states one.
fn check_no_result(p: &Player, why: &str) {
    assert!(events(p, "evt.tester.verdict").is_empty(), "{why}");
    assert!(events(p, "note.test").is_empty(), "{why}");
    let mut runs = events(p, "evt.tester.run");
    runs.retain(|m| m.body["event"] == "ended");
    assert!(runs.is_empty(), "{why}");
    let ended = events(p, "evt.tester.not_run");
    assert_eq!(ended.len(), 1, "{why}");
    let reason = ended[0].body["reason"].as_str().unwrap();
    assert!(reason.contains(why), "{reason}");
}

#[tokio::test]
async fn a_build_that_reuses_work_out_of_force_or_of_another_unit_is_not_run() {
    type Change = fn(&mut Value);
    let changes: [(&str, Change); 3] = [
        ("build replaced", |b| {
            b["replaced"] = json!({"by":"20261219-120000-ffffff"});
        }),
        ("another unit or platform", |b| b["unit"] = "another".into()),
        ("build did not pass", |b| b["status"] = "fail".into()),
    ];
    for (why, edit) in changes {
        let e = Examples::new();
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (built, server) = pack(&p).await;
        let other = reusing(&p, &built).await;
        change(&p, built["body"]["id"].as_str().unwrap(), edit).await;
        let (w, mut service) = start(&p, &e, dir.path()).await;
        deliver_build(&mut p, &mut service, &other).await;
        w.drained().await;
        check_no_result(&p, why);
        assert!(events(&p, "req.builder.artifact").is_empty());
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
    }
}

/// The first read of the record is the last one before the run fetches the pack.
#[tokio::test]
async fn work_replaced_after_the_first_read_is_not_fetched() {
    for maker in [false, true] {
        let e = Examples::new();
        let manifest = UnitToml::load(&e.manifest()).unwrap();
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let (built, server) = pack(&p).await;
        let other = reusing(&p, &built).await;
        let target = if maker { &built } else { &other };
        let (w, mut service) = start(&p, &e, dir.path()).await;
        let read = hold_run(&p, target);
        deliver_build(&mut p, &mut service, &other).await;
        read.reached().await;
        replace(&p, target["body"]["id"].as_str().unwrap()).await;
        read.open();
        w.drained().await;
        check_no_result(&p, "build replaced");
        // The held read had the record as it was, so the run had started.
        assert_eq!(events(&p, "evt.tester.run").len(), 1);
        assert!(events(&p, "req.builder.artifact").is_empty());
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[tokio::test]
async fn work_replaced_while_its_tests_run_gives_no_verdict() {
    for maker in [false, true] {
        let e = Examples::new();
        let manifest = UnitToml::load(&e.manifest()).unwrap();
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let mut gate = Gate::new();
        let own = BTreeMap::from([(CHECK.to_owned(), gate.program.clone())]);
        let (built, server) = pack_with(&p, own).await;
        let other = reusing(&p, &built).await;
        let target = if maker { &built } else { &other };
        let h = p.connect("tester");
        let (w, mut service) = start(&p, &e, dir.path()).await;
        deliver_build(&mut p, &mut service, &other).await;
        let run = run_of(h.as_ref(), &other["body"]["id"]).await;
        let mut run = h.doc_watch(&run).await.unwrap();
        until(&mut run, runs_unit).await;
        replace(&p, target["body"]["id"].as_str().unwrap()).await;
        gate.open();
        w.drained().await;
        check_no_result(&p, "build replaced");
        let ended = until(&mut run, |r| r["published"] == true).await;
        assert_eq!(ended["status"], "not-run", "{ended}");
        // What the program did stays in the record.
        assert_eq!(ended["steps"][0]["status"], "pass");
        // The event again, as after a lost acknowledgement, changes nothing.
        deliver_build(&mut p, &mut service, &other).await;
        w.drained().await;
        check_no_result(&p, "build replaced");
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[tokio::test]
async fn a_replaced_build_under_test_gives_its_asker_no_result() {
    for running in [false, true] {
        let e = Examples::new();
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut gate = Gate::new();
        let own = BTreeMap::from([(format!("{CARRIER}:{CHECK}"), gate.program.clone())]);
        let (tested, server) = pack_with(&p, own).await;
        let built = carrier(&p, &tested).await;
        let under_test = tested["body"]["id"].as_str().unwrap();
        let h = p.connect("tester");
        let (w, mut service) = start(&p, &e, dir.path()).await;
        if !running {
            replace(&p, under_test).await;
        }
        deliver(&mut p, &mut service, "evt.builder.built.v2", &built).await;
        if running {
            let run = run_of(h.as_ref(), &built["body"]["id"]).await;
            let mut run = h.doc_watch(&run).await.unwrap();
            until(&mut run, runs_unit).await;
            replace(&p, under_test).await;
            gate.open();
        }
        w.drained().await;
        check_no_result(&p, "build replaced");
        if !running {
            assert!(events(&p, "req.builder.artifact").is_empty());
        }
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
    }
}

/// The pass is saved, and the hub goes away before anybody is told.
#[tokio::test]
async fn a_saved_pass_of_replaced_work_is_taken_back_before_it_is_sent() {
    let name = format!("doc.tester.run.{GATE_RUN}");
    for restart in [false, true] {
        let e = Examples::new();
        let manifest = UnitToml::load(&e.manifest()).unwrap();
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let (built, server) = pack(&p).await;
        let h = p.connect("tester");
        let (mut w, mut service) = start(&p, &e, dir.path()).await;
        // The start is sent. Both sends of the end in the job fail.
        p.hub.cut("evt.tester.run", 1);
        p.hub.cut("evt.tester.run", 0);
        deliver_build(&mut p, &mut service, &built).await;
        w.drained().await;
        let saved = h.doc_get(&name).await.unwrap().unwrap().value;
        assert_eq!(saved["status"], "pass", "{saved}");
        assert_ne!(saved["published"], true);
        replace(&p, built["body"]["id"].as_str().unwrap()).await;
        if restart {
            service.stop().await.unwrap();
            w.shutdown().await;
            (w, service) = start(&p, &e, dir.path()).await;
        } else {
            p.clock.advance(chrono::Duration::seconds(1));
        }
        let mut run = h.doc_watch(&name).await.unwrap();
        let ended = until(&mut run, |r| r["published"] == true).await;
        assert_eq!(ended["status"], "not-run", "{ended}");
        check_no_result(&p, "build replaced");
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}
