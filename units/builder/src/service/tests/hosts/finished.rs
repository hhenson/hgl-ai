//! hgl-ai#6569: no build request waits for tree, and finished places go without an event.
use super::*;
use crate::lane::scripted::Script;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use tokio::sync::oneshot;

const PLACE: &str = "host-a=demo=12";
const ROW: &str = "doc.builder.retire.host-a.demo.12";

type Hook = Mutex<Option<Box<dyn FnOnce() + Send>>>;

/// The next command of tree with `hook` says that it runs, and then waits.
fn hold(hook: &Hook) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (begun, begins) = oneshot::channel();
    let (go, going) = mpsc::channel();
    *hook.lock().unwrap() = Some(Box::new(move || {
        let _ = begun.send(());
        let _ = going.recv();
    }));
    (begins, go)
}

async fn site() -> (MemoryHub, ScriptedClock, Site, Arc<Script>) {
    let (memory, clock) = fleet();
    memory.unit("state", "state", false);
    let site = Site::scripted(&memory, LINUX).await;
    let script = site.worker.lane.cfg.script.clone().unwrap();
    (memory, clock, site, script)
}

fn listed(script: &Script, rows: Value) {
    script.tree.lock().unwrap().list = Some(rows);
}

fn row(key: &str, life: impl Into<Value>) -> Value {
    json!({"host":LINUX,"key":key,"path":"unused","kind":"task","life":life.into()})
}

fn removed(script: &Script) -> Vec<String> {
    script.tree.lock().unwrap().removed.clone()
}

async fn journal(h: &dyn Hub) -> Value {
    h.doc_get(ROW)
        .await
        .unwrap()
        .map_or(Value::Null, |d| d.value)
}

fn event(kind: &str, id: &str, about: Value, body: Value) -> Value {
    json!({"env":{"id":id,"kind":kind,"v":if kind == "evt.coordinator.decision" {2} else {1},
        "time":"20261218T172001Z","sender":"test","about":about},"body":body})
}

fn decision(issue: u64, action: &str, trigger: u64) -> Value {
    let id = format!("end-{trigger}-{issue}");
    let about = json!({"repo":"demo","issue":issue});
    let body = json!({"action":action,"state":"applied","trigger":trigger,"rule":"task-end",
        "to":null,"reason":"task ended","candidates":[]});
    event("evt.coordinator.decision", &id, about, body)
}

fn stamp(at: hgl_ai_kit::Time) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn issue_event(kind: &str, issue: u64, closed_at: &str) -> Value {
    let mut body = json!({"kind":kind,"number":issue});
    if kind == "issue-closed" {
        body["closed_at"] = closed_at.into();
    }
    let id = format!("{kind}-{issue}-{closed_at}").replace(':', "");
    event("evt.forge.issue", &id, json!({"repo":"demo"}), body)
}

/// The issue is closed now, with no landing: when, and the decision on it.
fn close(memory: &MemoryHub, issue: u64) -> (String, Message) {
    let at = stamp(memory.connect("state").clock().now());
    let cause = inject(memory, &issue_event("issue-closed", issue, &at))
        .place
        .seq;
    (at, inject(memory, &decision(issue, "closed", cause)))
}

/// The landing of task 12 with one artifact, and its build.
fn landing() -> (Value, String) {
    let mut event = landed(&"b".repeat(40)).to_json();
    event["env"]["about"]["issue"] = 12.into();
    event["body"]["units"][0]["platforms"] = json!(["linux-x86_64"]);
    let place = hgl_ai_kit::Place::new("EVT", 1);
    let m = Message::decode(event.to_string().as_bytes(), place).unwrap();
    (event, next_id(&m, "demo-linux-x86_64"))
}

fn inject(memory: &MemoryHub, event: &Value) -> Message {
    let kind = event["env"]["kind"].as_str().unwrap();
    let bytes = event.to_string().into_bytes();
    let place = memory.inject(kind, bytes.clone());
    let place = place.with_accepted_at(memory.connect("state").clock().now());
    Message::decode(&bytes, place).unwrap()
}

/// Other events, so that the next one is at `seq`.
fn fill(memory: &MemoryHub, seq: u64) {
    while inject(
        memory,
        &event("evt.test.other", "other", json!({}), json!({})),
    )
    .place
    .seq + 1
        < seq
    {}
}

/// The state unit's document of task 12, closed at `at`.
async fn task(memory: &MemoryHub, at: &str, landed: Option<u64>) {
    let state = memory.connect("state");
    // The last event is a later one of the task, such as a label.
    let mut doc = json!({"repo":"demo","issue":12,"folded":{"place":900,"id":"label"},
        "closed_at":at});
    if let Some(place) = landed {
        doc["landed"] = json!({"place":place});
    }
    owner::replace(&state, "doc.state.task.demo.12", doc)
        .await
        .unwrap();
}

/// A build of task 12 in one life of it.
async fn built(h: &dyn Hub, id: &str, life: u64, status: &str) {
    let ask = json!({"request":{"env":{"about":{"repo":"demo","issue":12}},
        "body":{"repo":"demo","id":id,"life":life}}});
    let r = json!({"id":id,"repo":"demo","unit":"demo","purpose":"ready","host":LINUX,
        "status":status,"asked":ask});
    h.doc_create(&key(id), r).await.unwrap();
}

fn hours(n: i64) -> chrono::Duration {
    chrono::Duration::hours(n)
}

#[tokio::test(start_paused = true)]
async fn requests_are_answered_beside_a_cleanup_a_list_and_their_own_checkout() {
    let (memory, clock, site, script) = site().await;
    let h = site.h.as_ref();
    log_fixture(&site.worker.lane.cfg.root, h, b"abcdef").await;
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    let mut service = site.serve().await;
    let asker = memory.connect("bridge.host-a");
    let accepted = async |id: &str| {
        let mut ask = ready(id).id(id);
        ask.body["id"] = id.into();
        let until = asker.clock().now() + chrono::Duration::seconds(60);
        let answer = reply(asker.request(ask, until).await);
        assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
    };
    let tester = memory.connect("tester");
    let piece = async |id: &str| {
        let body = json!({"id":FIRST,"step":"artifacts/check/report","bytes":"0-3"});
        let until = tester.clock().now() + chrono::Duration::seconds(60);
        let ask = Draft::new("req.builder.artifact", body).id(id);
        let answer = reply(tester.request(ask, until).await);
        assert_eq!(answer.body["state"], "done", "{}", answer.body);
        let data = answer.body["value"]["data"].as_str().unwrap();
        assert_eq!(STANDARD.decode(data).unwrap(), b"rep");
    };

    // A removal of tree's is held, and an override comes before the build. Tree can hold it
    // up by the clone of the repository, so the place that it names is no matter.
    let (removes, removal) = hold(&script.remove);
    inject(&memory, &decision(13, "closed", 0));
    removes.await.unwrap();
    memory.only("req.builder.override", &["operator"]);
    let operator = memory.connect("operator");
    let until = operator.clock().now() + chrono::Duration::minutes(5);
    let body = json!({"way":"tree-remove","item":{"id":"host-a=demo=14","host":LINUX},
        "reason":"a test"});
    let over = operator.request(
        Draft::new("req.builder.override", body).v(3).id("over"),
        until,
    );
    let beside = async {
        service
            .wait(|s| s.deferred.contains(&"over".to_owned()))
            .await;
        piece("beside-a-removal").await;

        // The checkout of the build itself is held too.
        let (makes, make) = hold(&script.make);
        accepted(SECOND).await;
        makes.await.unwrap();
        let row = get(h, SECOND).await.unwrap().value;
        assert!(row["published"].is_null(), "{row}");
        make.send(()).unwrap();
        assert!(removed(&script).is_empty());

        removal.send(()).unwrap();
        let told = |m: &MemoryHub| {
            let mut writes = m.writes().into_iter();
            writes.any(|w| w.name == "doc.builder.removal.over" && !w.value["done"].is_null())
        };
        memory.until(told).await;
        clock.advance(chrono::Duration::minutes(2));
    };
    let (answer, ()) = tokio::join!(over, beside);
    let answer = reply(answer);
    assert_eq!(answer.body["state"], "done", "{}", answer.body);
    assert_eq!(
        removed(&script),
        [
            "host-a=demo=13 --life 0",
            "host-a=demo=14 --salvage --id over"
        ]
    );

    let (lists, list) = hold(&script.list);
    clock.advance(chrono::Duration::minutes(10));
    lists.await.unwrap();
    piece("beside-a-list").await;
    accepted(THIRD).await;
    list.send(()).unwrap();
    service.stop().await.unwrap();
    ownership.abort();
}

#[tokio::test(start_paused = true)]
async fn the_place_of_a_task_that_is_closed_goes_without_an_event() {
    let mut in_use = row(&format!("{PLACE}=test"), 70);
    in_use["user"] = json!({"kind":"run","run":FIRST});
    let mine = row(PLACE, 70);
    let other = row("host-b=demo=12", 70);
    let main = row("host-a=demo", Value::Null);
    let minutes = chrono::Duration::minutes;
    for (rows, ago, place, goes) in [
        (json!([mine]), hours(1), 90, true),
        (json!([mine]), hours(200), 90, true),
        // Its own events come first.
        (json!([mine]), minutes(59), 90, false),
        // What was closed is an earlier life than the place's.
        (json!([mine]), hours(9), 69, false),
        (json!([row(PLACE, Value::Null)]), hours(9), 90, false),
        (json!([mine, in_use]), hours(9), 90, false),
        (json!([other]), hours(9), 90, false),
        (json!([main]), hours(9), 90, false),
    ] {
        let (memory, clock, site, script) = site().await;
        let h = site.h.as_ref();
        fill(&memory, place);
        clock.advance(hours(20));
        let (at, _) = close(&memory, 12);
        clock.advance(ago);
        // What comes later does not hide the closure.
        fill(&memory, 140);
        inject(&memory, &issue_event("issue-labelled", 12, ""));
        listed(&script, rows.clone());
        site.worker.end_finished(h).await.unwrap();
        assert!(removed(&script).is_empty(), "no word of the task");
        task(&memory, &at, None).await;
        site.worker.end_finished(h).await.unwrap();
        let expected: &[&str] = if goes {
            &["host-a=demo=12 --life 70"]
        } else {
            &[]
        };
        assert_eq!(removed(&script), expected, "{rows} {ago} {place}");
        assert_eq!(journal(h).await.is_null(), !goes);
    }
}

/// Places of an EVT that was made again start low: the end at 60 is older than life 20.
#[tokio::test(start_paused = true)]
async fn an_end_of_the_event_stream_before_ends_no_life_of_this_one() {
    let (memory, clock, site, script) = site().await;
    let h = site.h.as_ref();
    fill(&memory, 60);
    let (at, _) = close(&memory, 12);
    task(&memory, &at, None).await;
    // Of the first EVT, and saved in the journal too.
    let end = json!({"place":60,"evt":crate::service::finished::made(h).await.unwrap()});
    memory.remake_stream("EVT");
    clock.advance(hours(9));
    listed(&script, json!([row(PLACE, 20)]));
    built(h, FIRST, 20, "queued").await;
    // The decision comes now, and another event stands at the place that it names.
    let now = stamp(clock_now(&memory));
    for other in [
        issue_event("issue-closed", 13, &now),
        issue_event("issue-opened", 12, ""),
    ] {
        fill(&memory, 60);
        inject(&memory, &other);
        let late = inject(&memory, &decision(12, "closed", 60));
        site.worker.handle(site.h.clone(), &late).await.unwrap();
        site.worker.end_finished(h).await.unwrap();
        assert_eq!(journal(h).await["unproven"], true);
        memory.remake_stream("EVT");
        clock.advance(hours(9));
    }
    let part = json!({"ended":true,"builds":[],"end":end});
    site.worker
        .record_landing(h, "demo", 12, part)
        .await
        .unwrap();
    assert!(removed(&script).is_empty());
    assert_eq!(journal(h).await["unproven"], true);
    assert_eq!(get(h, FIRST).await.unwrap().value["status"], "queued");

    // Closed in this EVT as well: that ends it.
    fill(&memory, 60);
    let (at, _) = close(&memory, 12);
    clock.advance(hours(1));
    task(&memory, &at, None).await;
    site.worker.end_finished(h).await.unwrap();
    assert_eq!(removed(&script), ["host-a=demo=12 --life 20"]);
    assert_eq!(journal(h).await["done"], true);
}

fn clock_now(memory: &MemoryHub) -> hgl_ai_kit::Time {
    memory.connect("state").clock().now()
}

/// EVT is made again, and a life of the new one takes the place, while tree lists.
#[tokio::test(start_paused = true)]
async fn an_end_is_compared_with_a_life_of_its_own_event_stream() {
    let (memory, clock, site, script) = site().await;
    let h = site.h.as_ref();
    fill(&memory, 80);
    let (_, end) = close(&memory, 12);
    listed(&script, json!([row(PLACE, 20)]));
    let hub = memory.clone();
    *script.list.lock().unwrap() = Some(Box::new(move || {
        clock.advance(hours(1));
        hub.remake_stream("EVT");
    }));
    site.worker.handle(site.h.clone(), &end).await.unwrap();
    assert!(removed(&script).is_empty());
    assert_eq!(journal(h).await["unproven"], true);
}

/// The rules of a task's end hold: the builds of the landing are waited for, and without
/// word of them the place stays.
#[tokio::test(start_paused = true)]
async fn a_finished_place_waits_for_the_builds_that_its_landing_names() {
    let (memory, clock, site, script) = site().await;
    let h = site.h.as_ref();
    listed(&script, json!([row(PLACE, 70)]));
    fill(&memory, 80);
    let (event, id) = landing();
    let landed = inject(&memory, &event);
    fill(&memory, 90);
    let at = stamp(clock_now(&memory));
    inject(&memory, &issue_event("issue-closed", 12, &at));
    clock.advance(hours(2));

    // This host heard only that the task ended. One artifact has no claim yet.
    let half = json!({"ended":true});
    site.worker
        .record_landing(h, "demo", 12, half)
        .await
        .unwrap();
    // Closed, with no word of a landing or that there was none, and by another event.
    for place in [None, Some(79)] {
        task(&memory, &at, place).await;
        site.worker.end_finished(h).await.unwrap();
        assert!(journal(h).await["builds"].is_null());
    }
    task(&memory, &at, Some(80)).await;
    site.worker.end_finished(h).await.unwrap();
    assert_eq!(journal(h).await["builds"], json!([id]));
    assert!(removed(&script).is_empty());

    artifact(h, &landed, &id, "pass").await;
    site.worker.resume_landings(h).await.unwrap();
    assert_eq!(removed(&script)[0], "host-a=demo=12 --life 70");
    assert_eq!(journal(h).await["done"], true);
}

/// The build of a landing's artifact, on another host.
async fn artifact(h: &dyn Hub, landed: &Message, id: &str, status: &str) {
    let asked = landing::artifacts(landed).unwrap().remove(0).asked;
    let claim = json!({"host":MAC,"landing":12,"asked":asked});
    h.doc_create(&landing::claim_doc(id), claim).await.unwrap();
    let artifact = json!({"id":id,"repo":"demo","unit":"demo","purpose":"artifact",
        "host":MAC,"landing":12,"status":status,"asked":asked});
    h.doc_create(&key(id), artifact).await.unwrap();
}

/// Work of an earlier life that is under way or waits for the operator keeps its row.
#[tokio::test(start_paused = true)]
async fn an_unfinished_end_is_settled_before_those_of_later_lives() {
    for state in ["waiting_for_salvage", "salvaged"] {
        let (memory, clock, site, script) = site().await;
        let h = site.h.as_ref();
        // Life 85 ends by a landing with an artifact, and life 95 without one.
        fill(&memory, 90);
        let (event, id) = landing();
        let landed = inject(&memory, &event);
        let second = inject(&memory, &decision(12, "landed", 90));
        fill(&memory, 99);
        let (at, third) = close(&memory, 12);
        clock.advance(hours(2));
        task(&memory, &at, None).await;
        let evt = crate::service::finished::made(h).await.unwrap();
        built(h, FIRST, 70, "pass").await;
        built(h, SECOND, 95, "pass").await;
        listed(&script, json!([row(PLACE, 95)]));
        let old = json!({"repo":"demo","issue":12,"ended":true,"builds":[],(state):true,
            "end":{"place":80,"evt":evt}});
        h.doc_create(ROW, old.clone()).await.unwrap();
        site.worker.end_finished(h).await.unwrap();
        assert_eq!(journal(h).await, old);
        if state == "salvaged" {
            // Only what the salvage left is still to be done. The place is of a later life.
            site.worker.resume_landings(h).await.unwrap();
            assert_eq!(get(h, FIRST).await.unwrap().value["gone"], true);
            assert_eq!(journal(h).await["done"], true);
            assert!(removed(&script).is_empty());
            assert!(get(h, SECOND).await.unwrap().value["gone"].is_null());
        }
        // They are given again too.
        for m in [&second, &third, &second, &third] {
            site.worker.handle(site.h.clone(), m).await.unwrap();
        }
        if state == "waiting_for_salvage" {
            let mut all = old.clone();
            all["ended_seq"] = third.place.seq.into();
            all["next"] = json!({"ended":true,"builds":[id],"end":{"place":99,"evt":evt}});
            assert_eq!(journal(h).await, all);
            assert!(site.worker.finish_salvage(h, "demo", 12).await.unwrap());
        }
        // The artifact of life 85 is waited for, though life 95 landed nothing.
        assert_eq!(journal(h).await["builds"], json!([id]));
        assert!(journal(h).await["salvaged"].is_null());
        assert!(removed(&script).is_empty());
        artifact(h, &landed, &id, "pass").await;
        site.worker.resume_landings(h).await.unwrap();
        assert_eq!(removed(&script), ["host-a=demo=12 --life 95"]);
        let row = journal(h).await;
        assert_eq!(
            (&row["done"], &row["end"]["place"]),
            (&json!(true), &json!(99))
        );
        assert_eq!(get(h, SECOND).await.unwrap().value["gone"], true);
    }
}

/// The task is opened again, its place taken and let go before the cleanup runs.
#[tokio::test(start_paused = true)]
async fn an_end_that_an_event_told_spares_the_life_that_came_after_it() {
    let (memory, _, site, script) = site().await;
    let h = site.h.as_ref();
    fill(&memory, 80);
    let (_, end) = close(&memory, 12);
    built(h, FIRST, 70, "pass").await;
    built(h, SECOND, 95, "queued").await;
    listed(&script, json!([row(PLACE, 95)]));
    site.worker.handle(site.h.clone(), &end).await.unwrap();
    assert!(removed(&script).is_empty());
    assert_eq!(journal(h).await["end"]["place"], 80);
    assert_eq!(get(h, SECOND).await.unwrap().value["status"], "queued");

    // The end of that life. An event of another task, or of none, is no proof of one.
    fill(&memory, 97);
    let mut other = landing().0;
    other["env"]["about"]["issue"] = 13.into();
    let other = inject(&memory, &other).place.seq;
    for cause in [other, 9999] {
        let end = inject(&memory, &decision(12, "closed", cause));
        site.worker.handle(site.h.clone(), &end).await.unwrap();
        assert!(removed(&script).is_empty());
    }
    fill(&memory, 110);
    let (_, end) = close(&memory, 12);
    site.worker.handle(site.h.clone(), &end).await.unwrap();
    assert_eq!(removed(&script), ["host-a=demo=12 --life 95"]);
    let gone = get(h, SECOND).await.unwrap().value;
    assert_eq!(
        (&gone["status"], &gone["gone"]),
        (&json!("not-run"), &json!(true))
    );
}

/// Tree is never told an end above the life of the place: it would remove one that came since.
/// So the builder itself refuses a late build of an ended life.
#[tokio::test(start_paused = true)]
async fn a_host_without_a_checkout_makes_none_for_an_ended_life() {
    let (memory, clock, site, script) = site().await;
    let h = site.h.as_ref();
    fill(&memory, 80);
    let (_, end) = close(&memory, 12);
    site.worker.handle(site.h.clone(), &end).await.unwrap();
    assert_eq!(removed(&script), ["host-a=demo=12 --life 0"]);
    // An end that names no event takes nothing from that.
    let word = inject(&memory, &decision(12, "closed", 0));
    site.worker.handle(site.h.clone(), &word).await.unwrap();
    assert_eq!(journal(h).await["done"], true);
    built(h, FIRST, 70, "queued").await;
    built(h, SECOND, 81, "queued").await;
    built(h, THIRD, 0, "queued").await;
    let over = async |id: &str| {
        let r = get(h, id).await.unwrap().value;
        let cancel = Cancel::default();
        let Err(why) = site.worker.prepare(h, &r, &[], &cancel).await else {
            return false;
        };
        why.to_string().ends_with("of the task has ended")
    };
    assert!(over(FIRST).await);
    // One without a life takes the place as tree has it.
    assert!(!over(SECOND).await && !over(THIRD).await);
    // The numbers of an EVT made since say nothing of that end.
    clock.advance(hours(1));
    memory.remake_stream("EVT");
    assert!(!over(FIRST).await);
}

/// The events of three lives come in any order, and each names its builds.
#[test]
fn a_late_end_keeps_its_builds_and_lowers_no_later_one() {
    let end = |place: u64, builds: Value| json!({"ended":true,"builds":builds,"end":{"place":place,"evt":"a"}});
    let of = |row: &Value| (row["end"]["place"].clone(), row["builds"].clone());
    let mut row = json!({"repo":"demo","issue":12});
    for part in [
        end(80, json!([])),
        end(99, json!([])),
        end(90, json!(["b"])),
        end(70, json!(["a"])),
        end(90, json!(["b"])),
    ] {
        landing::join(&mut row, &part, false);
    }
    assert_eq!(of(&row), (json!(80), json!(["a"])));
    assert_eq!(of(&row["next"]), (json!(99), json!(["b"])));
    row["done"] = true.into();
    row["ended_seq"] = 150.into();
    assert!(landing::follow(&mut row));
    assert_eq!(of(&row), (json!(99), json!(["b"])));
    assert_eq!(row["past"]["place"], 80);
    assert_eq!(row["ended_seq"], 150);
}

/// The operator's word on an earlier life can come after the task was opened again.
#[tokio::test(start_paused = true)]
async fn a_word_that_names_no_closure_does_not_show_that_nothing_landed() {
    let (memory, clock, site, script) = site().await;
    fill(&memory, 80);
    inject(&memory, &decision(12, "closed", 0));
    let at = stamp(clock_now(&memory));
    let cause = inject(&memory, &issue_event("issue-closed", 12, &at));
    inject(&memory, &decision(12, "closed", 0));
    clock.advance(hours(2));
    task(&memory, &at, None).await;
    listed(&script, json!([row(PLACE, 70)]));
    let h = site.h.as_ref();
    site.worker.end_finished(h).await.unwrap();
    assert!(journal(h).await.is_null());
    inject(&memory, &decision(12, "closed", cause.place.seq));
    site.worker.end_finished(h).await.unwrap();
    assert_eq!(removed(&script), ["host-a=demo=12 --life 70"]);
}

/// Each event read costs a request to the hub, also one of another kind.
#[tokio::test(start_paused = true)]
async fn one_reading_of_the_events_serves_all_finished_tasks() {
    let (memory, clock, site, script) = site().await;
    let state = memory.connect("state");
    let tasks = 12..52_u64;
    let mut rows = Vec::new();
    for issue in tasks.clone() {
        let (at, _) = close(&memory, issue);
        let doc = json!({"repo":"demo","issue":issue,"closed_at":at});
        let name = format!("doc.state.task.demo.{issue}");
        state.doc_create(&name, doc).await.unwrap();
        rows.push(row(&format!("host-a=demo={issue}"), 0));
        fill(&memory, issue * 60);
    }
    // The last closure has no decision yet.
    let open = inject(
        &memory,
        &issue_event("issue-closed", 60, &stamp(clock_now(&memory))),
    );
    let doc = json!({"repo":"demo","issue":60,"closed_at":open.body["closed_at"]});
    state
        .doc_create("doc.state.task.demo.60", doc)
        .await
        .unwrap();
    rows.push(row("host-a=demo=60", 0));
    clock.advance(hours(2));
    listed(&script, Value::Array(rows));
    let count = Arc::new(AtomicUsize::new(0));
    let counted = count.clone();
    let counts = faulty::Faulty::picked(&site.h, move |call, _, _| {
        counted.fetch_add(usize::from(call == "event_next"), Ordering::Relaxed);
        faulty::Fault::No
    });
    let reads = || count.load(Ordering::Relaxed);
    site.worker.end_finished(counts.as_ref()).await.unwrap();
    assert_eq!(removed(&script).len(), tasks.count());
    let events = usize::try_from(open.place.seq).unwrap();
    let first = reads();
    assert!(first <= events + 512, "{first} reads of {events} events");
    // What was read is not read again.
    site.worker.end_finished(counts.as_ref()).await.unwrap();
    assert!(reads() - first <= 1);
}

/// The life that the request is about is known before it waits for the cleanups.
#[tokio::test(start_paused = true)]
async fn an_override_removes_only_the_life_that_stood_when_it_came() {
    let ask = json!({"env":{"id":"over","kind":"req.builder.override","v":3,
        "time":"20261218T172001Z","sender":"operator"},"body":{"way":"tree-remove",
        "item":{"id":PLACE,"host":LINUX},"reason":"a test"}});
    let name = "doc.builder.removal.over";
    // What stands when it comes and when its turn has come, and what tree is asked.
    for (before, after, args) in [
        (
            json!([row(PLACE, 70)]),
            json!([row(PLACE, 90)]),
            Some("--life 70 "),
        ),
        (json!([row(PLACE, 70)]), json!([]), Some("--life 70 ")),
        (json!([]), json!([]), Some("")),
        (json!([]), json!([row(PLACE, 90)]), None),
        (
            json!([row(PLACE, Value::Null)]),
            json!([row(PLACE, 90)]),
            None,
        ),
        // Opened after the request.
        (json!([row(PLACE, 95)]), json!([row(PLACE, 95)]), None),
    ] {
        let (memory, clock, site, script) = site().await;
        let h = site.h.as_ref();
        let place = hgl_ai_kit::Place::new("REQ", 1).with_accepted_at(clock_now(&memory));
        let m = Message::decode(ask.to_string().as_bytes(), place).unwrap();
        clock.advance(hours(1));
        fill(&memory, 95);
        inject(&memory, &issue_event("issue-opened", 12, ""));
        built(h, FIRST, 70, "pass").await;
        built(h, SECOND, 90, "pass").await;
        // Another end waits for the operator, that of life 90.
        let evt = crate::service::finished::made(h).await.unwrap();
        let waits = json!({"repo":"demo","issue":12,"ended":true,"builds":[],
            "waiting_for_salvage":true,"end":{"place":93,"evt":evt}});
        h.doc_create(ROW, waits.clone()).await.unwrap();
        listed(&script, before.clone());
        let held = site.worker.cleanup.lock().await;
        assert!(site.worker.removal(site.h.clone(), &m).await.is_none());
        let wrote = |m: &MemoryHub| m.writes().iter().any(|w| w.name == name);
        memory.until(wrote).await;
        listed(&script, after.clone());
        // A builder that stopped before tree's answer was saved asks under the same id.
        let saved = h.doc_get(name).await.unwrap().unwrap().value;
        drop(held);
        let over = |m: &MemoryHub| {
            let mut all = m.writes().into_iter().filter(|w| w.name == name);
            all.any(|w| !w.value["done"].is_null() || !w.value["refused"].is_null())
        };
        memory.until(over).await;
        let outcome = site.worker.removal(site.h.clone(), &m).await.unwrap();
        assert_eq!(
            matches!(outcome, WayOutcome::Done(_)),
            args.is_some(),
            "{before}"
        );
        let expected = args.map(|life| format!("{PLACE} --salvage {life}--id over"));
        assert_eq!(removed(&script), Vec::from_iter(expected.clone()));
        if saved["target"]["life"] == 70 {
            let gone = async |id| get(h, id).await.unwrap().value["gone"] == true;
            assert!(gone(FIRST).await);
            // The row and the builds of the later life are not what was removed.
            let stands = !after.as_array().unwrap().is_empty();
            assert_eq!(gone(SECOND).await, !stands);
            assert_eq!(journal(h).await == waits, stands);
        }
        let Some(expected) = expected else { continue };
        let old = h.doc_get(name).await.unwrap().unwrap();
        h.doc_update(name, saved, old.revision).await.unwrap();
        let writes = memory.writes().len();
        assert!(site.worker.removal(site.h.clone(), &m).await.is_none());
        memory
            .until(|m: &MemoryHub| m.writes()[writes..].iter().any(|w| w.name == name))
            .await;
        assert_eq!(removed(&script), [expected.clone(), expected]);
    }
}

/// The decision alone names the builds of the landing that it is by.
#[tokio::test(start_paused = true)]
async fn an_end_by_a_landing_names_its_builds_before_the_landing_is_handled() {
    let (memory, _, site, script) = site().await;
    let h = site.h.as_ref();
    let (event, id) = landing();
    let cause = inject(&memory, &event).place.seq;
    let end = inject(&memory, &decision(12, "landed", cause));
    site.worker.handle(site.h.clone(), &end).await.unwrap();
    assert_eq!(journal(h).await["builds"], json!([id]));
    assert!(removed(&script).is_empty());
}

/// Another build can have the ID of a landed artifact, which then gets the next one. The
/// cleanup waits for that one, whichever of the two events comes first.
#[tokio::test(start_paused = true)]
async fn a_cleanup_waits_for_the_artifact_under_the_id_that_it_got() {
    for decision_first in [true, false] {
        let (memory, _, site, script) = site().await;
        let h = site.h.as_ref();
        let (event, id) = landing();
        let landed = inject(&memory, &event);
        let end = inject(&memory, &decision(12, "landed", landed.place.seq));
        if decision_first {
            site.worker.handle(site.h.clone(), &end).await.unwrap();
            assert_eq!(journal(h).await["builds"], json!([id]));
        }
        built(h, &id, 0, "pass").await;
        site.worker.handle(site.h.clone(), &landed).await.unwrap();
        site.worker.handle(site.h.clone(), &end).await.unwrap();
        let second = next_id(&landed, "demo-linux-x86_64-1");
        let row = journal(h).await;
        assert_eq!(row["builds"], json!([second]), "{decision_first}");
        assert_eq!(row["ended_seq"], end.place.seq);
        assert!(row["next"].is_null() && row["instead"].is_null(), "{row}");
        assert!(removed(&script).is_empty());
        assert_eq!(get(h, &second).await.unwrap().value["landing"], 12);
    }
}

#[tokio::test(start_paused = true)]
async fn the_document_of_a_task_is_found_under_the_key_of_its_repository() {
    let (memory, clock, site, script) = site().await;
    listed(&script, json!([row("host-a=a.b_c=12", 0)]));
    let at = stamp(clock_now(&memory));
    let mut cause = issue_event("issue-closed", 12, &at);
    cause["env"]["about"]["repo"] = "a.b_c".into();
    fill(&memory, 40);
    inject(&memory, &cause);
    let mut end = decision(12, "closed", 40);
    end["env"]["about"]["repo"] = "a.b_c".into();
    inject(&memory, &end);
    clock.advance(hours(2));
    let state = memory.connect("state");
    let doc = json!({"repo":"a.b_c","issue":12,"folded":{"place":41,"id":"end"},"closed_at":at});
    state
        .doc_create("doc.state.task.a_2eb_5fc.12", doc)
        .await
        .unwrap();
    site.worker.end_finished(site.h.as_ref()).await.unwrap();
    assert_eq!(removed(&script)[0], "host-a=a.b_c=12 --life 0");
}
