//! Two instances of the unit at once, as while one is exchanged for the next: what the unit acts
//! on gives one result, whichever of the two has it, and also where the first ends in the middle.

use std::future::ready;

use futures::StreamExt as _;
use hgl_ai_kit::{
    clock::utc_stamp,
    hub::memory::{Ev, Stored},
};

use super::{
    gate::{Gate, commit, decision, deploy, filed, land, of, queued, rolled, task},
    rules::set,
    *,
};

/// What the unit acts on.
#[derive(Clone, Copy, Debug)]
enum Comes {
    Question,
    SeatMessage,
    ReleaseQuestion,
    Answer,
    Message,
    Start,
    Decide,
    Close,
    NoteEnded,
    RuleChanged,
    ProposedTask,
    ProposedPass,
    ProposedDecision,
    TapTask,
    TapRule,
    Button,
    Landed,
    NotLanded,
    Rolled,
    RolledBack,
    Import,
    Override,
}

/// What becomes of the first instance, held in the middle of its work.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Then {
    /// It ends there, and the hub gives what it had to the second.
    Ends,
    /// It is late: the second is given the same, does all of it, and then the first goes on.
    IsLate,
}

/// Where the first instance is held.
#[derive(Clone, Debug)]
enum Held {
    /// Before a write of the unit's: at this point of the hub, passed so often before.
    Before(String, usize),
    /// With all done, before the hub knows that.
    Acknowledges,
}

/// A unit that runs, and what comes to it next.
struct Scene {
    gate: Gate,
    by: &'static str,
    draft: Draft,
}

impl Scene {
    async fn of(comes: Comes) -> Self {
        use Comes::*;
        let mut gate = match comes {
            TapRule => Gate::ruled("tap").await,
            Landed | NotLanded | Rolled | RolledBack => Gate::acts("tap").await,
            _ => Gate::new().await,
        };
        gate.forge(filed);
        gate.answers("lander", |m| Some(queued(&m.env.id)));
        gate.answers("deploy", |m| Some(queued(&m.env.id)));
        gate.rules();
        let c = gate.thread.clone();
        let note = gate.note.clone();
        let (old, new) = (commit('a'), commit('b'));
        if matches!(comes, SeatMessage | Answer | Override) {
            gate.fleet.question(&mut gate.up).await;
        }
        match comes {
            Decide => {
                gate.fleet.decides("r-2", decide(&c, "Weekly.")).await;
            }
            TapTask => drop(gate.proposes(task("p-1")).await),
            TapRule => drop(gate.proposes(set("p-1", "tasks_in_hand", json!(8))).await),
            Landed | NotLanded => {
                gate.head(&old).await;
                gate.proposes(land("p-1", &old)).await;
                gate.accepts("t-1", "p-1").await;
                gate.taken("p-1").await;
            }
            Rolled | RolledBack => {
                gate.runs("host-a", &old).await;
                gate.proposes(deploy("p-1", &new)).await;
                gate.accepts("t-1", "p-1").await;
                gate.taken("p-1").await;
            }
            _ => {}
        }
        // Nothing of what was before is still under way.
        gate.fleet.check("h-0", "inputs").await;

        let on = |thread: &str| About {
            ask: Some(thread.into()),
            ..About::default()
        };
        let page = |mut body: Value| {
            body["session"] = json!("ses-1");
            body["user"] = json!("github:owner-login");
            Draft::new("req.owner.answer", body).v(2)
        };
        let owner = |body: Value| ("console", Draft::new("req.owner.answer", body));
        let proposes = |body: Value| {
            let draft = Draft::new("evt.roles.proposed", of(body, &note)).about(on(&c));
            ("bridge.host-a", draft.from_seat("deputy", "deputy"))
        };
        let asks = |body: Value| {
            let draft = Draft::new("evt.roles.question", body).about(on(Q));
            ("bridge.host-a", draft.from_parts(worker(), "implementor"))
        };
        let lands = |kind: &str, body: Value| {
            let about = About {
                repo: Some("demo".into()),
                pr: Some(16),
                head: Some(old.clone()),
                ..About::default()
            };
            ("lander", Draft::new(kind, body).about(about))
        };
        let (by, draft) = match comes {
            Question => asks(ask()),
            SeatMessage => asks(json!({ "type": "message", "text": "One more thing." })),
            ReleaseQuestion => {
                let path = "release/evt.release.question.v1.examples/ok/ask.json";
                let example: Value = serde_json::from_str(&CONTRACTS[path]).unwrap();
                let about = About {
                    repo: Some("demo".into()),
                    ..on(Q)
                };
                let kind = "evt.release.question";
                let draft = Draft::new(kind, example["body"].clone());
                ("release", draft.about(about))
            }
            Answer => owner(accept(Q)),
            Message => owner(say(&c, "And now?")),
            Start => owner(start("The release cadence")),
            Decide => {
                let first = gate.fleet.thread(&c).await["decisions"][0]["id"].clone();
                let mut next = decide(&c, "Every two weeks.");
                next["replaces"] = json!({ "thread": c, "id": first });
                owner(next)
            }
            Close => owner(json!({ "id": c, "type": "close", "user": "github:owner-login" })),
            NoteEnded => {
                let body = json!({ "note": note, "kind": "note.said", "sender": "owner",
                    "seat": { "kind": "control", "name": "deputy" }, "state": "ended",
                    "end": "turn", "turn": "20261218T000000Z-host-a-1" });
                ("bridge.host-a", Draft::new("evt.bridge.note", body))
            }
            RuleChanged => {
                let body = rule(&c, json!(["fleet.open_prs.demo"]));
                ("rules", Draft::new("evt.rules.changed", body))
            }
            ProposedTask => proposes(task("p-1")),
            ProposedPass => proposes(json!({ "id": "p-1", "act": "pass", "to": "seat-arc",
                "sentence": "Ask about the zone.", "message": "r-1" })),
            ProposedDecision => proposes(decision("p-1", "r-1")),
            TapTask | TapRule => {
                let mut tap = json!({ "type": "accept", "id": c, "proposal": "p-1" });
                if matches!(comes, TapRule) {
                    tap["shown"] = json!(6);
                }
                ("console", page(tap))
            }
            Button => {
                let request = task("")["request"].clone();
                let act = json!({ "type": "act", "act": "task", "request": request, "id": c });
                ("console", page(act))
            }
            Landed => {
                let merge = json!({ "merge_commit": new, "resulting_main": new,
                    "previous_main": old });
                lands("evt.lander.landed", json!({ "merge": merge, "units": [] }))
            }
            NotLanded => {
                let sent = gate.fleet.sent("req.lander.land").remove(0).1["id"].clone();
                let body = json!({ "failure": "checks_failed", "kind": "BLOCKED",
                    "line": "the gate is red", "retry": false, "request": sent });
                lands("evt.lander.refused", body)
            }
            Rolled => {
                let body = rolled("host-a", &new);
                ("deploy", Draft::new("evt.deploy.rolled", body))
            }
            RolledBack => {
                let mut body = rolled("host-a", &new);
                body["prior"] = json!(old);
                body["prior_build"] = json!("20261218-021509-7f3a09");
                body["reason"] = json!("health: hub check failed");
                ("deploy", Draft::new("evt.deploy.rolled_back", body))
            }
            Import => {
                let thread = json!({ "id": Q, "kind": "question", "title": "Which rule?",
                    "issue": "demo#12", "priority": "p1", "state": "open", "seat": "w7",
                    "created_at": "20261201T080000Z", "updated_at": "20261201T083000Z",
                    "question": "Which one?", "seq": 3045,
                    "options": [{ "label": "a", "line": "The first" }],
                    "messages": [{ "sender": "owner", "user": "slack:T1:U1",
                        "at": "20261201T083000Z", "body": "Why two?" }] });
                let body = json!({ "thread": thread });
                ("operator", Draft::new("req.owner.import", body))
            }
            Override => {
                let body = json!({ "way": "close", "item": { "id": Q }, "reason": "it waits" });
                ("operator", Draft::new("req.owner.override", body))
            }
        };
        Self {
            gate,
            by,
            draft: draft.id("x-1"),
        }
    }

    /// Let it come: its place, and who waits for its reply.
    async fn comes(&self) -> (Place, Option<tokio::task::JoinHandle<Reply>>) {
        let hub = self.gate.fleet.bus.connect(self.by);
        let draft = self.draft.clone();
        let asker = if draft.kind.starts_with("req.") {
            let until = hub.clock().now() + Duration::hours(1);
            Some(tokio::spawn(async move {
                let Answer::Reply(m) = hub.request(draft, until).await.unwrap() else {
                    panic!("no answer")
                };
                Reply::of(&m.body).unwrap().1
            }))
        } else {
            hub.publish(draft).await.unwrap();
            None
        };
        let bus = &self.gate.fleet.bus;
        bus.until(|h| place(h).is_some()).await;
        (place(bus).unwrap(), asker)
    }
}

fn place(bus: &MemoryHub) -> Option<Place> {
    let mut all = bus.stored().into_iter();
    let is = |m: &Stored| {
        let v: Value = serde_json::from_slice(&m.bytes).unwrap();
        v["env"]["id"] == "x-1"
    };
    all.find(is).map(|m| m.place)
}

/// Without the times and the places, which a stop moves.
fn bare(value: &Value) -> Value {
    match value {
        Value::Object(fields) => {
            let moves = [
                "at",
                "ended_at",
                "updated_at",
                "seq",
                "revision",
                "if_revision",
                "first_attempt",
            ];
            let kept = fields.iter().filter(|(k, _)| !moves.contains(&k.as_str()));
            kept.map(|(k, v)| (k.clone(), bare(v))).collect()
        }
        Value::Array(all) => all.iter().map(bare).collect(),
        other => other.clone(),
    }
}

/// All that the unit has said and recorded: each event and note as often as it is there, each
/// request to another unit by its id, and each thread.
fn results(bus: &MemoryHub) -> Vec<(String, Value)> {
    let mut all = Vec::new();
    for m in bus.stored() {
        // Each start of the unit says that it is up.
        if m.by.as_deref() != Some("owner") || m.subject == "evt.owner.up" {
            continue;
        }
        let v: Value = serde_json::from_slice(&m.bytes).unwrap();
        // The kit makes this id anew for each request.
        let id = match m.subject.as_str() {
            "evt.owner.override" => &v["body"]["request"],
            _ => &v["env"]["id"],
        };
        let said = json!({ "id": id, "about": v["env"]["about"],
            "body": bare(&v["body"]) });
        let said = (m.subject.clone(), said);
        // One that is asked again under its id is one request.
        if !m.subject.starts_with("req.") || !all.contains(&said) {
            all.push(said);
        }
    }
    let mut threads = std::collections::BTreeMap::new();
    for w in bus.writes() {
        if w.name.starts_with("doc.owner.thread.") {
            threads.insert(w.name, bare(&w.value));
        }
    }
    all.extend(threads);
    all.sort_by_key(|(name, v)| (name.clone(), v.to_string()));
    all
}

/// Once nothing is under way: what came and the unit's own events are settled, and no input or act
/// is left.
async fn quiet(fleet: &Fleet) {
    let settled = |h: &MemoryHub| {
        h.stored().iter().all(|m| {
            let own = ["evt.owner.answer", "evt.owner.said"].contains(&m.subject.as_str());
            let v: Value = serde_json::from_slice(&m.bytes).unwrap();
            let done = h.events(&m.place);
            !own && v["env"]["id"] != "x-1" || done.iter().any(|e| matches!(e, Ev::Ack | Ev::Term))
        })
    };
    fleet.bus.until(settled).await;
    let hub = fleet.owner();
    for left in ["doc.owner.pending.", "doc.owner.doing."] {
        let mut writes = hub.doc_watch_all(left).await.unwrap();
        while !hub.doc_keys(left).await.unwrap().is_empty() {
            writes.next().await.unwrap().unwrap();
        }
    }
}

/// What one instance alone makes of it, and where a first of two can be held.
async fn alone(comes: Comes) -> (Vec<(String, Value)>, Vec<Held>) {
    let scene = Scene::of(comes).await;
    let bus = scene.gate.fleet.bus.clone();
    let before = bus.writes().len();
    let (_, asker) = scene.comes().await;
    if let Some(asker) = asker {
        assert_eq!(asker.await.unwrap().state, State::Done, "{comes:?}");
    }
    quiet(&scene.gate.fleet).await;
    scene.gate.up.stop().await.unwrap();
    let writes: Vec<_> = bus.writes().into_iter().map(|w| w.name).collect();
    let point = |n: usize| match writes[..n].contains(&writes[n]) {
        true => format!("put:{}", writes[n]),
        false => format!("create:{}", writes[n]),
    };
    // The count of the cards is a task of its own.
    let own = |n: &usize| writes[*n].starts_with("doc.owner.") && writes[*n] != "doc.owner.acts";
    let points: Vec<_> = (before..writes.len()).filter(own).map(point).collect();
    let passed = |n: usize| points[..n].iter().filter(|p| **p == points[n]).count();
    let held = (0..points.len()).map(|n| Held::Before(points[n].clone(), passed(n)));
    (results(&bus), held.chain([Held::Acknowledges]).collect())
}

/// The first of two instances is held there, with the second up since before the first write.
async fn both(comes: Comes, all: &[Held], held: usize, then: Then, want: &[(String, Value)]) {
    let case = format!("{comes:?}, {:?}, {then:?}", all[held]);
    let scene = Scene::of(comes).await;
    let fleet = &scene.gate.fleet;
    // A stream has one count of its places, so the next one is known.
    let request = scene.draft.kind.starts_with("req.");
    let stream = if request { "REQ" } else { "EVT" };
    let stored = fleet.bus.stored();
    let last = stored
        .iter()
        .filter(|m| m.place.stream == stream)
        .map(|m| m.place.seq);
    let own = Place::new(stream, last.max().unwrap_or_default() + 1);
    let hold = |held: &Held| match held {
        Held::Before(point, passed) => {
            for _ in 0..*passed {
                fleet.bus.gate(point).open();
            }
            fleet.bus.gate(point)
        }
        Held::Acknowledges => fleet.bus.gate(&format!("ack:{own}")),
    };
    // The first has it, and has written nothing yet, as the second comes up.
    let begins = hold(&all[0]);
    let gate = (held > 0).then(|| hold(&all[held]));
    let (place, asker) = scene.comes().await;
    assert_eq!(place, own, "{case}");
    begins.reached().await;
    let second = fleet.start().await;
    let gate = match gate {
        Some(gate) => {
            begins.open();
            gate
        }
        None => begins,
    };
    gate.reached().await;
    let first = match then {
        Then::Ends => {
            assert!(
                scene.gate.up.stop_unless(ready(())).await.is_none(),
                "{case}"
            );
            // The second can have an event that came of it, and be the one that is held.
            gate.open();
            None
        }
        Then::IsLate => {
            fleet.bus.redeliver(&place);
            Some(scene.gate.up)
        }
    };
    // Nothing tells the second of what the hub no longer has to give.
    fleet.clock.advance(Duration::seconds(60));
    if first.is_some() {
        quiet(fleet).await;
        gate.open();
    }
    if let Some(asker) = asker {
        assert_eq!(asker.await.unwrap().state, State::Done, "{case}");
    }
    quiet(fleet).await;
    if let Some(first) = first {
        first.stop().await.unwrap();
    }
    second.stop().await.unwrap();
    assert_eq!(results(&fleet.bus), want, "{case}");
}

async fn one_result(comes: Comes) {
    let (want, all) = alone(comes).await;
    for held in 0..all.len() {
        for then in [Then::Ends, Then::IsLate] {
            both(comes, &all, held, then, &want).await;
        }
    }
}

macro_rules! once {
    ($($name:ident: $comes:ident,)*) => {$(
        #[tokio::test]
        async fn $name() {
            one_result(Comes::$comes).await;
        }
    )*};
}

once! {
    a_question_is_recorded_once: Question,
    a_seats_message_is_recorded_once: SeatMessage,
    a_release_is_asked_once: ReleaseQuestion,
    an_answer_goes_out_once: Answer,
    a_message_goes_out_once: Message,
    a_conversation_starts_once: Start,
    a_decision_is_told_once: Decide,
    a_conversation_closes_once: Close,
    the_end_of_a_note_is_recorded_once: NoteEnded,
    a_change_of_the_rules_is_recorded_once: RuleChanged,
    a_proposed_task_is_filed_once: ProposedTask,
    a_question_is_passed_on_once: ProposedPass,
    a_proposed_decision_is_told_once: ProposedDecision,
    a_tap_files_one_task: TapTask,
    a_tap_sets_a_rule_once: TapRule,
    a_button_files_one_task: Button,
    a_landing_ends_once: Landed,
    a_refused_landing_ends_once: NotLanded,
    a_roll_ends_once: Rolled,
    a_roll_that_went_back_ends_once: RolledBack,
    an_old_thread_comes_in_once: Import,
    an_override_closes_once: Override,
}

/// Another instance takes the owner's words from the page, and does nothing after that.
async fn another_takes(fleet: &Fleet, id: &str, body: Value) {
    let env = json!({ "id": id, "kind": "req.owner.answer", "v": 2, "sender": "console",
        "time": utc_stamp(fleet.clock.now()) });
    let msg = json!({ "env": env, "body": body }).to_string();
    let msg = Message::decode(msg.as_bytes(), Place::new("REQ", 1)).unwrap();
    let limits = Live::default().refresh().limits();
    let taken = store::take(fleet.owner().as_ref(), &msg, &limits, None).await;
    assert!(matches!(taken, Ok(store::Outcome::Taken(_))), "{taken:?}");
}

/// A search finds what another instance recorded, in a thread that is there and in a new one.
#[tokio::test]
async fn a_search_finds_the_words_that_the_other_took() {
    let gate = Gate::new().await;
    let fleet = &gate.fleet;
    let c = gate.thread.clone();
    let finds = |id: &'static str, words: &'static str| async move {
        let body = json!({ "words": words });
        let reply = fleet.request("console", "req.owner.find", id, body).await;
        let value = reply.value.unwrap();
        let all = value["threads"].as_array().unwrap().iter();
        all.map(|t| t["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert!(finds("f-1", "heliotrope").await.is_empty());
    another_takes(fleet, "r-2", say(&c, "Heliotrope, please.")).await;
    assert_eq!(finds("f-2", "heliotrope").await, [c.as_str()]);
    another_takes(fleet, "r-3", start("Vermilion")).await;
    assert_eq!(finds("f-3", "vermilion").await.len(), 1);
}

/// The cards that another instance took are counted, also where it ended before it did that.
#[tokio::test]
async fn the_cards_that_the_other_took_are_counted() {
    let mut gate = Gate::new().await;
    for id in ["p-1", "p-2"] {
        gate.proposes(task(id)).await;
    }
    let no = |id: &str| json!({ "type": "decline", "id": gate.thread, "proposal": id });
    let declined = |n: u64| {
        move |h: &MemoryHub| {
            let last = h.writes().into_iter().rfind(|w| w.name == "doc.owner.acts");
            last.is_some_and(|w| w.value["rows"][0]["declined"] == n)
        }
    };
    another_takes(&gate.fleet, "t-1", no("p-1")).await;
    gate.fleet.clock.advance(Duration::seconds(60));
    gate.fleet.bus.until(declined(1)).await;
    another_takes(&gate.fleet, "t-2", no("p-2")).await;
    gate.fleet.clock.advance(Duration::seconds(60));
    gate.fleet.bus.until(declined(2)).await;
}

/// Two count at once: the one that read the cards first does not write over the later count.
#[tokio::test]
async fn an_older_count_is_not_written_over_a_newer_one() {
    let mut gate = Gate::new().await;
    for id in ["p-1", "p-2"] {
        gate.proposes(task(id)).await;
    }
    let no = json!({ "session": "ses-1" });
    // One has counted one card, and is held before it writes that.
    let held = gate.fleet.bus.gate("put:doc.owner.acts");
    gate.taps("console", "t-1", "decline", "p-1", no).await;
    held.reached().await;
    let second = gate.fleet.start().await;
    let body = json!({ "type": "decline", "id": gate.thread, "proposal": "p-2" });
    another_takes(&gate.fleet, "t-2", body).await;
    gate.fleet.clock.advance(Duration::seconds(60));
    let counts = |h: &MemoryHub| {
        let all = h
            .writes()
            .into_iter()
            .filter(|w| w.name == "doc.owner.acts");
        all.map(|w| w.value["rows"][0]["declined"].as_u64())
            .collect::<Vec<_>>()
    };
    gate.fleet
        .bus
        .until(|h| counts(h).last() == Some(&Some(2)))
        .await;
    held.open();
    gate.fleet.check("h-1", "acts").await;
    gate.up.stop().await.unwrap();
    second.stop().await.unwrap();
    // The first counted again, and never wrote its one.
    let counts = counts(&gate.fleet.bus);
    assert!(
        counts.is_sorted() && counts.last() == Some(&Some(2)),
        "{counts:?}"
    );
}

/// What the first wrote down of a roll is known to the second, which hears that it was taken back.
#[tokio::test]
async fn a_roll_that_the_other_heard_of_is_taken_back() {
    let mut gate = Gate::acts("tap").await;
    let (old, new) = (commit('a'), commit('b'));
    gate.runs("host-a", &old).await;
    gate.answers("deploy", |m| Some(queued(&m.env.id)));
    gate.proposes(deploy("p-1", &new)).await;
    gate.accepts("t-1", "p-1").await;
    gate.taken("p-1").await;
    let name = format!("doc.owner.proposed.{}.p-1", gate.thread);
    // The second is up before the first writes that down.
    let begins = gate.fleet.bus.gate(&format!("put:{name}"));
    let fleet = Fleet {
        bus: gate.fleet.bus.clone(),
        clock: gate.fleet.clock.clone(),
    };
    let starts = async {
        begins.reached().await;
        let second = fleet.start().await;
        begins.open();
        second
    };
    let kind = "evt.deploy.rolled";
    let first = gate.tells("deploy", kind, None, rolled("host-a", &new));
    let ((), second) = tokio::join!(first, starts);
    let first = std::mem::replace(&mut gate.up, second);
    first.stop().await.unwrap();
    gate.tells("deploy", kind, None, rolled("host-a", &old))
        .await;
    let card = fleet.owner().doc_get(&name).await.unwrap().unwrap();
    assert!(card.value["since"]["undone"].is_string(), "{}", card.value);
}

/// The first said `accepted` and ended before it was done: the hub has nothing more to give, and
/// the second goes on with it.
#[tokio::test]
async fn an_accepted_answer_is_finished_by_the_other() {
    for (name, after) in [
        (format!("doc.owner.thread.{Q}"), 1),
        ("evt.owner.answer".into(), 0),
        ("doc.owner.pending.r-1".into(), 1),
    ] {
        let fleet = Fleet::new().await;
        fleet.bus.cut(&name, after);
        let mut first = fleet.start().await;
        fleet.question(&mut first).await;
        // The second is up before the answer comes, and reads no request yet.
        let begins = fleet.bus.gate("create:doc.owner.pending.r-1");
        let asks = fleet.owner_says("console", "r-1", accept(Q));
        let starts = async {
            begins.reached().await;
            let second = fleet.start().await;
            begins.open();
            second
        };
        let (reply, second) = tokio::join!(asks, starts);
        assert_eq!(reply.state, State::Accepted, "{name}");
        first.stop().await.unwrap();
        fleet.clock.advance(Duration::seconds(60));
        quiet(&fleet).await;
        fleet.notes(1).await;
        second.stop().await.unwrap();
        assert_eq!(fleet.thread(Q).await["state"], "answered", "{name}");
        assert_eq!(fleet.events().len(), 1, "{name}");
        assert_eq!(fleet.sent("note.").len(), 1, "{name}");
        assert_eq!(fleet.texts(Q).await.len(), 1, "{name}");
    }
}
