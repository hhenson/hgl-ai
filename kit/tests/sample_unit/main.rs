//! The sample unit's unit tests and contract tests, on the hub in memory.

mod sample;

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use hgl_ai_kit::testing::contract;
use hgl_ai_kit::testing::player::Player;
use hgl_ai_kit::{Clock, Reply, Running, State};
use serde_json::{Value, json};

use sample::Sample;

fn manifest() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn contracts() -> Vec<PathBuf> {
    vec![manifest().join("tests/fixtures/contracts")]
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

fn say(player: &mut Player, text: &str) -> String {
    let example = json!({
        "env": { "id": "", "kind": "evt.feed.say", "v": 1, "time": "20261218T000000Z", "sender": "feed" },
        "body": { "text": text },
    });
    player.give(&example, false).unwrap().0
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
    assert_eq!(
        health["checks"][1],
        json!({ "name": "greeting", "level": "ok", "detail": "set" })
    );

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
            "doc.sample.override-claim.late-1".into(),
            "doc.sample.override.late-1".into(),
        ]
    );
    let late = player.hub.writes()[2].value.clone();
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
    let claim = json!({ "request": "cut-1", "by": "operator", "way": "loosen", "body": body,
        "event": "cut-1-event" });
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
    player
        .connect("sample")
        .doc_create("doc.sample.override.again-1", record.clone())
        .await
        .unwrap();
    let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
    player.hub.inject(
        "req.sample.override",
        override_request("again-1", "20261218T010000Z", body),
    );
    running
        .wait(|s| s.answered.iter().any(|a| a == "again-1"))
        .await;
    let reply = reply_of(&player.reply("again-1").unwrap().body);
    assert_eq!(reply, Reply::refused("no").repeated());
    assert_eq!(records(&player), [record]);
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
    let unit_toml = manifest().join("tests/sample_unit/unit.toml");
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

/// A `skip` cut short after it set the message aside and before its record: asked
/// again, the aside names this request, so it is done and nothing is set aside twice.
#[tokio::test]
async fn a_skip_cut_short_before_its_record_is_done_when_asked_again() {
    let player = Player::new(&contracts()).unwrap();
    let mut running = sample::start(
        player.connect("sample"),
        &host_file(HOST),
        Sample::default(),
    )
    .await
    .unwrap();
    let hub = player.connect("sample");
    let message = json!({
        "env": { "id": "m7", "kind": "evt.feed.say", "v": 1, "time": "20261218T000000Z", "sender": "feed" },
        "body": { "text": "jam" },
    });
    let aside =
        json!({ "message": message, "place": { "stream": "EVT", "seq": 1 }, "skip": "cut-2" });
    hub.doc_create("doc.sample.aside.m7", aside.clone())
        .await
        .unwrap();
    let body = json!({ "way": "skip", "item": { "id": "m7" }, "reason": "jammed" });
    let claim = json!({ "request": "cut-2", "by": "operator", "way": "skip", "body": body,
        "event": "cut-2-event" });
    hub.doc_create("doc.sample.override-claim.cut-2", claim)
        .await
        .unwrap();
    player.hub.inject(
        "req.sample.override",
        override_request("cut-2", "20261218T010000Z", body),
    );
    running
        .wait(|s| s.answered.iter().any(|a| a == "cut-2"))
        .await;
    assert_eq!(
        reply_of(&player.reply("cut-2").unwrap().body),
        Reply::done()
    );
    assert_eq!(records(&player)[0]["aside"], "m7");
    let kept = hub.doc_get("doc.sample.aside.m7").await.unwrap().unwrap();
    assert_eq!((kept.value, kept.revision.0), (aside, 1));
}

async fn started(player: &Player, unit: Sample) -> (Running, HostFile) {
    let host = host_file(HOST);
    let running = sample::start(player.connect("sample"), &host, unit)
        .await
        .unwrap();
    (running, host)
}

async fn override_reply(player: &Player, running: &mut Running, id: &str, body: Value) -> Reply {
    player.hub.inject(
        "req.sample.override",
        override_request(id, "20261218T010000Z", body),
    );
    running.wait(|s| s.answered.iter().any(|a| a == id)).await;
    reply_of(&player.reply_last(id).unwrap().body)
}

/// An `unskip` that the unit refuses leaves the message aside: it is owed until done.
#[tokio::test]
async fn an_unskip_that_the_unit_refuses_keeps_it_aside() {
    let player = Player::new(&contracts()).unwrap();
    let (mut running, _host) = started(&player, Sample::default()).await;
    let message = json!({
        "env": { "id": "m8", "kind": "evt.feed.say", "v": 1, "time": "20261218T000000Z", "sender": "feed" },
        "body": { "text": "" },
    });
    let aside = json!({ "message": message, "place": { "stream": "EVT", "seq": 1 }, "skip": "s0" });
    let hub = player.connect("sample");
    hub.doc_create("doc.sample.aside.m8", aside.clone())
        .await
        .unwrap();
    let body = json!({ "way": "unskip", "item": { "id": "m8" }, "reason": "mended" });
    let reply = override_reply(&player, &mut running, "u1", body).await;
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("stays aside: no text"));
    let kept = hub.doc_get("doc.sample.aside.m8").await.unwrap().unwrap();
    assert_eq!(kept.value, aside);
}

/// A `skip` cut short after it wrote the aside and before `term`: the message comes
/// again and is stuck again, and the same request finishes it.
#[tokio::test]
async fn a_skip_cut_short_before_term_is_finished_on_the_message_given_again() {
    let player = Player::new(&contracts()).unwrap();
    let unit = Sample::default();
    unit.jammed.store(true, Ordering::SeqCst);
    let (mut running, _host) = started(&player, unit).await;
    let mut player = player;
    let jam = say(&mut player, "jam");
    running.wait(|s| s.stuck.is_some()).await;
    let body = json!({ "way": "skip", "item": { "id": jam }, "reason": "jammed" });
    let hub = player.connect("sample");
    let claim = json!({ "request": "cut-3", "by": "operator", "way": "skip", "body": body,
        "event": "cut-3-event" });
    hub.doc_create("doc.sample.override-claim.cut-3", claim)
        .await
        .unwrap();
    let message = json!({
        "env": { "id": jam, "kind": "evt.feed.say", "v": 1, "time": "20261218T000000Z", "sender": "feed" },
        "body": { "text": "jam" },
    });
    let aside =
        json!({ "message": message, "place": { "stream": "EVT", "seq": 1 }, "skip": "cut-3" });
    hub.doc_create(&format!("doc.sample.aside.{jam}"), aside)
        .await
        .unwrap();
    let reply = override_reply(&player, &mut running, "cut-3", body).await;
    assert_eq!(reply, Reply::done());
    let place = player
        .hub
        .stored()
        .into_iter()
        .find(|s| s.decode().is_ok_and(|m| m.env.id == jam))
        .unwrap()
        .place;
    assert!(
        player
            .hub
            .events(&place)
            .contains(&hgl_ai_kit::hub::memory::Ev::Term)
    );
    let kept = hub
        .doc_get(&format!("doc.sample.aside.{jam}"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.value["skip"], "cut-3");
    assert_eq!(records(&player)[0]["aside"], json!(jam));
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
    let claim = json!({ "request": "b1", "by": "operator", "way": "loosen", "body": body,
        "event": "b1-event" });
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

/// A `skip` that an instance takes of a message another holds: the aside is written
/// from the stuck document, and the holder terminates the message at its next try,
/// so the unit does not have it. A stop after `term`, before the stuck document is
/// cleared, is finished when asked again, and not left to the holder.
#[tokio::test]
async fn a_skip_sets_aside_a_message_another_instance_holds() {
    let mut player = Player::new(&contracts()).unwrap();
    let unit = Sample::default();
    unit.jammed.store(true, Ordering::SeqCst);
    let said = unit.said.clone();
    let (mut running, _host) = started(&player, unit).await;
    let jam = say(&mut player, "jam");
    running.wait(|s| s.stuck.is_some()).await;
    let hub = player.connect("sample");
    let held = hub
        .doc_get(&format!("doc.sample.stuck.{jam}"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(held.value["message"]["body"]["text"], "jam");
    // Another instance's skip: its aside, from the stuck document.
    let aside = json!({ "message": held.value["message"], "place": held.value["place"],
        "skip": "elsewhere" });
    hub.doc_create(&format!("doc.sample.aside.{jam}"), aside)
        .await
        .unwrap();
    player.clock.advance(chrono::Duration::seconds(30));
    let status = running
        .wait(|s| s.handled.iter().any(|(_, id, _)| *id == jam))
        .await;
    assert_eq!(status.stuck, None);
    assert!(said.lock().unwrap().is_empty());
    let place = player
        .hub
        .stored()
        .into_iter()
        .find(|s| s.decode().is_ok_and(|m| m.env.id == jam))
        .unwrap()
        .place;
    assert_eq!(
        player.hub.events(&place),
        [hgl_ai_kit::hub::memory::Ev::Term]
    );
    let held = hub.doc_get(&format!("doc.sample.stuck.{jam}")).await;
    assert_eq!(held.unwrap().unwrap().value["cleared"], true);

    // Held by another instance, and taken here: set aside from the stuck document.
    let message = json!({
        "env": { "id": "m5", "kind": "evt.feed.say", "v": 1, "time": "20261218T000000Z", "sender": "feed" },
        "body": { "text": "jam" },
    });
    let place = json!({ "stream": "EVT", "seq": 9 });
    let held = json!({ "message": message, "place": place, "why": "jammed" });
    hub.doc_create("doc.sample.stuck.m5", held).await.unwrap();
    let body = json!({ "way": "skip", "item": { "id": "m5" }, "reason": "jammed" });
    let reply = override_reply(&player, &mut running, "d1", body).await;
    assert_eq!(reply, Reply::done());
    let aside = hub.doc_get("doc.sample.aside.m5").await.unwrap().unwrap();
    assert_eq!(
        aside.value,
        json!({ "message": message, "place": place, "skip": "d1" })
    );
    let held = hub.doc_get("doc.sample.stuck.m5").await.unwrap().unwrap();
    assert_eq!(held.value["cleared"], true);

    // Stopped after term, before the stuck document was cleared: finished here.
    let held = json!({ "message": message, "place": place, "why": "jammed" });
    hub.doc_create("doc.sample.stuck.m6", held).await.unwrap();
    let aside = json!({ "message": message, "place": place, "skip": "d2" });
    hub.doc_create("doc.sample.aside.m6", aside).await.unwrap();
    let body = json!({ "way": "skip", "item": { "id": "m6" }, "reason": "jammed" });
    let claim = json!({ "request": "d2", "by": "operator", "way": "skip", "body": body,
        "event": "d2-event" });
    hub.doc_create("doc.sample.override-claim.d2", claim)
        .await
        .unwrap();
    let reply = override_reply(&player, &mut running, "d2", body).await;
    assert_eq!(reply, Reply::done());
    let held = hub.doc_get("doc.sample.stuck.m6").await.unwrap().unwrap();
    assert_eq!(held.value["cleared"], true);
    assert!(running.status().deferred.is_empty());
}

/// One `unskip` alone gives a message: one that another request took is refused; one
/// cut short after it took the aside gives it to the unit again, once it is asked again.
#[tokio::test]
async fn an_unskip_takes_the_aside_before_the_unit_has_it() {
    let player = Player::new(&contracts()).unwrap();
    let unit = Sample::default();
    let said = unit.said.clone();
    let (mut running, _host) = started(&player, unit).await;
    let hub = player.connect("sample");
    let message = json!({
        "env": { "id": "m11", "kind": "evt.feed.say", "v": 1, "time": "20261218T000000Z", "sender": "feed" },
        "body": { "text": "again" },
    });
    let aside = json!({ "message": message, "place": { "stream": "EVT", "seq": 1 },
        "skip": "s0", "unskip": "u0" });
    let revision = hub
        .doc_create("doc.sample.aside.m11", aside.clone())
        .await
        .unwrap();
    let body = json!({ "way": "unskip", "item": { "id": "m11" }, "reason": "mended" });
    let reply = override_reply(&player, &mut running, "u1", body.clone()).await;
    assert_eq!(reply, Reply::refused("m11 is not set aside"));
    assert!(said.lock().unwrap().is_empty());
    // u0 took it and was cut short before the unit had it.
    let claim = json!({ "request": "u0", "by": "operator", "way": "unskip", "body": body,
        "event": "u0-event" });
    hub.doc_create("doc.sample.override-claim.u0", claim)
        .await
        .unwrap();
    let reply = override_reply(&player, &mut running, "u0", body.clone()).await;
    assert_eq!(reply, Reply::done());
    assert_eq!(*said.lock().unwrap(), ["hello again"]);
    let given = hub.doc_get("doc.sample.aside.m11").await.unwrap().unwrap();
    assert!(given.revision > revision);
    assert_eq!(
        (&given.value["unskip"], &given.value["given"]),
        (&json!("u0"), &json!(true))
    );
    let reply = override_reply(&player, &mut running, "u2", body).await;
    assert_eq!(reply, Reply::refused("m11 is not set aside"));
    assert_eq!(said.lock().unwrap().len(), 1);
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
    assert!(records(&player).is_empty());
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
