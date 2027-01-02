#![cfg(feature = "integration")]
//! Real `hgl-ai-watcher` executable against a live JetStream hub, with every other unit
//! played from contract examples.

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use hgl_ai_kit::clock::utc_stamp;
use hgl_ai_kit::hub::nats::MAX_DOC_BYTES;
use hgl_ai_kit::testing::{
    hub_process::{HubOptions, OwnedDir, TestHub},
    layout::{LaidOut, Layout},
};
use hgl_ai_kit::{Draft, Hub, UtcClock};
use hgl_ai_watcher::{ledger, schema};
use serde_json::{Value, json};

#[path = "../tests/support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn example(path: &str) -> Value {
    serde_json::from_str(&CONTRACTS[path]).unwrap()
}

fn program() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        dir.with_file_name("bin").join("hgl-ai-watcher")
    } else {
        env!("CARGO_BIN_EXE_hgl-ai-watcher").into()
    }
}

#[tokio::test]
async fn live_tick_stalls_dedup_restart_raised_limits_and_cli() {
    let layout = Layout::built().unwrap();
    let live = LaidOut::start(
        &layout,
        &["watcher", "scheduler", "rules", "state", "operator"],
    )
    .await;
    let dir = OwnedDir::new("watcher").unwrap();
    let cred = dir.path().join("watcher.creds");
    fs::write(&cred, live.credential("watcher").render()).unwrap();
    let op_cred = dir.path().join("operator.creds");
    fs::write(&op_cred, live.credential("operator").render()).unwrap();
    let settings = dir.path().join("settings.toml");
    fs::write(
        &settings,
        format!(
            "[watcher.hub]\nurl = {url:?}\ncredential = {cred:?}\n\
             [hub]\nurl = {url:?}\ncredential = {op_cred:?}\n",
            url = live.url(),
        ),
    )
    .unwrap();
    let command = || {
        let mut c = Command::new(program());
        c.env("HGL_AI_HOST_FILE", &settings);
        c
    };

    // Offline CLI checks: bare group word exits 2, override lists ways without hub.
    let offline = |args: &[&str]| {
        Command::new(program())
            .env("HGL_AI_HOST_FILE", dir.path().join("missing.toml"))
            .args(args)
            .output()
            .unwrap()
    };
    let bare = offline(&["watcher"]);
    assert_eq!(bare.status.code(), Some(2), "{bare:?}");
    let ways = offline(&["override"]);
    assert!(ways.status.success(), "{ways:?}");
    assert_eq!(String::from_utf8(ways.stdout).unwrap(), "skip\nunskip\n");

    // A failed health exits 1 under both spellings, also where nobody reads its output.
    for args in [&["health"][..], &["watcher", "health"]] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let health = Command::new(program())
            .env("HGL_AI_HOST_FILE", dir.path().join("missing.toml"))
            .args(args)
            .stdout(writer)
            .status()
            .unwrap();
        assert_eq!(health.code(), Some(1), "{args:?}");
    }

    let clock = || Arc::new(UtcClock);
    let rules_hub = live.connect("rules", clock()).await.unwrap();
    let state_hub = live.connect("state", clock()).await.unwrap();
    let sched_hub = live.connect("scheduler", clock()).await.unwrap();
    let watcher_hub = live.connect("watcher", clock()).await.unwrap();

    // Populate an example picture with multiple things past their limits.
    let mut rules = example("rules/doc.rules.v2.examples/ok/fleet.json");
    rules["stall_limits"]["not_run_wait"] = json!("1m");
    rules["stall_limits"]["forge_aside"] = json!("1m");
    rules["stall_limits"]["restart_hold"] = json!("1m");
    rules["stall_limits"]["reboot_pending"] = json!("1m");
    rules["stall_limits"]["bound_after_task"] = json!("1m");
    rules["stall_limits"]["scheduler_stale"] = json!("1m");
    rules["stall_limits"]["ready_stalled"] = json!("1m");
    rules["stall_limits"]["stuck_bridge"] = json!("1m");
    let rules_rev = rules_hub
        .doc_create("doc.rules.rules", rules.clone())
        .await
        .unwrap();

    let hb = example("scheduler/doc.scheduler.heartbeat.v1.examples/ok/live.json");
    sched_hub
        .doc_create("doc.scheduler.heartbeat", hb)
        .await
        .unwrap();
    let host = example("state/doc.state.host.v1.examples/ok/draining.json");
    state_hub
        .doc_create("doc.state.host.build-1", host)
        .await
        .unwrap();
    let pr_gate = example("state/doc.state.pr.v1.examples/ok/gate-not-run.json");
    state_hub
        .doc_create("doc.state.pr.demo.2420", pr_gate)
        .await
        .unwrap();
    let pr_review = example("state/doc.state.pr.v1.examples/ok/with-task.json");
    state_hub
        .doc_create("doc.state.pr.demo.2410", pr_review)
        .await
        .unwrap();
    let seat_build = example("state/doc.state.seat.v2.examples/ok/waits-build-not-run.json");
    state_hub
        .doc_create("doc.state.seat.impl-1", seat_build)
        .await
        .unwrap();
    let seat_cleared = example("state/doc.state.seat.v2.examples/ok/v3-worker-cleared.json");
    state_hub
        .doc_create("doc.state.seat.worker.impl.demo.2448", seat_cleared)
        .await
        .unwrap();
    let forge_aside = example("state/doc.state.unit.v1.examples/ok/one-aside.json");
    state_hub
        .doc_create("doc.state.unit.forge", forge_aside)
        .await
        .unwrap();

    // `watcher check --json` prints what a tick would publish and publishes nothing.
    let check_out = command().args(["--json", "check"]).output().unwrap();
    assert_eq!(check_out.status.code(), Some(1), "{check_out:?}");
    let checked: Vec<Value> = serde_json::from_slice(&check_out.stdout).unwrap();
    let checked_kinds: BTreeSet<String> = checked
        .iter()
        .map(|s| s["kind"].as_str().unwrap().to_owned())
        .collect();
    for expected in [
        "scheduler_stale",
        "stuck_bridge",
        "restart_hold",
        "reboot_pending",
        "ready_stalled",
        "not_run_wait",
        "forge_aside",
    ] {
        assert!(
            checked_kinds.contains(expected),
            "missing {expected} in {checked_kinds:?}"
        );
    }
    assert!(
        watcher_hub
            .doc_get("doc.watcher.ledger")
            .await
            .unwrap()
            .is_none(),
        "watcher check must not write the ledger"
    );

    // Both spellings of health read the hub, pass and print the same.
    let [bare, grouped] = [&["health"][..], &["watcher", "health"]].map(|args| {
        let health = command().args(args).output().unwrap();
        assert!(health.status.success(), "{health:?}");
        String::from_utf8(health.stdout).unwrap()
    });
    assert!(bare.contains("ledger"), "{bare}");
    assert_eq!(bare, grouped);

    let mut stalls_stream = state_hub
        .consume("watch-test", &["evt.watcher.stall".to_owned()])
        .await
        .unwrap();
    let daemon = Daemon(command().arg("serve").spawn().unwrap());
    let limit = Duration::from_secs(30);

    // Send a watcher tick; expect every stalled condition once, valid under the schema.
    let now_stamp = utc_stamp(chrono::Utc::now());
    let tick = json!({
        "schedule": "watch",
        "seq": 1,
        "due": now_stamp,
        "not_after": utc_stamp(chrono::Utc::now() + chrono::TimeDelta::minutes(5)),
    });
    sched_hub
        .publish(Draft::new("evt.scheduler.tick", tick).id("tick-watch-live-1"))
        .await
        .unwrap();

    let identity = |body: &Value| {
        [
            "kind", "target", "on", "repo", "pr", "seat", "parts", "host", "task",
        ]
        .map(|field| body[field].to_string())
    };
    let mut expected_incidents: Vec<_> = checked.iter().map(identity).collect();
    let mut seen_incidents = Vec::new();
    for _ in 0..checked.len() {
        // test-sleeps: exception: generous hang guard around live stall event wait
        let delivery = tokio::time::timeout(limit, stalls_stream.next())
            .await
            .expect("timed out waiting for evt.watcher.stall")
            .unwrap()
            .unwrap();
        delivery.ack().await.unwrap();
        let msg = delivery.message.unwrap();
        assert_eq!(msg.env.kind, "evt.watcher.stall");
        assert_eq!(msg.env.v, 10);
        assert!(
            schema::accepts("evt.watcher.stall.v10", &msg.body),
            "invalid stall body: {}",
            msg.body
        );
        seen_incidents.push(identity(&msg.body));
    }
    seen_incidents.sort_unstable();
    expected_incidents.sort_unstable();
    assert_eq!(seen_incidents, expected_incidents);

    // Wait until the ledger records every stall notified before restarting the daemon.
    let mut ledger_watch = watcher_hub.doc_watch("doc.watcher.ledger").await.unwrap();
    loop {
        // test-sleeps: exception: generous hang guard around live ledger notified watch
        let doc = tokio::time::timeout(limit, ledger_watch.next())
            .await
            .expect("timed out waiting for ledger notified")
            .unwrap()
            .unwrap();
        let all_notified = doc.value["active"]
            .as_object()
            .is_some_and(|m| !m.is_empty() && m.values().all(|f| f["notified"] == true));
        if all_notified {
            break;
        }
    }
    drop(daemon);
    let restarted = Daemon(command().arg("serve").spawn().unwrap());

    // Raise every limit far above the picture's ages, then tick again: ledger clears.
    let mut raised = rules.clone();
    for key in [
        "stale_bridge",
        "stuck_bridge",
        "ready_stalled",
        "operator_silent",
        "not_run_wait",
        "forge_aside",
        "restart_hold",
        "reboot_pending",
        "bound_after_task",
        "scheduler_stale",
        "controller_inbox_overdue",
    ] {
        raised["stall_limits"][key] = json!("99999d");
    }
    raised["fleet"]["bridge_hosts"] = json!({});
    raised["fleet"]["priority_idle_minutes"] = json!(999_999);
    rules_hub
        .doc_update("doc.rules.rules", raised, rules_rev)
        .await
        .unwrap();

    // `watcher check` is now healthy (exit 0, []).
    let healthy_out = command().args(["--json", "check"]).output().unwrap();
    assert!(healthy_out.status.success(), "{healthy_out:?}");
    let healthy_json: Value = serde_json::from_slice(&healthy_out.stdout).unwrap();
    assert_eq!(healthy_json, json!([]));

    let tick2 = json!({
        "schedule": "watch",
        "seq": 2,
        "due": utc_stamp(chrono::Utc::now() + chrono::TimeDelta::seconds(10)),
        "not_after": utc_stamp(chrono::Utc::now() + chrono::TimeDelta::minutes(10)),
    });
    sched_hub
        .publish(Draft::new("evt.scheduler.tick", tick2).id("tick-watch-live-2"))
        .await
        .unwrap();

    // Wait for the ledger document to clear active stalls.
    loop {
        // test-sleeps: exception: generous hang guard around live ledger clear watch
        let doc = tokio::time::timeout(limit, ledger_watch.next())
            .await
            .expect("timed out waiting for ledger clear")
            .unwrap()
            .unwrap();
        if doc.value["active"]
            .as_object()
            .is_some_and(|m| m.is_empty())
        {
            break;
        }
    }

    // The hub takes a ledger that is larger than a document, and one document after it.
    drop(restarted);
    let (mut large, revision) = ledger::load(&watcher_hub).await.unwrap();
    let seen = "\"".repeat(MAX_DOC_BYTES);
    large.first_seen.insert(seen.clone(), now_stamp);
    let revision = ledger::save(&watcher_hub, &large, revision).await.unwrap();
    assert_eq!(ledger::load(&watcher_hub).await.unwrap().0, large);
    large.first_seen.remove(&seen);
    ledger::save(&watcher_hub, &large, revision).await.unwrap();
    assert_eq!(ledger::load(&watcher_hub).await.unwrap().0, large);
    let parts = watcher_hub.doc_keys("doc.watcher.ledger.").await.unwrap();
    assert!(parts.is_empty(), "{parts:?}");
}

/// The watcher with the rights of its `unit.toml` and no others: `alive.v1` gives it the
/// size of another unit's bucket. A unit without a bucket, in the layout or not, is no fault.
#[tokio::test]
async fn the_size_of_a_units_bucket_is_read_and_reported_by_the_rights_of_alive() {
    let own = (
        "unit.toml".to_owned(),
        include_str!("../unit.toml").to_owned(),
    );
    let layout = Layout::built().unwrap().with_units(&[own]).unwrap();
    let identities = ["watcher", "scheduler", "rules", "forge", "deploy"];
    let live = LaidOut::start(&layout, &identities).await;
    let dir = OwnedDir::new("watcher").unwrap();
    let cred = dir.path().join("watcher.creds");
    fs::write(&cred, live.credential("watcher").render()).unwrap();
    let settings = dir.path().join("settings.toml");
    let hub = format!(
        "[watcher.hub]\nurl = {:?}\ncredential = {cred:?}\n",
        live.url()
    );
    fs::write(&settings, hub).unwrap();
    let command = || {
        let mut c = Command::new(program());
        c.env("HGL_AI_HOST_FILE", &settings);
        c
    };
    let connect = async |who: &str| live.connect(who, Arc::new(UtcClock)).await.unwrap();

    let rules = json!({"stall_limits": {"bucket_keys": {"units": {"forge": 2}}}});
    let rules_hub = connect("rules").await;
    rules_hub
        .doc_create("doc.rules.rules", rules)
        .await
        .unwrap();
    let now = utc_stamp(chrono::Utc::now());
    let row = json!({
        "installed": "a".repeat(40), "last_round": now, "state": "idle",
        "failed": {}, "seconds": {}, "since_us": 0
    });
    let units = json!({"forge": row, "rules": row, "cli": row, "install": row});
    let report = json!({"running_version": "1", "updated_at": now, "units": units});
    let deploy = connect("deploy").await;
    deploy
        .doc_create("doc.deploy.host.host-a", report)
        .await
        .unwrap();
    let forge = connect("forge").await;
    for n in 0..3 {
        let name = format!("doc.forge.thing.{n}");
        let made = forge.doc_create(&name, json!({})).await.unwrap();
        if n == 0 {
            forge.doc_delete(&name, made).await.unwrap();
        }
    }

    // An array alone says that each bucket was read.
    let check = command().args(["--json", "check"]).output().unwrap();
    assert_eq!(check.status.code(), Some(1), "{check:?}");
    let found: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(found.as_array().map(Vec::len), Some(1), "{found}");

    let watcher = connect("watcher").await;
    let kinds = ["evt.watcher.stall".to_owned()];
    let mut stalls = watcher.consume("watch-test", &kinds).await.unwrap();
    let _daemon = Daemon(command().arg("serve").spawn().unwrap());
    let tick = json!({
        "schedule": "watch", "seq": 1, "due": now,
        "not_after": utc_stamp(chrono::Utc::now() + chrono::TimeDelta::minutes(5)),
    });
    let tick = Draft::new("evt.scheduler.tick", tick).id("tick-buckets-1");
    connect("scheduler").await.publish(tick).await.unwrap();
    // test-sleeps: exception: generous hang guard around live stall event wait
    let delivery = tokio::time::timeout(Duration::from_secs(30), stalls.next())
        .await
        .expect("timed out waiting for evt.watcher.stall")
        .unwrap()
        .unwrap();
    delivery.ack().await.unwrap();
    let msg = delivery.message.unwrap();
    assert_eq!(msg.env.v, 10);
    assert!(schema::accepts("evt.watcher.stall.v10", &msg.body));
    assert_eq!(msg.body["unit"], "forge");
    // The deleted one counts while the hub keeps its marker.
    assert_eq!(msg.body["keys"], 3);
    assert_eq!(msg.body["limit"], json!({"name": "bucket_keys", "keys": 2}));
}

/// Send `payload` to `subject` over the plain protocol, and give the first line of the reply
/// and its text. The kit's hub needs the whole layout, and this one is a store alone.
fn ask(hub: &TestHub, subject: &str, payload: &[u8]) -> String {
    let mut socket = TcpStream::connect(("127.0.0.1", hub.port())).unwrap();
    let head = format!(
        "CONNECT {{\"verbose\":false}}\r\nSUB reply 1\r\nPUB {subject} reply {}\r\n",
        payload.len()
    );
    socket
        .write_all(&[head.as_bytes(), payload, b"\r\n"].concat())
        .unwrap();
    let mut lines = BufReader::new(socket).lines();
    lines
        .by_ref()
        .map(Result::unwrap)
        .find(|line| line.starts_with("MSG reply"))
        .expect("a reply");
    lines.next().unwrap().unwrap()
}

/// The figures of a real hub's monitor port: a store over its first share is in the check,
/// with the stream that fills it, and health states both stores.
#[tokio::test]
async fn a_real_hubs_store_over_its_share_is_in_the_check() {
    let layout = Layout::built().unwrap();
    let live = LaidOut::start(&layout, &["watcher", "rules"]).await;
    let rules = live.connect("rules", Arc::new(UtcClock)).await.unwrap();
    rules
        .doc_create("doc.rules.rules", json!({}))
        .await
        .unwrap();
    let full = HubOptions::flags()
        .conf_snippet(
            "http: \"127.0.0.1:-1\"\njetstream { max_file_store: 1000000, max_memory_store: 1000000 }\n",
        )
        .start();
    let stream = json!({"name": "BIG", "subjects": ["big"], "storage": "file"}).to_string();
    let made = ask(&full, "$JS.API.STREAM.CREATE.BIG", stream.as_bytes());
    assert!(!made.contains("error"), "{made}");
    let stored = ask(&full, "big", &[b'x'; 750_000]);
    assert!(stored.contains("\"seq\":1"), "{stored}");

    let ports = fs::read_dir(full.ports_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "ports"))
        .unwrap();
    let ports: Value = serde_json::from_slice(&fs::read(ports).unwrap()).unwrap();
    let monitor = ports["monitoring"][0].as_str().unwrap();
    let monitor = monitor.strip_prefix("http://").unwrap();

    let dir = OwnedDir::new("watcher-store").unwrap();
    let cred = dir.path().join("watcher.creds");
    fs::write(&cred, live.credential("watcher").render()).unwrap();
    let settings = dir.path().join("settings.toml");
    fs::write(
        &settings,
        format!(
            "[watcher.hub]\nurl = {:?}\ncredential = {cred:?}\n[hub_store]\nmonitor = {monitor:?}\n",
            live.url(),
        ),
    )
    .unwrap();
    let run = |args: &[&str]| {
        let mut command = Command::new(program());
        command.env("HGL_AI_HOST_FILE", &settings).args(args);
        command.output().unwrap()
    };
    let check = run(&["--json", "check"]);
    assert_eq!(check.status.code(), Some(1), "{check:?}");
    let stalls: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(stalls.as_array().map(Vec::len), Some(1), "{stalls}");
    let stall = &stalls[0];
    assert!(schema::accepts("evt.watcher.stall.v10", stall), "{stall}");
    assert_eq!(stall["kind"], "hub_store");
    assert_eq!(stall["store"], "file");
    assert_eq!(stall["level"], "high");
    assert_eq!(stall["limit_bytes"], 1_000_000);
    assert_eq!(stall["largest"][0]["stream"], "BIG");
    assert_eq!(stall["largest"][0]["bytes"], stall["used_bytes"]);

    let health = run(&["health"]);
    let text = String::from_utf8(health.stdout).unwrap();
    assert!(text.contains("memory 0% of 1.0 MB used"), "{text}");
}
