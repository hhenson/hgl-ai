//! The sample unit's unit tests and contract tests, on the hub in memory.

mod sample;

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use hgl_ai_kit::testing::contract;
use hgl_ai_kit::testing::player::Player;
use hgl_ai_kit::{Reply, Running, State};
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
    assert_eq!(up["started_at"], hgl_ai_kit::service::started_at());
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
    // A late one is refused before any write, and leaves no record.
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
            format!("doc.sample.override.{id}")
        ]
    );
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
    let claim = json!({ "request": "cut-1", "by": "operator", "way": "loosen" });
    player
        .connect("sample")
        .doc_create("doc.sample.override-claim.cut-1", claim)
        .await
        .unwrap();
    player.clock.advance(chrono::Duration::hours(2));
    let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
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
    assert!(player.hub.writes().is_empty());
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
    let claim = json!({ "request": "cut-2", "by": "operator", "way": "skip" });
    hub.doc_create("doc.sample.override-claim.cut-2", claim)
        .await
        .unwrap();
    let body = json!({ "way": "skip", "item": { "id": "m7" }, "reason": "jammed" });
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
