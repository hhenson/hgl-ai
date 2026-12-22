//! What another host reads about a failure names no path of this one.
use super::*;

#[tokio::test]
async fn a_failure_keeps_its_reason_and_not_its_local_path() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let h = p.connect("tester");
    // Reading a build's record fails with the path of the missing contracts.
    let missing = dir.path().join("no contracts here");
    let cfg = json!({"host":"test-a","root":dir.path(),"contracts":missing});
    let w = Worker::new(Lane::new(serde_json::from_value(cfg).unwrap()).unwrap());
    w.start(h.clone()).await.unwrap();
    let mut service = serve(h, &e, &w).await;
    let request = requests::custom(&p, &built);
    let reply = ask(&mut p, &mut service, "req.tester.run.v1", &request).await;
    assert_eq!(reply.state, State::Refused);
    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    let ended = events(&p, "evt.tester.not_run");
    assert_eq!(ended.len(), 1);
    for told in [
        reply.reason.as_deref().unwrap(),
        ended[0].body["reason"].as_str().unwrap(),
    ] {
        assert_eq!(
            told,
            "cannot check build documents: [path]: No such file or directory (os error 2)"
        );
    }
    let text = |m: &[u8]| String::from_utf8_lossy(m).into_owned();
    let root = dir.path().to_str().unwrap();
    assert!(
        p.hub
            .stored()
            .iter()
            .filter(|s| s.subject.starts_with("evt.tester."))
            .all(|s| !text(&s.bytes).contains(root))
    );
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn a_place_in_a_build_document_is_not_taken_for_a_path() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let builder = p.connect("builder");
    let name = format!(
        "doc.builder.build.{}",
        built["body"]["id"].as_str().unwrap()
    );
    let mut doc = builder.doc_get(&name).await.unwrap().unwrap();
    doc.value["unit"] = json!(["another"]);
    builder
        .doc_update(&name, doc.value, doc.revision)
        .await
        .unwrap();
    let (_w, mut service) = start(&p, &e, dir.path()).await;
    let request = requests::custom(&p, &built);
    let reply = ask(&mut p, &mut service, "req.tester.run.v1", &request).await;
    let reason = reply.reason.unwrap();
    assert!(
        reason.starts_with("invalid build document: document/unit: "),
        "{reason}"
    );
    server.abort();
}
