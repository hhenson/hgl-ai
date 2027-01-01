#![cfg(feature = "integration")]
//! The coordinator on a live v3 JetStream layout: its EVT history, and the
//! built program from an assignment to the end of the task. The other units
//! play contract examples. Paths are from the unit's own directory, which a
//! packed test has too (pack.sh).
use futures::StreamExt;
use hgl_ai_coordinator::{Dispatch, Inbox, Notes, read_history};
use hgl_ai_kit::{
    About, Ctx, Deliveries, Draft, Handled, Hub, Message, Place, Reply, Seat, Unit, UtcClock,
    hub::{EVENTS, NOTES, nats::NatsHub},
    testing::{
        hub_process::OwnedDir,
        layout::{LaidOut, Layout},
    },
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::Arc,
};

fn example(name: &str) -> Value {
    serde_json::from_slice(&fs::read(format!("../../contracts/{name}.json")).unwrap()).unwrap()
}

/// Publish a contract example again under a fresh ID.
async fn publish(hub: &NatsHub, name: &str, id: &str) -> u64 {
    let e = example(name);
    let mut draft = Draft::new(e["env"]["kind"].as_str().unwrap(), e["body"].clone())
        .v(e["env"]["v"].as_u64().unwrap() as u32)
        .id(id);
    if !e["env"]["about"].is_null() {
        let about: About = serde_json::from_value(e["env"]["about"].clone()).unwrap();
        draft = draft.about(about);
    }
    if let (Some(seat), Some(role)) = (e["env"]["seat"].as_str(), e["env"]["role"].as_str()) {
        draft = draft.from_seat(seat, role);
    }
    hub.publish(draft).await.unwrap().place.seq
}

async fn next(d: &mut Deliveries) -> (Message, hgl_ai_kit::Delivery) {
    let d = d.next().await.unwrap().unwrap();
    (d.message.clone().unwrap(), d)
}

const ISSUE: &str = "forge/evt.forge.issue.v1.examples/ok/closed";
const RECEIPT: &str = "roles/evt.roles.receipt.v2.examples/ok/findings";

#[tokio::test]
async fn history_shows_what_the_durable_passed_by() {
    let layout = Layout::read("../../contracts".as_ref()).unwrap();
    let live = LaidOut::start(&layout, &["coordinator", "forge", "bridge.host-a"]).await;
    let clock = || Arc::new(UtcClock);
    let hub = live.connect("coordinator", clock()).await.unwrap();
    let forge = live.connect("forge", clock()).await.unwrap();
    let bridge = live.connect("bridge.host-a", clock()).await.unwrap();
    let read = async |after, through| {
        let mut ids = Vec::new();
        let gap = read_history(&hub, after, through, 4, |m| {
            ids.push((m.place.seq, m.env.id))
        })
        .await
        .unwrap();
        (gap, ids)
    };

    // Slice 2 never took receipts. Acknowledging a later issue moves its
    // floor past a receipt it was never given, and an upgrade to the new
    // filters does not bring that receipt back.
    let slice_two = ["evt.forge.issue".to_owned()];
    let slice_three = ["evt.forge.issue".to_owned(), "evt.roles.receipt".to_owned()];
    let mut old = hub.consume("coordinator", &slice_two).await.unwrap();
    let before = publish(&forge, ISSUE, "issue-before").await;
    let skipped = publish(&bridge, RECEIPT, "skipped-receipt").await;
    let after = publish(&forge, ISSUE, "issue-after").await;
    for want in [before, after] {
        let (m, d) = next(&mut old).await;
        assert_eq!(m.place.seq, want);
        d.ack().await.unwrap();
    }
    let place = Place::new(EVENTS, skipped);
    assert!(
        hub.settled("coordinator", "coordinator", &place)
            .await
            .unwrap()
    );
    drop(old);
    let mut new = hub.consume("coordinator", &slice_three).await.unwrap();
    let last = publish(&bridge, RECEIPT, "copy-of-receipt").await;
    let (m, d) = next(&mut new).await;
    assert_eq!(m.place.seq, last);

    // The history has it, in order, before the delivery is acknowledged.
    let all = [
        (before, "issue-before".to_owned()),
        (skipped, "skipped-receipt".to_owned()),
        (after, "issue-after".to_owned()),
        (last, "copy-of-receipt".to_owned()),
    ];
    assert_eq!(read(before - 1, last).await, (None, all.to_vec()));
    assert_eq!(read(skipped, last).await, (None, all[2..].to_vec()));
    assert_eq!(read(last, last).await, (None, Vec::new()));
    d.ack().await.unwrap();

    // Once the stream drops it, the floor looks the same and the read
    // stops there.
    let evt = live.admin().get_stream(EVENTS).await.unwrap();
    assert!(evt.delete_message(skipped).await.unwrap());
    assert!(
        hub.settled("coordinator", "coordinator", &place)
            .await
            .unwrap()
    );
    assert_eq!(
        read(before - 1, last).await,
        (Some(skipped), all[..1].to_vec())
    );
    assert_eq!(read(skipped, last).await, (None, all[2..].to_vec()));
}

/// The service, stopped when dropped.
struct Program(Child);

/// The built program: the pack's, one level above this test, else the one that
/// Cargo names when it runs the test. Cargo can keep the two in different
/// directories, and a packed test may hold no path of the build (pack.sh).
fn program() -> Command {
    let test = std::env::current_exe().unwrap();
    let packed = test.ancestors().nth(2).unwrap().join("hgl-ai-coordinator");
    let program = if packed.exists() {
        packed
    } else {
        std::env::var_os("CARGO_BIN_EXE_hgl-ai-coordinator")
            .expect("no program beside this test, and none named by Cargo")
            .into()
    };
    Command::new(program)
}

impl Program {
    fn start(settings: &Path) -> Self {
        let mut c = program();
        c.env("HGL_AI_HOST_FILE", settings);
        Self(c.spawn().unwrap_or_else(|e| panic!("{c:?}: {e}")))
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Take one closing note, then stop.
struct OneNote(std::sync::atomic::AtomicBool);

#[async_trait::async_trait]
impl Notes for OneNote {
    async fn send(&self, hub: &dyn Hub, seat: &Seat, note: Draft) -> anyhow::Result<u64> {
        if note.kind == "note.landed" && self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("stopped between two recipients");
        }
        Inbox.send(hub, seat, note).await
    }
}

const FIRST: u64 = 2385;
const SECOND: u64 = 2386;

fn labelled(issue: u64) -> Value {
    let mut body = example("forge/evt.forge.issue.v1.examples/ok/labelled")["body"].clone();
    body["number"] = json!(issue);
    body
}

fn closed(issue: u64) -> Value {
    json!({"kind":"issue-closed","number":issue,"closed_at":"2026-12-20T09:00:00Z"})
}

struct Played {
    forge: NatsHub,
    state: NatsHub,
    lander: NatsHub,
    bridge: NatsHub,
}

impl Played {
    async fn issue(&self, id: &str, body: Value) -> u64 {
        let about = About {
            repo: Some("hgl-ai".into()),
            ..About::default()
        };
        let event = Draft::new("evt.forge.issue", body).id(id).about(about);
        self.forge.publish(event).await.unwrap().place.seq
    }

    /// Label an issue ready, and fold it as the state unit does.
    async fn label(&self, issue: u64) -> u64 {
        let place = self.label_alone(issue).await;
        self.fold(issue, place).await;
        place
    }

    async fn label_alone(&self, issue: u64) -> u64 {
        let id = format!("labelled-{issue}");
        self.issue(&id, labelled(issue)).await
    }

    async fn fold(&self, issue: u64, place: u64) {
        let id = format!("labelled-{issue}");
        let mut task = example("state/doc.state.task.v1.examples/ok/ready");
        task["issue"] = json!(issue);
        task["folded"] = json!({"place":place,"id":id});
        let key = format!("doc.state.task.hgl-ai.{issue}");
        self.state.doc_create(&key, task).await.unwrap();
    }

    async fn land(&self, id: &str) -> u64 {
        let e = example("lander/evt.lander.landed.v1.examples/ok/by-rules");
        let mut about: About = serde_json::from_value(e["env"]["about"].clone()).unwrap();
        about.issue = Some(FIRST);
        let event = Draft::new("evt.lander.landed", e["body"].clone());
        self.lander
            .publish(event.id(id).about(about))
            .await
            .unwrap()
            .place
            .seq
    }

    /// Bind as asked: the worker's document first, then the answer.
    async fn bind(&self, binds: &mut Deliveries) -> Seat {
        let (request, d) = next(binds).await;
        assert_eq!(request.env.kind, "req.bridge.bind");
        let mut binding = request.body.clone();
        let worker = binding.as_object_mut().unwrap().remove("worker").unwrap();
        let seat: Seat = serde_json::from_value(worker).unwrap();
        self.seat(&seat, json!([binding])).await;
        let reply = Reply::done().body(&request.env.id);
        self.bridge.answer(&request, reply).await.unwrap();
        d.ack().await.unwrap();
        seat
    }

    async fn seat(&self, seat: &Seat, bindings: Value) {
        let key = format!("doc.bridge.seat.{}", seat.key().unwrap());
        let parts = json!(seat);
        let doc = json!({"seat":seat,"repo":parts["repo"],"issue":parts["issue"],
            "bindings":bindings});
        self.bridge.doc_create(&key, doc).await.unwrap();
    }

    /// The seat's next notes.
    async fn notes(&self, seat: &Seat, kinds: &[&str]) -> Vec<Message> {
        // One reader for each seat.
        let durable = seat.key().unwrap().replace('.', "-");
        let inbox = self.bridge.note_inbox(&durable, seat).await.unwrap();
        let mut notes = inbox.deliveries;
        let mut got = Vec::new();
        for kind in kinds {
            let (note, d) = next(&mut notes).await;
            assert_eq!(note.env.kind, *kind, "{seat:?}");
            d.ack().await.unwrap();
            got.push(note);
        }
        got
    }
}

/// The kinds that a stream holds, in order.
async fn stored(live: &LaidOut, name: &str) -> Vec<String> {
    let stream = live.admin().get_stream(name).await.unwrap();
    let last = stream.get_info().await.unwrap().state.last_sequence;
    let mut kinds = Vec::new();
    for seq in 1..=last {
        let raw = stream.get_raw_message(seq).await.unwrap();
        let m = Message::decode(&raw.payload, Place::new(name, seq)).unwrap();
        kinds.push(m.env.kind);
    }
    kinds
}

const GATE: &str = "[github.gate.hgl-ai]\nreview_receipt = true\nlander_serves = true\n\
                    tier3_paths = [\"sensitive/\"]\n\
                    [github.gate.hgl-ai.units.repository]\nverdicts = [\"linux-x86_64\"]\n\
                    [landing]\noverriders = []\n";

/// The identity of `unit`, that of `host` where its row gives each host one.
fn identity(layout: &Layout, unit: &str, host: &str) -> String {
    match layout.units.iter().any(|u| u.unit == unit && u.per_host) {
        true => format!("{unit}.{host}"),
        false => unit.to_owned(),
    }
}

/// A live hub with the other units' documents, and the program's host file.
async fn rig(edit: impl FnOnce(&mut Value)) -> (LaidOut, Played, OwnedDir, PathBuf) {
    let layout = Layout::read("../../contracts".as_ref()).unwrap();
    let builder = identity(&layout, "builder", "host-a");
    let units = [
        "coordinator",
        "operator",
        "forge",
        "state",
        "lander",
        "rules",
        "usage",
        "bridge.host-a",
        "bridge.host-b",
        &builder,
    ];
    let live = LaidOut::start(&layout, &units).await;
    let clock = || Arc::new(UtcClock);
    let mut rules = example("rules/doc.rules.v2.examples/ok/v3-accounts-mix-and-holds");
    rules["tasks_in_hand"] = json!(1);
    rules["mix"][0]["class"] = json!("complex");
    // One host, so one played bridge gets every bind.
    for a in rules["accounts"].as_object_mut().unwrap().values_mut() {
        a["host"] = json!("host-a");
    }
    let offers = rules["mix"][0]["models"].clone();
    for (i, offer) in offers.as_array().unwrap().iter().enumerate() {
        rules["models"][offer["model"].as_str().unwrap()] = json!({"family":format!("family-{i}")});
    }
    edit(&mut rules);
    let usage = live.connect("usage", clock()).await.unwrap();
    for (i, (name, a)) in rules["accounts"].as_object().unwrap().iter().enumerate() {
        let mut doc =
            example("usage/doc.usage.account.v1.examples/ok/v3-login-under-a-second-user");
        doc["login"] = json!(name);
        doc["account"] = json!(format!("{i:012x}"));
        for field in ["host", "runtime", "user"] {
            doc[field] = a[field].clone();
        }
        let key = format!(
            "doc.usage.account.{}.{i:012x}",
            a["runtime"].as_str().unwrap()
        );
        usage.doc_create(&key, doc).await.unwrap();
    }
    let owner = live.connect("rules", clock()).await.unwrap();
    owner.doc_create("doc.rules.rules", rules).await.unwrap();

    let dir = OwnedDir::new("coordinator").unwrap();
    let credential = dir.path().join("key");
    fs::write(&credential, live.credential("coordinator").render()).unwrap();
    let landing = dir.path().join("landing.toml");
    fs::write(&landing, GATE).unwrap();
    let settings = dir.path().join("settings.toml");
    fs::write(
        &settings,
        format!(
            "[coordinator]\nlanding = {landing:?}\nbind_seconds = 30\n\
             [coordinator.hub]\nurl = {:?}\ncredential = {credential:?}\n",
            live.url()
        ),
    )
    .unwrap();
    let played = Played {
        forge: live.connect("forge", clock()).await.unwrap(),
        state: live.connect("state", clock()).await.unwrap(),
        lander: live.connect("lander", clock()).await.unwrap(),
        bridge: live.connect("bridge.host-a", clock()).await.unwrap(),
    };
    (live, played, dir, settings)
}

#[tokio::test]
async fn the_built_program_ends_each_task_once_and_frees_its_place() {
    let (live, played, _dir, settings) = rig(|_| ()).await;
    let mut binds = played.bridge.requests("bridge").await.unwrap();

    // A coordinator that acknowledges nothing: it assigns the first task,
    // takes its landing and stops after one of the two notes.
    let ctx = Ctx {
        unit: "coordinator".into(),
        hub: Arc::new(
            live.connect("coordinator", Arc::new(UtcClock))
                .await
                .unwrap(),
        ),
    };
    let stopped = Dispatch {
        notes: Arc::new(OneNote(false.into())),
        landing: toml::from_str(GATE).unwrap(),
        bind_seconds: 30,
        tuning: Default::default(),
        kept: Default::default(),
    };
    let at = async |seq| {
        let place = Place::new(EVENTS, seq);
        ctx.hub.read_at(&place).await.unwrap().unwrap()
    };
    let label = at(played.label(FIRST).await).await;
    let (assigned, first) = tokio::join!(stopped.handle(&ctx, &label), played.bind(&mut binds));
    assert_eq!(assigned, Handled::Done);
    let topic = Seat::Topic {
        name: "arch".into(),
        repo: "hgl-ai".into(),
        issue: FIRST,
    };
    let bound = json!([{"number":1,"host":"host-a"}]);
    played.seat(&topic, bound).await;
    let landing = at(played.land("landed-first").await).await;
    let cut = stopped.handle(&ctx, &landing).await;
    assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
    drop(stopped);

    // The program gets each event anew. N is 1, so the second task starts
    // only because the first one has ended.
    played.label(SECOND).await;
    let _program = Program::start(&settings);
    let second = played.bind(&mut binds).await;
    for (seat, kinds) in [
        (&first, &["note.assign", "note.landed"][..]),
        (&topic, &["note.landed"]),
        (&second, &["note.assign"]),
    ] {
        played.notes(seat, kinds).await;
    }

    // The landing again under its own ID, and the close that it brings.
    played.land("landed-again").await;
    played.issue("closed-first", closed(FIRST)).await;
    played.issue("closed-second", closed(SECOND)).await;
    played.notes(&second, &["note.closed"]).await;

    let mut kinds = stored(&live, NOTES).await;
    kinds.sort();
    assert_eq!(
        kinds,
        [
            "note.assign",
            "note.assign",
            "note.closed",
            "note.landed",
            "note.landed"
        ]
    );
}

#[tokio::test]
async fn the_built_program_states_each_account_and_follows_the_rules() {
    let (live, _played, _dir, settings) = rig(|_| ()).await;
    let clock = || Arc::new(UtcClock);
    let hub = live.connect("coordinator", clock()).await.unwrap();
    let mut docs = hub.doc_watch("doc.coordinator.accounts").await.unwrap();
    let _program = Program::start(&settings);
    let first = docs.next().await.unwrap().unwrap().value;
    let held = &first["accounts"]["claude-b"];
    assert_eq!(held["cause"], "hold", "{first}");
    assert_eq!(held["detail"], "plan change");

    let rules = live.connect("rules", clock()).await.unwrap();
    let mut doc = rules.doc_get("doc.rules.rules").await.unwrap().unwrap();
    doc.value["dispatch_hold"]["holds"] = json!([]);
    rules
        .doc_update("doc.rules.rules", doc.value, doc.revision)
        .await
        .unwrap();
    let next = docs.next().await.unwrap().unwrap().value;
    assert_eq!(next["accounts"]["claude-b"]["open"], true, "{next}");
}

const HEAD: &str = "0e9d8c7b6a5f4e3d2c1b0a99887766554433221f";
const NEXT: &str = "7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e0f9a8b";
const MAIN: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9011223344";
const REVIEWER: &str = "gemini-4-neon";
const FINAL: &str = "gemini-4-carbon";
/// The first turn of the task, and the head that it starts at.
const TURN: (&str, &str) = (
    "20261219T083000Z-host-a-impl-1-1",
    "4f1c0b9a7e2d5c3b8a6f0e1d2c3b4a5968778695",
);

/// The first task's change at a head.
fn at(head: &str) -> About {
    About {
        repo: Some("hgl-ai".into()),
        issue: Some(FIRST),
        pr: Some(40),
        head: Some(head.into()),
        ..About::default()
    }
}

impl Played {
    /// What the forge says of the change that this family wrote at `head`,
    /// and that it is Ready.
    async fn offer(&self, family: &str, turn: (&str, &str), head: &str, files: &str) {
        let (turn, start) = turn;
        let forge = async |name: &str, kind: &str| {
            let path = format!("forge/evt.forge.pr.v1.examples/ok/{name}");
            let mut body = example(&path)["body"].clone();
            if kind == "files" {
                body["whole"] = json!(true);
            }
            let id = format!("{kind}-{head}");
            let event = Draft::new("evt.forge.pr", body).id(id).about(at(head));
            self.forge.publish(event).await.unwrap();
        };
        let mut ended = example("bridge/evt.bridge.turn.v2.examples/ok/ended")["body"].clone();
        ended["id"] = json!(turn);
        ended["family"] = json!(family);
        ended["seat"]["repo"] = json!("hgl-ai");
        ended["seat"]["issue"] = json!(FIRST);
        ended["task"] = json!({"repo":"hgl-ai","issue":FIRST});
        ended["start_head"] = json!(start);
        ended["end_head"] = json!(head);
        let task = About {
            pr: None,
            head: None,
            ..at(head)
        };
        let turn = Draft::new("evt.bridge.turn", ended).v(2).id(turn);
        self.bridge.publish(turn.about(task)).await.unwrap();
        forge("unlabelled", "labels").await;
        forge(files, "files").await;
        forge("read", "read").await;
        let ready = Draft::new("evt.roles.ready", json!({"text":"Ready"}))
            .id(format!("ready-{head}"))
            .from_seat("seat-a", "implementor");
        self.bridge.publish(ready.about(at(head))).await.unwrap();
    }

    /// The reviewer's receipt for the request that it got.
    async fn review(&self, request: &Message, model: &str, verdict: &str) {
        let seat = request.env.recipient().unwrap();
        let about = request.env.about.clone().unwrap();
        let body = json!({"repo":"hgl-ai","pr":40,"head":about.head,"main":MAIN,"reviewer":seat,
            "family":"gemini","model":model,"receipt_effort":"high","verdict":verdict,
            "evidence":"P1 `src/a.rs:3` wrong",
            "receipt_checkout":{"request":request.place.seq,"main":MAIN,"base":"main"}});
        let receipt = Draft::new("evt.roles.receipt", body)
            .v(2)
            .id(format!("receipt-{model}-{verdict}"))
            .from_parts(seat, "reviewer")
            .binding("codex-b", model);
        self.bridge.publish(receipt.about(about)).await.unwrap();
    }
}

#[tokio::test]
async fn the_built_program_takes_a_task_from_ready_through_a_send_back_to_its_landing() {
    let (live, played, _dir, settings) = rig(|rules| {
        rules["review"] =
            example("rules/doc.rules.v2.examples/ok/review-2026-12-14")["review"].clone();
        rules["models"]["claude-opus-5-5"] = json!({"family":"claude"});
        rules["models"][REVIEWER] = json!({"family":"gemini"});
        let offer = json!({"model":REVIEWER,"accounts":["codex-b"]});
        let implement = rules["mix"][0].clone();
        rules["mix"] = json!([implement,
            {"role":"review","class":"complex","models":[offer]},
            {"role":"review-final","class":"complex","models":[offer]}]);
    })
    .await;
    let mut binds = played.bridge.requests("bridge").await.unwrap();
    let mut asks = played.lander.requests("lander").await.unwrap();
    // N is 1: the second task waits all the way.
    played.label(FIRST).await;
    played.label(SECOND).await;
    let _program = Program::start(&settings);
    let author = played.bind(&mut binds).await;
    played.notes(&author, &["note.assign"]).await;

    played
        .offer("claude", TURN, HEAD, "opened-with-files")
        .await;
    let reviewer = played.bind(&mut binds).await;
    let first = played.notes(&reviewer, &["note.review"]).await.remove(0);
    played.review(&first, REVIEWER, "findings").await;
    let back = played.notes(&author, &["note.sendback"]).await.remove(0);
    assert!(back.body["text"].as_str().unwrap().contains("src/a.rs:3"));

    let turn = ("20261219T093000Z-host-a-impl-1-2", HEAD);
    played
        .offer("claude", turn, NEXT, "synchronized-with-files")
        .await;
    // The same reviewer looks again at the corrected head, with no new bind.
    let again = played.notes(&reviewer, &["note.review"]).await.remove(0);
    let about = again.env.about.as_ref().unwrap();
    assert_eq!(about.head.as_deref(), Some(NEXT));
    assert_eq!(again.body["review"]["round"], 2);
    played.review(&again, REVIEWER, "clean").await;
    let (ask, d) = next(&mut asks).await;
    assert_eq!(ask.env.kind, "req.lander.land");
    assert_eq!(ask.env.about.as_ref().unwrap().head.as_deref(), Some(NEXT));
    let reply = Reply::done().body(&ask.env.id);
    played.lander.answer(&ask, reply).await.unwrap();
    d.ack().await.unwrap();

    let merge = example("lander/evt.lander.landed.v1.examples/ok/by-rules")["body"].clone();
    let landed = Draft::new("evt.lander.landed", merge).id("landed");
    played.lander.publish(landed.about(at(NEXT))).await.unwrap();
    for seat in [&author, &reviewer] {
        played.notes(seat, &["note.landed"]).await;
    }
    // Only now is there a place for the second task, which has no event of
    // its own to take it by (#3407).
    let second = played.bind(&mut binds).await;
    assert!(matches!(second, Seat::Worker { issue: SECOND, .. }));
    played.notes(&second, &["note.assign"]).await;
    assert_eq!(
        stored(&live, NOTES).await,
        [
            "note.assign",
            "note.review",
            "note.sendback",
            "note.review",
            "note.landed",
            "note.landed",
            "note.assign"
        ]
    );
}

/// Two review stages, each with a model of its own.
fn two_stages(rules: &mut Value) {
    rules["review"] = example("rules/doc.rules.v2.examples/ok/review-2026-12-19")["review"].clone();
    rules["models"]["claude-opus-5-5"] = json!({"family":"gpt"});
    for model in [REVIEWER, FINAL] {
        rules["models"][model] = json!({"family":"gemini"});
    }
    let implement = rules["mix"][0].clone();
    let offer = |model: &str| json!([{"model":model,"accounts":["codex-b"]}]);
    rules["mix"] = json!([implement,
        {"role":"review","class":"complex","models":offer(REVIEWER)},
        {"role":"review-final","class":"complex","models":offer(FINAL)}]);
}

impl Played {
    /// Take the first task through both reviews, which makes its ask due.
    async fn reviewed(&self, binds: &mut Deliveries) {
        let author = self.bind(binds).await;
        self.notes(&author, &["note.assign"]).await;
        self.offer("gpt", TURN, HEAD, "opened-with-files").await;
        for model in [REVIEWER, FINAL] {
            let reviewer = self.bind(binds).await;
            let request = self.notes(&reviewer, &["note.review"]).await.remove(0);
            self.review(&request, model, "clean").await;
        }
    }
}

/// Nothing has landed and nothing is queued, so no lander event names `main`
/// before this ask (#3386).
#[tokio::test]
async fn the_built_program_asks_for_the_first_landing_after_both_reviews() {
    let (live, played, _dir, settings) = rig(two_stages).await;
    let mut binds = played.bridge.requests("bridge").await.unwrap();
    let mut asks = played.lander.requests("lander").await.unwrap();
    played.label(FIRST).await;
    let _program = Program::start(&settings);
    played.reviewed(&mut binds).await;
    let (ask, d) = next(&mut asks).await;
    assert_eq!(ask.env.kind, "req.lander.land");
    assert_eq!(ask.env.about.as_ref().unwrap().head.as_deref(), Some(HEAD));
    let reply = Reply::done().body(&ask.env.id);
    played.lander.answer(&ask, reply).await.unwrap();
    d.ack().await.unwrap();
    let events = stored(&live, EVENTS).await;
    assert!(events.iter().all(|kind| !kind.starts_with("evt.lander.")));
}

/// The kit gives no other event while one is stuck, so an ask that has no
/// answer must not be stuck (#3407).
#[tokio::test]
async fn the_built_program_goes_on_while_the_lander_does_not_answer() {
    let (live, played, _dir, settings) = rig(|rules| {
        two_stages(rules);
        rules["tasks_in_hand"] = json!(2);
    })
    .await;
    let tuning = "[coordinator.tuning]\nland_ask_seconds = 1\nland_retry_seconds = 1\n";
    let text = fs::read_to_string(&settings).unwrap() + tuning;
    fs::write(&settings, text).unwrap();
    let mut binds = played.bridge.requests("bridge").await.unwrap();
    let mut asks = played.lander.requests("lander").await.unwrap();
    played.label(FIRST).await;
    let _program = Program::start(&settings);
    played.reviewed(&mut binds).await;
    let (ask, d) = next(&mut asks).await;
    assert_eq!(ask.env.kind, "req.lander.land");
    // The ask has no answer, and the second task still gets its worker.
    played.label(SECOND).await;
    let second = played.bind(&mut binds).await;
    assert!(matches!(second, Seat::Worker { issue: SECOND, .. }));
    played.notes(&second, &["note.assign"]).await;

    // No event comes with the answer. The timer finds it.
    let reply = Reply::done().body(&ask.env.id);
    played.lander.answer(&ask, reply).await.unwrap();
    d.ack().await.unwrap();
    let clock = Arc::new(UtcClock);
    let hub = live.connect("coordinator", clock).await.unwrap();
    let mut waits = hub.doc_watch("doc.coordinator.asks").await.unwrap();
    while waits.next().await.unwrap().unwrap().value["asks"] != json!([]) {}
}

impl Played {
    /// Take the next ask for the landing, by its own id.
    async fn asked(&self, asks: &mut Deliveries) -> Message {
        let (ask, d) = next(asks).await;
        assert_eq!(ask.env.kind, "req.lander.land");
        assert_eq!(ask.env.about.as_ref().unwrap().head.as_deref(), Some(HEAD));
        let reply = Reply::done().body(&ask.env.id);
        self.lander.answer(&ask, reply).await.unwrap();
        d.ack().await.unwrap();
        ask
    }

    /// The builder said that it did not run the gate of this ask.
    async fn no_gate(&self, ask: &Message) {
        let mut body = example("lander/evt.lander.refused.v1.examples/ok/not-run")["body"].clone();
        body["request"] = json!(ask.env.id);
        body["main"] = json!(MAIN);
        let id = format!("refused-{}", ask.env.id);
        let no = Draft::new("evt.lander.refused", body).id(id);
        self.lander.publish(no.about(at(HEAD))).await.unwrap();
    }

    async fn landed(&self) {
        let merge = example("lander/evt.lander.landed.v1.examples/ok/by-rules")["body"].clone();
        let landed = Draft::new("evt.lander.landed", merge).id("landed");
        self.lander.publish(landed.about(at(HEAD))).await.unwrap();
    }
}

/// The coordinator's decisions of this action.
async fn decided(live: &LaidOut, action: &str) -> Vec<Value> {
    let stream = live.admin().get_stream(EVENTS).await.unwrap();
    let last = stream.get_info().await.unwrap().state.last_sequence;
    let mut found = Vec::new();
    for seq in 1..=last {
        let raw = stream.get_raw_message(seq).await.unwrap();
        let m = Message::decode(&raw.payload, Place::new(EVENTS, seq)).unwrap();
        if m.env.kind == "evt.coordinator.decision" && m.body["action"] == action {
            found.push(m.body);
        }
    }
    found
}

/// The builder does not run the gate once, and then it passes (#3908).
#[tokio::test]
async fn the_built_program_lands_a_change_whose_gate_was_not_run_once() {
    let (live, played, _dir, settings) = rig(|rules| {
        two_stages(rules);
        rules["stall_limits"]["not_run_wait"] = json!("1s");
    })
    .await;
    let mut binds = played.bridge.requests("bridge").await.unwrap();
    let mut asks = played.lander.requests("lander").await.unwrap();
    played.label(FIRST).await;
    let _program = Program::start(&settings);
    played.reviewed(&mut binds).await;
    let first = played.asked(&mut asks).await;
    played.no_gate(&first).await;
    // No other event comes. The coordinator asks by itself.
    let second = played.asked(&mut asks).await;
    assert_ne!(first.env.id, second.env.id);
    played.landed().await;
    let author = Seat::Worker {
        role: "impl".into(),
        repo: "hgl-ai".into(),
        issue: FIRST,
    };
    played.notes(&author, &["note.landed"]).await;
    assert!(decided(&live, "escalate").await.is_empty());
    let reviews = stored(&live, NOTES).await;
    let reviews = reviews.iter().filter(|kind| *kind == "note.review");
    assert_eq!(reviews.count(), 2);
}

/// The gate never runs: one escalation, and then the operator's word (#3908).
#[tokio::test]
async fn the_built_program_tells_the_controller_once_of_a_gate_that_never_runs() {
    let (live, played, dir, settings) = rig(|rules| {
        two_stages(rules);
        rules["tasks_in_hand"] = json!(2);
        rules["stall_limits"]["not_run_wait"] = json!("0s");
    })
    .await;
    let mut binds = played.bridge.requests("bridge").await.unwrap();
    let mut asks = played.lander.requests("lander").await.unwrap();
    played.label(FIRST).await;
    let _program = Program::start(&settings);
    played.reviewed(&mut binds).await;
    let mut ids = std::collections::BTreeSet::new();
    for _ in 0..4 {
        let ask = played.asked(&mut asks).await;
        played.no_gate(&ask).await;
        ids.insert(ask.env.id);
    }
    assert_eq!(ids.len(), 4);
    // The second task's worker comes after all of that.
    played.label(SECOND).await;
    let second = played.bind(&mut binds).await;
    assert!(matches!(second, Seat::Worker { issue: SECOND, .. }));
    let told = decided(&live, "escalate").await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["to"], "controller");
    let reason = told[0]["reason"].as_str().unwrap();
    assert!(reason.contains("the gate was not run"), "{reason}");
    assert!(reason.contains("no builder"), "{reason}");
    let controller = Seat::Control {
        name: "controller".into(),
    };
    let notes = played.notes(&controller, &["note.escalate"]).await;
    let text = notes[0].body["text"].as_str().unwrap();
    assert!(text.contains("the gate was not run"), "{text}");

    let task = format!("doc.state.task.hgl-ai.{FIRST}");
    let mut doc = played.state.doc_get(&task).await.unwrap().unwrap();
    doc.value["pr"] = json!({"number":40,"head":HEAD});
    let write = played.state.doc_update(&task, doc.value, doc.revision);
    write.await.unwrap();
    let common = dir.path().join("operator.toml");
    let credential = dir.path().join("operator-key");
    fs::write(&credential, live.credential("operator").render()).unwrap();
    let url = live.url();
    let table = format!("[hub]\nurl = {url:?}\ncredential = {credential:?}\n");
    fs::write(&common, table).unwrap();
    let step = async {
        let mut c = program();
        c.args(["coordinator", "override", "step", "hgl-ai#2385", "land"])
            .args([
                "--reason",
                "the disk is free",
                "--id",
                "ov-1",
                "--host-file",
            ])
            .arg(&common);
        let out = tokio::task::spawn_blocking(move || c.output().unwrap());
        let out = out.await.unwrap();
        let error = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(0), "{error}");
        String::from_utf8(out.stdout).unwrap()
    };
    let (said, ask) = tokio::join!(step, played.asked(&mut asks));
    assert_eq!(said, "done ov-1\n");
    assert!(ids.insert(ask.env.id));
    let steps = decided(&live, "land").await;
    assert_eq!(steps.last().unwrap()["override"], json!({"request":"ov-1"}));
}

/// A builder that restarts leaves a worker's build not run (#3729).
#[tokio::test]
async fn the_built_program_asks_again_for_a_workers_build_that_was_not_run() {
    let (live, played, _dir, settings) =
        rig(|rules| rules["stall_limits"]["not_run_wait"] = json!("1s")).await;
    let clock = Arc::new(UtcClock);
    let layout = Layout::read("../../contracts".as_ref()).unwrap();
    let builder = identity(&layout, "builder", "host-a");
    let builder = live.connect(&builder, clock).await.unwrap();
    let mut asks = builder.requests("builder").await.unwrap();
    let mut binds = played.bridge.requests("bridge").await.unwrap();
    played.label(FIRST).await;
    let _program = Program::start(&settings);
    let author = played.bind(&mut binds).await;
    played.notes(&author, &["note.assign"]).await;

    let e = example("builder/evt.builder.not_run.v1.examples/ok/ready-worker");
    let mut body = e["body"].clone();
    body["notify_parts"] = json!(author);
    let about = About {
        repo: Some("hgl-ai".into()),
        issue: Some(FIRST),
        ask: Some("ask-1".into()),
        ..About::default()
    };
    let not_run = Draft::new("evt.builder.not_run", body.clone())
        .id("not-run-1")
        .about(about);
    let place = builder.publish(not_run).await.unwrap().place.seq;
    let mut seat = example("state/doc.state.seat.v2.examples/ok/v3-worker-bound");
    seat["parts"] = json!(author);
    seat["task"] = json!({"repo":"hgl-ai","issue":FIRST});
    seat["folded"] = json!({"place":place,"id":"not-run-1"});
    seat["waits"] = json!({"on":"build","since":"20261220T100100Z","ask":"ask-1",
        "result":"not-run","reason":body["reason"],"build_id":body["id"]});
    let key = format!("doc.state.seat.{}", author.key().unwrap());
    played.state.doc_create(&key, seat).await.unwrap();

    let (ask, d) = next(&mut asks).await;
    assert_eq!(ask.env.kind, "req.builder.again");
    assert_eq!(ask.body, json!({"id":body["id"]}));
    let mut reply = Reply::accepted();
    reply.value = Some(json!({"id":"20261220-100300-ab0008"}));
    let reply = reply.body(&ask.env.id);
    builder.answer(&ask, reply).await.unwrap();
    d.ack().await.unwrap();
    // It has the answer once nothing is listed any more.
    let hub = live.connect("coordinator", Arc::new(UtcClock)).await;
    let mut waits = hub
        .unwrap()
        .doc_watch("doc.coordinator.reruns")
        .await
        .unwrap();
    while waits.next().await.unwrap().unwrap().value["asks"] != json!([]) {}
    assert!(decided(&live, "escalate").await.is_empty());
}

/// State can be behind the coordinator. The label is done with all the same,
/// and the document alone brings the worker (#3559).
#[tokio::test]
async fn the_built_program_starts_a_task_whose_document_comes_after_its_label() {
    let (live, played, _dir, settings) = rig(|_| ()).await;
    let mut binds = played.bridge.requests("bridge").await.unwrap();
    let clock = Arc::new(UtcClock);
    let hub = live.connect("coordinator", clock).await.unwrap();
    let mut waits = hub.doc_watch("doc.coordinator.waits").await.unwrap();
    let place = played.label_alone(FIRST).await;
    let _program = Program::start(&settings);
    let wait = json!([{"repo":"hgl-ai","issue":FIRST,"through":place,"on":"task"}]);
    while waits.next().await.unwrap().unwrap().value["waits"] != wait {}
    played.fold(FIRST, place).await;
    let first = played.bind(&mut binds).await;
    assert!(matches!(first, Seat::Worker { issue: FIRST, .. }));
    played.notes(&first, &["note.assign"]).await;
    while waits.next().await.unwrap().unwrap().value["waits"] != json!([]) {}
}

/// The kit gives the merge only once the landing is done with, and the
/// landing can come first (#3407).
#[tokio::test]
async fn the_built_program_keeps_a_landing_that_comes_before_its_merge() {
    let (_live, played, _dir, settings) = rig(|_| ()).await;
    let mut binds = played.bridge.requests("bridge").await.unwrap();
    // N is 1: the second task waits for the end of the first.
    played.label(FIRST).await;
    played.label(SECOND).await;
    let _program = Program::start(&settings);
    let author = played.bind(&mut binds).await;
    played.notes(&author, &["note.assign"]).await;
    let forge = async |name: &str, head: &str| {
        let body = example(&format!("forge/evt.forge.pr.v1.examples/ok/{name}"))["body"].clone();
        let event = Draft::new("evt.forge.pr", body).id(name).about(at(head));
        played.forge.publish(event).await.unwrap();
    };
    forge("opened-with-files", HEAD).await;
    let merge = example("lander/evt.lander.landed.v1.examples/ok/by-rules")["body"].clone();
    let landed = Draft::new("evt.lander.landed", merge).id("landed");
    played.lander.publish(landed.about(at(NEXT))).await.unwrap();
    forge("merged", NEXT).await;
    played.notes(&author, &["note.landed"]).await;
    let second = played.bind(&mut binds).await;
    assert!(matches!(second, Seat::Worker { issue: SECOND, .. }));
}

/// The bridge is played: it clears the worker of the closed issue, and binds it
/// anew once the issue is open and labelled again (#4450).
#[tokio::test]
async fn the_built_program_assigns_a_worker_to_an_issue_that_is_opened_again() {
    let (_live, played, _dir, settings) = rig(|_| ()).await;
    let mut binds = played.bridge.requests("bridge").await.unwrap();
    played.label(FIRST).await;
    let _program = Program::start(&settings);
    let worker = played.bind(&mut binds).await;
    played.notes(&worker, &["note.assign"]).await;
    played.issue("closed-first", closed(FIRST)).await;
    played.notes(&worker, &["note.closed"]).await;

    let revise = async |hub: &NatsHub, key: &str, edit: &dyn Fn(&mut Value)| {
        let mut doc = hub.doc_get(key).await.unwrap().unwrap();
        edit(&mut doc.value);
        hub.doc_update(key, doc.value, doc.revision).await.unwrap();
    };
    let seat = format!("doc.bridge.seat.{}", worker.key().unwrap());
    revise(&played.bridge, &seat, &|d| d["cleared"] = json!(true)).await;
    let mut cleared =
        example("bridge/evt.bridge.seat.v1.examples/ok/cleared-pending")["body"].clone();
    cleared["host"] = json!("host-a");
    cleared["seat"] = json!(worker);
    cleared["task"] = json!({"repo":"hgl-ai","issue":FIRST});
    let cleared = Draft::new("evt.bridge.seat", cleared).id("cleared-first");
    played.bridge.publish(cleared).await.unwrap();

    let opened = json!({"kind":"issue-opened","number":FIRST});
    played.issue("opened-again", opened).await;
    let place = played.issue("labelled-again", labelled(FIRST)).await;
    let task = format!("doc.state.task.hgl-ai.{FIRST}");
    revise(&played.state, &task, &|d| {
        d["folded"] = json!({"place":place,"id":"labelled-again"});
    })
    .await;

    let (request, d) = next(&mut binds).await;
    assert_eq!(request.body["worker"], json!(worker));
    assert_eq!(request.body["number"], 2);
    assert_eq!(request.body["again"], true);
    let mut binding = request.body.clone();
    binding.as_object_mut().unwrap().remove("worker");
    revise(&played.bridge, &seat, &|d| {
        d["cleared"] = json!(false);
        d["bindings"].as_array_mut().unwrap().push(binding.clone());
    })
    .await;
    let reply = Reply::done().body(&request.env.id);
    played.bridge.answer(&request, reply).await.unwrap();
    d.ack().await.unwrap();
    played.notes(&worker, &["note.assign"]).await;
}

#[tokio::test]
async fn the_built_program_starts_the_task_that_the_operator_names() {
    let (live, played, dir, settings) = rig(|_| ()).await;
    let mut binds = played.bridge.requests("bridge").await.unwrap();
    // N is 1: the first task has its worker, and the second waits.
    let first = played.label(FIRST).await;
    let second = played.label(SECOND).await;
    let hub = live.connect("coordinator", Arc::new(UtcClock)).await;
    let ctx = Ctx {
        unit: "coordinator".into(),
        hub: Arc::new(hub.unwrap()),
    };
    let stopped = Dispatch {
        notes: Arc::new(Inbox),
        landing: toml::from_str(GATE).unwrap(),
        bind_seconds: 30,
        tuning: Default::default(),
        kept: Default::default(),
    };
    for place in [first, second] {
        let place = Place::new(EVENTS, place);
        let label = ctx.hub.read_at(&place).await.unwrap().unwrap();
        if place.seq == first {
            let (done, _) = tokio::join!(stopped.handle(&ctx, &label), played.bind(&mut binds));
            assert_eq!(done, Handled::Done);
        } else {
            assert_eq!(stopped.handle(&ctx, &label).await, Handled::Done);
        }
    }
    drop(stopped);
    assert_eq!(stored(&live, NOTES).await, ["note.assign"]);

    let _program = Program::start(&settings);
    let common = dir.path().join("operator.toml");
    let credential = dir.path().join("operator-key");
    fs::write(&credential, live.credential("operator").render()).unwrap();
    let url = live.url();
    let table = format!("[hub]\nurl = {url:?}\ncredential = {credential:?}\n");
    fs::write(&common, table).unwrap();
    let ask = async || {
        let mut c = program();
        c.args(["coordinator", "override", "step", "hgl-ai#2386", "assign"])
            .args(["--reason", "first of all", "--id", "ov-1", "--host-file"])
            .arg(&common);
        let out = tokio::task::spawn_blocking(move || c.output().unwrap());
        let out = out.await.unwrap();
        let error = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(0), "{error}");
        String::from_utf8(out.stdout).unwrap()
    };
    let (said, seat) = tokio::join!(ask(), played.bind(&mut binds));
    // By the operator's identity, from the kit's record on the hub.
    let aside: Vec<_> = said.lines().collect();
    assert_eq!(
        aside[..2],
        [
            "done ov-1",
            "  set aside: tasks in hand: 1 of 1 (hgl-ai#2385)"
        ]
    );
    assert_eq!(aside.len(), 3, "{said}");
    assert!(aside[2].starts_with("  set aside: hgl-ai#2386 review-final needs"));
    assert!(aside[2].contains(r#"{\"family-1\"}"#), "{said}");
    assert!(matches!(seat, Seat::Worker { issue: SECOND, .. }));
    let notes = played.notes(&seat, &["note.assign"]).await;
    assert!(
        notes[0].body["text"]
            .as_str()
            .unwrap()
            .contains("first of all")
    );
    // The hub takes the ID once, so this is the first answer again.
    assert_eq!(ask().await, said);
    assert_eq!(stored(&live, NOTES).await, ["note.assign", "note.assign"]);
}

/// Run a reading command with the service's own host file, as the installed
/// front does.
fn show(settings: &Path, verb: &str, of: &str) -> (Option<i32>, Value) {
    let out = program()
        .args(["coordinator", verb, of, "--json", "--host-file"])
        .arg(settings)
        .output()
        .unwrap();
    let value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{verb} {of}: {e}: {}", String::from_utf8_lossy(&out.stderr)));
    (out.status.code(), value)
}

fn why(settings: &Path, task: &str) -> (Option<i32>, Value) {
    show(settings, "why", task)
}

/// The bridge of another host stored the parts. The program reads them with
/// no more than the rights that this unit's `unit.toml` gives it.
#[tokio::test]
async fn the_built_program_reads_a_long_message_of_another_host_whole() {
    let own = fs::read_to_string("unit.toml").unwrap();
    let layout = Layout::read("../../contracts".as_ref())
        .unwrap()
        .with_units(&[("unit.toml".into(), own)])
        .unwrap();
    let live = LaidOut::start(&layout, &["coordinator", "bridge.host-b"]).await;
    let clock = Arc::new(UtcClock);
    let bridge = live.connect("bridge.host-b", clock).await.unwrap();
    let dir = OwnedDir::new("coordinator-message").unwrap();
    let credential = dir.path().join("key");
    fs::write(&credential, live.credential("coordinator").render()).unwrap();
    let settings = dir.path().join("settings.toml");
    let url = live.url();
    let table = format!("[coordinator.hub]\nurl = {url:?}\ncredential = {credential:?}\n");
    fs::write(&settings, table).unwrap();

    let e = example("bridge/evt.bridge.turn.v3.examples/ok/ended-with-shared-message");
    let about: About = serde_json::from_value(e["env"]["about"].clone()).unwrap();
    let turn = "20261219T083000Z-host-b-impl-demo-12-1-2";
    let end = async |id: &str, summary: &str, cut: bool| {
        let mut body = e["body"].clone();
        body["id"] = json!(turn);
        body["host"] = json!("host-b");
        body["summary"] = json!(summary);
        body["summary_truncated"] = json!(cut);
        body["last_message_parts"] = json!(2);
        let event = Draft::new("evt.bridge.turn", body).v(3).id(id);
        let sent = bridge.publish(event.about(about.clone())).await.unwrap();
        sent.place.seq.to_string()
    };
    let store = async |id: &str, part: usize, text: &str| {
        let key = format!("doc.bridge.turn-message.{id}.{part}");
        let value = json!({"end":id,"turn":turn,"part":part,"text":text});
        bridge.doc_create(&key, value).await.unwrap();
    };

    // The first part is as long as a part may be.
    let parts = ["é".repeat(32_768), "\n\nLast paragraph.\n".to_owned()];
    let text = parts.concat();
    for (n, part) in parts.iter().enumerate() {
        store("long-end", n, part).await;
    }
    let summary = hgl_ai_kit::redact::single_line(&text, 8192);
    let place = end("long-end", &summary, true).await;
    let (code, value) = show(&settings, "turn-message", &place);
    assert_eq!(code, Some(0), "{}", value["error"]);
    assert!(value["message"] == text, "the message is not whole");

    // What the hub holds of the second part is no JSON.
    store("broken-end", 0, "Worked through ").await;
    let bucket = live.admin().get_key_value("doc_bridge").await.unwrap();
    bucket
        .put("turn-message.broken-end.1", "no JSON".into())
        .await
        .unwrap();
    let place = end("broken-end", "Worked through both cases.", false).await;
    let (code, value) = show(&settings, "turn-message", &place);
    assert_eq!(code, Some(0), "{value}");
    assert_eq!(
        value["message"],
        "Worked through both cases.\n… (part 2 of 2 of the complete message is invalid; \
         this is the summary in the turn record)"
    );

    // A read that the hub fails says nothing of a part.
    live.admin().delete_stream("KV_doc_bridge").await.unwrap();
    let (code, value) = show(&settings, "turn-message", &place);
    assert_ne!(code, Some(0), "{value}");
    assert!(value.get("message").is_none(), "{value}");
    assert!(
        value["error"].as_str().unwrap().contains("doc_bridge"),
        "{value}"
    );
}

#[tokio::test]
async fn the_built_program_shows_the_decisions_of_each_task_and_makes_none() {
    let (live, played, dir, settings) = rig(|_| ()).await;
    let clock = Arc::new(UtcClock);
    let hub = live.connect("coordinator", clock).await.unwrap();
    let decide = async |id: &str, issue: u64, reason: &str| {
        let e = example("coordinator/evt.coordinator.decision.v2.examples/ok/review");
        let mut body = e["body"].clone();
        body["reason"] = json!(reason);
        let mut about: About = serde_json::from_value(e["env"]["about"].clone()).unwrap();
        about.issue = Some(issue);
        let event = Draft::new("evt.coordinator.decision", body).v(2);
        let sent = hub.publish(event.id(id).about(about)).await.unwrap();
        sent.place.seq
    };
    for (id, issue) in [("d-1", FIRST), ("d-2", SECOND)] {
        let place = decide(id, issue, &format!("rules r7: {issue}")).await;
        let row = json!({"place":place,"id":id,"kind":"evt.coordinator.decision",
            "at":"20261219T090000Z","state":"QUEUED"});
        let doc = json!({"repo":"hgl-ai","issue":issue,"rows":[row],
            "folded":{"place":place,"id":id}});
        let key = format!("doc.state.timeline.hgl-ai.{issue}");
        played.state.doc_create(&key, doc).await.unwrap();
    }
    // State has yet to fold this one.
    decide("d-3", FIRST, "rules r8: again").await;

    let before = stored(&live, EVENTS).await;
    let first = why(&settings, "hgl-ai#2385");
    assert_eq!(first.0, Some(0), "{first:?}");
    let shown: Vec<_> = first.1["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| (d["id"].as_str().unwrap(), d["reason"].as_str().unwrap()))
        .collect();
    assert_eq!(
        shown,
        [("d-1", "rules r7: 2385"), ("d-3", "rules r8: again")]
    );
    assert_eq!(why(&settings, "hgl-ai#2385"), first);
    let second = why(&settings, "hgl-ai#2386");
    assert_eq!(second.1["decisions"].as_array().unwrap().len(), 1);
    assert_eq!(second.1["decisions"][0]["id"], "d-2");
    assert_eq!(stored(&live, EVENTS).await, before);
    assert_eq!(stored(&live, NOTES).await, Vec::<String>::new());
    assert!(hub.doc_keys("doc.coordinator.").await.unwrap().is_empty());

    assert_eq!(why(&settings, "hgl-ai#9999").0, Some(1));
    assert_eq!(why(&settings, "hgl-ai#0").0, Some(1));
    // The operator's file and identity: the common table alone.
    let common = dir.path().join("operator.toml");
    let credential = dir.path().join("operator-key");
    fs::write(&credential, live.credential("operator").render()).unwrap();
    let table = format!(
        "[hub]\nurl = {:?}\ncredential = {credential:?}\n",
        live.url()
    );
    fs::write(&common, table).unwrap();
    assert_eq!(why(&common, "hgl-ai#2385"), first);

    // Nothing listens on port 1.
    let away = dir.path().join("hub-away.toml");
    let table =
        format!("[coordinator.hub]\nurl = \"nats://127.0.0.1:1\"\ncredential = {credential:?}\n");
    fs::write(&away, table).unwrap();
    let (code, value) = why(&away, "hgl-ai#2385");
    assert_eq!(code, Some(10), "{value}");
    let error = value["error"].as_str().unwrap();
    assert!(error.starts_with("hub unreachable at "), "{error}");
}
