#![cfg(feature = "integration")]
//! Real service and command processes, a live v3 JetStream layout, and
//! the scheduler and bridge played from the contracts.
use futures::StreamExt;
use hgl_ai_kit::{
    Draft, Hub, UtcClock,
    testing::{
        hub_process::OwnedDir,
        layout::{LaidOut, Layout},
    },
};
use serde_json::{Value, json};
use std::{
    fs,
    process::{Child, Command},
    sync::Arc,
};

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn example(name: &str) -> Value {
    serde_json::from_slice(&fs::read(format!("../../contracts/{name}.json")).unwrap()).unwrap()
}
#[tokio::test]
async fn hold_commands() {
    let layout = Layout::read("../../contracts".as_ref()).unwrap();
    let live = LaidOut::start(
        &layout,
        &["rules", "operator", "scheduler", "bridge.host-a"],
    )
    .await;
    let dir = OwnedDir::new("rules").unwrap();
    for who in ["rules", "operator"] {
        let key = dir.path().join(format!("{who}.key"));
        fs::write(&key, live.credential(who).render()).unwrap();
        fs::write(
            dir.path().join(who),
            format!(
                "[rules.hub]\nurl = {:?}\ncredential = {:?}\n",
                live.url(),
                key
            ),
        )
        .unwrap();
    }
    let binary = |who: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_hgl-ai-rules"));
        cmd.env("HGL_AI_HOST_FILE", dir.path().join(who));
        cmd
    };
    let op = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
    let mut up = op
        .consume("rules-live", &["evt.rules.up".into()])
        .await
        .unwrap();
    let _daemon = Daemon(binary("rules").arg("serve").spawn().unwrap());
    let started = up.next().await.unwrap().unwrap();
    started.ack().await.unwrap();
    let run = |args: &[&str]| -> Value {
        let out = binary("operator")
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {} {}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let initial = run(&["rules", "show"]);
    let row = run(&[
        "hold",
        "set",
        "--seat",
        "worker",
        "--reason",
        "maintenance",
        "--until",
        "20261218T170001Z",
    ]);
    assert_eq!(row["id"], 1);
    assert_eq!(run(&["hold", "list"])["holds"], json!([row]));
    let rev = run(&["rules", "show"])["revision"].to_string();
    let mut changes = op.doc_watch(hgl_ai_rules::RULES).await.unwrap();
    assert_eq!(
        changes.next().await.unwrap().unwrap().value["dispatch_hold"]["holds"][0]["id"],
        1
    );
    let scheduler = live.connect("scheduler", Arc::new(UtcClock)).await.unwrap();
    let tick = example("scheduler/evt.scheduler.tick.v1.examples/ok/slot");
    scheduler
        .publish(Draft::new("evt.scheduler.tick", tick["body"].clone()))
        .await
        .unwrap();
    assert_eq!(
        changes.next().await.unwrap().unwrap().value["dispatch_hold"]["holds"],
        json!([])
    );
    run(&["rules", "revert", &rev, "--reason", "again"]);
    assert_eq!(run(&["hold", "list"])["holds"][0]["id"], 2);
    run(&["hold", "clear", "2"]);
    assert_eq!(run(&["hold", "list"])["holds"], json!([]));

    let mut login = op
        .doc_watch("doc.rules.login.host-a.claude-a")
        .await
        .unwrap();
    let bridge = live
        .connect("bridge.host-a", Arc::new(UtcClock))
        .await
        .unwrap();
    let report = example("bridge/evt.bridge.account.v1.examples/ok/spent");
    bridge
        .publish(Draft::new("evt.bridge.account", report["body"].clone()))
        .await
        .unwrap();
    assert_eq!(
        login.next().await.unwrap().unwrap().value["signed_in"],
        true
    );
    let account =
        example("rules/doc.rules.v2.examples/ok/v3-accounts-mix-and-holds")["accounts"]["claude-a"]
            .to_string();
    run(&[
        "rules",
        "set",
        "accounts.claude-a",
        &account,
        "--reason",
        "signed in",
    ]);
    run(&[
        "rules",
        "set",
        "fleet.open_prs.demo",
        "4",
        "--reason",
        "four",
        "--thread",
        "q-1234abcd",
    ]);
    let stale = binary("operator")
        .args([
            "rules",
            "set",
            "fleet.open_prs.demo",
            "5",
            "--reason",
            "five",
            "--if-revision",
            &rev,
        ])
        .output()
        .unwrap();
    assert_eq!(stale.status.code(), Some(3));
    assert_eq!(
        run(&["rules", "show"])["document"]["fleet"]["open_prs"]["demo"],
        4
    );
    // The first revision has fallen out of the live bucket's history.
    assert_eq!(
        run(&[
            "rules",
            "show",
            "--revision",
            &initial["revision"].to_string()
        ]),
        initial
    );
    let log = run(&["rules", "log"]);
    assert_eq!(log.as_array().unwrap().len(), 7);
    assert_eq!(log[2]["reason"], "until 20261218T170001Z");
    assert_eq!(log[3]["renumbered"], json!([{"was":1,"id":2}]));
    assert_eq!(log[6]["thread"], "q-1234abcd");
    let scoped = run(&[
        "hold",
        "set",
        "--covers",
        r#"{"kind":"role","role":"impl"}"#,
        "--reason",
        "pause",
    ]);
    assert_eq!(scoped["covers"]["role"], "impl");
    run(&["hold", "clear", "--all"]);
    assert_eq!(run(&["hold", "list"])["holds"], json!([]));
}
