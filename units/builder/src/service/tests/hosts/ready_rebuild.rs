//! The rebuild of a placed Ready whose tester fenced its automatic run.
use super::ready_placement::{answer, either, enable, give, offer, setup};
use super::*;

mod budget;

const RUNS: &str = "doc.tester.run.";

struct Fenced {
    memory: MemoryHub,
    /// The builder that rebuilds. The pass is of the other one.
    site: Site,
    old: Value,
    run: Value,
    clock: ScriptedClock,
    busy: Option<queue::Hold>,
}

fn id(r: &Value) -> &str {
    r["id"].as_str().unwrap()
}

impl Fenced {
    /// The pass and its fence, as `change` leaves them.
    async fn new(change: impl FnOnce(&mut Value, &mut Value)) -> Self {
        let (memory, clock) = setup();
        let site = Site::new(&memory, LINUX).await;
        let mut old: Value = serde_json::from_str(include_str!("../../../../../../contracts/builder/doc.builder.build.v2.examples/ok/ready-replaced-after-absence.json")).unwrap();
        old.as_object_mut().unwrap().remove("replaced");
        let mut run: Value = serde_json::from_str(include_str!("../../../../../../contracts/tester/doc.tester.run.v2.examples/ok/ready-fenced-after-absence.json")).unwrap();
        change(&mut old, &mut run);
        // No build starts by itself here.
        site.worker.admit();
        let busy = site.worker.slots.acquire().await.ok();
        let all = Self {
            memory,
            site,
            old,
            run,
            clock,
            busy,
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

    /// Another run of the same start.
    fn other_run(&self, status: &str) -> Value {
        let mut other = self.run.clone();
        other["id"] = THIRD.into();
        other["status"] = status.into();
        other.as_object_mut().unwrap().remove("ready_rebuild");
        other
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

#[tokio::test(start_paused = true)]
async fn a_failed_successor_create_returns_to_placement() {
    let f = Fenced::new(|_, _| {}).await;
    let by = f.link().await;
    offer(&f.memory, LINUX, json!(["demo"]), 0).await;
    let cut = Faulty::at(&f.site.h, "create", &key(&by), Fault::Away, 1);
    let name = format!("{RUNS}{}", id(&f.run));
    let attempt = f.site.worker.rebuild_ready(&cut, &name);
    let (result, _) = tokio::join!(attempt, answer(&f.memory, LINUX));
    assert!(is_away(&result.unwrap_err()));
    assert!(!f.has(&by).await);

    f.site.control("draining").await;
    assert!(!f.rebuild(&f.run).await.unwrap());
    assert!(!f.has(&by).await);
    let peer = Site::new(&f.memory, MAC).await;
    peer.worker.admit();
    let _busy = peer.worker.slots.acquire().await.unwrap();
    offer(&f.memory, MAC, json!(["demo"]), 0).await;
    let (result, _) = tokio::join!(
        peer.worker.rebuild_ready(&peer.h, &name),
        answer(&f.memory, MAC)
    );
    assert!(result.unwrap());
    assert_eq!(f.now(&by).await["host"], MAC);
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
    // Nor is it taken from that one at the next start.
    let again = Site::new(&g.memory, LINUX).await;
    again.worker.admit();
    let _busy = again.worker.slots.acquire().await.unwrap();
    let gate = g.memory.gate(&format!("get:doc.builder.control.{LINUX}"));
    again.worker.dispatch(again.h.clone(), by.clone());
    gate.reached().await;
    assert_eq!(g.now(&by).await, row);
}

/// A landing claims an ID before it has a record, and can end it without a builder. An ID
/// that is held gives way to neither, and the landing builds under another one.
#[tokio::test(start_paused = true)]
async fn a_landing_takes_no_id_that_is_held() {
    for runs in [true, false] {
        let f = Fenced::new(|_, _| {}).await;
        let (h, worker) = (&f.site.h, &f.site.worker);
        let event = json!({"env":{"id":"landed-1","kind":"evt.lander.landed","v":1,
            "time":"20261228T052000Z","sender":"lander","about":{"repo":"demo","issue":72}},
            "body":{"merge":{"resulting_main":"a".repeat(40)},
                "units":[{"unit":"demo","platforms":[if runs {"linux-x86_64"} else {"windows-x86_64"}]}]}});
        let landed = Message::decode(
            &serde_json::to_vec(&event).unwrap(),
            hgl_ai_kit::Place::new("EVT", 60),
        )
        .unwrap();
        let platform = if runs { "linux" } else { "windows" };
        let first = next_id(&landed, &format!("demo-{platform}-x86_64"));
        let other = json!({"replaces":f.old["id"],"again_of":null,"ask":"held"});
        assert!(ids::hold(h.as_ref(), &first, &other).await.unwrap());
        let mut builds = Vec::new();
        for _ in 0..2 {
            worker.handle(h.clone(), &landed).await.unwrap();
            assert!(
                h.doc_get(&landing::claim_doc(&first))
                    .await
                    .unwrap()
                    .is_none()
            );
            let row = h
                .doc_get(&format!("doc.builder.retire.{LINUX}.demo.72"))
                .await;
            builds.push(row.unwrap().unwrap().value["landings"][0]["builds"].clone());
            // The holder has its build by the time that the landing is delivered again.
            assert_eq!(f.has(&first).await, builds.len() == 2);
            let mut held = f.old.clone();
            held["id"] = first.clone().into();
            held["asked"]["request"]["env"]["id"] = "held".into();
            f.save(&held).await;
        }
        assert_eq!(builds[0], builds[1]);
        let made = f.now(builds[0][0].as_str().unwrap()).await;
        assert_eq!(made["status"], if runs { "queued" } else { "not-run" });
        // One that is there before stays, also as a claim alone.
        assert!(!ids::hold(h.as_ref(), id(&made), &other).await.unwrap());
        h.doc_create(&landing::claim_doc(THIRD), json!({}))
            .await
            .unwrap();
        assert!(!ids::hold(h.as_ref(), THIRD, &other).await.unwrap());
        assert!(!ids::is_kept(h.as_ref(), THIRD).await.unwrap());
    }
}

/// A stop between the note and its proof: a build that gets the ID meanwhile keeps it.
#[tokio::test(start_paused = true)]
async fn an_id_that_was_only_wanted_gives_way_to_a_build() {
    let f = Fenced::new(|_, _| {}).await;
    let (h, worker) = (&f.site.h, &f.site.worker);
    let other = json!({"replaces":f.old["id"],"again_of":null,"ask":"held"});
    let gate = f.memory.gate(&format!("put:doc.builder.reserved.{SECOND}"));
    let mut ask = either();
    ask.body["id"] = SECOND.into();
    let row = worker.initial(h.as_ref(), SECOND, json!({"request":ask.to_json()}));
    let build = async {
        gate.reached().await;
        worker.submit(h.clone(), row).await.unwrap();
        gate.open();
    };
    let (held, ()) = tokio::join!(ids::hold(h.as_ref(), SECOND, &other), build);
    assert!(!held.unwrap());
    assert!(f.has(SECOND).await);
    assert!(!ids::is_kept(h.as_ref(), SECOND).await.unwrap());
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
        let other = json!({"replaces":f.old["id"],"again_of":null,"ask":"other"});
        assert!(ids::hold(h.as_ref(), SECOND, &other).await.unwrap());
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
        // That one may still end without a result.
        assert!(!f.rebuild(&run).await.unwrap());
        made["status"] = "pass".into();
        f.save(&made).await;
        assert!(f.rebuild(&run).await.unwrap());
        assert_eq!(f.builds().await, 3);
    }
}

/// The pass and its run were on the host of `Fenced::site`.
fn here(old: &mut Value, run: &mut Value) {
    run["builder"] = LINUX.into();
    for r in [old, run] {
        r["host"] = LINUX.into();
        r["platform"] = "linux".into();
        r["arch"] = "x86_64".into();
    }
}

/// `f` with a borrower of its work, on the same host, and the fence of its run.
async fn borrowed_here() -> (Fenced, Value, Value) {
    let f = Fenced::new(here).await;
    let (mut old, run) = borrower(&f);
    old["reused"]["host"] = LINUX.into();
    f.save(&old).await;
    f.fence(&run).await;
    (f, old, run)
}

fn fresh_ask(build: &str) -> Message {
    let mut m = placement::gate();
    m.env.id = format!("fresh-{build}");
    m.body = json!({"way":"fresh","reason":"look again","item":{"id":build}});
    m
}

/// The operator's `fresh` of `build`.
async fn fresh(f: &Fenced, build: &str) -> Result<Value> {
    let m = fresh_ask(build);
    let ov = serde_json::from_value(m.body.clone()).unwrap();
    let change = f.site.worker.way(f.site.h.clone(), &m, &ov).await?;
    Ok(change.after.unwrap())
}

/// Its rebuild answers the ask of a borrower that has one. Before that, a `fresh` that names
/// the borrower says so there first, and then the fence is over.
#[tokio::test(start_paused = true)]
async fn a_fresh_build_that_names_a_borrower_and_its_rebuild_never_both_answer() {
    let (f, old, run) = borrowed_here().await;
    assert!(f.rebuild(&run).await.is_err());
    let by = f.now(id(&old)).await["replaced"]["by"].clone();
    offer(&f.memory, LINUX, json!(["demo"]), 0).await;
    let refused = fresh(&f, id(&old)).await.unwrap_err().to_string();
    assert!(refused.contains(by.as_str().unwrap()), "{refused}");
    assert!(f.now(id(&f.old)).await["replaced"].is_null());
    let (got, _) = tokio::join!(f.rebuild(&run), answer(&f.memory, LINUX));
    assert!(got.unwrap());
    assert!(f.has(by.as_str().unwrap()).await);
    assert_eq!(f.builds().await, 3);

    let (f, old, run) = borrowed_here().await;
    offer(&f.memory, LINUX, json!(["demo"]), 0).await;
    let gate = f.memory.gate(&format!("put:{}", key(id(&f.old))));
    let fence = async {
        gate.reached().await;
        assert!(!f.rebuild(&run).await.unwrap());
        gate.open();
    };
    let (made, ()) = tokio::join!(fresh(&f, id(&old)), fence);
    let made = made.unwrap()["id"].clone();
    assert!(f.rebuild(&run).await.unwrap());
    let own = f.now(id(&old)).await;
    assert_eq!(own["replaced"]["by"], made);
    assert!(own["replaced"]["ready_run"].is_null());
    assert_eq!(f.now(made.as_str().unwrap()).await["asked"], old["asked"]);
    assert_eq!(f.builds().await, 3);
}

#[tokio::test(start_paused = true)]
async fn takeover_between_borrower_and_source_marks_allows_only_one_answer() {
    for fence in [true, false] {
        let (f, old, run) = borrowed_here().await;
        offer(&f.memory, LINUX, json!(["demo"]), 0).await;
        let mark = f.memory.gate(&format!("put:{}", key(id(&f.old))));
        let takeover = async {
            mark.reached().await;
            assert!(f.now(id(&old)).await["freshening"].is_string());
            let next = Site::new(&f.memory, LINUX).await;
            next.worker.reconcile_runs(next.h.clone()).await.unwrap();
            if fence {
                let name = format!("{RUNS}{}", id(&run));
                assert!(!next.worker.rebuild_ready(&next.h, &name).await.unwrap());
                assert_eq!(f.now(id(&old)).await["replaced"]["ready_run"], run["id"]);
            }
            mark.open();
        };
        let (made, ()) = tokio::join!(fresh(&f, id(&old)), takeover);
        let source = f.now(id(&f.old)).await;
        let borrower = f.now(id(&old)).await;
        assert!(borrower["freshening"].is_null());
        if fence {
            made.unwrap_err();
            assert!(source["replaced"].is_null());
            assert_eq!(borrower["replaced"]["ready_run"], run["id"]);
        } else {
            assert_eq!(source["replaced"]["by"], made.unwrap()["id"]);
            assert_eq!(borrower["replaced"], source["replaced"]);
        }
    }
}

/// `fresh` of the work and the link of a borrower are writes of two records. Whichever comes
/// first, the borrower's ask gets one build.
#[tokio::test(start_paused = true)]
async fn a_fresh_build_of_the_work_and_the_link_of_a_borrower_meet_at_its_record() {
    for paused in ["link", "fresh", "none"] {
        let (f, old, run) = borrowed_here().await;
        let link = async || {
            assert!(f.rebuild(&run).await.is_err());
            f.now(id(&old)).await["replaced"]["by"].clone()
        };
        let linked = if paused == "none" {
            link().await
        } else {
            Value::Null
        };
        offer(&f.memory, LINUX, json!(["demo"]), 0).await;
        let gate = f.memory.gate(&format!("put:{}", key(id(&old))));
        let made = match paused {
            // It has looked at the work, and is about to write.
            "link" => {
                let overtaken = async {
                    gate.reached().await;
                    let made = fresh(&f, id(&f.old)).await.unwrap();
                    gate.open();
                    made
                };
                let (got, made) = tokio::join!(f.rebuild(&run), overtaken);
                assert!(!got.unwrap());
                made
            }
            // It has replaced the work, and is about to answer the borrower.
            "fresh" => {
                let overtaken = async {
                    gate.reached().await;
                    assert!(f.rebuild(&run).await.unwrap());
                    gate.open();
                };
                tokio::join!(fresh(&f, id(&f.old)), overtaken).0.unwrap()
            }
            _ => fresh(&f, id(&f.old)).await.unwrap(),
        };
        let answers = made["answers"].as_array().unwrap();
        assert_eq!((answers.len(), &made["again"]), (1, &json!([])), "{paused}");
        let own = f.now(id(&old)).await;
        assert_eq!(own["replaced"]["by"], linked, "{paused}");
        if paused == "none" {
            assert_eq!(answers[0], linked);
            continue;
        }
        assert!(own["replaced"].is_null(), "{paused}");
        let row = f.now(answers[0].as_str().unwrap()).await;
        assert_eq!(row["asked"], old["asked"], "{paused}");
        assert!(f.rebuild(&run).await.unwrap(), "{paused}");
    }
}

/// A `fresh` of the borrower stopped after its first write. The next one goes on from there,
/// unless the work has got a rebuild of its own, which `fresh` cannot replace.
#[tokio::test(start_paused = true)]
async fn a_fresh_build_that_stopped_halfway_strands_no_ask() {
    for goes_on in [true, false] {
        let (f, mut old, run) = borrowed_here().await;
        old["freshening"] = "stopped".into();
        f.save(&old).await;
        assert!(!f.rebuild(&run).await.unwrap());
        if goes_on {
            offer(&f.memory, LINUX, json!(["demo"]), 0).await;
            let made = fresh(&f, id(&old)).await.unwrap()["id"].clone();
            for r in [&old, &f.old] {
                assert_eq!(f.now(id(r)).await["replaced"]["by"], made);
            }
            assert!(f.rebuild(&run).await.unwrap());
            continue;
        }
        f.link().await;
        assert!(fresh(&f, id(&old)).await.is_err());
        assert!(f.rebuild(&run).await.is_err());
        let own = f.now(id(&old)).await;
        assert_eq!(own["replaced"]["ready_run"], run["id"]);
        assert!(own["replaced"]["override"].is_null());
        assert!(own["freshening"].is_null());
    }
}

/// The asker follows only a proved rebuild, so nothing else is started or named as one.
#[tokio::test(start_paused = true)]
async fn a_linked_build_counts_only_as_the_proved_rebuild() {
    let f = Fenced::new(here).await;
    let by = f.link().await;
    let mut good = f.old.clone();
    good["id"] = by.clone().into();
    good["replaces"] = f.old["id"].clone();
    good["status"] = "queued".into();
    let mut again = either();
    again.env.kind = "req.builder.again".into();
    again.env.host = Some(LINUX.into());
    again.body = json!({"id":f.old["id"]});
    let named = async || f.site.worker.request(f.site.h.clone(), &again).await;
    f.site.worker.admit();
    let cases: [(&str, Value, bool); 9] = [
        ("head", json!("c".repeat(40)), false),
        ("unit", json!("other"), false),
        ("issue", json!(73), false),
        (
            "notify_parts",
            json!({"kind":"worker","role":"impl","repo":"demo","issue":73}),
            false,
        ),
        ("platform", json!("windows"), false),
        ("arch", json!("riscv64"), false),
        ("ready_placement", Value::Null, false),
        // The contract does not take it.
        ("ready_placement", json!(""), false),
        ("arch", json!("x86_64"), true),
    ];
    for (k, v, counts) in cases {
        let mut next = good.clone();
        next[k] = v;
        if next[k].is_null() {
            next.as_object_mut().unwrap().remove(k);
        }
        f.save(&next).await;
        assert_eq!(named().await.is_ok(), counts, "{k}");
        assert_eq!(f.rebuild(&f.run).await.is_ok(), counts, "{k}");
        let started = !f.site.worker.active.lock().unwrap().is_empty();
        assert_eq!(started, counts, "{k}");
    }
    let mut other = f.run.clone();
    other["builder"] = MAC.into();
    f.fence(&other).await;
    assert!(named().await.is_err());
}

/// A link that also names a `fresh` is no fence for the asker: it names, makes and starts
/// nothing, with a record of the successor or without one.
#[tokio::test(start_paused = true)]
async fn a_link_with_an_override_too_is_no_link_of_a_fence() {
    for saved in [true, false] {
        let f = Fenced::new(here).await;
        let by = f.link().await;
        let mut old = f.now(id(&f.old)).await;
        let mut next = f.old.clone();
        next["id"] = by.clone().into();
        next["replaces"] = f.old["id"].clone();
        next["status"] = "queued".into();
        if saved {
            f.save(&next).await;
        }
        f.site.worker.admit();
        offer(&f.memory, LINUX, json!(["demo"]), 0).await;
        old["replaced"]["override"] = "fresh".into();
        f.save(&old).await;
        assert!(f.rebuild(&f.run).await.unwrap());
        assert_eq!(f.has(&by).await, saved);
        assert!(f.site.worker.active.lock().unwrap().is_empty());
        let worker = &f.site.worker;
        let linked = worker.linked(f.site.h.as_ref(), &old).await;
        assert!(linked.is_err());
        let why = worker.stopped(f.site.h.as_ref(), &mut next).await.unwrap();
        assert_eq!(why.as_deref(), Some(rebuild::UNPROVEN));
        // The same without the override is the whole proof.
        old["replaced"].as_object_mut().unwrap().remove("override");
        f.save(&old).await;
        let why = worker.stopped(f.site.h.as_ref(), &mut next).await.unwrap();
        assert!(why.is_none());
    }
}

/// The fence wins right after the retry has read a pass.
#[tokio::test(start_paused = true)]
async fn a_retry_that_the_link_overtakes_makes_no_second_successor() {
    let f = Fenced::new(here).await;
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

#[tokio::test(start_paused = true)]
async fn a_task_that_was_opened_again_ends_again() {
    let f = Fenced::new(|old, _| old["asked"]["request"]["body"]["life"] = 100.into()).await;
    let (h, worker) = (&f.site.h, &f.site.worker);
    ended_once((&f.memory, h.as_ref()), ("demo", 72)).await;
    let closed = async |seq| {
        let at = (&f.memory, h.as_ref());
        decided(at, "closed", ("demo", 72), seq).await
    };
    let over = async || worker.task_over(h.as_ref(), &f.old).await.unwrap();
    assert!(!over().await);
    // The end of a former life, whose cleanup is done.
    worker.handle(h.clone(), &closed(50).await).await.unwrap();
    let place = format!("doc.builder.retire.{LINUX}.demo.72");
    let mut row = h.doc_get(&place).await.unwrap().unwrap().value;
    row["done"] = true.into();
    owner::replace(h.as_ref(), &place, row).await.unwrap();
    assert!(!over().await);
    let by = f.link().await;
    worker.handle(h.clone(), &closed(150).await).await.unwrap();
    // An older event that comes again changes nothing.
    worker.handle(h.clone(), &closed(50).await).await.unwrap();
    assert!(over().await);
    offer(&f.memory, LINUX, json!(["demo"]), 0).await;
    assert!(f.rebuild(&f.run).await.unwrap());
    assert!(!f.has(&by).await);
}

/// The stop of the build in force names the pass, and a second end of a task has no cleanup
/// to stop its builds. Both can come while the rebuild waits for its turn.
#[tokio::test(start_paused = true)]
async fn a_rebuild_looks_again_for_a_stop_after_the_wait_for_its_turn() {
    for how in ["cancel", "closed"] {
        let mut f = Fenced::new(|old, run| {
            here(old, run);
            old["asked"]["request"]["body"]["life"] = 100.into();
        })
        .await;
        let by = f.link().await;
        let (h, worker) = (&f.site.h, &f.site.worker);
        let mut next = f.old.clone();
        next["id"] = by.clone().into();
        next["replaces"] = f.old["id"].clone();
        next["status"] = "queued".into();
        next["steps"] = json!([]);
        f.save(&next).await;
        // Its first look is over once it asks for its turn.
        let gate = f.memory.gate(&format!("get:doc.builder.control.{LINUX}"));
        worker.dispatch(h.clone(), by.clone());
        gate.reached().await;
        if how == "cancel" {
            let lander = f.memory.connect("lander");
            let pass = id(&f.old);
            let mark = json!({"id":pass,"reason":format!("ended: replaced by {}", "a".repeat(40))});
            let name = format!("doc.lander.cancel.{pass}");
            lander.doc_create(&name, mark).await.unwrap();
        } else {
            let at = (&f.memory, h.as_ref());
            ended_once(at, ("demo", 72)).await;
            let closed = decided(at, "closed", ("demo", 72), 150).await;
            worker.handle(h.clone(), &closed).await.unwrap();
        }
        gate.open();
        let mut rows = h.doc_watch(&key(&by)).await.unwrap();
        drop(f.busy.take());
        let row = loop {
            let row = rows.next().await.unwrap().unwrap().value;
            if !pending(&row) {
                break row;
            }
        };
        assert_eq!(row["status"], "not-run", "{how}: {row}");
        let why = row["reason"].as_str().unwrap();
        let wanted = if how == "cancel" {
            "replaced by"
        } else {
            crate::service::absent::TASK_OVER
        };
        assert!(why.contains(wanted), "{how}: {why}");
    }
}

/// The coordinator asks for a run again that was not run, and the tester fences that one.
#[tokio::test(start_paused = true)]
async fn the_fence_of_an_automatic_retry_counts_by_its_whole_chain() {
    let first = |f: &Fenced| {
        let mut first = f.other_run("not-run");
        for k in ["retry_of", "automatic_retry"] {
            first.as_object_mut().unwrap().remove(k);
        }
        first
    };
    let retry = |_: &mut Value, run: &mut Value| {
        run["retry_of"] = THIRD.into();
        run["automatic_retry"] = true.into();
    };
    let f = Fenced::new(retry).await;
    f.fence(&first(&f)).await;
    let by = f.link().await;
    offer(&f.memory, LINUX, json!(["demo"]), 0).await;
    let (got, _) = tokio::join!(f.rebuild(&f.run), answer(&f.memory, LINUX));
    assert!(got.unwrap());
    assert_eq!(f.now(&by).await["replaces"], f.old["id"]);

    let cases: [(&str, &str, Value); 6] = [
        ("none", "id", Value::Null),
        ("a result", "status", json!("fail")),
        ("another build", "build", json!(FIRST)),
        (
            "another start",
            "asked",
            json!({"event":{"kind":"evt.builder.built","build":FIRST}}),
        ),
        ("replaced", "replaced", json!({"by":FIRST})),
        ("a circle", "retry_of", json!(THIRD)),
    ];
    for (what, k, v) in cases {
        let f = Fenced::new(retry).await;
        if !v.is_null() {
            let mut before = first(&f);
            before[k] = v;
            f.fence(&before).await;
        }
        assert!(f.rebuild(&f.run).await.unwrap(), "{what}");
        assert_eq!(f.now(id(&f.old)).await, f.old, "{what}");
    }
}

/// A whole repository, whose agreed plan leaves out a step by its path.
fn planned(old: &mut Value, run: &mut Value) {
    let plan = json!([{"name":"test"},{"name":"docs-links","selection":"unrelated"}]);
    let body = &mut old["asked"]["request"]["body"];
    for k in ["platform", "arch", "ready_alternatives"] {
        body.as_object_mut().unwrap().remove(k);
    }
    body["unit"] = "repository".into();
    old["compared"] = "2b4d6f8091a3b5c7d9e1f3a5b7c9d0e2f4a6b8ca".into();
    run["asked"]["event"]["unit"] = "repository".into();
    run["full"] = false.into();
    for r in [old, run] {
        r["unit"] = "repository".into();
        r["test_plan"] = plan.clone();
    }
}

#[tokio::test(start_paused = true)]
async fn a_fence_counts_for_a_plan_that_leaves_out_a_step_by_its_path() {
    let f = Fenced::new(planned).await;
    f.link().await;
    // The tester lists the same steps in its own order.
    let f = Fenced::new(|old, run| {
        planned(old, run);
        run["test_plan"].as_array_mut().unwrap().reverse();
    })
    .await;
    f.link().await;
    let cases: [(&str, Change); 4] = [
        ("full", |_, run| run["full"] = true.into()),
        ("another plan", |_, run| {
            run["test_plan"][0]["selection"] = "unrelated".into()
        }),
        ("no plan", |old, _| {
            old.as_object_mut().unwrap().remove("test_plan");
        }),
        ("no comparison", |old, _| {
            old.as_object_mut().unwrap().remove("compared");
        }),
    ];
    for (what, change) in cases {
        let f = Fenced::new(|old, run| {
            planned(old, run);
            change(old, run);
        })
        .await;
        assert!(f.rebuild(&f.run).await.unwrap(), "{what}");
        assert_eq!(f.now(id(&f.old)).await, f.old, "{what}");
    }
}

/// Another build may answer the ask, and ends without a result. Nothing but its end tells
/// the watcher, and it is no fence.
#[tokio::test(start_paused = true)]
async fn a_fence_outlasts_other_work_that_ends_without_a_result() {
    for status in ["queued", "running"] {
        let f = Fenced::new(|_, _| {}).await;
        let mut other = f.old.clone();
        other["id"] = THIRD.into();
        other["status"] = status.into();
        f.save(&other).await;
        offer(&f.memory, LINUX, json!(["demo"]), 0).await;
        assert!(!f.rebuild(&f.run).await.unwrap());
        assert_eq!(f.now(id(&f.old)).await, f.old);
        let look = f.memory.gate(&format!("get:{}", key(id(&f.old))));
        let ends = async {
            look.reached().await;
            look.open();
            // The watcher runs to its next wait.
            tokio::task::yield_now().await;
            other["status"] = "not-run".into();
            f.save(&other).await;
            let mut rows = f.site.h.doc_watch(&key(id(&f.old))).await.unwrap();
            f.clock.advance(chrono::Duration::seconds(31));
            loop {
                let old = rows.next().await.unwrap().unwrap().value;
                if !old["replaced"].is_null() {
                    break old;
                }
            }
        };
        let choice = async {
            answer(&f.memory, LINUX).await;
            std::future::pending::<()>().await;
        };
        let old = tokio::select! {
            old = ends => old,
            () = f.site.worker.follow_fences(&f.site.h) => unreachable!(),
            () = choice => unreachable!(),
        };
        assert_eq!(old["replaced"]["ready_run"], f.run["id"]);
    }
}

/// Changes a pass and its fence.
type Change = fn(&mut Value, &mut Value);

/// What the asker and the tester hold against the ask, beyond one record.
const OTHER_SCOPE: [(&str, Change); 10] = [
    ("ask of the run", |_, run| {
        run["about"] = json!({"repo":"demo","issue":72,"ask":"different"})
    }),
    ("number for a former run", |_, run| {
        run["retry_of"] = 7.into()
    }),
    ("object for a former run", |_, run| {
        run["retry_of"] = json!({"id":THIRD})
    }),
    ("times of the build", |old, _| {
        old["test"]["times"] = 2.into()
    }),
    ("times of the ask", |old, _| {
        old["asked"]["request"]["body"]["test"]["times"] = 2.into()
    }),
    ("steps of the build", |old, _| {
        old["test"]["steps"] = json!(["lint"])
    }),
    ("task of the run", |_, run| {
        run["about"] = json!({"repo":"demo","issue":73})
    }),
    ("repository of the run", |_, run| {
        run["about"] = json!({"repo":"other","issue":72})
    }),
    ("commit of the run", |_, run| {
        run["about"] = json!({"repo":"demo","issue":72,"head":"b".repeat(40)})
    }),
    ("files elsewhere", |old, _| {
        old["reused"] = json!({"from":old["id"],"host":LINUX,"how":"pass"})
    }),
];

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
    for (what, change) in cases.into_iter().chain(OTHER_SCOPE) {
        let f = Fenced::new(change).await;
        assert!(f.rebuild(&f.run).await.unwrap(), "{what}");
        assert_eq!(f.now(id(&f.old)).await, f.old, "{what}");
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

/// The fence voids each run of its ask and build, whatever that one says or may still say, so
/// none of them stands in the way of the rebuild. The result of another build does.
#[tokio::test(start_paused = true)]
async fn no_other_run_of_the_same_start_ends_or_delays_a_fence() {
    for status in ["pass", "fail", "queued", "running", "not-run"] {
        for told in [Value::Null, json!(true)] {
            let f = Fenced::new(|_, _| {}).await;
            let mut other = f.other_run(status);
            other["published"] = told;
            other["retry_of"] = "20261228-040000-6509cc".into();
            f.fence(&other).await;
            let by = f.link().await;
            offer(&f.memory, LINUX, json!(["demo"]), 0).await;
            let (got, _) = tokio::join!(f.rebuild(&f.run), answer(&f.memory, LINUX));
            assert!(got.unwrap(), "{status}");
            assert_eq!(f.now(&by).await["replaces"], f.old["id"], "{status}");
        }
    }
    for status in ["pass", "fail"] {
        let f = Fenced::new(|_, _| {}).await;
        let mut other = f.old.clone();
        other["id"] = THIRD.into();
        other["status"] = status.into();
        f.save(&other).await;
        assert!(f.rebuild(&f.run).await.unwrap(), "{status}");
        assert_eq!(f.now(id(&f.old)).await, f.old, "{status}");
    }
}

/// An operator can run any tests on the pass. They answer that request, not the Ready.
#[tokio::test(start_paused = true)]
async fn a_direct_run_on_the_pass_does_not_end_its_fence() {
    for status in ["running", "pass", "fail"] {
        let f = Fenced::new(|_, _| {}).await;
        let mut nightly = f.other_run(status);
        nightly["worktree_trigger"] = "nightly".into();
        nightly["asked"] = json!({"request":{"env":{"id":"nightly","kind":"req.tester.run","v":1,
            "sender":"operator","time":"20261228T051400Z"},"body":{"id":THIRD,"kind":"release",
            "build":f.old["id"],"worktree_trigger":"nightly"}}});
        f.fence(&nightly).await;
        f.link().await;
    }
}

/// The record can come into the queue past the watch, as from an earlier start.
#[tokio::test(start_paused = true)]
async fn no_start_runs_a_linked_build_without_its_proof() {
    for how in ["restart", "adoption", "run"] {
        let mut f = Fenced::new(here).await;
        let by = f.link().await;
        let mut next = f.old.clone();
        next["id"] = by.clone().into();
        next["replaces"] = f.old["id"].clone();
        next["status"] = "queued".into();
        next["steps"] = json!([]);
        let (h, worker) = (f.site.h.clone(), f.site.worker.clone());
        // The whole proof lets it start, but for its turn.
        f.save(&next).await;
        assert!(
            worker
                .stopped(h.as_ref(), &mut next)
                .await
                .unwrap()
                .is_none()
        );
        if how == "run" {
            let mut other = f.run.clone();
            other["ready_rebuild"] = false.into();
            f.fence(&other).await;
        } else {
            next.as_object_mut().unwrap().remove("ready_placement");
        }
        f.save(&next).await;
        drop(f.busy.take());
        match how {
            "adoption" => worker.adopt(&h).await.unwrap(),
            _ => worker.reconcile_runs(h.clone()).await.unwrap(),
        }
        worker.drained().await;
        let row = f.now(&by).await;
        assert_eq!(row["status"], "not-run", "{how}: {row}");
        assert_eq!(row["reason"], rebuild::UNPROVEN, "{how}");
    }
}

/// The asker follows a retry only through the rebuild that the pass names, so a retry needs the
/// proof of that one, whoever asks for it.
#[tokio::test(start_paused = true)]
async fn a_retry_of_a_linked_build_starts_only_by_the_proof_of_that_one() {
    for sender in ["bridge.host-a", "coordinator"] {
        for (what, proved) in [
            ("proved", true),
            ("no pair", false),
            ("an empty pair", false),
            ("a copy", false),
            ("another pass", false),
            ("no fence", false),
            ("unrelated", false),
            ("a circle", false),
        ] {
            let f = Fenced::new(here).await;
            let by = f.link().await;
            let mut next = f.old.clone();
            next["id"] = by.clone().into();
            next["replaces"] = f.old["id"].clone();
            next["status"] = "not-run".into();
            next["published"] = true.into();
            next["steps"] = json!([]);
            if what == "no pair" {
                next.as_object_mut().unwrap().remove("ready_placement");
            }
            if what == "an empty pair" {
                next["ready_placement"] = "".into();
            }
            f.save(&next).await;
            enable(&f.site);
            f.site.worker.admit();
            offer(&f.memory, LINUX, json!(["demo"]), 0).await;
            // The second one is a retry of a retry.
            let (h, worker) = (f.site.h.clone(), f.site.worker.clone());
            let mut of = by.clone();
            for n in 0..2 {
                let mut again = either();
                again.env.kind = "req.builder.again".into();
                again.env.id = format!("again-{n}");
                again.env.sender = sender.into();
                again.body = json!({"id":of});
                let reply = worker.request(h.clone(), &again).await.unwrap();
                of = reply.value.unwrap()["id"].as_str().unwrap().to_owned();
                let name = key(&of);
                let (got, _) =
                    tokio::join!(worker.place_accepted(&h, &name), answer(&f.memory, LINUX));
                assert!(got.unwrap(), "{what}");
                let mut row = f.now(&of).await;
                assert_eq!(row["replaces"], f.old["id"]);
                match what {
                    "no fence" => {
                        let mut other = f.run.clone();
                        other["ready_rebuild"] = false.into();
                        f.fence(&other).await;
                    }
                    "unrelated" => {
                        row.as_object_mut().unwrap().remove("again_of");
                    }
                    "a circle" => row["again_of"] = of.clone().into(),
                    // The rebuild has no record, and another key has what it would say.
                    "a copy" if n == 0 => {
                        let named = get(h.as_ref(), &by).await.unwrap();
                        h.doc_delete(&named.name, named.revision).await.unwrap();
                        owner::replace(h.as_ref(), &key(THIRD), next.clone())
                            .await
                            .unwrap();
                        row["again_of"] = THIRD.into();
                    }
                    _ => {}
                }
                f.save(&row).await;
                let pass = f.now(id(&f.old)).await;
                if what == "another pass" {
                    let mut other = f.old.clone();
                    other["id"] = THIRD.into();
                    owner::replace(h.as_ref(), &key(id(&f.old)), other)
                        .await
                        .unwrap();
                }
                let why = worker.stopped(h.as_ref(), &mut row).await.unwrap();
                f.save(&pass).await;
                let wanted = (!proved).then_some(rebuild::UNPROVEN);
                assert_eq!(why.as_deref(), wanted, "{what} {n} {sender}");
                row["status"] = "not-run".into();
                f.save(&row).await;
            }
        }
    }
}

/// The note on the borrower comes first. A refusal or a start takes it back where the work was
/// never replaced, and the fence goes on. Where only an answer was lost, nothing waits either.
#[tokio::test(start_paused = true)]
async fn a_fresh_build_that_is_refused_halfway_leaves_no_mark() {
    for how in ["refused", "restart", "lost", "first lost", "first refused"] {
        let (mut f, mut old, run) = borrowed_here().await;
        offer(&f.memory, LINUX, json!(["demo"]), 0).await;
        let (plain, source) = (f.site.h.clone(), key(id(&f.old)));
        match how {
            "restart" => {
                old["freshening"] = "stopped".into();
                f.save(&old).await;
                let next = Site::new(&f.memory, LINUX).await;
                next.worker.reconcile_runs(next.h.clone()).await.unwrap();
                offer(&f.memory, LINUX, json!(["demo"]), 0).await;
            }
            _ => {
                let fault = if how.ends_with("lost") {
                    Fault::Lost
                } else {
                    Fault::Away
                };
                let first = how.starts_with("first");
                let of = if first { key(id(&old)) } else { source };
                f.site.h = Faulty::at(&plain, "put", &of, fault, 1);
                let made = fresh(&f, id(&old)).await;
                f.site.h = plain;
                if how == "lost" {
                    let made = made.unwrap()["id"].clone();
                    for r in [&old, &f.old] {
                        assert_eq!(f.now(id(r)).await["replaced"]["by"], made);
                    }
                    continue;
                }
                made.unwrap_err();
            }
        }
        for r in [&old, &f.old] {
            let row = f.now(id(r)).await;
            assert!(row["replaced"].is_null(), "{how}");
            assert!(row["freshening"].is_null(), "{how}");
        }
        let (got, _) = tokio::join!(f.rebuild(&run), answer(&f.memory, LINUX));
        assert!(got.unwrap(), "{how}");
        assert_eq!(f.now(id(&old)).await["replaced"]["ready_run"], run["id"]);
    }
}

/// `replaced` is never cleared, and a tester that sees it keeps the verdict back for good. So
/// it is there only once the work is replaced, whatever the next write does.
#[tokio::test(start_paused = true)]
async fn a_fresh_build_replaces_a_borrower_for_its_readers_only_with_the_work() {
    for stands in [true, false] {
        let (f, old, run) = borrowed_here().await;
        offer(&f.memory, LINUX, json!(["demo"]), 0).await;
        let gate = f.memory.gate(&format!("put:{}", key(id(&f.old))));
        if !stands {
            // It comes to the gate and is refused behind it.
            f.memory.cut(&key(id(&f.old)), 0);
        }
        let reader = async {
            gate.reached().await;
            let row = f.now(id(&old)).await;
            assert!(row["replaced"].is_null());
            assert!(row["freshening"].is_string());
            assert!(!f.rebuild(&run).await.unwrap());
            gate.open();
        };
        let (made, ()) = tokio::join!(fresh(&f, id(&old)), reader);
        assert_eq!(made.is_ok(), stands);
        let row = f.now(id(&old)).await;
        assert!(row["freshening"].is_null());
        assert_eq!(row["replaced"].is_object(), stands);
    }
}

/// A start finds the note after the work was replaced. The replacement gets its last ID
/// first, as another build has taken the one that was saved.
#[tokio::test(start_paused = true)]
async fn a_start_makes_a_fresh_build_stand_for_the_borrower_too() {
    for taken in [false, true] {
        let (f, mut old, run) = borrowed_here().await;
        offer(&f.memory, LINUX, json!(["demo"]), 0).await;
        let mut next = f.old.clone();
        next["id"] = SECOND.into();
        next["replaces"] = f.old["id"].clone();
        next["status"] = "queued".into();
        let mut source = f.old.clone();
        source["replaced"] = json!({"by":SECOND,"override":"stopped"});
        source["replacement"] = next;
        f.save(&source).await;
        old["freshening"] = "stopped".into();
        f.save(&old).await;
        if taken {
            let mut other = f.old.clone();
            other["id"] = SECOND.into();
            other["asked"]["request"]["env"]["id"] = "another".into();
            f.save(&other).await;
        }
        let start = Site::new(&f.memory, LINUX).await;
        start.worker.admit();
        let _busy = start.worker.slots.acquire().await.unwrap();
        start.worker.reconcile_runs(start.h.clone()).await.unwrap();
        let by = f.now(id(&f.old)).await["replaced"]["by"].clone();
        assert_eq!(by != SECOND, taken);
        let row = f.now(id(&old)).await;
        assert_eq!(row["replaced"], json!({"by":by,"override":"stopped"}));
        assert!(row["freshening"].is_null());
        assert!(f.rebuild(&run).await.unwrap());
    }
}

/// The ID of a replacement is not reserved, and only its submission finds that another build
/// has it. Whatever write or answer is lost before that, the borrower never names that one.
#[tokio::test(start_paused = true)]
async fn a_borrower_never_names_another_build_as_its_replacement() {
    for how in ["lost", "not submitted", "kept"] {
        let (mut f, old, run) = borrowed_here().await;
        offer(&f.memory, LINUX, json!(["demo"]), 0).await;
        let taken = next_id(&fresh_ask(id(&old)), "fresh");
        let mut other = f.old.clone();
        other["id"] = taken.clone().into();
        other["asked"]["request"]["env"]["id"] = "another".into();
        other["published"] = true.into();
        let note = format!("doc.builder.reserved.{taken}");
        if how == "kept" {
            let kept = json!({"for":{"ask":"another"},"held":true});
            f.site.h.doc_create(&note, kept).await.unwrap();
        } else if how == "lost" {
            f.save(&other).await;
        }
        let (plain, source) = (f.site.h.clone(), key(id(&f.old)));
        if how == "lost" {
            // The work is replaced, and the answer to that is lost.
            f.site.h = Faulty::at(&plain, "put", &source, Fault::Lost, 1);
            let borrower = format!("put:{}", key(id(&old)));
            let (notes, settles) = (f.memory.gate(&borrower), f.memory.gate(&borrower));
            let reader = async {
                notes.reached().await;
                notes.open();
                settles.reached().await;
                // The next write comes only after the source has its last ID.
                assert_ne!(f.now(id(&f.old)).await["replaced"]["by"], taken);
                let row = f.now(id(&old)).await;
                assert!(row["replaced"].is_null());
                assert!(row["freshening"].is_string());
                settles.open();
            };
            let (made, ()) = tokio::join!(fresh(&f, id(&old)), reader);
            made.unwrap();
        } else {
            // It fails before it can find that the ID is taken.
            let (call, of) = match how {
                "kept" => ("get", note),
                _ => ("create", key(&taken)),
            };
            let (hit, failed) = tokio::sync::oneshot::channel();
            let hit = Mutex::new(Some(hit));
            f.site.h = Faulty::picked(&plain, move |op, name, _| {
                if op == call
                    && name == of
                    && let Some(hit) = hit.lock().unwrap().take()
                {
                    hit.send(()).unwrap();
                    return Fault::Away;
                }
                Fault::No
            });
            let mut submission = Box::pin(fresh(&f, id(&old)));
            tokio::select! {
                result = &mut submission => panic!("answered before recovery: {result:?}"),
                result = failed => result.unwrap(),
            }
            assert_eq!(f.now(id(&f.old)).await["replaced"]["by"], taken);
            let row = f.now(id(&old)).await;
            assert!(row["replaced"].is_null());
            assert!(row["freshening"].is_string());
            assert!(f.rebuild(&run).await.unwrap());
            if how == "not submitted" {
                f.save(&other).await;
            }
            f.clock.advance(
                chrono::Duration::from_std(f.site.worker.lane.cfg.waits.get().result_retry)
                    .unwrap(),
            );
            submission.await.unwrap();
        }
        let by = f.now(id(&f.old)).await["replaced"]["by"].clone();
        assert_ne!(by, taken);
        let row = f.now(id(&old)).await;
        assert_eq!(row["replaced"]["by"], by);
        assert!(row["freshening"].is_null());
        assert_eq!(f.now(by.as_str().unwrap()).await["replaces"], f.old["id"]);
        if how == "kept" {
            assert!(plain.doc_get(&key(&taken)).await.unwrap().is_none());
        } else {
            assert_eq!(f.now(&taken).await, other);
        }
        assert!(f.rebuild(&run).await.unwrap());
    }
}
