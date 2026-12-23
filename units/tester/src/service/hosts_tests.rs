//! Who acts, with no program run: a worker that was not started saves what it
//! takes and begins none of it.
use super::*;
use crate::{config::Peer, examples::Examples};
use hgl_ai_kit::{State, testing::player::Player};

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
        let e = Examples::new();
        let rights = e.roots()[0].join("tester/hub.toml");
        let text = std::fs::read_to_string(&rights).unwrap();
        let own = "identity = \"tester\"\n";
        std::fs::write(
            &rights,
            text.replace(own, &format!("{own}per_host = true\n")),
        )
        .unwrap();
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
        let cfg =
            json!({"host":host,"root":dir.path(),"contracts":self.e.roots()[0],"peers":peers});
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
    w.run_job(h.clone(), OLD, &Cancel::default()).await.unwrap();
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
    let refused = tester.jobs.start(h).await.unwrap_err().to_string();
    assert!(refused.contains("hub identity"), "{refused}");
}
