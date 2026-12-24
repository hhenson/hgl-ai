//! hgl-ai#4310: the ways past work whose builder does not come back, or that none has.
use super::{
    away::{again, answered, doc, holds, landing, live, stop},
    *,
};

async fn over(worker: &Worker, h: &Bus, way: &str, id: &str) -> Result<Changed> {
    let body = json!({"way":way,"item":{"id":id},"reason":"stuck"});
    let ov = serde_json::from_value(body.clone()).unwrap();
    worker.way(h.clone(), &message(&body), &ov).await
}

fn not_run_events(memory: &MemoryHub, id: &str) -> Vec<Value> {
    let stored = memory.stored().into_iter().map(|m| m.decode().unwrap());
    let own = stored.filter(|m| m.env.kind == "evt.builder.not_run" && m.body["id"] == id);
    own.map(|m| m.body).collect()
}

async fn retire(h: &dyn Hub, host: &str) {
    let control = format!("doc.builder.control.{host}");
    owner::replace(h, &control, json!({"state":"retired"}))
        .await
        .unwrap();
}

/// `site`'s worker with a host file that does not have host-a.
async fn without_peer(site: &Site) -> Worker {
    let full = live(site).await;
    let mut cfg = full.lane.cfg.clone();
    cfg.peers.clear();
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.exec = full.lane.exec.clone();
    lane.arch = full.lane.arch.clone();
    Worker::new(lane)
}

#[tokio::test(start_paused = true)]
async fn a_peer_ends_the_build_of_a_builder_that_is_gone_and_runs_it_again() {
    for removed in [false, true] {
        let (memory, clock) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let owner = placement::pair(&a, "x86_64").await;
        let mut peer = live(&b).await;
        a.control("draining").await;
        b.control("draining").await;
        let h = b.h.as_ref();
        let (event, id, _) = landing();
        peer.handle(b.h.clone(), &event).await.unwrap();
        owner.handle(a.h.clone(), &event).await.unwrap();
        stop(&owner).await;
        assert_eq!(get(h, &id).await.unwrap().value["status"], "queued");

        // It may come back, so its build is its own.
        clock.advance(holds());
        let why = over(&peer, &b.h, "end", &id).await.unwrap_err().to_string();
        assert!(why.contains("hgl-ai builder retire --host host-a"), "{why}");
        // A sign of life outweighs what the operator said.
        if removed {
            peer = without_peer(&b).await;
        } else {
            retire(h, LINUX).await;
        }
        sign(a.h.as_ref(), LINUX).await;
        over(&peer, &b.h, "end", &id).await.unwrap_err();
        assert_eq!(get(h, &id).await.unwrap().value["status"], "queued");
        clock.advance(holds());

        for _ in 0..2 {
            let done = over(&peer, &b.h, "end", &id).await.unwrap();
            let row = done.after.unwrap();
            assert_eq!(row["status"], "not-run", "{row}");
            assert_eq!(row["not_run_cause"], "ended");
            assert_eq!(row["published"], true);
            assert!(row["queue_position"].is_null());
        }
        // What it left does not run there after all.
        let back = placement::pair(&a, "x86_64").await;
        back.reconcile_runs(a.h.clone()).await.unwrap();
        assert!(back.active.lock().unwrap().is_empty());
        let events = not_run_events(&memory, &id);
        assert_eq!(events.len(), 1);
        assert!(events[0]["away"].is_null());

        let ask = again(&id);
        let host = peer.route(h, &ask).await.unwrap();
        assert_eq!(host.as_deref(), Some(MAC));
        peer.request(b.h.clone(), &ask).await.unwrap();
        let row = get(h, &next_id(&ask, "again")).await.unwrap().value;
        assert_eq!(
            (&row["host"], &row["status"], &row["retry_of"]),
            (&json!(MAC), &json!("queued"), &json!(id))
        );
        stop(&peer).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_build_that_did_not_run_on_a_retired_builder_is_asked_again_elsewhere() {
    let (memory, clock) = fleet();
    let _a = Site::new(&memory, LINUX).await;
    let mut b = Site::new(&memory, MAC).await;
    b.worker = live(&b).await;
    b.control("draining").await;
    let h = b.h.as_ref();
    let mut ended = record(FIRST, "not-run");
    ended["host"] = LINUX.into();
    ended["asked"] = json!({"request":{"env":{"seat":"seat-a","id":"first-ask",
        "sender":"bridge.host-a","about":{"repo":"demo","issue":12}},"body":ready(FIRST).body}});
    h.doc_create(&key(FIRST), ended).await.unwrap();
    clock.advance(holds());
    sign(h, MAC).await;
    let mut service = b.serve().await;
    let op = memory.connect("operator");
    let ask = |id: &str| {
        Draft::new("req.builder.again", json!({"id":FIRST}))
            .id(id)
            .v(2)
    };
    let answer = answered(&op, &mut service, ask("away")).await;
    assert_eq!(answer.body["state"], "refused");
    let why = answer.body["reason"].as_str().unwrap();
    assert!(why.contains("hgl-ai builder retire --host host-a"), "{why}");
    retire(h, LINUX).await;
    let answer = answered(&op, &mut service, ask("gone")).await;
    assert_ne!(answer.body["state"], "refused", "{}", answer.body);
    let id = answer.body["value"]["id"].as_str().unwrap();
    let row = get(h, id).await.unwrap().value;
    assert_eq!(
        (&row["host"], &row["status"]),
        (&json!(MAC), &json!("queued"))
    );
    service.stop().await.unwrap();
    stop(&b.worker).await;
}

/// A landed release at host-b, which waits for the artifact that `FIRST` on host-a makes.
async fn waiting_release(a: &Site, b: &Site, peer: &Worker) -> String {
    a.control("draining").await;
    b.control("draining").await;
    let (version, head) = ("a".repeat(40), "b".repeat(40));
    let dir = peer.lane.cfg.root.join("placement").join(&head);
    fs::create_dir_all(&dir).unwrap();
    let list = json!({"linux-x86_64":{"demo":version}});
    fs::write(dir.join("packages.json"), list.to_string()).unwrap();
    let mut input = record(FIRST, "running");
    input["purpose"] = "artifact".into();
    input["version"] = version.into();
    a.h.doc_create(&key(FIRST), input).await.unwrap();
    let mut event = landed(&head);
    event.body["units"] = json!([{"unit":"release","platforms":["linux-x86_64"]}]);
    peer.handle(b.h.clone(), &event).await.unwrap();
    let id = next_id(&event, "release-linux-x86_64");
    let claim = doc(b.h.as_ref(), &landing::claim_doc(&id)).await;
    assert!(claim["submission"].is_null(), "{claim}");
    assert!(b.h.doc_get(&key(&id)).await.unwrap().is_none());
    id
}

#[tokio::test(start_paused = true)]
async fn a_release_goes_on_once_the_build_of_a_retired_builder_is_ended() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let peer = live(&b).await;
    let id = waiting_release(&a, &b, &peer).await;
    let h = b.h.as_ref();
    clock.advance(holds());
    retire(h, LINUX).await;
    peer.resume_artifacts(b.h.clone(), false).await.unwrap();
    assert!(h.doc_get(&key(&id)).await.unwrap().is_none());
    over(&peer, &b.h, "end", FIRST).await.unwrap();
    peer.resume_artifacts(b.h.clone(), false).await.unwrap();
    let row = get(h, &id).await.unwrap().value;
    assert_eq!(
        (&row["host"], &row["status"]),
        (&json!(MAC), &json!("queued"))
    );
    stop(&peer).await;
}

#[tokio::test(start_paused = true)]
async fn a_release_that_waits_for_its_packages_is_ended_and_asked_again() {
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let peer = live(&b).await;
    let id = waiting_release(&a, &b, &peer).await;
    let h = b.h.as_ref();
    let done = over(&peer, &b.h, "end", &id).await.unwrap();
    let row = done.after.unwrap();
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["not_run_cause"], "ended");
    peer.resume_artifacts(b.h.clone(), true).await.unwrap();
    assert!(peer.active.lock().unwrap().is_empty());
    assert_eq!(not_run_events(&memory, &id).len(), 1);

    // Its package is there now, by another build.
    let mut input = record(SECOND, "pass");
    input["purpose"] = "artifact".into();
    input["version"] = "a".repeat(40).into();
    input["host"] = MAC.into();
    input["package_present"] = true.into();
    h.doc_create(&key(SECOND), input).await.unwrap();
    fs::create_dir_all(peer.lane.cfg.root.join("artifacts").join(SECOND)).unwrap();
    let ask = again(&id);
    let host = peer.route(h, &ask).await.unwrap();
    assert_eq!(host.as_deref(), Some(MAC));
    peer.request(b.h.clone(), &ask).await.unwrap();
    let row = get(h, &next_id(&ask, "again")).await.unwrap().value;
    assert_eq!(
        (&row["status"], &row["retry_of"]),
        (&json!("queued"), &json!(id))
    );
    stop(&peer).await;
}
