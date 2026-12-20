use super::*;
use hgl_ai_kit::testing::hub_process::{HubOptions, OwnedDir, nats_server};
use hgl_ai_kit::{Clock, Draft, Hub, HubError, ScriptedClock, hub::nats::NatsHub};
use std::os::unix::fs::symlink;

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
        client: 0,
        local: 0,
        monitor: 0,
        memory_mib: 128,
        file_mib: 256,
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
    plan.install(&paths, &server)?;
    let conf = fs::read_to_string(paths.root.join("nats.conf"))?;
    assert!(
        conf.contains("max_memory_store: 134217728") && conf.contains("max_file_store: 268435456")
    );
    assert!(!conf.contains("seed =") && !conf.contains("websocket"));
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
    hub::provision(&js, &layout, true).await?;
    assert_eq!(js.query_account().await?.streams, 21);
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
    assert_eq!(js.get_stream("REQ").await?.cached_info().state.messages, 0);
    let kv = js.get_key_value("doc_builder").await?;
    kv.put("keep", "data".into()).await?;
    let again = Plan::build(&p, &paths, &server, &layout)?;
    assert!(again.files.is_empty() && !again.config_changed);
    hub::provision(&js, &layout, true).await?;
    hub::provision(&js, &layout, false).await?;
    assert_eq!(kv.get("keep").await?, Some("data".into()));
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
    assert!(first.install(&paths, &server).is_err());
    assert_eq!(fs::read_dir(&paths.root)?.count(), 0);
    symlink(&v2, paths.root.join("store"))?;
    assert!(plan().is_err());
    fs::remove_file(paths.root.join("store"))?;
    symlink(v2.join("keep"), paths.unit(HUB))?;
    assert!(plan().is_err());
    fs::remove_file(paths.unit(HUB))?;
    let first = plan()?;
    let (marker, text) = &first.files[0];
    write(marker, text)?;
    let creds = paths.root.join("credentials");
    DirBuilder::new().mode(0o700).create(&creds)?;
    let (key, data) = &first.files[1];
    write(key, data)?;
    let retry = plan()?;
    assert_eq!(retry.keys.admin, first.keys.admin);
    assert!(!retry.files.iter().any(|(file, _)| file == key));
    retry.install(&paths, &server)?;
    assert!(fs::read_to_string(key)? == *data);
    assert_eq!(fs::read_to_string(v2.join("keep"))?, "unchanged");
    assert_eq!(fs::read_dir(&v2)?.count(), 1);
    let done = plan()?;
    assert!(done.files.is_empty() && !done.config_changed);
    fs::remove_file(key)?;
    assert!(plan().is_err());
    Ok(())
}

#[test]
fn changing_contracts_reconciles_grants_without_rotating_keys() -> Result<()> {
    let (_dir, p, paths, server) = setup()?;
    let mut layout = hub::contracts()?;
    let first = Plan::build(&p, &paths, &server, &layout)?;
    first.install(&paths, &server)?;
    let builder = paths.root.join("credentials/builder.cred");
    let original = fs::read(&builder)?;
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
    next.install(&paths, &server)?;
    assert!(fs::read(&builder)? == original);
    assert!(!Plan::build(&p, &paths, &server, &layout)?.config_changed);
    fs::write(&builder, Credential::generate("builder")?.render())?;
    assert!(Plan::build(&p, &paths, &server, &layout).is_err());
    Ok(())
}

#[test]
fn first_profile_keeps_credentials_out_of_worker_roots() -> Result<()> {
    let (_dir, mut p, paths, server) = setup()?;
    let layout = hub::contracts()?;
    let plan = Plan::build(&p, &paths, &server, &layout)?;
    let base = paths.root.parent().unwrap();
    assert!(!base.join("bin/bridge").exists());
    assert_eq!(plan.dirs.len(), 10);
    plan.install(&paths, &server)?;
    for dir in &plan.dirs {
        assert_eq!(dir.metadata()?.mode() & 0o777, 0o700);
        assert!(!paths.root.starts_with(dir) && !dir.starts_with(&paths.root));
    }
    let unit = fs::read_to_string(paths.unit("bridge"))?;
    assert!(unit.contains("ConditionFileIsExecutable=%h/.local/share/hgl-v3/bin/bridge"));
    assert!(unit.contains("HGL_AI_HOST_FILE=%h/.local/share/hgl-v3/bridge/host.toml"));
    let settings = fs::read_to_string(base.join("bridge/host.toml"))?;
    let parsed: toml::Value = toml::from_str(&settings)?;
    assert_eq!(parsed["bridge"]["host"].as_str(), Some("one"));
    assert!(!settings.contains(".cred"));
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
            "coordinator",
            "deploy",
            "deploy",
            "forge",
            "lander",
            "operator",
            "rules",
            "state",
            "tester",
            "usage"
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
    assert!(plan.conf.contains("\"console\" {\n    users: [\n    ]"));
    p.host = "other".into();
    assert!(Plan::build(&p, &paths, &server, &layout).is_err());
    p.host = "one".into();
    fs::remove_dir(base.join("tools"))?;
    symlink(&paths.root, base.join("tools"))?;
    assert!(Plan::build(&p, &paths, &server, &layout).is_err());
    Ok(())
}

#[test]
fn ssh_transport_is_noninteractive_and_treats_profile_as_data() -> Result<()> {
    let dir = OwnedDir::new("ssh-fixture")?;
    let ssh = dir.path().join("ssh");
    write(&ssh, "#!/bin/sh\nprintf '%s\\n' \"$*\"\ncat\n")?;
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700))?;
    let profile = dir.path().join("private");
    write(&profile, "literal $(exit 1)")?;
    let call = |account: &str| {
        Command::new("sh")
            .arg("install.sh")
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .args(["prepare", "fixture", account, "/opt/example/hgl-v3-linux"])
            .arg(&profile)
            .stdin(Stdio::null())
            .output()
    };
    let result = call("svc")?;
    assert!(result.status.success());
    let out = String::from_utf8(result.stdout)?;
    assert!(out.contains(
        "BatchMode=yes -o StrictHostKeyChecking=yes fixture sudo -n -H -u svc -- /usr/bin/env -i"
    ));
    assert!(out.ends_with("hgl-v3-linux prepare\nliteral $(exit 1)"));
    assert!(!call("root")?.status.success());
    assert!(!call("svc;false")?.status.success());
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o644))?;
    assert!(!call("svc")?.status.success());
    Ok(())
}
