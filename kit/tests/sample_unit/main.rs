//! The sample unit's unit tests and contract tests, on the hub in memory.

mod sample;

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use hgl_ai_kit::testing::contract;
use hgl_ai_kit::testing::player::Player;
use hgl_ai_kit::{Reply, Running};
use serde_json::{Value, json};

use sample::Sample;

fn manifest() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn contracts() -> Vec<PathBuf> {
    vec![manifest().join("tests/fixtures/contracts")]
}

fn host_file(text: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kit-sample-{}", hgl_ai_kit::hub::new_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("host.toml");
    std::fs::write(&file, text).unwrap();
    file
}

const HOST: &str = "[sample]\ngreeting = \"hello\"\n\n[other]\nkey = 1\n";

async fn ask(player: &mut Player, running: &mut Running, what: &str, body: Value) -> Reply {
    let id = player.ask("sample", what, body).unwrap();
    running.wait(|s| s.answered.contains(&id)).await;
    Reply::of(&player.reply(&id).expect("a reply").body).expect("a reply body")
}

fn say(player: &mut Player, text: &str) -> String {
    let example = json!({
        "env": { "id": "", "kind": "evt.feed.say", "v": 1, "time": "2026-12-18T00:00:00Z", "sender": "feed" },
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
    let up = up.decode().unwrap();
    assert_eq!(
        up.body,
        json!({ "version": env!("CARGO_PKG_VERSION"), "boot": "test-boot" })
    );
    let Reply::Value(health) = ask(&mut player, &mut running, "health", json!({})).await else {
        panic!("health is a value")
    };
    assert_eq!(
        health["checks"][1],
        json!({ "name": "greeting", "ok": true })
    );

    // One instance at a time takes the unit's requests.
    running.stop();
    let empty = host_file("[other]\nkey = 1\n");
    let mut running = sample::start(player.connect("sample"), &empty, Sample::default())
        .await
        .unwrap();
    let Reply::Value(health) = ask(&mut player, &mut running, "health", json!({})).await else {
        panic!("health is a value")
    };
    assert_eq!(health["checks"][1]["ok"], false);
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
    let Reply::Value(health) = ask(&mut player, &mut running, "health", json!({})).await else {
        panic!("health is a value")
    };
    assert_eq!(health["checks"][0]["ok"], false);

    // Tried again on the clock, and still stuck.
    player.clock.advance(chrono::Duration::seconds(30));
    let skip = json!({ "way": "skip", "item": jam, "reason": "jammed", "thread": "hgl-ai#2383" });
    let Reply::Value(record) = ask(&mut player, &mut running, "override", skip.clone()).await
    else {
        panic!("skip is done")
    };
    assert_eq!(record["outcome"], "done");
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
    let records: Vec<_> = player
        .hub
        .stored()
        .into_iter()
        .filter(|s| s.subject == "evt.sample.override")
        .collect();
    assert_eq!(records.len(), 1);

    // Not mended yet: refused, and it stays aside.
    let unskip = json!({ "way": "unskip", "item": jam, "reason": "mended" });
    assert!(matches!(
        ask(&mut player, &mut running, "override", unskip.clone()).await,
        Reply::Refused(_)
    ));
    jammed.store(false, Ordering::SeqCst);
    let Reply::Value(record) = ask(&mut player, &mut running, "override", unskip.clone()).await
    else {
        panic!("unskip is done")
    };
    assert_eq!(record["outcome"], "done");
    assert_eq!(*said.lock().unwrap(), ["hello there", "hello jam"]);
    assert!(matches!(
        ask(&mut player, &mut running, "override", unskip).await,
        Reply::Refused(_)
    ));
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
            json!({ "way": "loosen", "item": "m9", "reason": "r" }),
        )
        .unwrap();
    running.wait(|s| s.answered.contains(&id)).await;
    let Reply::Refused(why) = Reply::of(&player.reply(&id).unwrap().body).unwrap() else {
        panic!("not a way of the sample")
    };
    assert!(why.contains("loosen"), "{why}");
    // Asked again under its id: the same answer, from the record, and nothing done again.
    let again = json!({
        "env": { "id": id, "kind": "req.sample.override", "v": 1, "time": "2026-12-18T00:00:00Z",
                 "sender": "operator", "until": "2026-12-18T01:00:00Z", "reply": "reply.operator.again" },
        "body": { "way": "loosen", "item": "m9", "reason": "r" },
    });
    player
        .hub
        .inject("req.sample.override", serde_json::to_vec(&again).unwrap());
    running
        .wait(|s| s.answered.iter().filter(|a| **a == id).count() == 2)
        .await;
    let reply = player.hub.take_reply("reply.operator.again").unwrap();
    assert_eq!(Reply::of(&reply.body), Some(Reply::Refused(why)));
    // A late one is refused before any write, and leaves no record.
    player.clock.advance(chrono::Duration::hours(2));
    let example = json!({
        "env": { "id": "", "kind": "req.sample.override", "v": 1, "time": "2026-12-18T00:00:00Z",
                 "sender": "operator", "until": "2026-12-18T00:00:01Z" },
        "body": { "way": "skip", "item": "m9", "reason": "r" },
    });
    let bytes = serde_json::to_vec(&{
        let mut e = example.clone();
        e["env"]["id"] = json!("late-1");
        e["env"]["reply"] = json!("reply.operator.late-1");
        e
    })
    .unwrap();
    player.hub.inject("req.sample.override", bytes);
    running
        .wait(|s| s.answered.iter().any(|a| a == "late-1"))
        .await;
    assert!(
        matches!(Reply::of(&player.reply("late-1").unwrap().body), Some(Reply::Refused(w)) if w.starts_with("late"))
    );
    let writes: Vec<_> = player.hub.writes().into_iter().map(|w| w.name).collect();
    assert_eq!(
        writes,
        [
            format!("doc.sample.override.{id}"),
            format!("doc.sample.override.{id}")
        ]
    );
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
