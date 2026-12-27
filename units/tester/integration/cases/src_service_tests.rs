#[cfg(feature = "integration")]
#[tokio::test]
async fn closure_fences_all_launches_before_joining_and_releases_intake() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = p.connect("tester");
    let root = tempfile::tempdir().unwrap();
    let cfg = serde_json::from_value(json!({"host":"test-a","root":root.path()})).unwrap();
    let worker = Worker::new(Lane::new(cfg).unwrap());
    let mut signal = Vec::new();
    let mut done = Vec::new();
    let ids = ["20261218-111111-111111", "20261218-111111-222222"];
    for id in ids {
        let run = json!({"id":id,"host":"test-a","repo":"demo","about":{"issue":12},"kind":"release","status":"running"});
        h.doc_create(&key(id), run).await.unwrap();
        let cancel = Cancel::default();
        let called = Arc::new(tokio::sync::Notify::new());
        let wake = called.clone();
        signal.push((called, cancel.hook(move || wake.notify_one())));
        let (tx, rx) = tokio::sync::watch::channel(false);
        worker
            .active
            .lock()
            .unwrap()
            .insert(id.into(), (cancel, rx));
        done.push(tx);
    }
    let mut close = p
        .contracts
        .examples("evt.coordinator.decision.v2")
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.file.ends_with("assign.json"))
        .unwrap()
        .value;
    close["env"]["about"] = json!({"repo":"demo","issue":12});
    close["body"]["action"] = "closed".into();
    let m = Message::decode(
        &serde_json::to_vec(&close).unwrap(),
        hgl_ai_kit::Place::new("examples", 1),
    )
    .unwrap();
    let w = worker.clone();
    let bus = h.clone();
    let cleanup = tokio::spawn(async move { w.handle(bus.as_ref(), &m).await });
    for (called, _) in &signal {
        called.notified().await;
    }
    let late = json!({"repo":"demo","about":{"issue":12}});
    assert!(
        worker
            .check_open(h.as_ref(), &late, &Cancel::default())
            .await
            .is_err()
    );
    let unrelated = json!({"id":"20261218-111111-333333","status":"queued","host":"test-a","repo":"demo","about":{"issue":13}});
    worker.submit(h.as_ref(), unrelated).await.unwrap();
    for tx in done {
        tx.send_replace(true);
    }
    cleanup.await.unwrap().unwrap();
    for id in ids {
        let doc = get(h.as_ref(), id).await.unwrap();
        assert_eq!(doc.value["status"], "not-run");
        assert_eq!(doc.value["gone"], true);
    }
}
