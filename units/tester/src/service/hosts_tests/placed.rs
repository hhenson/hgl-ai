use super::*;
use hgl_ai_kit::hub::memory::Gate;

async fn placed(two: &Two) -> (Message, String) {
    let build = two.example("doc.builder.build.v2", "ready-placed.json");
    built(two, build).await
}

async fn built(two: &Two, build: Value) -> (Message, String) {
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
    peer.jobs.close_task(a.as_ref(), &t, 42).await.unwrap();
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
    let (_, id) = not_run_once(&two, &owner, &b).await;
    let (request, next) = again(&two, &id, "first-retry");
    let host = peer.request_host(&ctx(&a), &request).await.unwrap();
    assert_eq!(host.as_deref(), Some("host-b"));
    accepts(&owner, &b, &request).await;
    let mut concurrent = get(b.as_ref(), &next).await.unwrap().value;
    concurrent["id"] = OLD.into();
    b.doc_create(&key(OLD), concurrent.clone()).await.unwrap();
    two.p.clock.advance(chrono::Duration::seconds(300));
    peer.jobs.rescue_one(a.as_ref(), &key(&next)).await.unwrap();
    assert_eq!(
        get(b.as_ref(), &next).await.unwrap().value["ready_rebuild"],
        true
    );
    let original = get(a.as_ref(), &id).await.unwrap().value;
    assert!(original["ready_rebuild"].is_null());
    let (later, _) = again(&two, &id, "later-retry");
    let blocked = owner.request(&ctx(&b), &later).await;
    assert_eq!(blocked.state, State::Refused);
    refuses_here(&peer, &a, &later, "rebuild").await;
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
    replace_build(&two, &original["build"], "ready_run", &next).await;
    refuses_here(&peer, &a, &later, "rebuild").await;
}

#[tokio::test(start_paused = true)]
async fn a_replaced_build_alone_keeps_a_retry_local() {
    let mut two = Two::new();
    let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
    let (_, id) = not_run_once(&two, &owner, &b).await;
    let original = get(a.as_ref(), &id).await.unwrap().value;
    replace_build(&two, &original["build"], "override", "fresh-build").await;
    let (later, _) = again(&two, &id, "later-retry");
    refuses_here(&peer, &a, &later, "build replaced").await;
}

async fn refuses_here(peer: &Tester, h: &Bus, m: &Message, reason: &str) {
    let before = h.doc_keys(PREFIX).await.unwrap();
    assert!(m.env.host.is_none());
    assert_eq!(peer.request_host(&ctx(h), m).await.unwrap(), None);
    let reply = peer.request(&ctx(h), m).await;
    assert_eq!(reply.state, State::Refused);
    let why = reply.reason.unwrap();
    assert!(why.contains(reason), "{why}");
    assert_eq!(h.doc_keys(PREFIX).await.unwrap(), before);
}

async fn replace_build(two: &Two, id: &Value, link: &str, run: &str) {
    let builder = two.p.connect("builder");
    let name = format!("{}{}", lane::BUILDS, id.as_str().unwrap());
    let mut made = builder.doc_get(&name).await.unwrap().unwrap();
    made.value["replaced"] = json!({"by":"20261228-070000-abcdef",link:run});
    builder
        .doc_update(&name, made.value, made.revision)
        .await
        .unwrap();
}

/// Two asks have one pack, and its tester is away. The builder has already put another
/// build in the place of the first one when the second is looked at.
#[tokio::test(start_paused = true)]
async fn a_build_replaced_for_its_own_ask_alone_does_not_end_the_run_of_a_borrower() {
    let cases = [
        ("another-ask", "ready_run", true),
        ("another-ask", "override", false),
        ("ask-ready-placed", "ready_run", false),
    ];
    for (ask, link, counts) in cases {
        let mut two = Two::new();
        let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
        let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
        let (m, first) = placed(&two).await;
        let mut borrower = m.body.clone();
        for k in ["asked", "ready_placement"] {
            borrower[k] = two.example("doc.builder.build.v2", "ready-placed.json")[k].clone();
        }
        borrower["reused"] = json!({"from":m.body["id"],"host":"host-b","how":"pass"});
        borrower["id"] = "20261228-060000-abcdef".into();
        borrower["asked"]["request"]["env"]["id"] = ask.into();
        let (other, second) = built(&two, borrower).await;
        for m in [&m, &other] {
            peer.jobs.handle(a.as_ref(), m).await.unwrap();
        }
        two.p.clock.advance(chrono::Duration::seconds(300));
        peer.jobs
            .rescue_one(a.as_ref(), &key(&first))
            .await
            .unwrap();
        let fenced = get(a.as_ref(), &first).await.unwrap().value;
        assert_eq!(fenced["ready_rebuild"], true);
        replace_build(&two, &m.body["id"], link, &first).await;

        let row = get(b.as_ref(), &second).await.unwrap().value;
        let build = owner.jobs.build_of(b.as_ref(), &row).await;
        assert_eq!(build.is_ok(), counts, "{ask}: {build:?}");
        peer.jobs
            .rescue_one(a.as_ref(), &key(&second))
            .await
            .unwrap();
        let row = get(a.as_ref(), &second).await.unwrap().value;
        assert_eq!(row["status"], "not-run");
        assert_eq!(row["ready_rebuild"] == true, counts, "{ask}: {row}");
    }
}

const RETRY: &str = "20261218-172241-4b5c6d";

/// Two requests for the same not-run test left two live retries.
async fn two_retries(two: &Two, owner: &Tester, h: &Bus) -> Value {
    let (m, id) = placed(two).await;
    owner.jobs.handle(h.as_ref(), &m).await.unwrap();
    let first = end_without_result(h, &id).await;
    for next in [OLD, RETRY] {
        let mut run = plan::repeat(h.as_ref(), "host-b", next, &first);
        run["retry_of"] = first["id"].clone();
        h.doc_create(&key(next), run).await.unwrap();
    }
    first
}

async fn passes(owner: &Tester, h: &Bus, id: &str) {
    let row = get(h.as_ref(), id).await.unwrap().value;
    let mut pass: Summary = serde_json::from_value(row).unwrap();
    pass.status = BuildStatus::Pass;
    owner.jobs.finish(h.as_ref(), id, &Ok(pass)).await.unwrap();
}

fn verdicts(two: &Two) -> usize {
    let kinds = ["evt.tester.verdict", "note.test"];
    let sent = two.p.hub.stored().into_iter();
    sent.filter(|m| kinds.contains(&m.decode().unwrap().env.kind.as_str()))
        .count()
}

#[tokio::test(start_paused = true)]
async fn a_placed_ready_retry_that_settles_excludes_the_fence_of_another() {
    let mut two = Two::new();
    let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
    two_retries(&two, &owner, &b).await;
    two.p.clock.advance(chrono::Duration::seconds(300));
    // The result is checked against the fence and not written yet.
    let settles = two.p.hub.gate(&format!("put:{}", key(RETRY)));
    let ((), ()) = tokio::join!(passes(&owner, &b, RETRY), async {
        settles.reached().await;
        peer.jobs.rescue_one(a.as_ref(), &key(OLD)).await.unwrap();
        settles.open();
    });
    let rows = [OLD, RETRY].map(|id| get(b.as_ref(), id));
    let [other, settled] = futures::future::join_all(rows).await.try_into().unwrap();
    assert_eq!(settled.unwrap().value["status"], "pass");
    let other = other.unwrap().value;
    assert_eq!(other["status"], "not-run");
    assert!(other["ready_rebuild"].is_null());
    assert_eq!(verdicts(&two), 2);
}

#[tokio::test(start_paused = true)]
async fn a_placed_ready_fence_under_way_excludes_the_result_of_another_retry() {
    let mut two = Two::new();
    let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
    two_retries(&two, &owner, &b).await;
    two.p.clock.advance(chrono::Duration::seconds(300));
    let fences = two.p.hub.gate(&format!("put:{}", key(OLD)));
    let name = key(OLD);
    let (fenced, ()) = tokio::join!(peer.jobs.rescue_one(a.as_ref(), &name), async {
        fences.reached().await;
        passes(&owner, &b, RETRY).await;
        fences.open();
    });
    fenced.unwrap();
    let old = get(b.as_ref(), OLD).await.unwrap().value;
    assert_eq!(old["ready_rebuild"], true);
    let retry = get(b.as_ref(), RETRY).await.unwrap().value;
    assert_eq!(retry["status"], "not-run");
    assert_eq!(verdicts(&two), 0);
}

#[tokio::test(start_paused = true)]
async fn a_restart_withholds_a_saved_result_of_a_fenced_placed_ready() {
    let mut two = Two::new();
    let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
    two_retries(&two, &owner, &b).await;
    two.p.clock.advance(chrono::Duration::seconds(300));
    peer.jobs.rescue_one(a.as_ref(), &key(OLD)).await.unwrap();
    // As an older tester could leave it.
    amend(b.as_ref(), RETRY, |r| {
        r["status"] = "pass".into();
        Ok(true)
    })
    .await
    .unwrap();
    owner.jobs.recover(b.as_ref(), RETRY).await.unwrap();
    let retry = get(b.as_ref(), RETRY).await.unwrap().value;
    assert_eq!(retry["published"], true);
    assert!(field(&retry, "reason").unwrap().starts_with("withheld: "));
    assert_eq!(verdicts(&two), 0);
}

fn closes(two: &Two, t: &Value) -> Message {
    let mut close = two.example("evt.coordinator.decision.v2", "assign.json");
    close["env"]["about"] = t.clone();
    close["body"]["action"] = "closed".into();
    message(&close)
}

/// A worker that goes on beside the test.
fn rescues(peer: &Tester, h: &Bus, name: &str) -> tokio::task::JoinHandle<Result<()>> {
    let (w, h, name) = (peer.jobs.clone(), h.clone(), name.to_owned());
    tokio::spawn(async move { w.rescue_one(h.as_ref(), &name).await })
}
fn handles(peer: &Tester, h: &Bus, m: &Message) -> tokio::task::JoinHandle<Result<()>> {
    let (w, h, m) = (peer.jobs.clone(), h.clone(), m.clone());
    tokio::spawn(async move { w.handle(h.as_ref(), &m).await })
}

/// Hold the closer at its first look for claims with, or without, the tombstone.
async fn closing_at(two: &Two, h: &Bus, t: &Value, gate: Gate, over: bool) -> Gate {
    let mut gate = gate;
    loop {
        gate.reached().await;
        let doc = h.doc_get(&closing::closed(t)).await.unwrap();
        if doc.is_some_and(|d| d.value["at"].is_u64()) == over {
            return gate;
        }
        let next = two.p.hub.gate(&format!("newest:{PREFIX}"));
        gate.open();
        gate = next;
    }
}

#[tokio::test(start_paused = true)]
async fn a_closure_of_one_tester_beats_the_fence_that_another_is_writing() {
    let mut two = Two::new();
    let (a, rescuer) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (c, closer) = two.tester("host-c", linux(), &[("host-b", mac())]);
    let (m, id) = placed(&two).await;
    rescuer.jobs.handle(a.as_ref(), &m).await.unwrap();
    let t = task(&get(a.as_ref(), &id).await.unwrap().value).unwrap();
    two.p.clock.advance(chrono::Duration::seconds(300));
    let fences = two.p.hub.gate(&format!("put:{}", key(&id)));
    let rescue = rescues(&rescuer, &a, &key(&id));
    fences.reached().await;
    let looks = two.p.hub.gate(&format!("newest:{PREFIX}"));
    let close = handles(&closer, &c, &closes(&two, &t));
    let looks = closing_at(&two, &a, &t, looks, true).await;
    fences.open();
    rescue.await.unwrap().unwrap();
    looks.open();
    close.await.unwrap().unwrap();
    let row = get(a.as_ref(), &id).await.unwrap().value;
    assert_eq!(row["closed"], true);
    assert!(row["ready_rebuild"].is_null(), "{row}");
}

/// The closer has looked for claims, and one is made and expires before the tombstone.
#[tokio::test(start_paused = true)]
async fn a_closure_looks_again_when_a_fence_came_before_its_tombstone() {
    let mut two = Two::new();
    let (a, rescuer) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (c, closer) = two.tester("host-c", linux(), &[("host-b", mac())]);
    let (m, id) = placed(&two).await;
    let t = closing::decided(&m).unwrap();
    let tombstone = two.p.hub.gate(&format!("create:{}", closing::closed(&t)));
    let close = handles(&closer, &c, &closes(&two, &t));
    tombstone.reached().await;
    rescuer.jobs.handle(a.as_ref(), &m).await.unwrap();
    two.p.clock.advance(chrono::Duration::seconds(300));
    let fences = two.p.hub.gate(&format!("put:{}", key(&id)));
    let rescue = rescues(&rescuer, &a, &key(&id));
    fences.reached().await;
    tombstone.open();
    close.await.unwrap().unwrap();
    fences.open();
    rescue.await.unwrap().unwrap();
    let row = get(a.as_ref(), &id).await.unwrap().value;
    assert_eq!(row["closed"], true);
    assert!(row["ready_rebuild"].is_null(), "{row}");
}

#[tokio::test(start_paused = true)]
async fn a_closure_leaves_a_claim_made_after_the_task_was_given_out_again() {
    // The task is given out again after the tombstone, or before it.
    for over in [true, false] {
        let mut two = Two::new();
        let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
        let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
        let (c, closer) = two.tester("host-c", linux(), &[("host-b", mac())]);
        let (m, id) = placed(&two).await;
        let t = closing::decided(&m).unwrap();
        let looks = two.p.hub.gate(&format!("newest:{PREFIX}"));
        let close = handles(&closer, &c, &closes(&two, &t));
        let looks = closing_at(&two, &a, &t, looks, over).await;
        closing::open_again(a.as_ref(), &t, 2).await.unwrap();
        peer.jobs.handle(a.as_ref(), &m).await.unwrap();
        looks.open();
        close.await.unwrap().unwrap();
        assert!(!closing::is_closed(a.as_ref(), &t).await.unwrap());
        assert!(get(a.as_ref(), &id).await.unwrap().value["closed"].is_null());
        passes(&owner, &b, &id).await;
        assert_eq!(get(a.as_ref(), &id).await.unwrap().value["status"], "pass");
    }
}

#[tokio::test(start_paused = true)]
async fn a_placed_ready_closed_while_its_owner_was_away_never_starts() {
    let mut two = Two::new();
    let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
    let (m, id) = placed(&two).await;
    peer.jobs.handle(a.as_ref(), &m).await.unwrap();
    let t = closing::decided(&m).unwrap();
    // The closer stops between the claim and the tombstone, and is given the event again.
    let close = closes(&two, &t);
    two.p.hub.cut(&closing::closed(&t), 0);
    assert!(peer.jobs.handle(a.as_ref(), &close).await.is_err());
    assert!(!closing::is_closed(a.as_ref(), &t).await.unwrap());
    peer.jobs.handle(a.as_ref(), &close).await.unwrap();
    assert!(closing::is_closed(a.as_ref(), &t).await.unwrap());
    closing::open_again(a.as_ref(), &t, 2).await.unwrap();
    assert_eq!(get(a.as_ref(), &id).await.unwrap().value["closed"], true);
    let begun = owner.jobs.begin(b.as_ref(), &id, None).await;
    assert_eq!(begun.unwrap_err().to_string(), "ended");

    owner.jobs.start(b.clone()).await.unwrap();
    let mut rows = b.doc_watch(&key(&id)).await.unwrap();
    let row = loop {
        let row = rows.next().await.unwrap().unwrap().value;
        if row["published"] == true {
            break row;
        }
    };
    assert_eq!(row["status"], "not-run");
    assert_eq!(row["not_run_cause"], "ended");
    let sent = two.p.hub.stored();
    let kinds: Vec<_> = sent.iter().map(|s| s.decode().unwrap().env.kind).collect();
    assert!(!kinds.contains(&"evt.tester.run".to_owned()), "{kinds:?}");
    owner.jobs.shutdown().await;
}

/// The runs whose start is published.
fn begun(two: &Two) -> Vec<String> {
    let sent = two.p.hub.stored().into_iter();
    sent.map(|m| m.decode().unwrap())
        .filter(|m| m.env.kind == "evt.tester.run" && m.body["event"] == "started")
        .map(|m| field(&m.body, "run").unwrap().to_owned())
        .collect()
}

async fn published(h: &Bus, id: &str) -> Value {
    let mut rows = h.doc_watch(&key(id)).await.unwrap();
    loop {
        let row = rows.next().await.unwrap().unwrap().value;
        if row["published"] == true {
            return row;
        }
    }
}

/// A claim is made after the closer's first look, and the task is given out again before its
/// second. The closer stands there. Its handle and its gate come with what `claim` gives.
async fn claimed_between_looks<T>(
    two: &Two,
    (closer, c): (&Tester, &Bus),
    t: &Value,
    claim: impl Future<Output = T>,
) -> (T, tokio::task::JoinHandle<Result<()>>, Gate) {
    let tombstone = two.p.hub.gate(&format!("create:{}", closing::closed(t)));
    let close = handles(closer, c, &closes(two, t));
    tombstone.reached().await;
    let claimed = claim.await;
    let looks = two.p.hub.gate(&format!("newest:{PREFIX}"));
    tombstone.open();
    let looks = closing_at(two, c, t, looks, true).await;
    closing::open_again(c.as_ref(), t, 2).await.unwrap();
    (claimed, close, looks)
}

/// The closer stops for good.
async fn stops(close: tokio::task::JoinHandle<Result<()>>, looks: Gate) {
    close.abort();
    assert!(close.await.unwrap_err().is_cancelled());
    looks.open();
}

/// `again` of the run `id`, by a request of its own. The new run's ID comes with it.
fn again(two: &Two, id: &str, request: &str) -> (Message, String) {
    let mut m = two.example("req.tester.again.v1", "coordinator.json");
    m["body"]["id"] = id.into();
    m["env"]["id"] = request.into();
    let m = message(&m);
    let next = next_id(&m, "again");
    (m, next)
}

async fn accepts(owner: &Tester, h: &Bus, m: &Message) {
    let reply = owner.request(&ctx(h), m).await;
    assert_eq!(reply.state, State::Accepted, "{:?}", reply.reason);
}

/// A peer makes the claim, for an owner that is away. The closer looks again, or stops.
#[tokio::test(start_paused = true)]
async fn a_claim_from_before_a_closure_never_starts_once_the_task_is_given_out_again() {
    for looks_again in [true, false] {
        let mut two = Two::new();
        let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
        let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
        let (c, closer) = two.tester("host-c", linux(), &[("host-b", mac())]);
        let (m, id) = placed(&two).await;
        let t = closing::decided(&m).unwrap();
        let claim = peer.jobs.handle(a.as_ref(), &m);
        let (claimed, close, looks) = claimed_between_looks(&two, (&closer, &c), &t, claim).await;
        claimed.unwrap();
        if looks_again {
            looks.open();
            close.await.unwrap().unwrap();
        } else {
            stops(close, looks).await;
        }

        owner.jobs.start(b.clone()).await.unwrap();
        let row = published(&b, &id).await;
        assert_eq!(begun(&two), Vec::<String>::new());
        assert_eq!(row["status"], "not-run");
        assert_eq!(row["not_run_cause"], "ended");
        assert_eq!(row["closed"] == true, looks_again);
        two.p.clock.advance(chrono::Duration::seconds(300));
        peer.jobs.rescue_one(a.as_ref(), &key(&id)).await.unwrap();
        let row = get(a.as_ref(), &id).await.unwrap().value;
        assert!(row["ready_rebuild"].is_null(), "{row}");

        // The same Ready, asked for since.
        let (m, next) = again(&two, &id, "again-1");
        accepts(&owner, &b, &m).await;
        published(&b, &next).await;
        assert_eq!(begun(&two), [next]);
        owner.jobs.shutdown().await;
    }
}

/// The same claim, and its owner stays away.
#[tokio::test(start_paused = true)]
async fn a_claim_from_before_a_closure_asks_for_no_rebuild_once_the_task_is_given_out_again() {
    let mut two = Two::new();
    let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (c, closer) = two.tester("host-c", linux(), &[("host-b", mac())]);
    let (m, id) = placed(&two).await;
    let t = closing::decided(&m).unwrap();
    let claim = peer.jobs.handle(a.as_ref(), &m);
    let (claimed, close, looks) = claimed_between_looks(&two, (&closer, &c), &t, claim).await;
    claimed.unwrap();
    stops(close, looks).await;
    two.p.clock.advance(chrono::Duration::seconds(300));
    peer.jobs.rescue_one(a.as_ref(), &key(&id)).await.unwrap();
    let row = get(a.as_ref(), &id).await.unwrap().value;
    assert_eq!(row["not_run_cause"], "ended", "{row}");
    assert!(row["ready_rebuild"].is_null(), "{row}");
}

/// The claim is made after the closer's first look, and its owner writes the start while
/// the tombstone is written. The task can be open again by then.
#[tokio::test(start_paused = true)]
async fn a_closure_beats_the_start_that_an_owner_is_writing() {
    for opens in [false, true] {
        let mut two = Two::new();
        let (a, _peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
        let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
        let (c, closer) = two.tester("host-c", linux(), &[("host-b", mac())]);
        let (m, id) = placed(&two).await;
        let t = closing::decided(&m).unwrap();
        let tombstone = two.p.hub.gate(&format!("create:{}", closing::closed(&t)));
        let close = handles(&closer, &c, &closes(&two, &t));
        tombstone.reached().await;
        owner.jobs.handle(b.as_ref(), &m).await.unwrap();
        let starts = two.p.hub.gate(&format!("put:{}", key(&id)));
        let start = {
            let (w, h, id) = (owner.jobs.clone(), b.clone(), id.clone());
            tokio::spawn(async move { w.begin(h.as_ref(), &id, None).await })
        };
        starts.reached().await;
        let looks = two.p.hub.gate(&format!("newest:{PREFIX}"));
        tombstone.open();
        let looks = closing_at(&two, &a, &t, looks, true).await;
        if opens {
            closing::open_again(a.as_ref(), &t, 2).await.unwrap();
        }
        starts.open();
        let start = start.await.unwrap();
        assert_eq!(begun(&two), Vec::<String>::new());
        assert_eq!(start.unwrap_err().to_string(), "ended");
        looks.open();
        close.await.unwrap().unwrap();
        let row = get(a.as_ref(), &id).await.unwrap().value;
        assert_eq!(row["status"], "queued");
        assert_eq!(row["closed"], true);
    }
}

/// The build is given to a tester while the task is over. Its owner is away until the task
/// is given out again.
#[tokio::test(start_paused = true)]
async fn a_claim_made_while_its_task_is_closed_never_starts() {
    let mut two = Two::new();
    let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
    let (m, id) = placed(&two).await;
    let t = closing::decided(&m).unwrap();
    closing::open_again(a.as_ref(), &t, 1).await.unwrap();
    peer.jobs.close_task(a.as_ref(), &t, 2).await.unwrap();
    peer.jobs.handle(a.as_ref(), &m).await.unwrap();
    closing::open_again(a.as_ref(), &t, 3).await.unwrap();
    let start = owner.jobs.begin(b.as_ref(), &id, None).await;
    assert_eq!(start.unwrap_err().to_string(), "ended");
    assert_eq!(begun(&two), Vec::<String>::new());
}

async fn queued(two: &Two, owner: &Tester, b: &Bus, reopened: bool) -> String {
    let (m, id) = placed(two).await;
    if reopened {
        let t = closing::decided(&m).unwrap();
        owner.jobs.close_task(b.as_ref(), &t, 1).await.unwrap();
        closing::open_again(b.as_ref(), &t, 2).await.unwrap();
    }
    owner.jobs.handle(b.as_ref(), &m).await.unwrap();
    id
}

async fn lose_owner(two: &Two, peer: &Tester, a: &Bus, id: &str) -> Value {
    let run = get(a.as_ref(), id).await.unwrap().value;
    assert_eq!(run["host"], "host-b");
    assert_eq!(run["status"], "queued");
    two.p.clock.advance(chrono::Duration::seconds(300));
    peer.jobs.rescue_one(a.as_ref(), &key(id)).await.unwrap();
    let saved = get(a.as_ref(), id).await.unwrap().value;
    assert_eq!(saved["status"], "not-run");
    saved
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_ready_never_asks_for_a_rebuild() {
    let mut two = Two::new();
    let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
    let id = queued(&two, &owner, &b, false).await;
    let run = get(b.as_ref(), &id).await.unwrap().value;
    let build = field(&run, "build").unwrap();
    let stop = json!({"id":build,"reason":"ended: the gate failed on linux-x86_64"});
    two.p
        .connect("lander")
        .doc_create(&format!("doc.lander.cancel.{build}"), stop)
        .await
        .unwrap();
    let saved = lose_owner(&two, &peer, &a, &id).await;
    assert_eq!(saved["not_run_cause"], "ended");
    assert!(saved["ready_rebuild"].is_null());
}

#[tokio::test(start_paused = true)]
async fn only_the_saved_run_carries_the_task_opening() {
    for (opening, lost) in [(0, false), (0, true), (2, false), (2, true)] {
        let mut two = Two::new();
        let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
        let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
        let id = queued(&two, &owner, &b, opening == 2).await;
        let expected = if lost {
            let saved = lose_owner(&two, &peer, &a, &id).await;
            assert_eq!(saved["ready_rebuild"], true);
            vec!["evt.tester.not_run"]
        } else {
            passes(&owner, &b, &id).await;
            vec!["evt.tester.verdict", "note.test"]
        };
        let saved = get(b.as_ref(), &id).await.unwrap().value;
        assert_eq!(saved["opening"], opening);
        let ask = field(&saved["asked"]["event"], "ask").unwrap();
        let mut seen = Vec::new();
        for stored in two.p.hub.stored() {
            let m = stored.decode().unwrap();
            if !expected.contains(&m.env.kind.as_str()) {
                continue;
            }
            assert!(m.body.get("opening").is_none());
            assert_eq!(m.env.about.unwrap().ask.as_deref(), Some(ask));
            for k in ["id", "build", "status"] {
                assert_eq!(m.body[k], saved[k]);
            }
            seen.push(m.env.kind);
        }
        assert_eq!(seen, expected);
    }
}

async fn fresh(two: &Two, owner: &Tester, b: &Bus) -> (String, String) {
    let id = queued(two, owner, b, true).await;
    passes(owner, b, &id).await;
    let (m, way) = overriding(two, "fresh", &id);
    let WayOutcome::Done(change) = owner.way(&ctx(b), &m, &way).await else {
        panic!("no fresh run")
    };
    let next = field(change.after.as_ref().unwrap(), "id").unwrap();
    (id, next.to_owned())
}

#[tokio::test(start_paused = true)]
async fn a_fresh_run_of_a_task_that_was_given_out_again_starts() {
    let mut two = Two::new();
    let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
    let (_, next) = fresh(&two, &owner, &b).await;
    let start = owner.jobs.begin(b.as_ref(), &next, None).await.unwrap();
    assert_eq!(start.unwrap().value["status"], "running");
    assert_eq!(begun(&two), [next]);
}

#[tokio::test(start_paused = true)]
async fn losing_the_owner_after_a_fresh_override_keeps_either_retry_path_open() {
    for (from_original, retries) in [(false, 0), (false, 1), (true, 1), (true, 2)] {
        let mut two = Two::new();
        let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
        let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
        let (id, successor) = fresh(&two, &owner, &b).await;
        let mut lost = successor.clone();
        for attempt in 0..retries {
            end_without_result(&b, &lost).await;
            let source = if from_original && attempt == 0 {
                &id
            } else {
                &lost
            };
            let (m, next) = again(&two, source, &format!("retry-{attempt}"));
            accepts(&owner, &b, &m).await;
            let retry = get(b.as_ref(), &next).await.unwrap().value;
            assert_eq!(retry["retry_of"], source.as_str());
            lost = next;
        }
        let saved = lose_owner(&two, &peer, &a, &lost).await;
        assert!(saved["ready_rebuild"].is_null());
        if from_original {
            assert!(saved["replaces"].is_null());
        } else {
            assert_eq!(saved["replaces"], id);
        }
        assert_eq!(saved["opening"], 2);
        assert_eq!(verdicts(&two), 2);

        let (m, next) = again(&two, &lost, "owner-returned");
        accepts(&owner, &b, &m).await;
        passes(&owner, &b, &next).await;
        let original = get(b.as_ref(), &id).await.unwrap().value;
        assert_eq!(original["replaced"]["by"], successor);
        let result = get(b.as_ref(), &next).await.unwrap().value;
        assert_eq!(result["status"], "pass");
        assert_eq!(result["retry_of"], lost);
        assert_eq!(result["replaces"], saved["replaces"]);
        for k in ["asked", "build"] {
            assert_eq!(result[k], original[k]);
        }
        let (extra, _) = again(&two, &lost, "after-result");
        let reply = owner.request(&ctx(&b), &extra).await;
        assert_eq!(reply.state, State::Refused);
        assert_eq!(verdicts(&two), 4);
    }
}

/// The placed Ready ended without a run, so that it can be asked for again.
async fn not_run_once(two: &Two, owner: &Tester, h: &Bus) -> (Value, String) {
    let (m, id) = placed(two).await;
    owner.jobs.handle(h.as_ref(), &m).await.unwrap();
    end_without_result(h, &id).await;
    (closing::decided(&m).unwrap(), id)
}

async fn end_without_result(h: &Bus, id: &str) -> Value {
    amend(h.as_ref(), id, |r| {
        r["status"] = "not-run".into();
        r["published"] = true.into();
        Ok(true)
    })
    .await
    .unwrap()
    .value
}

/// A retry looked at its task, which is closed and given out again before the retry takes
/// the place of its Ready. Another one is asked for since. The closer marks the first one,
/// or stops before that.
#[tokio::test(start_paused = true)]
async fn a_retry_from_before_a_closure_keeps_no_later_one_out() {
    for looks_again in [true, false] {
        let mut two = Two::new();
        let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
        let (c, closer) = two.tester("host-c", linux(), &[("host-b", mac())]);
        let (t, id) = not_run_once(&two, &owner, &b).await;
        let slot = ready::slot(&get(b.as_ref(), &id).await.unwrap().value);
        owner.jobs.start(b.clone()).await.unwrap();
        let takes = two.p.hub.gate(&format!("create:{slot}"));
        let (m, old) = again(&two, &id, "again-1");
        let claim = async {
            accepts(&owner, &b, &m).await;
            takes.reached().await;
        };
        let ((), close, looks) = claimed_between_looks(&two, (&closer, &c), &t, claim).await;
        if looks_again {
            looks.open();
            close.await.unwrap().unwrap();
        } else {
            stops(close, looks).await;
        }
        let row = get(b.as_ref(), &old).await.unwrap().value;
        assert_eq!(row["closed"] == true, looks_again);

        let (m, new) = again(&two, &id, "again-2");
        let follows = two.p.hub.gate(&format!("create:{slot}"));
        accepts(&owner, &b, &m).await;
        follows.reached().await;
        // The old one has the place, and does not settle yet.
        let settles = two.p.hub.gate(&format!("put:{}", key(&old)));
        takes.open();
        settles.reached().await;
        let holder = b.doc_get(&slot).await.unwrap().unwrap().value;
        assert_eq!(holder["run"], old);
        follows.open();
        published(&b, &new).await;
        assert_eq!(begun(&two), std::slice::from_ref(&new));
        settles.open();
        assert_eq!(published(&b, &old).await["not_run_cause"], "ended");
        assert_eq!(begun(&two), [new]);
        owner.jobs.shutdown().await;
    }
}

/// The closer stopped before it marked the old retry, whose owner was away. A peer ends
/// that one, and has not written it yet.
#[tokio::test(start_paused = true)]
async fn the_rescue_of_a_retry_from_before_a_closure_keeps_no_later_one_out() {
    let mut two = Two::new();
    let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
    let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
    let (c, closer) = two.tester("host-c", linux(), &[("host-b", mac())]);
    let (t, id) = not_run_once(&two, &owner, &b).await;
    let (m, old) = again(&two, &id, "again-1");
    let claim = accepts(&owner, &b, &m);
    let ((), close, looks) = claimed_between_looks(&two, (&closer, &c), &t, claim).await;
    stops(close, looks).await;
    let (m, new) = again(&two, &id, "again-2");
    accepts(&owner, &b, &m).await;
    two.p.clock.advance(chrono::Duration::seconds(300));
    let ends = two.p.hub.gate(&format!("put:{}", key(&old)));
    let rescue = rescues(&peer, &a, &key(&old));
    ends.reached().await;
    let slot = ready::slot(&get(a.as_ref(), &old).await.unwrap().value);
    assert!(a.doc_get(&slot).await.unwrap().is_none());
    let (cancel, started) = (Cancel::default(), AtomicBool::new(false));
    let run = owner
        .jobs
        .run_job(b.clone(), &new, &cancel, &started, &mut None)
        .await;
    run.unwrap();
    assert_eq!(begun(&two), [new]);
    ends.open();
    rescue.await.unwrap().unwrap();
    let row = get(a.as_ref(), &old).await.unwrap().value;
    assert_eq!(row["not_run_cause"], "ended", "{row}");
    assert!(row["ready_rebuild"].is_null(), "{row}");
}

/// A retry that was fenced, or that still waits, keeps its place in the open task.
#[tokio::test(start_paused = true)]
async fn a_closure_frees_no_place_of_a_fence_or_of_a_live_retry() {
    for fenced in [true, false] {
        let mut two = Two::new();
        let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
        let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
        let (t, id) = not_run_once(&two, &owner, &b).await;
        let ids = ["again-1", "again-2"].map(|request| again(&two, &id, request));
        let closed = async || {
            let close = closes(&two, &t);
            peer.jobs.handle(a.as_ref(), &close).await.unwrap();
            closing::open_again(a.as_ref(), &t, 2).await.unwrap();
        };
        if !fenced {
            closed().await;
        }
        for (m, _) in &ids {
            accepts(&owner, &b, m).await;
        }
        let [holder, other] = ids.map(|(_, id)| id);
        let row = get(b.as_ref(), &holder).await.unwrap().value;
        assert_eq!(
            owner.jobs.claim_ready(b.as_ref(), &row).await.unwrap(),
            None
        );
        if fenced {
            two.p.clock.advance(chrono::Duration::seconds(300));
            let name = key(&holder);
            peer.jobs.rescue_one(a.as_ref(), &name).await.unwrap();
            closed().await;
            let row = get(a.as_ref(), &holder).await.unwrap().value;
            assert_eq!(
                (&row["ready_rebuild"], &row["closed"]),
                (&json!(true), &json!(true))
            );
        }
        let row = get(b.as_ref(), &other).await.unwrap().value;
        let why = owner
            .jobs
            .claim_ready(b.as_ref(), &row)
            .await
            .unwrap()
            .unwrap();
        let expected = if fenced {
            "fenced for rebuild"
        } else {
            "is not over"
        };
        assert!(why.contains(expected), "{why}");
    }
}

/// A peer that rescues another retry has read the holder as pending. The holder is fenced or
/// passes, and the task is closed and given out again, before the peer looks at the task.
#[tokio::test(start_paused = true)]
async fn a_fence_or_a_result_from_before_a_closure_keeps_its_place_from_a_stale_read() {
    for fenced in [true, false] {
        let mut two = Two::new();
        let (a, peer) = two.tester("host-a", linux(), &[("host-b", mac())]);
        let (b, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
        let (c, stale) = two.tester("host-c", linux(), &[("host-b", mac())]);
        let (t, id) = not_run_once(&two, &owner, &b).await;
        let ids = ["again-1", "again-2"].map(|request| again(&two, &id, request));
        for (m, _) in &ids {
            accepts(&owner, &b, m).await;
        }
        let [holder, other] = ids.map(|(_, id)| id);
        let row = get(b.as_ref(), &holder).await.unwrap().value;
        let claimed = owner.jobs.claim_ready(b.as_ref(), &row).await.unwrap();
        assert_eq!(claimed, None);
        two.p.clock.advance(chrono::Duration::seconds(300));

        // The gate holds what it has read.
        let reads = two.p.hub.gate(&format!("get:{}", key(&holder)));
        let rescue = rescues(&stale, &c, &key(&other));
        reads.reached().await;
        if fenced {
            let name = key(&holder);
            peer.jobs.rescue_one(a.as_ref(), &name).await.unwrap();
        } else {
            passes(&owner, &b, &holder).await;
        }
        let settled = get(b.as_ref(), &holder).await.unwrap().value;
        assert_eq!(settled["ready_rebuild"] == true, fenced, "{settled}");
        assert_eq!(settled["status"] == "pass", !fenced, "{settled}");
        let close = closes(&two, &t);
        peer.jobs.handle(a.as_ref(), &close).await.unwrap();
        closing::open_again(a.as_ref(), &t, 2).await.unwrap();
        reads.open();
        rescue.await.unwrap().unwrap();

        let slot = b.doc_get(&ready::slot(&row)).await.unwrap().unwrap().value;
        assert_eq!(slot["run"], holder);
        let why = owner.jobs.ready_taken(b.as_ref(), &row).await.unwrap();
        let expected = if fenced {
            "fenced for rebuild"
        } else {
            "has a result"
        };
        assert!(
            why.as_ref().is_some_and(|w| w.contains(expected)),
            "{why:?}"
        );
        if fenced {
            let (m, _) = again(&two, &id, "again-3");
            let reply = owner.request(&ctx(&b), &m).await;
            assert_eq!(reply.state, State::Refused);
            assert!(reply.reason.unwrap().contains("rebuild"));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn fresh_queues_the_successor_when_the_write_lands_after_readback() {
    let mut two = Two::new();
    let (h, owner) = two.tester("host-b", mac(), &[("host-a", linux())]);
    let id = queued(&two, &owner, &h, true).await;
    passes(&owner, &h, &id).await;
    let (m, way) = overriding(&two, "fresh", &id);
    let cut = crate::cut::Cut::new(h.clone());
    *cut.late_update.lock().unwrap() = Some(key(&id));
    let bus: Bus = cut;
    let context = ctx(&bus);
    let answer = owner.way(&context, &m, &way);
    tokio::pin!(answer);
    let done = match futures::poll!(&mut answer) {
        std::task::Poll::Ready(done) => done,
        std::task::Poll::Pending => {
            two.p.clock.advance(chrono::Duration::seconds(1));
            answer.await
        }
    };
    let next = next_id(&m, "fresh");
    assert_eq!(
        get(h.as_ref(), &id).await.unwrap().value["replaced"]["by"],
        next
    );
    assert!(matches!(done, WayOutcome::Done(_)), "{done:?}");
    assert_eq!(
        get(h.as_ref(), &next).await.unwrap().value["status"],
        "queued"
    );
}

/// `override end` reached the run in a roll, and then the whole host went away.
#[tokio::test(start_paused = true)]
async fn an_ended_ready_asks_for_no_rebuild_when_its_host_goes_away() {
    for during in [false, true] {
        let mut two = Two::new();
        let (a, peer) = two.tester("host-a", mac(), &[("host-b", mac())]);
        let (b, owner) = two.tester("host-b", mac(), &[("host-a", mac())]);
        let (m, id) = placed(&two).await;
        peer.jobs.handle(a.as_ref(), &m).await.unwrap();
        let begun = |r: &mut Value| {
            r["status"] = "running".into();
            Ok(true)
        };
        let row = amend(b.as_ref(), &id, begun).await.unwrap().value;
        let end = owner.jobs.cancel_beside(b.as_ref(), &row);
        let name = key(&id);
        let expire = || two.p.clock.advance(chrono::Duration::seconds(300));
        if during {
            expire();
            // The fence has read the run, and its write comes after the end.
            let gate = two.p.hub.gate(&format!("put:{name}"));
            let (fence, ()) = tokio::join!(peer.jobs.rescue_one(a.as_ref(), &name), async {
                gate.reached().await;
                end.await.unwrap();
                gate.open();
            });
            fence.unwrap();
            assert_eq!(
                get(a.as_ref(), &id).await.unwrap().value["status"],
                "running"
            );
        } else {
            end.await.unwrap();
        }
        expire();
        peer.jobs.rescue_one(a.as_ref(), &name).await.unwrap();
        let row = get(a.as_ref(), &id).await.unwrap().value;
        assert_eq!(row["status"], "not-run", "{row}");
        assert_eq!(row["not_run_cause"], "ended");
        assert!(row["ready_rebuild"].is_null());
        assert_eq!(row["published"], true);
        let asked = format!("doc.tester.end.{id}");
        assert!(a.doc_get(&asked).await.unwrap().is_none());
    }
}
