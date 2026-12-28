use super::*;

async fn placed(two: &Two) -> (Message, String) {
    let build = two.example("doc.builder.build.v2", "ready-placed.json");
    let id = field(&build, "id").unwrap();
    let mut event = two.example("evt.builder.built.v2", "ready-worker.json");
    event["env"]["about"] = build["asked"]["request"]["env"]["about"].clone();
    event["env"]["about"]["ask"] = build["asked"]["request"]["env"]["id"].clone();
    event["body"] = build.clone();
    for k in ["asked", "ready_placement"] {
        event["body"].as_object_mut().unwrap().remove(k);
    }
    let m = message(&event);
    let run = next_id(&m, id);
    two.p
        .connect("builder")
        .doc_create(&format!("{}{id}", lane::BUILDS), build)
        .await
        .unwrap();
    (m, run)
}

#[tokio::test(start_paused = true)]
async fn a_placed_ready_stays_on_the_build_mac_even_when_another_mac_gets_the_event_first() {
    let mut two = Two::new();
    let (a, other) = two.tester("host-a", mac(), &[("host-b", mac())]);
    let (b, local) = two.tester("host-b", mac(), &[("host-a", mac())]);
    let (m, id) = placed(&two).await;
    other.jobs.handle(a.as_ref(), &m).await.unwrap();
    let saved = get(a.as_ref(), &id).await.unwrap();
    assert_eq!(saved.value["host"], "host-b");
    assert_eq!(saved.value["builder"], "host-b");
    assert_eq!(saved.value["status"], "queued");
    local.jobs.handle(b.as_ref(), &m).await.unwrap();
    assert_eq!(get(b.as_ref(), &id).await.unwrap().revision, saved.revision);
    let build = local.jobs.build_of(b.as_ref(), &saved.value).await.unwrap();
    assert!(other.jobs.build_of(a.as_ref(), &saved.value).await.is_err());
    let mut ordinary = build.clone();
    ordinary.as_object_mut().unwrap().remove("ready_placement");
    assert_ne!(
        crate::admit::identity(&saved.value, &build).unwrap(),
        crate::admit::identity(&saved.value, &ordinary).unwrap()
    );
}

#[tokio::test(start_paused = true)]
async fn a_placed_ready_missing_its_tester_is_fenced_once_after_grace() {
    let mut two = Two::new();
    let (a, first) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
    let (c, second) = two.tester("host-c", mac(), &[("host-b", mac())]);
    let (m, id) = placed(&two).await;
    first.jobs.handle(a.as_ref(), &m).await.unwrap();
    let name = key(&id);
    let saved = get(a.as_ref(), &id).await.unwrap();
    assert_eq!(saved.value["host"], "host-b");
    let advance = |s| two.p.clock.advance(chrono::Duration::seconds(s));
    advance(299);
    first.jobs.rescue_one(a.as_ref(), &name).await.unwrap();
    assert_eq!(get(a.as_ref(), &id).await.unwrap().revision, saved.revision);
    advance(1);
    let (x, y) = tokio::join!(
        first.jobs.rescue_one(a.as_ref(), &name),
        second.jobs.rescue_one(c.as_ref(), &name)
    );
    x.unwrap();
    y.unwrap();
    let fenced = get(b.as_ref(), &id).await.unwrap();
    assert_eq!(fenced.value["ready_rebuild"], true);
    assert_eq!(fenced.value["status"], "not-run");
    for k in ["host", "build", "builder", "asked"] {
        assert_eq!(fenced.value[k], saved.value[k]);
    }
    let mut pass: Summary = serde_json::from_value(saved.value).unwrap();
    pass.status = BuildStatus::Pass;
    assert!(
        owner
            .jobs
            .conclude(b.as_ref(), &id, &Ok(pass))
            .await
            .unwrap()
    );
    owner.jobs.handle(b.as_ref(), &m).await.unwrap();
    second.jobs.rescue_one(c.as_ref(), &name).await.unwrap();
    assert_eq!(
        get(b.as_ref(), &id).await.unwrap().revision,
        fenced.revision
    );
    let mut again = two.example("req.tester.again.v1", "coordinator.json");
    again["body"]["id"] = id.into();
    let reply = owner.request(&ctx(&b), &message(&again)).await;
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("rebuild"));
}

#[tokio::test(start_paused = true)]
async fn a_placed_ready_heartbeat_extends_grace_and_a_concurrent_result_beats_the_fence() {
    let mut two = Two::new();
    let (a, peer) = two.tester("host-a", mac(), &[("host-b", mac())]);
    let (b, owner) = two.tester("host-b", mac(), &[("host-a", mac())]);
    let (m, id) = placed(&two).await;
    owner.jobs.handle(b.as_ref(), &m).await.unwrap();
    let name = key(&id);
    let sign = "doc.tester.alive.host-b";
    let advance = |s| two.p.clock.advance(chrono::Duration::seconds(s));
    advance(299);
    b.doc_create(sign, json!({"at":utc_stamp(b.clock().now()),"every_s":60}))
        .await
        .unwrap();
    advance(479);
    peer.jobs.rescue_one(a.as_ref(), &name).await.unwrap();
    let mut saved = get(b.as_ref(), &id).await.unwrap();
    assert_eq!(saved.value["status"], "queued");
    advance(1);
    let gate = two.p.hub.gate(&format!("put:{name}"));
    let (fence, ()) = tokio::join!(peer.jobs.rescue_one(a.as_ref(), &name), async {
        gate.reached().await;
        saved.value["status"] = "pass".into();
        b.doc_update(&name, saved.value, saved.revision)
            .await
            .unwrap();
        gate.open();
    });
    fence.unwrap();
    let row = get(b.as_ref(), &id).await.unwrap();
    assert_eq!(row.value["status"], "pass");
    assert!(row.value["ready_rebuild"].is_null());
}

#[tokio::test(start_paused = true)]
async fn a_closed_ready_never_asks_for_a_rebuild() {
    let mut two = Two::new();
    let (a, peer) = two.tester("host-a", mac(), &[("host-b", mac())]);
    let (m, id) = placed(&two).await;
    peer.jobs.handle(a.as_ref(), &m).await.unwrap();
    let t = task(&get(a.as_ref(), &id).await.unwrap().value).unwrap();
    closing::close(a.as_ref(), &t, 42).await.unwrap();
    two.p.clock.advance(chrono::Duration::seconds(300));
    peer.jobs.rescue_one(a.as_ref(), &key(&id)).await.unwrap();
    let row = get(a.as_ref(), &id).await.unwrap();
    assert_eq!(row.value["not_run_cause"], "ended");
    assert!(row.value["ready_rebuild"].is_null());
}
