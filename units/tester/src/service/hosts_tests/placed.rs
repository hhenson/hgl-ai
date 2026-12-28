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
#[tokio::test(start_paused = true)]
async fn a_placed_ready_republished_later_keeps_the_fenced_run() {
    let mut two = Two::new();
    let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (mut m, id) = placed(&two).await;
    peer.jobs.handle(a.as_ref(), &m).await.unwrap();
    two.p.clock.advance(chrono::Duration::days(2));
    peer.jobs.rescue_one(a.as_ref(), &key(&id)).await.unwrap();
    let before = get(a.as_ref(), &id).await.unwrap();
    assert_eq!(before.value["ready_rebuild"], true);
    m.env.time += chrono::Duration::days(2);
    assert_ne!(id, next_id(&m, field(&m.body, "id").unwrap()));
    peer.jobs.handle(a.as_ref(), &m).await.unwrap();
    assert_eq!(a.doc_keys(PREFIX).await.unwrap(), vec![key(&id)]);
    assert_eq!(
        get(a.as_ref(), &id).await.unwrap().revision,
        before.revision
    );
}

#[tokio::test(start_paused = true)]
async fn a_placed_ready_queued_only_by_a_peer_starts_on_the_owner_watch() {
    let mut two = Two::new();
    let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
    let (m, id) = placed(&two).await;
    owner.jobs.start(b.clone()).await.unwrap();
    owner.jobs.finish_discovery().await;
    let started = two.p.hub.gate(&format!("put:{}", key(&id)));
    peer.jobs.handle(a.as_ref(), &m).await.unwrap();
    started.reached().await;
    assert!(owner.jobs.active.lock().unwrap().contains_key(&id));
    started.open();
    owner.jobs.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_placed_ready_closed_during_the_second_expiry_check_stays_closed() {
    let mut two = Two::new();
    let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (m, id) = placed(&two).await;
    peer.jobs.handle(a.as_ref(), &m).await.unwrap();
    let t = task(&get(a.as_ref(), &id).await.unwrap().value).unwrap();
    two.p.clock.advance(chrono::Duration::seconds(300));
    let name = key(&id);
    let build = two.p.hub.gate(&format!(
        "get:{}{}",
        lane::BUILDS,
        field(&m.body, "id").unwrap()
    ));
    let (rescued, ()) = tokio::join!(peer.jobs.rescue_one(a.as_ref(), &name), async {
        build.reached().await;
        let last = two.p.hub.gate("get:doc.tester.alive.host-b");
        build.open();
        last.reached().await;
        let mut close = two.example("evt.coordinator.decision.v2", "assign.json");
        close["env"]["about"] = t.clone();
        close["body"]["action"] = "closed".into();
        peer.jobs
            .handle(a.as_ref(), &message(&close))
            .await
            .unwrap();
        closing::open_again(a.as_ref(), &t, 2).await.unwrap();
        last.open();
    });
    rescued.unwrap();
    let row = get(a.as_ref(), &id).await.unwrap().value;
    assert_eq!(row["closed"], true);
    assert!(row["ready_rebuild"].is_null());
}

#[tokio::test(start_paused = true)]
async fn a_placed_ready_fence_excludes_another_retry_of_the_original() {
    let mut two = Two::new();
    let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
    let (m, id) = placed(&two).await;
    owner.jobs.handle(b.as_ref(), &m).await.unwrap();
    amend(b.as_ref(), &id, |r| {
        r["status"] = "not-run".into();
        Ok(true)
    })
    .await
    .unwrap();
    let mut again = two.example("req.tester.again.v1", "coordinator.json");
    again["body"]["id"] = id.into();
    let retry = owner.request(&ctx(&b), &message(&again)).await;
    let next = retry.value.unwrap()["id"].as_str().unwrap().to_owned();
    let mut concurrent = get(b.as_ref(), &next).await.unwrap().value;
    concurrent["id"] = OLD.into();
    b.doc_create(&key(OLD), concurrent.clone()).await.unwrap();
    two.p.clock.advance(chrono::Duration::seconds(300));
    peer.jobs.rescue_one(a.as_ref(), &key(&next)).await.unwrap();
    assert_eq!(
        get(b.as_ref(), &next).await.unwrap().value["ready_rebuild"],
        true
    );
    again["env"]["id"] = "later-retry".into();
    let blocked = owner.request(&ctx(&b), &message(&again)).await;
    assert_eq!(blocked.state, State::Refused);
    let mut borrower = concurrent.clone();
    borrower["build"] = "20261228-060000-abcdef".into();
    borrower["asked"]["event"]["ask"] = "another-ask".into();
    assert!(!owner.jobs.fenced(b.as_ref(), &borrower).await.unwrap());
    let mut pass: Summary = serde_json::from_value(concurrent).unwrap();
    pass.status = BuildStatus::Pass;
    owner
        .jobs
        .conclude(b.as_ref(), OLD, &Ok(pass))
        .await
        .unwrap();
    assert_eq!(
        get(b.as_ref(), OLD).await.unwrap().value["status"],
        "not-run"
    );
}
