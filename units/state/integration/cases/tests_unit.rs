/// The program as a caller with this environment runs it: exit code, output and error. Its
/// host file does not exist, so a run that reads it fails.
async fn program(env: &BTreeMap<OsString, OsString>, line: &[&str]) -> (i32, String, String) {
    use hgl_ai_kit::command::{parse, run_parsed};
    let mut line = args(line);
    line.extend(args(&["--host-file", "no-such-host-file.toml"]));
    let env = env.clone();
    // It has a runtime of its own, and the played relay answers on this one.
    let run = move || {
        let mut ctx = parse(&line, &mut std::io::empty()).unwrap();
        ctx.env = env;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let stdin = &mut std::io::empty();
        let code = run_parsed(&Program, &line, Ok(ctx), stdin, &mut out, &mut err);
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (code, text(out), text(err))
    };
    tokio::task::spawn_blocking(run).await.unwrap()
}

#[tokio::test]
async fn a_command_in_a_turn_reads_by_its_relay_and_sends_no_override() {
    use hgl_ai_kit::{Hub, command::EXIT_FAIL, testing::relay::PlayedRelay};
    let (bus, c) = context();
    bus.connect("rules")
        .doc_create("doc.rules.rules", json!({"queue_priority":["hgl-ai"]}))
        .await
        .unwrap();
    let p = Projector::default();
    for (seq, (id, name)) in (1..).zip([
        ("evt.forge.issue.v1", "labelled"),
        ("evt.bridge.host.v1", "host"),
        ("evt.bridge.seat.v1", "idle"),
        ("override-record.v1", "merge-done"),
    ]) {
        apply(&p, &c, example(id, name), seq).await;
    }
    let bridge = Arc::new(bus.connect("bridge.host-a"));
    let relay = PlayedRelay::serve(bridge, "seat-ctl", "controller", &[])
        .await
        .unwrap();
    let turn = relay.env();

    let lines: [&[&str]; 7] = [
        &["status"],
        &["status", "hgl-ai#2385"],
        &["status", "hosts"],
        &["status", "hosts", "--host", "host-a"],
        &["status", "seats"],
        &["status", "seats", "--host", "host-a"],
        &["state", "get", "task.hgl-ai.2385"],
    ];
    for line in lines {
        let hub = command::run(c.hub.as_ref(), &args(line)).await.unwrap();
        let asked = relay.exchanges().len();
        let (code, out, err) = program(&turn, line).await;
        assert_eq!((code, &*err), (0, ""), "{line:?}");
        assert_eq!(out, format!("{}\n", hub.text.trim_end()), "{line:?}");
        assert!(relay.exchanges().len() > asked, "{line:?}");
        let (code, out, err) = program(&turn, &[line, &["--json"]].concat()).await;
        assert_eq!((code, &*err), (0, ""), "{line:?}");
        let out: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out, hub.value, "{line:?}");
    }

    let rebuild = [
        "state",
        "override",
        "rebuild",
        "task.hgl-ai.2385",
        "--reason",
        "a bad row",
    ];
    let (code, out, err) = program(&turn, &rebuild).await;
    assert_eq!((code, &*out), (EXIT_FAIL, ""));
    assert!(err.contains("may not send req.state.override"), "{err}");
    assert!(!err.contains("unknown") && !err.contains("--id"), "{err}");
    let (code, out, _) = program(&turn, &[rebuild.as_slice(), &["--json"]].concat()).await;
    assert_eq!(code, EXIT_FAIL);
    let error: Value = serde_json::from_str(&out).unwrap();
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains("may not send req.state.override")
    );
    assert!(error.get("value").is_none(), "{error}");
    assert!(bus.stored().is_empty());

    // Without a relay the host file names the hub, and for the service always.
    let asked = relay.exchanges().len();
    for (env, line) in [(&BTreeMap::new(), "status"), (&turn, "serve")] {
        let (code, _, err) = program(env, &[line]).await;
        assert_eq!(code, EXIT_FAIL, "{line}");
        assert!(err.contains("no-such-host-file.toml"), "{line}: {err}");
    }
    assert_eq!(relay.exchanges().len(), asked);
}

#[tokio::test]
async fn status_seats_filters_by_host_and_role_handles_unreadable_and_masks_secrets() {
    use hgl_ai_kit::testing::relay::PlayedRelay;

    let (bus, c) = context();

    let empty = status(&c, &["seats"]).await.unwrap();
    assert_eq!(
        empty.value,
        json!({"seats": [], "unreadable": 0, "errors": []})
    );
    assert_eq!(
        empty.text,
        "SEAT HOST ROLE RUNTIME/MODEL STATE TURN WAIT\n0 seats (0 unreadable)\n"
    );

    let secret = format!("ghp_{}", "a1".repeat(12));
    let home = ["/", "home", "/alice/creds"].concat();
    let worker_impl = json!({
        "parts": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12},
        "role": "implementor",
        "host": "host-a",
        "runtime": "codex",
        "family": "gpt",
        "profile": "work",
        "model": "gpt-6.1-sol",
        "state": "busy",
        "task": {"repo": "demo", "issue": 12},
        "binding": {"number": 1, "host": "host-a", "account": "a1", "model": "gpt-6.1-sol"},
        "turn": {"started_at": "20261218T100000Z", "task": {"repo": "demo", "issue": 12}},
        "folded": {"id": "e1", "place": 1}
    });
    let worker_review = json!({
        "parts": {"kind": "worker", "role": "review", "repo": "demo", "issue": 12},
        "role": "reviewer",
        "host": "host-b",
        "runtime": "claude",
        "family": "claude",
        "model": "claude-opus-5-5",
        "state": "waiting",
        "task": {"repo": "demo", "issue": 12},
        "binding": {"number": 1, "host": "host-b", "account": "c1", "model": "claude-opus-5-5"},
        "turn": {
            "started_at": "20261218T100500Z",
            "task": {"repo": "demo", "issue": 12},
            "review": true
        },
        "held": {"id": 6, "reason": "kernel update", "queued": 1, "rules": 52},
        "waits": {
            "on": "build",
            "result": "not-run",
            "ask": "req-1",
            "build_id": "20261218-100600-abcdef",
            "builder": "b1",
            "since": "20261218T100600Z",
            "reason": "no builder"
        },
        "folded": {"id": "e2", "place": 2}
    });
    let control_triage = json!({
        "parts": {"kind": "control", "name": "triage"},
        "role": "triage",
        "host": "host-a",
        "runtime": "agy",
        "family": "gemini",
        "model": "gemini-4-neon",
        "state": "idle",
        "turn": {"started_at": "20261218T101000Z"},
        "folded": {"id": "e3", "place": 3}
    });
    let pin_worker = json!({
        "parts": {"kind": "worker", "role": "pin", "repo": "demo", "issue": 13},
        "role": "pin-updater",
        "host": "host-b",
        "state": "held",
        "task": {"repo": "demo", "issue": 13},
        "binding": {"number": 1, "host": "host-b"},
        "held": {"reason": format!("hold {secret} at {home}\nnext"), "queued": 1},
        "folded": {"id": "e4", "place": 4}
    });
    let legacy_seat = json!({
        "seat": "w3",
        "role": "reviewer",
        "host": "host-a",
        "runtime": "codex",
        "family": "gpt",
        "model": "gpt-6.1-sol",
        "state": "limited",
        "waits": {"on": "seat", "since": "20261218T101500Z", "detail": "account a: spent"},
        "folded": {"id": "e5", "place": 5}
    });
    let mut bad_role = worker_impl.clone();
    bad_role["parts"]["issue"] = json!(77);
    bad_role["task"]["issue"] = json!(77);
    bad_role["role"] = json!("reviewer");
    let mut bad_turn = control_triage.clone();
    bad_turn["parts"]["name"] = json!("bad");
    bad_turn["turn"] = json!({});
    let bad_key = legacy_seat.clone();

    store(&c, "seat.worker.impl.demo.12", worker_impl).await;
    store(&c, "seat.worker.review.demo.12", worker_review).await;
    store(&c, "seat.control.triage", control_triage).await;
    store(&c, "seat.worker.pin.demo.13", pin_worker).await;
    store(&c, "seat.w3", legacy_seat).await;
    store(&c, "seat.gone", json!({"withdrawn": true})).await;
    store(&c, "seat.bad-json", json!(123)).await;
    store(&c, "seat.worker.impl.demo.77", bad_role).await;
    store(&c, "seat.control.bad", bad_turn).await;
    store(&c, "seat.bad-key", bad_key).await;

    let all = status(&c, &["seats"]).await.unwrap();
    let ids = |v: &Value| -> Vec<String> {
        v["seats"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["seat"].as_str().unwrap().to_owned())
            .collect()
    };
    let expected_all = [
        "control.triage",
        "w3",
        "worker.impl.demo.12",
        "worker.pin.demo.13",
        "worker.review.demo.12",
    ];
    assert_eq!(ids(&all.value), expected_all);
    assert_eq!(all.value["unreadable"], 4);
    let err_keys: Vec<_> = all.value["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        err_keys,
        [
            "doc.state.seat.bad-json",
            "doc.state.seat.bad-key",
            "doc.state.seat.control.bad",
            "doc.state.seat.worker.impl.demo.77",
        ]
    );
    let all_text = &all.text;
    for row in [
        "control.triage host-a triage agy/gemini-4-neon idle inbox -\n",
        "w3 host-a reviewer codex/gpt-6.1-sol limited - seat (account a: spent)\n",
        "worker.impl.demo.12 host-a implementor codex@work/gpt-6.1-sol busy demo#12 -\n",
        "worker.review.demo.12 host-b reviewer claude/claude-opus-5-5 waiting \
         demo#12:review build:not-run (no builder); hold (kernel update)\n",
        "worker.pin.demo.13 host-b pin-updater - held - \
         hold (hold [redacted] at [redacted]\\nnext)\n",
        "\n5 seats (4 unreadable)\n",
    ] {
        assert!(all_text.contains(row), "{row:?}: {all_text}");
    }
    assert!(!all.text.contains(&secret) && !all.text.contains(&home));
    let json_text = all.value.to_string();
    assert!(!json_text.contains(&secret) && !json_text.contains(&home));
    assert!(json_text.contains("[redacted]"), "{json_text}");

    let cases: [(&[&str], &[&str]); 7] = [
        (
            &["seats", "--host", "host-a"],
            &["control.triage", "w3", "worker.impl.demo.12"],
        ),
        (
            &["seats", "--host", "host-b"],
            &["worker.pin.demo.13", "worker.review.demo.12"],
        ),
        (
            &["seats", "--role", "reviewer"],
            &["w3", "worker.review.demo.12"],
        ),
        (
            &["seats", "--role", "REVIEWER"],
            &["w3", "worker.review.demo.12"],
        ),
        (
            &["seats", "--host", "host-a", "--role", "reviewer"],
            &["w3"],
        ),
        (&["seats", "--role", "implementor", "--host", "host-b"], &[]),
        (&["seats", "--host", "missing-host"], &[]),
    ];
    for (opts, wanted) in cases {
        let shown = status(&c, opts).await.unwrap();
        assert_eq!(ids(&shown.value), wanted, "{opts:?}");
        assert_eq!(shown.value["unreadable"], 4, "{opts:?}");
        let word = if wanted.len() == 1 { "seat" } else { "seats" };
        let summary = format!("\n{} {word} (4 unreadable)\n", wanted.len());
        let text = &shown.text;
        assert!(text.contains(&summary), "{opts:?}: {text}");
    }

    // Verify full CLI `--json` stdout output on populated seat rows via relay.
    let bridge = Arc::new(bus.connect("bridge.host-a"));
    let relay = PlayedRelay::serve(bridge, "seat-ctl", "controller", &[])
        .await
        .unwrap();
    let cli = ["status", "seats", "--host", "host-a", "--json"];
    let (code, out, err) = program(&relay.env(), &cli).await;
    assert_eq!((code, &*err), (0, ""));
    let parsed: Value = serde_json::from_str(&out).unwrap();
    let host_a_ids = ["control.triage", "w3", "worker.impl.demo.12"];
    assert_eq!(ids(&parsed), host_a_ids);
    assert_eq!(parsed["unreadable"], 4);
}
