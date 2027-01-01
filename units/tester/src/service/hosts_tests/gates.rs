use super::*;

async fn published(two: &Two) -> (Doc, Message) {
    let mut b = two.example("doc.builder.build.v2", "gate-test-plan.json");
    let id = field(&b, "id").unwrap().to_owned();
    let mut about = b["asked"]["request"]["env"]["about"].clone();
    about["ask"] = b["asked"]["request"]["env"]["id"].clone();
    let mut body = b.clone();
    body.as_object_mut().unwrap().remove("asked");
    let builder = two.p.connect("builder");
    two.p
        .clock
        .set(crate::parse_stamp("20261223T101500Z").unwrap());
    builder
        .publish(
            Draft::new("evt.builder.built", body)
                .v(2)
                .id(format!("result-{id}"))
                .about(serde_json::from_value(about).unwrap()),
        )
        .await
        .unwrap();
    let m = two.p.hub.stored().pop().unwrap().decode().unwrap();
    let name = format!("{}{id}", lane::BUILDS);
    b["published"] = true.into();
    builder.doc_create(&name, b).await.unwrap();
    (builder.doc_get(&name).await.unwrap().unwrap(), m)
}

#[tokio::test(start_paused = true)]
async fn returning_tester_claims_expired_gate_with_original_scope_and_cancellation() {
    let mut two = Two::new();
    let (a, other) = two.tester("test-a", mac(), &[("test-b", linux())]);
    let (doc, m) = published(&two).await;
    other.jobs.handle(a.as_ref(), &m).await.unwrap();
    other
        .jobs
        .restore_gate(a.as_ref(), &doc, &BTreeSet::new())
        .await
        .unwrap();
    assert!(records(a.as_ref()).await.unwrap().is_empty());
    two.p.clock.advance(chrono::Duration::days(15));
    two.p.hub.remove(&m.place);
    let build = field(&doc.value, "id").unwrap();
    let reason = "ended: the gate failed on macos-arm64";
    two.p
        .connect("lander")
        .doc_create(
            &format!("doc.lander.cancel.{build}"),
            json!({"id":build,"reason":reason}),
        )
        .await
        .unwrap();
    let (h, back) = two.tester("test-b", linux(), &[("test-a", mac())]);
    let rows = h.doc_watch_all(PREFIX).await.unwrap();
    back.jobs.start(h.clone()).await.unwrap();
    let done = rows
        .filter(|row| std::future::ready(row.as_ref().unwrap().value["published"] == true))
        .next()
        .await
        .unwrap()
        .unwrap()
        .value;
    back.jobs.shutdown().await;
    assert_eq!(done["host"], "test-b");
    assert_eq!(done["status"], "not-run");
    assert_eq!(done["reason"], reason);
    assert_eq!(done["about"], json!(m.env.about));
    assert_eq!(done["asked"]["event"]["id"], m.env.id);
    assert_eq!(done["asked"]["event"]["build"], build);
    assert_eq!(done["test_plan"], doc.value["test_plan"]);
    assert_eq!(records(h.as_ref()).await.unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn gate_recovery_and_delivery_share_one_claim_even_without_a_capable_peer() {
    for here in [linux(), mac()] {
        let mut two = Two::new();
        let (h, t) = two.tester("test-a", here, &[]);
        let (doc, m) = published(&two).await;
        let claimed = BTreeSet::new();
        let restore = || t.jobs.restore_gate(h.as_ref(), &doc, &claimed);
        let id = next_id(&m, field(&m.body, "id").unwrap());
        let gate = two.p.hub.gate(&format!("create:{}", key(&id)));
        let (first, second) = tokio::join!(restore(), async {
            gate.reached().await;
            gate.open();
            t.jobs.handle(h.as_ref(), &m).await
        });
        first.unwrap();
        second.unwrap();
        two.p.hub.remove(&m.place);
        restore().await.unwrap();
        let runs = records(h.as_ref()).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["id"], id);
        assert_eq!(runs[0]["host"], "test-a");
    }
}

#[tokio::test(start_paused = true)]
async fn expiry_alone_never_finishes_a_gate_or_authorizes_an_unpublished_build() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let (doc, m) = published(&two).await;
    two.p.clock.advance(chrono::Duration::days(30));
    two.p.hub.remove(&m.place);
    let claimed = BTreeSet::new();
    for (field, value) in [
        ("published", json!(false)),
        ("purpose", json!("ready")),
        ("status", json!("fail")),
        ("test", Value::Null),
        ("compile_only", json!({})),
    ] {
        let mut other = doc.clone();
        other.value[field] = value;
        t.jobs
            .restore_gate(h.as_ref(), &other, &claimed)
            .await
            .unwrap();
    }
    assert!(records(h.as_ref()).await.unwrap().is_empty());
    t.jobs
        .restore_gate(h.as_ref(), &doc, &claimed)
        .await
        .unwrap();
    let before = records(h.as_ref()).await.unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0]["status"], "queued");
    t.jobs.handle(h.as_ref(), &m).await.unwrap();
    assert_eq!(records(h.as_ref()).await.unwrap(), before);
}
