//! Two instances of the unit at once, as while one is exchanged for the next: what the unit acts
//! on gives one result, whichever of the two has it, and also where the first ends in the middle.

use std::future::ready;

use futures::StreamExt as _;
use hgl_ai_kit::{
    clock::utc_stamp,
    hub::memory::{self, Ev, Stored},
};
use hgl_ai_owner::over::Over;
use tokio::sync::watch;

use super::{
    gate::{Gate, commit, decision, deploy, filed, land, of, queued, rolled, task},
    rules::set,
    twin::{Step, Steps, Stopped, Twin},
    wake, *,
};

/// What the unit acts on.
#[derive(Clone, Copy, Debug)]
enum Comes {
    Question,
    SeatMessage,
    Woken,
    WakeMessage,
    ReleaseQuestion,
    Answer,
    Message,
    Start,
    Decide,
    Correct,
    Strike,
    Record,
    Close,
    NoteEnded,
    RuleChanged,
    ProposedTask,
    ProposedPass,
    ProposedDecision,
    TapTask,
    TapRule,
    Decline,
    Button,
    Landed,
    NotLanded,
    Rolled,
    RolledBack,
    Import,
    Override,
}

/// What becomes of the one that is held in the middle of its work.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Then {
    /// It ends there, and the hub gives what it had to the other.
    Ends,
    /// It is late: the other is given the same, does all of it, and then this one goes on.
    IsLate,
}

/// Where one of the two is held.
#[derive(Clone, Debug)]
enum At {
    /// Before this write, of which so many were begun before.
    Step(String, usize),
    /// With all done, before the hub knows that.
    Acknowledges,
    /// The same with this event of the unit's own.
    AcknowledgesOwn(&'static str),
}

/// What the unit says of the owner's words, and reads itself.
const OWN: [&str; 2] = ["evt.owner.answer", "evt.owner.said"];

/// One that is held.
enum Point {
    Step(Stopped),
    /// Before the acknowledgement of the message at this place.
    Acknowledges(memory::Gate, Place),
}

impl Point {
    /// Which of the two it is.
    async fn reached(&self, steps: &Steps) -> usize {
        match self {
            Self::Step(step) => step.reached().await,
            Self::Acknowledges(gate, place) => {
                gate.reached().await;
                steps.given(place)
            }
        }
    }

    fn open(&self) {
        match self {
            Self::Step(step) => step.open(),
            Self::Acknowledges(gate, _) => gate.open(),
        }
    }
}

/// The two instances.
struct Pair {
    steps: Steps,
    hears: [Arc<watch::Sender<bool>>; 2],
}

impl Pair {
    fn new() -> Self {
        let hears = [(); 2].map(|()| Arc::new(watch::Sender::new(true)));
        let steps = Steps::default();
        Self { steps, hears }
    }

    async fn start(&self, fleet: &Fleet, by: usize, tuning: Tuning) -> Running {
        let twin = Twin {
            hub: fleet.bus.connect("owner"),
            steps: self.steps.clone(),
            by,
            hears: self.hears[by].clone(),
        };
        let live = Arc::new(Live::fixed(tuning));
        service::start(Arc::new(Over(twin)), live).await.unwrap()
    }

    /// What comes from here on is given to this one of the two.
    fn only(&self, by: usize) {
        self.hears[1 - by].send_replace(false);
        self.hears[by].send_replace(true);
    }
}

/// The write `name` after so many of them.
fn nth(name: &str, mut passed: usize) -> impl FnMut(&Step) -> bool + Send + Sync + use<> {
    let name = name.to_owned();
    move |step| {
        let is = step.name == name;
        let now = is && passed == 0;
        passed -= usize::from(is && !now);
        now
    }
}

/// A unit that runs, and what comes to it next.
struct Scene {
    gate: Gate,
    pair: Pair,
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
            Decide | Correct | Strike => {
                gate.fleet.decides("r-2", decide(&c, "Weekly.")).await;
            }
            WakeMessage => gate.fleet.woken(&mut gate.up, "wake-1").await,
            TapTask | Decline => drop(gate.proposes(task("p-1")).await),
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
        gate.up.stop().await.unwrap();
        let pair = Pair::new();
        gate.up = pair.start(&gate.fleet, 0, Tuning::default()).await;
        let decided = gate.fleet.thread(&c).await["decisions"][0]["id"].clone();
        let decided = decided.as_str().unwrap_or_default();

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
            Woken => (
                "bridge.host-a",
                Draft::new("evt.bridge.note", wake::taken("wake-1")),
            ),
            WakeMessage => {
                let draft = Draft::new("evt.roles.question", wake::message("wake-1"));
                let draft = draft.about(on(wake::C)).from_seat("deputy", "deputy");
                ("bridge.host-a", draft)
            }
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
                let mut next = decide(&c, "Every two weeks.");
                next["replaces"] = json!({ "thread": c, "id": decided });
                owner(next)
            }
            Correct => owner(correct(&c, decided, json!({ "line": "Every month." }))),
            Strike => owner(strike(&c, decided)),
            Record => {
                let body = json!({ "type": "record", "day": "2026-12-18", "of": "owner",
                    "body": "Both builds passed.", "user": "owner", "relayed": true });
                ("operator", Draft::new("req.owner.answer", body))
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
            Decline => {
                let no = json!({ "type": "decline", "id": c, "proposal": "p-1" });
                ("console", page(no))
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
            pair,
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
                "after",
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

/// What each instance says of itself, and the count of the cards, which is a task of its own and has
/// its own tests below.
fn beside(name: &str) -> bool {
    let itself = name == "evt.owner.up" || name.starts_with("doc.owner.alive.");
    itself || name == "doc.owner.acts"
}

/// Before the question whether a rule needs its tap goes out, which is just before the change. One
/// that is held there lets the change go first, and after that nobody can say it.
fn before_the_question(at: &At) -> bool {
    matches!(at, At::Step(name, 0) if name == "ask req.rules.set")
}

/// `all` without the answer to that question.
fn unanswered(mut all: Vec<(String, Value)>) -> Vec<(String, Value)> {
    for (name, values) in &mut all {
        if name.starts_with("doc.owner.proposed.") {
            let values = values.as_array_mut().unwrap();
            values.retain(|value| value["new"] != json!({ "free": true }));
            let last = values.last_mut().unwrap().as_object_mut().unwrap();
            last.remove("free");
        }
    }
    all
}

/// What each value has that the one before had not, and what it has no more, in the order of their
/// text; then the last value.
fn changes(values: &[Value]) -> Vec<Value> {
    let fields = |value: &Value| {
        let mut fields = value.as_object().unwrap().clone();
        let since = fields.remove("since").unwrap_or_else(|| json!({}));
        fields.extend(since.as_object().unwrap().clone());
        fields
    };
    let mut before = serde_json::Map::new();
    let mut all = Vec::new();
    for value in values {
        let now = fields(value);
        let mut new = now.clone();
        new.retain(|field, value| before.get(field) != Some(value));
        let gone: Vec<_> = before
            .keys()
            .filter(|field| !now.contains_key(*field))
            .collect();
        all.push(json!({ "new": new, "gone": gone }));
        before = now;
    }
    all.sort_by_key(Value::to_string);
    all.push(before.into());
    all
}

/// All that the unit has said and recorded: each event, note and reply as often as it is there,
/// each request to another unit by its id, and each value that a document had, in order.
fn results(bus: &MemoryHub) -> Vec<(String, Value)> {
    let mut all = Vec::new();
    for m in bus.stored() {
        if m.by.as_deref() != Some("owner") || beside(&m.subject) {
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
    for (_, reply) in bus.replies() {
        if reply.body["id"] == "x-1" {
            let mut body = bare(&reply.body);
            // The one that answers can find the work done.
            body.as_object_mut().unwrap().remove("repeated");
            all.push(("reply".into(), body));
        }
    }
    let mut docs = std::collections::BTreeMap::<String, Vec<Value>>::new();
    for w in bus.writes() {
        // Of an input and an act on its way, which go once they are done, [`quiet`] sees the end.
        // A claim is the kit's, with an id of its own.
        let way = ["pending.", "doing.", "request-claim.", "override-claim."];
        let outcome = (w.name.strip_prefix("doc.owner."))
            .is_some_and(|name| !way.iter().any(|on| name.starts_with(on)));
        if outcome && !beside(&w.name) {
            docs.entry(w.name).or_default().push(bare(&w.value));
        }
    }
    for (name, mut values) in docs {
        // Whether a rule needs its tap and when it was set are written by two tasks, in no order.
        if name.starts_with("doc.owner.proposed.") {
            values = changes(&values);
        }
        all.push((name, values.into()));
    }
    all.sort_by_key(|(name, v)| (name.clone(), v.to_string()));
    all
}

/// What came and the unit's own events, as long as the hub has them to give.
fn unsettled(bus: &MemoryHub) -> Vec<Place> {
    let mut all = bus.stored();
    all.retain(|m| {
        let own = OWN.contains(&m.subject.as_str());
        let v: Value = serde_json::from_slice(&m.bytes).unwrap();
        let mut done = bus.events(&m.place).into_iter();
        (own || v["env"]["id"] == "x-1") && !done.any(|e| matches!(e, Ev::Ack | Ev::Term))
    });
    all.into_iter().map(|m| m.place).collect()
}

/// Once nothing is under way: what came and the unit's own events are settled, and no input or act
/// is left.
async fn quiet(fleet: &Fleet) {
    fleet.bus.until(|h| unsettled(h).is_empty()).await;
    let hub = fleet.owner();
    for left in ["doc.owner.pending.", "doc.owner.doing."] {
        let mut writes = hub.doc_watch_all(left).await.unwrap();
        while !hub.doc_keys(left).await.unwrap().is_empty() {
            writes.next().await.unwrap().unwrap();
        }
    }
}

/// What one instance alone makes of it, and where one of two can be held.
async fn alone(comes: Comes) -> (Vec<(String, Value)>, Vec<At>) {
    let scene = Scene::of(comes).await;
    let bus = scene.gate.fleet.bus.clone();
    let before = scene.pair.steps.all().len();
    let (_, asker) = scene.comes().await;
    if let Some(asker) = asker {
        assert_eq!(asker.await.unwrap().state, State::Done, "{comes:?}");
    }
    quiet(&scene.gate.fleet).await;
    scene.gate.up.stop().await.unwrap();
    let mut points: Vec<_> = scene.pair.steps.all().split_off(before);
    points.retain(|step| !beside(step.name.split_once(' ').unwrap().1));
    let passed = |n: usize| {
        let same = |step: &&Step| step.name == points[n].name;
        points[..n].iter().filter(same).count()
    };
    let at = (0..points.len()).map(|n| At::Step(points[n].name.clone(), passed(n)));
    let said = |subject: &&str| {
        let name = format!("publish {subject}");
        points.iter().any(|step| step.name == name)
    };
    let own = OWN.into_iter().filter(said).map(At::AcknowledgesOwn);
    let all = at.chain([At::Acknowledges]).chain(own).collect();
    (results(&bus), all)
}

/// One of two instances is held there, with both up since before the first write.
async fn both(comes: Comes, all: &[At], held: usize, then: Then, want: &[(String, Value)]) {
    let case = format!("{comes:?}, {:?}, {then:?}", all[held]);
    let scene = Scene::of(comes).await;
    let fleet = &scene.gate.fleet;
    let steps = &scene.pair.steps;
    // A stream has one count of its places, so the next one is known.
    let next = |stream: &str| {
        let mut stored = fleet.bus.stored();
        stored.retain(|m| m.place.stream == stream);
        let last = stored.iter().map(|m| m.place.seq).max();
        Place::new(stream, last.unwrap_or_default() + 1)
    };
    let request = scene.draft.kind.starts_with("req.");
    let own = next(if request { "REQ" } else { "EVT" });
    let acknowledges = |place: &Place| {
        let gate = fleet.bus.gate(&format!("ack:{place}"));
        Point::Acknowledges(gate, place.clone())
    };
    let hold = |at: &At| match at {
        At::Step(name, passed) => Point::Step(steps.hold(nth(name, *passed))),
        At::Acknowledges => acknowledges(&own),
        // Its place is known once it is about to go out.
        At::AcknowledgesOwn(subject) => {
            Point::Step(steps.hold(nth(&format!("publish {subject}"), 0)))
        }
    };
    // The first has it, and has written nothing yet, as the second comes up.
    let begins = hold(&all[0]);
    let gate = (held > 0).then(|| hold(&all[held]));
    let (place, asker) = scene.comes().await;
    assert_eq!(place, own, "{case}");
    begins.reached(steps).await;
    let second = scene.pair.start(fleet, 1, Tuning::default()).await;
    let mut gate = match gate {
        Some(gate) => {
            begins.open();
            gate
        }
        None => begins,
    };
    if let At::AcknowledgesOwn(subject) = &all[held] {
        gate.reached(steps).await;
        let place = next("EVT");
        let said = std::mem::replace(&mut gate, acknowledges(&place));
        said.open();
        gate.reached(steps).await;
        let mut stored = fleet.bus.stored().into_iter();
        assert!(stored.any(|m| m.place == place && m.subject == *subject));
    }
    // The second can have an event that came of it, and be the one that is held.
    let by = gate.reached(steps).await;
    let mut two = [Some(scene.gate.up), Some(second)];
    match then {
        Then::Ends => {
            two[by].take().unwrap().stop_unless(ready(())).await;
        }
        Then::IsLate => {
            for place in unsettled(&fleet.bus) {
                fleet.bus.redeliver(&place);
            }
        }
    }
    // Nothing tells the other of what the hub no longer has to give.
    fleet.clock.advance(Duration::seconds(60));
    if then == Then::IsLate {
        quiet(fleet).await;
        gate.open();
        if let Point::Step(step) = &gate {
            step.over().await;
        }
    }
    if let Some(asker) = asker {
        assert_eq!(asker.await.unwrap().state, State::Done, "{case}");
    }
    quiet(fleet).await;
    for up in two.into_iter().flatten() {
        up.stop().await.unwrap();
    }
    let (mut got, mut want) = (results(&fleet.bus), want.to_vec());
    if before_the_question(&all[held]) {
        (got, want) = (unanswered(got), unanswered(want));
    }
    let less = want.iter().filter(|one| !got.contains(one));
    let more = got.iter().filter(|one| !want.contains(one));
    let less: Vec<_> = less.map(|one| format!("- {one:?}")).collect();
    let more: Vec<_> = more.map(|one| format!("+ {one:?}")).collect();
    let differs = [less, more].concat().join("\n");
    assert!(got == want, "{case}:\n{differs}");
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
    a_wake_is_kept_once: Woken,
    a_wakes_message_opens_one_thread: WakeMessage,
    a_release_is_asked_once: ReleaseQuestion,
    an_answer_goes_out_once: Answer,
    a_message_goes_out_once: Message,
    a_conversation_starts_once: Start,
    a_decision_is_told_once: Decide,
    a_correction_is_told_once: Correct,
    a_strike_is_told_once: Strike,
    words_of_the_terminal_are_recorded_once: Record,
    a_conversation_closes_once: Close,
    the_end_of_a_note_is_recorded_once: NoteEnded,
    a_change_of_the_rules_is_recorded_once: RuleChanged,
    a_proposed_task_is_filed_once: ProposedTask,
    a_question_is_passed_on_once: ProposedPass,
    a_proposed_decision_is_told_once: ProposedDecision,
    a_tap_files_one_task: TapTask,
    a_tap_sets_a_rule_once: TapRule,
    a_card_is_declined_once: Decline,
    a_button_files_one_task: Button,
    a_landing_ends_once: Landed,
    a_refused_landing_ends_once: NotLanded,
    a_roll_ends_once: Rolled,
    a_roll_that_went_back_ends_once: RolledBack,
    an_old_thread_comes_in_once: Import,
    an_override_closes_once: Override,
}

/// Two instances over the unit of `gate`, whose own one ends.
async fn two(gate: &mut Gate, tuning: Tuning) -> (Pair, Running) {
    let pair = Pair::new();
    pair.only(0);
    let first = pair.start(&gate.fleet, 0, tuning).await;
    let second = pair.start(&gate.fleet, 1, tuning).await;
    let own = std::mem::replace(&mut gate.up, first);
    own.stop().await.unwrap();
    (pair, second)
}

/// A search finds what another instance recorded, in a thread that is there and in a new one.
#[tokio::test]
async fn a_search_finds_the_words_that_the_other_took() {
    let mut gate = Gate::new().await;
    let (pair, second) = two(&mut gate, Tuning::default()).await;
    let (fleet, pair) = (&gate.fleet, &pair);
    let c = gate.thread.clone();
    let finds = |id: &'static str, words: &'static str| async move {
        pair.only(0);
        let body = json!({ "words": words });
        let reply = fleet.request("console", "req.owner.find", id, body).await;
        let value = reply.value.unwrap();
        let all = value["threads"].as_array().unwrap().iter();
        all.map(|t| t["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert!(finds("f-1", "heliotrope").await.is_empty());
    pair.only(1);
    fleet.said("r-2", say(&c, "Heliotrope, please.")).await;
    assert_eq!(finds("f-2", "heliotrope").await, [c.as_str()]);
    pair.only(1);
    let new = fleet.said("r-3", start("Vermilion")).await;
    assert_eq!(finds("f-3", "vermilion").await, [new]);
    second.stop().await.unwrap();
}

const COUNT: &str = "put doc.owner.acts";

/// What each count said that the hub took: the cards declined, and those taken.
fn counts(bus: &MemoryHub) -> Vec<(u64, u64)> {
    let mut all = bus.writes();
    all.retain(|w| w.name == "doc.owner.acts" && w.value["rows"][0].is_object());
    let row = |w: &memory::Write| w.value["rows"][0].clone();
    let n = |v: &Value| v.as_u64().unwrap();
    all.iter()
        .map(row)
        .map(|row| (n(&row["declined"]), n(&row["unchanged"])))
        .collect()
}

/// The cards that another instance took are counted, though it ended before it did that.
#[tokio::test]
async fn the_cards_that_the_other_took_are_counted() {
    let mut gate = Gate::new().await;
    for id in ["p-1", "p-2"] {
        gate.proposes(task(id)).await;
    }
    let (pair, mut second) = two(&mut gate, Tuning::default()).await;
    let no = json!({ "session": "ses-1" });
    for (n, id) in [(1, "p-1"), (2, "p-2")] {
        pair.only(1);
        let held = pair.steps.hold(|step| step.name == COUNT);
        gate.taps("console", &format!("t-{n}"), "decline", id, no.clone())
            .await;
        assert_eq!(held.reached().await, 1);
        second.stop_unless(ready(())).await;
        gate.fleet.clock.advance(Duration::seconds(60));
        let last = (n, 0);
        let counted = |h: &MemoryHub| counts(h).last() == Some(&last);
        gate.fleet.bus.until(counted).await;
        second = pair.start(&gate.fleet, 1, Tuning::default()).await;
    }
    second.stop().await.unwrap();
}

/// Two count at once: the one that read the cards first does not write over the later count, also
/// where that one found what the document says already.
#[tokio::test]
async fn an_older_count_is_not_written_over_a_newer_one() {
    let no = json!({ "session": "ses-1" });
    for (cards, last) in [(20, (2, 1)), (1, (1, 0))] {
        let mut gate = Gate::new().await;
        gate.forge(filed);
        for id in ["p-1", "p-2", "p-3"] {
            gate.proposes(task(id)).await;
        }
        let tuning = Tuning {
            acts_cards: cards,
            ..Tuning::default()
        };
        let (pair, second) = two(&mut gate, tuning).await;
        let bus = gate.fleet.bus.clone();
        gate.taps("console", "t-1", "decline", "p-1", no.clone())
            .await;
        bus.until(|h| counts(h).last() == Some(&(1, 0))).await;
        // The first has counted the card that was taken, and is held before it writes that.
        let taken = |step: &Step| step.name == COUNT && step.value["rows"][0]["unchanged"] == 1;
        let held = pair.steps.hold(taken);
        gate.accepts("t-2", "p-2").await;
        assert_eq!(held.reached().await, 0);
        pair.only(1);
        gate.taps("console", "t-3", "decline", "p-3", no.clone())
            .await;
        let counted = |step: &Step| step.by == 1 && step.name == COUNT && step.done == Some(true);
        let newer = |step: &Step| {
            let row = &step.value["rows"][0];
            counted(step)
                && (&row["declined"], &row["unchanged"]) == (&json!(last.0), &json!(last.1))
        };
        pair.steps.until(|all| all.iter().any(newer)).await;
        held.open();
        // Its write is over, and the hub did not take it.
        assert!(!held.over().await, "{cards}");
        gate.up.stop().await.unwrap();
        second.stop().await.unwrap();
        let counts = counts(&bus);
        assert_eq!(counts.last(), Some(&last), "{cards}: {counts:?}");
        assert!(!counts.contains(&(1, 1)), "{cards}: {counts:?}");
    }
}

/// The first is held as it writes down when a rule was set. The hub gives nothing later before that
/// event is settled, so the second writes it down, and then hears that the rule was taken back.
#[tokio::test]
async fn a_rule_that_the_other_heard_of_is_taken_back() {
    let mut gate = Gate::ruled("tap").await;
    gate.rules();
    gate.proposes(set("p-1", "tasks_in_hand", json!(8))).await;
    let (pair, second) = two(&mut gate, Tuning::default()).await;
    let held = pair
        .steps
        .hold(|step| step.value["since"]["set"].is_object());
    gate.taps_on("t-1", "p-1", json!(6)).await;
    assert_eq!(held.reached().await, 0);
    let bus = gate.fleet.bus.clone();
    let changed = |h: &MemoryHub| {
        let mut all = h.stored().into_iter();
        all.rfind(|m| m.subject == "evt.rules.changed").unwrap()
    };
    let set = changed(&bus).place;
    pair.only(1);
    bus.redeliver(&set);
    bus.until(|h| h.events(&set).contains(&Ev::Ack)).await;

    gate.changes("tasks_in_hand", json!(6)).await;
    let rules = gate.fleet.owner().doc_get(RULES).await.unwrap().unwrap();
    let mut back = rule("c-ffffffff", json!(["tasks_in_hand"]));
    back["revision"] = json!(rules.revision);
    back["stamp"] = json!(utc_stamp(gate.fleet.clock.now()));
    let back = Draft::new("evt.rules.changed", back).id("x-1");
    bus.connect("rules").publish(back).await.unwrap();
    bus.until(|h| h.events(&changed(h).place).contains(&Ev::Ack))
        .await;
    held.open();
    assert!(!held.over().await);
    gate.up.stop().await.unwrap();
    second.stop().await.unwrap();
    let name = format!("doc.owner.proposed.{}.p-1", gate.thread);
    let card = gate.fleet.owner().doc_get(&name).await.unwrap().unwrap();
    assert!(card.value["since"]["undone"].is_string(), "{}", card.value);
}

/// The first ends before its question whether a rule needed the tap goes out, and the change is made.
/// The other asks it of later rules, where the same change needs one. That says nothing of the first,
/// also where the hub has one time for the change and for that reply.
#[tokio::test]
async fn an_answer_of_later_rules_is_not_taken() {
    for same_time in [true, false] {
        let mut gate = Gate::ruled("tap").await;
        let account = |host: &str, workers: u64| json!({ "host": host, "workers": workers });
        gate.changes("accounts", json!({ "a": account("host-a", 1) }))
            .await;
        gate.rules();
        gate.proposes(set("p-1", "accounts.a", account("host-a", 2)))
            .await;
        let (pair, mut second) = two(&mut gate, Tuning::default()).await;
        let held = pair.steps.hold(nth("ask req.rules.set", 0));
        gate.taps_on("t-1", "p-1", account("host-a", 1)).await;
        assert_eq!(held.reached().await, 0);
        gate.becomes("p-1", "done").await;
        gate.changes("accounts.a", account("host-b", 2)).await;
        pair.only(1);
        gate.up.stop_unless(ready(())).await;
        if same_time {
            // A start looks at what is left at once.
            second.stop().await.unwrap();
            second = pair.start(&gate.fleet, 1, Tuning::default()).await;
        } else {
            gate.fleet.clock.advance(Duration::seconds(60));
        }
        quiet(&gate.fleet).await;
        second.stop().await.unwrap();

        let bus = &gate.fleet.bus;
        let mut replies = bus.replies().into_iter();
        let refused = replies.find(|(_, reply)| reply.body["value"]["needs"] == "tap");
        let changed = bus.writes().into_iter().rfind(|w| w.name == RULES).unwrap();
        let at = refused.unwrap().1.accepted_at().unwrap();
        assert_eq!(at == changed.created, same_time);
        let name = format!("doc.owner.proposed.{}.p-1", gate.thread);
        let card = gate.fleet.owner().doc_get(&name).await.unwrap().unwrap();
        assert!(card.value["since"]["free"].is_null(), "{}", card.value);
    }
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
    // Both are up before the first writes that down.
    let (pair, second) = two(&mut gate, Tuning::default()).await;
    let kind = "evt.deploy.rolled";
    gate.tells("deploy", kind, None, rolled("host-a", &new))
        .await;
    pair.only(1);
    let first = std::mem::replace(&mut gate.up, second);
    first.stop().await.unwrap();
    gate.tells("deploy", kind, None, rolled("host-a", &old))
        .await;
    let name = format!("doc.owner.proposed.{}.p-1", gate.thread);
    let card = gate.fleet.owner().doc_get(&name).await.unwrap().unwrap();
    assert!(card.value["since"]["undone"].is_string(), "{}", card.value);
}

/// The first said `accepted` and ended before it was done: the hub has nothing more to give, and
/// the second goes on with it in its own time.
#[tokio::test]
async fn an_accepted_answer_is_finished_by_the_other() {
    for (name, after) in unfinished() {
        let (fleet, up) = cut_at(&name, after).await;
        let pair = Pair::new();
        pair.only(0);
        let first = pair.start(&fleet, 0, Tuning::default()).await;
        let second = pair.start(&fleet, 1, Tuning::default()).await;
        up.stop().await.unwrap();
        let reply = fleet.owner_says("console", "r-1", accept(Q)).await;
        assert_eq!(reply.state, State::Accepted, "{name}");
        first.stop().await.unwrap();
        pair.only(1);
        fleet.clock.advance(Duration::seconds(60));
        quiet(&fleet).await;
        second.stop().await.unwrap();
        answered_once(&fleet, &name).await;
    }
}

/// A request that came too late was refused. The same id asked again, while that refusal is still
/// there, is done once, wherever the first of the two is as the other is given it too. The refusal
/// stays: it is what the hub gives the asker, who finds it there.
#[tokio::test]
async fn a_request_that_was_late_is_done_once_when_it_is_asked_again() {
    for (replied, then) in [
        (false, Then::Ends),
        (false, Then::IsLate),
        (true, Then::Ends),
        (true, Then::IsLate),
    ] {
        let case = format!("replied: {replied}, {then:?}");
        let mut gate = Gate::new().await;
        let (pair, second) = two(&mut gate, Tuning::default()).await;
        let bus = gate.fleet.bus.clone();
        let now = gate.fleet.clock.now();
        // The hub in memory would give the later one a subject of its own, which NATS does not.
        let asks = |until| {
            let env = json!({ "id": "r-9", "kind": "req.owner.answer", "v": 1,
                "sender": "console", "time": utc_stamp(now), "until": utc_stamp(until),
                "reply": "_INBOX.console.r-9" });
            let msg = json!({ "env": env, "body": say(&gate.thread, "And now?") });
            bus.inject("req.owner.answer", msg.to_string().into_bytes())
        };
        let states = |h: &MemoryHub| {
            let mut all = h.replies();
            all.retain(|(subject, _)| subject == "_INBOX.console.r-9");
            let state = |(_, m): &(String, Message)| Reply::of(&m.body).unwrap().1.state;
            all.iter().map(state).collect::<Vec<_>>()
        };
        let late = asks(now - Duration::minutes(1));
        bus.until(|h| h.events(&late).contains(&Ev::Ack)).await;
        assert_eq!(states(&bus), [State::Refused], "{case}");

        let place = Place::new("REQ", late.seq + 1);
        let held = match replied {
            false => Point::Step(pair.steps.hold(nth("reply r-9", 0))),
            true => {
                let ack = bus.gate(&format!("ack:{place}"));
                Point::Acknowledges(ack, place.clone())
            }
        };
        assert_eq!(asks(now + Duration::hours(1)), place);
        assert_eq!(held.reached(&pair.steps).await, 0, "{case}");
        pair.only(1);
        let mut first = Some(gate.up);
        match then {
            Then::Ends => drop(first.take().unwrap().stop_unless(ready(())).await),
            Then::IsLate => bus.redeliver(&place),
        }
        bus.until(|h| h.events(&place).contains(&Ev::Ack)).await;
        assert_eq!(states(&bus), [State::Refused], "{case}");
        held.open();
        if let Some(first) = first {
            if let Point::Step(step) = &held {
                assert!(step.over().await, "{case}");
            }
            first.stop().await.unwrap();
        }
        second.stop().await.unwrap();
        assert_eq!(states(&bus), [State::Refused], "{case}");
        let texts = gate.fleet.texts(&gate.thread).await;
        let said = texts.iter().filter(|text| *text == "And now?");
        assert_eq!(said.count(), 1, "{case}");
    }
}
