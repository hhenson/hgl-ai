use super::*;
use chrono::Utc;
use hgl_ai_build::{exec::local::Local, service};
use hgl_ai_proto::Kind;
use hgl_ai_proto::build::{Platform, builder_inbox, verdict_key};
use hgl_ai_proto::timer::{
    SCHEDULE_BUILDER_PROBE, SCHEDULE_BUILDER_SWEEP, SCHEDULE_PRECHECK_HARVEST,
};
use std::fs;
use std::os::unix::{fs::PermissionsExt, process::CommandExt as _};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

async fn wait_for(label: &str, mut met: impl AsyncFnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while !met().await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"));
}

#[tokio::test]
async fn schedule_triggers_harvest_builder_sweep_and_probe_once() {
    const SCHEDULES: [&str; 3] = [
        SCHEDULE_BUILDER_PROBE,
        SCHEDULE_BUILDER_SWEEP,
        SCHEDULE_PRECHECK_HARVEST,
    ];
    let mut registry = Registry::default();
    let issue = |reg: &mut Registry, role: HubRole| reg.issue(role.as_str(), role, false).unwrap();
    let admin = issue(&mut registry, HubRole::Admin);
    let scheduler = issue(&mut registry, HubRole::Scheduler);
    let coordinator = issue(&mut registry, HubRole::Coord);
    let builder = issue(&mut registry, HubRole::Builder);
    let hub = Hub::start_conf("scheduler-maintenance", &admin, |dir| {
        let store = dir.join("store");
        fs::create_dir_all(&store).unwrap();
        render_conf("127.0.0.1", 0, &store, &Auth::Accounts(&registry))
    })
    .unwrap();
    let root = &hub.dir.0;
    let bus = Bus::connect_with(&hub.url, parse_credential(&admin).unwrap())
        .await
        .unwrap();
    bus.provision().await.unwrap();

    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    cfg.github.repos = vec!["hgl-ai".into()];
    // Keep the regular boundaries outside the test's watchdog.
    let offset = (Utc::now().timestamp() + 1800).rem_euclid(3600);
    let config: String = SCHEDULES
        .iter()
        .map(|name| {
            format!("[[schedules]]\nname = {name:?}\nevery = \"1h\"\noffset = \"{offset}s\"\n")
        })
        .collect();
    cfg.scheduler = toml::from_str(&config).unwrap();
    cfg.save(&hub.config).unwrap();
    let spawn = |args: &[&str], name: &str, credential: &str| {
        let cred = root.join(format!("{name}.cred"));
        fs::write(&cred, credential).unwrap();
        let mut cmd = hub.cmd(args);
        if name == "coordinator" {
            cmd.env("PATH", root);
        }
        ProcessGroup(
            cmd.env(hgl_ai_config::CREDENTIAL_ENV, &cred)
                .stderr(fs::File::create(root.join(format!("{name}.log"))).unwrap())
                .process_group(0)
                .spawn()
                .unwrap(),
        )
    };
    let mut scheduler = spawn(&["scheduler", "run"], "scheduler", &scheduler);
    let mut coordinator = spawn(&["gh", "coord", "run"], "coordinator", &coordinator);
    wait_for("schedule registration", async || {
        assert!(scheduler.0.try_wait().unwrap().is_none());
        bus.schedule_list().await.unwrap().len() == SCHEDULES.len()
    })
    .await;

    let list = || {
        serde_json::from_str::<Vec<serde_json::Value>>(&ok(
            &hub.run(&["--json", "schedule", "list"])
        ))
        .unwrap()
    };
    let listed = list();
    assert_eq!(listed.len(), SCHEDULES.len());
    for (row, name) in listed.iter().zip(SCHEDULES) {
        assert_eq!(row["name"], name);
        assert_eq!(row["seq"], 0);
    }

    let tool = root.join("fixture-tool");
    let probes = root.join("fixture-tool.log");
    fs::write(
        &tool,
        "#!/bin/sh\nprintf '%s\\n' probe >> \"$0.log\"\nprintf '%s\\n' version\n",
    )
    .unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
    let probe_count = || fs::read_to_string(&probes).map_or(0, |log| log.lines().count());
    let key = verdict_key(
        "demo",
        7,
        Platform::current().unwrap().as_str(),
        &"1".repeat(40),
        &"2".repeat(40),
        1,
    );
    bus.verdict_put(&key, "fixture verdict").await.unwrap();
    let sweep_count = Arc::new(AtomicUsize::new(0));
    let count = sweep_count.clone();
    let settings = service::Settings {
        author: hgl_ai_config::CommitIdentity {
            name: "Fixture Builder".into(),
            email: "builder@example.invalid".into(),
        },
        clone_url: Arc::new(|_| unreachable!("no build was queued")),
        toolchains: vec![tool.to_string_lossy().into_owned()],
        heartbeat: Duration::from_millis(100),
        verdict_write_denial: None,
        pr_ended: Some(Arc::new(move |repo, pr| {
            assert_eq!((repo.as_str(), pr), ("demo", 7));
            count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(false) })
        })),
        wait_for_outgoing: false,
        handover_timeout: None,
    };
    let labels = ["fixture-builder-a", "fixture-builder-b"];
    let lanes = labels
        .into_iter()
        .map(|label| {
            let path = root.join(label);
            fs::create_dir_all(&path).unwrap();
            let executor =
                Local::new(path.clone(), Default::default(), Default::default()).rust(false);
            Arc::new(service::Lane::new(
                label.into(),
                builder_inbox(label).unwrap(),
                Arc::new(executor),
                1,
                path.join("logs"),
            ))
        })
        .collect();
    let builder = Arc::new(
        Bus::connect_with(&hub.url, parse_credential(&builder).unwrap())
            .await
            .unwrap(),
    );
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(service::serve(builder, lanes, settings, shutdown));
    wait_for("lane startup probes", async || {
        assert!(!serving.is_finished(), "builder service exited");
        let records = bus.builders().await.unwrap();
        labels
            .iter()
            .all(|label| records.iter().any(|b| &b.label == label))
    })
    .await;
    assert_eq!(probe_count(), labels.len());
    assert_eq!(sweep_count.load(Ordering::SeqCst), 0);

    ok(&hub.run(&["schedule", "trigger", SCHEDULE_BUILDER_SWEEP]));
    wait_for("sweep tick", async || {
        sweep_count.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert_eq!(probe_count(), labels.len());
    ok(&hub.run(&["schedule", "trigger", SCHEDULE_BUILDER_PROBE]));
    wait_for("probe tick on every lane", async || {
        probe_count() >= labels.len() * 2
    })
    .await;

    ok(&hub.run(&["schedule", "trigger", SCHEDULE_PRECHECK_HARVEST]));
    let architect = [Seat::new("architect").unwrap()];
    wait_for("harvest completion", async || {
        assert!(coordinator.0.try_wait().unwrap().is_none());
        bus.state_get("precheck.harvest.cursor")
            .await
            .unwrap()
            .is_some_and(|e| {
                serde_json::from_str::<serde_json::Value>(&e.value).unwrap()["pending"] == false
            })
    })
    .await;
    let (notes, _) = bus.read_page(&architect, 1, 10).await.unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].note.kind, Kind::Assign);
    assert_eq!(notes[0].note.issue, 203);
    for row in list() {
        assert_eq!(row["seq"], 1);
        assert!(row["last_manual"].is_string());
    }
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(60), serving)
        .await
        .expect("builder stopped")
        .unwrap()
        .unwrap();
    assert_eq!(probe_count(), labels.len() * 2);
    assert_eq!(sweep_count.load(Ordering::SeqCst), 1);
}
