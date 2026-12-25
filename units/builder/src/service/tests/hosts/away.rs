//! hgl-ai#3003: a builder that gives no sign of life gets no work and keeps no claim.
use super::*;
use crate::waits::Waits;
use hgl_ai_kit::Clock as _;

/// How long a sign of life holds, unless it is set.
pub(super) fn holds() -> chrono::Duration {
    chrono::Duration::from_std(Waits::default().alive_for).unwrap()
}

/// The builder of host-b, on Linux too. Its peer host-a is only in the host file.
pub(super) async fn live(site: &Site) -> Worker {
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

pub(super) fn landing() -> (Message, String, String) {
    let mut event = landed(&"a".repeat(40));
    event.body["units"][0]["platforms"] = json!(["linux-x86_64"]);
    let id = next_id(&event, "demo-linux-x86_64");
    let claim = format!("doc.builder.artifact-owner.{id}");
    (event, id, claim)
}

/// The answer to `draft`. One passed on to the builder that is down gets none.
pub(super) async fn answered(
    bridge: &dyn Hub,
    service: &mut Running,
    draft: Draft,
) -> Box<Message> {
    let until = bridge.clock().now() + chrono::Duration::seconds(30);
    tokio::select! {
        answer = bridge.request(draft, until) => reply(answer),
        _ = service.wait(|s| !s.passed.is_empty()) => panic!("passed to a builder that is down"),
    }
}

async fn seen(h: &dyn Hub, host: &str) -> alive::Seen {
    let now = alive::hub_now(h, h.host().unwrap()).await.unwrap();
    // The hub's time, not the reader's.
    let mark = format!("doc.builder.mark.{}", h.host().unwrap());
    assert_eq!(h.doc_get(&mark).await.unwrap().unwrap().created, now);
    alive::seen(h, host, now).await.unwrap()
}

pub(super) async fn doc(h: &dyn Hub, name: &str) -> Value {
    h.doc_get(name).await.unwrap().unwrap().value
}

fn queued(memory: &MemoryHub, id: &str) -> usize {
    let writes = memory.writes();
    writes.iter().filter(|w| w.name == key(id)).count()
}

pub(super) async fn stop(worker: &Worker) {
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
        clock.advance(holds() - chrono::Duration::seconds(1));
        peer.resume_artifacts(b.h.clone(), false).await.unwrap();
        assert_eq!(doc(h, &claim).await["host"], LINUX);
        clock.advance(chrono::Duration::seconds(1));
        peer.resume_artifacts(b.h.clone(), true).await.unwrap();
        let host = if submitted { LINUX } else { MAC };
        assert_eq!(doc(h, &claim).await["submission"]["host"], host);
        assert_eq!(get(h, &id).await.unwrap().value["host"], host);

        // The owner is back: work that moved is not its own any more.
        sign(a.h.as_ref(), LINUX).await;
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
    clock.advance(holds());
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
    let again = again(FIRST);
    let why = mac.worker.request(mac.h.clone(), &again).await.unwrap_err();
    assert!(
        why.to_string().starts_with("builder host-a is away"),
        "{why}"
    );
    sign(linux.h.as_ref(), LINUX).await;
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

pub(super) fn again(id: &str) -> Message {
    let mut ask = placement::gate();
    ask.env.kind = "req.builder.again".into();
    ask.body = json!({"id":id});
    ask
}

/// The landed build `id` ended because host-a is away, and says so once.
async fn ended_away(memory: &MemoryHub, h: &dyn Hub, id: &str, why: &str) {
    let row = get(h, id).await.unwrap().value;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["reason"], why);
    assert!(row["not_run_cause"].is_null());
    assert_eq!(row["published"], true);
    let events: Vec<_> = memory
        .stored()
        .iter()
        .map(|m| m.decode().unwrap())
        .filter(|m| m.env.kind == "evt.builder.not_run" && m.body["id"] == id)
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].body["reason"], why);
    assert_eq!(events[0].body["platform"], "linux");
    assert_eq!(events[0].body["arch"], "x86_64");
}

#[tokio::test(start_paused = true)]
async fn a_landed_artifact_with_no_live_builder_is_not_run_until_asked_again() {
    let (memory, _) = fleet();
    let mac = Site::new(&memory, MAC).await;
    let h = mac.h.as_ref();
    let (event, id, claim) = landing();
    mac.worker.handle(mac.h.clone(), &event).await.unwrap();
    let why = "builder host-a is away: it never started";
    ended_away(&memory, h, &id, why).await;
    // The claim is not for the builder that is away.
    assert_eq!(doc(h, &claim).await["host"], MAC);

    // host-a comes back and gets the landing too: it does not run the build.
    let linux = Site::new(&memory, LINUX).await;
    linux.control("draining").await;
    linux.worker.handle(linux.h.clone(), &event).await.unwrap();
    for site in [&linux, &mac] {
        let worker = &site.worker;
        worker.resume_artifacts(site.h.clone(), true).await.unwrap();
        worker.reconcile_runs(site.h.clone()).await.unwrap();
    }
    assert!(linux.worker.active.lock().unwrap().is_empty());
    ended_away(&memory, h, &id, why).await;

    let ask = again(&id);
    let host = mac.worker.route(h, &ask).await.unwrap();
    assert_eq!(host.as_deref(), Some(LINUX));
    linux.worker.request(linux.h.clone(), &ask).await.unwrap();
    let row = get(h, &next_id(&ask, "again")).await.unwrap().value;
    assert_eq!(
        (&row["host"], &row["status"], &row["retry_of"]),
        (&json!(LINUX), &json!("queued"), &json!(id))
    );
    stop(&linux.worker).await;
}

/// hgl-ai#3219: its successor is about to start, so the platform does not lack a builder.
#[tokio::test(start_paused = true)]
async fn work_for_a_builder_in_handover_ends_as_away() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    linux.control("handover").await;
    let h = mac.h.as_ref();
    let why = "builder host-a is away: it hands over to its successor";
    let mut service = mac.serve().await;
    let bridge = memory.connect("bridge.host-b");
    let answer = answered(&bridge, &mut service, ready(FIRST)).await;
    assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
    let row = get(h, FIRST).await.unwrap().value;
    assert_eq!(
        (&row["status"], &row["reason"], &row["away"]),
        (&json!("not-run"), &json!(why), &json!(LINUX))
    );
    assert!(row["not_run_cause"].is_null(), "{row}");
    service.stop().await.unwrap();

    let (event, id, _) = landing();
    mac.worker.handle(mac.h.clone(), &event).await.unwrap();
    ended_away(&memory, h, &id, why).await;
    // The successor takes it.
    linux.control("active").await;
    let host = mac.worker.route(h, &again(&id)).await.unwrap();
    assert_eq!(host.as_deref(), Some(LINUX));
}

/// hgl-ai#3219: the proxy of the only Linux executor still takes requests while that is
/// not connected. It says of itself what its peers say.
#[tokio::test(start_paused = true)]
async fn work_that_the_proxy_of_a_lost_executor_takes_ends_as_away() {
    let (memory, _) = fleet();
    let mut linux = Site::new(&memory, LINUX).await;
    let mut lane = Lane::for_shell(linux.worker.lane.cfg.clone())
        .await
        .unwrap()
        .cut_off();
    lane.exec = linux.worker.lane.exec.clone();
    lane.arch = "x86_64".into();
    linux.worker = Worker::new(lane);
    let h = linux.h.as_ref();
    let why = "builder host-a is away: its executor is not connected";
    let mut service = linux.serve().await;
    let bridge = memory.connect("bridge.host-a");
    let answer = answered(&bridge, &mut service, ready(FIRST)).await;
    assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
    let row = get(h, FIRST).await.unwrap().value;
    assert_eq!(
        (&row["status"], &row["reason"], &row["away"]),
        (&json!("not-run"), &json!(why), &json!(LINUX))
    );
    assert!(row["not_run_cause"].is_null(), "{row}");
    service.stop().await.unwrap();

    let (event, id, _) = landing();
    linux.worker.handle(linux.h.clone(), &event).await.unwrap();
    ended_away(&memory, h, &id, why).await;
}

/// hgl-ai#3219: a command is kept while the builder serves. Its peers know it at once, not
/// after the next try to free what is kept.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_kept_command_changes_the_sign_at_once() {
    use crate::exec::record::{Container, Record, Records};
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mut cfg = linux.worker.lane.cfg.clone();
    let stub = fs::canonicalize("tests/support/tree").unwrap();
    cfg.tree = cfg.root.join("tree");
    std::os::unix::fs::symlink(stub, &cfg.tree).unwrap();
    fs::write(cfg.root.join("list.json"), "[]").unwrap();
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.exec = linux.worker.lane.exec.clone();
    lane.arch = linux.worker.lane.arch.clone();
    let worker = &Worker::new(lane);
    let h = linux.h.as_ref();
    worker.admit();
    let mut signs = h.doc_watch("doc.builder.sign.host-a").await.unwrap();
    signs.next().await.unwrap().unwrap();
    let (beats, kept) = (worker.beats(h), worker.follow_kept());
    tokio::pin!(beats, kept);
    let mut next = async || {
        tokio::select! {
            sign = signs.next() => sign.unwrap().unwrap().value,
            () = &mut beats => unreachable!(),
            () = &mut kept => unreachable!(),
        }
    };
    assert!(next().await["refuses"].is_null());
    let lane = &worker.lane;
    let records = Records::new(lane.cfg.root.join("records"));
    let keep = |nonce: &str, root: std::path::PathBuf| {
        let record = Record {
            nonce: nonce.repeat(32),
            what: "fetch".into(),
            owner: 1,
            container: Container::Session {
                sid: Some(std::process::id()),
                leader: Some(1),
            },
            roots: vec![root.display().to_string()],
            boot: crate::procs::boot_id(),
            slice: None,
        };
        drop(records.create(record).unwrap());
        lane.exec.take_over(&Cancel::default()).unwrap();
    };
    // Tree makes no checkout in the service's own directory.
    keep("a", lane.cfg.root.join("clones/demo"));
    lane.look_new();
    assert!(lane.exec.unsettled() && !lane.refuses());
    keep("b", linux.root.path().join("clone"));
    assert_eq!(next().await["refuses"], true);
    lane.exec.set_aside(&"b".repeat(32)).unwrap();
    assert!(next().await["refuses"].is_null());
}

/// hgl-ai#3219: a former command keeps host-a from making a new checkout. It would refuse
/// the build, and its peer can run it.
#[tokio::test(start_paused = true)]
async fn a_builder_that_can_make_no_checkout_goes_behind_its_peer() {
    for refuses in [false, true] {
        let (memory, _) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let peer = live(&b).await;
        a.control("draining").await;
        b.control("draining").await;
        let holds = Waits::default().alive_for;
        alive::give(a.h.as_ref(), LINUX, 0, holds, true, refuses)
            .await
            .unwrap();
        let h = b.h.as_ref();
        let (event, _, claim) = landing();
        peer.handle(b.h.clone(), &event).await.unwrap();
        let host = if refuses { MAC } else { LINUX };
        assert_eq!(doc(h, &claim).await["host"], host);
        // It still runs what is addressed to it.
        let mut pinned = ready(FIRST).body;
        pinned["host"] = LINUX.into();
        let host = peer.select(h, &pinned, None, None).await.unwrap();
        assert_eq!(host.as_deref(), Some(LINUX));
        stop(&peer).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_landed_artifact_that_ended_as_away_is_published_by_whoever_is_left() {
    // A crash after the claim was settled, and one after the build was written. The
    // reporter starts again, or it is gone and a peer finishes.
    for (written, back) in [(false, true), (true, true), (false, false), (true, false)] {
        let (memory, _) = fleet();
        let linux = Site::new(&memory, LINUX).await;
        let mac = Site::new(&memory, MAC).await;
        let h = mac.h.as_ref();
        let (event, id, claim) = landing();
        let asked = json!({"event":{"body":{"id":id,"purpose":"artifact","repo":"demo",
            "unit":"demo","head":"a".repeat(40),"platform":"linux","arch":"x86_64"}}});
        let mut row = mac.worker.initial(h, &id, asked.clone());
        row["landing"] = event.env.about.as_ref().unwrap().issue.unwrap().into();
        row["platform"] = "linux".into();
        row["arch"] = "x86_64".into();
        row["away"] = LINUX.into();
        not_run(h, &mut row, "builder host-a is away", None);
        let settled = json!({"host":MAC,"unsupported":true,"asked":asked,
            "landing":row["landing"],"submission":row});
        h.doc_create(&claim, settled).await.unwrap();
        if written {
            h.doc_create(&key(&id), row).await.unwrap();
        }
        let left = if back { &mac } else { &linux };
        let worker = &left.worker;
        worker.resume_artifacts(left.h.clone(), true).await.unwrap();
        ended_away(&memory, h, &id, "builder host-a is away").await;
        assert_eq!(get(h, &id).await.unwrap().value["host"], MAC);
    }
}

// The removal runs the tree command.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_landed_task_keeps_its_place_until_every_away_builder_is_retired() {
    let (memory, _) = fleet();
    let mut mac = Site::new(&memory, MAC).await;
    let mut cfg = mac.worker.lane.cfg.clone();
    let stub = fs::canonicalize("tests/support/tree").unwrap();
    let tree = cfg.root.join("tree");
    std::os::unix::fs::symlink(stub, &tree).unwrap();
    let removed = cfg.root.join("removed");
    cfg.tree = tree;
    let peer = cfg.peers[LINUX].clone();
    cfg.peers.insert("host-c".into(), peer);
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.exec = mac.worker.lane.exec.clone();
    lane.arch = mac.worker.lane.arch.clone();
    mac.worker = Worker::new(lane);
    let h = mac.h.as_ref();
    let (event, _, _) = landing();
    mac.worker.handle(mac.h.clone(), &event).await.unwrap();
    let issue = event.env.about.as_ref().unwrap().issue.unwrap();
    let over = json!({"ended":true});
    mac.worker
        .record_landing(h, "demo", issue, over)
        .await
        .unwrap();
    let place = format!("doc.builder.retire.{MAC}.demo.{issue}");
    // As `builder retire --host HOST` on host-b does. A handover ends, so it is no
    // retirement.
    for (host, state) in [
        (LINUX, "active"),
        (LINUX, "retired"),
        ("host-c", "handover"),
        ("host-c", "retired"),
    ] {
        assert!(doc(h, &place).await["done"].is_null());
        assert!(!removed.exists());
        let control = format!("doc.builder.control.{host}");
        owner::replace(h, &control, json!({"state":state}))
            .await
            .unwrap();
        mac.worker.resume_landings(h).await.unwrap();
    }
    let row = doc(h, &place).await;
    assert_eq!(row["done"], true, "{row}");
    let gone = fs::read_to_string(removed).unwrap();
    assert_eq!(gone, format!("{MAC}=demo={issue}\n"));
}

#[tokio::test(start_paused = true)]
async fn a_release_whose_inputs_are_on_a_dead_builder_is_not_run_until_asked_again() {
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
    clock.advance(holds());
    let mut event = landed(&head);
    event.body["units"] = json!([{"unit":"release","platforms":["linux-x86_64"]}]);
    let id = next_id(&event, "release-linux-x86_64");
    let claim = format!("doc.builder.artifact-owner.{id}");
    peer.handle(b.h.clone(), &event).await.unwrap();
    let why = seen(h, LINUX).await.reason(LINUX);
    assert!(why.starts_with("builder host-a is away: last seen "));
    ended_away(&memory, h, &id, &why).await;
    assert_eq!(doc(h, &claim).await["host"], MAC);
    sign(a.h.as_ref(), LINUX).await;
    owner.handle(a.h.clone(), &event).await.unwrap();
    assert!(owner.active.lock().unwrap().is_empty());
    let ask = again(&id);
    let host = peer.route(h, &ask).await.unwrap();
    assert_eq!(host.as_deref(), Some(LINUX));
    owner.request(a.h.clone(), &ask).await.unwrap();
    let row = get(h, &next_id(&ask, "again")).await.unwrap().value;
    assert_eq!(row["host"], LINUX);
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
    clock.advance(holds());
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
    clock.advance(holds());
    let h = site.h.as_ref();
    let running = site.worker.start(site.h.clone()).await.unwrap();
    let mut beats = h.doc_watch("doc.builder.sign.host-a").await.unwrap();
    let old = beats.next().await.unwrap().unwrap();
    assert!(!seen(h, LINUX).await.answers, "nothing takes its requests");
    site.worker.admit();
    let first = beats.next().await.unwrap().unwrap();
    assert!(first.created > old.created && seen(h, LINUX).await.runs);
    // The service's own task runs to its first wait.
    tokio::task::yield_now().await;
    let every = chrono::Duration::from_std(Waits::default().alive_every).unwrap();
    clock.advance(every);
    let second = beats.next().await.unwrap().unwrap();
    assert_eq!(second.created - first.created, every);
    running.abort();
}

/// hgl-ai#4020: the old name is the kit's now, which leaves a document of the builder's
/// own there and warns.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_start_gives_the_name_of_its_old_sign_to_the_kit() {
    const ALIVE: &str = "doc.builder.alive.host-a";
    let (memory, clock) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let h = site.h.as_ref();
    let old = json!({"host":LINUX,"owner":7,"holds_secs":120,"runs":true});
    h.doc_create(ALIVE, old).await.unwrap();
    // It says nothing to a peer any more.
    clock.advance(holds());
    assert!(!seen(h, LINUX).await.answers);
    for again in [false, true] {
        let ownership = site.worker.start(site.h.clone()).await.unwrap();
        // What the kit has there stays at a later start.
        assert_eq!(h.doc_get(ALIVE).await.unwrap().is_some(), again);
        let mut beats = h.doc_watch(ALIVE).await.unwrap();
        let running = Builder::service(site.h.clone())
            .boot(clock.now(), Some(LINUX))
            .started(clock.now())
            .start(Builder::new(
                Contracts::open(&site.examples.roots()).unwrap(),
                site.worker.clone(),
            ))
            .await
            .unwrap();
        site.worker.admit();
        let mut at = Vec::new();
        while at.len() < 2 {
            let doc = beats.next().await.unwrap().unwrap();
            let alive: hgl_ai_kit::way::Alive = serde_json::from_value(doc.value).unwrap();
            if at.last() != Some(&alive.at) {
                at.push(alive.at);
            }
            // The kit's task runs to its next wait.
            tokio::task::yield_now().await;
            clock.advance(chrono::Duration::seconds(60));
        }
        running.stop().await.unwrap();
        ownership.abort();
    }
}

/// Each builder says how long its own sign holds, whatever its peers have set.
#[tokio::test(start_paused = true)]
async fn a_sign_of_life_holds_as_long_as_it_says() {
    let (memory, clock) = fleet();
    let h = memory.connect("builder.host-a");
    let peer = memory.connect("builder.host-b");
    for secs in [600, 10] {
        let holds = std::time::Duration::from_secs(secs);
        alive::beat(&h, LINUX, 0, holds, true).await.unwrap();
        clock.advance(chrono::Duration::seconds(secs as i64 - 1));
        assert!(seen(&peer, LINUX).await.runs);
        clock.advance(chrono::Duration::seconds(1));
        assert!(!seen(&peer, LINUX).await.answers);
    }
}

/// It gives signs only while its requests are taken. A longer time between signs outlasts
/// the last sign, so the change gives a new one.
#[tokio::test(start_paused = true)]
async fn signs_of_life_go_with_admission_and_a_changed_wait_gives_one_at_once() {
    let (memory, clock) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let file = site.root.path().join("host.toml");
    fs::write(&file, "").unwrap();
    let waits = crate::waits::Live::of(file.clone());
    let mut cfg = site.worker.lane.cfg.clone();
    cfg.waits = waits.clone();
    let worker = Worker::new(Lane::for_shell(cfg).await.unwrap());
    let mut signs = site.h.doc_watch("doc.builder.sign.host-a").await.unwrap();
    assert_eq!(
        signs.next().await.unwrap().unwrap().value["holds_secs"],
        120
    );
    let beats = worker.beats(site.h.as_ref());
    tokio::pin!(beats);
    assert!(beats.as_mut().now_or_never().is_none());
    assert!(signs.next().now_or_never().is_none());
    worker.admit();
    assert!(beats.as_mut().now_or_never().is_none());
    assert_eq!(
        signs.next().await.unwrap().unwrap().value,
        json!({"host":LINUX,"owner":0,"holds_secs":120,"runs":true})
    );
    fs::write(
        &file,
        "[builder.waits]\nalive_every = '10m'\nalive_for = '30m'\n",
    )
    .unwrap();
    waits.reread();
    assert!(beats.as_mut().now_or_never().is_none());
    let sign = signs.next().await.unwrap().unwrap();
    assert_eq!(sign.value["holds_secs"], 1800);
    assert_eq!(sign.created, clock.now());
    worker.withdraw(site.h.as_ref()).await.unwrap();
    assert_eq!(
        signs.next().await.unwrap().unwrap().value,
        json!({"host":LINUX,"owner":0,"holds_secs":0,"runs":false})
    );
    assert!(beats.as_mut().now_or_never().is_none());
    clock.advance(chrono::Duration::hours(1));
    assert!(beats.as_mut().now_or_never().is_none());
    assert!(signs.next().now_or_never().is_none());
}

/// hgl-ai#3122: the peers send nothing more to a builder from just before its consumer
/// stops. A sign that is being written then does not follow the withdrawal.
#[tokio::test(start_paused = true)]
async fn a_builder_that_stops_is_away_at_once() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    let worker = &linux.worker;
    let h = linux.h.as_ref();
    worker.admit();
    let write = memory.gate("put:doc.builder.sign.host-a");
    let beats = worker.beats(h);
    tokio::pin!(beats);
    assert!(beats.as_mut().now_or_never().is_none());
    write.reached().await;
    let withdrawal = worker.withdraw(h);
    tokio::pin!(withdrawal);
    assert!(withdrawal.as_mut().now_or_never().is_none());
    write.open();
    tokio::select! {
        done = &mut withdrawal => done.unwrap(),
        () = &mut beats => unreachable!(),
    }
    assert!(beats.as_mut().now_or_never().is_none());
    let peer = mac.h.as_ref();
    let last = seen(peer, LINUX).await;
    assert!(!last.answers && !last.runs);
    let mut ended = record(FIRST, "not-run");
    ended["host"] = LINUX.into();
    h.doc_create(&key(FIRST), ended).await.unwrap();
    let mut ask = again(FIRST);
    ask.env.kind = "req.builder.log".into();
    let why = mac.worker.owner_here(peer, &ask).await.unwrap_err();
    assert!(
        why.to_string().starts_with("builder host-a is away"),
        "{why}"
    );
}

/// Nor does one that was due while the sign was being withdrawn.
#[tokio::test(start_paused = true)]
async fn a_sign_that_waits_for_the_withdrawal_is_not_given() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let (worker, h) = (&linux.worker, linux.h.as_ref());
    worker.admit();
    let write = memory.gate("put:doc.builder.sign.host-a");
    let withdrawal = worker.withdraw(h);
    tokio::pin!(withdrawal);
    assert!(withdrawal.as_mut().now_or_never().is_none());
    let late = worker.beat(h);
    tokio::pin!(late);
    assert!(late.as_mut().now_or_never().is_none());
    write.open();
    withdrawal.await.unwrap();
    late.await.unwrap();
    assert!(!seen(h, LINUX).await.answers);
}

/// A start that was replaced neither withdraws nor renews its successor's sign.
#[tokio::test(start_paused = true)]
async fn a_replaced_start_leaves_its_successors_sign() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let h = linux.h.as_ref();
    let holds = Waits::default().alive_for;
    alive::beat(h, LINUX, 1, holds, true).await.unwrap();
    // This one's epoch is older.
    assert!(linux.worker.withdraw(h).await.is_err());
    assert!(alive::beat(h, LINUX, 0, holds, false).await.is_err());
    assert!(seen(h, LINUX).await.runs);
}

/// A proxy whose executor is lost takes no work, but it still has its logs.
#[tokio::test(start_paused = true)]
async fn a_builder_without_its_executor_still_answers_for_its_own() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    let holds = Waits::default().alive_for;
    alive::beat(linux.h.as_ref(), LINUX, 0, holds, false)
        .await
        .unwrap();
    let mut ended = record(FIRST, "pass");
    ended["host"] = LINUX.into();
    linux.h.doc_create(&key(FIRST), ended).await.unwrap();
    let h = mac.h.as_ref();
    for kind in ["log", "artifact"] {
        let mut ask = again(FIRST);
        ask.env.kind = format!("req.builder.{kind}");
        let host = mac.worker.route(h, &ask).await.unwrap();
        assert_eq!(host.as_deref(), Some(LINUX), "{kind}");
        mac.worker.owner_here(h, &ask).await.unwrap();
    }
    let mut service = mac.serve().await;
    let bridge = memory.connect("bridge.host-b");
    let answer = answered(&bridge, &mut service, ready(SECOND)).await;
    assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
    let row = get(h, SECOND).await.unwrap().value;
    assert_eq!(
        row["reason"],
        "builder host-a is away: its executor is not connected"
    );
    service.stop().await.unwrap();
}

/// A builder that is away and could not run it either is no builder for it.
#[tokio::test(start_paused = true)]
async fn what_an_away_builder_cannot_run_is_not_blamed_on_its_absence() {
    let absent = format!("{RECIPE}needs=['sdk:absent']\n");
    for (recipe, steps, cause) in [
        (absent.as_str(), None, "no-builder"),
        (RECIPE, Some("unknown"), "invalid-request"),
    ] {
        let (memory, _) = fleet();
        let mac = Site::new(&memory, MAC).await;
        let placement = mac.worker.lane.cfg.root.join("placement");
        fs::write(
            mac.worker.lane.cfg.installed_recipes("demo").join("demo"),
            recipe,
        )
        .unwrap();
        // An iterate build reads the recipe of its own commit.
        let exact = placement.join("a".repeat(40));
        fs::create_dir(&exact).unwrap();
        fs::write(exact.join("demo"), recipe).unwrap();
        let mut service = mac.serve().await;
        let bridge = memory.connect("bridge.host-b");
        let mut draft = ready(FIRST);
        if let Some(step) = steps {
            draft.body["purpose"] = "iterate".into();
            draft.body["steps"] = json!([step]);
        }
        let answer = answered(&bridge, &mut service, draft).await;
        assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
        let row = get(mac.h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(row["status"], "not-run");
        assert_eq!(row["not_run_cause"], cause, "{row}");
        assert!(row["away"].is_null());
        service.stop().await.unwrap();
    }
}
