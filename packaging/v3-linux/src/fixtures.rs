use super::*;
use hgl_ai_kit::testing::hub_process::{HubOptions, OwnedDir, nats_server};
use std::os::unix::fs::symlink;

fn setup() -> Result<(OwnedDir, Profile, Paths, PathBuf)> {
    let dir = OwnedDir::new("hub-fixture")?;
    let home = dir.path().join("service");
    for part in [
        ".config/systemd/user",
        ".local/share/hgl-v3/nats",
        ".local/state/hgl-v3/logs",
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
        hosts: vec!["one".into(), "two".into()],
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
    let plan = Plan::build(&p, &paths, &server, &layout)?;
    plan.install(&paths, &server)?;
    let conf = fs::read_to_string(paths.root.join("nats.conf"))?;
    assert!(
        conf.contains("max_memory_store: 134217728") && conf.contains("max_file_store: 268435456")
    );
    assert!(!conf.contains("seed ="));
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
    plan.keys.access(hub.url(), &layout).await?;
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
fn changing_hosts_reconciles_grants_without_rotating_other_keys() -> Result<()> {
    let (_dir, mut p, paths, server) = setup()?;
    let layout = hub::contracts()?;
    let first = Plan::build(&p, &paths, &server, &layout)?;
    first.install(&paths, &server)?;
    let builder = paths.root.join("credentials/builder.cred");
    let original = fs::read(&builder)?;
    p.hosts = vec!["two".into(), "three".into()];
    let next = Plan::build(&p, &paths, &server, &layout)?;
    assert!(next.config_changed);
    assert!(next.conf.contains("# bridge.three\n") && !next.conf.contains("# bridge.one\n"));
    let line = next
        .conf
        .lines()
        .find(|l| l.ends_with("# bridge.three"))
        .unwrap();
    assert!(
        line.contains("MSG.NEXT.REQ.req_bridge~three")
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
