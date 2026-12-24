//! `rebuild` of a thread or a timeline. It restores all the parts, and each case
//! compares them with a fresh fold of the same events.
//! At the end, `rebuild` and a start where a fault left a document or a record.
use super::*;
use hgl_ai_kit::{Hub, WayOutcome, hub::nats::MAX_MESSAGE_BYTES};

const THREAD: &str = "doc.state.thread.demo.17";
const TIMELINE: &str = "doc.state.timeline.demo.20";

/// Two of these fill a part of the thread.
fn comment(id: u64) -> Value {
    let mut v = example("evt.forge.comment.v1", "created-with-text");
    v["env"]["id"] = json!(format!("comment-{id}"));
    v["body"]["comment"] = json!(id);
    v["body"]["body"] = json!("a".repeat(256 * 1024));
    v
}

/// One of these fills a part of the timeline, whose row copies the note's kind.
fn dropped_note(n: u64) -> Value {
    let mut v = example("evt.bridge.note.v1", "ended-drop-cleared");
    v["body"]["note"] = json!(format!("note-{n}"));
    v["body"]["kind"] = json!(format!("note.{}", "k".repeat(400_000)));
    v
}

fn numbered(events: impl IntoIterator<Item = Value>) -> Vec<(u64, Value)> {
    (1..).zip(events).collect()
}

/// Every stored part, those withdrawn included.
async fn parts(c: &Ctx, key: &str) -> BTreeMap<String, Value> {
    let mut names = c.hub.doc_keys(&format!("{key}.")).await.unwrap();
    names.push(key.into());
    let mut parts = BTreeMap::new();
    for name in names {
        if let Some(doc) = c.hub.doc_get(&name).await.unwrap() {
            parts.insert(name, doc.value);
        }
    }
    parts
}

async fn folded_anew(events: &[(u64, Value)], key: &str) -> BTreeMap<String, Value> {
    let (_, c) = context();
    let p = Projector::default();
    for (seq, v) in events {
        apply(&p, &c, v.clone(), *seq).await;
    }
    parts(&c, key).await
}

fn request(key: &str, id: &str) -> Value {
    let mut v = example("override.state.v2", "rebuild-thread");
    v["body"]["item"]["id"] = json!(key);
    v["env"]["id"] = json!(id);
    v
}

async fn ask(p: &Projector, c: &Ctx, v: &Value) -> WayOutcome {
    let req = Message::decode(&serde_json::to_vec(v).unwrap(), Place::new("REQ", 1)).unwrap();
    let ov = serde_json::from_value(req.body.clone()).unwrap();
    p.way(c, &req, &ov).await
}

async fn rebuild(p: &Projector, c: &Ctx, key: &str, id: &str) -> hgl_ai_kit::Changed {
    match ask(p, c, &request(key, id)).await {
        WayOutcome::Done(change) => change,
        WayOutcome::Refused(why) => panic!("{key}: {why}"),
    }
}

async fn put(c: &Ctx, name: &str, value: Value) {
    let old = c.hub.doc_get(name).await.unwrap().unwrap();
    c.hub.doc_update(name, value, old.revision).await.unwrap();
}

async fn lose(c: &Ctx, name: &str) {
    let old = c.hub.doc_get(name).await.unwrap().unwrap();
    c.hub.doc_delete(name, old.revision).await.unwrap();
}

async fn spoil(c: &Ctx, key: &str) {
    for name in parts(c, key).await.keys() {
        put(c, name, json!({"damaged":true})).await;
    }
}

fn sum(list: &Value, field: &str) -> u64 {
    let parts = list.as_array().unwrap().iter();
    parts.map(|part| part[field].as_u64().unwrap()).sum()
}

#[tokio::test]
async fn a_lost_part_is_restored_with_the_rest_and_the_record_lists_them() {
    for (key, events) in [
        (THREAD, numbered((1..=5).map(comment))),
        (TIMELINE, numbered((1..=3).map(dropped_note))),
    ] {
        let good = folded_anew(&events, key).await;
        assert_eq!(good.len(), 3, "{key}");
        let (_, c) = context();
        let p = Projector::default();
        for (seq, v) in &events {
            apply(&p, &c, v.clone(), *seq).await;
        }
        for (n, lost) in good.keys().enumerate() {
            lose(&c, lost).await;
            let id = format!("rebuild-{n}");
            let change = rebuild(&p, &c, key, &id).await;
            assert!(parts(&c, key).await == good, "{lost}");

            let (before, after) = (
                change.before.clone().unwrap(),
                change.after.clone().unwrap(),
            );
            assert_eq!(before.as_array().unwrap().len(), 2);
            for (row, (name, value)) in after.as_array().unwrap().iter().zip(&good) {
                let doc = c.hub.doc_get(name).await.unwrap().unwrap();
                assert_eq!(row["key"], *name);
                assert_eq!(row["revision"], doc.revision.0);
                assert_eq!(row["bytes"], serde_json::to_vec(value).unwrap().len());
                assert_eq!(row["sha256"].as_str().unwrap().len(), 64);
                assert_eq!(row["withdrawn"], false);
                assert_eq!(row.get("rows").is_some(), key == TIMELINE);
            }
            assert_eq!(after.as_array().unwrap().len(), 3);
            if key == TIMELINE {
                assert_eq!((sum(&before, "rows"), sum(&after, "rows")), (2, 3));
            }
            assert!(before.to_string().len() + after.to_string().len() < 4096);
            let first = c.hub.doc_get(key).await.unwrap().unwrap();
            assert_eq!(change.revision, Some(first.revision.0));
            // A request that has its answer gets the same again.
            let again = rebuild(&Projector::default(), &c, key, &id).await;
            assert_eq!(again, change);
        }
    }
}

#[tokio::test]
async fn a_rebuild_cut_short_after_any_write_keeps_its_first_before() {
    let names = [format!("{THREAD}.3"), format!("{THREAD}.2"), THREAD.into()];
    for (n, last) in names.iter().enumerate() {
        let (bus, c) = context();
        let service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
        for id in 1..=5 {
            let event = serde_json::to_vec(&comment(id)).unwrap();
            let place = bus.inject("evt.forge.comment", event);
            bus.until(|h| !h.events(&place).is_empty()).await;
        }
        let (_, other) = context();
        let fresh = Projector::default();
        for stored in bus.stored() {
            if stored.subject == "evt.forge.comment" {
                let event = stored.decode().unwrap();
                assert_eq!(fresh.handle(&other, &event).await, Handled::Done);
            }
        }
        let good = parts(&other, THREAD).await;
        assert_eq!(good.len(), 3);
        spoil(&c, THREAD).await;

        let v = request(THREAD, "cut-short");
        let written = bus.gate(&format!("wrote:{last}"));
        let request = bus.inject("req.state.override", serde_json::to_vec(&v).unwrap());
        written.reached().await;
        let ended = service.stop_unless(std::future::ready(())).await;
        assert!(ended.is_none());
        for (i, name) in names.iter().enumerate() {
            let doc = c.hub.doc_get(name).await.unwrap().unwrap();
            assert_eq!(doc.value == good[name], i <= n, "{name} after {last}");
        }

        let mut service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
        bus.redeliver(&request);
        service.wait(|s| s.settled.contains(&request)).await;
        service.stop().await.unwrap();
        assert!(parts(&c, THREAD).await == good, "{last}");
        let record = get(&c, "override.cut-short").await;
        assert_eq!(record["outcome"], "done", "{}", record["refusal"]);
        let damaged = json!({"damaged":true}).to_string().len() as u64;
        assert_eq!(record["before"].as_array().unwrap().len(), 3);
        assert_eq!(sum(&record["before"], "bytes"), 3 * damaged);
        // The parts are more than one event can hold, and the record still fits.
        assert!(sum(&record["after"], "bytes") > MAX_MESSAGE_BYTES as u64);
        check_override_event(&bus, &record);
    }
}

#[tokio::test]
async fn a_surplus_part_is_withdrawn_again() {
    let (_, c) = context();
    let p = Projector::default();
    let mut events = numbered((1..=5).map(comment));
    for (seq, v) in &events {
        apply(&p, &c, v.clone(), *seq).await;
    }
    let third = format!("{THREAD}.3");
    let old = parts(&c, THREAD).await[&third].clone();
    let mut deleted = comment(5);
    deleted["body"] = json!({"kind":"comment-deleted","number":17,"comment":5});
    apply(&p, &c, deleted.clone(), 6).await;
    events.push((6, deleted));
    let good = folded_anew(&events, THREAD).await;
    assert_eq!(good[THREAD]["parts"], 2);
    assert_eq!(good[&third]["withdrawn"], true);

    put(&c, &third, old).await;
    let change = rebuild(&p, &c, THREAD, "surplus").await;
    assert!(parts(&c, THREAD).await == good);
    assert_eq!(change.before.unwrap()[2]["withdrawn"], false);
    assert_eq!(change.after.unwrap()[2]["withdrawn"], true);

    // Also one that no event ever gave.
    let fourth = format!("{THREAD}.4");
    let stray = json!({"damaged":true});
    c.hub.doc_create(&fourth, stray).await.unwrap();
    rebuild(&p, &c, THREAD, "stray").await;
    let mut now = parts(&c, THREAD).await;
    let stray = now.remove(&fourth).unwrap();
    assert_eq!(
        (&stray["withdrawn"], &stray["part"]),
        (&json!(true), &json!(4))
    );
    assert!(now == good);
}

#[tokio::test]
async fn a_rebuild_leaves_out_a_skipped_event_until_it_is_given_again() {
    let (bus, c) = context();
    let p = Projector::default();
    apply(&p, &c, comment(1), 1).await;
    bus.cut(THREAD, 0);
    let second = msg(comment(2), 2);
    assert!(matches!(p.handle(&c, &second).await, Handled::Stuck(_)));
    let mut skip = skip_first();
    skip["body"]["item"]["id"] = json!("event-2");
    skip["body"]["aside"] = json!("event-2");
    apply(&p, &c, skip.clone(), 3).await;
    let mut events = vec![(1, comment(1))];
    for id in 3..=5 {
        apply(&p, &c, comment(id), id + 1).await;
        events.push((id + 1, comment(id)));
    }
    spoil(&c, THREAD).await;
    rebuild(&p, &c, THREAD, "skipped").await;
    let without = folded_anew(&events, THREAD).await;
    assert_eq!(without.len(), 2);
    assert!(parts(&c, THREAD).await == without);

    // Its place is before those that were folded since.
    assert_eq!(p.handle(&c, &second).await, Handled::Done);
    skip["body"]["way"] = json!("unskip");
    skip["body"]["request"] = json!("give-again");
    apply(&p, &c, skip, 7).await;
    events.insert(1, (2, comment(2)));
    spoil(&c, THREAD).await;
    rebuild(&p, &c, THREAD, "given-again").await;
    let whole = folded_anew(&events, THREAD).await;
    assert_eq!(whole.len(), 3);
    assert!(parts(&c, THREAD).await == whole);
}

#[tokio::test]
async fn a_newer_fold_stays_when_it_comes_during_a_rebuild() {
    for held in [format!("{THREAD}.3"), THREAD.into()] {
        let (bus, c) = context();
        let p = Projector::default();
        let mut events = numbered((1..=5).map(comment));
        for (seq, v) in &events {
            apply(&p, &c, v.clone(), *seq).await;
        }
        spoil(&c, THREAD).await;
        let writing = bus.gate(&format!("put:{held}"));
        let newer = Projector::default();
        tokio::join!(rebuild(&p, &c, THREAD, "overtaken"), async {
            writing.reached().await;
            apply(&newer, &c, comment(6), 6).await;
            writing.open();
        });
        events.push((6, comment(6)));
        assert!(parts(&c, THREAD).await == folded_anew(&events, THREAD).await);
        apply(&newer, &c, comment(7), 7).await;
        events.push((7, comment(7)));
        assert!(parts(&c, THREAD).await == folded_anew(&events, THREAD).await);
    }
}

#[tokio::test]
async fn an_expired_timeline_is_refused_until_its_task_is_reopened() {
    let key = "doc.state.timeline.hgl-ai.2385";
    let mut histories = Vec::new();
    for damage in [true, false] {
        let (bus, clock) = MemoryHub::scripted();
        let c = Ctx {
            unit: "state".into(),
            hub: Arc::new(bus.connect("state")),
        };
        bus.connect("rules")
            .doc_create("doc.rules.rules", json!({"timeline_kept":"5m"}))
            .await
            .unwrap();
        let p = Projector::default();
        apply(&p, &c, example("evt.forge.issue.v1", "closed"), 1).await;
        clock.advance(chrono::Duration::minutes(5));
        if damage {
            let line = args(&["state", "get", key]);
            let shown = command::run(c.hub.as_ref(), &line).await.unwrap_err();
            lose(&c, key).await;
            let refused = ask(&p, &c, &request(key, "expired")).await;
            assert_eq!(refused, WayOutcome::Refused(shown.to_string()));
            assert!(parts(&c, key).await.is_empty());
        }
        apply(&p, &c, example("evt.forge.issue.v1", "opened"), 2).await;
        if damage {
            lose(&c, key).await;
            rebuild(&p, &c, key, "reopened").await;
        }
        histories.push(parts(&c, key).await);
    }
    assert!(histories[0] == histories[1]);
    let first = &histories[0][key];
    assert_eq!(first["rows"].as_array().unwrap().len(), 2);
    assert!(first.get("done_at").is_none());
}

#[tokio::test]
async fn a_key_of_a_part_or_with_no_event_is_refused() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, comment(1), 1).await;
    for (n, (key, why)) in (1..).zip([
        ("doc.state.thread.demo.17.2", "invalid rebuild"),
        ("doc.state.timeline.demo.17.2", "invalid rebuild"),
        ("doc.state.thread.demo.99", "no events for that key"),
        ("doc.state.timeline.demo.99", "no events for that key"),
    ]) {
        let refused = ask(&p, &c, &request(key, &format!("refused-{n}"))).await;
        assert_eq!(refused, WayOutcome::Refused(why.into()), "{key}");
    }
    // The first version of the request does not have these targets.
    let mut old = request(THREAD, "old");
    old["env"]["v"] = json!(1);
    let refused = ask(&p, &c, &old).await;
    assert_eq!(refused, WayOutcome::Refused("invalid rebuild".into()));
}

fn labelled(issue: u64) -> Value {
    let mut v = example("evt.forge.issue.v1", "labelled");
    v["body"]["number"] = json!(issue);
    v
}

/// A row that names an event which state never had.
async fn misplace(c: &Ctx, key: &str) -> Value {
    let good = c.hub.doc_get(key).await.unwrap().unwrap().value;
    let mut bad = good.clone();
    bad["folded"]["place"] = json!(900);
    bad["priority"] = json!("of a fault");
    put(c, key, bad).await;
    good
}

#[tokio::test]
async fn a_row_that_names_an_unknown_later_event_stops_no_rebuild_start_or_event() {
    let key = "doc.state.task.hgl-ai.2399";
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, labelled(2399), 1).await;

    let good = misplace(&c, key).await;
    let change = rebuild(&p, &c, key, "misplaced").await;
    assert_eq!(change.before.unwrap()["folded"]["place"], 900);
    assert_eq!(parts(&c, key).await[key], good);

    misplace(&c, key).await;
    let service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
    service.stop().await.unwrap();
    assert_eq!(parts(&c, key).await[key], good);

    let p = Projector::default();
    apply(&p, &c, labelled(2400), 2).await;
    misplace(&c, key).await;
    apply(&p, &c, labelled(2399), 3).await;
    let row = &parts(&c, key).await[key];
    assert_eq!(row["folded"]["place"], 3);
    assert_ne!(row["priority"], "of a fault");
}

#[tokio::test]
async fn a_row_with_no_event_is_withdrawn_by_a_rebuild_and_can_come_back() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, labelled(2399), 1).await;
    let stray = "doc.state.task.hgl-ai.77";
    let mut row = get(&c, "task.hgl-ai.2399").await;
    row["issue"] = json!(77);
    row["folded"] = json!({"id":"gone","place":900});
    c.hub.doc_create(stray, row.clone()).await.unwrap();
    let listed = async || {
        let shown = command::run(c.hub.as_ref(), &args(&["status"]))
            .await
            .unwrap();
        let tasks = shown.value["tasks"].as_array().unwrap().clone();
        tasks.iter().any(|t| t["issue"] == 77)
    };
    assert!(listed().await);

    let change = rebuild(&p, &c, stray, "stray").await;
    assert_eq!(change.before, Some(row));
    assert!(!listed().await);
    let left = parts(&c, stray).await[stray].clone();
    assert_eq!(left["withdrawn"], true);
    assert_eq!(left["folded"], json!({"id":"event-1","place":1}));
    assert_eq!(rebuild(&p, &c, stray, "stray").await.after, Some(left));

    apply(&p, &c, labelled(77), 2).await;
    assert!(listed().await);
}

#[tokio::test]
async fn a_thread_with_no_event_is_withdrawn_with_all_its_parts() {
    let (_, c) = context();
    let p = Projector::default();
    for (seq, v) in numbered((1..=5).map(comment)) {
        apply(&p, &c, v, seq).await;
    }
    let good = parts(&c, THREAD).await;
    let stray = "doc.state.thread.demo.99";
    for (name, value) in &good {
        let mut value = value.clone();
        value["issue"] = json!(99);
        value["folded"] = json!({"id":"gone","place":900});
        let name = name.replacen(THREAD, stray, 1);
        c.hub.doc_create(&name, value).await.unwrap();
    }
    let change = rebuild(&p, &c, stray, "stray").await;
    assert!(change.revision.is_some());
    let left = parts(&c, stray).await;
    assert_eq!(left.len(), good.len());
    assert!(left.values().all(|v| v["withdrawn"] == true));
    assert!(parts(&c, THREAD).await == good);
    assert_eq!(rebuild(&p, &c, stray, "stray").await, change);
    let refused = ask(&p, &c, &request(stray, "again")).await;
    assert_eq!(
        refused,
        WayOutcome::Refused("no events for that key".into())
    );
}

#[tokio::test]
async fn a_rebuild_whose_journal_is_lost_stops_neither_a_start_nor_an_event() {
    let (_, c) = context();
    apply(&Projector::default(), &c, labelled(2399), 1).await;
    let key = "doc.state.task.hgl-ai.2399";
    let good = parts(&c, key).await;
    let cut_short = json!({"rebuild":"lost","reject":false});

    put(&c, "doc.state.event.writer", cut_short.clone()).await;
    put(&c, key, json!({"damaged":true})).await;
    let service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
    service.stop().await.unwrap();
    assert_eq!(parts(&c, key).await, good);

    put(&c, "doc.state.event.writer", cut_short).await;
    apply(&Projector::default(), &c, labelled(2400), 2).await;
    assert_eq!(get(&c, "task.hgl-ai.2400").await["issue"], 2400);
}

#[tokio::test]
async fn a_stall_names_the_command_that_gets_past_it() {
    let (bus, c) = context();
    let p = Projector::default();
    bus.cut("doc.state.task.hgl-ai.2399", 0);
    let Handled::Stuck(why) = p.handle(&c, &msg(labelled(2399), 1)).await else {
        panic!("the write was cut")
    };
    assert!(
        why.contains("`hgl-ai state override skip event-1 "),
        "{why}"
    );
    for key in ["usual.hgl-ai", "day.2026-12-22"] {
        let line = args(&["state", "override", "rebuild", key, "--reason", "x"]);
        let why = command::run(c.hub.as_ref(), &line).await.unwrap_err();
        let why = why.to_string();
        assert!(why.contains("`hgl-ai state override rebuild` of"), "{why}");
    }
}
