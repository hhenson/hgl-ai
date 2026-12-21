#![cfg(feature = "integration")]
//! Real `hgl-ai-usage` executable and live JetStream hub. Other units play contract examples.

use std::fs;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::Arc;

use futures::StreamExt;
use hgl_ai_kit::testing::{
    hub_process::OwnedDir,
    layout::{LaidOut, Layout},
};
use hgl_ai_kit::{Clock, Draft, Hub, UtcClock};
use serde_json::{Value, json};

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn example(path: &str) -> Value {
    let file = Path::new("../../contracts").join(path);
    serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
}

#[tokio::test]
async fn live_account_reading_rewrite_restart_and_cli() {
    let layout = Layout::read(Path::new("../../contracts")).unwrap();
    let live = LaidOut::start(&layout, &["usage", "bridge.host-a", "operator"]).await;
    let dir = OwnedDir::new("usage").unwrap();
    let credential = dir.path().join("key");
    fs::write(&credential, live.credential("usage").render()).unwrap();
    let settings = dir.path().join("settings.toml");
    fs::write(
        &settings,
        format!(
            "[usage.hub]\nurl = {:?}\ncredential = {:?}\n",
            live.url(),
            credential
        ),
    )
    .unwrap();
    let command = || {
        let mut c = Command::new(env!("CARGO_BIN_EXE_hgl-ai-usage"));
        c.env("HGL_AI_HOST_FILE", &settings);
        c
    };

    let usage_hub = live.connect("usage", Arc::new(UtcClock)).await.unwrap();
    let bridge = live
        .connect("bridge.host-a", Arc::new(UtcClock))
        .await
        .unwrap();
    let op = live.connect("operator", Arc::new(UtcClock)).await.unwrap();

    let key = "doc.usage.account.claude.5e1f0c2a9b77";
    let mut writes = usage_hub.doc_watch(key).await.unwrap();
    let daemon = Daemon(command().arg("serve").spawn().unwrap());

    // Publish signed-out example (must produce no doc) followed by spent reading.
    let signed_out = example("bridge/evt.bridge.account.v1.examples/ok/not-signed-in.json");
    bridge
        .publish(
            Draft::new("evt.bridge.account", signed_out["body"].clone())
                .id(signed_out["env"]["id"].as_str().unwrap()),
        )
        .await
        .unwrap();
    let spent = example("bridge/evt.bridge.account.v1.examples/ok/spent.json");
    let spent_receipt = bridge
        .publish(
            Draft::new("evt.bridge.account", spent["body"].clone())
                .id(spent["env"]["id"].as_str().unwrap()),
        )
        .await
        .unwrap();

    let first = writes.next().await.unwrap().unwrap();
    assert_eq!(first.value["account"], "5e1f0c2a9b77");
    assert_eq!(first.value["login"], "claude-a");
    assert_eq!(first.value["user"], "hgl");
    assert_eq!(first.value["place"], spent_receipt.place.seq);
    assert_eq!(first.value["buckets"][0]["used_pct"], 100.0);
    assert!(usage_hub.doc_keys("doc.usage.account.").await.unwrap() == [key]);

    // Rewrite 5h to 0% via req.usage.override.
    let rewrite = Draft::new(
        "req.usage.override",
        json!({
            "way": "rewrite",
            "item": { "runtime": "claude", "id": "5e1f0c2a9b77" },
            "reason": "stale vendor reading",
            "value": {
                "buckets": [{
                    "scope": "all",
                    "window": "5h",
                    "used_pct": 0,
                    "resets_at": "20261218T190000Z"
                }]
            }
        }),
    )
    .id("ov-live-1");
    let until = UtcClock.now() + chrono::Duration::seconds(30);
    let answer = op.request(rewrite, until).await.unwrap();
    match answer {
        hgl_ai_kit::Answer::Reply(msg) => {
            assert_eq!(msg.body["state"], "done", "{}", msg.body);
        }
        other => panic!("expected reply, got {other:?}"),
    }

    // One write from Unit::way and one from evt.usage.override advancing place.
    let after_way = writes.next().await.unwrap().unwrap();
    assert_eq!(after_way.value["buckets"][0]["used_pct"], 0.0);
    assert!(after_way.value.get("exhaustion").is_none());
    let after_evt = if after_way.value["place"].as_u64().unwrap() > spent_receipt.place.seq {
        after_way
    } else {
        let next = writes.next().await.unwrap().unwrap();
        assert!(next.value["place"].as_u64().unwrap() > spent_receipt.place.seq);
        next
    };
    assert_eq!(
        after_evt.value["operator"]["windows"][0]["place"],
        after_evt.value["place"]
    );

    // Restart the daemon and verify a newer reading inside the hold preserves used_pct=0.
    drop(daemon);
    let _restarted = Daemon(command().arg("serve").spawn().unwrap());
    let mut in_hold = spent["body"].clone();
    in_hold["observed_at"] = json!("20261218T170000Z");
    in_hold["collected_at"] = json!("20261218T170004Z");
    let in_hold_receipt = bridge
        .publish(Draft::new("evt.bridge.account", in_hold).id("evt-in-hold-1"))
        .await
        .unwrap();
    let held = writes.next().await.unwrap().unwrap();
    assert_eq!(held.value["place"], in_hold_receipt.place.seq);
    assert_eq!(held.value["buckets"][0]["used_pct"], 0.0);
    assert!(held.value.get("exhaustion").is_none());

    // CLI label, show --all --json, and forget.
    let run = |args: &[&str]| {
        let out = command().args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(
        run(&["label", "5e1f0c2a9b77", "primary-claude"]),
        "5e1f0c2a9b77 labelled primary-claude\n"
    );
    let shown: Value = serde_json::from_str(&run(&["--json", "show", "--all"])).unwrap();
    assert_eq!(shown["records"][0]["label"], "primary-claude");
    assert_eq!(
        run(&["forget", "5e1f0c2a9b77"]),
        "5e1f0c2a9b77 forgotten: claude.5e1f0c2a9b77\n"
    );
    let again = command().args(["forget", "5e1f0c2a9b77"]).output().unwrap();
    assert_eq!(again.status.code(), Some(1));
}
