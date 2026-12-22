//! A builder's document selects no run until it fits the builder's contract.
use super::*;

const DOC: &str = "doc.builder.build.";

/// A second unit's artifact beside the packed one, changed by `edit`.
async fn artifact(p: &Player, built: &Value, id: &str, edit: impl Fn(&mut Value)) -> String {
    let builder = p.connect("builder");
    let first = format!("{DOC}{}", built["body"]["id"].as_str().unwrap());
    let mut doc = builder.doc_get(&first).await.unwrap().unwrap().value;
    doc["id"] = id.into();
    doc["purpose"] = "artifact".into();
    doc["base_sha"] = doc["head"].clone();
    edit(&mut doc);
    let name = format!("{DOC}{id}");
    builder.doc_create(&name, doc).await.unwrap();
    name
}

fn tick(p: &Player) -> Value {
    let mut tick = fixture(p, "evt.scheduler.tick.v1", "slot.json");
    tick["body"]["schedule"] = "nightly".into();
    tick
}

#[tokio::test]
async fn a_night_leaves_out_documents_that_do_not_fit_the_contract() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let good = "20261219-110000-abcdef";
    artifact(&p, &built, good, |_| {}).await;
    // Each is newer than the good one, and would take a unit's night.
    artifact(&p, &built, "20261219-120000-000001", |d| {
        d.as_object_mut().unwrap().remove("asked");
        d["started_at"] = "20261219T120000Z".into();
    })
    .await;
    artifact(&p, &built, "20261219-120000-000002", |d| {
        d["id"] = good.into();
        d["started_at"] = "20261219T120001Z".into();
    })
    .await;
    artifact(&p, &built, "20261219-120000-000003", |d| {
        d["unit"] = json!(["another"]);
    })
    .await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let tick = tick(&p);
    deliver(&mut p, &mut service, "evt.scheduler.tick.v1", &tick).await;
    w.drained().await;
    let verdicts = events(&p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 1, "{:?}", events(&p, "evt.tester.not_run"));
    assert_eq!(verdicts[0].body["build"], good);
    assert_eq!(events(&p, "evt.tester.run").len(), 2);
    server.abort();
}

#[tokio::test]
async fn a_malformed_document_gives_no_verdict_to_a_request_or_an_event() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let builder = p.connect("builder");
    let name = format!("{DOC}{}", built["body"]["id"].as_str().unwrap());
    let mut doc = builder.doc_get(&name).await.unwrap().unwrap();
    doc.value.as_object_mut().unwrap().remove("asked");
    builder
        .doc_update(&name, doc.value, doc.revision)
        .await
        .unwrap();
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let request = requests::custom(&p, &built);
    let reply = ask(&mut p, &mut service, "req.tester.run.v1", &request).await;
    assert_eq!(reply.state, State::Refused);
    let reason = reply.reason.unwrap();
    assert!(reason.starts_with("invalid build document"), "{reason}");
    assert!(events(&p, "evt.tester.run").is_empty());

    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    let refused = events(&p, "evt.tester.not_run");
    assert_eq!(refused.len(), 1);
    let reason = refused[0].body["reason"].as_str().unwrap();
    assert!(reason.starts_with("invalid build document"), "{reason}");
    assert!(events(&p, "evt.tester.verdict").is_empty());
    server.abort();
}
