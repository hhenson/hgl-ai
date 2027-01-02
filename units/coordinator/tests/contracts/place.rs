//! Where the standing roles serve (#7216): the watcher moves them on the virtual clock,
//! and the operator and the controller have their say.
use super::*;
use hgl_ai_coordinator::{Tuning, place, step};
use hgl_ai_kit::{
    State,
    clock::utc_stamp,
    command,
    hub::memory::MemoryHub,
    way::{Changed, Override, WayOutcome},
};

const ARCHITECT: &str = "doc.coordinator.place.architect";
const CONTROLLER: &str = "doc.coordinator.place.controller";
const OPUS: &str = "claude-opus-5-5";
const GPT: &str = "gpt-6.2-sol";
/// The accounts and the documents of their readings.
const A: (&str, &str) = ("claude-a", "doc.usage.account.claude.000000000000");
const B: (&str, &str) = ("claude-b", "doc.usage.account.claude.000000000001");
const C: (&str, &str) = ("codex-b", "doc.usage.account.codex.000000000002");

fn seconds(n: i64) -> chrono::Duration {
    chrono::Duration::seconds(n)
}

struct Rig {
    p: Player,
    unit: UnitToml,
    ctx: Ctx,
    watching: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Rig {
    /// The architect has three places and the controller two. Each window is a tenth used,
    /// and the rules stop the week at 80.
    async fn new() -> Self {
        let (p, unit, ctx, _) = setup().await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["dispatch_hold"]["holds"] = json!([]);
            for a in r["accounts"].as_object_mut().unwrap().values_mut() {
                a["workers"] = json!(9);
                a.as_object_mut().unwrap().remove("models");
            }
            let guard = |(login, key): (&str, &str), model: &str| {
                let mut parts = key.rsplit('.');
                let (account, runtime) = (parts.next().unwrap(), parts.next().unwrap());
                json!({"runtime":runtime,"profile":login,"model":model,"account":account,
                    "max_age_s":86400,"limits":[{"scope":"all","window":"5h"},
                        {"scope":"all","window":"week","stop_at_pct":80}]})
            };
            r["usage_dispatch"] = json!({"reservations":[],"guards":{
                "a":guard(A, OPUS),"b":guard(B, OPUS),"c":guard(C, GPT)}});
            r["standing"] = json!({"leave_pct":5,"return_pct":20});
            r["seat"] = json!([
                {"name":"architect","role":"architect","account":A.0,"model":OPUS,
                    "effort":"high","then":[{"account":B.0,"model":OPUS,"effort":"high"},
                        {"account":C.0,"model":GPT}]},
                {"name":"controller","role":"controller","account":C.0,"model":GPT,
                    "then":[{"account":B.0,"model":OPUS,"effort":"medium"}]},
            ]);
        })
        .await;
        let mut rig = Self {
            p,
            unit,
            ctx,
            watching: None,
        };
        for account in [A, B, C] {
            rig.used(account, 10.0, 10.0, None).await;
        }
        rig.start();
        rig.p.hub.until(|hub| numbered(hub, CONTROLLER, 1)).await;
        rig.looked(async {}).await;
        rig
    }

    fn start(&mut self) {
        let hub = self.ctx.hub.clone();
        self.watching = Some(tokio::spawn(async move {
            match place::watch_places(hub, Live::default(), Default::default()).await {}
        }));
    }

    fn stop(&mut self) {
        if let Some(watching) = self.watching.take() {
            watching.abort();
        }
    }

    /// A new reading: what is used of both windows, and when the short one resets.
    async fn used(&self, (_, key): (&str, &str), five: f64, week: f64, resets: Option<i64>) {
        let now = self.ctx.hub.clock().now();
        revise(&self.p, "usage", key, |r| {
            r["observed_at"] = json!(utc_stamp(now));
            r["collected_at"] = json!(utc_stamp(now));
            r["buckets"] = json!([{"scope":"all","window":"5h","used_pct":five},
                {"scope":"all","window":"week","used_pct":week}]);
            if let Some(after) = resets {
                r["buckets"][0]["resets_at"] = json!(utc_stamp(now + seconds(after)));
            }
        })
        .await;
    }

    async fn rules(&self, edit: impl FnOnce(&mut Value)) {
        revise(&self.p, "rules", "doc.rules.rules", edit).await;
    }

    /// Hold the watcher where it has just read the architect's document.
    async fn next_look(&self, change: impl Future<Output = ()>) {
        let gate = self.p.hub.gate(&format!("get:{ARCHITECT}"));
        change.await;
        // Each look follows a change, so make one that says nothing new.
        revise(&self.p, "usage", A.1, |r| {
            let age = r["source_age_s"].as_u64().unwrap();
            r["source_age_s"] = json!(age + 1);
        })
        .await;
        self.p.clock.advance(seconds(5));
        gate.reached().await;
        gate.open();
    }

    /// The change is made, and a look that saw it is over with all that it wrote: the
    /// watcher has come to the one after it.
    async fn looked(&self, change: impl Future<Output = ()>) {
        self.next_look(change).await;
        self.next_look(async {}).await;
    }

    async fn doc(&self, key: &str) -> Value {
        self.ctx.hub.doc_get(key).await.unwrap().unwrap().value
    }

    async fn revision(&self, key: &str) -> u64 {
        let doc = self.ctx.hub.doc_get(key).await.unwrap().unwrap();
        doc.revision.0
    }

    /// The account, the number and the cause of a role's place.
    async fn at(&self, key: &str) -> (String, u64, String) {
        let doc = self.doc(key).await;
        let text = |v: &Value| v.as_str().unwrap().to_owned();
        let number = doc["number"].as_u64().unwrap();
        (text(&doc["place"]["account"]), number, text(&doc["cause"]))
    }

    fn sent(&self, kind: &str) -> Vec<Message> {
        let all = self.p.hub.stored().into_iter().map(|s| s.decode().unwrap());
        all.filter(|m| m.env.kind == kind).collect()
    }

    fn ids(&self, kind: &str) -> Vec<String> {
        self.sent(kind).into_iter().map(|m| m.env.id).collect()
    }

    /// What it wrote and published holds to the contracts.
    fn clean(mut self) {
        self.stop();
        let unit = self.unit.clone();
        assert_eq!(self.p.check_published(&unit), Vec::<String>::new());
    }

    async fn way(&self, m: &Message) -> WayOutcome {
        let ov: Override = serde_json::from_value(m.body.clone()).unwrap();
        let outcome = dispatch().way_or_later(&self.ctx, m, &ov).await;
        outcome.expect("an outcome")
    }
}

/// Whether this move of the role is written.
fn numbered(hub: &MemoryHub, key: &str, number: u64) -> bool {
    let mut writes = hub.writes().into_iter().filter(|w| w.name == key);
    writes.any(|w| w.value["number"] == number)
}

fn is(account: &str, number: u64, cause: &str) -> (String, u64, String) {
    (account.into(), number, cause.into())
}

fn request(id: &str, body: Value) -> Message {
    let e = json!({"env":{"id":id,"kind":"req.coordinator.override","v":3,
        "time":"20261218T170000Z","sender":"operator","until":"20261218T170500Z"},"body":body});
    Message::decode(&serde_json::to_vec(&e).unwrap(), Place::new("REQ", 1)).unwrap()
}

fn pin(id: &str, account: &str, model: &str) -> Message {
    let body = json!({"way":"pin-seat","item":{"id":"architect"},
        "value":{"account":account,"model":model},"reason":"a comparison"});
    request(id, body)
}

fn release(id: &str, at: u64) -> Message {
    let body = json!({"way":"release-seat","item":{"id":"architect","at":at},"reason":"done"});
    request(id, body)
}

fn done(outcome: WayOutcome) -> Changed {
    match outcome {
        WayOutcome::Done(changed) => changed,
        WayOutcome::Refused(why) => panic!("{why}"),
    }
}

fn refused(outcome: WayOutcome) -> String {
    match outcome {
        WayOutcome::Refused(why) => why,
        WayOutcome::Done(changed) => panic!("{changed:?}"),
    }
}

fn words(args: &[&str]) -> command::Ctx {
    command::Ctx {
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        ..Default::default()
    }
}

/// The controller's ask, as its bridge sends it.
fn ask(id: &str, account: &str, model: &str) -> Message {
    let mut e = example("coordinator/req.coordinator.move.v1.examples/ok/architect.json");
    e["env"]["id"] = json!(id);
    e["body"]["account"] = json!(account);
    e["body"]["model"] = json!(model);
    Message::decode(&serde_json::to_vec(&e).unwrap(), Place::new("REQ", 1)).unwrap()
}

#[tokio::test]
async fn a_spent_account_moves_the_role_once_with_one_event_and_one_note() {
    let rig = Rig::new().await;
    assert_eq!(rig.at(ARCHITECT).await, is(A.0, 1, "start"));
    assert_eq!(rig.at(CONTROLLER).await, is(C.0, 1, "start"));
    // The first documents move nothing, so nothing is told.
    assert!(rig.sent("evt.coordinator.place").is_empty());

    rig.looked(rig.used(A, 100.0, 10.0, Some(3600))).await;
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 2, "spent"));
    let doc = rig.doc(ARCHITECT).await;
    assert_eq!(doc["reason"], "claude-a: 5h is spent");
    assert_eq!(doc["from"]["account"], A.0);
    assert_eq!(doc["place"]["effort"], "high");
    assert!(doc.get("untold").is_none(), "{doc}");

    rig.looked(async {}).await;
    assert_eq!(
        rig.ids("evt.coordinator.place"),
        ["place-moved-architect-2"]
    );
    let notes = rig.sent("note.place");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].env.to.as_deref(), Some("controller"));
    assert_eq!(
        notes[0].body["text"],
        "architect moved from claude-a (claude-opus-5-5) to claude-b (claude-opus-5-5). \
         claude-a: 5h is spent."
    );
    rig.clean();
}

#[tokio::test]
async fn it_leaves_at_one_margin_and_goes_back_at_the_other() {
    let rig = Rig::new().await;
    // 76 of 80 leaves just the margin.
    rig.looked(rig.used(A, 10.0, 75.0, None)).await;
    assert_eq!(rig.at(ARCHITECT).await, is(A.0, 1, "start"));
    rig.looked(rig.used(A, 10.0, 76.0, None)).await;
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 2, "margin"));
    let why = &rig.doc(ARCHITECT).await["reason"];
    assert_eq!(why, "claude-a: all week is 76% used, stop 80%");

    // Between the margins nothing moves.
    rig.looked(rig.used(A, 10.0, 65.0, None)).await;
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 2, "margin"));
    rig.looked(rig.used(A, 10.0, 64.0, None)).await;
    assert_eq!(rig.at(ARCHITECT).await, is(A.0, 3, "back"));

    // The margins are settings.
    rig.looked(rig.rules(|r| r["standing"] = json!({"leave_pct":30,"return_pct":40})))
        .await;
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 4, "margin"));
    rig.clean();
}

#[tokio::test]
async fn with_every_place_full_it_waits_and_says_once_when_there_is_room() {
    let rig = Rig::new().await;
    rig.looked(async {
        rig.used(A, 100.0, 10.0, Some(7200)).await;
        rig.used(B, 100.0, 10.0, Some(3600)).await;
        rig.used(C, 100.0, 10.0, None).await;
    })
    .await;
    let doc = rig.doc(ARCHITECT).await;
    assert_eq!(doc["place"]["account"], A.0);
    assert_eq!((&doc["number"], &doc["wait"]), (&json!(1), &json!(1)));
    assert_eq!(doc["waits"]["first"]["account"], B.0, "{doc}");
    let until = doc["waits"]["first"]["until"].as_str().unwrap().to_owned();

    // It lasts over new readings, and is said once.
    rig.looked(rig.used(C, 100.0, 11.0, None)).await;
    let mut ids = rig.ids("evt.coordinator.place");
    ids.sort();
    assert_eq!(ids, ["place-waits-architect-1", "place-waits-controller-1"]);
    // The controller hears of the architect alone.
    let notes = rig.sent("note.place");
    assert_eq!(notes.len(), 1);
    let line = format!(
        "architect waits: no place has room. First: claude-b (claude-opus-5-5) at {until}."
    );
    assert_eq!(notes[0].body["text"], line);

    // Room where it is ends the wait with no move.
    rig.looked(rig.used(A, 10.0, 10.0, None)).await;
    let doc = rig.doc(ARCHITECT).await;
    assert!(doc.get("waits").is_none(), "{doc}");
    assert_eq!(doc["number"], 1);
    assert_eq!(doc["waited"]["reason"], "claude-a has room again");
    let ids = rig.ids("evt.coordinator.place");
    assert_eq!(ids.last().unwrap(), "place-room-architect-1");

    // Room elsewhere ends one with a move, for what its place lacked.
    rig.looked(rig.used(B, 10.0, 10.0, None)).await;
    assert_eq!(rig.at(CONTROLLER).await, is(B.0, 2, "spent"));
    let doc = rig.doc(CONTROLLER).await;
    assert!(doc.get("waits").is_none(), "{doc}");
    assert_eq!(
        doc["reason"],
        "codex-b: 5h is spent; claude-b has room again"
    );
    rig.clean();
}

#[tokio::test]
async fn the_controller_moves_with_no_help_of_its_own() {
    let rig = Rig::new().await;
    rig.looked(rig.used(C, 100.0, 10.0, None)).await;
    assert_eq!(rig.at(CONTROLLER).await, is(B.0, 2, "spent"));
    assert_eq!(rig.doc(CONTROLLER).await["place"]["host"], "host-a");
    assert_eq!(
        rig.ids("evt.coordinator.place"),
        ["place-moved-controller-2"]
    );
    // A note would start a turn only to say where it runs.
    assert!(rig.sent("note.place").is_empty());
    rig.looked(rig.used(C, 10.0, 10.0, None)).await;
    assert_eq!(rig.at(CONTROLLER).await, is(C.0, 3, "back"));
    rig.clean();
}

#[tokio::test]
async fn a_note_in_hand_stays_the_roles_and_is_sent_by_nobody_again() {
    let rig = Rig::new().await;
    let seat = "doc.bridge.seat.control.architect";
    let turn = json!({"seat":{"kind":"control","name":"architect"},
        "turn":{"id":"20261218T170000Z-host-a-architect-1-1","notes":["note-1"]}});
    let bridge = rig.p.connect("bridge.host-a");
    bridge.doc_create(seat, turn.clone()).await.unwrap();
    let now = utc_stamp(rig.ctx.hub.clock().now());
    for id in ["note-1", "note-2"] {
        let note = json!({"env":{"id":id,"kind":"note.said","v":1,"time":now,
            "sender":"bridge.host-a","to":"architect"},"body":{}});
        let bytes = serde_json::to_vec(&note).unwrap();
        rig.p.hub.inject("note.control.architect", bytes);
    }
    rig.looked(rig.used(A, 100.0, 10.0, None)).await;
    // The document names the next turn. The one that runs and both notes are left alone:
    // they are addressed to the role and not to an account.
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 2, "spent"));
    assert_eq!(rig.doc(seat).await, turn);
    assert_eq!(rig.ids("note.said"), ["note-1", "note-2"]);
    assert_eq!(rig.ids("note.place"), ["note-place-moved-architect-2"]);
    rig.clean();
}

#[tokio::test]
async fn a_move_that_was_cut_is_told_after_a_restart_and_once() {
    // Before the event, and after the note but before the document says so.
    for (point, after) in [("evt.coordinator.place", 0), (ARCHITECT, 1)] {
        let mut rig = Rig::new().await;
        rig.restarted_after_a_cut(point, after, |_| ()).await;
        assert_eq!(rig.at(ARCHITECT).await, is(B.0, 2, "spent"), "{point}");
        rig.clean();
    }
}

#[tokio::test]
async fn a_pin_holds_with_room_or_without_until_it_is_released() {
    let rig = Rig::new().await;
    let first = pin("ov-1", C.0, GPT);
    let changed = done(rig.way(&first).await);
    assert_eq!(changed.before, None);
    assert_eq!(changed.after.as_ref().unwrap()["request"], "ov-1");
    assert_eq!(rig.at(ARCHITECT).await, is(C.0, 2, "pin"));
    assert_eq!(rig.doc(ARCHITECT).await["request"], "ov-1");
    // Asked again it is the same, and no second move.
    assert_eq!(done(rig.way(&first).await), changed);
    // The rule has an earlier place with room, and does not go there.
    rig.looked(async {}).await;
    assert_eq!(rig.at(ARCHITECT).await, is(C.0, 2, "pin"));

    rig.looked(rig.used(C, 100.0, 10.0, None)).await;
    let doc = rig.doc(ARCHITECT).await;
    assert_eq!(doc["place"]["account"], C.0);
    assert_eq!(
        doc["waits"]["reason"],
        "codex-b: 5h is spent; the role is pinned to it"
    );
    let why = refused(rig.way(&pin("ov-2", C.0, OPUS)).await);
    assert!(why.contains("is no place of architect"), "{why}");

    // A release for an older revision ends nothing.
    let read = rig.revision(ARCHITECT).await;
    let why = refused(rig.way(&release("ov-3", read - 1)).await);
    assert!(why.contains(&format!("at revision {read} now")), "{why}");
    let changed = done(rig.way(&release("ov-4", read)).await);
    assert_eq!(changed.before.unwrap()["request"], "ov-1");
    // The rule chooses again, from where the role is.
    rig.looked(async {}).await;
    assert_eq!(rig.at(ARCHITECT).await, is(A.0, 3, "spent"));
    let read = rig.revision(ARCHITECT).await;
    let why = refused(rig.way(&release("ov-5", read)).await);
    assert!(why.contains("is not pinned"), "{why}");

    // A pin where the role is already is no move.
    done(rig.way(&pin("ov-6", A.0, OPUS)).await);
    assert_eq!(rig.at(ARCHITECT).await, is(A.0, 3, "pin"));
    let mut other = pin("ov-7", B.0, OPUS);
    other.env.sender = "bridge.host-a".into();
    let why = refused(rig.way(&other).await);
    assert!(why.contains("only the operator"), "{why}");
    rig.clean();
}

#[tokio::test]
async fn the_controllers_ask_keeps_a_place_until_the_role_leaves_it_by_rule() {
    let rig = Rig::new().await;
    let asked = async |m: &Message| dispatch().request(&rig.ctx, m).await;
    let reply = asked(&ask("move-1", B.0, OPUS)).await;
    assert_eq!(reply.state, State::Done, "{reply:?}");
    assert_eq!(reply.value, Some(json!({"number":2})));
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 2, "asked"));
    // The first place has all its room, and the role stays.
    rig.looked(async {}).await;
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 2, "asked"));

    rig.looked(rig.used(C, 10.0, 77.0, None)).await;
    let near = asked(&ask("move-2", C.0, GPT)).await;
    assert_eq!(near.state, State::Refused);
    assert!(near.reason.unwrap().contains("near its stop"));

    rig.looked(rig.used(B, 100.0, 10.0, None)).await;
    assert_eq!(rig.at(ARCHITECT).await, is(A.0, 3, "spent"));
    // It is over, and the same request changes nothing.
    let again = asked(&ask("move-1", B.0, OPUS)).await;
    assert!(again.repeated, "{again:?}");
    assert_eq!(again.value, Some(json!({"number":2})));
    assert_eq!(rig.at(ARCHITECT).await, is(A.0, 3, "spent"));

    // Where it is already it is no move.
    asked(&ask("move-3", A.0, OPUS)).await;
    assert_eq!(rig.at(ARCHITECT).await, is(A.0, 3, "asked"));
    done(rig.way(&pin("ov-1", A.0, OPUS)).await);
    rig.used(B, 10.0, 10.0, None).await;
    let held = asked(&ask("move-4", B.0, OPUS)).await;
    assert!(held.reason.unwrap().contains("is pinned to claude-a"));
    let mut worker = ask("move-5", B.0, OPUS);
    worker.env.role = Some("architect".into());
    assert_eq!(asked(&worker).await.state, State::Refused);
    rig.clean();
}

#[tokio::test]
async fn a_change_of_the_rules_is_followed() {
    let rig = Rig::new().await;
    rig.looked(rig.rules(|r| r["seat"][0]["effort"] = json!("low")))
        .await;
    assert_eq!(rig.at(ARCHITECT).await, is(A.0, 1, "start"));
    assert_eq!(rig.doc(ARCHITECT).await["place"]["effort"], "low");
    assert!(rig.sent("evt.coordinator.place").is_empty());

    // The account is on another host, whose bridge takes over.
    rig.looked(rig.moves_host(A)).await;
    assert_eq!(rig.at(ARCHITECT).await, is(A.0, 2, "rules"));
    assert_eq!(rig.doc(ARCHITECT).await["place"]["host"], "host-b");

    rig.looked(rig.rules(|r| {
        r["seat"][0]["account"] = json!(B.0);
        r["seat"][0]["then"] = json!([{"account":C.0,"model":GPT}]);
    }))
    .await;
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 3, "rules"));

    // A fault in one role's list holds up no other.
    rig.rules(|r| r["seat"][0]["then"] = json!("none")).await;
    rig.used(C, 100.0, 10.0, None).await;
    rig.p.clock.advance(seconds(5));
    rig.p.hub.until(|hub| numbered(hub, CONTROLLER, 2)).await;
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 3, "rules"));
}

#[tokio::test]
async fn a_hold_on_the_account_moves_the_role_and_a_wider_one_does_not() {
    let hold = |covers: Value| {
        json!([{"id":9,"by":"operator","at":"20261218T170000Z","reason":"disk check",
            "covers":covers}])
    };
    let rig = Rig::new().await;
    for covers in [
        json!({"kind":"fleet"}),
        json!({"kind":"role","role":"architect"}),
        json!({"kind":"host","host":"host-c"}),
    ] {
        rig.looked(rig.rules(|r| r["dispatch_hold"]["holds"] = hold(covers)))
            .await;
        assert_eq!(rig.at(ARCHITECT).await, is(A.0, 1, "start"));
    }
    let restart = json!([{"id":9,"by":"deploy","at":"20261218T170000Z","reason":"restart",
        "restart":true,"host":"host-a"}]);
    rig.looked(rig.rules(|r| r["dispatch_hold"]["holds"] = restart))
        .await;
    assert_eq!(rig.at(ARCHITECT).await, is(A.0, 1, "start"));
    let account = json!({"kind":"account","account":A.0});
    rig.looked(rig.rules(|r| r["dispatch_hold"]["holds"] = hold(account)))
        .await;
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 2, "closed"));
    let why = &rig.doc(ARCHITECT).await["reason"];
    assert_eq!(why, "claude-a: held: disk check");
    rig.clean();
}

#[tokio::test]
async fn a_limit_counts_each_role_where_it_serves_and_not_against_itself() {
    let rig = Rig::new().await;
    // Its own place does not take its room.
    rig.looked(rig.rules(|r| {
        for a in r["accounts"].as_object_mut().unwrap().values_mut() {
            a["workers"] = json!(1);
        }
    }))
    .await;
    assert_eq!(rig.at(ARCHITECT).await, is(A.0, 1, "start"));
    assert_eq!(rig.at(CONTROLLER).await, is(C.0, 1, "start"));
    // The architect takes the one place of the second account, and the controller waits.
    rig.looked(rig.used(A, 100.0, 10.0, None)).await;
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 2, "spent"));
    rig.looked(rig.used(C, 100.0, 10.0, None)).await;
    let doc = rig.doc(CONTROLLER).await;
    assert_eq!(doc["place"]["account"], C.0);
    assert!(doc["waits"].is_object(), "{doc}");
    rig.clean();
}

#[tokio::test]
async fn a_missing_reading_is_no_reason_to_leave_and_no_room_to_go_to() {
    let rig = Rig::new().await;
    let old = |r: &mut Value| {
        r["observed_at"] = json!("20250101T000000Z");
        r["collected_at"] = json!("20250101T000000Z");
    };
    rig.looked(async {
        revise(&rig.p, "usage", A.1, old).await;
        revise(&rig.p, "usage", B.1, old).await;
    })
    .await;
    assert_eq!(rig.at(ARCHITECT).await, is(A.0, 1, "start"));
    rig.looked(rig.used(A, 100.0, 10.0, None)).await;
    assert_eq!(rig.at(ARCHITECT).await, is(C.0, 2, "spent"));
    rig.clean();
}

#[tokio::test]
async fn why_says_where_a_role_serves_and_why() {
    let rig = Rig::new().await;
    rig.looked(rig.used(A, 100.0, 10.0, None)).await;
    for args in [
        &["why", "--seat", "architect"][..],
        &["coordinator", "why", "--seat", "architect"],
    ] {
        let seat = place::asked(&words(args)).unwrap();
        assert_eq!(seat.as_deref(), Some("architect"));
    }
    assert!(
        place::asked(&words(&["why", "hgl-ai#1"]))
            .unwrap()
            .is_none()
    );
    for args in [&["why", "--seat"][..], &["why", "--seat", "a", "b"]] {
        assert!(place::asked(&words(args)).is_err(), "{args:?}");
    }

    let shown = place::show(rig.ctx.hub.as_ref(), "architect")
        .await
        .unwrap();
    let revision = rig.revision(ARCHITECT).await;
    assert_eq!(shown.value["revision"], revision);
    assert_eq!(shown.value["place"], rig.doc(ARCHITECT).await);
    for part in [
        "architect serves at claude-b (claude-opus-5-5, effort high) on host-a since ",
        "  spent: claude-a: 5h is spent\n",
        "  before: claude-a (claude-opus-5-5, effort high) on host-a\n",
        &format!("revision {revision}\n"),
    ] {
        assert!(shown.text.contains(part), "{part}: {}", shown.text);
    }
    let none = place::show(rig.ctx.hub.as_ref(), "designer").await;
    let why = none.err().unwrap().to_string();
    assert!(why.contains("no standing role designer"), "{why}");
}

/// The command, the kit and the service together.
#[tokio::test]
async fn the_operators_commands_pin_and_release_a_role() {
    let rig = Rig::new().await;
    let now = rig.ctx.hub.clock().now();
    let d = dispatch();
    let kept = d.kept.clone();
    let service = Service::new("coordinator", "v1", rig.ctx.hub.clone());
    let running = d.start(service.boot(now, None).started(now));
    let running = running.await.unwrap();
    let hub = rig.p.connect("operator");
    let send = async |args: &str| {
        let args: Vec<_> = args.split(' ').collect();
        let asked = step::asked(&words(&args)).unwrap().expect("an override");
        let sent = step::send(hub.as_ref(), asked, &Tuning::default()).await;
        sent.map(|done| done.text).map_err(|e| e.to_string())
    };
    let pin = "override pin-seat architect --account codex-b --model gpt-6.2-sol --reason trial";
    assert_eq!(
        send(&format!("{pin} --id ov-1")).await.unwrap(),
        "done ov-1\n"
    );
    assert_eq!(rig.at(ARCHITECT).await, is(C.0, 2, "pin"));
    let record = rig.doc("doc.coordinator.override.ov-1").await;
    assert_eq!(record["outcome"], "done");
    assert_eq!(record["after"]["account"], C.0);

    rig.looked(async {}).await;
    let release = "override release-seat architect --reason done";
    let why = send(&format!("{release} --at 1 --id ov-2"))
        .await
        .unwrap_err();
    assert!(why.contains("why --seat architect"), "{why}");
    let read = rig.revision(ARCHITECT).await;
    let said = send(&format!("{release} --at {read} --id ov-3")).await;
    assert_eq!(said.unwrap(), "done ov-3\n");
    // The write that took the release dropped the pin, whose record is stored.
    let taken = |w: &hgl_ai_kit::hub::memory::Write| {
        let taken = w.value["taken"].as_array()?;
        let ids = taken.iter().map(|t| t["request"].as_str().unwrap());
        Some(ids.map(str::to_owned).collect::<Vec<_>>())
    };
    let writes = rig.p.hub.writes().into_iter();
    let all: Vec<_> = writes
        .filter(|w| w.name == ARCHITECT)
        .filter_map(|w| taken(&w))
        .collect();
    assert_eq!(all.last().unwrap(), &["ov-3"]);
    rig.looked(async {}).await;
    assert_eq!(rig.at(ARCHITECT).await, is(A.0, 3, "back"));

    for args in [
        "override pin-seat architect --account codex-b --reason r",
        "override pin-seat architect --account codex-b --model m",
        "override pin-seat architect --account a --account b --model m --reason r",
        "override release-seat architect --reason r",
        "override release-seat architect --at 0 --reason r",
        "override release-seat architect --at 3 --account a --reason r",
    ] {
        let args: Vec<_> = args.split(' ').collect();
        assert!(step::asked(&words(&args)).is_err(), "{args:?}");
    }
    running.stop().await.unwrap();
    assert_touch_clean(&kept);
    rig.clean();
}

impl Rig {
    async fn asked(&self, m: &Message) -> Reply {
        dispatch().request(&self.ctx, m).await
    }

    /// Every account is spent, and the first to reset is the architect's own.
    async fn full(&self) {
        self.looked(async {
            self.used(A, 100.0, 10.0, Some(3600)).await;
            self.used(B, 100.0, 10.0, Some(7200)).await;
            self.used(C, 100.0, 10.0, Some(9000)).await;
        })
        .await;
    }

    /// The architect moves, and the hub goes away at this point of telling it. The watcher
    /// starts again with these rules, and tells it once.
    async fn restarted_after_a_cut(
        &mut self,
        point: &str,
        after: usize,
        edit: impl FnOnce(&mut Value),
    ) {
        self.p.hub.cut(point, after);
        self.next_look(self.used(A, 100.0, 10.0, None)).await;
        self.p.hub.until(|hub| numbered(hub, ARCHITECT, 2)).await;
        self.stop();
        self.rules(edit).await;
        self.start();
        self.looked(async {}).await;
        self.looked(async {}).await;
        let doc = self.doc(ARCHITECT).await;
        assert!(doc.get("untold").is_none(), "{point}: {doc}");
        let events = self.ids("evt.coordinator.place");
        assert_eq!(events, ["place-moved-architect-2"], "{point}");
        let notes = self.ids("note.place");
        assert_eq!(notes, ["note-place-moved-architect-2"], "{point}");
    }

    /// The architect's ask is taken, and the hub loses each write of its answer.
    async fn unanswered(&self, m: &Message) -> Reply {
        for _ in 0..Tuning::default().step_tries {
            self.p
                .hub
                .cut(&format!("doc.coordinator.move.{}", m.env.id), 0);
        }
        self.asked(m).await
    }

    /// The account is on the other host from now on.
    async fn moves_host(&self, (login, key): (&str, &str)) {
        revise(&self.p, "usage", key, |r| r["host"] = json!("host-b")).await;
        self.rules(|r| r["accounts"][login]["host"] = json!("host-b"))
            .await;
    }

    /// The reading of this account is too old to say anything.
    async fn unread(&self, (_, key): (&str, &str)) {
        revise(&self.p, "usage", key, |r| {
            r["observed_at"] = json!("20250101T000000Z");
            r["collected_at"] = json!("20250101T000000Z");
        })
        .await;
    }
}

#[tokio::test]
async fn a_pin_to_a_place_with_no_room_or_no_reading_waits_from_its_own_write() {
    let rig = Rig::new().await;
    rig.unread(C).await;
    done(rig.way(&pin("ov-1", C.0, GPT)).await);
    let doc = rig.doc(ARCHITECT).await;
    assert_eq!(rig.at(ARCHITECT).await, is(C.0, 2, "pin"));
    assert!(doc["waits"].is_object(), "{doc}");
    assert_eq!(
        rig.ids("evt.coordinator.place"),
        ["place-moved-architect-2", "place-waits-architect-1"]
    );
    rig.looked(rig.used(C, 10.0, 10.0, None)).await;
    let doc = rig.doc(ARCHITECT).await;
    assert!(doc.get("waits").is_none(), "{doc}");

    // Where it is, a stop that no look has seen yet counts too.
    rig.used(C, 100.0, 10.0, None).await;
    done(rig.way(&pin("ov-2", C.0, GPT)).await);
    let doc = rig.doc(ARCHITECT).await;
    assert_eq!((&doc["number"], &doc["wait"]), (&json!(2), &json!(2)));
    assert!(doc["waits"].is_object(), "{doc}");
    rig.clean();
}

#[tokio::test]
async fn a_look_with_older_rules_clears_no_pin_that_newer_ones_allowed() {
    let rig = Rig::new().await;
    rig.looked(rig.rules(|r| {
        r["seat"][0]["then"].as_array_mut().unwrap().pop();
    }))
    .await;
    // The look has read the rules, and not yet the place.
    let gate = rig.p.hub.gate("get:doc.coordinator.allowances");
    rig.used(A, 11.0, 10.0, None).await;
    rig.p.clock.advance(seconds(5));
    gate.reached().await;
    rig.rules(|r| {
        let then = r["seat"][0]["then"].as_array_mut().unwrap();
        then.push(json!({"account":C.0,"model":GPT}));
    })
    .await;
    done(rig.way(&pin("ov-1", C.0, GPT)).await);
    gate.open();
    rig.looked(async {}).await;
    assert_eq!(rig.at(ARCHITECT).await, is(C.0, 2, "pin"));
    assert_eq!(rig.doc(ARCHITECT).await["pin"]["request"], "ov-1");
    rig.clean();
}

#[tokio::test]
async fn an_ask_whose_answer_is_lost_is_answered_as_it_was_taken() {
    let rig = Rig::new().await;
    let m = ask("move-1", B.0, OPUS);
    // It is taken and has no answer yet, so none goes out.
    let reply = rig.unanswered(&m).await;
    assert_eq!(reply.state, State::Accepted);
    let given = dispatch().answer_or_later(&rig.ctx, &m, reply).await;
    assert!(!given.unwrap());
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 2, "asked"));

    // The role follows the account to another host, with another number.
    rig.looked(rig.moves_host(B)).await;
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 3, "rules"));
    assert!(rig.doc(ARCHITECT).await["asked"].is_object());
    let again = rig.asked(&m).await;
    assert_eq!(again.value, Some(json!({"number":2})));
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 3, "rules"));
    rig.clean();
}

#[tokio::test]
async fn what_was_taken_is_answered_done_also_when_the_row_is_gone() {
    let rig = Rig::new().await;
    let first = pin("ov-1", C.0, GPT);
    let changed = done(rig.way(&first).await);
    rig.rules(|r| {
        r["seat"].as_array_mut().unwrap().remove(0);
    })
    .await;
    assert_eq!(done(rig.way(&first).await), changed);
    let why = refused(rig.way(&pin("ov-2", A.0, OPUS)).await);
    assert!(why.contains("there is no standing role architect"), "{why}");
    rig.clean();
}

#[tokio::test]
async fn an_ask_ends_a_wait_in_one_move_to_the_place_that_it_names() {
    let rig = Rig::new().await;
    rig.full().await;
    // Two places have room, and no look has seen it.
    rig.used(B, 10.0, 10.0, None).await;
    rig.used(C, 10.0, 10.0, None).await;
    let reply = rig.asked(&ask("move-1", C.0, GPT)).await;
    assert_eq!(reply.value, Some(json!({"number":2})));
    assert_eq!(rig.at(ARCHITECT).await, is(C.0, 2, "asked"));
    assert_eq!(rig.doc(ARCHITECT).await["request"], "move-1");
    let mut moves = rig.ids("evt.coordinator.place");
    moves.retain(|id| id.starts_with("place-moved-architect"));
    assert_eq!(moves, ["place-moved-architect-2"]);
    rig.clean();
}

#[tokio::test]
async fn a_pin_over_a_place_that_the_rules_dropped_is_one_move() {
    let rig = Rig::new().await;
    rig.rules(|r| {
        r["seat"][0]["account"] = json!(B.0);
        r["seat"][0]["then"] = json!([{"account":C.0,"model":GPT}]);
    })
    .await;
    done(rig.way(&pin("ov-1", C.0, GPT)).await);
    assert_eq!(rig.at(ARCHITECT).await, is(C.0, 2, "pin"));
    assert_eq!(rig.doc(ARCHITECT).await["from"]["account"], A.0);
    rig.clean();
}

#[tokio::test]
async fn a_pin_alone_changes_the_state_of_the_accounts() {
    let rig = Rig::new().await;
    rig.looked(rig.rules(|r| r["accounts"][B.0]["workers"] = json!(1)))
        .await;
    let hub = rig.ctx.hub.clone();
    let watching = tokio::spawn(async move {
        match hgl_ai_coordinator::watch_accounts(hub, Live::default(), Default::default()).await {}
    });
    let open = |hub: &MemoryHub, open: bool| {
        let key = "doc.coordinator.accounts";
        let last = hub.writes().into_iter().rfind(|w| w.name == key);
        last.is_some_and(|w| w.value["accounts"][B.0]["open"] == open)
    };
    rig.p.hub.until(|hub| open(hub, true)).await;
    done(rig.way(&pin("ov-1", B.0, OPUS)).await);
    rig.p.clock.advance(seconds(5));
    rig.p.hub.until(|hub| open(hub, false)).await;
    watching.abort();
}

#[tokio::test]
async fn a_move_that_is_not_told_yet_has_its_place_already() {
    let rig = Rig::new().await;
    rig.looked(rig.rules(|r| r["accounts"][B.0]["workers"] = json!(1)))
        .await;
    rig.p.hub.cut("evt.coordinator.place", 0);
    rig.looked(async {
        rig.used(A, 100.0, 10.0, None).await;
        rig.used(C, 100.0, 10.0, None).await;
    })
    .await;
    // The architect took the one place there, so the controller did not.
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 2, "spent"));
    let doc = rig.doc(CONTROLLER).await;
    assert_eq!(doc["place"]["account"], C.0);
    assert!(doc["waits"].is_object(), "{doc}");
}

#[tokio::test]
async fn a_note_is_owed_until_there_is_one_controller() {
    let rig = Rig::new().await;
    rig.looked(async {
        rig.rules(|r| r["seat"][1]["role"] = json!("designer"))
            .await;
        rig.used(A, 100.0, 10.0, None).await;
    })
    .await;
    assert_eq!(
        rig.ids("evt.coordinator.place"),
        ["place-moved-architect-2"]
    );
    assert!(rig.sent("note.place").is_empty());
    assert_eq!(rig.doc(ARCHITECT).await["untold"], json!(["moved"]));
    assert_eq!(rig.doc(CONTROLLER).await["role"], "designer");
    rig.looked(rig.rules(|r| r["seat"][1]["role"] = json!("controller")))
        .await;
    assert_eq!(rig.ids("note.place"), ["note-place-moved-architect-2"]);
    assert!(rig.doc(ARCHITECT).await.get("untold").is_none());
    assert_eq!(rig.doc(CONTROLLER).await["role"], "controller");
    rig.clean();
}

#[tokio::test]
async fn a_move_is_told_after_its_row_is_gone() {
    let mut rig = Rig::new().await;
    let gone = |r: &mut Value| {
        r["seat"].as_array_mut().unwrap().remove(0);
    };
    rig.restarted_after_a_cut("evt.coordinator.place", 0, gone)
        .await;
    rig.clean();
}

#[tokio::test]
async fn a_list_with_a_fault_leaves_its_role_where_it_is() {
    type Edit = fn(&mut Value);
    let faults: [(Edit, &str); 3] = [
        (
            |r| r["seat"][0]["account"] = json!("gone"),
            "no such account",
        ),
        (
            |r| r["seat"][0]["then"][1]["model"] = json!("gone"),
            "no such model",
        ),
        (
            |r| r["seat"][0]["then"][0]["account"] = json!(A.0),
            "stands twice",
        ),
    ];
    for (fault, why) in faults {
        let rig = Rig::new().await;
        rig.rules(fault).await;
        // The look goes on to the other role.
        rig.used(A, 100.0, 10.0, None).await;
        rig.used(C, 100.0, 10.0, None).await;
        rig.p.clock.advance(seconds(5));
        rig.p.hub.until(|hub| numbered(hub, CONTROLLER, 2)).await;
        assert_eq!(rig.at(ARCHITECT).await, is(A.0, 1, "start"), "{why}");
        let said = refused(rig.way(&pin("ov-1", B.0, OPUS)).await);
        assert!(said.contains(why), "{said}");
    }
}

#[tokio::test]
async fn a_move_names_the_place_before_as_it_was() {
    let rig = Rig::new().await;
    rig.looked(async {
        rig.rules(|r| r["seat"][0]["effort"] = json!("low")).await;
        rig.used(A, 100.0, 10.0, None).await;
    })
    .await;
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 2, "spent"));
    assert_eq!(rig.doc(ARCHITECT).await["from"]["effort"], "high");
    rig.clean();
}

#[tokio::test]
async fn a_release_changes_what_the_wait_says_and_begins_no_other() {
    let rig = Rig::new().await;
    done(rig.way(&pin("ov-1", A.0, OPUS)).await);
    rig.full().await;
    let doc = rig.doc(ARCHITECT).await;
    assert!(doc["waits"]["reason"].as_str().unwrap().contains("pinned"));
    let shown = place::show(rig.ctx.hub.as_ref(), "architect")
        .await
        .unwrap();
    let since = doc["waits"]["since"].as_str().unwrap();
    assert!(shown.text.contains(&format!(" since {since}\n")));

    let read = rig.revision(ARCHITECT).await;
    done(rig.way(&release("ov-2", read)).await);
    rig.looked(async {}).await;
    let after = rig.doc(ARCHITECT).await;
    let reason = after["waits"]["reason"].as_str().unwrap();
    assert!(!reason.contains("pinned"), "{reason}");
    assert_eq!(after["waits"]["first"], doc["waits"]["first"]);
    assert_eq!(after["waits"]["since"], doc["waits"]["since"]);
    assert_eq!(after["wait"], 1);
    rig.clean();
}

#[tokio::test]
async fn a_time_is_named_only_where_it_brings_room() {
    let rig = Rig::new().await;
    let until = utc_stamp(rig.ctx.hub.clock().now() + seconds(600));
    // The hold on the first place ends soon, and no reading says what is left there.
    rig.looked(async {
        rig.unread(A).await;
        rig.used(B, 100.0, 10.0, Some(7200)).await;
        rig.used(C, 100.0, 10.0, None).await;
        rig.rules(|r| {
            r["dispatch_hold"]["holds"] = json!([{"id":9,"by":"operator",
                "at":"20261218T170000Z","reason":"disk check","until":until,
                "covers":{"kind":"account","account":A.0}}]);
        })
        .await;
    })
    .await;
    let first = &rig.doc(ARCHITECT).await["waits"]["first"];
    assert_eq!(first["account"], B.0, "{first}");
    rig.clean();
}

#[tokio::test]
async fn an_ask_given_again_while_the_role_moves_on_keeps_its_answer() {
    for spent in [false, true] {
        let rig = Rig::new().await;
        let m = ask("move-1", B.0, OPUS);
        assert_eq!(rig.unanswered(&m).await.state, State::Accepted);
        // The second delivery has read the place, and the watcher is faster from there.
        let gate = rig.p.hub.gate(&format!("get:{ARCHITECT}"));
        let (reply, ()) = tokio::join!(rig.asked(&m), async {
            gate.reached().await;
            if spent {
                rig.looked(rig.used(B, 100.0, 10.0, None)).await;
            } else {
                rig.looked(rig.moves_host(B)).await;
            }
            gate.open();
        });
        assert_eq!(reply.value, Some(json!({"number":2})), "{spent}");
        let now = if spent {
            is(A.0, 3, "spent")
        } else {
            is(B.0, 3, "rules")
        };
        assert_eq!(rig.at(ARCHITECT).await, now);
        rig.clean();
    }
}

#[tokio::test]
async fn a_pin_where_the_role_is_waits_for_a_reading() {
    let rig = Rig::new().await;
    rig.looked(rig.unread(A)).await;
    // Without a pin it serves on.
    assert!(rig.doc(ARCHITECT).await.get("waits").is_none());
    done(rig.way(&pin("ov-1", A.0, OPUS)).await);
    let doc = rig.doc(ARCHITECT).await;
    assert_eq!((&doc["number"], &doc["wait"]), (&json!(1), &json!(1)));
    assert!(doc["waits"].is_object(), "{doc}");
    rig.looked(rig.used(A, 10.0, 10.0, None)).await;
    assert!(rig.doc(ARCHITECT).await.get("waits").is_none());
    // Also where the reading grows old under the pin.
    rig.looked(rig.unread(A)).await;
    assert_eq!(rig.doc(ARCHITECT).await["wait"], 2);
    rig.clean();
}

#[tokio::test]
async fn a_pin_or_an_ask_at_a_place_on_a_new_host_is_one_move_of_the_rules() {
    for cause in ["pin", "asked"] {
        let rig = Rig::new().await;
        rig.moves_host(A).await;
        if cause == "pin" {
            done(rig.way(&pin("ov-1", A.0, OPUS)).await);
        } else {
            let reply = rig.asked(&ask("move-1", A.0, OPUS)).await;
            assert_eq!(reply.value, Some(json!({"number":2})));
        }
        // The move is the rules', and the document has what was taken beside it.
        assert_eq!(rig.at(ARCHITECT).await, is(A.0, 2, "rules"));
        assert!(rig.doc(ARCHITECT).await[cause].is_object(), "{cause}");
        assert_eq!(rig.doc(ARCHITECT).await["place"]["host"], "host-b");
        let moves = rig.sent("evt.coordinator.place");
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].body["cause"], "rules");
        rig.clean();
    }
}

#[tokio::test]
async fn a_look_with_older_rules_tells_no_controller_of_before() {
    let rig = Rig::new().await;
    let row = rig.doc("doc.rules.rules").await["seat"][0].clone();
    rig.looked(rig.rules(|r| {
        r["seat"].as_array_mut().unwrap().remove(0);
    }))
    .await;
    // The look has read the rules, and not yet what is left over.
    let gate = rig.p.hub.gate("get:doc.coordinator.allowances");
    rig.used(A, 11.0, 10.0, None).await;
    rig.p.clock.advance(seconds(5));
    gate.reached().await;
    rig.rules(|r| {
        r["seat"][0]["role"] = json!("designer");
        let seats = r["seat"].as_array_mut().unwrap();
        seats.push(row);
        seats.push(json!({"name":"lead","role":"controller","account":B.0,"model":OPUS}));
    })
    .await;
    rig.p.hub.cut("evt.coordinator.place", 0);
    done(rig.way(&pin("ov-1", C.0, GPT)).await);
    assert_eq!(rig.doc(ARCHITECT).await["untold"], json!(["moved"]));
    gate.open();
    // The look that reads the rules again reads the place twice.
    rig.looked(async {}).await;
    rig.looked(async {}).await;
    let notes = rig.sent("note.place");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].env.to.as_deref(), Some("lead"));
    rig.clean();
}

#[tokio::test]
async fn two_margins_that_all_but_meet_do_not_swing_the_role() {
    let rig = Rig::new().await;
    rig.looked(async {
        let near = json!({"leave_pct":5,"return_pct":5.000_000_000_5});
        rig.rules(|r| r["standing"] = near).await;
        rig.used(A, 95.0, 10.0, None).await;
    })
    .await;
    rig.looked(async {}).await;
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 2, "margin"));
    // Just at the other margin it goes back, and stays.
    rig.looked(rig.used(A, 94.999_999_999_5, 10.0, None)).await;
    rig.looked(async {}).await;
    assert_eq!(rig.at(ARCHITECT).await, is(A.0, 3, "back"));
    rig.clean();
}

#[tokio::test]
async fn a_pin_that_also_follows_its_account_is_one_whole_write() {
    for spent in [false, true] {
        let rig = Rig::new().await;
        assert_eq!(
            rig.asked(&ask("move-1", A.0, OPUS)).await.state,
            State::Done
        );
        rig.moves_host(A).await;
        // The other places have room. The pin makes that none of the role's.
        if spent {
            rig.used(A, 100.0, 10.0, Some(3600)).await;
        } else {
            rig.unread(A).await;
        }
        // The hub goes away after that write.
        rig.p.hub.cut("evt.coordinator.place", 0);
        let m = pin("ov-1", A.0, OPUS);
        let changed = done(rig.way(&m).await);
        assert_eq!(changed.before, None);
        let doc = rig.doc(ARCHITECT).await;
        assert_eq!(rig.at(ARCHITECT).await, is(A.0, 2, "rules"));
        assert_eq!(doc["pin"]["request"], "ov-1");
        assert!(doc.get("asked").is_none(), "{doc}");
        assert_eq!(doc["untold"], json!(["moved", "waits"]));
        assert_eq!(doc["waits"]["first"]["account"], A.0);
        let why = doc["waits"]["reason"].as_str().unwrap();
        assert!(why.contains("the role is pinned to it"), "{why}");

        // The same request again changes nothing, so a release still finds its revision.
        let read = rig.revision(ARCHITECT).await;
        assert_eq!(done(rig.way(&m).await), changed);
        assert_eq!(rig.revision(ARCHITECT).await, read);
        rig.looked(async {}).await;
        let events = rig.sent("evt.coordinator.place");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].body["cause"], "rules");
        rig.clean();
    }
}

#[tokio::test]
async fn a_pin_given_again_while_another_replaces_it_moves_nothing() {
    let rig = Rig::new().await;
    rig.moves_host(A).await;
    let first = pin("ov-1", A.0, OPUS);
    let changed = done(rig.way(&first).await);
    // The second delivery has read the place, and another pin is faster from there.
    let gate = rig.p.hub.gate(&format!("get:{ARCHITECT}"));
    let (again, ()) = tokio::join!(rig.way(&first), async {
        gate.reached().await;
        done(rig.way(&pin("ov-2", B.0, OPUS)).await);
        gate.open();
    });
    assert_eq!(done(again), changed);
    assert_eq!(rig.at(ARCHITECT).await, is(B.0, 3, "pin"));
    assert_eq!(rig.doc(ARCHITECT).await["pin"]["request"], "ov-2");
    rig.clean();
}

/// Two deliveries of one request meet at a role that has no place on record yet.
#[tokio::test]
async fn a_request_that_finds_no_place_yet_is_taken_once() {
    const NEW: &str = "doc.coordinator.place.designer";
    for pins in [true, false] {
        let mut rig = Rig::new().await;
        rig.stop();
        rig.rules(|r| {
            let mut row = r["seat"][0].clone();
            row["name"] = json!("designer");
            row["role"] = json!("designer");
            r["seat"].as_array_mut().unwrap().push(row);
        })
        .await;
        let gate = rig.p.hub.gate(&format!("get:{NEW}"));
        let of = |mut m: Message| {
            m.body["item"]["id"] = json!("designer");
            m
        };
        let first = of(pin("ov-1", C.0, GPT));
        let newer = of(pin("ov-2", B.0, OPUS));
        if pins {
            let (late, changed) = tokio::join!(rig.way(&first), async {
                gate.reached().await;
                let changed = done(rig.way(&first).await);
                done(rig.way(&newer).await);
                gate.open();
                changed
            });
            assert_eq!(done(late), changed);
            let doc = rig.doc(NEW).await;
            assert_eq!(doc["pin"]["request"], "ov-2");
            let taken = doc["taken"].as_array().unwrap();
            let ids: Vec<_> = taken.iter().map(|t| t["request"].clone()).collect();
            assert_eq!(ids, ["ov-1", "ov-2"]);
        } else {
            let mut m = ask("move-1", C.0, GPT);
            m.body["seat"] = json!("designer");
            let (late, ()) = tokio::join!(rig.asked(&m), async {
                gate.reached().await;
                assert_eq!(rig.asked(&m).await.value, Some(json!({"number":2})));
                done(rig.way(&newer).await);
                gate.open();
            });
            assert_eq!(late.value, Some(json!({"number":2})));
        }
        assert_eq!(rig.at(NEW).await, is(B.0, 3, "pin"));
        rig.clean();
    }
}

#[tokio::test]
async fn a_saved_answer_needs_no_place_that_can_be_read() {
    let mut rig = Rig::new().await;
    let m = ask("move-1", B.0, OPUS);
    assert_eq!(rig.asked(&m).await.state, State::Done);
    rig.stop();
    revise(&rig.p, "coordinator", ARCHITECT, |r| *r = json!({"seat":1})).await;
    let again = rig.asked(&m).await;
    assert!(again.repeated, "{again:?}");
    assert_eq!(again.value, Some(json!({"number":2})));
    // Without a saved answer nothing is known.
    let other = rig.asked(&ask("move-2", A.0, OPUS)).await;
    assert_eq!(other.state, State::Accepted);
}
