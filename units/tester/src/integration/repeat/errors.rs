//! What another host reads about a failure names no path of this one.
use super::*;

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
