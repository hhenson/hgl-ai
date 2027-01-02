//! Races between an old decision and another host's revision.
use super::*;

async fn linux_worker(site: &Site, local: &str, remote: &str) -> Worker {
    Worker::new(linux_lane(site, local, remote).await)
}

async fn linux_lane(site: &Site, local: &str, remote: &str) -> Lane {
    let mut cfg = site.worker.lane.cfg.clone();
    let peer = cfg.peers.values_mut().next().unwrap();
    peer.platform = Platform::Linux;
    peer.arch = "x86_64".into();
    peer.sdks.insert(remote.into());
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.arch = "x86_64".into();
    lane.exec = Arc::new(
        Local::new(
            lane.cfg.root.clone(),
            [(local.to_owned(), "fixture".to_owned())].into(),
            Default::default(),
        )
        .on_platform(Platform::Linux),
    );
    lane
}

fn sibling_landing(head: &str) -> Message {
    let mut event = landed(head);
    event.body["units"] = json!([
        {"unit":"next","platforms":["linux-x86_64"]},
        {"unit":"demo","platforms":["linux-x86_64"]}
    ]);
    event
}

#[tokio::test(start_paused = true)]
async fn a_queued_sibling_cannot_displace_the_owner_without_an_exact_recipe() {
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let current = linux_worker(&a, "other", "compiler").await;
    let lagging = linux_worker(&b, "compiler", "other").await;
    // Keep both submissions queued. Only the first consumer knows the SDK requirement.
    a.control("draining").await;
    b.control("draining").await;
    let head = "a".repeat(40);
    let dir = current.lane.cfg.root.join("placement").join(&head);
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("demo"),
        format!("{RECIPE}needs=['sdk:compiler']\n"),
    )
    .unwrap();
    let event = sibling_landing(&head);
    let sibling = next_id(&event, "next-linux-x86_64");
    let id = next_id(&event, "demo-linux-x86_64");
    let name = format!("doc.builder.artifact-owner.{id}");
    let h = a.h.as_ref();
    current.handle(a.h.clone(), &event).await.unwrap();
    let row = get(h, &sibling).await.unwrap().value;
    assert_eq!(row["host"], LINUX);
    assert_eq!(row["status"], "queued");
    let claim = h.doc_get(&name).await.unwrap().unwrap().value;
    assert_eq!(claim["host"], MAC);
    assert!(claim["submission"].is_null());
    lagging.handle(b.h.clone(), &event).await.unwrap();
    let claim = h.doc_get(&name).await.unwrap().unwrap().value;
    assert_eq!(claim["submission"]["host"], MAC);
    assert_eq!(get(h, &id).await.unwrap().value["status"], "queued");
    for worker in [&current, &lagging] {
        worker.quiesce();
        worker.drained().await;
    }
}

crate::integration_items!("src_service_tests_hosts_election.rs");

#[tokio::test(start_paused = true)]
async fn superseded_revision_can_neither_enqueue_nor_publish_no_builder() {
    for unsupported in [false, true] {
        let (memory, _) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let old = linux_worker(&a, "one", "two").await;
        let next = linux_worker(&b, "two", "one").await;
        a.control(if unsupported { "retired" } else { "draining" })
            .await;
        b.control("retired").await;
        let mut event = landed(&"a".repeat(40));
        event.body["units"][0]["platforms"] = json!(["linux-x86_64"]);
        let id = next_id(&event, "demo-linux-x86_64");
        let claim = format!("doc.builder.artifact-owner.{id}");
        let before_commit = memory.gate(&format!("put:{claim}"));
        let first = old.handle(a.h.clone(), &event);
        tokio::pin!(first);
        assert!(first.as_mut().now_or_never().is_none());
        before_commit.reached().await;
        a.control("retired").await;
        b.control("draining").await;
        let after_move = memory.gate(&format!("wrote:{claim}"));
        let second = next.handle(b.h.clone(), &event);
        tokio::pin!(second);
        assert!(second.as_mut().now_or_never().is_none());
        after_move.reached().await;
        before_commit.open();
        first.await.unwrap();
        assert!(a.h.doc_get(&key(&id)).await.unwrap().is_none());
        assert_eq!(
            a.h.doc_get(&claim).await.unwrap().unwrap().value["host"],
            MAC
        );
        assert!(old.active.lock().unwrap().is_empty());
        after_move.open();
        second.await.unwrap();
        let row = get(a.h.as_ref(), &id).await.unwrap().value;
        assert_eq!(row["host"], MAC);
        assert_eq!(row["status"], "queued");
        assert_eq!(
            memory
                .writes()
                .iter()
                .filter(|w| w.name == key(&id))
                .count(),
            1
        );
        next.quiesce();
        next.drained().await;
    }
}

#[tokio::test(start_paused = true)]
async fn shared_consumer_uses_peers_exact_revision_for_sdk_placement() {
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let old = linux_worker(&a, "one", "two").await;
    let current = linux_worker(&b, "two", "one").await;
    a.control("draining").await;
    fs::write(
        old.lane.cfg.installed_recipes("demo").join("demo"),
        format!("{RECIPE}needs=['sdk:two']\n"),
    )
    .unwrap();
    let dir = current.lane.cfg.root.join("placement").join("a".repeat(40));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("demo"), format!("{RECIPE}needs=['sdk:one']\n")).unwrap();
    current.reconcile_runs(b.h.clone()).await.unwrap();
    let mut body = ready(FIRST).body;
    body["purpose"] = "artifact".into();
    body.as_object_mut().unwrap().remove("issue");
    let op = memory.connect("operator");
    let ask = op.request(
        Draft::new("req.builder.run", body).v(2),
        op.clock().now() + chrono::Duration::seconds(30),
    );
    tokio::pin!(ask);
    assert!(ask.as_mut().now_or_never().is_none());
    let request = memory.stored().last().unwrap().decode().unwrap();
    for (worker, site) in [(&old, &a), (&current, &b)] {
        assert_eq!(
            worker
                .route(site.h.as_ref(), &request)
                .await
                .unwrap()
                .as_deref(),
            Some(LINUX)
        );
    }
    old.request(a.h.clone(), &request).await.unwrap();
    assert_eq!(
        get(a.h.as_ref(), FIRST).await.unwrap().value["status"],
        "queued"
    );
    old.quiesce();
    old.drained().await;
}

#[tokio::test(start_paused = true)]
async fn omitting_the_sole_step_keeps_the_generated_artifact_checks() {
    let (memory, _) = fleet();
    let mut site = Site::new(&memory, LINUX).await;
    site.set_judge(Some("hgl-ai")).await;
    site.control("draining").await;
    let dir = site
        .worker
        .lane
        .cfg
        .root
        .join("placement")
        .join("a".repeat(40));
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("demo"),
        format!(
            "{}needs=['sdk:compiler']\n",
            RECIPE.replace("repo='demo'", "repo='hgl-ai'")
        ),
    )
    .unwrap();
    let mut body = ready(FIRST).body;
    body["repo"] = "hgl-ai".into();
    body["purpose"] = "artifact".into();
    let mut old = site
        .worker
        .initial(site.h.as_ref(), FIRST, json!({"event":{"body":body}}));
    old["status"] = "not-run".into();
    old["planned"] = json!([
        "checks-contracts",
        "checks-units",
        "checks-literals",
        "lint"
    ]);
    site.h.doc_create(&key(FIRST), old.clone()).await.unwrap();
    assert!(
        site.worker
            .validate_local(site.h.as_ref(), &old["asked"], None, None)
            .await
            .is_err()
    );
    let mut msg = landed(&"a".repeat(40));
    msg.body = json!({"value":"lint"});
    let result = site
        .worker
        .again(site.h.clone(), &msg, &old, "without")
        .await
        .unwrap();
    let value = result.value.unwrap();
    let retry = get(site.h.as_ref(), field(&value, "id").unwrap())
        .await
        .unwrap()
        .value;
    assert_eq!(retry["status"], "queued");
    assert_eq!(retry["without"], "lint");
    site.worker.quiesce();
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn peer_cannot_submit_for_a_returning_owner() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    let mut event = landed(&"a".repeat(40));
    event.body["units"][0]["platforms"] = json!(["linux-x86_64"]);
    let id = next_id(&event, "demo-linux-x86_64");
    mac.worker.handle(mac.h.clone(), &event).await.unwrap();
    linux.control("handover").await;
    let read = memory.gate("get:doc.builder.control.host-a");
    let (replayed, ()) = tokio::join!(mac.worker.handle(mac.h.clone(), &event), async {
        read.reached().await;
        linux.control("draining").await;
        read.open();
    });
    replayed.unwrap();
    let name = format!("doc.builder.artifact-owner.{id}");
    let claim = mac.h.doc_get(&name).await.unwrap().unwrap().value;
    assert_eq!(claim["host"], LINUX);
    assert!(claim["submission"].is_null());
    assert!(mac.h.doc_get(&key(&id)).await.unwrap().is_none());
    linux.worker.handle(linux.h.clone(), &event).await.unwrap();
    assert_eq!(
        get(linux.h.as_ref(), &id).await.unwrap().value["host"],
        LINUX
    );
    linux.worker.quiesce();
    linux.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn replay_checks_the_submission_and_dispatches_a_lost_create_reply_once() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    site.control("draining").await;
    let mut event = landed(&"a".repeat(40));
    event.body["units"][0]["platforms"] = json!(["linux-x86_64"]);
    let id = next_id(&event, "demo-linux-x86_64");
    let name = format!("doc.builder.artifact-owner.{id}");
    memory.cut(&key(&id), 0);
    assert!(site.worker.handle(site.h.clone(), &event).await.is_err());
    let h = site.h.as_ref();
    let good = h.doc_get(&name).await.unwrap().unwrap().value;
    let mut bad = good.clone();
    bad["submission"]["host"] = MAC.into();
    owner::replace(h, &name, bad).await.unwrap();
    assert!(site.worker.handle(site.h.clone(), &event).await.is_err());
    assert!(h.doc_get(&key(&id)).await.unwrap().is_none());
    owner::replace(h, &name, good.clone()).await.unwrap();
    // Reproduce a write accepted by the hub but never acknowledged.
    h.doc_create(&key(&id), good["submission"].clone())
        .await
        .unwrap();
    assert!(site.worker.active.lock().unwrap().is_empty());
    site.worker
        .resume_artifacts(site.h.clone(), false)
        .await
        .unwrap();
    assert!(site.worker.active.lock().unwrap().contains_key(&id));
    site.worker.handle(site.h.clone(), &event).await.unwrap();
    assert_eq!(site.worker.active.lock().unwrap().len(), 1);
    assert_eq!(
        memory
            .writes()
            .iter()
            .filter(|d| d.name == key(&id))
            .count(),
        1
    );
    site.worker.quiesce();
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn a_committed_landing_supersedes_even_when_its_projection_failed() {
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let h = a.h.as_ref();
    let mut old = record(FIRST, "queued");
    old["purpose"] = "artifact".into();
    old["landing"] = 12.into();
    old["landing_seq"] = 1.into();
    h.doc_create(&key(FIRST), old).await.unwrap();

    let (mut event, id, claim) = away::landing();
    event.place.seq = 2;
    memory.cut(&key(&id), 0);
    assert!(a.worker.handle(a.h.clone(), &event).await.is_err());
    assert_eq!(away::doc(h, &claim).await["submission"]["status"], "queued");
    assert!(h.doc_get(&key(&id)).await.unwrap().is_none());

    let mut d = get(h, FIRST).await.unwrap();
    let cancel = Cancel::default();
    assert!(a.worker.claim(h, &mut d, &cancel).await.unwrap().is_none());
    let saved = get(h, FIRST).await.unwrap().value;
    assert_eq!(saved["status"], "not-run");
    assert_eq!(saved["superseded_by"], id);
    assert!(saved["taking_tree"].is_null());
}

#[tokio::test(start_paused = true)]
async fn a_new_landing_on_the_host_with_more_packages_waits_for_the_other_host() {
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let first = linux_worker(&a, "one", "two").await;
    let second = linux_worker(&b, "two", "one").await;
    let h = a.h.as_ref();
    let cancel = Cancel::default();
    let mut old = record(FIRST, "queued");
    old["purpose"] = "artifact".into();
    old["head"] = "b".repeat(40).into();
    old["landing"] = 12.into();
    old["landing_seq"] = 1.into();
    h.doc_create(&key(FIRST), old).await.unwrap();
    let mut old = get(h, FIRST).await.unwrap();
    // Pause A after it decided to start but before its running write.
    let announced = memory.gate(&format!("wrote:{}", key(FIRST)));
    let mut start = Box::pin(first.claim(h, &mut old, &cancel));
    assert!(start.as_mut().now_or_never().is_none());
    announced.reached().await;
    let running_write = memory.gate(&format!("put:{}", key(FIRST)));
    announced.open();
    assert!(start.as_mut().now_or_never().is_none());
    running_write.reached().await;

    // A sibling of the new version is on B, so placement prefers B.
    let head = "a".repeat(40);
    let mut sibling = record(SECOND, "queued");
    sibling["host"] = MAC.into();
    sibling["purpose"] = "artifact".into();
    sibling["unit"] = "extra".into();
    sibling["head"] = head.clone().into();
    h.doc_create(&key(SECOND), sibling).await.unwrap();
    let body = json!({"id":THIRD,"repo":"demo","unit":"demo","purpose":"artifact",
        "platform":"linux","arch":"x86_64","head":head});
    let host = first.select(h, &body, None, None).await.unwrap();
    assert_eq!(host.as_deref(), Some(MAC));
    let peer = b.h.as_ref();
    let mut next = second.initial(peer, THIRD, json!({"event":{"body":body}}));
    next["landing"] = 13.into();
    next["landing_seq"] = 2.into();
    peer.doc_create(&key(THIRD), next).await.unwrap();
    let mut next = get(peer, THIRD).await.unwrap();
    let free = second.slots.available_permits();
    let mut claim = Box::pin(second.claim(peer, &mut next, &cancel));
    assert!(claim.as_mut().now_or_never().is_none());
    let waiting = get(peer, THIRD).await.unwrap().value;
    assert_eq!(waiting["status"], "queued");
    assert_eq!(
        waiting["reason"],
        format!("waits for build {FIRST} of the same unit")
    );
    assert_eq!(second.slots.available_permits(), free);

    // A retry does not supersede the waiting landing. It queues behind
    // that landing even though the host has a free execution slot.
    const FOURTH: &str = "20261218-163500-4c2a22";
    let mut body = body;
    body["id"] = FOURTH.into();
    let mut retry = second.initial(peer, FOURTH, json!({"event":{"body":body}}));
    retry["landing"] = 13.into();
    retry["retry_of"] = FIRST.into();
    peer.doc_create(&key(FOURTH), retry).await.unwrap();
    let mut retry = get(peer, FOURTH).await.unwrap();
    let mut later = Box::pin(second.claim(peer, &mut retry, &cancel));
    assert!(later.as_mut().now_or_never().is_none());
    assert_eq!(
        get(peer, FOURTH).await.unwrap().value["reason"],
        format!(
            "waits for build {THIRD} of the same unit (queue order: artifact) (first by age at 20261218T010000Z)"
        )
    );
    assert_eq!(second.slots.available_permits(), free);

    running_write.open();
    let running = start.await.unwrap().unwrap();
    assert!(claim.as_mut().now_or_never().is_none());
    drop(running);
    old.value["status"] = "pass".into();
    first.save(h, &mut old).await.unwrap();
    // Poll the later waiter first when the peer ends.
    assert!(later.as_mut().now_or_never().is_none());
    let held = claim.await.unwrap().unwrap();
    assert_eq!(next.value["status"], "running");
    assert!(later.as_mut().now_or_never().is_none());
    next.value["status"] = "pass".into();
    second.save(peer, &mut next).await.unwrap();
    drop(held);
    assert!(later.await.unwrap().is_some());
    assert_eq!(retry.value["status"], "running");
}
