//! The service on the hub in memory, with scripted time.

use std::sync::Arc;

use chrono::Duration;
use hgl_ai_kit::{
    About, Answer, Clock as _, Draft, Handled, Hub, HubError, Level, Message, Place, Reply,
    Running, ScriptedClock, Seat, State,
    hub::{memory::MemoryHub, nats::MAX_MESSAGE_BYTES, relay::RelayHub},
    testing::relay::PlayedRelay,
};
use hgl_ai_owner::{
    command, service,
    settings::{Live, Tuning},
    store::{self, RULES},
    terminal::{Outbox, Words, check_caller},
};
use serde_json::{Value, json};

#[path = "support/acts.rs"]
mod acts;
#[path = "support/gate.rs"]
mod gate;
#[path = "support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;
#[path = "support/import.rs"]
mod import;
#[path = "support/links.rs"]
mod links;
#[path = "support/release.rs"]
mod release;
#[path = "support/rules.rs"]
mod rules;
#[path = "support/search.rs"]
mod search;
#[path = "support/since.rs"]
mod since;
#[path = "support/ways.rs"]
mod ways;

const Q: &str = "q-0123abcd";

struct Fleet {
    bus: MemoryHub,
    clock: ScriptedClock,
}

fn worker() -> Seat {
    Seat::Worker {
        role: "impl".into(),
        repo: "demo".into(),
        issue: 12,
    }
}

fn ask() -> Value {
    json!({ "type": "ask", "title": "Drain wording", "priority": "p2", "issue": "demo#12",
        "question": "Keep the wording?", "suggested": "b",
        "options": [{ "label": "a", "line": "Keep it" }, { "label": "b", "line": "Change it" }] })
}

fn accept(id: &str) -> Value {
    json!({ "id": id, "type": "answer", "user": "github:owner-login", "handle": "HPH",
        "choice": "accept", "note": "keep it simple" })
}

fn say(id: &str, body: &str) -> Value {
    json!({ "id": id, "type": "owner_message", "user": "github:owner-login", "body": body })
}

fn decide(id: &str, line: &str) -> Value {
    json!({ "id": id, "type": "decide", "user": "github:owner-login", "line": line })
}

fn correct(id: &str, decision: &str, with: Value) -> Value {
    let mut body = json!({ "id": id, "type": "correct", "decision": decision });
    body.as_object_mut()
        .unwrap()
        .extend(with.as_object().unwrap().clone());
    body
}

fn strike(id: &str, decision: &str) -> Value {
    json!({ "id": id, "type": "strike", "decision": decision })
}

fn rule(thread: &str, keys: Value) -> Value {
    json!({ "revision": 45, "keys": keys, "stamp": "20261218T182000Z", "by": "owner",
        "reason": "demo may have 6", "thread": thread })
}

fn start(title: &str) -> Value {
    json!({ "type": "start", "user": "slack:U0123", "title": title, "body": "Weekly?" })
}

fn relayed(mut body: Value) -> Value {
    body["relayed"] = json!(true);
    body
}

impl Fleet {
    async fn new() -> Self {
        let fleet = Self::without_notes().await;
        fleet.bus.grant("owner", "note.>");
        fleet
    }

    /// The owner may not write a note yet.
    async fn without_notes() -> Self {
        let (bus, clock) = MemoryHub::scripted();
        for unit in [
            "common", "owner", "bridge", "release", "rules", "state", "forge", "lander", "deploy",
            "builder", "tester",
        ] {
            let text = &CONTRACTS[&format!("{unit}/hub.toml")];
            let mut rights: Value = toml::from_str(text).unwrap();
            if unit == "owner" {
                rights["access"] = json!([]);
            }
            bus.rights(&rights);
        }
        let rules = json!({ "seat": [
            { "name": "seat-ctl", "role": "controller" },
            { "name": "seat-arc", "role": "architect" },
            { "name": "seat-tri", "role": "triage" },
            { "name": "seat-des", "role": "designer" },
        ]});
        bus.connect("rules").doc_create(RULES, rules).await.unwrap();
        Self { bus, clock }
    }

    async fn set_rules(&self, rules: Value) {
        let hub = self.bus.connect("rules");
        let there = hub.doc_get(RULES).await.unwrap().unwrap().revision;
        hub.doc_update(RULES, rules, there).await.unwrap();
    }

    /// The rules get the section `deputy`, with these rows in its menu.
    async fn give_deputy(&self, name: Option<&str>, menu: &[&str]) {
        let row = json!({ "model": "model-a", "accounts": ["claude-a"] });
        let models: serde_json::Map<String, Value> =
            menu.iter().map(|m| ((*m).into(), row.clone())).collect();
        let mut deputy = json!({ "host": "host-a", "models": models, "default": menu[0] });
        if let Some(name) = name {
            deputy["name"] = json!(name);
        }
        let hub = self.bus.connect("rules");
        let mut rules = hub.doc_get(RULES).await.unwrap().unwrap().value;
        rules["deputy"] = deputy;
        self.set_rules(rules).await;
    }

    /// The rules get this table of powers, and a day of 20 tasks.
    async fn table(&self, powers: Value) {
        let hub = self.bus.connect("rules");
        let mut rules = hub.doc_get(RULES).await.unwrap().unwrap().value;
        rules["powers"] = powers;
        rules["deputy"]["limits"] = json!({ "task": 20 });
        self.set_rules(rules).await;
    }

    /// The deputy's `evt.roles.question`, as its bridge publishes it.
    async fn deputy_says(&self, name: &str, thread: &str, id: &str, body: Value) {
        let about = About {
            ask: Some(thread.into()),
            ..About::default()
        };
        let draft = Draft::new("evt.roles.question", body).id(id).about(about);
        let draft = draft
            .from_seat(name, "deputy")
            .binding("claude-a", "model-a");
        let bridge = self.bus.connect("bridge.host-a");
        bridge.publish(draft).await.unwrap();
    }

    fn owner(&self) -> Arc<dyn Hub> {
        Arc::new(self.bus.connect("owner"))
    }

    async fn start(&self) -> Running {
        let started = service::start(self.owner(), Arc::new(Live::default())).await;
        started.unwrap()
    }

    /// A seat's `evt.roles.question`, as its bridge publishes it.
    async fn seat_says(&self, seat: Seat, thread: &str, id: &str, body: Value) {
        let about = About {
            repo: Some("demo".into()),
            issue: Some(12),
            ask: Some(thread.into()),
            ..About::default()
        };
        let draft = Draft::new("evt.roles.question", body).id(id).about(about);
        let draft = match seat {
            Seat::Control { name } => draft.from_seat(name, "controller"),
            seat => draft.from_parts(seat, "implementor"),
        };
        let bridge = self.bus.connect("bridge.host-a");
        bridge.publish(draft).await.unwrap();
    }

    /// What the bridge says became of the note `note`, once the unit has read it.
    async fn note_ended(&self, up: &mut Running, id: &str, note: &str, end: Value) {
        let mut body = json!({ "note": note, "kind": "note.answer", "sender": "owner",
            "seat": { "kind": "worker", "role": "impl", "repo": "demo", "issue": 12 },
            "state": "ended" });
        body.as_object_mut()
            .unwrap()
            .extend(end.as_object().unwrap().clone());
        let bridge = self.bus.connect("bridge.host-a");
        let draft = Draft::new("evt.bridge.note", body).id(id);
        bridge.publish(draft).await.unwrap();
        assert_eq!(handled(up, id).await, Handled::Done);
    }

    /// The question [`Q`], once the unit has its thread.
    async fn question(&self, up: &mut Running) {
        self.seat_says(worker(), Q, "ask-1", ask()).await;
        assert_eq!(handled(up, "ask-1").await, Handled::Done);
    }

    async fn request(&self, who: &str, kind: &str, id: &str, body: Value) -> Reply {
        self.ask(who, Draft::new(kind, body).id(id)).await
    }

    async fn ask(&self, who: &str, draft: Draft) -> Reply {
        let hub = self.bus.connect(who);
        let until = hub.clock().now() + Duration::hours(1);
        let answer = hub.request(draft, until).await;
        let Answer::Reply(m) = answer.unwrap() else {
            panic!("no answer")
        };
        Reply::of(&m.body).unwrap().1
    }

    async fn owner_says(&self, who: &str, id: &str, body: Value) -> Reply {
        self.request(who, "req.owner.answer", id, body).await
    }

    /// The owner's input from the console, done: its thread.
    async fn said(&self, id: &str, body: Value) -> String {
        let reply = self.owner_says("console", id, body).await;
        assert_eq!(reply.state, State::Done, "{reply:?}");
        reply.value.unwrap()["id"].as_str().unwrap().to_owned()
    }

    async fn check(&self, id: &str, name: &str) -> (Level, String) {
        let reply = self
            .request("operator", "req.owner.health", id, json!({}))
            .await;
        let checks = reply.value.unwrap()["checks"].clone();
        let checks: Vec<hgl_ai_kit::Check> = serde_json::from_value(checks).unwrap();
        let check = checks.into_iter().find(|c| c.name == name).unwrap();
        (check.level, check.detail)
    }

    async fn thread(&self, id: &str) -> Value {
        let name = format!("doc.owner.thread.{id}");
        self.owner().doc_get(&name).await.unwrap().unwrap().value
    }

    /// The bodies of the messages of `id` in its record.
    async fn texts(&self, id: &str) -> Vec<String> {
        let t = self.thread(id).await;
        let all = t["messages"].as_array().cloned().unwrap_or_default();
        let body = |m: &Value| m["body"].as_str().unwrap().to_owned();
        all.iter().map(body).collect()
    }

    /// The messages under `prefix`, in order: subject, envelope and body.
    fn sent(&self, prefix: &str) -> Vec<(String, Value, Value)> {
        let all = self.bus.stored().into_iter();
        let all = all.filter(|m| m.subject.starts_with(prefix));
        all.map(|m| {
            let v: Value = serde_json::from_slice(&m.bytes).unwrap();
            (m.subject, v["env"].clone(), v["body"].clone())
        })
        .collect()
    }

    /// What the unit says of the owner's words.
    fn events(&self) -> Vec<(String, Value, Value)> {
        let mut all = self.sent("evt.owner.answer");
        all.extend(self.sent("evt.owner.said"));
        all
    }

    /// Wait until `n` notes are on the hub.
    async fn notes(&self, n: usize) -> Vec<(String, Value, Value)> {
        let count = |h: &MemoryHub| {
            let all = h.stored();
            all.iter()
                .filter(|m| m.subject.starts_with("note."))
                .count()
        };
        self.bus.until(|h| count(h) >= n).await;
        self.sent("note.")
    }

    /// What the unit says of decisions: each event's envelope and body.
    fn decided(&self) -> Vec<(Value, Value)> {
        let all = self.sent("evt.owner.decided").into_iter();
        all.map(|(_, env, body)| (env, body)).collect()
    }

    /// A decision, its correction or its strike from the console: the decision's id.
    async fn decides(&self, id: &str, body: Value) -> String {
        let reply = self.owner_says("console", id, body).await;
        assert_eq!(reply.state, State::Done, "{reply:?}");
        reply.value.unwrap()["decision"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// The rules say that a key changed, once the unit has read it.
    async fn rule_changed(&self, up: &mut Running, id: &str, body: Value) {
        let draft = Draft::new("evt.rules.changed", body).id(id);
        self.bus.connect("rules").publish(draft).await.unwrap();
        assert_eq!(handled(up, id).await, Handled::Done);
    }

    /// The owner's words as they were asked, in order.
    fn sent_requests(&self) -> Vec<hgl_ai_kit::Message> {
        let all = self.bus.stored().into_iter();
        let all = all.filter(|m| m.subject.starts_with("req.owner.answer"));
        all.map(|m| m.decode().unwrap()).collect()
    }

    async fn pending(&self) -> Vec<String> {
        store::pending(self.owner().as_ref()).await.unwrap()
    }

    async fn show(&self, args: &[&str]) -> anyhow::Result<hgl_ai_kit::command::Done> {
        let cmd = command::parse(args).unwrap();
        command::read(&self.bus.connect("operator"), &cmd, None).await
    }
}

async fn handled(up: &mut Running, id: &str) -> Handled {
    let status = up.wait(|s| s.handled.iter().any(|(_, i, _)| i == id)).await;
    let last = status.handled.into_iter().rfind(|(_, i, _)| i == id);
    last.unwrap().2
}

fn refusal(reply: &Reply) -> &str {
    assert_eq!(reply.state, State::Refused, "{reply:?}");
    reply.reason.as_deref().unwrap()
}

#[tokio::test]
async fn an_answer_is_recorded_once_and_reaches_its_seat() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let open = fleet.thread(Q).await;
    assert_eq!(
        (&open["state"], &open["seat"]),
        (&json!("open"), &json!(worker().written()))
    );

    assert_eq!(fleet.said("r-1", accept(Q)).await, Q);
    let t = fleet.thread(Q).await;
    assert_eq!(
        (&t["state"], &t["answer"]["option"], &t["answer"]["user"]),
        (
            &json!("answered"),
            &json!("b"),
            &json!("github:owner-login")
        )
    );
    let events = fleet.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, "evt.owner.answer");
    assert_eq!(events[0].2["option"], "b");
    assert_eq!(events[0].1["about"], json!({ "repo": "demo", "issue": 12 }));

    let notes = fleet.notes(1).await;
    let (subject, env, body) = &notes[0];
    assert_eq!(subject, "note.worker.impl.demo.12");
    assert_eq!(env["kind"], "note.answer");
    assert_eq!(
        env["about"],
        json!({ "repo": "demo", "issue": 12, "ask": Q })
    );
    assert_eq!(body["by"], "HPH");
    let text = body["text"].as_str().unwrap();
    assert!(
        text.starts_with(
            "[owner] Answer from HPH: q-0123abcd Drain wording (demo#12): accept b: Change it \
             (note: keep it simple) [HPH, "
        ) && text.contains("Question: Keep the wording?"),
        "{text}"
    );

    // The same request again, and another one that comes too late.
    let again = fleet.owner_says("console", "r-1", accept(Q)).await;
    assert_ne!(again.state, State::Refused);
    let late = fleet.owner_says("slack", "r-2", accept(Q)).await;
    assert!(refusal(&late).contains("is answered"), "{late:?}");
    fleet.check("h-1", "inputs").await;
    assert_eq!(fleet.events().len(), 1);
    assert_eq!(fleet.sent("note.").len(), 1);
    assert_eq!(fleet.texts(Q).await.len(), 1);
    assert!(fleet.pending().await.is_empty());
}

/// The hub goes away before each write of an answer in turn: the unit finishes it at the
/// next message, and each step is done once.
#[tokio::test]
async fn a_lost_hub_leaves_no_answer_half_done() {
    let pending = "doc.owner.pending.r-1";
    let thread = format!("doc.owner.thread.{Q}");
    let cuts = [
        (thread.as_str(), 1, State::Accepted),
        ("evt.owner.answer", 0, State::Accepted),
        // The event's place, on the record.
        (thread.as_str(), 2, State::Accepted),
        (pending, 1, State::Accepted),
        (pending, 0, State::Refused),
    ];
    for (name, after, state) in cuts {
        let fleet = Fleet::new().await;
        // Counted from here: the question's record is the thread's first write.
        fleet.bus.cut(name, after);
        let mut up = fleet.start().await;
        fleet.question(&mut up).await;
        let reply = fleet.owner_says("console", "r-1", accept(Q)).await;
        assert_eq!(reply.state, state, "{name} {after}: {reply:?}");
        if state == State::Refused {
            assert!(refusal(&reply).contains("ask again under the same id"));
            assert!(fleet.events().is_empty());
            continue;
        }
        let (level, detail) = fleet.check("h-1", "inputs").await;
        assert_eq!(level, Level::Ok, "{name} {after}: {detail}");
        fleet.notes(1).await;
        assert_eq!(fleet.thread(Q).await["state"], "answered");
        assert_eq!(fleet.texts(Q).await.len(), 1, "{name} {after}");
        assert_eq!(fleet.events().len(), 1, "{name} {after}");
        assert!(fleet.pending().await.is_empty(), "{name} {after}");
        up.stop().await.unwrap();
        assert_eq!(fleet.sent("note.").len(), 1, "{name} {after}");
    }
}

/// The process ends with an answer between its steps, or its event not yet a note.
#[tokio::test]
async fn a_stopped_unit_goes_on_after_its_start() {
    let thread = format!("doc.owner.thread.{Q}");
    for (name, after) in [
        (thread.as_str(), 1),
        ("evt.owner.answer", 0),
        ("doc.owner.pending.r-1", 1),
    ] {
        let fleet = Fleet::new().await;
        fleet.bus.cut(name, after);
        let mut up = fleet.start().await;
        fleet.question(&mut up).await;
        let reply = fleet.owner_says("console", "r-1", accept(Q)).await;
        assert_eq!(reply.state, State::Accepted, "{name}");
        up.stop().await.unwrap();
        if fleet.events().is_empty() {
            assert_eq!(fleet.pending().await.len(), 1, "{name}");
        }
        let up = fleet.start().await;
        assert!(fleet.pending().await.is_empty(), "{name}");
        fleet.notes(1).await;
        up.stop().await.unwrap();
        assert_eq!(fleet.events().len(), 1, "{name}");
        assert_eq!(fleet.sent("note.").len(), 1, "{name}");
        assert_eq!(fleet.texts(Q).await.len(), 1, "{name}");
    }
}

/// The process ends right before or right after the event is published, and starts again once
/// the hub no longer knows the event's id: one that is on the hub is not published again.
#[tokio::test]
async fn an_event_goes_out_once_also_after_a_day() {
    let conversation = "c-1";
    for (body, kind) in [
        (accept(Q), "evt.owner.answer"),
        (say(conversation, "And now?"), "evt.owner.said"),
    ] {
        for sent in [true, false] {
            let fleet = Fleet::new().await;
            let mut up = fleet.start().await;
            fleet.question(&mut up).await;
            let mut body = body.clone();
            if body["id"] == conversation {
                body["id"] = json!(fleet.said("r-0", start("The wording")).await);
            }
            let thread = body["id"].as_str().unwrap().to_owned();
            // Every event is read. The service is stopped, so nothing goes on with the input
            // before the next start.
            fleet.check("h-1", "inputs").await;
            up.stop().await.unwrap();
            let tries = || {
                let all = fleet.bus.sent_calls();
                all.iter().filter(|(subject, _)| subject == kind).count()
            };
            let before = tries();
            let record = format!("doc.owner.thread.{thread}");
            // The record is written, then the event's place on it.
            match sent {
                true => fleet.bus.cut(&record, 1),
                false => fleet.bus.cut(kind, 0),
            }
            let request = json!({ "env": { "id": "r-1", "kind": "req.owner.answer", "v": 1,
                "time": "20261218T182000Z", "sender": "console" }, "body": body });
            let place = Place::new("REQ", 1);
            let request = Message::decode(request.to_string().as_bytes(), place).unwrap();
            let limits = Live::default().refresh().limits();
            let taken = store::take(fleet.owner().as_ref(), &request, &limits, None).await;
            let stopped = matches!(taken, Ok(store::Outcome::Unfinished(_)));
            assert!(stopped, "{kind} {sent}: {taken:?}");
            assert_eq!(tries(), before + usize::from(sent), "{kind} {sent}");
            assert_eq!(fleet.pending().await.len(), 1, "{kind} {sent}");

            // Others go on meanwhile.
            fleet
                .seat_says(worker(), "q-4567cdef", "ask-2", ask())
                .await;
            fleet.clock.advance(Duration::hours(25));
            let up = fleet.start().await;
            assert!(fleet.pending().await.is_empty(), "{kind} {sent}");
            // The hub in memory knows an id for ever, so the tries are counted.
            assert_eq!(tries(), before + 1, "{kind} {sent}");
            let own = fleet.bus.stored().into_iter().rfind(|m| m.subject == kind);
            let place = own.unwrap().place.seq;
            assert_eq!(fleet.thread(&thread).await["seq"], place, "{kind} {sent}");

            // Asked again after its end, it does not go out again either.
            fleet.owner_says("console", "r-1", body).await;
            assert_eq!(tries(), before + 1, "{kind} {sent}");
            assert!(fleet.pending().await.is_empty(), "{kind} {sent}");
            up.stop().await.unwrap();
        }
    }
}

/// The note cannot be sent at once: the event is tried again until it is.
#[tokio::test]
async fn a_note_that_is_not_sent_is_tried_again() {
    let fleet = Fleet::without_notes().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    fleet.said("r-1", accept(Q)).await;
    up.wait(|s| s.stuck.is_some()).await;
    assert!(fleet.sent("note.").is_empty());
    fleet.bus.grant("owner", "note.>");
    fleet.clock.advance(Duration::seconds(30));
    assert_eq!(fleet.notes(1).await.len(), 1);
}

/// Two instances of the unit read one open question, and each takes an answer: the first
/// write stands and the other answer is refused.
#[tokio::test]
async fn one_of_two_answers_is_taken() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    up.stop().await.unwrap();

    let limits = Live::default().refresh().limits();
    // Neither unit runs: the requests are read from the hub, as each would have them.
    let mut asked = Vec::new();
    for (id, body) in [("r-1", accept(Q)), ("r-2", accept(Q))] {
        let place = fleet.bus.inject(
            "req.owner.answer",
            json!({ "env": { "id": id, "kind": "req.owner.answer", "v": 1,
                "time": "20261218T000000Z", "sender": "console", "until": "20261218T010000Z" },
                "body": body })
            .to_string()
            .into_bytes(),
        );
        let stored = fleet.bus.stored();
        let stored = stored.iter().find(|m| m.place == place).unwrap();
        asked.push(stored.decode().unwrap());
    }
    let (one, two) = (fleet.owner(), fleet.owner());
    let gate = fleet.bus.gate(&format!("put:doc.owner.thread.{Q}"));
    let first = store::take(one.as_ref(), &asked[0], &limits, None);
    let second = async {
        gate.reached().await;
        let taken = store::take(two.as_ref(), &asked[1], &limits, None).await;
        gate.open();
        taken
    };
    let (first, second) = tokio::join!(first, second);
    assert!(matches!(second, Ok(store::Outcome::Taken(_))), "{second:?}");
    assert!(
        matches!(&first, Err(store::Error::Refused(why)) if why.0.contains("is answered")),
        "{first:?}"
    );
    assert_eq!(fleet.events().len(), 1);
    assert_eq!(fleet.texts(Q).await.len(), 1);
    assert!(fleet.pending().await.is_empty());
}

#[tokio::test]
async fn a_conversation() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    let c = fleet.said("r-1", start("The release cadence")).await;
    assert!(c.starts_with("c-"));
    assert_eq!(fleet.thread(&c).await["seat"], "seat-ctl");
    let note = fleet.notes(1).await.remove(0);
    assert_eq!(note.1["kind"], "note.said");
    assert_eq!(note.1["to"], "seat-ctl");
    // No thread in `about.ask`: a wait on it would end by it.
    assert!(note.1["about"].is_null() && note.2["by"].is_null());
    let text = note.2["text"].as_str().unwrap();
    assert!(
        text.starts_with("[owner] Conversation from slack:U0123: c-"),
        "{text}"
    );

    let seat = Seat::Control {
        name: "seat-ctl".into(),
    };
    let reply = json!({ "type": "message", "text": "From the next tag." });
    fleet.seat_says(seat, &c, "m-1", reply).await;
    assert_eq!(handled(&mut up, "m-1").await, Handled::Done);
    fleet.said("r-2", say(&c, "Good.")).await;
    let close = json!({ "id": c, "type": "close", "user": "github:owner-login" });
    fleet.said("r-3", close.clone()).await;
    assert_eq!(
        fleet.texts(&c).await,
        ["Weekly?", "From the next tag.", "Good.", "closed"]
    );
    assert_eq!(fleet.thread(&c).await["state"], "closed");
    let closed = fleet.owner_says("console", "r-4", close).await;
    assert!(refusal(&closed).contains("only an open conversation"));
    // The owner's words after the close still go to the seat, and a close is no word.
    fleet.said("r-5", say(&c, "One more.")).await;
    assert_eq!(fleet.notes(3).await.len(), 3);
    assert_eq!(fleet.sent("evt.owner.said").len(), 3);

    // Another seat, and an issue.
    let mut other = start("A design");
    other["seat"] = json!("seat-arc");
    other["issue"] = json!("demo#7");
    fleet.said("r-6", other.clone()).await;
    let note = fleet.notes(4).await.remove(3);
    assert_eq!(note.1["to"], "seat-arc");
    assert_eq!(note.1["about"], json!({ "repo": "demo", "issue": 7 }));
    other["seat"] = json!("seat-tri");
    let refused = fleet.owner_says("console", "r-7", other).await;
    assert!(refusal(&refused).contains("the architect or a designer"));
}

#[tokio::test]
async fn only_the_operator_relays() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let own = fleet.owner_says("operator", "r-1", accept(Q)).await;
    assert!(refusal(&own).contains("not marked as relayed"));
    let face = fleet.owner_says("console", "r-2", relayed(accept(Q))).await;
    assert!(refusal(&face).contains("only the operator relays"));
    // A seat has no right to ask at all.
    let bridge = fleet.bus.connect("bridge.host-a");
    let until = bridge.clock().now() + Duration::hours(1);
    let forged = Draft::new("req.owner.answer", accept(Q));
    let forged = bridge.request(forged, until).await;
    assert!(matches!(forged, Err(HubError::Denied { .. })), "{forged:?}");
    assert_eq!(fleet.thread(Q).await["state"], "open");

    let reply = fleet
        .owner_says("operator", "r-3", relayed(accept(Q)))
        .await;
    assert_eq!(reply.state, State::Done);
    assert_eq!(fleet.thread(Q).await["answer"]["relayed"], true);
    assert_eq!(fleet.sent("evt.owner.answer")[0].2["relayed"], true);
    let note = fleet.notes(1).await.remove(0);
    let text = note.2["text"].as_str().unwrap();
    assert!(
        text.starts_with("[owner] Answer from HPH, relayed by the operator:"),
        "{text}"
    );
}

fn chosen(mut body: Value, model: &str) -> Value {
    body["model"] = json!(model);
    body
}

/// With the section `deputy` a conversation that names no seat goes to it; a named one goes
/// where it did, and to a designer.
#[tokio::test]
async fn a_conversation_goes_to_the_deputy() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let mut named = start("To the deputy");
    named["seat"] = json!("deputy");
    let none = fleet.owner_says("console", "r-0", named.clone()).await;
    assert!(refusal(&none).contains("conversations address"));
    let before = fleet.said("r-1", start("Before")).await;
    assert_eq!(fleet.thread(&before).await["seat"], "seat-ctl");

    fleet.give_deputy(None, &["quick", "deep"]).await;
    let (_, detail) = fleet.check("h-1", "controller").await;
    assert_eq!(detail, "a conversation goes to deputy");
    for (id, seat, to) in [
        ("r-2", None, "deputy"),
        ("r-3", Some("deputy"), "deputy"),
        ("r-4", Some("seat-ctl"), "seat-ctl"),
        ("r-5", Some("seat-arc"), "seat-arc"),
        ("r-6", Some("seat-des"), "seat-des"),
    ] {
        let mut body = start("Who?");
        if let Some(seat) = seat {
            body["seat"] = json!(seat);
        }
        let c = fleet.said(id, body).await;
        assert_eq!(fleet.thread(&c).await["seat"], to, "{id}");
    }
    named["seat"] = json!("seat-tri");
    let refused = fleet.owner_says("console", "r-7", named).await;
    assert!(refusal(&refused).contains("conversations address"));
    // The one from before stays the controller's.
    fleet.said("r-8", say(&before, "And now?")).await;
    let notes = fleet.notes(7).await;
    let to: Vec<_> = notes.iter().map(|n| n.1["to"].as_str().unwrap()).collect();
    let of = |seat: &str| to.iter().filter(|to| **to == seat).count();
    assert_eq!((of("deputy"), of("seat-ctl")), (2, 3), "{to:?}");

    fleet.give_deputy(Some("peer"), &["quick"]).await;
    let c = fleet.said("r-9", start("Renamed")).await;
    assert_eq!(fleet.thread(&c).await["seat"], "peer");
}

/// The deputy's threads stay its own under a new name, whoever has the old one then.
#[tokio::test]
async fn a_renamed_deputy_keeps_its_threads() {
    let fleet = Fleet::new().await;
    fleet.give_deputy(None, &["quick"]).await;
    let mut up = fleet.start().await;
    let c = fleet.said("r-1", start("Before")).await;
    fleet.notes(1).await;
    fleet.give_deputy(Some("peer"), &["quick"]).await;
    fleet.said("r-2", say(&c, "And now?")).await;
    let notes = fleet.notes(2).await;
    let to: Vec<_> = notes.iter().map(|n| n.1["to"].as_str().unwrap()).collect();
    assert_eq!(to, ["deputy", "peer"]);

    let message = json!({ "type": "message", "text": "Here." });
    fleet.deputy_says("peer", &c, "m-1", message.clone()).await;
    // Its turn from before the change ends after it.
    fleet
        .deputy_says("deputy", &c, "m-2", message.clone())
        .await;
    let other = Seat::Control {
        name: "deputy".into(),
    };
    fleet.seat_says(other, &c, "m-3", message).await;
    assert_eq!(handled(&mut up, "m-1").await, Handled::Done);
    assert_eq!(handled(&mut up, "m-2").await, Handled::Done);
    assert!(matches!(handled(&mut up, "m-3").await, Handled::Refused(_)));
}

/// Many links stay beside the record, which has the first of them.
#[tokio::test]
async fn every_link_is_kept() {
    let fleet = Fleet::new().await;
    fleet.give_deputy(None, &["quick"]).await;
    let mut up = fleet.start().await;
    let c = fleet.said("r-1", start("Which?")).await;
    let links: Vec<_> = (1..=5000)
        .map(|n| json!({ "to": format!("demo#{n}"), "text": "One of the many records" }))
        .collect();
    let body = json!({ "type": "message", "text": "These.", "links": links });
    fleet.deputy_says("deputy", &c, "m-1", body).await;
    assert_eq!(handled(&mut up, "m-1").await, Handled::Done);
    let t = fleet.thread(&c).await;
    let kept = t["messages"][1]["links"].as_array().unwrap();
    assert!(!kept.is_empty() && kept[..] == links[..kept.len()]);
    assert!(json!(kept).to_string().len() <= 16 << 10);
    assert_eq!(
        (&t["cut"], &t["messages"][1]["body"]),
        (&json!(true), &json!("These."))
    );
    let full = async || fleet.show(&["show", &c]).await.unwrap().value;
    assert_eq!(full().await["messages"][1]["links"], json!(links));
    // Also once the record has dropped the message.
    for i in 0..52 {
        fleet.said(&format!("s-{i}"), say(&c, "More.")).await;
    }
    assert_eq!(fleet.thread(&c).await["older"], 4);
    assert_eq!(full().await["messages"][1]["links"], json!(links));
}

/// A note names its thread and message, and to the deputy the model: the message's, or else
/// the thread's.
#[tokio::test]
async fn a_note_has_its_place_and_the_model() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let early = chosen(start("Early"), "deep");
    let early = fleet.owner_says("console", "r-0", early).await;
    assert!(refusal(&early).contains("the rules have no menu"));

    fleet.give_deputy(None, &["quick", "deep"]).await;
    let c = fleet.said("r-1", chosen(start("A model"), "deep")).await;
    fleet
        .said("r-2", chosen(say(&c, "Shortly?"), "quick"))
        .await;
    assert_eq!(fleet.thread(&c).await["model"], "deep");
    fleet.said("r-3", say(&c, "And at length?")).await;
    let plain = fleet.said("r-4", start("No model")).await;
    // Another seat answers with its own model.
    fleet.said("r-5", chosen(say(Q, "Well?"), "deep")).await;
    let before = fleet.thread(&c).await;
    for (id, body) in [
        ("r-6", chosen(say(&c, "Now?"), "best")),
        ("r-7", chosen(start("Now?"), "best")),
    ] {
        let refused = fleet.owner_says("console", id, body).await;
        let why = refusal(&refused);
        assert!(
            ["\"best\"", "quick", "deep"]
                .iter()
                .all(|w| why.contains(w)),
            "{why}"
        );
    }
    assert_eq!(fleet.thread(&c).await, before);
    // The thread's row has gone from the menu, whose default then answers.
    fleet.give_deputy(None, &["quick"]).await;
    fleet.said("r-8", say(&c, "Still there?")).await;

    let notes = fleet.notes(6).await;
    for (thread, message, model) in [
        (c.as_str(), "r-1", json!("deep")),
        (c.as_str(), "r-2", json!("quick")),
        (c.as_str(), "r-3", json!("deep")),
        (plain.as_str(), "r-4", Value::Null),
        (Q, "r-5", Value::Null),
        (c.as_str(), "r-8", Value::Null),
    ] {
        let note = notes.iter().find(|n| n.2["message"] == message).unwrap();
        assert_eq!(note.1["kind"], "note.said");
        assert_eq!(
            (&note.2["thread"], &note.2["model"]),
            (&json!(thread), &model),
            "{message}"
        );
    }
}

/// A choice that stays is the thread's for each later message that names none, until the next
/// one that stays.
#[tokio::test]
async fn a_model_chosen_later_stays() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    fleet.give_deputy(None, &["quick", "deep", "long"]).await;
    let stays = |mut body: Value, stays: bool| {
        body["model_stays"] = json!(stays);
        body
    };
    let c = fleet.said("r-1", chosen(start("A model"), "quick")).await;
    let say = |text: &str| say(&c, text);
    let says = async |id: &str, body: Value| {
        let draft = Draft::new("req.owner.answer", body).v(2).id(id);
        fleet.ask("console", draft).await
    };
    for (id, body, of_thread) in [
        (
            "r-2",
            stays(chosen(say("From now on"), "deep"), true),
            "deep",
        ),
        ("r-3", say("Which?"), "deep"),
        (
            "r-4",
            stays(chosen(say("Only this"), "quick"), false),
            "deep",
        ),
        ("r-5", chosen(say("This too"), "quick"), "deep"),
        ("r-6", say("And now?"), "deep"),
        ("r-7", stays(chosen(say("Another"), "long"), true), "long"),
        ("r-8", say("At last?"), "long"),
    ] {
        let reply = says(id, body).await;
        assert_eq!(reply.state, State::Done, "{id}: {reply:?}");
        assert_eq!(fleet.thread(&c).await["model"], of_thread, "{id}");
    }
    // The same request again sets nothing back.
    let again = stays(chosen(say("From now on"), "deep"), true);
    let again = says("r-2", again).await;
    assert_ne!(again.state, State::Refused);
    let before = fleet.thread(&c).await;
    assert_eq!(before["model"], "long");

    let none = says("r-9", stays(say("No model"), true)).await;
    assert!(refusal(&none).contains("`model_stays`"));
    let unknown = stays(chosen(say("Not there"), "best"), true);
    let unknown = says("r-10", unknown).await;
    assert!(refusal(&unknown).contains("\"best\""));
    assert_eq!(fleet.thread(&c).await, before);

    let notes = fleet.notes(8).await;
    for (message, model) in [
        ("r-1", "quick"),
        ("r-2", "deep"),
        ("r-3", "deep"),
        ("r-4", "quick"),
        ("r-5", "quick"),
        ("r-6", "deep"),
        ("r-7", "long"),
        ("r-8", "long"),
    ] {
        let note = notes.iter().find(|n| n.2["message"] == message).unwrap();
        assert_eq!(note.2["model"], model, "{message}");
    }
}

/// In v1 `model_stays` is a field that nobody knows, whatever is in it.
#[tokio::test]
async fn a_model_does_not_stay_by_v1() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    fleet.give_deputy(None, &["quick", "deep"]).await;
    let c = fleet.said("r-1", chosen(start("A model"), "quick")).await;
    for (id, model, stays) in [
        ("r-2", Some("deep"), json!(true)),
        ("r-3", Some("deep"), json!("thread")),
        ("r-4", None, json!(true)),
    ] {
        let mut body = say(&c, "By v1");
        if let Some(model) = model {
            body["model"] = json!(model);
        }
        body["model_stays"] = stays;
        fleet.said(id, body).await;
        assert_eq!(fleet.thread(&c).await["model"], "quick", "{id}");
    }
    let notes = fleet.notes(4).await;
    for (message, model) in [("r-2", "deep"), ("r-3", "deep"), ("r-4", "quick")] {
        let note = notes.iter().find(|n| n.2["message"] == message).unwrap();
        assert_eq!(note.2["model"], model, "{message}");
    }
}

/// What the deputy says keeps what it rests on, and the model that said it.
#[tokio::test]
async fn the_deputys_messages_keep_their_links() {
    let fleet = Fleet::new().await;
    fleet.give_deputy(None, &["quick"]).await;
    let mut up = fleet.start().await;
    let c = fleet.said("r-1", start("Which?")).await;
    let links = json!([{ "to": "example-repo#3", "text": "The plan" },
        { "to": "doc.state.task.demo.12" }]);
    for (id, mut body) in [
        (
            "m-1",
            json!({ "links": links, "thread_only": true, "model": "forged" }),
        ),
        ("m-2", json!({ "unknown": true })),
        ("m-3", json!({ "asks_back": true })),
    ] {
        body["type"] = json!("message");
        body["text"] = json!("So.");
        fleet.deputy_says("deputy", &c, id, body).await;
        assert_eq!(handled(&mut up, id).await, Handled::Done);
    }
    let t = fleet.thread(&c).await;
    assert_eq!(t["projects"], json!(["example-repo"]));
    let fields = |n: usize| {
        let m = &t["messages"][n];
        ["links", "thread_only", "unknown", "asks_back", "model"].map(|field| m[field].clone())
    };
    let (yes, no, model) = (json!(true), Value::Null, json!("model-a"));
    assert_eq!(
        fields(1),
        [links, yes.clone(), no.clone(), no.clone(), model.clone()]
    );
    assert_eq!(
        fields(2),
        [
            no.clone(),
            no.clone(),
            yes.clone(),
            no.clone(),
            model.clone()
        ]
    );
    assert_eq!(fields(3), [no.clone(), no.clone(), no, yes, model]);
}

/// In the deputy's thread no other seat is heard, also once the rules have no deputy.
#[tokio::test]
async fn the_deputy_alone_answers_in_its_thread() {
    let fleet = Fleet::new().await;
    fleet.give_deputy(None, &["quick"]).await;
    let mut up = fleet.start().await;
    let c = fleet.said("r-1", start("Who answers?")).await;
    let mut named = start("The controller");
    named["seat"] = json!("seat-ctl");
    let other = fleet.said("r-2", named).await;
    // Each has its event's place by now.
    fleet.notes(2).await;
    let before = fleet.thread(&c).await;
    let ctl = || Seat::Control {
        name: "seat-ctl".into(),
    };
    let message = json!({ "type": "message", "text": "I do." });
    fleet.seat_says(ctl(), &c, "m-1", message.clone()).await;
    fleet.seat_says(worker(), &c, "m-2", message.clone()).await;
    fleet.set_rules(json!({ "seat": [] })).await;
    fleet.seat_says(ctl(), &c, "m-3", message.clone()).await;
    for id in ["m-1", "m-2", "m-3"] {
        let Handled::Refused(why) = handled(&mut up, id).await else {
            panic!("{id} is taken")
        };
        assert!(why.contains("deputy alone answers"), "{why}");
    }
    assert_eq!(fleet.thread(&c).await, before);
    fleet
        .deputy_says("deputy", &c, "m-4", message.clone())
        .await;
    assert_eq!(handled(&mut up, "m-4").await, Handled::Done);
    // In another seat's thread every seat is heard, as before.
    fleet.seat_says(worker(), &other, "m-5", message).await;
    assert_eq!(handled(&mut up, "m-5").await, Handled::Done);
}

/// What a seat says of a thread that is not there, or twice, changes nothing.
#[tokio::test]
async fn questions_are_checked() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    let message = json!({ "type": "message", "text": "Hello" });
    fleet.seat_says(worker(), Q, "m-1", message.clone()).await;
    let Handled::Refused(why) = handled(&mut up, "m-1").await else {
        panic!("taken")
    };
    assert!(why.contains("no thread"), "{why}");
    fleet.question(&mut up).await;
    let before = fleet.thread(Q).await;
    let mut other = ask();
    other["title"] = json!("Another question under the id");
    fleet.seat_says(worker(), Q, "ask-2", other.clone()).await;
    assert!(matches!(
        handled(&mut up, "ask-2").await,
        Handled::Refused(_)
    ));
    other["suggested"] = json!("z");
    fleet
        .seat_says(worker(), "q-00000002", "ask-3", other)
        .await;
    assert!(matches!(
        handled(&mut up, "ask-3").await,
        Handled::Refused(_)
    ));
    assert_eq!(fleet.thread(Q).await, before);

    let other = Seat::Control {
        name: "seat-ctl".into(),
    };
    fleet
        .seat_says(other, Q, "w-0", json!({ "type": "withdraw" }))
        .await;
    let Handled::Refused(why) = handled(&mut up, "w-0").await else {
        panic!("another seat's withdrawal is taken")
    };
    assert!(why.contains("impl-demo#12's to withdraw"), "{why}");
    assert_eq!(fleet.thread(Q).await, before);
    fleet
        .seat_says(worker(), Q, "w-1", json!({ "type": "withdraw" }))
        .await;
    assert_eq!(handled(&mut up, "w-1").await, Handled::Done);
    assert_eq!(fleet.thread(Q).await["state"], "withdrawn");
    let late = fleet.owner_says("console", "r-1", accept(Q)).await;
    assert!(refusal(&late).contains("is withdrawn"));
    let none = fleet
        .owner_says("console", "r-2", accept("q-ffffffff"))
        .await;
    assert!(refusal(&none).contains("no thread q-ffffffff"));
    assert!(fleet.pending().await.is_empty() && fleet.sent("note.").is_empty());
}

/// The record is bounded, and `show` has every word: long texts, and the messages that
/// the record no longer holds.
#[tokio::test]
async fn every_word_is_kept() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let long = format!("{}END", "w".repeat(200 << 10));
    fleet.said("r-long", say(Q, &long)).await;
    let texts = fleet.texts(Q).await;
    assert!(texts[0].len() <= 16 << 10 && texts[0].contains("shortened in the record"));
    let note = fleet.notes(1).await.remove(0);
    assert!(note.2["text"].as_str().unwrap().contains(&long));
    let mut expected = vec![long];
    for i in 0..60 {
        let text = format!("message {i}");
        fleet.said(&format!("r-{i}"), say(Q, &text)).await;
        expected.push(text);
    }
    let t = fleet.thread(Q).await;
    assert_eq!(
        (t["messages"].as_array().unwrap().len(), &t["older"]),
        (50, &json!(11))
    );
    let full = fleet.show(&["show", Q]).await.unwrap().value;
    let all = full["messages"].as_array().unwrap();
    let bodies: Vec<_> = all.iter().map(|m| m["body"].as_str().unwrap()).collect();
    assert_eq!(bodies, expected);
    assert!(full["older"].is_null() && full["cut"].is_null());

    // In a control seat's turn the bridge reads the record alone, and that is said.
    let bridge = fleet.bus.connect("bridge.host-a");
    fleet
        .bus
        .reads("bridge", &["doc.owner.thread.>".to_owned()]);
    let relay = PlayedRelay::serve(Arc::new(bridge), "seat-ctl", "controller", &[]).await;
    let relay = relay.unwrap();
    let hub = RelayHub::of(&relay.env(), Arc::new(fleet.clock.clone()));
    let hub = hub.unwrap().unwrap();
    let list = command::parse(&["list"]).unwrap();
    let list = command::read(&hub, &list, None).await.unwrap();
    assert!(list.text.starts_with(Q), "{}", list.text);
    let show = command::parse(&["show", Q]).unwrap();
    let shown = command::read(&hub, &show, None).await.unwrap();
    assert_eq!(shown.value, t);
    assert!(
        shown.text.contains("11 older messages are left out"),
        "{}",
        shown.text
    );

    // A request that the record has dropped is known too.
    let limits = Live::default().refresh().limits();
    let stored = fleet.bus.stored();
    let old = stored.iter().find_map(|m| {
        let m = m.decode().ok()?;
        (m.env.id == "r-3" && m.env.kind == "req.owner.answer").then_some(m)
    });
    let taken = store::take(fleet.owner().as_ref(), &old.unwrap(), &limits, None).await;
    let Ok(store::Outcome::Taken(taken)) = taken else {
        panic!("{taken:?}")
    };
    assert!(taken.repeated);
    assert_eq!(fleet.thread(Q).await["older"], 11);

    // More than a note holds is refused, and nothing is written.
    let huge = "\"".repeat(MAX_MESSAGE_BYTES / 2 - 2000);
    let refused = fleet.owner_says("console", "r-huge", say(Q, &huge)).await;
    assert!(refusal(&refused).contains("too long to deliver"));
    assert_eq!(fleet.thread(Q).await["older"], 11);
}

/// The note clips a long option, and the thread keeps it whole: an answer that would not fit
/// there is refused before anything is written, and a shorter one is taken.
#[tokio::test]
async fn an_answer_fits_where_it_is_kept() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    let mut asked = ask();
    asked["options"][1]["line"] = json!("o".repeat(700 << 10));
    fleet.seat_says(worker(), Q, "ask-1", asked).await;
    assert_eq!(handled(&mut up, "ask-1").await, Handled::Done);
    let mut long = accept(Q);
    long["note"] = json!("n".repeat(400 << 10));
    let refused = fleet.owner_says("console", "r-1", long).await;
    assert!(refusal(&refused).contains("too long to keep"));
    assert!(fleet.pending().await.is_empty() && fleet.events().is_empty());
    assert_eq!(fleet.thread(Q).await["state"], "open");
    fleet.said("r-2", accept(Q)).await;
    fleet.notes(1).await;
}

/// What the hub takes for no repository names no task: the conversation goes on without one,
/// also where it was opened with it before that was checked.
#[tokio::test]
async fn a_bad_repository_strands_no_conversation() {
    let fleet = Fleet::new().await;
    let up = fleet.start().await;
    let mut ids = Vec::new();
    for issue in [".demo#1".to_owned(), format!("{}#1", "r".repeat(101))] {
        let mut body = start("Cadence");
        body["issue"] = json!(issue);
        let id = fleet.said(&format!("r-{}", ids.len()), body).await;
        assert_eq!(fleet.thread(&id).await["issue"], json!(issue));
        ids.push(id);
    }
    fleet.notes(2).await;
    up.stop().await.unwrap();
    let hub = fleet.owner();
    let name = format!("doc.owner.opened.{}", ids[0]);
    let doc = hub.doc_get(&name).await.unwrap().unwrap();
    let mut old = doc.value;
    assert!(old["about"].is_null());
    old["about"] = json!({ "repo": ".demo", "issue": 1 });
    hub.doc_update(&name, old, doc.revision).await.unwrap();
    let _up = fleet.start().await;
    fleet.said("r-9", say(&ids[0], "And now?")).await;
    fleet.notes(3).await;
}

/// The words of a card: what each option leads to, why one is suggested and an example, as
/// the seat gave them; then who took the owner's answer, and what came of it.
#[tokio::test]
async fn a_card_has_its_words_and_what_became_of_the_answer() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    let mut asked = ask();
    asked["options"][0]["consequence"] = json!("Two wordings stay.");
    asked["reason"] = json!("The page has it already.");
    asked["example"] = json!("`2 turns left`");
    fleet.seat_says(worker(), Q, "ask-1", asked.clone()).await;
    assert_eq!(handled(&mut up, "ask-1").await, Handled::Done);
    let t = fleet.thread(Q).await;
    for field in ["options", "reason", "example"] {
        assert_eq!(t[field], asked[field], "{field}");
    }

    fleet.said("r-1", accept(Q)).await;
    let note = fleet.notes(1).await.remove(0).1["id"].clone();
    let note = note.as_str().unwrap();
    let before = fleet.thread(Q).await;
    let turn = "20261218T000000Z-host-a-1";
    // Another unit's note, one that is not known, and a move: none is an end of this one.
    let moved = json!({ "end": "move", "moved_to": { "kind": "control", "name": "seat-ctl" } });
    fleet.note_ended(&mut up, "b-1", note, moved).await;
    let others = json!({ "end": "turn", "turn": turn, "sender": "coordinator" });
    fleet.note_ended(&mut up, "b-2", note, others).await;
    let taken = json!({ "end": "turn", "turn": turn });
    fleet
        .note_ended(&mut up, "b-3", "note-9", taken.clone())
        .await;
    assert_eq!(fleet.thread(Q).await, before);

    fleet.note_ended(&mut up, "b-4", note, taken).await;
    let t = fleet.thread(Q).await;
    for at in [&t["answer"], &t["messages"][0]] {
        assert_eq!(at["taken_by"], worker().written());
        assert!(at["taken_at"].is_string() && at["dropped"].is_null());
    }
    assert_eq!(t["updated_at"], before["updated_at"]);
    // The first end stays.
    let late = json!({ "end": "drop", "reason": "cleared" });
    fleet.note_ended(&mut up, "b-5", note, late).await;
    assert_eq!(fleet.thread(Q).await, t);

    let done = json!({ "type": "message", "text": "The wording is changed.", "outcome": true });
    let early = "q-00000002";
    fleet.seat_says(worker(), early, "ask-2", ask()).await;
    fleet.seat_says(worker(), early, "m-0", done.clone()).await;
    assert_eq!(handled(&mut up, "m-0").await, Handled::Done);
    let said = &fleet.thread(early).await["messages"][0];
    assert!(said["outcome"].is_null() && said["body"] == "The wording is changed.");
    fleet.seat_says(worker(), Q, "m-1", done).await;
    assert_eq!(handled(&mut up, "m-1").await, Handled::Done);
    let t = fleet.thread(Q).await;
    assert_eq!(t["messages"][1]["outcome"], true);
    assert!(t["messages"][0]["outcome"].is_null());
    let text = fleet.show(&["show", Q]).await.unwrap().text;
    for part in [
        "Then: Two wordings stay.",
        "Why: The page has it already.",
        "Example: `2 turns left`",
        "(taken by impl-demo#12, 18 Dec",
        "(outcome):\nThe wording is changed.",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
}

/// The owner's words whose note no seat takes, and words that the record has dropped by
/// the time their note's end comes.
#[tokio::test]
async fn the_end_of_a_note_is_found_where_its_words_are() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let long = "w".repeat(20 << 10);
    fleet.said("r-old", say(Q, &long)).await;
    fleet.said("r-gone", say(Q, "Anyone?")).await;
    let notes = fleet.notes(2).await;
    let id = |n: usize| notes[n].1["id"].as_str().unwrap().to_owned();
    // Marked in the record, which drops the message later; and the other way round.
    let gone = json!({ "end": "drop", "reason": "cleared", "kind": "note.said" });
    fleet.note_ended(&mut up, "b-1", &id(1), gone).await;
    let t = fleet.thread(Q).await;
    assert_eq!(t["messages"][1]["dropped"], "the seat was cleared");
    assert!(t["messages"][1]["taken_by"].is_null());
    for i in 0..52 {
        fleet.said(&format!("r-{i}"), say(Q, "More.")).await;
    }
    assert_eq!(fleet.thread(Q).await["older"], 4);
    let taken = json!({ "end": "turn", "turn": "20261218T000000Z-host-a-1" });
    fleet.note_ended(&mut up, "b-2", &id(0), taken).await;
    let full = fleet.show(&["show", Q]).await.unwrap().value;
    let first = &full["messages"][0];
    assert_eq!(
        (&first["body"], &first["taken_by"]),
        (&json!(long), &json!(worker().written()))
    );
    assert_eq!(full["messages"][1]["dropped"], "the seat was cleared");
}

#[tokio::test]
async fn the_operator_closes_a_thread() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let close = json!({ "way": "close", "item": { "id": Q }, "reason": "asked again" });
    let ask = |id: &'static str| {
        let body = close.clone();
        fleet.request("operator", "req.owner.override", id, body)
    };
    assert_eq!(ask("o-1").await.state, State::Done);
    let t = fleet.thread(Q).await;
    assert_eq!(t["state"], "closed");
    assert!(t["answer"].is_null());
    assert_eq!(t["messages"][0]["sender"], "operator");
    let record = &fleet.sent("evt.owner.override")[0].2;
    assert_eq!(record["before"]["state"], "open");
    assert_eq!(record["after"]["state"], "closed");
    // Again under its id, and once more under another.
    assert_eq!(ask("o-1").await.state, State::Done);
    assert!(refusal(&ask("o-2").await).contains("it is closed"));
    assert_eq!(
        fleet.texts(Q).await,
        ["closed by the operator: asked again"]
    );
    let notes = fleet.sent("note.");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].1["kind"], "note.answer");
    assert_eq!(notes[0].2["closed"], true);
    assert!(notes[0].2["by"].is_null());
    assert!(fleet.events().is_empty());
}

#[tokio::test]
async fn the_commands_read_the_threads() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let c = fleet.said("r-1", start("The release cadence")).await;
    let lines = |text: &str| -> Vec<String> {
        let id = |l: &str| l.split('\t').next().unwrap().to_owned();
        text.lines().map(id).collect()
    };
    let all = fleet.show(&["list"]).await.unwrap();
    assert_eq!(lines(&all.text), [Q, &c]);
    assert!(
        all.text
            .starts_with("q-0123abcd\topen\tquestion\tp2\tdemo#12\tDrain wording\t2026-12-18"),
        "{}",
        all.text
    );
    for (args, id) in [
        (&["list", "--kind", "conversation"][..], c.as_str()),
        (&["list", "--search", "DRAIN"], Q),
    ] {
        assert_eq!(lines(&fleet.show(args).await.unwrap().text), [id]);
    }
    fleet.said("r-2", accept(Q)).await;
    let open = fleet.show(&["list", "--open"]).await.unwrap();
    assert_eq!(lines(&open.text), [c.as_str()]);
    let shown = fleet.show(&["show", Q]).await.unwrap();
    assert!(shown.text.contains("Answer: accept b: Change it"));
    assert!(fleet.show(&["show", "q-ffffffff"]).await.is_err());
}

/// The thread's issue, a link of a message and a change each name a repository. A thread
/// from before gets its projects at the start, once.
#[tokio::test]
async fn a_thread_has_its_projects() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    assert_eq!(fleet.thread(Q).await["projects"], json!(["demo"]));
    up.stop().await.unwrap();

    let owner = fleet.owner();
    let name = format!("doc.owner.thread.{Q}");
    let doc = owner.doc_get(&name).await.unwrap().unwrap();
    let mut old = doc.value;
    old.as_object_mut().unwrap().remove("projects");
    old["messages"] = json!([{ "sender": "seat-ctl", "at": "20261218T000000Z", "body": "See.",
        "links": [{ "to": "example-repo#3" }, { "to": "doc.state.task.demo.12" }] }]);
    old["changes"] = json!([{ "id": "chg-1", "at": "20261218T000000Z", "kind": "end_run",
        "what": "Ended.", "by": "tap", "repo": "another" }]);
    owner
        .doc_update(&name, old.clone(), doc.revision)
        .await
        .unwrap();
    // One with an identifier that is no issue has none, and is not written.
    let mut none = old.clone();
    for field in ["messages", "changes"] {
        none.as_object_mut().unwrap().remove(field);
    }
    (none["id"], none["issue"]) = (json!("q-00000002"), json!("spec/rule-7"));
    let other = "doc.owner.thread.q-00000002";
    let first = owner.doc_create(other, none).await.unwrap();

    let up = fleet.start().await;
    let revision = async |name: &str| owner.doc_get(name).await.unwrap().unwrap().revision;
    let given = revision(&name).await;
    old["projects"] = json!(["another", "demo", "example-repo"]);
    assert_eq!(fleet.thread(Q).await, old);
    up.stop().await.unwrap();
    let _up = fleet.start().await;
    assert_eq!(
        (revision(&name).await, revision(other).await),
        (given, first)
    );
}

#[tokio::test]
async fn a_message_has_where_it_was_said() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let mut claimed = say(Q, "One.");
    claimed["via"] = json!("terminal");
    fleet.said("r-1", claimed).await;
    fleet.owner_says("slack", "r-2", say(Q, "Two.")).await;
    fleet
        .owner_says("operator", "r-3", relayed(say(Q, "Three.")))
        .await;
    fleet
        .seat_says(
            worker(),
            Q,
            "m-1",
            json!({ "type": "message", "text": "Four." }),
        )
        .await;
    assert_eq!(handled(&mut up, "m-1").await, Handled::Done);
    let t = fleet.thread(Q).await;
    let via: Vec<_> = t["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| &m["via"])
        .collect();
    assert_eq!(
        via,
        [
            &json!("page"),
            &json!("slack"),
            &json!("terminal"),
            &Value::Null
        ]
    );
}

/// Each kind of answer is a decision by itself, in the words of the question and the option,
/// and has no event but its own.
#[tokio::test]
async fn an_answer_is_a_decision() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    let answers = [
        (json!({ "choice": "accept" }), "Drain wording: Change it"),
        (
            json!({ "choice": "option", "option": "a" }),
            "Drain wording: Keep it",
        ),
        (json!({ "choice": "reject" }), "Drain wording: rejected"),
        (
            json!({ "choice": "other", "text": "Neither:\nfold them" }),
            "Drain wording: Neither: fold them",
        ),
    ];
    for (n, (answer, line)) in answers.into_iter().enumerate() {
        let (thread, request) = (format!("q-0000000{n}"), format!("r-{n}"));
        fleet
            .seat_says(worker(), &thread, &format!("ask-{n}"), ask())
            .await;
        assert_eq!(handled(&mut up, &format!("ask-{n}")).await, Handled::Done);
        let mut body = answer;
        (body["id"], body["type"]) = (json!(thread), json!("answer"));
        // Also where the operator relays it: the words are the question's.
        let id = fleet.owner_says("operator", &request, relayed(body)).await;
        let id = id.value.unwrap()["decision"].clone();
        let t = fleet.thread(&thread).await;
        assert_eq!(
            t["decisions"],
            json!([{ "id": id, "at": t["answer"]["at"], "line": line, "by": "owner",
                "message": request, "issue": "demo#12" }])
        );
    }
    assert!(fleet.decided().is_empty());
}

#[tokio::test]
async fn a_decision_is_made_corrected_and_struck() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let c = fleet.said("r-1", start("The release cadence")).await;
    let mut body = decide(&c, "Release weekly.");
    (body["message"], body["issue"]) = (json!("r-1"), json!("demo#12"));
    let d = fleet.decides("r-2", body.clone()).await;
    // The same request again changes nothing.
    let again = fleet.owner_says("console", "r-2", body).await;
    assert_ne!(again.state, State::Refused);
    let t = fleet.thread(&c).await;
    let at = &t["messages"][0]["at"];
    assert_eq!(
        t["decisions"],
        json!([{ "id": d, "at": at, "line": "Release weekly.", "by": "owner",
            "message": "r-1", "issue": "demo#12" }])
    );
    let events = fleet.decided();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0["about"], json!({ "repo": "demo", "issue": 12 }));
    assert_eq!(
        events[0].1,
        json!({ "id": d, "thread": c, "what": "decided", "line": "Release weekly.",
            "by": "owner", "issue": "demo#12",
            "message": { "id": "r-1", "text": "Weekly?", "at": at } })
    );
    assert_eq!(
        t["seq"],
        json!(
            fleet
                .owner()
                .fetch(events[0].0["id"].as_str().unwrap())
                .await
                .unwrap()
                .unwrap()
                .place
                .seq
        )
    );

    // Another issue: the event has both. The line and its writer stay.
    fleet
        .decides("r-3", correct(&c, &d, json!({ "issue": "other#3" })))
        .await;
    let event = fleet.decided().remove(1).1;
    assert_eq!(
        (
            &event["what"],
            &event["issue"],
            &event["was_issue"],
            &event["line"]
        ),
        (
            &json!("corrected"),
            &json!("other#3"),
            &json!("demo#12"),
            &json!("Release weekly.")
        )
    );
    // Another line, which the operator writes.
    let line = correct(&c, &d, json!({ "line": "Release on Mondays." }));
    let reply = fleet.owner_says("operator", "r-4", relayed(line)).await;
    assert_eq!(reply.state, State::Done, "{reply:?}");
    let event = fleet.decided().remove(2).1;
    assert_eq!(
        (&event["by"], &event["was_issue"]),
        (&json!("operator"), &Value::Null)
    );
    // The owner confirms it by the same line; once more says nothing new.
    let same = correct(&c, &d, json!({ "line": "Release on Mondays." }));
    fleet.decides("r-5", same.clone()).await;
    assert_eq!(fleet.thread(&c).await["decisions"][0]["by"], "owner");
    let twice = fleet.owner_says("console", "r-6", same).await;
    assert!(refusal(&twice).contains("says that already"));

    // The first request once more, after the corrections: nothing is published again.
    let limits = Live::default().refresh().limits();
    let stored = fleet.bus.stored();
    let first = stored
        .iter()
        .find_map(|m| m.decode().ok().filter(|m| m.env.id == "r-2"));
    let calls = fleet.bus.sent_calls().len();
    let taken = store::take(fleet.owner().as_ref(), &first.unwrap(), &limits, None).await;
    assert!(matches!(taken, Ok(store::Outcome::Taken(t)) if t.repeated));
    assert_eq!(fleet.bus.sent_calls().len(), calls);

    fleet.decides("r-7", strike(&c, &d)).await;
    let event = fleet.decided().remove(4).1;
    assert_eq!(
        (&event["what"], &event["line"]),
        (&json!("struck"), &json!("Release on Mondays."))
    );
    assert!(fleet.thread(&c).await["decisions"][0]["struck_at"].is_string());
    let text = fleet.show(&["show", &c]).await.unwrap().text;
    let shown = format!("  {d}, 18 Dec 00:00, by owner (other#3): Release on Mondays. [struck]\n");
    assert!(text.contains(&shown), "{text}");

    // What names nothing that is there, or no message of the owner, is refused whole.
    fleet
        .seat_says(
            worker(),
            Q,
            "m-1",
            json!({ "type": "message", "text": "Hi" }),
        )
        .await;
    assert_eq!(handled(&mut up, "m-1").await, Handled::Done);
    let mut seats = decide(Q, "x");
    seats["message"] = json!("m-1");
    let mut others = decide(Q, "x");
    others["message"] = json!("r-1");
    let mut unknown = decide(&c, "x");
    unknown["replaces"] = json!({ "thread": Q, "id": "d-9" });
    let before = (fleet.thread(Q).await, fleet.thread(&c).await);
    for (n, (body, why)) in [
        (strike(&c, "d-9"), "no decision d-9 in c-"),
        (strike(&c, &d), "is struck"),
        (correct(&c, &d, json!({ "line": "y" })), "is struck"),
        (strike(Q, &d), "no decision"),
        (decide("q-ffffffff", "x"), "no thread q-ffffffff"),
        (seats, "is not the owner's"),
        (others, "no message r-1"),
        (unknown, "no decision d-9 in q-"),
    ]
    .into_iter()
    .enumerate()
    {
        let reply = fleet.owner_says("console", &format!("bad-{n}"), body).await;
        assert!(refusal(&reply).contains(why), "{why}: {reply:?}");
    }
    assert_eq!((fleet.thread(Q).await, fleet.thread(&c).await), before);
    assert_eq!(fleet.decided().len(), 5);
    assert!(fleet.pending().await.is_empty());
    // A decision starts no turn: the one note is of the conversation's start.
    assert_eq!(fleet.sent("note.").len(), 1);
}

/// A decision of one thread replaces another's, which says so in its own; the thread's issue
/// is the decision's where it states none.
#[tokio::test]
async fn a_decision_replaces_one_of_another_thread() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let older = fleet.decides("r-1", accept(Q)).await;
    let c = fleet.said("r-2", start("The wording again")).await;
    let mut body = decide(&c, "Keep the wording.");
    body["replaces"] = json!({ "thread": Q, "id": older });
    let newer = fleet.decides("r-3", body.clone()).await;
    let event = fleet.decided().remove(0).1;
    assert_eq!(event["replaces"], body["replaces"]);
    assert!(event["issue"].is_null());
    let by = json!({ "thread": c, "id": newer });
    assert_eq!(fleet.thread(Q).await["decisions"][0]["replaced_by"], by);
    // One that is replaced is not replaced again, but by the thread's own newest.
    let twice = fleet.owner_says("console", "r-4", body).await;
    assert!(refusal(&twice).contains(&format!("replaced already, by {c}/{newer}")));
    let mut own = decide(Q, "Neither.");
    own["replaces"] = by;
    fleet.decides("r-5", own).await;
    assert_eq!(fleet.decided()[1].1["issue"], "demo#12");
    let text = fleet.show(&["show", &c]).await.unwrap().text;
    assert!(
        text.contains(&format!("[replaces {Q}/{older}] [replaced by {Q}/d-")),
        "{text}"
    );
}

/// The hub goes away before each write of a correction, or of a decision that replaces
/// another, and the process ends: at its start the unit finishes it, each step once.
#[tokio::test]
async fn a_stopped_unit_finishes_a_decision() {
    let (q, pending) = (format!("doc.owner.thread.{Q}"), "doc.owner.pending.r-3");
    // Counted from the request on.
    let cuts = [
        ("plan", pending, 1),
        ("record", "", 0),
        ("the older one's mark", q.as_str(), 0),
        ("event", "evt.owner.decided", 0),
        ("place", "", 1),
        ("the end", pending, 2),
    ];
    for replaces in [true, false] {
        for (step, name, after) in cuts {
            if !replaces && name == q {
                continue;
            }
            let fleet = Fleet::new().await;
            let mut up = fleet.start().await;
            fleet.question(&mut up).await;
            let older = fleet.decides("r-1", accept(Q)).await;
            let mut first = start("The wording again");
            first["issue"] = json!("demo#12");
            let c = fleet.said("r-2", first).await;
            let body = if replaces {
                let mut body = decide(&c, "Keep it.");
                body["replaces"] = json!({ "thread": Q, "id": older });
                body
            } else {
                let d = fleet.decides("r-0", decide(&c, "Keep it.")).await;
                correct(&c, &d, json!({ "issue": "other#3" }))
            };
            // Every event is read, so nothing but the request writes from here on.
            fleet.check("h-1", "inputs").await;
            let before = fleet.decided().len();
            let own = format!("doc.owner.thread.{c}");
            fleet
                .bus
                .cut(if name.is_empty() { &own } else { name }, after);
            let reply = fleet.owner_says("console", "r-3", body).await;
            assert_eq!(reply.state, State::Accepted, "{step}: {reply:?}");
            up.stop().await.unwrap();
            assert_eq!(fleet.pending().await.len(), 1, "{step}");

            let _up = fleet.start().await;
            assert!(fleet.pending().await.is_empty(), "{step}");
            let events = fleet.decided();
            assert_eq!(events.len(), before + 1, "{step}");
            let event = &events[before].1;
            let t = fleet.thread(&c).await;
            assert_eq!(t["decisions"].as_array().unwrap().len(), 1, "{step}");
            assert_eq!(
                t["messages"].as_array().unwrap().len(),
                3 - usize::from(replaces)
            );
            if replaces {
                let by = json!({ "thread": c, "id": event["id"] });
                let older = &fleet.thread(Q).await["decisions"][0];
                assert_eq!(older["replaced_by"], by, "{step}");
            } else {
                assert_eq!(
                    (&event["issue"], &event["was_issue"]),
                    (&json!("other#3"), &json!("demo#12")),
                    "{step}"
                );
            }
        }
    }
}

/// The process ends right before or right after `evt.owner.decided` is published, and starts
/// again once the hub no longer knows the event's id: one that is on the hub is not published
/// again.
#[tokio::test]
async fn a_decision_event_goes_out_once_also_after_a_day() {
    let kind = "evt.owner.decided";
    for kind_of in ["decide", "correct", "strike"] {
        for cut in ["before publish", "before place", "before clear"] {
            let fleet = Fleet::new().await;
            let up = fleet.start().await;
            let c = fleet.said("r-0", start("The wording")).await;
            let body = match kind_of {
                "decide" => decide(&c, "Release weekly."),
                "correct" => {
                    let d = fleet.decides("r-a", decide(&c, "Release weekly.")).await;
                    correct(&c, &d, json!({ "line": "Release every two weeks." }))
                }
                _ => {
                    let d = fleet.decides("r-a", decide(&c, "Release weekly.")).await;
                    strike(&c, &d)
                }
            };
            // Every event is read. The service is stopped, so nothing goes on with the input
            // before the next start.
            fleet.check("h-1", "inputs").await;
            up.stop().await.unwrap();
            let tries = || {
                let all = fleet.bus.sent_calls();
                all.iter().filter(|(subject, _)| subject == kind).count()
            };
            let before = tries();
            let record = format!("doc.owner.thread.{c}");
            let sent = cut != "before publish";
            // The record, then the event's place on it, then the pending document's end.
            match cut {
                "before publish" => fleet.bus.cut(kind, 0),
                "before place" => fleet.bus.cut(&record, 1),
                _ => fleet.bus.cut("doc.owner.pending.r-1", 2),
            }
            let request = json!({ "env": { "id": "r-1", "kind": "req.owner.answer", "v": 1,
                "time": "20261218T182000Z", "sender": "console" }, "body": body });
            let place = Place::new("REQ", 1);
            let request = Message::decode(request.to_string().as_bytes(), place).unwrap();
            let limits = Live::default().refresh().limits();
            let taken = store::take(fleet.owner().as_ref(), &request, &limits, None).await;
            let stopped = matches!(taken, Ok(store::Outcome::Unfinished(_)));
            assert!(stopped, "{kind_of} {cut}: {taken:?}");
            assert_eq!(tries(), before + usize::from(sent), "{kind_of} {cut}");
            assert_eq!(fleet.pending().await.len(), 1, "{kind_of} {cut}");

            // Others go on meanwhile.
            fleet
                .seat_says(worker(), "q-4567cdef", "ask-2", ask())
                .await;
            fleet.clock.advance(Duration::hours(25));
            let up = fleet.start().await;
            assert!(fleet.pending().await.is_empty(), "{kind_of} {cut}");
            // The hub in memory knows an id for ever, so the tries are counted.
            assert_eq!(tries(), before + 1, "{kind_of} {cut}");
            let own = fleet.bus.stored().into_iter().rfind(|m| m.subject == kind);
            let place = own.unwrap().place.seq;
            assert_eq!(fleet.thread(&c).await["seq"], place, "{kind_of} {cut}");

            // Asked again after its end, it does not go out again either.
            fleet.owner_says("console", "r-1", body).await;
            assert_eq!(tries(), before + 1, "{kind_of} {cut}");
            assert!(fleet.pending().await.is_empty(), "{kind_of} {cut}");
            up.stop().await.unwrap();
        }
    }
}

/// A change of the rules that names a thread is on it, once; one that names none, or a
/// thread that is not here, is on none.
#[tokio::test]
async fn a_change_of_the_rules_stands_on_its_thread() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let one = rule(Q, json!(["fleet.open_prs.demo"]));
    fleet
        .rule_changed(&mut up, "rules-rev-45", one.clone())
        .await;
    let held = rule(Q, json!(["dispatch_hold.7"]));
    fleet.rule_changed(&mut up, "rules-rev-46", held).await;
    let many = rule(Q, json!(["dispatch_hold", "fleet"]));
    fleet.rule_changed(&mut up, "rules-rev-47", many).await;
    let at = "20261218T182000Z";
    let changes = json!([
        { "id": "rules-rev-45", "at": at, "kind": "rule", "what": "demo may have 6",
            "by": "command", "key": "fleet.open_prs.demo", "revision": 45 },
        { "id": "rules-rev-46", "at": at, "kind": "hold", "what": "demo may have 6",
            "by": "command", "key": "dispatch_hold.7", "revision": 45 },
        { "id": "rules-rev-47", "at": at, "kind": "rule",
            "what": "demo may have 6 (dispatch_hold, fleet)", "by": "command", "revision": 45 },
    ]);
    let t = fleet.thread(Q).await;
    assert_eq!(t["changes"], changes);

    let mut none = one.clone();
    none.as_object_mut().unwrap().remove("thread");
    fleet.rule_changed(&mut up, "rules-rev-48", none).await;
    for (id, thread) in [
        ("rules-rev-49", "q-ffffffff"),
        ("rules-rev-50", "the owner"),
    ] {
        fleet
            .rule_changed(&mut up, id, rule(thread, json!(["fleet"])))
            .await;
    }
    // The first one is given again.
    let stored = fleet.bus.stored();
    let again = stored
        .iter()
        .find_map(|m| m.decode().ok().filter(|m| m.env.id == "rules-rev-45"));
    let limits = Live::default().refresh().limits();
    store::rules_changed(fleet.owner().as_ref(), &again.unwrap(), &limits)
        .await
        .unwrap();
    assert_eq!(fleet.thread(Q).await, t);
    let text = fleet.show(&["show", Q]).await.unwrap().text;
    let line = "18 Dec 18:20, by command: demo may have 6 (fleet.open_prs.demo, revision 45)";
    assert!(text.contains(line), "{text}");
}

/// A record at its bound gives its decisions and changes back whole, and one that it has
/// dropped is corrected, struck and replaced as any other.
#[tokio::test]
async fn every_decision_and_change_is_kept() {
    let fleet = Fleet::new().await;
    let tuning = hgl_ai_owner::settings::Tuning {
        decisions_kept: 2,
        changes_kept: 2,
        ..Default::default()
    };
    let started = service::start(fleet.owner(), Arc::new(Live::fixed(tuning))).await;
    let mut up = started.unwrap();
    fleet.question(&mut up).await;
    let mut ids = Vec::new();
    for n in 0..5 {
        fleet.clock.advance(Duration::minutes(1));
        ids.push(
            fleet
                .decides(&format!("r-{n}"), decide(Q, &format!("Line {n}")))
                .await,
        );
        let change = rule(
            Q,
            json!([format!("fleet.k{}", ["a", "b", "c", "d", "e"][n])]),
        );
        fleet
            .rule_changed(&mut up, &format!("rules-rev-{n}"), change)
            .await;
    }
    let kept = |t: &Value, field: &str| -> Vec<String> {
        let rows = t[field].as_array().unwrap().iter();
        rows.map(|r| r["id"].as_str().unwrap().to_owned()).collect()
    };
    let t = fleet.thread(Q).await;
    assert_eq!(kept(&t, "decisions"), ids[3..]);
    assert_eq!(kept(&t, "changes"), ["rules-rev-3", "rules-rev-4"]);
    assert_eq!(t["cut"], true);

    // Each is brought back, changed, and dropped again by the next ones.
    for round in ["Once", "Twice"] {
        let line = json!({ "line": round });
        fleet
            .decides(&format!("c-{round}"), correct(Q, &ids[0], line))
            .await;
    }
    assert_eq!(
        kept(&fleet.thread(Q).await, "decisions"),
        [ids[4].as_str(), &ids[0]]
    );
    fleet.decides("s-1", strike(Q, &ids[1])).await;
    let mut newer = decide(Q, "Line 5");
    newer["replaces"] = json!({ "thread": Q, "id": ids[2] });
    ids.push(fleet.decides("r-5", newer).await);
    assert_eq!(
        kept(&fleet.thread(Q).await, "decisions"),
        [ids[5].as_str(), &ids[2]]
    );
    // A change that the record has dropped is known too.
    let stored = fleet.bus.stored();
    let old = stored
        .iter()
        .find_map(|m| m.decode().ok().filter(|m| m.env.id == "rules-rev-0"));
    let before = fleet.thread(Q).await;
    let limits = tuning.limits();
    store::rules_changed(fleet.owner().as_ref(), &old.unwrap(), &limits)
        .await
        .unwrap();
    assert_eq!(fleet.thread(Q).await, before);

    let full = fleet.show(&["show", Q]).await.unwrap().value;
    assert_eq!(kept(&full, "decisions"), ids);
    let rows = full["decisions"].as_array().unwrap();
    let lines: Vec<_> = rows.iter().map(|d| d["line"].as_str().unwrap()).collect();
    assert_eq!(
        lines,
        ["Twice", "Line 1", "Line 2", "Line 3", "Line 4", "Line 5"]
    );
    assert!(rows[1]["struck_at"].is_string() && rows[2]["replaced_by"]["id"] == ids[5]);
    let changes: Vec<_> = (0..5).map(|n| format!("rules-rev-{n}")).collect();
    assert_eq!(kept(&full, "changes"), changes);
    assert!(full["cut"].is_null());
}

/// The owner's message that a decision rests on is in its event whole where the record has
/// shortened it, and as much of it as an event holds where it is larger.
#[tokio::test]
async fn a_decision_quotes_the_whole_message() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let long = format!("{}END", "w".repeat(200 << 10));
    fleet.said("r-1", say(Q, &long)).await;
    // Two bytes each, encoded: its own note just holds it.
    let huge = "\"".repeat(MAX_MESSAGE_BYTES / 2 - 3000);
    fleet.said("r-2", say(Q, &huge)).await;
    for (id, message) in [("r-3", "r-1"), ("r-4", "r-2")] {
        let mut body = decide(Q, "So be it.");
        body["message"] = json!(message);
        fleet.decides(id, body).await;
    }
    let events = fleet.decided();
    assert_eq!(events[0].1["message"]["text"], long);
    let text = events[1].1["message"]["text"].as_str().unwrap();
    assert!(
        text.len() > huge.len() / 2 && text.contains("shortened"),
        "{}",
        text.len()
    );
}

// ---- The words of the terminal ----

fn record(day: &str, of: &str, body: &str) -> Value {
    json!({ "type": "record", "day": day, "of": of, "body": body, "user": "owner",
        "relayed": true })
}

/// The arguments of `thread record` with these words in a file.
fn words(args: &[&str], text: &str) -> Words {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), text).unwrap();
    let path = file.path().to_str().unwrap();
    let args = [&["thread", "record", "--body-file", path], args].concat();
    match command::parse(&args).unwrap() {
        command::Cmd::Record(words) => words,
        other => panic!("{other:?}"),
    }
}

fn local(at: &str) -> chrono::DateTime<chrono::FixedOffset> {
    chrono::DateTime::parse_from_rfc3339(at).unwrap()
}

const MOST: usize = 1 << 20;

impl Fleet {
    /// The operator's `record`, done: its thread.
    async fn recorded(&self, id: &str, body: Value) -> String {
        let reply = self.owner_says("operator", id, body).await;
        assert_eq!(reply.state, State::Done, "{reply:?}");
        reply.value.unwrap()["id"].as_str().unwrap().to_owned()
    }

    async fn sends(&self, outbox: &Outbox, id: &str) -> anyhow::Result<String> {
        let hub = self.bus.connect("operator");
        let done = outbox.send(&hub, Duration::hours(1), id).await?;
        Ok(done.text)
    }
}

fn waiting(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |d| d.count())
}

/// The first words of a day make its thread, and the others go into it. They start nothing.
#[tokio::test]
async fn the_terminals_words_are_a_record_of_their_day() {
    let fleet = Fleet::new().await;
    let up = fleet.start().await;
    let day = "2026-12-23";
    let mut first = record(day, "owner", "Land it.");
    first["handle"] = json!("HPH");
    let c = fleet.recorded("w-1", first.clone()).await;
    let second = record(day, "operator", "Both builds passed.");
    assert_eq!(fleet.recorded("w-2", second.clone()).await, c);
    let t = fleet.thread(&c).await;
    let at = &t["created_at"];
    assert_eq!(
        t,
        json!({ "id": c, "kind": "conversation", "title": "The terminal, 23 December 2026",
        "state": "open", "seat": "operator", "created_at": at, "updated_at": at, "seq": 0,
        "day": day, "messages": [
            { "id": "w-1", "sender": "owner", "user": "owner", "handle": "HPH", "at": at,
                "body": "Land it.", "relayed": true, "via": "terminal" },
            { "id": "w-2", "sender": "operator", "at": at, "body": "Both builds passed.",
                "via": "terminal" },
        ]})
    );

    // The same ids again, also after a restart, are recorded once.
    fleet.recorded("w-1", first.clone()).await;
    up.stop().await.unwrap();
    let up = fleet.start().await;
    let limits = Live::default().refresh().limits();
    for stored in fleet.sent_requests() {
        store::take(fleet.owner().as_ref(), &stored, &limits, None)
            .await
            .unwrap();
    }
    assert_eq!(fleet.thread(&c).await, t);

    // A decision links the owner's message, and not the operator's.
    let mut decision = relayed(decide(&c, "It lands today."));
    decision["message"] = json!("w-2");
    let refused = fleet.owner_says("operator", "d-1", decision.clone()).await;
    assert!(refusal(&refused).contains("is not the owner's"));
    decision["message"] = json!("w-1");
    fleet.recorded("d-2", decision).await;
    let t = fleet.thread(&c).await;
    assert_eq!(t["decisions"][0]["message"], "w-1");

    fleet.check("h-1", "inputs").await;
    up.stop().await.unwrap();
    assert!(fleet.events().is_empty() && fleet.sent("note.").is_empty());
    assert!(fleet.pending().await.is_empty());
}

/// Nobody would be told of what the owner writes there; the decisions in it are the owner's.
#[tokio::test]
async fn the_owner_writes_into_no_days_thread() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let c = fleet
        .recorded("w-1", record("2026-12-23", "owner", "Land it."))
        .await;
    let d = fleet.decides("d-1", decide(&c, "It lands today.")).await;
    let before = fleet.thread(&c).await;
    let well = say(&c, "Well?");
    for (who, id, body) in [
        ("console", "r-1", well.clone()),
        ("slack", "r-2", well.clone()),
        ("operator", "r-3", relayed(well)),
    ] {
        let refused = fleet.owner_says(who, id, body).await;
        assert!(
            refusal(&refused).contains("start a new conversation"),
            "{who}"
        );
    }
    assert_eq!(fleet.thread(&c).await, before);
    assert!(fleet.sent("note.").is_empty());

    let line = json!({ "line": "It lands tomorrow." });
    fleet.decides("d-2", correct(&c, &d, line)).await;
    fleet.decides("d-3", strike(&c, &d)).await;
    fleet
        .recorded("w-2", record("2026-12-23", "operator", "Not today, then."))
        .await;
}

#[tokio::test]
async fn only_the_operator_records() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let day = "2026-12-23";
    let mut plain = record(day, "owner", "Land it.");
    plain.as_object_mut().unwrap().remove("relayed");
    for (who, id) in [("console", "w-1"), ("slack", "w-2")] {
        let refused = fleet.owner_says(who, id, plain.clone()).await;
        assert!(refusal(&refused).contains("only the operator records"));
        let again = format!("{id}-relayed");
        let refused = fleet
            .owner_says(who, &again, record(day, "owner", "Land it."))
            .await;
        assert!(refusal(&refused).contains("only the operator relays"));
    }
    let refused = fleet.owner_says("operator", "w-3", plain).await;
    assert!(refusal(&refused).contains("not marked as relayed"));
    for (id, body) in [
        ("w-4", record("2026-02-30", "owner", "Land it.")),
        ("w-5", record(day, "operator", " \n")),
    ] {
        let reply = fleet.owner_says("operator", id, body).await;
        assert_eq!(reply.state, State::Refused, "{reply:?}");
    }
    for prefix in ["thread", "opened", "pending"] {
        let prefix = format!("doc.owner.{prefix}.");
        let there = fleet.owner().doc_keys(&prefix).await.unwrap();
        assert!(there.is_empty(), "{there:?}");
    }
}

#[tokio::test]
async fn what_is_left_out_has_its_place() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let day = "2026-12-23";
    let mut c = String::new();
    for (n, text) in ["Use [pasted text, left out] here", "Use this:\n", ""]
        .iter()
        .enumerate()
    {
        let mut body = record(day, "owner", text);
        body["left_out"] = json!(true);
        c = fleet.recorded(&format!("w-{n}"), body).await;
    }
    fleet.recorded("w-3", record(day, "owner", "All.")).await;
    assert_eq!(
        fleet.texts(&c).await,
        [
            "Use [pasted text, left out] here",
            "Use this: [pasted text, left out]",
            "[pasted text, left out]",
            "All."
        ]
    );
    let t = fleet.thread(&c).await;
    let marked = |n: usize| t["messages"][n]["left_out"] == true;
    assert!(marked(0) && marked(1) && marked(2) && !marked(3));
}

/// A key and a token are in no document of the unit, and by the command in no request either.
#[tokio::test]
async fn secrets_are_masked_before_anything_is_written() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let token = format!("ghp_{}", "a1B2".repeat(9));
    let key = "-----BEGIN PRIVATE KEY-----\nc2VjcmV0\n-----END PRIVATE KEY-----";
    let text = format!("Use {token} and\n{key}\nnow, password=hunter2");
    let secret = |s: &str| {
        ["a1B2", "c2VjcmV0", "hunter2"]
            .iter()
            .any(|w| s.contains(w))
    };

    let dir = tempfile::tempdir().unwrap();
    let outbox = Outbox::at(dir.path().join("terminal"));
    let now = local("2026-12-23T12:00:00+04:00");
    let id = outbox
        .keep(words(&["--of", "owner"], &text), now, MOST)
        .unwrap();
    for file in std::fs::read_dir(dir.path().join("terminal")).unwrap() {
        assert!(!secret(
            &std::fs::read_to_string(file.unwrap().path()).unwrap()
        ));
    }
    let shown = fleet.sends(&outbox, &id).await.unwrap();
    let c = &shown[..10];
    let masked = "Use [redacted] and\n[redacted]\nnow, [redacted]";
    assert_eq!(fleet.texts(c).await, [masked]);
    let stored = fleet.bus.stored();
    let mut stored = stored.iter().map(|m| String::from_utf8_lossy(&m.bytes));
    assert!(!stored.any(|m| secret(&m)));

    // One that comes with its secrets.
    fleet
        .recorded("w-2", record("2026-12-23", "operator", &text))
        .await;
    assert_eq!(fleet.texts(c).await, [masked, masked]);
    let writes = fleet.bus.writes();
    assert!(writes.iter().all(|w| !secret(&w.value.to_string())));
}

#[tokio::test]
async fn a_lost_hub_leaves_no_words_half_recorded() {
    let day = "2026-12-23";
    let probe = Fleet::new().await;
    let _up = probe.start().await;
    let c = probe.recorded("w-1", record(day, "owner", "One.")).await;
    let thread = format!("doc.owner.thread.{c}");
    let opened = format!("doc.owner.opened.{c}");
    let pending = "doc.owner.pending.w-1";
    for (name, after) in [(opened.as_str(), 0), (thread.as_str(), 0), (pending, 1)] {
        let fleet = Fleet::new().await;
        fleet.bus.cut(name, after);
        let up = fleet.start().await;
        let reply = fleet
            .owner_says("operator", "w-1", record(day, "owner", "One."))
            .await;
        assert_eq!(reply.state, State::Accepted, "{name}: {reply:?}");
        up.stop().await.unwrap();
        let _up = fleet.start().await;
        assert_eq!(fleet.texts(&c).await, ["One."], "{name}");
        assert!(fleet.pending().await.is_empty(), "{name}");
    }
}

/// The day is the machine's, on either side of its midnight, whatever UTC has.
#[tokio::test]
async fn words_on_either_side_of_midnight_have_two_threads() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let dir = tempfile::tempdir().unwrap();
    let outbox = Outbox::at(dir.path().join("terminal"));
    let said = |args: &[&str], text: &str, at: &str| {
        let args = [&["--of", "owner"], args].concat();
        outbox.keep(words(&args, text), local(at), MOST).unwrap()
    };
    let before = said(&[], "Good night.", "2026-12-23T23:59:59+04:00");
    let night = fleet.sends(&outbox, &before).await.unwrap();
    let after = said(&[], "Still here.", "2026-12-24T00:00:01+04:00");
    let morning = fleet.sends(&outbox, &after).await.unwrap();
    let named = said(
        &["--day", "2026-12-23"],
        "Of yesterday.",
        "2026-12-24T00:00:02+04:00",
    );
    let yesterday = fleet.sends(&outbox, &named).await.unwrap();
    assert!(night.contains(&format!("record owner 2026-12-23 done ({before})")));
    assert_eq!(night[..10], yesterday[..10]);
    let day = async |shown: &str| fleet.thread(&shown[..10]).await["day"].clone();
    assert_eq!(day(&night).await, "2026-12-23");
    assert_eq!(day(&morning).await, "2026-12-24");
    let texts = fleet.texts(&night[..10]).await;
    assert_eq!(texts, ["Good night.", "Of yesterday."]);
}

/// Words that are said while the unit does not answer wait in a file of the caller's own, and
/// the next call sends them first, once, under their own day.
#[tokio::test]
async fn words_wait_until_the_hub_is_back() {
    use std::os::unix::fs::PermissionsExt as _;
    let fleet = Fleet::new().await;
    let home = tempfile::tempdir().unwrap();
    let env = [("HOME".into(), home.path().into())].into();
    let outbox = Outbox::of(&env).unwrap();
    let dir = home.path().join(".local/state/hgl-ai/owner/terminal");
    assert_eq!(outbox.check().level, Level::Ok);
    let keep = |text: &str, at: &str| {
        let words = words(&["--of", "owner"], text);
        outbox.keep(words, local(at), MOST).unwrap()
    };

    let first = keep("One.", "2026-12-23T23:59:00+04:00");
    let hub = fleet.bus.connect("operator");
    let wait = Duration::seconds(30);
    let (sent, ()) = tokio::join!(outbox.send(&hub, wait, &first), async {
        fleet.bus.until(|h| !h.stored().is_empty()).await;
        fleet.clock.advance(Duration::seconds(31));
    });
    let sent = sent.unwrap_err();
    // A caller that has the words too need not send them again.
    let result = sent.downcast_ref::<hgl_ai_kit::command::WithValue>();
    assert_eq!(result.unwrap().value["kept"], true);
    let why = format!("{sent:#}");
    assert!(why.contains("not recorded yet, kept in") && why.contains("no answer to"));
    assert!(!why.contains('\n'), "{why}");
    let (level, detail) = (outbox.check().level, outbox.check().detail);
    assert!(
        level == Level::Warn && detail.contains("not recorded yet: 1,"),
        "{detail}"
    );
    let mode = |p: &std::path::Path| p.metadata().unwrap().permissions().mode() & 0o777;
    let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
    assert_eq!((mode(&dir), mode(&file.path())), (0o700, 0o600));

    // The unit is back, and refuses the request of then as late: it is asked again.
    let _up = fleet.start().await;
    fleet.bus.until(|h| !h.replies().is_empty()).await;
    let second = keep("Two.", "2026-12-24T00:01:00+04:00");
    let shown = fleet.sends(&outbox, &second).await.unwrap();
    assert_eq!(fleet.texts(&shown[..10]).await, ["Two."]);
    assert_eq!(waiting(&dir), 0);
    let threads = fleet.owner().doc_keys("doc.owner.thread.").await.unwrap();
    assert_eq!(threads.len(), 2);
    let whole = fleet.show(&["list"]).await.unwrap().value;
    assert_eq!(whole.to_string().matches("\"One.\"").count(), 1);
}

/// What cannot be sent holds up nothing else, and no other caller leaves words behind.
#[tokio::test]
async fn words_that_do_not_go_are_named() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let dir = tempfile::tempdir().unwrap();
    let outbox = Outbox::at(dir.path().join("terminal"));
    let at = |n: u32| local(&format!("2026-12-23T12:00:{n:02}+04:00"));
    let keep = |n: u32, text: &str| {
        let words = words(&["--of", "operator"], text);
        outbox.keep(words, at(n), MOST)
    };
    // A seat has no right to ask, and its words do not go with the operator's.
    let foreign = keep(1, "Not the terminal's.").unwrap();
    let bridge = fleet.bus.connect("bridge.host-a");
    let denied = outbox.send(&bridge, Duration::hours(1), &foreign).await;
    assert!(denied.unwrap_err().is::<HubError>());
    assert_eq!(waiting(&dir.path().join("terminal")), 0);
    let relay = [("HGL_AI_RELAY".into(), "127.0.0.1:1".into())].into();
    assert!(check_caller(&relay).is_err() && check_caller(&Default::default()).is_ok());

    // A file that is no message stays, and the words after it go.
    let broken = dir.path().join("terminal/20260101T000000000000000Z-x.json");
    std::fs::write(&broken, "{").unwrap();
    let id = keep(2, "Done.").unwrap();
    fleet.sends(&outbox, &id).await.unwrap();
    assert_eq!(waiting(&dir.path().join("terminal")), 1);

    // Words that another call has sent meanwhile are no failure.
    let shown = fleet.sends(&outbox, &id).await.unwrap();
    assert!(shown.contains("another call has sent"), "{shown}");

    // At the bound the new words are refused, and the ones that wait stay.
    let full = outbox.keep(words(&["--of", "owner"], "More."), at(3), 20);
    assert!(format!("{:#}", full.unwrap_err()).contains("waiting_kib"));
    assert_eq!(waiting(&dir.path().join("terminal")), 1);
    let long = "\"".repeat(MAX_MESSAGE_BYTES / 2);
    assert!(keep(4, &long).unwrap_err().to_string().contains("too long"));
}
