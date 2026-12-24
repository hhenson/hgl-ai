//! The turns of a control seat by day, cause and model (hgl-ai#3991), with the contracts'
//! examples as input.

use std::num::NonZeroUsize;
use std::sync::Arc;

use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::{Ctx, Draft, Handled, Hub, Message, ScriptedClock, Unit};
use hgl_ai_usage::{UsageService, schema};
use serde_json::{Value, json};

use super::tasks::inputs;

const DEPUTY: &str = "doc.usage.seat.deputy";

struct Bench {
    bus: MemoryHub,
    clock: ScriptedClock,
    ctx: Ctx,
    svc: UsageService,
}

fn example(path: &str) -> Value {
    let whole: Value = serde_json::from_str(&inputs::CONTRACTS[path]).unwrap();
    whole["body"].clone()
}

/// The turn `n` of the deputy, which began on `day` of December.
fn turn_id(day: u32, n: u32) -> String {
    format!("202612{day:02}T120000Z-host-a-deputy-1-{n}")
}

/// The end of the deputy's turn `id` for notes of `kinds`.
fn end(id: &str, kinds: &[&str]) -> Value {
    let mut body = example("bridge/evt.bridge.turn.v2.examples/ok/ended-deputy.json");
    body["id"] = json!(id);
    let notes = kinds.iter().enumerate();
    body["notes"] = notes
        .map(|(n, kind)| json!({"id": format!("note-{n}"), "kind": kind}))
        .collect();
    body
}

/// A turn that failed before a model started. Its bridge names the model all the same.
fn not_started(id: &str) -> Value {
    let mut body = end(id, &["wake"]);
    body["phase"] = json!("failed");
    body["outcome"] = json!("failed");
    body["ending"] = json!({"kind": "start-failed", "why": "no login"});
    body
}

fn run(turn: Option<&str>, input: Value, output: Value) -> Value {
    let mut body = example("roles/evt.roles.run.v2.examples/ok/v3-with-turn.json");
    match turn {
        Some(turn) => body["turn"] = json!(turn),
        None => drop(body.as_object_mut().unwrap().remove("turn")),
    }
    body["input_tokens"] = input;
    body["output_tokens"] = output;
    body
}

fn tokens(input: u64, output: u64) -> Value {
    json!({"input_tokens": input, "output_tokens": output})
}

fn bench() -> Bench {
    let (bus, clock) = MemoryHub::scripted();
    bus.unit("bridge", "bridge", true);
    bus.grant("bridge", "evt.roles.>");
    let ctx = Ctx {
        unit: "usage".into(),
        hub: Arc::new(bus.connect("usage")),
    };
    Bench {
        bus,
        clock,
        ctx,
        svc: UsageService::default(),
    }
}

impl Bench {
    /// Publish `body` as the bridge of host-a at `stamp`, and read it back.
    async fn publish(&self, id: &str, stamp: &str, body: Value) -> Message {
        self.clock.set(parse_stamp(stamp).unwrap());
        let kind = match body.get("phase") {
            Some(_) => "evt.bridge.turn",
            None => "evt.roles.run",
        };
        let bridge = self.bus.connect("bridge.host-a");
        let draft = Draft::new(kind, body).v(2).id(id);
        bridge.publish(draft).await.unwrap();
        bridge.fetch(id).await.unwrap().unwrap()
    }

    async fn give(&self, id: &str, stamp: &str, body: Value) -> Message {
        let msg = self.publish(id, stamp, body).await;
        assert_eq!(self.svc.handle(&self.ctx, &msg).await, Handled::Done);
        msg
    }

    async fn held(&self, name: &str) -> Option<Value> {
        let doc = self.ctx.hub.doc_get(name).await.unwrap()?;
        assert!(schema::accepts("doc.usage.seat.v1", &doc.value));
        Some(doc.value)
    }

    async fn deputy(&self) -> Value {
        self.held(DEPUTY).await.unwrap()
    }
}

/// Messages, wakes, a turn that ran twice, one that ran no model and one with no run known,
/// over two days.
#[tokio::test]
async fn each_day_has_its_messages_and_wakes_apart() {
    let b = bench();
    let id = |n| turn_id(23, n);
    let known = |n, input: u64| run(Some(&id(n)), json!(input), json!(10));
    let later = turn_id(24, 9);
    let events = [
        ("r1", known(1, 100)),
        ("e1", end(&id(1), &["said"])),
        ("e2", end(&id(2), &["said"])),
        ("r2", known(2, 200)),
        // A second run in one turn.
        ("r2b", known(2, 5)),
        ("r3", known(3, 1_000)),
        ("e3", end(&id(3), &["wake"])),
        ("e4", end(&id(4), &["wake"])),
        ("e5", not_started(&id(5))),
        ("r0", run(None, json!(7), json!(3))),
    ];
    let mut given = Vec::new();
    for (name, body) in events {
        given.push(b.give(name, "20261223T130000Z", body).await);
    }
    let run9 = run(Some(&later), json!(50), json!(1));
    given.push(b.give("r9", "20261224T090000Z", run9).await);
    let said = end(&later, &["said"]);
    given.push(b.give("e9", "20261224T090000Z", said).await);

    let whole = b.deputy().await;
    let days = json!([
        {"day": "2026-12-24", "for": "said", "model": "model-b", "turns": 1,
            "cost": tokens(50, 1)},
        {"day": "2026-12-23", "for": "said", "model": "model-b", "turns": 2,
            "cost": tokens(305, 30)},
        {"day": "2026-12-23", "for": "wake", "model": "model-b", "turns": 2,
            "cost": tokens(1_000, 10), "unknown": 1},
        {"day": "2026-12-23", "for": "wake", "turns": 1},
    ]);
    assert_eq!(whole["days"], days);
    assert_eq!(whole["turns"], 6);
    assert_eq!(whole["outcomes"], json!({"clean": 5, "failed": 1}));
    // With the run that names no turn.
    assert_eq!(whole["input_tokens"], 1_362);
    assert_eq!(whole["output_tokens"], 44);
    assert_eq!(whole["last"]["id"], json!(later));
    assert_eq!(whole["last"]["input_tokens"], 50);
    assert_eq!(whole["folded"]["id"], "e9");

    // All of it again, to a service that started anew, writes nothing.
    let writes = b.bus.writes().len();
    let again = UsageService::default();
    for msg in &given {
        assert_eq!(again.handle(&b.ctx, msg).await, Handled::Done);
    }
    assert_eq!(b.bus.writes().len(), writes);

    // The same events in another order come to the same document.
    let other = bench();
    for msg in given.iter().rev() {
        assert_eq!(other.svc.handle(&other.ctx, msg).await, Handled::Done);
    }
    assert_eq!(other.deputy().await, whole);
}

#[tokio::test]
async fn a_run_before_its_turns_end_waits_for_it() {
    let b = bench();
    let id = turn_id(23, 1);
    let first = run(Some(&id), json!(100), json!(10));
    b.give("r1", "20261223T120100Z", first).await;
    let held = b.deputy().await;
    assert_eq!((&held["turns"], &held["days"]), (&json!(0), &json!([])));
    assert_eq!(held["input_tokens"], 100);
    assert!(held.get("last").is_none());

    b.give("e1", "20261223T120200Z", end(&id, &["said"])).await;
    let row = json!({"day": "2026-12-23", "for": "said", "model": "model-b", "turns": 1,
        "cost": tokens(100, 10)});
    assert_eq!(b.deputy().await["days"], json!([row]));
}

/// The day is that of the end, by the hub's time and not by the bridge's stamp.
#[tokio::test]
async fn a_turn_over_midnight_is_of_the_day_it_ended() {
    let b = bench();
    let id = "20261223T235900Z-host-a-deputy-1-1";
    let first = run(Some(id), json!(100), json!(10));
    b.give("r1", "20261223T235930Z", first).await;
    b.give("e1", "20261224T000100Z", end(id, &["wake"])).await;
    let days = b.deputy().await["days"].clone();
    assert_eq!(days.as_array().unwrap().len(), 1);
    assert_eq!(days[0]["day"], "2026-12-24");
    assert_eq!(days[0]["cost"], tokens(100, 10));
}

#[tokio::test]
async fn a_run_without_its_turn_is_in_no_row() {
    let b = bench();
    let id = turn_id(23, 1);
    b.give("e1", "20261223T120200Z", end(&id, &["said"])).await;
    let bare = run(None, json!(100), json!(10));
    b.give("r1", "20261223T120200Z", bare).await;
    let held = b.deputy().await;
    let row = json!({"day": "2026-12-23", "for": "said", "model": "model-b", "turns": 1,
        "unknown": 1});
    assert_eq!(held["days"], json!([row]));
    assert_eq!(held["input_tokens"], 100);
}

/// A reading with one side unknown is in the sum, and its turn is still `unknown`.
#[tokio::test]
async fn a_part_reading_is_counted_and_marked() {
    let b = bench();
    let (one, two) = (turn_id(23, 1), turn_id(23, 2));
    let at = "20261223T120200Z";
    b.give("e1", at, end(&one, &["said"])).await;
    b.give("r1", at, run(Some(&one), json!(100), Value::Null))
        .await;
    let row = b.deputy().await["days"][0].clone();
    assert_eq!((row.get("cost"), &row["unknown"]), (None, &json!(1)));
    b.give("e2", at, end(&two, &["said"])).await;
    b.give("r2", at, run(Some(&two), json!(5), json!(6))).await;
    let row = b.deputy().await["days"][0].clone();
    assert_eq!(row["cost"], tokens(105, 6));
    assert_eq!((&row["turns"], &row["unknown"]), (&json!(2), &json!(1)));
}

#[tokio::test]
async fn the_owners_message_wins_then_a_wake_then_the_first_note() {
    let cases: [(&[&str], &str); 5] = [
        (&["answer", "wake", "said"], "said"),
        (&["answer", "wake"], "wake"),
        (&["answer", "assign"], "answer"),
        (&["Not A Kind", "answer"], "other"),
        (&[], "other"),
    ];
    for (kinds, cause) in cases {
        let b = bench();
        let body = end(&turn_id(23, 1), kinds);
        b.give("e1", "20261223T120200Z", body).await;
        assert_eq!(b.deputy().await["days"][0]["for"], cause, "{kinds:?}");
    }
    let b = bench();
    let mut body = end(&turn_id(23, 1), &[]);
    body["notes"] = json!([{"id": "note-1"}]);
    b.give("e1", "20261223T120200Z", body).await;
    assert_eq!(b.deputy().await["days"][0]["for"], "other");
}

/// Every control seat has a document of its own; a topic, a worker and a start have none.
#[tokio::test]
async fn only_ends_of_control_seats_are_counted_each_by_itself() {
    let b = bench();
    let at = "20261223T120200Z";
    b.give("e1", at, end(&turn_id(23, 1), &["said"])).await;
    let mut designer = end("20261223T120000Z-host-a-designer-1-1", &["ask"]);
    designer["seat"]["name"] = json!("designer");
    designer["role"] = json!("designer");
    b.give("e2", at, designer).await;
    let turns = "bridge/evt.bridge.turn.v2.examples/ok";
    for name in ["started-deputy", "displaced", "failed", "round-end-done"] {
        let body = example(&format!("{turns}/{name}.json"));
        b.give(name, at, body).await;
    }
    let mut topic = end("20261223T120000Z-host-a-designer-2-1", &["ask"]);
    topic["seat"] = json!({"kind": "topic", "name": "designer", "repo": "demo", "issue": 12});
    b.give("e3", at, topic).await;
    let runs = "roles/evt.roles.run.v2.examples/ok";
    for name in ["v3-topic", "v3-binding-1", "run"] {
        let body = example(&format!("{runs}/{name}.json"));
        b.give(name, at, body).await;
    }

    let mut names = b.ctx.hub.doc_keys("doc.usage.seat.").await.unwrap();
    names.sort();
    assert_eq!(names, [DEPUTY, "doc.usage.seat.designer"]);
    assert_eq!(b.deputy().await["turns"], 1);
    let designer = b.held("doc.usage.seat.designer").await.unwrap();
    assert_eq!(designer["turns"], 1);
    assert!(designer.get("input_tokens").is_none());
    // The contract's list of roles has no designer.
    assert!(designer["last"].get("role").is_none());
}

/// Older days leave the rows and stay in the sums.
#[tokio::test]
async fn the_rows_have_the_newest_days_of_the_setting() {
    let mut b = bench();
    b.svc = UsageService::with_seat_days(NonZeroUsize::new(2).unwrap());
    for day in 20..=23 {
        let (id, at) = (turn_id(day, 1), format!("202612{day}T120200Z"));
        b.give(&format!("e{day}"), &at, end(&id, &["said"])).await;
        let body = run(Some(&id), json!(100), json!(10));
        b.give(&format!("r{day}"), &at, body).await;
    }
    let held = b.deputy().await;
    let rows = held["days"].as_array().unwrap();
    let days: Vec<_> = rows
        .iter()
        .map(|row| row["day"].as_str().unwrap())
        .collect();
    assert_eq!(days, ["2026-12-23", "2026-12-22"]);
    assert_eq!(
        (&held["turns"], &held["input_tokens"]),
        (&json!(4), &json!(400))
    );
}

/// A stop before each of the three writes: the event given again counts once.
#[tokio::test]
async fn a_stop_between_the_writes_counts_once() {
    let id = turn_id(23, 1);
    for cut in [
        "doc.usage.turns.deputy.20261223",
        "doc.usage.turn-days.deputy",
        DEPUTY,
    ] {
        let b = bench();
        b.bus.cut(cut, 0);
        let msg = b
            .publish("e1", "20261223T120200Z", end(&id, &["said"]))
            .await;
        let handled = b.svc.handle(&b.ctx, &msg).await;
        assert!(matches!(handled, Handled::Stuck(_)), "{cut}: {handled:?}");
        assert!(b.held(DEPUTY).await.is_none(), "{cut}");
        let restarted = UsageService::default();
        assert_eq!(restarted.handle(&b.ctx, &msg).await, Handled::Done);
        assert_eq!(b.deputy().await["turns"], 1, "{cut}");
    }
}

/// The turns from before usage read them are counted at the first start, once.
#[tokio::test]
async fn the_first_start_counts_the_earlier_turns() {
    let b = bench();
    let id = turn_id(23, 1);
    let at = "20261223T120200Z";
    let first = run(Some(&id), json!(100), json!(10));
    b.publish("r1", at, first).await;
    b.publish("e1", at, end(&id, &["said"])).await;
    b.bus.cut("doc.usage.turn-history", 0);
    assert!(hgl_ai_usage::start(b.ctx.hub.clone()).await.is_err());
    for _ in 0..2 {
        let running = hgl_ai_usage::start(b.ctx.hub.clone()).await.unwrap();
        running.stop().await.unwrap();
        let held = b.deputy().await;
        assert_eq!(held["turns"], 1);
        assert_eq!(held["days"][0]["cost"], tokens(100, 10));
    }
}
