//! The leader committed fresh, but the kit lost the override record.
use super::*;

const SUCCESSOR: &str = "20261218-164107-562718";

fn fresh(p: &Player) -> (Value, String) {
    let pass = events(p, "evt.tester.verdict")[0].body.clone();
    assert_eq!(pass["status"], "pass");
    let mut ov = fixture(p, "override.tester.v2", "fresh.json");
    ov["body"]["item"]["id"] = pass["id"].clone();
    let record = format!("doc.tester.override.{}", ov["env"]["id"].as_str().unwrap());
    p.hub.cut(&record, 0);
    (ov, record)
}

#[tokio::test]
async fn fresh_redelivery_retries_each_entry_read_after_restart() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    for skip in [0, 1] {
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let h = p.connect("tester");
        let (built, server) = pack(&p).await;
        let (w, mut service) = start(&p, &e, dir.path()).await;
        deliver_build(&mut p, &mut service, &built).await;
        w.drained().await;
        let (ov, record) = fresh(&p);
        let leader = format!(
            "doc.tester.run.{}",
            ov["body"]["item"]["id"].as_str().unwrap()
        );
        let original = h.doc_get(&leader).await.unwrap().unwrap().value;
        let place = p.give_raw("override.tester.v2", &ov).unwrap();
        let err = service.join().await.unwrap_err();
        assert!(err.to_string().contains(&record), "{err}");
        w.drained().await;
        w.shutdown().await;
        assert!(h.doc_get(&record).await.unwrap().is_none());
        let results = events(&p, "evt.tester.verdict");
        assert_eq!(results.len(), 2);
        assert_eq!(results[1].body["id"], SUCCESSOR);
        assert_eq!(results[1].body["status"], "pass");

        // Let startup restore all work before cutting the delivery itself.
        let w = worker(dir.path());
        w.start(h.clone()).await.unwrap();
        let cut = cut::Cut::new(h.clone());
        cut.fail_read_after(&leader, skip);
        let before = p.hub.replies().len();
        let mut service = serve(cut.clone(), &e, &w).await;
        cut.read_failed.notified().await;
        assert!(
            h.doc_get(&record).await.unwrap().is_none(),
            "entry read {skip}"
        );
        p.clock.advance(chrono::Duration::seconds(1));
        let reply = answer(&p, &mut service, &ov, before, place).await;
        assert_eq!(reply.state, State::Done, "{reply:?}");
        assert_eq!(reply.value, fresh_done().value);
        let reply = ask(&mut p, &mut service, "override.tester.v2", &ov).await;
        assert_eq!(reply, fresh_done().repeated());
        w.drained().await;
        let changes = events(&p, "evt.tester.override");
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].body["before"], original);
        assert_eq!(changes[0].body["after"]["id"], SUCCESSOR);
        assert_eq!(events(&p, "evt.tester.verdict").len(), 2);
        assert_eq!(events(&p, "req.builder.artifact").len(), 4);
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[tokio::test]
async fn transient_read_then_missing_run_still_refuses_fresh() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cut = cut::Cut::new(p.connect("tester"));
    let (w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
    let ov = fixture(&p, "override.tester.v2", "fresh.json");
    let key = format!(
        "doc.tester.run.{}",
        ov["body"]["item"]["id"].as_str().unwrap()
    );
    let before = p.hub.replies().len();
    cut.fail_next_read(&key);
    let place = p.give_raw("override.tester.v2", &ov).unwrap();
    cut.read_failed.notified().await;
    cut.fail_next_read(&key);
    p.clock.advance(chrono::Duration::seconds(1));
    cut.read_failed.notified().await;
    assert!(!service.status().settled.contains(&place));
    p.clock.advance(chrono::Duration::seconds(2));
    let reply = answer(&p, &mut service, &ov, before, place).await;
    assert_eq!(reply, Reply::refused("unknown run"));
    service.stop().await.unwrap();
    w.shutdown().await;
}

#[tokio::test]
async fn serve_drains_then_releases_lock_and_returns_the_runner_error() {
    use crate::lock::FileLock;

    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    service.stop().await.unwrap();
    w.shutdown().await;

    let (ov, record) = fresh(&p);
    p.give_raw("override.tester.v2", &ov).unwrap();
    let cfg = serde_json::from_value(json!({
        "host": "test-a", "root": dir.path()
    }))
    .unwrap();
    let lock = dir.path().join("tester.lock");
    let successor = format!("doc.tester.run.{SUCCESSOR}");
    let writing = p.hub.gate(&format!("put:{successor}"));
    let mut served = tokio::spawn(crate::cli::serve(
        h.clone(),
        crate::exec::own::running().unwrap(),
        cfg,
        futures::stream::pending(),
    ));
    tokio::select! {
        _ = writing.reached() => {}
        result = &mut served => panic!("serve returned before draining: {result:?}"),
    }
    assert!(FileLock::try_lock(&lock).unwrap().is_none());
    writing.open();
    let err = served.await.unwrap().unwrap_err();
    assert!(
        matches!(err.downcast_ref::<hgl_ai_kit::HubError>(),
        Some(hgl_ai_kit::HubError::Unreachable { reason, .. }) if reason.contains(&record)),
        "{err}"
    );
    let run = h.doc_get(&successor).await.unwrap().unwrap().value;
    assert_eq!(run["published"], true, "{run}");
    assert!(FileLock::try_lock(&lock).unwrap().is_some());
    server.abort();
}

#[tokio::test]
async fn serve_gives_the_same_host_boot_at_each_start() {
    use hgl_ai_kit::{clock::utc_stamp, way};

    let e = Examples::new();
    let p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cfg = json!({"host": "test-a", "root": dir.path()});
    let mut ups = p
        .connect("deploy")
        .consume("deploy", &["evt.tester.up".into()])
        .await
        .unwrap();
    let host = utc_stamp(way::boot().unwrap());
    let id = way::boot_id().map(Value::from);
    let mut places = Vec::new();
    for _ in 0..2 {
        let cfg = serde_json::from_value(cfg.clone()).unwrap();
        let mut served = tokio::spawn(crate::cli::serve(
            p.connect("tester"),
            crate::exec::own::running().unwrap(),
            cfg,
            futures::stream::pending(),
        ));
        let up = tokio::select! {
            up = ups.next() => up.unwrap().unwrap(),
            result = &mut served => panic!("serve returned before up: {result:?}"),
        };
        // Settled, so that the next start is not judged by this message.
        up.ack().await.unwrap();
        let up = up.message.unwrap();
        assert_eq!(up.body["boot"], host.as_str());
        assert_eq!(up.body.get("boot_id"), id.as_ref());
        assert!(!places.contains(&up.place), "{places:?}");
        places.push(up.place);
        served.abort();
        assert!(served.await.unwrap_err().is_cancelled());
        p.clock.advance(chrono::Duration::seconds(90));
    }
}
