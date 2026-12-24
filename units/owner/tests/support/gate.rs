//! The gate: what the deputy proposes, the owner's tap, and what goes out.

use futures::StreamExt as _;
use hgl_ai_kit::Message;

use super::*;

const WRITE: &str = "req.forge.write";

/// The table of the tests. `rule` and the others have no row.
fn powers() -> Value {
    json!({
        "task": { "asked": "at_once", "alone": "tap" },
        "pass": { "asked": "at_once", "alone": "at_once" },
        "decision": { "asked": "at_once", "alone": "never" },
        "priority": { "asked": "tap", "alone": "tap" },
    })
}

fn task(id: &str) -> Value {
    json!({ "id": id, "act": "task", "sentence": "File a task: keep the log.",
        "request": { "kind": WRITE, "body": { "op": "create_issue", "key": "deputy:mine",
            "first_attempt": "2036-01-01T00:00:00Z", "repo": "demo", "title": "Keep the log",
            "body": "It is gone after a restart." } } })
}

fn priority(id: &str, op: &str, label: &str) -> Value {
    json!({ "id": id, "act": "priority", "sentence": "Put demo#12 first.",
        "request": { "kind": WRITE, "body": { "op": op, "key": "k", "repo": "demo",
            "number": 12, "label": label } } })
}

fn pass(id: &str, to: &str, message: &str) -> Value {
    json!({ "id": id, "act": "pass", "sentence": "Ask about the zone.", "to": to,
        "message": message })
}

fn decision(id: &str, message: &str) -> Value {
    json!({ "id": id, "act": "decision", "sentence": "Record the cadence.",
        "line": "Release every two weeks.", "message": message })
}

/// With the note that started the deputy's turn.
pub(super) fn of(mut body: Value, note: &str) -> Value {
    body["note"] = json!(note);
    body
}

fn filed(_: &Message) -> Reply {
    Reply::value(json!({ "op": "create_issue", "key": "k", "number": 40, "created": true }))
}

pub(super) struct Gate {
    pub(super) fleet: Fleet,
    pub(super) up: Running,
    /// A thread of the deputy's, begun by the owner's message `r-1`, and that one's note.
    pub(super) thread: String,
    pub(super) note: String,
}

impl Gate {
    pub(super) async fn new() -> Self {
        Self::with(Live::default()).await
    }

    async fn with(live: Live) -> Self {
        let fleet = Fleet::new().await;
        fleet.give_deputy(None, &["quick"]).await;
        fleet.table(powers()).await;
        let up = service::start(fleet.owner(), Arc::new(live)).await.unwrap();
        let thread = fleet.said("r-1", start("What next?")).await;
        let note = fleet.notes(1).await[0].1["id"].as_str().unwrap().to_owned();
        Self {
            fleet,
            up,
            thread,
            note,
        }
    }

    /// The deputy proposes `body`, and the unit has read it.
    pub(super) async fn proposes(&mut self, body: Value) -> Handled {
        let event = format!("e-{}", self.fleet.bus.stored().len());
        self.comes("bridge.host-a", ("deputy", "deputy"), &event, body)
            .await
    }

    async fn comes(&mut self, bridge: &str, by: (&str, &str), id: &str, body: Value) -> Handled {
        let about = About {
            ask: Some(self.thread.clone()),
            ..About::default()
        };
        let draft = Draft::new("evt.roles.proposed", body).id(id).about(about);
        let hub = self.fleet.bus.connect(bridge);
        hub.publish(draft.from_seat(by.0, by.1)).await.unwrap();
        handled(&mut self.up, id).await
    }

    pub(super) async fn proposal(&self, id: &str) -> Value {
        let t = self.fleet.thread(&self.thread).await;
        named(&t, id).cloned().unwrap_or_default()
    }

    /// The proposal once its state is `state`.
    pub(super) async fn becomes(&self, id: &str, state: &str) -> Value {
        let name = format!("doc.owner.thread.{}", self.thread);
        let is = |h: &MemoryHub| {
            let last = h.writes().into_iter().rfind(|w| w.name == name);
            last.is_some_and(|w| named(&w.value, id).is_some_and(|p| p["state"] == state))
        };
        self.fleet.bus.until(is).await;
        self.proposal(id).await
    }

    pub(super) async fn taps(
        &self,
        who: &str,
        id: &str,
        kind: &str,
        proposal: &str,
        with: Value,
    ) -> Reply {
        let mut body = json!({ "type": kind, "id": self.thread, "proposal": proposal });
        let with = with.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(with);
        let hub = self.fleet.bus.connect(who);
        let draft = Draft::new("req.owner.answer", body).v(2).id(id);
        let until = hub.clock().now() + Duration::hours(1);
        let Answer::Reply(m) = hub.request(draft, until).await.unwrap() else {
            panic!("no answer")
        };
        Reply::of(&m.body).unwrap().1
    }

    /// The owner's tap on the page.
    pub(super) async fn accepts(&self, id: &str, proposal: &str) -> Reply {
        let with = json!({ "session": "ses-1", "user": "github:owner-login" });
        self.taps("console", id, "accept", proposal, with).await
    }

    /// The forge answers each write with `reply` from here on.
    fn forge(&self, reply: impl Fn(&Message) -> Reply + Send + 'static) {
        self.forge_or_not(move |m: &Message| Some(reply(m)));
    }

    /// [`Gate::forge`], which gives no reply where there is none.
    fn forge_or_not(&self, reply: impl Fn(&Message) -> Option<Reply> + Send + 'static) {
        let hub = self.fleet.bus.connect("forge");
        tokio::spawn(async move {
            let mut asked = hub.requests("forge").await.unwrap();
            while let Some(Ok(d)) = asked.next().await {
                let m = d.message.clone().unwrap();
                let replied = reply(&m);
                if let Some(reply) = replied {
                    hub.answer(&m, reply.body(&m.env.id)).await.unwrap();
                }
                d.ack().await.unwrap();
            }
        });
    }

    async fn writes(&self, n: usize) -> Vec<(String, Value, Value)> {
        let count = |h: &MemoryHub| h.stored().iter().filter(|m| m.subject == WRITE).count();
        self.fleet.bus.until(|h| count(h) >= n).await;
        self.fleet.sent(WRITE)
    }
}

/// The acts that are on their way.
pub(super) async fn leftovers(fleet: &Fleet) -> Vec<String> {
    let hub = fleet.owner();
    hub.doc_keys("doc.owner.doing.").await.unwrap()
}

fn named<'a>(t: &'a Value, id: &str) -> Option<&'a Value> {
    t["proposals"].as_array()?.iter().find(|p| p["id"] == id)
}

pub(super) fn why(p: &Value) -> &str {
    assert_eq!(p["state"], "refused", "{p}");
    p["reason"].as_str().unwrap()
}

/// The owner asked, so the table files the task at once, and the thread says what was done.
#[tokio::test]
async fn a_task_that_the_owner_asked_for_is_filed_at_once() {
    let mut gate = Gate::new().await;
    gate.forge(filed);
    let note = gate.note.clone();
    assert_eq!(gate.proposes(of(task("p-1"), &note)).await, Handled::Done);
    let p = gate.becomes("p-1", "done").await;
    assert_eq!((&p["by"], &p["user"]), (&json!("table"), &Value::Null));
    assert_eq!(
        p["shows"],
        json!({ "title": "Keep the log", "text": "It is gone after a restart." })
    );
    // As it was proposed.
    assert_eq!(p["request"], task("p-1")["request"]);

    let writes = gate.writes(1).await;
    let [(_, env, body)] = &writes[..] else {
        panic!("{writes:?}")
    };
    assert_eq!(env["v"], 2);
    // The unit's own key and time, not the model's.
    let key = format!("deputy:{}", env["id"].as_str().unwrap());
    assert_eq!(body["key"], json!(key));
    assert_ne!(body["first_attempt"], "2036-01-01T00:00:00Z");
    let text = body["body"].as_str().unwrap();
    let first = format!("Written by the deputy, from thread {}.\n\n", gate.thread);
    assert_eq!(text, first + "It is gone after a restart.");

    let t = gate.fleet.thread(&gate.thread).await;
    let change = &t["changes"][0];
    assert_eq!(p["change"], change["id"]);
    assert_eq!(
        (&change["kind"], &change["by"], &change["what"]),
        (
            &json!("task"),
            &json!("table"),
            &json!("Filed: Keep the log")
        )
    );
    assert_eq!(
        (&change["repo"], &change["issue"]),
        (&json!("demo"), &json!(40))
    );
    assert_eq!(t["projects"], json!(["demo"]));
    let shown = gate.fleet.show(&["show", &gate.thread]).await.unwrap();
    assert!(shown.text.contains("p-1, ") && shown.text.contains("task done by table"));
}

/// A task links its thread where the settings name the console.
#[tokio::test]
async fn a_task_links_its_thread() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("host.toml");
    let text = "[owner]\nconsole_url = \"https://console.example/\"\n";
    std::fs::write(&path, text).unwrap();
    let mut gate = Gate::with(Live::at(&path)).await;
    let note = gate.note.clone();
    gate.proposes(of(task("p-1"), &note)).await;
    let body = gate.writes(1).await[0].2["body"].clone();
    let link = format!("(<https://console.example/t/{}>)", gate.thread);
    assert!(body.as_str().unwrap().contains(&link), "{body}");
}

/// Whether the owner asked is what the unit's own record says of the note.
#[tokio::test]
async fn the_column_is_never_the_models_word() {
    let mut gate = Gate::new().await;
    let note = gate.note.clone();
    gate.proposes(task("p-1")).await;
    let mut claims = of(task("p-2"), "note-that-no-one-sent");
    claims["asked"] = json!(true);
    gate.proposes(claims).await;
    for id in ["p-1", "p-2"] {
        assert_eq!(gate.proposal(id).await["state"], "waiting", "{id}");
    }
    gate.proposes(decision("p-3", "r-1")).await;
    assert!(why(&gate.proposal("p-3").await).contains("never"));
    let rule = json!({ "id": "p-4", "act": "rule", "sentence": "Eight at once.",
        "request": { "kind": "req.rules.set", "body": { "key": "tasks_in_hand" } } });
    gate.proposes(of(rule, &note)).await;
    assert!(why(&gate.proposal("p-4").await).contains("no row"));
    gate.fleet.check("h-1", "proposals").await;
    assert!(gate.fleet.sent(WRITE).is_empty() && gate.fleet.decided().is_empty());
}

/// Of another host, another role, another seat or an unknown thread nothing is recorded, and
/// a proposal is never changed.
#[tokio::test]
async fn only_the_deputys_bridge_proposes() {
    let mut gate = Gate::new().await;
    let before = gate.fleet.thread(&gate.thread).await;
    for (n, (bridge, by)) in [
        ("bridge.host-b", ("deputy", "deputy")),
        ("bridge.host-a", ("deputy", "controller")),
        ("bridge.host-a", ("seat-ctl", "deputy")),
    ]
    .into_iter()
    .enumerate()
    {
        let taken = gate.comes(bridge, by, &format!("x-{n}"), task("p-1")).await;
        assert!(matches!(taken, Handled::Refused(_)), "{bridge} {by:?}");
    }
    let thread = std::mem::replace(&mut gate.thread, "c-ffffffff".into());
    assert!(matches!(
        gate.proposes(task("p-1")).await,
        Handled::Refused(_)
    ));
    gate.thread = thread;
    assert_eq!(gate.fleet.thread(&gate.thread).await, before);

    gate.proposes(task("p-1")).await;
    let first = gate.proposal("p-1").await;
    let mut other = task("p-1");
    other["sentence"] = json!("Another one.");
    assert!(matches!(gate.proposes(other).await, Handled::Refused(_)));
    assert_eq!(gate.proposal("p-1").await, first);
}

/// Each act has its own row, so a write of another act is none of it.
#[tokio::test]
async fn a_request_is_of_its_act() {
    let mut gate = Gate::new().await;
    let note = gate.note.clone();
    let mut hidden = task("p-1");
    hidden["request"] = priority("", "add_label", "priority")["request"].clone();
    let mut half = task("p-2");
    half["request"]["body"]
        .as_object_mut()
        .unwrap()
        .remove("title");
    for (id, body) in [
        ("p-1", hidden),
        ("p-2", half),
        ("p-3", priority("p-3", "add_label", "ready")),
        ("p-4", priority("p-4", "rename_label", "priority")),
    ] {
        assert_eq!(gate.proposes(of(body, &note)).await, Handled::Done);
        why(&gate.proposal(id).await);
    }
    assert!(gate.fleet.sent(WRITE).is_empty());
}

/// The words of the deputy never go out as the owner's: `message` is the owner's and of this
/// thread, whoever asked.
#[tokio::test]
async fn a_message_is_the_owners_and_of_the_thread() {
    let mut gate = Gate::new().await;
    let both = json!({ "asked": "at_once", "alone": "at_once" });
    let table = json!({ "pass": both, "decision": both });
    gate.fleet.table(table).await;
    let words = json!({ "type": "message", "text": "I say so." });
    let c = gate.thread.clone();
    gate.fleet.deputy_says("deputy", &c, "m-1", words).await;
    assert_eq!(handled(&mut gate.up, "m-1").await, Handled::Done);
    gate.fleet.said("r-2", start("Another thread")).await;
    gate.fleet.notes(2).await;
    let note = gate.note.clone();
    let mut n = 0;
    for message in ["none", "m-1", "r-2"] {
        for asked in [true, false] {
            for act in [pass("", "seat-arc", message), decision("", message)] {
                n += 1;
                let id = format!("p-{n}");
                let mut act = act;
                act["id"] = json!(id);
                let act = if asked { of(act, &note) } else { act };
                assert_eq!(gate.proposes(act).await, Handled::Done);
                let p = gate.proposal(&id).await;
                assert!(why(&p).contains("message"), "{p}");
            }
        }
    }
    let t = gate.fleet.thread(&c).await;
    assert!(t["decisions"].is_null() && gate.fleet.decided().is_empty());
    assert_eq!(gate.fleet.sent("note.").len(), 2);
}

/// The owner's message goes on whole, the deputy's sentence apart from it, and what becomes
/// of the note stands on the proposal alone.
#[tokio::test]
async fn a_question_is_passed_on_in_the_owners_words() {
    let mut gate = Gate::new().await;
    let long = format!("{}END", "w".repeat(20 << 10));
    let c = gate.thread.clone();
    let mut said = say(&c, &long);
    said["handle"] = json!("HPH");
    gate.fleet.said("r-2", said).await;
    gate.fleet.notes(2).await;
    let t = gate.fleet.thread(&c).await;
    assert_eq!(t["cut"], true, "the record has it shortened");

    for (id, to) in [("p-1", "seat-ctl"), ("p-2", "deputy"), ("p-3", "seat-tri")] {
        gate.proposes(pass(id, to, "r-2")).await;
        assert!(why(&gate.proposal(id).await).contains("architect or a designer"));
    }
    gate.proposes(pass("p-4", "seat-arc", "r-2")).await;
    let p = gate.proposal("p-4").await;
    assert_eq!((&p["state"], &p["by"]), (&json!("done"), &json!("table")));
    let notes = gate.fleet.notes(3).await;
    let (_, env, body) = &notes[2];
    assert_eq!(
        (&env["kind"], &env["to"]),
        (&json!("note.said"), &json!("seat-arc"))
    );
    assert_eq!(
        (&body["thread"], &body["message"], &body["by"]),
        (&json!(c), &json!("r-2"), &json!("HPH"))
    );
    let text = body["text"].as_str().unwrap();
    let (words, apart) = text.split_once("\n\n---\n").unwrap();
    assert!(words.ends_with(&long) && !words.contains("Ask about the zone."));
    assert!(apart.contains("deputy, not the owner's: Ask about the zone."));

    let taken = json!({ "end": "turn", "turn": "20261218T000000Z-host-a-1",
        "kind": "note.said", "seat": { "kind": "control", "name": "seat-arc" } });
    let note = env["id"].as_str().unwrap().to_owned();
    let before = gate.fleet.thread(&c).await["messages"].clone();
    gate.fleet
        .note_ended(&mut gate.up, "b-1", &note, taken)
        .await;
    let p = gate.proposal("p-4").await;
    assert_eq!(
        (&p["taken_by"], &p["state"]),
        (&json!("seat-arc"), &json!("done"))
    );
    assert_eq!(gate.fleet.thread(&c).await["messages"], before);

    // One that no seat took reached nobody.
    gate.proposes(pass("p-5", "seat-des", "r-2")).await;
    let notes = gate.fleet.notes(4).await;
    let note = notes[3].1["id"].as_str().unwrap().to_owned();
    let gone = json!({ "end": "drop", "reason": "cleared", "kind": "note.said" });
    gate.fleet
        .note_ended(&mut gate.up, "b-2", &note, gone)
        .await;
    let p = gate.proposal("p-5").await;
    assert!(why(&p).contains("the seat was cleared"));
    assert_eq!(p["dropped"], "the seat was cleared");
    assert!(leftovers(&gate.fleet).await.is_empty());
}

/// A seat answers in the deputy's thread once a question of it was passed to that seat.
#[tokio::test]
async fn a_seat_that_was_asked_may_answer() {
    let mut gate = Gate::new().await;
    let c = gate.thread.clone();
    let words = json!({ "type": "message", "text": "It has none." });
    let seat = |name: &str| Seat::Control { name: name.into() };
    let arc = || seat("seat-arc");
    gate.fleet.seat_says(arc(), &c, "m-1", words.clone()).await;
    assert!(matches!(
        handled(&mut gate.up, "m-1").await,
        Handled::Refused(_)
    ));
    gate.proposes(pass("p-1", "seat-arc", "r-1")).await;
    gate.fleet.seat_says(arc(), &c, "m-2", words.clone()).await;
    assert_eq!(handled(&mut gate.up, "m-2").await, Handled::Done);
    let other = seat("seat-des");
    gate.fleet.seat_says(other, &c, "m-3", words).await;
    assert!(matches!(
        handled(&mut gate.up, "m-3").await,
        Handled::Refused(_)
    ));
    let t = gate.fleet.thread(&c).await;
    let last = t["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["sender"], "seat-arc");
}

/// The thread of a release stays its unit's: nothing of it is passed on, and no seat speaks
/// in it.
#[tokio::test]
async fn no_question_of_a_release_is_passed_on() {
    let mut gate = Gate::new().await;
    let path = "release/evt.release.question.v1.examples/ok/ask.json";
    let ask: Value = serde_json::from_str(&CONTRACTS[path]).unwrap();
    let about = About {
        repo: Some("demo".into()),
        ask: Some(Q.into()),
        ..About::default()
    };
    let draft = Draft::new("evt.release.question", ask["body"].clone());
    let draft = draft.id("ask-1").about(about);
    let release = gate.fleet.bus.connect("release");
    release.publish(draft).await.unwrap();
    assert_eq!(handled(&mut gate.up, "ask-1").await, Handled::Done);
    let no = json!({ "id": Q, "type": "answer", "choice": "option", "option": "not_now" });
    gate.fleet.said("r-no", no).await;

    gate.thread = Q.into();
    gate.proposes(pass("p-1", "seat-arc", "r-no")).await;
    let p = gate.proposal("p-1").await;
    assert!(why(&p).contains("question of a release"), "{p}");
    let words = json!({ "type": "message", "text": "It is ready." });
    let arc = Seat::Control {
        name: "seat-arc".into(),
    };
    gate.fleet.seat_says(arc, Q, "m-1", words).await;
    let Handled::Refused(why) = handled(&mut gate.up, "m-1").await else {
        panic!("a seat speaks in the thread of a release")
    };
    assert!(why.contains("its unit alone speaks"), "{why}");
}

/// The unit is stopped with the note out and no word of it in the record: the seat is heard.
#[tokio::test]
async fn an_answer_is_heard_before_the_pass_is_done() {
    let mut gate = Gate::new().await;
    let c = gate.thread.clone();
    let record = format!("doc.owner.thread.{c}");
    // Twice, for the read that brings it and for the task that goes on with it.
    gate.fleet.bus.cut(&record, 1);
    gate.fleet.bus.cut(&record, 0);
    let about = About {
        ask: Some(c.clone()),
        ..About::default()
    };
    let body = pass("p-1", "seat-arc", "r-1");
    let draft = Draft::new("evt.roles.proposed", body)
        .id("e-1")
        .about(about);
    let bridge = gate.fleet.bus.connect("bridge.host-a");
    let draft = draft.from_seat("deputy", "deputy");
    bridge.publish(draft).await.unwrap();
    gate.fleet.notes(2).await;
    gate.up.stop().await.unwrap();

    gate.up = gate.fleet.start().await;
    let words = json!({ "type": "message", "text": "It has none." });
    let arc = Seat::Control {
        name: "seat-arc".into(),
    };
    gate.fleet.seat_says(arc, &c, "m-1", words).await;
    assert_eq!(handled(&mut gate.up, "m-1").await, Handled::Done);
    gate.becomes("p-1", "done").await;
    assert_eq!(gate.fleet.sent("note.").len(), 2);
}

/// A decision is the deputy's line on the owner's message, in the thread and as an event.
#[tokio::test]
async fn a_decision_is_recorded_as_the_deputys_line() {
    let mut gate = Gate::new().await;
    let note = gate.note.clone();
    let mut first = decision("p-1", "r-1");
    first["issue"] = json!("demo#12");
    gate.proposes(of(first, &note)).await;
    assert_eq!(gate.proposal("p-1").await["state"], "done");
    let t = gate.fleet.thread(&gate.thread).await;
    let made = t["decisions"][0].clone();
    assert_eq!(
        (&made["by"], &made["line"], &made["message"]),
        (
            &json!("deputy"),
            &json!("Release every two weeks."),
            &json!("r-1")
        )
    );
    // It is no message, and least of all the owner's.
    assert_eq!(t["messages"].as_array().unwrap().len(), 1);
    let events = gate.fleet.decided();
    let [(env, event)] = &events[..] else {
        panic!("{events:?}")
    };
    assert_eq!(env["about"], json!({ "repo": "demo", "issue": 12 }));
    assert_eq!(
        (&event["id"], &event["by"], &event["message"]["text"]),
        (&made["id"], &json!("deputy"), &json!("Weekly?"))
    );

    let older = json!({ "thread": gate.thread, "id": made["id"] });
    for (id, state) in [("p-2", "done"), ("p-3", "refused")] {
        let mut next = decision(id, "r-1");
        next["instead_of"] = older.clone();
        gate.proposes(of(next, &note)).await;
        assert_eq!(gate.proposal(id).await["state"], state, "{id}");
    }
    let t = gate.fleet.thread(&gate.thread).await;
    let all = t["decisions"].as_array().unwrap();
    let old = all.iter().find(|d| d["id"] == made["id"]).unwrap();
    assert!(old["replaced_by"].is_object() && all.len() == 2);
}

/// The twentieth task of a day is filed at once and the next one waits. A tap is not counted,
/// and the next day, in UTC, begins anew.
#[tokio::test]
async fn a_day_has_its_limit() {
    let mut gate = Gate::new().await;
    gate.forge(filed);
    let note = gate.note.clone();
    for n in 1..=21 {
        gate.proposes(of(task(&format!("p-{n}")), &note)).await;
    }
    gate.becomes("p-20", "done").await;
    assert_eq!(gate.proposal("p-21").await["state"], "waiting");
    assert_eq!(gate.accepts("t-1", "p-21").await.state, State::Done);
    assert_eq!(gate.becomes("p-21", "done").await["by"], "tap");
    gate.proposes(of(task("p-22"), &note)).await;
    assert_eq!(gate.proposal("p-22").await["state"], "waiting");
    gate.fleet.clock.advance(Duration::days(1));
    gate.proposes(of(task("p-23"), &note)).await;
    assert_eq!(gate.becomes("p-23", "done").await["by"], "table");
}

/// A tap counts from the page with a passkey session or from the operator, and once.
#[tokio::test]
async fn a_tap_proves_the_owner() {
    let mut gate = Gate::new().await;
    gate.forge(filed);
    for id in ["p-1", "p-2", "p-3"] {
        gate.proposes(task(id)).await;
    }
    let none = json!({});
    let slack = json!({ "session": "ses-1" });
    let refused = gate.taps("slack", "t-0", "accept", "p-1", slack).await;
    assert!(refusal(&refused).contains("only the page has a session"));
    let refused = gate
        .taps("slack", "t-1", "accept", "p-1", none.clone())
        .await;
    assert!(refusal(&refused).contains("not from slack"));
    let refused = gate
        .taps("console", "t-2", "accept", "p-1", none.clone())
        .await;
    assert!(refusal(&refused).contains("passkey"));
    let refused = gate.taps("operator", "t-3", "accept", "p-1", none).await;
    assert!(refusal(&refused).contains("relayed"));
    assert!(refusal(&gate.accepts("t-4", "p-9").await).contains("no proposal"));
    // The first version of the request has no tap.
    let body = json!({ "type": "accept", "id": gate.thread, "proposal": "p-1", "session": "s" });
    let v1 = gate.fleet.owner_says("console", "t-5", body).await;
    refusal(&v1);
    assert_eq!(gate.proposal("p-1").await["state"], "waiting");

    assert_eq!(gate.accepts("t-6", "p-1").await.state, State::Done);
    let p = gate.becomes("p-1", "done").await;
    assert_eq!(
        (&p["by"], &p["user"]),
        (&json!("tap"), &json!("github:owner-login"))
    );
    // The same tap again, and another one.
    assert_ne!(gate.accepts("t-6", "p-1").await.state, State::Refused);
    assert!(refusal(&gate.accepts("t-7", "p-1").await).contains("it is done"));

    let relayed = json!({ "relayed": true });
    let done = gate.taps("operator", "t-8", "accept", "p-2", relayed).await;
    assert_eq!(done.state, State::Done);
    gate.becomes("p-2", "done").await;

    let no = json!({ "user": "github:owner-login", "session": "ses-1" });
    let done = gate.taps("console", "t-9", "decline", "p-3", no).await;
    assert_eq!(done.state, State::Done);
    let p = gate.proposal("p-3").await;
    assert_eq!(
        (&p["state"], &p["user"]),
        (&json!("declined"), &json!("github:owner-login"))
    );
    assert!(refusal(&gate.accepts("t-10", "p-3").await).contains("declined"));
    assert_eq!(gate.fleet.sent(WRITE).len(), 2);
}

/// The card of a priority has what the unit read, and a refusal of the forge its reason.
#[tokio::test]
async fn a_priority_waits_for_its_tap() {
    let mut gate = Gate::new().await;
    let task = json!({ "repo": "demo", "issue": 12, "priority": true });
    let state = gate.fleet.bus.connect("state");
    let name = "doc.state.task.demo.12";
    state.doc_create(name, task).await.unwrap();
    gate.forge(|m| match m.body["op"].as_str() {
        Some("remove_label") => Reply::value(json!({ "op": "remove_label", "key": "k" })),
        _ => Reply::refused("the issue is closed"),
    });
    let note = gate.note.clone();
    for (id, op) in [("p-1", "remove_label"), ("p-2", "add_label")] {
        gate.proposes(of(priority(id, op, "priority"), &note)).await;
        let p = gate.proposal(id).await;
        assert_eq!(
            (&p["state"], &p["shows"]),
            (&json!("waiting"), &json!({ "now": true }))
        );
        gate.accepts(&format!("t-{id}"), id).await;
    }
    gate.becomes("p-1", "done").await;
    let p = gate.becomes("p-2", "refused").await;
    assert_eq!((why(&p), &p["by"]), ("the issue is closed", &json!("tap")));
    let changes = gate.fleet.thread(&gate.thread).await["changes"].clone();
    assert_eq!(changes.as_array().unwrap().len(), 1);
    assert_eq!(
        (&changes[0]["kind"], &changes[0]["issue"]),
        (&json!("priority"), &json!(12))
    );
}

/// An act whose row was taken away since is not done by a tap.
#[tokio::test]
async fn a_tap_needs_the_row_too() {
    let mut gate = Gate::new().await;
    gate.proposes(task("p-1")).await;
    gate.fleet.table(json!({})).await;
    gate.accepts("t-1", "p-1").await;
    let p = gate.proposal("p-1").await;
    assert!(why(&p).contains("no row"));
    assert!(gate.fleet.sent(WRITE).is_empty());
}

/// A better proposal ends the older one, and the end of the thread every open one.
#[tokio::test]
async fn an_open_proposal_ends_with_a_better_one_or_its_thread() {
    let mut gate = Gate::new().await;
    gate.proposes(task("p-1")).await;
    let mut better = task("p-2");
    better["replaces"] = json!("p-1");
    gate.proposes(better).await;
    let p = gate.proposal("p-1").await;
    assert!(p["state"] == "replaced" && p["ended_at"].is_string());
    assert!(refusal(&gate.accepts("t-1", "p-1").await).contains("replaced"));

    let close = json!({ "id": gate.thread, "type": "close" });
    gate.fleet.said("r-2", close).await;
    assert_eq!(gate.proposal("p-2").await["state"], "closed");
    assert!(refusal(&gate.accepts("t-2", "p-2").await).contains("closed"));
    // One that comes later, also where the table would let it through.
    let note = gate.note.clone();
    gate.proposes(of(task("p-3"), &note)).await;
    assert_eq!(gate.proposal("p-3").await["state"], "closed");
    assert!(gate.fleet.sent(WRITE).is_empty());
}

/// A stop between any two steps: the same request goes out again as it was written down,
/// whatever the rules say by then, and the thread has one change.
#[tokio::test]
async fn a_stop_leaves_no_act_half_done() {
    for step in [
        "nothing is written down",
        "the record does not say so",
        "no reply",
        "a reply that is not recorded",
        "an end that is not cleared up",
    ] {
        let mut gate = Gate::new().await;
        gate.proposes(task("p-1")).await;
        // Every event is read, so nothing but the tap writes from here on.
        gate.fleet.check("h-1", "inputs").await;
        let c = gate.thread.clone();
        let (record, doing) = (
            format!("doc.owner.thread.{c}"),
            format!("doc.owner.doing.{c}.p-1"),
        );
        let begun = match step {
            "nothing is written down" => {
                gate.fleet.bus.cut(&doing, 0);
                false
            }
            "the record does not say so" => {
                gate.fleet.bus.cut(&record, 0);
                false
            }
            "an end that is not cleared up" => {
                gate.fleet.bus.cut(&doing, 1);
                true
            }
            _ => true,
        };
        let tapped = gate.accepts("t-1", "p-1").await;
        let want = if begun { State::Done } else { State::Accepted };
        assert_eq!(tapped.state, want, "{step}");
        if begun {
            gate.writes(1).await;
        }
        let mut answered = true;
        match step {
            "a reply that is not recorded" => {
                // The unit is held at that write, and stopped there.
                let held = gate.fleet.bus.gate(&format!("put:{record}"));
                gate.forge(filed);
                held.reached().await;
            }
            "an end that is not cleared up" => {
                gate.forge(filed);
                gate.becomes("p-1", "done").await;
            }
            _ => answered = false,
        }
        gate.up.stop().await.unwrap();
        if begun {
            assert_eq!(leftovers(&gate.fleet).await.len(), 1, "{step}");
            gate.fleet.table(json!({})).await;
        }

        // Seen from before the start: the document goes with the end.
        let mut left = gate.fleet.owner().doc_watch(&doing).await.unwrap();
        gate.up = gate.fleet.start().await;
        if !answered {
            gate.forge(filed);
        }
        gate.becomes("p-1", "done").await;
        while !left.next().await.unwrap().unwrap().is_deleted() {}
        let writes = gate.fleet.sent(WRITE);
        if step == "an end that is not cleared up" {
            assert_eq!(writes.len(), 1, "an act that has its end goes out no more");
        }
        let (_, env, body) = &writes[0];
        for (_, other, same) in &writes {
            assert_eq!((&other["id"], same), (&env["id"], body), "{step}");
        }
        let t = gate.fleet.thread(&c).await;
        assert_eq!(t["changes"].as_array().unwrap().len(), 1, "{step}");
        assert!(gate.fleet.pending().await.is_empty(), "{step}");
        gate.up.stop().await.unwrap();
    }
}

/// A refusal that says only that the outcome is not known is no end: the same write goes out
/// again under its key, so the forge makes it once. Each time it is a new request, since the
/// real hub drops an id that it has seen and gives the old reply again.
#[tokio::test]
async fn a_write_whose_outcome_is_not_known_goes_out_again() {
    let unknown = [
        "not confirmed in time: the forge gave no answer to the write. Ask again under the same \
         key: it is not made twice",
        "the hub could not be read or written",
        "the time of the request is over, and nothing was written",
    ];
    let mut gate = Gate::new().await;
    let asked = std::sync::atomic::AtomicUsize::new(0);
    gate.forge(move |m| {
        let n = asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        unknown
            .get(n)
            .map_or_else(|| filed(m), |why| Reply::refused(*why))
    });
    let note = gate.note.clone();
    gate.proposes(of(task("p-1"), &note)).await;
    for (n, why) in unknown.iter().enumerate() {
        let replied = |h: &MemoryHub| {
            let all = h.replies().into_iter();
            all.filter(|(_, m)| m.env.kind == "reply.forge.write")
                .count()
                > n
        };
        gate.fleet.bus.until(replied).await;
        // The unit has read that reply before it answers this.
        let (level, detail) = gate.fleet.check(&format!("h-{n}"), "proposals").await;
        assert!(level == Level::Warn && detail.contains(*why), "{detail}");
        assert_eq!(gate.proposal("p-1").await["state"], "doing", "{why}");
        gate.fleet.clock.advance(Duration::seconds(60));
    }
    gate.becomes("p-1", "done").await;
    let writes = gate.fleet.sent(WRITE);
    assert_eq!(writes.len(), 4);
    let ids: std::collections::BTreeSet<_> =
        writes.iter().map(|w| w.1["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), 4, "{ids:?}");
    assert!(writes.iter().all(|w| w.2 == writes[0].2), "{writes:?}");
    let t = gate.fleet.thread(&gate.thread).await;
    assert_eq!(t["changes"].as_array().unwrap().len(), 1);
}

/// A write that waits for the forge holds up no other, also one that comes after it.
#[tokio::test]
async fn the_acts_go_out_side_by_side() {
    let mut gate = Gate::new().await;
    gate.forge_or_not(|m| (m.body["title"] != "Slow").then(|| filed(m)));
    let note = gate.note.clone();
    let mut slow = task("p-1");
    slow["request"]["body"]["title"] = json!("Slow");
    gate.proposes(of(slow, &note)).await;
    gate.writes(1).await;
    gate.proposes(of(task("p-2"), &note)).await;
    gate.becomes("p-2", "done").await;
    assert_eq!(gate.proposal("p-1").await["state"], "doing");
}

/// A proposal that is refused leaves the owner the card that it was to replace, and one that
/// replaces another needs no room beside it.
#[tokio::test]
async fn a_refused_proposal_replaces_nothing() {
    let tuning = Tuning {
        proposals_kept: 1,
        ..Tuning::default()
    };
    let mut gate = Gate::with(Live::fixed(tuning)).await;
    gate.proposes(task("p-1")).await;
    let instead = |mut body: Value| {
        body["replaces"] = json!("p-1");
        body
    };
    gate.proposes(instead(pass("p-2", "seat-arc", "none")))
        .await;
    let full = gate.fleet.show(&["show", &gate.thread]).await.unwrap();
    let refused = named(&full.value, "p-2").unwrap();
    assert!(why(refused).contains("no message"), "{refused}");
    assert_eq!(gate.proposal("p-1").await["state"], "waiting");

    gate.proposes(instead(task("p-3"))).await;
    assert_eq!(gate.proposal("p-3").await["state"], "waiting");
    let full = gate.fleet.show(&["show", &gate.thread]).await.unwrap();
    let older = named(&full.value, "p-1").unwrap();
    assert_eq!(older["state"], "replaced");
}

/// The record drops the oldest that have ended and shortens long texts, and `show` has all.
#[tokio::test]
async fn every_proposal_is_kept() {
    let tuning = Tuning {
        proposals_kept: 2,
        ..Tuning::default()
    };
    let mut gate = Gate::with(Live::fixed(tuning)).await;
    let long = "t".repeat(40 << 10);
    let mut first = task("p-1");
    first["request"]["body"]["body"] = json!(long);
    first["request"]["body"]["op"] = json!("rename_label");
    gate.proposes(first).await;
    why(&gate.proposal("p-1").await);
    let c = gate.thread.clone();
    let t = gate.fleet.thread(&c).await;
    let kept = t["proposals"][0]["shows"]["text"].as_str().unwrap();
    assert!(kept.len() <= 16 << 10 && t["cut"] == true);

    gate.proposes(pass("p-2", "seat-arc", "r-1")).await;
    for id in ["p-3", "p-4"] {
        gate.proposes(task(id)).await;
    }
    let ids = |t: &Value| -> Vec<String> {
        let all = t["proposals"].as_array().unwrap().iter();
        all.map(|p| p["id"].as_str().unwrap().to_owned()).collect()
    };
    assert_eq!(ids(&gate.fleet.thread(&c).await), ["p-3", "p-4"]);
    // With as many open as the record keeps, one more is refused.
    gate.proposes(task("p-5")).await;
    let full = gate.fleet.show(&["show", &c]).await.unwrap().value;
    assert_eq!(ids(&full), ["p-1", "p-2", "p-5", "p-3", "p-4"]);
    assert!(why(named(&full, "p-5").unwrap()).contains("are open"));
    let whole = named(&full, "p-1").unwrap();
    assert_eq!(whole["request"]["body"]["body"], json!(long));
    // The seat of a pass that the record has dropped is heard still.
    let words = json!({ "type": "message", "text": "It has none." });
    let arc = Seat::Control {
        name: "seat-arc".into(),
    };
    gate.fleet.seat_says(arc, &c, "m-1", words).await;
    assert_eq!(handled(&mut gate.up, "m-1").await, Handled::Done);
}
