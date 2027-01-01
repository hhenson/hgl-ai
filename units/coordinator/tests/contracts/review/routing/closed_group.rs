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
            implementor(&p, n).await;
        }
        revise(&p, "coordinator", "doc.coordinator.pool", |pool| {
            let open = pool["open_archives"].as_array_mut().unwrap();
            open.extend((FIRST..=last).map(|n| json!({"repo":"demo","issue":n})));
        })
        .await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["tasks_in_hand"] = json!(reviews + 1);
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
        assert_eq!(self.d.handle(&self.ctx, m).await, Handled::Done);
        let calls = std::mem::take(&mut *self.calls.lock().unwrap());
        let rows = calls.iter().filter_map(|c| {
            let row = c.strip_prefix("doc_get ")?.strip_prefix(ROWS)?;
            Some(row.parse().unwrap())
        });
        let reads = calls.iter().filter(|c| c.starts_with("doc_get "));
        (reads.count(), rows.collect())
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
/// nothing of the other changes, unless it names a main that is new.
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
    assert_eq!(rows.range(FIRST..QUEUED).count(), 10, "{rows:?}");
}

/// A rule about places alone is the same as an end. Any other rule is for each review.
#[tokio::test]
async fn a_rule_about_places_looks_at_the_tasks_that_wait_for_one() {
    let open = Open::new(20, 30).await;
    let waits = FIRST + 19;
    revise(&open.p, "rules", "doc.rules.rules", |r| {
        r["dispatch_hold"]["holds"] = json!([{"id":1,"covers":{"kind":"fleet"}}]);
    })
    .await;
    let rule = |seq: u64, key: &str| {
        let mut m = changed(seq);
        m.body["keys"] = json!([key]);
        m
    };
    // Each in the queue says once that it waits for the hold now.
    let (_, rows) = open.handled(&rule(1000, "dispatch_hold.1")).await;
    let reviews = |rows: &BTreeSet<u64>| rows.range(FIRST..QUEUED).copied().collect::<Vec<_>>();
    assert!(reviews(&rows).iter().all(|n| *n == waits), "{rows:?}");
    // After that, a rule that frees none of them loads none.
    for (seq, key) in [(1001, "dispatch_hold.2"), (1002, "fleet.open_prs.other")] {
        let (_, rows) = open.handled(&rule(seq, key)).await;
        assert!(rows.iter().all(|n| *n == waits), "{key}: {rows:?}");
    }
    let (_, rows) = open.handled(&rule(1003, "review")).await;
    assert_eq!(reviews(&rows), (FIRST..=waits).collect::<Vec<_>>());
    // The pool held one of them, which is saved beside it.
    assert!(rows.range(QUEUED..).count() <= 1, "{rows:?}");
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
