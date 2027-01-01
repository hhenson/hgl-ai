//! Replaced work gives no verdict, wherever the run stands when it is replaced (hgl-ai#2694).
use super::stated::{CHECK, GATE_RUN, Gate, another, run_of, runs_unit, start_gated, until};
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
    carrier_of(p, tested, &["unit"]).await
}

/// The same for the tests `steps`.
async fn carrier_of(p: &Player, tested: &Value, steps: &[&str]) -> Value {
    let mut built = fixture(p, "evt.builder.built.v2", "custom-final-review-x.json");
    built["env"]["about"]["repo"] = tested["body"]["repo"].clone();
    let b = &mut built["body"];
    b["id"] = CARRIER.into();
    b["for"] = tested["body"]["id"].clone();
    b["test"] = json!({"steps":steps,"times":1});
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
        let (w, mut service) = start_gated(&p, &e, dir.path(), &[&gate]).await;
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
        let (w, mut service) = start_gated(&p, &e, dir.path(), &[&gate]).await;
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

/// hgl-ai#7431: the coordinator reads the cause, and the author the reason in full. The
/// recipe tells what is wrong, so nothing else is fetched, of the build under test neither.
#[tokio::test]
async fn a_wrong_test_name_ends_the_run_as_an_invalid_request_that_names_it() {
    // The record has room for the first two reasons, and the log has the third.
    for (count, steps, fits) in [(200, 1, true), (761, 16_000, true), (4_000, 16_000, false)] {
        let names: Vec<_> = (0..count).map(|n| format!("{n:x>40}")).collect();
        let known: Vec<_> = (0..steps).map(|n| format!("{n:0>40}")).collect();
        let rows: Vec<_> = known
            .iter()
            .map(|n| format!("{{name='{n}',run='x'}}"))
            .collect();
        let recipe = format!("repo='demo'\nunit='builder'\nstep=[{}]\n", rows.join(","));
        let own = format!("{CARRIER}:artifacts/pack/tests.toml");
        let mut asked = vec![known[0].as_str()];
        asked.extend(names.iter().map(String::as_str));
        let e = Examples::new();
        let manifest = UnitToml::load(&e.manifest()).unwrap();
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (tested, server) = pack_with(&p, BTreeMap::from([(own, recipe.into_bytes())])).await;
        let built = carrier_of(&p, &tested, &asked).await;
        let (w, mut service) = start(&p, &e, dir.path()).await;
        deliver(&mut p, &mut service, "evt.builder.built.v2", &built).await;
        w.drained().await;
        check_no_result(&p, "asking again with the same names cannot succeed");
        let ended = events(&p, "evt.tester.not_run");
        assert_eq!(ended[0].body["not_run_cause"], "invalid-request");
        let want = format!(
            "asking again with the same names cannot succeed: no step {}; steps on {} {}: {}",
            names.join(", "),
            std::env::consts::OS,
            std::env::consts::ARCH,
            known.join(", ")
        );
        let reason = ended[0].body["reason"].as_str().unwrap();
        if fits {
            assert!(reason == want, "{count} of {steps}");
        } else {
            let id = ended[0].body["id"].as_str().unwrap();
            let (h, name) = (p.connect("tester"), format!("doc.tester.run.{id}"));
            let record = h.doc_get(&name).await.unwrap().unwrap().value;
            let (told, whole) = reason.split_once("…; the whole reason has ").unwrap();
            assert!(want.starts_with(told), "{count} of {steps}");
            let (bytes, command) = whole.split_once(" bytes, read 65536 at a time: ").unwrap();
            assert_eq!(
                command,
                format!("`hgl-ai test log {id} --bytes 0-65536`, then 65536-131072 and so on")
            );
            let bytes: usize = bytes.parse().unwrap();
            let mut log = Vec::new();
            while log.len() < bytes {
                let range = format!("{}-{}", log.len(), log.len() + 65536);
                let part = w.lane.log(&record, &json!({"bytes":range})).unwrap();
                assert!(!part.is_empty());
                log.extend(part);
            }
            let lines: Vec<_> = want.split("; ").flat_map(|s| s.split(": ")).collect();
            let lines: Vec<_> = lines.iter().flat_map(|s| s.split(", ")).collect();
            let log = String::from_utf8(log).unwrap();
            let got = log.lines().map(|line| line.trim_end_matches(':'));
            assert!(got.eq(lines), "{count} of {steps}");
        }
        let fetched = events(&p, "req.builder.artifact");
        assert!(!fetched.is_empty());
        for fetched in fetched {
            assert_eq!(fetched.body["id"], CARRIER);
            assert_eq!(fetched.body["step"], "artifacts/pack/tests.toml");
        }
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

/// Builds A and B state the work of one maker, and A alone is replaced.
#[tokio::test]
async fn a_result_of_a_replaced_build_answers_for_no_other_build_of_the_same_work() {
    const LATER: &str = "20261219-090502-ab12cd";
    for late in [false, true] {
        let e = Examples::new();
        let manifest = UnitToml::load(&e.manifest()).unwrap();
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let (built, server) = pack(&p).await;
        let first = reusing(&p, &built).await;
        let later = another(&p, &first, LATER, |_| {}).await;
        let (w, mut service) = start(&p, &e, dir.path()).await;
        deliver_build(&mut p, &mut service, &first).await;
        w.drained().await;
        assert_eq!(events(&p, "evt.tester.verdict").len(), 1);
        if late {
            // B looks at A as it takes over the result, and A is replaced after that.
            let read = p.hub.gate(&format!("get:doc.builder.build.{REUSING}"));
            deliver_build(&mut p, &mut service, &later).await;
            read.reached().await;
            replace(&p, REUSING).await;
            read.open();
        } else {
            replace(&p, REUSING).await;
            deliver_build(&mut p, &mut service, &later).await;
        }
        w.drained().await;
        let verdicts = events(&p, "evt.tester.verdict");
        let ended = events(&p, "evt.tester.not_run");
        if late {
            assert_eq!((verdicts.len(), ended.len()), (1, 1));
            let reason = ended[0].body["reason"].as_str().unwrap();
            assert!(reason.contains("build replaced"), "{reason}");
        } else {
            // B is in force, so it is tested itself.
            assert_eq!(verdicts.len(), 2, "{ended:?}");
            assert_eq!(verdicts[1].body["build"], LATER);
            assert_eq!(verdicts[1].body["status"], "pass");
            assert!(verdicts[1].body["reused"].is_null());
        }
        let reads = if late { 2 } else { 4 };
        assert_eq!(events(&p, "req.builder.artifact").len(), reads);
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[tokio::test]
async fn an_artifact_of_another_version_than_its_event_or_its_maker_is_not_run() {
    let other = "d".repeat(40);
    for (target, why) in [
        (REUSING, "another version than its event"),
        ("20261219-090500-ab12cd", "the work of another version"),
    ] {
        let e = Examples::new();
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (built, server) = pack(&p).await;
        let from = built["body"]["id"].clone();
        let artifact = another(&p, &built, REUSING, |b| {
            b["purpose"] = "artifact".into();
            b["base_sha"] = b["head"].clone();
            b["version"] = b["head"].clone();
            b["reused"] = json!({"from":from,"host":"host-a","how":"pass"});
        })
        .await;
        change(&p, target, |b| b["version"] = other.clone().into()).await;
        let (w, mut service) = start(&p, &e, dir.path()).await;
        deliver_build(&mut p, &mut service, &artifact).await;
        w.drained().await;
        check_no_result(&p, why);
        assert!(events(&p, "req.builder.artifact").is_empty());
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
    }
}

/// The pass is saved, and the hub goes away before all is told. What is lost is the end,
/// the verdict, or the verdict with the note that the end was told.
#[tokio::test]
async fn a_saved_pass_of_replaced_work_ends_once_and_gives_no_verdict() {
    let name = format!("doc.tester.run.{GATE_RUN}");
    for (lost, restart) in [
        ("end", false),
        ("end", true),
        ("verdict", false),
        ("verdict", true),
        ("mark", false),
        ("mark", true),
    ] {
        let e = Examples::new();
        let manifest = UnitToml::load(&e.manifest()).unwrap();
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let (built, server) = pack(&p).await;
        let h = p.connect("tester");
        let (mut w, mut service) = start(&p, &e, dir.path()).await;
        // Both tries of the job fail. The first event of the run is its start.
        let (kind, sent) = match lost {
            "end" => ("evt.tester.run", 1),
            _ => ("evt.tester.verdict", 0),
        };
        p.hub.cut(kind, sent);
        p.hub.cut(kind, 0);
        deliver_build(&mut p, &mut service, &built).await;
        w.drained().await;
        let mut saved = h.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(saved.value["status"], "pass", "{}", saved.value);
        assert_eq!(saved.value["sent_end"] == true, lost != "end");
        if lost == "mark" {
            saved.value.as_object_mut().unwrap().remove("sent_end");
            h.doc_update(&name, saved.value, saved.revision)
                .await
                .unwrap();
        }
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
        assert_eq!(ended["status"], "pass", "{ended}");
        let reason = ended["reason"].as_str().unwrap();
        assert!(reason.starts_with("withheld: build replaced"), "{reason}");
        assert!(events(&p, "evt.tester.verdict").is_empty(), "{lost}");
        assert!(events(&p, "evt.tester.not_run").is_empty(), "{lost}");
        let mut ends = events(&p, "evt.tester.run");
        ends.retain(|m| m.body["event"] == "ended");
        assert_eq!(ends.len(), 1, "{lost}");
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

/// The tester stopped after the verdict of a Ready, with the note to its worker owed.
#[tokio::test]
async fn a_note_still_owed_for_replaced_work_is_withheld_after_a_restart() {
    for replaced in [false, true] {
        let e = Examples::new();
        let p = Player::new(&e.roots()).unwrap();
        let h = p.connect("tester");
        let mut run = fixture(&p, "doc.tester.run.v2", "ready-worker.json");
        run["host"] = "test-a".into();
        for flag in ["sent_start", "sent_end", "sent_verdict"] {
            run[flag] = true.into();
        }
        let mut build = fixture(&p, "doc.builder.build.v2", "gate-pass-replaced.json");
        build["id"] = run["build"].clone();
        if !replaced {
            build.as_object_mut().unwrap().remove("replaced");
        }
        let name = format!("doc.builder.build.{}", run["build"].as_str().unwrap());
        p.connect("builder").doc_create(&name, build).await.unwrap();
        let name = format!("doc.tester.run.{}", run["id"].as_str().unwrap());
        h.doc_create(&name, run).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let w = worker(dir.path());
        w.start(h.clone()).await.unwrap();
        w.shutdown().await;
        assert_eq!(events(&p, "note.test").len(), usize::from(!replaced));
        assert!(events(&p, "evt.tester.not_run").is_empty());
        let run = h.doc_get(&name).await.unwrap().unwrap().value;
        assert_eq!(run["published"], true, "{run}");
        assert_eq!(run["status"], "pass", "{run}");
    }
}

/// Replace the verdict of the run `GATE_RUN` by a new run.
async fn fresh(p: &mut Player, service: &mut Running) {
    let mut ov = fixture(p, "override.tester.v2", "fresh.json");
    ov["body"]["item"]["id"] = GATE_RUN.into();
    let reply = ask(p, service, "override.tester.v2", &ov).await;
    assert_eq!(reply, fresh_done(&reply));
}

/// The run `GATE_RUN` passed, and the one that replaced it gave the only verdict.
async fn check_only_successor(p: &Player) {
    let h = p.connect("tester");
    let name = format!("doc.tester.run.{GATE_RUN}");
    let mut old = h.doc_watch(&name).await.unwrap();
    let old = until(&mut old, |r| r["published"] == true).await;
    assert_eq!(old["status"], "pass", "{old}");
    let reason = old["reason"].as_str().unwrap();
    assert!(reason.starts_with("withheld: the test run is"), "{reason}");
    let verdicts = events(p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 1, "{verdicts:?}");
    assert_eq!(verdicts[0].body["id"], old["replaced"]["by"]);
    assert_eq!(verdicts[0].body["replaces"], GATE_RUN);
    assert_eq!(verdicts[0].body["status"], "pass");
    assert!(events(p, "evt.tester.not_run").is_empty());
}

/// Its verdict is still owed when `fresh` replaces it.
#[tokio::test]
async fn a_saved_pass_that_fresh_replaces_leaves_the_verdict_to_its_successor() {
    for restart in [false, true] {
        let e = Examples::new();
        let manifest = UnitToml::load(&e.manifest()).unwrap();
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let (built, server) = pack(&p).await;
        let (mut w, mut service) = start(&p, &e, dir.path()).await;
        // Both tries of the job fail.
        p.hub.cut("evt.tester.verdict", 0);
        p.hub.cut("evt.tester.verdict", 0);
        deliver_build(&mut p, &mut service, &built).await;
        w.drained().await;
        assert!(events(&p, "evt.tester.verdict").is_empty());
        fresh(&mut p, &mut service).await;
        w.drained().await;
        if restart {
            service.stop().await.unwrap();
            w.shutdown().await;
            (w, service) = start(&p, &e, dir.path()).await;
        } else {
            p.clock.advance(chrono::Duration::seconds(1));
        }
        check_only_successor(&p).await;
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

/// `fresh` comes after the record was read to be told, and before the verdict.
#[tokio::test]
async fn a_pass_that_fresh_replaces_as_it_is_told_gives_no_verdict() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let mut gate = Gate::new();
    let own = BTreeMap::from([(CHECK.to_owned(), gate.program.clone())]);
    let (built, server) = pack_with(&p, own).await;
    let (w, mut service) = start_gated(&p, &e, dir.path(), &[&gate]).await;
    deliver_build(&mut p, &mut service, &built).await;
    gate.reached(w.drained()).await;
    // The build is read again between the saved pass and its verdict.
    let read = hold_read_after(&p, &built, |r| r["id"] == GATE_RUN && r["status"] == "pass");
    gate.open();
    let read = read.await;
    fresh(&mut p, &mut service).await;
    read.open();
    gate.open();
    w.drained().await;
    check_only_successor(&p).await;
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
}

/// Artifacts of two versions state the work of one gate build, which has no version.
#[tokio::test]
async fn a_result_answers_for_no_other_version_of_the_same_work() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let h = p.connect("tester");
    let (mut w, mut service) = start(&p, &e, dir.path()).await;
    let from = built["body"]["id"].clone();
    let (one, two) = ("c".repeat(40), "d".repeat(40));
    // The last of these finds a result that an older tester saved, without its version.
    for (n, version, old, reused, reads) in [
        (1, &one, false, false, 2),
        (2, &two, false, false, 4),
        (3, &two, false, true, 4),
        (4, &two, true, false, 6),
    ] {
        if old {
            let leader = events(&p, "evt.tester.verdict")[1].body["id"].clone();
            let name = format!("doc.tester.run.{}", leader.as_str().unwrap());
            let mut doc = h.doc_get(&name).await.unwrap().unwrap();
            let version = doc.value.as_object_mut().unwrap().remove("version");
            assert_eq!(version, Some(json!(two)));
            h.doc_update(&name, doc.value, doc.revision).await.unwrap();
        }
        let id = format!("20261219-09050{n}-ab12cd");
        let artifact = another(&p, &built, &id, |b| {
            b["purpose"] = "artifact".into();
            b["base_sha"] = b["head"].clone();
            b["version"] = version.clone().into();
            b["reused"] = json!({"from":from,"host":"host-a","how":"pass"});
        })
        .await;
        deliver_build(&mut p, &mut service, &artifact).await;
        w.drained().await;
        let verdicts = events(&p, "evt.tester.verdict");
        assert_eq!(verdicts.len(), n, "{id}");
        let verdict = &verdicts[n - 1].body;
        assert_eq!(verdict["build"], id);
        assert_eq!(verdict["status"], "pass");
        assert_eq!(!verdict["reused"].is_null(), reused, "{verdict}");
        assert_eq!(events(&p, "req.builder.artifact").len(), reads, "{id}");
    }
    // An older tester left a run of the first version queued, without that version.
    service.stop().await.unwrap();
    w.shutdown().await;
    let verdicts = events(&p, "evt.tester.verdict");
    let first = format!(
        "doc.tester.run.{}",
        verdicts[0].body["id"].as_str().unwrap()
    );
    let first = h.doc_get(&first).await.unwrap().unwrap().value;
    let id = "20261219-110000-00000b";
    let mut queued = crate::plan::repeat(h.as_ref(), "test-a", id, &first);
    let version = queued.as_object_mut().unwrap().remove("version");
    assert_eq!(version, Some(json!(one)));
    let name = format!("doc.tester.run.{id}");
    h.doc_create(&name, queued).await.unwrap();
    (w, service) = start(&p, &e, dir.path()).await;
    w.drained().await;
    let verdicts = events(&p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 5);
    let verdict = &verdicts[4].body;
    assert_eq!(verdict["id"], id);
    assert_eq!(verdict["status"], "pass");
    assert!(verdict["reused"].is_null(), "{verdict}");
    assert_eq!(events(&p, "req.builder.artifact").len(), 8);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
}
