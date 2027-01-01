//! The sample unit's unit tests and contract tests, on the hub in memory.

#[path = "../../src/testing/data.rs"]
mod data;
mod sample;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use hgl_ai_kit::command::{self, Command, Done};
use hgl_ai_kit::hub::memory::{Ev, MemoryHub};
use hgl_ai_kit::testing::contract;
use hgl_ai_kit::testing::player::Player;
use hgl_ai_kit::{Clock, Ctx, Handled, Message, Reply, Running, Service, State, Unit};
use serde_json::{Value, json};

use sample::Sample;

fn contracts() -> Vec<PathBuf> {
    data::sample_contracts()
}

/// A host file in a directory of its own, which goes when the test is done with it.
struct HostFile(PathBuf);

impl std::ops::Deref for HostFile {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for HostFile {
    fn drop(&mut self) {
        if let Some(dir) = self.0.parent() {
            drop(std::fs::remove_dir_all(dir));
        }
    }
}

fn host_file(text: &str) -> HostFile {
    let dir = std::env::temp_dir().join(format!("kit-sample-{}", hgl_ai_kit::hub::new_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("host.toml");
    std::fs::write(&file, text).unwrap();
    HostFile(file)
}

const LATE_REASON: &str = "late: received after its until";

const HOST: &str = "[sample]\ngreeting = \"hello\"\n\n[other]\nkey = 1\n";

/// The sample unit's command.
struct SampleCommand;

impl Command for SampleCommand {
    fn unit(&self) -> &str {
        "sample"
    }
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }
    fn checks(&self, _: &command::Ctx) -> Vec<hgl_ai_kit::Check> {
        vec![hgl_ai_kit::Check::ok("greeting", "set")]
    }
    fn run(&self, _: &command::Ctx) -> anyhow::Result<Done> {
        anyhow::bail!("no such verb")
    }
}

/// The same commit as a service's `up` has, and in a build without a stamp none.
#[test]
fn a_commands_health_states_the_commit_of_its_build() {
    let args = ["--json".to_owned(), "health".to_owned()];
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let stdin = &mut std::io::empty();
    let code = command::run(&SampleCommand, &args, stdin, &mut out, &mut err);
    assert_eq!(code, 0);
    let health: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(health["unit"], "sample");
    let stamp = option_env!("HGL_AI_BUILD_COMMIT").map(Value::from);
    assert_eq!(health.get("running_commit"), stamp.as_ref());
}

async fn ask(player: &mut Player, running: &mut Running, what: &str, body: Value) -> Reply {
    let id = player.ask("sample", what, body).unwrap();
    running.wait(|s| s.answered.contains(&id)).await;
    reply_of(&player.reply(&id).expect("a reply").body)
}

fn reply_of(body: &Value) -> Reply {
    Reply::of(body).expect("a reply body").1
}

async fn ask_health(player: &mut Player, running: &mut Running) -> Value {
    let reply = ask(player, running, "health", json!({})).await;
    assert_eq!(reply.state, State::Done);
    reply.value.expect("health is a value")
}

fn say_example(text: &str) -> Value {
    json!({
        "env": { "id": "", "kind": "evt.feed.say", "v": 1, "time": "20261218T000000Z", "sender": "feed" },
        "body": { "text": text },
    })
}

fn say(player: &mut Player, text: &str) -> String {
    player.give(&say_example(text), false).unwrap().0
}

/// A unit that reads `doc.sample.slow` before it says a message, so that a test holds
/// it there by a gate of the hub; it counts the messages that it is given.
#[derive(Clone, Default)]
struct Slow {
    entered: Arc<AtomicUsize>,
    said: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Unit for Slow {
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        self.entered.fetch_add(1, Ordering::SeqCst);
        drop(ctx.hub.doc_get("doc.sample.slow").await);
        self.said.lock().unwrap().push(m.env.id.clone());
        Handled::Done
    }
}

async fn slow(player: &Player, unit: Slow) -> Running {
    Service::new("sample", "v1", player.connect("sample"))
        .boot(chrono::DateTime::UNIX_EPOCH, None)
        .started(chrono::DateTime::UNIX_EPOCH)
        .consume(&["evt.feed.say"])
        .start(unit)
        .await
        .unwrap()
}

#[tokio::test]
async fn reads_its_settings_answers_health_and_publishes_up() {
    let mut player = Player::new(&contracts()).unwrap();
    let mut running = sample::start(
        player.connect("sample"),
        &host_file(HOST),
        Sample::default(),
    )
    .await
    .unwrap();
    let up = player
        .hub
        .stored()
        .into_iter()
        .find(|s| s.subject == "evt.sample.up")
        .unwrap();
    let up = up.decode().unwrap().body;
    assert_eq!(
        (&up["running_version"], &up["boot"], up.get("host")),
        (
            &json!(env!("CARGO_PKG_VERSION")),
            &json!("20261218T080012Z"),
            None
        )
    );
    assert_eq!(up["pid"], std::process::id());
    assert_eq!(up["started_at"], "20261218T080100Z");
    let health = ask_health(&mut player, &mut running).await;
    assert_eq!(
        (&health["unit"], &health["version"]),
        (&json!("sample"), &up["running_version"])
    );
    assert!(up["id"].is_string());
    assert_eq!(
        (&health["id"], health.get("running_commit")),
        (&up["id"], up.get("running_commit"))
    );
    assert_eq!(
        health["checks"][1],
        json!({ "name": "greeting", "level": "ok", "detail": "set" })
    );
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let limit = hgl_ai_kit::nofile::in_force().unwrap();
        let detail = format!("at most {limit} open files");
        let checks = health["checks"].as_array().unwrap();
        assert_eq!(
            checks.iter().find(|c| c["name"] == "open-files").unwrap(),
            &json!({ "name": "open-files", "level": "ok", "detail": detail })
        );
    }

    // One instance at a time takes the unit's requests.
    running.stop().await.unwrap();
    let empty = host_file("[other]\nkey = 1\n");
    let mut running = sample::start(player.connect("sample"), &empty, Sample::default())
        .await
        .unwrap();
    let health = ask_health(&mut player, &mut running).await;
    assert_eq!(health["checks"][1]["level"], "fail");
    let unknown = host_file("[sample]\ngreeting = \"hi\"\ngreting = 1\n");
    assert!(
        sample::start(player.connect("sample"), &unknown, Sample::default())
            .await
            .is_err()
    );
}

/// Two processes of one boot, the host's clock set between them: the time of the boot
/// moves and its id does not. A boot given without an id has none (hgl-ai#2983).
#[tokio::test]
async fn its_up_says_which_boot_it_is_whatever_the_clock_says() {
    struct Idle;
    impl Unit for Idle {}
    let mut player = Player::new(&contracts()).unwrap();
    let id = "7f7c1d5e-2f0b-4a7e-9d0a-3f3f1f0c2b11";
    for (seconds, id) in [(0, Some(id)), (40, Some(id)), (0, None)] {
        let boot = chrono::DateTime::from_timestamp(seconds, 0).unwrap();
        let service = Service::new("sample", "v1", player.connect("sample"))
            .boot(boot, None)
            .started(player.clock.now());
        let service = match id {
            Some(id) => service.boot_id(id),
            None => service,
        };
        let running = service.start(Idle).await.unwrap();
        running.stop().await.unwrap();
        let stored = player.hub.stored();
        let up = stored.iter().rfind(|s| s.subject == "evt.sample.up");
        let up = up.unwrap().decode().unwrap();
        assert_eq!(up.body["boot"], hgl_ai_kit::clock::utc_stamp(boot));
        assert_eq!(up.body.get("boot_id"), id.map(|id| json!(id)).as_ref());
        assert!(player.contracts.check("up.v1", &up.to_json()).is_empty());
    }
}

#[tokio::test]
async fn is_skipped_and_unskipped() {
    let mut player = Player::new(&contracts()).unwrap();
    let unit = Sample::default();
    let (said, jammed) = (unit.said.clone(), unit.jammed.clone());
    jammed.store(true, Ordering::SeqCst);
    let mut running = sample::start(player.connect("sample"), &host_file(HOST), unit)
        .await
        .unwrap();
    let jam = say(&mut player, "jam");
    let after = say(&mut player, "there");
    let status = running.wait(|s| s.stuck.is_some()).await;
    assert_eq!(status.stuck, Some((jam.clone(), "jammed".into())));
    let health = ask_health(&mut player, &mut running).await;
    assert_eq!(health["checks"][0]["level"], "fail");

    // Tried again on the clock, and still stuck.
    player.clock.advance(chrono::Duration::seconds(30));
    let skip = json!({ "way": "skip", "item": { "id": jam }, "reason": "jammed", "thread": "hgl-ai#2383" });
    let reply = ask(&mut player, &mut running, "override", skip.clone()).await;
    assert_eq!(reply, Reply::done());
    running
        .wait(|s| s.handled.iter().any(|(_, id, _)| *id == after))
        .await;
    assert_eq!(*said.lock().unwrap(), ["hello there"]);
    let aside = player
        .connect("x")
        .doc_get(&format!("doc.sample.aside.{jam}"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(aside.value["message"]["body"]["text"], "jam");
    assert_eq!(aside.value["place"]["stream"], "EVT");
    let records: Vec<_> = player
        .hub
        .stored()
        .into_iter()
        .filter(|s| s.subject == "evt.sample.override")
        .collect();
    assert_eq!(records.len(), 1);
    let record = records[0].decode().unwrap().body;
    assert_eq!(
        (&record["outcome"], &record["aside"]),
        (&json!("done"), &json!(jam))
    );
    // Set aside: never given again, though the clock moves on.
    let jam_place = player
        .hub
        .stored()
        .into_iter()
        .find(|s| s.decode().is_ok_and(|m| m.env.id == jam))
        .unwrap()
        .place;
    assert_eq!(
        player.hub.events(&jam_place),
        [hgl_ai_kit::hub::memory::Ev::Term]
    );

    // Not mended yet: refused, and it stays aside.
    let unskip = json!({ "way": "unskip", "item": { "id": jam }, "reason": "mended" });
    let reply = ask(&mut player, &mut running, "override", unskip.clone()).await;
    assert_eq!(reply.state, State::Refused);
    jammed.store(false, Ordering::SeqCst);
    let reply = ask(&mut player, &mut running, "override", unskip.clone()).await;
    assert_eq!(reply, Reply::done());
    assert_eq!(*said.lock().unwrap(), ["hello there", "hello jam"]);
    let reply = ask(&mut player, &mut running, "override", unskip).await;
    assert_eq!(reply.state, State::Refused);
}

#[tokio::test]
async fn an_override_is_answered_once_for_its_id() {
    let mut player = Player::new(&contracts()).unwrap();
    let mut running = sample::start(
        player.connect("sample"),
        &host_file(HOST),
        Sample::default(),
    )
    .await
    .unwrap();
    let id = player
        .ask(
            "sample",
            "override",
            json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" }),
        )
        .unwrap();
    running.wait(|s| s.answered.contains(&id)).await;
    let first = reply_of(&player.reply(&id).unwrap().body);
    assert!(
        first.reason.as_ref().unwrap().contains("loosen"),
        "{first:?}"
    );
    // Asked again under its id: the same answer, from the record, and nothing done again.
    let again = json!({
        "env": { "id": id, "kind": "req.sample.override", "v": 1, "time": "20261218T000000Z",
                 "sender": "operator", "until": "20261218T010000Z", "reply": "_INBOX.operator.again" },
        "body": { "way": "loosen", "item": { "id": "m9" }, "reason": "r" },
    });
    player
        .hub
        .inject("req.sample.override", serde_json::to_vec(&again).unwrap());
    running
        .wait(|s| s.answered.iter().filter(|a| **a == id).count() == 2)
        .await;
    let reply = player.hub.take_reply("_INBOX.operator.again").unwrap();
    assert_eq!(reply_of(&reply.body), first.repeated());
    // A late one is refused, and spent: its claim says so, and its record keeps it.
    player.clock.advance(chrono::Duration::hours(2));
    let example = json!({
        "env": { "id": "", "kind": "req.sample.override", "v": 1, "time": "20261218T000000Z",
                 "sender": "operator", "until": "20261218T000001Z" },
        "body": { "way": "skip", "item": { "id": "m9" }, "reason": "r" },
    });
    let bytes = serde_json::to_vec(&{
        let mut e = example.clone();
        e["env"]["id"] = json!("late-1");
        e["env"]["reply"] = json!("_INBOX.operator.late-1");
        e
    })
    .unwrap();
    player.hub.inject("req.sample.override", bytes);
    running
        .wait(|s| s.answered.iter().any(|a| a == "late-1"))
        .await;
    let late = reply_of(&player.reply("late-1").unwrap().body);
    assert!(late.reason.unwrap().starts_with("late"));
    // The first write is the claim, before the way runs.
    let writes: Vec<_> = player.hub.writes().into_iter().map(|w| w.name).collect();
    assert_eq!(
        writes,
        [
            format!("doc.sample.override-claim.{id}"),
            format!("doc.sample.override.{id}"),
            format!("doc.sample.override-claim.{id}"),
            "doc.sample.override-claim.late-1".into(),
            "doc.sample.override.late-1".into(),
            "doc.sample.override-claim.late-1".into(),
        ]
    );
    // Then the claim says the record is published.
    assert_eq!(player.hub.writes()[2].value["published"], true);
    let late = player.hub.writes()[3].value.clone();
    assert_eq!(late["refusal"], LATE_REASON);
    // Asked again in time under its id, it is still refused: a refusal is spent.
    let again = override_request(
        "late-1",
        "20261218T050000Z",
        json!({ "way": "skip", "item": { "id": "m9" }, "reason": "r" }),
    );
    player.hub.inject("req.sample.override", again);
    running
        .wait(|s| s.answered.iter().filter(|a| *a == "late-1").count() == 2)
        .await;
    let reply = reply_of(&player.reply_last("late-1").unwrap().body);
    assert_eq!(reply, Reply::refused(LATE_REASON).repeated());
    let records = records(&player);
    let requests: Vec<_> = records.iter().map(|r| r["request"].clone()).collect();
    assert_eq!(requests, [json!(id), json!("late-1")]);
    assert_eq!(records[1]["refusal"], LATE_REASON);
}

fn override_request(id: &str, until: &str, body: Value) -> Vec<u8> {
    let request = json!({
        "env": { "id": id, "kind": "req.sample.override", "v": 1, "time": "20261218T000000Z",
                 "sender": "operator", "until": until, "reply": format!("_INBOX.operator.{id}") },
        "body": body,
    });
    serde_json::to_vec(&request).unwrap()
}

/// The claim that the kit writes first for `override_request(id, _, body)`.
fn claim_of(id: &str, body: &Value, event: &str) -> Value {
    let bytes = override_request(id, "20261218T010000Z", body.clone());
    let m = hgl_ai_kit::Message::decode(&bytes, hgl_ai_kit::Place::new("REQ", 1)).unwrap();
    json!({ "request": id, "by": "operator", "way": body["way"], "env": m.env.fixed(),
        "body": body, "event": event })
}

fn records(player: &Player) -> Vec<Value> {
    player
        .hub
        .stored()
        .into_iter()
        .filter(|s| s.subject == "evt.sample.override")
        .map(|s| s.decode().unwrap().body)
        .collect()
}

/// PC-10: an override whose claim was written and that was cut short before its record
/// is finished when it comes again, also after its `until`; the event is the record.
#[tokio::test]
async fn an_override_cut_short_after_its_claim_is_finished_though_late() {
    let player = Player::new(&contracts()).unwrap();
    let mut running = sample::start(
        player.connect("sample"),
        &host_file(HOST),
        Sample::default(),
    )
    .await
    .unwrap();
    let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
    let claim = claim_of("cut-1", &body, "cut-1-event");
    player
        .connect("sample")
        .doc_create("doc.sample.override-claim.cut-1", claim)
        .await
        .unwrap();
    player.clock.advance(chrono::Duration::hours(2));
    player.hub.inject(
        "req.sample.override",
        override_request("cut-1", "20261218T000001Z", body),
    );
    running
        .wait(|s| s.answered.iter().any(|a| a == "cut-1"))
        .await;
    let reply = reply_of(&player.reply("cut-1").unwrap().body);
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("loosen is not a way"));
    let record = player
        .connect("x")
        .doc_get("doc.sample.override.cut-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(records(&player), [record.value]);
    // The event has the id that the claim fixed, not the request's.
    let event = player
        .hub
        .stored()
        .into_iter()
        .find(|s| s.subject == "evt.sample.override")
        .unwrap();
    assert_eq!(event.decode().unwrap().env.id, "cut-1-event");
}

/// A record whose event was cut short is published when the override is asked again.
#[tokio::test]
async fn an_override_asked_again_publishes_its_record() {
    let player = Player::new(&contracts()).unwrap();
    let mut running = sample::start(
        player.connect("sample"),
        &host_file(HOST),
        Sample::default(),
    )
    .await
    .unwrap();
    let record = json!({ "request": "again-1", "by": "operator", "way": "loosen",
        "item": { "id": "m9" }, "reason": "r", "outcome": "refused", "refusal": "no" });
    let hub = player.connect("sample");
    hub.doc_create("doc.sample.override.again-1", record.clone())
        .await
        .unwrap();
    let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
    // A record that no claim names is not the kit's: it is not published.
    let reply = override_reply(&player, &mut running, "again-1", body.clone()).await;
    assert_eq!(
        reply,
        Reply::refused("again-1 has a record that no claim names")
    );
    assert!(records(&player).is_empty());
    let claim = claim_of("again-1", &body, "again-1-event");
    hub.doc_create("doc.sample.override-claim.again-1", claim)
        .await
        .unwrap();
    for _ in 0..2 {
        let reply = override_reply(&player, &mut running, "again-1", body.clone()).await;
        assert_eq!(reply, Reply::refused("no").repeated());
    }
    // Published once: then the claim says so.
    assert_eq!(records(&player), [record]);
    let claim = hub.doc_get("doc.sample.override-claim.again-1").await;
    assert_eq!(claim.unwrap().unwrap().value["published"], true);
}

/// An override that `override.v1` refuses is refused before anything is done or kept,
/// and a request whose envelope the kit cannot read is acknowledged and stops nothing.
#[tokio::test]
async fn a_bad_override_or_envelope_is_refused_and_kept_nowhere() {
    let mut player = Player::new(&contracts()).unwrap();
    let mut running = sample::start(
        player.connect("sample"),
        &host_file(HOST),
        Sample::default(),
    )
    .await
    .unwrap();
    for (n, body) in [
        json!({ "way": "skip", "item": { "id": "m9" }, "reason": "" }),
        json!({ "way": "SKIP", "item": { "id": "m9" }, "reason": "r" }),
        json!({ "way": "skip", "item": { "id": "m9", "head": "abc" }, "reason": "r" }),
        json!({ "way": "skip", "item": { "id": "" }, "reason": "r" }),
        json!({ "way": "skip", "item": { "id": "m9", "pr": 0 }, "reason": "r" }),
    ]
    .into_iter()
    .enumerate()
    {
        let id = player.ask("sample", "override", body).unwrap();
        running.wait(|s| s.answered.contains(&id)).await;
        let reply = reply_of(&player.reply(&id).unwrap().body);
        assert_eq!(reply.state, State::Refused, "{n}");
        assert!(reply.reason.unwrap().starts_with("not an override"), "{n}");
    }
    // Each is spent: a claim with its refusal, and no record.
    let writes = player.hub.writes();
    assert_eq!(writes.len(), 5);
    assert!(writes.iter().all(|w| {
        w.name.starts_with("doc.sample.override-claim.")
            && w.value["refusal"]
                .as_str()
                .unwrap()
                .starts_with("not an override")
    }));
    assert!(records(&player).is_empty());
    // An id that is no key, and a version of 0: neither is read.
    let mut bad = override_request("a b", "20261218T010000Z", json!({}));
    let place = player.hub.inject("req.sample.override", bad.clone());
    running.wait(|s| s.unread.contains(&place)).await;
    bad = override_request("v0", "20261218T010000Z", json!({}));
    let text = String::from_utf8(bad)
        .unwrap()
        .replace("\"v\":1", "\"v\":0");
    let place = player.hub.inject("req.sample.override", text.into_bytes());
    running.wait(|s| s.unread.contains(&place)).await;
    let health = ask_health(&mut player, &mut running).await;
    assert_eq!(health["unit"], "sample");
}

#[tokio::test]
async fn contract_tests() {
    let host = host_file(HOST);
    let unit_toml = data::kit().join("tests/sample_unit/unit.toml");
    let report = contract::service(&contracts(), &unit_toml, |hub| {
        sample::start(hub, &host, Sample::default())
    })
    .await;
    report.assert_clean();
    assert!(
        report.played.iter().any(|p| p.ends_with("bad/2.json")),
        "{:?}",
        report.played
    );
}

async fn started(player: &Player, unit: Sample) -> (Running, HostFile) {
    started_as(player, "sample", unit).await
}

async fn started_as(player: &Player, identity: &str, unit: Sample) -> (Running, HostFile) {
    let host = host_file(HOST);
    let running = sample::start(player.connect(identity), &host, unit)
        .await
        .unwrap();
    (running, host)
}

async fn override_reply(player: &Player, running: &mut Running, id: &str, body: Value) -> Reply {
    let before = running
        .status()
        .answered
        .iter()
        .filter(|a| *a == id)
        .count();
    player.hub.inject(
        "req.sample.override",
        override_request(id, "20261218T010000Z", body),
    );
    running
        .wait(|s| s.answered.iter().filter(|a| *a == id).count() > before)
        .await;
    reply_of(&player.reply_last(id).unwrap().body)
}

/// An `unskip` that the unit refuses leaves the message aside: it is owed until done.
#[tokio::test]
async fn an_unskip_that_the_unit_refuses_keeps_it_aside() {
    let player = Player::new(&contracts()).unwrap();
    let (mut running, _host) = started(&player, Sample::default()).await;
    let aside = aside_of("m8", "");
    let hub = player.connect("sample");
    seed_aside(&player, "m8", &aside).await;
    let body = json!({ "way": "unskip", "item": { "id": "m8" }, "reason": "mended" });
    let reply = override_reply(&player, &mut running, "u1", body).await;
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("stays aside: no text"));
    let kept = hub.doc_get("doc.sample.aside.m8").await.unwrap().unwrap();
    assert_eq!(kept.value, aside);
}

/// The kit's own requests by their exact major version; one id names one override.
#[tokio::test]
async fn an_override_of_another_version_or_body_is_refused() {
    let player = Player::new(&contracts()).unwrap();
    let (mut running, _host) = started(&player, Sample::default()).await;
    let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
    let text = String::from_utf8(override_request("v2-1", "20261218T010000Z", body.clone()))
        .unwrap()
        .replace("\"v\":1", "\"v\":2");
    player.hub.inject("req.sample.override", text.into_bytes());
    running
        .wait(|s| s.answered.iter().any(|a| a == "v2-1"))
        .await;
    let reply = reply_of(&player.reply("v2-1").unwrap().body);
    assert!(reply.reason.unwrap().contains("v2 is not read here"));
    let claim = claim_of("b1", &body, "b1-event");
    player
        .connect("sample")
        .doc_create("doc.sample.override-claim.b1", claim)
        .await
        .unwrap();
    let other = json!({ "way": "loosen", "item": { "id": "m10" }, "reason": "r" });
    let reply = override_reply(&player, &mut running, "b1", other).await;
    assert_eq!(reply, Reply::refused("b1 names another override"));
    // Its body from another sender is another override too.
    let text = String::from_utf8(override_request("b1", "20261218T010000Z", body))
        .unwrap()
        .replace("\"sender\":\"operator\"", "\"sender\":\"another\"");
    player.hub.inject("req.sample.override", text.into_bytes());
    running
        .wait(|s| s.answered.iter().filter(|a| *a == "b1").count() == 2)
        .await;
    let reply = reply_of(&player.reply_last("b1").unwrap().body);
    assert_eq!(reply, Reply::refused("b1 names another override"));
    assert!(records(&player).is_empty());
}

/// A request is read on its own subject: one whose kind is another is refused.
#[tokio::test]
async fn a_request_whose_kind_is_not_its_subject_is_refused() {
    let player = Player::new(&contracts()).unwrap();
    let (mut running, _host) = started(&player, Sample::default()).await;
    let text = String::from_utf8(override_request("k1", "20261218T010000Z", json!({})))
        .unwrap()
        .replace("req.sample.override", "req.sample.health");
    player.hub.inject("req.sample.override", text.into_bytes());
    running.wait(|s| s.answered.iter().any(|a| a == "k1")).await;
    let reply = reply_of(&player.reply("k1").unwrap().body);
    assert!(
        reply
            .reason
            .unwrap()
            .contains("is not read on req.sample.override")
    );
    // A kind that names another unit is answered on the subject it came on, and stops
    // nothing.
    let text = String::from_utf8(override_request("k2", "20261218T010000Z", json!({})))
        .unwrap()
        .replace("req.sample.override", "req.other.x");
    player.hub.inject("req.sample.override", text.into_bytes());
    running.wait(|s| s.answered.iter().any(|a| a == "k2")).await;
    let reply = player.reply("k2").unwrap();
    assert_eq!(reply.env.kind, "reply.sample.override");
    assert_eq!(reply_of(&reply.body).state, State::Refused);
    let health = ask_health_reply(&player, &mut running).await;
    assert_eq!(health.state, State::Done);
    assert!(records(&player).is_empty());
}

async fn ask_health_reply(player: &Player, running: &mut Running) -> Reply {
    let text = String::from_utf8(override_request("h9", "20261218T010000Z", json!({})))
        .unwrap()
        .replace("req.sample.override", "req.sample.health");
    player.hub.inject("req.sample.health", text.into_bytes());
    running.wait(|s| s.answered.iter().any(|a| a == "h9")).await;
    reply_of(&player.reply("h9").unwrap().body)
}

/// v2's `a_request_with_no_answer_is_asked_again`, through the service: the request
/// waited past its `until` before the unit took it, so it is refused as late, and asked
/// again under its id it is still refused.
#[tokio::test]
async fn a_request_taken_after_its_until_is_refused_and_spent() {
    let player = Player::new(&contracts()).unwrap();
    let operator = player.connect(hgl_ai_kit::testing::player::OPERATOR);
    let until = player.clock.now() + chrono::Duration::seconds(30);
    let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
    let draft = hgl_ai_kit::Draft::new("req.sample.override", body).id("r1");
    let pass = async { player.clock.advance(chrono::Duration::seconds(31)) };
    let (answer, ()) = tokio::join!(operator.request(draft.clone(), until), pass);
    assert_eq!(
        answer.unwrap(),
        hgl_ai_kit::Answer::NoAnswer { id: "r1".into() }
    );
    let (_running, _host) = started(&player, Sample::default()).await;
    // The first is still kept, so this asks it again, and has its answer.
    let until = player.clock.now() + chrono::Duration::seconds(30);
    let ask = |until| operator.request(draft.clone(), until);
    let hgl_ai_kit::Answer::Reply(reply) = ask(until).await.unwrap() else {
        panic!("no reply");
    };
    assert_eq!(reply_of(&reply.body), Reply::refused(LATE_REASON));
    let hgl_ai_kit::Answer::Reply(reply) = ask(until).await.unwrap() else {
        panic!("no reply");
    };
    assert_eq!(
        reply_of(&reply.body),
        Reply::refused(LATE_REASON).repeated()
    );
    let records = records(&player);
    assert_eq!(records.len(), 1);
    assert_eq!(
        (&records[0]["outcome"], &records[0]["refusal"]),
        (&json!("refused"), &json!(LATE_REASON))
    );
}

/// Counts what it is asked, and does it; one with `bad` in its body it refuses.
#[derive(Clone, Default)]
struct Asked(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl Unit for Asked {
    async fn request(&self, _: &Ctx, m: &Message) -> Reply {
        self.0.fetch_add(1, Ordering::SeqCst);
        match m.body.get("bad") {
            Some(_) => Reply::refused("bad"),
            None => Reply::value(json!("did")),
        }
    }
}

/// Two instances of a unit, a request with an hour to go, and the write of its claim.
struct Raced {
    player: Player,
    asked: Asked,
}

impl Raced {
    const CLAIM: &str = "create:doc.sample.request-claim.req.sample.work.r1";

    fn new() -> Self {
        Self {
            player: Player::new(&contracts()).unwrap(),
            asked: Asked::default(),
        }
    }

    async fn start(&self) -> Running {
        self.start_reading(&[]).await
    }

    /// The same, where the requests `read_only` only read.
    async fn start_reading(&self, read_only: &[&str]) -> Running {
        Service::new("sample", "v1", self.player.connect("sample"))
            .boot(chrono::DateTime::UNIX_EPOCH, None)
            .started(chrono::DateTime::UNIX_EPOCH)
            .read_only(read_only)
            .start(self.asked.clone())
            .await
            .unwrap()
    }

    /// Store the request again, under no id that the hub knows a repeat by.
    fn ask(&self, n: u64) -> hgl_ai_kit::Place {
        self.ask_on(&format!("_INBOX.operator.{n}"))
    }

    /// The same, on the reply subject `reply`: one asker, asking again.
    fn ask_on(&self, reply: &str) -> hgl_ai_kit::Place {
        let until = self.player.clock.now() + chrono::Duration::hours(1);
        let until = hgl_ai_kit::clock::utc_stamp(until);
        self.put(json!({ "reply": reply, "until": until }), json!({}))
    }

    /// The same with `body` and no `until`, as a sender that is not on the kit may.
    fn ask_without_until(&self, n: u64, body: Value) -> hgl_ai_kit::Place {
        self.put(json!({ "reply": format!("_INBOX.operator.{n}") }), body)
    }

    fn put(&self, mut env: Value, body: Value) -> hgl_ai_kit::Place {
        env["id"] = json!("r1");
        env["kind"] = json!("req.sample.work");
        env["v"] = json!(1);
        env["sender"] = json!("operator");
        env["time"] = json!("20261218T000000Z");
        let bytes = serde_json::to_vec(&json!({ "env": env, "body": body })).unwrap();
        self.player.hub.inject("req.sample.work", bytes)
    }

    fn late(&self) {
        self.player.clock.advance(chrono::Duration::hours(2));
    }

    /// Every reply so far, and how often the unit was asked.
    fn ended(&self) -> (Vec<Reply>, usize) {
        let replies = self.player.hub.replies();
        let replies = replies.iter().map(|(_, m)| reply_of(&m.body)).collect();
        (replies, self.asked.0.load(Ordering::SeqCst))
    }
}

async fn settled(running: &mut Running, place: &hgl_ai_kit::Place) {
    running.wait(|s| s.settled.contains(place)).await;
}

/// PC-11: a delivery in time whose claim is held while another refuses the request as
/// late does not undo the refusal, which the asker may have read.
#[tokio::test]
async fn a_refusal_as_late_stops_the_delivery_that_was_in_time() {
    let r = Raced::new();
    let mut first = r.start().await;
    let held = r.player.hub.gate(Raced::CLAIM);
    let place = r.ask(1);
    held.reached().await;
    let mut second = r.start().await;
    r.late();
    r.player.hub.redeliver(&place);
    settled(&mut second, &place).await;
    let late = Reply::refused(LATE_REASON);
    assert_eq!(r.ended(), (vec![late.clone()], 0));
    held.open();
    settled(&mut first, &place).await;
    // Its own refusal is the same, and the reply that is there is kept.
    assert_eq!(r.ended(), (vec![late], 0));
}

/// PC-11: the other order: claimed in time first, the late delivery has the unit asked
/// again, and refuses nothing.
#[tokio::test]
async fn a_claim_in_time_stops_the_refusal_of_a_late_delivery() {
    let r = Raced::new();
    let mut first = r.start().await;
    let in_time = r.player.hub.gate(Raced::CLAIM);
    let place = r.ask(1);
    in_time.reached().await;
    let late = r.player.hub.gate(Raced::CLAIM);
    let mut second = r.start().await;
    r.late();
    r.player.hub.redeliver(&place);
    late.reached().await;
    in_time.open();
    settled(&mut first, &place).await;
    late.open();
    settled(&mut second, &place).await;
    let did = Reply::value(json!("did"));
    assert_eq!(r.ended(), (vec![did.clone(), did], 2));
}

/// A request refused as late and asked again is a later record, taken if it is in time;
/// an earlier record's delivery, held until after the refusal, is not.
#[tokio::test]
async fn a_request_refused_as_late_is_taken_when_it_is_asked_again() {
    let r = Raced::new();
    let mut first = r.start().await;
    let held = r.player.hub.gate(Raced::CLAIM);
    let earlier = r.ask(1);
    held.reached().await;
    let refused = r.ask(2);
    r.late();
    let mut second = r.start().await;
    settled(&mut second, &refused).await;
    held.open();
    settled(&mut first, &earlier).await;
    let late = Reply::refused(LATE_REASON);
    assert_eq!(r.ended(), (vec![late.clone(), late.clone()], 0));
    // Late once more, then in time.
    for (n, passes, asked) in [(3, true, 0), (4, false, 1)] {
        first.stop().await.unwrap();
        second.stop().await.unwrap();
        let place = r.ask(n);
        if passes {
            r.late();
        }
        (first, second) = (r.start().await, r.start().await);
        tokio::select! {
            () = settled(&mut first, &place) => {}
            () = settled(&mut second, &place) => {}
        }
        assert_eq!(r.ended().1, asked);
    }
    assert_eq!(r.ended().0.last(), Some(&Reply::value(json!("did"))));
}

/// PC-11/PC-22 (hgl-ai#3236): a request taken late, whose refusal is held before it is
/// stored while the asker asks again under the same id and key, and the later record is
/// taken in time and answered. The held refusal does not replace that answer. Without the
/// check at the hub, the reply subject ends as `late`, and the next retry reads it.
#[tokio::test]
async fn a_late_refusal_held_back_does_not_replace_a_later_answer() {
    const REPLY: &str = "_INBOX.operator.again";
    let r = Raced::new();
    let earlier = r.ask_on(REPLY);
    r.late();
    let held = r.player.hub.gate(&format!("answer:{REPLY}"));
    let mut first = r.start().await;
    held.reached().await;
    // The ask again is a later record, with a deadline of its own.
    let later = r.ask_on(REPLY);
    assert!(later > earlier);
    let mut second = r.start().await;
    settled(&mut second, &later).await;
    let did = Reply::value(json!("did"));
    assert_eq!(r.ended(), (vec![did.clone()], 1));
    held.open();
    settled(&mut first, &earlier).await;
    assert_eq!(r.ended(), (vec![did], 1));
}

/// A request that only reads leaves no document (hgl-ai#4856): in time it is answered at
/// each delivery, and late it is refused, first taken late or not. A refusal as late does
/// not replace the answer that is there.
#[tokio::test]
async fn a_request_that_only_reads_leaves_no_document() {
    const REPLY: &str = "_INBOX.operator.read";
    let r = Raced::new();
    let did = Reply::value(json!("did"));
    let place = r.ask_on(REPLY);
    // In time, twice: each stops before the hub has its acknowledgement.
    for asked in [1, 2] {
        r.player
            .hub
            .cut(&format!("ack:{}/{}", place.stream, place.seq), 0);
        assert!(r.start_reading(&["work"]).await.join().await.is_err());
        assert_eq!(r.ended(), (vec![did.clone(); asked], asked));
    }
    // Given again late: refused, and its asker keeps the answer.
    r.late();
    let mut running = r.start_reading(&["work"]).await;
    settled(&mut running, &place).await;
    assert_eq!(r.ended(), (vec![did.clone(); 2], 2));
    let kept = r.player.hub.take_reply(REPLY).unwrap();
    assert_eq!(reply_of(&kept.body), did);
    // First taken late: refused, and the unit is not asked.
    running.stop().await.unwrap();
    let place = r.ask(2);
    r.late();
    let mut running = r.start_reading(&["work"]).await;
    settled(&mut running, &place).await;
    let late = Reply::refused(LATE_REASON);
    assert_eq!(r.ended(), (vec![did.clone(), did, late], 2));
    let writes = r.player.hub.writes();
    assert!(writes.is_empty(), "{writes:?}");
}

/// Every request that the unit does not name keeps its claim, in time and late.
#[tokio::test]
async fn a_request_that_is_not_named_as_a_read_keeps_its_claim() {
    for late in [false, true] {
        let r = Raced::new();
        let place = r.ask(1);
        if late {
            r.late();
        }
        let mut running = r.start_reading(&["wor", "req.sample.work"]).await;
        settled(&mut running, &place).await;
        let writes = r.player.hub.writes();
        let names: Vec<_> = writes.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["doc.sample.request-claim.req.sample.work.r1"]);
        assert_eq!(writes[0].value["late"], late);
    }
}

/// Asked again under its id with other content, it is refused with why.
#[tokio::test]
async fn another_request_under_a_taken_id_is_refused_by_name() {
    let r = Raced::new();
    let mut running = r.start().await;
    settled(&mut running, &r.ask(1)).await;
    let claim = "doc.sample.request-claim.req.sample.work.r1";
    let hub = r.player.connect("sample");
    let doc = hub.doc_get(claim).await.unwrap().unwrap();
    let mut other = doc.value.clone();
    other["bound"] = json!("0");
    let at = hub.doc_update(claim, other, doc.revision).await.unwrap();
    settled(&mut running, &r.ask(2)).await;
    // One that the kit cannot read is refused too, and the service goes on.
    hub.doc_update(claim, json!(1), at).await.unwrap();
    settled(&mut running, &r.ask(3)).await;
    let (replies, asked) = r.ended();
    assert_eq!(asked, 1);
    assert_eq!(
        replies[1],
        Reply::refused("r1 names another req.sample.work")
    );
    let why = replies[2].reason.clone().unwrap_or_default();
    assert!(why.starts_with(&format!("cannot read {claim}")), "{why}");
}

/// A request with no `until` has its claim as any other (hgl-ai#3236): another under its
/// id is refused and never asked of the unit, also after a refusal of the unit's own; the
/// same one goes to the unit again.
#[tokio::test]
async fn a_request_without_until_keeps_its_id() {
    let bad = json!({ "bad": 1 });
    for (first, answer) in [
        (bad.clone(), Reply::refused("bad")),
        (json!({}), Reply::value(json!("did"))),
    ] {
        let r = Raced::new();
        let mut running = r.start().await;
        settled(&mut running, &r.ask_without_until(1, first.clone())).await;
        settled(&mut running, &r.ask_without_until(2, json!({ "n": 2 }))).await;
        let named = Reply::refused("r1 names another req.sample.work");
        assert_eq!(r.ended(), (vec![answer.clone(), named.clone()], 1));
        settled(&mut running, &r.ask_without_until(3, first)).await;
        assert_eq!(r.ended(), (vec![answer.clone(), named, answer], 2));
        let writes = r.player.hub.writes();
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert_eq!(writes[0].value["late"], false);
    }
}

/// Refused as late, and asked again without an `until`: a later record, which the unit is
/// asked.
#[tokio::test]
async fn a_request_refused_as_late_is_taken_when_asked_again_without_until() {
    let r = Raced::new();
    let late = r.ask(1);
    r.late();
    let mut running = r.start().await;
    settled(&mut running, &late).await;
    assert_eq!(r.ended(), (vec![Reply::refused(LATE_REASON)], 0));
    settled(&mut running, &r.ask_without_until(2, json!({}))).await;
    assert_eq!(r.ended().0.last(), Some(&Reply::value(json!("did"))));
    assert_eq!(r.ended().1, 1);
}

/// The place of the message `id` that the player gave.
fn place_of(player: &Player, id: &str) -> hgl_ai_kit::Place {
    let stored = player.hub.stored().into_iter();
    stored
        .filter(|s| s.decode().is_ok_and(|m| m.env.id == id))
        .find(|s| !s.subject.starts_with("req."))
        .unwrap()
        .place
}

fn termed(player: &Player, place: &hgl_ai_kit::Place) -> usize {
    let events = player.hub.events(place).into_iter();
    events.filter(|e| *e == Ev::Term).count()
}

/// An instance stuck on `jam`, and the id that the player gave it.
async fn jammed(player: &mut Player) -> (Running, HostFile, String) {
    let unit = Sample::default();
    unit.jammed.store(true, Ordering::SeqCst);
    let (mut running, host) = started(player, unit).await;
    let jam = say(player, "jam");
    running.wait(|s| s.stuck.is_some()).await;
    (running, host, jam)
}

fn skip_of(id: &str) -> Value {
    json!({ "way": "skip", "item": { "id": id }, "reason": "jammed" })
}

/// PC-10/PC-22: a `skip` stopped after the stuck document says aside, before its aside
/// document and `term`. The delivery comes again to another instance, which terminates
/// it without handing it to the unit; the skip, asked again, is done only after that.
#[tokio::test]
async fn a_skip_stopped_before_term_is_settled_where_the_message_comes_again() {
    let mut player = Player::new(&contracts()).unwrap();
    let (first, _host, jam) = jammed(&mut player).await;
    player.hub.cut(&format!("doc.sample.aside.{jam}"), 0);
    let request = override_request("s1", "20261218T010000Z", skip_of(&jam));
    player.hub.inject("req.sample.override", request);
    assert!(first.join().await.is_err());
    let place = place_of(&player, &jam);
    assert_eq!(termed(&player, &place), 0);
    let unit = Sample::default();
    let said = unit.said.clone();
    let (mut second, _host) = started(&player, unit).await;
    second
        .wait(|s| s.handled.iter().any(|(_, id, _)| *id == jam))
        .await;
    assert_eq!(termed(&player, &place), 1);
    player.clock.advance(chrono::Duration::seconds(30));
    second.wait(|s| s.answered.iter().any(|a| a == "s1")).await;
    assert_eq!(
        reply_of(&player.reply_last("s1").unwrap().body),
        Reply::done()
    );
    assert!(said.lock().unwrap().is_empty());
    assert_eq!(records(&player).len(), 1);
    let aside = player
        .connect("x")
        .doc_get(&format!("doc.sample.aside.{jam}"))
        .await;
    assert_eq!(aside.unwrap().unwrap().value["skip"], "s1");
}

/// PC-10/PC-22: a `skip` stopped after `term`: before its record, or before the stuck
/// document says termed. The delivery does not come again; the skip, asked again, finds
/// it settled, by the document or else by the hub, and is done.
#[tokio::test]
async fn a_skip_stopped_after_term_is_done_when_asked_again() {
    for termed_first in [true, false] {
        let mut player = Player::new(&contracts()).unwrap();
        let (first, _host, jam) = jammed(&mut player).await;
        let name = format!("doc.sample.stuck.{jam}");
        match termed_first {
            true => player.hub.cut("doc.sample.override.s2", 0),
            // Aside is written; termed is not.
            false => player.hub.cut(&name, 1),
        }
        let request = override_request("s2", "20261218T010000Z", skip_of(&jam));
        player.hub.inject("req.sample.override", request);
        assert!(first.join().await.is_err());
        let place = place_of(&player, &jam);
        assert_eq!(termed(&player, &place), 1);
        assert!(records(&player).is_empty());
        let hub = player.connect("sample");
        let held = hub.doc_get(&name).await.unwrap().unwrap();
        let hold = if termed_first { "termed" } else { "aside" };
        assert_eq!(held.value["hold"], hold);
        let (mut second, _host) = started(&player, Sample::default()).await;
        second.wait(|s| s.answered.iter().any(|a| a == "s2")).await;
        assert_eq!(
            reply_of(&player.reply_last("s2").unwrap().body),
            Reply::done()
        );
        let status = second.status();
        assert!(!status.handled.iter().any(|(_, id, _)| *id == jam));
        assert_eq!(termed(&player, &place), 1);
        assert_eq!(records(&player)[0]["aside"], json!(jam));
        let held = hub.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(held.value["hold"], "termed");
    }
}

/// PC-22: a `skip` asked while the instance that has the delivery is terminating it is
/// asked again, not done; it is done once the delivery is settled and termed.
#[tokio::test]
async fn a_skip_is_not_done_while_its_delivery_is_terminated() {
    let mut player = Player::new(&contracts()).unwrap();
    let (mut first, _host, jam) = jammed(&mut player).await;
    let hub = player.connect("sample");
    let name = format!("doc.sample.stuck.{jam}");
    let held = hub.doc_get(&name).await.unwrap().unwrap();
    let mut aside = held.value.clone();
    aside["hold"] = json!("aside");
    aside["skip"] = json!("s3");
    hub.doc_update(&name, aside, held.revision).await.unwrap();
    let place = place_of(&player, &jam);
    let gate = player
        .hub
        .gate(&format!("term:{}/{}", place.stream, place.seq));
    player.clock.advance(chrono::Duration::seconds(30));
    // The first is in `term`: the delivery is not settled yet.
    gate.reached().await;
    let (mut second, _host) = started(&player, Sample::default()).await;
    let request = override_request("s3", "20261218T010000Z", skip_of(&jam));
    player.hub.inject("req.sample.override", request);
    second.wait(|s| s.deferred.iter().any(|d| d == "s3")).await;
    assert!(player.reply("s3").is_none());
    let held = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(held.value["hold"], "aside");
    gate.open();
    first
        .wait(|s| s.handled.iter().any(|(_, id, _)| *id == jam))
        .await;
    first.stop().await.unwrap();
    assert_eq!(termed(&player, &place), 1);
    player.clock.advance(chrono::Duration::seconds(30));
    second.wait(|s| s.answered.iter().any(|a| a == "s3")).await;
    assert_eq!(
        reply_of(&player.reply_last("s3").unwrap().body),
        Reply::done()
    );
    let held = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(held.value["hold"], "termed");
}

async fn seed_retry(
    player: &mut Player,
    text: &str,
    hold: &str,
    consumer: &str,
) -> (String, hgl_ai_kit::Place, String, hgl_ai_kit::Revision) {
    let (id, place) = player.give(&say_example(text), false).unwrap();
    let hub = player.connect(consumer);
    let message = hub.read_at(&place).await.unwrap().unwrap();
    let name = format!("doc.sample.stuck.{id}");
    let held = json!({"message":message.to_json(), "place":place,
        "why":"jammed", "hold":hold, "consumer":consumer});
    let revision = hub.doc_create(&name, held).await.unwrap();
    (id, place, name, revision)
}

#[tokio::test]
async fn skip_of_an_interrupted_retry_outlives_the_source_event() {
    let mut player = Player::new(&contracts()).unwrap();
    let (id, place, name, original) = seed_retry(&mut player, "jam", "trying", "sample").await;
    let hub = player.connect("sample");
    player.hub.remove(&place);
    let (mut running, _host) = started(&player, Sample::default()).await;
    let request = override_request("s1", "20261218T010000Z", skip_of(&id));
    let skip = player.hub.inject("req.sample.override", request);
    let first = running
        .wait(|s| !s.deferred.is_empty() || !s.answered.is_empty())
        .await;
    if first.answered.is_empty() {
        player
            .hub
            .until(|h| h.events(&skip).iter().any(|e| matches!(e, Ev::Nak(_))))
            .await;
        player.clock.advance(chrono::Duration::hours(2));
        running
            .wait(|s| s.deferred.len() > first.deferred.len() || !s.answered.is_empty())
            .await;
    }
    let reply = reply_of(&player.reply("s1").expect("skip must finish").body);
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("retry"));
    assert_eq!(records(&player)[0]["outcome"], "refused");
    assert_eq!(
        hub.doc_get(&name).await.unwrap().unwrap().revision,
        original
    );
}

#[tokio::test]
async fn a_live_retry_renews_even_if_the_event_expires() {
    let mut player = Player::new(&contracts()).unwrap();
    let (id, place, name, _) = seed_retry(&mut player, "slow", "stuck", "sample").await;
    let hub = player.connect("sample");
    let gate = player.hub.gate("get:doc.sample.slow");
    let mut first = slow(&player, Slow::default()).await;
    gate.reached().await;
    let trying = hub.doc_get(&name).await.unwrap().unwrap();
    player.hub.remove(&place);
    let window = chrono::Duration::from_std(hgl_ai_kit::hub::nats::ACK_WAIT).unwrap();
    player.clock.advance(window / 2);
    player
        .hub
        .until(|h| {
            h.writes()
                .iter()
                .any(|w| w.name == name && w.revision > trying.revision)
        })
        .await;
    player.clock.advance(window / 2);
    let (mut second, _host) = started(&player, Sample::default()).await;
    let request = override_request("s1", "20261218T010000Z", skip_of(&id));
    player.hub.inject("req.sample.override", request);
    let status = second
        .wait(|s| !s.deferred.is_empty() || !s.answered.is_empty())
        .await;
    assert_eq!(status.deferred, ["s1"]);
    assert!(records(&player).is_empty());
    gate.open();
    first
        .wait(|s| s.handled.iter().any(|(p, _, _)| *p == place))
        .await;
    assert_eq!(
        hub.doc_get(&name).await.unwrap().unwrap().value["hold"],
        "past"
    );
}

#[tokio::test]
async fn failed_or_stalled_renewal_fences_the_retry_and_its_background_work() {
    for stalled in [false, true] {
        let mut player = Player::new(&contracts()).unwrap();
        let (_, place, name, _) = seed_retry(&mut player, "slow", "stuck", "sample").await;
        let unit = Hangs::default();
        let (tx, rx) = tokio::sync::oneshot::channel();
        *unit.later.done.lock().unwrap() = Some(tx);
        let running = Service::new("sample", "v1", player.connect("sample"))
            .boot(chrono::DateTime::UNIX_EPOCH, None)
            .consume(&["evt.feed.say"])
            .start(unit.clone())
            .await
            .unwrap();
        unit.gave.notified().await;
        player.hub.remove(&place);
        let gate = if stalled {
            Some(player.hub.gate(&format!("put:{name}")))
        } else {
            player.hub.cut(&name, 0);
            None
        };
        let window = chrono::Duration::from_std(hgl_ai_kit::hub::nats::ACK_WAIT).unwrap();
        player.clock.advance(window / 2);
        if let Some(gate) = &gate {
            gate.reached().await;
            player.clock.advance(window / 2);
        }
        player
            .hub
            .until(|h| h.events(&place).iter().any(|e| matches!(e, Ev::Nak(_))))
            .await;
        if let Some(gate) = gate {
            gate.open();
        }
        unit.later.go.notify_one();
        assert!(!rx.await.unwrap());
        running.stop().await.unwrap();
    }
}

#[tokio::test]
async fn a_settled_delivery_can_still_be_trying_in_the_units_queue() {
    let mut player = Player::new(&contracts()).unwrap();
    let (mut running, _host) = started(&player, Sample::default()).await;
    let (id, place) = player.give(&say_example("queued"), false).unwrap();
    running
        .wait(|s| s.handled.iter().any(|(p, _, _)| *p == place))
        .await;
    let hub = player.connect("sample");
    assert!(hub.settled("sample", "sample", &place).await.unwrap());
    let message = hub.read_at(&place).await.unwrap().unwrap();
    let held = json!({"message":message.to_json(), "place":place,
        "why":"queued", "hold":"trying", "consumer":"sample"});
    let name = format!("doc.sample.stuck.{id}");
    let original = hub.doc_create(&name, held).await.unwrap();
    player.hub.remove(&place);
    player.clock.advance(chrono::Duration::minutes(30));
    let request = override_request("s1", "20261218T010000Z", skip_of(&id));
    player.hub.inject("req.sample.override", request);
    let status = running
        .wait(|s| !s.deferred.is_empty() || !s.answered.is_empty())
        .await;
    assert_eq!(status.deferred, ["s1"]);
    assert!(records(&player).is_empty());
    assert_eq!(
        hub.doc_get(&name).await.unwrap().unwrap().revision,
        original
    );
}

#[tokio::test]
async fn a_settled_retry_keeps_only_the_whole_past_revision() {
    let mut player = Player::new(&contracts()).unwrap();
    let (_, place, name, stuck) = seed_retry(&mut player, "slow", "stuck", "sample").await;
    let hub = player.connect("sample");
    let gate = player.hub.gate("get:doc.sample.slow");
    let mut running = slow(&player, Slow::default()).await;
    gate.reached().await;
    let trying = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(trying.value["hold"], "trying");
    let ack = player.hub.gate(&format!("ack:{place}"));
    gate.open();
    ack.reached().await;
    assert!(hub.doc_get_at(&name, stuck).await.unwrap().is_some());
    assert!(
        hub.doc_get_at(&name, trying.revision)
            .await
            .unwrap()
            .is_some()
    );
    ack.open();
    running
        .wait(|s| s.handled.iter().any(|(p, _, _)| *p == place))
        .await;
    assert!(player.hub.events(&place).contains(&Ev::Ack));
    let past = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(past.value["hold"], "past");
    assert_eq!(past.value["message"], trying.value["message"]);
    for old in [stuck, trying.revision] {
        assert!(
            hub.doc_get_at(&name, old).await.unwrap().is_none(),
            "{old:?}"
        );
    }
}

/// A try of a stuck message whose stuck document another instance took meanwhile, given
/// again, does not acknowledge it: the delivery comes again, and is acknowledged once
/// the document says it is past.
#[tokio::test]
async fn a_try_that_loses_its_stuck_document_leaves_the_delivery_to_come_again() {
    let mut player = Player::new(&contracts()).unwrap();
    let (id, place, name, _) = seed_retry(&mut player, "slow", "stuck", "sample").await;
    let hub = player.connect("sample");
    let gate = player.hub.gate("get:doc.sample.slow");
    let unit = Slow::default();
    let mut running = slow(&player, unit.clone()).await;
    gate.reached().await;
    // Another instance, given it again, takes it to try.
    let doc = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(doc.value["hold"], "trying");
    hub.doc_update(&name, doc.value.clone(), doc.revision)
        .await
        .unwrap();
    gate.open();
    player
        .hub
        .until(|h| h.events(&place).iter().any(|e| matches!(e, Ev::Nak(_))))
        .await;
    assert!(!player.hub.events(&place).contains(&Ev::Ack));
    player.clock.advance(chrono::Duration::seconds(30));
    running
        .wait(|s| s.handled.iter().any(|(_, m, _)| *m == id))
        .await;
    assert!(player.hub.events(&place).contains(&Ev::Ack));
    let doc = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(doc.value["hold"], "past");
    assert_eq!(unit.entered.load(Ordering::SeqCst), 2);
}

/// A `skip` taken by another instance moves the stuck document to aside; the instance
/// that has the delivery terminates it at its next try. A skip of a message that no
/// instance here has, or that an instance is trying, is asked again, not done.
#[tokio::test]
async fn a_skip_is_done_only_once_its_delivery_is_settled() {
    let mut player = Player::new(&contracts()).unwrap();
    let (mut running, _host, jam) = jammed(&mut player).await;
    let hub = player.connect("sample");
    let name = format!("doc.sample.stuck.{jam}");
    let held = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(held.value["hold"], "stuck");
    let mut aside = held.value.clone();
    aside["hold"] = json!("aside");
    aside["skip"] = json!("s3");
    hub.doc_update(&name, aside, held.revision).await.unwrap();
    player.clock.advance(chrono::Duration::seconds(30));
    let status = running
        .wait(|s| s.handled.iter().any(|(_, id, _)| *id == jam))
        .await;
    assert_eq!(status.stuck, None);
    let place = place_of(&player, &jam);
    assert_eq!(termed(&player, &place), 1);
    let held = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(held.value["hold"], "termed");
    let reply = override_reply(&player, &mut running, "s3", skip_of(&jam)).await;
    assert_eq!(reply, Reply::done());

    let message = json!({
        "env": { "id": "m5", "kind": "evt.feed.say", "v": 1, "time": "20261218T000000Z", "sender": "feed" },
        "body": { "text": "jam" },
    });
    let place = json!({ "stream": "EVT", "seq": 9 });
    for (id, hold, request) in [("m5", "stuck", "d1"), ("m6", "trying", "d2")] {
        let held = json!({ "message": message, "place": place, "why": "jammed", "hold": hold,
            "consumer": "sample" });
        hub.doc_create(&format!("doc.sample.stuck.{id}"), held)
            .await
            .unwrap();
        let request_bytes = override_request(request, "20261218T010000Z", skip_of(id));
        player.hub.inject("req.sample.override", request_bytes);
        running
            .wait(|s| s.deferred.iter().any(|d| d == request))
            .await;
        assert!(player.reply(request).is_none());
    }
    let held = hub.doc_get("doc.sample.stuck.m5").await.unwrap().unwrap();
    assert_eq!(
        (&held.value["hold"], &held.value["skip"]),
        (&json!("aside"), &json!("d1"))
    );
    let held = hub.doc_get("doc.sample.stuck.m6").await.unwrap().unwrap();
    assert_eq!(held.value["hold"], "trying");
    assert_eq!(records(&player).len(), 1);
}

fn aside_of(id: &str, text: &str) -> Value {
    let message = json!({
        "env": { "id": id, "kind": "evt.feed.say", "v": 1, "time": "20261218T000000Z", "sender": "feed" },
        "body": { "text": text },
    });
    let skip = format!("s-{id}");
    json!({ "message": message, "place": { "stream": "EVT", "seq": 1 }, "skip": skip })
}

/// The record of the skip `skip` that set the message `id` aside, as `outcome`.
fn skip_record(skip: &str, id: &str, outcome: &str) -> Value {
    let mut record = json!({ "request": skip, "by": "operator", "way": "skip",
        "item": { "id": id }, "reason": "jammed", "outcome": outcome });
    match outcome {
        "done" => record["aside"] = json!(id),
        _ => record["refusal"] = json!("late: received after its until"),
    }
    record
}

/// Set `aside` down for the message `id`, as the kit's skip that it names did: its
/// claim, and its done record, published.
async fn seed_aside(player: &Player, id: &str, aside: &Value) {
    let hub = player.connect("sample");
    let skip = aside["skip"].as_str().unwrap();
    let mut claim = claim_of(skip, &skip_of(id), &format!("{skip}-event"));
    claim["published"] = json!(true);
    hub.doc_create(&format!("doc.sample.override-claim.{skip}"), claim)
        .await
        .unwrap();
    let record = skip_record(skip, id, "done");
    hub.doc_create(&format!("doc.sample.override.{skip}"), record)
        .await
        .unwrap();
    let name = format!("doc.sample.aside.{id}");
    hub.doc_create(&name, aside.clone()).await.unwrap();
}

fn unskip_of(id: &str) -> Value {
    json!({ "way": "unskip", "item": { "id": id }, "reason": "mended" })
}

/// PC-11: an `unskip` waits for the skip that set it aside to be committed, and for
/// another attempt of its own request to end or its lease to pass; then it takes the
/// aside over, and one `unskip` alone gives the message.
#[tokio::test]
async fn an_unskip_waits_for_its_skip_and_for_another_attempt() {
    let player = Player::new(&contracts()).unwrap();
    let unit = Sample::default();
    let said = unit.said.clone();
    let (mut running, _host) = started(&player, unit).await;
    let hub = player.connect("sample");
    let mut aside = aside_of("m11", "again");
    aside["skip"] = json!("s9");
    hub.doc_create("doc.sample.aside.m11", aside).await.unwrap();
    let claim = claim_of("s9", &skip_of("m11"), "s9-event");
    let revision = hub
        .doc_create("doc.sample.override-claim.s9", claim.clone())
        .await
        .unwrap();
    player.hub.inject(
        "req.sample.override",
        override_request("u1", "20261218T010000Z", unskip_of("m11")),
    );
    running.wait(|s| s.deferred.iter().any(|d| d == "u1")).await;
    assert!(said.lock().unwrap().is_empty());
    let record = skip_record("s9", "m11", "done");
    hub.doc_create("doc.sample.override.s9", record)
        .await
        .unwrap();
    let mut published = claim;
    published["published"] = json!(true);
    hub.doc_update("doc.sample.override-claim.s9", published, revision)
        .await
        .unwrap();
    player.clock.advance(chrono::Duration::seconds(30));
    running.wait(|s| s.answered.iter().any(|a| a == "u1")).await;
    assert_eq!(
        reply_of(&player.reply_last("u1").unwrap().body),
        Reply::done()
    );
    assert_eq!(*said.lock().unwrap(), ["hello again"]);

    // Another attempt of u0 holds m12 under its lease.
    let mut aside = aside_of("m12", "later");
    let until = player.clock.now() + chrono::Duration::seconds(60);
    aside["unskip"] = json!({ "request": "u0", "attempt": "other",
        "until": hgl_ai_kit::clock::utc_stamp(until) });
    seed_aside(&player, "m12", &aside).await;
    let claim = claim_of("u0", &unskip_of("m12"), "u0-event");
    hub.doc_create("doc.sample.override-claim.u0", claim)
        .await
        .unwrap();
    player.hub.inject(
        "req.sample.override",
        override_request("u0", "20261218T010000Z", unskip_of("m12")),
    );
    running.wait(|s| s.deferred.iter().any(|d| d == "u0")).await;
    // Another request waits for it too.
    player.hub.inject(
        "req.sample.override",
        override_request("u2", "20261218T010000Z", unskip_of("m12")),
    );
    running.wait(|s| s.deferred.iter().any(|d| d == "u2")).await;
    assert_eq!(said.lock().unwrap().len(), 1);
    // A retry after its lease ends, it is taken over.
    player.clock.advance(chrono::Duration::seconds(91));
    running.wait(|s| s.answered.iter().any(|a| a == "u0")).await;
    assert_eq!(
        reply_of(&player.reply_last("u0").unwrap().body),
        Reply::done()
    );
    assert_eq!(said.lock().unwrap().len(), 2);
    let taken = hub.doc_get("doc.sample.aside.m12").await.unwrap().unwrap();
    let taken = &taken.value["unskip"];
    assert_eq!(
        (&taken["request"], &taken["given"]),
        (&json!("u0"), &json!(true))
    );
    assert_ne!(taken["attempt"], "other");
    let reply = override_reply(&player, &mut running, "u3", unskip_of("m12")).await;
    assert_eq!(reply, Reply::refused("m12 is not set aside"));
    assert_eq!(said.lock().unwrap().len(), 2);
}

/// PC-10: an `unskip` that the unit refused, stopped before its record. Its refusal is
/// in the aside, so asked again after the unit is mended it answers the same refusal,
/// and only then lets the aside go to another `unskip`.
#[tokio::test]
async fn a_refused_unskip_stopped_before_its_record_stays_refused() {
    let player = Player::new(&contracts()).unwrap();
    let unit = Sample::default();
    unit.jammed.store(true, Ordering::SeqCst);
    let (first, _host) = started(&player, unit).await;
    let hub = player.connect("sample");
    seed_aside(&player, "m13", &aside_of("m13", "jam")).await;
    player.hub.cut("doc.sample.override.u3", 0);
    player.hub.inject(
        "req.sample.override",
        override_request("u3", "20261218T010000Z", unskip_of("m13")),
    );
    assert!(first.join().await.is_err());
    let aside = hub.doc_get("doc.sample.aside.m13").await.unwrap().unwrap();
    let refusal = aside.value["unskip"]["refused"].clone();
    assert!(
        refusal
            .as_str()
            .unwrap()
            .contains("still cannot get past it")
    );
    let unit = Sample::default();
    let said = unit.said.clone();
    let (mut second, _host) = started(&player, unit).await;
    second.wait(|s| s.answered.iter().any(|a| a == "u3")).await;
    let reply = reply_of(&player.reply_last("u3").unwrap().body);
    assert_eq!(reply.state, State::Refused);
    assert_eq!(json!(reply.reason.unwrap()), refusal);
    assert!(said.lock().unwrap().is_empty());
    let aside = hub.doc_get("doc.sample.aside.m13").await.unwrap().unwrap();
    assert!(aside.value.get("unskip").is_none());
    let reply = override_reply(&player, &mut second, "u4", unskip_of("m13")).await;
    assert_eq!(reply, Reply::done());
    assert_eq!(*said.lock().unwrap(), ["hello jam"]);
}

/// PC-11: an `unskip` renews its lease while its unit has the message, so that a slow
/// unit is not given it twice: an attempt asked again past the first lease waits.
#[tokio::test]
async fn an_unskip_renews_its_lease_while_its_unit_has_the_message() {
    let player = Player::new(&contracts()).unwrap();
    let a = Slow::default();
    let mut first = slow(&player, a.clone()).await;
    seed_aside(&player, "m20", &aside_of("m20", "slow")).await;
    let gate = player.hub.gate("get:doc.sample.slow");
    let request = override_request("u5", "20261218T010000Z", unskip_of("m20"));
    player.hub.inject("req.sample.override", request.clone());
    gate.reached().await;
    // Created, then taken; renewed at each retry, past the lease that it took first.
    let writes = |h: &MemoryHub| {
        let all = h.writes().into_iter();
        all.filter(|w| w.name == "doc.sample.aside.m20").count()
    };
    assert_eq!(writes(&player.hub), 2);
    for n in [3, 4] {
        player.clock.advance(chrono::Duration::seconds(30));
        player.hub.until(|h| writes(h) == n).await;
    }
    let b = Slow::default();
    let mut second = slow(&player, b.clone()).await;
    player.hub.inject("req.sample.override", request);
    second.wait(|s| s.deferred.iter().any(|d| d == "u5")).await;
    assert_eq!(b.entered.load(Ordering::SeqCst), 0);
    gate.open();
    first.wait(|s| s.answered.iter().any(|a| a == "u5")).await;
    first.stop().await.unwrap();
    assert_eq!(
        reply_of(&player.reply_last("u5").unwrap().body),
        Reply::done()
    );
    player.clock.advance(chrono::Duration::seconds(30));
    second.wait(|s| s.answered.iter().any(|a| a == "u5")).await;
    assert_eq!(
        reply_of(&player.reply_last("u5").unwrap().body),
        Reply::done().repeated()
    );
    assert_eq!(a.entered.load(Ordering::SeqCst), 1);
    assert_eq!(b.entered.load(Ordering::SeqCst), 0);
    assert_eq!(*a.said.lock().unwrap(), ["m20"]);
}

/// PC-11: an `unskip` whose lease another attempt took over stops its unit's work and
/// writes nothing more: the attempt that took it over has it.
#[tokio::test]
async fn an_unskip_whose_lease_is_taken_over_stops_its_unit() {
    let player = Player::new(&contracts()).unwrap();
    let a = Slow::default();
    let mut first = slow(&player, a.clone()).await;
    seed_aside(&player, "m21", &aside_of("m21", "slow")).await;
    let gate = player.hub.gate("get:doc.sample.slow");
    let request = override_request("u6", "20261218T010000Z", unskip_of("m21"));
    player.hub.inject("req.sample.override", request);
    gate.reached().await;
    let hub = player.connect("sample");
    let name = "doc.sample.aside.m21";
    let doc = hub.doc_get(name).await.unwrap().unwrap();
    let mut other = doc.value.clone();
    let until = player.clock.now() + chrono::Duration::days(1);
    other["unskip"]["attempt"] = json!("other");
    other["unskip"]["until"] = json!(hgl_ai_kit::clock::utc_stamp(until));
    hub.doc_update(name, other.clone(), doc.revision)
        .await
        .unwrap();
    player.clock.advance(chrono::Duration::seconds(30));
    first.wait(|s| s.deferred.iter().any(|d| d == "u6")).await;
    assert!(a.said.lock().unwrap().is_empty());
    assert!(player.reply("u6").is_none());
    let doc = hub.doc_get(name).await.unwrap().unwrap();
    assert_eq!(doc.value, other);
}

/// PC-10/PC-11: an `unskip` asked again while its first run is refused and lets the
/// aside go answers that refusal: the aside it finds free is not its own to take.
#[tokio::test]
async fn a_spent_unskip_asked_again_meanwhile_answers_its_refusal() {
    let player = Player::new(&contracts()).unwrap();
    let unit = Sample::default();
    unit.jammed.store(true, Ordering::SeqCst);
    let (jam, said) = (unit.jammed.clone(), unit.said.clone());
    let (mut first, _host) = started(&player, unit).await;
    seed_aside(&player, "m22", &aside_of("m22", "jam")).await;
    let hub = player.connect("sample");
    let claim = claim_of("u7", &unskip_of("m22"), "u7-event");
    hub.doc_create("doc.sample.override-claim.u7", claim)
        .await
        .unwrap();
    // The first reads no record, and waits there.
    let gate = player.hub.gate("get:doc.sample.override.u7");
    let request = override_request("u7", "20261218T010000Z", unskip_of("m22"));
    player.hub.inject("req.sample.override", request.clone());
    gate.reached().await;
    let other = Sample {
        jammed: jam.clone(),
        said: said.clone(),
        ..Sample::default()
    };
    let (mut second, _host2) = started(&player, other).await;
    player.hub.inject("req.sample.override", request);
    second.wait(|s| s.answered.iter().any(|a| a == "u7")).await;
    let refused = reply_of(&player.reply_last("u7").unwrap().body);
    assert!(
        refused
            .reason
            .as_deref()
            .unwrap()
            .contains("still cannot get past it")
    );
    let aside = hub.doc_get("doc.sample.aside.m22").await.unwrap().unwrap();
    assert!(aside.value.get("unskip").is_none());
    // Mended now: the first, going on, must not give it.
    jam.store(false, Ordering::SeqCst);
    gate.open();
    first.wait(|s| s.deferred.iter().any(|d| d == "u7")).await;
    second.stop().await.unwrap();
    player.clock.advance(chrono::Duration::seconds(30));
    first.wait(|s| s.answered.iter().any(|a| a == "u7")).await;
    assert_eq!(
        reply_of(&player.reply_last("u7").unwrap().body),
        refused.repeated()
    );
    assert!(said.lock().unwrap().is_empty());
    assert_eq!(records(&player).len(), 1);
}

/// An `unskip` of an aside that no committed skip of the kit's set down is refused: one
/// whose published skip was refused, or done of another message; one that names no
/// skip, one whose skip the kit has no claim of, one whose claim it cannot read, and one
/// whose claim is of another way; and one that holds another message than its key names.
#[tokio::test]
async fn an_unskip_of_an_aside_no_kit_skip_set_down_is_refused() {
    let player = Player::new(&contracts()).unwrap();
    let unit = Sample::default();
    let said = unit.said.clone();
    let (mut running, _host) = started(&player, unit).await;
    let hub = player.connect("sample");
    hub.doc_create("doc.sample.override-claim.s7", json!({ "request": 1 }))
        .await
        .unwrap();
    let claim = claim_of("s8", &unskip_of("m33"), "s8-event");
    hub.doc_create("doc.sample.override-claim.s8", claim)
        .await
        .unwrap();
    // Published skips: s5 refused, and s4 done of another message.
    for (skip, id, outcome) in [("s5", "m34", "refused"), ("s4", "m36", "done")] {
        let mut claim = claim_of(skip, &skip_of(id), &format!("{skip}-event"));
        claim["published"] = json!(true);
        hub.doc_create(&format!("doc.sample.override-claim.{skip}"), claim)
            .await
            .unwrap();
        let record = skip_record(skip, id, outcome);
        hub.doc_create(&format!("doc.sample.override.{skip}"), record)
            .await
            .unwrap();
    }
    // An aside of m37, by a done skip of m37, that holds the message m38.
    let mut other = aside_of("m38", "again");
    other["skip"] = json!("s-m37");
    seed_aside(&player, "m37", &other).await;
    let reply = override_reply(&player, &mut running, "v9", unskip_of("m37")).await;
    assert_eq!(
        reply,
        Reply::refused("doc.sample.aside.m37 holds m38, not m37")
    );
    let not_kit = "was not set aside by a skip that the kit recorded";
    let cases = [
        ("m34", Some("s5"), not_kit),
        ("m35", Some("s4"), not_kit),
        (
            "m30",
            None,
            "was not set aside by a skip that the kit recorded",
        ),
        (
            "m31",
            Some("s6"),
            "was not set aside by a skip that the kit recorded",
        ),
        (
            "m32",
            Some("s7"),
            "cannot read doc.sample.override-claim.s7",
        ),
        (
            "m33",
            Some("s8"),
            "was not set aside by a skip that the kit recorded",
        ),
    ];
    for (i, (id, skip, why)) in cases.into_iter().enumerate() {
        let mut aside = aside_of(id, "again");
        aside["skip"] = json!(skip);
        if skip.is_none() {
            aside.as_object_mut().unwrap().remove("skip");
        }
        hub.doc_create(&format!("doc.sample.aside.{id}"), aside)
            .await
            .unwrap();
        let reply = override_reply(&player, &mut running, &format!("v{i}"), unskip_of(id)).await;
        assert_eq!(reply.state, State::Refused);
        assert!(reply.reason.as_deref().unwrap().contains(why), "{reply:?}");
    }
    assert!(said.lock().unwrap().is_empty());
}

#[tokio::test]
async fn another_host_can_refuse_skip_after_the_retry_owner_stops() {
    let mut player = Player::new(&contracts()).unwrap();
    player.hub.unit("sample", "sample", true);
    let (id, place, name, _) = seed_retry(&mut player, "slow", "stuck", "sample.a").await;
    let gate = player.hub.gate("get:doc.sample.slow");
    let first = Service::new("sample", "v1", player.connect("sample.a"))
        .boot(chrono::DateTime::UNIX_EPOCH, None)
        .consume(&["evt.feed.say"])
        .start(Slow::default())
        .await
        .unwrap();
    gate.reached().await;
    assert!(first.stop_unless(std::future::ready(())).await.is_none());
    player.hub.remove(&place);
    let hub = player.connect("sample.b");
    let trying = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(trying.value["consumer"], "sample.a");
    player
        .clock
        .set(serde_json::from_value(trying.value["retry_until"].clone()).unwrap());
    let (mut second, _host) = started_as(&player, "sample.b", Sample::default()).await;
    let request = override_request("s1", "20261218T010000Z", skip_of(&id));
    player.hub.inject("req.sample.override", request);
    second
        .wait(|s| !s.deferred.is_empty() || !s.answered.is_empty())
        .await;
    let reply = reply_of(&player.reply("s1").expect("recorded refusal").body);
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("retry"));
    assert_eq!(records(&player)[0]["outcome"], "refused");
    assert_eq!(hub.doc_get(&name).await.unwrap().unwrap(), trying);
}

/// PC-22: a unit on each host reads under a consumer of each host's identity. A skip of
/// the message that one of them is stuck on is done once that consumer's delivery is
/// settled: the other's delivery, terminated as set aside, does not settle it.
#[tokio::test]
async fn a_skip_is_done_by_the_consumer_whose_delivery_it_set_aside() {
    let mut player = Player::new(&contracts()).unwrap();
    player.hub.unit("sample", "sample", true);
    let unit = Sample::default();
    unit.jammed.store(true, Ordering::SeqCst);
    let (mut first, _host) = started_as(&player, "sample.a", unit).await;
    let jam = say(&mut player, "jam");
    first.wait(|s| s.stuck.is_some()).await;
    let hub = player.connect("sample.a");
    let name = format!("doc.sample.stuck.{jam}");
    let held = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(held.value["consumer"], "sample.a");
    let place = place_of(&player, &jam);
    let gate = player
        .hub
        .gate(&format!("term:{}/{}", place.stream, place.seq));
    let request = override_request("s3", "20261218T010000Z", skip_of(&jam));
    player.hub.inject("req.sample.override", request.clone());
    // The first terminates its delivery, and is held there.
    gate.reached().await;
    let other = Sample::default();
    let said = other.said.clone();
    let (mut second, _host2) = started_as(&player, "sample.b", other).await;
    second
        .wait(|s| s.handled.iter().any(|(_, id, _)| *id == jam))
        .await;
    assert!(said.lock().unwrap().is_empty());
    let held = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(held.value["hold"], "aside");
    player.hub.inject("req.sample.override", request);
    second.wait(|s| s.deferred.iter().any(|d| d == "s3")).await;
    assert!(player.reply("s3").is_none());
    assert!(!hub.settled("sample.a", "sample", &place).await.unwrap());
    gate.open();
    first.wait(|s| s.answered.iter().any(|a| a == "s3")).await;
    assert!(hub.settled("sample.a", "sample", &place).await.unwrap());
    assert_eq!(
        reply_of(&player.reply_last("s3").unwrap().body),
        Reply::done()
    );
    let held = hub.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(held.value["hold"], "termed");
}

/// PC-11: an `unskip` whose renewal stalls stops its unit's work when its lease ends,
/// and another attempt takes the aside over only a retry later: the two never run
/// together.
#[tokio::test]
async fn an_unskip_whose_renewal_stalls_stops_before_another_takes_it_over() {
    let player = Player::new(&contracts()).unwrap();
    let a = Slow::default();
    let mut first = slow(&player, a.clone()).await;
    seed_aside(&player, "m23", &aside_of("m23", "slow")).await;
    let gate = player.hub.gate("get:doc.sample.slow");
    let request = override_request("u8", "20261218T010000Z", unskip_of("m23"));
    player.hub.inject("req.sample.override", request.clone());
    gate.reached().await;
    let stall = player.hub.gate("put:doc.sample.aside.m23");
    player.clock.advance(chrono::Duration::seconds(30));
    stall.reached().await;
    let b = Slow::default();
    let mut second = slow(&player, b.clone()).await;
    player.hub.inject("req.sample.override", request);
    second.wait(|s| s.deferred.iter().any(|d| d == "u8")).await;
    // Its lease ends unrenewed: the first stops its unit, which says nothing.
    player.clock.advance(chrono::Duration::seconds(30));
    first.wait(|s| s.deferred.iter().any(|d| d == "u8")).await;
    assert!(a.said.lock().unwrap().is_empty());
    assert_eq!(b.entered.load(Ordering::SeqCst), 0);
    first.stop().await.unwrap();
    // A retry after its lease ends, the second takes it over.
    player.clock.advance(chrono::Duration::seconds(30));
    second.wait(|s| s.answered.iter().any(|a| a == "u8")).await;
    let reply = reply_of(&player.reply_last("u8").unwrap().body);
    assert_eq!(reply.state, State::Done);
    assert_eq!(*b.said.lock().unwrap(), ["m23"]);
    assert_eq!(a.entered.load(Ordering::SeqCst), 1);
}

/// PC-11: an `unskip` whose take of the aside comes back after its lease ended, and
/// after another attempt took the aside over, does not give the unit the message.
#[tokio::test]
async fn an_unskip_whose_take_comes_back_late_does_not_give_the_message() {
    let player = Player::new(&contracts()).unwrap();
    let a = Slow::default();
    let mut first = slow(&player, a.clone()).await;
    seed_aside(&player, "m24", &aside_of("m24", "slow")).await;
    let late = player.hub.gate("wrote:doc.sample.aside.m24");
    let request = override_request("u10", "20261218T010000Z", unskip_of("m24"));
    player.hub.inject("req.sample.override", request.clone());
    // The take is written; its answer is held.
    late.reached().await;
    player.clock.advance(chrono::Duration::seconds(90));
    let b = Slow::default();
    let mut second = slow(&player, b.clone()).await;
    player.hub.inject("req.sample.override", request);
    second.wait(|s| s.answered.iter().any(|a| a == "u10")).await;
    assert_eq!(b.entered.load(Ordering::SeqCst), 1);
    late.open();
    first.wait(|s| s.deferred.iter().any(|d| d == "u10")).await;
    assert_eq!(a.entered.load(Ordering::SeqCst), 0);
    assert_eq!(*b.said.lock().unwrap(), ["m24"]);
}

/// A unit that leaves work running past its handler, which publishes once told to.
#[derive(Clone, Default)]
struct Later {
    go: Arc<tokio::sync::Notify>,
    done: Arc<Mutex<Option<tokio::sync::oneshot::Sender<bool>>>>,
}

#[async_trait::async_trait]
impl Unit for Later {
    async fn handle(&self, ctx: &Ctx, _: &Message) -> Handled {
        let (hub, go, done) = (ctx.hub.clone(), self.go.clone(), self.done.clone());
        tokio::spawn(async move {
            go.notified().await;
            let said = hgl_ai_kit::Draft::new("evt.sample.later", json!({}));
            let published = hub.publish(said).await.is_ok();
            if let Some(tx) = done.lock().unwrap().take() {
                let _ = tx.send(published);
            }
        });
        Handled::Done
    }
}

/// PC-11: work that a unit given a message by `unskip` leaves running has its effects
/// refused once that unskip is over.
#[tokio::test]
async fn work_left_running_by_an_unskip_is_fenced_once_it_ends() {
    let player = Player::new(&contracts()).unwrap();
    let unit = Later::default();
    let (tx, rx) = tokio::sync::oneshot::channel();
    *unit.done.lock().unwrap() = Some(tx);
    let go = unit.go.clone();
    let mut running = Service::new("sample", "v1", player.connect("sample"))
        .boot(chrono::DateTime::UNIX_EPOCH, None)
        .started(chrono::DateTime::UNIX_EPOCH)
        .start(unit)
        .await
        .unwrap();
    seed_aside(&player, "m25", &aside_of("m25", "later")).await;
    let reply = override_reply(&player, &mut running, "u11", unskip_of("m25")).await;
    assert_eq!(reply, Reply::done());
    go.notify_one();
    assert!(!rx.await.unwrap());
    let stored = player.hub.stored().into_iter();
    assert!(!stored.into_iter().any(|m| m.subject == "evt.sample.later"));
}

/// PC-10/PC-22: two runs of one `skip`, one of which read no stuck document, and one
/// that finds the message stuck. The claim decides between them: where the refusal is
/// first, nothing is written and both answer it; where the act is first, the held run
/// answers what the other did.
#[tokio::test]
async fn two_runs_of_a_skip_refuse_it_or_act_by_the_claim() {
    for refusal_first in [true, false] {
        let mut player = Player::new(&contracts()).unwrap();
        // The message that the second instance is to be stuck on: the player's first.
        let jam = "played-1";
        let name = format!("doc.sample.stuck.{jam}");
        let (mut first, _host) = started(&player, Sample::default()).await;
        let empty = player.hub.gate(&format!("get:{name}"));
        let request = override_request("s4", "20261218T010000Z", skip_of(jam));
        player.hub.inject("req.sample.override", request.clone());
        // The first claimed it and read no stuck document.
        empty.reached().await;
        let unit = Sample::default();
        unit.jammed.store(true, Ordering::SeqCst);
        let (mut second, _host2) = started(&player, unit).await;
        assert_eq!(say(&mut player, "jam"), jam);
        second.wait(|s| s.stuck.is_some()).await;
        let place = place_of(&player, jam);
        let hub = player.connect("sample");
        if refusal_first {
            // The second read the stuck document, and waits before it acts.
            let read = player.hub.gate(&format!("get:{name}"));
            player.hub.inject("req.sample.override", request);
            read.reached().await;
            empty.open();
            first.wait(|s| s.answered.iter().any(|a| a == "s4")).await;
            let reply = reply_of(&player.reply_last("s4").unwrap().body);
            assert_eq!(reply.state, State::Refused);
            read.open();
            second.wait(|s| s.answered.iter().any(|a| a == "s4")).await;
            assert_eq!(
                reply_of(&player.reply_last("s4").unwrap().body),
                reply.repeated()
            );
            let held = hub.doc_get(&name).await.unwrap().unwrap();
            assert_eq!(held.value["hold"], "stuck");
            assert!(held.value.get("skip").is_none());
            let aside = hub.doc_get(&format!("doc.sample.aside.{jam}")).await;
            assert!(aside.unwrap().is_none());
            assert_eq!(termed(&player, &place), 0);
            assert!(second.status().stuck.is_some());
        } else {
            // The second sets it aside and is held as it terminates it.
            let term = player
                .hub
                .gate(&format!("term:{}/{}", place.stream, place.seq));
            player.hub.inject("req.sample.override", request);
            term.reached().await;
            empty.open();
            first.wait(|s| s.deferred.iter().any(|d| d == "s4")).await;
            assert!(player.reply("s4").is_none());
            term.open();
            second.wait(|s| s.answered.iter().any(|a| a == "s4")).await;
            assert_eq!(
                reply_of(&player.reply_last("s4").unwrap().body),
                Reply::done()
            );
            second.stop().await.unwrap();
            player.clock.advance(chrono::Duration::seconds(30));
            first.wait(|s| s.answered.iter().any(|a| a == "s4")).await;
            assert_eq!(
                reply_of(&player.reply_last("s4").unwrap().body),
                Reply::done().repeated()
            );
            let held = hub.doc_get(&name).await.unwrap().unwrap();
            assert_eq!(held.value["hold"], "termed");
        }
        let records = records(&player);
        assert_eq!(records.len(), 1, "{records:?}");
    }
}

/// PC-10/PC-11: two runs of one `unskip`, one of which read no aside, sent before its
/// message was set aside, and one that finds it. The claim decides between them: where
/// the refusal is first, nothing is written and both answer it, and a fresh `unskip`
/// gives the message; where the act is first and its instance stops before the unit
/// has the message, the held run waits, takes the aside over after the lease and gives
/// it, and a fresh `unskip` is answered.
#[tokio::test]
async fn two_runs_of_an_unskip_refuse_it_or_act_by_the_claim() {
    for refusal_first in [true, false] {
        let player = Player::new(&contracts()).unwrap();
        let unit = Sample::default();
        let said = unit.said.clone();
        let (mut first, _host) = started(&player, unit).await;
        let name = "doc.sample.aside.m26";
        let empty = player.hub.gate(&format!("get:{name}"));
        let request = override_request("u12", "20261218T010000Z", unskip_of("m26"));
        player.hub.inject("req.sample.override", request.clone());
        // The first claimed it and read no aside.
        empty.reached().await;
        seed_aside(&player, "m26", &aside_of("m26", "again")).await;
        let other = Sample {
            said: said.clone(),
            ..Sample::default()
        };
        let (mut second, _host2) = started(&player, other).await;
        let hub = player.connect("sample");
        if refusal_first {
            // The second read the aside, and waits before it acts.
            let read = player.hub.gate(&format!("get:{name}"));
            player.hub.inject("req.sample.override", request);
            read.reached().await;
            empty.open();
            first.wait(|s| s.answered.iter().any(|a| a == "u12")).await;
            let reply = reply_of(&player.reply_last("u12").unwrap().body);
            assert_eq!(reply, Reply::refused("m26 is not set aside"));
            read.open();
            second.wait(|s| s.deferred.iter().any(|d| d == "u12")).await;
            let aside = hub.doc_get(name).await.unwrap().unwrap();
            assert!(aside.value.get("unskip").is_none());
            second.stop().await.unwrap();
            player.clock.advance(chrono::Duration::seconds(30));
            first
                .wait(|s| s.answered.iter().filter(|a| *a == "u12").count() == 2)
                .await;
            assert_eq!(
                reply_of(&player.reply_last("u12").unwrap().body),
                reply.repeated()
            );
            assert!(said.lock().unwrap().is_empty());
            let fresh = override_reply(&player, &mut first, "u13", unskip_of("m26")).await;
            assert_eq!(fresh, Reply::done());
        } else {
            // The second takes the aside, and is stopped before the unit has it.
            let took = player.hub.gate(&format!("wrote:{name}"));
            player.hub.inject("req.sample.override", request);
            took.reached().await;
            empty.open();
            first.wait(|s| s.deferred.iter().any(|d| d == "u12")).await;
            assert!(player.reply("u12").is_none());
            assert!(second.stop_unless(std::future::ready(())).await.is_none());
            let aside = hub.doc_get(name).await.unwrap().unwrap();
            assert_eq!(aside.value["unskip"]["request"], "u12");
            // A retry after its lease, the first takes it over and gives it.
            player.clock.advance(chrono::Duration::seconds(91));
            first.wait(|s| s.answered.iter().any(|a| a == "u12")).await;
            assert_eq!(
                reply_of(&player.reply_last("u12").unwrap().body).state,
                State::Done
            );
            assert_eq!(*said.lock().unwrap(), ["hello again"]);
            let fresh = override_reply(&player, &mut first, "u13", unskip_of("m26")).await;
            assert_eq!(fresh, Reply::refused("m26 is not set aside"));
        }
        let records: Vec<_> = records(&player)
            .into_iter()
            .filter(|r| r["request"] == "u12")
            .collect();
        assert_eq!(records.len(), 1, "{records:?}");
    }
}

/// A unit whose way `loosen` is done.
struct Loosen;

#[async_trait::async_trait]
impl Unit for Loosen {
    async fn way(&self, _: &Ctx, _: &Message, _: &hgl_ai_kit::Override) -> hgl_ai_kit::WayOutcome {
        hgl_ai_kit::WayOutcome::Done(hgl_ai_kit::Changed::default())
    }
}

async fn loosening(player: &Player) -> Running {
    Service::new("sample", "v1", player.connect("sample"))
        .boot(chrono::DateTime::UNIX_EPOCH, None)
        .started(chrono::DateTime::UNIX_EPOCH)
        .ways(&["loosen"])
        .start(Loosen)
        .await
        .unwrap()
}

/// A unit whose way `loosen` gives these values, and counts how often it runs.
#[derive(Clone)]
struct Rewrites(hgl_ai_kit::Changed, Arc<AtomicUsize>);

impl Rewrites {
    fn new(before: Value, after: Value) -> Self {
        let changed = hgl_ai_kit::Changed {
            before: Some(before),
            after: Some(after),
            revision: Some(4),
            ..Default::default()
        };
        Self(changed, Arc::default())
    }

    async fn start(&self, player: &Player) -> Running {
        Service::new("sample", "v1", player.connect("sample"))
            .boot(chrono::DateTime::UNIX_EPOCH, None)
            .started(chrono::DateTime::UNIX_EPOCH)
            .ways(&["loosen"])
            .start(self.clone())
            .await
            .unwrap()
    }
}

#[async_trait::async_trait]
impl Unit for Rewrites {
    async fn way(&self, _: &Ctx, _: &Message, _: &hgl_ai_kit::Override) -> hgl_ai_kit::WayOutcome {
        self.1.fetch_add(1, Ordering::SeqCst);
        hgl_ai_kit::WayOutcome::Done(self.0.clone())
    }
}

/// The names written that begin with `stem`, in order.
fn written(player: &Player, stem: &str) -> Vec<String> {
    let writes = player.hub.writes().into_iter().map(|w| w.name);
    writes
        .filter_map(|n| n.strip_prefix(stem).map(str::to_owned))
        .collect()
}

/// Nothing the kit wrote is larger than the hub takes, and all of it is by its contract.
fn all_fits(player: &mut Player) {
    use hgl_ai_kit::hub::nats::{MAX_DOC_BYTES, MAX_MESSAGE_BYTES};
    for w in player.hub.writes() {
        let n = w.value.to_string().len();
        assert!(n <= MAX_DOC_BYTES, "{}: {n}", w.name);
        if w.name.contains(".override-part.") {
            let errors = player.contracts.check_value("override-part.v1", &w.value);
            assert!(errors.is_empty(), "{}: {errors:?}", w.name);
        }
    }
    for s in player.hub.stored() {
        if s.subject == "evt.sample.override" {
            assert!(s.bytes.len() <= MAX_MESSAGE_BYTES, "{}", s.bytes.len());
            let event = s.decode().unwrap().to_json();
            let errors = player.contracts.check("override-record.v1", &event);
            assert!(errors.is_empty(), "{errors:?}");
        }
    }
}

/// `n` bytes of text whose JSON is longer, and that no cut by bytes may break.
fn long_text(n: usize) -> Value {
    json!({ "text": "\u{e9}\"".repeat(n / 3) })
}

/// A rewrite's values are inline where the event has room for them, else in parts written
/// before the record, the larger one first (hgl-ai#2719). Asked again, it reads as before.
#[tokio::test]
async fn a_rewrite_too_large_for_its_record_is_kept_in_parts() {
    use hgl_ai_kit::way::Side;
    let small = json!({ "n": 1 });
    let half = long_text(500_000);
    let large = long_text(1_000_000);
    for (before, after, parts) in [
        (small.clone(), Value::Null, vec![]),
        (large.clone(), small.clone(), vec!["before.1", "before.2"]),
        (small, half.clone(), vec![]),
        // Either would fit alone.
        (half.clone(), long_text(500_001), vec!["after.1"]),
        (
            large.clone(),
            long_text(900_000),
            vec!["before.1", "before.2", "after.1", "after.2"],
        ),
    ] {
        let mut player = Player::new(&contracts()).unwrap();
        let unit = Rewrites::new(before.clone(), after.clone());
        let mut running = unit.start(&player).await;
        let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
        for again in [false, true] {
            let reply = override_reply(&player, &mut running, "o1", body.clone()).await;
            let done = Reply::done();
            assert_eq!(reply, if again { done.repeated() } else { done });
        }
        assert_eq!(unit.1.load(Ordering::SeqCst), 1);
        let mut order: Vec<_> = parts.iter().map(|p| format!("-part.o1.{p}")).collect();
        // The plan of the parts, before the first and after the last.
        if !parts.is_empty() {
            order.insert(0, "-plan.o1".into());
            order.push("-plan.o1".into());
        }
        order.insert(0, "-claim.o1".into());
        order.extend([".o1".into(), "-claim.o1".into()]);
        assert_eq!(written(&player, "doc.sample.override"), order);
        all_fits(&mut player);
        let [event] = &records(&player)[..] else {
            panic!("one record")
        };
        for side in ["before", "after"] {
            let in_parts = parts.iter().filter(|p| p.starts_with(side)).count();
            let count = event
                .get(format!("{side}_parts"))
                .map(|p| p["parts"].clone());
            assert_eq!(count, (in_parts > 0).then(|| json!(in_parts)));
            assert_eq!(event.get(side).is_some(), in_parts == 0);
        }
        let hub = player.connect("sample");
        let record: hgl_ai_kit::Record = serde_json::from_value(event.clone()).unwrap();
        for (side, value) in [(Side::Before, before), (Side::After, after)] {
            let read = record.value(&*hub, "sample", side).await.unwrap();
            assert!(read == Some(value), "{side:?}");
        }
    }
}

/// PC-10: stopped at any write of a large rewrite, the next process finishes it: each part
/// again over what is there, one record and one event.
#[tokio::test]
async fn a_rewrite_in_parts_that_was_cut_short_is_finished() {
    use hgl_ai_kit::way::Side;
    let before = long_text(1_000_000);
    for (at, after, asked) in [
        ("doc.sample.override-plan.o1", 0, 2),
        ("doc.sample.override-part.o1.before.1", 0, 2),
        ("doc.sample.override-part.o1.before.2", 0, 2),
        ("doc.sample.override-plan.o1", 1, 2),
        ("doc.sample.override.o1", 0, 2),
        ("evt.sample.override", 0, 1),
    ] {
        let mut player = Player::new(&contracts()).unwrap();
        let hub = player.connect("sample");
        // What a first attempt of other content left.
        let old = json!({ "request": "o1", "side": "before", "part": 2, "data": "AAAA" });
        hub.doc_create("doc.sample.override-part.o1.before.2", old)
            .await
            .unwrap();
        let unit = Rewrites::new(before.clone(), json!(1));
        player.hub.cut(at, after);
        let first = unit.start(&player).await;
        let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
        let request = override_request("o1", "20261218T010000Z", body);
        player.hub.inject("req.sample.override", request);
        assert!(first.join().await.is_err(), "{at}");
        let mut next = unit.start(&player).await;
        next.wait(|s| s.answered.iter().any(|a| a == "o1")).await;
        assert_eq!(unit.1.load(Ordering::SeqCst), asked, "{at}");
        let events = records(&player);
        assert_eq!(events.len(), 1, "{at}");
        let kept = hub
            .doc_get("doc.sample.override.o1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.value, events[0], "{at}");
        let record: hgl_ai_kit::Record = serde_json::from_value(kept.value).unwrap();
        let read = record.value(&*hub, "sample", Side::Before).await.unwrap();
        assert!(read.as_ref() == Some(&before), "{at}");
        all_fits(&mut player);
    }
}

/// PC-11: an attempt held at any write of a rewrite in parts, while another finishes it,
/// writes nothing more and answers what that one did, also where its values are others: the
/// record's parts stay those that it names.
#[tokio::test]
async fn an_attempt_overtaken_at_a_part_writes_nothing_more() {
    use hgl_ai_kit::way::Side;
    let ours = long_text(1_000_000);
    let other = long_text(1_000_002);
    for (at, junk, ours_stays) in [
        ("create:doc.sample.override-plan.o1", false, false),
        ("create:doc.sample.override-part.o1.before.1", false, false),
        ("put:doc.sample.override-part.o1.before.2", true, false),
        ("get:doc.sample.override-part.o1.before.2", true, false),
        ("put:doc.sample.override-plan.o1", false, false),
        // Every part is written: the other one names these.
        ("create:doc.sample.override.o1", false, true),
    ] {
        for theirs in [&ours, &other] {
            let mut player = Player::new(&contracts()).unwrap();
            let hub = player.connect("sample");
            if junk {
                let old = json!({ "request": "o1", "side": "before", "part": 2, "data": "AAAA" });
                hub.doc_create("doc.sample.override-part.o1.before.2", old)
                    .await
                    .unwrap();
            }
            let held = player.hub.gate(at);
            let mut first = Rewrites::new(ours.clone(), json!(1)).start(&player).await;
            let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
            let request = override_request("o1", "20261218T010000Z", body);
            let place = player.hub.inject("req.sample.override", request);
            held.reached().await;
            let mut second = Rewrites::new(theirs.clone(), json!(1)).start(&player).await;
            player.hub.redeliver(&place);
            second.wait(|s| s.answered.iter().any(|a| a == "o1")).await;
            let done = player.hub.writes();
            held.open();
            first.wait(|s| s.answered.iter().any(|a| a == "o1")).await;
            assert!(player.hub.writes() == done, "{at}");
            let replies = player.hub.replies();
            let replies: Vec<_> = replies.iter().map(|(_, m)| reply_of(&m.body)).collect();
            assert_eq!(replies, [Reply::done(), Reply::done().repeated()], "{at}");
            let [event] = &records(&player)[..] else {
                panic!("one record")
            };
            let record: hgl_ai_kit::Record = serde_json::from_value(event.clone()).unwrap();
            let read = record.value(&*hub, "sample", Side::Before).await.unwrap();
            let want = if ours_stays { &ours } else { theirs };
            assert!(read.as_ref() == Some(want), "{at}");
            all_fits(&mut player);
        }
    }
}

/// Once the parts are written, an attempt whose way gives other values names those, and none
/// that nobody wrote: its own other side is inline, or has no room.
#[tokio::test]
async fn a_written_plan_is_the_only_one_that_a_record_names() {
    use hgl_ai_kit::way::Side;
    let ours = long_text(1_000_000);
    let small = long_text(300_000);
    for (after, room) in [(long_text(700_000), true), (long_text(900_000), false)] {
        let mut player = Player::new(&contracts()).unwrap();
        let hub = player.connect("sample");
        // The first attempt has `before` in parts, and stops before its record.
        player.hub.cut("doc.sample.override.o1", 0);
        let first = Rewrites::new(ours.clone(), json!(1)).start(&player).await;
        let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
        let request = override_request("o1", "20261218T010000Z", body);
        player.hub.inject("req.sample.override", request);
        assert!(first.join().await.is_err());
        let parts = written(&player, "doc.sample.override-part.");
        assert_eq!(parts, ["o1.before.1", "o1.before.2"]);
        // The next would have `after` in parts, by its own values.
        let unit = Rewrites::new(small.clone(), after.clone());
        let mut next = unit.start(&player).await;
        next.wait(|s| s.answered.iter().any(|a| a == "o1")).await;
        assert_eq!(written(&player, "doc.sample.override-part."), parts);
        all_fits(&mut player);
        let [event] = &records(&player)[..] else {
            panic!("one record")
        };
        assert!(event.get("after_parts").is_none());
        let record: hgl_ai_kit::Record = serde_json::from_value(event.clone()).unwrap();
        let wants = [(Side::Before, ours.clone()), (Side::After, after)];
        for (side, want) in wants {
            let read = record.value(&*hub, "sample", side).await.unwrap();
            assert!(read == room.then_some(want), "{side:?}");
        }
        let reply = reply_of(&player.reply("o1").unwrap().body);
        let no_room = "loosen did its work, but an event has no room for its record";
        let refused = Reply::refused(no_room);
        assert_eq!(reply, if room { Reply::done() } else { refused });
    }
}

/// A plan that the kit cannot read refuses its override, and the unit goes on.
#[tokio::test]
async fn an_unreadable_plan_is_refused_and_stops_nothing() {
    let player = Player::new(&contracts()).unwrap();
    let hub = player.connect("sample");
    hub.doc_create("doc.sample.override-plan.o1", json!({ "written": 1 }))
        .await
        .unwrap();
    let unit = Rewrites::new(long_text(1_000_000), json!(1));
    let mut running = unit.start(&player).await;
    let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
    let reply = override_reply(&player, &mut running, "o1", body.clone()).await;
    let why = reply.reason.unwrap();
    assert!(
        why.contains("cannot read doc.sample.override-plan.o1"),
        "{why}"
    );
    let reply = override_reply(&player, &mut running, "o2", body).await;
    assert_eq!(reply, Reply::done());
}

/// Whether a value is inline is decided for the longest sender that there is, so that each
/// instance of a unit decides alike and can publish the record of another.
#[tokio::test]
async fn a_record_leaves_room_for_the_longest_sender() {
    let mut player = Player::new(&contracts()).unwrap();
    let mut size = 1_000_000;
    // The size of the event, less its value's.
    let mut bare = None;
    for n in 0..3 {
        let unit = Rewrites::new(json!("x".repeat(size)), json!(1));
        let mut running = unit.start(&player).await;
        let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
        let id = format!("o{n}");
        override_reply(&player, &mut running, &id, body).await;
        running.stop().await.unwrap();
        let stored = player.hub.stored();
        let event = stored.iter().rfind(|s| s.subject == "evt.sample.override");
        let event = event.unwrap();
        let inline = event.decode().unwrap().body.get("before").is_some();
        // At the limit for a sender of 63 characters, and one byte over it.
        assert_eq!(inline, n < 2, "{size}");
        if inline {
            let more = *bare.get_or_insert(event.bytes.len() - size);
            let longest = more - "sample".len() + 63;
            size = hgl_ai_kit::hub::nats::MAX_MESSAGE_BYTES - longest + n;
        }
    }
    all_fits(&mut player);
}

/// An id is bound to the text of its request: `-0.0` is not the `0.0` that it was asked with.
#[tokio::test]
async fn an_override_with_another_text_under_its_id_is_refused() {
    let player = Player::new(&contracts()).unwrap();
    let hub = player.connect("sample");
    let body = |n: f64| json!({ "way": "loosen", "item": { "id": "m9", "n": n }, "reason": "r" });
    hub.doc_create(
        "doc.sample.override-claim.o1",
        claim_of("o1", &body(0.0), "o1-event"),
    )
    .await
    .unwrap();
    let unit = Rewrites::new(json!(1), json!(2));
    let mut running = unit.start(&player).await;
    let reply = override_reply(&player, &mut running, "o1", body(-0.0)).await;
    assert_eq!(reply, Reply::refused("o1 names another override"));
    assert_eq!(unit.1.load(Ordering::SeqCst), 0);
    let reply = override_reply(&player, &mut running, "o1", body(0.0)).await;
    assert_eq!(reply, Reply::done());
}

/// A claim that an earlier kit left, over a bound and with no record. One of the kit's own
/// ways that has not acted, as the claim says, is refused. A unit's way may have done its
/// work, which it finds: the record says that it is done, or where no event has room for
/// that, that it did its work.
#[tokio::test]
async fn a_pending_claim_over_a_bound_is_refused_or_finished() {
    let over = "its reason is over 4096 characters";
    let long = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r".repeat(4097) });
    let mut skip = long.clone();
    skip["way"] = json!("skip");
    let mut whole = long.clone();
    whole["reason"] = json!("r".repeat(1_048_400));
    let no_room = "loosen did its work, but an event has no room for its record";
    for (body, reply, runs) in [
        (&long, Reply::done(), 1),
        (&whole, Reply::refused(no_room), 1),
        (&skip, Reply::refused(over), 0),
    ] {
        let mut player = Player::new(&contracts()).unwrap();
        let hub = player.connect("sample");
        let claim = claim_of("o1", body, "o1-event");
        hub.doc_create("doc.sample.override-claim.o1", claim)
            .await
            .unwrap();
        let unit = Rewrites::new(json!(1), json!(2));
        let mut running = unit.start(&player).await;
        let first = override_reply(&player, &mut running, "o1", body.clone()).await;
        assert_eq!(first, reply);
        assert_eq!(unit.1.load(Ordering::SeqCst), runs);
        all_fits(&mut player);
        let [record] = &records(&player)[..] else {
            panic!("one record")
        };
        let refused = reply.state == State::Refused;
        assert_eq!(record.get("cut").is_some(), refused);
        // No plan and no part, also where the values in parts would not make room.
        assert_eq!(written(&player, "doc.sample.override-p"), [""; 0]);
        let again = override_reply(&player, &mut running, "o1", body.clone()).await;
        assert_eq!(again, reply.repeated());
    }
}

/// Once there is a record, a slower attempt writes no part and answers what it says.
#[tokio::test]
async fn an_attempt_that_finds_a_record_writes_no_part() {
    let player = Player::new(&contracts()).unwrap();
    let unit = Rewrites::new(long_text(1_000_000), json!(1));
    let mut running = unit.start(&player).await;
    let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
    // It has read that there is none, and is held there.
    let read = player.hub.gate("get:doc.sample.override.o1");
    let request = override_request("o1", "20261218T010000Z", body);
    player.hub.inject("req.sample.override", request);
    read.reached().await;
    let theirs = json!({ "request": "o1", "by": "operator", "way": "loosen",
        "item": { "id": "m9" }, "reason": "r", "outcome": "done", "after": 2 });
    let hub = player.connect("sample");
    hub.doc_create("doc.sample.override.o1", theirs.clone())
        .await
        .unwrap();
    read.open();
    running.wait(|s| s.answered.iter().any(|a| a == "o1")).await;
    assert_eq!(
        reply_of(&player.reply("o1").unwrap().body),
        Reply::done().repeated()
    );
    assert_eq!(records(&player), [theirs]);
    assert_eq!(written(&player, "doc.sample.override-part."), [""; 0]);
}

/// A value whose parts are not what its record says is unreadable, never another value.
#[tokio::test]
async fn a_value_with_a_wrong_part_is_unreadable() {
    use hgl_ai_kit::way::Side;
    let player = Player::new(&contracts()).unwrap();
    let hub = player.connect("sample");
    let unit = Rewrites::new(long_text(1_000_000), json!(1));
    let mut running = unit.start(&player).await;
    let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
    override_reply(&player, &mut running, "o1", body).await;
    let record = || {
        let record = records(&player).remove(0);
        serde_json::from_value::<hgl_ai_kit::Record>(record).unwrap()
    };
    let name = "doc.sample.override-part.o1.before.2";
    let part = hub.doc_get(name).await.unwrap().unwrap();
    let data = part.value["data"].as_str().unwrap();
    // The bytes are right, and the document says that they are of another part.
    let mut at = part.revision;
    for (field, wrong) in [
        ("request", json!("o2")),
        ("side", json!("after")),
        ("part", json!(1)),
    ] {
        let mut value = part.value.clone();
        value[field] = wrong;
        at = hub.doc_update(name, value, at).await.unwrap();
        let read = record().value(&*hub, "sample", Side::Before).await;
        let read = read.unwrap_err().to_string();
        assert!(read.contains("holds another part"), "{read}");
    }
    // Another text of the same length, one that is not whole, and text that is no base64.
    let other = format!("AAAA{}", &data[4..]);
    for (data, why) in [
        (other.as_str(), "not of its digest"),
        ("AAAA", "not of its digest"),
        ("AB==", "part 2 does not decode"),
    ] {
        let mut value = part.value.clone();
        value["data"] = json!(data);
        at = hub.doc_update(name, value, at).await.unwrap();
        let read = record().value(&*hub, "sample", Side::Before).await;
        let read = read.unwrap_err().to_string();
        assert!(read.contains(why), "{read}");
    }
    hub.doc_delete(name, at).await.unwrap();
    let read = record().value(&*hub, "sample", Side::Before).await;
    assert!(read.unwrap_err().to_string().contains("part 2 is missing"));
    let mut both = record();
    both.changed.before = Some(json!(1));
    let read = both.value(&*hub, "sample", Side::Before).await;
    assert!(
        read.unwrap_err()
            .to_string()
            .contains("inline and in parts")
    );
}

/// An override over a bound of `override.v2` is refused before its way runs, at each
/// version, and its record holds what always fits and says what it cut (hgl-ai#2719).
#[tokio::test]
async fn an_override_over_a_bound_is_refused_with_a_record_that_fits() {
    let name = |n: usize| format!("w{}", "x".repeat(n - 1));
    let long = "\u{1}".repeat(150_000);
    let small = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
    for (field, value, why) in [
        ("way", json!(name(65)), "its way is over 64 characters"),
        ("way", json!(name(900_000)), "its way is over 64 characters"),
        (
            "reason",
            json!("r".repeat(4097)),
            "its reason is over 4096 characters",
        ),
        ("reason", json!(long), "its reason is over 4096 characters"),
        (
            "item",
            json!({ "id": "m9", "pr": 12, "more": "x".repeat(900_000) }),
            "its item is over 16384 bytes",
        ),
    ] {
        let mut player = Player::new(&contracts()).unwrap();
        let unit = Rewrites::new(json!(1), json!(2));
        let mut running = unit.start(&player).await;
        let mut body = small.clone();
        body[field] = value;
        for again in [false, true] {
            let reply = override_reply(&player, &mut running, "o1", body.clone()).await;
            let refused = Reply::refused(why);
            assert_eq!(reply, if again { refused.repeated() } else { refused });
        }
        assert_eq!(unit.1.load(Ordering::SeqCst), 0);
        all_fits(&mut player);
        let [record] = &records(&player)[..] else {
            panic!("one record")
        };
        let cut = record["cut"].as_object().unwrap();
        assert_eq!(cut.keys().collect::<Vec<_>>(), [field]);
        let whole = match &body[field] {
            Value::String(s) => s.clone(),
            item => item.to_string(),
        };
        assert_eq!(cut[field]["bytes"], whole.len());
        let kept = &record[field];
        match field {
            "item" => assert_eq!(kept, &json!({ "id": "m9", "pr": 12 })),
            _ => {
                let kept = kept.as_str().unwrap();
                assert!(whole.starts_with(kept));
                let most = if field == "way" { 64 } else { 4096 };
                assert_eq!(kept.chars().count(), most);
            }
        }
        // The request's own body is whole in its claim.
        let claim = player.hub.writes().remove(0);
        assert!(claim.value["body"] == body, "{field}");
    }
}

#[tokio::test]
async fn a_long_stuck_reason_leaves_room_for_the_whole_event_and_skip() {
    struct Wordy;
    #[async_trait::async_trait]
    impl Unit for Wordy {
        async fn handle(&self, _: &Ctx, _: &Message) -> Handled {
            Handled::Stuck("x".repeat(80_000))
        }
    }
    let mut player = Player::new(&contracts()).unwrap();
    let hub = player.connect("sample");
    let mut running = Service::new("sample", "v1", hub.clone())
        .boot(chrono::DateTime::UNIX_EPOCH, None)
        .consume(&["evt.feed.say"])
        .start(Wordy)
        .await
        .unwrap();
    let text = "t".repeat(1_040_000);
    let id = say(&mut player, &text);
    let status = running.wait(|s| s.stuck.is_some()).await;
    all_fits(&mut player);
    let name = format!("doc.sample.stuck.{id}");
    let held = hub.doc_get(&name).await.unwrap().unwrap();
    assert!(held.value["message"]["body"]["text"] == text);
    let why = "x".repeat(4096);
    assert!(held.value["why"] == why);
    assert!(status.stuck == Some((id.clone(), why)));
    assert_eq!(
        override_reply(&player, &mut running, "s1", skip_of(&id)).await,
        Reply::done()
    );
    all_fits(&mut player);
}

/// A message that the unit refuses at any length stays aside, and its `unskip` is answered.
#[tokio::test]
async fn an_unskip_refused_at_length_is_answered() {
    struct Wordy;
    #[async_trait::async_trait]
    impl Unit for Wordy {
        async fn handle(&self, _: &Ctx, _: &Message) -> Handled {
            Handled::Refused("x".repeat(80_000))
        }
    }
    let mut player = Player::new(&contracts()).unwrap();
    let text = "t".repeat(1_040_000);
    seed_aside(&player, "m9", &aside_of("m9", &text)).await;
    let mut running = Service::new("sample", "v1", player.connect("sample"))
        .boot(chrono::DateTime::UNIX_EPOCH, None)
        .start(Wordy)
        .await
        .unwrap();
    let reply = override_reply(&player, &mut running, "o1", unskip_of("m9")).await;
    assert_eq!(reply.state, State::Refused);
    assert_eq!(reply.reason.unwrap().chars().count(), 4096);
    all_fits(&mut player);
}

/// A refusal of any length has its record and its claim: one that names what the request
/// gave, late or not, and one of the unit's own.
#[tokio::test]
async fn a_long_refusal_is_cut_to_what_fits() {
    let mut player = Player::new(&contracts()).unwrap();
    let hub = player.connect("sample");
    let long = "\u{1}".repeat(100_000);
    hub.doc_create("doc.sample.ready", json!(long))
        .await
        .unwrap();
    let mut running = patient(&player).await;
    let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
    let reply = override_reply(&player, &mut running, "o1", body.clone()).await;
    assert_eq!(reply, Reply::refused("\u{1}".repeat(4096)));
    // No override: it is refused with its own text, and has no record.
    let mut bad = body.clone();
    bad["way"] = json!("X".repeat(900_000));
    let reply = override_reply(&player, &mut running, "o2", bad).await;
    let why = reply.reason.unwrap();
    assert!(why.starts_with("not an override") && why.chars().count() == 4096);
    // Late and over a bound: refused as late, and cut all the same.
    player.clock.advance(chrono::Duration::hours(2));
    let mut over = body;
    over["reason"] = json!("r".repeat(5000));
    let reply = override_reply(&player, &mut running, "o3", over).await;
    assert_eq!(reply, Reply::refused(LATE_REASON));
    let records = records(&player);
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["cut"]["reason"]["bytes"], 5000);
    all_fits(&mut player);
}

/// A unit whose way `loosen` waits for `doc.sample.ready`, which says how it ends.
struct Patient;

#[async_trait::async_trait]
impl Unit for Patient {
    async fn way_or_later(
        &self,
        ctx: &Ctx,
        _: &Message,
        _: &hgl_ai_kit::Override,
    ) -> Option<hgl_ai_kit::WayOutcome> {
        let ready = ctx.hub.doc_get("doc.sample.ready").await.unwrap()?;
        Some(match ready.value.as_str() {
            Some(why) => hgl_ai_kit::WayOutcome::Refused(why.into()),
            None => hgl_ai_kit::WayOutcome::Done(hgl_ai_kit::Changed::default()),
        })
    }
}

async fn patient(player: &Player) -> Running {
    Service::new("sample", "v1", player.connect("sample"))
        .boot(chrono::DateTime::UNIX_EPOCH, None)
        .started(chrono::DateTime::UNIX_EPOCH)
        .ways(&["loosen"])
        .start(Patient)
        .await
        .unwrap()
}

/// PC-10: a unit's way that answers not yet has its claim, and no record and no reply; the
/// requests after it are answered. It is asked again, also after a restart and once its
/// `until` is over, until it is done or refused, which is recorded and answered once.
#[tokio::test]
async fn a_way_of_the_unit_that_answers_not_yet_is_asked_again() {
    for refusal in [None, Some("too late now")] {
        let mut player = Player::new(&contracts()).unwrap();
        let hub = player.connect("sample");
        let put_off = |s: &hgl_ai_kit::service::Status| s.deferred.iter().any(|d| d == "p1");
        let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
        let request = override_request("p1", "20261218T010000Z", body.clone());
        let mut first = patient(&player).await;
        player.hub.inject("req.sample.override", request);
        first.wait(put_off).await;
        let health = player.ask("sample", "health", json!({})).unwrap();
        first.wait(|s| s.answered.contains(&health)).await;
        let undecided = async |player: &Player| {
            assert!(player.reply_last("p1").is_none());
            assert!(records(player).is_empty());
            let record = hub.doc_get("doc.sample.override.p1").await.unwrap();
            assert!(record.is_none(), "{record:?}");
            let claim = hub.doc_get("doc.sample.override-claim.p1").await.unwrap();
            assert_eq!(claim.unwrap().value.get("refusal"), None);
        };
        undecided(&player).await;
        first.stop().await.unwrap();
        // Another process has it, two hours after its `until`: still not yet.
        let mut second = patient(&player).await;
        player.clock.advance(chrono::Duration::hours(3));
        second.wait(put_off).await;
        undecided(&player).await;
        hub.doc_create("doc.sample.ready", json!(refusal))
            .await
            .unwrap();
        player.clock.advance(chrono::Duration::seconds(31));
        second.wait(|s| s.answered.iter().any(|a| a == "p1")).await;
        let answer = refusal.map_or_else(Reply::done, Reply::refused);
        assert_eq!(reply_of(&player.reply_last("p1").unwrap().body), answer);
        let again = override_reply(&player, &mut second, "p1", body).await;
        assert_eq!(again, answer.repeated());
        let records = records(&player);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(
            records[0].get("refusal"),
            refusal.map(|r| json!(r)).as_ref()
        );
    }
}

/// PC-10: a run of an override that read no claim, held while another instance claims,
/// does and records the same id, finds the record: it reads the claim again and answers
/// what was done where the claim binds its request, and refuses it where the claim is of
/// another body.
#[tokio::test]
async fn a_run_that_read_no_claim_answers_the_record_written_since() {
    for another in [false, true] {
        let player = Player::new(&contracts()).unwrap();
        let mut first = loosening(&player).await;
        let loosen = |item: &str| json!({ "way": "loosen", "item": { "id": item }, "reason": "r" });
        let empty = player.hub.gate("get:doc.sample.override-claim.r1");
        let request = |item: &str| override_request("r1", "20261218T010000Z", loosen(item));
        player.hub.inject("req.sample.override", request("m9"));
        empty.reached().await;
        let mut second = loosening(&player).await;
        let theirs = if another { "m8" } else { "m9" };
        player.hub.inject("req.sample.override", request(theirs));
        second.wait(|s| s.answered.iter().any(|a| a == "r1")).await;
        assert_eq!(
            reply_of(&player.reply_last("r1").unwrap().body),
            Reply::done()
        );
        empty.open();
        first.wait(|s| s.answered.iter().any(|a| a == "r1")).await;
        let reply = reply_of(&player.reply_last("r1").unwrap().body);
        match another {
            false => assert_eq!(reply, Reply::done().repeated()),
            true => assert_eq!(reply, Reply::refused("r1 names another override")),
        }
        assert_eq!(records(&player).len(), 1);
    }
}

/// Reads `doc.sample.slow`, where a test holds it, then cannot get past the message.
struct SlowJam;

#[async_trait::async_trait]
impl Unit for SlowJam {
    async fn handle(&self, ctx: &Ctx, _: &Message) -> Handled {
        drop(ctx.hub.doc_get("doc.sample.slow").await);
        Handled::Stuck("jammed".into())
    }
}

/// PC-22: a first delivery that found no hold is held before its mark while the hub
/// gives the message again to the same durable, where another instance is stuck on it
/// and a `skip` sets it aside. The first one's mark finds the hold written since it
/// began and leaves it: the message stays set aside, and that delivery comes again
/// only as the hub would give it.
#[tokio::test]
async fn a_first_delivery_leaves_a_hold_written_since_it_began() {
    let mut player = Player::new(&contracts()).unwrap();
    let slow = player.hub.gate("get:doc.sample.slow");
    let first = Service::new("sample", "v1", player.connect("sample"))
        .boot(chrono::DateTime::UNIX_EPOCH, None)
        .started(chrono::DateTime::UNIX_EPOCH)
        .consume(&["evt.feed.say"])
        .start(SlowJam)
        .await
        .unwrap();
    let jam = say(&mut player, "jam");
    slow.reached().await;
    // Its ack wait ends: the same durable is given it again, to the second instance.
    let place = place_of(&player, &jam);
    player.hub.redeliver(&place);
    let unit = Sample::default();
    unit.jammed.store(true, Ordering::SeqCst);
    let (mut second, _host) = started(&player, unit).await;
    second.wait(|s| s.stuck.is_some()).await;
    let reply = override_reply(&player, &mut second, "s1", skip_of(&jam)).await;
    assert_eq!(reply, Reply::done());
    let (hub, name) = (player.connect("sample"), format!("doc.sample.stuck.{jam}"));
    assert_eq!(
        hub.doc_get(&name).await.unwrap().unwrap().value["hold"],
        "termed"
    );
    assert_eq!(termed(&player, &place), 1);
    let writes = player.hub.writes().len();
    slow.open();
    // Its delivery is left to come again, or its mark is written.
    player
        .hub
        .until(|h| {
            h.events(&place).iter().any(|e| matches!(e, Ev::Nak(_)))
                || h.writes()[writes..].iter().any(|w| w.name == name)
        })
        .await;
    assert!(player.hub.writes()[writes..].iter().all(|w| w.name != name));
    assert_eq!(
        hub.doc_get(&name).await.unwrap().unwrap().value["hold"],
        "termed"
    );
    assert_eq!(first.status().stuck, None);
    assert!(!player.hub.events(&place).contains(&Ev::Ack));
    first.stop().await.unwrap();
    // A retry later finds it settled: nothing is handed again.
    let entered = second.status().handled.len();
    player.clock.advance(chrono::Duration::seconds(30));
    let health = ask_health_reply(&player, &mut second).await;
    assert_eq!(health.state, State::Done);
    assert_eq!(second.status().handled.len(), entered);
}

/// Hands its hub to work of its own, which publishes once told to, and then waits on
/// what never comes.
#[derive(Clone, Default)]
struct Hangs {
    gave: Arc<tokio::sync::Notify>,
    later: Later,
}

#[async_trait::async_trait]
impl Unit for Hangs {
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        self.later.handle(ctx, m).await;
        self.gave.notify_one();
        std::future::pending().await
    }
}

/// PC-11: work that a unit given a message by `unskip` hands its hub to is fenced once
/// the service is ended there, inside the lease, as by `stop_unless`.
#[tokio::test]
async fn work_left_running_by_an_unskip_is_fenced_once_its_service_is_ended() {
    let player = Player::new(&contracts()).unwrap();
    let unit = Hangs::default();
    let (tx, rx) = tokio::sync::oneshot::channel();
    *unit.later.done.lock().unwrap() = Some(tx);
    let (gave, go) = (unit.gave.clone(), unit.later.go.clone());
    let running = Service::new("sample", "v1", player.connect("sample"))
        .boot(chrono::DateTime::UNIX_EPOCH, None)
        .started(chrono::DateTime::UNIX_EPOCH)
        .start(unit)
        .await
        .unwrap();
    seed_aside(&player, "m27", &aside_of("m27", "hangs")).await;
    let request = override_request("u12", "20261218T010000Z", unskip_of("m27"));
    player.hub.inject("req.sample.override", request);
    gave.notified().await;
    // Its stop waits on the handler, which never ends: it is ended there.
    assert!(running.stop_unless(std::future::ready(())).await.is_none());
    go.notify_one();
    assert!(!rx.await.unwrap());
    let stored = player.hub.stored().into_iter();
    assert!(!stored.into_iter().any(|m| m.subject == "evt.sample.later"));
}

/// An override asked at .250 whose sender waits to .750 is due at the next whole second,
/// as its envelope says: the unit reads it in time and does not spend it as late.
#[tokio::test]
async fn an_override_due_inside_a_second_is_read_in_time() {
    let player = Player::new(&contracts()).unwrap();
    let (running, _host) = started(&player, Sample::default()).await;
    player.clock.advance(chrono::Duration::milliseconds(250));
    let until = player.clock.now() + chrono::Duration::milliseconds(500);
    let operator = player.connect(&player.identity(hgl_ai_kit::testing::player::OPERATOR));
    let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
    let asked = operator
        .request(hgl_ai_kit::Draft::new("req.sample.override", body), until)
        .await
        .unwrap();
    let hgl_ai_kit::Answer::Reply(reply) = asked else {
        panic!("no reply: {asked:?}")
    };
    let reply = reply_of(&reply.body);
    assert_eq!(
        reply,
        Reply::refused("loosen is not a way of sample").with_reason()
    );
    // Taken at its whole second, where its sender's wait ends, it is late.
    let mut running = running;
    player.clock.set("2026-12-18T00:00:01Z".parse().unwrap());
    let at = override_request("at-1", "20261218T000001Z", skip_of("m9"));
    player.hub.inject("req.sample.override", at);
    running
        .wait(|s| s.answered.iter().any(|a| a == "at-1"))
        .await;
    let late = reply_of(&player.reply("at-1").unwrap().body);
    assert_eq!(late, Reply::refused(LATE_REASON).with_reason());
    running.stop().await.unwrap();
}

/// Does nothing but run.
struct Runs;
impl Unit for Runs {}

const SIGN: &str = "doc.sample.alive.host-a";

/// Without a host it writes no sign, so its bucket has only what the test puts there.
async fn runs(player: &Player, host: Option<&str>, file: &Path) -> Running {
    Service::new("sample", "v1", player.connect("sample"))
        .boot(chrono::DateTime::UNIX_EPOCH, host)
        .started(chrono::DateTime::UNIX_EPOCH)
        .host_file(file)
        .start(Runs)
        .await
        .unwrap()
}

fn up_id(player: &Player) -> Value {
    let stored = player.hub.stored();
    let up = stored.iter().rfind(|s| s.subject == "evt.sample.up");
    up.unwrap().decode().unwrap().body["id"].clone()
}

async fn next_sign(signs: &mut hgl_ai_kit::Revisions) -> Value {
    use futures::StreamExt as _;
    signs.next().await.unwrap().unwrap().value
}

/// Each service states that it runs, as it starts and then by the setting in force, which
/// it reads again at each beat. The record ends with the service (hgl-ai#3889).
#[tokio::test]
async fn it_states_that_it_runs_by_the_setting_in_force() {
    let mut player = Player::new(&contracts()).unwrap();
    let hub = player.connect("sample");
    let mut signs = hub.doc_watch(SIGN).await.unwrap();
    let file = host_file("[sample]\n");
    let mut running = runs(&player, Some("host-a"), &file).await;
    let first = next_sign(&mut signs).await;
    let id = up_id(&player);
    assert_eq!(
        first,
        json!({ "unit": "sample", "host": "host-a", "version": "v1", "id": id,
                "started_at": "19700101T000000Z", "at": "20261218T000000Z", "every_s": 60,
                "silent_after": 3 })
    );
    assert!(player.contracts.check("alive.v1", &first).is_empty());

    std::fs::write(&*file, "[kit]\nalive_every = \"10s\"\nsilent_after = 5\n").unwrap();
    player.clock.advance(chrono::Duration::seconds(60));
    let next = next_sign(&mut signs).await;
    assert_eq!(
        (&next["at"], &next["every_s"], &next["id"]),
        (&json!("20261218T000100Z"), &json!(10), &id)
    );
    assert_eq!(next["silent_after"], 5);
    // A bad value keeps the last good one, and health says so.
    std::fs::write(&*file, "[kit]\nalive_every = \"often\"\nsilent_after = 1\n").unwrap();
    player.clock.advance(chrono::Duration::seconds(10));
    let next = next_sign(&mut signs).await;
    assert_eq!(
        (&next["at"], &next["every_s"]),
        (&json!("20261218T000110Z"), &json!(10))
    );
    assert_eq!(next["silent_after"], 5);
    // The beat after it has the last one's trouble behind it.
    let gate = player.hub.gate(&format!("put:{SIGN}"));
    player.clock.advance(chrono::Duration::seconds(10));
    gate.reached().await;
    let health = ask_health(&mut player, &mut running).await;
    assert_eq!(health["checks"][1]["level"], "warn", "{health}");
    let detail = health["checks"][1]["detail"].as_str().unwrap();
    assert!(detail.contains("in force: 10s; "), "{detail}");
    assert!(detail.ends_with("in force: 5"), "{detail}");
    gate.open();
    next_sign(&mut signs).await;

    running.stop().await.unwrap();
    let writes = player.hub.writes().len();
    player.clock.advance(chrono::Duration::seconds(3600));
    tokio::task::yield_now().await;
    assert_eq!(player.hub.writes().len(), writes);
}

/// A write that fails is tried at the next beat, and the unit goes on meanwhile.
#[tokio::test]
async fn a_sign_of_life_that_is_not_written_stops_nothing() {
    let mut player = Player::new(&contracts()).unwrap();
    let hub = player.connect("sample");
    let mut signs = hub.doc_watch(SIGN).await.unwrap();
    player.hub.cut(SIGN, 0);
    let file = host_file("");
    let gate = player.hub.gate(&format!("create:{SIGN}"));
    let mut running = runs(&player, Some("host-a"), &file).await;
    gate.reached().await;
    gate.open();
    // The next beat is held, so the first one is over: it failed.
    let gate = player.hub.gate(&format!("create:{SIGN}"));
    player.clock.advance(chrono::Duration::seconds(60));
    gate.reached().await;
    let health = ask_health(&mut player, &mut running).await;
    let detail = health["checks"][1]["detail"].as_str().unwrap();
    assert!(detail.contains(SIGN), "{detail}");
    gate.open();
    assert_eq!(next_sign(&mut signs).await["at"], "20261218T000100Z");
    running.stop().await.unwrap();
}

/// Of two processes of a unit on one host both write, and the last one is read.
#[tokio::test]
async fn two_processes_write_one_sign_and_their_ids_tell_them_apart() {
    let player = Player::new(&contracts()).unwrap();
    let hub = player.connect("sample");
    let name = "doc.sample.alive.host_2ea";
    let mut signs = hub.doc_watch(name).await.unwrap();
    let file = host_file("");
    let old = runs(&player, Some("host.a"), &file).await;
    let old_id = next_sign(&mut signs).await["id"].clone();
    let new = runs(&player, Some("host.a"), &file).await;
    let sign = next_sign(&mut signs).await;
    assert_eq!(
        (&sign["id"], &sign["host"]),
        (&up_id(&player), &json!("host.a"))
    );
    assert_ne!(sign["id"], old_id);
    player.clock.advance(chrono::Duration::seconds(60));
    let (a, b) = (next_sign(&mut signs).await, next_sign(&mut signs).await);
    assert!([&a["id"], &b["id"]].contains(&&old_id) && a["id"] != b["id"]);
    old.stop().await.unwrap();
    player.clock.advance(chrono::Duration::seconds(60));
    assert_eq!(next_sign(&mut signs).await["id"], sign["id"]);
    new.stop().await.unwrap();
}

/// A document of the unit's own under that name, as the builder keeps, stays as it is.
#[tokio::test]
async fn a_document_of_the_units_own_is_not_written_over() {
    let mut player = Player::new(&contracts()).unwrap();
    let hub = player.connect("sample");
    let own = json!({ "host": "host-a", "owner": 1, "holds_secs": 120, "runs": true });
    let revision = hub.doc_create(SIGN, own.clone()).await.unwrap();
    let file = host_file("");
    let gate = player.hub.gate(&format!("get:{SIGN}"));
    let mut running = runs(&player, Some("host-a"), &file).await;
    gate.reached().await;
    gate.open();
    let gate = player.hub.gate(&format!("get:{SIGN}"));
    player.clock.advance(chrono::Duration::seconds(60));
    gate.reached().await;
    let health = ask_health(&mut player, &mut running).await;
    assert_eq!(health["checks"][1]["name"], "alive");
    gate.open();
    running.stop().await.unwrap();
    let doc = hub.doc_get(SIGN).await.unwrap().unwrap();
    assert_eq!((doc.revision, doc.value), (revision, own));
}

/// Its own check fails until it is well.
#[derive(Clone, Default)]
struct Warming {
    well: Arc<std::sync::atomic::AtomicBool>,
    /// How often its checks were asked, for a test to wait on.
    asked: Arc<tokio::sync::watch::Sender<usize>>,
}

#[async_trait::async_trait]
impl Unit for Warming {
    async fn checks(&self, _: &Ctx) -> Vec<hgl_ai_kit::Check> {
        self.asked.send_modify(|n| *n += 1);
        vec![match self.well.load(Ordering::SeqCst) {
            true => hgl_ai_kit::Check::ok("warm", "it is"),
            false => hgl_ai_kit::Check::fail("warm", "not yet", "wait"),
        }]
    }
}

fn warming(player: &Player, file: &Path) -> Service {
    Service::new("sample", "v1", player.connect("sample"))
        .boot(chrono::DateTime::UNIX_EPOCH, None)
        .started(chrono::DateTime::UNIX_EPOCH)
        .host_file(file)
}

/// The detail of the check `ready`, which is there only while the notice is not sent.
fn not_ready(health: &Value) -> Option<&str> {
    let checks = health["checks"].as_array().unwrap();
    let ready = checks.iter().find(|c| c["name"] == "ready")?;
    assert_eq!(ready["level"], "warn");
    ready["detail"].as_str()
}

/// Under `Type=exec` and on macOS there is no socket: health is not asked, nor changed.
#[tokio::test]
async fn without_a_service_manager_it_tells_no_one() {
    let mut player = Player::new(&contracts()).unwrap();
    let (file, unit) = (host_file(""), Warming::default());
    let service = warming(&player, &file);
    let mut running = service.start(unit.clone()).await.unwrap();
    let health = ask_health(&mut player, &mut running).await;
    assert_eq!(not_ready(&health), None);
    assert_eq!(*unit.asked.borrow(), 1, "by the request alone");
    running.stop().await.unwrap();
}

#[cfg(target_os = "linux")]
mod ready {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixDatagram;

    use super::*;

    /// The socket of a service manager, a name below `TMPDIR` as systemd's is (an abstract
    /// name is refused where the test runs, hgl-ai#4439). It is named by a descriptor of its
    /// directory, which keeps the path short: a socket's address holds about 100 bytes.
    struct Notify {
        name: String,
        /// The directory, and the descriptor that names it, are kept as long as the socket.
        _open: std::fs::File,
        _dir: hgl_ai_kit::testing::hub_process::OwnedDir,
    }

    /// A name for the socket of a service manager: nothing is bound to it yet.
    fn name() -> Notify {
        let dir = hgl_ai_kit::testing::hub_process::OwnedDir::new("kit-ready").unwrap();
        let open = std::fs::File::open(dir.path()).unwrap();
        let name = format!("/proc/self/fd/{}/notify", open.as_raw_fd());
        Notify {
            name,
            _open: open,
            _dir: dir,
        }
    }

    fn manager(name: &str) -> tokio::net::UnixDatagram {
        let socket = UnixDatagram::bind(name).unwrap();
        socket.set_nonblocking(true).unwrap();
        tokio::net::UnixDatagram::from_std(socket).unwrap()
    }

    async fn told(manager: &tokio::net::UnixDatagram) {
        let mut buf = [0; 64];
        let n = manager.recv(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"READY=1");
    }

    fn silent(manager: &tokio::net::UnixDatagram) {
        let got = manager.try_recv(&mut [0; 64]);
        assert_eq!(got.unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }

    /// Not at the start of the process: once no check fails, and once only. Meanwhile it
    /// answers, and health says why and the wait in force (hgl-ai#4068).
    #[tokio::test]
    async fn systemd_is_told_once_the_unit_is_healthy() {
        let mut player = Player::new(&contracts()).unwrap();
        let (name, unit) = (name(), Warming::default());
        let manager = manager(&name.name);
        let file = host_file("");
        let service = warming(&player, &file).notify_socket(name.name.as_ref());
        let mut running = service.start(unit.clone()).await.unwrap();
        // The notice is tried before the first request is taken.
        let health = ask_health(&mut player, &mut running).await;
        assert_eq!(
            not_ready(&health),
            Some("not ready, as these fail: warm; tried again every 5s")
        );
        // The setting is read at each try; a bad one keeps the last good one.
        for (text, says) in [
            ("[kit]\nready_every = \"2s\"\n", "; tried again every 2s"),
            ("[kit]\nready_every = \"61s\"\n", "; in force: 2s"),
        ] {
            std::fs::write(&*file, text).unwrap();
            let mut asked = unit.asked.subscribe();
            player.clock.advance(chrono::Duration::seconds(5));
            // By the try: the request, which could be taken before it, comes after.
            asked.changed().await.unwrap();
            let health = ask_health(&mut player, &mut running).await;
            let detail = not_ready(&health).unwrap();
            assert!(detail.ends_with(says), "{detail}");
        }
        silent(&manager);

        unit.well.store(true, Ordering::SeqCst);
        player.clock.advance(chrono::Duration::seconds(2));
        told(&manager).await;
        let health = ask_health(&mut player, &mut running).await;
        assert_eq!(not_ready(&health), None);
        let asked = *unit.asked.borrow();
        player.clock.advance(chrono::Duration::seconds(3600));
        ask_health(&mut player, &mut running).await;
        assert_eq!(*unit.asked.borrow(), asked + 1);
        silent(&manager);
        running.stop().await.unwrap();
    }

    /// [`Warming`], whose message and whose way read `doc.sample.slow`, where a test holds them.
    struct Long(Warming);

    #[async_trait::async_trait]
    impl Unit for Long {
        async fn checks(&self, ctx: &Ctx) -> Vec<hgl_ai_kit::Check> {
            self.0.checks(ctx).await
        }

        async fn handle(&self, ctx: &Ctx, _: &Message) -> Handled {
            drop(ctx.hub.doc_get("doc.sample.slow").await);
            Handled::Done
        }

        async fn way(
            &self,
            ctx: &Ctx,
            _: &Message,
            _: &hgl_ai_kit::Override,
        ) -> hgl_ai_kit::WayOutcome {
            drop(ctx.hub.doc_get("doc.sample.slow").await);
            hgl_ai_kit::WayOutcome::Done(hgl_ai_kit::Changed::default())
        }
    }

    /// PC-22: a unit that gets well during a long message or request is said to be ready
    /// then, and not once it is through: systemd would have ended it (hgl-ai#4669).
    #[tokio::test]
    async fn systemd_is_told_while_a_long_piece_of_work_runs() {
        for request in [false, true] {
            let mut player = Player::new(&contracts()).unwrap();
            let slow = player.hub.gate("get:doc.sample.slow");
            let (name, unit, file) = (name(), Warming::default(), host_file(""));
            let manager = manager(&name.name);
            let mut running = warming(&player, &file)
                .notify_socket(name.name.as_ref())
                .consume(&["evt.feed.say"])
                .ways(&["loosen"])
                .start(Long(unit.clone()))
                .await
                .unwrap();
            if request {
                let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
                let request = override_request("l1", "20261218T010000Z", body);
                player.hub.inject("req.sample.override", request);
            } else {
                say(&mut player, "long");
            }
            slow.reached().await;
            let mut asked = unit.asked.subscribe();
            player.clock.advance(chrono::Duration::seconds(5));
            asked.changed().await.unwrap();
            silent(&manager);
            unit.well.store(true, Ordering::SeqCst);
            player.clock.advance(chrono::Duration::seconds(5));
            told(&manager).await;
            let status = running.status();
            assert!(status.handled.is_empty() && status.answered.is_empty());
            slow.open();
            running
                .wait(|s| s.handled.len() + s.answered.len() == 1)
                .await;
            running.stop().await.unwrap();
            silent(&manager);
        }
    }

    /// Its checks read `doc.sample.slow` once it is well, where a test holds them; it cannot
    /// get past a message.
    struct Jams(Warming);

    #[async_trait::async_trait]
    impl Unit for Jams {
        async fn checks(&self, ctx: &Ctx) -> Vec<hgl_ai_kit::Check> {
            let checks = self.0.checks(ctx).await;
            if self.0.well.load(Ordering::SeqCst) {
                drop(ctx.hub.doc_get("doc.sample.slow").await);
            }
            checks
        }

        async fn handle(&self, _: &Ctx, _: &Message) -> Handled {
            Handled::Stuck("jammed".into())
        }
    }

    /// PC-11: a message that gets stuck while the unit's checks run holds the notice up, though
    /// each of those passes (review 13397).
    #[tokio::test]
    async fn systemd_is_not_told_where_a_message_gets_stuck_during_the_checks() {
        let mut player = Player::new(&contracts()).unwrap();
        let (name, unit, file) = (name(), Warming::default(), host_file(""));
        let manager = manager(&name.name);
        let mut running = warming(&player, &file)
            .notify_socket(name.name.as_ref())
            .consume(&["evt.feed.say"])
            .start(Jams(unit.clone()))
            .await
            .unwrap();
        // Past the first try, which fails.
        ask_health(&mut player, &mut running).await;
        let slow = player.hub.gate("get:doc.sample.slow");
        unit.well.store(true, Ordering::SeqCst);
        player.clock.advance(chrono::Duration::seconds(5));
        slow.reached().await;
        say(&mut player, "jam");
        running.wait(|s| s.stuck.is_some()).await;
        slow.open();
        let health = ask_health(&mut player, &mut running).await;
        assert_eq!(
            not_ready(&health),
            Some("not ready, as these fail: messages; tried again every 5s")
        );
        silent(&manager);
        running.stop().await.unwrap();
    }

    /// A notice that does not arrive stops nothing and is sent again.
    #[tokio::test]
    async fn a_notice_that_cannot_be_sent_is_tried_again() {
        let mut player = Player::new(&contracts()).unwrap();
        let (name, unit, file) = (name(), Warming::default(), host_file(""));
        unit.well.store(true, Ordering::SeqCst);
        let service = warming(&player, &file).notify_socket(name.name.as_ref());
        let mut running = service.start(unit).await.unwrap();
        let health = ask_health(&mut player, &mut running).await;
        let detail = not_ready(&health).unwrap();
        assert!(detail.contains("cannot be told"), "{detail}");
        let manager = manager(&name.name);
        player.clock.advance(chrono::Duration::seconds(5));
        told(&manager).await;
        running.stop().await.unwrap();
    }
}

/// The level and the detail of the row of the bucket, which no health is without.
async fn bucket_row(player: &mut Player, running: &mut Running) -> (String, String) {
    let health = ask_health(player, running).await;
    let checks = health["checks"].as_array().unwrap();
    assert_eq!(checks[0]["name"], "messages", "{health}");
    let row = checks.iter().find(|c| c["name"] == "bucket").unwrap();
    let text = |key: &str| row[key].as_str().unwrap().to_owned();
    (text("level"), text("detail"))
}

const TEN_MINUTES: std::time::Duration = std::time::Duration::from_secs(600);

/// The row once the read that this health begins has ended, the `reads`th.
async fn read_row(player: &mut Player, running: &mut Running, reads: u64) -> (String, String) {
    bucket_row(player, running).await;
    running.wait(|s| s.bucket_reads == reads).await;
    bucket_row(player, running).await
}

/// A deletion marker is a key too, and a limit that is changed holds without a restart or
/// another read.
#[tokio::test(start_paused = true)]
async fn health_warns_above_the_limit_of_its_bucket() {
    let mut player = Player::new(&contracts()).unwrap();
    let hub = player.connect("sample");
    let file = host_file("[kit]\nbucket_keys = 3\n");
    let mut running = runs(&player, None, &file).await;
    let gone = hub.doc_create("doc.sample.a", json!(1)).await.unwrap();
    hub.doc_delete("doc.sample.a", gone).await.unwrap();
    hub.doc_create("doc.sample.b", json!(1)).await.unwrap();
    let below = "KV_doc_sample: 2 keys (limit 3), 2 messages, 0.000 GB (limit 10), \
                 read 20261218T000000Z";
    let row = read_row(&mut player, &mut running, 1).await;
    assert_eq!(row, ("ok".into(), below.into()));

    for (reads, name, level) in [(2, "doc.sample.c", "ok"), (3, "doc.sample.d", "warn")] {
        hub.doc_create(name, json!(1)).await.unwrap();
        tokio::time::advance(TEN_MINUTES).await;
        let row = read_row(&mut player, &mut running, reads).await;
        assert_eq!(row.0, level, "{name}: {}", row.1);
    }
    let above = "KV_doc_sample: 4 keys (limit 3), 4 messages, 0.000 GB (limit 10), \
                 read 20261218T000000Z; above [kit] bucket_keys";
    let row = bucket_row(&mut player, &mut running).await;
    assert_eq!(row, ("warn".into(), above.into()));
    std::fs::write(&*file, "[kit]\nbucket_keys = 4\n").unwrap();
    let (level, detail) = bucket_row(&mut player, &mut running).await;
    assert_eq!(level, "ok", "{detail}");
    std::fs::write(&*file, "[kit]\nbucket_keys = 0\n").unwrap();
    let (level, detail) = bucket_row(&mut player, &mut running).await;
    assert_eq!(level, "warn");
    assert!(detail.contains("4 keys (limit 4)"), "{detail}");
    assert!(detail.ends_with("; in force: 4"), "{detail}");
    assert_eq!(running.status().bucket_reads, 3);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn health_warns_above_the_gigabytes_of_its_bucket() {
    let mut player = Player::new(&contracts()).unwrap();
    let hub = player.connect("sample");
    hub.doc_create("doc.sample.a", json!(1)).await.unwrap();
    let file = host_file("[kit]\nbucket_gb = 2\n");
    let mut running = runs(&player, None, &file).await;
    let limit = 2_000_000_000;
    for (reads, bytes, level) in [
        (1, limit - 1, "ok"),
        (2, limit, "ok"),
        (3, limit + 1, "warn"),
    ] {
        player.hub.weigh("KV_doc_sample", bytes);
        let (is, detail) = read_row(&mut player, &mut running, reads).await;
        assert_eq!(is, level, "{bytes}: {detail}");
        assert!(detail.contains("2.000 GB (limit 2)"), "{detail}");
        assert_eq!(detail.ends_with("above [kit] bucket_gb"), level == "warn");
        tokio::time::advance(TEN_MINUTES).await;
    }
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_hundred_healths_in_ten_minutes_read_the_bucket_once() {
    let mut player = Player::new(&contracts()).unwrap();
    let hub = player.connect("sample");
    hub.doc_create("doc.sample.a", json!(1)).await.unwrap();
    let file = host_file("");
    let mut running = runs(&player, None, &file).await;
    // The first read is let through and the next one fails.
    player.hub.cut("stream:KV_doc_sample", 1);
    let (level, detail) = bucket_row(&mut player, &mut running).await;
    assert_eq!(level, "ok", "{detail}");
    running.wait(|s| s.bucket_reads == 1).await;
    for n in 1..100 {
        tokio::time::advance(TEN_MINUTES / 100).await;
        let (level, detail) = bucket_row(&mut player, &mut running).await;
        assert_eq!(level, "ok", "{n}: {detail}");
        assert!(detail.contains("1 keys (limit 150000)"), "{detail}");
    }
    tokio::time::advance(TEN_MINUTES / 100).await;
    // A failed read counts too: the next one is ten minutes after it.
    let failed = read_row(&mut player, &mut running, 2).await;
    for (level, detail) in [failed, bucket_row(&mut player, &mut running).await] {
        assert_eq!(level, "warn");
        assert!(detail.contains("cut at stream:KV_doc_sample"), "{detail}");
        assert!(detail.contains("1 keys (limit 150000)"), "{detail}");
    }
    tokio::time::advance(TEN_MINUTES).await;
    let (level, detail) = read_row(&mut player, &mut running, 3).await;
    assert_eq!(level, "ok", "{detail}");
    running.stop().await.unwrap();
}

/// The gate holds one read, so a second one would be answered. Health waits for neither.
#[tokio::test(start_paused = true)]
async fn health_is_given_while_the_hub_does_not_answer_for_the_bucket() {
    let mut player = Player::new(&contracts()).unwrap();
    let hub = player.connect("sample");
    hub.doc_create("doc.sample.a", json!(1)).await.unwrap();
    let file = host_file("");
    let mut running = runs(&player, None, &file).await;
    let gate = player.hub.gate("stream:KV_doc_sample");
    let (level, detail) = bucket_row(&mut player, &mut running).await;
    assert_eq!(level, "ok", "{detail}");
    assert!(detail.contains("the hub is asked now"), "{detail}");
    gate.reached().await;
    assert_eq!(running.status().bucket_reads, 0, "the read is still held");
    for _ in 0..3 {
        tokio::time::advance(TEN_MINUTES).await;
        let (level, detail) = bucket_row(&mut player, &mut running).await;
        assert_eq!(level, "warn");
        assert!(detail.ends_with("no answer yet"), "{detail}");
    }
    assert_eq!(running.status().bucket_reads, 0);
    gate.open();
    running.wait(|s| s.bucket_reads == 1).await;
    // The figures have the time of the answer, not that of the health that shows them. The
    // health begins the next read, which is held.
    let gate = player.hub.gate("stream:KV_doc_sample");
    player.clock.advance(chrono::Duration::minutes(5));
    let (level, detail) = bucket_row(&mut player, &mut running).await;
    assert_eq!(level, "ok", "{detail}");
    assert!(detail.ends_with("read 20261218T000000Z"), "{detail}");
    gate.reached().await;
    running.stop().await.unwrap();
}
