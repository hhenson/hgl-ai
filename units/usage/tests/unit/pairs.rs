//! Two instances of the service on one hub (hgl-ai#7296): at each write of each event one is
//! stopped or held, and the next one goes on. What the hub then has is what one undisturbed
//! instance leaves.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::hub::EVENTS;
use hgl_ai_kit::hub::memory::{Ev, MemoryHub};
use hgl_ai_kit::service::Running;
use hgl_ai_kit::{About, Answer, Clock, Ctx, Draft, Hub, Place, ScriptedClock, Unit};
use hgl_ai_usage::{UsageService, schema};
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

    /// Where a call of the unit can be held, in the order of its writes since `writes` and
    /// `stored`: before each write of a document, after an update, and before each event.
    fn points(&self, writes: usize, stored: usize) -> Vec<String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let all = self.bus.writes();
        let mut points = Vec::new();
        for (i, write) in all.iter().enumerate().skip(writes) {
            // The kit's own sign of life is no write of the event's.
            if write.name.starts_with("doc.usage.alive.") {
                continue;
            }
            let first = !all[..i].iter().any(|before| before.name == write.name);
            let how = if first { "create" } else { "put" };
            points.push(format!("{how}:{}", write.name));
            if !first {
                points.push(format!("wrote:{}", write.name));
            }
        }
        for event in self.bus.stored().iter().skip(stored) {
            if event.subject.starts_with("evt.usage.") {
                points.push(format!("publish:{}", event.subject));
            }
        }
        points.retain(|point| seen.insert(point.clone()));
        points
    }

    /// The documents that others read, and the events: each one's id once, and the last
    /// figures of the task.
    async fn result(&self) -> Outcome {
        let hub = self.bus.connect("usage");
        let at = self.ids();
        let mut docs = BTreeMap::new();
        for kind in ["account", "seat", "cost", "model", "host"] {
            for name in hub.doc_keys(&format!("doc.usage.{kind}.")).await.unwrap() {
                let doc = hub.doc_get(&name).await.unwrap().unwrap();
                let contract = format!("doc.usage.{kind}.v1");
                assert!(schema::accepts(&contract, &doc.value), "{name}");
                let mut value = doc.value;
                by_id(&mut value, &at);
                docs.insert(name, value);
            }
        }
        let mut ids = BTreeSet::new();
        let (mut cost, mut spent) = (None, Vec::new());
        for event in self.bus.stored() {
            let event = event.decode().unwrap();
            match event.env.kind.as_str() {
                "evt.usage.cost" => cost = Some(event.body),
                "evt.usage.spent" => spent.push(event.body),
                _ => {}
            }
            assert!(ids.insert(event.env.id.clone()), "{} twice", event.env.id);
        }
        Outcome { docs, cost, spent }
    }
}

#[derive(Debug, PartialEq)]
struct Outcome {
    docs: BTreeMap<String, Value>,
    /// The last statement, which readers take as the whole.
    cost: Option<Value>,
    spent: Vec<Value>,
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
async fn alone(events: &[Given]) -> (Outcome, Vec<Vec<String>>) {
    let pair = Pair::new();
    let mut one = pair.start().await;
    let mut points = Vec::new();
    for (n, event) in events.iter().enumerate() {
        let (writes, stored) = (pair.bus.writes().len(), pair.bus.stored().len());
        pair.publish(n, event).await;
        done(&mut one, n).await;
        let mut of_event = pair.points(writes, stored);
        assert!(!of_event.is_empty(), "{} does nothing", event.kind);
        // All is done, and the hub does not know it.
        of_event.push(ACK.into());
        points.push(of_event);
    }
    one.stop().await.unwrap();
    (pair.result().await, points)
}

/// Each instance is held at point `k` of an event that `holds` names, and there the next
/// one starts beside it.
async fn exchanged(
    events: &[Given],
    points: &[Vec<String>],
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
        let gate = pair.bus.gate(&point.replace(ACK, &format!("ack:{place}")));
        assert_eq!(pair.publish(n, event).await, place);
        let reached = tokio::select! {
            () = gate.reached() => true,
            () = done(&mut now, n) => false,
        };
        if !reached {
            // What lags behind can have left this event another way.
            assert_eq!(held, Held::Lags, "e{n} passed {point}");
            gate.open();
            continue;
        }
        let one = std::mem::replace(&mut now, pair.start().await);
        if held == Held::Stops {
            let ended = one.stop_unless(std::future::ready(())).await;
            assert!(ended.is_none(), "e{n} was not held at {point}");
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
    now.stop().await.unwrap();
    pair.result().await
}

async fn each_point(events: &[Given], held: Held, holds: impl Fn(usize) -> bool) {
    let (expected, points) = alone(events).await;
    for k in 0..points.iter().map(Vec::len).max().unwrap() {
        let got = exchanged(events, &points, k, held, &holds).await;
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
    assert!(expected.cost.is_some() && expected.spent.len() == 1);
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
/// the account's document and the records of the override; and its points.
async fn rewritten(held: Option<(&str, Held)>) -> ((Value, Value, Vec<Value>), Vec<String>) {
    let pair = Pair::new();
    let mut one = pair.start().await;
    pair.publish(0, &events()[1]).await;
    done(&mut one, 0).await;
    let (writes, stored) = (pair.bus.writes().len(), pair.bus.stored().len());
    let gate = held.map(|(point, _)| pair.bus.gate(point));
    let operator = pair.bus.connect("operator");
    let until = pair.clock.now() + chrono::Duration::hours(1);
    let asked = tokio::spawn(async move { operator.request(rewrite(), until).await });
    let mut last = one;
    if let (Some(gate), Some((point, held))) = (gate, held) {
        gate.reached().await;
        let one = std::mem::replace(&mut last, pair.start().await);
        if held == Held::Stops {
            let ended = one.stop_unless(std::future::ready(())).await;
            assert!(ended.is_none(), "it was not held at {point}");
        } else {
            let stored = pair.bus.stored();
            let request = stored.iter().find(|m| m.subject == "req.usage.override");
            pair.bus.redeliver(&request.unwrap().place);
            let stopping = tokio::spawn(one.stop());
            last.wait(|s| s.answered.iter().any(|id| id == "ov-1"))
                .await;
            gate.open();
            stopping.await.unwrap().unwrap();
        }
    }
    let Answer::Reply(reply) = asked.await.unwrap().unwrap() else {
        panic!("no answer");
    };
    let records: Vec<_> = pair
        .bus
        .stored()
        .iter()
        .filter(|m| m.subject == "evt.usage.override")
        .map(|m| m.decode().unwrap())
        .collect();
    // The first instance may have had the record's own event.
    let hub = pair.bus.connect("usage");
    pair.bus
        .until(|bus| bus.events(&records[0].place).contains(&Ev::Ack))
        .await;
    let points = pair.points(writes, stored);
    last.stop().await.unwrap();
    let name = format!("doc.usage.account.claude.{HELD}");
    let mut doc = hub.doc_get(&name).await.unwrap().unwrap().value;
    by_id(&mut doc, &pair.ids());
    let records = records.into_iter().map(|m| m.body).collect();
    ((reply.body["state"].clone(), doc, records), points)
}

/// The operator's `rewrite` and the unit's own event of it, `evt.usage.override`.
#[tokio::test]
async fn a_rewrite_is_made_once() {
    let (expected, points) = rewritten(None).await;
    assert_eq!(expected.0, "done");
    assert_eq!(expected.1["buckets"][0]["used_pct"], 0.0);
    assert_eq!(expected.2.len(), 1);
    assert!(points.contains(&"publish:evt.usage.override".into()));
    for point in &points {
        for held in [Held::Stops, Held::IsLate] {
            let (got, _) = rewritten(Some((point, held))).await;
            assert_eq!(got.0, expected.0, "{held:?} at {point}");
            assert_eq!(got.1, expected.1, "{held:?} at {point}");
            assert_eq!(got.2.len(), 1, "{held:?} at {point}");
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
