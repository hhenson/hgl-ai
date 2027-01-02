//! What a closed item costs while many tasks are open (#8273). It looks at the tasks
//! that wait for what it frees. The regular round alone looks at each of them.
use super::*;
use crate::review::routing::altered::counted;
use std::collections::BTreeSet;

const ROWS: &str = "doc.coordinator.task.demo.";
/// The issue of the first copied review. Its pull request has this much more.
const FIRST: u64 = 1000;
const PULLS: u64 = 10_000;
const QUEUED: u64 = 5000;

/// A record of task 12 and its pull request 40, as one of another task.
fn copy(of: &Value, issue: u64) -> Value {
    fn set(v: &mut Value, issue: u64) {
        match v {
            Value::Object(fields) => {
                for (key, v) in fields {
                    match (key.as_str(), v.as_u64()) {
                        ("issue", Some(12)) => *v = json!(issue),
                        ("number" | "pr", Some(40)) => *v = json!(issue + PULLS),
                        _ => set(v, issue),
                    }
                }
            }
            Value::Array(all) => all.iter_mut().for_each(|v| set(v, issue)),
            _ => (),
        }
    }
    let mut copied = of.clone();
    set(&mut copied, issue);
    copied
}

struct Open {
    p: Player,
    ctx: Ctx,
    d: Dispatch,
    calls: Arc<std::sync::Mutex<Vec<String>>>,
    _answering: hgl_ai_kit::testing::player::Answering,
}

impl Open {
    /// Each of these tasks but the last has its review out, and that one waits for a
    /// place of its reviewer. This many more wait in the queue, and N is full.
    async fn new(reviews: u64, queue: u64) -> Self {
        Self::staffed(reviews, queue, reviews).await
    }

    /// The same, where only so many of the reviews are of a task in hand. The implementor
    /// of the others was cleared, and no pick keeps a place for them.
    async fn staffed(reviews: u64, queue: u64, staffed: u64) -> Self {
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        counts(&p, 1).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            for a in r["accounts"].as_object_mut().unwrap().values_mut() {
                a["workers"] = json!(9999);
            }
        })
        .await;
        let d = service();
        assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
        for n in 0..queue {
            let m = queued(&p, 100 + n, QUEUED + n).await;
            assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
        }
        let (own, bridge) = (p.connect("coordinator"), p.connect("bridge.host-b"));
        let read = async |key: String| own.doc_get(&key).await.unwrap().unwrap().value;
        let row = read(format!("{ROWS}12")).await;
        let pull = read("doc.coordinator.pull.demo.40".into()).await;
        let last = FIRST + reviews - 1;
        for n in FIRST..=last {
            let mut row = copy(&row, n);
            row["row"]["review"]["step"]["mark"] = json!(format!("{n:016x}"));
            if n == last {
                let order = &mut row["row"]["routing"]["review"];
                order["id"] = json!("review-waits");
                order["bind"] = json!(false);
                let intent = &mut order["intent"];
                intent["action"] = json!("park");
                intent["waits"] = json!("room");
                intent["reviewer"] = Value::Null;
                intent["recipient"] = Value::Null;
                row["row"]["proofs"]["requests"] = json!({});
            } else {
                let worker = json!({"kind":"worker","role":"review","repo":"demo","issue":n});
                let doc = json!({"seat":worker,"repo":"demo","issue":n,"bindings":[
                    {"number":1,"host":"host-b","account":"codex-b","model":NEON}]});
                let key = format!("doc.bridge.seat.worker.review.demo.{n}");
                bridge.doc_create(&key, doc).await.unwrap();
            }
            own.doc_create(&format!("{ROWS}{n}"), row).await.unwrap();
            let key = format!("doc.coordinator.pull.demo.{}", n + PULLS);
            own.doc_create(&key, copy(&pull, n)).await.unwrap();
            if n > last - staffed {
                implementor(&p, n).await;
            }
        }
        revise(&p, "coordinator", "doc.coordinator.pool", |pool| {
            let open = pool["open_archives"].as_array_mut().unwrap();
            open.extend((FIRST..=last).map(|n| json!({"repo":"demo","issue":n})));
        })
        .await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["tasks_in_hand"] = json!(staffed + 1);
        })
        .await;
        let (ctx, calls) = counted(&ctx);
        let open = Self {
            p,
            ctx,
            d: service(),
            calls,
            _answering: answering,
        };
        // The first event of a process reads each row once.
        let m = queued(&open.p, 900, QUEUED + queue).await;
        open.handled(&m).await;
        open
    }

    /// How many documents the event read, and the tasks whose rows it loaded.
    async fn handled(&self, m: &Message) -> (usize, BTreeSet<u64>) {
        self.calls.lock().unwrap().clear();
        self.d.kept.take_judged();
        assert_eq!(self.d.handle(&self.ctx, m).await, Handled::Done);
        let calls = std::mem::take(&mut *self.calls.lock().unwrap());
        let rows = calls.iter().filter_map(|c| {
            let row = c.strip_prefix("doc_get ")?.strip_prefix(ROWS)?;
            Some(row.parse().unwrap())
        });
        let reads = calls.iter().filter(|c| c.starts_with("doc_get "));
        (reads.count(), rows.collect())
    }

    /// How often the last event judged a task: reviews planned, tasks routed, picks for the
    /// queue, and reviews of other tasks worked out for the places that they claim. Most
    /// of that reads nothing of the hub.
    fn judged(&self) -> [usize; 4] {
        let judged = self.d.kept.take_judged();
        [judged.planned, judged.routed, judged.picked, judged.claimed]
    }

    /// The pull request of this task closes, and then its issue.
    fn closed(&self, seq: u64, issue: u64) -> [Message; 2] {
        let at = "2026-12-20T09:00:00Z";
        let mut pull = pr(seq, "merged", HEAD, None);
        pull.env.about.as_mut().unwrap().pr = Some(issue + PULLS);
        pull.body = json!({"kind":"pull-request-closed","closed_at":at});
        let mut m = event("forge/evt.forge.issue.v1.examples/ok/labelled", seq + 1);
        m.env.about.as_mut().unwrap().repo = Some("demo".into());
        m.body = json!({"kind":"issue-closed","number":issue,"closed_at":at});
        [pull, m]
    }

    fn of_kind(&self, kind: &str) -> Vec<u64> {
        let notes = all(&self.p, kind).into_iter();
        notes.map(|m| m.env.about.unwrap().issue.unwrap()).collect()
    }
}

#[tokio::test]
async fn forty_closed_items_are_one_look_at_the_tasks_that_wait_for_them() {
    const CLOSED: u64 = 40;
    let open = Open::new(100, 400).await;
    let waits = FIRST + 99;
    // All have come by the time that the first is handled.
    upgrade(&open.p, 1000);
    let mut events = Vec::new();
    for n in FIRST..FIRST + CLOSED {
        for (i, mut m) in open.closed(0, n).into_iter().enumerate() {
            m.env.id = format!("end-{n}-{i}");
            inject(&open.p, &mut m);
            events.push((n, m));
        }
    }
    let (_, last) = events.pop().unwrap();
    let mut sum = 0;
    for (n, m) in &events {
        let (reads, rows) = open.handled(m).await;
        assert_eq!(open.judged(), [0, 1, 0, 0], "{n}");
        // Its own, and the one that the pool held.
        assert!(
            rows.iter().filter(|row| *row != n).count() <= 1,
            "{n}: {rows:?}"
        );
        // The first close also lists the owners of the copied pull requests, once.
        let most = if *n == FIRST { 160 } else { 60 };
        assert!(reads <= most, "{n}: {reads} reads");
        sum += reads;
    }
    assert!(open.of_kind("note.assign").is_empty());
    let (reads, rows) = open.handled(&last).await;
    // The review that waits, and up to three picks for each place: in memory, by the
    // journal, and by a fresh reading. The other 360 of the queue get one in all.
    let [planned, routed, picked, claimed] = open.judged();
    assert!(planned <= 1 && routed <= 3, "{planned} {routed}");
    assert!(picked as u64 <= 3 * CLOSED + 1, "{picked} picks");
    // The claims of the 100 in hand are known from the events before, so each place given
    // adds only those of the task that takes it (#8334).
    assert!(claimed as u64 <= 2 * CLOSED, "{claimed} claims");
    // It gives the places to the next in the queue and lets the review go out that
    // waited. It loads no other review.
    let next: Vec<_> = (QUEUED..QUEUED + CLOSED).collect();
    assert_eq!(open.of_kind("note.assign"), next);
    assert_eq!(open.of_kind("note.review"), [12, waits]);
    let own = FIRST + CLOSED - 1;
    let reviews: Vec<_> = rows.range(..QUEUED).filter(|row| **row != own).collect();
    assert_eq!(reviews, [&waits]);
    assert!(rows.len() as u64 <= CLOSED + 3, "{rows:?}");
    sum += reads;
    assert!(sum <= 4500, "{sum} reads");
}

/// Ends that come one by one are each looked for at once, and cost the same.
#[tokio::test]
async fn an_end_by_itself_gives_its_place_at_once() {
    let open = Open::new(20, 30).await;
    for n in 0..3 {
        for m in open.closed(1000 + 2 * n, FIRST + n) {
            let (reads, rows) = open.handled(&m).await;
            let [planned, routed, picked, claimed] = open.judged();
            assert!(planned <= 1 && routed <= 3 && picked <= 4, "{n}");
            assert!(claimed <= 3, "{n}: {claimed} claims");
            assert!(rows.len() <= 4, "{n}: {rows:?}");
            let other = rows.range(FIRST..FIRST + 19).find(|row| **row != FIRST + n);
            assert_eq!(other, None, "{n}");
            assert!(n == 0 || reads <= 100, "{n}: {reads} reads");
        }
        assert_eq!(open.of_kind("note.assign").last(), Some(&(QUEUED + n)));
    }
}

/// More ends can always be on their way, so a look is put off by no more than 100 places.
#[tokio::test]
async fn a_look_is_not_put_off_for_ever() {
    let open = Open::new(4, 3).await;
    upgrade(&open.p, 1000);
    let mut events = open.closed(0, FIRST).to_vec();
    events.extend((9000..9110).map(|n| open.closed(0, n)[1].clone()));
    for (i, m) in events.iter_mut().enumerate() {
        m.env.id = format!("end-{i}");
        inject(&open.p, m);
    }
    let mut looked = None;
    for m in &events[..] {
        open.handled(m).await;
        if looked.is_none() && !open.of_kind("note.assign").is_empty() {
            looked = Some(m.place.seq - events[1].place.seq);
        }
    }
    assert_eq!(looked, Some(100));
}

/// The lander refuses each change of a group that is on main already. That says
/// nothing of the other changes, unless it names a main that is new — and even
/// then only the tasks waiting on `main` are routed.
#[tokio::test]
async fn a_refusal_looks_at_the_others_only_for_a_new_main() {
    let open = Open::new(10, 1).await;
    let refused = |seq: u64, issue: u64, main: &str| {
        let mut m = super::sendbacks::refused(seq, "BLOCKED", "checks_failed");
        m.env.about.as_mut().unwrap().pr = Some(issue + PULLS);
        m.body["main"] = json!(main);
        m
    };
    for n in 0..5 {
        let (_, rows) = open.handled(&refused(1000 + n, FIRST + n, MAIN)).await;
        let others = rows.range(FIRST..QUEUED).filter(|row| **row != FIRST + n);
        assert!(others.count() <= 1, "{n}: {rows:?}");
    }
    let (_, rows) = open.handled(&refused(1010, FIRST, &"b".repeat(40))).await;
    let routed: Vec<_> = rows.range(FIRST..QUEUED).copied().collect();
    assert_eq!(routed, (FIRST..FIRST + 5).collect::<Vec<_>>(), "{rows:?}");
}

/// "refused: already on main" with a new main routes only tasks waiting on main,
/// leaving unrelated open reviews and queued tasks untouched.
#[tokio::test]
async fn already_on_main_refusal_routes_only_main_waiters() {
    let open = Open::new(20, 30).await;
    let already = |seq: u64, issue: u64, main: &str| {
        let mut m = super::sendbacks::refused(seq, "BLOCKED", "blocked");
        m.env.about.as_mut().unwrap().pr = Some(issue + PULLS);
        m.body["main"] = json!(main);
        m.body["line"] = json!("already on main");
        m
    };
    // Close FIRST so its late "already on main" refusal has no open own task to route.
    for m in open.closed(990, FIRST) {
        open.handled(&m).await;
    }
    // With no task waiting on main, a new main routes nothing.
    let (_, rows) = open.handled(&already(1000, FIRST, &"c".repeat(40))).await;
    assert_eq!(open.judged(), [0, 0, 0, 0]);
    assert!(rows.range(FIRST + 1..QUEUED).next().is_none(), "{rows:?}");

    // Give FIRST + 2 a refusal on the current main so it waits on main.
    let mut waiter = super::sendbacks::refused(1001, "WAIT", "blocked");
    waiter.env.about.as_mut().unwrap().pr = Some(FIRST + 2 + PULLS);
    waiter.body["main"] = json!("c".repeat(40));
    open.handled(&waiter).await;

    // A later "already on main" naming a newer main routes only FIRST + 2.
    let (_, rows) = open.handled(&already(1002, FIRST, &"d".repeat(40))).await;
    assert_eq!(open.judged()[..3], [1, 1, 0]);
    let reviews: Vec<_> = rows.range(FIRST + 1..QUEUED).copied().collect();
    assert_eq!(reviews, [FIRST + 2], "{rows:?}");
    assert_eq!(open.d.kept.touch_check().detail, "none");
}

/// A landing that moves `main` and frees room runs one deduplicated priority-ordered
/// pass across `Key::Main` and `Look::waiting()` candidates.
#[tokio::test]
async fn a_landing_orders_main_and_room_waiters_together_without_duplicate_routes() {
    // 1. A task waiting on both `main` and room is routed once, not twice.
    let open = Open::new(5, 1).await;
    let waits = FIRST + 4;
    let mut waiter = super::sendbacks::refused(999, "WAIT", "blocked");
    waiter.env.about.as_mut().unwrap().pr = Some(waits + PULLS);
    waiter.body["main"] = json!(MAIN);
    open.handled(&waiter).await;
    revise(&open.p, "rules", "doc.rules.rules", |r| {
        r["accounts"]["codex-b"]["workers"] = json!(1);
    })
    .await;
    let mut landed = event("lander/evt.lander.landed.v1.examples/ok/by-rules", 1005);
    let about = landed.env.about.as_mut().unwrap();
    about.repo = Some("demo".into());
    (about.issue, about.pr) = (Some(FIRST), Some(FIRST + PULLS));
    about.head = Some(HEAD.into());
    open.handled(&landed).await;
    // 1 review planned (`waits`), 2 tasks routed (`FIRST` on landing + `waits` once).
    assert_eq!(open.judged()[..2], [1, 2]);
    assert_eq!(open.d.kept.touch_check().detail, "none");

    // 2. An earlier-Ready room waiter wins the single freed reviewer slot ahead of a
    //    later-Ready main waiter whose receipt is invalidated by the landing.
    let mut w = writer(3);
    w.body["family"] = json!("gpt");
    let (p, unit, ctx) = setup_unopened(14, true, Some(MAIN), Some(w)).await;
    let _answering = p.answer_requests(&unit).await;
    let (codex_key, _) = super::report::quota::reading(&ctx, "codex-b").await;
    let usage_hub = p.connect("usage");
    let mut alt_usage = usage_hub.doc_get(&codex_key).await.unwrap().unwrap().value;
    alt_usage["login"] = json!("codex-alt");
    alt_usage["account"] = json!("000000000099");
    usage_hub
        .doc_create("doc.usage.account.codex.000000000099", alt_usage)
        .await
        .unwrap();
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(10);
        r["accounts"]["codex-b"]["workers"] = json!(1);
        let mut alt = r["accounts"]["codex-b"].clone();
        alt["workers"] = json!(1);
        r["accounts"]["codex-alt"] = alt;
        for rule in r["review"]["rule"].as_array_mut().unwrap() {
            for path in rule["path"].as_array_mut().unwrap() {
                path["stage"].as_array_mut().unwrap().truncate(1);
                path["stage"][0]["main"] = json!("current");
            }
        }
        r["mix"].as_array_mut().unwrap().truncate(1);
        for row in r["mix"].as_array_mut().unwrap() {
            for offer in row["models"].as_array_mut().unwrap() {
                offer["accounts"] = json!(["codex-alt"]);
            }
        }
    })
    .await;
    let d = service();
    let open_pr = async |seq: u64, issue: u64, pr_num: u64, ready_seq: u64| {
        labels(&p, &ctx, seq, "demo", issue, "sensitive").await;
        implementor(&p, issue).await;
        let mut end = writer(seq + 1);
        end.body["family"] = json!("gpt");
        end.env.about.as_mut().unwrap().issue = Some(issue);
        for key in ["seat", "task"] {
            end.body[key]["issue"] = json!(issue);
        }
        let mut unlabelled = pr(seq + 2, "unlabelled", HEAD, None);
        let mut opened = pr(seq + 3, "opened-with-files", HEAD, Some(issue));
        let mut read = pr(seq + 4, "read", HEAD, Some(issue));
        let mut r = ready(ready_seq, HEAD, Some(pr_num));
        r.body = json!({"text":"Ready"});
        for m in [&mut unlabelled, &mut opened, &mut read, &mut r] {
            let a = m.env.about.as_mut().unwrap();
            a.pr = Some(pr_num);
            if a.issue.is_some() {
                a.issue = Some(issue);
            }
        }
        for m in [end, unlabelled, opened, read, r] {
            assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
        }
    };
    // Task 13 (PR 41, later Ready at 25): gets a clean receipt on MAIN via codex-alt.
    open_pr(20, 13, 41, 25).await;
    let ask_13 = asks(&p).pop().unwrap();
    let seat_13 = ask_13.env.recipient().unwrap();
    let binding_13 = decisions(&p, "review")[0].body["binding"].clone();
    let model = binding_13["model"].as_str().unwrap().to_owned();
    let seat_13_key = format!("doc.bridge.seat.{}", seat_13.key().unwrap());
    p.connect("bridge.host-b")
        .doc_create(
            &seat_13_key,
            json!({"seat": seat_13, "repo": "demo", "issue": 13, "bindings": [binding_13]}),
        )
        .await
        .unwrap();
    let mut clean = receipt(&ask_13, 26, &model, "clean");
    clean.env.account = Some("codex-alt".into());
    clean.body["pr"] = json!(41);
    assert_eq!(d.handle(&ctx, &clean).await, Handled::Done);
    // Switch review mix to codex-b only; Task 13 still holds on MAIN, so any new review
    // after main moves must compete for codex-b's single slot.
    revise(&p, "rules", "doc.rules.rules", |r| {
        for row in r["mix"].as_array_mut().unwrap() {
            for offer in row["models"].as_array_mut().unwrap() {
                offer["accounts"] = json!(["codex-b"]);
            }
        }
    })
    .await;

    // Task 14 (PR 42, Ready at 15): takes the 1 worker slot on codex-b.
    open_pr(10, 14, 42, 15).await;
    assert_eq!(asks(&p).len(), 2);
    let ask_14 = asks(&p).pop().unwrap();
    let seat_14 = ask_14.env.recipient().unwrap();
    let binding_14 = decisions(&p, "review")[1].body["binding"].clone();
    let seat_14_key = format!("doc.bridge.seat.{}", seat_14.key().unwrap());
    p.connect("bridge.host-b")
        .doc_create(
            &seat_14_key,
            json!({"seat": seat_14, "repo": "demo", "issue": 14, "bindings": [binding_14]}),
        )
        .await
        .unwrap();

    // Task 12 (PR 40, earlier Ready at 18 < 25): parks waiting for room on codex-b.
    for m in [
        pr(16, "opened-with-files", HEAD, Some(12)),
        pr(17, "read", HEAD, Some(12)),
        ready(18, HEAD, Some(40)),
    ] {
        assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    }
    assert_eq!(asks(&p).len(), 2);

    // Task 14 lands, moving main to a new tip and freeing its codex-b slot.
    revise(&p, "bridge.host-b", &seat_14_key, |seat| {
        seat["cleared"] = json!(true);
    })
    .await;
    let mut landed = event("lander/evt.lander.landed.v1.examples/ok/by-rules", 40);
    let about = landed.env.about.as_mut().unwrap();
    about.repo = Some("demo".into());
    (about.issue, about.pr) = (Some(14), Some(42));
    about.head = Some(HEAD.into());
    assert_eq!(d.handle(&ctx, &landed).await, Handled::Done);

    // Task 12 (Ready at 7) must win the freed slot ahead of Task 13 (Ready at 20),
    // which was also routed on the moved main and parked waiting for room.
    let asked_issues: Vec<_> = asks(&p)
        .into_iter()
        .map(|m| m.env.about.unwrap().issue.unwrap())
        .collect();
    assert_eq!(asked_issues, [13, 14, 12]);
    let pool = row::pool(&ctx).await;
    let row_13 = row::of_at(&ctx, &pool, "demo", 13).await;
    assert_eq!(
        row_13["routing"]["review"]["intent"]["action"], "park",
        "{}",
        row_13["routing"]["review"]["intent"]
    );
    assert_eq!(row_13["routing"]["review"]["intent"]["waits"], "room");
    assert_eq!(d.kept.touch_check().detail, "none");
}

/// A rule about places alone is the same as an end. Any other rule is for each review.
#[tokio::test]
async fn a_rule_about_places_looks_at_the_tasks_that_wait_for_one() {
    let open = Open::new(20, 30).await;
    let waits = FIRST + 19;
    revise(&open.p, "rules", "doc.rules.rules", |r| {
        r["dispatch_hold"]["holds"] = json!([{"id":1,"covers":{"kind":"fleet"},
                "reason":"night","by":"operator","at":"20261218T120000Z"}]);
    })
    .await;
    let rule = |seq: u64, key: &str| {
        let mut m = changed(seq);
        m.body["keys"] = json!([key]);
        m
    };
    // Each in the queue says once that it waits for the hold now.
    let (_, rows) = open.handled(&rule(1000, "dispatch_hold.1")).await;
    // One pick finds that the word is another, and one goes on record.
    assert_eq!(open.judged(), [1, 1, 2 * 31, 21]);
    let reviews = |rows: &BTreeSet<u64>| rows.range(FIRST..QUEUED).copied().collect::<Vec<_>>();
    assert!(reviews(&rows).iter().all(|n| *n == waits), "{rows:?}");
    // After that, a rule that frees none of them loads none.
    let (_, rows) = open.handled(&rule(1001, "dispatch_hold.2")).await;
    // Of the queue one pick stands for all, since they are alike.
    assert_eq!(open.judged(), [1, 1, 1, 0], "dispatch_hold.2");
    // The pool held one more, which is saved beside it.
    assert!(
        rows.iter().filter(|n| **n != waits).count() <= 1,
        "dispatch_hold.2: {rows:?}"
    );
    // Another repository's cap touches no open task of `demo`.
    let (_, rows) = open.handled(&rule(1002, "fleet.open_prs.other")).await;
    assert_eq!(open.judged(), [0, 0, 0, 0], "fleet.open_prs.other");
    assert!(rows.is_empty(), "fleet.open_prs.other: {rows:?}");
    // The hold ends. Each says once that it waits for room again, and then none does.
    revise(&open.p, "rules", "doc.rules.rules", |r| {
        r["dispatch_hold"]["holds"] = json!([]);
    })
    .await;
    open.handled(&rule(1003, "dispatch_hold.1")).await;
    assert_eq!(open.judged(), [1, 1, 2 * 31, 21]);
    let (_, rows) = open.handled(&rule(1004, "dispatch_hold.1")).await;
    assert_eq!(open.judged(), [0, 0, 1, 0]);
    assert!(rows.is_empty(), "{rows:?}");
    let (_, rows) = open.handled(&rule(1005, "review")).await;
    assert_eq!(reviews(&rows), (FIRST..=waits).collect::<Vec<_>>());
    // The pool held one of them, which is saved beside it.
    assert!(rows.range(QUEUED..).count() <= 1, "{rows:?}");
    assert_eq!(open.judged(), [21, 21, 1, 0]);
}

/// Changing another unit's section (such as `builder.test_slots`) routes no task and loads no row.
#[tokio::test]
async fn a_rule_for_another_unit_routes_nothing() {
    let open = Open::new(20, 30).await;
    let rule = |seq: u64, key: &str| {
        let mut m = changed(seq);
        m.body["keys"] = json!([key]);
        m
    };
    for (seq, key) in [
        (1000, "builder.test_slots"),
        (1001, "tester.run_slots"),
        (1002, "lander.batch.demo"),
    ] {
        let (_, rows) = open.handled(&rule(seq, key)).await;
        assert_eq!(open.judged(), [0, 0, 0, 0], "{key}");
        assert!(rows.is_empty(), "{key}: {rows:?}");
    }
    assert_eq!(open.d.kept.touch_check().detail, "none");
}

/// The last end is delivered twice. Its copy has a later place, and is no end to come.
#[tokio::test]
async fn a_copy_of_the_last_end_does_not_put_the_look_off() {
    let open = Open::new(4, 3).await;
    upgrade(&open.p, 1000);
    let [mut pull, mut issue] = open.closed(0, FIRST);
    pull.env.id = "pull".into();
    issue.env.id = "issue".into();
    inject(&open.p, &mut pull);
    inject(&open.p, &mut issue);
    let mut copy = issue.clone();
    inject(&open.p, &mut copy);
    assert!(copy.place.seq > issue.place.seq);
    for m in [&pull, &issue, &copy] {
        assert!(open.of_kind("note.assign").is_empty());
        open.handled(m).await;
    }
    assert_eq!(open.of_kind("note.assign"), [QUEUED]);
}

/// The round comes between two ends. What it looked at is not looked at again.
#[tokio::test]
async fn a_round_between_two_ends_takes_over_their_reviews() {
    for round in [false, true] {
        let open = Open::new(10, 3).await;
        // FIRST + 1 waits on main; FIRST + 9 waits for room; the rest wait on neither.
        let mut waiter = super::sendbacks::refused(999, "WAIT", "blocked");
        waiter.env.about.as_mut().unwrap().pr = Some(FIRST + 1 + PULLS);
        waiter.body["main"] = json!(MAIN);
        open.handled(&waiter).await;
        upgrade(&open.p, 1000);
        // Main moved with the first, which owes a pass over main waiters and room waiters.
        let mut landed = event("lander/evt.lander.landed.v1.examples/ok/by-rules", 0);
        let about = landed.env.about.as_mut().unwrap();
        about.repo = Some("demo".into());
        (about.issue, about.pr) = (Some(FIRST), Some(FIRST + PULLS));
        about.head = Some(HEAD.into());
        let mut wake = event(
            "coordinator/evt.coordinator.decision.v2.examples/ok/assign",
            0,
        );
        wake.env.about = None;
        wake.body = json!({"trigger":0,"rule":"recheck-queue","action":"again",
            "state":"not-acted","to":null,"candidates":[],"reason":"recheck"});
        let [_, last] = open.closed(0, QUEUED);
        let mut events = vec![landed, wake, last];
        if !round {
            events.remove(1);
        }
        for (i, m) in events.iter_mut().enumerate() {
            m.env.id = format!("event-of-group-{i}");
            inject(&open.p, m);
        }
        let last = events.pop().unwrap();
        for m in &events {
            open.handled(m).await;
        }
        let (_, rows) = open.handled(&last).await;
        let reviews: Vec<_> = rows.range(FIRST + 1..QUEUED).copied().collect();
        let expected = if round {
            vec![]
        } else {
            vec![FIRST + 1, FIRST + 9]
        };
        assert_eq!(reviews, expected, "{round}: {rows:?}");
        assert!(!open.of_kind("note.assign").is_empty());
    }
}

/// The regular round looks at each open review, also while no task is in the queue.
#[tokio::test]
async fn the_regular_round_looks_at_each_open_review_once() {
    let open = Open::new(10, 1).await;
    for n in 0..2 {
        open.handled(&open.closed(1000 + 2 * n, QUEUED + n)[1])
            .await;
    }
    crate::room::check_queue(&mut Default::default(), &open.ctx).await;
    let round: Vec<_> = all(&open.p, "evt.coordinator.decision")
        .into_iter()
        .filter(|m| m.body["rule"] == "recheck-queue")
        .collect();
    assert_eq!(round.len(), 1);
    let (_, rows) = open.handled(&round[0]).await;
    let reviews: Vec<_> = rows.range(FIRST..QUEUED).copied().collect();
    assert_eq!(reviews, (FIRST..FIRST + 10).collect::<Vec<_>>());
}

/// The regular round.
pub(super) fn recheck(seq: u64) -> Message {
    let mut wake = event(
        "coordinator/evt.coordinator.decision.v2.examples/ok/assign",
        seq,
    );
    wake.env.about = None;
    wake.body = json!({"trigger":0,"rule":"recheck-queue","action":"again",
        "state":"not-acted","to":null,"candidates":[],"reason":"recheck"});
    wake
}

/// It comes. Gives its reads, and the reviews whose rows it loaded.
async fn round(open: &Open, seq: u64) -> (usize, Vec<u64>) {
    let (reads, rows) = open.handled(&recheck(seq)).await;
    (reads, rows.range(FIRST..QUEUED).copied().collect())
}

/// The bridge clears the reviewer of this task while its request is out.
async fn cleared(open: &Open, n: u64) {
    let key = format!("doc.bridge.seat.worker.review.demo.{n}");
    revise(&open.p, "bridge.host-b", &key, |seat| {
        seat["cleared"] = json!(true);
    })
    .await;
}

/// A round over 400 open reviews costs what has changed, and not what is open (#8287).
#[tokio::test]
async fn a_round_passes_over_the_reviews_that_nothing_changed_for() {
    const REVIEWS: u64 = 400;
    let open = Open::staffed(REVIEWS, 20, 20).await;
    // The first round of a process routes each of them, and that of task 12. The one that
    // waited is judged twice, since it goes out by a fresh reading, and once more by the
    // next round, since that saved its row.
    let (_, rows) = round(&open, 3000).await;
    assert_eq!(rows.len() as u64, REVIEWS);
    assert_eq!(open.judged()[1] as u64, REVIEWS + 2);
    round(&open, 3001).await;
    assert_eq!(open.judged()[..2], [1, 1]);

    let (reads, rows) = round(&open, 3002).await;
    assert!(rows.is_empty(), "{rows:?}");
    // No review is planned or routed, so none has a pick either. One pick stands for the
    // queue, and no claim is worked out.
    assert_eq!(open.judged(), [0, 0, 1, 0]);
    assert!(reads <= 40, "{reads} reads");

    // One that has changed is still looked at, and it alone.
    cleared(&open, FIRST + 7).await;
    let (more, rows) = round(&open, 3003).await;
    assert_eq!(open.judged()[..2], [1, 1]);
    assert!(rows.contains(&(FIRST + 7)), "{rows:?}");
    assert!(more <= reads + 40, "{more} reads");
    // Its request had nobody left to answer it, which the controller is told.
    assert_eq!(open.of_kind("note.escalate"), [FIRST + 7]);
}

/// Each thing that the route of a review goes by has the next round route it again.
#[tokio::test]
async fn a_round_routes_a_review_again_once_what_it_goes_by_has_changed() {
    const REVIEWS: usize = 5;
    let open = Open::new(REVIEWS as u64, 1).await;
    let mut seq = 3000;
    // How many reviews each of two rounds routes.
    let mut rounds = async || {
        let mut routed = [0; 2];
        for n in &mut routed {
            round(&open, seq).await;
            *n = open.judged()[1];
            seq += 1;
        }
        routed
    };
    let all = REVIEWS + 1;
    // The one that waited goes out, which judges it twice and saves its row.
    assert_eq!(rounds().await, [all + 1, 1]);
    assert_eq!(rounds().await, [0, 0]);

    let seat = format!("doc.bridge.seat.worker.review.demo.{FIRST}");
    revise(&open.p, "bridge.host-b", &seat, |seat| {
        seat["asks"] = json!([]);
    })
    .await;
    assert_eq!(rounds().await, [1, 0], "a seat");

    let queue = "doc.lander.queue.demo";
    let ask = json!({"repo":"demo","pr":FIRST + 1 + PULLS,"head":HEAD,"issue":FIRST + 1,
        "request":"ask-1","asked_at":"20261222T090000Z","revision":1});
    let asks = json!({"repo":"demo","asks":[ask]});
    let lander = open.p.connect("lander");
    lander.doc_create(queue, asks).await.unwrap();
    assert_eq!(rounds().await, [1, 0], "the lander's queue");

    let main = "doc.coordinator.main.demo";
    let own = open.p.connect("coordinator");
    let tip = |at: u64, main: &str| json!({"at":at,"main":main});
    let old = own.doc_get(main).await.unwrap();
    if let Some(d) = old {
        own.doc_update(main, tip(7, MAIN), d.revision)
            .await
            .unwrap();
    } else {
        own.doc_create(main, tip(7, MAIN)).await.unwrap();
    }
    rounds().await;
    revise(&open.p, "coordinator", main, |d| *d = tip(8, MAIN)).await;
    assert_eq!(rounds().await, [0, 0], "the same main at a newer place");
    revise(&open.p, "coordinator", main, |d| {
        *d = tip(9, &"b".repeat(40));
    })
    .await;
    assert_eq!(rounds().await, [all, 0], "main");

    revise(&open.p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(REVIEWS + 2);
    })
    .await;
    assert_eq!(rounds().await[0], all, "the rules");
    rounds().await;

    // Its own event saves the row, which is another one then.
    let mut m = pr(2000, "merged", HEAD, None);
    m.env.about.as_mut().unwrap().pr = Some(FIRST + 2 + PULLS);
    m.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-20T09:00:00Z"});
    open.handled(&m).await;
    round(&open, 2001).await;
    assert_eq!(open.judged()[1], 1, "its row");
}

/// No review is passed over while the lander's queue cannot be read, so each round says so.
#[tokio::test]
async fn a_round_passes_over_no_review_whose_queue_cannot_be_read() {
    let open = Open::new(5, 1).await;
    for seq in 3000..3003 {
        round(&open, seq).await;
    }
    assert_eq!(open.judged()[1], 0);
    let queue = "doc.lander.queue.demo";
    let lander = open.p.connect("lander");
    let whole = json!({"repo":"demo","asks":[]});
    lander.doc_create(queue, whole.clone()).await.unwrap();
    round(&open, 3003).await;
    assert_eq!(open.judged()[1], 0, "an empty queue says what none does");

    let mut seq = 3004;
    for unreadable in [json!({"repo":"demo"}), json!({"repo":"other","asks":[]})] {
        revise(&open.p, "lander", queue, |q| *q = unreadable.clone()).await;
        for _ in 0..2 {
            assert_eq!(
                open.d.handle(&open.ctx, &recheck(seq)).await,
                Handled::Done,
                "{unreadable}"
            );
            assert!(open.judged()[1] > 0, "{unreadable}");
            open.p.clock.advance(chrono::Duration::seconds(300));
            seq += 1;
        }
        revise(&open.p, "lander", queue, |q| *q = whole.clone()).await;
        round(&open, seq).await;
        round(&open, seq + 1).await;
        assert_eq!(open.judged()[1], 0);
        seq += 2;
    }
}

/// An account that can no longer serve has each round look for another reviewer. Nothing
/// of the task says so.
#[tokio::test]
async fn a_round_routes_a_review_whose_account_is_spent() {
    let open = Open::new(5, 1).await;
    for seq in 3000..3003 {
        round(&open, seq).await;
    }
    assert_eq!(open.judged()[1], 0);
    let (key, _) = super::report::quota::reading(&open.ctx, "codex-b").await;
    revise(&open.p, "usage", &key, |r| {
        r["limit_reached"] = json!("primary");
    })
    .await;
    round(&open, 3003).await;
    assert!(open.judged()[1] >= 6);
}

/// The claims of a task are worked out again when something of it has changed, and those
/// of all when the rules have (#8334).
#[tokio::test]
async fn a_pick_works_out_only_the_claims_that_changed() {
    const REVIEWS: usize = 20;
    let open = Open::new(REVIEWS as u64, 30).await;
    let rule = |seq: u64| {
        let mut m = changed(seq);
        m.body["keys"] = json!(["tasks_in_hand"]);
        m
    };
    let claimed = async |seq: u64| {
        open.handled(&rule(seq)).await;
        open.judged()[3]
    };
    claimed(1000).await;
    assert_eq!(claimed(1001).await, 0);
    cleared(&open, FIRST + 7).await;
    assert_eq!(claimed(1002).await, 1);
    assert_eq!(claimed(1003).await, 0);
    revise(&open.p, "rules", "doc.rules.rules", |r| {
        r["queue_priority"] = json!(["demo"]);
    })
    .await;
    assert_eq!(claimed(1004).await, REVIEWS + 1);
    assert_eq!(claimed(1005).await, 0);
}
