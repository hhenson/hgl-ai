#![cfg(feature = "integration")]
//! Real service and command processes, a live v3 JetStream layout, and
//! the scheduler and bridge played from the contracts.
use futures::StreamExt;
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, State, UtcClock,
    testing::{
        hub_process::OwnedDir,
        layout::{LaidOut, Layout},
        relay::PlayedRelay,
    },
};
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    process::{Child, Command},
    sync::Arc,
};

#[path = "../tests/support/fault.rs"]
mod fault;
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

fn example(name: &str) -> Value {
    serde_json::from_str(&CONTRACTS[&format!("{name}.json")]).unwrap()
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
        dir.with_file_name("bin").join("hgl-ai-rules")
    } else {
        env!("CARGO_BIN_EXE_hgl-ai-rules").into()
    }
}

#[tokio::test]
async fn startup_refuses_a_legacy_review_plan_before_and_after_the_bucket_write() {
    use hgl_ai_rules::{RULES, start};
    let layout = layout();
    let live = LaidOut::start(&layout, &["rules", "lander"]).await;
    let writer = live.connect("rules", Arc::new(UtcClock)).await.unwrap();
    let reader = live.connect("lander", Arc::new(UtcClock)).await.unwrap();
    let base = writer.doc_create(RULES, json!({})).await.unwrap();
    let document = example("rules/doc.rules.v2.examples/ok/review-2026-12-19");
    let journal = json!({"plan":{
        "base":base,"document":document,"fingerprint":"legacy",
        "event":{"request":"old","by":"owner","keys":["review"],"verb":"set",
            "reason":"adjust","stamp":"20261218T000000Z"}
    }});
    writer
        .doc_create("doc.rules.journal", journal.clone())
        .await
        .unwrap();
    for written in [false, true] {
        if written {
            writer
                .doc_update(RULES, document.clone(), base)
                .await
                .unwrap();
        }
        let before = reader.doc_get(RULES).await.unwrap().unwrap();
        let restarted = live.connect("rules", Arc::new(UtcClock)).await.unwrap();
        let Err(err) = start(Arc::new(restarted)).await else {
            panic!("accepted a legacy review plan");
        };
        assert!(
            err.to_string().contains("lacks authorization evidence"),
            "{err}"
        );
        assert_eq!(
            writer
                .doc_get("doc.rules.journal")
                .await
                .unwrap()
                .unwrap()
                .value,
            journal
        );
        assert_eq!(reader.doc_get(RULES).await.unwrap().unwrap(), before);
        if written {
            assert!(
                reader
                    .fetch(&format!("rules-rev-{}", before.revision))
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                hgl_ai_rules::command::run(&reader, &["rules".into(), "show".into()], None)
                    .await
                    .is_err()
            );
        }
    }
}

#[tokio::test]
async fn operator_can_replace_settled_legacy_review_after_startup() {
    use hgl_ai_rules::{RULES, command::run, runbook::revision_key, start};
    let layout = layout();
    let live = LaidOut::start(
        &layout,
        &["rules", "operator", "lander", "scheduler", "bridge.host-a"],
    )
    .await;
    let writer = live.connect("rules", Arc::new(UtcClock)).await.unwrap();
    let operator = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
    let reader = live.connect("lander", Arc::new(UtcClock)).await.unwrap();
    // Empty rules passed the previous writer's shape check.
    let old = json!({"review":{"rule":[]}});
    let base = writer.doc_create(RULES, old.clone()).await.unwrap();
    let archive = json!({"document":old,"event":{
        "revision":base,"request":"old","by":"op","reason":"adjust","keys":["review"],
        "stamp":"20261218T000000Z","line":format!("20261218T000000Z rules set review (revision {base}): adjust")
    }});
    writer
        .doc_create(&revision_key(base.0), archive)
        .await
        .unwrap();
    writer
        .doc_create("doc.rules.journal", json!({"current":base}))
        .await
        .unwrap();
    let mut running = start(Arc::new(writer)).await.unwrap();
    let show = ["rules".into(), "show".into()];
    assert!(run(&reader, &show, None).await.is_err());

    // A tick with nothing to expire must let the next bridge report through
    // while review is still unproved.
    let scheduler = live.connect("scheduler", Arc::new(UtcClock)).await.unwrap();
    let bridge = live
        .connect("bridge.host-a", Arc::new(UtcClock))
        .await
        .unwrap();
    let mut login = operator
        .doc_watch("doc.rules.login.host-a.claude-a")
        .await
        .unwrap();
    let tick = example("scheduler/evt.scheduler.tick.v1.examples/ok/slot");
    scheduler
        .publish(Draft::new("evt.scheduler.tick", tick["body"].clone()))
        .await
        .unwrap();
    let report = example("bridge/evt.bridge.account.v1.examples/ok/spent");
    bridge
        .publish(Draft::new("evt.bridge.account", report["body"].clone()))
        .await
        .unwrap();
    tokio::select! {
        change = login.next() => assert_eq!(change.unwrap().unwrap().value["signed_in"], true),
        status = running.wait(|s| s.stuck.is_some()) => panic!("consumer stalled: {:?}", status.stuck),
    }
    let before = reader.doc_get(RULES).await.unwrap().unwrap();
    assert_eq!(before.revision, base);
    assert_eq!(before.value, old);
    assert!(run(&reader, &show, None).await.is_err());

    let valid = example("rules/doc.rules.v2.examples/ok/review-2026-12-19");
    let body = json!({"key":"review","value":valid["review"],"by":"op",
        "reason":"replace legacy policy","if_revision":base});
    let reply = run(&operator, &["rules".into(), "set".into()], Some(&body))
        .await
        .unwrap();
    assert_eq!(reply.value["state"], "changed");
    published(&reader, &reply.value, &valid).await;
    let history = [
        "rules".into(),
        "show".into(),
        "--revision".into(),
        base.to_string(),
    ];
    assert!(run(&reader, &history, None).await.is_err());
    running.stop().await.unwrap();
}

/// One call fails at each durable write of a request, before or after it took
/// effect, and the first ask still gets what was done.
#[tokio::test]
async fn a_failed_write_is_no_refusal_and_is_done_once() {
    use hgl_ai_rules::{RULES, command::run, runbook::revision_key, start};
    const JOURNAL: &str = "doc.rules.journal";
    const RECEIPT: &str = "doc.rules.request.";
    let layout = layout();
    let live = LaidOut::start(&layout, &["rules", "operator"]).await;
    let writer = live.connect("rules", Arc::new(UtcClock)).await.unwrap();
    let hub = fault::FailOnce::new(Arc::new(writer));
    let running = start(hub.clone()).await.unwrap();
    let operator = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
    let mut documents = operator.doc_watch(RULES).await.unwrap();
    let mut events = operator
        .consume("rules-faults", &["evt.rules.changed".into()])
        .await
        .unwrap();
    // The document and the event that start wrote.
    let mut revision = documents.next().await.unwrap().unwrap().revision;
    let first = events.next().await.unwrap().unwrap();
    assert_eq!(first.message.as_ref().unwrap().body["revision"], revision.0);
    first.ack().await.unwrap();
    let archive = revision_key(0);
    let archive = archive.strip_suffix('0').unwrap();
    let changed = [
        (JOURNAL, 0),
        (RULES, 0),
        (archive, 0),
        ("evt.rules.changed", 0),
        (RECEIPT, 0),
        (JOURNAL, 1),
    ];
    let unchanged = [(JOURNAL, 0), (RECEIPT, 0), (JOURNAL, 1)];
    let faults = changed
        .iter()
        .map(|fault| (fault, true))
        .chain(unchanged.iter().map(|fault| (fault, false)));
    let mut value = 1;
    let mut made = 1;
    let mut asked = 0;
    for (&(point, skip), changes) in faults {
        for lands in [false, true] {
            let case = format!("{point} after {skip}, lands: {lands}, changes: {changes}");
            if changes {
                value += 1;
            }
            let body = json!({"key":"tasks_in_hand","value":value,"by":"op","reason":case});
            asked += 1;
            let ask = Draft::new("req.rules.set", body).id(format!("fault-{asked}"));
            let until = operator.clock().now() + chrono::Duration::minutes(2);
            hub.arm(point, skip, lands);
            let Answer::Reply(answer) = operator.request(ask, until).await.unwrap() else {
                panic!("no answer: {case}");
            };
            assert!(hub.fired(), "{case}");
            let (_, reply) = Reply::of(&answer.body).unwrap();
            assert_eq!(reply.state, State::Done, "{case}: {reply:?}");
            let result = reply.value.unwrap();
            if changes {
                // The next revision and the next event are this change's: none came twice.
                let doc = documents.next().await.unwrap().unwrap();
                assert_eq!(doc.value["tasks_in_hand"], value, "{case}");
                assert!(doc.revision > revision, "{case}");
                revision = doc.revision;
                let event = events.next().await.unwrap().unwrap();
                let body = event.message.as_ref().unwrap().body.clone();
                assert_eq!(body["revision"], revision.0, "{case}");
                assert_eq!(body["reason"], case);
                event.ack().await.unwrap();
                made += 1;
            }
            let state = if changes { "changed" } else { "unchanged" };
            assert_eq!(result, json!({"state":state,"revision":revision}), "{case}");
            let log = run(&operator, &["rules".into(), "log".into()], None).await;
            assert_eq!(log.unwrap().value.as_array().unwrap().len(), made, "{case}");
        }
    }
    let last = operator.doc_get(RULES).await.unwrap().unwrap();
    assert_eq!(last.revision, revision);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn hold_commands_and_review_history() {
    let layout = layout();
    let live = LaidOut::start(
        &layout,
        &[
            "rules",
            "operator",
            "scheduler",
            "bridge.host-a",
            "lander",
            "coordinator",
        ],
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
        let mut cmd = Command::new(program());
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
    assert_eq!(log[4]["keys"], json!(["dispatch_hold.2"]));
    let line = log[4]["line"].as_str().unwrap();
    assert!(line.contains(" rules unset dispatch_hold.2 "), "{line}");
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
    let cleared = run(&["rules", "show"])["revision"].clone();
    assert_eq!(run(&["hold", "clear", "--all"]), json!([]));
    assert_eq!(run(&["rules", "show"])["revision"], cleared);

    let lander = live.connect("lander", Arc::new(UtcClock)).await.unwrap();
    let coordinator = live
        .connect("coordinator", Arc::new(UtcClock))
        .await
        .unwrap();
    let first = example("rules/doc.rules.v2.examples/ok/review-2026-12-14");
    let second = example("rules/doc.rules.v2.examples/ok/review-2026-12-19");
    let set = |doc: &Value| {
        run(&[
            "rules",
            "set",
            "review",
            &doc["review"].to_string(),
            "--reason",
            "change policy",
        ])
    };
    let a = set(&first);
    let original = run(&["rules", "show"]);
    published(&lander, &a, &first).await;
    let b = set(&second);
    let previous = published(&coordinator, &b, &second).await;
    let n = a["revision"].to_string();
    let restored = run(&[
        "rules",
        "revert",
        &n,
        "--by",
        "owner",
        "--reason",
        "restore policy",
        "--thread",
        "q-1234abcd",
    ]);
    let event = published(&lander, &restored, &first).await;
    assert!(restored["revision"].as_u64().unwrap() > b["revision"].as_u64().unwrap());
    assert_eq!(event["reverted_to"], a["revision"]);
    assert_eq!(event["keys"], json!(["review"]));
    assert_eq!(event["by"], "owner");
    assert_eq!(event["reason"], "restore policy");
    assert_eq!(event["thread"], "q-1234abcd");
    assert_eq!(
        run(&["rules", "log"]).as_array().unwrap().last(),
        Some(&event)
    );
    assert_eq!(run(&["rules", "show", "--revision", &n]), original);

    // Model EVT retention by removing the notifications without changing
    // the rules bucket. A fresh reader can still check the current policy.
    let events = live.admin().get_stream("EVT").await.unwrap();
    events.purge().filter("evt.rules.changed").await.unwrap();
    let fresh = live.connect("lander", Arc::new(UtcClock)).await.unwrap();
    let rev = restored["revision"].as_u64().unwrap();
    assert!(
        fresh
            .fetch(&format!("rules-rev-{rev}"))
            .await
            .unwrap()
            .is_none()
    );
    let args = ["rules".into(), "show".into()];
    let checked = hgl_ai_rules::command::run(&fresh, &args, None)
        .await
        .unwrap();
    assert_eq!(checked.value["revision"], rev);
    assert_eq!(checked.value["document"], original["document"]);

    // Each case damages just one part of the retained evidence.
    let writer = live.connect("rules", Arc::new(UtcClock)).await.unwrap();
    let key = hgl_ai_rules::runbook::revision_key(rev);
    let archive = writer.doc_get(&key).await.unwrap().unwrap();
    let mut revision = archive.revision;
    for defect in ["by", "line", "request", "document"] {
        let mut damaged = archive.value.clone();
        match defect {
            "by" => {
                damaged["event"].as_object_mut().unwrap().remove("by");
            }
            "line" => damaged["event"]["line"] = previous["line"].clone(),
            "request" => {
                assert!(
                    damaged["event"]
                        .as_object_mut()
                        .unwrap()
                        .remove("request")
                        .is_some()
                );
            }
            _ => damaged["document"]["review"] = second["review"].clone(),
        }
        revision = writer.doc_update(&key, damaged, revision).await.unwrap();
        assert!(
            hgl_ai_rules::command::run(&fresh, &args, None)
                .await
                .is_err(),
            "{defect}"
        );
    }
    writer.doc_delete(&key, revision).await.unwrap();
    assert!(
        hgl_ai_rules::command::run(&coordinator, &args, None)
            .await
            .is_err()
    );
}

/// The program in a turn has the relay alone: no host file and no credential.
#[tokio::test]
async fn a_command_in_a_turn_goes_by_the_relay_and_serve_does_not() {
    let live = LaidOut::start(&layout(), &["rules", "bridge.host-a"]).await;
    let writer = live.connect("rules", Arc::new(UtcClock)).await.unwrap();
    let service = hgl_ai_rules::start(Arc::new(writer)).await.unwrap();
    let bridge = live
        .connect("bridge.host-a", Arc::new(UtcClock))
        .await
        .unwrap();
    let sends = [("req.rules.set", 1)];
    let relay = PlayedRelay::serve(Arc::new(bridge), "control", "controller", &sends)
        .await
        .unwrap();
    let dir = OwnedDir::new("rules-turn").unwrap();
    let run = async |args: &[&str]| {
        let mut cmd = Command::new(program());
        cmd.env("HGL_AI_HOST_FILE", dir.path().join("none"))
            .envs(relay.env())
            .arg("--json")
            .args(args);
        // The relay is served on this test's own thread.
        tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap()
    };
    let value = async |args: &[&str]| -> Value {
        let out = run(args).await;
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {err}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let first = value(&["rules", "show"]).await["revision"].to_string();
    let cap = ["rules", "set", "tasks_in_hand", "7", "--reason", "busy"];
    value(&cap).await;
    let set = ["hold", "set", "--all", "--reason", "disk", "--by", "owner"];
    let hold = value(&set).await;
    assert_eq!(hold["by"], "control");
    assert_eq!(value(&["hold", "list"]).await["holds"], json!([hold]));
    assert_eq!(value(&["hold", "clear", "1"]).await, json!([hold]));
    value(&["rules", "revert", &first, "--reason", "calm"]).await;
    let log = value(&["rules", "log"]).await;
    let log = log.as_array().unwrap();
    assert!(log.len() >= 4, "{log:?}");
    assert!(log[log.len() - 4..].iter().all(|e| e["by"] == "control"));

    // The service asks for its own settings, and gives the relay nothing.
    let before = relay.exchanges().len();
    let out = run(&["serve"]).await;
    assert!(!out.status.success());
    assert_eq!(relay.exchanges().len(), before);
    service.stop().await.unwrap();
}

/// The coordinator reads each change of one repository from a service that stays up.
#[tokio::test]
async fn group_conflict_changes_on_a_running_service() {
    use hgl_ai_rules::{RULES, command::run, start};
    let live = LaidOut::start(&layout(), &["rules", "operator", "coordinator"]).await;
    let writer = live.connect("rules", Arc::new(UtcClock)).await.unwrap();
    let service = start(Arc::new(writer)).await.unwrap();
    let operator = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
    let reader = live
        .connect("coordinator", Arc::new(UtcClock))
        .await
        .unwrap();
    let ask = async |key: &str, value: Value| {
        let body = json!({"key":key,"value":value,"by":"op","reason":"adjust"});
        run(&operator, &["rules".into(), "set".into()], Some(&body)).await
    };
    let key = "lander.group_conflict.demo";
    let batch = json!({"demo":5});
    ask("lander.batch.demo", json!(5)).await.unwrap();
    for mode in ["wait", "turn", "wait", "turn"] {
        let reply = ask(key, json!(mode)).await.unwrap();
        assert_eq!(reply.value["state"], "changed");
        let doc = reader.doc_get(RULES).await.unwrap().unwrap();
        assert_eq!(reply.value["revision"], doc.revision.0);
        let both = json!({"batch":batch,"group_conflict":{"demo":mode}});
        assert_eq!(doc.value["lander"], both);
    }
    let before = reader.doc_get(RULES).await.unwrap().unwrap();
    for (key, value, why) in [
        (key, json!("later"), "group_conflict wait or turn"),
        (
            "lander.group_conflict.a=b",
            json!("turn"),
            "invalid repository in lander.group_conflict",
        ),
    ] {
        let Err(err) = ask(key, value).await else {
            panic!("accepted {key}");
        };
        assert!(format!("{err:#}").contains(why), "{err:#}");
        assert_eq!(reader.doc_get(RULES).await.unwrap().unwrap(), before);
    }
    let cleared = ask(key, Value::Null).await.unwrap();
    assert_eq!(cleared.value["state"], "changed");
    let doc = reader.doc_get(RULES).await.unwrap().unwrap();
    assert_eq!(doc.value["lander"]["batch"], batch);
    assert!(doc.value["lander"]["group_conflict"].get("demo").is_none());
    service.stop().await.unwrap();
}

#[tokio::test]
async fn show_sections_and_diff_revisions() {
    let layout = layout();
    let live = LaidOut::start(&layout, &["rules", "operator"]).await;
    let dir = OwnedDir::new("rules-show-diff").unwrap();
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
        let mut cmd = Command::new(program());
        cmd.env("HGL_AI_HOST_FILE", dir.path().join(who));
        cmd
    };
    let op = live.connect("operator", Arc::new(UtcClock)).await.unwrap();
    let mut up = op
        .consume("rules-show-diff", &["evt.rules.up".into()])
        .await
        .unwrap();
    let _daemon = Daemon(binary("rules").arg("serve").spawn().unwrap());
    let started = up.next().await.unwrap().unwrap();
    started.ack().await.unwrap();

    let run_json = |args: &[&str]| -> Value {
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
    let run_text = |args: &[&str]| -> String {
        let out = binary("operator").args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {} {}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let initial = run_json(&["rules", "show"]);
    let rev1 = initial["revision"].to_string();
    let empty_repos = run_text(&["rules", "show", "repos"]);
    assert_eq!(empty_repos.trim(), "no repositories");
    let limits = run_text(&["rules", "show", "limits"]);
    assert!(limits.contains("turn_timeout: 2h"), "{limits}");

    let rev2_doc = run_json(&[
        "rules",
        "set",
        "repos",
        r#"["hgl-ai","hgl-compiler"]"#,
        "--reason",
        "add repos",
    ]);
    let rev2 = rev2_doc["revision"].to_string();
    run_json(&[
        "rules",
        "set",
        "ways.short",
        r#"{"text":"Short. token=cli12345","roles":["all"]}"#,
        "--reason",
        "add way",
    ]);
    let mut updated_limits = initial["document"]["stall_limits"].clone();
    updated_limits["turn_timeout"] = json!("3h");
    let updated_limits = updated_limits.to_string();
    run_json(&[
        "rules",
        "set",
        "stall_limits",
        &updated_limits,
        "--reason",
        "longer turn",
    ]);
    run_json(&["hold", "set", "--host", "host-a", "--reason", "check"]);

    let repos_text = run_text(&["rules", "show", "repos"]);
    assert_eq!(repos_text.trim(), "hgl-ai\nhgl-compiler");
    let repos_json = run_json(&["rules", "show", "repos"]);
    assert_eq!(repos_json["repos"], json!(["hgl-ai", "hgl-compiler"]));
    let old_repos = run_text(&["rules", "show", "repos", "--revision", &rev1]);
    assert_eq!(old_repos.trim(), "no repositories");
    let holds_text = run_text(&["rules", "show", "holds"]);
    assert!(
        holds_text.contains("every seat on host-a (except controller and deputy): check"),
        "{holds_text}"
    );
    assert_eq!(run_text(&["rules", "show", "deputy"]).trim(), "no deputy");

    // Diff against live revision by default, with redaction in both JSON and text.
    let diff_json = run_json(&["rules", "diff", &rev1]);
    assert_eq!(diff_json["from"], initial["revision"]);
    assert_eq!(
        diff_json["changed"],
        json!([{
            "key": "stall_limits.turn_timeout",
            "path": ["stall_limits", "turn_timeout"],
            "from": "2h",
            "to": "3h"
        }])
    );
    let diff_json_str = diff_json.to_string();
    assert!(!diff_json_str.contains("cli12345"), "{diff_json_str}");
    assert!(diff_json_str.contains("[redacted]"), "{diff_json_str}");

    let diff_text = run_text(&["rules", "diff", &rev1]);
    assert!(!diff_text.contains("cli12345"), "{diff_text}");
    assert!(diff_text.contains("+ repos:"), "{diff_text}");
    assert!(
        diff_text.contains("~ stall_limits.turn_timeout: \"2h\" -> \"3h\""),
        "{diff_text}"
    );

    // Explicit identical revision diff.
    let same = run_json(&["rules", "diff", &rev2, &rev2]);
    assert_eq!(same["added"], json!([]));
    assert_eq!(same["removed"], json!([]));
    assert_eq!(same["changed"], json!([]));
    let none = format!("no differences between revision {rev2} and revision {rev2}");
    assert_eq!(run_text(&["rules", "diff", &rev2, &rev2]).trim(), none);

    // Unknown revision fails cleanly.
    let bad = binary("operator")
        .args(["rules", "diff", "9999"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(stderr.contains("unknown rules revision"), "{stderr}");
}

// Public contracts only, under the consuming unit's own identity.
async fn published(reader: &dyn Hub, reply: &Value, fixture: &Value) -> Value {
    use hgl_ai_rules::RULES;
    let now = reader.doc_get(RULES).await.unwrap().unwrap();
    let n = now.revision;
    assert_eq!(reply["revision"], n.0);
    let event = reader
        .fetch(&format!("rules-rev-{n}"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.env.sender, "rules");
    assert_eq!(event.env.kind, "evt.rules.changed");
    assert_eq!(event.env.v, 1);
    assert_eq!(event.body["revision"], n.0);
    let kept = reader.doc_get_at(RULES, n).await.unwrap().unwrap();
    assert_eq!(kept.revision, n);
    assert_eq!(kept.value, now.value);
    assert_eq!(kept.value["review"], fixture["review"]);
    let shown = hgl_ai_rules::command::run(reader, &["rules".into(), "show".into()], None)
        .await
        .unwrap();
    assert_eq!(shown.value, json!({"revision":n,"document":now.value}));
    event.body
}
