#![cfg(feature = "integration")]
//! Real `hgl-ai-usage` executable and live JetStream hub. Other units play contract examples.

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use hgl_ai_kit::testing::{
    hub_process::OwnedDir,
    layout::{LaidOut, Layout},
};
use hgl_ai_kit::{About, Ctx, Draft, Handled, Hub, Unit, UtcClock};
use hgl_ai_usage::{UsageService, schema, spent};
use serde_json::{Value, json};

#[path = "../tests/support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

struct Daemon(Option<Child>);

impl Daemon {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    /// Stop `hgl-ai-usage serve` gracefully via SIGTERM so any in-flight JetStream
    /// delivery finishes and acknowledges before the process exits (avoids stranding
    /// an unacked message for `ACK_WAIT` on restart).
    fn stop(mut self) {
        let Some(child) = self.0.as_mut() else {
            return;
        };
        let pid = child.id().to_string();
        let status = Command::new("/bin/sh")
            .args(["-c", "kill -TERM \"$1\"", "_", &pid])
            .status()
            .unwrap();
        assert!(status.success(), "kill -TERM {pid} failed: {status}");
        let exited = child.wait().unwrap();
        // Wait succeeded and reaped the process; disarm the guard before checking status.
        self.0 = None;
        assert!(exited.success(), "usage daemon stopped with {exited}");
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn example(path: &str) -> Value {
    serde_json::from_str(&CONTRACTS[path]).unwrap()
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
        dir.with_file_name("bin").join("hgl-ai-usage")
    } else {
        env!("CARGO_BIN_EXE_hgl-ai-usage").into()
    }
}

#[tokio::test]
async fn live_account_reading_rewrite_restart_and_cli() {
    let layout = layout();
    let live = LaidOut::start(&layout, &["usage", "bridge.host-a", "operator"]).await;
    let dir = OwnedDir::new("usage").unwrap();
    let credential = dir.path().join("key");
    fs::write(&credential, live.credential("usage").render()).unwrap();
    let operator = dir.path().join("operator");
    fs::write(&operator, live.credential("operator").render()).unwrap();
    let settings = dir.path().join("settings.toml");
    fs::write(
        &settings,
        format!(
            "[usage.hub]\nurl = {url:?}\ncredential = {credential:?}\n\
             [hub]\nurl = {url:?}\ncredential = {operator:?}\n",
            url = live.url(),
        ),
    )
    .unwrap();
    let command = || {
        let mut c = Command::new(program());
        c.env("HGL_AI_HOST_FILE", &settings);
        c
    };

    let usage_hub = live.connect("usage", Arc::new(UtcClock)).await.unwrap();
    let bridge = live
        .connect("bridge.host-a", Arc::new(UtcClock))
        .await
        .unwrap();

    let key = "doc.usage.account.claude.5e1f0c2a9b77";
    let mut writes = usage_hub.doc_watch(key).await.unwrap();
    let daemon = Daemon::new(command().arg("serve").spawn().unwrap());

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

    // The group word alone, the list of ways and a bad figure need no settings, so no hub.
    let offline = |args: &[&str]| {
        Command::new(program())
            .env("HGL_AI_HOST_FILE", dir.path().join("missing.toml"))
            .args(args)
            .output()
            .unwrap()
    };
    let bare = offline(&["usage"]);
    assert_eq!(bare.status.code(), Some(2), "{bare:?}");
    let said = String::from_utf8(bare.stderr).unwrap();
    assert!(said.contains("usage: hgl-ai usage <serve|"), "{said}");
    let ways = offline(&["override"]);
    assert_eq!(
        String::from_utf8(ways.stdout).unwrap(),
        "rewrite\nskip\nunskip\n"
    );
    let bad = offline(&["override", "rewrite", "5e1f0c2a9b77", "--reason", "r"]);
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    let bad_pr = offline(&["pr", "not-a-pr"]);
    assert_eq!(bad_pr.status.code(), Some(2), "{bad_pr:?}");
    let bad_costs = offline(&["costs", "--limit", "0"]);
    assert_eq!(bad_costs.status.code(), Some(2), "{bad_costs:?}");

    // Rewrite 5h to 0% with the real command, as the operator.
    let out = command()
        .args(["override", "rewrite", "5e1f0c2a9b77"])
        .args(["--bucket", "all", "5h", "0", "20261218T190000Z"])
        .args(["--reason", "stale vendor reading", "--id", "ov-live-1"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "rewrite claude.5e1f0c2a9b77 done (ov-live-1)\n"
    );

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
    daemon.stop();
    let _restarted = Daemon::new(command().arg("serve").spawn().unwrap());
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
    assert_eq!(shown["records"][0]["buckets"][0]["used_pct"], 0.0);
    assert_eq!(
        run(&["forget", "5e1f0c2a9b77"]),
        "5e1f0c2a9b77 forgotten: claude.5e1f0c2a9b77\n"
    );
    let again = command().args(["forget", "5e1f0c2a9b77"]).output().unwrap();
    assert_eq!(again.status.code(), Some(1));
}

/// hgl-ai#2979: three bindings with the first login returning, a final reviewer and a
/// control topic, with the service killed on the way. The last event has it all.
#[tokio::test]
async fn live_task_cost_over_a_restart() {
    let layout = layout();
    let live = LaidOut::start(&layout, &["usage", "bridge.host-a", "state"]).await;
    let dir = OwnedDir::new("usage-cost").unwrap();
    let credential = dir.path().join("key");
    fs::write(&credential, live.credential("usage").render()).unwrap();
    let settings = dir.path().join("settings.toml");
    fs::write(
        &settings,
        format!(
            "[usage.hub]\nurl = {:?}\ncredential = {credential:?}\n",
            live.url()
        ),
    )
    .unwrap();
    let serve = || {
        let mut c = Command::new(program());
        c.env("HGL_AI_HOST_FILE", &settings).arg("serve");
        Daemon::new(c.spawn().unwrap())
    };
    let bridge = live
        .connect("bridge.host-a", Arc::new(UtcClock))
        .await
        .unwrap();
    let state = live.connect("state", Arc::new(UtcClock)).await.unwrap();
    let mut costs = state
        .consume("costs", &["evt.usage.cost".to_owned()])
        .await
        .unwrap();

    let run = |name: &str| example(&format!("roles/evt.roles.run.v2.examples/ok/{name}.json"));
    let run = |name: &str| run(name)["body"].clone();
    let bound = |role: &str, number: u64, account: &str| {
        let mut body = example("bridge/evt.bridge.seat.v1.examples/ok/bound.json")["body"].clone();
        body["host"] = json!("host-a");
        body["seat"]["role"] = json!(role);
        body["account"] = json!(account);
        body["binding"] = json!({"number": number, "host": "host-a", "account": account,
            "model": "claude-opus-5-5", "level": "full"});
        body
    };
    let mut review = run("v3-binding-1");
    review["seat"]["role"] = json!("review-final");
    let send = async |id: &str, body: Value| {
        let (kind, v) = match body.get("state") {
            Some(_) => ("evt.bridge.seat", 1),
            None => ("evt.roles.run", 2),
        };
        let draft = Draft::new(kind, body).v(v).id(id);
        bridge.publish(draft).await.unwrap();
    };
    // Read until the event with `input` tokens in all, which is given back.
    let mut until = async |input: u64| loop {
        let delivery = costs.next().await.unwrap().unwrap();
        delivery.ack().await.unwrap();
        let body = delivery.message.clone().unwrap().body;
        if body["cost"]["input_tokens"] == input {
            break body;
        }
    };

    let daemon = serve();
    // The run comes before its binding.
    send("run-1", run("v3-binding-1")).await;
    send("bound-1", bound("impl", 1, "claude-a")).await;
    send("bound-2", bound("impl", 2, "claude-b")).await;
    send("run-2", run("v3-binding-2-other-account")).await;
    until(240_000).await;
    drop(daemon);
    send("bound-3", bound("impl", 3, "claude-a")).await;
    send("run-3", run("v3-binding-3-back-on-the-first-account")).await;
    let _restarted = serve();
    send("bound-r", bound("review-final", 1, "claude-c")).await;
    send("run-r", review).await;
    send("run-t", run("v3-topic")).await;

    let last = until(600_000).await;
    let each = json!({"input_tokens": 120_000, "output_tokens": 6_400});
    assert_eq!(last["cost"]["output_tokens"], 32_000);
    let bindings = last["workers"][0]["bindings"].as_array().unwrap();
    let logins: Vec<_> = bindings
        .iter()
        .map(|b| {
            (
                b["number"].as_u64().unwrap(),
                b["account"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(logins, [(1, "claude-a"), (2, "claude-b"), (3, "claude-a")]);
    assert!(bindings.iter().all(|b| b["cost"] == each));
    assert_eq!(last["workers"][1]["worker"]["role"], "review-final");
    assert_eq!(last["workers"][1]["cost"], each);
    assert_eq!(last["control"][0]["cost"], each);
}

/// hgl-ai#3991: the deputy's message and wake, with the service killed between a turn's
/// run and its end.
#[tokio::test]
async fn live_seat_days_over_a_restart() {
    let layout = layout();
    let live = LaidOut::start(&layout, &["usage", "bridge.host-a"]).await;
    let dir = OwnedDir::new("usage-seat").unwrap();
    let credential = dir.path().join("key");
    fs::write(&credential, live.credential("usage").render()).unwrap();
    let settings = dir.path().join("settings.toml");
    fs::write(
        &settings,
        format!(
            "[usage]\nseat_days = 7\n[usage.hub]\nurl = {:?}\ncredential = {credential:?}\n",
            live.url()
        ),
    )
    .unwrap();
    let serve = || {
        let mut c = Command::new(program());
        c.env("HGL_AI_HOST_FILE", &settings).arg("serve");
        Daemon::new(c.spawn().unwrap())
    };
    let clock = || Arc::new(UtcClock);
    let bridge = live.connect("bridge.host-a", clock()).await.unwrap();
    let usage = live.connect("usage", clock()).await.unwrap();
    let mut writes = usage
        .doc_watch("doc.usage.seat.control.deputy")
        .await
        .unwrap();

    let id = |n: u32| format!("20261224T120000Z-host-a-deputy-1-{n}");
    let run = |n| {
        let path = "roles/evt.roles.run.v2.examples/ok/v3-with-turn.json";
        let mut body = example(path)["body"].clone();
        body["turn"] = json!(id(n));
        body
    };
    let end = |n, kind: &str| {
        let path = "bridge/evt.bridge.turn.v2.examples/ok/ended-deputy.json";
        let mut body = example(path)["body"].clone();
        body["id"] = json!(id(n));
        body["notes"][0]["kind"] = json!(kind);
        body
    };
    let send = async |kind: &str, v: u32, id: &str, body: Value| {
        let draft = Draft::new(kind, body).v(v).id(id);
        bridge.publish(draft).await.unwrap();
    };
    let mut until = async |place: &str| loop {
        let doc = writes.next().await.unwrap().unwrap();
        if doc.value["folded"]["id"] == place {
            break doc.value;
        }
    };

    let daemon = serve();
    send("evt.bridge.turn", 2, "end-1", end(1, "said")).await;
    send("evt.roles.run", 2, "run-1", run(1)).await;
    send("evt.roles.run", 2, "run-2", run(2)).await;
    until("run-2").await;
    drop(daemon);
    send("evt.bridge.turn", 3, "end-2", end(2, "wake")).await;
    let _restarted = serve();

    let last = until("end-2").await;
    assert_eq!(last["turns"], 2);
    let each = json!({"input_tokens": 120_000, "output_tokens": 6_400});
    let rows = last["days"].as_array().unwrap();
    // Two turns that end on either side of midnight have the wake's day first.
    let mut causes: Vec<_> = rows.iter().map(|r| r["for"].as_str().unwrap()).collect();
    causes.sort_unstable();
    assert_eq!(causes, ["said", "wake"]);
    assert!(rows.iter().all(|r| r["cost"] == each && r["turns"] == 1));
}

struct UsageRestart {
    live: LaidOut,
    _dir: OwnedDir,
    settings: PathBuf,
}

impl UsageRestart {
    async fn new(label: &str) -> Self {
        let layout = layout();
        let live = LaidOut::start(&layout, &["usage", "bridge.host-a", "forge", "lander"]).await;
        let dir = OwnedDir::new(label).unwrap();
        let credential = dir.path().join("key");
        fs::write(&credential, live.credential("usage").render()).unwrap();
        let settings = dir.path().join("settings.toml");
        fs::write(
            &settings,
            format!(
                "[usage.hub]\nurl = {:?}\ncredential = {credential:?}\n",
                live.url()
            ),
        )
        .unwrap();
        Self {
            live,
            _dir: dir,
            settings,
        }
    }

    fn serve(&self) -> Daemon {
        let mut command = Command::new(program());
        command.env("HGL_AI_HOST_FILE", &self.settings).arg("serve");
        Daemon::new(command.spawn().unwrap())
    }
}

/// hgl-ai#5368: `doc.usage.model.*` and `doc.usage.host.*` fold runs, failed turns,
/// findings, escaped defects, issue class and landings across a live daemon restart.
#[tokio::test]
async fn live_model_and_host_records_over_a_restart() {
    let restart = UsageRestart::new("usage-records").await;
    let live = &restart.live;
    let clock = || Arc::new(UtcClock);
    let bridge = live.connect("bridge.host-a", clock()).await.unwrap();
    let forge = live.connect("forge", clock()).await.unwrap();
    let lander = live.connect("lander", clock()).await.unwrap();
    let usage = live.connect("usage", clock()).await.unwrap();

    let model_key = "doc.usage.model.claude_5fa.claude-opus-5_2e5";
    let host_key = "doc.usage.host.host-a";
    let mut model_writes = usage.doc_watch(model_key).await.unwrap();
    let mut host_writes = usage.doc_watch(host_key).await.unwrap();
    // Watched from before the first start, so its creation is not missed.
    let mut history = usage.doc_watch("doc.usage.record-history").await.unwrap();

    let head = "0e9d8c7b6a5f4e3d2c1b0a99887766554433221f";
    let merge = "4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f";

    let mut bound = example("bridge/evt.bridge.seat.v1.examples/ok/bound.json")["body"].clone();
    bound["host"] = json!("host-a");
    bound["account"] = json!("claude_a");
    bound["model"] = json!("claude-opus-5.5");
    bound["binding"] = json!({
        "number": 1,
        "host": "host-a",
        "account": "claude_a",
        "model": "claude-opus-5.5",
        "level": "full",
    });

    let run = example("roles/evt.roles.run.v2.examples/ok/v3-binding-1.json")["body"].clone();

    let mut wrote_turn =
        example("bridge/evt.bridge.turn.v3.examples/ok/ended.json")["body"].clone();
    wrote_turn["account"] = json!("claude_a");
    wrote_turn["model"] = json!("claude-opus-5.5");
    wrote_turn["end_head"] = json!(head);

    let mut fail = example("bridge/evt.bridge.turn.v3.examples/ok/failed.json")["body"].clone();
    fail["seat"] = json!({"kind": "worker", "role": "impl", "repo": "demo", "issue": 12});
    fail["task"] = json!({"repo": "demo", "issue": 12});
    fail["account"] = json!("claude_a");
    fail["model"] = json!("claude-opus-5.5");

    let mut rcpt = example("roles/evt.roles.receipt.v2.examples/ok/findings.json")["body"].clone();
    rcpt["head"] = json!(head);

    let mut labelled =
        example("forge/evt.forge.issue.v1.examples/ok/labelled.json")["body"].clone();
    labelled["number"] = json!(12);
    labelled["labels"] = json!([1]);
    labelled["names"] = json!(["complexity:standard"]);

    let mut landed =
        example("lander/evt.lander.landed.v1.examples/ok/by-rules.json")["body"].clone();
    landed["merge"]["merge_commit"] = json!(merge);
    landed["merge"]["resulting_main"] = json!(merge);

    let daemon = restart.serve();
    // The start's recovery counts these events too, and writes the documents before the
    // service listens for SIGTERM. Its marker, written last, says that it is over. What is
    // published after it is counted by the running service alone, which listens by then
    // (hgl-ai#6437).
    let marker = history.next().await.unwrap().unwrap();
    assert!(marker.value["through"].is_u64(), "{:?}", marker.value);
    bridge
        .publish(Draft::new("evt.bridge.seat", bound).v(1).id("live-b1"))
        .await
        .unwrap();
    bridge
        .publish(Draft::new("evt.roles.run", run).v(2).id("live-r1"))
        .await
        .unwrap();
    // Wait until the first run lands in the model document before restarting.
    loop {
        let doc = model_writes.next().await.unwrap().unwrap();
        if doc.value["cost"]["input_tokens"] == 120_000 {
            break;
        }
    }

    daemon.stop();
    bridge
        .publish(
            Draft::new("evt.bridge.turn", wrote_turn)
                .v(3)
                .id("live-t1")
                .about(About {
                    repo: Some("demo".into()),
                    issue: Some(12),
                    ..About::default()
                }),
        )
        .await
        .unwrap();
    bridge
        .publish(
            Draft::new("evt.bridge.turn", fail)
                .v(3)
                .id("live-fail-1")
                .about(About {
                    repo: Some("demo".into()),
                    issue: Some(12),
                    ..About::default()
                }),
        )
        .await
        .unwrap();
    bridge
        .publish(
            Draft::new("evt.roles.receipt", rcpt)
                .v(2)
                .id("live-rcpt-1")
                .about(About {
                    repo: Some("demo".into()),
                    issue: Some(12),
                    pr: Some(40),
                    head: Some(head.into()),
                    ..About::default()
                }),
        )
        .await
        .unwrap();
    forge
        .publish(
            Draft::new("evt.forge.issue", labelled)
                .v(1)
                .id("live-lbl-1")
                .about(About {
                    repo: Some("demo".into()),
                    ..About::default()
                }),
        )
        .await
        .unwrap();
    lander
        .publish(
            Draft::new("evt.lander.landed", landed)
                .v(1)
                .id("live-land-1")
                .about(About {
                    repo: Some("demo".into()),
                    issue: Some(12),
                    pr: Some(40),
                    head: Some(head.into()),
                    ..About::default()
                }),
        )
        .await
        .unwrap();
    bridge
        .publish(
            Draft::new("evt.roles.escaped", json!({"text": "escaped bug"}))
                .v(1)
                .id("live-esc-1")
                .about(About {
                    repo: Some("demo".into()),
                    issue: Some(99),
                    pr: Some(40),
                    head: Some(merge.into()),
                    ..About::default()
                }),
        )
        .await
        .unwrap();

    let _restarted = restart.serve();
    let final_model = loop {
        let doc = model_writes.next().await.unwrap().unwrap();
        if doc.value["folded"]["id"] == "live-esc-1" {
            break doc.value;
        }
    };
    let final_host = loop {
        let doc = host_writes.next().await.unwrap().unwrap();
        if doc.value["folded"]["id"] == "live-esc-1" {
            break doc.value;
        }
    };

    assert!(schema::accepts("doc.usage.model.v1", &final_model));
    assert!(schema::accepts("doc.usage.host.v1", &final_host));
    for doc in [&final_model, &final_host] {
        assert_eq!(
            doc["cost"],
            json!({"input_tokens": 120_000, "output_tokens": 6_400})
        );
        assert_eq!(doc["findings"], 2);
        assert_eq!(doc["failures"], 1);
        assert_eq!(doc["by"][0]["role"], "impl");
        assert_eq!(doc["by"][0]["class"], "standard");
        assert_eq!(doc["by"][0]["tasks"][0]["rounds"], 1);
        assert_eq!(doc["by"][0]["tasks"][0]["findings"], 2);
    }
    assert_eq!(final_model["account"], "claude_a");
    assert_eq!(final_model["model"], "claude-opus-5.5");
    assert_eq!(final_host["host"], "host-a");
}

/// hgl-ai#5369: per-pull-request `doc.usage.cost.<repo>.<pr>` folded across a restart,
/// covering turns, runs, unknown token readings, review rounds, landing, and escaped defect.
#[tokio::test]
async fn live_pr_cost_over_a_restart() {
    let restart = UsageRestart::new("usage-pr-cost").await;
    let live = &restart.live;
    let clock = || Arc::new(UtcClock);
    let usage = live.connect("usage", clock()).await.unwrap();
    let bridge = live.connect("bridge.host-a", clock()).await.unwrap();
    let forge = live.connect("forge", clock()).await.unwrap();
    let lander = live.connect("lander", clock()).await.unwrap();
    let mut writes = usage.doc_watch("doc.usage.cost.demo.40").await.unwrap();
    // Watched from before the first start, so no creation is missed.
    let mut history = usage.doc_watch("doc.usage.cost-history").await.unwrap();
    let mut live_writes = usage.doc_watch("doc.usage.cost.demo.41").await.unwrap();

    let head1 = "0e9d8c7b6a5f4e3d2c1b0a99887766554433221f";
    let head2 = "7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e0f9a8b";
    let merge_commit = "4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f";
    let t_impl = "20261219T083000Z-host-a-impl-demo-12-1-1";
    let t_rev = "20261219T113430Z-host-a-review-final-demo-12-2-2";

    let about = |issue: Option<u64>, pr: Option<u64>, head: Option<&str>| About {
        repo: Some("demo".into()),
        issue,
        pr,
        head: head.map(str::to_owned),
        ..About::default()
    };

    let body = |path: &str| example(path)["body"].clone();
    let mut impl_turn = body("bridge/evt.bridge.turn.v2.examples/ok/ended.json");
    impl_turn["id"] = json!(t_impl);
    let mut impl_run = body("roles/evt.roles.run.v2.examples/ok/v3-binding-1.json");
    impl_run["turn"] = json!(t_impl);
    let mut rcpt1 = body("roles/evt.roles.receipt.v2.examples/ok/findings.json");
    rcpt1["repo"] = json!("demo");
    rcpt1["pr"] = json!(40);
    rcpt1["head"] = json!(head1);

    let mut rev_turn = body("bridge/evt.bridge.turn.v2.examples/ok/ended-with-effort.json");
    rev_turn["id"] = json!(t_rev);
    rev_turn["host"] = json!("host-a");
    let mut rcpt2 = rcpt1.clone();
    rcpt2["head"] = json!(head2);
    rcpt2["verdict"] = json!("clean");
    let head_live = "9f8e7d6c5b4a39281706f5e4d3c2b1a098765432";
    let mut rcpt_live = rcpt1.clone();
    rcpt_live["pr"] = json!(41);
    rcpt_live["head"] = json!(head_live);
    let mut landed = body("lander/evt.lander.landed.v1.examples/ok/by-rules.json");
    landed["merge"]["merge_commit"] = json!(merge_commit);
    landed["merge"]["resulting_main"] = json!(merge_commit);

    let daemon = restart.serve();
    let opened = body("forge/evt.forge.pr.v1.examples/ok/opened.json");
    let draft = Draft::new("evt.forge.pr", opened)
        .id("pr-open-40")
        .about(about(None, Some(40), Some(head1)));
    forge.publish(draft).await.unwrap();
    let draft = Draft::new("evt.bridge.turn", impl_turn)
        .v(2)
        .id("turn-impl-1")
        .about(about(Some(12), None, None));
    let turn_r = bridge.publish(draft).await.unwrap();
    let draft = Draft::new("evt.roles.run", impl_run)
        .v(2)
        .id("run-impl-1")
        .about(about(Some(12), None, None));
    let run_r = bridge.publish(draft).await.unwrap();
    let draft = Draft::new("evt.roles.receipt", rcpt1)
        .v(2)
        .id("rcpt-1")
        .about(about(Some(12), Some(40), Some(head1)));
    bridge.publish(draft).await.unwrap();

    loop {
        let doc = writes.next().await.unwrap().unwrap();
        let turns = doc.value["turns"].as_array();
        let has_turn = turns.is_some_and(|t| t.len() == 1 && t[0]["input_tokens"] == 120_000);
        if doc.value["review_rounds"] == 1 && has_turn {
            break;
        }
    }
    // The first start's recovery can write the document above before it is done. Its marker,
    // written last, says that it is (hgl-ai#6027).
    let marker = history.next().await.unwrap().unwrap();
    assert!(marker.value["through"].is_u64(), "{:?}", marker.value);
    // Published after the marker, so only the running service counts it, after all the
    // events before it. The stop then leaves none of them unacknowledged.
    let draft = Draft::new("evt.roles.receipt", rcpt_live)
        .v(2)
        .id("rcpt-live")
        .about(about(Some(13), Some(41), Some(head_live)));
    bridge.publish(draft).await.unwrap();
    let counted = live_writes.next().await.unwrap().unwrap();
    assert_eq!(counted.value["folded"]["id"], "rcpt-live");
    daemon.stop();

    // Publish reviewer turn (no run -> unknown tokens), second receipt, landing, and
    // head-only escaped defect (by merge commit) while the daemon is down.
    let draft = Draft::new("evt.bridge.turn", rev_turn)
        .v(3)
        .id("turn-rev-1")
        .about(about(Some(12), None, None));
    bridge.publish(draft).await.unwrap();
    let draft = Draft::new("evt.roles.receipt", rcpt2)
        .v(2)
        .id("rcpt-2")
        .about(about(Some(12), Some(40), Some(head2)));
    bridge.publish(draft).await.unwrap();
    let draft = Draft::new("evt.lander.landed", landed)
        .id("land-40")
        .about(about(Some(12), Some(40), Some(head2)));
    let land_r = lander.publish(draft).await.unwrap();
    let draft = Draft::new("evt.roles.escaped", json!({"text": "escaped after land"}))
        .id("esc-1")
        .about(about(Some(99), None, Some(merge_commit)));
    let esc_r = bridge.publish(draft).await.unwrap();

    let restarted = restart.serve();
    let last = loop {
        let doc = writes.next().await.unwrap().unwrap();
        if doc.value["folded"]["id"] == "esc-1" {
            break doc;
        }
    };

    assert_eq!(last.value["repo"], "demo");
    assert_eq!(last.value["pr"], 40);
    assert_eq!(last.value["task"], json!({"repo": "demo", "issue": 12}));
    assert_eq!(last.value["review_rounds"], 2);
    assert_eq!(last.value["escaped"], 1);
    assert_eq!(last.value["landed"]["merge_commit"], merge_commit);
    assert!(last.value["landed"]["at"].as_str().is_some());
    let turns = last.value["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0]["id"], t_impl);
    assert_eq!(turns[0]["account"], "5e1f0c2a9b77");
    assert_eq!(turns[0]["provider"], "claude");
    assert_eq!(turns[0]["input_tokens"], 120_000);
    assert_eq!(turns[0]["output_tokens"], 6_400);
    assert_eq!(turns[1]["id"], t_rev);
    assert_eq!(turns[1]["input_tokens"], Value::Null);
    assert_eq!(turns[1]["output_tokens"], Value::Null);

    // Stop the daemon and replay exact original events (original envelope IDs and places)
    // both directly through `UsageService::handle` and via a fresh daemon history backfill:
    // `doc.usage.cost.demo.40` must keep the exact same value and revision.
    drop(restarted);
    let replay_hub: Arc<dyn Hub> = Arc::new(live.connect("usage", clock()).await.unwrap());
    let ctx = Ctx {
        unit: "usage".into(),
        hub: replay_hub,
    };
    let replay_svc = UsageService::default();
    for receipt in [&turn_r, &run_r, &land_r, &esc_r] {
        let orig = usage.read_at(&receipt.place).await.unwrap().unwrap();
        assert_eq!(orig.place, receipt.place);
        assert_eq!(replay_svc.handle(&ctx, &orig).await, Handled::Done);
    }
    let after_direct = usage
        .doc_get("doc.usage.cost.demo.40")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_direct.value, last.value);
    assert_eq!(after_direct.revision, last.revision);

    let hist = usage
        .doc_get("doc.usage.cost-history")
        .await
        .unwrap()
        .unwrap();
    usage
        .doc_delete("doc.usage.cost-history", hist.revision)
        .await
        .unwrap();
    let mut replayed = usage.doc_watch("doc.usage.cost-history").await.unwrap();
    let _replayed = restart.serve();
    let _ = replayed.next().await.unwrap().unwrap();

    let after = usage
        .doc_get("doc.usage.cost.demo.40")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.value, last.value);
    assert_eq!(after.revision, last.revision);
}

/// hgl-ai#5370: `evt.usage.spent.v1` published on allowance-spent turns, skipping non-spent
/// and missing-account turns and deduplicating replays across a daemon restart.
#[tokio::test]
async fn live_spent_over_a_restart() {
    let layout = layout();
    let live = LaidOut::start(&layout, &["usage", "bridge.host-a", "state"]).await;
    let dir = OwnedDir::new("usage-spent").unwrap();
    let credential = dir.path().join("key");
    fs::write(&credential, live.credential("usage").render()).unwrap();
    let settings = dir.path().join("settings.toml");
    fs::write(
        &settings,
        format!(
            "[usage.hub]\nurl = {:?}\ncredential = {credential:?}\n",
            live.url()
        ),
    )
    .unwrap();
    let serve = || {
        let mut c = Command::new(program());
        c.env("HGL_AI_HOST_FILE", &settings).arg("serve");
        Daemon::new(c.spawn().unwrap())
    };
    let clock = || Arc::new(UtcClock);
    let bridge = live.connect("bridge.host-a", clock()).await.unwrap();
    let usage = live.connect("usage", clock()).await.unwrap();
    let state = live.connect("state", clock()).await.unwrap();
    let mut account_writes = usage
        .doc_watch("doc.usage.account.claude.5e1f0c2a9b77")
        .await
        .unwrap();
    let mut spent_events = state
        .consume("spent", &["evt.usage.spent".to_owned()])
        .await
        .unwrap();

    let send_turn = async |v: u32, id: &str, body: Value| {
        let draft = Draft::new("evt.bridge.turn", body).v(v).id(id);
        bridge.publish(draft).await.unwrap();
    };

    let limit = Duration::from_secs(30);
    let mut next_spent = async |label: &str| {
        // test-sleeps: exception: generous hang guard around live spent event wait
        let delivery = tokio::time::timeout(limit, spent_events.next())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
            .unwrap()
            .unwrap();
        delivery.ack().await.unwrap();
        delivery.message.unwrap()
    };

    let daemon = serve();

    let account = example("bridge/evt.bridge.account.v1.examples/ok/spent.json");
    let acct_id = account["env"]["id"].as_str().unwrap();
    let draft = Draft::new("evt.bridge.account", account["body"].clone());
    bridge.publish(draft.id(acct_id)).await.unwrap();
    // test-sleeps: exception: generous hang guard around live account doc watch
    let written = tokio::time::timeout(limit, account_writes.next())
        .await
        .expect("timed out waiting for account doc write")
        .unwrap()
        .unwrap();
    assert_eq!(written.value["account"], "5e1f0c2a9b77");

    // Non-spent turn and unresolvable-account turn must emit no `evt.usage.spent`.
    let clean = example("bridge/evt.bridge.turn.v2.examples/ok/ended.json")["body"].clone();
    send_turn(2, "turn-clean", clean).await;

    let failed = || example("bridge/evt.bridge.turn.v2.examples/ok/failed.json")["body"].clone();
    let mut missing = failed();
    missing["id"] = json!("20261219T115500Z-host-a-impl-demo-16-1-0");
    missing["outcome"] = json!("quota");
    missing["ending"] = json!({"kind": "allowance-spent"});
    missing["account"] = json!("claude-missing");
    send_turn(2, "turn-missing", missing).await;

    // First valid allowance-spent turn (v2).
    let mut spent_one = failed();
    spent_one["outcome"] = json!("quota");
    spent_one["ending"] = json!({"kind": "allowance-spent"});
    spent_one["account"] = json!("claude-a");
    send_turn(2, "turn-spent-1", spent_one.clone()).await;

    let first = next_spent("first spent event").await;
    let first_id = spent::event_id(
        "20261219T120000Z-host-a-impl-demo-16-1-1",
        "20261219T123700Z",
    );
    assert_eq!(first.env.id, first_id);
    assert_eq!(first.env.kind, "evt.usage.spent");
    assert_eq!(first.env.v, 1);
    assert_eq!(
        first.body,
        json!({
            "kind": "quota_refusal",
            "runtime": "claude",
            "account": "5e1f0c2a9b77",
            "host": "host-a",
            "seat": "impl-16",
            "family": "claude",
            "model": "claude-opus-5-5",
            "at": "20261219T123700Z",
        })
    );

    // Restart daemon, replay Turn 1 under a new envelope id, then publish a distinct v3 turn.
    daemon.stop();
    let _restarted = serve();

    send_turn(2, "turn-spent-1-replay", spent_one).await;

    let deputy_path = "bridge/evt.bridge.turn.v2.examples/ok/ended-deputy.json";
    let mut spent_two = example(deputy_path)["body"].clone();
    spent_two["id"] = json!("20261223T160500Z-host-a-deputy-1-2");
    spent_two["ended_at"] = json!("20261223T160600Z");
    spent_two["outcome"] = json!("quota");
    spent_two["account"] = json!("claude-a");
    send_turn(3, "turn-spent-2", spent_two).await;

    // The very next spent event must be Turn 2, proving Turn 1's replay emitted no duplicate.
    let second = next_spent("second spent event after restart").await;
    let second_id = spent::event_id("20261223T160500Z-host-a-deputy-1-2", "20261223T160600Z");
    assert_eq!(second.env.id, second_id);
    assert_eq!(
        second.body,
        json!({
            "kind": "quota_refusal",
            "runtime": "claude",
            "account": "5e1f0c2a9b77",
            "host": "host-a",
            "seat": "deputy",
            "family": "claude",
            "model": "model-b",
            "at": "20261223T160600Z",
        })
    );
}
