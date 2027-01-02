use super::*;
use crate::hub::ReplyAge;
use futures::StreamExt as _;
use hgl_ai_kit::testing::hub_process::{HubOptions, OwnedDir, nats_server};
use hgl_ai_kit::{Clock, Draft, Hub, HubError, ScriptedClock, hub::nats::NatsHub};
use std::collections::BTreeSet;
use std::{
    fs::DirBuilder,
    os::unix::fs::{DirBuilderExt, symlink},
};

#[path = "tests/beside.rs"]
mod beside;
#[path = "tests/first.rs"]
mod first;
#[cfg(target_os = "linux")]
#[path = "tests/mounted.rs"]
mod mounted;
#[path = "tests/pins.rs"]
mod pins;
#[path = "tests/reload.rs"]
mod reload;
#[cfg(target_os = "linux")]
#[path = "tests/swept.rs"]
mod swept;

fn write(path: &Path, data: &str) -> Result<()> {
    fs::write(path, data)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn setup() -> Result<(OwnedDir, Profile, Paths, PathBuf)> {
    let dir = OwnedDir::new("hub-fixture")?;
    let home = dir.path().join("service");
    for part in [
        ".config/systemd/user",
        ".local/share/hgl-v3/nats",
        ".local/state/hgl-v3/logs",
        "work",
    ] {
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(home.join(part))?;
    }
    let p = Profile {
        machine: "fixture".into(),
        account: "svc".into(),
        uid: home.metadata()?.uid(),
        home,
        host: "one".into(),
        listen: "127.0.0.1".parse()?,
        loopback: std::net::Ipv4Addr::LOCALHOST,
        client: 0,
        local: 0,
        monitor: 0,
        memory_mib: 128,
        file_mib: 256,
        stream_consumers: crate::stream_consumers(),
        reload_seconds: 30,
        reply_age_seconds: None,
        reload_check_ms: 100,
        other_hosts: vec![],
        remove_hosts: vec![],
        deploy_agents: vec![],
        remove_deploy_agents: vec![],
        sweep: None,
    };
    let paths = Paths::open(&p)?;
    Ok((dir, p, paths, nats_server(true).unwrap()))
}

#[tokio::test]
async fn isolated_jetstream() -> Result<()> {
    let (dir, mut p, paths, server) = setup()?;
    let layout = hub::contracts()?;
    assert_eq!(
        layout,
        Layout::read(Path::new("../../contracts")).map_err(anyhow::Error::msg)?
    );
    let plan = Plan::build(&p, &paths, &server, &layout)?;
    plan.install(&paths, &server, None)?;
    let conf = fs::read_to_string(paths.root.join("nats.conf"))?;
    assert_eq!(hub::endpoint(&conf)?, "nats://127.0.0.1:0");
    assert!(
        conf.contains("max_memory_store: 134217728") && conf.contains("max_file_store: 268435456")
    );
    assert!(!conf.contains("seed =") && !conf.contains("websocket"));
    plan.keys.audit(&layout, &conf)?;
    let changed = conf.replacen("req.builder.run", "req.>", 1);
    let (_, body) = changed.split_once('\n').unwrap();
    let changed = format!(
        "server_name: hgl-v3-{:x}\n{body}",
        sha2::Sha256::digest(body)
    );
    use sha2::Digest;
    hub::checked_name(&changed)?;
    assert!(plan.keys.audit(&layout, &changed).is_err());
    let hub = HubOptions::conf(conf.replace("127.0.0.1:0", "127.0.0.1:-1"))
        .dir(dir.path())
        .start();
    let logs = fs::read_to_string(dir.path().join("nats-server.stderr"))?;
    let addr = logs
        .lines()
        .find_map(|l| l.split_once("Starting http monitor on ").map(|(_, a)| a))
        .context("monitor")?;
    p.monitor = addr.parse::<std::net::SocketAddr>()?.port();
    crate::linux::health(&p, &paths)?;
    p.monitor = 0;
    let (name, js) = plan.keys.admin(hub.url()).await?;
    assert_eq!(name, hub::checked_name(&conf)?);
    let age = hub::REPLY_AGE;
    hub::provision(&js, &layout, Missing::Create, ReplyAge::Set(age)).await?;
    // The streams of the common file, requests and replies, and a bucket for each
    // unit with an identity. A new contract changes the count, not this test. A stream that
    // the file states twice is one on the hub.
    let streams: BTreeSet<_> = layout.streams.iter().map(|s| &s.name).collect();
    let buckets = layout.units.iter().filter(|u| u.identity.is_some()).count();
    assert_eq!(
        js.query_account().await?.streams,
        streams.len() + 2 + buckets
    );
    plan.keys.access(hub.url(), &layout).await?;
    let key = Credential::load(
        "bridge.one",
        &paths.root.join("credentials/bridge.one.cred"),
    )?;
    let clock = std::sync::Arc::new(ScriptedClock::at_epoch());
    let bridge = NatsHub::connect_with(hub.url(), &key, clock.clone()).await?;
    assert!(bridge.doc_get("doc.bridge.check").await?.is_none());
    let denied = bridge
        .request(
            Draft::new("req.lander.land", serde_json::json!({})),
            clock.now(),
        )
        .await;
    assert!(matches!(denied,Err(HubError::Denied{ref subject,..}) if subject=="req.lander.land"));
    // The key held by the hub's login can read and cannot send requests.
    let key = Credential::load("console", &paths.root.join("credentials/console.cred"))?;
    let console = NatsHub::connect_with(hub.url(), &key, clock.clone()).await?;
    assert!(console.doc_get("doc.state.check").await?.is_none());
    let may = |r: &&hgl_ai_kit::testing::layout::RequestRow| r.senders.contains(&"console".into());
    let asks: Vec<_> = layout.requests.iter().filter(may).collect();
    assert!(!asks.is_empty());
    for request in asks {
        let draft = Draft::new(request.name.replace('*', "rules"), serde_json::json!({}));
        let answer = console.request(draft, clock.now()).await;
        assert!(
            matches!(answer, Err(HubError::Denied { .. })),
            "{}: {answer:?}",
            request.name
        );
    }
    assert_eq!(js.get_stream("REQ").await?.cached_info().state.messages, 0);
    let kv = js.get_key_value("doc_builder").await?;
    kv.put("keep", "data".into()).await?;
    let again = Plan::build(&p, &paths, &server, &layout)?;
    assert!(again.files.is_empty() && !again.config_changed);
    hub::provision(&js, &layout, Missing::Create, ReplyAge::Set(age)).await?;
    hub::provision(&js, &layout, Missing::Refuse, ReplyAge::Is(age)).await?;
    assert_eq!(kv.get("keep").await?, Some("data".into()));
    for name in ["EVT", "REQ", "KV_doc_builder"] {
        let original = js.get_stream(name).await?.cached_info().config.clone();
        let mut drift = original.clone();
        match name {
            "EVT" => drift.max_message_size /= 2,
            "REQ" => drift.duplicate_window /= 2,
            _ => drift.max_age = std::time::Duration::from_secs(86400),
        }
        js.update_stream(&drift).await?;
        assert!(
            hub::provision(&js, &layout, Missing::Refuse, ReplyAge::Is(age))
                .await
                .is_err(),
            "{name}"
        );
        assert!(
            hub::provision(&js, &layout, Missing::Refuse, ReplyAge::Is(age))
                .await
                .is_err(),
            "verify must not repair"
        );
        js.update_stream(&original).await?;
    }
    hub::provision(&js, &layout, Missing::Refuse, ReplyAge::Is(age)).await?;
    Ok(())
}

/// hgl-ai#3940
#[tokio::test]
async fn the_age_of_a_reply_changes_while_the_hub_runs() -> Result<()> {
    let (dir, mut p, _paths, server) = setup()?;
    let manager = FixtureManager::new(&dir, server, &p);
    run(&p, &manager, Mode::Apply).await?;
    let paths = Paths::open(&p)?;
    let layout = hub::contracts()?;
    let keys = Plan::build(&p, &paths, &manager.server, &layout)?.keys;
    let (_, js) = keys.admin(&manager.url()).await?;
    let ages = async || -> Result<[u64; 3]> {
        let reply = js.get_stream("REPLY").await?.cached_info().config.clone();
        let req = js.get_stream("REQ").await?.cached_info().config.clone();
        let ages = [reply.max_age, reply.duplicate_window, req.duplicate_window];
        Ok(ages.map(|age| age.as_secs()))
    };
    assert_eq!(ages().await?, [7200; 3]);

    // A hub from before the setting: only apply changes it, and restarts nothing.
    let old = std::time::Duration::from_secs(86400);
    hub::provision(&js, &layout, Missing::Refuse, ReplyAge::Set(old)).await?;
    p.reply_age_seconds = Some(7200);
    run(&p, &manager, Mode::Prepare).await?;
    let error = run(&p, &manager, Mode::Verify).await.unwrap_err();
    assert!(error.to_string().contains("run install apply"), "{error}");
    assert_eq!(ages().await?, [86400; 3]);
    for age in [7200, 14400, 600] {
        p.reply_age_seconds = Some(age);
        run(&p, &manager, Mode::Apply).await?;
        run(&p, &manager, Mode::Verify).await?;
        assert_eq!(ages().await?, [u64::from(age); 3]);
    }
    // A profile that names none, as other commands apply the hub's own, leaves it.
    p.reply_age_seconds = None;
    run(&p, &manager, Mode::Apply).await?;
    run(&p, &manager, Mode::Verify).await?;
    assert_eq!(ages().await?, [600; 3]);
    assert_eq!(manager.starts.get(), 1);
    Ok(())
}

/// hgl-ai#8699
#[tokio::test]
async fn direct_reads_on_reply_are_enabled_and_verified_without_restart() -> Result<()> {
    let (dir, mut p, _paths, server) = setup()?;
    let manager = FixtureManager::new(&dir, server, &p);
    run(&p, &manager, Mode::Apply).await?;
    let paths = Paths::open(&p)?;
    let layout = hub::contracts()?;
    let keys = Plan::build(&p, &paths, &manager.server, &layout)?.keys;
    let (_, js) = keys.admin(&manager.url()).await?;

    let reply_cfg = async || -> Result<async_nats::jetstream::stream::Config> {
        Ok(js.get_stream("REPLY").await?.cached_info().config.clone())
    };
    let disable_direct = async || -> Result<()> {
        let mut cfg = reply_cfg().await?;
        cfg.allow_direct = false;
        js.update_stream(&cfg).await?;
        assert!(!reply_cfg().await?.allow_direct);
        Ok(())
    };
    assert!(reply_cfg().await?.allow_direct);

    // An existing hub with running v3 services: prepare permits it, verify fails without
    // repairing, and apply enables direct reads on REPLY without a restart or reload across
    // ReplyAge::Keep (None), an unchanged age, and a changed age.
    manager
        .busy
        .borrow_mut()
        .push("hgl-v3-bridge.service".into());
    for (setting, expected_age) in [(None, 7200u64), (Some(7200), 7200), (Some(14400), 14400)] {
        disable_direct().await?;
        p.reply_age_seconds = setting;

        run(&p, &manager, Mode::Prepare).await?;
        assert!(
            !reply_cfg().await?.allow_direct,
            "{setting:?}: prepare must not repair"
        );

        let error = run(&p, &manager, Mode::Verify).await.unwrap_err();
        assert!(error.to_string().contains("run install apply"), "{error}");
        assert!(
            !reply_cfg().await?.allow_direct,
            "{setting:?}: verify must not repair"
        );

        run(&p, &manager, Mode::Apply).await?;
        let cfg = reply_cfg().await?;
        assert!(
            cfg.allow_direct,
            "{setting:?}: apply must enable allow_direct"
        );
        assert_eq!(cfg.max_age.as_secs(), expected_age);
        assert_eq!(cfg.duplicate_window.as_secs(), expected_age);
        let req = js.get_stream("REQ").await?.cached_info().config.clone();
        assert_eq!(req.duplicate_window.as_secs(), expected_age);

        run(&p, &manager, Mode::Verify).await?;
    }

    // Missing::Refuse must fail without repairing even when ReplyAge::Set is passed.
    disable_direct().await?;
    let age = std::time::Duration::from_secs(14400);
    assert!(
        hub::provision(&js, &layout, Missing::Refuse, ReplyAge::Set(age))
            .await
            .is_err()
    );
    assert!(!reply_cfg().await?.allow_direct);

    // Missing::Add enables allow_direct even with ReplyAge::Keep, and direct reads work.
    hub::provision(&js, &layout, Missing::Add(&BTreeSet::new()), ReplyAge::Keep).await?;
    assert!(reply_cfg().await?.allow_direct);
    let direct = js
        .get_stream("REPLY")
        .await?
        .direct_get_last_for_subject("_reply.test.none")
        .await;
    assert!(
        matches!(
            direct,
            Err(ref e) if e.kind() == async_nats::jetstream::stream::DirectGetErrorKind::NotFound
        ),
        "{direct:?}"
    );
    assert_eq!(manager.starts.get(), 1);
    assert_eq!(manager.reloads.get(), 0);
    Ok(())
}

#[test]
fn interruption_collision_and_validation() -> Result<()> {
    let (dir, p, paths, server) = setup()?;
    let layout = hub::contracts()?;
    let v2 = dir.path().join("old");
    fs::create_dir(&v2)?;
    fs::write(v2.join("keep"), "unchanged")?;
    let plan = || Plan::build(&p, &paths, &server, &layout);
    let mut first = plan()?;
    first.conf.push_str("unknown_field: true\n");
    assert!(first.install(&paths, &server, None).is_err());
    assert_eq!(fs::read_dir(&paths.root)?.count(), 0);
    symlink(&v2, paths.root.join("store"))?;
    assert!(plan().is_err());
    fs::remove_file(paths.root.join("store"))?;
    symlink(v2.join("keep"), paths.unit(HUB))?;
    assert!(plan().is_err());
    fs::remove_file(paths.unit(HUB))?;
    let first = plan()?;
    let staged = |name: &str| {
        first
            .files
            .iter()
            .find(|(file, _)| *file == paths.root.join(name))
            .context("missing staged file")
    };
    let (admin, text) = staged("admin.cred")?;
    write(admin, text)?;
    let (marker, intent) = staged("initializing")?;
    assert!(plan()?.files.iter().any(|(file, _)| file == marker));
    write(marker, "foreign")?;
    assert!(plan().is_err());
    write(marker, intent)?;
    assert!(plan()?.initializing);
    let creds = paths.root.join("credentials");
    DirBuilder::new().mode(0o700).create(&creds)?;
    let (key, data) = staged("credentials/bridge.one.cred")?;
    write(key, data)?;
    let retry = plan()?;
    assert_eq!(retry.keys.admin, first.keys.admin);
    assert!(!retry.files.iter().any(|(file, _)| file == key));
    retry.install(&paths, &server, None)?;
    assert!(fs::read_to_string(key)? == *data);
    assert_eq!(fs::read_to_string(v2.join("keep"))?, "unchanged");
    assert_eq!(fs::read_dir(&v2)?.count(), 1);
    let done = plan()?;
    assert!(done.files.is_empty() && !done.config_changed);
    fs::remove_file(key)?;
    assert!(
        plan()
            .err()
            .context("accepted lost key")?
            .to_string()
            .contains("missing issued key")
    );
    Ok(())
}

#[test]
fn changing_contracts_reconciles_grants_without_rotating_keys() -> Result<()> {
    let (_dir, p, paths, server) = setup()?;
    let mut layout = hub::contracts()?;
    let first = Plan::build(&p, &paths, &server, &layout)?;
    first.install(&paths, &server, None)?;
    let key = paths.root.join("credentials/state.cred");
    let original = fs::read(&key)?;
    layout.requests.retain(|r| r.name != "req.builder.run");
    let next = Plan::build(&p, &paths, &server, &layout)?;
    assert!(next.config_changed);
    assert!(first.conf.contains("req.builder.run") && !next.conf.contains("req.builder.run"));
    let line = next
        .conf
        .lines()
        .find(|l| l.ends_with("# bridge.one"))
        .unwrap();
    assert!(
        line.contains("MSG.NEXT.REQ.req_bridge~one")
            && !line.contains("MSG.NEXT.REQ.req_bridge~two")
    );
    assert_ne!(
        hub::checked_name(&first.conf)?,
        hub::checked_name(&next.conf)?
    );
    next.install(&paths, &server, None)?;
    assert!(fs::read(&key)? == original);
    assert!(!Plan::build(&p, &paths, &server, &layout)?.config_changed);
    fs::write(&key, Credential::generate("state")?.render())?;
    assert!(Plan::build(&p, &paths, &server, &layout).is_err());
    Ok(())
}

#[test]
fn first_profile_keeps_credentials_out_of_worker_roots() -> Result<()> {
    let (_dir, mut p, paths, server) = setup()?;
    let layout = hub::workers(false)?;
    let plan = Plan::build(&p, &paths, &server, &layout)?;
    let base = paths.root.parent().unwrap();
    assert!(!base.join("bin/bridge").exists());
    assert_eq!(plan.dirs.len(), 10);
    plan.install(&paths, &server, None)?;
    for dir in &plan.dirs {
        assert_eq!(dir.metadata()?.mode() & 0o777, 0o700);
        assert!(!paths.root.starts_with(dir) && !dir.starts_with(&paths.root));
    }
    let unit = fs::read_to_string(paths.unit("bridge"))?;
    assert_eq!(unit, include_str!("../tests/bridge.service"));
    check_app(&p.home, &paths.managed, "bridge", false)?;
    let wants = paths.units.join("default.target.wants");
    paths.managed.mkdir(&wants)?;
    let link = wants.join("hgl-v3-bridge.service");
    symlink("../hgl-v3-bridge.service", &link)?;
    assert!(check_app(&p.home, &paths.managed, "bridge", false).is_err());
    check_app(&p.home, &paths.managed, "bridge", true)?;
    fs::remove_file(link)?;
    write(&paths.unit("bridge"), "edited")?;
    assert!(check_app(&p.home, &paths.managed, "bridge", true).is_err());
    write(&paths.unit("bridge"), &unit)?;
    // A CPU weight is the operator's to give, and nothing else is.
    let own = paths.unit("bridge").with_extension("service.d");
    DirBuilder::new().mode(0o700).create(&own)?;
    let weight = own.join("weight.conf");
    write(&weight, "[Service]\nCPUWeight=200\n")?;
    check_app(&p.home, &paths.managed, "bridge", false)?;
    Plan::build(&p, &paths, &server, &layout)?;
    write(&weight, "[Service]\nCPUWeight=200\nNice=5\n")?;
    assert!(check_app(&p.home, &paths.managed, "bridge", false).is_err());
    assert!(Plan::build(&p, &paths, &server, &layout).is_err());
    fs::remove_dir_all(own)?;
    assert!(unit.contains("ConditionFileIsExecutable=%h/.local/share/hgl-v3/bin/bridge"));
    assert!(unit.contains("HGL_AI_HOST_FILE=%h/.local/share/hgl-v3/bridge/host.toml"));
    let settings = fs::read_to_string(base.join("bridge/host.toml"))?;
    let parsed: toml::Value = toml::from_str(&settings)?;
    assert_eq!(parsed["bridge"]["host"].as_str(), Some("one"));
    assert!(!settings.contains(".cred"));
    let path = paths.unit("bridge");
    let stopped = format!(
        "Id=hgl-v3-bridge.service\nLoadState=loaded\nFragmentPath={}\nDropInPaths=\nNeedDaemonReload=no\nActiveState=inactive\nUnitFileState=disabled\nMainPID=0",
        path.display()
    );
    let state = |text: &str| crate::linux::manager(text, &path, &paths.managed, false, true);
    assert_eq!(state(&stopped)?, (None, false));
    assert_eq!(
        state(&stopped.replace("disabled", "enabled"))?,
        (None, true)
    );
    assert_eq!(state(&stopped.replace("inactive", "active"))?, (None, true));
    let mut ids = plan
        .keys
        .users
        .iter()
        .map(|key| key.identity.as_str())
        .collect::<Vec<_>>();
    ids.sort();
    assert_eq!(
        ids,
        [
            "bridge.one",
            "builder",
            "console",
            "coordinator",
            "deploy",
            "deploy",
            "forge",
            "lander",
            "notifier",
            "operator",
            "owner",
            "receiver",
            "rules",
            "scheduler",
            "state",
            "tester",
            "usage",
            "watcher"
        ]
    );
    let load = |name: &str| {
        Credential::load(
            "deploy",
            &paths.root.join(format!("credentials/{name}.cred")),
        )
    };
    assert_ne!(load("deploy")?, load("deploy-agent")?);
    let line = plan
        .conf
        .lines()
        .find(|l| l.ends_with("# bridge.one"))
        .unwrap();
    assert!(line.contains("req.builder.run") && !line.contains("req.lander.land"));
    assert!(plan.conf.contains("\"slack\" {\n    users: [\n    ]"));
    p.host = "other".into();
    assert!(Plan::build(&p, &paths, &server, &layout).is_err());
    p.host = "one".into();
    fs::remove_dir(base.join("tools"))?;
    symlink(&paths.root, base.join("tools"))?;
    assert!(Plan::build(&p, &paths, &server, &layout).is_err());
    Ok(())
}

#[test]
fn planning_rechecks_the_weight_directory_seen_by_the_manager() -> Result<()> {
    let (dir, p, paths, server) = setup()?;
    let layout = hub::contracts()?;
    Plan::build(&p, &paths, &server, &layout)?.install(&paths, &server, None)?;
    let unit = paths.unit(HUB);
    let own = unit.with_extension("service.d");
    let file = own.join("weight.conf");
    let weight = || -> Result<()> {
        fs::create_dir(&own)?;
        fs::set_permissions(&own, fs::Permissions::from_mode(0o755))?;
        fs::write(&file, crate::weight::tests::WEIGHT)?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
        Ok(())
    };
    weight()?;
    let show = format!(
        "Id=hgl-v3-nats.service\nLoadState=loaded\nFragmentPath={}\nDropInPaths={}\n\
         NeedDaemonReload=no\nActiveState=inactive\nUnitFileState=enabled\nMainPID=0",
        unit.display(),
        file.display()
    );
    // Each walk starts with inspection so planning cannot pin the directory for the next case.
    let unchanged = Paths::open(&p)?;
    crate::linux::manager(&show, &unit, &unchanged.managed, true, true)?;
    Plan::build(&p, &unchanged, &server, &layout)?;
    crate::linux::manager(&show, &unit, &paths.managed, true, true)?;
    fs::rename(&own, dir.path().join("before"))?;
    weight()?;
    let error = Plan::build(&p, &paths, &server, &layout)
        .err()
        .context("accepted a replacement weight directory")?;
    assert!(format!("{error:#}").contains("directory replaced"));
    Ok(())
}

#[test]
fn checked_paths_and_new_files_are_not_replaceable() -> Result<()> {
    let (dir, p, paths, server) = setup()?;
    let layout = hub::contracts()?;
    let plan = || Plan::build(&p, &paths, &server, &layout);
    fs::set_permissions(&paths.units, fs::Permissions::from_mode(0o500))?;
    assert!(plan().is_err());
    assert_eq!(fs::read_dir(&paths.root)?.count(), 0);
    fs::set_permissions(&paths.units, fs::Permissions::from_mode(0o700))?;
    let first = plan()?;
    let unit = paths.unit(HUB);
    write(&unit, "collision")?;
    assert!(first.install(&paths, &server, None).is_err());
    assert_eq!(fs::read_to_string(&unit)?, "collision");
    fs::remove_file(&unit)?;
    let retry = plan()?;
    fs::rename(&paths.units, dir.path().join("before"))?;
    DirBuilder::new().mode(0o700).create(&paths.units)?;
    assert!(retry.install(&paths, &server, None).is_err());
    assert!(!unit.exists());
    let fresh = Paths::open(&p)?;
    Plan::build(&p, &fresh, &server, &layout)?.install(&fresh, &server, None)?;
    let foreign = dir.path().join("other");
    fs::create_dir(&foreign)?;
    fs::write(foreign.join("keep"), "untouched")?;
    let account = paths.root.join("store/jetstream/HUB");
    DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&account)?;
    symlink(&foreign, account.join("streams"))?;
    assert!(Plan::build(&p, &fresh, &server, &layout).is_err());
    assert_eq!(fs::read_dir(&foreign)?.count(), 1);
    assert_eq!(fs::read_to_string(foreign.join("keep"))?, "untouched");
    Ok(())
}

#[test]
fn store_files_cannot_replace_jetstream_directories() -> Result<()> {
    let (_dir, p, paths, server) = setup()?;
    let layout = hub::contracts()?;
    Plan::build(&p, &paths, &server, &layout)?.install(&paths, &server, None)?;
    for relative in [
        "jetstream",
        "jetstream/HUB",
        "jetstream/HUB/streams",
        "jetstream/HUB/streams/EVT",
        "jetstream/HUB/streams/EVT/msgs",
        "jetstream/HUB/streams/EVT/obs",
    ] {
        let path = paths.root.join("store").join(relative);
        write(&path, "preserve")?;
        let error = Plan::build(&p, &paths, &server, &layout)
            .err()
            .context("accepted file collision")?;
        let at = path.canonicalize()?;
        assert_eq!(
            error.to_string(),
            format!(
                "unsafe store entry {}: it is a file in place of a JetStream directory",
                at.display()
            )
        );
        assert_eq!(fs::read_to_string(&path)?, "preserve");
        fs::remove_file(&path)?;
        DirBuilder::new().mode(0o700).create(&path)?;
    }
    Plan::build(&p, &paths, &server, &layout)?;
    Ok(())
}

struct FixtureManager {
    dir: PathBuf,
    server: PathBuf,
    profile: Profile,
    hub: std::cell::RefCell<Option<hgl_ai_kit::testing::hub_process::TestHub>>,
    starts: std::cell::Cell<usize>,
    reloads: std::cell::Cell<usize>,
    interrupt: std::cell::Cell<bool>,
    /// How often the sweep was started.
    sweeps: std::cell::Cell<usize>,
    enabled: std::cell::Cell<bool>,
    credit: std::cell::Cell<u64>,
    /// The bytes free on the store's disk, where a test states them.
    free: std::cell::Cell<Option<u64>>,
    busy: std::cell::RefCell<Vec<String>>,
}

impl FixtureManager {
    fn new(dir: &OwnedDir, server: PathBuf, p: &Profile) -> Self {
        Self {
            dir: dir.path().into(),
            server,
            profile: p.clone(),
            hub: Default::default(),
            starts: Default::default(),
            reloads: Default::default(),
            interrupt: Default::default(),
            sweeps: Default::default(),
            enabled: Default::default(),
            credit: Default::default(),
            free: Default::default(),
            busy: Default::default(),
        }
    }

    fn launch(&self, conf: &str) {
        if let Some(mut old) = self.hub.take() {
            old.stop_graceful();
        }
        let hub = HubOptions::conf(conf.replace("127.0.0.1:0", "127.0.0.1:-1"))
            .dir(&self.dir)
            .start();
        self.hub.replace(Some(hub));
        self.starts.set(self.starts.get() + 1);
    }

    /// `profile` with the port that the running server chose for its monitor.
    fn monitored_with(&self, profile: &Profile) -> Result<Profile> {
        let mut profile = profile.clone();
        let logs = fs::read_to_string(self.dir.join("nats-server.stderr"))?;
        let addr = logs
            .lines()
            .find_map(|l| l.split_once("Starting http monitor on ").map(|(_, a)| a))
            .context("monitor")?;
        profile.monitor = addr.parse::<std::net::SocketAddr>()?.port();
        Ok(profile)
    }

    /// The profile with the port that the running server chose for its monitor.
    fn monitored(&self) -> Result<Profile> {
        self.monitored_with(&self.profile)
    }

    /// The running server reads `conf`, with what `launch` changed in its file.
    fn reload(&self, conf: &str) -> Result<()> {
        let hub = self.hub.borrow();
        let hub = hub.as_ref().context("no hub")?;
        let old = fs::read_to_string(hub.conf_path())?;
        let ports = old.lines().find(|l| l.starts_with("ports_file_dir"));
        let conf = conf
            .replace("127.0.0.1:0", "127.0.0.1:-1")
            .replace("\nport: 0\n", "\nport: -1\n");
        fs::write(
            hub.conf_path(),
            format!("{conf}\n{}\n", ports.context("ports file")?),
        )?;
        self.reloads.set(self.reloads.get() + 1);
        // SAFETY: the hub is a child of this process and not reaped yet.
        ensure!(unsafe { libc::kill(hub.pid() as libc::pid_t, libc::SIGHUP) } == 0);
        Ok(())
    }
}

impl Manager for FixtureManager {
    fn server(&self) -> &Path {
        &self.server
    }
    fn url(&self) -> String {
        self.hub.borrow().as_ref().unwrap().url().into()
    }
    fn loaded(&self) -> Result<String> {
        crate::linux::loaded(&self.monitored()?)
    }
    fn health(&self, paths: &Paths) -> Result<()> {
        crate::linux::health(&self.monitored()?, paths)
    }
    fn live_limits_match(&self, p: &Profile, paths: &Paths) -> Result<bool> {
        crate::linux::live_limits_match(&self.monitored_with(p)?, paths)
    }
    fn inspect(&self, paths: &Paths, installed: bool) -> Result<Option<u32>> {
        if installed {
            for role in services().filter(|role| *role != sweep::ROLE) {
                ensure!(paths.unit(role).is_file(), "missing unit");
            }
        }
        Ok(self.hub.borrow().as_ref().map(|h| h.pid()))
    }
    fn busy(&self) -> Vec<String> {
        self.busy.borrow().clone()
    }
    fn capacity(&self, paths: &Paths, _: u64, storage: u64) -> Result<()> {
        paths.managed.check_store(&paths.root)?;
        self.credit.set(storage);
        match self.free.get() {
            Some(free) => crate::linux::store_fits(&self.profile, storage, free),
            None => Ok(()),
        }
    }
    fn control(&self, args: &[&str]) -> Result<String> {
        match args {
            ["daemon-reload"] => ensure!(!self.interrupt.replace(false), "interrupted"),
            ["enable", SERVICE] => self.enabled.set(true),
            ["enable", sweep::SERVICE] => {}
            ["start", "--no-block", sweep::SERVICE] => self.sweeps.set(self.sweeps.get() + 1),
            ["is-enabled", SERVICE] if self.enabled.get() => return Ok("enabled".into()),
            ["start" | "restart", SERVICE] => {
                let paths = Paths::open(&self.profile)?;
                self.launch(&fs::read_to_string(paths.root.join("nats.conf"))?);
            }
            ["kill", "--signal=HUP", SERVICE] => {
                let paths = Paths::open(&self.profile)?;
                self.reload(&fs::read_to_string(paths.root.join("nats.conf"))?)?;
            }
            _ => anyhow::bail!("unexpected control call"),
        }
        Ok(String::new())
    }
}

#[tokio::test]
async fn manager_recovers_after_config_rename_and_rejects_unrelated_generation() -> Result<()> {
    let (dir, mut p, paths, server) = setup()?;
    let mut manager = FixtureManager::new(&dir, server, &p);
    run(&p, &manager, Mode::Prepare).await?;
    assert_eq!(fs::read_dir(&paths.root)?.count(), 0);
    run(&p, &manager, Mode::Apply).await?;
    run(&p, &manager, Mode::Verify).await?;
    let layout = hub::contracts()?;
    let first = Plan::build(&p, &paths, &manager.server, &layout)?;
    let generation = fs::read(paths.root.join("generation"))?;
    let base = paths.root.parent().unwrap();
    let file = base.join("bridge/host.toml");
    let pristine = fs::read_to_string(&file)?;
    write(&file, &format!("{pristine}\n[unknown]\n"))?;
    assert!(Plan::build(&p, &paths, &manager.server, &layout).is_err());
    write(&file, &pristine)?;
    {
        let mut staged = crate::client::Host::open_at(p.home.clone(), false)?;
        let settings =
            crate::client::Settings::bootstrap(&p.host, &p.account, &hub::endpoint(&first.conf)?);
        let (keys, hosts, name) = staged.audit(&settings)?;
        assert_eq!(keys.users, first.keys.users);
        assert_eq!(hosts, p.hosts());
        assert_eq!(name, hub::checked_name(&first.conf)?);
        staged.save(&settings)?;
    }
    let completed = fs::read_to_string(&file)?;
    assert_ne!(completed, pristine);
    run(&p, &manager, Mode::Verify).await?;
    assert_eq!(fs::read(paths.root.join("generation"))?, generation);
    assert_eq!(fs::read_to_string(&file)?, completed);
    write(&file, &format!("{completed}\n[unknown]\n"))?;
    assert!(Plan::build(&p, &paths, &manager.server, &layout).is_err());
    write(&file, &completed)?;
    {
        let (_, js) = first.keys.admin(&manager.url()).await?;
        js.get_key_value("doc_builder")
            .await?
            .put("keep", "persisted".into())
            .await?;
    }
    run(&p, &manager, Mode::Apply).await?;
    assert_eq!(manager.starts.get(), 1);
    // Smaller, which the hub takes only by a restart.
    p.file_mib -= 1;
    manager.profile.file_mib = p.file_mib;
    manager.interrupt.set(true);
    let error = run(&p, &manager, Mode::Apply).await.unwrap_err();
    assert_eq!(error.to_string(), "interrupted");
    let pending = Plan::build(&p, &paths, &manager.server, &layout)?;
    assert_ne!(
        hub::checked_name(&pending.conf)?,
        hub::checked_name(&first.conf)?
    );
    assert!(run(&p, &manager, Mode::Verify).await.is_err());
    run(&p, &manager, Mode::Apply).await?;
    run(&p, &manager, Mode::Verify).await?;
    assert_eq!(manager.starts.get(), 2);
    let final_plan = Plan::build(&p, &paths, &manager.server, &layout)?;
    assert_eq!(first.keys.users, final_plan.keys.users);
    {
        let (_, js) = first.keys.admin(&manager.url()).await?;
        let kv = js.get_key_value("doc_builder").await?;
        assert_eq!(kv.get("keep").await?, Some("persisted".into()));
    }
    let foreign =
        final_plan
            .conf
            .replacen(&hub::checked_name(&final_plan.conf)?, "hgl-v3-unrelated", 1);
    manager.launch(&foreign);
    p.file_mib += 1;
    let error = run(&p, &manager, Mode::Apply).await.unwrap_err();
    assert_eq!(error.to_string(), "unknown running generation");
    assert_eq!(manager.starts.get(), 3);
    assert_eq!(
        fs::read_to_string(paths.root.join("nats.conf"))?,
        final_plan.conf
    );
    Ok(())
}

#[tokio::test]
async fn only_authenticated_jetstream_storage_reduces_required_space() -> Result<()> {
    let (dir, p, paths, server) = setup()?;
    let manager = FixtureManager::new(&dir, server, &p);
    run(&p, &manager, Mode::Apply).await?;
    let other = paths.root.join("store/copy.bak");
    write(&other, &"x".repeat(2 << 20))?;
    run(&p, &manager, Mode::Prepare).await?;
    assert_eq!(manager.credit.get(), 0);
    let plan = Plan::build(&p, &paths, &manager.server, &hub::contracts()?)?;
    let expected = {
        let (_, js) = plan.keys.admin(&manager.url()).await?;
        js.get_key_value("doc_builder")
            .await?
            .put("data", vec![1u8; 32 << 10].into())
            .await?;
        js.query_account().await?.storage
    };
    assert!(expected > 0 && expected < 2 << 20);
    run(&p, &manager, Mode::Apply).await?;
    assert_eq!(manager.credit.get(), expected);
    manager.hub.take().unwrap().stop_graceful();
    crate::managed::BLOCKS.set(Some(u64::MAX));
    run(&p, &manager, Mode::Prepare).await?;
    // A stopped hub states no figure, so what its messages occupy counts.
    let held = manager.credit.get();
    assert!(held >= expected && held < 2 << 20, "{held}");
    assert_eq!(other.metadata()?.len(), 2 << 20);
    Ok(())
}

#[tokio::test]
async fn interrupted_config_can_be_revised_or_reverted_on_either_side_of_rename() -> Result<()> {
    let (dir, original, paths, server) = setup()?;
    let mut manager = FixtureManager::new(&dir, server, &original);
    run(&original, &manager, Mode::Apply).await?;
    let layout = hub::contracts()?;
    let mut candidate = original.clone();
    candidate.file_mib -= 1;
    let mut revised = candidate.clone();
    revised.file_mib -= 1;
    let journal = paths.root.join("generation");
    let live = fs::read_to_string(&journal)?;

    // Crash after recording intent but before replacing the config.
    let second = Plan::build(&candidate, &paths, &manager.server, &layout)?;
    paths
        .managed
        .write(&journal, &second.intent(Some(&live))?, Some(&live))?;
    assert!(run(&original, &manager, Mode::Verify).await.is_err());
    run(&original, &manager, Mode::Apply).await?;
    assert_eq!(fs::read_to_string(&journal)?, live);

    // Crash after rename, then revert to what already runs. The hub may have taken more
    // since its start, which its name does not show, so it starts again.
    manager.interrupt.set(true);
    assert_eq!(
        run(&candidate, &manager, Mode::Apply)
            .await
            .unwrap_err()
            .to_string(),
        "interrupted"
    );
    run(&original, &manager, Mode::Prepare).await?;
    run(&original, &manager, Mode::Apply).await?;
    run(&original, &manager, Mode::Verify).await?;
    assert_eq!(manager.starts.get(), 2);
    let live = fs::read_to_string(&journal)?;

    // The live G1 must remain authorized while replacing an unactivated G2
    // with G3, even through another interruption on each side of the rename.
    manager.interrupt.set(true);
    assert_eq!(
        run(&candidate, &manager, Mode::Apply)
            .await
            .unwrap_err()
            .to_string(),
        "interrupted"
    );
    run(&revised, &manager, Mode::Prepare).await?;
    let third = Plan::build(&revised, &paths, &manager.server, &layout)?;
    paths.managed.write(
        &journal,
        &third.intent(Some(&live))?,
        third.journal.as_deref(),
    )?;
    manager.interrupt.set(true);
    assert_eq!(
        run(&revised, &manager, Mode::Apply)
            .await
            .unwrap_err()
            .to_string(),
        "interrupted"
    );
    manager.profile = revised.clone();
    run(&revised, &manager, Mode::Apply).await?;
    run(&revised, &manager, Mode::Verify).await?;
    assert_eq!(manager.starts.get(), 3);
    assert_eq!(
        fs::read_to_string(&journal)?,
        hub::checked_name(&third.conf)?
    );
    Ok(())
}

#[tokio::test]
async fn removed_bridge_is_revoked_before_purge_and_recovery_keeps_other_work() -> Result<()> {
    let (dir, mut p, paths, server) = setup()?;
    p.other_hosts.push("two".into());
    let manager = FixtureManager::new(&dir, server, &p);
    run(&p, &manager, Mode::Apply).await?;
    let key = paths.root.join("credentials/bridge.two.cred");
    let local = paths.root.join("credentials/bridge.one.cred");
    let before = fs::read(&local)?;
    let layout = hub::contracts()?;
    let first = Plan::build(&p, &paths, manager.server(), &layout)?;
    {
        let (_, js) = first.keys.admin(&manager.url()).await?;
        for subject in [
            "_req.builder.two.ask.run",
            "_req.bridge.two.pass.run",
            "_req.bridge.one.ask.run",
            "req.tester.run",
        ] {
            js.publish(subject, "work".into()).await?.await?;
        }
    }
    p.other_hosts.clear();
    assert!(run(&p, &manager, Mode::Apply).await.is_err());
    p.remove_hosts.push("two".into());
    let original = fs::read_to_string(&key)?;
    let changed = format!(
        "# issued by {} for bridge.two\n{}",
        first.keys.admin.public_key(),
        Credential::generate("bridge.two")?.render()
    );
    write(&key, &changed)?;
    assert!(Plan::build(&p, &paths, manager.server(), &layout).is_err());
    write(&key, &original)?;
    manager.interrupt.set(true);
    assert!(run(&p, &manager, Mode::Apply).await.is_err());
    assert!(key.exists());
    write(&key, &changed)?;
    assert!(run(&p, &manager, Mode::Apply).await.is_err());
    assert_eq!(fs::read_to_string(&key)?, changed);
    write(&key, &original)?;
    p.remove_hosts.clear();
    assert!(run(&p, &manager, Mode::Apply).await.is_err());
    p.remove_hosts.push("two".into());
    run(&p, &manager, Mode::Apply).await?;
    run(&p, &manager, Mode::Apply).await?;
    assert!(!key.exists());
    assert_eq!(fs::read(local)?, before);
    let done = Plan::build(&p, &paths, manager.server(), &layout)?;
    assert!(!done.conf.contains("# bridge.two"));
    let (_, js) = done.keys.admin(&manager.url()).await?;
    assert_eq!(js.get_stream("REQ").await?.cached_info().state.messages, 2);
    Ok(())
}

#[tokio::test]
async fn established_store_loss_never_reprovisions() -> Result<()> {
    let (dir, p, paths, server) = setup()?;
    let manager = FixtureManager::new(&dir, server, &p);
    run(&p, &manager, Mode::Apply).await?;
    let layout = hub::contracts()?;
    let first = Plan::build(&p, &paths, manager.server(), &layout)?;
    let (_, js) = first.keys.admin(&manager.url()).await?;
    js.delete_stream("KV_doc_builder").await?;
    assert!(run(&p, &manager, Mode::Apply).await.is_err());
    assert!(js.get_stream("KV_doc_builder").await.is_err());
    manager.hub.take().unwrap().stop_graceful();
    fs::rename(paths.root.join("store"), dir.path().join("lost"))?;
    DirBuilder::new()
        .mode(0o700)
        .create(paths.root.join("store"))?;
    assert!(run(&p, &manager, Mode::Apply).await.is_err());
    assert_eq!(manager.starts.get(), 1);
    Ok(())
}

#[tokio::test]
async fn connection_refusal_survives_context() -> Result<()> {
    let keys = Keys {
        admin: Credential::generate("admin")?,
        users: vec![],
        apart: vec![],
    };
    let error = keys
        .admin("nats://127.0.0.1:0")
        .await
        .err()
        .context("unexpected hub")?;
    assert!(crate::offline(&error.context("health")));
    Ok(())
}

#[tokio::test]
async fn removal_checks_deliveries_before_revocation_and_recovers_after_restart() -> Result<()> {
    use async_nats::jetstream::consumer::pull;
    use futures::TryStreamExt;
    let (dir, mut p, paths, server) = setup()?;
    p.other_hosts.push("two".into());
    let manager = FixtureManager::new(&dir, server, &p);
    run(&p, &manager, Mode::Apply).await?;
    let layout = hub::contracts()?;
    let active = Plan::build(&p, &paths, manager.server(), &layout)?;
    let key = paths.root.join("credentials/bridge.two.cred");
    let intent = paths.root.join("retiring-two");
    let bridge = NatsHub::connect_with(
        &manager.url(),
        &Credential::load("bridge.two", &key)?,
        std::sync::Arc::new(hgl_ai_kit::UtcClock),
    )
    .await?;
    drop(bridge.requests("bridge").await?);
    drop(bridge);
    let (_, js) = active.keys.admin(&manager.url()).await?;
    let req = js.get_stream("REQ").await?;
    let consumer = req
        .get_consumer::<pull::Config>("req_bridge~two")
        .await
        .map_err(anyhow::Error::from_boxed)?;
    // The hub acks a publish before the consumer counts it, so a `fetch`, which
    // never waits, can find nothing. Leave a pull waiting, then publish.
    let pull = || async {
        let mut batch = consumer.batch().max_messages(1).messages().await?;
        js.publish("_req.bridge.two.ask.health", "health".into())
            .await?
            .await?;
        batch
            .try_next()
            .await
            .map_err(anyhow::Error::from_boxed)?
            .context("missing delivery")
    };
    let message = pull().await?;
    p.other_hosts.clear();
    p.remove_hosts.push("two".into());
    assert!(
        run(&p, &manager, Mode::Apply)
            .await
            .unwrap_err()
            .to_string()
            .contains("unsettled deliveries")
    );
    assert!(!intent.exists() && key.exists());
    assert_eq!(
        fs::read_to_string(paths.root.join("nats.conf"))?,
        active.conf
    );
    assert_eq!(manager.starts.get(), 1);
    message
        .double_ack()
        .await
        .map_err(|_| anyhow::anyhow!("ack"))?;
    crate::requests::check_removal(&req, "two").await?;
    // Model a pull racing the last check, then a crash after activation.
    let next = Plan::build(&p, &paths, manager.server(), &layout)?;
    next.install(
        &paths,
        manager.server(),
        Some(&hub::checked_name(&active.conf)?),
    )?;
    drop(pull().await?);
    js.publish("_req.bridge.one.ask.health", "keep".into())
        .await?
        .await?;
    assert!(run(&p, &manager, Mode::RecoverRemoval).await.is_err());
    manager.launch(&next.conf);
    let (_, js) = next.keys.admin(&manager.url()).await?;
    let req = js.get_stream("REQ").await?;
    let info = req.consumer_info("req_bridge~two").await?;
    assert_eq!((info.num_ack_pending, info.num_waiting), (1, 0));
    assert!(run(&p, &manager, Mode::Apply).await.is_err());
    assert!(intent.exists() && key.exists());
    assert_eq!(js.get_stream("REQ").await?.cached_info().state.messages, 2);
    // The installer that began the removal knew no sweep.
    let unit = paths.unit(sweep::ROLE);
    fs::remove_file(&unit)?;
    p.sweep = Some(sweep::Settings::of(Some("marker_hours = 48"))?);
    run(&p, &manager, Mode::RecoverRemoval).await?;
    assert!(!unit.exists() && !paths.root.join(sweep::FILE).exists());
    assert!(!intent.exists() && !key.exists());
    assert!(req.consumer_info("req_bridge~two").await.is_err());
    assert_eq!(js.get_stream("REQ").await?.cached_info().state.messages, 1);
    run(&p, &manager, Mode::Apply).await?;
    assert!(unit.exists() && paths.root.join(sweep::FILE).exists());
    assert_eq!(manager.starts.get(), 2);
    Ok(())
}

#[test]
fn installed_worker_pins_block_scope_change_before_grant_updates() -> Result<()> {
    let (_dir, p, paths, server) = setup()?;
    let layout = hub::workers(false)?;
    let first = Plan::build(&p, &paths, &server, &layout)?;
    first.install(&paths, &server, None)?;
    let host = crate::client::Host::open_at(p.home.clone(), false)?;
    crate::client::install_workers(host, &layout)?;
    let plan = Plan::build(&p, &paths, &server, &layout)?;
    assert!(!plan.config_changed);
    for change in ["tester", "builder", "both"] {
        let mut next = layout.clone();
        for u in &mut next.units {
            if crate::requests::WORKERS.contains(&u.unit.as_str())
                && (change == "both" || change == u.unit)
            {
                u.per_host = true;
            }
        }
        let error = Plan::build(&p, &paths, &server, &next)
            .err()
            .context("accepted a pinned singleton")?;
        assert!(
            error.to_string().contains("credential incompatible"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(paths.root.join("nats.conf"))?,
            first.conf
        );
        for unit in crate::requests::WORKERS {
            assert!(
                !paths
                    .root
                    .join(format!("credentials/{unit}.one.cred"))
                    .exists()
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn dropped_hub_during_access_and_account_checks_exits_ten() -> Result<()> {
    use async_nats::jetstream::context::{AccountError, AccountErrorKind};
    use std::{process::ExitCode, sync::Arc};
    let (dir, p, paths, server) = setup()?;
    let manager = FixtureManager::new(&dir, server, &p);
    run(&p, &manager, Mode::Apply).await?;
    let layout = hub::contracts()?;
    let plan = Plan::build(&p, &paths, manager.server(), &layout)?;
    let (_, js) = plan.keys.admin(&manager.url()).await?;
    let connect = |name: &str| -> Result<Credential> {
        Credential::load(name, &paths.root.join(format!("credentials/{name}.cred")))
            .map_err(Into::into)
    };
    let clock = Arc::new(hgl_ai_kit::UtcClock);
    let operator =
        NatsHub::connect_with(&manager.url(), &connect("operator")?, clock.clone()).await?;
    let state = NatsHub::connect_with(&manager.url(), &connect("state")?, clock).await?;
    hub::check_access(&operator, &layout).await?;
    hub::check_access(&state, &layout).await?;
    manager.hub.take().unwrap().stop_graceful();
    let (denial, read, account) = tokio::join!(
        hub::check_access(&operator, &layout),
        hub::check_access(&state, &layout),
        js.query_account()
    );
    for e in [
        denial.unwrap_err(),
        read.unwrap_err(),
        account.context("JetStream admin access").unwrap_err(),
        anyhow::Error::new(AccountError::from(AccountErrorKind::TimedOut)),
    ] {
        assert_eq!(crate::error_exit(&e), ExitCode::from(10), "{e:?}");
    }
    assert_eq!(
        crate::error_exit(&anyhow::Error::new(AccountError::from(
            AccountErrorKind::Other
        ))),
        ExitCode::FAILURE
    );
    Ok(())
}

// Contracts from before an identity was added, as an older installer has them.
fn before(unit: &str) -> Result<Layout> {
    let mut layout = hub::contracts()?;
    let n = layout.units.len();
    layout.units.retain(|u| u.unit != unit);
    assert_eq!(layout.units.len(), n - 1);
    Ok(layout)
}

#[tokio::test]
async fn an_established_hub_takes_a_new_identity_and_keeps_the_rest() -> Result<()> {
    let (dir, p, paths, server) = setup()?;
    let manager = FixtureManager::new(&dir, server, &p);
    run_with(&p, &manager, Mode::Apply, before("receiver")?).await?;
    let creds = paths.root.join("credentials");
    let keys = || -> Result<std::collections::BTreeMap<PathBuf, Vec<u8>>> {
        fs::read_dir(&creds)?
            .map(|e| Ok((e.as_ref().unwrap().path(), fs::read(e?.path())?)))
            .collect()
    };
    let old_keys = keys()?;
    let layout = hub::contracts()?;
    let hub_of = |name: &str| {
        let key = Credential::load(name, &creds.join(format!("{name}.cred")));
        let url = manager.url();
        async move {
            let clock = std::sync::Arc::new(ScriptedClock::at_epoch());
            NatsHub::connect_with(&url, &key?, clock)
                .await
                .map_err(anyhow::Error::from)
        }
    };
    let grants = |conf: &str, id: &str| {
        let mark = format!("  # {id}");
        let line = conf.lines().find(|l| l.ends_with(&mark)).unwrap();
        let (_, rest) = line.split_once("publish: { allow: [").unwrap();
        let (list, _) = rest.split_once("] }").unwrap();
        list.split(", ").map(str::to_owned).collect::<BTreeSet<_>>()
    };
    let old_conf = fs::read_to_string(paths.root.join("nats.conf"))?;
    hub_of("state")
        .await?
        .doc_create("doc.state.keep", serde_json::json!({"n": 1}))
        .await?;

    // A hub from before the record of buckets: its configuration names them.
    let record = || fs::read_to_string(paths.root.join(BUCKETS));
    let full = record()?;
    fs::remove_file(paths.root.join(BUCKETS))?;
    run_with(&p, &manager, Mode::Verify, before("receiver")?).await?;
    assert!(record().is_err());
    run_with(&p, &manager, Mode::Apply, before("receiver")?).await?;
    let accounts = |text: &str| text.lines().map(str::to_owned).collect::<BTreeSet<_>>();
    assert!(accounts(&record()?).is_superset(&accounts(&full)));
    // What a snapshot says of this hub: its own buckets, not today's.
    assert_eq!(crate::plan::buckets(&p.home)?, full);
    assert!(!full.contains("receiver"));
    assert_eq!(manager.starts.get(), 1);

    // Every older bucket must be there, whatever is new.
    assert!(run(&p, &manager, Mode::Verify).await.is_err());
    run(&p, &manager, Mode::Prepare).await?;
    assert!(keys()? == old_keys);
    let admin = Plan::build(&p, &paths, &manager.server, &layout)?
        .keys
        .admin;
    let admin = Keys {
        admin,
        users: vec![],
        apart: vec![],
    };
    {
        let (_, js) = admin.admin(&manager.url()).await?;
        js.delete_stream("KV_doc_usage").await?;
        assert!(run(&p, &manager, Mode::Apply).await.is_err());
        assert!(js.get_stream("KV_doc_usage").await.is_err());
        // A hub that was stopped at the start meets this check first.
        let new = BTreeSet::from(["receiver".to_owned()]);
        let late = hub::provision(&js, &layout, Missing::Add(&new), ReplyAge::Keep).await;
        assert!(late.is_err());
        assert!(js.get_stream("KV_doc_receiver").await.is_err());
        hub::provision(&js, &before("receiver")?, Missing::Create, ReplyAge::Keep).await?;
    }

    // Stopped after the config change, on a hub that had no record. The next run still knows what is new.
    fs::remove_file(paths.root.join(BUCKETS))?;
    manager.interrupt.set(true);
    assert!(run(&p, &manager, Mode::Apply).await.is_err());
    assert!(!record()?.contains("receiver"));
    assert_eq!(manager.starts.get(), 1);
    // The same with the new configuration already running.
    manager.launch(&fs::read_to_string(paths.root.join("nats.conf"))?);
    let error = run(&p, &manager, Mode::Verify).await.unwrap_err();
    assert_eq!(error.to_string(), "service drift");
    run(&p, &manager, Mode::Apply).await?;
    run(&p, &manager, Mode::Verify).await?;
    assert!(record()?.contains("\nreceiver"));

    let new_keys = keys()?;
    assert_eq!(new_keys.len(), old_keys.len() + 1);
    assert!(old_keys.iter().all(|(k, v)| new_keys.get(k) == Some(v)));
    let conf = fs::read_to_string(paths.root.join("nats.conf"))?;
    for key in &Plan::build(&p, &paths, &manager.server, &layout)?
        .keys
        .users
    {
        if key.identity != "receiver" {
            assert!(grants(&conf, &key.identity).is_superset(&grants(&old_conf, &key.identity)));
        }
    }
    let kept = hub_of("state").await?.doc_get("doc.state.keep").await?;
    assert_eq!(kept.context("lost document")?.value["n"], 1);

    // The bucket is as the layout makes it.
    let (_, js) = admin.admin(&manager.url()).await?;
    let config = |name: &'static str| {
        let js = js.clone();
        async move {
            let mut c = js
                .get_stream(name)
                .await
                .unwrap()
                .cached_info()
                .config
                .clone();
            c.name.clear();
            c.subjects.clear();
            c
        }
    };
    assert_eq!(
        config("KV_doc_receiver").await,
        config("KV_doc_usage").await
    );

    // Its own rows only: it reads events and publishes none of the forge's.
    let receiver = hub_of("receiver").await?;
    let forge = hub_of("forge").await?;
    let event = || Draft::new("evt.forge.pr", serde_json::json!({}));
    forge.publish(event()).await?;
    let denied = receiver.publish(event()).await;
    assert!(matches!(denied, Err(HubError::Denied { .. })), "{denied:?}");
    let last = receiver.events_tail().await?;
    let read = receiver.read_at(&last).await?.context("unread event")?;
    assert_eq!(read.env.sender, "forge");

    let starts = manager.starts.get();
    run(&p, &manager, Mode::Apply).await?;
    assert_eq!((manager.starts.get(), keys()?), (starts, new_keys));
    js.delete_stream("KV_doc_receiver").await?;
    assert!(run(&p, &manager, Mode::Apply).await.is_err());
    assert!(js.get_stream("KV_doc_receiver").await.is_err());
    Ok(())
}

#[tokio::test]
async fn running_services_stay_only_if_nothing_needs_a_stop() -> Result<()> {
    let (dir, mut p, paths, server) = setup()?;
    p.other_hosts = vec!["two".into()];
    let manager = FixtureManager::new(&dir, server, &p);
    run_with(&p, &manager, Mode::Apply, before("receiver")?).await?;

    // The hub's own files give the profile that made it.
    let (generation, mut found) = profile(&p.home)?;
    let conf = fs::read_to_string(paths.root.join("nats.conf"))?;
    assert_eq!(generation, hub::checked_name(&conf)?);
    found.account = p.account.clone();
    assert_eq!(found.sweep.take(), Some(Default::default()));
    assert_eq!(toml::to_string(&found)?, toml::to_string(&p)?);
    assert!(profile(dir.path()).is_err());

    manager.busy.replace(vec!["rules".into()]);
    let link = enabled(&paths, "rules")?;
    for mode in [Mode::Prepare, Mode::Apply, Mode::Verify] {
        run_with(&p, &manager, mode, before("receiver")?).await?;
    }
    // Not a link to its own definition.
    fs::remove_file(&link)?;
    symlink(paths.unit("state"), &link)?;
    let why = run_with(&p, &manager, Mode::Prepare, before("receiver")?).await;
    assert_eq!(why.unwrap_err().to_string(), "enable link collision");
    fs::remove_file(&link)?;
    enabled(&paths, "rules")?;
    for mode in [Mode::Switch, Mode::RecoverRemoval] {
        let result = run_with(&p, &manager, mode, before("receiver")?).await;
        let why = result.unwrap_err().to_string();
        assert!(why.starts_with("stop and disable") && why.ends_with("rules"));
    }
    // Without a directory that every hub has. It is named, and nothing is written.
    let tools = paths.root.with_file_name("tools");
    fs::remove_dir(&tools)?;
    let why = run(&p, &manager, Mode::Apply).await.unwrap_err();
    let named = format!("{} is not there", tools.display());
    assert!(why.to_string().contains(&named), "{why}");
    assert_eq!(fs::read_to_string(paths.root.join("nats.conf"))?, conf);
    assert!(!tools.exists());
    assert_eq!((manager.starts.get(), manager.reloads.get()), (1, 0));
    Ok(())
}

/// The link that `systemctl --user enable` makes for a service.
fn enabled(paths: &Paths, unit: &str) -> Result<PathBuf> {
    let file = paths.unit(unit);
    let wants = paths.units.join("default.target.wants");
    if !wants.exists() {
        paths.managed.mkdir(&wants)?;
    }
    let link = wants.join(file.file_name().unwrap());
    symlink(&file, &link)?;
    Ok(link)
}

/// The hub as an installer left it that knew no service `unit`: no key, no line
/// in the configuration and no service definition. Its bucket was made.
fn without(paths: &Paths, unit: &str) -> Result<String> {
    let conf = fs::read_to_string(paths.root.join("nats.conf"))?;
    let (_, body) = conf.split_once('\n').context("header")?;
    let mark = format!("  # {unit}");
    let lines = body.lines().filter(|l| !l.ends_with(&mark));
    let body: String = lines.map(|l| format!("{l}\n")).collect();
    use sha2::Digest;
    let name = format!("hgl-v3-{:x}", sha2::Sha256::digest(&body));
    let old = format!("server_name: {name}\n{body}");
    write(&paths.root.join("nats.conf"), &old)?;
    write(&paths.root.join("generation"), &name)?;
    fs::remove_file(paths.root.join(format!("credentials/{unit}.cred")))?;
    fs::remove_file(paths.unit(unit))?;
    Ok(old)
}

#[tokio::test]
async fn a_new_key_reaches_a_running_hub_by_a_reload_and_no_service_is_stopped() -> Result<()> {
    let (dir, mut p, paths, server) = setup()?;
    let manager = FixtureManager::new(&dir, server, &p);
    run(&p, &manager, Mode::Apply).await?;
    without(&paths, "console")?;
    without(&paths, "scheduler")?;
    without(&paths, "watcher")?;
    without(&paths, "owner")?;
    let old = without(&paths, "notifier")?;
    manager.launch(&old);
    let (starts, pid) = (manager.starts.get(), manager.inspect(&paths, false)?);
    let name = hub::checked_name(&old)?;
    manager.busy.replace(vec!["state".into(), "rules".into()]);
    enabled(&paths, "state")?;
    enabled(&paths, "rules")?;

    // Services that wait on the hub all the while, as they do.
    let creds = paths.root.join("credentials");
    let connect = async |name: &str| -> Result<NatsHub> {
        let key = Credential::load(name, &creds.join(format!("{name}.cred")))?;
        let clock = std::sync::Arc::new(hgl_ai_kit::UtcClock);
        Ok(NatsHub::connect_with(&manager.url(), &key, clock).await?)
    };
    let raw = Credential::load("rules", &creds.join("rules.cred"))?;
    let raw = async_nats::ConnectOptions::new()
        .nkey(raw.keypair().seed()?)
        .custom_inbox_prefix(raw.inbox_prefix())
        .connect(manager.url())
        .await?;
    let connects = || {
        let connects = &raw.statistics().connects;
        connects.load(std::sync::atomic::Ordering::Relaxed)
    };
    assert_eq!(connects(), 1);
    let state = connect("state").await?;
    let operator = connect("operator").await?;
    let mut asks = state.requests("state").await?;
    let waiting = tokio::spawn(async move { asks.next().await });

    // Another change still needs them stopped, also together with a new key.
    p.file_mib -= 1;
    let why = run(&p, &manager, Mode::Apply).await.unwrap_err();
    assert!(why.to_string().contains("must change while"), "{why}");
    p.file_mib += 1;
    let read = || fs::read_to_string(paths.root.join("nats.conf"));
    assert_eq!(read()?, old);

    run(&p, &manager, Mode::Prepare).await?;
    let why = run(&p, &manager, Mode::Verify).await.unwrap_err();
    assert!(why.to_string().contains("run install apply"), "{why}");
    assert_eq!(read()?, old);

    // Stopped after the new file, before the hub read it. The next run knows.
    manager.interrupt.set(true);
    assert!(run(&p, &manager, Mode::Apply).await.is_err());
    assert_eq!(manager.reloads.get(), 0);
    assert_ne!(read()?, old);
    assert!(connect("notifier").await.is_err());
    assert!(connect("scheduler").await.is_err());
    assert!(connect("watcher").await.is_err());
    assert!(connect("owner").await.is_err());
    assert!(connect("console").await.is_err());
    assert!(run(&p, &manager, Mode::Verify).await.is_err());
    run(&p, &manager, Mode::Apply).await?;
    run(&p, &manager, Mode::Verify).await?;
    assert_eq!((manager.reloads.get(), manager.starts.get()), (2, starts));
    assert_eq!(manager.inspect(&paths, true)?, pid);
    assert_eq!(hub::checked_name(&read()?)?, name);
    assert_eq!(fs::read_to_string(paths.root.join("generation"))?, name);
    run(&p, &manager, Mode::Apply).await?;
    assert_eq!(manager.reloads.get(), 2);

    // The one that waited gets its request, and no connection was lost.
    connect("console").await?;
    let scheduler = connect("scheduler").await?;
    scheduler.doc_get("doc.rules.rules").await?;
    scheduler
        .doc_create("doc.scheduler.begun", serde_json::json!({}))
        .await?;
    check_app(&p.home, &paths.managed, "scheduler", false)?;
    for unit in ["watcher", "owner"] {
        let hub = connect(unit).await?;
        hub.doc_get("doc.rules.rules").await?;
        hub.doc_create(&format!("doc.{unit}.begun"), serde_json::json!({}))
            .await?;
        check_app(&p.home, &paths.managed, unit, false)?;
    }
    let notifier = connect("notifier").await?;
    notifier
        .doc_create("doc.notifier.begun", serde_json::json!({}))
        .await?;
    let now = operator.clock().now();
    let health = Draft::new("req.state.health", serde_json::json!({}));
    let ask = operator.request(health, now + std::time::Duration::from_secs(60));
    let (answer, got) = tokio::join!(ask, async {
        let taken = waiting.await?.context("no request")??;
        let request = taken.message.as_ref().ok().context("malformed")?;
        assert_eq!(request.env.kind, "req.state.health");
        state
            .answer(
                request,
                serde_json::json!({"id": request.env.id, "state": "done"}),
            )
            .await?;
        taken.ack().await?;
        anyhow::Ok(())
    });
    got?;
    assert!(matches!(answer?, hgl_ai_kit::Answer::Reply(_)));
    assert_eq!(connects(), 1);

    // An edited header is refused, and a full change gives a name of its own.
    let conf = read()?;
    let edited = conf.replacen(&name, "hgl-v3-other", 1);
    assert!(hub::checked_name(&edited).is_err());
    manager.busy.replace(vec![]);
    p.file_mib -= 1;
    let next = Plan::build(&p, &paths, &manager.server, &hub::contracts()?)?;
    assert!(!next.change.only_adds() && next.config_changed);
    assert_ne!(hub::checked_name(&next.conf)?, name);
    Ok(())
}

/// hgl-ai#3931: the console's key moves to a login of its own while the services run. It
/// may send the requests granted by the contracts once it moves.
#[tokio::test]
async fn the_consoles_key_can_ask_from_its_own_login() -> Result<()> {
    use crate::console::{self, Files, Handover};
    let (dir, p, paths, server) = setup()?;
    let manager = FixtureManager::new(&dir, server, &p);
    run(&p, &manager, Mode::Apply).await?;
    let creds = paths.root.join("credentials");
    let earlier = Credential::load("console", &creds.join("console.cred"))?;
    let conf = || fs::read_to_string(paths.root.join("nats.conf"));
    let old = conf()?;
    let clock = || std::sync::Arc::new(hgl_ai_kit::UtcClock);
    let connect =
        async |key: &Credential| NatsHub::connect_with(&manager.url(), key, clock()).await;
    let ask = async |key: &Credential, name: &str| -> Result<_> {
        let hub = connect(key).await?;
        let draft = Draft::new(name, serde_json::json!({}));
        Ok(hub.request(draft, hub.clock().now()).await)
    };
    let denied = |answer: &hgl_ai_kit::hub::Result<_>| {
        matches!(
            answer,
            Err::<hgl_ai_kit::Answer, _>(HubError::Denied { .. })
        )
    };
    assert!(denied(&ask(&earlier, "req.lander.land").await?));

    // A service that stays connected all the while, and one that is enabled.
    let rules = Credential::load("rules", &creds.join("rules.cred"))?;
    let raw = async_nats::ConnectOptions::new()
        .nkey(rules.keypair().seed()?)
        .custom_inbox_prefix(rules.inbox_prefix())
        .connect(manager.url())
        .await?;
    manager.busy.replace(vec!["rules".into()]);
    enabled(&paths, "rules")?;

    // The console's login makes its key once, and nobody else can read it.
    let own = dir.path().join("console");
    DirBuilder::new().mode(0o700).create(&own)?;
    let key = console::key(&own, "console")?;
    assert_eq!(console::key(&own, "console")?, key);
    let file = own.join("console.cred");
    assert_eq!(file.metadata()?.mode() & 0o7777, 0o600);
    let given = Credential::load("console", &file)?;
    assert_eq!(given.public_key(), key);

    // The old console runs under the hub's login, and stops.
    let runs = std::cell::Cell::new(true);
    let control = |args: &[&str]| -> Result<String> {
        Ok(match args[0] {
            "show" if runs.get() => "active",
            "show" => "inactive",
            "disable" => {
                runs.set(false);
                ""
            }
            _ => "disabled",
        }
        .into())
    };
    let handover = |key: &str| Handover {
        login: "page".into(),
        key: key.into(),
    };
    // What root keeps. A file of the hub's login says nothing.
    let by_root = p.home.join("by-root");
    DirBuilder::new().mode(0o755).create(&by_root)?;
    let kept = by_root.join("console-key.toml");
    let keep_for = |home: &Path, key: &str| -> Result<()> {
        let text = toml::to_string(&hub::Kept {
            account: "svc".into(),
            home: home.into(),
            key: key.into(),
        })?;
        fs::write(&kept, text)?;
        Ok(fs::set_permissions(
            &kept,
            fs::Permissions::from_mode(0o644),
        )?)
    };
    let keep = |key: &str| keep_for(&p.home, key);
    {
        let host = crate::client::Host::open_at(p.home.clone(), false)?;
        let seed = given.keypair().seed()?;
        assert!(console::hand_over(&host, "console", &handover(&seed), control).is_err());
        // Neither does what root keeps for the hub of another home.
        keep_for(&p.home.join("other"), &key)?;
        let own = creds.join("console-key.toml");
        fs::write(&own, fs::read_to_string(&kept)?.replace("/other", ""))?;
        assert_eq!(host.apart("console")?, None);
        assert!(crate::components::apart(&host).is_empty());
        fs::remove_file(own)?;
        assert!(console::hand_over(&host, "console", &handover(&key), control).is_err());
        let agents = Credential::generate("console")?.public_key();
        keep(&agents)?;
        assert!(console::hand_over(&host, "console", &handover(&key), control).is_err());
        assert!(runs.get() && creds.join("console.cred").exists());
        keep(&key)?;
        for (path, mode) in [(&kept, 0o664), (&by_root, 0o777)] {
            let before = path.metadata()?.permissions();
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
            let said = host.apart("console").unwrap_err().to_string();
            assert!(said.contains("only root can change"), "{said}");
            fs::set_permissions(path, before)?;
        }
        // A sign-in under the console's login that is still pending.
        let pending = crate::logins::signing_in(&host, "page", None)?;
        let said = console::hand_over(&host, "console", &handover(&key), control);
        let said = said.unwrap_err().to_string();
        assert!(
            said.contains("a sign-in under page is in progress"),
            "{said}"
        );
        assert!(runs.get() && creds.join("console.cred").exists());
        drop(pending);
        // Root sets the login apart before this, so none begins until there is a service.
        console::no_agent(&crate::root_of(&p.home), "page")?;
        let apart = by_root.join(hub::login_file("console"));
        fs::write(&apart, "page\n")?;
        fs::set_permissions(&apart, fs::Permissions::from_mode(0o644))?;
        let said = console::no_agent(&crate::root_of(&p.home), "page")
            .unwrap_err()
            .to_string();
        assert!(said.contains("the own login of console"), "{said}");
        console::no_agent(&crate::root_of(&p.home), "svc")?;
        console::hand_over(&host, "console", &handover(&key), control)?;
        console::hand_over(&host, "console", &handover(&key), control)?;
    }
    assert!(!runs.get() && !creds.join("console.cred").exists());

    let (starts, pid) = (manager.starts.get(), manager.inspect(&paths, false)?);
    run(&p, &manager, Mode::Prepare).await?;
    manager.interrupt.set(true);
    assert!(run(&p, &manager, Mode::Apply).await.is_err());
    run(&p, &manager, Mode::Apply).await?;
    run(&p, &manager, Mode::Verify).await?;
    assert_eq!((manager.reloads.get(), manager.starts.get()), (2, starts));
    assert_eq!(manager.inspect(&paths, true)?, pid);
    let connects = &raw.statistics().connects;
    assert_eq!(connects.load(std::sync::atomic::Ordering::Relaxed), 1);

    // The earlier key is retired. The new one can send the contracted requests.
    assert!(connect(&earlier).await.is_err());
    let layout = hub::contracts()?;
    let console = "console".to_owned();
    let asks = layout.requests.iter();
    let asks: Vec<_> = asks.filter(|r| r.senders.contains(&console)).collect();
    assert!(asks.iter().any(|r| r.name == "req.owner.answer"));
    for request in asks {
        let answer = ask(&given, &request.name.replace('*', "rules")).await?;
        assert!(answer.is_ok(), "{}: {answer:?}", request.name);
    }

    assert!(denied(&ask(&given, "req.lander.land").await?));

    // Only the console line and the generated server name change.
    let now = conf()?;
    let others = |conf: &str| -> Vec<String> {
        let lines = conf.lines().skip(1).filter(|l| !l.ends_with("  # console"));
        lines.map(str::to_owned).collect()
    };
    assert_eq!(others(&now), others(&old));
    let line = |conf: &str| {
        conf.lines()
            .find(|l| l.ends_with("  # console"))
            .unwrap()
            .to_owned()
    };
    assert!(!line(&now).contains("req.lander.land") && !line(&old).contains("req.lander.land"));

    // Its settings, where only it reads them, and its key on the hub.
    let files = Files {
        url: manager.url(),
        settings: toml::from_str("port = 900\n[sign_in]\nusers = [{ email = 'o@example.com' }]")?,
    };
    console::files(&own, &files).await?;
    assert_eq!(own.join("host.toml").metadata()?.mode() & 0o7777, 0o600);
    assert_eq!(own.join("sign-in").metadata()?.mode() & 0o7777, 0o700);

    // The installer's other commands take the hub as it is now. A lost key is made anew.
    {
        let host = crate::client::Host::open_at(p.home.clone(), false)?;
        let settings =
            crate::client::Settings::bootstrap(&p.host, &p.account, &hub::endpoint(&now)?);
        let (keys, _, _) = host.audit(&settings)?;
        assert_eq!(keys.apart, [("console".to_owned(), key.clone())]);
        assert_eq!(crate::components::apart(&host), ["console"]);
        // The user manager still has the old service, which must not come back.
        let wait = Some(std::time::Duration::ZERO);
        let start = crate::start::run(&host, &["console"], wait, |args| panic!("{args:?}"));
        let why = start.await.unwrap_err().to_string();
        assert!(why.contains("a login of its own here"), "{why}");
        fs::remove_file(&file)?;
        assert!(console::files(&own, &files).await.is_err());
        let again = console::key(&own, "console")?;
        assert_ne!(again, key);
        keep(&again)?;
        console::hand_over(&host, "console", &handover(&again), control)?;
    }
    run(&p, &manager, Mode::Apply).await?;
    console::files(&own, &files).await?;
    assert!(connect(&given).await.is_err());
    assert_eq!((manager.reloads.get(), manager.starts.get()), (4, starts));

    // Root takes the console away from this hub (hgl-ai#4193). It is as before the handover:
    // a key of this login, by a reload, which asks nothing.
    let last = Credential::load("console", &file)?;
    fs::remove_file(&kept)?;
    run(&p, &manager, Mode::Prepare).await?;
    assert!(!creds.join("console.cred").exists());
    run(&p, &manager, Mode::Apply).await?;
    run(&p, &manager, Mode::Verify).await?;
    assert_eq!((manager.reloads.get(), manager.starts.get()), (6, starts));
    assert!(connect(&last).await.is_err());
    let back = Credential::load("console", &creds.join("console.cred"))?;
    assert!(denied(&ask(&back, "req.owner.answer").await?));
    // The key of any other service has to be restored.
    let lost = creds.join("rules.cred");
    let text = fs::read_to_string(&lost)?;
    fs::remove_file(&lost)?;
    let why = run(&p, &manager, Mode::Prepare).await.unwrap_err();
    assert!(why.to_string().contains("missing issued key"), "{why}");
    write(&lost, &text)?;
    Ok(())
}

/// hgl-ai#4347: no login with agents ever holds the release's key. The hub knows it only once
/// root keeps its public half, and takes it by a reload, while everything runs on.
#[tokio::test]
async fn the_releases_key_is_never_in_the_hubs_login_and_joins_a_running_hub() -> Result<()> {
    use crate::console::{self, Handover};
    let (dir, p, paths, server) = setup()?;
    let manager = FixtureManager::new(&dir, server, &p);
    run(&p, &manager, Mode::Apply).await?;
    let conf = || fs::read_to_string(paths.root.join("nats.conf"));
    let line = |conf: &str| conf.lines().find(|l| l.ends_with("  # release")).is_some();
    let credentials = paths.root.join("credentials/release.cred");
    assert!(!line(&conf()?) && !credentials.exists());
    manager.busy.replace(vec!["rules".into()]);
    enabled(&paths, "rules")?;

    let own = dir.path().join("release");
    DirBuilder::new().mode(0o700).create(&own)?;
    let key = console::key(&own, "release")?;
    assert!(
        console::reaches(&own, "release", &manager.url())
            .await
            .is_err()
    );
    let by_root = p.home.join("by-root");
    DirBuilder::new().mode(0o755).create(&by_root)?;
    let kept = by_root.join("release-key.toml");
    let text = toml::to_string(&hub::Kept {
        account: "svc".into(),
        home: p.home.clone(),
        key: key.clone(),
    })?;
    let given = Handover {
        login: "own".into(),
        key: key.clone(),
    };
    // No service of this login has the name, so there is nothing to stop.
    let control = |args: &[&str]| -> Result<String> {
        match args[0] {
            "show" => Ok("inactive".into()),
            "is-enabled" => anyhow::bail!("no such service"),
            _ => panic!("{args:?}"),
        }
    };
    {
        let host = crate::client::Host::open_at(p.home.clone(), false)?;
        assert!(console::hand_over(&host, "release", &given, control).is_err());
        assert!(crate::components::apart(&host).is_empty());
        fs::write(&kept, text)?;
        fs::set_permissions(&kept, fs::Permissions::from_mode(0o644))?;
        console::hand_over(&host, "release", &given, control)?;
    }
    let starts = manager.starts.get();
    run(&p, &manager, Mode::Prepare).await?;
    run(&p, &manager, Mode::Apply).await?;
    run(&p, &manager, Mode::Verify).await?;
    assert_eq!((manager.reloads.get(), manager.starts.get()), (2, starts));
    assert!(line(&conf()?) && !credentials.exists());
    console::reaches(&own, "release", &manager.url()).await?;

    // Doctor and the installer's other commands know it by what root keeps.
    let host = crate::client::Host::open_at(p.home.clone(), false)?;
    let endpoint = hub::endpoint(&conf()?)?;
    let settings = crate::client::Settings::bootstrap(&p.host, &p.account, &endpoint);
    let (keys, _, _) = host.audit(&settings)?;
    assert_eq!(keys.apart, [("release".to_owned(), key)]);
    let apart = crate::components::apart(&host);
    assert_eq!(apart, ["release"]);
    let rows = crate::components::rows(&settings, &Default::default(), &apart);
    let own = rows.iter().filter(|c| c.name == "release service");
    assert_eq!((own.count(), rows.len()), (1, hub::APPLICATIONS.len() + 1));
    // `hub stop` asks the host's manager for it, and for no other.
    struct Runs;
    impl crate::sys::System for Runs {
        fn run(&self, cmd: &crate::sys::Cmd) -> std::io::Result<crate::sys::Output> {
            let own = "hgl-v3-release.service";
            assert!(cmd.line().ends_with(&format!("UnitFileState {own}")));
            let said = format!("Id={own}\nActiveState=active\nUnitFileState=enabled\n");
            Ok(crate::sys::Output::success(said))
        }
    }
    let busy = crate::components::busy_beside(&Runs, &crate::root_of(&p.home), &p.home)?;
    assert!(
        busy.len() == 1 && busy[0].starts_with("release "),
        "{busy:?}"
    );
    drop(host);

    // To take it away: root's file goes, and the hub's key with it once the services stop.
    fs::remove_file(&kept)?;
    let why = run(&p, &manager, Mode::Prepare).await.unwrap_err();
    assert!(why.to_string().contains("the key of release"), "{why}");
    manager.busy.replace(vec![]);
    run(&p, &manager, Mode::Apply).await?;
    run(&p, &manager, Mode::Verify).await?;
    assert!(!line(&conf()?));
    let host = crate::client::Host::open_at(p.home.clone(), false)?;
    assert!(crate::components::apart(&host).is_empty());
    Ok(())
}
