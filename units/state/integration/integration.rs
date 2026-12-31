#![cfg(feature = "integration")]
//! Real executable and JetStream. The other publishers play contract examples.
use futures::StreamExt;
use hgl_ai_kit::{
    Ctx, Draft, Handled, Hub, Unit, UtcClock,
    testing::{
        hub_process::OwnedDir,
        layout::{LaidOut, Layout},
    },
};
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    process::{Child, Command},
    sync::Arc,
};

#[path = "../tests/support/inputs.rs"]
mod inputs;
#[path = "../tests/support/staged.rs"]
mod staged;

fn layout() -> Layout {
    let staged = staged::Staged::new(|name| name.ends_with("hub.toml"));
    Layout::read(&staged.contracts()).unwrap()
}

/// `bin/hgl-ai-state` beside the pack's `tests/`, else Cargo's. A pack without
/// it fails, and never falls back to the build that made it.
fn binary() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        return dir.parent().unwrap().join("bin/hgl-ai-state");
    }
    env!("CARGO_BIN_EXE_hgl-ai-state").into()
}

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn a_backlog_round_writes_the_queue_and_survives_a_restart() {
    let layout = layout();
    let live = LaidOut::start(&layout, &["state", "forge", "rules"]).await;
    let dir = OwnedDir::new("state").unwrap();
    let credential = dir.path().join("key");
    fs::write(&credential, live.credential("state").render()).unwrap();
    let settings = dir.path().join("settings.toml");
    fs::write(
        &settings,
        format!(
            "[state.hub]\nurl = {:?}\ncredential = {:?}\n",
            live.url(),
            credential
        ),
    )
    .unwrap();
    let command = || {
        let mut c = Command::new(binary());
        // This fixture owns a private JetStream server and its own credentials.
        c.env_remove("HGL_AI_RELAY");
        c.env("HGL_AI_HOST_FILE", &settings);
        c
    };
    let state = live.connect("state", Arc::new(UtcClock)).await.unwrap();
    let forge = live.connect("forge", Arc::new(UtcClock)).await.unwrap();
    let key = "doc.state.task.hgl-ai.2385";
    let mut writes = state.doc_watch(key).await.unwrap();
    let publish = |name: &str| {
        let file = format!("forge/evt.forge.issue.v1.examples/ok/{name}.json");
        let v: Value = serde_json::from_str(&inputs::CONTRACTS[&file]).unwrap();
        Draft::new("evt.forge.issue", v["body"].clone())
            .about(serde_json::from_value(v["env"]["about"].clone()).unwrap())
            .id(v["env"]["id"].as_str().unwrap())
    };
    let ctx = Ctx {
        unit: "state".into(),
        hub: Arc::new(live.connect("state", Arc::new(UtcClock)).await.unwrap()),
    };
    let sent = forge.publish(publish("labelled")).await.unwrap();
    // Stop after the durable writes but before acknowledgement. The real
    // program takes the same delivery from JetStream at startup.
    let message = state.fetch(&sent.id).await.unwrap().unwrap();
    assert_eq!(
        hgl_ai_state::Projector::default()
            .handle(&ctx, &message)
            .await,
        Handled::Done
    );
    let first = writes.next().await.unwrap().unwrap();
    assert_eq!(first.value["folded"]["place"], sent.place.seq);
    assert_eq!(first.value["queue"]["priority"], false);
    let store = live.admin().get_key_value("doc_state").await.unwrap();
    store.delete("task.hgl-ai.2385").await.unwrap();
    assert!(state.doc_get(key).await.unwrap().is_none());
    // Observe just this index key from the hub account. One read restores
    // the tail and one verifies the redelivery before acknowledgement.
    let subject = format!(
        "$JS.API.DIRECT.GET.KV_doc_state.$KV.doc_state.event.{:020}",
        sent.place.seq
    );
    let mut reads = live.admin_client().subscribe(subject).await.unwrap();
    live.admin_client().flush().await.unwrap();
    let _daemon = Daemon(command().arg("serve").spawn().unwrap());
    // Startup restores the deleted row before the next
    // issue event. Its original position and since time must survive.
    let restored = writes.next().await.unwrap().unwrap();
    assert_eq!(restored.value, first.value);
    forge.publish(publish("unlabelled")).await.unwrap();
    let second = writes.next().await.unwrap().unwrap();
    assert!(second.value.get("queue").is_none());
    reads.drain().await.unwrap();
    assert_eq!(reads.count().await, 2);
    let run = |args: &[&str]| {
        let o = command().args(args).arg("--json").output().unwrap();
        assert!(o.status.success(), "{:?}", o);
        serde_json::from_slice::<Value>(&o.stdout).unwrap()
    };
    assert_eq!(run(&["state", "get", key])["value"], second.value);
    assert_eq!(run(&["status"])["tasks"], json!([second.value]));
    assert_eq!(run(&["status", "hgl-ai#2385"]).as_array().unwrap().len(), 2);

    // JetStream lists keys in lexical order. Exercise the actual executable
    // with equal creation times and a nonlexical queue_priority.
    let rules = live.connect("rules", Arc::new(UtcClock)).await.unwrap();
    rules
        .doc_create("doc.rules.rules", json!({"queue_priority":["zed","gamma"]}))
        .await
        .unwrap();
    for repo in ["beta", "alpha", "gamma", "zed"] {
        let key = format!("doc.state.task.{repo}.2385");
        let mut changes = state.doc_watch(&key).await.unwrap();
        let labelled = publish("labelled")
            .id(format!("label-{repo}"))
            .about(serde_json::from_value(json!({"repo":repo})).unwrap());
        let sent = forge.publish(labelled).await.unwrap();
        let row = changes.next().await.unwrap().unwrap();
        assert_eq!(row.value["folded"]["place"], sent.place.seq);
    }
    let status = run(&["status"]);
    let repos: Vec<_> = status["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["repo"].as_str().unwrap())
        .collect();
    assert_eq!(repos, ["zed", "gamma", "alpha", "beta", "hgl-ai"]);
}

#[path = "../tests/support/mod.rs"]
mod support;

#[tokio::test]
async fn two_large_skips_fit_live_jetstream_and_replay() {
    let layout = layout();
    let live = LaidOut::start(&layout, &["state"]).await;
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(live.connect("state", Arc::new(UtcClock)).await.unwrap()),
    };
    support::large_skips(&c).await;
}

#[tokio::test]
async fn oversized_rebuild_keeps_the_live_document_unchanged() {
    let layout = layout();
    let live = LaidOut::start(&layout, &["state"]).await;
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(live.connect("state", Arc::new(UtcClock)).await.unwrap()),
    };
    support::oversized_rebuild(&c).await;
}

#[tokio::test]
async fn live_rebuild_redelivery_returns_the_original_revision() {
    use hgl_ai_kit::{Message, Place, WayOutcome};
    let layout = layout();
    let live = LaidOut::start(&layout, &["state"]).await;
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(live.connect("state", Arc::new(UtcClock)).await.unwrap()),
    };
    let mut merge = Message::decode(
        include_bytes!("../../../contracts/common/override-record.v1.examples/ok/merge-done.json"),
        Place::new("EVT", 1),
    )
    .unwrap();
    merge.body["reason"] = json!("x".repeat(600_000));
    let p = hgl_ai_state::Projector::default();
    assert_eq!(p.handle(&c, &merge).await, Handled::Done);
    let key = "doc.state.unit.lander";
    let original = c.hub.doc_get(key).await.unwrap().unwrap();
    let damage = json!({"damaged":true});
    c.hub
        .doc_update(key, damage.clone(), original.revision)
        .await
        .unwrap();
    let mut req = Message::decode(
        include_bytes!("../../../contracts/state/override.state.v1.examples/ok/rebuild.json"),
        Place::new("REQ", 1),
    )
    .unwrap();
    req.body["item"]["id"] = json!(key);
    let ov = serde_json::from_value(req.body.clone()).unwrap();
    let other = hgl_ai_state::Projector::default();
    let (first, concurrent) = tokio::join!(p.way(&c, &req, &ov), other.way(&c, &req, &ov));
    assert!(first == concurrent, "concurrent rebuilds disagreed");
    let WayOutcome::Done(first) = first else {
        panic!("repair refused")
    };
    assert!(first.before == Some(damage) && first.after == Some(original.value));
    let retry = hgl_ai_state::Projector::default().way(&c, &req, &ov).await;
    assert_eq!(
        c.hub.doc_get(key).await.unwrap().unwrap().revision.0,
        first.revision.unwrap()
    );
    assert!(retry == WayOutcome::Done(first));
}
