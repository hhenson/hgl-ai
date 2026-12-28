//! The kit closes the delivery hub as soon as unskip returns.
use super::*;

const BUILT: &str = "doc.tester.run.20261219-101502-3cb902";
const NIGHTLY: &str = "doc.tester.run.20261218-170001-12e8ca";
const PLAN: &str = "doc.tester.nightly.";
const OVERRIDE: &str = "override.tester.v2";

/// The document that the delivery of `event` writes: a night's plan, or the run.
fn saved(event: &Value, run: &str) -> String {
    match run {
        NIGHTLY => format!("{PLAN}{}", event["env"]["id"].as_str().unwrap()),
        _ => run.into(),
    }
}

async fn nightly(p: &Player, built: &Value) -> Value {
    let builder = p.connect("builder");
    let name = format!(
        "doc.builder.build.{}",
        built["body"]["id"].as_str().unwrap()
    );
    let mut d = builder.doc_get(&name).await.unwrap().unwrap();
    d.value["purpose"] = "artifact".into();
    d.value["base_sha"] = d.value["head"].clone();
    builder
        .doc_update(&name, d.value, d.revision)
        .await
        .unwrap();
    let mut tick = fixture(p, "evt.scheduler.tick.v1", "slot.json");
    tick["body"]["schedule"] = "nightly".into();
    tick
}

async fn newer_artifact(p: &Player, build: &Value) {
    let builder = p.connect("builder");
    let name = format!("doc.builder.build.{}", build.as_str().unwrap());
    let mut newer = builder.doc_get(&name).await.unwrap().unwrap().value;
    let id = "20261219-110000-abcdef";
    newer["id"] = id.into();
    newer["started_at"] = "20261219T110000Z".into();
    newer["ended_at"] = "20261219T110010Z".into();
    builder
        .doc_create(&format!("doc.builder.build.{id}"), newer)
        .await
        .unwrap();
}

async fn skip(p: &mut Player, service: &mut Running, event: &Value, key: &str) -> Value {
    p.hub.cut(key, 0);
    let kind = event["env"]["kind"].as_str().unwrap();
    p.give_raw(&format!("{kind}.v1"), event).unwrap();
    let stuck = service.wait(|s| s.stuck.is_some()).await;
    let id = &event["env"]["id"];
    assert_eq!(stuck.stuck.unwrap().0, id.as_str().unwrap());
    let mut unskip = fixture(p, OVERRIDE, "unskip.json");
    unskip["body"]["item"]["id"] = id.clone();
    let mut skip = unskip.clone();
    skip["env"]["id"] = "skip-event".into();
    skip["body"]["way"] = "skip".into();
    assert_eq!(ask(p, service, OVERRIDE, &skip).await, Reply::done());
    assert!(p.connect("tester").doc_get(key).await.unwrap().is_none());
    unskip
}

fn assert_one_pass(p: &Player, key: &str, suite: &str) {
    let runs = events(p, "evt.tester.run");
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].body["event"], "started");
    assert_eq!(runs[1].body["event"], "ended");
    let results = events(p, "evt.tester.verdict");
    assert_eq!(results.len(), 1);
    let pass = &results[0].body;
    assert_eq!(pass["id"], key.strip_prefix("doc.tester.run.").unwrap());
    assert_eq!(pass["status"], "pass");
    assert_eq!(pass["steps"][0]["name"], suite);
    // The pack's two files, after the recipe alone where a night was planned.
    let reads = if suite == "night" { 3 } else { 2 };
    assert_eq!(events(p, "req.builder.artifact").len(), reads);
    assert!(events(p, "evt.tester.not_run").is_empty());
}

#[tokio::test]
async fn unskip_hands_built_and_nightly_runs_to_worker_through_publication_retry() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    for (key, suite) in [(BUILT, "unit"), (NIGHTLY, "night")] {
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let h = p.connect("tester");
        let (built, server) = pack(&p).await;
        let event = if key == NIGHTLY {
            nightly(&p, &built).await
        } else {
            built
        };
        let cut = cut::Cut::new(h.clone());
        let (w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
        let saved = saved(&event, key);
        let unskip = skip(&mut p, &mut service, &event, &saved).await;
        // Hold the worker's claim past fence closure. With a lost create
        // reply the handler itself reads back the plan before returning.
        if key == NIGHTLY {
            drop(cut.hold_create_reply(&saved));
        }
        let claim = p.hub.gate(&format!("get:{key}"));
        assert_eq!(
            ask(&mut p, &mut service, OVERRIDE, &unskip).await,
            Reply::done()
        );
        claim.reached().await;
        let queued = h.doc_get(key).await.unwrap().unwrap().value;
        assert_eq!(queued["status"], "queued");
        assert_eq!(queued["asked"]["event"]["id"], event["env"]["id"]);
        p.hub.cut("evt.tester.verdict", 0);
        p.hub.cut("evt.tester.verdict", 0);
        claim.open();
        w.drained().await;
        let run = h.doc_get(key).await.unwrap().unwrap().value;
        assert_eq!(run["status"], "pass", "{run}");
        assert_eq!(run["sent_end"], true);
        assert!(events(&p, "evt.tester.verdict").is_empty());
        let writes = h.doc_watch(key).await.unwrap();
        p.clock.advance(chrono::Duration::seconds(1));
        let published = writes
            .filter(|d| std::future::ready(d.as_ref().unwrap().value["published"] == true))
            .next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(published.value["sent_verdict"], true);
        assert_eq!(
            ask(&mut p, &mut service, OVERRIDE, &unskip).await,
            Reply::done().repeated()
        );
        assert_one_pass(&p, key, suite);
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[tokio::test]
async fn lost_create_ack_retries_readback_and_only_dispatches_the_same_ask() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    for mismatch in [false, true] {
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let h = p.connect("tester");
        let cut = cut::Cut::new(h.clone());
        let (built, server) = pack(&p).await;
        let (w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
        let unskip = skip(&mut p, &mut service, &built, BUILT).await;
        drop(cut.hold_create_reply(BUILT));
        cut.fail_next_read(BUILT);
        let before = p.hub.replies().len();
        let place = p.give_raw(OVERRIDE, &unskip).unwrap();
        cut.read_failed.notified().await;
        assert!(!service.status().settled.contains(&place));
        let mut queued = h.doc_get(BUILT).await.unwrap().unwrap();
        assert_eq!(queued.value["status"], "queued");
        if mismatch {
            queued.value["asked"]["event"]["id"] = "another-event".into();
            h.doc_update(BUILT, queued.value, queued.revision)
                .await
                .unwrap();
        }
        p.clock.advance(chrono::Duration::seconds(1));
        let reply = answer(&p, &mut service, &unskip, before, place).await;
        assert_eq!(
            ask(&mut p, &mut service, OVERRIDE, &unskip).await,
            reply.clone().repeated()
        );
        w.drained().await;
        if mismatch {
            assert_eq!(reply.state, State::Refused);
            assert!(reply.reason.unwrap().contains("run id is already taken"));
            assert!(events(&p, "evt.tester.run").is_empty());
            assert!(events(&p, "req.builder.artifact").is_empty());
        } else {
            assert_eq!(reply, Reply::done());
            assert_one_pass(&p, BUILT, "unit");
        }
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[tokio::test]
async fn nightly_confirms_the_saved_plan_before_queuing_any_run() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let cut = cut::Cut::new(h.clone());
    let (built, server) = pack(&p).await;
    let tick = nightly(&p, &built).await;
    let (w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
    let plan = format!("doc.tester.nightly.{}", tick["env"]["id"].as_str().unwrap());
    drop(cut.hold_create_reply(&plan));
    cut.fail_read_after(&plan, 1);
    let place = p.give_raw("evt.scheduler.tick.v1", &tick).unwrap();
    // The delivery ends at once, so that requests are taken meanwhile.
    service.wait(|s| s.stuck.is_some()).await;
    assert!(h.doc_keys("doc.tester.run.").await.unwrap().is_empty());
    newer_artifact(&p, &built["body"]["id"]).await;
    p.clock.advance(chrono::Duration::minutes(1));
    let status = service
        .wait(|s| s.handled.iter().any(|(at, _, _)| at == &place))
        .await;
    assert_eq!(status.handled.last().unwrap().2, Handled::Done);
    w.drained().await;
    assert_one_pass(&p, NIGHTLY, "night");
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn interrupted_unskip_resumes_the_queued_run_once_with_or_without_worker_restart() {
    interrupted(BUILT, "unit").await;
}

#[tokio::test]
async fn interrupted_nightly_keeps_the_original_artifact_with_or_without_worker_restart() {
    interrupted(NIGHTLY, "night").await;
}

async fn interrupted(key: &str, suite: &str) {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    for restart in [false, true] {
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let h = p.connect("tester");
        let (built, server) = pack(&p).await;
        let mut w = worker(dir.path());
        w.start(h.clone()).await.unwrap();
        // Only the delivery sees the cut. The worker cannot create the run.
        let cut = cut::Cut::new(h.clone());
        let mut service = serve(cut.clone(), &e, &w).await;
        let event = if key == NIGHTLY {
            nightly(&p, &built).await
        } else {
            built
        };
        let saved = saved(&event, key);
        let unskip = skip(&mut p, &mut service, &event, &saved).await;
        let held = cut.hold_create_reply(&saved);
        let mut writes = h.doc_watch(&saved).await.unwrap();
        let before = p.hub.replies().len();
        let place = p.give_raw(OVERRIDE, &unskip).unwrap();
        let mut queued = writes.next().await.unwrap().unwrap().value;
        if key == NIGHTLY {
            assert_eq!(queued["state"], "choosing");
            queued = queued["runs"][0].take();
        }
        assert_eq!(queued["status"], "queued");
        assert!(service.stop_unless(std::future::ready(())).await.is_none());
        assert!(held.is_closed());
        assert!(events(&p, "evt.tester.run").is_empty());
        if key == NIGHTLY {
            newer_artifact(&p, &queued["build"]).await;
        }

        // Let the abandoned attempt's lease and the kit's retry interval expire.
        p.clock.advance(chrono::Duration::minutes(2));
        if restart {
            w.shutdown().await;
            w = worker(dir.path());
            w.start(h.clone()).await.unwrap();
            w.finish_discovery().await;
            w.drained().await;
            assert_one_pass(&p, key, suite);
        }
        // On redelivery create conflicts with the durable run. A failed
        // read must not turn the override into a permanent refusal.
        if key == BUILT {
            cut.fail_next_read(key);
        }
        let mut service = serve(cut.clone(), &e, &w).await;
        if key == BUILT {
            cut.read_failed.notified().await;
            assert!(!service.status().settled.contains(&place));
            p.clock.advance(chrono::Duration::seconds(1));
        }
        let reply = answer(&p, &mut service, &unskip, before, place).await;
        assert_eq!(reply.state, State::Done, "{reply:?}");
        w.drained().await;
        let settled = h.doc_get(key).await.unwrap().unwrap().value;
        assert_eq!(settled["asked"], queued["asked"]);
        assert_eq!(settled["published"], true);
        assert_one_pass(&p, key, suite);
        assert_eq!(
            events(&p, "evt.tester.verdict")[0].body["build"],
            queued["build"]
        );
        assert_eq!(h.doc_keys("doc.tester.run.").await.unwrap(), [key]);
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}
