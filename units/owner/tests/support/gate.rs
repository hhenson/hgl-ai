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

pub(super) fn task(id: &str) -> Value {
    json!({ "id": id, "act": "task", "sentence": "File a task: keep the log.",
        "request": { "kind": WRITE, "body": { "op": "create_issue", "key": "deputy:mine",
            "first_attempt": "2036-01-01T00:00:00Z", "repo": "demo", "title": "Keep the log",
            "body": "It is gone after a restart." } } })
}

pub(super) fn priority(id: &str, op: &str, label: &str) -> Value {
    json!({ "id": id, "act": "priority", "sentence": "Put demo#12 first.",
        "request": { "kind": WRITE, "body": { "op": op, "key": "k", "repo": "demo",
            "number": 12, "label": label } } })
}

fn pass(id: &str, to: &str, message: &str) -> Value {
    json!({ "id": id, "act": "pass", "sentence": "Ask about the zone.", "to": to,
        "message": message })
}

pub(super) fn decision(id: &str, message: &str) -> Value {
    json!({ "id": id, "act": "decision", "sentence": "Record the cadence.",
        "line": "Release every two weeks.", "message": message })
}

/// With the note that started the deputy's turn.
pub(super) fn of(mut body: Value, note: &str) -> Value {
    body["note"] = json!(note);
    body
}

pub(super) fn filed(_: &Message) -> Reply {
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

    pub(super) async fn with(live: Live) -> Self {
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
    pub(super) fn forge(&self, reply: impl Fn(&Message) -> Reply + Send + 'static) {
        self.forge_or_not(move |m: &Message| Some(reply(m)));
    }

    /// [`Gate::forge`], which gives no reply where there is none.
    pub(super) fn forge_or_not(&self, reply: impl Fn(&Message) -> Option<Reply> + Send + 'static) {
        self.answers("forge", reply);
    }

    /// The unit whose identity is `who` answers each request with `reply`, where it gives one.
    pub(super) fn answers(
        &self,
        who: &str,
        reply: impl Fn(&Message) -> Option<Reply> + Send + 'static,
    ) {
        let hub = self.fleet.bus.connect(who);
        let unit = who.split('.').next().unwrap().to_owned();
        // Another identity is given no request, and the test would wait for good.
        let is = self.fleet.bus.unit_of(who);
        assert_eq!(
            is.as_ref(),
            Some(&unit),
            "{who} is not the identity of a unit"
        );
        tokio::spawn(async move {
            let mut asked = hub.requests(&unit).await.unwrap();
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

    pub(super) async fn writes(&self, n: usize) -> Vec<(String, Value, Value)> {
        self.asked(WRITE, n).await
    }

    /// The requests of `kind`, once there are `n`.
    async fn asked(&self, kind: &str, n: usize) -> Vec<(String, Value, Value)> {
        let count = |h: &MemoryHub| h.stored().iter().filter(|m| m.subject == kind).count();
        self.fleet.bus.until(|h| count(h) >= n).await;
        self.fleet.sent(kind)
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
    let link = format!("(<https://console.example/#thread/{}>)", gate.thread);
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

/// A passed note has its links up to the last byte that the hub takes, and past it goes out
/// without them.
#[tokio::test]
async fn links_never_make_a_passed_note_too_long() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("host.toml");
    std::fs::write(
        &path,
        "[owner]\nforge_url = \"https://forge.example/team\"\n",
    )
    .unwrap();
    let mut gate = Gate::with(Live::at(&path)).await;
    let c = gate.thread.clone();
    let words = |n: usize| format!("{}{}", "demo#12 ".repeat(20), "w".repeat(n));
    let most = MAX_MESSAGE_BYTES - store::ENVELOPE_ROOM;
    let mut fill = 1;
    for (n, linked) in [(2, true), (3, true), (4, false)] {
        let (said, id) = (format!("r-{n}"), format!("p-{n}"));
        gate.fleet.said(&said, say(&c, &words(fill))).await;
        // Of each round the owner's own note comes first, then the one passed on.
        gate.fleet.notes(2 * n - 2).await;
        gate.proposes(pass(&id, "seat-arc", &said)).await;
        let p = gate.proposal(&id).await;
        assert_eq!(p["state"], "done", "{id}: {}", p["reason"]);
        let notes = gate.fleet.notes(2 * n - 1).await;
        let (_, env, body) = &notes[2 * n - 2];
        assert_eq!(env["to"], "seat-arc");
        let text = body["text"].as_str().unwrap();
        assert_eq!(
            text.contains("](https://forge.example/team/"),
            linked,
            "{id}"
        );
        assert!(text.contains(&"w".repeat(fill)));
        let size = body.to_string().len();
        match n {
            // The next one is as long as can be with its links, and the last a byte longer.
            2 => fill += most - size,
            3 => {
                assert_eq!(size, most);
                fill += 1;
            }
            _ => assert!(size < most),
        }
    }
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

/// The process ends right before or right after a decision proposal's `evt.owner.decided` is
/// published, and starts again once the hub no longer knows the event's id: one that is on the
/// hub is not published again.
#[tokio::test]
async fn a_decision_proposal_event_goes_out_once_also_after_a_day() {
    let kind = "evt.owner.decided";
    for by_tap in [false, true] {
        for cut in ["before publish", "before place", "before end"] {
            let mut gate = Gate::new().await;
            let note = gate.note.clone();
            if by_tap {
                let mut p = powers();
                p["decision"] = json!({ "asked": "tap", "alone": "never" });
                gate.fleet.table(p).await;
                gate.proposes(of(decision("p-1", "r-1"), &note)).await;
                assert_eq!(gate.proposal("p-1").await["state"], "waiting");
            }
            // Every event is read. The service is stopped, so nothing goes on before the next
            // start.
            gate.fleet.check("h-1", "inputs").await;
            gate.up.stop().await.unwrap();

            let tries = |bus: &MemoryHub| {
                let all = bus.sent_calls();
                all.iter().filter(|(subject, _)| subject == kind).count()
            };
            let record = format!("doc.owner.thread.{}", gate.thread);
            let ended = format!("doc.owner.ended.{}.p-1", gate.thread);
            let doing = format!("doc.owner.doing.{}.p-1", gate.thread);
            let sent = cut != "before publish";
            // `Step::Begin` writes the record, then `tell` publishes and writes the event's place
            // on it, then `end` writes `ended` before the doing document goes.
            match cut {
                "before publish" => gate.fleet.bus.cut(kind, 0),
                "before place" => gate.fleet.bus.cut(&record, 1),
                _ => gate.fleet.bus.cut(&ended, 0),
            }
            let limits = Live::default().refresh().limits();
            let hub = gate.fleet.owner();
            if by_tap {
                let body = json!({ "type": "accept", "id": gate.thread, "proposal": "p-1",
                    "session": "ses-1", "user": "github:owner-login" });
                let request = json!({ "env": { "id": "t-1", "kind": "req.owner.answer", "v": 2,
                    "time": "20261218T182000Z", "sender": "console" }, "body": body });
                let place = Place::new("REQ", 1);
                let request = Message::decode(request.to_string().as_bytes(), place).unwrap();
                let taken = store::take(hub.as_ref(), &request, &limits, None).await;
                let stopped = matches!(taken, Ok(store::Outcome::Unfinished(_)));
                assert!(stopped, "tap {cut}: {taken:?}");
            } else {
                let msg = json!({
                    "env": {
                        "id": "e-p1",
                        "kind": "evt.roles.proposed",
                        "v": 1,
                        "time": "20261218T182000Z",
                        "sender": "bridge.host-a",
                        "seat": "deputy",
                        "role": "deputy",
                        "about": { "ask": gate.thread },
                    },
                    "body": of(decision("p-1", "r-1"), &note),
                });
                let place = Place::new("EVT", 99);
                let msg = Message::decode(msg.to_string().as_bytes(), place).unwrap();
                let done = hgl_ai_owner::gate::proposed(hub.as_ref(), &msg, &limits, None, None);
                let res = done.await;
                let stopped = matches!(res, Err(store::Error::Hub(_)));
                assert!(stopped, "at_once {cut}: {res:?}");
            }
            assert_eq!(tries(&gate.fleet.bus), usize::from(sent), "{by_tap} {cut}");
            assert_eq!(leftovers(&gate.fleet).await.len(), 1, "{by_tap} {cut}");

            // Others go on meanwhile.
            let fleet = &gate.fleet;
            fleet
                .seat_says(worker(), "q-4567cdef", "ask-2", ask())
                .await;
            gate.fleet.clock.advance(Duration::hours(25));
            let mut left = gate.fleet.owner().doc_watch(&doing).await.unwrap();
            gate.up = gate.fleet.start().await;
            gate.becomes("p-1", "done").await;
            while !left.next().await.unwrap().unwrap().is_deleted() {}
            // The hub in memory knows an id for ever, so the tries are counted.
            assert_eq!(tries(&gate.fleet.bus), 1, "{by_tap} {cut}");
            assert!(gate.fleet.pending().await.is_empty(), "{by_tap} {cut}");
            let stored = gate.fleet.bus.stored();
            let own = stored.into_iter().rfind(|m| m.subject == kind);
            let place = own.unwrap().place.seq;
            let t = gate.fleet.thread(&gate.thread).await;
            assert_eq!(t["seq"], place, "{by_tap} {cut}");

            // Asked again after its end, it does not go out again either.
            if by_tap {
                let reply = gate.accepts("t-1", "p-1").await;
                assert_eq!(reply.state, State::Done, "{reply:?}");
            } else {
                let body = of(decision("p-1", "r-1"), &note);
                let by = ("deputy", "deputy");
                let got = gate.comes("bridge.host-a", by, "e-p1", body).await;
                assert_eq!(got, Handled::Done);
            }
            assert_eq!(tries(&gate.fleet.bus), 1, "{by_tap} {cut}");
            assert!(gate.fleet.pending().await.is_empty(), "{by_tap} {cut}");
            gate.up.stop().await.unwrap();
        }
    }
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

/// The health check finishes a tap that a lost hub left between its steps: its act goes out
/// with no other message or request after it.
#[tokio::test]
async fn an_act_goes_out_after_a_health_check() {
    let mut gate = Gate::new().await;
    gate.forge(filed);
    gate.proposes(task("p-1")).await;
    gate.fleet.check("h-1", "inputs").await;
    let doing = format!("doc.owner.doing.{}.p-1", gate.thread);
    gate.fleet.bus.cut(&doing, 0);
    assert_eq!(gate.accepts("t-1", "p-1").await.state, State::Accepted);
    assert!(gate.fleet.sent(WRITE).is_empty());
    let (level, detail) = gate.fleet.check("h-2", "inputs").await;
    assert_eq!(level, Level::Ok, "{detail}");
    gate.becomes("p-1", "done").await;
    assert_eq!(gate.fleet.sent(WRITE).len(), 1);
}

/// Proposals from before the thread was known to be v2's: none is accepted, a tap that was
/// taken is still known, and one can be declined.
#[tokio::test]
async fn no_proposal_of_v2s_thread_is_accepted() {
    let mut gate = Gate::new().await;
    gate.forge(filed);
    for id in ["p-1", "p-2"] {
        gate.proposes(task(id)).await;
    }
    assert_eq!(gate.accepts("t-1", "p-1").await.state, State::Done);
    gate.becomes("p-1", "done").await;
    gate.fleet.check("h-1", "inputs").await;
    // An open import whose record has dropped the mark.
    let hub = gate.fleet.owner();
    for (doc, field, value) in [
        ("opened", "import", json!("import-1")),
        ("thread", "older", json!(1)),
    ] {
        let name = format!("doc.owner.{doc}.{}", gate.thread);
        let there = hub.doc_get(&name).await.unwrap().unwrap();
        let mut new = there.value;
        new[field] = value;
        hub.doc_update(&name, new, there.revision).await.unwrap();
    }
    assert!(refusal(&gate.accepts("t-2", "p-2").await).contains("v2's until v2 is retired"));
    let Handled::Refused(why) = gate.proposes(task("p-3")).await else {
        panic!("proposed")
    };
    assert!(why.contains("v2's until v2 is retired"), "{why}");
    assert_ne!(gate.accepts("t-1", "p-1").await.state, State::Refused);
    let no = json!({ "session": "ses-1" });
    let done = gate.taps("console", "t-3", "decline", "p-2", no).await;
    assert_eq!(done.state, State::Done);
    assert_eq!(gate.fleet.sent(WRITE).len(), 1);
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

// ---- The acts of other units ----

const LAND: &str = "req.lander.land";
const ROLL: &str = "req.deploy.roll";
const BUILD: &str = "req.builder.again";
const TEST: &str = "req.tester.again";
const RUN: &str = "req.bridge.run";
const TURN: &str = "20261223T150000Z-host-a-impl-demo-12-1-1";

pub(super) fn commit(c: char) -> String {
    c.to_string().repeat(40)
}

pub(super) fn land(id: &str, head: &str) -> Value {
    // The builds are evidence, which a tap is not.
    json!({ "id": id, "act": "land", "sentence": "Land demo#16.",
        "request": { "kind": LAND, "body": { "thread": "c-ffffffff", "builds": ["7f3a01"] },
            "about": { "repo": "demo", "pr": 16, "head": head } } })
}

pub(super) fn deploy(id: &str, version: &str) -> Value {
    json!({ "id": id, "act": "deploy", "sentence": "Roll the bridge.",
        "request": { "kind": ROLL, "body": { "unit": "bridge", "version": version } } })
}

fn again(id: &str) -> Value {
    json!({ "id": id, "act": "again", "sentence": "Build it again.",
        "request": { "kind": BUILD, "body": { "id": "20261223-150102-7f3a01" } } })
}

fn test_again(id: &str) -> Value {
    json!({ "id": id, "act": "again", "sentence": "Test it again.",
        "request": { "kind": TEST, "body": { "id": "20261223-151500-7f3a04" } } })
}

fn end_run(id: &str, action: &str) -> Value {
    json!({ "id": id, "act": "end_run", "sentence": "End the run on demo#12.",
        "request": { "kind": RUN, "body": { "turn": TURN, "warning": "soft-limit-1",
            "decision": { "action": action, "after_secs": 60 }, "reason": "It is stuck." } } })
}

/// The lander's reply to an ask that is queued under the id `request`.
pub(super) fn queued(request: &str) -> Reply {
    let mut reply = Reply::accepted();
    reply.value = Some(json!({ "request": request }));
    reply
}

impl Gate {
    /// With the rows of these acts, which wait for a tap unless the owner asked and `asked`
    /// says otherwise.
    pub(super) async fn acts(asked: &str) -> Self {
        let gate = Self::new().await;
        let row = json!({ "asked": asked, "alone": "tap" });
        let table = json!({ "land": row, "deploy": row, "again": row, "end_run": row });
        gate.fleet.table(table).await;
        gate
    }

    async fn writes_doc(&self, who: &str, name: &str, value: Value) {
        let hub = self.fleet.bus.connect(who);
        match hub.doc_get(name).await.unwrap() {
            Some(there) => hub.doc_update(name, value, there.revision).await.unwrap(),
            None => hub.doc_create(name, value).await.unwrap(),
        };
    }

    /// demo#16 of the task demo#12 has this head.
    pub(super) async fn head(&self, head: &str) {
        let pull = json!({ "repo": "demo", "number": 16, "head": head,
            "task": { "repo": "demo", "issue": 12 } });
        self.writes_doc("state", "doc.state.pr.demo.16", pull).await;
        let task = json!({ "issue_text": { "title": "The new release day" } });
        let name = "doc.state.thread.demo.12";
        self.writes_doc("state", name, task).await;
    }

    pub(super) async fn runs(&self, host: &str, version: &str) {
        let units = json!({ "units": { "bridge": { "installed": version } } });
        let name = format!("doc.deploy.host.{host}");
        self.writes_doc("deploy", &name, units).await;
    }

    pub(super) async fn tells(&mut self, who: &str, kind: &str, head: Option<&str>, body: Value) {
        let id = format!("e-{}", self.fleet.bus.stored().len());
        publishes(&self.fleet, who, (kind, &id), head, body).await;
        assert_eq!(handled(&mut self.up, &id).await, Handled::Done);
    }

    /// Wait until the unit has written down that the request of `id` was accepted.
    pub(super) async fn taken(&self, id: &str) {
        let name = format!("doc.owner.doing.{}.{id}", self.thread);
        let is = |h: &MemoryHub| {
            let mut all = h.writes().into_iter();
            all.any(|w| w.name == name && w.value["out"]["ask"]["taken"].is_string())
        };
        self.fleet.bus.until(is).await;
    }

    /// Wait until the card of `id`, which is on its way, says why it has no end.
    async fn says(&self, id: &str) -> String {
        let name = format!("doc.owner.thread.{}", self.thread);
        let is = |h: &MemoryHub| {
            let last = h.writes().into_iter().rfind(|w| w.name == name);
            last.is_some_and(|w| named(&w.value, id).is_some_and(|p| p["reason"].is_string()))
        };
        self.fleet.bus.until(is).await;
        let p = self.proposal(id).await;
        assert_eq!(p["state"], "doing", "{p}");
        p["reason"].as_str().unwrap().to_owned()
    }

    /// The owner's request `id` once more, as after a stop before its reply.
    pub(super) async fn again(&self, id: &str) -> store::Result<store::Outcome> {
        let all = self.fleet.sent_requests();
        let msg = all.iter().find(|m| m.env.id == id).unwrap();
        let limits = Live::default().refresh().limits();
        store::take(self.fleet.owner().as_ref(), msg, &limits, None).await
    }

    pub(super) async fn presses(&self, who: &str, id: &str, act: Value, with: Value) -> Reply {
        let mut body = json!({ "type": "act", "act": act["act"], "request": act["request"] });
        let with = with.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(with);
        let draft = Draft::new("req.owner.answer", body).v(2).id(id);
        self.fleet.ask(who, draft).await
    }
}

/// The event `id` of `kind`; one of the lander is about demo#16 with the head `head`.
async fn publishes(
    fleet: &Fleet,
    who: &str,
    (kind, id): (&str, &str),
    head: Option<&str>,
    body: Value,
) {
    let mut draft = Draft::new(kind, body).id(id);
    if let Some(head) = head {
        draft = draft.about(About {
            repo: Some("demo".into()),
            pr: Some(16),
            head: Some(head.into()),
            ..About::default()
        });
    }
    fleet.bus.connect(who).publish(draft).await.unwrap();
}

fn landed() -> Value {
    json!({ "merge": { "merge_commit": commit('d'), "resulting_main": commit('d'),
        "previous_main": commit('e') }, "units": [] })
}

fn not_landed(request: &str, line: &str, retry: bool) -> Value {
    json!({ "failure": "checks_failed", "kind": "BLOCKED", "line": line, "retry": retry,
        "request": request })
}

pub(super) fn rolled(host: &str, version: &str) -> Value {
    json!({ "host": host, "unit": "bridge", "version": version,
        "build": "20261218-021501-7f3a01" })
}

/// By the tap and by the table: the ask has the head of the card and the owner's word alone,
/// and it is done when the lander says that it landed.
#[tokio::test]
async fn a_landing_goes_through_the_landers_gate() {
    for asked in ["tap", "at_once"] {
        let mut gate = Gate::acts(asked).await;
        let head = commit('a');
        gate.head(&head).await;
        gate.answers("lander", |m| Some(queued(&m.env.id)));
        let note = gate.note.clone();
        gate.proposes(of(land("p-1", &head), &note)).await;
        let p = gate.proposal("p-1").await;
        assert_eq!(
            p["shows"],
            json!({ "repo": "demo", "pr": 16, "head": head, "title": "The new release day" })
        );
        if asked == "tap" {
            assert_eq!(p["state"], "waiting");
            assert!(gate.fleet.sent(LAND).is_empty());
            assert_eq!(gate.accepts("t-1", "p-1").await.state, State::Done);
        }
        gate.taken("p-1").await;
        let (_, env, body) = gate.asked(LAND, 1).await.remove(0);
        assert_eq!(body, json!({ "thread": gate.thread }));
        assert_eq!(
            env["about"],
            json!({ "repo": "demo", "issue": 12, "pr": 16, "head": head })
        );
        assert_eq!(gate.proposal("p-1").await["state"], "doing");

        gate.tells("lander", "evt.lander.landed", Some(&head), landed())
            .await;
        let p = gate.proposal("p-1").await;
        let by = if asked == "tap" { "tap" } else { "table" };
        assert_eq!((&p["state"], &p["by"]), (&json!("done"), &json!(by)));
        let t = gate.fleet.thread(&gate.thread).await;
        let change = &t["changes"][0];
        assert_eq!(p["change"], change["id"]);
        assert_eq!(
            (&change["kind"], &change["pr"], &change["what"]),
            (
                &json!("land"),
                &json!(16),
                &json!("Landed demo#16: The new release day")
            )
        );
        assert!(leftovers(&gate.fleet).await.is_empty());
        assert_eq!(gate.fleet.sent(LAND).len(), 1);
    }
}

/// The lander refuses at once, or later by its event, which is of this ask and is its end.
#[tokio::test]
async fn the_lander_says_why_it_does_not_land() {
    let mut gate = Gate::acts("tap").await;
    let head = commit('a');
    gate.head(&head).await;
    let asked = std::sync::atomic::AtomicUsize::new(0);
    gate.answers("lander", move |m| {
        let n = asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(match n {
            0 => Reply::refused("no landing settings for this repository"),
            _ => queued(&m.env.id),
        })
    });
    gate.proposes(land("p-1", &head)).await;
    gate.accepts("t-1", "p-1").await;
    let p = gate.becomes("p-1", "refused").await;
    assert!(why(&p).contains("no landing settings"));

    gate.proposes(land("p-2", &head)).await;
    gate.accepts("t-2", "p-2").await;
    gate.taken("p-2").await;
    let own = gate.asked(LAND, 2).await[1].1["id"].clone();
    let own = own.as_str().unwrap().to_owned();
    for (request, retry) in [("land-other", false), (own.as_str(), true)] {
        let body = not_landed(request, "it waits", retry);
        gate.tells("lander", "evt.lander.refused", Some(&head), body)
            .await;
        assert_eq!(gate.proposal("p-2").await["state"], "doing", "{request}");
    }
    let body = not_landed(&own, "demo#16: a check failed BLOCKED", false);
    gate.tells("lander", "evt.lander.refused", Some(&head), body)
        .await;
    let p = gate.proposal("p-2").await;
    assert_eq!(why(&p), "demo#16: a check failed BLOCKED");
    assert!(gate.fleet.thread(&gate.thread).await["changes"].is_null());
}

/// The ask joined an earlier one, whose refusal is read before the reply that names it.
#[tokio::test]
async fn a_refusal_before_the_reply_is_not_lost() {
    let mut gate = Gate::acts("tap").await;
    let head = commit('a');
    gate.head(&head).await;
    let lander = gate.fleet.bus.connect("lander");
    let mut asked = lander.requests("lander").await.unwrap();
    gate.proposes(land("p-1", &head)).await;
    gate.accepts("t-1", "p-1").await;
    let d = asked.next().await.unwrap().unwrap();
    let body = not_landed("land-0", "demo#16: a hold HOLD", false);
    gate.tells("lander", "evt.lander.refused", Some(&head), body)
        .await;
    assert_eq!(gate.proposal("p-1").await["state"], "doing");
    let m = d.message.clone().unwrap();
    let reply = queued("land-0").body(&m.env.id);
    lander.answer(&m, reply).await.unwrap();
    d.ack().await.unwrap();
    let p = gate.becomes("p-1", "refused").await;
    assert_eq!(why(&p), "demo#16: a hold HOLD");
}

/// A fault of the lander is no end: it is asked again, under a new id.
#[tokio::test]
async fn a_fault_of_the_lander_is_asked_again() {
    let mut gate = Gate::acts("tap").await;
    let head = commit('a');
    gate.head(&head).await;
    let asked = std::sync::atomic::AtomicUsize::new(0);
    gate.answers("lander", move |m| {
        let first = asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0;
        let mut reply = queued(&m.env.id);
        if first {
            reply = Reply::refused("the lease is lost");
            reply.value = Some(json!({ "again": true }));
        }
        Some(reply)
    });
    gate.proposes(land("p-1", &head)).await;
    gate.accepts("t-1", "p-1").await;
    gate.fleet
        .bus
        .until(|h| {
            h.replies()
                .iter()
                .any(|(_, m)| m.env.kind == "reply.lander.land")
        })
        .await;
    let (_, detail) = gate.fleet.check("h-1", "proposals").await;
    assert!(detail.contains("the lease is lost"), "{detail}");
    assert_eq!(gate.proposal("p-1").await["state"], "doing");
    gate.fleet.clock.advance(Duration::seconds(60));
    gate.taken("p-1").await;
    let asks = gate.fleet.sent(LAND);
    assert_eq!(asks.len(), 2);
    assert_ne!(asks[0].1["id"], asks[1].1["id"]);
}

/// A head that moved since the card is never landed by its tap: a new card shows it, and that
/// one's tap asks for it.
#[tokio::test]
async fn a_moved_head_is_shown_again() {
    let mut gate = Gate::acts("tap").await;
    let (old, new) = (commit('a'), commit('b'));
    gate.proposes(land("p-0", &old)).await;
    assert!(why(&gate.proposal("p-0").await).contains("no open pull request"));
    gate.head(&old).await;
    gate.proposes(land("p-1", &new)).await;
    assert!(why(&gate.proposal("p-1").await).contains("the head of demo#16"));
    gate.proposes(land("p-2", &old)).await;
    gate.head(&new).await;
    let refused = gate.accepts("t-1", "p-2").await;
    assert!(refusal(&refused).contains("the head has moved"));
    assert_eq!(gate.proposal("p-2").await["state"], "replaced");
    assert!(gate.fleet.sent(LAND).is_empty() && gate.fleet.pending().await.is_empty());
    // The same tap after a stop that lost its reply is not answered as done.
    let Err(store::Error::Refused(why)) = gate.again("t-1").await else {
        panic!("taken")
    };
    assert!(why.0.contains("nothing was asked"), "{}", why.0);

    let t = gate.fleet.thread(&gate.thread).await;
    let card = t["proposals"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(card["state"], "waiting");
    assert_eq!(
        (&card["shows"]["head"], &card["request"]["about"]["head"]),
        (&json!(new), &json!(new))
    );
    assert!(refusal(&gate.accepts("t-2", "p-2").await).contains("replaced"));
    let id = card["id"].as_str().unwrap();
    assert_eq!(gate.accepts("t-3", id).await.state, State::Done);
    let asks = gate.asked(LAND, 1).await;
    assert_eq!(asks[0].1["about"]["head"], json!(new));
}

/// A roll is done once each host that ran another version has it, and one that was rolled back
/// is refused with the reason.
#[tokio::test]
async fn a_roll_ends_with_its_hosts() {
    let (old, new) = (commit('a'), commit('b'));
    for (back, asked) in [(false, "tap"), (true, "tap"), (false, "at_once")] {
        let mut gate = Gate::acts(asked).await;
        gate.proposes(deploy("p-0", &new)).await;
        assert!(why(&gate.proposal("p-0").await).contains("no host"));
        gate.runs("host-a", &old).await;
        gate.runs("host-b", &old).await;
        gate.answers("deploy", |_| Some(Reply::accepted()));
        let note = gate.note.clone();
        gate.proposes(of(deploy("p-1", &new), &note)).await;
        assert_eq!(
            gate.proposal("p-1").await["shows"],
            json!({ "unit": "bridge", "now": old, "then": new })
        );
        if asked == "tap" {
            assert_eq!(gate.proposal("p-1").await["state"], "waiting");
            assert!(gate.fleet.sent(ROLL).is_empty());
            gate.accepts("t-1", "p-1").await;
        }
        let body = gate.asked(ROLL, 1).await.remove(0).2;
        assert_eq!(
            body,
            json!({ "unit": "bridge", "version": new, "prior": old })
        );
        // Another version and another host say nothing of it.
        for (host, version) in [("host-a", &old), ("host-c", &new), ("host-a", &new)] {
            gate.tells("deploy", "evt.deploy.rolled", None, rolled(host, version))
                .await;
            assert_eq!(gate.proposal("p-1").await["state"], "doing", "{host}");
        }
        let mut last = rolled("host-b", &new);
        if back {
            last["prior"] = json!(old);
            last["prior_build"] = json!("20261218-021509-7f3a09");
            last["reason"] = json!("health: hub check failed");
            gate.tells("deploy", "evt.deploy.rolled_back", None, last)
                .await;
            let p = gate.proposal("p-1").await;
            let said = why(&p);
            assert!(said.contains("rolled back on host-b") && said.contains("hub check failed"));
            assert!(said.contains("rolled on host-a"), "{said}");
            continue;
        }
        gate.tells("deploy", "evt.deploy.rolled", None, last).await;
        let p = gate.proposal("p-1").await;
        let by = if asked == "tap" { "tap" } else { "table" };
        assert_eq!((&p["state"], &p["by"]), (&json!("done"), &json!(by)));
        let t = gate.fleet.thread(&gate.thread).await;
        assert_eq!(
            t["changes"][0]["what"],
            "Rolled bridge to bbbbbbbbbbbb on host-a, host-b"
        );
    }
}

/// Hosts with several versions are all shown, and none of them is named as the one before.
#[tokio::test]
async fn a_roll_shows_what_each_host_has() {
    let mut gate = Gate::acts("tap").await;
    let (one, two, new) = (commit('a'), commit('b'), commit('c'));
    gate.runs("host-a", &one).await;
    gate.runs("host-b", &two).await;
    gate.proposes(deploy("p-1", &new)).await;
    assert_eq!(
        gate.proposal("p-1").await["shows"]["now"],
        json!([one, two])
    );
    gate.accepts("t-1", "p-1").await;
    assert!(gate.asked(ROLL, 1).await[0].2["prior"].is_null());
    let mut order = deploy("p-2", &new);
    order["request"]["body"]["host"] = json!("host-a");
    gate.proposes(order).await;
    assert!(why(&gate.proposal("p-2").await).contains("one host"));
}

/// The lander reads every thread by its contract, so a refused roll must hold to it too.
#[tokio::test]
async fn a_refused_roll_of_no_unit_leaves_a_valid_thread() {
    let mut gate = Gate::acts("tap").await;
    let new = commit('b');
    let mut roll = deploy("p-1", &new);
    roll["request"]["body"]["unit"] = json!("");
    gate.proposes(roll).await;
    let p = gate.proposal("p-1").await;
    assert!(why(&p).contains("no host"), "{p}");
    assert_eq!(p["shows"], json!({ "then": new }));
    let t = gate.fleet.thread(&gate.thread).await;
    assert!(
        hgl_ai_owner::schema::accepts("doc.owner.thread.v1", &t),
        "{t}"
    );
}

/// These have no event, so the reply is their end.
#[tokio::test]
async fn a_build_runs_again_and_a_run_is_ended() {
    let mut gate = Gate::acts("at_once").await;
    let mut reply = Reply::accepted();
    reply.value = Some(json!({ "id": "20261224-080000-7f3a02" }));
    gate.answers("builder.host-b", move |_| Some(reply.clone()));
    gate.answers("bridge.host-b", |m| {
        Some(match m.body["reason"] == "It is stuck." {
            true => Reply::done(),
            false => Reply::refused("no such turn"),
        })
    });
    let note = gate.note.clone();
    gate.proposes(of(again("p-1"), &note)).await;
    assert_eq!(gate.becomes("p-1", "done").await["by"], "table");
    let (_, env, body) = gate.asked(BUILD, 1).await.remove(0);
    assert_eq!(
        (&env["v"], &body),
        (&json!(2), &json!({ "id": "20261223-150102-7f3a01" }))
    );

    gate.proposes(end_run("p-2", "end")).await;
    assert_eq!(gate.proposal("p-2").await["state"], "waiting");
    gate.accepts("t-2", "p-2").await;
    gate.becomes("p-2", "done").await;
    assert_eq!(
        gate.asked(RUN, 1).await[0].2,
        json!({ "turn": TURN, "decision": { "action": "end" }, "reason": "It is stuck." })
    );
    gate.proposes(of(end_run("p-3", "go-on"), &note)).await;
    assert!(why(&gate.proposal("p-3").await).contains("only ended"));
    let mut gone = end_run("p-4", "end");
    gone["request"]["body"]["reason"] = json!("It is gone.");
    gate.proposes(of(gone, &note)).await;
    let p = gate.becomes("p-4", "refused").await;
    assert_eq!(why(&p), "no such turn");

    let t = gate.fleet.thread(&gate.thread).await;
    let what = |n: usize| t["changes"][n]["what"].as_str().unwrap().to_owned();
    assert_eq!(
        what(0),
        "Build 20261223-150102-7f3a01 runs again as 20261224-080000-7f3a02"
    );
    assert_eq!(what(1), format!("Ended the run {TURN}"));
}

/// Each of them at a tap and at once, a test run too.
#[tokio::test]
async fn the_acts_with_no_event_go_by_tap_and_by_table() {
    for asked in ["tap", "at_once"] {
        let mut gate = Gate::acts(asked).await;
        for unit in ["builder.host-b", "tester.host-b"] {
            gate.answers(unit, |_| {
                let mut reply = Reply::accepted();
                reply.value = Some(json!({ "id": "20261224-080000-7f3a02" }));
                Some(reply)
            });
        }
        gate.answers("bridge.host-b", |_| Some(Reply::done()));
        let note = gate.note.clone();
        let by = if asked == "tap" { "tap" } else { "table" };
        for (id, act, kind, what) in [
            (
                "p-1",
                again("p-1"),
                BUILD,
                "Build 20261223-150102-7f3a01 runs again as 20261224-080000-7f3a02".to_owned(),
            ),
            (
                "p-2",
                test_again("p-2"),
                TEST,
                "Test run 20261223-151500-7f3a04 runs again as 20261224-080000-7f3a02".to_owned(),
            ),
            (
                "p-3",
                end_run("p-3", "end"),
                RUN,
                format!("Ended the run {TURN}"),
            ),
        ] {
            gate.proposes(of(act, &note)).await;
            if asked == "tap" {
                assert_eq!(gate.proposal(id).await["state"], "waiting");
                assert!(gate.fleet.sent(kind).is_empty());
                gate.accepts(&format!("t-{id}"), id).await;
            }
            assert_eq!(gate.becomes(id, "done").await["by"], by, "{kind}");
            let t = gate.fleet.thread(&gate.thread).await;
            assert_eq!(
                t["changes"].as_array().unwrap().last().unwrap()["what"],
                what
            );
            assert_eq!(gate.fleet.sent(kind).len(), 1);
        }
        let (_, env, body) = gate.fleet.sent(TEST).remove(0);
        assert_eq!(
            (&env["v"], &body),
            (&json!(1), &json!({ "id": "20261223-151500-7f3a04" }))
        );
    }
}

/// With no answer in time an act that has no event ends, and the card says why.
#[tokio::test]
async fn an_unanswered_request_ends() {
    let mut gate = Gate::acts("tap").await;
    gate.answers("builder.host-b", |_| None);
    gate.proposes(again("p-1")).await;
    gate.accepts("t-1", "p-1").await;
    gate.asked(BUILD, 1).await;
    gate.fleet.clock.advance(Duration::seconds(61));
    let p = gate.becomes("p-1", "refused").await;
    assert!(why(&p).contains("unit builder gave no answer"));
}

/// A landing with no answer in time may have been taken, so its event still ends it.
#[tokio::test]
async fn an_unanswered_landing_is_still_heard() {
    let mut gate = Gate::acts("tap").await;
    let head = commit('a');
    gate.head(&head).await;
    gate.answers("lander", |_| None);
    gate.proposes(land("p-1", &head)).await;
    gate.accepts("t-1", "p-1").await;
    gate.asked(LAND, 1).await;
    gate.fleet.clock.advance(Duration::seconds(61));
    let said = gate.says("p-1").await;
    assert!(said.contains("unit lander gave no answer"), "{said}");
    assert!(said.contains("still waited for"), "{said}");
    gate.tells("lander", "evt.lander.landed", Some(&head), landed())
        .await;
    let p = gate.proposal("p-1").await;
    assert_eq!((&p["state"], &p["reason"]), (&json!("done"), &Value::Null));
    assert!(leftovers(&gate.fleet).await.is_empty());
}

/// A request that the unit got too late did nothing there, and is not sent again.
#[tokio::test]
async fn a_request_that_came_too_late_ends() {
    let mut gate = Gate::acts("tap").await;
    gate.runs("host-a", &commit('a')).await;
    gate.answers("deploy", |_| {
        Some(Reply::refused("late: received after its until"))
    });
    gate.proposes(deploy("p-1", &commit('b'))).await;
    gate.accepts("t-1", "p-1").await;
    let p = gate.becomes("p-1", "refused").await;
    assert!(why(&p).contains("unit deploy got the request too late"));
    assert_eq!(gate.fleet.sent(ROLL).len(), 1);
}

/// An accepted act whose event never comes is named by the health check, and the owner can end
/// the wait. What its event says after that changes nothing.
#[tokio::test]
async fn the_owner_ends_the_wait_for_an_event() {
    let mut gate = Gate::acts("tap").await;
    let head = commit('a');
    gate.head(&head).await;
    gate.answers("lander", |m| Some(queued(&m.env.id)));
    gate.proposes(land("p-1", &head)).await;
    gate.accepts("t-1", "p-1").await;
    gate.taken("p-1").await;
    let (_, detail) = gate.fleet.check("h-1", "proposals").await;
    let name = format!("{}.p-1", gate.thread);
    assert!(
        detail.contains("1 accepted and waiting") && detail.contains(&name),
        "{detail}"
    );
    assert!(refusal(&gate.accepts("t-2", "p-1").await).contains("it is doing"));

    let page = json!({ "session": "ses-1", "user": "github:owner-login" });
    let done = gate
        .taps("console", "t-3", "decline", "p-1", page.clone())
        .await;
    assert_eq!(done.state, State::Done, "{done:?}");
    let p = gate.proposal("p-1").await;
    assert_eq!(p["state"], "declined");
    assert!(p["reason"].as_str().unwrap().contains("not taken back"));
    assert!(leftovers(&gate.fleet).await.is_empty());
    let same = gate.again("t-3").await;
    assert!(matches!(same, Ok(store::Outcome::Taken(t)) if t.repeated));
    let other = gate.taps("console", "t-4", "decline", "p-1", page).await;
    assert!(refusal(&other).contains("declined"));
    let (_, detail) = gate.fleet.check("h-2", "proposals").await;
    assert!(detail.contains("has its end"), "{detail}");

    gate.tells("lander", "evt.lander.landed", Some(&head), landed())
        .await;
    assert_eq!(gate.proposal("p-1").await, p);
}

/// The head moves between the checks of a button and its request: the card is shown again, and
/// the same button after a stop is not answered as done.
#[tokio::test]
async fn a_button_whose_head_moves_asks_nothing() {
    let gate = Gate::acts("tap").await;
    let (old, new) = (commit('a'), commit('b'));
    gate.head(&old).await;
    let id = hgl_ai_owner::model::derived("button", "b-1");
    let point = format!("create:doc.owner.proposed.{}.{id}", gate.thread);
    let held = gate.fleet.bus.gate(&point);
    let here = json!({ "session": "ses-1", "id": gate.thread });
    let pressed = gate.presses("console", "b-1", land("", &old), here);
    let moves = async {
        held.reached().await;
        gate.head(&new).await;
        held.open();
    };
    let (refused, ()) = tokio::join!(pressed, moves);
    assert!(refusal(&refused).contains("the head has moved"));
    assert_eq!(gate.proposal(&id).await["state"], "replaced");
    let t = gate.fleet.thread(&gate.thread).await;
    let card = t["proposals"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(
        (&card["state"], &card["shows"]["head"]),
        (&json!("waiting"), &json!(new))
    );
    let Err(store::Error::Refused(why)) = gate.again("b-1").await else {
        panic!("taken")
    };
    assert!(why.0.contains("nothing was asked"), "{}", why.0);
    assert!(gate.fleet.sent(LAND).is_empty());
}

/// A task that a plain button files links the thread that it got.
#[tokio::test]
async fn a_buttons_task_links_its_thread() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("host.toml");
    let text = "[owner]\nconsole_url = \"https://console.example/\"\n";
    std::fs::write(&path, text).unwrap();
    let gate = Gate::with(Live::at(&path)).await;
    let page = json!({ "session": "ses-1" });
    let done = gate.presses("console", "b-1", task(""), page).await;
    assert_eq!(done.state, State::Done, "{done:?}");
    let thread = done.value.unwrap()["id"].as_str().unwrap().to_owned();
    let body = gate.writes(1).await[0].2["body"].clone();
    let first = format!(
        "Written by the owner, from [thread {thread}](<https://console.example/#thread/{thread}>)."
    );
    assert!(body.as_str().unwrap().starts_with(&first), "{body}");
}

/// A plain button counts as the tap: from the page in a session of a passkey, and with a
/// thread of its own where it names none.
#[tokio::test]
async fn a_button_counts_as_the_tap() {
    let mut gate = Gate::acts("tap").await;
    let head = commit('a');
    gate.head(&head).await;
    gate.answers("lander", |m| Some(queued(&m.env.id)));
    let button = land("", &head);
    let page = json!({ "session": "ses-1", "user": "github:owner-login" });
    let threads = async |gate: &Gate| {
        let hub = gate.fleet.owner();
        hub.doc_keys("doc.owner.thread.").await.unwrap().len()
    };
    let before = threads(&gate).await;
    for (id, who, with, why) in [
        ("b-1", "console", json!({}), "passkey"),
        ("b-2", "slack", json!({}), "not from slack"),
        ("b-3", "slack", page.clone(), "only the page has a session"),
        ("b-4", "operator", json!({}), "relayed"),
    ] {
        let refused = gate.presses(who, id, button.clone(), with).await;
        assert!(refusal(&refused).contains(why), "{refused:?}");
    }
    let stale = land("", &commit('b'));
    let refused = gate.presses("console", "b-5", stale, page.clone()).await;
    assert!(refusal(&refused).contains("the head of demo#16"));
    let mut unknown = page.clone();
    unknown["id"] = json!("c-ffffffff");
    let refused = gate
        .presses("console", "b-6", button.clone(), unknown)
        .await;
    assert!(refusal(&refused).contains("no thread"));
    assert_eq!(threads(&gate).await, before);
    assert!(gate.fleet.sent(LAND).is_empty());

    let first = gate.thread.clone();
    let mut here = page.clone();
    here["id"] = json!(first);
    for (id, with) in [("b-7", page), ("b-8", here)] {
        let named = with["id"].is_string();
        let done = gate.presses("console", id, button.clone(), with).await;
        assert_eq!(done.state, State::Done, "{done:?}");
        gate.thread = done.value.unwrap()["id"].as_str().unwrap().to_owned();
        assert_eq!(gate.thread == first, named);
        let t = gate.fleet.thread(&gate.thread).await;
        let p = &t["proposals"][0];
        assert_eq!((&p["act"], &p["state"]), (&json!("land"), &json!("doing")));
        assert_eq!(p["sentence"], "Land demo#16");
        if !named {
            assert_eq!(
                (&t["title"], &t["seat"]),
                (&json!("Land demo#16"), &json!("deputy"))
            );
        }
        let id = p["id"].as_str().unwrap().to_owned();
        gate.taken(&id).await;
        gate.tells("lander", "evt.lander.landed", Some(&head), landed())
            .await;
        let p = gate.proposal(&id).await;
        assert_eq!(
            (&p["state"], &p["by"], &p["user"]),
            (&json!("done"), &json!("tap"), &json!("github:owner-login"))
        );
    }
    // No seat is told of a button.
    assert_eq!(gate.fleet.sent("note.").len(), 1);
    // An act with no row is never done.
    gate.fleet.table(json!({})).await;
    let with = json!({ "session": "ses-1" });
    let refused = gate.presses("console", "b-9", button, with).await;
    assert!(refusal(&refused).contains("no row"));
}

/// The unit is stopped between the request and its event: it reads the event at its next
/// start, and asks for nothing again.
#[tokio::test]
async fn a_landing_is_heard_after_a_stop() {
    let mut gate = Gate::acts("tap").await;
    let head = commit('a');
    gate.head(&head).await;
    gate.answers("lander", |m| Some(queued(&m.env.id)));
    gate.proposes(land("p-1", &head)).await;
    gate.accepts("t-1", "p-1").await;
    gate.taken("p-1").await;
    gate.up.stop().await.unwrap();
    let event = ("evt.lander.landed", "e-landed");
    publishes(&gate.fleet, "lander", event, Some(&head), landed()).await;
    gate.up = gate.fleet.start().await;
    assert_eq!(handled(&mut gate.up, "e-landed").await, Handled::Done);
    assert_eq!(gate.proposal("p-1").await["state"], "done");
    assert_eq!(gate.fleet.sent(LAND).len(), 1);
    assert!(leftovers(&gate.fleet).await.is_empty());
}
