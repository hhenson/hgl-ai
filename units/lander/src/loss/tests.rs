use super::*;
use hgl_ai_kit::{Draft, hub::memory::MemoryHub};
use serde_json::json;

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

#[tokio::test(start_paused = true)]
async fn a_second_judgement_after_a_gap_lists_both_seat_kinds_again() {
    let hub = hub();
    let loss = lost(&hub, &[(1, 1)]).await;
    assert!(read(&hub, &loss).await.unwrap().is_empty());
    let workers = hub.gate("keys:doc.bridge.seat.worker.");
    let topics = hub.gate("keys:doc.bridge.seat.topic.");
    let second = read(&hub, &loss);
    tokio::pin!(second);
    for gate in [workers, topics] {
        tokio::select! {
            () = gate.reached() => gate.open(),
            result = &mut second => panic!("finished without listing both kinds: {result:?}"),
        }
    }
    assert!(second.await.unwrap().is_empty());
}
