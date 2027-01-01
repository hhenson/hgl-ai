//! Two instances of the service on one hub (hgl-ai#7296): at each write of each event one is
//! stopped or held, and the next one goes on. What the hub then has is what one undisturbed
//! instance leaves.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::hub::EVENTS;
use hgl_ai_kit::hub::memory::{Ev, Gate, MemoryHub};
use hgl_ai_kit::service::Running;
use hgl_ai_kit::{
    About, Answer, Clock, Ctx, Draft, Handled, Hub, Message, Place, ScriptedClock, Unit,
};
use hgl_ai_usage::{UsageService, schema, task};
use serde_json::{Value, json};

use super::tasks::inputs;

const HEAD: &str = "0e9d8c7b6a5f4e3d2c1b0a99887766554433221f";
const MERGE: &str = "4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f";
const MODEL: &str = "claude-opus-5-5";
/// The account that the login has left, and the one that it has.
const LEFT: &str = "0a1b2c3d4e5f";
const HELD: &str = "5e1f0c2a9b77";
/// The point before the event is acknowledged.
const ACK: &str = "ack";

struct Given {
    sender: &'static str,
    kind: &'static str,
    v: u32,
    about: Option<About>,
    body: Value,
}

fn example(path: &str) -> Value {
    let whole: Value = serde_json::from_str(&inputs::CONTRACTS[path]).unwrap();
    whole["body"].clone()
}

fn given(sender: &'static str, kind: &'static str, v: u32, body: Value) -> Given {
    Given {
        sender,
        kind,
        v,
        about: None,
        body,
    }
}

impl Given {
    fn about(mut self, issue: Option<u64>, pr: Option<u64>, head: Option<&str>) -> Self {
        self.about = Some(About {
            repo: Some("demo".into()),
            issue,
            pr,
            head: head.map(str::to_owned),
            ..About::default()
        });
        self
    }
}

fn with(mut body: Value, fields: Value) -> Value {
    for (field, value) in fields.as_object().unwrap() {
        body[field] = value.clone();
    }
    body
}

/// Each kind of event that usage acts on, but its own `evt.usage.override`, which
/// [`a_rewrite_is_made_once`] has.
fn events() -> Vec<Given> {
    const BRIDGE: &str = "bridge.host-a";
    let task = json!({"repo": "demo", "issue": 12});
    let seat = json!({"kind": "worker", "role": "impl", "repo": "demo", "issue": 12});
    let first = "20261219T140000Z-host-a-impl-demo-12-1-1";
    let spent = "20261219T150000Z-host-a-impl-demo-12-1-2";
    let deputy = "20261223T160000Z-host-a-deputy-1-1";
    let reading = |account: &str| {
        let body = example("bridge/evt.bridge.account.v1.examples/ok/spent.json");
        let of = json!({"host": "host-a", "login": "claude-a", "account": account});
        given(BRIDGE, "evt.bridge.account", 1, with(body, of))
    };
    let run = |turn: &str, input: u64| {
        let body = example("roles/evt.roles.run.v2.examples/ok/v3-binding-1.json");
        let of = json!({"seat": seat, "task": task, "turn": turn, "host": "host-a",
            "binding": 1, "input_tokens": input, "output_tokens": 10});
        given(BRIDGE, "evt.roles.run", 2, with(body, of))
    };
    let bound = with(
        example("bridge/evt.bridge.seat.v1.examples/ok/bound.json"),
        json!({"host": "host-a", "seat": seat, "task": task, "account": "claude-a",
            "model": MODEL, "role": "implementor", "binding": {"number": 1, "host": "host-a",
            "account": "claude-a", "model": MODEL, "level": "full"}}),
    );
    let turn = |v: u32, name: &str, id: &str, more: Value| {
        let body = example(&format!(
            "bridge/evt.bridge.turn.v{v}.examples/ok/{name}.json"
        ));
        let of = json!({"id": id, "host": "host-a", "seat": seat, "task": task, "binding": 1,
            "account": "claude-a", "model": MODEL});
        given(BRIDGE, "evt.bridge.turn", v, with(with(body, of), more))
    };
    let receipt = with(
        example("roles/evt.roles.receipt.v2.examples/ok/findings.json"),
        json!({"repo": "demo", "pr": 40, "head": HEAD, "verdict": "findings"}),
    );
    let mut landed = example("lander/evt.lander.landed.v1.examples/ok/by-rules.json");
    landed["merge"]["merge_commit"] = json!(MERGE);
    landed["merge"]["resulting_main"] = json!(MERGE);
    let issue = |name: &str| {
        let body = example(&format!("forge/evt.forge.issue.v1.examples/ok/{name}.json"));
        with(body, json!({"number": 12}))
    };
    let labelled = with(
        issue("labelled"),
        json!({"labels": [1], "names": ["complexity:simple"]}),
    );
    vec![
        reading(LEFT),
        reading(HELD),
        given(BRIDGE, "evt.bridge.seat", 1, bound),
        given(
            "forge",
            "evt.forge.pr",
            1,
            example("forge/evt.forge.pr.v1.examples/ok/opened.json"),
        )
        .about(Some(12), Some(40), Some(HEAD)),
        given("forge", "evt.forge.issue", 1, labelled).about(Some(12), None, None),
        run(first, 100),
        turn(
            2,
            "ended",
            first,
            json!({"can_write": true, "end_head": HEAD}),
        )
        .about(Some(12), Some(40), None),
        run(spent, 200),
        turn(
            3,
            "failed",
            spent,
            json!({"outcome": "quota", "ending": {"kind": "allowance-spent"}}),
        )
        .about(Some(12), Some(40), None),
        given(
            BRIDGE,
            "evt.roles.run",
            2,
            with(
                example("roles/evt.roles.run.v2.examples/ok/v3-with-turn.json"),
                json!({"turn": deputy, "input_tokens": 5, "output_tokens": 6}),
            ),
        ),
        given(
            BRIDGE,
            "evt.bridge.turn",
            2,
            with(
                example("bridge/evt.bridge.turn.v2.examples/ok/ended-deputy.json"),
                json!({"id": deputy}),
            ),
        ),
        given(BRIDGE, "evt.roles.receipt", 2, receipt).about(Some(12), Some(40), Some(HEAD)),
        given("lander", "evt.lander.landed", 1, landed).about(Some(12), Some(40), Some(HEAD)),
        given(
            BRIDGE,
            "evt.roles.escaped",
            1,
            example("roles/evt.roles.escaped.v1.examples/ok/traced.json"),
        )
        .about(None, Some(40), Some(MERGE)),
        given("forge", "evt.forge.issue", 1, issue("closed")).about(Some(12), None, None),
    ]
}

/// The `n`th call at a gate of the hub, from 1.
type Point = (String, usize);

/// Each of `calls` with its number among those of its name.
fn numbered(calls: Vec<String>) -> Vec<Point> {
    let mut seen = BTreeMap::new();
    let number = |call: String| {
        let n = seen.entry(call.clone()).or_insert(0);
        *n += 1;
        (call, *n)
    };
    calls.into_iter().map(number).collect()
}

struct Pair {
    bus: MemoryHub,
    clock: ScriptedClock,
}

impl Pair {
    fn new() -> Self {
        let (bus, clock) = MemoryHub::scripted();
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        for unit in ["forge", "lander"] {
            bus.unit(unit, unit, false);
            bus.grant(unit, &format!("evt.{unit}.>"));
        }
        bus.only("req.usage.override", &["operator"]);
        Self { bus, clock }
    }

    async fn start(&self) -> Running {
        let hub = Arc::new(self.bus.connect("usage"));
        hgl_ai_usage::start(hub).await.unwrap()
    }

    /// Publish event `n`, at a time of its own.
    async fn publish(&self, n: usize, event: &Given) -> Place {
        let at = parse_stamp("20261224T120000Z").unwrap();
        self.clock
            .set(at + chrono::Duration::minutes(i64::try_from(n).unwrap()));
        let mut draft = Draft::new(event.kind, event.body.clone())
            .v(event.v)
            .id(format!("e{n}"));
        if let Some(about) = &event.about {
            draft = draft.about(about.clone());
        }
        let hub = self.bus.connect(event.sender);
        hub.publish(draft).await.unwrap().place
    }

    // The publisher runs independently after the turn has saved its refusal.
    async fn wait_for_spent(&self, events: &[Given]) {
        if events.iter().any(|e| e.body["outcome"] == "quota") {
            self.bus
                .until(|bus| bus.stored().iter().any(|m| m.subject == "evt.usage.spent"))
                .await;
        }
    }

    /// The place that the next event will have.
    fn next_event(&self) -> Place {
        let stored = self.bus.stored();
        let last = stored.iter().rev().find(|m| m.place.stream == EVENTS);
        Place::new(EVENTS, last.map_or(1, |m| m.place.seq + 1))
    }

    /// The id of each event, by its place. The kit gives its record of an override a new one
    /// each time, so that has its kind.
    fn ids(&self) -> BTreeMap<u64, String> {
        let stored = self.bus.stored();
        let events = stored.iter().filter(|m| m.place.stream == EVENTS);
        events
            .map(|m| (m.place.seq, m.decode().unwrap().env))
            .map(|(place, env)| match env.kind.as_str() {
                "evt.usage.override" => (place, env.kind),
                _ => (place, env.id),
            })
            .collect()
    }

    /// Hold the call at `point`; those of its name before it pass.
    fn gate(&self, (call, n): &Point) -> Gate {
        for _ in 1..*n {
            self.bus.gate(call).open();
        }
        self.bus.gate(call)
    }

    /// Where a call of the unit can be held, in the order of its writes since `writes` and
    /// `stored`: before each write of a document, after an update, and before each event.
    fn calls(&self, writes: usize, stored: usize) -> Vec<String> {
        let all = self.bus.writes();
        let mut calls = Vec::new();
        for (i, write) in all.iter().enumerate().skip(writes) {
            // The kit's own sign of life is no write of the event's.
            if write.name.starts_with("doc.usage.alive.")
                || write.name == "doc.usage.spent-history"
                || write.name.starts_with("doc.usage.spent-receipt.")
            {
                continue;
            }
            let first = !all[..i].iter().any(|before| before.name == write.name);
            let how = if first { "create" } else { "put" };
            calls.push(format!("{how}:{}", write.name));
            if !first {
                calls.push(format!("wrote:{}", write.name));
            }
        }
        for event in self.bus.stored().iter().skip(stored) {
            if event.subject.starts_with("evt.usage.") && event.subject != "evt.usage.spent" {
                calls.push(format!("publish:{}", event.subject));
            }
        }
        calls
    }

    /// Each value in turn of the documents that others read and of the task's own record,
    /// and the bodies of the unit's events.
    fn result(&self) -> Outcome {
        let at = self.ids();
        let mut docs = BTreeMap::<String, Vec<Value>>::new();
        for write in self.bus.writes() {
            let kind = write.name.split('.').nth(2).unwrap();
            if ![
                "account",
                "seat",
                "cost",
                "model",
                "host",
                "task",
                "task-cost",
            ]
            .contains(&kind)
            {
                continue;
            }
            let contract = format!("doc.usage.{kind}.v1");
            assert!(
                kind.starts_with("task") || schema::accepts(&contract, &write.value),
                "{}",
                write.name
            );
            let mut value = write.value;
            by_id(&mut value, &at);
            docs.entry(write.name).or_default().push(value);
        }
        let mut ids = BTreeSet::new();
        let (mut costs, mut spent) = (Vec::new(), Vec::new());
        for event in self.bus.stored() {
            let event = event.decode().unwrap();
            match event.env.kind.as_str() {
                "evt.usage.cost" => costs.push(event.body),
                "evt.usage.spent" => spent.push(event.body),
                _ => {}
            }
            assert!(ids.insert(event.env.id.clone()), "{} twice", event.env.id);
        }
        Outcome { docs, costs, spent }
    }
}

#[derive(Debug, PartialEq)]
struct Outcome {
    docs: BTreeMap<String, Vec<Value>>,
    costs: Vec<Value>,
    spent: Vec<Value>,
}

impl Outcome {
    /// The last of each: where events overlap, their writes and statements can be shared or
    /// come in another order.
    fn last(mut self) -> Self {
        // It names the last statement, which can be one that mends.
        self.docs
            .retain(|name, _| !name.starts_with("doc.usage.task-cost."));
        for values in self.docs.values_mut() {
            values.drain(..values.len() - 1);
        }
        self.costs.drain(..self.costs.len().saturating_sub(1));
        self
    }
}

/// Name each place by its event: each start puts an event of the kit's between them.
fn by_id(value: &mut Value, at: &BTreeMap<u64, String>) {
    match value {
        Value::Object(fields) => {
            for (field, value) in fields {
                match value.as_u64().filter(|_| field == "place") {
                    Some(place) => *value = json!(at[&place]),
                    None => by_id(value, at),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| by_id(item, at)),
        _ => {}
    }
}

async fn done(service: &mut Running, n: usize) {
    let id = format!("e{n}");
    let status = service
        .wait(|s| s.stuck.is_some() || s.handled.iter().any(|(_, held, _)| *held == id))
        .await;
    assert_eq!(status.stuck, None);
    let (_, _, how) = status.handled.iter().find(|h| h.1 == id).unwrap();
    assert_eq!(*how, hgl_ai_kit::Handled::Done, "{id}");
}

/// What becomes of an instance at the point where it is held.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Held {
    /// It is ended there, and the next one has its event.
    Stops,
    /// The hub gives its event to the next one as well, and it goes on after all the rest.
    IsLate,
    /// It alone has its event, as one that an `unskip` gave it, and it goes on after all the
    /// rest.
    Lags,
}

/// One instance alone: what it leaves, and the points of each event.
async fn alone(events: &[Given]) -> (Outcome, Vec<Vec<Point>>) {
    let pair = Pair::new();
    let mut one = pair.start().await;
    let mut points = Vec::new();
    for (n, event) in events.iter().enumerate() {
        let (writes, stored) = (pair.bus.writes().len(), pair.bus.stored().len());
        pair.publish(n, event).await;
        done(&mut one, n).await;
        let mut calls = pair.calls(writes, stored);
        assert!(!calls.is_empty(), "{} does nothing", event.kind);
        // All is done, and the hub does not know it.
        calls.push(ACK.into());
        points.push(numbered(calls));
    }
    pair.wait_for_spent(events).await;
    one.stop().await.unwrap();
    (pair.result(), points)
}

/// Each instance is held at point `k` of an event that `holds` names, and there the next
/// one starts beside it.
async fn exchanged(
    events: &[Given],
    points: &[Vec<Point>],
    k: usize,
    held: Held,
    holds: impl Fn(usize) -> bool,
) -> Outcome {
    let pair = Pair::new();
    let mut now = pair.start().await;
    let mut waiting = Vec::new();
    for (n, event) in events.iter().enumerate() {
        let Some(point) = points[n].get(k).filter(|_| holds(n)) else {
            pair.publish(n, event).await;
            done(&mut now, n).await;
            continue;
        };
        let place = pair.next_event();
        let call = point.0.replace(ACK, &format!("ack:{place}"));
        let gate = pair.gate(&(call, point.1));
        assert_eq!(pair.publish(n, event).await, place);
        let reached = tokio::select! {
            () = gate.reached() => true,
            () = done(&mut now, n) => false,
        };
        if !reached {
            // What lags behind can have left this event another way.
            assert_eq!(held, Held::Lags, "e{n} passed {point:?}");
            gate.open();
            continue;
        }
        let one = std::mem::replace(&mut now, pair.start().await);
        if held == Held::Stops {
            let ended = one.stop_unless(std::future::ready(())).await;
            assert!(ended.is_none(), "e{n} was not held at {point:?}");
        } else {
            // It takes nothing more: the rest is the next one's.
            waiting.push((gate, tokio::spawn(one.stop())));
        }
        if held == Held::IsLate {
            pair.bus.redeliver(&place);
        }
        if held != Held::Lags {
            done(&mut now, n).await;
        }
    }
    // The newest first, so that the oldest has the last word.
    for (gate, stopping) in waiting.into_iter().rev() {
        gate.open();
        stopping.await.unwrap().unwrap();
    }
    pair.wait_for_spent(events).await;
    now.stop().await.unwrap();
    pair.result()
}

async fn each_point(events: &[Given], held: Held, holds: impl Fn(usize) -> bool) {
    let (mut expected, points) = alone(events).await;
    if held == Held::Lags {
        expected = expected.last();
    }
    for k in 0..points.iter().map(Vec::len).max().unwrap() {
        let mut got = exchanged(events, &points, k, held, &holds).await;
        if held == Held::Lags {
            got = got.last();
        }
        for (name, doc) in &expected.docs {
            assert_eq!(got.docs.get(name), Some(doc), "{held:?} at {k}: {name}");
        }
        assert_eq!(got, expected, "{held:?} at {k}");
    }
}

/// The hand-over of a roll, at each point of each kind of event.
#[tokio::test]
async fn a_stop_at_any_write_leaves_the_rest_to_the_next() {
    let events = events();
    let (expected, _) = alone(&events).await;
    assert!(expected.costs.len() == 2 && expected.spent.len() == 1);
    each_point(&events, Held::Stops, |_| true).await;
}

/// Each other event is given to both. In halves, so that they run side by side.
#[tokio::test]
async fn an_event_given_to_both_counts_once() {
    each_point(&events(), Held::IsLate, |n| n % 2 == 0).await;
}

#[tokio::test]
async fn an_event_given_to_both_counts_once_the_other_half() {
    each_point(&events(), Held::IsLate, |n| n % 2 == 1).await;
}

/// Each other event lags, but for the readings, as a turn counts by the account that is
/// known when it is read.
#[tokio::test]
async fn an_instance_that_lags_puts_nothing_old_over_the_new() {
    each_point(&events(), Held::Lags, |n| n >= 2 && n % 2 == 0).await;
}

#[tokio::test]
async fn an_instance_that_lags_puts_nothing_old_over_the_new_the_other_half() {
    each_point(&events(), Held::Lags, |n| n >= 2 && n % 2 == 1).await;
}

#[tokio::test]
async fn a_reading_that_lags_leaves_the_account_that_the_login_has() {
    for lagging in [0, 1] {
        each_point(&events()[..2], Held::Lags, |n| n == lagging).await;
    }
}

fn rewrite() -> Draft {
    let body = json!({"way": "rewrite", "item": {"runtime": "claude", "id": HELD},
        "reason": "the probe read a stale page", "value": {"buckets": [{"scope": "all",
        "window": "5h", "used_pct": 0.0, "resets_at": "20261218T190000Z"}]}});
    Draft::new("req.usage.override", body).id("ov-1")
}

/// What a `rewrite` leaves where its instance is held at a point: the state of its answer,
/// the account's document in each revision and the records of the override; and its points.
async fn rewritten(
    held: Option<(&Point, Held)>,
) -> ((Value, Option<Vec<Value>>, Vec<Value>), Vec<Point>) {
    let pair = Pair::new();
    let mut one = pair.start().await;
    pair.publish(0, &events()[1]).await;
    done(&mut one, 0).await;
    let (writes, stored) = (pair.bus.writes().len(), pair.bus.stored().len());
    let gate = held.map(|(point, _)| pair.gate(point));
    let operator = pair.bus.connect("operator");
    let until = pair.clock.now() + chrono::Duration::hours(1);
    let asked = tokio::spawn(async move { operator.request(rewrite(), until).await });
    // The request, and the unit's own event of it once that is there.
    let given = |bus: &MemoryHub| -> Vec<_> {
        let stored = bus.stored().into_iter();
        stored
            .filter(|m| m.subject.ends_with(".usage.override"))
            .collect()
    };
    let settled = |bus: &MemoryHub| {
        let given = given(bus);
        given.len() > 1
            && given
                .iter()
                .all(|m| bus.events(&m.place).contains(&Ev::Ack))
    };
    let mut last = one;
    if let (Some(gate), Some((point, held))) = (gate, held) {
        tokio::select! {
            () = gate.reached() => {}
            () = pair.bus.until(settled) => panic!("it passed {point:?}"),
        }
        let one = std::mem::replace(&mut last, pair.start().await);
        if held == Held::Stops {
            let ended = one.stop_unless(std::future::ready(())).await;
            assert!(ended.is_none(), "it was not held at {point:?}");
        } else {
            for message in given(&pair.bus) {
                pair.bus.redeliver(&message.place);
            }
            let stopping = tokio::spawn(one.stop());
            pair.bus.until(settled).await;
            gate.open();
            stopping.await.unwrap().unwrap();
        }
    }
    let Answer::Reply(reply) = asked.await.unwrap().unwrap() else {
        panic!("no answer");
    };
    pair.bus.until(settled).await;
    let mut calls = pair.calls(writes, stored);
    let given = given(&pair.bus);
    let request = given[0].decode().unwrap();
    calls.push(format!("answer:{}", request.env.reply.unwrap()));
    calls.extend(given.iter().map(|m| format!("ack:{}", m.place)));
    last.stop().await.unwrap();
    let name = format!("doc.usage.account.claude.{HELD}");
    let doc = pair.result().docs.remove(&name);
    let records = given[1..].iter().map(|m| m.decode().unwrap().body);
    let state = reply.body["state"].clone();
    ((state, doc, records.collect()), numbered(calls))
}

/// The operator's `rewrite` and the unit's own event of it, `evt.usage.override`: also held
/// at the answer and at each acknowledgement.
#[tokio::test]
async fn a_rewrite_is_made_once() {
    let (expected, points) = rewritten(None).await;
    assert_eq!(expected.0, "done");
    // The reading, the rewrite, and its place by its own event.
    let doc = expected.1.as_ref().unwrap();
    assert_eq!(doc.len(), 3);
    assert_eq!(doc[2]["buckets"][0]["used_pct"], 0.0);
    assert_eq!(expected.2.len(), 1);
    let account = format!("put:doc.usage.account.claude.{HELD}");
    assert!(points.contains(&(account, 2)), "{points:?}");
    for point in &points {
        for held in [Held::Stops, Held::IsLate] {
            let (got, _) = rewritten(Some((point, held))).await;
            assert_eq!(got.0, expected.0, "{held:?} at {point:?}");
            assert_eq!(got.1, expected.1, "{held:?} at {point:?}");
            assert_eq!(got.2.len(), 1, "{held:?} at {point:?}");
        }
    }
}

/// One instance stops after a rewrite's figures and before its journal says so, while
/// another one has a reading past the time that they hold until. That reading drops them,
/// and the next start does not bring them back.
#[tokio::test]
async fn a_rewrite_that_a_reading_ended_is_not_made_again() {
    let pair = Pair::new();
    let mut one = pair.start().await;
    pair.publish(0, &events()[1]).await;
    done(&mut one, 0).await;

    let name = format!("doc.usage.account.claude.{HELD}");
    let read = pair.bus.gate(&format!("get:{name}"));
    let mut later = events().remove(1);
    later.body["observed_at"] = json!("20261218T193000Z");
    later.body["collected_at"] = json!("20261218T193000Z");
    later.body["exhaustion"] = json!([]);
    later.body["buckets"][0]["used_pct"] = json!(12.0);
    later.body["buckets"][0]["resets_at"] = json!("20261219T000000Z");
    pair.publish(1, &later).await;
    read.reached().await;

    let hub = pair.bus.connect("usage");
    let journal = "doc.usage.rewrite.ov-1";
    let unfinished = pair.bus.gate(&format!("put:{journal}"));
    let ctx = Ctx {
        unit: "usage".into(),
        hub: Arc::new(hub.clone()),
    };
    let (request, of) = super::rewrite_req("ov-1", "claude", HELD, 0.0, "20261218T190000Z");
    let other = tokio::spawn(async move {
        let svc = UsageService::default();
        svc.way(&ctx, &request, &of).await
    });
    unfinished.reached().await;
    other.abort();
    assert!(other.await.unwrap_err().is_cancelled());

    read.open();
    done(&mut one, 1).await;
    let two = pair.start().await;
    for service in [one, two] {
        service.stop().await.unwrap();
    }
    let doc = hub.doc_get(&name).await.unwrap().unwrap().value;
    assert_eq!(doc["buckets"], later.body["buckets"]);
    assert!(doc.get("operator").is_none(), "{doc}");
    let journal = hub.doc_get(journal).await.unwrap().unwrap().value;
    assert_eq!(journal["state"], "done");
}

const TASK: &str = "doc.usage.task.demo.12";
const SAID: &str = "doc.usage.task-cost.demo.12";
const COST: &str = "publish:evt.usage.cost";

/// A hub with the binding counted, the two runs of the task to come, and what gives one to
/// an instance of its own.
async fn two_runs() -> (Pair, [Message; 2], Ctx) {
    let pair = Pair::new();
    let hub = Arc::new(pair.bus.connect("usage"));
    let ctx = Ctx {
        unit: "usage".into(),
        hub: hub.clone(),
    };
    let events = events();
    let mut given = Vec::new();
    for (n, event) in [&events[2], &events[5], &events[7]].into_iter().enumerate() {
        pair.publish(n, event).await;
        given.push(hub.fetch(&format!("e{n}")).await.unwrap().unwrap());
    }
    handle(&ctx, &given[0]).await.unwrap();
    let [_, first, second] = given.try_into().unwrap();
    (pair, [first, second], ctx)
}

fn handle(ctx: &Ctx, msg: &Message) -> tokio::task::JoinHandle<()> {
    let (ctx, msg) = (ctx.clone(), msg.clone());
    tokio::spawn(async move {
        let handled = UsageService::default().handle(&ctx, &msg).await;
        assert_eq!(handled, Handled::Done);
    })
}

/// The tokens in of each statement, in order.
fn stated(pair: &Pair) -> Vec<u64> {
    let stored = pair.bus.stored().into_iter();
    stored
        .filter(|m| m.subject == "evt.usage.cost")
        .map(|m| m.decode().unwrap().body["cost"]["input_tokens"].clone())
        .map(|tokens| tokens.as_u64().unwrap())
        .collect()
}

/// The hub's other events come between any two calls, and hold up no statement.
#[tokio::test]
async fn a_busy_hub_does_not_hold_up_a_statement() {
    let (pair, [first, _], ctx) = two_runs().await;
    let other = pair.bus.connect("forge");
    let mut work = handle(&ctx, &first);
    for n in 0.. {
        assert!(n < 10, "it is held up by the events of others");
        let read = pair.bus.gate(&format!("get:{TASK}"));
        tokio::select! {
            () = read.reached() => {}
            worked = &mut work => {
                worked.unwrap();
                break;
            }
        }
        let draft = Draft::new("evt.forge.issue", events().remove(4).body);
        other.publish(draft.id(format!("other-{n}"))).await.unwrap();
        read.open();
    }
    assert_eq!(stated(&pair), [100]);
}

/// An instance states older figures late, and stops before it writes that down, or before it
/// states the recorded ones again: its event, given again, mends it.
#[tokio::test]
async fn older_figures_that_came_last_are_mended_after_a_stop() {
    for stop in [&format!("put:{SAID}"), COST] {
        let (pair, [first, second], ctx) = two_runs().await;
        let late = pair.bus.gate(COST);
        let mut one = handle(&ctx, &first);
        late.reached().await;
        handle(&ctx, &second).await.unwrap();
        assert_eq!(stated(&pair), [300]);
        let mending = pair.bus.gate(stop);
        late.open();
        tokio::select! {
            () = mending.reached() => {}
            _ = &mut one => panic!("it left the older figures last"),
        }
        one.abort();
        assert!(one.await.unwrap_err().is_cancelled());
        assert_eq!(stated(&pair), [300, 100], "{stop}");

        // More than once: it is mended once.
        for _ in 0..2 {
            handle(&ctx, &first).await.unwrap();
            assert_eq!(stated(&pair), [300, 100, 300], "{stop}");
        }
    }
}

/// An event given again after the hub's duplicate window states nothing again.
#[tokio::test]
async fn a_replay_after_days_states_nothing_twice() {
    let (pair, [first, second], ctx) = two_runs().await;
    for msg in [&first, &second] {
        handle(&ctx, msg).await.unwrap();
    }
    pair.clock.advance(chrono::Duration::days(3));
    for msg in [&first, &second] {
        handle(&ctx, msg).await.unwrap();
    }
    assert_eq!(stated(&pair), [100, 300]);
}

/// The limit of that: an instance held for longer than the window, right before it
/// publishes, does so again. The last figures are still the recorded ones.
#[tokio::test]
async fn one_held_past_the_window_leaves_the_recorded_figures_last() {
    for (more, left) in [(false, vec![100, 100]), (true, vec![100, 300, 100, 300])] {
        let (pair, [first, second], ctx) = two_runs().await;
        let late = pair.bus.gate(COST);
        let one = handle(&ctx, &first);
        late.reached().await;
        handle(&ctx, &first).await.unwrap();
        if more {
            handle(&ctx, &second).await.unwrap();
        }
        pair.clock.advance(chrono::Duration::days(3));
        late.open();
        one.await.unwrap();
        assert_eq!(stated(&pair), left);
    }
}

/// So does one that stops after the event is stored and before that is written down, where
/// its event is given again only after the window.
#[tokio::test]
async fn a_late_replay_after_a_stop_leaves_the_recorded_figures_last() {
    for (more, left) in [(false, vec![100, 100]), (true, vec![100, 300, 100, 300])] {
        let (pair, [first, second], ctx) = two_runs().await;
        let stored = pair.bus.gate(&format!("put:{SAID}"));
        let one = handle(&ctx, &first);
        stored.reached().await;
        one.abort();
        assert!(one.await.unwrap_err().is_cancelled());
        assert_eq!(stated(&pair), [100]);
        if more {
            handle(&ctx, &second).await.unwrap();
        }
        pair.clock.advance(chrono::Duration::days(3));
        for _ in 0..2 {
            handle(&ctx, &first).await.unwrap();
            assert_eq!(stated(&pair), left);
        }
    }
}

/// The stream is made again and the documents stay: the places that they name are of no use,
/// and the new stream gets the figures, of a changed task and of one that is only replayed.
#[tokio::test]
async fn a_stream_made_again_gets_the_figures() {
    for changed in [true, false] {
        let (pair, [first, second], ctx) = two_runs().await;
        handle(&ctx, &first).await.unwrap();
        pair.bus.remake_stream(EVENTS);
        let (next, left) = if changed {
            (&second, 300)
        } else {
            (&first, 100)
        };
        for _ in 0..2 {
            handle(&ctx, next).await.unwrap();
            assert_eq!(stated(&pair), [left]);
        }
    }
    // While a statement is under way.
    let (pair, [first, second], ctx) = two_runs().await;
    let late = pair.bus.gate(COST);
    let one = handle(&ctx, &first);
    late.reached().await;
    handle(&ctx, &second).await.unwrap();
    pair.bus.remake_stream(EVENTS);
    late.open();
    one.await.unwrap();
    assert_eq!(stated(&pair), [100, 300]);
}

/// An instance is held right before it writes down a place, or right after it read the
/// document for that. The stream is made again, and another instance states there and writes
/// that down. The first one leaves it so: a replay past the window states nothing again.
#[tokio::test]
async fn a_place_in_a_stream_that_is_gone_replaces_none_in_the_new() {
    for call in ["get", "put"] {
        let (pair, [first, second], ctx) = two_runs().await;
        let publishes = pair.bus.gate(COST);
        let one = handle(&ctx, &first);
        publishes.reached().await;
        let writes_down = pair.bus.gate(&format!("{call}:{SAID}"));
        publishes.open();
        writes_down.reached().await;
        pair.bus.remake_stream(EVENTS);
        handle(&ctx, &first).await.unwrap();
        assert_eq!(stated(&pair), [100], "{call}");
        let hub = pair.bus.connect("usage");
        let written = hub.doc_get(SAID).await.unwrap().unwrap().value;
        writes_down.open();
        one.await.unwrap();
        let left = hub.doc_get(SAID).await.unwrap().unwrap().value;
        assert_eq!(left, written, "{call}");

        pair.clock.advance(chrono::Duration::days(3));
        handle(&ctx, &first).await.unwrap();
        assert_eq!(stated(&pair), [100], "{call}");
        handle(&ctx, &second).await.unwrap();
        assert_eq!(stated(&pair), [100, 300], "{call}");
    }
}

/// A new instance states, takes a replay and mends without a read of an event, whatever
/// the hub keeps there.
#[tokio::test]
async fn a_statement_reads_no_event() {
    let (pair, [first, second], _) = two_runs().await;
    let blind = Arc::new(super::FaultHub {
        inner: Arc::new(pair.bus.connect("usage")),
        fail_get: std::sync::Mutex::new(Some("fetch".into())),
        lose_create_ack: std::sync::Mutex::new(None),
        lose_update_ack: std::sync::Mutex::new(None),
    });
    assert!(blind.fetch("e1").await.is_err() && blind.events_tail().await.is_err());
    let count = |msg: &Message| {
        let (hub, id) = (blind.clone(), msg.env.id.clone());
        let (task, change) = task::read(msg).unwrap().unwrap();
        tokio::spawn(async move {
            let counted = task::count(hub.as_ref(), &task, &change, &id).await;
            counted.unwrap().unwrap();
        })
    };
    let late = pair.bus.gate(COST);
    let one = count(&first);
    late.reached().await;
    count(&second).await.unwrap();
    late.open();
    one.await.unwrap();
    for msg in [&first, &second] {
        count(msg).await.unwrap();
    }
    assert_eq!(stated(&pair), [300, 100, 300]);
}
