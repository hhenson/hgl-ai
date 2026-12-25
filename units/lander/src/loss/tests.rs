use super::*;
use crate::{
    evidence::Target,
    history::History,
    visits::{Unsure, Visits},
};
use hgl_ai_kit::{About, Draft, hub::memory::MemoryHub};
use serde_json::json;
use std::sync::Arc;

const OLD: &str = "20261220T010000Z-host-a-1";
const NEW: &str = "20261220T020000Z-host-a-2";

fn hub() -> MemoryHub {
    let (hub, _) = MemoryHub::scripted();
    hub.unit("bridge", "bridge", true);
    hub
}

fn seat(kind: &str) -> Value {
    match kind {
        "worker" => json!({"kind":"worker","role":"impl","repo":"demo","issue":12}),
        _ => json!({"kind":"topic","name":"controller","repo":"demo","issue":12}),
    }
}

fn end(id: &str, kind: &str, can_write: bool) -> Value {
    json!({"id":format!("end-{id}"),"model_ran":true,"published":true,"body":{
        "phase":"ended","id":id,"host":"host-a","seat":seat(kind),"family":"claude",
        "started_at":"20261220T010000Z","ended_at":"20261220T011000Z","duration_ms":1,
        "outcome":"clean","notes":[],"can_write":can_write}})
}

fn doc(kind: &str, turns: Vec<Value>) -> Value {
    json!({"seat":seat(kind),"repo":"demo","issue":12,"turns":turns,
        "bindings":[{"number":1,"host":"host-a"}]})
}

async fn save(hub: &MemoryHub, key: &str, value: Value) {
    let bridge = hub.connect("bridge.host-a");
    let name = format!("{PREFIX}{key}");
    bridge.doc_create(&name, value).await.unwrap();
}

async fn started(hub: &MemoryHub, id: &str, kind: &str) -> Message {
    started_as(hub, id, kind, 2).await
}

async fn started_as(hub: &MemoryHub, id: &str, kind: &str, v: u32) -> Message {
    let bridge = hub.connect("bridge.host-a");
    let body = json!({"phase":"started","id":id,"host":"host-a","seat":seat(kind),
        "started_at":"20261220T010000Z","notes":[],"family":"claude","can_write":true});
    let draft = Draft::new("evt.bridge.turn", body).v(v);
    let place = bridge.publish(draft).await.unwrap().place;
    bridge.read_at(&place).await.unwrap().unwrap()
}

async fn lost(hub: &MemoryHub, ranges: &[(u64, u64)]) -> Lost {
    let made = hub.connect("lander").stream_state(SEATS).await.unwrap();
    Lost {
        ranges: ranges.iter().map(|&(a, b)| a..=b).collect(),
        remade: None,
        seats: Some(made.created),
    }
}

async fn read(hub: &MemoryHub, lost: &Lost) -> Turns {
    let lander = hub.connect("lander");
    turns(&lander, lost, "demo", 12).await.unwrap()
}

#[tokio::test]
async fn each_writing_turn_of_the_task_has_to_begin_after_the_last_loss() {
    let hub = hub();
    let events = [
        started(&hub, OLD, "worker").await,
        started(&hub, NEW, "worker").await,
    ];
    let rows = vec![end(OLD, "worker", true), end(NEW, "worker", true)];
    save(&hub, "worker.impl.demo.12", doc("worker", rows)).await;
    // The turns of other tasks say nothing about this one.
    save(&hub, "worker.impl.demo.112", json!({})).await;
    save(&hub, "worker.impl.other.12", json!({})).await;

    let before = Lost {
        remade: Some(Time::UNIX_EPOCH),
        ..lost(&hub, &[]).await
    };
    let turns = read(&hub, &before).await;
    assert_eq!(unproved(&before, &turns, &events), None);
    for ranges in [&[(1, 1)][..], &[(1, 1), (2, 2)], &[(7, 9)]] {
        let lost = lost(&hub, ranges).await;
        let why = unproved(&lost, &turns, &events).unwrap();
        let (a, b) = ranges.last().unwrap();
        assert!(why.starts_with(&format!("EVT {a} to {b} is lost")), "{why}");
        assert!(why.contains(OLD) && why.contains("worker.impl.demo.12"));
    }
    // The start of the second alone does not speak for the first.
    let why = unproved(&before, &turns, &events[1..]).unwrap();
    assert!(why.contains(OLD) && why.contains("all from before EVT was made again"));
    assert!(
        unproved(&before, &turns, &events[..1])
            .unwrap()
            .contains(NEW)
    );
}

#[tokio::test]
async fn a_topics_turn_and_a_running_one_count_unless_they_could_not_write() {
    let running = |start: Value| {
        let mut doc = doc("topic", vec![]);
        doc["turn"] = json!({"id":NEW,"started_at":"20261220T020000Z","notes":[],
            "end_id":"end","start":start});
        doc
    };
    for (value, counts) in [
        (doc("topic", vec![end(NEW, "topic", true)]), true),
        (doc("topic", vec![end(NEW, "topic", false)]), false),
        (running(json!({"can_write":true})), true),
        (running(json!({"can_write":false})), false),
        // It does not say.
        (running(Value::Null), true),
    ] {
        let hub = hub();
        save(&hub, "topic.controller.demo.12", value).await;
        let lost = lost(&hub, &[(1, 1)]).await;
        let turns = read(&hub, &lost).await;
        assert_eq!(unproved(&lost, &turns, &[]).is_some(), counts, "{turns:?}");
        // The start of a turn of the same id in another seat is not its own.
        started(&hub, "20261220T000000Z-host-a-0", "topic").await;
        let other = [started(&hub, NEW, "worker").await];
        assert_eq!(unproved(&lost, &turns, &other).is_some(), counts);
        let own = [started(&hub, NEW, "topic").await];
        assert_eq!(unproved(&lost, &turns, &own), None);
    }
}

#[tokio::test]
async fn nothing_is_proved_by_other_documents_or_unreadable_ones() {
    let hub = hub();
    let known = lost(&hub, &[(1, 1)]).await;
    assert_eq!(unproved(&known, &read(&hub, &known).await, &[]), None);

    let unsaved = Lost {
        seats: None,
        ..known.clone()
    };
    let why = unproved(&unsaved, &read(&hub, &unsaved).await, &[]).unwrap();
    assert!(why.ends_with("nothing lands"), "{why}");

    // Another seat's document, and one that breaks its schema.
    let wrong = doc("topic", vec![]);
    let mut broken = doc("worker", vec![]);
    broken["turns"] = json!([{"id":"end"}]);
    for value in [wrong, broken] {
        let hub = self::hub();
        save(&hub, "worker.impl.demo.12", value).await;
        let why = read(&hub, &lost(&hub, &[(1, 1)]).await).await.unwrap_err();
        assert!(why.contains("worker.impl.demo.12 cannot be read"), "{why}");
    }

    hub.remake_stream("KV_doc_bridge");
    let why = read(&hub, &known).await.unwrap_err();
    assert!(why.contains("were made again at"), "{why}");
}

/// #4396: a turn that a rewrite dropped would read as one that never was.
#[tokio::test]
async fn a_renewed_document_is_read_only_if_every_rewrite_kept_its_turns() {
    let row = |whole: &bool| {
        json!({"request":"ov-1","revision":7,"turns_whole":whole,
            "lost":["handoff"]})
    };
    let renewed = |whole: &[bool]| {
        let mut doc = doc("worker", vec![end(NEW, "worker", true)]);
        doc["renewed"] = whole.iter().map(row).collect();
        doc
    };
    for whole in [&[true][..], &[true, true]] {
        let hub = hub();
        save(&hub, "worker.impl.demo.12", renewed(whole)).await;
        let lost = lost(&hub, &[(1, 1)]).await;
        let turns = read(&hub, &lost).await;
        // Its turn still has to be shown to have begun after the loss.
        assert!(unproved(&lost, &turns, &[]).unwrap().contains(NEW));
        started(&hub, OLD, "worker").await;
        let own = [started(&hub, NEW, "worker").await];
        assert_eq!(unproved(&lost, &turns, &own), None);
    }
    for whole in [&[false][..], &[false, true], &[true, false]] {
        let hub = hub();
        save(&hub, "worker.impl.demo.12", renewed(whole)).await;
        let lost = lost(&hub, &[(1, 1)]).await;
        let turns = read(&hub, &lost).await;
        let why = unproved(&lost, &turns, &[]).unwrap();
        assert!(why.contains("worker.impl.demo.12 cannot be read"), "{why}");
        assert!(why.ends_with("nothing lands"), "{why}");
    }
}

/// The end that the bridge keeps in the document is the event's own body.
#[test]
fn the_contracts_own_end_is_a_turn_that_could_write() {
    let ended: Value = serde_json::from_str(include_str!(
        "../../../../contracts/bridge/evt.bridge.turn.v2.examples/ok/ended.json"
    ))
    .unwrap();
    let row = json!({"id":"end","body":ended["body"],"model_ran":true,"published":true});
    let found = writing(&doc("worker", vec![row]), "worker.impl.demo.12").unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(json!(found[0].id), ended["body"]["id"]);
}

/// Its head can be older than the loss, also where the turn is not.
#[tokio::test]
async fn a_task_that_started_from_a_carried_head_waits() {
    let hub = hub();
    let first = started(&hub, NEW, "worker").await;
    let rows = vec![end(NEW, "worker", true)];
    save(&hub, "worker.impl.demo.12", doc("worker", rows)).await;
    let lost = Lost {
        remade: Some(Time::UNIX_EPOCH),
        ..lost(&hub, &[]).await
    };
    let turns = read(&hub, &lost).await;
    assert_eq!(unproved(&lost, &turns, std::slice::from_ref(&first)), None);
    let mut stamped = first.clone();
    stamped.body["carried"] = json!("c34185852cc04766a30e52305d53a19a0049484e");
    stamped.body["wrote"] = json!(["claude"]);
    let mut ended = stamped.clone();
    ended.body["phase"] = json!("ended");
    for events in [vec![stamped], vec![first, ended]] {
        let why = unproved(&lost, &turns, &events).unwrap();
        assert!(why.contains(NEW) && why.contains("carried head"), "{why}");
    }
}

/// `doc.bridge.seat.v3` differs only in what its ends can say (#4960).
#[tokio::test]
async fn a_seat_document_with_a_refused_end_is_read_as_any_other() {
    let ended = |ending: Value| {
        let mut row = end(NEW, "worker", true);
        row["body"]["phase"] = json!("failed");
        row["body"]["outcome"] = json!("failed");
        row["body"]["ending"] = ending;
        doc("worker", vec![row])
    };
    let refused = ended(json!({"kind":"refused","why":"This content was flagged."}));
    assert!(!schema::accepts("doc.bridge.seat.v2", &refused));
    let hub = hub();
    save(&hub, "worker.impl.demo.12", refused).await;
    let lost = lost(&hub, &[(1, 1)]).await;
    let turns = read(&hub, &lost).await;
    let crashed = ended(json!({"kind":"crashed","why":"push refused"}));
    let other = writing(&crashed, "worker.impl.demo.12").unwrap();
    assert_eq!(turns.as_ref().unwrap(), &other);
    assert!(unproved(&lost, &turns, &[]).unwrap().contains(NEW));
    started(&hub, OLD, "worker").await;
    let own = [started_as(&hub, NEW, "worker", 3).await];
    assert_eq!(unproved(&lost, &turns, &own), None);

    // Without the provider's message it breaks the schema.
    let silent = ended(json!({"kind":"refused"}));
    assert_eq!(writing(&silent, "worker.impl.demo.12"), None);
}

fn task_seat(issue: u64) -> Value {
    json!({"kind":"worker","role":"impl","repo":"demo","issue":issue})
}

fn task_end(id: &str, issue: u64) -> Value {
    json!({"id":format!("end-{id}"),"model_ran":true,"published":true,"body":{
        "phase":"ended","id":id,"host":"host-a","seat":task_seat(issue),"family":"claude",
        "started_at":"20261220T010000Z","ended_at":"20261220T011000Z","duration_ms":1,
        "outcome":"clean","notes":[],"can_write":true}})
}

fn task_doc(issue: u64, turns: Vec<Value>) -> Value {
    json!({"seat":task_seat(issue),"repo":"demo","issue":issue,"turns":turns,
        "bindings":[{"number":1,"host":"host-a"}]})
}

async fn task_started(hub: &MemoryHub, id: &str, issue: u64) -> Message {
    let bridge = hub.connect("bridge.host-a");
    let about = About {
        repo: Some("demo".into()),
        issue: Some(issue),
        ..Default::default()
    };
    let body = json!({"phase":"started","id":id,"host":"host-a","seat":task_seat(issue),
        "started_at":"20261220T010000Z","notes":[],"family":"claude","can_write":true});
    let draft = Draft::new("evt.bridge.turn", body).v(2).about(about);
    let place = bridge.publish(draft).await.unwrap().place;
    bridge.read_at(&place).await.unwrap().unwrap()
}

async fn pr_event(hub: &MemoryHub, pr: u64, issue: u64, kind: &str) -> Message {
    let forge = hub.connect("forge");
    let about = About {
        repo: Some("demo".into()),
        issue: Some(issue),
        pr: Some(pr),
        ..Default::default()
    };
    let draft = Draft::new("evt.forge.pr", json!({"kind":kind})).about(about);
    let place = forge.publish(draft).await.unwrap().place;
    forge.read_at(&place).await.unwrap().unwrap()
}

fn task_target(issue: u64, pr: u64) -> Target<'static> {
    Target {
        repo: "demo",
        issue,
        pr,
        head: "",
        main: "",
    }
}

async fn read_task(lander: &dyn Hub, lost: &Lost, issue: u64) -> Turns {
    turns(lander, lost, "demo", issue).await.unwrap()
}

/// hgl-ai#5254: after an EVT remake with a rebuilt visits document, a new task
/// whose writing turns all began in the new EVT proves first-visit eligibility,
/// while a pre-remake pull request (silent, reopened, or carried) stays unsure.
#[tokio::test]
async fn a_new_pull_request_after_remake_proves_first_visit_while_pre_remake_ones_wait() {
    let name = "doc.lander.visits.demo";
    let hub = hub();
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    let mut history = History::open(lander.clone()).await.unwrap();
    let old = task_started(&hub, OLD, 12).await;
    history.take(&old, 1 << 20).await.unwrap();
    let rows = vec![task_end(OLD, 12)];
    save(&hub, "worker.impl.demo.12", task_doc(12, rows)).await;
    let open_50 = pr_event(&hub, 50, 12, "pull-request-opened").await;
    history.take(&open_50, 1 << 20).await.unwrap();
    lander.doc_create(name, json!({"seen":1})).await.unwrap();
    let mut visits = Visits::load(lander.clone(), "demo").await.unwrap();

    hub.remake_stream("EVT");
    let mut history = History::open(lander.clone()).await.unwrap();
    let new_start = task_started(&hub, NEW, 13).await;
    history.take(&new_start, 1 << 20).await.unwrap();
    let rows = vec![task_end(NEW, 13)];
    save(&hub, "worker.impl.demo.13", task_doc(13, rows)).await;
    let open_13 = pr_event(&hub, 13, 13, "pull-request-opened").await;
    history.take(&open_13, 1 << 20).await.unwrap();
    visits.note(13, "a", 2).await.unwrap();
    assert_eq!(visits.began(13), Some(3));
    let at = visits.unsure_of(13).unwrap();
    let visit_lost = history.unsure_lost(at).unwrap();
    let turns_13 = read_task(lander.as_ref(), &visit_lost, 13).await;
    let view_13 = history
        .view(task_target(13, 13), Default::default())
        .await
        .unwrap();
    assert!(proved_after(
        &visit_lost,
        &turns_13,
        &view_13.events,
        "demo",
        13,
        13
    ));

    // A pre-remake PR reopened with `pull-request-opened` still has its old turn.
    let reopen_50 = pr_event(&hub, 50, 12, "pull-request-opened").await;
    history.take(&reopen_50, 1 << 20).await.unwrap();
    visits.note(50, "a", 3).await.unwrap();
    assert_eq!(visits.unsure_of(50), Some(at));
    let turns_12 = read_task(lander.as_ref(), &visit_lost, 12).await;
    let view_50 = history
        .view(task_target(12, 50), Default::default())
        .await
        .unwrap();
    assert!(!proved_after(
        &visit_lost,
        &turns_12,
        &view_50.events,
        "demo",
        12,
        50
    ));

    // A task with no writing turns, a carried head, or remade seats proves nothing.
    let turns_14 = read_task(lander.as_ref(), &visit_lost, 14).await;
    assert!(!proved_after(&visit_lost, &turns_14, &[], "demo", 14, 51));
    let mut carried = view_13.events.clone();
    carried[0].body["carried"] = json!("c34185852cc04766a30e52305d53a19a0049484e");
    assert!(!proved_after(
        &visit_lost,
        &turns_13,
        &carried,
        "demo",
        13,
        13
    ));
    hub.remake_stream("KV_doc_bridge");
    let remade = read_task(lander.as_ref(), &visit_lost, 13).await;
    assert!(!proved_after(
        &visit_lost,
        &remade,
        &view_13.events,
        "demo",
        13,
        13
    ));
}

/// hgl-ai#5254: while a missing range holds earlier events, a new task created
/// after the rebuild proves first-visit eligibility, while pre-rebuild turns,
/// earlier pull-request events, replayed starts, and later rebuilds do not.
#[tokio::test]
async fn a_new_pull_request_during_a_missing_gap_proves_first_visit_while_older_ones_wait() {
    let name = "doc.lander.visits.demo";
    let hub = hub();
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    let mut history = History::open(lander.clone()).await.unwrap();
    let old = task_started(&hub, OLD, 12).await;
    let rows = vec![task_end(OLD, 12)];
    save(&hub, "worker.impl.demo.12", task_doc(12, rows)).await;
    let gap = pr_event(&hub, 50, 12, "pull-request-opened").await;
    let edited = pr_event(&hub, 12, 12, "pull-request-edited").await;
    history.take(&old, 1 << 20).await.unwrap();
    history.take(&edited, 1 << 20).await.unwrap();
    lander.doc_create(name, json!({"seen":1})).await.unwrap();
    let mut visits = Visits::load(lander.clone(), "demo").await.unwrap();

    // Opened after the rebuild while EVT 2 is still missing.
    let new_start = task_started(&hub, NEW, 13).await;
    history.take(&new_start, 1 << 20).await.unwrap();
    let rows = vec![task_end(NEW, 13)];
    save(&hub, "worker.impl.demo.13", task_doc(13, rows)).await;
    let open_51 = pr_event(&hub, 51, 13, "pull-request-opened").await;
    history.take(&open_51, 1 << 20).await.unwrap();
    visits.note(51, "a", 5).await.unwrap();
    let at = visits.unsure_of(51).unwrap();
    assert_eq!(at.after, 3);
    let visit_lost = history.unsure_lost(at).unwrap();
    let turns_13 = read_task(lander.as_ref(), &visit_lost, 13).await;
    let view_51 = history
        .view(task_target(13, 51), Default::default())
        .await
        .unwrap();
    assert!(proved_after(
        &visit_lost,
        &turns_13,
        &view_51.events,
        "demo",
        13,
        51
    ));

    // Pre-rebuild task #12 (started at EVT 1 <= 3) stays uncertain.
    let turns_12 = read_task(lander.as_ref(), &visit_lost, 12).await;
    let view_50 = history
        .view(task_target(12, 50), Default::default())
        .await
        .unwrap();
    assert!(!proved_after(
        &visit_lost,
        &turns_12,
        &view_50.events,
        "demo",
        12,
        50
    ));

    // An earlier PR event, pre-cutoff writing turn, or replayed start disqualifies it.
    let mut with_pr = view_51.events.clone();
    with_pr.push(gap);
    assert!(!proved_after(
        &visit_lost,
        &turns_13,
        &with_pr,
        "demo",
        13,
        50
    ));
    let mut stray = old;
    stray.body["seat"] = task_seat(13);
    let mut with_turn = view_51.events.clone();
    with_turn.push(stray);
    assert!(!proved_after(
        &visit_lost,
        &turns_13,
        &with_turn,
        "demo",
        13,
        51
    ));
    let mut first = new_start.clone();
    first.place.seq = 1;
    let replayed = vec![first, new_start];
    assert!(!proved_after(
        &visit_lost,
        &turns_13,
        &replayed,
        "demo",
        13,
        51
    ));

    // A later rebuild past EVT 4 no longer lets task #13 qualify.
    let at2 = Unsure {
        made: at.made,
        after: 5,
    };
    let later = history.unsure_lost(at2).unwrap();
    assert!(!proved_after(
        &later,
        &turns_13,
        &view_51.events,
        "demo",
        13,
        51
    ));
}
