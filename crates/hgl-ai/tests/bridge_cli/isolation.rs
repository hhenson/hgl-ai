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
    std::fs::write(account.join("private.cred"), "role = \"controller\"\n").unwrap();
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
}

#[tokio::test]
async fn rotated_bridge_adopts_once_and_refuses_a_worker_reload() {
    let d = Scratch::new("controller-move");
    let root = &d.0;
    let dir = root.join("hgl-ai");
    std::fs::create_dir(&dir).unwrap();
    let mut users = Registry::default();
    let admin = users.issue("admin", HubRole::Admin, false).unwrap();
    let ordinary = users.issue("ordinary", HubRole::Seat, false).unwrap();
    // Leave the old connection live so that the lease and CAS fences must hold.
    let old = users
        .issue("previous", HubRole::ControllerBridge, false)
        .unwrap();
    let new = users
        .issue("replacement", HubRole::ControllerBridge, false)
        .unwrap();
    let writer = users.issue("writer", HubRole::Controller, false).unwrap();
    let store = root.join("store");
    std::fs::create_dir(&store).unwrap();
    let hub = Hub::start_conf(
        root,
        render_conf("127.0.0.1", 0, &store, &Auth::Accounts(&users)),
        String::new(),
    )
    .unwrap();
    let connect = |text: &str| Bus::connect_with(&hub.url, parse_credential(text).unwrap());
    let admin = connect(&admin).await.unwrap();
    admin.provision().await.unwrap();
    let old = connect(&old).await.unwrap();
    let next = connect(&new).await.unwrap();
    let token = dir.join("hub.token");
    let release = dir.join("controller-bridge.cred");
    let sys = hgl_ai_install::RealSystem::new(
        hgl_ai_install::Env::with_profile(
            dir.join("config.toml"),
            hgl_ai_config::install::InstallProfile::legacy().clone(),
        )
        .unwrap(),
    );
    for (path, text) in [
        (&token, &ordinary),
        (&release, &new),
        (&dir.join("writer.cred"), &writer),
    ] {
        hgl_ai_install::users::write_cred(&sys, path, text).unwrap();
    }
    let (mut cfg, path) = config(&dir, &hub.url, &token);
    cfg.controller.credential_file = Some(release.display().to_string());
    cfg.seats.push(row("claude", Role::Controller));
    cfg.save(&path).unwrap();
    let selected = hgl_ai_bus::privilege::writer_credential(
        &cfg,
        &path,
        hgl_ai_bus::privilege::Privilege::Controller,
    )
    .unwrap();
    let writer = Bus::connect_configured(&cfg, Some(selected)).await.unwrap();
    assert_eq!(writer.credential_role(), Some("controller"));
    assert_eq!(
        Bus::connect(&cfg).await.unwrap().credential_role(),
        Some("seat")
    );
    fake_codex(&dir, "cat >> \"$CODEX_HOME/prompts\"");
    let seat = cfg.controller().unwrap();
    let lock = hgl_ai_proto::seat_lock_key(&seat);
    let lease = admin.lock_acquire(&lock, "previous").await.unwrap();
    let seq = admin
        .send(&Note::new(
            Seat::new("coord").unwrap(),
            seat.clone(),
            Kind::Note,
            "[coord] Alert: already handled",
        ))
        .await
        .unwrap()
        .seq;
    let pending = InboxRelease {
        fence: Some(ReleaseFence {
            generation: 7,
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
    let rev = old.inbox_release_update(&seat, &pending, 0).await.unwrap();
    assert!(lease.release().await.unwrap());
    assert!(next.inbox_release_get(&seat).await.unwrap().0.is_empty());
    std::fs::write(
        release.with_added_extension("previous"),
        format!("{} {rev}\n", old.nkey_public().unwrap()),
    )
    .unwrap();
    let key = hgl_ai_bus::inbox_release_key(&seat);
    let mut changes = admin.state_watch(&[&key]).await.unwrap();
    let mut bridge = Daemon(
        bridge_command_with(root, &dir, &path, &[])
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
    let (settled, revision) = next.inbox_release_get(&seat).await.unwrap();
    assert!(settled.is_empty());
    let fence = settled.fence.unwrap();
    assert_eq!(fence.generation, 8);
    assert_eq!(admin.inbox_settled_through(&seat).await.unwrap(), Some(seq));
    assert!(matches!(
        admin.lock_acquire(&lock, "previous").await,
        Err(BusError::Held { .. })
    ));
    assert!(matches!(
        old.inbox_release_update(&seat, &pending, rev).await,
        Err(BusError::Conflict { .. })
    ));
    cfg.seats.push(row("w1", Role::Implementor));
    cfg.save(&path).unwrap();
    let mut lines = vec![];
    let rejected = log.by_ref().find(|line| {
        lines.push(line.clone());
        line.contains("keeping the current seats")
    });
    assert!(
        rejected.is_some_and(|line| line.contains("w1")),
        "{lines:?}"
    );
    assert_eq!(
        admin.lock_get(&lock).await.unwrap().unwrap().token,
        fence.lease_token
    );
    assert!(admin.lock_get("seat.w1").await.unwrap().is_none());
    assert_eq!(next.inbox_release_get(&seat).await.unwrap().1, revision);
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
    assert!(!codex_home(&dir).join("prompts").exists());
}
