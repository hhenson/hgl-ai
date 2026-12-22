//! hgl-ai#3003: a builder that gives no sign of life gets no work and keeps no claim.
use super::*;
use hgl_ai_kit::Clock as _;

/// The builder of host-b, on Linux too. Its peer host-a is only in the host file.
async fn live(site: &Site) -> Worker {
    let mut cfg = site.worker.lane.cfg.clone();
    let peer = cfg.peers.get_mut(LINUX).unwrap();
    peer.platform = Platform::Linux;
    peer.arch = "x86_64".into();
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.exec = Arc::new(
        Local::new(
            lane.cfg.root.clone(),
            Default::default(),
            Default::default(),
        )
        .on_platform(Platform::Linux),
    );
    lane.arch = "x86_64".into();
    Worker::new(lane)
}

fn landing() -> (Message, String, String) {
    let mut event = landed(&"a".repeat(40));
    event.body["units"][0]["platforms"] = json!(["linux-x86_64"]);
    let id = next_id(&event, "demo-linux-x86_64");
    let claim = format!("doc.builder.artifact-owner.{id}");
    (event, id, claim)
}

/// The answer to `draft`. One passed on to the builder that is down gets none.
async fn answered(bridge: &dyn Hub, service: &mut Running, draft: Draft) -> Box<Message> {
    let until = bridge.clock().now() + chrono::Duration::seconds(30);
    tokio::select! {
        answer = bridge.request(draft, until) => reply(answer),
        _ = service.wait(|s| !s.passed.is_empty()) => panic!("passed to a builder that is down"),
    }
}

async fn doc(h: &dyn Hub, name: &str) -> Value {
    h.doc_get(name).await.unwrap().unwrap().value
}

fn queued(memory: &MemoryHub, id: &str) -> usize {
    let writes = memory.writes();
    writes.iter().filter(|w| w.name == key(id)).count()
}

async fn stop(worker: &Worker) {
    worker.quiesce();
    worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn a_builder_that_never_started_gets_no_request_and_no_landing() {
    let (memory, _) = fleet();
    let mut b = Site::new(&memory, MAC).await;
    b.worker = live(&b).await;
    b.control("draining").await;
    let mut service = b.serve().await;
    let bridge = memory.connect("bridge.host-b");
    let answer = answered(&bridge, &mut service, ready(FIRST)).await;
    assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
    assert_eq!(answer.env.sender, "builder.host-b");
    let h = b.h.as_ref();
    let row = get(h, FIRST).await.unwrap().value;
    assert_eq!(
        (&row["host"], &row["status"]),
        (&json!(MAC), &json!("queued"))
    );

    let (event, id, claim) = landing();
    b.worker.handle(b.h.clone(), &event).await.unwrap();
    assert_eq!(doc(h, &claim).await["submission"]["host"], MAC);
    assert_eq!(get(h, &id).await.unwrap().value["status"], "queued");
    service.stop().await.unwrap();
    stop(&b.worker).await;
}

#[tokio::test(start_paused = true)]
async fn an_owner_that_goes_down_loses_only_an_unsubmitted_claim() {
    for submitted in [false, true] {
        let (memory, clock) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let owner = placement::pair(&a, "x86_64").await;
        let peer = live(&b).await;
        a.control("draining").await;
        b.control("draining").await;
        let h = b.h.as_ref();
        let (event, id, claim) = landing();
        peer.handle(b.h.clone(), &event).await.unwrap();
        assert_eq!(doc(h, &claim).await["host"], LINUX);
        if submitted {
            owner.handle(a.h.clone(), &event).await.unwrap();
        }
        // It still holds while the sign of life does.
        clock.advance(alive::EXPIRES - chrono::Duration::seconds(1));
        peer.resume_artifacts(b.h.clone(), false).await.unwrap();
        assert_eq!(doc(h, &claim).await["host"], LINUX);
        clock.advance(chrono::Duration::seconds(1));
        peer.resume_artifacts(b.h.clone(), true).await.unwrap();
        let host = if submitted { LINUX } else { MAC };
        assert_eq!(doc(h, &claim).await["submission"]["host"], host);
        assert_eq!(get(h, &id).await.unwrap().value["host"], host);

        // The owner is back: work that moved is not its own any more.
        alive::beat(a.h.as_ref(), LINUX).await.unwrap();
        owner.handle(a.h.clone(), &event).await.unwrap();
        owner.resume_artifacts(a.h.clone(), true).await.unwrap();
        assert_eq!(owner.active.lock().unwrap().contains_key(&id), submitted);
        assert_eq!(get(h, &id).await.unwrap().value["host"], host);
        assert_eq!(queued(&memory, &id), 1);
        stop(&owner).await;
        stop(&peer).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_with_no_live_builder_is_not_run_with_the_reason() {
    let (memory, clock) = fleet();
    // host-a is the only Linux builder.
    let mac = Site::new(&memory, MAC).await;
    let mut service = mac.serve().await;
    let bridge = memory.connect("bridge.host-b");
    let h = mac.h.as_ref();
    let mut ask = async |draft: Draft| {
        let answer = answered(&bridge, &mut service, draft).await;
        assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
        let id = answer.body["value"]["id"].as_str().unwrap().to_owned();
        get(h, &id).await.unwrap().value
    };
    let row = ask(ready(FIRST)).await;
    assert_eq!(row["status"], "not-run");
    assert_eq!(row["reason"], "builder host-a is away: it never started");
    // The platform does have a builder, so this is no ground to drop it.
    assert!(row["not_run_cause"].is_null());
    assert_eq!(
        (&row["platform"], &row["arch"]),
        (&json!("linux"), &json!("x86_64"))
    );
    let events = memory.stored();
    let mut event = events.iter().map(|m| m.decode().unwrap());
    let event = event.rfind(|m| m.env.kind == "evt.builder.not_run");
    let event = event.unwrap();
    assert_eq!(event.body["reason"], row["reason"]);
    assert!(event.body["away"].is_null());

    let linux = Site::new(&memory, LINUX).await;
    linux.control("draining").await;
    let last = utc_stamp(clock.now());
    clock.advance(alive::EXPIRES);
    let mut pinned = ready(SECOND).id("pinned");
    pinned.body["host"] = LINUX.into();
    let row = ask(pinned).await;
    assert_eq!(row["status"], "not-run");
    assert_eq!(
        row["reason"],
        format!("builder host-a is away: last seen {last}")
    );
    service.stop().await.unwrap();

    // Once it is back, a retry goes to it.
    let mut again = placement::gate();
    again.env.kind = "req.builder.again".into();
    again.body = json!({"id":FIRST});
    let why = mac.worker.request(mac.h.clone(), &again).await.unwrap_err();
    assert!(
        why.to_string().starts_with("builder host-a is away"),
        "{why}"
    );
    alive::beat(linux.h.as_ref(), LINUX).await.unwrap();
    let host = mac.worker.route(h, &again).await.unwrap();
    assert_eq!(host.as_deref(), Some(LINUX));
    linux.worker.request(linux.h.clone(), &again).await.unwrap();
    let row = get(h, &next_id(&again, "again")).await.unwrap().value;
    assert_eq!(
        (&row["host"], &row["status"]),
        (&json!(LINUX), &json!("queued"))
    );
    stop(&linux.worker).await;
}

#[tokio::test(start_paused = true)]
async fn a_landed_artifact_waits_for_the_only_builder_or_its_retirement() {
    for retired in [false, true] {
        let (memory, _) = fleet();
        let mac = Site::new(&memory, MAC).await;
        let h = mac.h.as_ref();
        let (event, id, claim) = landing();
        mac.worker.handle(mac.h.clone(), &event).await.unwrap();
        for startup in [false, true] {
            mac.worker
                .resume_artifacts(mac.h.clone(), startup)
                .await
                .unwrap();
        }
        let held = doc(h, &claim).await;
        assert_eq!(held["host"], LINUX);
        assert!(held["submission"].is_null());
        assert_eq!(queued(&memory, &id), 0);
        if retired {
            // As `builder retire --host host-a` on host-b does.
            let control = format!("doc.builder.control.{LINUX}");
            owner::replace(h, &control, json!({"state":"retired"}))
                .await
                .unwrap();
            mac.worker
                .resume_artifacts(mac.h.clone(), false)
                .await
                .unwrap();
            let row = get(h, &id).await.unwrap().value;
            assert_eq!(row["not_run_cause"], "no-builder");
            continue;
        }
        let linux = Site::new(&memory, LINUX).await;
        linux.control("draining").await;
        linux
            .worker
            .resume_artifacts(linux.h.clone(), true)
            .await
            .unwrap();
        let row = get(h, &id).await.unwrap().value;
        assert_eq!(
            (&row["host"], &row["status"]),
            (&json!(LINUX), &json!("queued"))
        );
        stop(&linux.worker).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_release_waits_for_the_builder_that_has_its_inputs() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let owner = placement::pair(&a, "x86_64").await;
    let peer = live(&b).await;
    a.control("draining").await;
    let h = b.h.as_ref();
    let (version, head) = ("a".repeat(40), "b".repeat(40));
    for site in [&a, &b] {
        let dir = site.worker.lane.cfg.root.join("placement").join(&head);
        fs::create_dir_all(&dir).unwrap();
        let list = json!({"linux-x86_64":{"demo":version}});
        fs::write(dir.join("packages.json"), list.to_string()).unwrap();
    }
    let mut input = record(FIRST, "pass");
    input["purpose"] = "artifact".into();
    input["version"] = version.into();
    input["host"] = LINUX.into();
    input["package_present"] = true.into();
    a.h.doc_create(&key(FIRST), input).await.unwrap();
    fs::create_dir_all(owner.lane.cfg.root.join("artifacts").join(FIRST)).unwrap();
    clock.advance(alive::EXPIRES);
    let mut event = landed(&head);
    event.body["units"] = json!([{"unit":"release","platforms":["linux-x86_64"]}]);
    let id = next_id(&event, "release-linux-x86_64");
    let claim = format!("doc.builder.artifact-owner.{id}");
    peer.handle(b.h.clone(), &event).await.unwrap();
    peer.resume_artifacts(b.h.clone(), false).await.unwrap();
    assert_eq!(doc(h, &claim).await["host"], LINUX);
    assert_eq!(queued(&memory, &id), 0);
    alive::beat(a.h.as_ref(), LINUX).await.unwrap();
    owner.handle(a.h.clone(), &event).await.unwrap();
    assert_eq!(get(h, &id).await.unwrap().value["host"], LINUX);
    stop(&owner).await;
    stop(&peer).await;
}

#[tokio::test(start_paused = true)]
async fn a_read_or_retry_of_work_on_a_dead_builder_is_refused_with_the_reason() {
    let (memory, clock) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    let mut ended = record(FIRST, "not-run");
    ended["host"] = LINUX.into();
    linux.h.doc_create(&key(FIRST), ended).await.unwrap();
    clock.advance(alive::EXPIRES);
    let mut service = mac.serve().await;
    let op = memory.connect("operator");
    for kind in ["log", "artifact", "again"] {
        let mut draft = Draft::new(format!("req.builder.{kind}"), json!({"id":FIRST})).id(kind);
        match kind {
            "again" => draft = draft.v(2),
            "log" => draft.body["step"] = "check".into(),
            _ => draft.body["step"] = "artifacts/check/report".into(),
        }
        let answer = answered(&op, &mut service, draft).await;
        assert_eq!(answer.env.sender, "builder.host-b");
        assert_eq!(answer.body["state"], "refused");
        let why = answer.body["reason"].as_str().unwrap();
        assert!(why.starts_with("builder host-a is away"), "{kind}: {why}");
    }
    service.stop().await.unwrap();
}

// The takeover at a start runs cap.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_started_builder_gives_its_sign_of_life_again() {
    let (memory, clock) = fleet();
    let site = Site::new(&memory, LINUX).await;
    clock.advance(alive::EXPIRES);
    let h = site.h.as_ref();
    assert!(!alive::seen(h, LINUX).await.unwrap().1);
    let running = site.worker.start(site.h.clone()).await.unwrap();
    assert!(alive::seen(h, LINUX).await.unwrap().1);
    let mut beats = h.doc_watch("doc.builder.alive.host-a").await.unwrap();
    let first = beats.next().await.unwrap().unwrap();
    // The service's own task runs to its first wait.
    tokio::task::yield_now().await;
    clock.advance(alive::BEAT);
    let second = beats.next().await.unwrap().unwrap();
    assert_eq!(second.created - first.created, alive::BEAT);
    running.abort();
}
