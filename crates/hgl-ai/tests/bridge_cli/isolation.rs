use super::*;
use hgl_ai_bus::{
    Bus, BusError, InboxRelease, ReleaseDecision, ReleaseEntry, ReleaseFence, parse_credential,
};
use hgl_ai_install::{
    nats::{Auth, render_conf},
    users::{Registry, Role as HubRole},
};
use std::io::{BufRead, BufReader};

fn row(name: &str, role: Role) -> SeatConfig {
    SeatConfig {
        name: Seat::new(name).unwrap(),
        role,
        headless: role == Role::Controller,
        binding: Binding {
            runtime: Runtime::Codex,
            family: None,
            tier: Some(Tier::Fast),
            model: None,
            effort: None,
            profile: None,
        },
        cost: None,
        qualities: Vec::new(),
        fallback: vec![],
        memcap_gb: None,
    }
}

#[test]
fn alternate_config_cannot_start_or_add_a_worker() {
    let d = Scratch::new("privileged");
    let (mut cfg, path) = config(&d.0, "nats://127.0.0.1:1", &d.0.join("hub.token"));
    let account = d.0.join("hgl-ai");
    std::fs::create_dir(&account).unwrap();
    let run = |args: &[&str]| {
        hgl(&path, args)
            .env("XDG_CONFIG_HOME", &d.0)
            .output()
            .unwrap()
    };
    let add = |name, role| {
        run(&[
            "seat",
            "add",
            name,
            "--role",
            role,
            "--runtime",
            "codex",
            "--tier",
            "fast",
        ])
    };
    cfg.seats.push(row("w1", Role::Implementor));
    cfg.save(&path).unwrap();
    let wrong_role = run(&[
        "server",
        "user",
        "add",
        "worker",
        "--role",
        "seat",
        "--seat",
        "x",
        "--dry-run",
    ]);
    assert!(
        !wrong_role.status.success() && err(&wrong_role).contains("--seat"),
        "{}",
        err(&wrong_role)
    );
    let check = run(&[
        "config",
        "check",
        path.to_str().unwrap(),
        "--credential-role",
        "controller",
    ]);
    assert!(
        !check.status.success() && out(&check).contains("w1"),
        "{}",
        out(&check)
    );
    std::fs::write(
        account.join("private.cred"),
        "role = \"controller\"\nseat = \"claude\"\n",
    )
    .unwrap();
    let refused = run(&["bridge", "run"]);
    assert!(
        !refused.status.success()
            && err(&refused).contains("private.cred")
            && err(&refused).contains("w1"),
        "{}",
        err(&refused)
    );
    cfg.seats.clear();
    cfg.save(&path).unwrap();
    let added = add("claude", "controller");
    assert!(added.status.success(), "{}", err(&added));
    let refused = add("w1", "implementor");
    assert!(
        !refused.status.success() && err(&refused).contains("w1"),
        "{}",
        err(&refused)
    );
    assert_eq!(Config::load(&path).unwrap().seats.len(), 1);
    std::fs::write(account.join("restart.cred"), "role = host-restart").unwrap();
    let refused = run(&["bridge", "run"]);
    assert!(
        !refused.status.success()
            && err(&refused).contains("restart.cred")
            && err(&refused).contains("claude"),
        "{}",
        err(&refused)
    );
}

/// A fresh process for each command environment, including the default config.
#[tokio::test]
async fn writer_checks_both_configs() {
    use hgl_ai_bus::privilege::{Privilege, writer_credential};
    if let Some(path) = std::env::var_os("TEST_WRITER_CONFIG") {
        let path = PathBuf::from(path);
        let cfg = Config::load(&path).unwrap();
        let result = writer_credential(&cfg, &path, Privilege::Controller);
        if let Ok(reason) = std::env::var("TEST_WRITER_REFUSAL") {
            let error = result.unwrap_err().to_string();
            assert!(error.contains(&reason), "{error}");
        } else {
            let writer = Bus::connect_configured(&cfg, Some(result.unwrap()))
                .await
                .unwrap();
            assert_eq!(writer.credential_role(), Some("controller"));
            assert_eq!(
                Bus::connect(&cfg).await.unwrap().credential_role(),
                Some("seat")
            );
        }
        return;
    }
    let d = Scratch::new("writer-files");
    let root = &d.0;
    let dir = root.join("hgl-ai");
    std::fs::create_dir(&dir).unwrap();
    let mut users = Registry::default();
    let seat = Seat::new("claude").unwrap();
    let ordinary = users.issue("ordinary", HubRole::Seat, false).unwrap();
    let writer = users
        .issue_for_seat("writer", HubRole::Controller, false, Some(&seat))
        .unwrap();
    let hub = start(root, &users);
    let token = dir.join("hub.token");
    std::fs::write(&token, &ordinary).unwrap();
    std::fs::write(dir.join("writer.cred"), writer).unwrap();
    let (mut cfg, path) = config(&dir, &hub.url, &token);
    cfg.seats.push(row("claude", Role::Controller));
    cfg.save(&path).unwrap();
    let mut other = cfg.clone();
    other.github.controller = "ctl2".into();
    other.seats[0].name = Seat::new("ctl2").unwrap();
    let second = dir.join("other.toml");
    other.save(&second).unwrap();
    let check = |file: &Path, credential: Option<&Path>, reason: Option<&str>| {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "isolation::writer_checks_both_configs"])
            .env("TEST_WRITER_CONFIG", file)
            .env("XDG_CONFIG_HOME", root)
            .env_remove("HGL_AI_HUB_CREDENTIAL")
            .env_remove("TEST_WRITER_REFUSAL");
        if let Some(p) = credential {
            cmd.env("HGL_AI_HUB_CREDENTIAL", p);
        }
        if let Some(s) = reason {
            cmd.env("TEST_WRITER_REFUSAL", s);
        }
        let o = cmd.output().unwrap();
        assert!(o.status.success(), "{} {}", out(&o), err(&o));
    };
    check(&path, None, None);
    check(&path, Some(&token), Some("requires role controller"));
    check(&second, None, Some("ctl2"));
    let refused = hgl(&second, &["bridge", "run"])
        .env("XDG_CONFIG_HOME", root)
        .output()
        .unwrap();
    assert!(
        !refused.status.success() && err(&refused).contains("ctl2"),
        "{}",
        err(&refused)
    );
    // Reverse the files. The supplied rows now pass but the default still fails.
    other.save(&path).unwrap();
    cfg.save(&second).unwrap();
    check(&second, None, Some("ctl2"));
    let refused = hgl(&second, &["bridge", "run"])
        .env("XDG_CONFIG_HOME", root)
        .output()
        .unwrap();
    assert!(
        !refused.status.success() && err(&refused).contains("ctl2"),
        "{}",
        err(&refused)
    );
}

fn start(root: &Path, users: &Registry) -> Hub {
    let store = root.join("store");
    std::fs::create_dir_all(&store).unwrap();
    Hub::start_conf(
        root,
        render_conf("127.0.0.1", 0, &store, &Auth::Accounts(users)),
        String::new(),
    )
    .unwrap()
}

fn setup(root: &Path, url: &str, ordinary: &str, release: &str, writer: Option<&str>) -> PathBuf {
    let dir = root.join("hgl-ai");
    std::fs::create_dir_all(&dir).unwrap();
    let sys = hgl_ai_install::RealSystem::new(
        hgl_ai_install::Env::with_profile(
            dir.join("config.toml"),
            hgl_ai_config::install::InstallProfile::legacy().clone(),
        )
        .unwrap(),
    );
    let save = |name: &str, value: &str| {
        let path = dir.join(name);
        hgl_ai_install::users::write_cred(&sys, &path, value).unwrap();
        path
    };
    let token = save("hub.token", ordinary);
    let release = save("controller-bridge.cred", release);
    if let Some(writer) = writer {
        save("writer.cred", writer);
    }
    let (mut cfg, path) = config(&dir, url, &token);
    cfg.controller.credential_file = Some(release.display().to_string());
    cfg.seats.push(row("claude", Role::Controller));
    cfg.save(&path).unwrap();
    fake_codex(&dir, "cat >> \"$CODEX_HOME/prompts\"");
    path
}

// Persist an outstanding decision with the outgoing lease and then serve it
// through the actual replacement bridge. The outgoing connection stays live.
async fn handoff(admin: &Bus, authority: &Bus, path: &Path, generation: u64, reload: bool) {
    let dir = path.parent().unwrap();
    let root = dir.parent().unwrap();
    let mut cfg = Config::load(path).unwrap();
    let seat = cfg.controller().unwrap();
    let lock = hgl_ai_proto::seat_lock_key(&seat);
    let lease = admin.lock_acquire(&lock, "previous").await.unwrap();
    let seq = admin
        .send(&Note::new(
            Seat::new("coord").unwrap(),
            seat.clone(),
            Kind::Note,
            format!("[coord] Alert: already handled {generation}"),
        ))
        .await
        .unwrap()
        .seq;
    let pending = InboxRelease {
        fence: Some(ReleaseFence {
            generation,
            lease_token: lease.record().token.clone(),
        }),
        decisions: [(
            seq,
            ReleaseEntry {
                decision: ReleaseDecision::Ack,
                decided_at: chrono::Utc::now(),
            },
        )]
        .into(),
        ..Default::default()
    };
    let (_, rev) = authority.inbox_release_get(&seat).await.unwrap();
    let rev = authority
        .inbox_release_update(&seat, &pending, rev)
        .await
        .unwrap();
    assert!(lease.release().await.unwrap());
    let key = hgl_ai_bus::inbox_release_key(&seat);
    let mut changes = admin.state_watch(&[&key]).await.unwrap();
    let mut bridge = Daemon(
        bridge_command_with(root, dir, path, &[])
            .env("XDG_CONFIG_HOME", root)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut log = BufReader::new(bridge.0.stderr.take().unwrap())
        .lines()
        .map(Result::unwrap);
    // Adoption and settlement each persist one index revision.
    for _ in 0..2 {
        assert_eq!(changes.next().await.unwrap().unwrap(), key);
    }
    let (settled, revision) = authority.inbox_release_get(&seat).await.unwrap();
    assert!(settled.is_empty());
    let fence = settled.fence.unwrap();
    assert_eq!(fence.generation, generation + 1);
    assert_eq!(admin.inbox_settled_through(&seat).await.unwrap(), Some(seq));
    assert!(matches!(
        admin.lock_acquire(&lock, "previous").await,
        Err(BusError::Held { .. })
    ));
    assert!(matches!(
        authority.inbox_release_update(&seat, &pending, rev).await,
        Err(BusError::Conflict { .. })
    ));
    let mut lines = vec![];
    if reload {
        cfg.seats.push(row("w1", Role::Implementor));
        cfg.save(path).unwrap();
        let rejected = log.by_ref().find(|line| {
            lines.push(line.clone());
            line.contains("keeping the current seats")
        });
        assert!(
            rejected.is_some_and(|line| line.contains("w1")),
            "{lines:?}"
        );
        assert!(admin.lock_get("seat.w1").await.unwrap().is_none());
        cfg.seats.pop();
        cfg.save(path).unwrap();
    }
    assert_eq!(
        admin.lock_get(&lock).await.unwrap().unwrap().token,
        fence.lease_token
    );
    assert_eq!(
        authority.inbox_release_get(&seat).await.unwrap().1,
        revision
    );
    stop_bridge(bridge, &|| lines.join("\n"));
    lines.extend(log);
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.contains("carrying out saved release decision"))
            .count(),
        1,
        "{lines:?}"
    );
    assert!(!codex_home(dir).join("prompts").exists());
    assert!(admin.lock_get(&lock).await.unwrap().is_none());
}

#[tokio::test]
async fn move_back_out_move_again_then_rekey() {
    let d = Scratch::new("controller-move");
    let root = &d.0;
    let mut users = Registry::default();
    let admin_key = users.issue("admin", HubRole::Admin, false).unwrap();
    let ordinary = users.issue("ordinary", HubRole::Seat, false).unwrap();
    let original = users
        .issue("release", HubRole::ControllerBridge, false)
        .unwrap();
    let writer = users
        .issue_for_seat(
            "writer",
            HubRole::Controller,
            false,
            Some(&Seat::new("claude").unwrap()),
        )
        .unwrap();
    let mut hub = start(root, &users);
    let admin = Bus::connect_with(&hub.url, parse_credential(&admin_key).unwrap())
        .await
        .unwrap();
    admin.provision().await.unwrap();
    let authority = Bus::connect_with(&hub.url, parse_credential(&original).unwrap())
        .await
        .unwrap();
    let shared = setup(&root.join("shared"), &hub.url, &ordinary, &original, None);
    let before = std::fs::read(&shared).unwrap();
    let shared_release = shared.with_file_name("controller-bridge.cred");
    let mut retired = Config::load(&shared).unwrap();
    retired.seats.clear();
    retired.save(&shared).unwrap();
    let new = setup(
        &root.join("private"),
        &hub.url,
        &ordinary,
        &original,
        Some(&writer),
    );
    let release = new.with_file_name("controller-bridge.cred");
    handoff(&admin, &authority, &new, 1, true).await;

    std::fs::remove_file(&release).unwrap();
    std::fs::write(&shared, &before).unwrap();
    handoff(&admin, &authority, &shared, 3, false).await;
    assert_eq!(std::fs::read(&shared).unwrap(), before);
    assert!(std::fs::read_to_string(&shared_release).unwrap() == original);

    retired.save(&shared).unwrap();
    std::fs::copy(&shared_release, &release).unwrap();
    handoff(&admin, &authority, &new, 5, false).await;
    retired.controller.credential_file = None;
    retired.save(&shared).unwrap();
    std::fs::remove_file(&shared_release).unwrap();

    // Only after the rollback window closes do we change the signing key.
    drop((authority, admin));
    hub.inner.stop_graceful();
    let replacement = users
        .issue("release", HubRole::ControllerBridge, true)
        .unwrap();
    let hub = start(root, &users);
    let admin = Bus::connect_with(&hub.url, parse_credential(&admin_key).unwrap())
        .await
        .unwrap();
    let authority = Bus::connect_with(&hub.url, parse_credential(&replacement).unwrap())
        .await
        .unwrap();
    assert!(
        Bus::connect_with(&hub.url, parse_credential(&original).unwrap())
            .await
            .is_err()
    );
    let new = setup(
        &root.join("private"),
        &hub.url,
        &ordinary,
        &replacement,
        Some(&writer),
    );
    handoff(&admin, &authority, &new, 7, false).await;
    assert!(!shared_release.exists());
}
