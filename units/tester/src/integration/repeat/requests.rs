//! Request recovery through the kit's reply and settlement boundary.
use super::*;
use chrono::Duration;

const RUN: &str = "req.tester.run.v1";
const LOG: &str = "req.tester.log.v1";
const AGAIN: &str = "req.tester.again.v1";

enum RunWatch {
    Visible,
    VisibleDenied,
    Skipped,
    DeniedDuringSetup,
    HeldSetup,
}

#[tokio::test]
async fn held_recovery_create_allows_other_recovery_intake_and_log() {
    held_recovery(RunWatch::Visible).await;
}

#[tokio::test]
async fn renewal_rechecks_create_skipped_during_watch_setup() {
    held_recovery(RunWatch::Skipped).await;
}

#[tokio::test]
async fn renewal_reads_visible_run_without_a_pull_consumer() {
    held_recovery(RunWatch::VisibleDenied).await;
}

#[tokio::test]
async fn renewal_reads_run_committed_while_watch_is_denied() {
    held_recovery(RunWatch::DeniedDuringSetup).await;
}

#[tokio::test]
async fn renewal_reads_a_commit_while_watch_setup_is_still_pending() {
    held_recovery(RunWatch::HeldSetup).await;
}

async fn held_recovery(watch: RunWatch) {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let cut = cut::Cut::new(h.clone());
    let (built, server) = pack(&p).await;
    let first = "20261218-181501-123456";
    let later = "20261218-181502-123456";
    let fresh = "20261218-181503-123456";
    let request = |name: &str, id: &str| {
        let mut req = custom(&p, &built);
        req["env"]["id"] = name.into();
        req["body"]["id"] = id.into();
        req
    };
    let original = request("first", first);
    let next = request("later", later);
    let new = request("new", fresh);
    for req in [&original, &next] {
        let run = crate::plan::request(h.as_ref(), &lane(dir.path()), &message(req))
            .await
            .unwrap();
        let name = format!("doc.tester.request.{}", req["env"]["id"].as_str().unwrap());
        h.doc_create(&name, json!({"id":run["id"],"submission":run}))
            .await
            .unwrap();
    }
    let key = format!("doc.tester.run.{first}");
    let mut created = h.doc_watch(&key).await.unwrap();
    let later_read = p.hub.gate("get:doc.tester.request.later");
    let held = cut.hold_create_reply(&key);
    let setup = matches!(watch, RunWatch::HeldSetup).then(|| cut.hold_watch_setup());
    let watch_gap =
        setup.is_some() || matches!(watch, RunWatch::Skipped | RunWatch::DeniedDuringSetup);
    if matches!(watch, RunWatch::VisibleDenied | RunWatch::DeniedDuringSetup) {
        cut.deny_watches(&key);
    }
    if watch_gap {
        cut.commit_during_watch(&key);
    }
    let (w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
    if watch_gap {
        cut.creating.notified().await;
    } else {
        assert_eq!(
            created.next().await.unwrap().unwrap().value["status"],
            "queued"
        );
    }
    later_read.reached().await;
    // Fail at the lock boundary instead of waiting forever on a regression.
    w.assert_intake_free();
    later_read.open();
    // The kit awaits each handler inline. Put the renewal first so the
    // later request cannot get through until the renewal has answered.
    let mut renewal = original.clone();
    renewal["env"]["reply"] = "_INBOX.bridge.renewed".into();
    let mut short = new.clone();
    let deadline = message(&new).env.until.unwrap() - Duration::seconds(1);
    if setup.is_some() {
        p.clock.set(deadline - Duration::seconds(2));
    }
    short["env"]["until"] = hgl_ai_kit::clock::utc_stamp(deadline).into();
    let before = p.hub.replies().len();
    let same = p.give_raw(RUN, &renewal).unwrap();
    let other = p.give_raw(RUN, &short).unwrap();
    if setup.is_some() {
        // The queued row is visible but neither setup nor the create has
        // answered. Give the renewal one retry before the next ask expires.
        cut.setup_pending.notified().await;
        p.clock.advance(Duration::seconds(1));
    }
    let repeated = answer(&p, &mut service, &renewal, before, same).await;
    assert_eq!(repeated.state, State::Accepted, "{repeated:?}");
    assert!(repeated.repeated);
    assert_eq!(repeated.value, Some(json!({"id":first})));
    let accepted = answer(&p, &mut service, &short, before, other).await;
    assert_eq!(accepted.state, State::Accepted);
    assert_eq!(accepted.value, Some(json!({"id":fresh})));
    check_log(&mut p, &mut service, h.as_ref()).await;
    if let Some(setup) = setup {
        assert!(setup.is_closed(), "renewal left watch setup running");
    }
    let writes = h
        .doc_watch(&format!("doc.tester.run.{later}"))
        .await
        .unwrap();
    let published = writes
        .filter(|d| std::future::ready(d.as_ref().unwrap().value["published"] == true))
        .next()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(published.value["status"], "pass");
    w.drained().await;
    assert_eq!(events(&p, "note.test").len(), 2);
    assert_eq!(
        h.doc_get(&key).await.unwrap().unwrap().value["status"],
        "queued"
    );

    // A different ask must also resolve against the visible row without
    // waiting for the acknowledgement or dispatching the recovery's run.
    let mut collision = original.clone();
    collision["env"]["id"] = "different".into();
    collision["body"]["times"] = 2.into();
    assert_eq!(
        ask(&mut p, &mut service, RUN, &collision).await,
        Reply::refused("run id is already taken")
    );
    assert!(h.clock().now() < deadline);
    if matches!(watch, RunWatch::VisibleDenied) {
        use futures::FutureExt;
        assert!(
            cut.watch_denied.notified().now_or_never().is_none(),
            "tried to watch a visible run"
        );
    }
    p.clock.set(deadline);
    held.send(()).unwrap();
    w.finish_discovery().await;
    w.drained().await;
    for req in [&original, &next, &new] {
        let reply = ask(&mut p, &mut service, RUN, req).await;
        assert!(reply.repeated);
        assert_eq!(reply.value, Some(json!({"id":req["body"]["id"]})));
    }
    service.stop().await.unwrap();
    w.shutdown().await;
    let events = events(&p, "evt.tester.run");
    assert_eq!(events.len(), 6);
    for id in [first, later, fresh] {
        assert_eq!(
            events
                .iter()
                .filter(|m| m.body["run"] == id && m.body["event"] == "started")
                .count(),
            1
        );
    }
    server.abort();
}

async fn check_log(p: &mut Player, service: &mut Running, h: &dyn Hub) {
    let log = fixture(p, LOG, "step.json");
    let id = log["body"]["id"].as_str().unwrap();
    h.doc_create(
        &format!("doc.tester.run.{id}"),
        json!({"id":id,"host":"test-a","gone":true}),
    )
    .await
    .unwrap();
    assert_eq!(
        ask(p, service, LOG, &log).await,
        Reply::value(json!({"gone":"with-task","task":null}))
    );
}

#[tokio::test]
async fn held_historical_binding_allows_kit_replies_and_later_recovery() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, server) = pack(&p).await;
    let mut req = custom(&p, &built);
    let first = "20261218-181501-123456";
    let later = "20261218-181502-123456";
    for (name, id) in [("first", first), ("later", later)] {
        req["env"]["id"] = name.into();
        req["body"]["id"] = id.into();
        let mut run = crate::plan::request(h.as_ref(), &lane(dir.path()), &message(&req))
            .await
            .unwrap();
        h.doc_create(
            &format!("doc.tester.request.{name}"),
            json!({"id":id,"submission":run}),
        )
        .await
        .unwrap();
        if id == first {
            run["status"] = "pass".into();
            run["published"] = true.into();
            h.doc_create(&format!("doc.tester.run.{id}"), run)
                .await
                .unwrap();
        }
    }
    let held = p.hub.gate("get:doc.tester.request.first");
    let writes = h
        .doc_watch(&format!("doc.tester.run.{later}"))
        .await
        .unwrap();
    let w = worker(dir.path());
    tokio::select! {
        biased;
        result = w.start(h.clone()) => result.unwrap(),
        _ = held.reached() => panic!("startup waited on the first binding"),
    }
    held.reached().await;
    let mut service = serve(h.clone(), &e, &w).await;
    check_log(&mut p, &mut service, h.as_ref()).await;
    let published = writes
        .filter(|d| std::future::ready(d.as_ref().unwrap().value["published"] == true))
        .next()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(published.value["status"], "pass");
    assert_eq!(events(&p, "evt.tester.run")[0].body["run"], later);
    held.open();
    w.finish_discovery().await;
    w.drained().await;
    assert!(ask(&mut p, &mut service, RUN, &req).await.repeated);
    service.stop().await.unwrap();
    w.shutdown().await;
    assert_eq!(events(&p, "evt.tester.run").len(), 2);
    assert_eq!(events(&p, "note.test").len(), 1);
    assert_eq!(events(&p, "req.builder.artifact").len(), 2);
    server.abort();
}

#[tokio::test]
async fn shutdown_cancels_a_pending_binding_read() {
    let e = Examples::new();
    let p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let name = "doc.tester.request.pending";
    let id = "20261218-181501-123456";
    h.doc_create(
        name,
        json!({"id":id,"submission":{"id":id,"host":"test-a","status":"queued"}}),
    )
    .await
    .unwrap();
    let held = p.hub.gate(&format!("get:{name}"));
    let w = worker(dir.path());
    w.start(h.clone()).await.unwrap();
    held.reached().await;
    w.shutdown().await;
    assert!(
        h.doc_get(&format!("doc.tester.run.{id}"))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn startup_retries_one_unreadable_binding_without_blocking_other_runs() {
    let e = Examples::new();
    for historical in [true, false] {
        let p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let h = p.connect("tester");
        let cut = cut::Cut::new(h.clone());
        let (built, server) = pack(&p).await;
        let mut req = custom(&p, &built);
        let run = crate::plan::request(h.as_ref(), &lane(dir.path()), &message(&req))
            .await
            .unwrap();
        let id = run["id"].as_str().unwrap();
        let key = format!("doc.tester.run.{id}");
        let binding = format!("doc.tester.request.{}", req["env"]["id"].as_str().unwrap());
        h.doc_create(&binding, json!({"id":id,"submission":run}))
            .await
            .unwrap();
        if historical {
            let mut done = run.clone();
            done["status"] = "pass".into();
            done["published"] = true.into();
            h.doc_create(&key, done).await.unwrap();
        }
        req["env"]["id"] = "another-run".into();
        let other = "20261218-181501-123456";
        req["body"]["id"] = other.into();
        let queued = crate::plan::request(h.as_ref(), &lane(dir.path()), &message(&req))
            .await
            .unwrap();
        h.doc_create(&format!("doc.tester.run.{other}"), queued)
            .await
            .unwrap();
        cut.fail_next_read(&binding);
        let (w, service) = start_on(cut.clone(), &e, dir.path()).await;
        cut.read_failed.notified().await;
        w.drained().await;
        assert_eq!(events(&p, "note.test").len(), 1);
        assert_eq!(events(&p, "evt.tester.run")[0].body["run"], other);
        assert_eq!(h.doc_get(&key).await.unwrap().is_some(), historical);

        let read = p.hub.gate(&format!("get:{binding}"));
        let writes = h.doc_watch(&key).await.unwrap();
        p.clock.advance(Duration::seconds(1));
        read.reached().await;
        read.open();
        let published = writes
            .filter(|d| std::future::ready(d.as_ref().unwrap().value["published"] == true))
            .next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(published.value["status"], "pass");
        w.drained().await;
        assert_eq!(
            events(&p, "note.test").len(),
            if historical { 1 } else { 2 }
        );
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
    }
}

#[tokio::test]
async fn abandoned_intents_allow_late_commit_without_consumer_capacity() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let cut = cut::Cut::new(h.clone());
    let (built, server) = pack(&p).await;
    let (w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
    w.finish_discovery().await;
    let mut req = custom(&p, &built);
    let until = message(&req).env.until.unwrap();
    p.clock.set(until - Duration::seconds(20));
    // The index lands, but expiry cancels the wait before a binding is sent.
    // The refusal leaves a marker, so nothing is left to recover.
    let name = "doc.tester.request.expired";
    let index = format!("{name}.intent.0.test-a");
    let held = cut.hold_create_reply(&index);
    let mut recorded = h.doc_watch(&index).await.unwrap();
    let mut expired = req.clone();
    expired["env"]["id"] = "expired".into();
    let end = h.clock().now() + Duration::seconds(1);
    expired["env"]["until"] = hgl_ai_kit::clock::utc_stamp(end).into();
    let before = p.hub.replies().len();
    let place = p.give_raw(RUN, &expired).unwrap();
    recorded.next().await.unwrap().unwrap();
    p.clock.set(end);
    let reply = answer(&p, &mut service, &expired, before, place).await;
    assert_eq!(reply, Reply::refused("late: request expired"));
    assert!(held.is_closed());
    let marker = h.doc_get(name).await.unwrap().unwrap().value;
    assert_eq!(marker, json!({"expired":true}));
    // More abandoned intents than the scan's concurrency, as testers leave
    // them that end between the index and the binding.
    for i in 0..18 {
        let index = format!("doc.tester.request.abandoned-{i}.intent.0.test-a");
        h.doc_create(&index, true.into()).await.unwrap();
    }
    req["env"]["id"] = "z-delayed".into();
    let name = "doc.tester.request.z-delayed";
    let pending = cut.delay_create(name);
    p.give_raw(RUN, &req).unwrap();
    let saved = pending.await.unwrap();
    cut.empty_read.notified().await;
    assert!(service.stop_unless(std::future::ready(())).await.is_none());
    w.shutdown().await;

    p.clock.set(until);
    cut.deny_watches("doc.tester.request.");
    let w = worker(dir.path());
    w.start(cut.clone()).await.unwrap();
    w.finish_discovery().await;
    assert!(
        crate::service::records(h.as_ref())
            .await
            .unwrap()
            .is_empty()
    );
    // A lost recheck must not take the delayed key out of recovery.
    let stalled = p.hub.gate("get:doc.tester.request.abandoned-0");
    cut.fail_next_read(name);
    p.clock.advance(Duration::seconds(1));
    tokio::select! {
        biased;
        _ = cut.watch_denied.notified() => panic!("intent required a pull consumer"),
        _ = cut.read_failed.notified() => {}
    }
    // Leave one unrelated read held through publication and shutdown.
    stalled.reached().await;
    let key = format!("doc.tester.run.{}", saved["id"].as_str().unwrap());
    let writes = h.doc_watch(&key).await.unwrap();
    h.doc_create(name, saved).await.unwrap();
    p.clock.advance(Duration::seconds(2));
    let published = writes
        .filter(|d| std::future::ready(d.as_ref().unwrap().value["published"] == true))
        .next()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(published.value["status"], "pass");
    w.drained().await;
    w.shutdown().await;
    assert_eq!(crate::service::records(h.as_ref()).await.unwrap().len(), 1);
    assert_eq!(events(&p, "evt.tester.run").len(), 2);
    assert_eq!(events(&p, "note.test").len(), 1);
    server.abort();
}

enum RestartCut {
    Bound,
    Delayed,
    ListingFull,
}

#[tokio::test]
async fn restart_after_expiry_finishes_bound_run_without_redelivery() {
    restart_bound(RUN, RestartCut::Bound).await;
}

#[tokio::test]
async fn restart_after_expiry_finishes_bound_again_without_redelivery() {
    restart_bound(AGAIN, RestartCut::Bound).await;
}

#[tokio::test]
async fn delayed_run_binding_after_restart_and_discovery_recovers_once() {
    restart_bound(RUN, RestartCut::Delayed).await;
}

#[tokio::test]
async fn delayed_again_binding_after_restart_and_discovery_recovers_once() {
    restart_bound(AGAIN, RestartCut::Delayed).await;
}

#[tokio::test]
async fn expired_run_recovers_after_listing_capacity_returns() {
    restart_bound(RUN, RestartCut::ListingFull).await;
}

#[tokio::test]
async fn expired_again_recovers_after_listing_capacity_returns() {
    restart_bound(AGAIN, RestartCut::ListingFull).await;
}

async fn restart_bound(contract: &str, fault: RestartCut) {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let cut = cut::Cut::new(h.clone());
    let (built, server) = pack(&p).await;
    let (w, service) = start_on(cut.clone(), &e, dir.path()).await;
    w.finish_discovery().await;
    let mut req = custom(&p, &built);
    let prefix = if contract == AGAIN {
        let mut old = crate::plan::request(h.as_ref(), &lane(dir.path()), &message(&req))
            .await
            .unwrap();
        old["status"] = "not-run".into();
        old["published"] = true.into();
        let id = old["id"].as_str().unwrap().to_owned();
        h.doc_create(&format!("doc.tester.run.{id}"), old)
            .await
            .unwrap();
        req = fixture(&p, AGAIN, "coordinator.json");
        req["body"]["id"] = id.into();
        "again"
    } else {
        "request"
    };
    let binding = format!("doc.tester.{prefix}.{}", req["env"]["id"].as_str().unwrap());
    let saved = if matches!(fault, RestartCut::Delayed) {
        let pending = cut.delay_create(&binding);
        p.give_raw(contract, &req).unwrap();
        let saved = pending.await.unwrap();
        cut.empty_read.notified().await;
        assert!(service.stop_unless(std::future::ready(())).await.is_none());
        assert!(h.doc_get(&binding).await.unwrap().is_none());
        saved
    } else {
        let held = cut.hold_create_reply(&binding);
        let mut writes = h.doc_watch(&binding).await.unwrap();
        p.give_raw(contract, &req).unwrap();
        let saved = writes.next().await.unwrap().unwrap();
        assert!(service.stop_unless(std::future::ready(())).await.is_none());
        assert!(held.is_closed());
        saved.value
    };
    let key = format!("doc.tester.run.{}", saved["id"].as_str().unwrap());
    w.shutdown().await;
    assert!(h.doc_get(&key).await.unwrap().is_none());

    p.clock
        .set(message(&req).env.until.unwrap() + Duration::seconds(1));
    // Only the worker restarts. There is no kit runner to deliver the request.
    if matches!(fault, RestartCut::ListingFull) {
        cut.exhaust_next_listing(&format!("doc.tester.{prefix}."));
    }
    for restart in 0..2 {
        let w = worker(dir.path());
        w.start(cut.clone()).await.unwrap();
        w.finish_discovery().await;
        if !matches!(fault, RestartCut::Bound) && restart == 0 {
            assert!(h.doc_get(&key).await.unwrap().is_none());
            let writes = h.doc_watch(&key).await.unwrap();
            if matches!(fault, RestartCut::Delayed) {
                h.doc_create(&binding, saved.clone()).await.unwrap();
            }
            p.clock.advance(Duration::seconds(1));
            let published = writes
                .filter(|d| std::future::ready(d.as_ref().unwrap().value["published"] == true))
                .next()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(published.value["status"], "pass");
        }
        w.drained().await;
        w.shutdown().await;
        let run = h
            .doc_get(&key)
            .await
            .unwrap()
            .expect("bound run missing")
            .value;
        assert_eq!(run["status"], "pass", "{run}");
        assert_eq!(run["published"], true);
        assert_eq!(events(&p, "evt.tester.run").len(), 2);
        assert_eq!(events(&p, "req.builder.artifact").len(), 2);
        assert_eq!(events(&p, "note.test").len(), 1);
    }
    server.abort();
}

#[tokio::test]
async fn restart_recovers_a_renewal_of_an_expired_binding() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, server) = pack(&p).await;
    let (w, service) = start(&p, &e, dir.path()).await;
    w.finish_discovery().await;
    let req = custom(&p, &built);
    let name = format!("doc.tester.request.{}", req["env"]["id"].as_str().unwrap());
    let rev = h.doc_create(&name, json!({"expired":true})).await.unwrap();
    let run = crate::plan::request(h.as_ref(), &lane(dir.path()), &message(&req))
        .await
        .unwrap();
    let key = format!("doc.tester.run.{}", run["id"].as_str().unwrap());
    let update = p.hub.gate(&format!("put:{name}"));
    p.give_raw(RUN, &req).unwrap();
    update.reached().await;
    assert!(service.stop_unless(std::future::ready(())).await.is_none());
    w.shutdown().await;
    p.clock.set(message(&req).env.until.unwrap());

    // A restart with only the old marker must not execute it or hold
    // shutdown open. On the next start, delay the update past discovery.
    let w = worker(dir.path());
    w.start(h.clone()).await.unwrap();
    w.finish_discovery().await;
    w.shutdown().await;
    assert!(h.doc_get(&key).await.unwrap().is_none());
    let w = worker(dir.path());
    w.start(h.clone()).await.unwrap();
    w.finish_discovery().await;
    let writes = h.doc_watch(&key).await.unwrap();
    h.doc_update(&name, json!({"id":run["id"],"submission":run}), rev)
        .await
        .unwrap();
    p.clock.advance(Duration::seconds(1));
    let published = writes
        .filter(|d| std::future::ready(d.as_ref().unwrap().value["published"] == true))
        .next()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(published.value["status"], "pass");
    w.drained().await;
    w.shutdown().await;
    assert_eq!(events(&p, "evt.tester.run").len(), 2);
    assert_eq!(events(&p, "note.test").len(), 1);
    server.abort();
}

#[tokio::test]
async fn held_log_read_expires_before_the_leader_read() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let req = fixture(&p, LOG, "step.json");
    let id = req["body"]["id"].as_str().unwrap();
    let key = format!("doc.tester.run.{id}");
    h.doc_create(&key, json!({"id":id,"host":"test-a","gone":true}))
        .await
        .unwrap();
    let read = p.hub.gate(&format!("get:{key}"));
    let place = p.give_raw(LOG, &req).unwrap();
    read.reached().await;
    let leader = p.hub.gate(&format!("get:{key}"));
    p.clock.set(message(&req).env.until.unwrap());
    read.open();
    let reply = tokio::select! {
        _ = leader.reached() => panic!("started leader read after expiry"),
        reply = answer(&p, &mut service, &req, 0, place) => reply,
    };
    assert_eq!(reply, Reply::refused("late: request expired"));
    service.stop().await.unwrap();
    w.shutdown().await;
}

#[tokio::test]
async fn timed_out_binding_visible_after_empty_readback_survives_expiry() {
    uncertain_binding(true).await;
}

#[tokio::test]
async fn absent_binding_at_expiry_excludes_late_commit_and_allows_renewal() {
    uncertain_binding(false).await;
}

async fn uncertain_binding(committed: bool) {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    w.finish_discovery().await;
    let mut req = custom(&p, &built);
    let name = format!("doc.tester.request.{}", req["env"]["id"].as_str().unwrap());
    let until = message(&req).env.until.unwrap();
    p.clock.set(until - Duration::seconds(1));
    let run = crate::plan::request(h.as_ref(), &lane(dir.path()), &message(&req))
        .await
        .unwrap();
    let id = &run["id"];
    p.hub.cut(&name, 0);
    let empty = p.hub.gate(&format!("get:{name}"));
    let place = p.give_raw(RUN, &req).unwrap();
    empty.reached().await;
    assert!(h.doc_get(&name).await.unwrap().is_none());
    // The hub took its empty snapshot before the delayed create committed.
    empty.open();
    p.clock.set(until);
    let binding = json!({"id":id,"submission":run});
    if committed {
        h.doc_create(&name, binding.clone()).await.unwrap();
    }
    let reply = answer(&p, &mut service, &req, 0, place).await;
    req["env"]["until"] = hgl_ai_kit::clock::utc_stamp(until + Duration::minutes(1)).into();
    let reply = if committed {
        reply
    } else {
        assert_eq!(reply, Reply::refused("late: request expired"));
        assert!(
            crate::service::records(h.as_ref())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            h.doc_create(&name, binding).await,
            Err(hgl_ai_kit::HubError::Conflict { .. })
        ));
        ask(&mut p, &mut service, RUN, &req).await
    };
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    assert_eq!(reply.value, Some(json!({"id":id})));
    w.drained().await;
    assert_eq!(ask(&mut p, &mut service, RUN, &req).await, reply.repeated());
    service.stop().await.unwrap();
    w.shutdown().await;
    assert_eq!(events(&p, "evt.tester.run").len(), 2);
    assert_eq!(events(&p, "note.test").len(), 1);
    server.abort();
}

#[tokio::test]
async fn binding_conflict_at_expiry_repeats_the_saved_answer() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cut = cut::Cut::new(p.connect("tester"));
    let (built, server) = pack(&p).await;
    let (w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
    let req = custom(&p, &built);
    let first = ask(&mut p, &mut service, RUN, &req).await;
    assert_eq!(first.state, State::Accepted);
    w.drained().await;
    let binding = format!("doc.tester.request.{}", req["env"]["id"].as_str().unwrap());
    let until = message(&req).env.until.unwrap();
    p.clock.set(until - Duration::seconds(3));
    cut.fail_next_read(&binding);
    let before = p.hub.replies().len();
    let place = p.give_raw(RUN, &req).unwrap();
    interrupted(&mut service, &cut, &place).await;
    cut.fail_next_read(&binding);
    p.clock.advance(Duration::seconds(1));
    interrupted(&mut service, &cut, &place).await;
    cut.fail_next_read(&binding);
    p.clock.set(until);
    interrupted(&mut service, &cut, &place).await;
    p.clock.advance(Duration::seconds(1));
    let reply = answer(&p, &mut service, &req, before, place).await;
    assert_eq!(reply, first.repeated());
    assert_eq!(
        crate::service::records(cut.as_ref()).await.unwrap().len(),
        1
    );
    assert_eq!(events(&p, "evt.tester.run").len(), 2);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn late_redelivery_of_a_finished_run_repeats_its_answer() {
    late_redelivery(RUN, false).await;
}

#[tokio::test]
async fn late_redelivery_of_a_finished_again_repeats_its_answer() {
    late_redelivery(AGAIN, false).await;
}

#[tokio::test]
async fn late_redelivery_after_a_restart_answers_the_bound_run() {
    late_redelivery(RUN, true).await;
}

#[tokio::test]
async fn late_redelivery_after_a_restart_answers_the_bound_again() {
    late_redelivery(AGAIN, true).await;
}

/// `restart`: the tester stops with the submission saved and no answer sent.
async fn late_redelivery(contract: &str, restart: bool) {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let cut = cut::Cut::new(h.clone());
    let (built, server) = pack(&p).await;
    let (mut w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
    w.finish_discovery().await;
    let mut req = custom(&p, &built);
    let mut prefix = "request";
    let mut runs = 1;
    if contract == AGAIN {
        let mut old = crate::plan::request(h.as_ref(), &lane(dir.path()), &message(&req))
            .await
            .unwrap();
        old["status"] = "not-run".into();
        old["published"] = true.into();
        let id = old["id"].as_str().unwrap().to_owned();
        h.doc_create(&format!("doc.tester.run.{id}"), old)
            .await
            .unwrap();
        req = fixture(&p, AGAIN, "coordinator.json");
        req["body"]["id"] = id.into();
        prefix = "again";
        runs = 2;
    }
    let binding = format!("doc.tester.{prefix}.{}", req["env"]["id"].as_str().unwrap());
    let late = message(&req).env.until.unwrap() + Duration::seconds(1);
    let reply = if restart {
        let held = cut.hold_create_reply(&binding);
        let mut writes = h.doc_watch(&binding).await.unwrap();
        let place = p.give_raw(contract, &req).unwrap();
        writes.next().await.unwrap().unwrap();
        assert!(service.stop_unless(std::future::ready(())).await.is_none());
        assert!(held.is_closed());
        w.shutdown().await;
        p.clock.set(late);
        (w, service) = start_on(cut.clone(), &e, dir.path()).await;
        answer(&p, &mut service, &req, 0, place).await
    } else {
        let first = ask(&mut p, &mut service, contract, &req).await;
        w.drained().await;
        p.clock.set(late);
        assert_eq!(
            ask(&mut p, &mut service, contract, &req).await,
            first.clone().repeated()
        );
        first
    };
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    let saved = h.doc_get(&binding).await.unwrap().unwrap().value;
    assert_eq!(reply.value, Some(json!({"id":saved["id"]})));
    w.finish_discovery().await;
    w.drained().await;

    // The kit refuses another ask under this id. So does the tester.
    let tester = Tester::new(Contracts::open(&e.roots()).unwrap(), w.clone());
    let ctx = Ctx {
        unit: "tester".into(),
        hub: h.clone(),
    };
    let mut other = req.clone();
    other["body"]["id"] = "20261218-181501-123456".into();
    let refused = tester.request(&ctx, &message(&other)).await;
    assert_eq!(refused.state, State::Refused);
    assert!(refused.reason.unwrap().contains("request id names another"));

    service.stop().await.unwrap();
    w.shutdown().await;
    let rows = crate::service::records(h.as_ref()).await.unwrap();
    assert_eq!(rows.len(), runs);
    assert_eq!(events(&p, "evt.tester.run").len(), 2);
    assert_eq!(events(&p, "req.builder.artifact").len(), 2);
    assert_eq!(events(&p, "note.test").len(), 1);
    server.abort();
}

#[tokio::test]
async fn late_request_without_a_saved_submission_makes_no_run() {
    let e = Examples::new();
    let p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, server) = pack(&p).await;
    let (w, service) = start(&p, &e, dir.path()).await;
    w.finish_discovery().await;
    let tester = Tester::new(Contracts::open(&e.roots()).unwrap(), w.clone());
    let ctx = Ctx {
        unit: "tester".into(),
        hub: h.clone(),
    };
    let run = custom(&p, &built);
    let again = fixture(&p, AGAIN, "coordinator.json");
    for (prefix, req) in [("request", run), ("again", again)] {
        let req = message(&req);
        p.clock.set(req.env.until.unwrap());
        let name = format!("doc.tester.{prefix}.{}", req.env.id);
        let mut before = None;
        for marked in [false, true] {
            assert_eq!(
                tester.request(&ctx, &req).await,
                Reply::refused("late: request expired"),
                "{prefix} {marked}"
            );
            // The write of an earlier delivery, still on its way, comes too late.
            let write = json!({"id":"20261218-181501-123456"});
            let landed = match before {
                None => h.doc_create(&name, write).await,
                Some(revision) => h.doc_update(&name, write, revision).await,
            };
            assert!(
                matches!(landed, Err(hgl_ai_kit::HubError::Conflict { .. })),
                "{prefix} {marked}"
            );
            let marker = h.doc_get(&name).await.unwrap().unwrap();
            assert_eq!(marker.value, json!({"expired":true}));
            before = Some(marker.revision);
        }
    }
    let rows = crate::service::records(h.as_ref()).await.unwrap();
    assert!(rows.is_empty(), "{rows:?}");
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

/// The first delivery's write lands after the late one has looked for it.
#[tokio::test]
async fn late_request_answers_from_a_binding_that_lands_before_its_marker() {
    let e = Examples::new();
    let p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, server) = pack(&p).await;
    let (w, service) = start(&p, &e, dir.path()).await;
    w.finish_discovery().await;
    let tester = Tester::new(Contracts::open(&e.roots()).unwrap(), w.clone());
    let ctx = Ctx {
        unit: "tester".into(),
        hub: h.clone(),
    };
    let req = message(&custom(&p, &built));
    let run = crate::plan::request(h.as_ref(), &lane(dir.path()), &req)
        .await
        .unwrap();
    p.clock.set(req.env.until.unwrap());
    let name = format!("doc.tester.request.{}", req.env.id);
    let looked = p.hub.gate(&format!("get:{name}"));
    let landing = async {
        looked.reached().await;
        let binding = json!({"id":run["id"],"submission":run});
        h.doc_create(&name, binding).await.unwrap();
        looked.open();
    };
    let (reply, ()) = tokio::join!(tester.request(&ctx, &req), landing);
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    assert_eq!(reply.value, Some(json!({"id":run["id"]})));
    w.drained().await;
    assert_eq!(events(&p, "note.test").len(), 1);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

pub(super) fn custom(p: &Player, built: &Value) -> Value {
    let mut req = fixture(p, RUN, "custom.json");
    req["env"]["about"] = built["env"]["about"].clone();
    req["body"]["repo"] = "demo".into();
    req["body"]["build"] = built["body"]["id"].clone();
    req["body"]["steps"] = json!(["unit"]);
    req["body"]["times"] = 1.into();
    req
}

pub(super) async fn interrupted(service: &mut Running, cut: &cut::Cut, place: &Place) {
    tokio::select! {
        _ = cut.read_failed.notified() => {}
        _ = service.wait(|s| s.settled.contains(place)) => panic!("settled before recovery"),
    }
    assert!(!service.status().settled.contains(place));
}

#[tokio::test]
async fn run_recovers_lost_build_read_and_ambiguous_create_once() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let cut = cut::Cut::new(h.clone());
    let (built, server) = pack(&p).await;
    let (w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
    let mut req = custom(&p, &built);
    let id = req["body"]["id"].as_str().unwrap();
    let key = format!("doc.tester.run.{id}");
    let build = req["body"]["build"].as_str().unwrap();
    cut.fail_next_read(&format!("doc.builder.build.{build}"));
    let place = p.give_raw(RUN, &req).unwrap();
    interrupted(&mut service, &cut, &place).await;
    assert!(h.doc_get(&key).await.unwrap().is_none());

    drop(cut.hold_create_reply(&key));
    cut.fail_next_read(&key);
    p.clock.advance(Duration::seconds(1));
    interrupted(&mut service, &cut, &place).await;
    assert_eq!(
        h.doc_get(&key).await.unwrap().unwrap().value["status"],
        "queued"
    );
    // The create took effect in time. Expiry must not abandon it.
    p.clock.set(message(&req).env.until.unwrap());
    let first = answer(&p, &mut service, &req, 0, place).await;
    assert_eq!(first.state, State::Accepted);
    assert_eq!(first.value, Some(json!({"id":id})));
    w.drained().await;
    req["env"]["time"] = "20261218T164608Z".into();
    req["env"]["until"] = "20261218T164708Z".into();
    req["env"]["reply"] = "_INBOX.bridge.renewed".into();
    assert_eq!(ask(&mut p, &mut service, RUN, &req).await, first.repeated());
    req["body"]["id"] = "20261218-181501-123456".into();
    assert_eq!(
        ask(&mut p, &mut service, RUN, &req).await.state,
        State::Refused
    );
    w.drained().await;
    assert_eq!(events(&p, "evt.tester.run").len(), 2);
    assert_eq!(events(&p, "req.builder.artifact").len(), 2);
    assert_eq!(events(&p, "note.test").len(), 1);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

/// The night's suites are asked for by kind, so the start names no test.
#[tokio::test]
async fn a_night_asked_for_twice_starts_with_its_count() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let cases = [(None, 1), (Some(json!(2)), 2), (Some(json!(2.0)), 2)];
    for (i, (times, runs)) in cases.into_iter().enumerate() {
        let mut req = fixture(&p, RUN, "nightly.json");
        req["env"]["id"] = format!("night-{i}").into();
        req["body"]["id"] = format!("20261219-090000-4d5e6{i}").into();
        req["body"]["repo"] = "demo".into();
        req["body"]["build"] = built["body"]["id"].clone();
        if let Some(times) = &times {
            req["body"]["times"] = times.clone();
        }
        let reply = ask(&mut p, &mut service, RUN, &req).await;
        assert_eq!(reply.state, State::Accepted, "{reply:?}");
        w.drained().await;
        let mut starts = events(&p, "evt.tester.run");
        starts.retain(|m| m.body["event"] == "started");
        assert_eq!(starts.len(), i + 1);
        let start = &starts[i].body;
        assert_eq!(start.get("times"), times.map(|_| json!(2)).as_ref());
        assert!(start.get("tests").is_none());
        let verdicts = events(&p, "evt.tester.verdict");
        assert_eq!(verdicts[i].body["tests"]["passed"], runs);
    }
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn lost_read_at_deadline_does_not_create_a_run() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cut = cut::Cut::new(p.connect("tester"));
    let (built, server) = pack(&p).await;
    let (w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
    let req = custom(&p, &built);
    let build = req["body"]["build"].as_str().unwrap();
    let until = message(&req).env.until.unwrap();
    p.clock.set(until - Duration::seconds(2));
    let key = format!("doc.builder.build.{build}");
    cut.fail_next_read(&key);
    let place = p.give_raw(RUN, &req).unwrap();
    interrupted(&mut service, &cut, &place).await;
    cut.fail_next_read(&key);
    p.clock.advance(Duration::seconds(1));
    interrupted(&mut service, &cut, &place).await;
    p.clock.set(until);
    let reply = answer(&p, &mut service, &req, 0, place).await;
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("late"));
    assert!(
        crate::service::records(cut.as_ref())
            .await
            .unwrap()
            .is_empty()
    );
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn log_retries_leader_read_and_preserves_permanent_refusals() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cut = cut::Cut::new(p.connect("tester"));
    let (w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
    let mut req = fixture(&p, LOG, "step.json");
    let id = req["body"]["id"].as_str().unwrap();
    let key = format!("doc.tester.run.{id}");
    cut.doc_create(&key, json!({"id":id,"host":"test-a","gone":true}))
        .await
        .unwrap();
    cut.fail_read_after(&key, 1);
    let place = p.give_raw(LOG, &req).unwrap();
    interrupted(&mut service, &cut, &place).await;
    p.clock.advance(Duration::seconds(1));
    let reply = answer(&p, &mut service, &req, 0, place).await;
    assert_eq!(reply, Reply::value(json!({"gone":"with-task","task":null})));
    req["env"]["id"] = "missing-log".into();
    req["body"]["id"] = "20261218-181501-123456".into();
    assert_eq!(
        ask(&mut p, &mut service, LOG, &req).await,
        Reply::refused("unknown run")
    );
    service.stop().await.unwrap();
    w.shutdown().await;
}
