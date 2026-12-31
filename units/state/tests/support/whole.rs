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
async fn a_partial_task_with_no_event_gets_its_identity_from_the_key() {
    use hgl_ai_kit::testing::schema::Schemas;
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, labelled(2399), 1).await;
    let key = "doc.state.task.demo.1";
    let partial = json!({"repo":"demo"});
    c.hub.doc_create(key, partial.clone()).await.unwrap();

    let change = rebuild(&p, &c, key, "partial").await;
    assert_eq!(change.before, Some(partial));
    let left = get(&c, "task.demo.1").await;
    assert_eq!(change.after.as_ref(), Some(&left));
    // The coordinator reads this exact row in a_bad_document_is_an_error_until_it_is_mended.
    assert_eq!(
        left,
        json!({"repo":"demo","issue":1,"withdrawn":true,"folded":{"id":"event-1","place":1}})
    );
    let schema = std::path::Path::new("contracts/state/doc.state.task.v3.schema.json");
    let errors = Schemas::built().validate(schema, &left);
    assert!(errors.is_empty(), "{errors:?}");

    let service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
    service.stop().await.unwrap();
    assert_eq!(get(&c, "task.demo.1").await, left);
    assert_eq!(
        rebuild(&Projector::default(), &c, key, "partial").await,
        change
    );
}

#[tokio::test]
async fn a_new_rebuild_can_mend_an_incomplete_withdrawal() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, labelled(2399), 1).await;
    let key = "doc.state.task.a_2eb_5fc.42";
    let partial = json!({"withdrawn":true,"folded":{"id":"event-1","place":1}});
    c.hub.doc_create(key, partial.clone()).await.unwrap();
    let change = rebuild(&p, &c, key, "mend").await;
    assert_eq!(change.before, Some(partial));
    assert_eq!(
        change.after.unwrap(),
        json!({"repo":"a.b_c","issue":42,"withdrawn":true,"folded":{"id":"event-1","place":1}})
    );
    assert_eq!(
        ask(&p, &c, &request(key, "again")).await,
        WayOutcome::Refused("no events for that key".into())
    );
}

#[tokio::test]
async fn a_rebuild_does_not_guess_a_task_from_an_invalid_key() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, labelled(2399), 1).await;
    for (n, suffix) in ["demo.0", "demo.01", "demo_2F.1", "_2edemo.1", "demo.1.2"]
        .iter()
        .enumerate()
    {
        let key = format!("doc.state.task.{suffix}");
        let rev = c
            .hub
            .doc_create(&key, json!({"repo":"demo"}))
            .await
            .unwrap();
        let req = request(&key, &format!("invalid-{n}"));
        assert_eq!(
            ask(&p, &c, &req).await,
            WayOutcome::Refused("invalid task key".into())
        );
        assert_eq!(c.hub.doc_get(&key).await.unwrap().unwrap().revision, rev);
    }
}

#[tokio::test]
async fn replay_withdraws_a_partial_task_by_its_key_when_its_event_is_skipped() {
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, labelled(2399), 1).await;
    apply(&p, &c, skip_first(), 2).await;
    let key = "doc.state.task.hgl-ai.2399";
    let partial = json!({"folded":{"id":"event-1","place":1}});
    put(&c, key, partial.clone()).await;
    let change = rebuild(&p, &c, key, "skipped").await;
    assert_eq!(change.before, Some(partial));
    assert_eq!(
        change.after.unwrap(),
        json!({"repo":"hgl-ai","issue":2399,"withdrawn":true,"folded":{"id":"event-2","place":2}})
    );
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

/// A row of a task that no event gives.
async fn stray_task(c: &Ctx) -> (&'static str, Value) {
    let row = json!({"repo":"hgl-ai","issue":77,"state":{"name":"QUEUED"},
        "folded":{"id":"gone","place":900}});
    let key = "doc.state.task.hgl-ai.77";
    c.hub.doc_create(key, row.clone()).await.unwrap();
    (key, row)
}

/// Take the document away, or leave `left` of it.
async fn damage(c: &Ctx, name: &str, left: Option<&Value>) {
    match left {
        Some(left) => put(c, name, left.clone()).await,
        None => lose(c, name).await,
    }
}

/// What a fault can leave of a record of `key`: nothing, no record, one with no
/// change, one of another change, and one that does not fit its digest.
fn left_of_journal(key: &str) -> [Option<Value>; 5] {
    let other = json!({"before":1,"after":2,"revision":3});
    [
        None,
        Some(json!({})),
        Some(json!({"key":key,"change":{}})),
        Some(json!({"key":key,"change":other})),
        Some(json!({"key":key,"change":other,"sum":"0"})),
    ]
}

#[tokio::test]
async fn a_rebuild_whose_journal_is_lost_or_damaged_keeps_its_one_answer() {
    let journal = "doc.state.rebuild.once";
    let folded = "doc.state.task.hgl-ai.2399";
    let stray = "doc.state.task.hgl-ai.77";
    for key in [folded, stray] {
        for left in left_of_journal(key) {
            // As after a stop between the target's write and the result's, and
            // as after one before the kit's record, once another event came.
            for then in ["asked again", "an event", "a start", "after an event"] {
                let at = format!("{key} {left:?} {then}");
                let (_, c) = context();
                let p = Projector::default();
                apply(&p, &c, labelled(2399), 1).await;
                if key == stray {
                    stray_task(&c).await;
                } else {
                    put(&c, key, json!({"damaged":true})).await;
                }
                let change = rebuild(&p, &c, key, "once").await;
                let written = parts(&c, key).await;
                if then == "after an event" {
                    apply(&Projector::default(), &c, labelled(2400), 2).await;
                }
                damage(&c, journal, left.as_ref()).await;
                if then == "an event" {
                    apply(&Projector::default(), &c, labelled(2400), 2).await;
                } else if then == "a start" {
                    let service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
                    service.stop().await.unwrap();
                }
                let again = rebuild(&Projector::default(), &c, key, "once").await;
                assert_eq!(again, change, "{at}");
                assert_eq!(parts(&c, key).await, written, "{at}");

                // It does not act twice.
                put(&c, key, json!({"damaged":"later"})).await;
                let again = rebuild(&Projector::default(), &c, key, "once").await;
                assert_eq!(again, change, "{at}");
                assert_eq!(parts(&c, key).await[key]["damaged"], "later", "{at}");
            }
        }
    }
}

/// A thread of three parts that no event gives.
async fn stray_thread(c: &Ctx) -> &'static str {
    let key = "doc.state.thread.demo.99";
    for n in 1..=3 {
        let name = if n == 1 {
            key.to_owned()
        } else {
            format!("{key}.{n}")
        };
        let part = json!({"repo":"demo","issue":99,"part":n,"folded":{"id":"gone","place":900}});
        c.hub.doc_create(&name, part).await.unwrap();
    }
    key
}

#[tokio::test]
async fn a_rebuild_in_parts_whose_journal_is_lost_or_damaged_keeps_its_one_answer() {
    let journal = "doc.state.rebuild.once";
    for left in left_of_journal("doc.state.thread.demo.99") {
        for running in [false, true] {
            let (bus, c) = context();
            let p = Projector::default();
            apply(&p, &c, labelled(2399), 1).await;
            let key = stray_thread(&c).await;
            let change = if running {
                let wrote = bus.gate(&format!("wrote:{key}.3"));
                let (change, ()) = tokio::join!(rebuild(&p, &c, key, "once"), async {
                    wrote.reached().await;
                    damage(&c, journal, left.as_ref()).await;
                    wrote.open();
                });
                change
            } else {
                let change = rebuild(&p, &c, key, "once").await;
                damage(&c, journal, left.as_ref()).await;
                change
            };
            let before = change.before.clone().unwrap();
            let before = before.as_array().unwrap();
            assert_eq!(before.len(), 3);
            assert!(before.iter().all(|part| part["withdrawn"] == false));
            put(&c, key, json!({"damaged":"later"})).await;
            let again = rebuild(&Projector::default(), &c, key, "once").await;
            assert_eq!(again, change, "{left:?} {running}");
            assert_eq!(parts(&c, key).await[key]["damaged"], "later");
        }
    }
}

#[tokio::test]
async fn a_rebuild_does_not_take_an_unfinished_journal_for_its_answer() {
    let (bus, c) = context();
    let p = Projector::default();
    apply(&p, &c, labelled(2399), 1).await;
    let (key, row) = stray_task(&c).await;
    let event = msg(labelled(2400), 2);
    let other = Projector::default();
    let wrote = bus.gate(&format!("wrote:{key}"));
    let (answered, answer) = tokio::sync::oneshot::channel();
    let (change, early) = tokio::join!(
        async {
            let change = rebuild(&p, &c, key, "once").await;
            answered.send(()).unwrap();
            change
        },
        async {
            wrote.reached().await;
            lose(&c, "doc.state.rebuild.once").await;
            // The other has written the journal again, and not finished it.
            let finishing = bus.gate(&format!("put:{key}"));
            let (early, ()) = tokio::join!(other.handle(&c, &event), async {
                finishing.reached().await;
                wrote.open();
                answer.await.unwrap();
                finishing.open();
            });
            early
        }
    );
    assert_eq!(change.before, Some(row));
    assert_eq!(change.after.as_ref(), parts(&c, key).await.get(key));
    // The rebuild took the writer over meanwhile, so the event comes again.
    assert!(matches!(early, Handled::Stuck(_)));
    assert_eq!(other.handle(&c, &event).await, Handled::Done);
    assert_eq!(rebuild(&other, &c, key, "once").await, change);
}

#[tokio::test]
async fn a_record_of_parts_that_is_too_large_says_whether_a_shorter_reason_helps() {
    use hgl_ai_kit::hub::nats::MAX_DOC_BYTES;
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, labelled(2399), 1).await;
    let key = stray_thread(&c).await;
    let mut long = request(key, "long");
    long["body"]["reason"] = json!("x".repeat(MAX_DOC_BYTES));
    let WayOutcome::Refused(why) = ask(&p, &c, &long).await else {
        panic!("the record cannot hold the reason")
    };
    assert!(why.contains("shorter reason"), "{why}");
    for n in 4..=6_000 {
        let part = json!({"repo":"demo","issue":99,"part":n,"folded":{"id":"gone","place":900}});
        let name = format!("{key}.{n}");
        c.hub.doc_create(&name, part).await.unwrap();
    }
    let WayOutcome::Refused(why) = ask(&p, &c, &request(key, "many")).await else {
        panic!("the record cannot list the parts")
    };
    assert!(why.contains("no event gives this document"), "{why}");
    assert!(!why.contains("shorter reason"), "{why}");
}

#[tokio::test]
async fn a_journal_lost_or_damaged_under_a_running_rebuild_is_written_again() {
    for left in left_of_journal("doc.state.task.hgl-ai.77") {
        let (bus, c) = context();
        let p = Projector::default();
        apply(&p, &c, labelled(2399), 1).await;
        let (key, row) = stray_task(&c).await;
        let wrote = bus.gate(&format!("wrote:{key}"));
        let (change, ()) = tokio::join!(rebuild(&p, &c, key, "once"), async {
            wrote.reached().await;
            damage(&c, "doc.state.rebuild.once", left.as_ref()).await;
            wrote.open();
        });
        assert_eq!(change.before, Some(row), "{left:?}");
        assert_eq!(change.after.as_ref(), parts(&c, key).await.get(key));
        let written = c.hub.doc_get(key).await.unwrap().unwrap();
        assert_eq!(change.revision, Some(written.revision.0));
    }
}

#[tokio::test]
async fn a_damaged_copy_never_replaces_an_intact_journal() {
    let copy = "doc.state.rebuild-copy.once";
    let task = "doc.state.task.hgl-ai.77";
    let thread = "doc.state.thread.demo.99";
    for key in [task, thread] {
        for left in left_of_journal(key) {
            for takeover in [false, true] {
                let (_, c) = context();
                let p = Projector::default();
                apply(&p, &c, labelled(2399), 1).await;
                stray_task(&c).await;
                stray_thread(&c).await;
                let change = rebuild(&p, &c, key, "once").await;
                if takeover {
                    apply(&Projector::default(), &c, labelled(2400), 2).await;
                }
                damage(&c, copy, left.as_ref()).await;
                let again = rebuild(&Projector::default(), &c, key, "once").await;
                assert_eq!(again, change, "{key} {left:?}");
                // It is mended, so it stands in for the journal again.
                lose(&c, "doc.state.rebuild.once").await;
                put(&c, key, json!({"damaged":"later"})).await;
                let again = rebuild(&Projector::default(), &c, key, "once").await;
                assert_eq!(again, change, "{key} {left:?}");
                assert_eq!(parts(&c, key).await[key]["damaged"], "later");
            }
        }
    }
}

#[tokio::test]
async fn an_intact_record_of_another_request_is_never_the_answer() {
    let task = "doc.state.task.hgl-ai.2399";
    let thread = "doc.state.thread.demo.99";
    for key in [task, thread] {
        for takeover in [false, true] {
            for record in ["rebuild", "rebuild-copy"] {
                let (_, c) = context();
                let p = Projector::default();
                apply(&p, &c, labelled(2399), 1).await;
                stray_thread(&c).await;
                put(&c, key, json!({"damaged":1})).await;
                let other = rebuild(&p, &c, key, "other").await;
                put(&c, key, json!({"damaged":"again"})).await;
                let change = rebuild(&p, &c, key, "once").await;
                assert_ne!(other.before, change.before);
                if takeover {
                    apply(&Projector::default(), &c, labelled(2400), 2).await;
                }
                let misplaced = get(&c, &format!("{record}.other")).await;
                put(&c, &format!("doc.state.{record}.once"), misplaced).await;
                put(&c, key, json!({"damaged":"later"})).await;
                // The second finds the record that the first has mended.
                for _ in 0..2 {
                    let again = rebuild(&Projector::default(), &c, key, "once").await;
                    assert_eq!(again, change, "{key} {record} {takeover}");
                }
                assert_eq!(parts(&c, key).await[key]["damaged"], "later");
            }
        }
    }
}

#[tokio::test]
async fn a_result_of_another_key_in_the_copys_place_does_not_hold_a_rebuild_in_parts() {
    let (bus, c) = context();
    let (first, second) = (Projector::default(), Projector::default());
    apply(&first, &c, labelled(2399), 1).await;
    let (task, _) = stray_task(&c).await;
    let key = stray_thread(&c).await;
    rebuild(&first, &c, task, "other").await;
    let foreign = get(&c, "rebuild-copy.other").await;
    let wrote = bus.gate(&format!("wrote:{key}.3"));
    let (change, late) = tokio::join!(rebuild(&first, &c, key, "once"), async {
        wrote.reached().await;
        put(&c, "doc.state.rebuild-copy.once", foreign).await;
        // It finds the unfinished journal, and finishes.
        let late = rebuild(&second, &c, key, "once").await;
        wrote.open();
        late
    });
    assert_eq!(late, change);
    assert_eq!(get(&c, "rebuild-copy.once").await["change"], json!(change));
    assert!(
        parts(&c, key)
            .await
            .values()
            .all(|v| v["withdrawn"] == true)
    );
}

#[tokio::test]
async fn a_late_attempt_in_parts_leaves_the_copy_of_the_result() {
    let (bus, c) = context();
    let (first, second) = (Projector::default(), Projector::default());
    apply(&first, &c, labelled(2399), 1).await;
    let key = stray_thread(&c).await;
    let copy = "doc.state.rebuild-copy.once";
    let wrote = bus.gate(&format!("wrote:{key}.3"));
    let (answered, answer) = tokio::sync::oneshot::channel();
    let (change, late) = tokio::join!(
        async {
            let change = rebuild(&first, &c, key, "once").await;
            answered.send(()).unwrap();
            change
        },
        async {
            wrote.reached().await;
            // The second has read the unfinished journal.
            let reading = bus.gate(&format!("get:{copy}"));
            let (late, ()) = tokio::join!(rebuild(&second, &c, key, "once"), async {
                reading.reached().await;
                wrote.open();
                answer.await.unwrap();
                reading.open();
            });
            late
        }
    );
    assert_eq!(late, change);
    assert_eq!(get(&c, "rebuild-copy.once").await["change"], json!(change));
    lose(&c, "doc.state.rebuild.once").await;
    put(&c, key, json!({"damaged":"later"})).await;
    assert_eq!(rebuild(&second, &c, key, "once").await, change);
    assert_eq!(parts(&c, key).await[key]["damaged"], "later");
}

#[tokio::test]
async fn an_answer_in_parts_waits_for_its_copy() {
    let (bus, c) = context();
    let p = Projector::default();
    apply(&p, &c, labelled(2399), 1).await;
    let key = stray_thread(&c).await;
    // The first write is of the start, the second of the result.
    bus.cut("doc.state.rebuild-copy.once", 1);
    let change = rebuild(&p, &c, key, "once").await;
    assert_eq!(get(&c, "rebuild-copy.once").await["change"], json!(change));
    apply(&p, &c, labelled(2400), 2).await;
    lose(&c, "doc.state.rebuild.once").await;
    put(&c, key, json!({"damaged":"later"})).await;
    assert_eq!(rebuild(&p, &c, key, "once").await, change);
    assert_eq!(parts(&c, key).await[key]["damaged"], "later");
}

#[tokio::test]
async fn an_answer_that_changed_nothing_also_outlives_its_journal() {
    let journal = "doc.state.rebuild.once";
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, labelled(2399), 1).await;
    let key = "doc.state.task.hgl-ai.2399";
    let change = rebuild(&p, &c, key, "once").await;
    assert_eq!(change.before, change.after);
    lose(&c, journal).await;
    put(&c, key, json!({"damaged":"later"})).await;
    assert_eq!(rebuild(&p, &c, key, "once").await, change);
    assert_eq!(parts(&c, key).await[key]["damaged"], "later");

    // Refused, and then its events come.
    for (key, event) in [
        ("doc.state.task.hgl-ai.77", labelled(77)),
        (THREAD, comment(1)),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        apply(&p, &c, labelled(2399), 1).await;
        let refused = ask(&p, &c, &request(key, "once")).await;
        let none = WayOutcome::Refused("no events for that key".into());
        assert_eq!(refused, none, "{key}");
        lose(&c, journal).await;
        apply(&p, &c, event, 2).await;
        put(&c, key, json!({"damaged":"later"})).await;
        assert_eq!(ask(&p, &c, &request(key, "once")).await, none, "{key}");
        assert_eq!(parts(&c, key).await[key]["damaged"], "later");
    }
}

#[tokio::test]
async fn a_lost_journal_with_no_copy_stops_nothing_and_spends_its_request() {
    let key = "doc.state.task.hgl-ai.2399";
    for unreadable in [false, true] {
        let (_, c) = context();
        apply(&Projector::default(), &c, labelled(2399), 1).await;
        let good = parts(&c, key).await;
        if unreadable {
            let journal = "doc.state.rebuild.lost";
            c.hub.doc_create(journal, json!({})).await.unwrap();
        }
        // As a build before the copy wrote it.
        let named = json!({"rebuild":"lost","reject":false});
        put(&c, "doc.state.event.writer", named).await;
        put(&c, key, json!({"damaged":true})).await;
        let service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
        service.stop().await.unwrap();
        assert_eq!(parts(&c, key).await, good);

        put(&c, key, json!({"damaged":true})).await;
        let p = Projector::default();
        let WayOutcome::Refused(why) = ask(&p, &c, &request(key, "lost")).await else {
            panic!("a request of unknown outcome acted")
        };
        assert!(why.contains("is not known"), "{why}");
        rebuild(&p, &c, key, "new").await;
        assert_eq!(parts(&c, key).await, good);
    }
}

#[tokio::test]
async fn a_stray_row_is_withdrawn_also_with_an_empty_index() {
    let (_, c) = context();
    let p = Projector::default();
    let (key, row) = stray_task(&c).await;
    let change = rebuild(&p, &c, key, "stray").await;
    assert_eq!(change.before, Some(row.clone()));
    let left = &parts(&c, key).await[key];
    assert_eq!(left["withdrawn"], true);
    assert_eq!(left["folded"], row["folded"]);
    // The thread's parts go the same way.
    let thread = "doc.state.thread.demo.99";
    let part = json!({"repo":"demo","issue":99,"folded":row["folded"]});
    c.hub.doc_create(thread, part).await.unwrap();
    rebuild(&p, &c, thread, "stray-thread").await;
    assert_eq!(parts(&c, thread).await[thread]["withdrawn"], true);

    // One that names no event waits for the first that state folds.
    let bare = "doc.state.task.hgl-ai.78";
    let row = json!({"repo":"hgl-ai","issue":78});
    c.hub.doc_create(bare, row).await.unwrap();
    let WayOutcome::Refused(why) = ask(&p, &c, &request(bare, "early")).await else {
        panic!("no event to name")
    };
    assert!(why.contains("folded no event yet"), "{why}");
    apply(&p, &c, labelled(77), 1).await;
    let back = &parts(&c, key).await[key];
    assert_eq!(back["folded"]["place"], 1);
    assert!(back.get("withdrawn").is_none());
    rebuild(&p, &c, bare, "later").await;
    assert_eq!(parts(&c, bare).await[bare]["withdrawn"], true);
}

#[tokio::test]
async fn a_stray_row_too_large_for_the_record_is_not_said_to_mend_itself() {
    use hgl_ai_kit::hub::nats::MAX_DOC_BYTES;
    let (_, c) = context();
    let p = Projector::default();
    apply(&p, &c, labelled(2399), 1).await;
    let (key, mut row) = stray_task(&c).await;
    row["pad"] = json!("");
    let room = MAX_DOC_BYTES - serde_json::to_vec(&row).unwrap().len();
    row["pad"] = json!("x".repeat(room - 32));
    put(&c, key, row.clone()).await;
    let WayOutcome::Refused(why) = ask(&p, &c, &request(key, "large")).await else {
        panic!("the record cannot hold it")
    };
    assert!(why.contains("no event gives this document"), "{why}");
    apply(&p, &c, labelled(2400), 2).await;
    assert!(parts(&c, key).await[key] == row);
}

#[tokio::test]
async fn a_reader_of_a_missing_part_names_the_rebuild_that_restores_it() {
    let (_, c) = context();
    let p = Projector::default();
    for (seq, v) in numbered((1..=3).map(dropped_note)) {
        apply(&p, &c, v, seq).await;
    }
    let good = parts(&c, TIMELINE).await;
    let second = format!("{TIMELINE}.2");
    let status = args(&["status", "demo#20"]);
    let get_second = args(&["state", "get", &second]);
    let whole = command::run(c.hub.as_ref(), &status).await.unwrap().value;
    for (n, lost) in [second.as_str(), TIMELINE].into_iter().enumerate() {
        lose(&c, lost).await;
        for line in [&status, &get_second] {
            let why = command::run(c.hub.as_ref(), line).await.unwrap_err();
            let way = "`hgl-ai state override rebuild timeline.demo.20 ";
            assert!(why.to_string().contains(way), "{line:?}: {why}");
        }
        rebuild(&p, &c, TIMELINE, &format!("part-{n}")).await;
        assert!(parts(&c, TIMELINE).await == good);
        let shown = command::run(c.hub.as_ref(), &status).await.unwrap();
        assert!(shown.value == whole);
    }

    // A first part that is withdrawn while a later one is not.
    let mut gone = good[TIMELINE].clone();
    gone["withdrawn"] = json!(true);
    put(&c, TIMELINE, gone.clone()).await;
    for line in [&status, &get_second] {
        let why = command::run(c.hub.as_ref(), line).await.unwrap_err();
        let way = "`hgl-ai state override rebuild timeline.demo.20 ";
        assert!(why.to_string().contains(way), "{line:?}: {why}");
    }
    rebuild(&p, &c, TIMELINE, "withdrawn-first").await;
    assert!(parts(&c, TIMELINE).await == good);
    for name in good.keys() {
        put(&c, name, gone.clone()).await;
    }
    let why = command::run(c.hub.as_ref(), &status).await.unwrap_err();
    assert_eq!(why.to_string(), "no such document");
}

#[tokio::test]
async fn an_unskip_that_fails_asks_for_a_new_one_which_is_then_done() {
    let (bus, c) = context();
    bus.only("req.*.override", &["operator"]);
    let mut service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
    let operator = bus.connect("operator");
    let key = "doc.state.task.hgl-ai.2399";
    let mut event = labelled(2399);
    event["env"]["id"] = json!("held");
    bus.cut(key, 0);
    let place = bus.inject("evt.forge.issue", serde_json::to_vec(&event).unwrap());
    let held = service.wait(|s| s.stuck.is_some()).await;
    let why = held.stuck.clone().unwrap().1;
    assert!(why.contains("override skip held "), "{why}");
    let line = |way| args(&["state", "override", way, "held", "--reason", "x"]);
    // State folds the record of each way, and refuses an unskip meanwhile.
    let records = |s: &hgl_ai_kit::service::Status, n: usize| {
        let later = s.handled.iter().filter(|(p, _, _)| p.seq > place.seq);
        later.count() >= n
    };
    command::run(&operator, &line("skip")).await.unwrap();
    service.wait(|s| records(s, 1)).await;

    bus.cut(key, 0);
    let why = command::run(&operator, &line("unskip")).await.unwrap_err();
    let why = why.to_string();
    assert!(why.contains("`hgl-ai state override unskip held "), "{why}");
    assert!(!why.contains("override skip"), "{why}");
    service.wait(|s| records(s, 2)).await;
    command::run(&operator, &line("unskip")).await.unwrap();
    assert_eq!(get(&c, "task.hgl-ai.2399").await["issue"], 2399);
    service.stop().await.unwrap();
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

#[tokio::test]
async fn a_rejected_result_copy_returns_the_delivery_and_releases_the_service() {
    use hgl_ai_kit::hub::memory::Ev;
    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let rejecting = rejection::RejectOnce::new(c.hub.clone());
    let mut service = hgl_ai_state::start(rejecting.clone()).await.unwrap();
    saved::give(&bus, &mut service, saved::issue(17), 1).await;
    spoil(&c, THREAD).await;
    rejecting.refuse(Some("doc.state.rebuild-copy.held"));
    let req = request(THREAD, "held");
    let place = bus.inject("req.state.override", serde_json::to_vec(&req).unwrap());
    bus.until(|h| !h.events(&place).is_empty()).await;
    let events = bus.events(&place);
    let [Ev::Nak(delay)] = events.as_slice() else {
        panic!("{events:?}")
    };
    assert!(!delay.is_zero());
    assert!(
        c.hub
            .doc_get("doc.state.override.held")
            .await
            .unwrap()
            .is_none()
    );
    let journal = get(&c, "rebuild.held").await;
    assert!(journal["change"]["revision"].is_u64());
    bus.only("req.*.health", &["operator"]);
    saved::health(&bus.connect("operator")).await;
    saved::give(&bus, &mut service, saved::issue(18), 2).await;
    rejecting.refuse(None);
    clock.advance(chrono::Duration::from_std(*delay).unwrap());
    service.wait(|s| s.settled.contains(&place)).await;
    service.stop().await.unwrap();
    assert_eq!(get(&c, "override.held").await["outcome"], "done");
    assert_eq!(
        get(&c, "rebuild-copy.held").await["change"],
        journal["change"]
    );
}

#[tokio::test]
async fn expiry_checks_revisions_and_reopen_restores_middle_parts_from_the_index() {
    let (bus, mut c) = context();
    let counted = rejection::RejectOnce::new(c.hub.clone());
    c.hub = counted.clone();
    bus.connect("rules")
        .doc_create("doc.rules.rules", json!({}))
        .await
        .unwrap();
    let p = Projector::saving_as("expiry", 1);
    let issue = |name| {
        let mut event = example("evt.forge.issue.v1", name);
        event["env"]["about"]["repo"] = json!("demo");
        event["body"]["number"] = json!(20);
        event
    };
    let mut events = numbered((1..=3).map(dropped_note));
    for (seq, event) in &events {
        apply(&p, &c, event.clone(), *seq).await;
    }
    let key = format!("{TIMELINE}.2");
    let removal = counted.hold_removal(&key);
    let close = msg(issue("closed"), 4);
    let changed = json!({"changed":true});
    let (answer, ()) = tokio::join!(p.handle(&c, &close), async {
        removal.reached.notified().await;
        put(&c, &key, changed.clone()).await;
        removal.open.notify_one();
    });
    assert!(matches!(answer, Handled::Stuck(_)));
    assert_eq!(c.hub.doc_get(&key).await.unwrap().unwrap().value, changed);
    apply(&p, &c, issue("closed"), 4).await;
    assert!(parts(&c, TIMELINE).await.is_empty());
    saved::entries(&counted);
    apply(&Projector::saving_as("expiry", 1), &c, issue("opened"), 5).await;
    assert!(saved::entries(&counted).contains(&1));
    events.extend([(4, issue("closed")), (5, issue("opened"))]);
    assert!(parts(&c, TIMELINE).await == folded_anew(&events, TIMELINE).await);
}
