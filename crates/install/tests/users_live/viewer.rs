use super::*;

/// The console's page reads and watches the telemetry buckets as `viewer`, and can do
/// nothing else by subject: no write, no notes, no threads, no console state, no other
/// stream, and of `HGL_STATE` only the page's keys. (Writes through replies are not
/// enforced until hgl-ai#141.)
#[tokio::test]
async fn the_viewer_reads_the_telemetry_and_nothing_else() {
    let Some(hub) = Hub::start() else { return };
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let seat_bus = hub.bus("build-1").await;
    seat_bus.state_put("mode", "normal").await.unwrap();
    seat_bus
        .state_put("decisions.log", &format!("{SECRET} decision\n"))
        .await
        .unwrap();
    seat_bus
        .state_put("coord.alerts", &format!("{SECRET} alert\n"))
        .await
        .unwrap();
    let h = "a".repeat(40);
    hub.bus("lab1-builder")
        .await
        .state_put(
            "verdict.alpha.7.linux",
            &format!("{h} {h} pass {SECRET} lab1"),
        )
        .await
        .unwrap();
    seat_bus
        .send(&Note::new(seat("w1"), seat("w2"), Kind::Note, "hello"))
        .await
        .unwrap();
    hub.bus("console")
        .await
        .console_put("session.x", &serde_json::json!({"secret": 1}))
        .await
        .unwrap();
    let v = hub.bus("viewer").await;
    assert_eq!(v.who(), "hub user viewer (viewer)");

    // A key the page reads, by its subject (a direct get for the last value).
    assert_eq!(v.state_get("mode").await.unwrap().unwrap().value, "normal");
    // No other key: not by its subject, nor named in a request's body.
    seat_bus
        .state_put("power.private", &format!("{SECRET} reservation"))
        .await
        .unwrap();
    seat_bus.state_put("power", "[]").await.unwrap();
    assert_eq!(v.state_get("power").await.unwrap().unwrap().value, "[]");
    let raw = hub.viewer().await;
    let secret = "$KV.HGL_STATE.decisions.log";
    let mut asks: Vec<(String, serde_json::Value)> = [
        "decisions.log",
        "coord.alerts",
        "verdict.alpha.7.linux",
        "power.private",
    ]
    .iter()
    .map(|k| {
        (
            format!("$JS.API.DIRECT.GET.KV_HGL_STATE.$KV.HGL_STATE.{k}"),
            serde_json::json!({}),
        )
    })
    .collect();
    asks.extend(
        [
            (
                "$JS.API.DIRECT.GET.KV_HGL_STATE",
                serde_json::json!({"last_by_subj": secret}),
            ),
            (
                "$JS.API.STREAM.MSG.GET.KV_HGL_STATE",
                serde_json::json!({"last_by_subj": secret}),
            ),
            (
                "$JS.API.DIRECT.GET.KV_HGL_STATE",
                serde_json::json!({"seq": 2}),
            ),
        ]
        .map(|(subject, body)| (subject.to_string(), body)),
    );
    unanswered(&raw, asks).await;
    // The subject form names its key: a sequence in the body reads no other.
    for seq in 1..=6 {
        let r = ask(
            &raw,
            "$JS.API.DIRECT.GET.KV_HGL_STATE.$KV.HGL_STATE.mode",
            serde_json::json!({"seq": seq}),
        )
        .await;
        assert!(!r.unwrap_or_default().contains(SECRET), "seq {seq}");
    }

    // Consumers: only the filtered create form, on a key the page reads.
    let state = "KV_HGL_STATE";
    let d = |n: &str| format!("{}.probe.{n}", hgl_ai_proto::VIEWER_INBOX);
    let refused_creates = [
        // The bare, named and durable forms, which carry the filter in the body only.
        (
            format!("$JS.API.CONSUMER.CREATE.{state}"),
            consumer_body(state, None, None, &d("a"), Some(secret), &[]),
        ),
        (
            format!("$JS.API.CONSUMER.CREATE.{state}.b"),
            consumer_body(state, Some("b"), None, &d("b"), Some(secret), &[]),
        ),
        (
            format!("$JS.API.CONSUMER.DURABLE.CREATE.{state}.c"),
            consumer_body(state, None, Some("c"), &d("c"), Some(secret), &[]),
        ),
        (
            "$JS.API.CONSUMER.CREATE.KV_HGL_HOSTS".to_string(),
            consumer_body("KV_HGL_HOSTS", None, None, &d("h"), None, &[]),
        ),
        (
            "$JS.API.CONSUMER.DURABLE.CREATE.KV_HGL_HOSTS.h2".to_string(),
            consumer_body("KV_HGL_HOSTS", None, Some("h2"), &d("h2"), None, &[]),
        ),
        // The filtered form on a key the page does not read.
        (
            format!("$JS.API.CONSUMER.CREATE.{state}.e.{secret}"),
            consumer_body(state, Some("e"), None, &d("e"), Some(secret), &[]),
        ),
    ]
    .map(|(subject, body)| {
        let raw = &raw;
        async move { (consume(raw, &subject, body).await, subject) }
    });
    for ((answer, got), subject) in futures::future::join_all(refused_creates).await {
        assert_eq!((answer, got), (None, vec![]), "{subject}");
    }
    // The filtered form on a page key, with another filter in the body (or none): the
    // server holds the body to the subject's filter.
    let mismatched = [
        (Some(secret), vec![]),
        (None, vec![secret]),
        (None, vec!["$KV.HGL_STATE.prs", secret]),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (filter, filters))| {
        let name = format!("f{i}");
        let subject = format!("$JS.API.CONSUMER.CREATE.{state}.{name}.$KV.HGL_STATE.prs");
        let body = consumer_body(state, Some(&name), None, &d(&name), filter, &filters);
        let raw = &raw;
        async move { consume(raw, &subject, body).await }
    });
    for (answer, got) in futures::future::join_all(mismatched).await {
        let answer = answer.expect("the API answers");
        assert!(answer.contains("\"error\""), "{answer}");
        assert!(got.iter().all(|g| !g.contains(SECRET)), "{got:?}");
    }
    // A filter-less body takes the subject's filter, or is refused: no other key comes.
    let (_, got) = consume(
        &raw,
        &format!("$JS.API.CONSUMER.CREATE.{state}.f9.$KV.HGL_STATE.prs"),
        consumer_body(state, Some("f9"), None, &d("f9"), None, &[]),
    )
    .await;
    assert!(got.iter().all(|g| !g.contains(SECRET)), "{got:?}");
    // And a filtered create on a page key works: the value comes.
    let (answer, got) = consume(
        &raw,
        &format!("$JS.API.CONSUMER.CREATE.{state}.g.$KV.HGL_STATE.mode"),
        consumer_body(
            state,
            Some("g"),
            None,
            &d("g"),
            Some("$KV.HGL_STATE.mode"),
            &[],
        ),
    )
    .await;
    let answer = answer.expect("the API answers");
    assert!(!answer.contains("\"error\""), "{answer}");
    assert_eq!(got, vec!["normal".to_string()]);

    // No write by subject (through replies: hgl-ai#141).
    denied(v.state_put("mode", "drain").await);
    denied(
        v.send(&Note::new(seat("w1"), seat("w2"), Kind::Note, "forged"))
            .await,
    );
    denied(
        v.metrics_put(&MetricsSample {
            repo: "alpha".into(),
            date: "20261128".into(),
            open: 1,
            opened: 0,
            closed: 0,
            labels: Default::default(),
            taken_at: "20261128T000000Z".into(),
        })
        .await,
    );
    denied(v.build_put("run.x", b"{}").await);
    // Nothing outside the telemetry: notes, threads, the console's state.
    let (history, threads, sessions) = tokio::join!(
        v.history(
            hgl_ai_proto::STREAM_NOTES,
            "hgl.notes.>",
            chrono::DateTime::UNIX_EPOCH,
            10,
        ),
        v.threads::<serde_json::Value>(),
        v.console_list::<serde_json::Value>("session."),
    );
    refused(history.map(|h| h.len()));
    refused(threads);
    refused(sessions);
    // Not even a direct get on the console's bucket, or a consumer delete.
    let others = [
        "$JS.API.DIRECT.GET.KV_HGL_CONSOLE.$KV.HGL_CONSOLE.session.x",
        "$JS.API.STREAM.MSG.GET.KV_HGL_THREADS",
        "$JS.API.CONSUMER.DELETE.KV_HGL_STATE.any",
        "$JS.API.CONSUMER.LIST.KV_HGL_STATE",
        "$JS.API.STREAM.PURGE.KV_HGL_STATE",
        "$KV.HGL_STATE.mode",
        "hgl.notes.w1",
        "hgl.owner.x",
    ]
    .map(|subject| (subject.to_string(), serde_json::json!({})));
    unanswered(&raw, others.to_vec()).await;
    // A consumer aimed at a notes subject instead of the viewer's inbox does not make the
    // server write a note for it (a push consumer delivers only to subscribers, and the
    // viewer may subscribe to its inbox only).
    let notes = || async {
        seat_bus
            .history(
                hgl_ai_proto::STREAM_NOTES,
                "hgl.notes.>",
                chrono::DateTime::UNIX_EPOCH,
                100,
            )
            .await
            .unwrap()
            .len()
    };
    let before = notes().await;
    let r = ask(
        &raw,
        "$JS.API.CONSUMER.CREATE.KV_HGL_STATE.n.$KV.HGL_STATE.mode",
        consumer_body(
            state,
            Some("n"),
            None,
            "hgl.notes.w9",
            Some("$KV.HGL_STATE.mode"),
            &[],
        ),
    )
    .await;
    let info: serde_json::Value =
        serde_json::from_str(&r.expect("the filtered form receives a reply")).unwrap();
    // The server either refused creation or confirmed that no subscriber
    // was bound to the push consumer and nothing was delivered.
    if info.get("error").is_none() {
        assert_ne!(info["push_bound"], true, "{info}");
        assert_eq!(info["delivered"]["consumer_seq"], 0, "{info}");
    }
    assert_eq!(notes().await, before, "no note from the viewer's consumer");
    assert_eq!(
        seat_bus.state_get("mode").await.unwrap().unwrap().value,
        "normal",
        "nothing the viewer did changed a value"
    );
}

/// hgl-ai#735: the page watches each repository's train state with the one-token
/// `train.*` filter, and no train key is writable by its user. The order key beside it
/// (`train.order.<repo>`) is not the page's: it is not matched by `train.*`.
#[tokio::test]
async fn the_viewer_watches_train_keys_and_cannot_write_them() {
    let Some(hub) = Hub::start() else { return };
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let seat = hub.bus("build-1").await;
    let head = "a".repeat(40);
    let state = format!(
        r#"{{"cars":[{{"pr":7,"own":"{head}","ready_at":"20261202T000000Z","head":"{head}"}}],"pending":null,"left":[]}}"#
    );
    seat.state_put("train.alpha", &state).await.unwrap();
    seat.state_put("train.order.alpha", "7").await.unwrap();
    let v = hub.bus("viewer").await;
    let raw = hub.viewer().await;

    // The filtered create form the page's watch uses: one filter, `train.*`.
    let deliver = format!("{}.probe.train", hgl_ai_proto::VIEWER_INBOX);
    let (answer, got) = consume(
        &raw,
        "$JS.API.CONSUMER.CREATE.KV_HGL_STATE.train.$KV.HGL_STATE.train.*",
        consumer_body(
            "KV_HGL_STATE",
            Some("train"),
            None,
            &deliver,
            Some("$KV.HGL_STATE.train.*"),
            &[],
        ),
    )
    .await;
    let answer = answer.expect("the API answers");
    assert!(!answer.contains("\"error\""), "{answer}");
    assert_eq!(got, vec![state.clone()], "the train's value arrives");
    // Its key by subject is readable too: the watch needs only the consumer.
    assert_eq!(
        v.state_get("train.alpha").await.unwrap().unwrap().value,
        state
    );
    // Still read-only: no train key, and none of the order beside it.
    denied(v.state_put("train.alpha", "{}").await);
    denied(v.state_put("train.order.alpha", "8").await);
    // A consumer on the order key is not the page's either: the one-token filter does
    // not reach it.
    let (answer, got) = consume(
        &raw,
        "$JS.API.CONSUMER.CREATE.KV_HGL_STATE.order.$KV.HGL_STATE.train.order.alpha",
        consumer_body(
            "KV_HGL_STATE",
            Some("order"),
            None,
            &format!("{}.probe.order", hgl_ai_proto::VIEWER_INBOX),
            Some("$KV.HGL_STATE.train.order.alpha"),
            &[],
        ),
    )
    .await;
    assert_eq!(answer, None, "the order key is not the page's");
    assert_eq!(got, Vec::<String>::new());
}

/// The viewer subscribes to its own inbox prefix only: not to `_INBOX.>`, where every
/// other client's replies go (the console's reads of its sessions, threads, notes).
#[tokio::test]
async fn the_viewer_sees_no_other_clients_replies() {
    let Some(hub) = Hub::start() else { return };
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let console = hub.bus("console").await;
    console
        .console_put("session.x", &serde_json::json!({"csrf": SECRET}))
        .await
        .unwrap();
    let (v, mut events) = spy(&hub, "viewer").await;
    let mut spy = v.subscribe("_INBOX.>").await.unwrap();
    let mut all = v.subscribe(">").await.unwrap();
    v.flush().await.unwrap();
    let denied = refusals(&mut events, 2).await;
    for subject in ["_INBOX.>", ">"] {
        assert!(
            denied.iter().any(|e| e.contains(&format!("\"{subject}\""))),
            "{denied:?}"
        );
    }
    // The console reads its state; the replies go to its `_INBOX.…`, not to the viewer.
    for _ in 0..3 {
        let s: Option<serde_json::Value> = console.console_get("session.x").await.unwrap();
        assert!(s.is_some());
        console
            .console_list::<serde_json::Value>("session.")
            .await
            .unwrap();
    }
    // Its own prefix works. Use that round trip to fence the earlier reads.
    let r = v
        .request("$JS.API.STREAM.INFO.KV_HGL_HOSTS", "".into())
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&r.payload).contains("KV_HGL_HOSTS"));
    for sub in [&mut spy, &mut all] {
        sub.unsubscribe().await.unwrap();
        assert!(sub.next().await.is_none(), "the viewer saw a reply");
    }
}

/// Create a writable scratch directory under `$TMPDIR` with a wrapper Vitest config so
/// Vite's bundled config (`.vite-temp`), `cacheDir`, `fsModuleCachePath`, and
/// `attachmentsDir` all stay out of a read-only `crates/console/web` checkout (hgl-ai#669).
fn prepare_vitest_scratch(
    web: &std::path::Path,
) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let scratch = tempfile::tempdir().unwrap();
    let scratch_dir =
        std::fs::canonicalize(scratch.path()).unwrap_or_else(|_| scratch.path().to_path_buf());
    // Stop Vite's findNearestNodeModules(dirname(config)) inside writable scratch.
    std::fs::create_dir_all(scratch_dir.join("node_modules")).unwrap();
    let config_path = scratch_dir.join("vitest.config.mjs");
    let base_config = serde_json::to_string(&web.join("vite.config.ts")).unwrap();
    let root_dir = serde_json::to_string(web).unwrap();
    let cache_dir = serde_json::to_string(&scratch_dir.join("vite-cache")).unwrap();
    let fs_module_cache = serde_json::to_string(&scratch_dir.join("vitest-cache")).unwrap();
    let attachments_dir = serde_json::to_string(&scratch_dir.join("attachments")).unwrap();
    let config_source = format!(
        "import base from {base_config};\n\
         export default async (env) => {{\n\
           const resolved = typeof base === \"function\" ? await base(env) : base;\n\
           return {{\n\
             ...resolved,\n\
             root: {root_dir},\n\
             cacheDir: {cache_dir},\n\
             test: {{\n\
               ...resolved.test,\n\
               fsModuleCachePath: {fs_module_cache},\n\
               attachmentsDir: {attachments_dir},\n\
             }},\n\
           }};\n\
         }};\n"
    );
    std::fs::write(&config_path, config_source).unwrap();
    (scratch, scratch_dir, config_path)
}

/// The page's own code (`web/src/hub.ts`) watches every source as the viewer over the
/// hub's WebSocket listener, and is refused nothing: `web/src/hub.live.test.ts`, run here
/// with the hub's address (skipped without `npm ci` in `crates/console/web`).
#[tokio::test]
async fn the_page_watches_as_the_viewer() {
    let web = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../console/web");
    let vitest = web.join("node_modules/.bin/vitest");
    if !vitest.is_file() {
        eprintln!("skipped: no {} (`npm ci` there)", vitest.display());
        return;
    }
    let web = std::fs::canonicalize(&web).unwrap();
    let vitest = web.join("node_modules/.bin/vitest");
    let Some(hub) = Hub::start() else { return };
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let mut controller = hgl_ai_config::Config::new("test");
    controller.github.implementor_pool.seats = vec![seat("w1")];
    controller.fleet.prefer.push(hgl_ai_config::Preference {
        seats: vec![seat("w1")],
        ..Default::default()
    });
    let mut lander = controller.clone();
    lander.github.implementor_pool.seats = vec![seat("w2")];
    let migration = hgl_ai_config::pool_migration::PoolMigration::new(&controller, &lander);
    let writer_bus = hub.bus("hub-controller").await;
    let active = hgl_ai_proto::Capability {
        v: hgl_ai_proto::CAP_VERSION,
        seat: seat("w1"),
        role: hgl_ai_proto::Role::Implementor,
        complexity: Some(hgl_ai_proto::Complexity::Standard),
        risk: Some(hgl_ai_proto::Risk::Low),
        family: Some(hgl_ai_proto::Family::Gpt),
    };
    writer_bus
        .caps_set(&active, "active fixture", Some(0))
        .await
        .unwrap();
    let coordinator = hub.bus("hub-coord").await;
    let active_before = coordinator.caps_list().await.unwrap();
    assert_eq!(active_before.len(), 1);
    assert_eq!(active_before[0].cell, active);
    assert!(matches!(
        writer_bus
            .caps_stage_pools(&migration, "C1c fixture", 0)
            .await
            .unwrap(),
        hgl_ai_bus::CapsWrite::Changed(_)
    ));
    assert_eq!(coordinator.caps_list().await.unwrap(), active_before);
    let (stored, revision) = writer_bus.caps_pool_migration().await.unwrap().unwrap();
    assert_eq!(stored, migration);
    assert_eq!(
        writer_bus
            .caps_stage_pools(&migration, "retry", 0)
            .await
            .unwrap(),
        hgl_ai_bus::CapsWrite::Unchanged(revision)
    );
    let mut other = migration.clone();
    other.lander.prefer.clear();
    assert_eq!(
        writer_bus
            .caps_stage_pools(&other, "conflict", 0)
            .await
            .unwrap(),
        hgl_ai_bus::CapsWrite::Stale {
            expected: 0,
            current: revision
        }
    );
    assert!(
        hub.bus("viewer")
            .await
            .caps_stage_pools(&other, "refused", revision)
            .await
            .is_err()
    );
    assert_eq!(
        writer_bus.caps_pool_migration().await.unwrap(),
        Some((migration, revision))
    );
    assert_eq!(
        writer_bus
            .state_get("decisions.log")
            .await
            .unwrap()
            .unwrap()
            .value
            .lines()
            .filter(|line| line.contains("capability stage pools"))
            .count(),
        1
    );
    let seat_bus = hub.bus("build-1").await;
    seat_bus.state_put("mode", "drain").await.unwrap();
    // Exercise the pinned browser client's initial deliveries. Both purges
    // precede the last host PUT. The power watch has just one initial value.
    admin.host_del("gone").await.unwrap();
    admin.builder_del("retired").await.unwrap();
    // Reservation keys are enumerated independently of heartbeat order.
    let lane = |label: &str, state: &str, revision: u64| {
        serde_json::json!({"builder": {
            "label": label, "updated_at": "20261128T000001Z", "power": {"state": state},
            "power_observation": {"source": "power", "revision": revision, "effective_at": 1}
        }})
    };
    let power = serde_json::json!([
        {"bridge":{"host":"mobile","updated_at":"20261128T000000Z"}},
        {"builder":{"label":"lane","updated_at":"20261128T000000Z"}},
        lane("new-first", "awake", 4), lane("new-first", "sleeping", 1),
        lane("new-last", "sleeping", 2), lane("new-last", "awake", 3),
    ]);
    seat_bus
        .state_put("power", &power.to_string())
        .await
        .unwrap();
    seat_bus
        .host_put(&hgl_ai_proto::HostRecord {
            policy: Default::default(),
            power: Default::default(),
            host: "lab1".into(),
            seats: Vec::new(),
            memcap_gb: 64,
            work_root_free_gb: 100,
            min_free_gb: None,
            free_measured: false,
            updated_at: "20261128T000000Z".into(),
            bridge: None,
            accounts_capable: false,
            seat_builds: None,
        })
        .await
        .unwrap();
    let ws = format!("ws://127.0.0.1:{}", hub.ws.port);
    let seed = hub.seed("viewer");
    let (scratch, scratch_dir, config_path) = prepare_vitest_scratch(&web);
    let ready = scratch.path().join("ready");
    let signal = hgl_ai_test_hub::signal::Signal::new(&ready);
    let test_file = web.join("src/hub.live.test.ts");
    let mut viewer = tokio::task::spawn_blocking(move || {
        Command::new(vitest)
            .arg("run")
            .arg("--config")
            .arg(&config_path)
            .arg(&test_file)
            .current_dir(&scratch_dir)
            .env("HGL_AI_LIVE_WS", ws)
            .env("HGL_AI_LIVE_READY", ready)
            .env("HGL_AI_LIVE_SEED", seed)
            .output()
            .unwrap()
    });
    let out = tokio::select! {
        result = &mut viewer => result,
        ready = signal.next() => {
            assert_eq!(ready,"ready");
            seat_bus.state_put("hold","landing").await.unwrap();
            viewer.await
        }
    }
    .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{text}");
    assert!(text.contains("1 passed"), "the live test ran: {text}");
    assert!(
        scratch.path().join("node_modules/.vite-temp").is_dir(),
        "Vite bundled config temp dir should be in writable scratch"
    );
    assert!(
        scratch.path().join("vite-cache").is_dir(),
        "Vite cacheDir should be in writable scratch"
    );
    assert!(
        scratch.path().join("vitest-cache").is_dir(),
        "Vitest fsModuleCachePath should be in writable scratch"
    );
    // The page made no durable consumer: the doctor's check finds none.
    let js = async_nats::jetstream::new(hub.raw("build-1").await);
    assert_eq!(
        hgl_ai_install::hub::lasting_consumers(&js).await.unwrap(),
        Vec::<String>::new()
    );
}

/// A viewer consumer on `HGL_TREES`, which the viewer no longer reads (hgl-ai#173), made by
/// a page of an earlier version: `doctor`'s listing finds it, lasting or not, as a seat's
/// hub user; `server install`'s retirement deletes it and leaves the fleet's own alone.
#[tokio::test]
async fn a_viewer_consumer_on_trees_is_found_and_retired() {
    let Some(hub) = Hub::start() else { return };
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let admin_js = async_nats::jetstream::new(hub.raw("hub-admin").await);
    let trees = admin_js.get_stream("KV_HGL_TREES").await.unwrap();
    let push = |name: &str, deliver: String| async_nats::jetstream::consumer::push::Config {
        name: Some(name.to_string()),
        deliver_subject: deliver,
        filter_subject: "$KV.HGL_TREES.>".into(),
        inactive_threshold: Duration::from_secs(30),
        ..Default::default()
    };
    // What an old page made: short-lived, delivering to the viewer's inbox.
    trees
        .create_consumer(push("page", format!("{}.p", hgl_ai_proto::VIEWER_INBOX)))
        .await
        .unwrap();
    // A fleet part's own watch, to its own inbox.
    trees
        .create_consumer(push("fleet", "_INBOX.build-1.w".into()))
        .await
        .unwrap();
    let seat_js = async_nats::jetstream::new(hub.raw("build-1").await);
    assert_eq!(
        hgl_ai_install::hub::lasting_consumers(&seat_js)
            .await
            .unwrap(),
        vec!["KV_HGL_TREES/page".to_string()]
    );
    assert_eq!(
        hgl_ai_install::hub::retire_viewer_consumers(&admin_js)
            .await
            .unwrap(),
        vec!["KV_HGL_TREES/page".to_string()]
    );
    assert_eq!(
        hgl_ai_install::hub::lasting_consumers(&seat_js)
            .await
            .unwrap(),
        Vec::<String>::new()
    );
    assert!(
        trees.consumer_info("fleet").await.is_ok(),
        "the fleet's stays"
    );
}

/// Cleanups running at once (two hosts' `server install`, an `init`) each list the viewer's
/// consumers on `HGL_TREES` and delete them: one another deleted first is done, not a
/// failure (JetStream 10014; r5 on #230, the #192 pattern). Every one is retired and no
/// cleanup fails (two deletes in flight at once may both be answered as done).
#[tokio::test]
async fn concurrent_cleanups_retire_every_viewer_consumer() {
    let Some(hub) = Hub::start() else { return };
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let admin_js = async_nats::jetstream::new(hub.raw("hub-admin").await);
    let trees = admin_js.get_stream("KV_HGL_TREES").await.unwrap();
    for i in 0..20 {
        trees
            .create_consumer(async_nats::jetstream::consumer::push::Config {
                name: Some(format!("page{i}")),
                deliver_subject: format!("{}.p{i}", hgl_ai_proto::VIEWER_INBOX),
                filter_subject: "$KV.HGL_TREES.>".into(),
                inactive_threshold: Duration::from_secs(30),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let mut cleanups = Vec::new();
    for _ in 0..4 {
        let js = async_nats::jetstream::new(hub.raw("hub-admin").await);
        cleanups.push(tokio::spawn(async move {
            hgl_ai_install::hub::retire_viewer_consumers(&js).await
        }));
    }
    let mut retired = Vec::new();
    for c in cleanups {
        retired.extend(
            c.await
                .unwrap()
                .expect("no cleanup fails on one already retired"),
        );
    }
    retired.sort();
    retired.dedup();
    let mut want: Vec<String> = (0..20).map(|i| format!("KV_HGL_TREES/page{i}")).collect();
    want.sort();
    assert_eq!(
        retired, want,
        "every one named by a cleanup that deleted it"
    );
    let seat_js = async_nats::jetstream::new(hub.raw("build-1").await);
    assert!(
        hgl_ai_install::hub::lasting_consumers(&seat_js)
            .await
            .unwrap()
            .is_empty()
    );
}

/// What subjects cannot stop: a `durable_name` or a long `inactive_threshold` in a filtered
/// create's body. `doctor`'s listing, as a seat's hub user, finds both (docs/design.md §9).
#[tokio::test]
async fn a_lasting_consumer_the_viewer_makes_is_found() {
    let Some(hub) = Hub::start() else { return };
    let admin = hub.bus("hub-admin").await;
    admin.provision().await.unwrap();
    let js = async_nats::jetstream::new(hub.raw("build-1").await);
    assert_eq!(
        hgl_ai_install::hub::lasting_consumers(&js).await.unwrap(),
        Vec::<String>::new()
    );
    let raw = hub.viewer().await;
    let deliver = format!("{}.d", hgl_ai_proto::VIEWER_INBOX);
    let r = ask(
        &raw,
        "$JS.API.CONSUMER.CREATE.KV_HGL_HOSTS.kept.$KV.HGL_HOSTS.>",
        consumer_body(
            "KV_HGL_HOSTS",
            Some("kept"),
            Some("kept"),
            &deliver,
            Some("$KV.HGL_HOSTS.>"),
            &[],
        ),
    )
    .await
    .expect("the API answers");
    assert!(!r.contains("\"error\""), "{r}");
    // Nor an inactive threshold: one of a day outlives the page as a durable would.
    let mut body = consumer_body(
        "KV_HGL_METRICS",
        Some("idle"),
        None,
        &format!("{deliver}.i"),
        Some("$KV.HGL_METRICS.>"),
        &[],
    );
    body["config"]["inactive_threshold"] = 86_400_000_000_000u64.into();
    let r = ask(
        &raw,
        "$JS.API.CONSUMER.CREATE.KV_HGL_METRICS.idle.$KV.HGL_METRICS.>",
        body,
    )
    .await
    .expect("the API answers");
    assert!(!r.contains("\"error\""), "{r}");
    assert_eq!(
        hgl_ai_install::hub::lasting_consumers(&js).await.unwrap(),
        vec![
            "KV_HGL_HOSTS/kept".to_string(),
            "KV_HGL_METRICS/idle".to_string()
        ]
    );
}
