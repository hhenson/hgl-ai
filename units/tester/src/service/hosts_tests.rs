//! Who acts, with no program run: a worker that was not started saves what it
//! takes and begins none of it.
use super::*;
use crate::{config::Peer, examples::Examples};
use hgl_ai_kit::{State, testing::player::Player};

mod fixed;
mod gates;
mod intents;
mod kept;
mod merged;
mod placed;

const OLD: &str = "20261218-172240-4b5c6d";

struct Two {
    e: Examples,
    p: Player,
    _dirs: Vec<tempfile::TempDir>,
}

fn mac() -> Peer {
    Peer {
        platform: "macos".into(),
        arch: "aarch64".into(),
    }
}
fn linux() -> Peer {
    Peer {
        platform: "linux".into(),
        arch: "x86_64".into(),
    }
}

impl Two {
    fn new() -> Self {
        Self::with_identities(true)
    }
    fn with_identities(per_host: bool) -> Self {
        let e = Examples::new();
        Examples::per_host(&e.roots()[0], "tester", per_host);
        let p = Player::new(&e.roots()).unwrap();
        Self {
            e,
            p,
            _dirs: Vec::new(),
        }
    }
    fn tester(&mut self, host: &str, here: Peer, peers: &[(&str, Peer)]) -> (Bus, Tester) {
        let dir = tempfile::tempdir().unwrap();
        let peers: serde_json::Map<_, _> = peers
            .iter()
            .map(|(host, p)| ((*host).into(), json!({"platform":p.platform,"arch":p.arch})))
            .collect();
        let cfg = json!({"host":host,"root":dir.path(),"peers":peers});
        let mut lane = Lane::new(serde_json::from_value(cfg).unwrap()).unwrap();
        lane.here = here;
        self._dirs.push(dir);
        let h: Bus = Arc::new(self.p.hub.connect(&format!("tester.{host}")));
        let contracts = Contracts::open(&self.e.roots()).unwrap();
        (h, Tester::new(contracts, Worker::new(lane)))
    }
    fn example(&self, id: &str, name: &str) -> Value {
        let (ok, _) = self.p.contracts.examples(id).unwrap();
        ok.into_iter()
            .find(|e| e.file.ends_with(name))
            .unwrap()
            .value
    }
    /// A run of an artifact of `of` that the tester of `host` has.
    async fn row(&self, id: &str, host: &str, of: &Peer, edit: impl Fn(&mut Value)) {
        let mut r = self.example("doc.tester.run.v1", "ready-from-built.json");
        r["id"] = id.into();
        r["host"] = host.into();
        r["platform"] = of.platform.clone().into();
        r["arch"] = of.arch.clone().into();
        r["published"] = true.into();
        edit(&mut r);
        let h = self.p.hub.connect("tester.test-a");
        h.doc_create(&key(id), r).await.unwrap();
    }
}

fn message(v: &Value) -> Message {
    let place = hgl_ai_kit::Place::new("examples", 1);
    Message::decode(&serde_json::to_vec(v).unwrap(), place).unwrap()
}
fn ctx(h: &Bus) -> Ctx {
    Ctx {
        unit: "tester".into(),
        hub: h.clone(),
    }
}

#[tokio::test(start_paused = true)]
async fn placement_closure_and_replacement_cost_the_same_with_five_or_five_thousand_runs() {
    use std::sync::atomic::Ordering;
    async fn calls(count: usize) -> Result<[usize; 3]> {
        let mut two = Two::new();
        let (h, tester) = two.tester("test-a", mac(), &[("test-b", linux()), ("test-c", linux())]);
        let w = &tester.jobs;
        for i in 0..count {
            let id = format!("20261217-120000-{i:06}");
            h.doc_create(&key(&id), json!({"id":id,"host":"test-a","status":"pass"}))
                .await?;
        }
        let cut = crate::cut::Cut::new(h.clone());
        let hub = cut.as_ref();
        w.history(hub).await?;
        // Held::newest bypasses Cut. Check that each operation refreshes once.
        let refresh = format!("newest:{PREFIX}");
        let calls = || cut.document_calls.swap(0, Ordering::SeqCst) + 1;
        cut.document_calls.store(0, Ordering::SeqCst);
        two.p.hub.cut(&refresh, 3);

        // Both peers lack used. One snapshot must suffice for both.
        let name = key(OLD);
        let rev = h
            .doc_create(&name, json!({"id":OLD,"host":"test-b","status":"queued"}))
            .await?;
        let build = json!({"platform":"linux","arch":linux().arch});
        assert_eq!(w.place(hub, &build).await?.as_deref(), Some("test-c"));
        let placement = calls();

        let t = json!({"repo":"demo","issue":1});
        let mut row = json!({"id":OLD,"host":"test-a","status":"pass","repo":"demo","about":t});
        let rev = h.doc_update(&name, row.clone(), rev).await?;
        let intake = w.intake_for_close(hub, &t, 1).await?.unwrap();
        assert!(intake.by_task.as_ref().unwrap()[&t.to_string()].contains(OLD));
        drop(intake);
        let closure = calls();

        let id = "20261219-120000-000001";
        row["replacement"] = json!({"id":id,"host":"test-d","status":"queued"});
        h.doc_update(&name, row.clone(), rev).await?;
        assert_eq!(w.named(hub, id, "end").await?.value, row["replacement"]);
        let replacement = calls();

        assert_eq!(cut.holds.load(Ordering::SeqCst), 1);
        assert!(w.history(hub).await.is_err());
        Ok([placement, closure, replacement])
    }
    assert_eq!(calls(5000).await.unwrap(), calls(5).await.unwrap());
}

#[tokio::test(start_paused = true)]
async fn a_new_run_goes_to_a_host_of_its_os_and_processor_and_routing_writes_nothing() {
    let mut two = Two::new();
    let arm = Peer {
        arch: "aarch64".into(),
        ..linux()
    };
    let peers = [
        ("test-b", linux()),
        ("test-c", linux()),
        ("test-d", arm.clone()),
    ];
    let (h, tester) = two.tester("test-a", mac(), &peers);
    let mut build = two.example("doc.builder.build.v2", "gate-pass-replaced.json");
    build.as_object_mut().unwrap().remove("replaced");
    let mut request = two.example("req.tester.run.v1", "custom.json");
    request["body"]["repo"] = build["repo"].clone();
    // One of the two that can has work already.
    two.row(OLD, "test-b", &linux(), |r| r["status"] = "queued".into())
        .await;
    let other = Peer {
        arch: "x86_64".into(),
        ..mac()
    };
    for (n, (of, to)) in [
        (mac(), Some("test-a")),
        (linux(), Some("test-c")),
        (arm, Some("test-d")),
        (other, None),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("20261219-120000-00000{n}");
        build["id"] = id.clone().into();
        build["platform"] = of.platform.into();
        build["arch"] = of.arch.into();
        let builder = two.p.connect("builder");
        let name = format!("{}{id}", lane::BUILDS);
        builder.doc_create(&name, build.clone()).await.unwrap();
        request["body"]["build"] = id.into();
        let writes = two.p.hub.writes().len();
        let host = tester.request_host(&ctx(&h), &message(&request)).await;
        assert_eq!(host.unwrap().as_deref(), to);
        assert_eq!(two.p.hub.writes().len(), writes);
    }
    // Only the comparison of their load fails: the first that can has it.
    two.p.hub.cut(&format!("newest:{PREFIX}"), 0);
    request["body"]["build"] = "20261219-120000-000001".into();
    let host = tester.request_host(&ctx(&h), &message(&request)).await;
    assert_eq!(host.unwrap().as_deref(), Some("test-b"));
    // After a failed read the request is still nobody's.
    let mut again = two.example("req.tester.again.v1", "coordinator.json");
    again["body"]["id"] = OLD.into();
    let cut = crate::cut::Cut::new(h.clone());
    cut.fail_next_read(&key(OLD));
    let failed = tester
        .request_host(&ctx(&(cut as Bus)), &message(&again))
        .await;
    assert!(matches!(failed, Err(HubError::Unreachable { .. })));
}

#[tokio::test(start_paused = true)]
async fn a_retry_stays_with_its_tester_unless_that_cannot_run_it() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", mac(), &[("test-b", linux())]);
    let mut again = two.example("req.tester.again.v1", "coordinator.json");
    let mut log = two.example("req.tester.log.v1", "step.json");
    for (n, (host, of, retry, logs)) in [
        ("test-b", linux(), Some("test-b"), Some("test-b")),
        ("test-a", mac(), Some("test-a"), Some("test-a")),
        // It ended there because no tester was known that could run it.
        ("test-a", linux(), Some("test-b"), Some("test-a")),
        // Its host has no tester any more.
        ("test-z", linux(), Some("test-b"), None),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("20261218-181500-00000{n}");
        two.row(&id, host, &of, |r| r["status"] = "not-run".into())
            .await;
        again["body"]["id"] = id.clone().into();
        log["body"]["id"] = id.into();
        for (request, to) in [(&again, retry), (&log, logs)] {
            let host = tester.request_host(&ctx(&h), &message(request)).await;
            assert_eq!(host.unwrap().as_deref(), to, "{request}");
        }
    }
    let reply = tester.request(&ctx(&h), &message(&log)).await;
    assert_eq!(reply, Reply::refused("the log is on tester test-z"));
}

/// The kit passes no named request on, so it is refused where it cannot run.
#[tokio::test(start_paused = true)]
async fn a_request_that_names_the_wrong_host_leaves_no_run() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", mac(), &[("test-b", linux())]);
    two.row(OLD, "test-b", &linux(), |r| r["status"] = "not-run".into())
        .await;
    let mut again = two.example("req.tester.again.v1", "coordinator.json");
    again["body"]["id"] = OLD.into();
    again["env"]["host"] = "test-a".into();
    let reply = tester.request(&ctx(&h), &message(&again)).await;
    let why = "tester test-a does not run linux-x86_64 artifacts";
    assert_eq!(reply, Reply::refused(why));
    assert_eq!(records(h.as_ref()).await.unwrap().len(), 1);

    let (h, tester) = two.tester("test-b", linux(), &[("test-a", mac())]);
    again["env"]["id"] = "right-host".into();
    again["env"]["host"] = "test-b".into();
    let reply = tester.request(&ctx(&h), &message(&again)).await;
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    let retry = field(reply.value.as_ref().unwrap(), "id")
        .unwrap()
        .to_owned();
    let retry = get(h.as_ref(), &retry).await.unwrap().value;
    assert_eq!(retry["host"], "test-b");
    assert_eq!(retry["retry_of"], OLD);
}

/// The copy that the kit passes on names a host, and the first one did not.
#[tokio::test(start_paused = true)]
async fn a_request_bound_before_it_was_passed_on_is_the_same_request() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-b", linux(), &[("test-a", mac())]);
    two.row(OLD, "test-b", &linux(), |r| r["status"] = "not-run".into())
        .await;
    let mut again = two.example("req.tester.again.v1", "coordinator.json");
    again["body"]["id"] = OLD.into();
    let first = tester.request(&ctx(&h), &message(&again)).await;
    assert_eq!(first.state, State::Accepted, "{first:?}");
    again["env"]["host"] = "test-b".into();
    let second = tester.request(&ctx(&h), &message(&again)).await;
    assert_eq!(second, first.repeated());
}

#[tokio::test(start_paused = true)]
async fn service_failure_ends_a_registered_run_before_its_first_poll() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let ready = two.example("doc.tester.run.v2", "ready-worker.json");
    let run = plan::repeat(h.as_ref(), "test-a", OLD, &ready);
    h.doc_create(&key(OLD), run).await.unwrap();

    // On this single-thread runtime start registers the job and returns
    // without yielding again. Fail before the service opens, with no
    // graceful stop or override to settle the job.
    let w = &tester.jobs;
    w.start(h.clone()).await.unwrap();
    assert_eq!(w.at_work(), [OLD]);
    w.shutdown().await;

    let saved = get(h.as_ref(), OLD).await.unwrap().value;
    assert_eq!(saved["status"], "not-run");
    assert_eq!(saved["not_run_cause"], "ended");
    assert_eq!(saved["published"], true);
    assert!(w.at_work().is_empty());
}

#[tokio::test(start_paused = true)]
async fn only_the_owner_ends_replaces_or_finishes_a_run() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[("test-b", linux())]);
    let passed = "20261218-172233-9c04ee";
    two.row(passed, "test-b", &linux(), |_| {}).await;
    two.row(OLD, "test-b", &linux(), |r| r["status"] = "queued".into())
        .await;
    let writes = two.p.hub.writes().len();
    for (name, id) in [("fresh.json", passed), ("end.json", OLD)] {
        let mut ov = two.example("override.tester.v2", name);
        ov["body"]["item"]["id"] = id.into();
        let way: Override = serde_json::from_value(ov["body"].clone()).unwrap();
        let WayOutcome::Refused(why) = tester.way(&ctx(&h), &message(&ov), &way).await else {
            panic!("a peer's run was changed")
        };
        assert!(why.starts_with("run belongs to tester test-b"), "{why}");
    }
    let w = &tester.jobs;
    w.finish(h.as_ref(), OLD, &Err(anyhow::anyhow!("ended")))
        .await
        .unwrap();
    w.run_job(
        h.clone(),
        OLD,
        &Cancel::default(),
        &Default::default(),
        &mut None,
    )
    .await
    .unwrap();
    assert_eq!(two.p.hub.writes().len(), writes);
    assert!(two.p.hub.stored().is_empty());
}

/// A verdict of `test-b` answered for a run of `test-a`, and `fresh` of that
/// run replaced it. The successor is the work of `test-a` alone.
#[tokio::test(start_paused = true)]
async fn a_replacement_belongs_to_the_host_that_it_names() {
    let mut two = Two::new();
    let (leader, reused) = ("20261218-172233-9c04ee", "20261218-174500-3a8c5e");
    two.row(leader, "test-b", &linux(), |_| {}).await;
    two.row(reused, "test-a", &linux(), |r| {
        r["reused"] = json!({"from":leader,"host":"test-b","how":"pass"});
    })
    .await;
    let mut ov = two.example("override.tester.v2", "fresh.json");
    ov["body"]["item"]["id"] = reused.into();
    let way: Override = serde_json::from_value(ov["body"].clone()).unwrap();
    let m = message(&ov);
    let next = next_id(&m, "fresh");
    let (h, tester) = two.tester("test-a", linux(), &[("test-b", linux())]);
    // The successor is committed, and its own record is not written yet.
    two.p.hub.cut(&key(&next), 0);
    let done = tester.way(&ctx(&h), &m, &way).await;
    assert!(matches!(done, WayOutcome::Done(_)), "{done:?}");
    assert!(h.doc_get(&key(&next)).await.unwrap().is_none());

    let (b, peer) = two.tester("test-b", linux(), &[("test-a", linux())]);
    peer.jobs.start(b.clone()).await.unwrap();
    assert!(b.doc_get(&key(&next)).await.unwrap().is_none());
    peer.jobs.shutdown().await;
    let run = get(h.as_ref(), leader).await.unwrap().value["replacement"].clone();
    assert_eq!(run["host"], "test-a");
    tester.jobs.submit(h.as_ref(), run).await.unwrap();
    let row = get(h.as_ref(), &next).await.unwrap().value;
    assert_eq!(
        (&row["host"], &row["replaces"]),
        (&json!("test-a"), &json!(leader))
    );
}

/// A new identity is given every tick again from the start of the stream.
#[tokio::test(start_paused = true)]
async fn a_night_from_before_the_hosts_had_identities_is_not_planned_again() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[("test-b", mac())]);
    let mut tick = two.example("evt.scheduler.tick.v1", "slot.json");
    tick["body"]["schedule"] = "nightly".into();
    let plans = "doc.tester.nightly.";
    let old = format!("{plans}{}", tick["env"]["id"].as_str().unwrap());
    h.doc_create(&old, json!({"host":"test-b","runs":[],"state":"queued"}))
        .await
        .unwrap();
    let handled = tester.handle(&ctx(&h), &message(&tick)).await;
    assert_eq!(handled, Handled::Done);
    assert_eq!(h.doc_keys(plans).await.unwrap(), [old]);
}

#[tokio::test(start_paused = true)]
async fn a_tester_starts_only_under_the_identity_of_its_own_host() {
    let mut two = Two::new();
    let (h, _) = two.tester("test-b", linux(), &[]);
    let (_, tester) = two.tester("test-a", linux(), &[]);
    let refused = tester.jobs.start(h.clone()).await.unwrap_err().to_string();
    assert!(refused.contains("hub identity"), "{refused}");
    // Nor does it write that host's row.
    let refused = crate::cli::begin(&tester.jobs, &h).await.unwrap_err();
    assert!(refused.to_string().contains("hub identity"), "{refused}");
    let row = format!("{}test-a", crate::service::resources::IN_FORCE);
    assert!(h.doc_get(&row).await.unwrap().is_none());
}

fn overriding(two: &Two, way: &str, id: &str) -> (Message, Override) {
    let mut ov = two.example("override.tester.v2", &format!("{way}.json"));
    ov["body"]["item"]["id"] = id.into();
    let way = serde_json::from_value(ov["body"].clone()).unwrap();
    (message(&ov), way)
}

/// `test-z` runs now, and says so each minute.
async fn sign_of_life(h: &Bus) {
    let sign = json!({"unit":"tester","host":"test-z","version":"1","id":"1","every_s":60,
        "started_at":"20261218T000000Z","at":"20261218T000000Z"});
    h.doc_create("doc.tester.alive.test-z", sign).await.unwrap();
}

/// hgl-ai#4311. `test-z` is in no settings: it is gone once its sign of life is too old.
#[tokio::test(start_paused = true)]
async fn a_tester_ends_a_run_of_one_that_is_gone_but_of_none_that_lives() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[("test-b", linux())]);
    two.row(OLD, "test-z", &linux(), |r| {
        r["status"] = "running".into();
        r["starting"] = true.into();
        r["steps"] = json!([{"name":"unit","status":"running"}]);
        r.as_object_mut().unwrap().remove("published");
    })
    .await;
    sign_of_life(&h).await;
    let (m, way) = overriding(&two, "end", OLD);
    two.p.clock.advance(chrono::Duration::seconds(180));
    let WayOutcome::Refused(why) = tester.way(&ctx(&h), &m, &way).await else {
        panic!("the run of a tester that lives was ended")
    };
    assert!(why.contains("signs of life"), "{why}");
    assert_eq!(
        get(h.as_ref(), OLD).await.unwrap().value["status"],
        "running"
    );

    two.p.clock.advance(chrono::Duration::seconds(1));
    for _ in 0..2 {
        let done = tester.way(&ctx(&h), &m, &way).await;
        let WayOutcome::Done(change) = done else {
            panic!("{done:?}")
        };
        assert_eq!(change.before.unwrap()["status"], "running");
        let run = change.after.unwrap();
        assert_eq!(
            (&run["status"], &run["published"]),
            (&json!("not-run"), &json!(true))
        );
        assert_eq!(run["steps"][0]["status"], "stopped");
        assert_eq!(run["reason"], "ended: tester test-z will not come back");
    }
    // Its start was never told of, and comes before its end.
    let kinds: Vec<_> = two
        .p
        .hub
        .stored()
        .iter()
        .map(|s| s.decode().unwrap().env.kind)
        .collect();
    assert_eq!(kinds, ["evt.tester.run", "evt.tester.not_run"]);

    let mut again = two.example("req.tester.again.v1", "coordinator.json");
    again["body"]["id"] = OLD.into();
    let reply = tester.request(&ctx(&h), &message(&again)).await;
    let next = field(reply.value.as_ref().unwrap(), "id")
        .unwrap()
        .to_owned();
    assert_eq!(
        get(h.as_ref(), &next).await.unwrap().value["host"],
        "test-a"
    );
}

/// hgl-ai#5230: a sign that states five beats holds for five, not for three.
#[tokio::test(start_paused = true)]
async fn a_tester_that_states_more_beats_is_gone_only_after_them() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[("test-b", linux())]);
    two.row(OLD, "test-z", &linux(), |r| r["status"] = "queued".into())
        .await;
    let sign = json!({"unit":"tester","host":"test-z","version":"1","id":"1","every_s":60,
        "silent_after":5,"started_at":"20261218T000000Z","at":"20261218T000000Z"});
    h.doc_create("doc.tester.alive.test-z", sign).await.unwrap();
    let (m, way) = overriding(&two, "end", OLD);
    two.p.clock.advance(chrono::Duration::seconds(300));
    let WayOutcome::Refused(why) = tester.way(&ctx(&h), &m, &way).await else {
        panic!("the run of a tester that lives was ended")
    };
    assert!(why.contains("signs of life"), "{why}");
    two.p.clock.advance(chrono::Duration::seconds(1));
    let done = tester.way(&ctx(&h), &m, &way).await;
    assert!(matches!(done, WayOutcome::Done(_)), "{done:?}");
}

/// With one identity for the unit there is no list of testers, as after a move of it.
#[tokio::test(start_paused = true)]
async fn a_run_from_before_the_one_tester_moved_is_ended() {
    let mut two = Two::with_identities(false);
    let (_, tester) = two.tester("test-a", linux(), &[]);
    let h: Bus = Arc::new(two.p.hub.connect("tester"));
    assert!(h.host().is_none());
    let mut run = two.example("doc.tester.run.v1", "ready-from-built.json");
    run["id"] = OLD.into();
    run["host"] = "test-z".into();
    run["status"] = "queued".into();
    h.doc_create(&key(OLD), run).await.unwrap();
    let (m, way) = overriding(&two, "end", OLD);
    let done = tester.way(&ctx(&h), &m, &way).await;
    assert!(matches!(done, WayOutcome::Done(_)), "{done:?}");
    assert_eq!(
        get(h.as_ref(), OLD).await.unwrap().value["status"],
        "not-run"
    );
}

#[tokio::test(start_paused = true)]
async fn a_verdict_of_a_tester_that_is_gone_is_replaced_where_its_artifacts_run() {
    let mut two = Two::new();
    two.row(OLD, "test-z", &linux(), |_| {}).await;
    let (m, way) = overriding(&two, "fresh", OLD);
    let (h, tester) = two.tester("test-a", mac(), &[]);
    let refused = tester.way(&ctx(&h), &m, &way).await;
    let WayOutcome::Refused(why) = refused else {
        panic!("replaced by a run that cannot be")
    };
    assert!(why.contains("--host"), "{why}");
    let (h, tester) = two.tester("test-b", linux(), &[]);
    let done = tester.way(&ctx(&h), &m, &way).await;
    let WayOutcome::Done(change) = done else {
        panic!("{done:?}")
    };
    let next = field(change.after.as_ref().unwrap(), "id")
        .unwrap()
        .to_owned();
    let run = get(h.as_ref(), &next).await.unwrap().value;
    assert_eq!(
        (&run["host"], &run["replaces"]),
        (&json!("test-b"), &json!(OLD))
    );
}

#[tokio::test(start_paused = true)]
async fn a_gate_attaching_here_or_on_a_peer_promotes_the_waiting_leader() {
    for local in [true, false] {
        let mut two = Two::new();
        let mine = "20261219-090000-00000b";
        let claim = "doc.tester.admit.work";
        for (id, purpose, host) in [
            (OLD, "ready", "test-a"),
            (mine, "gate", if local { "test-a" } else { "test-b" }),
        ] {
            two.row(id, host, &linux(), |r| {
                r["fingerprint"] = claim.into();
                r["status"] = "queued".into();
                r["purpose"] = purpose.into();
                r["kind"] = "release".into();
            })
            .await;
        }
        let (h, leader) = two.tester("test-a", linux(), &[]);
        let (peer, other) = two.tester("test-b", linux(), &[]);
        h.doc_create(claim, json!({"id":OLD})).await.unwrap();
        let run = get(h.as_ref(), mine).await.unwrap().value;
        let ready = get(h.as_ref(), OLD).await.unwrap().value;
        let worker = &leader.jobs;
        let _first = worker.enter("ordinary");
        let turn = worker.enter(OLD);
        let cancel = Cancel::default();
        let (bus, follower) = if local {
            (&h, worker)
        } else {
            (&peer, &other.jobs)
        };
        let waits = admission::admit(follower, bus.as_ref(), &run, claim, &cancel);
        tokio::pin!(waits);
        let mut rows = h.doc_watch(&key(mine)).await.unwrap();
        loop {
            tokio::select! {
                outcome = &mut waits => panic!("expected attachment, got {outcome:?}"),
                row = rows.next() => {
                    if row.unwrap().unwrap().value["reason"].as_str().is_some_and(|s| s.contains(OLD)) {
                        break;
                    }
                }
            }
        }
        if !local {
            admission::follow_gate(worker, h.as_ref(), OLD, &ready).await;
        }
        assert_eq!(worker.line.borrow().of(OLD, "test-a", 1).unwrap().0, 1);
        turn.acquire(&cancel).await.unwrap();
    }
}

/// `fresh` commits the new run in the record of the old one. If its tester is gone before
/// it queues that run, each later run of the build waits for one that has no record.
#[tokio::test(start_paused = true)]
async fn a_run_that_was_promised_and_never_queued_is_ended_and_the_next_goes_on() {
    let mut two = Two::new();
    let next = "20261219-080000-00000a";
    let claim = "doc.tester.admit.work";
    two.row(OLD, "test-z", &linux(), |r| {
        r["fingerprint"] = claim.into();
        let mut run = r.clone();
        for k in ["fingerprint", "published"] {
            run.as_object_mut().unwrap().remove(k);
        }
        run["id"] = next.into();
        run["status"] = "queued".into();
        run["replaces"] = OLD.into();
        r["replaced"] = json!({"by":next,"override":"fresh-1"});
        r["replacement"] = run;
    })
    .await;
    let mine = "20261219-090000-00000b";
    two.row(mine, "test-a", &linux(), |r| {
        r["status"] = "queued".into();
        r["fingerprint"] = claim.into();
    })
    .await;
    let (h, tester) = two.tester("test-a", linux(), &[]);
    h.doc_create(claim, json!({"id":OLD})).await.unwrap();
    let run = get(h.as_ref(), mine).await.unwrap().value;
    let cancel = Cancel::default();
    let waits = admission::admit(&tester.jobs, h.as_ref(), &run, claim, &cancel);
    tokio::pin!(waits);
    let mut rows = h.doc_watch(&key(mine)).await.unwrap();
    let mut said = String::new();
    while said.is_empty() {
        tokio::select! {
            _ = &mut waits => panic!("it waits for no one"),
            row = rows.next() => {
                let row = row.unwrap().unwrap().value;
                said = row["reason"].as_str().unwrap_or_default().into();
            }
        }
    }
    let way = way_out(&get(h.as_ref(), mine).await.unwrap().value).unwrap();
    assert!(
        way.starts_with(&format!("hgl-ai test override end {next} ")),
        "{way}"
    );

    let (m, way) = overriding(&two, "end", next);
    let done = tester.way(&ctx(&h), &m, &way).await;
    assert!(matches!(done, WayOutcome::Done(_)), "{done:?}");
    assert!(waits.await.unwrap().is_none());
    let leader = h.doc_get(claim).await.unwrap().unwrap().value;
    assert_eq!(leader["id"], mine);
}

/// hgl-ai#4458: the tester of the run comes back after the first look for it, and its write
/// wins. The next attempt finds it.
#[tokio::test(start_paused = true)]
async fn an_attempt_that_lost_to_a_tester_that_is_back_changes_nothing() {
    for way in ["end", "fresh"] {
        let mut two = Two::new();
        let (h, tester) = two.tester("test-a", linux(), &[]);
        two.row(OLD, "test-z", &linux(), |r| {
            if way == "end" {
                r["status"] = "running".into();
                r.as_object_mut().unwrap().remove("published");
            }
        })
        .await;
        let cut = crate::cut::Cut::new(h.clone());
        cut.compete(&key(OLD), 0, |r| r["sent_start"] = "back".into());
        let theirs = two.p.hub.gate(&format!("wrote:{}", key(OLD)));
        let (m, ov) = overriding(&two, way, OLD);
        let ctx = ctx(&(cut.clone() as Bus));
        let (done, ()) = tokio::join!(tester.way(&ctx, &m, &ov), async {
            theirs.reached().await;
            sign_of_life(&h).await;
            theirs.open();
        });
        assert!(cut.competed());
        let WayOutcome::Refused(why) = done else {
            panic!("{way}: {done:?}")
        };
        assert!(why.contains("signs of life"), "{why}");
        let run = get(h.as_ref(), OLD).await.unwrap().value;
        assert_eq!(run["sent_start"], "back");
        assert!(run["replaced"].is_null() && run["ended_by"].is_null());
        assert_eq!(run["status"] == "running", way == "end");
        // Its reservation is given back.
        assert!(tester.jobs.intake.lock().await.reserved.is_empty());
    }
}

/// hgl-ai#4458: the change is made, and the tester that made it stops before the kit has a
/// record of that. The other one is back when the same request comes again.
#[tokio::test(start_paused = true)]
async fn a_change_that_was_made_is_not_refused_once_the_tester_is_back() {
    for way in ["end", "fresh"] {
        let mut two = Two::new();
        let (h, tester) = two.tester("test-a", linux(), &[]);
        two.row(OLD, "test-z", &linux(), |r| {
            if way == "end" {
                r["status"] = "queued".into();
                r.as_object_mut().unwrap().remove("published");
            }
        })
        .await;
        let (m, ov) = overriding(&two, way, OLD);
        let WayOutcome::Done(first) = tester.way(&ctx(&h), &m, &ov).await else {
            panic!("{way} was refused")
        };
        sign_of_life(&h).await;
        let (_, anew) = two.tester("test-a", linux(), &[]);
        let (own, back) = two.tester("test-z", linux(), &[]);
        for (h, tester) in [(&h, &anew), (&own, &back)] {
            let again = tester.way(&ctx(h), &m, &ov).await;
            let WayOutcome::Done(again) = again else {
                panic!("{way}: {again:?}")
            };
            assert_eq!((&again.before, &again.after), (&first.before, &first.after));
        }
        assert_eq!(
            records(h.as_ref()).await.unwrap().len(),
            if way == "end" { 1 } else { 2 }
        );
        // Another request finds the tester back.
        let mut other = m.clone();
        other.env.id = "another".into();
        let refused = anew.way(&ctx(&h), &other, &ov).await;
        assert!(matches!(refused, WayOutcome::Refused(_)), "{refused:?}");
    }
}

/// hgl-ai#4458: the closure is of the former life of the task.
#[tokio::test(start_paused = true)]
async fn the_log_of_a_run_is_gone_only_with_the_life_of_its_task() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let former = "20261218-172233-9c04ee";
    let of_task = |r: &mut Value| {
        r["purpose"] = "gate".into();
        r["about"]["issue"] = 12.into();
    };
    two.row(OLD, "test-a", &linux(), |r| {
        of_task(r);
        r["status"] = "queued".into();
    })
    .await;
    // The output went, and the write that says so was lost.
    two.row(former, "test-a", &linux(), |r| {
        of_task(r);
        r["closed"] = true.into();
    })
    .await;
    let run = get(h.as_ref(), OLD).await.unwrap().value;
    let t = task(&run).unwrap();
    let mut log = two.example("req.tester.log.v1", "step.json");
    let mut answers = async |id: &str| {
        log["body"]["id"] = id.into();
        let reply = tester.request(&ctx(&h), &message(&log)).await;
        reply.value.is_some_and(|v| v["gone"] == "with-task")
    };
    assert!(!answers(OLD).await);
    tester.jobs.close_task(h.as_ref(), &t, 5).await.unwrap();
    assert!(answers(OLD).await && answers(former).await);
    closing::open_again(h.as_ref(), &t, 8).await.unwrap();
    assert!(!answers(OLD).await);
    assert!(answers(former).await);
}

#[tokio::test(start_paused = true)]
async fn startup_reads_published_runs_once_and_landing_only_visits_its_own_task() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let other = "20261218-172241-4b5c6d";
    let peer = "20261218-172242-4b5c6d";
    let rows = [
        (OLD, "test-a", 12),
        (other, "test-a", 13),
        (peer, "test-b", 12),
    ];
    for (id, host, issue) in rows {
        two.row(id, host, &linux(), |r| {
            r["purpose"] = "gate".into();
            r["about"]["issue"] = issue.into();
        })
        .await;
    }
    let cut = crate::cut::Cut::new(h.clone());
    // The start reads the runs together, and neither it nor the landing gets this one alone.
    cut.fail_next_read(&key(other));
    tester.jobs.start(cut.clone()).await.unwrap();
    tester.jobs.finish_discovery().await;
    assert_eq!(cut.holds.load(std::sync::atomic::Ordering::SeqCst), 1);
    let mut close = two.example("evt.coordinator.decision.v2", "assign.json");
    close["env"]["about"] = json!({"repo":"hgl-ai","issue":12});
    close["body"]["action"] = "landed".into();
    let close = message(&close);
    cut.exhaust_next_listing(PREFIX);
    tester.jobs.handle(cut.as_ref(), &close).await.unwrap();
    assert_eq!(get(h.as_ref(), OLD).await.unwrap().value["gone"], true);
    for id in [other, peer] {
        assert_ne!(get(h.as_ref(), id).await.unwrap().value["gone"], true);
    }
    assert!(cut.doc_get(&key(other)).await.is_err());
    assert!(cut.doc_keys(PREFIX).await.is_err());
    // A repeated decision has no work left, even if its old row cannot be read.
    cut.fail_next_read(&key(OLD));
    tester.jobs.handle(cut.as_ref(), &close).await.unwrap();
    assert!(cut.doc_get(&key(OLD)).await.is_err());
    tester.jobs.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_restored_fetch_cannot_dispatch_during_the_closure_write() -> Result<()> {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let w = &tester.jobs;
    let old = two.example("doc.tester.run.v1", "ready-from-built.json");
    let mut run = plan::repeat(h.as_ref(), "test-a", OLD, &old);
    run["about"] = json!({"repo":"hgl-ai","issue":12});
    run["status"] = "running".into();
    run["taking"] = true.into();
    let task = task(&run).unwrap();
    let name = key(OLD);
    h.doc_create(&name, run).await?;
    let marker = w.return_marker(OLD);
    std::fs::create_dir_all(marker.parent().unwrap())?;
    std::fs::write(&marker, b"")?;
    let restore = two.p.hub.gate(&format!("put:{name}"));
    w.start(h.clone()).await?;
    restore.reached().await;
    assert!(w.intake.try_lock().is_ok());
    let mut rows = h.doc_watch(&name).await?;
    assert_eq!(rows.next().await.unwrap()?.value["status"], "running");

    let tombstone = closing::closed(&task);
    let fence = two.p.hub.gate(&format!("create:{tombstone}"));
    let mut decision = two.example("evt.coordinator.decision.v2", "assign.json");
    decision["env"]["about"] = task;
    decision["body"]["action"] = "closed".into();
    let close = message(&decision);
    let closing = w.handle(h.as_ref(), &close);
    tokio::pin!(closing);
    tokio::select! {
        _ = fence.reached() => {}
        result = &mut closing => panic!("closure missed the fence: {result:?}"),
    }
    // Closure has already cancelled the jobs in its snapshot. The return
    // can commit, but the job must not start before the tombstone exists.
    restore.open();
    assert_eq!(rows.next().await.unwrap()?.value["status"], "queued");
    assert!(w.at_work().is_empty());
    assert!(marker.exists());
    fence.open();
    closing.await?;
    w.drained().await;
    let ended = get(h.as_ref(), OLD).await?.value;
    assert_eq!(ended["status"], "not-run");
    assert_eq!(ended["gone"], true);
    assert!(!marker.exists());
    w.shutdown().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn closure_finds_a_recovered_run_before_its_create_reply_arrives() -> Result<()> {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let w = &tester.jobs;
    w.start(h.clone()).await?;
    w.finish_discovery().await;

    let old = two.example("doc.tester.run.v1", "ready-from-built.json");
    let mut run = plan::repeat(h.as_ref(), "test-a", OLD, &old);
    run["about"] = json!({"repo":"hgl-ai","issue":12});
    let t = task(&run).unwrap();
    let binding = "doc.tester.request.recovered";
    let saved = json!({"id":OLD,"submission":run});
    h.doc_create(binding, saved).await?;
    let cut = crate::cut::Cut::new(h.clone());
    let reply = cut.hold_create_reply(&key(OLD));
    let mut writes = h.doc_watch(&key(OLD)).await?;
    let known = BTreeSet::new();
    let restore = w.restore_binding(cut.as_ref(), binding, &known, None);
    tokio::pin!(restore);
    tokio::select! {
        result = &mut restore => panic!("create was not held: {result:?}"),
        row = writes.next() => assert_eq!(row.unwrap()?.value["status"], "queued"),
    }
    let ended = close_pending_run(&two, w, &cut, &t).await?;
    reply.send(()).unwrap();
    assert_eq!(restore.await?, Some(()));
    check_closed_run(w, h.as_ref(), ended).await
}

async fn close_pending_run(
    two: &Two,
    w: &Worker,
    cut: &crate::cut::Cut,
    t: &Value,
) -> Result<Value> {
    assert!(w.intake.try_lock().is_ok());
    let mut close = two.example("evt.coordinator.decision.v2", "assign.json");
    close["env"]["about"] = t.clone();
    close["body"]["action"] = "closed".into();
    cut.exhaust_next_listing(PREFIX);
    w.handle(cut, &message(&close)).await?;
    let ended = get(cut, OLD).await?.value;
    assert_eq!(ended["status"], "not-run");
    assert_eq!(ended["closed"], true);
    assert_eq!(ended["gone"], true);
    closing::open_again(cut, t, 2).await?;
    Ok(ended)
}

async fn check_closed_run(w: &Worker, h: &dyn Hub, ended: Value) -> Result<()> {
    assert!(w.at_work().is_empty());
    assert_eq!(get(h, OLD).await?.value, ended);
    let intake = w.intake.lock().await;
    assert!(intake.creating.is_empty());
    assert!(intake.by_task.as_ref().unwrap().is_empty());
    drop(intake);
    w.shutdown().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn closure_finds_a_transfer_before_its_reply_even_if_the_watch_stops() -> Result<()> {
    for (before_write, lost) in [(true, false), (false, false), (false, true)] {
        let mut two = Two::new();
        let (h, tester) = two.tester("test-a", linux(), &[("test-b", linux())]);
        let w = &tester.jobs;
        let mut run = interrupted(&two, &h);
        run["about"] = json!({"repo":"hgl-ai","issue":12});
        let t = task(&run).unwrap();
        let name = key(OLD);
        h.doc_create(&name, run).await?;
        two.p.clock.advance(chrono::Duration::seconds(300));
        let write = before_write.then(|| two.p.hub.gate(&format!("put:{name}")));
        let reply = two.p.hub.gate(&format!("wrote:{name}"));
        w.start(h.clone()).await?;
        w.finish_discovery().await;
        let cut = crate::cut::Cut::new(h.clone());
        let close = close_pending_run(&two, w, &cut, &t);
        tokio::pin!(close);
        if let Some(write) = write {
            write.reached().await;
            // The old owner's row is visible but cannot settle the transfer.
            assert!(futures::poll!(&mut close).is_pending());
            write.open();
        }
        reply.reached().await;
        assert_eq!(get(h.as_ref(), OLD).await?.value["host"], "test-a");
        let queue = w.queues.get(OLD.into());
        if lost {
            let watch = w.rescue.lock().unwrap().take().unwrap();
            watch.abort();
            assert!(watch.await.unwrap_err().is_cancelled());
        }
        let ended = close.await?;
        reply.open();
        // The writer releases this permit only after it handles the reply.
        drop(queue.acquire().await?);
        check_closed_run(w, h.as_ref(), ended).await?;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn closure_reconciles_a_failed_create_without_claiming_another_tasks_row() -> Result<()> {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let w = &tester.jobs;
    w.start(h.clone()).await?;
    w.finish_discovery().await;
    let old = two.example("doc.tester.run.v1", "ready-from-built.json");
    let mut run = plan::repeat(h.as_ref(), "test-a", OLD, &old);
    run["about"] = json!({"issue":12});
    let mut close = two.example("evt.coordinator.decision.v2", "assign.json");
    close["env"]["about"] = task(&run).unwrap();
    close["body"]["action"] = "closed".into();
    let other = "20261218-172241-4b5c6d";
    for id in [OLD, other] {
        run["id"] = id.into();
        two.p.hub.cut(&key(id), 0);
        assert!(w.queue(h.as_ref(), run.clone(), false).await.is_err());
    }
    // Only one id acquired a row, for another task.
    two.row(other, "test-a", &linux(), |r| {
        r["about"]["issue"] = 13.into();
    })
    .await;
    w.handle(h.as_ref(), &message(&close)).await?;
    assert!(h.doc_get(&key(OLD)).await?.is_none());
    assert_ne!(get(h.as_ref(), other).await?.value["gone"], true);
    assert!(w.intake.lock().await.creating.is_empty());
    w.shutdown().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_shared_record_accepts_only_one_write_at_a_revision() {
    let mut two = Two::new();
    let (h, _tester) = two.tester("test-a", linux(), &[]);
    two.row(OLD, "test-a", &linux(), |_| {}).await;
    let cut = crate::cut::Cut::new(h.clone());
    cut.compete(&key(OLD), 0, |r| r["freed"] = true.into());
    publish::mark(cut.as_ref(), OLD, "closed").await.unwrap();
    assert!(cut.competed());
    let saved = get(h.as_ref(), OLD).await.unwrap().value;
    assert_eq!(saved["freed"], true);
    assert_eq!(saved["closed"], true);
}

/// hgl-ai#4642: the closure was skipped, the task was given out again, and then the
/// closure is given to the tester after all.
#[tokio::test(start_paused = true)]
async fn an_old_closure_leaves_the_runs_of_a_task_that_was_given_out_since() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    two.row(OLD, "test-a", &linux(), |r| {
        r["purpose"] = "gate".into();
        r["about"]["issue"] = 12.into();
        r["status"] = "queued".into();
        r.as_object_mut().unwrap().remove("published");
    })
    .await;
    let run = get(h.as_ref(), OLD).await.unwrap().value;
    let t = task(&run).unwrap();
    let mut decision = two.example("evt.coordinator.decision.v2", "assign.json");
    decision["env"]["about"] = t.clone();
    let at = |v: &Value, place| {
        let place = hgl_ai_kit::Place::new("examples", place);
        Message::decode(&serde_json::to_vec(v).unwrap(), place).unwrap()
    };
    // No closure was taken before either of these.
    for place in [3, 8] {
        let handled = tester.handle(&ctx(&h), &at(&decision, place)).await;
        assert_eq!(handled, Handled::Done);
    }
    decision["body"]["action"] = "closed".into();
    decision["body"].as_object_mut().unwrap().remove("note");
    // It is known to be old without a listing of the runs.
    let cut = crate::cut::Cut::new(h.clone());
    cut.exhaust_next_listing(PREFIX);
    for h in [&h, &(cut as Bus)] {
        let handled = tester.handle(&ctx(h), &at(&decision, 5)).await;
        assert_eq!(handled, Handled::Done);
    }
    assert_eq!(get(h.as_ref(), OLD).await.unwrap().value, run);
    assert!(!closing::is_closed(h.as_ref(), &t).await.unwrap());
}

/// hgl-ai#4642: the task is given out again while its closure waits for an old run.
#[tokio::test(start_paused = true)]
async fn a_closure_removes_no_output_of_a_run_that_began_after_it() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    two.row(OLD, "test-a", &linux(), |r| {
        r["about"]["issue"] = 12.into();
        r["status"] = "running".into();
        r["taking"] = true.into();
        r.as_object_mut().unwrap().remove("published");
    })
    .await;
    let run = get(h.as_ref(), OLD).await.unwrap().value;
    let t = task(&run).unwrap();
    let lane = &tester.jobs.lane;
    let old = lane.take(&run).unwrap();
    let mut later = run.clone();
    later["id"] = "20261219-080000-00000a".into();

    let cancel = Cancel::default();
    let called = Arc::new(tokio::sync::Notify::new());
    let wake = called.clone();
    let _hook = cancel.hook(move || wake.notify_one());
    let (ended, done) = tokio::sync::watch::channel(false);
    let active = tester.jobs.active.clone();
    active.lock().unwrap().insert(OLD.into(), (cancel, done));

    let mut close = two.example("evt.coordinator.decision.v2", "assign.json");
    close["env"]["about"] = t.clone();
    close["body"]["action"] = "closed".into();
    close["body"].as_object_mut().unwrap().remove("note");
    let (ctx, close) = (ctx(&h), message(&close));
    let (handled, new) = tokio::join!(tester.handle(&ctx, &close), async {
        called.notified().await;
        closing::open_again(h.as_ref(), &t, 8).await.unwrap();
        let new = lane.take(&later).unwrap();
        ended.send_replace(true);
        new
    });
    assert_eq!(handled, Handled::Done);
    assert!(!old.exists() && new.exists());
    assert!(lane.has_output(field(&later, "id").unwrap()).unwrap());
    assert_eq!(get(h.as_ref(), OLD).await.unwrap().value["gone"], true);
}

/// The output of the run `id` on this host: each of `steps` has a log that says `id`.
async fn output(h: &Bus, tester: &Tester, id: &str, steps: &[&str]) {
    let run = get(h.as_ref(), id).await.unwrap().value;
    let dir = tester.jobs.lane.take(&run).unwrap();
    let mut summary: Summary = serde_json::from_value(run).unwrap();
    let logged = |name: &&str| {
        let mut row = crate::build::StepSummary::new(*name, StepStatus::Pass);
        row.log = Some(format!("{name}.log"));
        std::fs::write(dir.join(format!("{name}.log")), id).unwrap();
        row
    };
    summary.steps = steps.iter().map(logged).collect();
    let silent = crate::build::StepSummary::new("silent", StepStatus::Skipped);
    summary.steps.push(silent);
    crate::store::write_final(&dir, &summary).unwrap();
}

fn log_of(two: &Two, id: &str, step: &str) -> Value {
    let mut log = two.example("req.tester.log.v1", "step.json");
    log["body"] = json!({"id":id,"step":step});
    log
}

fn data(reply: &Reply) -> Option<String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let data = STANDARD.decode(reply.value.as_ref()?["data"].as_str()?);
    Some(String::from_utf8(data.unwrap()).unwrap())
}

/// hgl-ai#4334
#[tokio::test(start_paused = true)]
async fn a_worker_reads_the_logs_of_its_own_task_alone() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let own = "20261218-181500-000001";
    let other = "20261218-181500-000002";
    let artifact = "20261218-181500-000003";
    let reused = "20261218-181500-000004";
    for (id, purpose, issue) in [
        (own, "ready", 12),
        (other, "ready", 13),
        // It is for no task, whatever issue it still carries.
        (artifact, "artifact", 12),
        (reused, "ready", 12),
    ] {
        two.row(id, "test-a", &linux(), |r| {
            r["repo"] = "demo".into();
            r["purpose"] = purpose.into();
            r["about"] = json!({"repo":"demo","issue":issue});
            if id == reused {
                r["reused"] = json!({"from":other,"host":"test-a","how":"pass"});
            }
        })
        .await;
        if id != reused {
            output(&h, &tester, id, &["unit"]).await;
        }
    }
    let worker = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
    let topic = json!({"kind":"topic","name":"talk","repo":"demo","issue":12});
    let by = |id: &str, parts: Option<&Value>| {
        let mut log = log_of(&two, id, "unit");
        if let Some(parts) = parts {
            log["env"].as_object_mut().unwrap().remove("seat");
            log["env"]["seat_parts"] = parts.clone();
        }
        message(&log)
    };
    for (id, text, allowed) in [
        (own, own, true),
        (reused, other, true),
        (other, other, false),
        (artifact, artifact, false),
    ] {
        let reply = tester.request(&ctx(&h), &by(id, Some(&worker))).await;
        assert_eq!(
            data(&reply).as_deref(),
            allowed.then_some(text),
            "{reply:?}"
        );
        if !allowed {
            let why = "no run of your task demo#12: a worker reads the logs of its own task \
                alone, and a reused result under the ID of the run of its own task";
            assert_eq!(reply, Reply::refused(why));
        }
        // The seat of the example is a control seat.
        for parts in [None, Some(&topic)] {
            let reply = tester.request(&ctx(&h), &by(id, parts)).await;
            assert_eq!(data(&reply).as_deref(), Some(text), "{reply:?}");
        }
    }
    let mut operator = two.example("req.tester.log.v1", "v2-nulls.json");
    operator["body"]["id"] = other.into();
    let reply = tester.request(&ctx(&h), &message(&operator)).await;
    assert_eq!(data(&reply).as_deref(), Some(other), "{reply:?}");
}

/// A worker has no `status` to find them, so none is cut off.
#[tokio::test(start_paused = true)]
async fn a_log_of_no_such_step_names_each_step_that_has_one() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    two.row(OLD, "test-a", &linux(), |_| {}).await;
    let names: Vec<_> = (100..400)
        .map(|n| format!("a-suite-of-the-unit-with-a-long-name-{n}"))
        .collect();
    let steps: Vec<_> = names.iter().map(String::as_str).collect();
    output(&h, &tester, OLD, &steps).await;
    let why = format!(
        "no step of that name has a log, these have one: {}",
        names.join(", ")
    );
    assert!(why.len() > 8 << 10);
    for step in ["unit", "silent"] {
        let log = message(&log_of(&two, OLD, step));
        let reply = tester.request(&ctx(&h), &log).await;
        assert_eq!(reply, Reply::refused(why.clone()));
    }
}

#[tokio::test(start_paused = true)]
async fn a_free_slot_beats_lower_load_and_lowest_load_beats_locality() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[("test-b", linux())]);
    let build = json!({"platform":"linux","arch":linux().arch});
    let at = hgl_ai_kit::clock::utc_stamp(h.clock().now());
    bridge_loads(&two, &at, &[("test-a", 800), ("test-b", 60)]).await;
    let choose = || tester.jobs.place(h.as_ref(), &build);
    assert_eq!(choose().await.unwrap().as_deref(), Some("test-a"));
    let peer = two.p.hub.connect("tester.test-b");
    let name = "doc.tester.alive.test-b";
    let expired = hgl_ai_kit::clock::utc_stamp(h.clock().now() - chrono::Duration::seconds(181));
    let old = peer
        .doc_create(name, json!({"at":expired,"every_s":60}))
        .await
        .unwrap();
    assert_eq!(choose().await.unwrap().as_deref(), Some("test-a"));
    // The same age holds where the sign states more beats.
    let more = json!({"at":expired,"every_s":60,"silent_after":4});
    let old = peer.doc_update(name, more, old).await.unwrap();
    assert_eq!(choose().await.unwrap().as_deref(), Some("test-b"));
    peer.doc_update(name, json!({"at":at,"every_s":60}), old)
        .await
        .unwrap();
    assert_eq!(choose().await.unwrap().as_deref(), Some("test-b"));
    peer.doc_create(
        "doc.tester.resources.test-b",
        json!({"in_force":{"figures":{"slots":2}},"used":2}),
    )
    .await
    .unwrap();
    assert_eq!(choose().await.unwrap().as_deref(), Some("test-a"));

    let cut = crate::cut::Cut::new(h.clone());
    cut.exhaust_next_listing(PREFIX);
    assert_eq!(
        tester
            .jobs
            .place(cut.as_ref(), &build)
            .await
            .unwrap()
            .as_deref(),
        Some("test-a")
    );
    assert!(
        records(cut.as_ref()).await.is_err(),
        "live counts must skip the listing"
    );
}

async fn bridge_loads(two: &Two, at: &str, hosts: &[(&str, u32)]) {
    for &(host, load) in hosts {
        let bridge = two.p.hub.connect(&two.p.hub.identity_of("bridge", host));
        bridge
            .doc_create(
                &format!("doc.bridge.load.{host}"),
                json!({"host":host,"at":at,"every_s":60,"now":{"load_1":load}}),
            )
            .await
            .unwrap();
    }
}

async fn peer_sign(h: &dyn Hub) {
    let at = hgl_ai_kit::clock::utc_stamp(h.clock().now());
    h.doc_create("doc.tester.alive.test-b", json!({"at":at,"every_s":60}))
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_stopped_preferred_peer_cannot_own_an_unclaimed_event() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[("test-b", linux())]);
    let (peer, other) = two.tester("test-b", linux(), &[("test-a", linux())]);
    peer_sign(peer.as_ref()).await;
    let held = tester.jobs.enter("held");
    held.acquire(&Cancel::default()).await.unwrap();
    let m = message(&two.example("evt.builder.built.v2", "gate-test-plan.json"));
    let id = next_id(&m, m.body["id"].as_str().unwrap());
    let first = tester.jobs.handle(h.as_ref(), &m);
    tokio::pin!(first);
    if let std::task::Poll::Ready(result) = futures::poll!(&mut first) {
        panic!("did not give the preferred tester a turn: {result:?}");
    }
    assert!(h.doc_get(&key(&id)).await.unwrap().is_none());
    two.p.clock.advance(chrono::Duration::seconds(1));
    first.await.unwrap();
    let run = get(h.as_ref(), &id).await.unwrap();
    assert_eq!(run.value["host"], "test-a");
    other.jobs.handle(peer.as_ref(), &m).await.unwrap();
    assert_eq!(get(h.as_ref(), &id).await.unwrap().revision, run.revision);
}

#[tokio::test(start_paused = true)]
async fn the_free_peer_claims_the_night_and_keeps_it_on_replay() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[("test-b", linux())]);
    let (peer, other) = two.tester("test-b", linux(), &[("test-a", linux())]);
    peer_sign(peer.as_ref()).await;
    let held = tester.jobs.enter("held");
    held.acquire(&Cancel::default()).await.unwrap();
    let mut tick = two.example("evt.scheduler.tick.v1", "slot.json");
    tick["body"]["schedule"] = "nightly".into();
    let m = message(&tick);
    let build = two.example("doc.builder.build.v2", "artifact-files.json");
    let artifact = format!("{}{}", lane::BUILDS, build["id"].as_str().unwrap());
    two.p
        .connect("builder")
        .doc_create(&artifact, build)
        .await
        .unwrap();
    let name = format!("doc.tester.nightly.{}.{}", m.env.id, linux());
    let full = crate::cut::Cut::new(h.clone());
    full.exhaust_next_listing(lane::BUILDS);
    let first = tester.jobs.plan_night(full.as_ref(), &m);
    tokio::pin!(first);
    assert!(futures::poll!(&mut first).is_pending());
    let scan = two.p.hub.gate(&format!("newest:{}", lane::BUILDS));
    let preferred = other.jobs.plan_night(peer.as_ref(), &m);
    tokio::pin!(preferred);
    assert!(futures::poll!(&mut preferred).is_pending());
    scan.reached().await;
    two.p.clock.advance(chrono::Duration::seconds(3));
    first.await.unwrap();
    // The peer has no usage row. Placement needs run history, but only the
    // claimant may read build history to select the night's artifacts.
    assert!(tester.jobs.history.initialized());
    assert_eq!(full.holds.load(Ordering::SeqCst), 1);
    assert!(!tester.jobs.builds.initialized());
    assert!(full.doc_keys(lane::BUILDS).await.is_err());
    scan.open();
    preferred.await.unwrap();
    let plan = h.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(plan.value["host"], "test-b");
    assert_eq!(plan.value["runs"][0]["host"], "test-b");
    drop(held);
    tester.jobs.plan_night(h.as_ref(), &m).await.unwrap();
    assert_eq!(
        h.doc_get(&name).await.unwrap().unwrap().revision,
        plan.revision
    );
}

#[tokio::test(start_paused = true)]
async fn a_silent_leader_leaves_the_free_peer_next_in_line() {
    let mut two = Two::new();
    let (a, full) = two.tester(
        "test-a",
        linux(),
        &[("test-b", linux()), ("test-c", linux())],
    );
    let (c, free) = two.tester(
        "test-c",
        linux(),
        &[("test-b", linux()), ("test-a", linux())],
    );
    let b = two.p.hub.connect("tester.test-b");
    peer_sign(&b).await;
    let at = utc_stamp(a.clock().now());
    c.doc_create("doc.tester.alive.test-c", json!({"at":at,"every_s":60}))
        .await
        .unwrap();
    let held = full.jobs.enter("held");
    held.acquire(&Cancel::default()).await.unwrap();
    a.doc_create("doc.tester.alive.test-a", json!({"at":at,"every_s":60}))
        .await
        .unwrap();
    a.doc_create(
        "doc.tester.resources.test-a",
        json!({"in_force":{"figures":{"slots":1}},"used":1}),
    )
    .await
    .unwrap();
    // Even the lower load of the full survivor cannot give it the first fallback.
    bridge_loads(&two, &at, &[("test-b", 1), ("test-c", 3), ("test-a", 2)]).await;
    let m = message(&two.example("evt.builder.built.v2", "gate-test-plan.json"));
    let id = next_id(&m, m.body["id"].as_str().unwrap());
    let first = full.jobs.handle(a.as_ref(), &m);
    let second = free.jobs.handle(c.as_ref(), &m);
    tokio::pin!(first, second);
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut second).is_pending());
    two.p.clock.advance(chrono::Duration::seconds(1));
    // Poll the full tester first so delivery order cannot mask a tied fallback.
    assert!(futures::poll!(&mut first).is_pending());
    second.await.unwrap();
    first.await.unwrap();
    assert_eq!(get(a.as_ref(), &id).await.unwrap().value["host"], "test-c");
}

#[tokio::test(start_paused = true)]
async fn startup_resumes_a_nightly_claim_interrupted_before_selection() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let mut tick = two.example("evt.scheduler.tick.v1", "slot.json");
    tick["body"]["schedule"] = "nightly".into();
    let m = message(&tick);
    let name = format!("doc.tester.nightly.{}.{}", m.env.id, linux());
    let cut = crate::cut::Cut::new(h.clone());
    two.p.hub.cut(&format!("newest:{}", lane::BUILDS), 0);
    assert!(tester.jobs.plan_night(cut.as_ref(), &m).await.is_err());
    let claim = h.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(claim.value["state"], "selecting");

    let (_, restart) = two.tester("test-a", linux(), &[]);
    restart.jobs.start(h.clone()).await.unwrap();
    restart.jobs.finish_discovery().await;
    restart.jobs.drained().await;
    let saved = h.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(saved.value["host"], "test-a");
    assert_eq!(saved.value["tick"], claim.value["tick"]);
    assert_eq!(saved.value["state"], "queued");
    assert_eq!(saved.value["runs"], json!([]));
    restart.jobs.shutdown().await;
}

fn interrupted(two: &Two, h: &Bus) -> Value {
    let old = two.example("doc.tester.run.v1", "ready-from-built.json");
    let mut r = plan::repeat(h.as_ref(), "test-b", OLD, &old);
    r["retry_of"] = old["id"].clone();
    r["retry_request"] = "retry-1".into();
    r["automatic_retry"] = true.into();
    r["status"] = "running".into();
    r["starting"] = true.into();
    r["sent_start"] = true.into();
    r["taking"] = true.into();
    r["fetching"] = json!({"file":1,"files":2});
    r["steps"] = json!([{"name":"unit","status":"running"}]);
    r
}

#[tokio::test(start_paused = true)]
async fn a_new_beat_resets_grace_and_only_a_configured_compatible_peer_can_take_over() {
    let mut two = Two::new();
    let peers = [("test-b", linux())];
    let (a, tester) = two.tester("test-a", linux(), &peers);
    let (c, other) = two.tester("test-c", mac(), &peers);
    let (d, unknown) = two.tester("test-d", linux(), &[]);
    let name = key(OLD);
    let mut r = interrupted(&two, &a);
    r["status"] = "queued".into();
    let rev = a.doc_create(&name, r).await.unwrap();
    peer_sign(a.as_ref()).await;
    let sign = "doc.tester.alive.test-b";
    let beat = a.doc_get(sign).await.unwrap().unwrap();
    let advance = |s| two.p.clock.advance(chrono::Duration::seconds(s));
    advance(479);
    tester.jobs.rescue_one(a.as_ref(), &name).await.unwrap();
    assert_eq!(get(a.as_ref(), OLD).await.unwrap().revision, rev);
    // Reuse the old local timestamp. The hub dates this beat anew.
    a.doc_update(sign, beat.value, beat.revision).await.unwrap();
    advance(479);
    tester.jobs.rescue_one(a.as_ref(), &name).await.unwrap();
    advance(1);
    other.jobs.rescue_one(c.as_ref(), &name).await.unwrap();
    unknown.jobs.rescue_one(d.as_ref(), &name).await.unwrap();
    assert_eq!(get(a.as_ref(), OLD).await.unwrap().revision, rev);
    tester.jobs.rescue_one(a.as_ref(), &name).await.unwrap();
    assert_eq!(get(a.as_ref(), OLD).await.unwrap().value["host"], "test-a");
}

/// hgl-ai#5230: grace starts after the beats that the sign states.
#[tokio::test(start_paused = true)]
async fn a_peer_that_states_more_beats_is_taken_over_only_after_them_and_grace() {
    let mut two = Two::new();
    let (a, tester) = two.tester("test-a", linux(), &[("test-b", linux())]);
    let name = key(OLD);
    let mut r = interrupted(&two, &a);
    r["status"] = "queued".into();
    let rev = a.doc_create(&name, r).await.unwrap();
    peer_sign(a.as_ref()).await;
    let sign = "doc.tester.alive.test-b";
    let mut beat = a.doc_get(sign).await.unwrap().unwrap();
    beat.value["silent_after"] = 5.into();
    a.doc_update(sign, beat.value, beat.revision).await.unwrap();
    let advance = |s| two.p.clock.advance(chrono::Duration::seconds(s));
    advance(599);
    tester.jobs.rescue_one(a.as_ref(), &name).await.unwrap();
    assert_eq!(get(a.as_ref(), OLD).await.unwrap().revision, rev);
    advance(1);
    tester.jobs.rescue_one(a.as_ref(), &name).await.unwrap();
    assert_eq!(get(a.as_ref(), OLD).await.unwrap().value["host"], "test-a");
}

#[tokio::test(start_paused = true)]
async fn one_rescuer_wins_and_a_late_result_cannot_follow_the_run_back_home() {
    let mut two = Two::new();
    let peers = [("test-b", linux())];
    let (a, first) = two.tester("test-a", linux(), &peers);
    let (c, second) = two.tester("test-c", linux(), &peers);
    let (b, former) = two.tester("test-b", linux(), &[("test-c", linux())]);
    let name = key(OLD);
    let mut r = interrupted(&two, &b);
    r["about"] = json!({"repo":"hgl-ai","issue":12});
    let mut pass: Summary = serde_json::from_value(r.clone()).unwrap();
    pass.status = BuildStatus::Pass;
    let old_dir = former.jobs.lane.take(&r).unwrap();
    crate::store::write_final(&old_dir, &pass).unwrap();
    let rev = b.doc_create(&name, r.clone()).await.unwrap();
    two.p.clock.advance(chrono::Duration::seconds(300));
    let write = two.p.hub.gate(&format!("put:{name}"));
    let (lost, ()) = tokio::join!(first.jobs.rescue_one(a.as_ref(), &name), async {
        write.reached().await;
        assert!(!first.jobs.intake.lock().await.creating.is_empty());
        second.jobs.rescue_one(c.as_ref(), &name).await.unwrap();
        write.open();
    });
    lost.unwrap();
    assert!(first.jobs.intake.lock().await.creating.is_empty());
    let won = get(b.as_ref(), OLD).await.unwrap();
    assert_eq!(won.value["host"], "test-c");
    assert_eq!(won.value["claims"][0]["revision"], json!(rev));
    assert_eq!(won.value["claims"][0]["state"], "running");
    assert_eq!(won.value["status"], "queued");
    assert_eq!(won.value["steps"], json!([]));
    assert!(won.value["taking"].is_null());
    assert!(won.value["fetching"].is_null());
    for k in [
        "id",
        "asked",
        "retry_of",
        "retry_request",
        "automatic_retry",
        "sent_start",
    ] {
        assert_eq!(won.value[k], r[k]);
    }
    let late = Ok(pass);
    former.jobs.finish(b.as_ref(), OLD, &late).await.unwrap();
    assert_eq!(get(b.as_ref(), OLD).await.unwrap().revision, won.revision);
    two.p.clock.advance(chrono::Duration::seconds(300));
    former.jobs.rescue_one(b.as_ref(), &name).await.unwrap();
    let back = get(b.as_ref(), OLD).await.unwrap();
    assert_eq!(rescue::claim(&back.value), ("test-b", 2));
    former.jobs.finish(b.as_ref(), OLD, &late).await.unwrap();
    assert_eq!(get(b.as_ref(), OLD).await.unwrap().revision, back.revision);
    assert!(two.p.hub.stored().is_empty());
    let mut running = back.value;
    running["status"] = "running".into();
    running["taking"] = true.into();
    assert!(former.jobs.lane.saved_result(&running).unwrap().is_none());
    assert_ne!(former.jobs.lane.take(&running).unwrap(), old_dir);
}

#[tokio::test(start_paused = true)]
async fn a_restart_after_transfer_observes_the_lander_stop_before_running() {
    let mut two = Two::new();
    let peers = [("test-b", linux())];
    let (h, first) = two.tester("test-a", linux(), &peers);
    let name = key(OLD);
    let r = interrupted(&two, &h);
    let build = field(&r, "build").unwrap().to_owned();
    h.doc_create(&name, r).await.unwrap();
    two.p.clock.advance(chrono::Duration::seconds(300));
    first.jobs.rescue_one(h.as_ref(), &name).await.unwrap();
    let reason = "ended: the gate failed on linux-x86_64";
    two.p
        .connect("lander")
        .doc_create(
            &format!("doc.lander.cancel.{build}"),
            json!({"id":build,"reason":reason}),
        )
        .await
        .unwrap();
    let (_, restart) = two.tester("test-a", linux(), &peers);
    let activate = restart.jobs.prepare(h.clone()).await.unwrap();
    assert!(restart.jobs.at_work().is_empty());
    assert!(restart.jobs.rescue.lock().unwrap().is_none());
    let before = get(h.as_ref(), OLD).await.unwrap().value;
    assert_eq!(before["status"], "queued");
    activate();
    assert!(restart.jobs.rescue.lock().unwrap().is_some());
    restart.jobs.drained().await;
    let done = get(h.as_ref(), OLD).await.unwrap().value;
    assert_eq!(done["host"], "test-a");
    assert_eq!(done["status"], "not-run");
    assert_eq!(done["reason"], reason);
    assert!(done["taking"].is_null());
    restart.jobs.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_wake_without_another_tick_resumes_the_saved_nightly_selection() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[("test-b", linux())]);
    let name = format!("doc.tester.nightly.tick.{}", linux());
    let plan = json!({"host":"test-b","tick":{},"state":"choosing","runs":[]});
    let seen = two.p.hub.gate("get:doc.tester.alive.test-b");
    tester.jobs.start(h.clone()).await.unwrap();
    tester.jobs.finish_discovery().await;
    h.doc_create(&name, plan).await.unwrap();
    seen.reached().await;
    let queued = two.p.hub.gate(&format!("wrote:{name}"));
    two.p.clock.advance(chrono::Duration::seconds(300));
    seen.open();
    queued.reached().await;
    let taken = h.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(taken.value["host"], "test-a");
    assert_eq!(taken.value["state"], "choosing");
    let finished = two.p.hub.gate(&format!("wrote:{name}"));
    queued.open();
    finished.reached().await;
    finished.open();
    tester.jobs.drained().await;
    let saved = h.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(saved.value["state"], "queued");
    assert_eq!(saved.value["claims"][0]["host"], "test-b");
    tester.jobs.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_returning_run_only_serves_logs_from_its_new_attempt() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    two.row(OLD, "test-a", &linux(), |_| {}).await;
    output(&h, &tester, OLD, &["old"]).await;
    let mut back = get(h.as_ref(), OLD).await.unwrap();
    back.value["claims"] = json!([{"host":"test-a"},{"host":"test-b"}]);
    let write = h.doc_update(&back.name, back.value, back.revision);
    write.await.unwrap();
    let old = message(&log_of(&two, OLD, "old"));
    assert!(data(&tester.request(&ctx(&h), &old).await).is_none());
    output(&h, &tester, OLD, &["new"]).await;
    let new = message(&log_of(&two, OLD, "new"));
    let reply = tester.request(&ctx(&h), &new).await;
    assert_eq!(data(&reply).as_deref(), Some(OLD));
}

#[tokio::test(start_paused = true)]
async fn a_watch_that_first_sees_the_final_row_stops_the_displaced_job() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    two.row(OLD, "test-b", &linux(), |r| {
        r["claims"] = json!([{"host":"test-a"}]);
    })
    .await;
    let cancel = Cancel::default();
    let (_ended, done) = tokio::sync::watch::channel(false);
    let active = &tester.jobs.active;
    let job = (cancel.clone(), done);
    active.lock().unwrap().insert(OLD.into(), job);
    tokio::select! {
        _ = tester.jobs.watch_claims(&h) => panic!("watch ended"),
        _ = cancelled(&cancel) => {}
    }
    assert!(cancel.is_cancelled());
}

impl Two {
    async fn former_output(
        &self,
        h: &Bus,
        worker: &Worker,
        flag: &str,
    ) -> (Doc, Value, std::path::PathBuf) {
        self.row(OLD, "test-b", &linux(), |r| {
            r["about"]["issue"] = 12.into();
            r["claims"] = json!([{"host":"test-a"}]);
            r[flag] = true.into();
        })
        .await;
        let saved = get(h.as_ref(), OLD).await.unwrap();
        let mut local = saved.value.clone();
        local.as_object_mut().unwrap().remove("claims");
        local["host"] = "test-a".into();
        let dir = worker.lane.take(&local).unwrap();
        (saved, local, dir)
    }
}

async fn wait_cleanup(worker: &Worker) {
    let changed = {
        let jobs = worker.cleanups.lock().unwrap();
        jobs.get(OLD).map(|job| job.changed.clone())
    };
    if let Some(changed) = changed {
        changed.closed().await;
    }
}

#[tokio::test(start_paused = true)]
async fn closure_and_restart_remove_former_output_without_touching_the_new_verdict() {
    for restart in [false, true] {
        let mut two = Two::new();
        let (h, tester) = two.tester("test-a", linux(), &[]);
        let (saved, _, dir) = two.former_output(&h, &tester.jobs, "gone").await;
        let lane = &tester.jobs.lane;
        if restart {
            tester.jobs.start(h.clone()).await.unwrap();
            wait_cleanup(&tester.jobs).await;
            tester.jobs.shutdown().await;
        } else {
            let mut close = two.example("evt.coordinator.decision.v2", "assign.json");
            close["env"]["about"] = task(&saved.value).unwrap();
            close["body"]["action"] = "closed".into();
            close["body"].as_object_mut().unwrap().remove("note");
            let close = message(&close);
            tester.jobs.handle(h.as_ref(), &close).await.unwrap();
        }
        assert!(!dir.exists());
        assert!(!lane.cfg.root.join("index").join(OLD).exists());
        assert_eq!(get(h.as_ref(), OLD).await.unwrap().revision, saved.revision);
    }
}

/// hgl-ai#6353: a nightly run moved from `test-a` to `test-b` after it wrote output.
#[tokio::test(start_paused = true)]
async fn moved_nightly_output_ages_out_once_the_pass_is_published_and_the_job_drained() {
    let failed = "20261218-172241-4b5c6d";
    let unsent = "20261218-172242-4b5c6d";
    for restart in [false, true] {
        let mut two = Two::new();
        let (h, tester) = two.tester("test-a", linux(), &[]);
        let worker = &tester.jobs;
        let root = &worker.lane.cfg.root;
        let mut dirs = Vec::new();
        for (id, status, published) in [
            (OLD, "pass", true),
            (failed, "fail", true),
            (unsent, "pass", false),
        ] {
            two.row(id, "test-b", &linux(), |r| {
                r["purpose"] = "nightly".into();
                r["claims"] = json!([{"host":"test-a"}]);
                r["status"] = status.into();
                r["published"] = published.into();
            })
            .await;
            let mut local = get(h.as_ref(), id).await.unwrap().value;
            assert!(task(&local).is_none());
            local.as_object_mut().unwrap().remove("claims");
            local["host"] = "test-a".into();
            dirs.push(worker.lane.take(&local).unwrap());
        }
        let saved = get(h.as_ref(), OLD).await.unwrap();
        let marked = |dir: &std::path::Path| dir.join("published").is_file();

        if restart {
            worker.start(h.clone()).await.unwrap();
            wait_cleanup(worker).await;
            worker.shutdown().await;
        } else {
            let cancel = Cancel::default();
            let (ended, done) = tokio::sync::watch::channel(false);
            let job = (cancel.clone(), done);
            worker.active.lock().unwrap().insert(OLD.into(), job);
            tokio::select! {
                _ = worker.watch_claims(&h) => panic!("watch ended"),
                _ = cancelled(&cancel) => {}
            }
            assert!(!marked(&dirs[0]), "the job still drains");
            worker.active.lock().unwrap().remove(OLD);
            ended.send_replace(true);
            wait_cleanup(worker).await;
            for id in [failed, unsent] {
                worker.clean_with_retry(h.as_ref(), id).await;
            }
        }
        assert!(marked(&dirs[0]));
        assert!(!marked(&dirs[1]) && !marked(&dirs[2]));

        for n in 0..100 {
            let dir = root.join("logs").join(format!("20261219-090000-{n:06x}"));
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("published"), b"").unwrap();
        }
        // The next pass on this host prunes.
        let newest = "20261219-090001-000000";
        std::fs::create_dir(root.join("logs").join(newest)).unwrap();
        lane::age_out(root, newest).unwrap();
        assert!(!dirs[0].exists());
        assert!(!root.join("index").join(OLD).exists());
        for (dir, id) in dirs[1..].iter().zip([failed, unsent]) {
            assert!(dir.exists() && root.join("index").join(id).is_file());
        }
        assert_eq!(get(h.as_ref(), OLD).await.unwrap().revision, saved.revision);
    }
}

#[tokio::test(start_paused = true)]
async fn reconnect_rescues_another_run_while_a_closed_attempt_drains() {
    for flag in ["closed", "gone"] {
        let mut two = Two::new();
        let (h, tester) = two.tester("test-a", linux(), &[("test-b", linux())]);
        let worker = &tester.jobs;
        let (saved, mut local, old) = two.former_output(&h, worker, flag).await;
        let t = task(&saved.value).unwrap();
        let cancel = Cancel::default();
        let (ended, done) = tokio::sync::watch::channel(false);
        let job = (cancel.clone(), done);
        worker.active.lock().unwrap().insert(OLD.into(), job);

        tester.jobs.close_task(h.as_ref(), &t, 5).await.unwrap();
        closing::open_again(h.as_ref(), &t, 8).await.unwrap();
        let later = "20261219-090000-00000b";
        local["id"] = later.into();
        let new = worker.lane.take(&local).unwrap();

        // Keep the old job draining until a different claim has transferred.
        let next = "20261219-090000-00000c";
        let drain = async {
            cancelled(&cancel).await;
            two.row(next, "test-b", &linux(), |r| r["status"] = "queued".into())
                .await;
            let taken = two.p.hub.gate(&format!("wrote:{}", key(next)));
            two.p.clock.advance(chrono::Duration::seconds(300));
            taken.reached().await;
            let moved = get(h.as_ref(), next).await.unwrap();
            assert_eq!(moved.value["host"], "test-a");
            assert!(old.exists());
            taken.open();
            ended.send_replace(true);
        };
        tokio::select! {
            _ = worker.watch_claims(&h) => panic!("watch ended"),
            _ = drain => {}
        }
        wait_cleanup(worker).await;
        assert!(!old.exists() && new.exists());
        assert!(!worker.lane.cfg.root.join("index").join(OLD).exists());
        assert!(worker.lane.has_output(later).unwrap());
        assert_eq!(get(h.as_ref(), OLD).await.unwrap().revision, saved.revision);
    }
}

#[tokio::test(start_paused = true)]
async fn old_progress_cannot_flush_or_deduplicate_progress_after_transfer() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-b", linux(), &[]);
    let old = interrupted(&two, &h);
    let mut new = old.clone();
    new["host"] = "test-a".into();
    new["claims"] = json!([{"host":"test-b"}]);
    h.doc_create(&key(OLD), new.clone()).await.unwrap();
    let (fetch, updates) = tokio::sync::watch::channel(Value::Null);
    fetch.send_replace(json!({"file":2,"files":2}));
    progress::fetching(h.as_ref(), OLD, rescue::claim(&old), updates).await;
    assert_eq!(get(h.as_ref(), OLD).await.unwrap().value, new);
    let change = progress::Change {
        passed: 0,
        failed: 0,
        left: 1,
        suite: None,
    };
    let first = publish::progress(&old, 0, &change);
    let second = publish::progress(&new, 0, &change);
    assert_ne!(first.id, second.id);
    let (send, queued) = tokio::sync::watch::channel(progress::Changes::default());
    progress::enqueue(&send, change, true);
    drop(send);
    let (_over, stop) = tokio::sync::watch::channel(true);
    progress::tell(h, old, queued, stop, tester.jobs.lane.clone()).await;
    assert!(two.p.hub.stored().is_empty());
}

#[tokio::test(start_paused = true)]
async fn pending_children_keep_the_owner_at_creation_across_two_transfers() {
    let mut two = Two::new();
    let (a, old) = two.tester("test-a", linux(), &[]);
    let (b, middle) = two.tester("test-b", linux(), &[("test-a", linux())]);
    let (c, new) = two.tester("test-c", linux(), &[("test-b", linux())]);
    let name = format!("doc.tester.nightly.tick.{}", linux());
    let tick = message(&two.example("evt.scheduler.tick.v1", "slot.json"));
    let build = two.example("doc.builder.build.v2", "artifact-files.json");
    let child = |id| plan::event(a.as_ref(), "test-a", id, &tick, &build).unwrap();
    let next = "20261219-090000-00000b";
    let last = "20261219-090000-00000c";
    let runs = [child(next), child(OLD), child(last)];
    let plan = json!({"host":"test-a","state":"queuing","runs":runs});
    a.doc_create(&name, plan).await.unwrap();
    // A pending create from the first owner will need the archived revision.
    let run = child(OLD);
    let first = old.jobs.queue_for(a.as_ref(), run, false, Some(&name));
    first.await.unwrap();
    two.p.clock.advance(chrono::Duration::seconds(300));
    let create = two.p.hub.gate(&format!("create:{}", key(next)));
    let cancel = Cancel::default();
    let assigning = two.p.hub.gate(&format!("get:{}", key(next)));
    let transfer = async {
        create.reached().await;
        middle.jobs.rescue_one(b.as_ref(), &name).await.unwrap();
        create.open();
        assigning.reached().await;
    };
    // Drop A after its stale create succeeds but before it can assign the child.
    tokio::select! {
        result = old.jobs.finish_night(a.as_ref(), &name, &cancel) => panic!("{result:?}"),
        _ = transfer => {}
    }
    assigning.open();
    two.p.clock.advance(chrono::Duration::seconds(300));
    new.jobs.rescue_one(c.as_ref(), &name).await.unwrap();
    let resumed = new.jobs.finish_night(c.as_ref(), &name, &cancel);
    resumed.await.unwrap();
    let earlier = get(a.as_ref(), OLD).await.unwrap();
    let later = get(a.as_ref(), next).await.unwrap();
    let newest = get(c.as_ref(), last).await.unwrap();
    assert_eq!(earlier.value["host"], "test-a");
    assert!(earlier.value["night_pending"].is_null());
    assert_eq!(newest.value["host"], "test-c");
    assert_eq!(later.value["host"], "test-b");
    assert!(later.value["night_pending"].is_null());
    let done = a.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(done.value["state"], "queued");
}

#[tokio::test(start_paused = true)]
async fn a_full_nightly_plan_can_move_twice_without_losing_selection_or_history() {
    use hgl_ai_kit::hub::nats::MAX_DOC_BYTES;
    let mut two = Two::new();
    let (a, first) = two.tester("test-a", linux(), &[("test-b", linux())]);
    let (b, second) = two.tester("test-b", linux(), &[("test-a", linux())]);
    let name = format!("doc.tester.nightly.tick.{}", linux());
    let mut plan = json!({"host":"test-a","state":"choosing","runs":[{"data":""}]});
    let space = MAX_DOC_BYTES - serde_json::to_vec(&plan).unwrap().len();
    plan["runs"][0]["data"] = "x".repeat(space).into();
    a.doc_create(&name, plan.clone()).await.unwrap();
    for (h, tester) in [(&b, &second), (&a, &first)] {
        two.p.clock.advance(chrono::Duration::seconds(300));
        tester.jobs.rescue_one(h.as_ref(), &name).await.unwrap();
        let saved = h.doc_get(&name).await.unwrap().unwrap().value;
        assert!(tester.jobs.owns(&saved));
        assert!(serde_json::to_vec(&saved).unwrap().len() <= MAX_DOC_BYTES);
        let link = field(&saved, "runs").unwrap();
        let frozen = h.doc_get(link).await.unwrap().unwrap();
        assert_eq!(frozen.value, plan["runs"]);
    }
    let saved = a.doc_get(&name).await.unwrap().unwrap().value;
    let latest = &saved["claims"][0];
    assert_eq!(latest["host"], "test-b");
    let link = field(latest, "previous").unwrap();
    let history = a.doc_get(link).await.unwrap().unwrap();
    assert_eq!(history.value[0]["host"], "test-a");
}

mod programs;

#[tokio::test(start_paused = true)]
async fn ready_retry_runs_only_the_missing_step_and_proves_the_whole_plan() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-b", linux(), &[]);
    two.row(OLD, "test-b", &linux(), |r| {
        r["status"] = "not-run".into();
        r["steps"][0]["flaky"] = true.into();
        r["steps"][2] = json!({"name":"integration","status":"not-run"});
    })
    .await;
    let mut again = two.example("req.tester.again.v1", "coordinator.json");
    again["body"]["id"] = OLD.into();
    let reply = tester.request(&ctx(&h), &message(&again)).await;
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    let id = field(reply.value.as_ref().unwrap(), "id").unwrap();
    let r = get(h.as_ref(), id).await.unwrap().value;
    assert_eq!(r["retry_steps"], json!(["integration"]));
    assert!(plan::resume::load(h.as_ref(), &r, 8).await.is_err());
    for key in ["head", "platform", "arch", "build", "unit", "asked"] {
        let mut changed = r.clone();
        changed[key] = "different".into();
        assert!(
            plan::resume::load(h.as_ref(), &changed, 7).await.is_err(),
            "{key}"
        );
    }
    let prior = plan::resume::load(h.as_ref(), &r, 7)
        .await
        .unwrap()
        .unwrap();
    let mut result = crate::driver::scripted::ready_retry(prior, false);
    result.recipe_rev = Some(7);
    tester
        .jobs
        .finish(h.as_ref(), id, &Ok(result))
        .await
        .unwrap();
    let events: Vec<_> = two
        .p
        .hub
        .stored()
        .iter()
        .filter_map(|s| s.decode().ok())
        .collect();
    let verdict = events
        .iter()
        .find(|e| e.env.kind == "evt.tester.verdict")
        .unwrap();
    assert_eq!(verdict.body["id"], id);
    assert_eq!(verdict.body["retry_of"], OLD);
    assert_eq!(verdict.body["word"], "pass");
    assert_eq!(verdict.body["purpose"], "ready");
    assert_eq!(verdict.body["tests"]["passed"], 497);
    assert!(verdict.body["steps"][0]["tests"].is_null());
    assert_eq!(verdict.body["steps"][2]["tests"]["passed"], 1);
    assert_eq!(verdict.body["steps"][0]["carried_from"], OLD);
    assert_eq!(verdict.body["steps"][0]["flaky"], true);
    assert!(verdict.body["steps"][2]["carried_from"].is_null());
    assert_eq!(verdict.body["steps"].as_array().unwrap().len(), 3);
    assert!(
        verdict.body["steps"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["status"] == "pass")
    );
    let note = events.iter().find(|e| e.env.kind == "note.test").unwrap();
    assert_eq!(note.body["status"], "pass");
    assert_eq!(
        note.env.about.as_ref().unwrap().ask.as_deref(),
        r["asked"]["event"]["ask"].as_str()
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_step_prevents_automatic_retry_even_if_the_run_says_not_run() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-b", linux(), &[]);
    two.row(OLD, "test-b", &linux(), |r| {
        r["status"] = "not-run".into();
        r["steps"][1]["status"] = "fail".into();
        r["steps"][2] = json!({"name":"integration","status":"not-run"});
    })
    .await;
    let mut again = two.example("req.tester.again.v1", "coordinator.json");
    again["body"]["id"] = OLD.into();
    let reply = tester.request(&ctx(&h), &message(&again)).await;
    assert_eq!(reply, Reply::refused("a test step failed"));
    assert_eq!(records(h.as_ref()).await.unwrap().len(), 1);
}

async fn retry_partial(two: &Two, h: &Bus, tester: &Tester) -> (Value, Reply) {
    two.row(OLD, "test-b", &linux(), |r| {
        r["status"] = "not-run".into();
        r["steps"][2] = json!({"name":"integration","status":"not-run"});
    })
    .await;
    let mut again = two.example("req.tester.again.v1", "coordinator.json");
    again["body"]["id"] = OLD.into();
    let first = tester.request(&ctx(h), &message(&again)).await;
    assert_eq!(first.state, State::Accepted, "{first:?}");
    (again, first)
}

#[tokio::test(start_paused = true)]
async fn setup_failures_keep_the_original_proof_and_the_direct_retry_link() {
    for scratch in [false, true] {
        let mut two = Two::new();
        let (h, tester) = two.tester("test-b", linux(), &[]);
        let (mut again, first) = retry_partial(&two, &h, &tester).await;
        let middle = field(first.value.as_ref().unwrap(), "id").unwrap();
        let attempt = if scratch {
            let r = get(h.as_ref(), middle).await.unwrap().value;
            let prior = plan::resume::load(h.as_ref(), &r, 7)
                .await
                .unwrap()
                .unwrap();
            let mut s = crate::driver::scripted::ready_retry(prior, true);
            assert!(s.reason.as_deref().unwrap().starts_with("step scratch:"));
            assert!(s.total_steps.is_none());
            s.recipe_rev = Some(7);
            Ok(s)
        } else {
            Err(anyhow::anyhow!("fetch failed"))
        };
        tester
            .jobs
            .finish(h.as_ref(), middle, &attempt)
            .await
            .unwrap();
        again["env"]["id"] = "again-after-fetch".into();
        again["body"]["id"] = middle.into();
        let second = tester.request(&ctx(&h), &message(&again)).await;
        let last = field(second.value.as_ref().unwrap(), "id").unwrap();
        let r = get(h.as_ref(), last).await.unwrap().value;
        assert_eq!(r["retry_of"], middle);
        assert_eq!(r["retry_steps"], json!(["integration"]));
        let resume = plan::resume::load(h.as_ref(), &r, 7)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resume.rows["unit"].carried_from.as_deref(), Some(OLD));
        assert!(plan::resume::load(h.as_ref(), &r, 8).await.is_err());
        amend(h.as_ref(), middle, |doc| {
            doc["head"] = "changed".into();
            Ok(true)
        })
        .await
        .unwrap();
        assert!(plan::resume::load(h.as_ref(), &r, 7).await.is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn oversized_failed_retry_cannot_be_skipped_as_a_fetch_failure() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-b", linux(), &[]);
    let (mut again, first) = retry_partial(&two, &h, &tester).await;
    let middle = field(first.value.as_ref().unwrap(), "id").unwrap();
    let compact = amend(h.as_ref(), middle, |r| {
        r["status"] = "fail".into();
        r["steps"] = json!([{"name":"integration","status":"fail","resources":[{"name":"x".repeat(RUN_LIMIT)}]}]);
        // A failing command need not have reported any test cases.
        r["tests"] = json!({"passed":0,"failed":0,"skipped":0});
        fit_result(r)?;
        Ok(true)
    }).await.unwrap().value;
    assert_eq!(compact["status"], "not-run");
    assert_eq!(compact["steps"], json!([]));
    assert_eq!(compact["compacted_failure"], true);
    assert!(!plan::resume::unscheduled(&compact));
    let mut legacy = compact.clone();
    legacy.as_object_mut().unwrap().remove("compacted_failure");
    legacy["tests"]["failed"] = 1.into();
    assert!(plan::resume::failed(&legacy));
    assert!(!plan::resume::unscheduled(&legacy));

    again["env"]["id"] = "again-after-failure".into();
    again["body"]["id"] = middle.into();
    let reply = tester.request(&ctx(&h), &message(&again)).await;
    assert_eq!(reply, Reply::refused("a test step failed"));
    assert_eq!(records(h.as_ref()).await.unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn startup_resumes_the_same_history_after_a_lost_batch() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let cut = crate::cut::Cut::new(h);
    let point = format!("newest:{PREFIX}");
    let gate = two.p.hub.gate(&point);
    two.p.hub.cut(&point, 0);
    let start = tester.jobs.prepare(cut.clone());
    tokio::pin!(start);
    tokio::select! {
        _ = gate.reached() => {}
        _ = &mut start => panic!("startup skipped history"),
    }
    gate.open();
    assert!(futures::poll!(&mut start).is_pending());
    two.p.clock.advance(chrono::Duration::seconds(1));
    drop(start.await.unwrap());
    assert_eq!(cut.holds.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_lost_queue_read_rechecks_the_owner_before_launch() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[("test-b", linux())]);
    two.row(OLD, "test-a", &linux(), |r| r["status"] = "queued".into())
        .await;
    let cut = crate::cut::Cut::new(h.clone());
    cut.fail_next_read(&key(OLD));
    let cancel = Cancel::default();
    let begun = AtomicBool::new(false);
    let mut held = None;
    let job = tester
        .jobs
        .run_job(cut.clone(), OLD, &cancel, &begun, &mut held);
    tokio::pin!(job);
    assert!(futures::poll!(&mut job).is_pending());
    amend(h.as_ref(), OLD, |r| {
        r["host"] = "test-b".into();
        Ok(true)
    })
    .await
    .unwrap();
    two.p.clock.advance(chrono::Duration::seconds(1));
    job.await.unwrap();
    assert_eq!(cut.reads.load(Ordering::SeqCst), 2);
    assert!(!begun.load(Ordering::SeqCst));
}

async fn nightly_output(status: &str) -> (Two, Bus, Tester, Doc, std::path::PathBuf) {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    two.row(OLD, "test-a", &linux(), |r| {
        r["purpose"] = "nightly".into();
        r["status"] = status.into();
        r["taking"] = true.into();
    })
    .await;
    let run = get(h.as_ref(), OLD).await.unwrap();
    let dir = tester.jobs.lane.take(&run.value).unwrap();
    (two, h, tester, run, dir)
}

#[tokio::test(start_paused = true)]
async fn a_returning_owner_retires_the_first_attempt_even_without_another_take() {
    let (_two, h, tester, mut run, dir) = nightly_output("not-run").await;
    std::fs::create_dir(dir.join("work")).unwrap();
    run.value["claims"] = json!([{"host":"test-a"},{"host":"test-b"}]);
    run.value.as_object_mut().unwrap().remove("taking");
    h.doc_update(&run.name, run.value, run.revision)
        .await
        .unwrap();
    tester.jobs.complete(h.as_ref(), OLD).await.unwrap();
    assert!(!dir.join("work").exists());
    assert!(dir.join("not-run-published").is_file());
}

#[tokio::test(start_paused = true)]
async fn takeover_repairs_other_passes_while_one_marker_is_invalid() {
    let (two, h, tester, mut run, dir) = nightly_output("pass").await;
    let bad = "20261218-172241-4b5c6d";
    run.value["id"] = bad.into();
    h.doc_create(&key(bad), run.value.clone()).await.unwrap();
    let marker = tester.jobs.lane.take(&run.value).unwrap().join("published");
    std::fs::create_dir(&marker).unwrap();
    let probe = two.p.hub.gate(&format!("get:{}", key(bad)));
    tester.jobs.start(h.clone()).await.unwrap();
    wait_cleanup(&tester.jobs).await;
    assert!(dir.join("published").is_file());
    assert!(marker.is_dir());
    probe.reached().await;
    let changed = tester.jobs.cleanups.lock().unwrap()[bad].changed.clone();
    std::fs::remove_dir(&marker).unwrap();
    probe.open();
    changed.closed().await;
    tester.jobs.shutdown().await;
    assert!(marker.is_file());
}

#[tokio::test(start_paused = true)]
async fn takeover_repairs_a_local_pass_missing_its_marker() {
    let (_two, h, tester, run, dir) = nightly_output("pass").await;
    tester.jobs.start(h.clone()).await.unwrap();
    wait_cleanup(&tester.jobs).await;
    tester.jobs.shutdown().await;
    assert!(dir.join("published").is_file());
    assert_eq!(get(h.as_ref(), OLD).await.unwrap(), run);
}

#[tokio::test(start_paused = true)]
async fn a_published_nightly_without_a_verdict_releases_its_copy_and_keeps_diagnostics() {
    let (_two, h, tester, run, dir) = nightly_output("not-run").await;
    std::fs::create_dir(dir.join("work")).unwrap();
    std::fs::write(dir.join("diagnostic"), b"fetch failed").unwrap();
    tester.jobs.complete(h.as_ref(), OLD).await.unwrap();
    assert!(!dir.join("work").exists());
    assert!(dir.join("diagnostic").is_file());
    assert_eq!(get(h.as_ref(), OLD).await.unwrap(), run);
}

#[tokio::test(start_paused = true)]
async fn night_selection_refreshes_one_copy_and_skips_an_omitted_artifact() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let cut = crate::cut::Cut::new(h);
    let mut tick = two.example("evt.scheduler.tick.v1", "slot.json");
    tick["body"]["schedule"] = "nightly".into();
    let mut build = two.example("doc.builder.build.v2", "artifact-files.json");
    let name = format!("{}{}", lane::BUILDS, build["id"].as_str().unwrap());
    let builder = two.p.connect("builder");
    let rev = builder.doc_create(&name, build.clone()).await.unwrap();
    cut.exhaust_next_listing(lane::BUILDS);
    for (id, count) in [("first", 1), ("second", 0)] {
        tick["env"]["id"] = id.into();
        tester
            .jobs
            .plan_night(cut.as_ref(), &message(&tick))
            .await
            .unwrap();
        let plan = cut
            .doc_get(&format!("doc.tester.nightly.{id}.{}", linux()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(plan.value["runs"].as_array().unwrap().len(), count);
        if count == 1 {
            build["without"] = json!(["tests"]);
            builder.doc_update(&name, build.clone(), rev).await.unwrap();
        }
    }
    assert_eq!(cut.holds.load(Ordering::SeqCst), 1);
    assert!(cut.doc_keys(lane::BUILDS).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn abandoned_intents_share_recovery_and_resolved_indices_retire() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let binding = "doc.tester.request.resolved";
    let index = format!("{binding}.intent.0.test-a");
    h.doc_create(&index, true.into()).await.unwrap();
    h.doc_create(binding, json!({"expired":true}))
        .await
        .unwrap();
    for n in 0..20 {
        h.doc_create(
            &format!("doc.tester.request.lost-{n}.intent.0.test-a"),
            true.into(),
        )
        .await
        .unwrap();
    }
    tester.jobs.restore_requests(&h, Arc::default()).await;
    let jobs = tester.jobs.retries.lock().unwrap().len();
    tester.jobs.shutdown().await;
    assert!(jobs <= 1, "{jobs} recovery jobs for one prefix");
    assert!(h.doc_get(&index).await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn a_late_renewal_wakes_the_shared_watch_without_another_binding_read() {
    let mut two = Two::new();
    let (h, tester) = two.tester("test-a", linux(), &[]);
    let name = "doc.tester.request.delayed";
    let rev = h.doc_create(name, json!({"expired":true})).await.unwrap();
    let index = format!("{name}.intent.{rev}.test-a");
    h.doc_create(&index, true.into()).await.unwrap();
    let mut changes = h.doc_watch(&index).await.unwrap();
    assert!(!changes.next().await.unwrap().unwrap().is_deleted());
    let cut = crate::cut::Cut::new(h.clone());
    let bus: Bus = cut.clone();
    tester.jobs.restore_requests(&bus, Arc::default()).await;
    let before = cut.reads.load(Ordering::SeqCst);
    let old = two.example("doc.tester.run.v1", "ready-from-built.json");
    let run = plan::repeat(h.as_ref(), "test-a", OLD, &old);
    h.doc_update(name, json!({"id":OLD,"submission":run}), rev)
        .await
        .unwrap();
    assert!(changes.next().await.unwrap().unwrap().is_deleted());
    tester.jobs.shutdown().await;
    assert_eq!(
        get(h.as_ref(), OLD).await.unwrap().value["status"],
        "queued"
    );
    assert!(h.doc_get(name).await.unwrap().is_some());
    assert_eq!(cut.reads.load(Ordering::SeqCst), before);
}
