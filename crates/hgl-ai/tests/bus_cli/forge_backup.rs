use super::*;
use chrono::Utc;
use hgl_ai_install::forge::backup::{LATEST_FILE, LatestDump};
use hgl_ai_proto::timer::TimerName;
use hgl_ai_proto::{
    FORGE_BACKUP_SCHEDULE, KEY_DECISIONS, KV_STATE, KV_THREADS, STREAM_EVENTS,
    build::{KV_BUILD, KV_VERDICTS},
    responder_consumer, runbook,
};
use std::fs;
use std::os::unix::process::CommandExt as _;

#[tokio::test]
async fn scheduled_forge_backup_restores_hub_and_rejects_incomplete_capture() {
    let sqlite = hgl_ai_test_hub::on_path("sqlite3").expect("integration test needs sqlite3");
    let mut registry = Registry::default();
    let issue = |reg: &mut Registry, role: HubRole| reg.issue(role.as_str(), role, false).unwrap();
    let admin = issue(&mut registry, HubRole::Admin);
    let scheduler = issue(&mut registry, HubRole::Scheduler);
    let backup = issue(&mut registry, HubRole::ForgeBackup);
    let hub = Hub::start_conf("forge-backup", &admin, |dir| {
        let store = dir.join("store");
        fs::create_dir_all(&store).unwrap();
        render_conf("127.0.0.1", 0, &store, &Auth::Accounts(&registry))
    })
    .unwrap();
    let root = &hub.dir.0;
    let scheduler_credential = root.join("scheduler.cred");
    let backup_credential = root.join("backup.cred");
    fs::write(&scheduler_credential, scheduler).unwrap();
    fs::write(&backup_credential, backup).unwrap();

    let bus = Bus::connect_with(&hub.url, parse_credential(&admin).unwrap())
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let admin_cred = parse_credential(&admin).unwrap().unwrap();
    let Credential::Nkey { seed, .. } = &admin_cred else {
        unreachable!()
    };
    let connect = |url: String| {
        async_nats::ConnectOptions::new()
            .custom_inbox_prefix(admin_cred.inbox_prefix().unwrap())
            .nkey(seed.clone())
            .connect(url)
    };
    let conn = connect(hub.url.clone()).await.unwrap();
    let server_id = conn.server_info().server_id;
    let js = async_nats::jetstream::new(conn.clone());
    let records = [
        (KV_BUILD, "recipe.fixture", "recipe"),
        (KV_STATE, runbook::KEY, "runbook"),
        (KV_STATE, KEY_DECISIONS, "decision"),
        (KV_THREADS, "fixture", "thread"),
        (KV_VERDICTS, "fixture", "verdict"),
    ];
    for (bucket, key, value) in records {
        js.get_key_value(bucket)
            .await
            .unwrap()
            .put(key, value.into())
            .await
            .unwrap();
    }
    let mut cfg = hgl_ai_config::Config::load(&hub.config).unwrap();
    let empty_store = root.join("empty-store");
    fs::create_dir(&empty_store).unwrap();
    cfg.server = Some(hgl_ai_config::Server {
        store_dir: empty_store.display().to_string(),
        ..Default::default()
    });
    // Place the next hourly boundary well beyond the fixture's watchdog.
    let offset = (Utc::now().timestamp() + 1800).rem_euclid(3600);
    cfg.scheduler = toml::from_str(&format!(
        "[[schedules]]\nname = {FORGE_BACKUP_SCHEDULE:?}\nevery = \"1h\"\noffset = \"{offset}s\""
    ))
    .unwrap();
    cfg.forge_install = Some(
        toml::from_str(&format!(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "https://forge.example"
owner = "fleet"
repos = ["one"]
binary = "{root}/forgejo"
[server]
listen = "127.0.0.1:3000"
run_user = "forgejo"
data_dir = "{root}/forge"
download_base = "https://dl.example/dl"
releases_url = "https://dl.example/releases"
admin_token_file = "{root}/forge/admin.token"
[backup]
mirror_url = "{root}/off-host/repos/{{repo}}.git"
off_host_dir = "{root}/off-host"
hub_store_dir = "{root}/store"
"#,
            root = root.display(),
        ))
        .unwrap(),
    );
    cfg.save(&hub.config).unwrap();
    let conf = root.join("forge/custom/conf");
    fs::create_dir_all(&conf).unwrap();
    fs::write(
        conf.join("app.ini"),
        "[database]\nDB_TYPE = sqlite3\nPATH = forge.db\n",
    )
    .unwrap();
    ok(&Command::new(sqlite)
        .arg(root.join("forge/forge.db"))
        .arg("CREATE TABLE fixture (value TEXT); INSERT INTO fixture VALUES ('backup');")
        .output()
        .unwrap());

    ok(&hub.run(&["forge", "backup"]));
    let latest = root.join("off-host").join(LATEST_FILE);
    let before: LatestDump = serde_json::from_slice(&fs::read(&latest).unwrap()).unwrap();
    let fake_bin = root.join("bin");
    fs::create_dir(&fake_bin).unwrap();
    let cp = fake_bin.join("cp");
    fs::write(&cp, "#!/bin/sh\n/bin/cp \"$@\" || exit $?\nif [ -e \"${0%/*}/short-copy\" ]; then\n  rm \"$3/jetstream/HUB/streams/KV_HGL_THREADS/meta.sum\"\nfi\n").unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(&cp, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(fake_bin.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let watcher_errors = root.join("watcher.stderr");
    let spawn = |args: &[&str], credential: &Path| {
        ProcessGroup(
            hub.cmd(args)
                .env(hgl_ai_config::CREDENTIAL_ENV, credential)
                .process_group(0)
                .spawn()
                .unwrap(),
        )
    };
    let mut scheduler = spawn(&["scheduler", "run"], &scheduler_credential);
    let name = TimerName::new(FORGE_BACKUP_SCHEDULE).unwrap();
    tokio::time::timeout(Duration::from_secs(60), async {
        while bus.schedule_get(&name).await.unwrap().is_none() {
            assert!(
                scheduler.0.try_wait().unwrap().is_none(),
                "scheduler exited"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("schedule registered");

    let listed: serde_json::Value =
        serde_json::from_str(&ok(&hub.run(&["--json", "schedule", "list"]))).unwrap();
    assert_eq!(listed[0]["name"], FORGE_BACKUP_SCHEDULE);
    assert_eq!(listed[0]["seq"], 0);
    ok(&hub.run(&["schedule", "trigger", FORGE_BACKUP_SCHEDULE]));

    let mut watcher = ProcessGroup(
        hub.cmd(&["forge", "backup", "--watch"])
            .env(hgl_ai_config::CREDENTIAL_ENV, &backup_credential)
            .env("PATH", path)
            .stderr(fs::File::create(&watcher_errors).unwrap())
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let stream = js.get_stream(STREAM_EVENTS).await.unwrap();
    let consumer = responder_consumer(FORGE_BACKUP_SCHEDULE);
    let wait_for_tick = async |watcher: &mut ProcessGroup, sequence| {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                assert!(watcher.0.try_wait().unwrap().is_none(), "watcher exited");
                let info = stream.consumer_info(&consumer).await.unwrap();
                if info.ack_floor.consumer_sequence >= sequence {
                    assert_eq!((info.num_pending, info.num_ack_pending), (0, 0));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("backup tick acknowledged");
    };
    wait_for_tick(&mut watcher, 1).await;

    let confirmed = fs::read(&latest).unwrap();
    let after: LatestDump = serde_json::from_slice(&confirmed).unwrap();
    assert_ne!(before.forge_dump, after.forge_dump);
    assert_ne!(before.hub_store, after.hub_store);
    assert!(root.join("off-host").join(&after.forge_dump).is_file());
    let archive = root.join("off-host").join(after.hub_store.unwrap());
    let restored_store = root.join("restored-store");
    fs::create_dir(&restored_store).unwrap();
    ok(&Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(&restored_store)
        .output()
        .unwrap());
    let restored = hgl_ai_test_hub::HubOptions::conf(render_conf(
        "127.0.0.1",
        0,
        &restored_store,
        &Auth::Accounts(&registry),
    ))
    .dir(root.join("restored"))
    .start();
    let restored_js =
        async_nats::jetstream::new(connect(restored.url().to_string()).await.unwrap());
    for (bucket, key, value) in records {
        let kv = restored_js.get_key_value(bucket).await.unwrap();
        assert_eq!(kv.get(key).await.unwrap().unwrap(), value);
    }
    assert_eq!(fs::read_dir(root.join("off-host")).unwrap().count(), 5);
    let state = bus.schedule_get(&name).await.unwrap().unwrap();
    assert_eq!(state.seq, 1);
    assert!(state.last_manual.is_some());

    fs::write(fake_bin.join("short-copy"), "").unwrap();
    ok(&hub.run(&["schedule", "trigger", FORGE_BACKUP_SCHEDULE]));
    wait_for_tick(&mut watcher, 2).await;
    let error = fs::read_to_string(&watcher_errors).unwrap();
    assert!(error.contains("incomplete hub store copy"), "{error}");
    assert!(error.contains("KV_HGL_THREADS/meta.sum"), "{error}");

    cfg.forge_install
        .as_mut()
        .unwrap()
        .backup
        .as_mut()
        .unwrap()
        .hub_store_dir = Some(empty_store.display().to_string());
    cfg.save(&hub.config).unwrap();
    let empty = hub.run(&["forge", "backup"]);
    assert!(!empty.status.success());
    let error = String::from_utf8_lossy(&empty.stderr);
    assert!(error.contains("empty or incomplete (0 bytes)"), "{error}");

    assert_eq!(fs::read(&latest).unwrap(), confirmed);
    assert_eq!(
        fs::read(root.join("forge/backup").join(LATEST_FILE)).unwrap(),
        confirmed
    );
    assert_eq!(fs::read_dir(root.join("off-host")).unwrap().count(), 5);
    conn.flush().await.unwrap();
    assert_eq!(conn.server_info().server_id, server_id);
    bus.state_put("post-backup", "ok").await.unwrap();
}
