//! Two bridges on two hosts, and the place document of a standing role (hgl-ai#7336). The
//! program of `roles` is not there, so each turn ends at once and starts no process: what
//! counts is where a turn starts, and how often. A move while a turn runs is of the
//! integration tier.
use super::*;

pub(super) const PLACE: &str = "doc.coordinator.place.desk";
const SECOND: &str = "second";

/// The rules of a desk at `login` on the first host, with `other` on the second.
fn two_hosts(role: &str) -> Value {
    let mut rules = rules(json!([]));
    rules["accounts"]["other"] = json!({"host":SECOND,"user":own(),"runtime":"claude"});
    rules["models"]["model-b"] = json!({"family":"claude"});
    rules["seat"][0]["role"] = json!(role);
    rules["seat"][0]["then"] = json!([{"account":"other","model":"model-b"}]);
    rules
}

pub(super) fn first_place() -> Value {
    json!({"account":"login","model":"model-a","host":PLAYED_HOST})
}

pub(super) fn second_place() -> Value {
    json!({"account":"other","model":"model-b","effort":"high","host":SECOND})
}

pub(super) fn at(number: u64, place: Value) -> Value {
    json!({"seat":"desk","role":"designer","number":number,"place":place,"cause":"margin",
        "reason":"all week is 77% used, stop 80%","since":"20261219T120000Z","rules":1})
}

/// The same with no room anywhere.
fn full(number: u64, place: Value) -> Value {
    let mut value = at(number, place);
    value["wait"] = json!(1);
    value["waits"] = json!({"since":"20261219T120000Z","reason":"both are spent",
        "first":{"account":"other","model":"model-b","until":"20261219T160000Z"}});
    value
}

/// The coordinator writes the desk's place.
pub(super) async fn put(p: &Player, value: Value) {
    let hub = p.connect("coordinator");
    match hub.doc_get(PLACE).await.unwrap() {
        Some(doc) => hub.doc_update(PLACE, value, doc.revision).await.unwrap(),
        None => hub.doc_create(PLACE, value).await.unwrap(),
    };
}

struct Two {
    h: H,
    running: Vec<Running>,
}

impl Two {
    async fn new(role: &str) -> Self {
        let mut h = H::new(json!([])).await;
        h.change(two_hosts(role)).await;
        h.opts.roles = h.opts.data_dir.join("no-roles");
        Self {
            h,
            running: Vec::new(),
        }
    }

    async fn start(&mut self, host: &str) {
        let mut opts = on(&self.h.opts, host);
        opts.data_dir.push(host);
        let hub = self.h.p.connect(&format!("bridge.{host}"));
        let bridge = Bridge::start(hub, opts, self.h.p.clock.now(), None);
        self.running.push(bridge.await.unwrap());
    }

    /// Both bridges, once the desk is served on `host`.
    async fn both(role: &str, place: Option<Value>, host: &str) -> Self {
        Self::with(two_hosts(role), role, place, host).await
    }

    async fn with(rules: Value, role: &str, place: Option<Value>, host: &str) -> Self {
        let mut two = Self::new(role).await;
        two.h.change(rules).await;
        if let Some(place) = place {
            put(&two.h.p, place).await;
        }
        two.start(PLAYED_HOST).await;
        two.start(SECOND).await;
        let has = |hub: &MemoryHub| holder(hub).as_deref() == Some(host);
        two.h.p.hub.until(has).await;
        two
    }

    /// Wait for a write of the topic that `ready` takes.
    async fn topic(&self, ready: impl Fn(&Value) -> bool) {
        let wrote = |hub: &MemoryHub| {
            let writes = hub.writes();
            let last = writes.iter().rev().find(|w| w.name == TOPIC);
            last.is_some_and(|w| ready(&w.value))
        };
        self.h.p.hub.until(wrote).await;
    }

    /// Both bridges have a beat.
    fn beat(&self) {
        self.h.p.clock.advance(chrono::Duration::seconds(31));
    }

    /// The host that has the desk lets it go for the move, and `to` has it by its next beat.
    async fn moved(&self, from: &str, to: &str) {
        let left = |hub: &MemoryHub| holder(hub).as_deref() != Some(from);
        self.h.p.hub.until(left).await;
        self.beat();
        let has = |hub: &MemoryHub| holder(hub).as_deref() == Some(to);
        self.h.p.hub.until(has).await;
    }

    /// The note has had its turn, and that has its end.
    async fn ran(&self, id: &str) {
        let ended = |hub: &MemoryHub| ends(hub).iter().any(|end| end.0 == id);
        self.h.p.hub.until(ended).await;
    }

    async fn stop(mut self) {
        for running in self.running.drain(..) {
            running.stop().await.unwrap();
        }
        self.h.check();
    }
}

/// The host whose lease the desk's document has.
fn holder(hub: &MemoryHub) -> Option<String> {
    let writes = hub.writes();
    let last = writes.iter().rev().find(|w| w.name == SEAT)?;
    last.value["serving"].as_str().map(str::to_owned)
}

/// Each turn that has ended: its note, and the host.
fn ends(hub: &MemoryHub) -> Vec<(String, String)> {
    stated(hub, |phase| phase != "started")
}

/// Each turn whose start is stated: its note, and the host.
fn starts(hub: &MemoryHub) -> Vec<(String, String)> {
    stated(hub, |phase| phase == "started")
}

fn stated(hub: &MemoryHub, of: impl Fn(&Value) -> bool) -> Vec<(String, String)> {
    let turns = messages(hub, "evt.bridge.turn").into_iter();
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    turns
        .filter(|turn| of(&turn.body["phase"]))
        .map(|turn| (text(&turn.body["notes"][0]["id"]), text(&turn.body["host"])))
        .collect()
}

fn turns(rows: &[(&str, &str)]) -> Vec<(String, String)> {
    let own = |(note, host): &(&str, &str)| ((*note).to_owned(), (*host).to_owned());
    rows.iter().map(own).collect()
}

/// The role goes to the other host and comes back, and each note has its turn where the role
/// is then. The controller is moved as any other role.
#[tokio::test(start_paused = true)]
async fn a_role_moves_to_another_host_and_back() {
    let _tree = scope::shared(&contracts(), false);
    for role in ["designer", "controller"] {
        let two = Two::both(role, Some(at(1, first_place())), PLAYED_HOST).await;
        two.h.send("one").await;
        two.ran("one").await;
        put(&two.h.p, at(2, second_place())).await;
        two.moved(PLAYED_HOST, SECOND).await;
        two.h.send("two").await;
        two.ran("two").await;
        let seats = two.h.events("evt.bridge.seat");
        let there = seats.iter().rfind(|e| e.body["host"] == SECOND).unwrap();
        for (key, value) in [
            ("account", "other"),
            ("model", "model-b"),
            ("family", "claude"),
            ("runtime", "claude"),
            ("effort", "high"),
        ] {
            assert_eq!(there.body[key], value, "{role}: {key}");
        }
        put(&two.h.p, at(3, first_place())).await;
        two.moved(SECOND, PLAYED_HOST).await;
        two.h.send("three").await;
        two.ran("three").await;
        let expected = [
            ("one", PLAYED_HOST),
            ("two", SECOND),
            ("three", PLAYED_HOST),
        ];
        assert_eq!(ends(&two.h.p.hub), turns(&expected), "{role}");
        two.stop().await;
    }
}

/// No turn starts while the role waits, also where a `deliver` names the note. The note
/// that the first bridge had in hand is done once, at the new place.
#[tokio::test(start_paused = true)]
async fn a_note_that_waits_for_room_is_done_once_at_the_new_place() {
    let two = Two::both("designer", Some(full(1, first_place())), PLAYED_HOST).await;
    two.h.send("waits").await;
    two.h.state("held", Some(1)).await;
    let held = two.h.events("evt.bridge.seat").pop().unwrap();
    let why = held.body["held"]["reason"].as_str().unwrap();
    assert!(why.contains("both are spent"), "{why}");
    assert!(why.contains("model-b@other at 20261219T160000Z"), "{why}");
    let operator = two.h.p.connect("operator");
    let deliver = json!({"way":"deliver","item":{"id":"waits","at":"none"},"reason":"now"});
    let until = two.h.p.clock.now() + chrono::Duration::hours(1);
    let deliver = Draft::new("req.bridge.override", deliver);
    let asked = tokio::spawn(async move { operator.request(deliver, until).await.unwrap() });
    // It stands in the note's document, and waits for the turn.
    let stands = |w: &kit::hub::memory::Write| {
        w.name == "doc.bridge.note.waits" && w.value["overrides"][0]["way"] == "deliver"
    };
    let hub = &two.h.p.hub;
    hub.until(|hub| hub.writes().iter().any(stands)).await;
    // Two beats of the bridge that has the desk look at the note again. The third one's
    // refresh of the seat comes after them.
    let refreshes = |hub: &MemoryHub| hub.writes().iter().filter(|w| w.name == SEAT).count();
    for _ in 0..3 {
        let before = refreshes(hub);
        two.beat();
        hub.until(|hub| refreshes(hub) > before).await;
    }
    assert!(two.h.events("evt.bridge.turn").is_empty());
    put(&two.h.p, at(2, second_place())).await;
    two.moved(PLAYED_HOST, SECOND).await;
    two.ran("waits").await;
    let kit::Answer::Reply(reply) = asked.await.unwrap() else {
        panic!("no answer")
    };
    assert_eq!(reply.body["state"], "done", "{}", reply.body);
    two.h.send("next").await;
    two.ran("next").await;
    let expected = [("waits", SECOND), ("next", SECOND)];
    assert_eq!(ends(&two.h.p.hub), turns(&expected));
    two.stop().await;
}

/// The role moves after its turn is written and before that is looked at again: the turn is
/// taken back, and the note has it at the new place.
#[tokio::test(start_paused = true)]
async fn a_move_during_a_start_takes_the_turn_back() {
    let two = Two::both("designer", Some(at(1, first_place())), PLAYED_HOST).await;
    let wrote = two.h.p.hub.gate(&format!("wrote:{SEAT}"));
    two.h.send("raced").await;
    wrote.reached().await;
    assert_eq!(two.h.record().await["turn"]["notes"], json!(["raced"]));
    put(&two.h.p, at(2, second_place())).await;
    wrote.open();
    two.moved(PLAYED_HOST, SECOND).await;
    two.ran("raced").await;
    assert_eq!(ends(&two.h.p.hub), turns(&[("raced", SECOND)]));
    two.stop().await;
}

/// With no document the row says where: a coordinator from before the documents changes
/// nothing. The first document goes before the row, and without it the row says it again.
#[tokio::test(start_paused = true)]
async fn without_a_document_the_row_says_where() {
    let two = Two::both("designer", None, PLAYED_HOST).await;
    two.h.send("row").await;
    two.ran("row").await;
    put(&two.h.p, at(1, second_place())).await;
    two.moved(PLAYED_HOST, SECOND).await;
    let hub = two.h.p.connect("coordinator");
    let doc = hub.doc_get(PLACE).await.unwrap().unwrap();
    hub.doc_delete(PLACE, doc.revision).await.unwrap();
    two.moved(SECOND, PLAYED_HOST).await;
    two.h.send("again").await;
    two.ran("again").await;
    let expected = [("row", PLAYED_HOST), ("again", PLAYED_HOST)];
    assert_eq!(ends(&two.h.p.hub), turns(&expected));
    two.stop().await;
}

/// A document that cannot be gone by moves nobody and starts nothing. The next one does.
#[tokio::test(start_paused = true)]
async fn a_document_with_a_lower_number_or_no_place_starts_nothing() {
    let _tree = scope::shared(&contracts(), false);
    let mut broken = at(3, second_place());
    broken.as_object_mut().unwrap().remove("place");
    for (bad, why) in [
        (at(1, second_place()), "number 1 after 2"),
        (broken, "contract"),
    ] {
        let two = Two::both("designer", Some(at(2, first_place())), PLAYED_HOST).await;
        put(&two.h.p, bad).await;
        two.h.send("later").await;
        two.h.state("held", Some(1)).await;
        let held = two.h.events("evt.bridge.seat").pop().unwrap();
        let reason = held.body["held"]["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
        assert!(two.h.events("evt.bridge.turn").is_empty());
        put(&two.h.p, at(4, second_place())).await;
        two.moved(PLAYED_HOST, SECOND).await;
        two.ran("later").await;
        assert_eq!(ends(&two.h.p.hub), turns(&[("later", SECOND)]));
        two.stop().await;
    }
}

/// The close of a topic waits to run again as the role moves. It runs at the new place,
/// under a new binding of the topic, on this host or on the other: the topic takes no
/// other note before it.
#[tokio::test(start_paused = true)]
async fn a_close_that_waits_runs_again_at_the_new_place() {
    let _tree = scope::shared(&contracts(), false);
    let same_host = json!({"account":"login","model":"model-b","host":PLAYED_HOST});
    for place in [same_host, second_place()] {
        let mut rules = two_hosts("designer");
        rules["context"] = json!({"distil":["designer"]});
        let first = Some(at(1, first_place()));
        let two = Two::with(rules, "designer", first, PLAYED_HOST).await;
        two.h.send_task("open").await;
        two.ran("open").await;
        // With no program its turn never gets to the close.
        let closed = Draft::new("note.closed", json!({"text":"Closed"}));
        let closed = closed.id("closed").about(demo());
        let hub = two.h.p.connect("coordinator");
        hub.send_note("desk", closed).await.unwrap();
        two.topic(|topic| topic["closing"].is_object()).await;
        put(&two.h.p, at(2, place.clone())).await;
        if place["host"] == SECOND {
            two.moved(PLAYED_HOST, SECOND).await;
        } else {
            two.beat();
        }
        let again = |topic: &Value| topic["turns"].as_array().is_some_and(|t| t.len() == 3);
        two.topic(again).await;
        let topic = two.h.doc(TOPIC).await;
        let bound = &topic["bindings"][1];
        for key in ["host", "account", "model"] {
            assert_eq!(bound[key], place[key], "{key}");
        }
        let turn = &topic["turns"][2]["body"];
        assert_eq!(turn["binding"], bound["number"]);
        assert_eq!(turn["host"], place["host"]);
        two.stop().await;
    }
}

/// The example `name` of the coordinator's note of a failure of main, sent to the desk.
async fn main_failed(two: &Two, name: &str) -> (String, kit::hub::SendReceipt) {
    let file = format!("roles/note.main-failure.v1.examples/ok/{name}.json");
    let note = std::fs::read(contracts().join(file)).unwrap();
    let note: Value = serde_json::from_slice(&note).unwrap();
    let id = note["env"]["id"].as_str().unwrap().to_owned();
    let draft = Draft::new("note.main-failure", note["body"].clone())
        .id(id.as_str())
        .about(serde_json::from_value(note["env"]["about"].clone()).unwrap());
    let hub = two.h.p.connect("coordinator");
    (id, hub.send_note("desk", draft).await.unwrap())
}

/// The coordinator sends the note of a failure of main again where its acknowledgement was
/// lost and NOTE has dropped the first copy since (hgl-ai#8024). The note's document keeps
/// the end, so the controller has no second turn, also where it has moved meanwhile.
#[tokio::test(start_paused = true)]
async fn a_failure_of_main_that_comes_again_has_no_second_turn() {
    let mut two = Two::both("controller", Some(at(1, first_place())), PLAYED_HOST).await;
    let hub = two.h.p.hub.clone();
    let acked = async |place: &Place| {
        hub.until(|hub| hub.events(place).contains(&Ev::Ack)).await;
    };
    let (id, first) = main_failed(&two, "tests").await;
    two.ran(&id).await;
    acked(&first.place).await;
    let key = format!("doc.bridge.note.{id}");
    let end = two.h.doc(&key).await["end"].clone();
    assert_eq!(end["kind"], "turn");
    for running in two.running.drain(..) {
        running.stop().await.unwrap();
    }

    // Past the window in which the hub itself knows the id.
    hub.remove(&first.place);
    two.h.p.clock.advance(chrono::Duration::hours(25));
    put(&two.h.p, at(2, second_place())).await;
    two.start(PLAYED_HOST).await;
    two.start(SECOND).await;
    hub.until(|hub| holder(hub).as_deref() == Some(SECOND))
        .await;
    let (again, second) = main_failed(&two, "tests").await;
    assert_eq!(again, id);
    assert!(!second.duplicate);
    acked(&second.place).await;
    assert_eq!(two.h.doc(&key).await["end"], end);

    // The next failure has its turn there, so the seat did look past the copy.
    let (next, third) = main_failed(&two, "build").await;
    two.ran(&next).await;
    acked(&third.place).await;
    let expected = [(id.as_str(), PLAYED_HOST), (next.as_str(), SECOND)];
    assert_eq!(starts(&hub), turns(&expected));
    assert_eq!(ends(&hub), turns(&expected));
    for turn in two.h.events("evt.bridge.turn") {
        assert!(turn.body.get("task").is_none(), "{}", turn.body);
    }
    let own = two.h.record().await;
    assert!(own["topics"].as_array().is_none_or(Vec::is_empty), "{own}");
    two.stop().await;
}
