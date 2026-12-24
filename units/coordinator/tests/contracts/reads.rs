//! What one message reads of the hub (#4854): each document at most once,
//! however many tasks are in hand or wait.
use super::*;
use review::routing::altered::counted;
use room::{assigned, end, label, roomy};
use std::collections::{BTreeMap, BTreeSet};

/// What a message reads once for all its tasks, by prefix.
const ONCE: [&str; 6] = [
    "doc.bridge.seat.",
    "doc.state.task.",
    "doc.state.pr.",
    "doc.state.thread.",
    "doc.owner.thread.",
    "doc.usage.account.",
];
const ROWS: &str = "doc.coordinator.task.";
const FIRST: u64 = 2385;
const IN_HAND: u64 = 30;
const WAITING: u64 = 20;

/// Each bridge writes the binds that it was asked for from the `from`th on.
async fn written(p: &Player, from: usize) -> usize {
    let binds = bind_requests(p);
    for bind in &binds[from..] {
        let mut binding = bind.body.clone();
        let worker = binding.as_object_mut().unwrap().remove("worker").unwrap();
        let (repo, issue) = (&worker["repo"], &worker["issue"]);
        let key = format!(
            "doc.bridge.seat.worker.impl.{}.{issue}",
            repo.as_str().unwrap()
        );
        let doc = json!({"seat":worker,"repo":repo,"issue":issue,"bindings":[binding]});
        let bridge = p.connect(&format!("bridge.{}", bind.body["host"].as_str().unwrap()));
        bridge.doc_create(&key, doc).await.unwrap();
    }
    binds.len()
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

/// No document that is read once was read again, but for the seat of a bind.
fn assert_once(calls: &[String], bound: &[Message]) {
    let mut seen = BTreeSet::new();
    for (of, n) in reads(calls) {
        let Some(prefix) = ONCE.into_iter().find(|prefix| of.starts_with(prefix)) else {
            continue;
        };
        seen.insert(prefix);
        let asked = bound.iter().filter(|b| {
            let w = &b.body["worker"];
            of == format!(
                "doc.bridge.seat.worker.impl.{}.{}",
                w["repo"].as_str().unwrap(),
                w["issue"]
            )
        });
        let most = 1 + asked.count();
        assert!(n <= most, "{of}: read {n} times, not {most}");
    }
    assert_eq!(seen, ONCE.into(), "the event has to use each of them");
}

/// The tasks whose rows were read. The whole list was not.
fn rows_read(calls: &[String]) -> BTreeSet<u64> {
    let reads = reads(calls);
    assert_eq!(reads.get(ROWS), None);
    let rows = reads.into_keys().filter_map(|of| of.strip_prefix(ROWS));
    rows.map(|key| key.rsplit('.').next().unwrap().parse().unwrap())
        .collect()
}

#[tokio::test]
async fn a_message_reads_each_document_once_and_rows_only_of_what_it_changes() {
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
    let tasks = IN_HAND + WAITING;
    for n in 1..tasks {
        let m = label(&p, &m, 1 + n, ("hgl-ai", 100 + n)).await;
        assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
        known = written(&p, known).await;
    }
    let in_hand: Vec<_> = [FIRST].into_iter().chain(101..100 + IN_HAND).collect();
    assert_eq!(assigned(&p), in_hand);

    // Rules that make room for two more, and each that waits is tried.
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(IN_HAND + 2);
    })
    .await;
    let e = example("rules/evt.rules.changed.v1.examples/ok/set.json");
    let e = serde_json::to_vec(&e).unwrap();
    let changed = Message::decode(&e, Place::new("EVT", 200)).unwrap();
    let (counting, calls) = counted(&ctx);
    assert_eq!(d.handle(&counting, &changed).await, Handled::Done);
    let next = [100 + IN_HAND, 101 + IN_HAND];
    assert_eq!(assigned(&p)[in_hand.len()..], next);
    assert_once(&calls.lock().unwrap(), &bind_requests(&p)[known..]);
    known = written(&p, known).await;

    // The end of the first gives its place to the next in the same message. Only
    // these, the last one saved before, and the one that finds no place are read.
    let (counting, calls) = counted(&ctx);
    let over = end(&m, 201, false);
    assert_eq!(d.handle(&counting, &over).await, Handled::Done);
    let next = 102 + IN_HAND;
    assert_eq!(assigned(&p).last(), Some(&next));
    let calls = calls.lock().unwrap();
    assert_once(&calls, &bind_requests(&p)[known..]);
    let changed = BTreeSet::from([FIRST, next - 1, next, next + 1]);
    let read = rows_read(&calls);
    assert!(read.is_subset(&changed), "{read:?}");
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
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
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(9);
    })
    .await;
    let e = example("rules/evt.rules.changed.v1.examples/ok/set.json");
    let e = serde_json::to_vec(&e).unwrap();
    let changed = Message::decode(&e, Place::new("EVT", 10)).unwrap();
    let (counting, calls) = counted(&ctx);
    assert_eq!(d.handle(&counting, &changed).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST, 77, 66, 88]);
    assert_eq!(reads(&calls.lock().unwrap()).get(ROWS), Some(&1));
    assert!(answering.findings().is_empty());
}
