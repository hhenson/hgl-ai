//! What one message reads of the hub (#4854): it looks at each held set once and at
//! most twice more for each place that it gives, however many tasks wait and whatever
//! is over (#4861). No place is given by what changed since it was read.
use super::*;
use review::routing::altered::{counted, during, looks};
use room::{assigned, end, label, roomy};
use std::collections::{BTreeMap, BTreeSet};

/// What a message looks at once for all its tasks, by prefix.
const ONCE: [&str; 5] = [
    "doc.bridge.seat.",
    "doc.state.task.",
    "doc.state.pr.",
    "doc.owner.thread.",
    "doc.usage.account.",
];
const TEXTS: &str = "doc.state.thread.";
const ROWS: &str = row::ARCHIVES;
const FIRST: u64 = 2385;
const IN_HAND: u64 = 4;

/// Each bridge writes the binds that it was asked for from the `from`th on.
async fn written(p: &Player, from: usize) -> usize {
    let binds = bind_requests(p);
    for bind in &binds[from..] {
        let mut binding = bind.body.clone();
        let worker = binding.as_object_mut().unwrap().remove("worker").unwrap();
        bound(p, bind.body["host"].as_str().unwrap(), &worker, binding).await;
    }
    binds.len()
}

/// The bridge of this host writes a first binding.
async fn bound(p: &Player, host: &str, worker: &Value, binding: Value) {
    let (repo, issue) = (&worker["repo"], &worker["issue"]);
    let key = format!(
        "doc.bridge.seat.worker.impl.{}.{issue}",
        repo.as_str().unwrap()
    );
    let doc = json!({"seat":worker,"repo":repo,"issue":issue,"bindings":[binding]});
    let bridge = p.connect(&format!("bridge.{host}"));
    bridge.doc_create(&key, doc).await.unwrap();
}

/// How often each document was read, and how often each prefix was listed.
fn reads(calls: &[String]) -> BTreeMap<&str, usize> {
    let mut reads = BTreeMap::new();
    for call in calls {
        if let Some(("doc_get" | "doc_keys", of)) = call.split_once(' ') {
            *reads.entry(of).or_default() += 1;
        }
    }
    reads
}

/// The event is handled. Gives each call for it, and how often it looked at each held
/// set. It gives this many places.
async fn handled(
    p: &Player,
    ctx: &Ctx,
    d: &Dispatch,
    m: &Message,
    places: usize,
) -> (Vec<String>, [usize; 5]) {
    let (calls, looks) = spent(p, ctx, d, m).await;
    within(&calls, looks, places);
    (calls, looks)
}

/// The same, however often it looked.
async fn spent(p: &Player, ctx: &Ctx, d: &Dispatch, m: &Message) -> (Vec<String>, [usize; 5]) {
    let (counting, calls) = counted(ctx);
    let (done, looks) = looks(p, ONCE, d.handle(&counting, m)).await;
    assert_eq!(done, Handled::Done);
    let calls = std::mem::take(&mut *calls.lock().unwrap());
    (calls, looks)
}

/// A message that gives this many places looks no more often, and lists nothing of
/// what is held.
fn within(calls: &[String], looks: [usize; 5], places: usize) {
    let reads = reads(calls);
    let most = 1 + 2 * places;
    for (of, n) in &reads {
        if of.starts_with(TEXTS) {
            assert!(*n <= most, "{of}: read {n} times, not {most}");
        }
    }
    for (prefix, n) in ONCE.into_iter().zip(looks) {
        assert_eq!(reads.get(prefix), None, "{prefix}");
        let some = (1..=most).contains(&n);
        assert!(some, "{prefix}: looked at {n} times, not {most}");
    }
}

/// The tasks whose rows were read. The whole list was not.
fn rows_read(calls: &[String]) -> BTreeSet<u64> {
    let reads = reads(calls);
    assert_eq!(reads.get(ROWS), None);
    let rows = reads.into_keys().filter_map(|of| of.strip_prefix(ROWS));
    rows.map(|key| key.rsplit('.').next().unwrap().parse().unwrap())
        .collect()
}

/// N is this from now on. Gives the event that says so.
async fn room_for(p: &Player, n: u64, seq: u64) -> Message {
    revise(p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(n);
    })
    .await;
    let mut e = example("rules/evt.rules.changed.v1.examples/ok/set.json");
    e["env"]["id"] = json!(format!("rules-{seq}"));
    let e = serde_json::to_vec(&e).unwrap();
    Message::decode(&e, Place::new("EVT", seq)).unwrap()
}

/// What each prefix cost while this many tasks waited: rules that make room for
/// two more, the end of a task, and rules that make no room.
async fn costs(waiting: u64) -> [[usize; 5]; 3] {
    let (mut p, unit, ctx, m) = setup().await;
    roomy(&p, IN_HAND).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        for a in r["accounts"].as_object_mut().unwrap().values_mut() {
            a["workers"] = json!(999);
        }
    })
    .await;
    // An open question of another matter, so each task's text is looked at.
    question::ask(&p, "q-0123abcd", Some("other#1")).await;
    // Pull requests that are over, one that is open, and tasks that are done.
    let state = p.connect("state");
    for n in 0..5 {
        let mut pr = example("state/doc.state.pr.v1.examples/ok/with-task.json");
        pr["number"] = json!(9000 + n);
        pr["task"]["issue"] = json!(8000 + n);
        if n > 0 {
            pr["closed"] = json!(true);
        }
        let key = format!("doc.state.pr.hgl-ai.{}", 9000 + n);
        state.doc_create(&key, pr).await.unwrap();
        let done = json!({"repo":"hgl-ai","issue":8000 + n,"landed":{"seq":1},
            "folded":{"place":1,"id":"over"}});
        let key = format!("doc.state.task.hgl-ai.{}", 8000 + n);
        state.doc_create(&key, done).await.unwrap();
    }
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    let mut known = written(&p, 0).await;
    for n in 1..IN_HAND + waiting {
        let m = label(&p, &m, 1 + n, ("hgl-ai", 100 + n)).await;
        assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
        known = written(&p, known).await;
    }
    let in_hand: Vec<_> = [FIRST].into_iter().chain(101..100 + IN_HAND).collect();
    assert_eq!(assigned(&p), in_hand);

    // Each that waits is tried.
    let changed = room_for(&p, IN_HAND + 2, 200).await;
    let (_, two) = handled(&p, &ctx, &d, &changed, 2).await;
    let next = [100 + IN_HAND, 101 + IN_HAND];
    assert_eq!(assigned(&p)[in_hand.len()..], next);
    written(&p, known).await;

    // The end of the first gives its place to the next in the same message. Only
    // the rows of these, of the last one saved before, and of the one that finds
    // no place are read.
    let over = end(&m, 201, false);
    let (calls, one) = handled(&p, &ctx, &d, &over, 1).await;
    let next = 102 + IN_HAND;
    assert_eq!(assigned(&p).last(), Some(&next));
    let changed = BTreeSet::from([FIRST, next - 1, next, next + 1]);
    let read = rows_read(&calls);
    assert!(read.is_subset(&changed), "{read:?}");

    let given = assigned(&p);
    let changed = room_for(&p, IN_HAND + 2, 202).await;
    let (_, none) = handled(&p, &ctx, &d, &changed, 0).await;
    assert_eq!(assigned(&p), given);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
    [two, one, none]
}

#[tokio::test]
async fn a_message_reads_as_much_by_the_places_it_gives_and_not_by_the_tasks_that_wait() {
    let (few, many) = tokio::join!(costs(20), costs(40));
    assert_eq!(few, many);
}

/// Pull requests that are closed, and tasks that are done, each with its ended row and
/// two seats that its bridge has cleared.
async fn over(p: &Player) {
    let state = p.connect("state");
    for n in 0..1000 {
        let mut pr = example("state/doc.state.pr.v1.examples/ok/with-task.json");
        pr["number"] = json!(20000 + n);
        pr["task"]["issue"] = json!(10000 + n);
        pr["closed"] = json!(true);
        let key = format!("doc.state.pr.hgl-ai.{}", 20000 + n);
        state.doc_create(&key, pr).await.unwrap();
    }
    let bridge = p.connect("bridge.host-a");
    let own = p.connect("coordinator");
    for issue in 10000..10900 {
        let done = json!({"repo":"hgl-ai","issue":issue,"landed":{"seq":1},
            "pr":{"number":issue + 10000},"folded":{"place":1,"id":"over"}});
        let key = format!("doc.state.task.hgl-ai.{issue}");
        state.doc_create(&key, done).await.unwrap();
        let row = json!({"task":{"repo":"hgl-ai","issue":issue},
            "work":{"class":null,"writers":["claude"],"asks":{},"ended":true},
            "label_id":null,"pending":null,"deferred":null});
        let row = json!({"revision":1,"row":row});
        own.doc_create(&format!("{ROWS}hgl-ai.{issue}"), row)
            .await
            .unwrap();
        for role in ["impl", "review"] {
            let seat = json!({"kind":"worker","role":role,"repo":"hgl-ai","issue":issue});
            let doc = json!({"seat":seat,"repo":"hgl-ai","issue":issue,"cleared":true,
                "bindings":[{"number":1,"host":"host-a","account":"claude-a",
                    "model":"claude-opus-5-5"}]});
            let key = format!("doc.bridge.seat.worker.{role}.hgl-ai.{issue}");
            bridge.doc_create(&key, doc).await.unwrap();
        }
    }
}

/// The hub calls and the looks at the held sets for each event after the first: rules
/// that change while no task waits, a task that gets the last place, one that gets none,
/// and rules that make no room.
async fn after_the_first(closed: bool) -> [(usize, [usize; 5]); 4] {
    let (p, unit, ctx, m) = setup().await;
    roomy(&p, 2).await;
    if closed {
        over(&p).await;
    }
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    let known = written(&p, 0).await;
    let cost = |(calls, looks): (Vec<String>, _)| (calls.len(), looks);
    let second = room_for(&p, 2, 200).await;
    let (calls, looks) = spent(&p, &ctx, &d, &second).await;
    assert_eq!(reads(&calls).get(ROWS), None, "the rows are here already");
    let second = cost((calls, looks));
    let last = label(&p, &m, 201, ("hgl-ai", 101)).await;
    let given = cost(handled(&p, &ctx, &d, &last, 1).await);
    assert_eq!(assigned(&p), [FIRST, 101]);
    written(&p, known).await;
    let next = label(&p, &m, 202, ("hgl-ai", 102)).await;
    let refused = cost(handled(&p, &ctx, &d, &next, 0).await);
    let rules = room_for(&p, 2, 203).await;
    let none = cost(handled(&p, &ctx, &d, &rules, 0).await);
    assert_eq!(assigned(&p), [FIRST, 101]);
    assert!(answering.findings().is_empty());
    [second, given, refused, none]
}

#[tokio::test]
async fn an_event_after_the_first_costs_the_same_whatever_is_over() {
    let (none, many) = tokio::join!(after_the_first(false), after_the_first(true));
    assert_eq!(none, many);
}

/// The kept rows are good for one revision of the pool alone.
#[tokio::test]
async fn rows_that_another_instance_wrote_replace_the_kept_ones() {
    let (p, unit, ctx, m) = setup().await;
    roomy(&p, 1).await;
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    for (seq, issue) in [(2, 77), (3, 66)] {
        let m = label(&p, &m, seq, ("hgl-ai", issue)).await;
        assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    }
    // The end of one that never began reads every row, and changes none here.
    let mut other = end(&m, 8, false);
    other.body["number"] = json!(55);
    assert_eq!(d.handle(&ctx, &other).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST]);

    // Another instance takes in a new task, which finds no room.
    let late = label(&p, &m, 9, ("hgl-ai", 88)).await;
    assert_eq!(dispatch().handle(&ctx, &late).await, Handled::Done);

    // Rules that make room for them all. The new one is among them.
    let changed = room_for(&p, 9, 10).await;
    let (counting, calls) = counted(&ctx);
    assert_eq!(d.handle(&counting, &changed).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST, 77, 66, 88]);
    assert_eq!(reads(&calls.lock().unwrap()).get(ROWS), None);
    assert!(answering.findings().is_empty());
}

/// What another unit does while the coordinator tries the tasks that wait.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    /// The owner is asked a question that names task 66.
    Asked,
    /// The label `blocked` takes 66 out of the queue.
    Blocked,
    /// A PR opens in the last place that its repository has for one.
    Pull,
    /// No account has any allowance left.
    Spent,
    /// Another task's worker is bound in the last place.
    Taken,
}

const CHANGES: [Change; 4] = [Change::Asked, Change::Blocked, Change::Pull, Change::Spent];

async fn change(p: Arc<Player>, change: Change) {
    match change {
        Change::Asked => question::ask(&p, "q-0123abcd", Some("hgl-ai#66")).await,
        Change::Blocked => {
            revise(&p, "state", "doc.state.task.hgl-ai.66", |t| {
                t.as_object_mut().unwrap().remove("queue");
            })
            .await;
        }
        Change::Pull => {
            let mut pr = example("state/doc.state.pr.v1.examples/ok/with-task.json");
            pr["number"] = json!(9000);
            pr["task"]["issue"] = json!(8000);
            let state = p.connect("state");
            let key = "doc.state.pr.hgl-ai.9000";
            state.doc_create(key, pr).await.unwrap();
        }
        Change::Spent => {
            let usage = p.connect("usage");
            for key in usage.doc_keys("doc.usage.account.").await.unwrap() {
                revise(&p, "usage", &key, |r| r["limit_reached"] = json!("primary")).await;
            }
        }
        Change::Taken => {
            let worker = json!({"kind":"worker","role":"impl","repo":"hgl-ai","issue":88});
            let mut binding = bind_requests(&p)[0].body.clone();
            binding.as_object_mut().unwrap().remove("worker");
            bound(&p, "host-a", &worker, binding).await;
        }
    }
}

/// Task 77 of `demo` and then 66 of `hgl-ai` wait. The rules make room for them
/// both, but `demo` has this many places for a PR. The dispatcher has the rows, so
/// it reads each only as its turn comes.
async fn two_wait(demo: u64) -> (Arc<Player>, Ctx, Dispatch, Message) {
    let (p, unit, ctx, m) = setup().await;
    roomy(&p, 1).await;
    for key in ctx.hub.doc_keys("doc.state.pr.").await.unwrap() {
        revise(&p, "state", &key, |r| r["repo"] = json!("other")).await;
    }
    let answering = p.answer_requests(&unit).await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    for (seq, repo, issue) in [(2, "demo", 77), (3, "hgl-ai", 66)] {
        let m = label(&p, &m, seq, (repo, issue)).await;
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    }
    let d = dispatch();
    let mut other = end(&m, 8, false);
    other.body["number"] = json!(55);
    assert_eq!(d.handle(&ctx, &other).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST]);
    drop(answering);
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["fleet"] = json!({"open_prs":{"demo":demo,"hgl-ai":2}});
    })
    .await;
    let changed = room_for(&p, 3, 10).await;
    (Arc::new(p), ctx, d, changed)
}

/// Handle the event while the bridges answer each bind. This happens while they
/// hold the first.
async fn answered(
    p: &Player,
    ctx: &Ctx,
    d: &Dispatch,
    m: &Message,
    held: impl Future<Output = ()>,
) -> Handled {
    let from = bind_requests(p).len();
    let answer = async |n: usize| {
        let bind = bind_requests(p)[n].clone();
        let bridge = format!("bridge.{}", bind.body["host"].as_str().unwrap());
        let reply = Reply::done().body(&bind.env.id);
        p.connect(&bridge).answer(&bind, reply).await.unwrap();
    };
    let asked = async |n: usize| p.hub.until(|_| bind_requests(p).len() > n).await;
    let first = async {
        asked(from).await;
        held.await;
        answer(from).await;
        std::future::pending::<()>().await;
    };
    let others = async {
        let mut n = from;
        loop {
            n += 1;
            asked(n).await;
            answer(n).await;
        }
    };
    tokio::select! {
        outcome = d.handle(ctx, m) => outcome,
        ((), ()) = futures::future::join(first, others) => unreachable!(),
    }
}

/// The turn of the second task that waits, once the first was refused.
fn next_row(name: &str, _: &Value) -> bool {
    name == row::archive("hgl-ai", 66)
}

/// The first is refused, and what was read for it can refuse the second. It
/// does not assign it.
#[tokio::test]
async fn a_change_after_a_refusal_holds_for_the_next_task() {
    for now in [None].into_iter().chain(CHANGES.map(Some)) {
        let (p, ctx, d, changed) = two_wait(0).await;
        let event = now.map(|now| change(p.clone(), now));
        let event = async move {
            if let Some(event) = event {
                event.await;
            }
        };
        let ctx = during(&ctx, next_row, Box::pin(event));
        let outcome = answered(&p, &ctx, &d, &changed, async {}).await;
        assert_eq!(outcome, Handled::Done);
        let want: &[u64] = if now.is_none() {
            &[FIRST, 66]
        } else {
            &[FIRST]
        };
        assert_eq!(assigned(&p), want, "{now:?}");
        assert_eq!(bind_requests(&p).len(), want.len(), "{now:?}");
    }
}

/// The first is given a place, and the change comes while its bridge has the bind.
#[tokio::test]
async fn a_change_while_a_bind_waits_holds_for_the_next_task() {
    let taken = [Some(Change::Taken), None];
    for now in taken.into_iter().chain(CHANGES.map(Some)) {
        let (p, ctx, d, changed) = two_wait(9).await;
        let held = async {
            if let Some(now) = now {
                change(p.clone(), now).await;
            }
        };
        let outcome = answered(&p, &ctx, &d, &changed, held).await;
        assert_eq!(outcome, Handled::Done);
        let all = [FIRST, 77, 66];
        let want = &all[..if now.is_none() { 3 } else { 2 }];
        assert_eq!(assigned(&p), want, "{now:?}");
        assert_eq!(bind_requests(&p).len(), want.len(), "{now:?}");
    }
}

/// Another instance gives the last place away between the two. Its bridge writes
/// the bind, and the next save of the pool drops the reservation, so the place
/// shows in the seats alone.
#[tokio::test]
async fn a_place_that_another_instance_gave_is_not_given_twice() {
    let (p, ctx, d, _) = two_wait(0).await;
    let changed = room_for(&p, 2, 11).await;
    let other = {
        let (p, ctx) = (p.clone(), ctx.clone());
        async move {
            let m = serde_json::to_vec(&*LABELLED).unwrap();
            let m = Message::decode(&m, Place::new("EVT", 1)).unwrap();
            let known = bind_requests(&p).len();
            for (seq, issue) in [(12, 88), (13, 99)] {
                let m = label(&p, &m, seq, ("other", issue)).await;
                let d = dispatch();
                let outcome = answered(&p, &ctx, &d, &m, async {}).await;
                assert_eq!(outcome, Handled::Done);
                if issue == 88 {
                    written(&p, known).await;
                }
            }
        }
    };
    // The first is on record as refused.
    let refused = |name: &str, pool: &Value| {
        let row = row::within(pool);
        name == POOL && row["task"]["issue"] == 77 && row["pending"].is_null()
    };
    // It has a stack of its own, as another process has.
    let other = async { tokio::spawn(other).await.unwrap() };
    let between = during(&ctx, refused, Box::pin(other));
    let outcome = answered(&p, &between, &d, &changed, async {}).await;
    assert_eq!(outcome, Handled::Done);
    assert_eq!(assigned(&p), [FIRST, 88]);
}

fn by_rule(p: &Player, rule: &str) -> Vec<Message> {
    let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    sent.filter(|m| m.body["rule"] == rule).collect()
}

/// The question watcher reads threads and seats through `Kept`, never by
/// listing or reading every document of either prefix (#5386).
#[tokio::test]
async fn the_question_watcher_takes_threads_and_seats_from_kept() {
    for shared in [true, false] {
        let (mut p, unit, ctx, m) = setup().await;
        roomy(&p, 1).await;
        for n in 0..5 {
            let id = format!("q-{n:08x}");
            question::ask(&p, &id, Some("hgl-ai#9999")).await;
            question::answer(&p, &id, "answered").await;
        }
        let bridge = p.connect("bridge.host-a");
        for issue in 9000..9005 {
            let seat = json!({"kind":"worker","role":"impl","repo":"hgl-ai","issue":issue});
            let doc = json!({"seat":seat,"repo":"hgl-ai","issue":issue,"cleared":true,
                "bindings":[{"number":1,"host":"host-a","account":"claude-a",
                    "model":"claude-opus-5-5"}]});
            let key = format!("doc.bridge.seat.worker.impl.hgl-ai.{issue}");
            bridge.doc_create(&key, doc).await.unwrap();
        }
        let answering = p.answer_requests(&unit).await;
        let d = dispatch();
        assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
        written(&p, 0).await;

        let (counting, calls) = counted(&ctx);
        let kept = if shared {
            d.kept.clone()
        } else {
            Default::default()
        };
        let watch = tokio::spawn(hgl_ai_coordinator::watch(
            counting.hub.clone(),
            Default::default(),
            kept,
        ));
        question::ask(&p, "q-0123abcd", Some("hgl-ai#2385")).await;
        p.hub
            .until(|_| !by_rule(&p, "owner-question-asked").is_empty())
            .await;
        let asked = by_rule(&p, "owner-question-asked").remove(0);
        assert_eq!(d.handle(&ctx, &asked).await, Handled::Done);
        question::answer(&p, "q-0123abcd", "answered").await;
        p.hub
            .until(|_| !by_rule(&p, "owner-question-over").is_empty())
            .await;
        watch.abort();
        let _ = watch.await;

        let calls = std::mem::take(&mut *calls.lock().unwrap());
        let holds = |prefix: &str| {
            let hold = format!("doc_hold {prefix}");
            calls.iter().filter(|c| **c == hold).count()
        };
        let want_holds = usize::from(!shared);
        for prefix in ["doc.owner.thread.", "doc.bridge.seat."] {
            assert_eq!(holds(prefix), want_holds, "{shared} {prefix}: {calls:?}");
            for call in &calls {
                assert!(
                    !call.starts_with(&format!("doc_keys {prefix}"))
                        && !call.starts_with(&format!("doc_get {prefix}")),
                    "{shared} {call}"
                );
            }
        }
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// The allowance watcher reads usage documents through `Kept`, never by listing
/// or reading `doc.usage.account.` directly (#5386).
#[tokio::test]
async fn the_allowance_watcher_takes_usage_from_kept() {
    for shared in [true, false] {
        let (mut p, unit, ctx, m) = setup().await;
        roomy(&p, 1).await;
        let usage = p.connect("usage");
        for key in usage.doc_keys("doc.usage.account.").await.unwrap() {
            revise(&p, "usage", &key, |r| r["limit_reached"] = json!("primary")).await;
        }
        let answering = p.answer_requests(&unit).await;
        let d = dispatch();
        assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
        assert!(assigned(&p).is_empty());

        let (counting, calls) = counted(&ctx);
        let kept = if shared {
            d.kept.clone()
        } else {
            Default::default()
        };
        let watch = tokio::spawn(hgl_ai_coordinator::watch(
            counting.hub.clone(),
            Default::default(),
            kept,
        ));
        for key in usage.doc_keys("doc.usage.account.").await.unwrap() {
            revise(&p, "usage", &key, |r| {
                r.as_object_mut().unwrap().remove("limit_reached");
            })
            .await;
        }
        p.hub
            .until(|_| !by_rule(&p, "allowance-reset").is_empty())
            .await;
        watch.abort();
        let _ = watch.await;

        let calls = std::mem::take(&mut *calls.lock().unwrap());
        let prefix = "doc.usage.account.";
        let hold = format!("doc_hold {prefix}");
        let holds = calls.iter().filter(|c| **c == hold).count();
        assert_eq!(holds, usize::from(!shared), "{shared}: {calls:?}");
        for call in &calls {
            assert!(
                !call.starts_with(&format!("doc_keys {prefix}"))
                    && !call.starts_with(&format!("doc_get {prefix}")),
                "{shared} {call}"
            );
        }
        let wake = by_rule(&p, "allowance-reset").remove(0);
        assert_eq!(d.handle(&ctx, &wake).await, Handled::Done);
        assert_eq!(assigned(&p), [FIRST]);
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn recheck_reads_each_set_once_for_forty_refusals() {
    let (p, unit, ctx, m) = setup().await;
    roomy(&p, 1).await;
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    written(&p, 0).await;
    for n in 2..42 {
        let event = label(&p, &m, n, ("hgl-ai", 100 + n)).await;
        assert_eq!(d.handle(&ctx, &event).await, Handled::Done);
    }
    room::check_queue(&mut Default::default(), &ctx).await;
    let wake = room::work_events(&p, "evt.coordinator.decision").remove(0);
    handled(&p, &ctx, &d, &wake, 0).await;
    assert_eq!(assigned(&p), [FIRST]);
    assert!(answering.findings().is_empty());
}

/// An ordinary status offers no place. A rules event does ask about
/// capacity, but a repeated refusal needs no rotation through the pool.
async fn waiting_cost(waiting: u64, repo_limit: bool) -> [usize; 3] {
    let (p, unit, ctx, first) = setup().await;
    let limit = if repo_limit { 10 } else { 1 };
    roomy(&p, limit).await;
    if repo_limit {
        for key in ctx.hub.doc_keys("doc.state.pr.").await.unwrap() {
            revise(&p, "state", &key, |r| r["repo"] = json!("other")).await;
        }
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["fleet"] = json!({"open_prs":{"hgl-ai":1}});
        })
        .await;
    }
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    assert_eq!(d.handle(&ctx, &first).await, Handled::Done);
    written(&p, 0).await;
    for n in 1..=waiting {
        let queued = label(&p, &first, n + 1, ("hgl-ai", 100 + n)).await;
        assert_eq!(d.handle(&ctx, &queued).await, Handled::Done);
    }
    assert_eq!(room::waits_for(&p), vec![json!("room"); waiting as usize]);
    let status = example("lander/evt.lander.status.v1.examples/ok/ready.json");
    let mut status = Message::decode(
        &serde_json::to_vec(&status).unwrap(),
        Place::new("EVT", 100),
    )
    .unwrap();
    let (counting, calls) = counted(&ctx);
    let mut costs = [0; 3];
    for (index, cost) in costs.iter_mut().enumerate() {
        let m = match index {
            0 => status.clone(),
            1 => {
                status.place.seq += 1;
                status.env.id = "same-status".into();
                status.clone()
            }
            _ => room_for(&p, limit, 102).await,
        };
        assert_eq!(d.handle(&counting, &m).await, Handled::Done);
        let calls = std::mem::take(&mut *calls.lock().unwrap());
        *cost = calls.len();
        assert!(rows_read(&calls).is_empty(), "{calls:?}");
        assert!(*cost < 40, "{calls:?}");
    }
    assert_eq!(assigned(&p), [FIRST]);
    assert!(answering.findings().is_empty());
    costs
}

#[tokio::test]
async fn a_status_and_a_full_pool_cost_the_same_with_sixty_waiting() {
    for repo_limit in [false, true] {
        let one = waiting_cost(1, repo_limit).await;
        assert_eq!(waiting_cost(60, repo_limit).await, one, "{repo_limit}");
    }
}

#[tokio::test]
async fn cold_and_external_pool_reads_leave_ended_evidence_alone() {
    use sha2::{Digest, Sha256};
    let (p, unit, ctx, m) = setup().await;
    let own = p.connect("coordinator");
    let text = json!({"revision":1,"row":{"task":{"repo":"hgl-ai","issue":55},
        "work":{"class":null,"writers":["claude"],"asks":{},"ended":true},
        "label_id":null,"pending":null,"deferred":null}})
    .to_string();
    let part = format!("doc.coordinator.evidence.{:x}", Sha256::digest(&text));
    let key = format!("{ROWS}hgl-ai.55");
    own.doc_create(&part, json!(text)).await.unwrap();
    own.doc_create(&key, json!({"parts":[part],"comparisons":[]}))
        .await
        .unwrap();
    roomy(&p, 1).await;
    let _answering = p.answer_requests(&unit).await;
    let writer = dispatch();
    assert_eq!(writer.handle(&ctx, &m).await, Handled::Done);
    let reader = dispatch();
    let mut costs = Vec::new();
    for seq in [10, 20] {
        let other = label(&p, &m, seq, ("hgl-ai", seq)).await;
        assert_eq!(writer.handle(&ctx, &other).await, Handled::Done);
        let rules = room_for(&p, 1, seq + 1).await;
        let (calls, _) = spent(&p, &ctx, &reader, &rules).await;
        let counts = reads(&calls);
        costs.push([&key, &part].map(|k| counts.get(k.as_str()).copied().unwrap_or_default()));
    }
    assert_eq!(costs, [[0, 0], [0, 0]]);
}

/// Each reading reads `doc.rules.rules` once (beside the one refresh of live
/// tuning at entry), whatever tasks wait, and a bind that waits ends the
/// reading so the next pick sees newer rules (#8563).
#[tokio::test]
async fn rules_are_read_once_per_reading() {
    const RULES: &str = "doc.rules.rules";
    let (p, unit, ctx, m) = setup().await;
    roomy(&p, 2).await;
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    let mut known = written(&p, 0).await;
    let second = label(&p, &m, 2, ("hgl-ai", 101)).await;
    assert_eq!(d.handle(&ctx, &second).await, Handled::Done);
    known = written(&p, known).await;
    for n in 2..12 {
        let queued = label(&p, &m, 1 + n, ("hgl-ai", 100 + n)).await;
        assert_eq!(d.handle(&ctx, &queued).await, Handled::Done);
    }
    assert_eq!(assigned(&p), [FIRST, 101]);

    // One reading with 10 waiting tasks and no places given: one read for live
    // tuning plus one read for the reading.
    let no_room = room_for(&p, 2, 200).await;
    let (calls, _) = handled(&p, &ctx, &d, &no_room, 0).await;
    assert_eq!(
        reads(&calls).get(RULES).copied().unwrap_or(0),
        2,
        "{calls:?}"
    );

    // Ending one task gives one place: the bind ends the reading, so the
    // message uses two readings (one tuning refresh + two reading reads).
    let over = end(&m, 201, false);
    let (calls, _) = handled(&p, &ctx, &d, &over, 1).await;
    assert_eq!(assigned(&p), [FIRST, 101, 102]);
    assert_eq!(
        reads(&calls).get(RULES).copied().unwrap_or(0),
        3,
        "{calls:?}"
    );
    let _ = written(&p, known).await;
    assert!(answering.findings().is_empty());

    // A rules change while a bind waits ends the reading, so the next task's
    // pick sees the lower cap and does not start.
    let (p, ctx, d, changed) = two_wait(9).await;
    let lower_cap = async {
        revise(&p, "rules", RULES, |r| r["tasks_in_hand"] = json!(2)).await;
    };
    assert_eq!(
        answered(&p, &ctx, &d, &changed, lower_cap).await,
        Handled::Done
    );
    assert_eq!(assigned(&p), [FIRST, 77]);
    assert_eq!(bind_requests(&p).len(), 2);
}
