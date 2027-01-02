//! hgl-ai#4310: the ways past work whose builder does not come back, or that none has.
use super::{
    away::{again, answered, doc, holds, landing, live, stop},
    faulty::{Fault, Faulty},
    full_hub::with_time,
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
        assert!(why.contains("hgl-ai build override retire host-a"), "{why}");
        // A sign of life outweighs what the operator said.
        if removed {
            peer = without_peer(&b).await;
        } else {
            let done = over(&peer, &b.h, "retire", LINUX).await.unwrap();
            assert_eq!(done.before, Some(json!({"state":"draining"})));
            assert_eq!(done.after.unwrap()["state"], "retired");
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
    assert!(why.contains("hgl-ai build override retire host-a"), "{why}");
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

/// hgl-ai#4518: a landed artifact that host-a had taken when it was lost for good, before
/// or after it `created` the build, and the worker of host-b.
async fn left_behind(
    memory: &MemoryHub,
    clock: &ScriptedClock,
    created: bool,
) -> (Site, Site, Worker, String) {
    let a = Site::new(memory, LINUX).await;
    let b = Site::new(memory, MAC).await;
    let owner = placement::pair(&a, "x86_64").await;
    let peer = live(&b).await;
    a.control("draining").await;
    b.control("draining").await;
    let h = b.h.as_ref();
    let (event, id, claim) = landing();
    peer.handle(b.h.clone(), &event).await.unwrap();
    if !created {
        memory.cut(&key(&id), 0);
    }
    let handled = owner.handle(a.h.clone(), &event).await;
    assert_eq!(handled.is_ok(), created);
    stop(&owner).await;
    assert_eq!(doc(h, &claim).await["submission"]["status"], "queued");
    assert_eq!(h.doc_get(&key(&id)).await.unwrap().is_some(), created);
    clock.advance(holds());
    retire(h, LINUX).await;
    (a, b, peer, id)
}

#[tokio::test(start_paused = true)]
async fn a_peer_ends_a_submission_that_its_builder_never_made_a_build() {
    // The builder creates the build as the peer ends it.
    for raced in [false, true] {
        let (memory, clock) = fleet();
        let (a, b, peer, id) = left_behind(&memory, &clock, false).await;
        let h = b.h.as_ref();
        let claim = doc(h, &landing::claim_doc(&id)).await;
        let body = asked_body(&claim["asked"]).clone();
        let packages = json!({"linux-x86_64":{"demo":"a".repeat(40)}});
        // Whether a release waits for this artifact.
        let release_waits = async || {
            let history = peer.history(h).await.unwrap();
            let rows = values(&history);
            let waits = peer.awaiting_packages(h, &body, &packages, &rows);
            waits.await.unwrap()
        };
        assert!(release_waits().await);
        sign(a.h.as_ref(), LINUX).await;
        let why = over(&peer, &b.h, "end", &id).await.unwrap_err().to_string();
        assert!(why.contains("hgl-ai build override retire host-a"), "{why}");
        assert!(h.doc_get(&key(&id)).await.unwrap().is_none());
        clock.advance(holds());

        let creating = memory.gate(&format!("create:{}", key(&id)));
        let owner = async {
            creating.reached().await;
            if raced {
                let row = claim["submission"].clone();
                a.h.doc_create(&key(&id), row).await.unwrap();
            }
            creating.open();
        };
        let (done, ()) = tokio::join!(over(&peer, &b.h, "end", &id), owner);
        let row = done.unwrap().after.unwrap();
        assert_eq!(
            (&row["host"], &row["status"], &row["not_run_cause"]),
            (&json!(LINUX), &json!("not-run"), &json!("ended"))
        );
        assert_eq!(row["published"], true);
        assert_eq!(not_run_events(&memory, &id).len(), 1);
        assert!(!release_waits().await);
        // The builder finds the end if it is back.
        let back = placement::pair(&a, "x86_64").await;
        back.reconcile_runs(a.h.clone()).await.unwrap();
        assert!(back.active.lock().unwrap().is_empty());

        let ask = again(&id);
        let host = peer.route(h, &ask).await.unwrap();
        assert_eq!(host.as_deref(), Some(MAC));
        peer.request(b.h.clone(), &ask).await.unwrap();
        let row = get(h, &next_id(&ask, "again")).await.unwrap().value;
        assert_eq!(
            (&row["host"], &row["status"], &row["retry_of"]),
            (&json!(MAC), &json!("queued"), &json!(id))
        );
        assert!(release_waits().await);
        stop(&peer).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_builder_that_comes_back_during_the_end_keeps_its_build() {
    let (memory, clock) = fleet();
    let (a, b, peer, id) = left_behind(&memory, &clock, true).await;
    let writing = memory.gate(&format!("put:{}", key(&id)));
    let back = async {
        writing.reached().await;
        sign(a.h.as_ref(), LINUX).await;
        let mut d = get(a.h.as_ref(), &id).await.unwrap();
        d.value["status"] = "running".into();
        a.h.doc_update(&d.name, d.value, d.revision).await.unwrap();
        writing.open();
    };
    let (ended, ()) = tokio::join!(over(&peer, &b.h, "end", &id), back);
    let why = ended.unwrap_err().to_string();
    assert!(
        why.contains("the builder of host-a has this build"),
        "{why}"
    );
    let row = get(b.h.as_ref(), &id).await.unwrap().value;
    assert_eq!(row["status"], "running", "{row}");
    assert!(not_run_events(&memory, &id).is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_end_of_a_claim_is_refused_if_it_has_a_result_by_then() {
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let owner = placement::pair(&a, "x86_64").await;
    let peer = live(&b).await;
    a.control("draining").await;
    b.control("draining").await;
    let (event, id, _) = landing();
    peer.handle(b.h.clone(), &event).await.unwrap();
    let looked = memory.gate(&format!("get:{}", key(&id)));
    let build = async {
        looked.reached().await;
        owner.handle(a.h.clone(), &event).await.unwrap();
        stop(&owner).await;
        let mut d = get(a.h.as_ref(), &id).await.unwrap();
        d.value["status"] = "pass".into();
        a.h.doc_update(&d.name, d.value, d.revision).await.unwrap();
        looked.open();
    };
    let (ended, ()) = tokio::join!(over(&peer, &b.h, "end", &id), build);
    let why = ended.unwrap_err().to_string();
    assert!(why.starts_with("already built"), "{why}");
    let row = get(b.h.as_ref(), &id).await.unwrap().value;
    assert_eq!(row["status"], "pass", "{row}");
}

#[tokio::test(start_paused = true)]
async fn an_end_that_is_written_is_not_answered_as_refused() {
    let event = "evt.builder.not_run";
    for (created, call, fault) in [
        (true, "put", Fault::Lost),
        (true, "publish", Fault::Away),
        (false, "create", Fault::Lost),
        (false, "publish", Fault::Away),
    ] {
        let (memory, clock) = fleet();
        let (_a, b, peer, id) = left_behind(&memory, &clock, created).await;
        let name = match call {
            "publish" => event.to_owned(),
            _ => key(&id),
        };
        let h = Faulty::at(&b.h, call, &name, fault, 1);
        let done = with_time(&clock, over(&peer, &h, "end", &id)).await;
        let row = done.unwrap().after.unwrap();
        assert_eq!(row["not_run_cause"], "ended", "{call}: {row}");
        assert_eq!(row["published"], true, "{call}: {row}");
        assert_eq!(not_run_events(&memory, &id).len(), 1, "{call}");
    }
    // One that no builder has taken: its claim is written first.
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let peer = live(&b).await;
    let id = waiting_release(&a, &b, &peer).await;
    let h = Faulty::at(&b.h, "put", &landing::claim_doc(&id), Fault::Lost, 1);
    let done = with_time(&clock, over(&peer, &h, "end", &id)).await;
    let row = done.unwrap().after.unwrap();
    assert_eq!(row["not_run_cause"], "ended", "{row}");
    assert_eq!(not_run_events(&memory, &id).len(), 1);
}

/// hgl-ai#8247: its owner takes it later, no builder is there for it, or it is ended.
#[tokio::test(start_paused = true)]
async fn a_build_of_a_claim_was_asked_when_the_hub_took_its_landing() {
    for way in ["taken", "away", "ended"] {
        let (memory, clock) = fleet();
        let a = match way {
            "away" => None,
            _ => Some(Site::new(&memory, LINUX).await),
        };
        let b = Site::new(&memory, MAC).await;
        let peer = &b.worker;
        let (mut event, id, claim) = landing();
        let at = b.h.clock().now();
        event.place = event.place.with_accepted_at(at);
        clock.advance(chrono::Duration::milliseconds(1500));
        if let Some(a) = &a {
            a.control("draining").await;
        }
        peer.handle(b.h.clone(), &event).await.unwrap();
        if let Some(a) = &a {
            let claim = doc(b.h.as_ref(), &claim).await;
            assert!(claim["submission"].is_null(), "{way}: {claim}");
            clock.advance(chrono::Duration::milliseconds(1500));
            if way == "ended" {
                over(peer, &b.h, "end", &id).await.unwrap();
            } else {
                let owner = placement::pair(a, "x86_64").await;
                owner.handle(a.h.clone(), &event).await.unwrap();
                stop(&owner).await;
            }
        }
        let row = get(b.h.as_ref(), &id).await.unwrap().value;
        let pending = way == "taken";
        assert_eq!(row["status"] == "queued", pending, "{way}: {row}");
        assert_eq!(rank::of_record(&row).asked, Some(at), "{way}: {row}");
        assert_eq!(row["landing_seq"], event.place.seq, "{way}: {row}");
        stop(peer).await;
    }
}

/// hgl-ai#4518: host-b writes the end of a claim that nobody took, and stops before its
/// result is out. The hub gives the request again, to host-b or to host-c.
#[tokio::test(start_paused = true)]
async fn an_end_that_its_writer_left_is_finished_by_whoever_gets_it_again() {
    for other in [false, true] {
        let (memory, _) = fleet();
        let _a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let peer = live(&b).await;
        let (event, id, _) = landing();
        peer.handle(b.h.clone(), &event).await.unwrap();
        let away = Faulty::at(&b.h, "publish", "evt.builder.not_run", Fault::Away, 1);
        let stopped = over(&peer, &away, "end", &id).now_or_never();
        assert!(stopped.is_none());
        let h = b.h.as_ref();
        let row = get(h, &id).await.unwrap().value;
        assert_eq!(
            (&row["host"], &row["away"], &row["published"]),
            (&json!(MAC), &json!(LINUX), &Value::Null)
        );
        let (next, hub) = if other {
            let mut cfg = peer.lane.cfg.clone();
            let like = cfg.peers[LINUX].clone();
            cfg.peers.insert(MAC.into(), like);
            cfg.host = "host-c".into();
            let mut lane = Lane::for_shell(cfg).await.unwrap();
            lane.exec = peer.lane.exec.clone();
            lane.arch = peer.lane.arch.clone();
            let hub: Bus = Arc::new(memory.connect("builder.host-c"));
            (Worker::new(lane), hub)
        } else {
            (live(&b).await, b.h.clone())
        };
        let row = over(&next, &hub, "end", &id).await.unwrap().after.unwrap();
        assert_eq!(row["not_run_cause"], "ended", "{row}");
        assert_eq!(row["published"], true, "{row}");
        assert_eq!(not_run_events(&memory, &id).len(), 1);
    }
}

/// hgl-ai#4390
#[tokio::test(start_paused = true)]
async fn retire_and_resume_change_the_state_that_they_are_for_and_no_other() {
    let (memory, _) = fleet();
    let b = Site::new(&memory, MAC).await;
    let peer = live(&b).await;
    let ask = async |id: &str, way: &str, host: &str| {
        let body = json!({"way":way,"item":{"id":host},"reason":"its disk"});
        let ov = serde_json::from_value(body.clone()).unwrap();
        let mut m = message(&body);
        m.env.id = id.into();
        peer.way(b.h.clone(), &m, &ov).await
    };
    let refused = async |id: &str, way: &str, host: &str, want: &str| {
        let why = ask(id, way, host).await.unwrap_err().to_string();
        assert!(why.contains(want), "{why}");
    };
    refused("r1", "retire", "host-c", "no builder").await;
    refused("r2", "resume", "host-c", "no builder").await;
    refused("r3", "resume", LINUX, "neither drained nor retired").await;

    // host-a never started, and has no control record.
    let done = ask("o1", "retire", LINUX).await.unwrap();
    assert_eq!(done.before, None);
    assert!(done.revision.is_some());
    // Given again after a stop, before the kit had its record.
    assert_eq!(ask("o1", "retire", LINUX).await.unwrap(), done);
    refused("r4", "retire", LINUX, "override resume host-a").await;

    // Another writes the record after it was read.
    let name = format!("doc.builder.control.{LINUX}");
    let gate = memory.gate(&format!("put:{name}"));
    let other = async {
        gate.reached().await;
        retire(b.h.as_ref(), LINUX).await;
        gate.open();
    };
    let (raced, ()) = tokio::join!(ask("r5", "resume", LINUX), other);
    let why = raced.unwrap_err().to_string();
    assert!(why.contains("changed after it was read"), "{why}");
    assert_eq!(doc(b.h.as_ref(), &name).await["state"], "retired");

    let done = ask("o2", "resume", LINUX).await.unwrap();
    assert_eq!(done.before.unwrap()["state"], "retired");
    let after = done.after.unwrap();
    assert_eq!(after["state"], "active");
    assert_eq!(doc(b.h.as_ref(), &name).await, after);
}

/// hgl-ai#4390: the kit gives a request again whose record it does not have yet.
#[tokio::test(start_paused = true)]
async fn a_request_given_again_undoes_no_later_decision() {
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let (own, peer) = (placement::pair(&a, "x86_64").await, live(&b).await);
    let ask = async |worker: &Worker, h: &Bus, id: &str, way: &str| {
        let body = json!({"way":way,"item":{"id":LINUX},"reason":"its disk"});
        let ov = serde_json::from_value(body.clone()).unwrap();
        let mut m = message(&body);
        m.env.id = id.into();
        worker.way(h.clone(), &m, &ov).await
    };
    let name = format!("doc.builder.control.{LINUX}");
    let drained = json!({"state":"draining"});
    b.h.doc_create(&name, drained.clone()).await.unwrap();

    let first = ask(&peer, &b.h, "o1", "resume").await.unwrap();
    assert_eq!(first.before, Some(drained));
    let second = ask(&peer, &b.h, "o2", "retire").await.unwrap();
    // The whole record that it replaced.
    assert_eq!(second.before, first.after);
    let retired = doc(b.h.as_ref(), &name).await;
    for (worker, h) in [(&peer, &b.h), (&own, &a.h)] {
        assert_eq!(ask(worker, h, "o1", "resume").await.unwrap(), first);
        assert_eq!(ask(worker, h, "o2", "retire").await.unwrap(), second);
        assert_eq!(doc(b.h.as_ref(), &name).await, retired);
    }

    // It stopped between its plan and its write, and another decided meanwhile.
    let gate = memory.gate(&format!("put:{name}"));
    tokio::select! {
        done = ask(&peer, &b.h, "o3", "resume") => panic!("{done:?}"),
        () = gate.reached() => {}
    }
    retire(b.h.as_ref(), LINUX).await;
    let late = ask(&peer, &b.h, "o3", "resume").await;
    let why = late.unwrap_err().to_string();
    assert!(why.contains("changed after it was read"), "{why}");
    assert_eq!(doc(b.h.as_ref(), &name).await, json!({"state":"retired"}));

    // Two builders have one request, and both read the same revision.
    let gate = memory.gate(&format!("put:{name}"));
    let winner = async {
        gate.reached().await;
        let done = ask(&own, &a.h, "o4", "resume").await;
        gate.open();
        done.unwrap()
    };
    let (loser, winner) = tokio::join!(ask(&peer, &b.h, "o4", "resume"), winner);
    assert_eq!(loser.unwrap(), winner);
    assert_eq!(doc(b.h.as_ref(), &name).await["state"], "active");
}

/// hgl-ai#4390: only a retired builder could run it.
#[tokio::test(start_paused = true)]
async fn an_ask_that_only_a_retired_builder_could_run_names_the_resume() {
    let (memory, _) = fleet();
    let _a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    retire(b.h.as_ref(), LINUX).await;
    let service = b.serve().await;
    let bridge = memory.connect("bridge.host-b");
    let until = bridge.clock().now() + chrono::Duration::seconds(30);
    reply(bridge.request(ready(FIRST), until).await);
    let row = get(b.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["not_run_cause"], "no-builder", "{row}");
    let why = row["reason"].as_str().unwrap();
    let way = "`hgl-ai build override resume host-a --reason TEXT`";
    assert!(why.contains(way), "{why}");

    // The host that the request names decides which builder could run it, and not the
    // platform that a request without one gets.
    for (id, pin, hint) in [
        (SECOND, json!({"host":LINUX}), true),
        (THIRD, json!({"host":MAC,"platform":"linux"}), false),
    ] {
        let mut ask = ready(id).id(id);
        for k in ["platform", "arch"] {
            ask.body.as_object_mut().unwrap().remove(k);
        }
        for (k, v) in pin.as_object().unwrap() {
            ask.body[k] = v.clone();
        }
        let until = bridge.clock().now() + chrono::Duration::seconds(30);
        reply(bridge.request(ask, until).await);
        let row = get(b.h.as_ref(), id).await.unwrap().value;
        assert_eq!(row["not_run_cause"], "no-builder", "{row}");
        let why = row["reason"].as_str().unwrap();
        assert_eq!(why.contains(way), hint, "{why}");
    }
    service.stop().await.unwrap();
}
