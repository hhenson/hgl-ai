//! Deliver repeat requests through the kit, including its override record and ACK.
use super::*;
use hgl_ai_kit::Running;

async fn pack(p: &Player) -> (Value, tokio::task::JoinHandle<()>) {
    let files = BTreeMap::from([
        ("artifacts/pack/tests.toml".into(), b"repo='demo'\nunit='builder'\n[[step]]\nname='unit'\nrun='tests/check'\nparser='cargo'\n".to_vec()),
        ("artifacts/pack/tests/check".into(), b"#!/bin/sh\necho 'test unit ... ok'\n".to_vec()),
    ]);
    let mut built = fixture(p, "evt.builder.built.v1", "gate-task.json");
    let b = &mut built["body"];
    b["steps"] =
        json!([{"name":"pack","status":"pass","artifacts":files.keys().collect::<Vec<_>>()}]);
    b["platform"] = std::env::consts::OS.into();
    b["arch"] = std::env::consts::ARCH.into();
    p.connect("builder")
        .doc_create(
            &format!("doc.builder.build.{}", b["id"].as_str().unwrap()),
            b.clone(),
        )
        .await
        .unwrap();
    (built, builder(p, files).await)
}

async fn start(p: &Player, e: &Examples, dir: &Path) -> (Worker, Running) {
    let w = worker(dir);
    let h = p.connect("tester");
    w.start(h.clone()).await.unwrap();
    let service = Tester::service(h.clone())
        .boot(h.clock().now(), Some("test-a"))
        .started(h.clock().now())
        .start(Tester::new(Contracts::open(&e.roots()).unwrap(), w.clone()))
        .await
        .unwrap();
    (w, service)
}

async fn ask(p: &mut Player, service: &mut Running, contract: &str, request: &Value) -> Reply {
    let before = p.hub.replies().len();
    let place = p.give_raw(contract, request).unwrap();
    let status = service.wait(|s| s.settled.contains(&place)).await;
    assert!(status.settled.contains(&place), "{status:?}");
    let replies = p.hub.replies();
    let mut answers = replies[before..]
        .iter()
        .filter(|(_, m)| m.body["id"] == request["env"]["id"]);
    let (inbox, reply) = answers.next().unwrap();
    assert_eq!(inbox, &request["env"]["reply"]);
    assert!(answers.next().is_none());
    Reply::of(&reply.body).unwrap().1
}

async fn deliver_build(p: &mut Player, service: &mut Running, built: &Value) {
    let place = p.give_raw("evt.builder.built.v1", built).unwrap();
    let status = service
        .wait(|s| s.handled.iter().any(|(at, _, _)| at == &place))
        .await;
    assert_eq!(status.handled.last().unwrap().2, Handled::Done);
}

#[tokio::test]
async fn committed_fresh_survives_failed_creation_in_service_and_recovery() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    for restart in [false, true] {
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let h = p.connect("tester");
        let (mut built, server) = pack(&p).await;
        let (mut w, mut service) = start(&p, &e, dir.path()).await;
        deliver_build(&mut p, &mut service, &built).await;
        w.drained().await;
        let pass = events(&p, "evt.tester.verdict")[0].body.clone();
        assert_eq!(pass["status"], "pass");
        let mut ov = fixture(&p, "override.tester.v2", "fresh.json");
        ov["body"]["item"]["id"] = pass["id"].clone();
        let leader = format!("doc.tester.run.{}", pass["id"].as_str().unwrap());
        let mut refused = ov.clone();
        refused["env"]["id"] = "before-leader-write".into();
        p.hub.cut(&leader, 0);
        let refusal = ask(&mut p, &mut service, "override.tester.v2", &refused).await;
        assert_eq!(refusal.state, State::Refused);
        assert!(h.doc_get(&leader).await.unwrap().unwrap().value["replaced"].is_null());
        let id = "20261218-164107-562718";
        let key = format!("doc.tester.run.{id}");
        p.hub.cut(&key, 0);
        let reply = ask(&mut p, &mut service, "override.tester.v2", &ov).await;
        assert_eq!(reply, Reply::done());
        let changes = events(&p, "evt.tester.override");
        assert_eq!(changes[1].body["after"]["id"], id);
        assert_eq!(
            h.doc_get(&leader).await.unwrap().unwrap().value["replacement"]["id"],
            id
        );
        assert!(h.doc_get(&key).await.unwrap().is_none());
        if restart {
            service.stop().await.unwrap();
            w.shutdown().await;
            p.hub.cut(&key, 0);
            (w, service) = start(&p, &e, dir.path()).await;
        }
        assert_eq!(
            ask(&mut p, &mut service, "override.tester.v2", &ov).await,
            reply.repeated()
        );
        assert_eq!(events(&p, "evt.tester.override").len(), 2);
        let mut other = ov.clone();
        other["env"]["id"] = "another-fresh".into();
        let rejected = ask(&mut p, &mut service, "override.tester.v2", &other).await;
        assert_eq!(rejected, Reply::refused("already replaced"));
        // No other request can take the committed id while create is pending.
        let mut collision = fixture(&p, "req.tester.run.v1", "custom-nightly.json");
        collision["body"]["repo"] = "demo".into();
        collision["body"]["build"] = pass["build"].clone();
        collision["body"]["id"] = id.into();
        let rejected = ask(&mut p, &mut service, "req.tester.run.v1", &collision).await;
        assert_eq!(rejected.reason.as_deref(), Some("replacement id reserved"));
        assert!(h.doc_get(&key).await.unwrap().is_none());
        built["env"]["id"] = "after-fresh".into();
        deliver_build(&mut p, &mut service, &built).await;
        let mut created = h.doc_watch(&key).await.unwrap();
        p.clock.advance(chrono::Duration::seconds(1));
        assert_eq!(created.next().await.unwrap().unwrap().value["id"], id);
        w.drained().await;
        let results = events(&p, "evt.tester.verdict");
        assert_eq!(results.len(), 3, "{results:?}");
        assert_eq!(
            results
                .iter()
                .filter(|v| v.body["replaces"] == pass["id"])
                .count(),
            1
        );
        let replacement = results.iter().find(|v| v.body["id"] == id).unwrap();
        assert_eq!(replacement.body["replaces"], pass["id"]);
        assert_eq!(replacement.body["status"], "pass");
        assert!(results.iter().any(|v| v.body["reused"]["from"] == id));
        assert_eq!(events(&p, "req.builder.artifact").len(), 4);
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[tokio::test]
async fn renewed_again_returns_the_first_custom_run_after_ack_and_restart() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, server) = pack(&p).await;
    let mut original = fixture(&p, "req.tester.run.v1", "custom.json");
    original["env"]["about"] = built["env"]["about"].clone();
    original["body"]["repo"] = "demo".into();
    original["body"]["build"] = built["body"]["id"].clone();
    original["body"]["steps"] = json!(["unit"]);
    original["body"]["times"] = 1.into();
    let mut old = crate::plan::request(h.as_ref(), "test-a", &message(&original))
        .await
        .unwrap();
    old["status"] = "not-run".into();
    old["reason"] = "ended".into();
    old["published"] = true.into();
    h.doc_create(
        &format!("doc.tester.run.{}", old["id"].as_str().unwrap()),
        old.clone(),
    )
    .await
    .unwrap();
    let mut req = fixture(&p, "req.tester.again.v1", "coordinator.json");
    req["body"]["id"] = old["id"].clone();
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let first = ask(&mut p, &mut service, "req.tester.again.v1", &req).await;
    assert_eq!(first.state, State::Accepted, "{first:?}");
    assert!(!first.repeated);
    assert_eq!(first.value, Some(json!({"id":"20261218-164107-5c9956"})));
    w.drained().await;
    req["env"]["time"] = "20261218T164108Z".into();
    req["env"]["until"] = "20261218T164608Z".into();
    req["env"]["reply"] = "_INBOX.coordinator.renewed".into();
    let repeated = first.repeated();
    assert_eq!(
        ask(&mut p, &mut service, "req.tester.again.v1", &req).await,
        repeated
    );
    service.stop().await.unwrap();
    w.shutdown().await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    req["env"]["time"] = "20261218T164109Z".into();
    req["env"]["reply"] = "_INBOX.coordinator.restart".into();
    assert_eq!(
        ask(&mut p, &mut service, "req.tester.again.v1", &req).await,
        repeated
    );
    w.drained().await;
    assert_eq!(events(&p, "evt.tester.run").len(), 2);
    assert_eq!(events(&p, "req.builder.artifact").len(), 2);
    let notes = events(&p, "note.test");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body["status"], "pass");
    assert_eq!(
        notes[0].env.about.as_ref().unwrap().ask.as_deref(),
        original["env"]["id"].as_str()
    );
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
}
