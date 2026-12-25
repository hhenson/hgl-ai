//! The turns of a control seat by day, cause and model (hgl-ai#3991), with the contracts'
//! examples as input.

use std::num::NonZeroUsize;
use std::sync::Arc;

use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::{Ctx, Draft, Handled, Hub, Message, ScriptedClock, Unit};
use hgl_ai_usage::{UsageService, schema};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::tasks::inputs;

const DEPUTY: &str = "doc.usage.seat.control.deputy";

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
        self.publish_v(2, id, stamp, body).await
    }

    async fn publish_v(&self, v: u32, id: &str, stamp: &str, body: Value) -> Message {
        self.clock.set(parse_stamp(stamp).unwrap());
        let kind = match body.get("phase") {
            Some(_) => "evt.bridge.turn",
            None => "evt.roles.run",
        };
        let bridge = self.bus.connect("bridge.host-a");
        let draft = Draft::new(kind, body).v(v).id(id);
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
    assert_eq!(names, [DEPUTY, "doc.usage.seat.control.designer"]);
    assert_eq!(b.deputy().await["turns"], 1);
    let designer = b.held("doc.usage.seat.control.designer").await.unwrap();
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

/// A stop before each of the four writes: the event given again counts once.
#[tokio::test]
async fn a_stop_between_the_writes_counts_once() {
    let id = turn_id(23, 1);
    for cut in [
        "doc.usage.turns.deputy.20261223",
        "doc.usage.turn-days.deputy.202612",
        "doc.usage.turn-months.deputy",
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

/// The key is the seat's by its parts, as each reader makes it.
#[tokio::test]
async fn the_key_is_the_seats_own() {
    let b = bench();
    let mut body = end("20261223T120000Z-host-a-seat_a-1-1", &["ask"]);
    body["seat"]["name"] = json!("seat_a");
    b.give("e1", "20261223T120200Z", body).await;
    let held = b.held("doc.usage.seat.control.seat_5fa").await.unwrap();
    assert_eq!(held["seat"], "seat_a");
}

/// Years of turns: the totals of a month have no rows, an old month is still corrected by
/// a late run, and a turn that began in an old month is of the day it ended.
#[tokio::test]
async fn old_months_keep_their_totals_and_take_late_events() {
    let mut b = bench();
    b.svc = UsageService::with_seat_days(NonZeroUsize::new(2).unwrap());
    let id = |stamp: &str| format!("{stamp}-host-a-deputy-1-1");
    for year in 2024..=2026 {
        for month in 1..=12 {
            let stamp = format!("{year}{month:02}10T120000Z");
            let name = format!("e{year}{month:02}");
            b.give(&name, &stamp, end(&id(&stamp), &["said"])).await;
        }
    }
    let row = |day: &str, cause: &str, turns: u64| {
        json!({"day": day, "for": cause, "model": "model-b", "turns": turns,
            "unknown": turns})
    };
    let (dec, nov) = (row("2026-12-10", "said", 1), row("2026-11-10", "said", 1));
    let held = b.deputy().await;
    assert_eq!(held["turns"], 36);
    assert_eq!(held["days"], json!([dec, nov]));

    // A late run of the oldest turn, and a turn that ran on from an old month.
    let old = id("20240110T120000Z");
    let late = run(Some(&old), json!(100), json!(10));
    b.give("r1", "20261210T130000Z", late).await;
    let long = id("20250305T120000Z");
    b.give("e1", "20261210T130000Z", end(&long, &["wake"]))
        .await;
    let held = b.deputy().await;
    assert_eq!(
        (&held["turns"], &held["input_tokens"]),
        (&json!(37), &json!(100))
    );
    assert_eq!(held["last"]["id"], json!(long));
    let wake = row("2026-12-10", "wake", 1);
    assert_eq!(held["days"], json!([dec, wake, nov]));

    let hub = &b.ctx.hub;
    let months = hub.doc_get("doc.usage.turn-months.deputy").await.unwrap();
    let months = months.unwrap().value;
    let months = months.as_object().unwrap();
    assert_eq!(months.len(), 36);
    for (month, totals) in months {
        assert!(totals.get("rows").is_none());
        let bytes = totals.to_string().len();
        assert!(bytes < 1024, "{month}: {bytes}");
    }
    let days = hub.doc_keys("doc.usage.turn-days.deputy.").await.unwrap();
    assert_eq!(days.len(), 36);
}

/// The end may name no model. The one stamped on its run is then the row's.
#[tokio::test]
async fn a_runs_model_stands_in_for_the_ends() {
    let id = turn_id(23, 1);
    let at = "20261223T120200Z";
    for (output, figure) in [
        (json!(10), json!({"cost": tokens(100, 10)})),
        (Value::Null, json!({"unknown": 1})),
    ] {
        for end_first in [true, false] {
            let b = bench();
            let mut silent = end(&id, &["said"]);
            silent.as_object_mut().unwrap().remove("model");
            let mut events = [
                ("e1", silent),
                ("r1", run(Some(&id), json!(100), output.clone())),
            ];
            if !end_first {
                events.reverse();
            }
            for (name, body) in events {
                b.give(name, at, body).await;
            }
            let mut row = json!({"day": "2026-12-23", "for": "said",
                "model": "claude-opus-5-5", "turns": 1});
            let fields = row.as_object_mut().unwrap();
            fields.extend(figure.as_object().unwrap().clone());
            let held = b.deputy().await;
            assert_eq!(held["days"], json!([row]), "end first: {end_first}");
            assert_eq!(held["last"]["model"], "claude-opus-5-5");
        }
    }
}

/// How a model of over 128 characters is shown.
fn cut(model: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(model));
    let shown = format!("{}…{}", &model[..111], &digest[..16]);
    assert_eq!(shown.chars().count(), 128);
    shown
}

/// Two long names that differ only at their end are two rows.
#[tokio::test]
async fn long_models_with_one_beginning_stay_apart() {
    let at = "20261223T120200Z";
    let models = ["AA", "AB"].map(|last| format!("{}{last}", "m".repeat(127)));
    let mut events = Vec::new();
    for (n, model) in (1..).zip(&models) {
        let id = turn_id(23, n);
        let mut silent = end(&id, &["wake"]);
        silent.as_object_mut().unwrap().remove("model");
        let mut long = run(Some(&id), json!(100 * n), json!(n));
        long["model"] = json!(model);
        events.push((format!("e{n}"), silent));
        events.push((format!("r{n}"), long));
    }
    let mut rows =
        [(&models[0], tokens(100, 1)), (&models[1], tokens(200, 2))].map(|(model, cost)| {
            json!({"day": "2026-12-23", "for": "wake", "model": cut(model), "turns": 1,
                "cost": cost})
        });
    rows.sort_by_key(|row| row["model"].as_str().unwrap().to_owned());
    for _ in 0..2 {
        let b = bench();
        for (name, body) in &events {
            b.give(name, at, body.clone()).await;
        }
        assert_eq!(b.deputy().await["days"], json!(rows));
        events.reverse();
    }
}

/// A run's model can be longer than the document takes. It is cut, and its turn is not
/// among those that ran none.
#[tokio::test]
async fn a_model_too_long_for_the_row_is_cut_and_not_dropped() {
    let id = turn_id(23, 1);
    let at = "20261223T120200Z";
    let long = cut(&"m".repeat(129));
    for (length, shown) in [(128, "m".repeat(128)), (129, long)] {
        for (output, figure) in [
            (json!(10), json!({"cost": tokens(100, 10)})),
            (Value::Null, json!({"unknown": 1})),
        ] {
            for end_first in [true, false] {
                let b = bench();
                let mut silent = end(&id, &["wake"]);
                silent.as_object_mut().unwrap().remove("model");
                let mut long = run(Some(&id), json!(100), output.clone());
                long["model"] = json!("m".repeat(length));
                let none = not_started(&turn_id(23, 2));
                let mut events = [("e1", silent), ("r1", long), ("e2", none)];
                if !end_first {
                    events.reverse();
                }
                for (name, body) in events {
                    b.give(name, at, body).await;
                }
                let mut row = json!({"day": "2026-12-23", "for": "wake", "model": shown,
                    "turns": 1});
                let fields = row.as_object_mut().unwrap();
                fields.extend(figure.as_object().unwrap().clone());
                let no_model = json!({"day": "2026-12-23", "for": "wake", "turns": 1});
                assert_eq!(
                    b.deputy().await["days"],
                    json!([row, no_model]),
                    "{length}, end first: {end_first}"
                );
            }
        }
    }
}

/// The contract's reader check: only a worker's clean end with a note states `idle`.
#[tokio::test]
async fn an_idle_that_cannot_be_is_refused() {
    let b = bench();
    let at = "20261223T120200Z";
    let turns = "bridge/evt.bridge.turn.v2.examples/ok";
    let good = example(&format!("{turns}/ended-idle-nothing-refused.json"));
    b.give("good", at, good.clone()).await;
    let mut control = end(&turn_id(23, 1), &["said"]);
    control["idle"] = json!({});
    let mut no_note = good.clone();
    no_note["notes"] = json!([]);
    let mut not_clean = good;
    not_clean["outcome"] = json!("stopped");
    for (name, body) in [
        ("control", control),
        ("no-note", no_note),
        ("not-clean", not_clean),
    ] {
        let msg = b.publish(name, at, body).await;
        let handled = b.svc.handle(&b.ctx, &msg).await;
        assert!(
            matches!(handled, Handled::Refused(_)),
            "{name}: {handled:?}"
        );
    }
    assert!(b.held(DEPUTY).await.is_none());
}

/// The end of a turn that failed after its model started, for the reason `kind`.
fn failed(id: &str, kind: &str) -> Value {
    let mut body = end(id, &["wake"]);
    body["phase"] = json!("failed");
    body["outcome"] = json!("failed");
    body["ending"] = json!({"kind": kind, "why": "the provider's message"});
    body
}

/// hgl-ai#4964: the same turns as v2 and as v3 come to the same document, whether they
/// come one by one or are found at the first start.
#[tokio::test]
async fn a_v3_turn_is_read_as_its_v2() {
    let at = "20261223T120200Z";
    let id = |n| turn_id(23, n);
    let mut documents = Vec::new();
    for v in [2, 3] {
        for at_start in [false, true] {
            let b = bench();
            let used = run(Some(&id(1)), json!(100), json!(10));
            let mut given = vec![b.publish("r1", at, used).await];
            for (name, body) in [
                ("e1", end(&id(1), &["said"])),
                ("e2", failed(&id(2), "crashed")),
                ("e3", not_started(&id(3))),
            ] {
                given.push(b.publish_v(v, name, at, body).await);
            }
            if at_start {
                let running = hgl_ai_usage::start(b.ctx.hub.clone()).await.unwrap();
                running.stop().await.unwrap();
            } else {
                for msg in &given {
                    assert_eq!(b.svc.handle(&b.ctx, msg).await, Handled::Done);
                }
            }
            documents.push(b.deputy().await);
        }
    }
    assert_eq!(documents[0]["turns"], 3);
    assert!(documents.iter().all(|held| *held == documents[0]));
}

/// hgl-ai#4964: a turn that the provider refused is a failed one with its model, as one
/// that crashed.
#[tokio::test]
async fn a_refused_turn_counts_as_any_other_failed_one() {
    let at = "20261223T120200Z";
    let id = turn_id(23, 1);
    let mut documents = Vec::new();
    for kind in ["crashed", "refused"] {
        let b = bench();
        let msg = b.publish_v(3, "e1", at, failed(&id, kind)).await;
        assert_eq!(b.svc.handle(&b.ctx, &msg).await, Handled::Done);
        let used = run(Some(&id), json!(100), json!(10));
        b.give("r1", at, used).await;
        documents.push(b.deputy().await);
    }
    let row = json!({"day": "2026-12-23", "for": "wake", "model": "model-b", "turns": 1,
        "cost": tokens(100, 10)});
    assert_eq!(documents[1]["days"], json!([row]));
    assert_eq!(documents[1]["outcomes"], json!({"failed": 1}));
    assert_eq!(documents[0], documents[1]);
}

/// Each version is judged by its own contract, and only a turn has a v3.
#[tokio::test]
async fn a_version_that_is_not_read_is_refused() {
    let b = bench();
    let at = "20261223T120200Z";
    let id = turn_id(23, 1);
    for (v, name, body) in [
        (2, "refused-in-v2", failed(&id, "refused")),
        (4, "turn-v4", end(&id, &["said"])),
        (3, "run-v3", run(Some(&id), json!(100), json!(10))),
    ] {
        let msg = b.publish_v(v, name, at, body).await;
        let handled = b.svc.handle(&b.ctx, &msg).await;
        assert!(
            matches!(handled, Handled::Refused(_)),
            "{name}: {handled:?}"
        );
    }
    assert!(b.held(DEPUTY).await.is_none());
}
