//! hgl-ai#6569: no build request waits for tree, and finished places go without an event.
use super::*;
use crate::lane::scripted::Script;
use std::sync::mpsc;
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

fn closure(issue: u64) -> Value {
    let body = json!({"kind":"issue-closed","number":issue,"closed_at":"2026-12-18T17:20:01Z"});
    event("evt.forge.issue", "closure", json!({"repo":"demo"}), body)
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

/// The state unit's document of task 12, closed `ago` before now.
async fn task(memory: &MemoryHub, ago: chrono::Duration, folded: u64, landed: Option<u64>) {
    let state = memory.connect("state");
    let at = state.clock().now() - ago;
    let mut doc = json!({"repo":"demo","issue":12,"folded":{"place":folded,"id":"closed"},
        "closed_at":at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)});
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
async fn a_build_is_accepted_before_its_own_checkout_and_beside_a_cleanup() {
    let (memory, clock, site, script) = site().await;
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    let service = site.serve().await;
    let asker = memory.connect("bridge.host-a");
    let accepted = async |id: &str| {
        let mut ask = ready(id).id(id);
        ask.body["id"] = id.into();
        let until = asker.clock().now() + chrono::Duration::seconds(60);
        let answer = reply(asker.request(ask, until).await);
        assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
    };

    // A cleanup is held, and an override of the same place comes before the build.
    let (removes, removal) = hold(&script.remove);
    inject(&memory, &decision(13, "closed", 0));
    removes.await.unwrap();
    memory.only("req.builder.override", &["operator"]);
    let operator = memory.connect("operator");
    let until = operator.clock().now() + chrono::Duration::minutes(5);
    let over = |place: &str| {
        let body = json!({"way":"tree-remove","item":{"id":place,"host":LINUX},"reason":"a test"});
        let id = place.replace('=', "-");
        operator.request(Draft::new("req.builder.override", body).v(3).id(&id), until)
    };
    let same = reply(over("host-a=demo=13").await);
    assert_eq!(same.body["state"], "refused", "{}", same.body);
    assert!(same.body["reason"].as_str().unwrap().contains("under way"));
    let other = reply(over("host-a=demo=14").await);
    assert_eq!(other.body["state"], "done", "{}", other.body);

    // The checkout of the build itself is held too.
    let (makes, make) = hold(&script.make);
    accepted(FIRST).await;
    makes.await.unwrap();
    assert_eq!(
        get(site.h.as_ref(), FIRST).await.unwrap().value["published"],
        Value::Null
    );
    make.send(()).unwrap();

    assert_eq!(removed(&script), ["host-a=demo=14 --salvage"]);
    removal.send(()).unwrap();
    let done = |m: &MemoryHub| {
        let mut writes = m.writes().into_iter();
        writes.any(|w| w.name == "doc.builder.retire.host-a.demo.13" && w.value["done"] == true)
    };
    memory.until(done).await;
    assert_eq!(removed(&script)[1..], ["host-a=demo=13 --life 0"]);

    let (lists, list) = hold(&script.list);
    clock.advance(chrono::Duration::minutes(10));
    lists.await.unwrap();
    accepted(SECOND).await;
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
    for (rows, ago, folded, goes) in [
        (json!([mine]), hours(1), 90, true),
        // Its own events come first.
        (json!([mine]), chrono::Duration::minutes(59), 90, false),
        // What was closed is an earlier life than the place's.
        (json!([mine]), hours(9), 69, false),
        (json!([row(PLACE, Value::Null)]), hours(9), 90, false),
        (json!([mine, in_use]), hours(9), 90, false),
        (json!([other]), hours(9), 90, false),
        (json!([main]), hours(9), 90, false),
    ] {
        let (memory, clock, site, script) = site().await;
        clock.advance(hours(20));
        let h = site.h.as_ref();
        fill(&memory, folded);
        inject(&memory, &decision(12, "closed", 0));
        listed(&script, rows.clone());
        site.worker.end_finished(h).await.unwrap();
        assert!(removed(&script).is_empty(), "no word of the task");
        task(&memory, ago, folded, None).await;
        site.worker.end_finished(h).await.unwrap();
        let expected: &[&str] = if goes {
            &["host-a=demo=12 --life 70"]
        } else {
            &[]
        };
        assert_eq!(removed(&script), expected, "{rows} {ago} {folded}");
        assert_eq!(journal(h).await.is_null(), !goes);
    }
}

/// Places of an EVT that was made again start low: the closure at 60 is older than life 20.
#[tokio::test(start_paused = true)]
async fn a_closure_from_before_the_event_stream_was_made_again_ends_no_place() {
    let (memory, clock, site, script) = site().await;
    let h = site.h.as_ref();
    clock.advance(hours(20));
    fill(&memory, 60);
    inject(&memory, &decision(12, "closed", 0));
    task(&memory, hours(1), 60, None).await;
    // Of the first EVT, and saved in the journal too.
    let end = json!({"place":60,"evt":crate::service::finished::made(h).await.unwrap()});
    memory.remake_stream("EVT");
    clock.advance(hours(9));
    fill(&memory, 60);
    inject(&memory, &decision(12, "closed", 0));
    listed(&script, json!([row(PLACE, 20)]));
    built(h, FIRST, 20, "pass").await;
    site.worker.end_finished(h).await.unwrap();
    assert!(journal(h).await.is_null());
    let part = json!({"ended":true,"builds":[],"end":end});
    site.worker
        .record_landing(h, "demo", 12, part)
        .await
        .unwrap();
    assert!(removed(&script).is_empty());
    assert_eq!(journal(h).await["unproven"], true);
    assert!(get(h, FIRST).await.unwrap().value["gone"].is_null());

    // Closed in this EVT as well: that ends it.
    task(&memory, hours(1), 60, None).await;
    site.worker.end_finished(h).await.unwrap();
    assert_eq!(removed(&script), ["host-a=demo=12 --life 20"]);
    assert_eq!(journal(h).await["done"], true);
}

/// The rules of a task's end hold: the builds of the landing are waited for, and without
/// word of them the place stays.
#[tokio::test(start_paused = true)]
async fn a_finished_place_waits_for_the_builds_that_its_landing_names() {
    let (memory, clock, site, script) = site().await;
    let h = site.h.as_ref();
    clock.advance(hours(20));
    listed(&script, json!([row(PLACE, 70)]));
    fill(&memory, 80);
    let (event, id) = landing();
    inject(&memory, &event);
    fill(&memory, 90);
    inject(&memory, &closure(12));

    // This host heard only that the task ended. One artifact has no claim yet.
    let half = json!({"ended":true});
    site.worker
        .record_landing(h, "demo", 12, half.clone())
        .await
        .unwrap();
    // Closed, with no word of a landing or that there was none.
    task(&memory, hours(2), 90, None).await;
    site.worker.end_finished(h).await.unwrap();
    // Another event than the landing.
    task(&memory, hours(2), 90, Some(79)).await;
    site.worker.end_finished(h).await.unwrap();
    assert!(journal(h).await["builds"].is_null());

    task(&memory, hours(2), 90, Some(80)).await;
    site.worker.end_finished(h).await.unwrap();
    assert_eq!(journal(h).await["builds"], json!([id]));
    assert!(removed(&script).is_empty());

    let asked = landing::artifacts(&landing_message(&event))
        .unwrap()
        .remove(0)
        .asked;
    let claim = json!({"host":MAC,"landing":12,"asked":asked});
    h.doc_create(&landing::claim_doc(&id), claim).await.unwrap();
    let mut artifact = json!({"id":id,"repo":"demo","unit":"demo","purpose":"artifact",
        "host":MAC,"landing":12,"status":"running","asked":asked});
    let revision = h.doc_create(&key(&id), artifact.clone()).await.unwrap();
    site.worker.resume_landings(h).await.unwrap();
    assert!(removed(&script).is_empty());
    artifact["status"] = "pass".into();
    h.doc_update(&key(&id), artifact, revision).await.unwrap();
    site.worker.resume_landings(h).await.unwrap();
    assert_eq!(removed(&script), ["host-a=demo=12 --life 70"]);
    assert_eq!(journal(h).await["done"], true);
}

fn landing_message(event: &Value) -> Message {
    let place = hgl_ai_kit::Place::new("EVT", 1);
    Message::decode(event.to_string().as_bytes(), place).unwrap()
}

/// Work of an earlier life that is under way or waits for the operator keeps its row.
#[tokio::test(start_paused = true)]
async fn an_unfinished_end_is_settled_before_that_of_a_later_life() {
    for state in ["waiting_for_salvage", "salvaged"] {
        let (memory, clock, site, script) = site().await;
        let h = site.h.as_ref();
        clock.advance(hours(20));
        fill(&memory, 99);
        let last = inject(&memory, &decision(12, "closed", 0));
        let evt = crate::service::finished::made(h).await.unwrap();
        built(h, FIRST, 70, "pass").await;
        built(h, SECOND, 95, "pass").await;
        listed(&script, json!([row(PLACE, 95)]));
        let old = json!({"repo":"demo","issue":12,"ended":true,"builds":[],(state):true,
            "end":{"place":80,"evt":evt}});
        h.doc_create(ROW, old.clone()).await.unwrap();
        task(&memory, hours(2), 99, None).await;
        site.worker.end_finished(h).await.unwrap();
        assert_eq!(journal(h).await, old);

        // The end of life 95 waits beside it, and is given again.
        if state == "waiting_for_salvage" {
            for _ in 0..2 {
                site.worker.handle(site.h.clone(), &last).await.unwrap();
            }
            let mut both = old.clone();
            both["next"] = json!({"ended":true,"builds":[],"end":{"place":99,"evt":evt}});
            assert_eq!(journal(h).await, both);
            assert!(removed(&script).is_empty());
            assert!(site.worker.finish_salvage(h, "demo", 12).await.unwrap());
        } else {
            site.worker.resume_landings(h).await.unwrap();
            assert_eq!(get(h, FIRST).await.unwrap().value["gone"], true);
            assert!(get(h, SECOND).await.unwrap().value["gone"].is_null());
            assert_eq!(journal(h).await["done"], true);
            assert!(removed(&script).is_empty());
            site.worker.end_finished(h).await.unwrap();
        }
        assert_eq!(removed(&script), ["host-a=demo=12 --life 95"], "{state}");
        let row = journal(h).await;
        assert_eq!(
            (&row["done"], &row["end"]["place"]),
            (&json!(true), &json!(99))
        );
        assert!(row["salvaged"].is_null());
        assert_eq!(get(h, SECOND).await.unwrap().value["gone"], true);
    }
}

/// The task is opened again, its place taken and let go before the cleanup runs.
#[tokio::test(start_paused = true)]
async fn an_end_that_an_event_told_spares_the_life_that_came_after_it() {
    let (memory, clock, site, script) = site().await;
    let h = site.h.as_ref();
    clock.advance(hours(1));
    fill(&memory, 80);
    let cause = inject(&memory, &closure(12)).place.seq;
    fill(&memory, 97);
    let end = inject(&memory, &decision(12, "closed", cause));
    built(h, FIRST, 70, "pass").await;
    built(h, SECOND, 95, "queued").await;
    listed(&script, json!([row(PLACE, 95)]));
    site.worker.handle(site.h.clone(), &end).await.unwrap();
    assert!(removed(&script).is_empty());
    assert_eq!(journal(h).await["end"]["place"], 80);
    assert_eq!(get(h, SECOND).await.unwrap().value["status"], "queued");

    // The end of that life. An event of another task, or of none, is no proof of one.
    let mut other = landing().0;
    other["env"]["about"]["issue"] = 13.into();
    let other = inject(&memory, &other).place.seq;
    let own = inject(&memory, &closure(12)).place.seq;
    for (cause, goes) in [(other, false), (9999, false), (own, true)] {
        let end = inject(&memory, &decision(12, "closed", cause));
        site.worker.handle(site.h.clone(), &end).await.unwrap();
        assert_eq!(!removed(&script).is_empty(), goes);
    }
    assert_eq!(removed(&script), ["host-a=demo=12 --life 95"]);
    let gone = get(h, SECOND).await.unwrap().value;
    assert_eq!(
        (&gone["status"], &gone["gone"]),
        (&json!("not-run"), &json!(true))
    );
}

/// The trigger is a place of the EVT before, where another closure stands now.
#[tokio::test(start_paused = true)]
async fn an_end_by_a_closure_is_not_trusted_in_an_event_stream_just_made() {
    let (memory, _, site, script) = site().await;
    let h = site.h.as_ref();
    fill(&memory, 60);
    let cause = inject(&memory, &closure(13)).place.seq;
    let end = inject(&memory, &decision(12, "closed", cause));
    listed(&script, json!([row(PLACE, 20)]));
    site.worker.handle(site.h.clone(), &end).await.unwrap();
    assert!(removed(&script).is_empty());
    assert_eq!(journal(h).await["unproven"], true);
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

#[tokio::test(start_paused = true)]
async fn the_document_of_a_task_is_found_under_the_key_of_its_repository() {
    let (memory, clock, site, script) = site().await;
    clock.advance(hours(20));
    listed(&script, json!([row("host-a=a.b_c=12", 0)]));
    let mut end = decision(12, "closed", 0);
    end["env"]["about"]["repo"] = "a.b_c".into();
    let folded = inject(&memory, &end).place.seq;
    let state = memory.connect("state");
    let at = (state.clock().now() - hours(2)).to_rfc3339();
    let doc =
        json!({"repo":"a.b_c","issue":12,"folded":{"place":folded,"id":"end"},"closed_at":at});
    state
        .doc_create("doc.state.task.a_2eb_5fc.12", doc)
        .await
        .unwrap();
    site.worker.end_finished(site.h.as_ref()).await.unwrap();
    assert_eq!(removed(&script), ["host-a=a.b_c=12 --life 0"]);
}
