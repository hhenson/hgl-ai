#![cfg(feature = "integration")]
//! Real `hgl-ai-release` executable and live JetStream hub.

use std::{
    fs,
    path::PathBuf,
    process::{Child, Command},
    sync::Arc,
};

use chrono::Duration;
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, UtcClock,
    testing::{
        hub_process::OwnedDir,
        layout::{LaidOut, Layout},
    },
};
use serde_json::{Value, json};

#[path = "support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn layout() -> Layout {
    let hubs = CONTRACTS
        .iter()
        .filter(|(name, _)| name.ends_with("/hub.toml"));
    let hubs: Vec<_> = hubs
        .map(|(name, text)| (name.clone(), text.clone()))
        .collect();
    Layout::from_files(&hubs).unwrap()
}

/// The unit's program: in the pack's `bin/` where this test runs from its `tests/`.
fn program() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        dir.with_file_name("bin").join("hgl-ai-release")
    } else {
        env!("CARGO_BIN_EXE_hgl-ai-release").into()
    }
}

/// The service answers with its own credential, and `status` reads with the caller's.
#[tokio::test]
async fn live_service_and_commands() {
    let live = LaidOut::start(&layout(), &["release", "operator"]).await;
    let dir = OwnedDir::new("release").unwrap();
    let keep = |name: &str| {
        let path = dir.path().join(name);
        fs::write(&path, live.credential(name).render()).unwrap();
        path
    };
    let (service, operator) = (keep("release"), keep("operator"));
    let host_file = |name: &str, text: String| {
        let path = dir.path().join(name);
        fs::write(&path, text).unwrap();
        path
    };
    let url = live.url();
    let served = host_file(
        "served.toml",
        format!("[release.hub]\nurl = {url:?}\ncredential = {service:?}\n"),
    );
    // The caller's file has no table of the unit.
    let called = host_file(
        "called.toml",
        format!("[hub]\nurl = {url:?}\ncredential = {operator:?}\n"),
    );
    let run = |args: &[&str], host_file: &PathBuf| {
        let mut command = Command::new(program());
        command.env("HGL_AI_HOST_FILE", host_file).args(args);
        command.output().unwrap()
    };

    // The plan needs no settings, so no hub.
    let missing = dir.path().join("missing.toml");
    let plan = run(&["--json", "release", "plan", "hgl_std"], &missing);
    assert!(plan.status.success(), "{plan:?}");
    let plan: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(plan["cut"], "main");
    assert_eq!(run(&["release"], &missing).status.code(), Some(2));
    assert_eq!(run(&["release", "status"], &missing).status.code(), Some(1));

    let _daemon = Daemon(
        Command::new(program())
            .env("HGL_AI_HOST_FILE", &served)
            .arg("serve")
            .spawn()
            .unwrap(),
    );
    // The hub keeps the request until the service has started and answers it.
    let hub = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
    let until = hub.clock().now() + Duration::minutes(2);
    let asked = Draft::new("req.release.health", json!({}));
    let Answer::Reply(reply) = hub.request(asked, until).await.unwrap() else {
        panic!("no answer")
    };
    let health = Reply::of(&reply.body).unwrap().1.value.unwrap();
    let checks = health["checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "list" && c["level"] == "ok"),
        "{health}"
    );

    let path = "release/doc.release.run.v1.examples/ok/stopped.json";
    let stopped: Value = serde_json::from_str(&CONTRACTS[path]).unwrap();
    let unit = live.connect("release", Arc::new(UtcClock)).await.unwrap();
    unit.doc_create("doc.release.run.hgraph", stopped)
        .await
        .unwrap();
    let status = run(&["release", "status"], &called);
    assert!(status.status.success(), "{status:?}");
    let text = String::from_utf8(status.stdout).unwrap();
    assert!(text.contains("    hgl-ai release again hgraph\n"), "{text}");
}
