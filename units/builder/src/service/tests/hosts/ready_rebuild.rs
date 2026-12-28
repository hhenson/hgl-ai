//! The rebuild of a placed Ready whose tester fenced its automatic run.
use super::ready_placement::{answer, either, enable, give, offer, setup};
use super::*;

const RUNS: &str = "doc.tester.run.";

struct Fenced {
    memory: MemoryHub,
    /// The builder that rebuilds. The pass is of the other one.
    site: Site,
    old: Value,
    run: Value,
    _busy: queue::Hold,
}

fn id(r: &Value) -> &str {
    r["id"].as_str().unwrap()
}

impl Fenced {
    /// The pass and its fence, as `change` leaves them.
    async fn new(change: impl FnOnce(&mut Value, &mut Value)) -> Self {
        let (memory, _) = setup();
        let site = Site::new(&memory, LINUX).await;
        let mut old: Value = serde_json::from_str(include_str!("../../../../../../contracts/builder/doc.builder.build.v2.examples/ok/ready-replaced-after-absence.json")).unwrap();
        old.as_object_mut().unwrap().remove("replaced");
        let mut run: Value = serde_json::from_str(include_str!("../../../../../../contracts/tester/doc.tester.run.v2.examples/ok/ready-fenced-after-absence.json")).unwrap();
        change(&mut old, &mut run);
        // No build starts by itself here.
        site.worker.admit();
        let _busy = site.worker.slots.acquire().await.unwrap();
        let all = Self {
            memory,
            site,
            old,
            run,
            _busy,
        };
        all.save(&all.old).await;
        all.fence(&all.run).await;
        all
    }

    async fn save(&self, r: &Value) {
        owner::replace(self.site.h.as_ref(), &key(id(r)), r.clone())
            .await
            .unwrap();
    }

    async fn fence(&self, run: &Value) {
        let tester = self.memory.connect("tester.host-b");
        owner::replace(&tester, &format!("{RUNS}{}", id(run)), run.clone())
            .await
            .unwrap();
    }

    async fn rebuild(&self, run: &Value) -> Result<bool> {
        let name = format!("{RUNS}{}", id(run));
        self.site.worker.rebuild_ready(&self.site.h, &name).await
    }

    async fn now(&self, build: &str) -> Value {
        get(self.site.h.as_ref(), build).await.unwrap().value
    }

    /// The successor that the pass names. Without a pair it has no record yet.
    async fn link(&self) -> String {
        assert!(self.rebuild(&self.run).await.is_err());
        let old = self.now(id(&self.old)).await;
        assert_eq!(old["replaced"]["ready_run"], self.run["id"]);
        let by = old["replaced"]["by"].as_str().unwrap().to_owned();
        assert!(!self.has(&by).await);
        by
    }

    async fn has(&self, build: &str) -> bool {
        self.site.h.doc_get(&key(build)).await.unwrap().is_some()
    }

    async fn builds(&self) -> usize {
        self.site.h.doc_keys(PREFIX).await.unwrap().len()
    }
}

#[tokio::test(start_paused = true)]
async fn a_fence_keeps_one_link_through_no_pair_restart_and_again() {
    let f = Fenced::new(|_, _| {}).await;
    let (h, pass) = (&f.site.h, id(&f.old));
    let mut other = f.run.clone();
    other["head"] = "c".repeat(40).into();
    f.fence(&other).await;
    assert!(f.rebuild(&other).await.unwrap());
    assert_eq!(f.now(pass).await, f.old);
    f.fence(&f.run).await;
    // Nobody has a live pair. The link still commits the successor's sole id.
    let by = f.link().await;
    let linked = f.now(pass).await;
    assert_eq!(linked["host"], MAC);
    assert_eq!(linked["status"], "pass");
    let fresh = Site::new(&f.memory, LINUX).await;
    let restarted = &fresh.worker;
    offer(&f.memory, LINUX, json!(["demo"]), 0).await;
    restarted.admit();
    let _busy = restarted.slots.acquire().await.unwrap();
    let name = format!("{RUNS}{}", id(&f.run));
    let (got, _) = tokio::join!(restarted.rebuild_ready(h, &name), answer(&f.memory, LINUX));
    assert!(got.unwrap());
    assert!(restarted.rebuild_ready(h, &name).await.unwrap());
    let next = f.now(&by).await;
    assert_eq!(next["host"], LINUX);
    assert_eq!(next["asked"], f.old["asked"]);
    assert_eq!(next["replaces"], pass);
    assert_eq!(next["ready_placement"], "room for both queues");
    let mut again = either();
    again.env.kind = "req.builder.again".into();
    again.body = json!({"id":pass});
    let reply = restarted.request(h.clone(), &again).await.unwrap();
    assert_eq!(reply.value.unwrap()["id"], by);
    assert_eq!(f.builds().await, 2);
}

/// The successor makes its own pack also where the former one has the same inputs and is there.
#[tokio::test(start_paused = true)]
async fn a_rebuild_uses_no_result_with_the_same_inputs() {
    let f = Fenced::new(|old, _| old["fingerprint"] = CLAIM.into()).await;
    let h = f.site.h.as_ref();
    let by = f.link().await;
    offer(&f.memory, LINUX, json!(["demo"]), 0).await;
    let (got, _) = tokio::join!(f.rebuild(&f.run), answer(&f.memory, LINUX));
    assert!(got.unwrap());
    let mut pass = f.old.clone();
    pass["id"] = FIRST.into();
    pass["host"] = LINUX.into();
    f.save(&pass).await;
    let end = Cancel::default();
    let mut next = f.now(&by).await;
    for (replaces, leads) in [(next["replaces"].clone(), true), (Value::Null, false)] {
        owner::replace(h, CLAIM, json!({"id":FIRST})).await.unwrap();
        next["replaces"] = replaces;
        let own = admit_work(h, &next, CLAIM, &end).await.unwrap();
        assert_eq!(own.is_none(), leads);
    }
}

#[tokio::test(start_paused = true)]
async fn a_draining_builder_rebuilds_nothing_and_holds_up_no_peer() {
    let f = Fenced::new(|_, _| {}).await;
    let by = f.link().await;
    offer(&f.memory, LINUX, json!(["demo"]), 8).await;
    offer(&f.memory, MAC, json!(["demo"]), 0).await;
    let mac = f.memory.connect("builder.host-b");
    let control = format!("doc.builder.control.{MAC}");
    owner::replace(&mac, &control, json!({"state":"draining"}))
        .await
        .unwrap();
    let (got, asked) = tokio::join!(f.rebuild(&f.run), answer(&f.memory, LINUX));
    assert!(got.unwrap());
    let pairs = asked.body["candidates"].as_array().unwrap();
    assert_eq!(pairs.len(), 1);
    assert_eq!(f.now(&by).await["host"], LINUX);
}

/// The ID is of the successor before the link names it.
#[tokio::test(start_paused = true)]
async fn no_other_build_gets_the_id_of_a_linked_successor() {
    let f = Fenced::new(|_, _| {}).await;
    let (h, worker) = (&f.site.h, &f.site.worker);
    let by = f.link().await;
    let mut other = either();
    other.env.id = "other".into();
    other.body["id"] = by.clone().into();
    let taken = worker.initial(h.as_ref(), &by, json!({"request":other.to_json()}));
    assert!(worker.submit(h.clone(), taken.clone()).await.is_err());
    assert!(!f.has(&by).await);
    // A submission that stopped after its record, before it looked: it never starts.
    f.save(&taken).await;
    assert!(worker.submit(h.clone(), taken).await.is_err());
    assert!(!f.has(&by).await);
    offer(&f.memory, LINUX, json!(["demo"]), 0).await;
    let (got, _) = tokio::join!(f.rebuild(&f.run), answer(&f.memory, LINUX));
    assert!(got.unwrap());
    assert_eq!(f.now(&by).await["replaces"], f.old["id"]);

    // A build that is there first keeps its ID.
    let g = Fenced::new(|_, _| {}).await;
    let mut first = other.clone();
    first.body["id"] = by.clone().into();
    let row = g
        .site
        .worker
        .initial(g.site.h.as_ref(), &by, json!({"request":first.to_json()}));
    g.save(&row).await;
    let next = g.link().await;
    assert_ne!(next, by);
}

/// `submit` looks before and after its write, so it finds a note that comes in between.
#[tokio::test(start_paused = true)]
async fn a_build_whose_id_is_kept_during_its_submission_is_withdrawn() {
    let f = Fenced::new(|_, _| {}).await;
    let (h, worker) = (&f.site.h, &f.site.worker);
    let row = worker.initial(h.as_ref(), SECOND, json!({"request":either().to_json()}));
    let gate = f.memory.gate(&format!("create:{}", key(SECOND)));
    let submit = worker.submit(h.clone(), row);
    let keep = async {
        gate.reached().await;
        let note = json!({"replaces":f.old["id"],"ready_run":f.run["id"]});
        h.doc_create(&format!("doc.builder.reserved.{SECOND}"), note)
            .await
            .unwrap();
        gate.open();
    };
    let (got, ()) = tokio::join!(submit, keep);
    assert!(got.is_err());
    assert!(!f.has(SECOND).await);
    assert!(worker.active.lock().unwrap().is_empty());
}

/// A second Ready that took over the work of `f.old`, and its fence.
fn borrower(f: &Fenced) -> (Value, Value) {
    let (mut old, mut run) = (f.old.clone(), f.run.clone());
    old["id"] = "20261228-051001-6509ca".into();
    old["reused"] = json!({"from":f.old["id"],"host":MAC,"how":"pass"});
    old["asked"]["request"]["env"]["id"] = "ask-borrower".into();
    old["asked"]["request"]["body"]["id"] = old["id"].clone();
    run["id"] = "20261228-051301-6509cb".into();
    run["build"] = old["id"].clone();
    run["asked"]["event"]["build"] = old["id"].clone();
    run["asked"]["event"]["ask"] = "ask-borrower".into();
    (old, run)
}

#[tokio::test(start_paused = true)]
async fn the_fence_of_borrowed_work_ends_only_its_own_ask() {
    let f = Fenced::new(|_, _| {}).await;
    let (old, run) = borrower(&f);
    f.save(&old).await;
    f.fence(&run).await;
    assert!(f.rebuild(&run).await.is_err());
    let by = f.now(id(&old)).await["replaced"]["by"].clone();
    let source = f.link().await;
    offer(&f.memory, LINUX, json!(["demo"]), 0).await;
    for (run, by) in [(&run, by.as_str().unwrap()), (&f.run, source.as_str())] {
        let (got, _) = tokio::join!(f.rebuild(run), answer(&f.memory, LINUX));
        assert!(got.unwrap());
        assert_eq!(f.now(by).await["status"], "queued");
    }
}

/// `fresh` of the work answers all who took it over, so then no fence does.
#[tokio::test(start_paused = true)]
async fn a_fresh_build_of_borrowed_work_and_a_rebuild_never_both_answer() {
    for before_link in [true, false] {
        let f = Fenced::new(|_, _| {}).await;
        let (old, run) = borrower(&f);
        f.save(&old).await;
        f.fence(&run).await;
        let mut source = f.old.clone();
        source["replaced"] = json!({"by":FIRST,"override":"fresh"});
        // What `fresh` makes for this ask on the host of the former build.
        let mut made = old.clone();
        made["id"] = SECOND.into();
        made["status"] = "queued".into();
        made.as_object_mut().unwrap().remove("reused");
        if before_link {
            f.save(&source).await;
            assert!(f.rebuild(&run).await.unwrap());
            assert!(f.now(id(&old)).await["replaced"].is_null());
            continue;
        }
        offer(&f.memory, LINUX, json!(["demo"]), 0).await;
        let fresh = async {
            let coordinator = f.memory.connect("coordinator");
            let mut asks = coordinator.requests("coordinator").await.unwrap();
            let ask = asks.next().await.unwrap().unwrap();
            f.save(&source).await;
            f.save(&made).await;
            let m = ask.message.as_ref().unwrap();
            let choice = Reply::value(json!({"host":LINUX,"reason":"room"}));
            coordinator.answer(m, choice.body(&m.env.id)).await.unwrap();
        };
        let (got, ()) = tokio::join!(f.rebuild(&run), fresh);
        assert!(!got.unwrap());
        assert!(f.rebuild(&run).await.unwrap());
        assert_eq!(f.builds().await, 3);
    }
}

/// The fence wins right after the retry has read a pass.
#[tokio::test(start_paused = true)]
async fn a_retry_that_the_link_overtakes_makes_no_second_successor() {
    let f = Fenced::new(|old, run| {
        for r in [old, run] {
            r["host"] = LINUX.into();
            r["platform"] = "linux".into();
            r["arch"] = "x86_64".into();
        }
    })
    .await;
    let pass = id(&f.old);
    let mut again = either();
    again.env.kind = "req.builder.again".into();
    again.env.host = Some(LINUX.into());
    again.body = json!({"id":pass});
    let gate = f.memory.gate(&format!("get:{}", key(pass)));
    let link = async {
        gate.reached().await;
        let mut linked = f.old.clone();
        linked["replaced"] = json!({"by":SECOND,"ready_run":f.run["id"]});
        f.save(&linked).await;
        gate.open();
    };
    let ask = f.site.worker.request(f.site.h.clone(), &again);
    let (got, ()) = tokio::join!(ask, link);
    assert!(got.is_err());
    assert_eq!(f.builds().await, 1);
    // Once it is there, that very one is the answer.
    let mut next = f.now(pass).await;
    next["id"] = SECOND.into();
    next["replaces"] = pass.into();
    next["status"] = "queued".into();
    next.as_object_mut().unwrap().remove("replaced");
    f.save(&next).await;
    let reply = f.site.worker.request(f.site.h.clone(), &again).await;
    assert_eq!(reply.unwrap().value.unwrap()["id"], SECOND);
    assert_eq!(f.builds().await, 2);
}

/// The lander marks the build in force. A is not run, its automatic retry B passes, and C
/// replaces B for its fence.
#[tokio::test(start_paused = true)]
async fn a_stop_follows_automatic_builds_and_no_retry_of_an_operator() {
    let f = Fenced::new(|_, _| {}).await;
    let h = f.site.h.as_ref();
    let lander = f.memory.connect("lander");
    let a = id(&f.old).to_owned();
    let mut first = f.old.clone();
    first["status"] = "not-run".into();
    let build = |id: &str, more: Value| {
        let mut r = f.old.clone();
        r["id"] = id.into();
        for (k, v) in more.as_object().unwrap() {
            r[k] = v.clone();
        }
        r
    };
    let link = json!({"by":THIRD,"ready_run":f.run["id"]});
    let after = build(THIRD, json!({"status":"queued","replaces":SECOND}));
    f.save(&first).await;
    for (automatic, marked, stops) in [
        (true, SECOND, true),
        (true, a.as_str(), true),
        (false, SECOND, true),
        (false, a.as_str(), false),
    ] {
        let mut b = build(SECOND, json!({"again_of":a,"replaced":link}));
        if automatic {
            b["automatic_retry"] = true.into();
        }
        f.save(&b).await;
        f.save(&after).await;
        let name = format!("doc.lander.cancel.{marked}");
        let mark = json!({"id":marked,"reason":format!("ended: replaced by {}", "a".repeat(40))});
        let revision = lander.doc_create(&name, mark).await.unwrap();
        for r in [&b, &after] {
            let reason = cancel::reason(h, r).await.unwrap();
            assert_eq!(reason.is_some(), stops, "{automatic} {marked}");
        }
        lander.doc_delete(&name, revision).await.unwrap();
        assert!(cancel::reason(h, &after).await.unwrap().is_none());
    }
}

fn decision(action: &str, seq: u64) -> Message {
    let issue = json!({"repo":"demo","issue":72});
    let event = json!({"env":{"id":format!("decision-{seq}"),"kind":"evt.coordinator.decision",
        "v":2,"time":"20261228T052000Z","sender":"coordinator","about":issue},
        "body":{"action":action,"state":"applied"}});
    Message::decode(
        &serde_json::to_vec(&event).unwrap(),
        hgl_ai_kit::Place::new("EVT", seq),
    )
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_task_that_was_opened_again_ends_again() {
    let f = Fenced::new(|old, _| old["asked"]["request"]["body"]["life"] = 100.into()).await;
    let (h, worker) = (&f.site.h, &f.site.worker);
    let over = async || worker.task_over(h.as_ref(), &f.old).await.unwrap();
    assert!(!over().await);
    // The end of its first life, whose cleanup is done.
    worker
        .handle(h.clone(), &decision("closed", 50))
        .await
        .unwrap();
    let place = format!("doc.builder.retire.{LINUX}.demo.72");
    let mut row = h.doc_get(&place).await.unwrap().unwrap().value;
    row["done"] = true.into();
    owner::replace(h.as_ref(), &place, row).await.unwrap();
    assert!(!over().await);
    let by = f.link().await;
    worker
        .handle(h.clone(), &decision("closed", 150))
        .await
        .unwrap();
    // An older event that comes again changes nothing.
    worker
        .handle(h.clone(), &decision("closed", 50))
        .await
        .unwrap();
    assert!(over().await);
    offer(&f.memory, LINUX, json!(["demo"]), 0).await;
    assert!(f.rebuild(&f.run).await.unwrap());
    assert!(!f.has(&by).await);
}

/// Changes a pass and its fence.
type Change = fn(&mut Value, &mut Value);

/// Each of these is no whole automatic release run of that pass, or not its last answer.
#[tokio::test(start_paused = true)]
async fn a_fence_that_is_not_of_the_whole_release_replaces_nothing() {
    let cases: [(&str, Change); 11] = [
        ("trigger", |_, run| {
            run["asked"]["event"]["worktree_trigger"] = "nightly".into()
        }),
        ("times", |_, run| run["asked"]["event"]["times"] = 2.into()),
        ("own trigger", |_, run| {
            run["worktree_trigger"] = "nightly".into()
        }),
        ("own times", |_, run| run["times"] = 2.into()),
        ("not full", |_, run| run["full"] = false.into()),
        ("run contract", |_, run| run["executor"] = 1.into()),
        ("build contract", |old, _| old["started_at"] = "now".into()),
        ("task", |old, _| {
            old["asked"]["request"]["env"]["about"]["issue"] = 73.into()
        }),
        ("record of another task", |old, _| old["issue"] = 73.into()),
        ("other repository", |old, _| {
            old["asked"]["request"]["env"]["about"]["repo"] = "other".into()
        }),
        ("without", |old, _| old["without"] = "pack".into()),
    ];
    let whole = Fenced::new(|_, _| {}).await;
    whole.link().await;
    for (what, change) in cases {
        let f = Fenced::new(change).await;
        assert!(f.rebuild(&f.run).await.unwrap(), "{what}");
        assert_eq!(f.now(id(&f.old)).await, f.old, "{what}");
    }
    for status in ["pass", "fail", "running"] {
        let f = Fenced::new(|_, _| {}).await;
        let mut counts = f.run.clone();
        counts["id"] = THIRD.into();
        counts["status"] = status.into();
        counts.as_object_mut().unwrap().remove("ready_rebuild");
        f.fence(&counts).await;
        assert!(f.rebuild(&f.run).await.unwrap(), "{status}");
        assert_eq!(f.now(id(&f.old)).await, f.old, "{status}");
    }
    // Work that is not of this unit.
    let f = Fenced::new(|_, _| {}).await;
    let (old, run) = borrower(&f);
    let mut source = f.old.clone();
    source["unit"] = "other".into();
    f.save(&source).await;
    f.save(&old).await;
    f.fence(&run).await;
    assert!(f.rebuild(&run).await.unwrap());
    assert_eq!(f.now(id(&old)).await, old);
}

/// A kit pass names a host on the ask that is no pin. An asker's own is one.
#[tokio::test(start_paused = true)]
async fn a_fence_counts_for_an_ask_that_the_kit_passed() {
    for passed in [true, false] {
        let f = Fenced::new(|old, _| old["asked"]["request"]["env"]["host"] = MAC.into()).await;
        let ask = &f.old["asked"]["request"];
        let m = Message::decode(
            &serde_json::to_vec(ask).unwrap(),
            hgl_ai_kit::Place::new("REQ", 1),
        )
        .unwrap();
        if !passed {
            assert!(f.rebuild(&f.run).await.unwrap());
            assert_eq!(f.now(id(&f.old)).await, f.old);
            continue;
        }
        give(f.site.h.as_ref(), &m, MAC, true, 0).await;
        let by = f.link().await;
        enable(&f.site);
        offer(&f.memory, LINUX, json!(["demo"]), 0).await;
        let (got, _) = tokio::join!(f.rebuild(&f.run), answer(&f.memory, LINUX));
        assert!(got.unwrap());
        assert_eq!(f.now(&by).await["asked"], f.old["asked"]);
    }
}
