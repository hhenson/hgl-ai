#![cfg(feature = "integration")]
//! Real `hgl-ai-scheduler` executable and live JetStream hub. Other units play
//! contract examples.

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Arc;

use futures::StreamExt;
use hgl_ai_kit::testing::contract;
use hgl_ai_kit::testing::hub_process::OwnedDir;
use hgl_ai_kit::testing::layout::{LaidOut, Layout};
use hgl_ai_kit::testing::relay::PlayedRelay;
use hgl_ai_kit::{Hub, UtcClock};
use hgl_ai_scheduler::{HB_DOC, RULES_DOC, TICK_KIND, TRIGGER_KIND, schema};
use serde_json::{Value, json};

#[path = "../tests/support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

struct Daemon(Child);
impl Daemon {
    fn stop(mut self) {
        let pid = self.0.id();
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
        let _ = self.0.wait();
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The release executable lives beside the packed tests.
fn program() -> PathBuf {
    contract::pack().map_or_else(
        || env!("CARGO_BIN_EXE_hgl-ai-scheduler").into(),
        |pack| pack.join("bin").join("hgl-ai-scheduler"),
    )
}

#[tokio::test]
async fn live_scheduler_ticks_cli_relay_and_restart() {
    let layout = Layout::built().unwrap();
    let live = LaidOut::start(
        &layout,
        &["scheduler", "rules", "operator", "watcher", "bridge.host-a"],
    )
    .await;
    let dir = OwnedDir::new("scheduler-live").unwrap();
    let sched_cred = dir.path().join("scheduler.nk");
    fs::write(&sched_cred, live.credential("scheduler").render()).unwrap();
    let op_cred = dir.path().join("operator.nk");
    fs::write(&op_cred, live.credential("operator").render()).unwrap();
    let settings = dir.path().join("host.toml");
    fs::write(
        &settings,
        format!(
            "[scheduler.hub]\nurl = {url:?}\ncredential = {sched_cred:?}\n\
             [hub]\nurl = {url:?}\ncredential = {op_cred:?}\n",
            url = live.url(),
        ),
    )
    .unwrap();

    let rules = live.connect("rules", Arc::new(UtcClock)).await.unwrap();
    let watcher = live.connect("watcher", Arc::new(UtcClock)).await.unwrap();
    let bridge = Arc::new(
        live.connect("bridge.host-a", Arc::new(UtcClock))
            .await
            .unwrap(),
    );

    // Play the fleet rules document, shortening watch's period for this live run.
    let mut rules_doc: Value =
        serde_json::from_str(&CONTRACTS["rules/doc.rules.v2.examples/ok/fleet.json"]).unwrap();
    rules_doc["schedules"]["watch"]["spec"]["schedule"]["every"]["period"] = json!(10);
    rules.doc_create(RULES_DOC, rules_doc).await.unwrap();

    let mut hb_watch = watcher.doc_watch(HB_DOC).await.unwrap();
    let mut ticks = watcher
        .consume("watcher", &[TICK_KIND.to_string()])
        .await
        .unwrap();

    // No daemon yet. Authenticate both keys and publish under the scheduler lease.
    let offline = Command::new(program())
        .env("HGL_AI_HOST_FILE", &settings)
        .args([
            "schedule",
            "tick",
            "watch",
            "--reason",
            "before start",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(offline.status.success(), "{offline:?}");
    let result: Value = serde_json::from_slice(&offline.stdout).unwrap();
    assert_eq!(result["published"], true);
    let delivery = ticks.next().await.unwrap().unwrap();
    let msg = delivery.message.as_ref().unwrap();
    assert_eq!(msg.env.sender, "scheduler");
    assert_eq!(msg.env.id, result["id"]);
    assert_eq!(msg.body["manual"], true);
    assert_eq!(msg.body["manual_id"], result["manual_id"]);
    assert_eq!(msg.body["due"], result["due"]);
    assert_eq!(msg.body["by"], "operator");
    assert_eq!(msg.body["reason"], "before start");
    delivery.ack().await.unwrap();

    // Start the real scheduler daemon.
    let daemon = Daemon(
        Command::new(program())
            .env("HGL_AI_HOST_FILE", &settings)
            .arg("serve")
            .spawn()
            .unwrap(),
    );

    // Wait for heartbeat from the live daemon and validate against contract schema.
    let hb = hb_watch.next().await.unwrap().unwrap();
    assert!(
        schema::accepts("doc.scheduler.heartbeat.v1", &hb.value),
        "bad heartbeat: {}",
        hb.value
    );
    assert_eq!(hb.value["schedules"], 2);
    let lease_gen_1 = hb.value["lease"].as_u64().unwrap();

    // Bare group word fails with usage (exit 2) without reading settings.
    let missing_file = dir.path().join("missing.toml");
    let bare = Command::new(program())
        .env("HGL_AI_HOST_FILE", &missing_file)
        .arg("schedule")
        .output()
        .unwrap();
    assert_eq!(bare.status.code(), Some(2), "{bare:?}");

    // `schedule list --json` as operator lists both reconciled schedules.
    let settings_list = settings.clone();
    let list_out = tokio::task::spawn_blocking(move || {
        Command::new(program())
            .env("HGL_AI_HOST_FILE", &settings_list)
            .args(["schedule", "list", "--json"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(list_out.status.success(), "{list_out:?}");
    let rows: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    let arr = rows.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["name"], "nightly");
    assert_eq!(arr[1]["name"], "watch");
    assert_eq!(arr[1]["pending"], false);

    // `schedule trigger nightly --json` as operator emits a manual tick.
    let settings_trig = settings.clone();
    let trig_out = tokio::task::spawn_blocking(move || {
        Command::new(program())
            .env("HGL_AI_HOST_FILE", &settings_trig)
            .args(["schedule", "trigger", "nightly", "--json"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(trig_out.status.success(), "{trig_out:?}");
    let trig_json: Value = serde_json::from_slice(&trig_out.stdout).unwrap();
    assert_eq!(trig_json["schedule"], "nightly");
    assert_eq!(trig_json["state"], "accepted");

    // Wait for both the manual tick for `nightly` and a scheduled tick for `watch`.
    let mut saw_manual = false;
    let mut saw_scheduled = false;
    while !(saw_manual && saw_scheduled) {
        let d = ticks.next().await.unwrap().unwrap();
        let msg = d.message.clone().unwrap();
        d.ack().await.unwrap();
        assert!(
            schema::accepts("evt.scheduler.tick.v1", &msg.body),
            "bad tick: {}",
            msg.body
        );
        if msg.body["schedule"] == "nightly" && msg.body["manual"] == true {
            saw_manual = true;
        }
        if msg.body["schedule"] == "watch" && msg.body.get("manual").is_none() {
            saw_scheduled = true;
        }
    }

    // Triggering an unknown schedule fails with exit 1.
    let settings_bad = settings.clone();
    let bad_out = tokio::task::spawn_blocking(move || {
        Command::new(program())
            .env("HGL_AI_HOST_FILE", &settings_bad)
            .args(["schedule", "trigger", "nonexistent"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(bad_out.status.code(), Some(1), "{bad_out:?}");

    // Controller seat triggers through the turn relay with no host file.
    let relay = PlayedRelay::serve(bridge, "controller", "controller", &[(TRIGGER_KIND, 1)])
        .await
        .unwrap();
    let relay_env = relay.env();
    let missing_for_relay = missing_file.clone();
    let relay_out = tokio::task::spawn_blocking(move || {
        Command::new(program())
            .env_clear()
            .env("HGL_AI_HOST_FILE", &missing_for_relay)
            .envs(relay_env)
            .args(["schedule", "trigger", "nightly", "--json"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(relay_out.status.success(), "{relay_out:?}");
    let relay_json: Value = serde_json::from_slice(&relay_out.stdout).unwrap();
    assert_eq!(relay_json["state"], "accepted");
    let exchanges = relay.exchanges();
    assert_eq!(relay_json["trigger_id"], exchanges[0]["reply"]["ok"]["id"]);

    // Stop the first daemon cleanly via SIGTERM, then start a second daemon and confirm
    // it acquires a new lease generation and continues seamlessly.
    daemon.stop();

    let _daemon2 = Daemon(
        Command::new(program())
            .env("HGL_AI_HOST_FILE", &settings)
            .arg("serve")
            .spawn()
            .unwrap(),
    );

    let hb2 = loop {
        let next = hb_watch.next().await.unwrap().unwrap();
        if next.value["lease"].as_u64().unwrap() > lease_gen_1 {
            break next;
        }
    };
    assert!(schema::accepts("doc.scheduler.heartbeat.v1", &hb2.value));
    assert_eq!(hb2.value["schedules"], 2);
    // Remove a schedule through the rules document and wait for reconciliation.
    let mut rules_doc = rules.doc_get(RULES_DOC).await.unwrap().unwrap();
    rules_doc.value["schedules"]
        .as_object_mut()
        .unwrap()
        .remove("nightly");
    rules
        .doc_update(RULES_DOC, rules_doc.value, rules_doc.revision)
        .await
        .unwrap();
    loop {
        let heartbeat = hb_watch.next().await.unwrap().unwrap();
        if heartbeat.value["schedules"] == 1 {
            break;
        }
    }
    let listed = tokio::task::spawn_blocking(move || {
        Command::new(program())
            .env("HGL_AI_HOST_FILE", &settings)
            .args(["schedule", "list", "--json"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(listed.status.success(), "{listed:?}");
    let rows: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["name"], "watch");
}
