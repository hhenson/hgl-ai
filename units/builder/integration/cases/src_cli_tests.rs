use hgl_ai_kit::testing::relay::PlayedRelay;

/// hgl-ai#3219: `systemctl stop` sends it, and it must not end the builder at once.
#[cfg(feature = "integration")]
#[tokio::test]
async fn a_term_is_an_orderly_stop() {
    for number in [libc::SIGTERM, libc::SIGINT] {
        let mut stops = stops().unwrap();
        // SAFETY: raise has no memory-safety preconditions, and the signal is caught.
        assert_eq!(unsafe { libc::raise(number) }, 0);
        // It came before the wait, as during a start.
        assert_eq!(stops.next().await, Some(()));
    }
}

/// A hub with the builder's rights, and the relay of a controller's turn on it. The
/// relay would send an override, so that a refusal of one is the command's.
async fn turn() -> (
    hgl_ai_kit::hub::memory::MemoryHub,
    hgl_ai_kit::clock::ScriptedClock,
    PlayedRelay,
) {
    let (hub, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.rights(&crate::rights(false));
    hub.unit("bridge", "bridge", true);
    let sends = [
        ("req.builder.again", 2),
        ("req.builder.log", 1),
        ("req.builder.override", 2),
    ];
    let bridge = Arc::new(hub.connect("bridge.host-a"));
    let relay = PlayedRelay::serve(bridge, "desk", "controller", &sends)
        .await
        .unwrap();
    (hub, clock, relay)
}

/// hgl-ai#3674
#[tokio::test]
async fn a_command_in_a_turn_gives_the_output_of_the_hub() {
    use futures::StreamExt;
    let (hub, _, relay) = turn().await;
    let builder = hub.connect("builder");
    let op = hub.connect("operator");
    let row = json!({"v":1,"id":BUILT,"repo":"demo","unit":"demo","purpose":"ready",
        "host":"host-a","platform":"linux","arch":"x86_64","executor":"local",
        "status":"pass","started_at":"20261218T160000Z","log_dir":"","steps":[]});
    let name = format!("doc.builder.build.{BUILT}");
    builder.doc_create(&name, row).await.unwrap();
    let claim = json!({"host":"host-a","asked":{"event":{"body":{"unit":"release"}}}});
    let untaken = claim_doc("20261218-160000-7a6b5d");
    builder.doc_create(&untaken, claim).await.unwrap();
    for args in [
        &["status", BUILT][..],
        &["list"],
        &["list", "demo"],
        &["speed"],
    ] {
        let rest: Vec<_> = args[1..].iter().map(|a| a.to_string()).collect();
        let on_hub = client(&op, args[0], &rest, None).await.unwrap();
        assert_eq!(command(relay.env(), args).await.unwrap(), on_hub);
    }

    let mut requests = builder.requests("builder").await.unwrap();
    let mut answer = async |value: Value| {
        let d = requests.next().await.unwrap().unwrap();
        let m = d.message.clone().unwrap();
        let body = json!({"id":m.env.id,"state":"done","value":value});
        builder.answer(&m, body).await.unwrap();
        d.ack().await.unwrap();
        m
    };
    let log = json!({"data":STANDARD.encode("a line of the log\n")});
    for (args, value, text) in [
        (
            &["log", BUILT, "--step", "check"][..],
            log,
            "a line of the log\n",
        ),
        (
            &["again", BUILT][..],
            json!({"id":"20261218-160000-7a6b5e"}),
            "20261218-160000-7a6b5e",
        ),
    ] {
        let rest: Vec<_> = args[1..].iter().map(|a| a.to_string()).collect();
        let asked = client(&op, args[0], &rest, None);
        let (on_hub, first) = tokio::join!(asked, answer(value.clone()));
        let (in_turn, second) = tokio::join!(command(relay.env(), args), answer(value));
        let on_hub = on_hub.unwrap();
        assert_eq!(on_hub.text, text);
        assert_eq!(in_turn.unwrap(), on_hub);
        assert_eq!(second.body, first.body);
        assert_eq!(second.env.v, first.env.v);
        assert_eq!(second.env.seat.as_deref(), Some("desk"));
    }
}

/// hgl-ai#5506
#[tokio::test]
async fn list_renders_a_table_without_json_and_preserves_json_array() {
    let (hub, _, relay) = turn().await;
    let builder = hub.connect("builder");
    let run = async |args: &[&str]| {
        let raw: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let env = relay.env();
        tokio::task::spawn_blocking(move || {
            let mut stdin: &[u8] = &[];
            let mut ctx = hgl_ai_kit::command::parse(&raw, &mut stdin).unwrap();
            ctx.host_file = Some("no-such-host-file.toml".into());
            ctx.env = env;
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = hgl_ai_kit::command::run_parsed(
                &Build,
                &raw,
                Ok(ctx),
                &mut stdin,
                &mut out,
                &mut err,
            );
            let out = String::from_utf8(out).unwrap();
            let err = String::from_utf8(err).unwrap();
            (code, out, err)
        })
        .await
        .unwrap()
    };
    let (code, out, err) = run(&["build", "list"]).await;
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(out.trim(), "no matching builds");
    let (code, out, err) = run(&["build", "list", "--json"]).await;
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), json!([]));

    let first = "20261218-160000-7a6b5c";
    let second = "20261218-160001-7a6b5d";
    let third = "20261218-160002-7a6b5e";
    builder
        .doc_create(
            &format!("doc.builder.build.{first}"),
            json!({"v":1,"id":first,"repo":"demo","unit":"builder","purpose":"ready",
                "host":"host-a","platform":"linux","arch":"x86_64","executor":"local",
                "status":"pass","started_at":"20261218T160000Z","log_dir":"","steps":[],
                "files":{"unit.toml":""}}),
        )
        .await
        .unwrap();
    builder
        .doc_create(
            &format!("doc.builder.build.{second}"),
            json!({"v":1,"id":second,"repo":"hgl-ai","unit":"kit","purpose":"gate",
                "host":"host-b","platform":"macos","arch":"aarch64","executor":"local",
                "status":"fail","started_at":"20261218T160001Z","log_dir":"","steps":[]}),
        )
        .await
        .unwrap();
    builder
        .doc_create(
            &claim_doc(third),
            json!({"host":"host-a","asked":{"event":{"body":{
                "repo":"demo","unit":"release","platform":"linux"}}}}),
        )
        .await
        .unwrap();

    let (code, out, err) = run(&["build", "list", "--limit", "3"]).await;
    assert_eq!((code, err.as_str()), (0, ""));
    assert!(!out.trim_start().starts_with('['), "{out}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 4, "{out}");
    let host_col = lines[0].find("HOST").unwrap();
    let purpose_col = lines[0].find("PURPOSE").unwrap();
    let started_col = lines[0].find("STARTED").unwrap();
    assert!(lines[1].starts_with(third), "{out}");
    assert_eq!(&lines[1][started_col..], "-", "{out}");
    assert!(lines[2].starts_with(second), "{out}");
    assert_eq!(lines[2].find("host-b"), Some(host_col), "{out}");
    assert_eq!(lines[2].find("gate"), Some(purpose_col), "{out}");
    assert!(lines[3].starts_with(first), "{out}");
    assert_eq!(lines[3].find("ready"), Some(purpose_col), "{out}");
    assert_eq!(
        lines[3].find("20261218T160000Z"),
        Some(started_col),
        "{out}"
    );

    let (code, out, err) = run(&["build", "list", "--limit", "3", "--json"]).await;
    assert_eq!((code, err.as_str()), (0, ""));
    let parsed: Value = serde_json::from_str(&out).unwrap();
    let rows = parsed.as_array().unwrap();
    let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, [third, second, first]);
    assert!(rows.iter().all(|r| r["files"].is_null()));

    let (code, out, err) = run(&["build", "list", "--host", "host-z"]).await;
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(out.trim(), "no matching builds");
    let (code, out, err) = run(&["build", "list", "--host", "host-z", "--json"]).await;
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), json!([]));
}

/// hgl-ai#5451: text table by default, preserved JSON shape under `--json`.
#[tokio::test]
async fn speed_and_resources_distinguish_text_and_json_output() {
    use hgl_ai_kit::command;

    let (hub, _, relay) = turn().await;
    let builder = hub.connect("builder");
    let build_row = json!({
        "v": 1, "id": BUILT, "repo": "demo", "unit": "demo", "purpose": "ready",
        "host": "host-a", "platform": "linux", "arch": "x86_64", "executor": "local",
        "status": "pass", "started_at": "20261218T160000Z", "wall_ms": 2500,
        "log_dir": "", "steps": []
    });
    builder
        .doc_create(&format!("doc.builder.build.{BUILT}"), build_row)
        .await
        .unwrap();
    let res_row: Value = serde_json::from_str(include_str!(
        "../../../../contracts/builder/doc.builder.resources.v1.examples/ok/in-force.json"
    ))
    .unwrap();
    builder
        .doc_create(&format!("{IN_FORCE}build-2"), res_row.clone())
        .await
        .unwrap();

    let run = async |args: &[&str]| {
        let env = relay.env();
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        tokio::task::spawn_blocking(move || {
            let mut ctx = command::parse(&args, &mut std::io::empty()).unwrap();
            ctx.host_file = Some("no-such-host-file.toml".into());
            ctx.env = env;
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = command::run_parsed(
                &Build,
                &args,
                Ok(ctx),
                &mut std::io::empty(),
                &mut out,
                &mut err,
            );
            (
                code,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        })
        .await
        .unwrap()
    };

    let (code, text, err) = run(&["build", "speed"]).await;
    assert_eq!(code, command::EXIT_OK, "{err}");
    assert!(text.starts_with("GROUP"), "{text}");
    assert!(text.contains("demo/demo/linux-x86_64"), "{text}");
    assert!(text.contains("2.5s"), "{text}");
    assert!(serde_json::from_str::<Value>(&text).is_err());

    let (code, raw, err) = run(&["build", "speed", "--json"]).await;
    assert_eq!(code, command::EXIT_OK, "{err}");
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        parsed,
        json!({
            "demo/demo/linux-x86_64": {
                "count": 1, "median_ms": 2500.0, "p90_ms": 2500, "hosts": ["host-a"]
            }
        })
    );

    let (code, text, err) = run(&["builder", "resources"]).await;
    assert_eq!(code, command::EXIT_OK, "{err}");
    assert!(text.starts_with("HOST"), "{text}");
    assert!(text.contains("build-2"), "{text}");
    assert!(text.contains("116G"), "{text}");
    assert!(serde_json::from_str::<Value>(&text).is_err());

    let (code, raw, err) = run(&["builder", "resources", "--json"]).await;
    assert_eq!(code, command::EXIT_OK, "{err}");
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed, json!([res_row]));

    let (code, out, err) = run(&["build", "speed", "--bogus"]).await;
    assert_eq!(code, command::EXIT_USAGE);
    assert!(out.is_empty());
    assert!(err.contains("unknown option --bogus"), "{err}");

    let (code, out, err) = run(&["builder", "resources", "--bogus"]).await;
    assert_eq!(code, command::EXIT_USAGE);
    assert!(out.is_empty());
    assert!(err.contains("builder resources [HOST]"), "{err}");
}

/// hgl-ai#4390: the bridge refuses a turn the builder's control record.
#[tokio::test]
async fn a_status_in_a_turn_reads_the_build_alone() {
    let (hub, _, relay) = turn().await;
    hub.reads("bridge", &["doc.builder.build.>".to_owned()]);
    let builder = hub.connect("builder");
    let control = "doc.builder.control.host-a";
    let drained = json!({"state":"draining"});
    builder.doc_create(control, drained).await.unwrap();
    let name = format!("doc.builder.build.{BUILT}");
    for (status, way) in [("queued", "end"), ("pass", "fresh")] {
        let row = json!({"id":BUILT,"host":"host-a","status":status});
        crate::service::replace(&builder, &name, row).await.unwrap();
        let shown = command(relay.env(), &["status", BUILT]).await.unwrap();
        assert_eq!(shown.value["status"], status);
        let want = format!("hgl-ai build override {way} {BUILT} --reason TEXT");
        assert_eq!(shown.value["way_out"], want);
    }
    assert!(hub.refused_reads().is_empty());
    // The control: the relay's bridge has no right to it.
    assert!(hub.connect("bridge.host-a").doc_get(control).await.is_err());
}

/// hgl-ai#3674
#[tokio::test]
async fn an_again_in_a_turn_with_no_answer_names_its_id() {
    let (hub, clock, relay) = turn().await;
    let late = async {
        hub.until(|h| !h.stored().is_empty()).await;
        clock.advance(chrono::Duration::seconds(61));
    };
    let (done, ()) = tokio::join!(command(relay.env(), &["again", BUILT]), late);
    let id = hub.stored()[0].decode().unwrap().env.id;
    let why = done.unwrap_err().to_string();
    assert_eq!(why, format!("outcome unknown for {id}"));
}

/// hgl-ai#3674
#[tokio::test]
async fn an_override_in_a_turn_is_not_sent() {
    let (hub, _, relay) = turn().await;
    let args = [
        "override",
        "tree-remove",
        "host-b=demo=12",
        "--reason",
        "done",
    ];
    let why = command(relay.env(), &args).await.unwrap_err().to_string();
    assert!(why.contains("to the host host-b"), "{why}");
    assert!(relay.exchanges().is_empty());
    assert!(hub.stored().is_empty());
}

/// hgl-ai#3132
#[cfg(feature = "integration")]
#[tokio::test]
async fn each_start_gives_the_boot_of_the_host() {
    let hub = hgl_ai_kit::hub::memory::MemoryHub::new(Arc::new(UtcClock));
    hub.rights(&crate::rights(true));
    let root = tempfile::tempdir().unwrap();
    let builder = Arc::new(hub.connect("builder.host-a"));
    let ups = |hub: &hgl_ai_kit::hub::memory::MemoryHub| {
        let mut stored = hub.stored();
        stored.retain(|s| s.subject == "evt.builder.up");
        stored
    };
    // The system can correct the time of its boot between two reads.
    let mut boots = vec![way::boot().unwrap()];
    for start in 1..=2 {
        let mut cfg = host_a(root.path());
        cfg.script = None;
        let service = serve(builder.clone(), cfg, stream::pending());
        let stop = async {
            hub.until(|h| ups(h).len() == start).await;
            control(builder.as_ref(), "host-a", "handover")
                .await
                .unwrap();
        };
        tokio::join!(service, stop).0.unwrap();
        boots.push(way::boot().unwrap());
    }
    for up in ups(&hub) {
        let body = up.decode().unwrap().body;
        let boot = hgl_ai_kit::clock::parse_stamp(body["boot"].as_str().unwrap()).unwrap();
        assert!(boots.contains(&boot), "{boot} is not of {boots:?}");
    }
}

/// hgl-ai#5257: a tree list that takes 5 minutes on virtual time reports starting
/// health at once, takes no work until it ends, and does not fail the start.
#[cfg(feature = "integration")]
#[tokio::test]
async fn a_five_minute_tree_list_reports_starting_health_and_takes_work_after() {
    use hgl_ai_kit::hub::memory::Ev;
    use std::io::{BufRead as _, Write as _};
    use std::os::unix::fs::PermissionsExt as _;

    let (hub, clock) = hub();
    hub.only("req.builder.health", &["operator"]);
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let [listed_path, release_path] = ["listed", "release"].map(|name| {
        let path = dir.join(name);
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());
        path
    });
    // Hold both ends open so a child script never blocks on open if the test ends early.
    let [_hold_listed, mut release] = [&listed_path, &release_path].map(|path| {
        std::fs::File::options()
            .read(true)
            .write(true)
            .open(path)
            .unwrap()
    });

    let tree = dir.join("tree");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = list ]; then\n\
           if mkdir '{}' 2>/dev/null; then\n\
             printf 'listed\\n' > '{}'\n\
             read -r _ < '{}'\n\
           fi\n\
           printf '[]\\n'\n\
           exit 0\n\
         fi\n\
         printf '{{\"error\":\"stub\"}}\\n'\n\
         exit 1\n",
        dir.join("listed-once").display(),
        listed_path.display(),
        release_path.display(),
    );
    std::fs::write(&tree, script).unwrap();
    std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = host_a(&dir.join("service"));
    cfg.script = None;
    cfg.tree = tree;
    let builder = Arc::new(hub.connect("builder.host-a"));
    let sign_doc = "doc.builder.sign.host-a";
    // Pre-existing queued build on an active host must not start until `tree list` ends.
    let queued_id = "20261218-163500-4c2a18";
    let queued_doc = format!("doc.builder.build.{queued_id}");
    let queued_row = json!({
        "v": 1,
        "id": queued_id,
        "repo": "demo",
        "unit": "demo",
        "purpose": "artifact",
        "host": "host-a",
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "executor": "local",
        "status": "queued",
        "head": "1".repeat(40),
        "started_at": "20261218T163500Z",
        "log_dir": "",
        "steps": [],
        "asked": {
            "request": {
                "env": {"id": "ask-queued"},
                "body": {
                    "id": queued_id,
                    "repo": "demo",
                    "unit": "demo",
                    "purpose": "artifact",
                    "head": "1".repeat(40),
                },
            },
        },
    });
    builder.doc_create(&queued_doc, queued_row).await.unwrap();
    let operator = hub.connect("operator");
    let (stop, stops) = futures::channel::mpsc::unbounded();
    let mut served = std::pin::pin!(serve(builder.clone(), cfg, stops));

    let listed = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        let mut file = std::io::BufReader::new(std::fs::File::open(listed_path).unwrap());
        file.read_line(&mut line).unwrap();
        line
    });
    tokio::select! {
        ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
        line = listed => assert_eq!(line.unwrap(), "listed\n"),
    }

    let health = async || {
        let draft = Draft::new("req.builder.health", json!({})).host("host-a");
        let guard = std::time::Duration::from_secs(10);
        let until = operator.clock().now() + chrono::Duration::seconds(90);
        let asked = operator.request(draft, until);
        // test-sleeps: exception: hang guard around health reply while tree list blocks in spawn_blocking
        let answer = tokio::time::timeout(guard, asked)
            .await
            .expect("builder gave no health report while tree list was blocked")
            .unwrap();
        let Answer::Reply(reply) = answer else {
            panic!("builder gave no health report within 90s");
        };
        let (_, reply) = Reply::of(&reply.body).unwrap();
        assert_eq!(reply.state, State::Done, "{reply:?}");
        reply.value.unwrap()
    };
    let is_starting = |report: &Value| {
        let checks = report["checks"].as_array().unwrap();
        assert!(
            checks.iter().all(
                |c| c["level"] == "ok" || (c["level"] == "warn" && c["name"] == "builder work")
            ),
            "{report}"
        );
        let starting =
            |c: &Value| c["name"] == "starting" && c["detail"] == "reads the working copies";
        checks.iter().any(starting)
    };

    // Health is reported before `tree list` ends; no sign is written and queued work waits.
    let report = tokio::select! {
        ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
        report = health() => report,
    };
    assert!(is_starting(&report), "{report}");
    assert!(builder.doc_get(sign_doc).await.unwrap().is_none());
    let queued = builder.doc_get(&queued_doc).await.unwrap().unwrap();
    assert_eq!(queued.value["status"], "queued", "{}", queued.value);

    // Work sent while `tree list` runs is returned and not admitted.
    let build_id = "20261218-163500-4c2a19";
    let build_doc = format!("doc.builder.build.{build_id}");
    let until = operator.clock().now() + chrono::Duration::minutes(10);
    let ask = Draft::new(
        "req.builder.run",
        json!({
            "id": build_id,
            "repo": "demo",
            "head": "1".repeat(40),
            "purpose": "artifact",
            "unit": "demo",
            "cold": true,
            "measurement": false,
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        }),
    )
    .v(2)
    .host("host-a");
    let asker = operator.clone();
    let asked = tokio::spawn(async move { asker.request(ask, until).await });
    let sent = |h: &hgl_ai_kit::hub::memory::MemoryHub| {
        let mut stored = h.stored().into_iter();
        stored.find(|s| s.decode().is_ok_and(|m| m.env.kind == "req.builder.run"))
    };
    tokio::select! {
        ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
        () = hub.until(|h| sent(h).is_some()) => {}
    }
    let place = sent(&hub).unwrap().place;
    let wait = std::time::Duration::from_secs(2);
    tokio::select! {
        ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
        () = hub.until(|h| h.events(&place).len() == 1) => {}
    }
    assert_eq!(hub.events(&place), [Ev::Nak(wait)]);
    assert!(builder.doc_get(&build_doc).await.unwrap().is_none());

    // Five virtual minutes pass while `tree list` is still running: start does not fail,
    // health still reports starting, queued work still waits, and new work is returned.
    clock.advance(chrono::Duration::minutes(5));
    tokio::select! {
        ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
        () = hub.until(|h| h.events(&place).len() == 2) => {}
    }
    assert_eq!(hub.events(&place), [Ev::Nak(wait), Ev::Nak(wait)]);
    assert!(builder.doc_get(&build_doc).await.unwrap().is_none());
    assert!(builder.doc_get(sign_doc).await.unwrap().is_none());
    let queued = builder.doc_get(&queued_doc).await.unwrap().unwrap();
    assert_eq!(queued.value["status"], "queued", "{}", queued.value);
    let report = tokio::select! {
        ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
        report = health() => report,
    };
    assert!(is_starting(&report), "{report}");

    // Once `tree list` finishes, health switches to `executor`, queued work starts, and
    // incoming work is accepted.
    let mut signs = builder.doc_watch(sign_doc).await.unwrap();
    let mut watch = builder.doc_watch(&queued_doc).await.unwrap();
    release.write_all(b"go\n").unwrap();
    tokio::select! {
        ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
        sign = signs.next() => { sign.unwrap().unwrap(); }
    }
    let report = tokio::select! {
        ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
        report = health() => report,
    };
    assert!(!is_starting(&report), "{report}");
    let checks = report["checks"].as_array().unwrap();
    let is_executor =
        |c: &Value| c["name"] == "executor" && c["level"] == "ok" && c["detail"] == "host-a";
    assert!(checks.iter().any(is_executor), "{report}");
    let started =
        async { while watch.next().await.unwrap().unwrap().value["status"] == "queued" {} };
    tokio::select! {
        ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
        () = started => {}
    }

    clock.advance(chrono::Duration::seconds(2));
    let answer = tokio::select! {
        ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
        answer = asked => answer.unwrap().unwrap(),
    };
    let Answer::Reply(reply) = answer else {
        panic!("expected reply after startup: {answer:?}");
    };
    let (_, reply) = Reply::of(&reply.body).unwrap();
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    assert_eq!(reply.value, Some(json!({"id": build_id})));
    assert!(builder.doc_get(&build_doc).await.unwrap().is_some());

    stop.unbounded_send(()).unwrap();
    served.await.unwrap();
}

/// hgl-ai#5576: `build status` renders a human-readable summary without `--json` and
/// preserves the raw JSON record byte-for-byte under `--json`.
#[tokio::test]
async fn status_renders_human_summary_without_json_and_preserves_json_output() {
    use hgl_ai_kit::command;

    let (hub, _, relay) = turn().await;
    let builder = hub.connect("builder");
    let run = async |args: &[&str]| {
        let env = relay.env();
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        tokio::task::spawn_blocking(move || {
            let mut ctx = command::parse(&args, &mut std::io::empty()).unwrap();
            ctx.host_file = Some("no-such-host-file.toml".into());
            ctx.env = env;
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = command::run_parsed(
                &Build,
                &args,
                Ok(ctx),
                &mut std::io::empty(),
                &mut out,
                &mut err,
            );
            (
                code,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        })
        .await
        .unwrap()
    };

    let cases = [
        (
            "20261218-160100-000001",
            json!({
                "v": 1, "id": "20261218-160100-000001", "repo": "hgl-ai", "unit": "builder",
                "purpose": "artifact", "host": "host-a", "platform": "linux", "arch": "x86_64",
                "executor": "local", "status": "queued", "queue_position": 1,
                "head": "1".repeat(40), "base_sha": "2".repeat(40),
                "reason": "waiting for checkout", "started_at": "20261218T160100Z",
                "log_dir": "", "steps": []
            }),
            "QUEUED",
            Some("hgl-ai build override end 20261218-160100-000001 --reason TEXT"),
        ),
        (
            "20261218-160100-000002",
            json!({
                "v": 1, "id": "20261218-160100-000002", "repo": "hgl-ai", "unit": "builder",
                "purpose": "gate", "host": "host-a", "platform": "macos", "arch": "aarch64",
                "executor": "local", "status": "running", "total_steps": 3,
                "head": "3".repeat(40), "base_sha": "4".repeat(40),
                "started_at": "20261218T160100Z", "log_dir": "",
                "steps": [
                    {"name": "fmt", "status": "pass", "wall_ms": 500},
                    {"name": "compile", "status": "running", "wall_ms": 15_000}
                ]
            }),
            "RUNNING",
            Some("hgl-ai build override end 20261218-160100-000002 --reason TEXT"),
        ),
        (
            "20261218-160100-000003",
            json!({
                "v": 1, "id": "20261218-160100-000003", "repo": "hgl-ai", "unit": "builder",
                "purpose": "ready", "host": "host-a", "platform": "linux", "arch": "x86_64",
                "executor": "local", "status": "pass", "wall_ms": 12_000,
                "head": "5".repeat(40), "base_sha": "6".repeat(40),
                "started_at": "20261218T160100Z", "log_dir": "",
                "steps": [{"name": "compile", "status": "pass", "wall_ms": 12_000}],
                "files": {"units/builder/unit.toml": "name = \"builder\""}
            }),
            "PASS",
            Some("hgl-ai build override fresh 20261218-160100-000003 --reason TEXT"),
        ),
        (
            "20261218-160100-000004",
            json!({
                "v": 1, "id": "20261218-160100-000004", "repo": "hgl-ai", "unit": "builder",
                "purpose": "iterate", "host": "host-a", "platform": "linux", "arch": "x86_64",
                "executor": "local", "status": "fail", "wall_ms": 8_000,
                "head": "7".repeat(40), "base_sha": "8".repeat(40),
                "started_at": "20261218T160100Z", "log_dir": "",
                "steps": [{"name": "clippy", "status": "fail", "exit": 101, "wall_ms": 8_000}]
            }),
            "FAIL",
            Some("hgl-ai build override fresh 20261218-160100-000004 --reason TEXT"),
        ),
        (
            "20261218-160100-000005",
            json!({
                "v": 1, "id": "20261218-160100-000005", "repo": "hgl-ai", "unit": "builder",
                "purpose": "ready", "host": "host-a", "platform": "linux", "arch": "x86_64",
                "executor": "local", "status": "not-run", "not_run_cause": "invalid-request",
                "reason": "unknown step bogus", "head": "9".repeat(40),
                "started_at": "20261218T160100Z", "log_dir": "", "steps": []
            }),
            "NOT-RUN (invalid-request)",
            None,
        ),
        (
            "20261218-160100-000006",
            json!({
                "v": 1, "id": "20261218-160100-000006", "repo": "hgl-ai", "unit": "builder",
                "purpose": "ready", "host": "host-a", "platform": "linux", "arch": "x86_64",
                "executor": "local", "status": "not-run",
                "reason": "builder offline", "head": "a".repeat(40),
                "started_at": "20261218T160100Z", "log_dir": "", "steps": []
            }),
            "NOT-RUN",
            Some("hgl-ai build again 20261218-160100-000006"),
        ),
    ];

    for (id, row, want_status, want_way) in cases {
        builder
            .doc_create(&format!("doc.builder.build.{id}"), row.clone())
            .await
            .unwrap();

        let (code, text, err) = run(&["build", "status", id]).await;
        assert_eq!(code, command::EXIT_OK, "{id}: {err}");
        assert!(
            serde_json::from_str::<Value>(&text).is_err(),
            "{id}: {text}"
        );
        assert!(
            text.starts_with(&format!("build {id}  {want_status}")),
            "{text}"
        );
        assert!(text.contains("repo:     hgl-ai\n"), "{text}");
        assert!(text.contains("unit:     builder\n"), "{text}");
        assert!(text.contains("host:     host-a\n"), "{text}");
        if let Some(head) = row["head"].as_str() {
            assert!(text.contains(&format!("commit:   {head}\n")), "{text}");
        }
        if let Some(base) = row["base_sha"].as_str() {
            assert!(text.contains(&format!("base:     {base}\n")), "{text}");
        }
        if want_status == "RUNNING" {
            assert!(text.contains("1 passed, 1 running, 1 pending"), "{text}");
            assert!(text.contains("  compile  running"), "{text}");
        }
        if want_status == "FAIL" {
            assert!(text.contains("  clippy  fail"), "{text}");
            assert!(text.contains("exit 101"), "{text}");
        }
        match want_way {
            Some(way) => assert!(text.contains(&format!("way_out:  {way}\n")), "{text}"),
            None => assert!(!text.contains("way_out:"), "{text}"),
        }

        let (code, raw, err) = run(&["build", "status", id, "--json"]).await;
        assert_eq!(code, command::EXIT_OK, "{id}: {err}");
        let mut expected = row;
        if let Some(way) = want_way {
            expected["way_out"] = json!(way);
        }
        assert_eq!(raw, format!("{expected}\n"), "{id}");
    }
}
