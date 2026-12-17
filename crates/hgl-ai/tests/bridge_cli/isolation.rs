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
    for special in ["screen", "precheck"] {
        let refused = run(&["bridge", "run", "--seat", special]);
        assert!(
            !refused.status.success()
                && err(&refused).contains("private.cred")
                && err(&refused).contains(special),
            "{}",
            err(&refused)
        );
    }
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
async fn stage(
    admin: &Bus,
    authority: &Bus,
    path: &Path,
    generation: u64,
    with_notice: bool,
) -> (InboxRelease, u64) {
    let cfg = Config::load(path).unwrap();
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
    let mut pending = InboxRelease {
        notes_stream: None,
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
    if with_notice {
        let notice = hgl_ai_bus::PendingNotice {
            id: hgl_ai_proto::dead_letter_notice_id(&seat, seq),
            reason: hgl_ai_bus::NoticeReason::DeadLetter,
            wait_for: [seq].into(),
            after_seq: seq,
            from: seat.clone(),
            task: None,
            body: "[bridge] Dead letter: rotation".into(),
            created_at: chrono::Utc::now(),
        };
        let slot_rev = authority
            .inbox_release_notice_put(&seat, 0, 0, &notice)
            .await
            .unwrap();
        pending
            .notices
            .insert(notice.id.clone(), notice.meta(0, slot_rev));
    }
    let (_, rev) = authority.inbox_release_get(&seat).await.unwrap();
    let rev = authority
        .inbox_release_update(&seat, &pending, rev)
        .await
        .unwrap();
    assert!(lease.release().await.unwrap());
    (pending, rev)
}

async fn handoff(admin: &Bus, authority: &Bus, path: &Path, generation: u64, reload: bool) {
    let staged = stage(admin, authority, path, generation, false).await;
    serve(admin, authority, path, staged, reload).await;
}

async fn serve(
    admin: &Bus,
    authority: &Bus,
    path: &Path,
    (pending, rev): (InboxRelease, u64),
    reload: bool,
) {
    let dir = path.parent().unwrap();
    let root = dir.parent().unwrap();
    let mut cfg = Config::load(path).unwrap();
    let seat = cfg.controller().unwrap();
    let lock = hgl_ai_proto::seat_lock_key(&seat);
    let generation = pending.fence.as_ref().unwrap().generation;
    let seq = *pending.decisions.keys().next().unwrap();
    let notice = pending.notices.keys().next();
    let key = hgl_ai_bus::inbox_release_key(&seat);
    let mut changes = admin.state_watch(&[&key]).await.unwrap();
    let mut command = bridge_command_with(root, dir, path, &[]);
    isolate_runtime(&mut command, dir);
    let mut bridge = Daemon(
        command
            .env("XDG_CONFIG_HOME", root)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut log = BufReader::new(bridge.0.stderr.take().unwrap())
        .lines()
        .map(Result::unwrap);
    // Binding the legacy index to its notes stream can persist a revision
    // between adoption and settlement. Follow writes through notice cleanup.
    let (settled, revision) = loop {
        assert_eq!(changes.next().await.unwrap().unwrap(), key);
        let (record, revision) = authority.inbox_release_get(&seat).await.unwrap();
        if record.is_empty() {
            break (record, revision);
        }
    };
    assert_eq!(
        settled.notes_stream,
        Some(admin.notes_created().await.unwrap())
    );
    let fence = settled.fence.unwrap();
    assert_eq!(fence.generation, generation + 1);
    if let Some(id) = notice {
        let sent = admin
            .retained_note(Some(&seat), seq + 1, id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            admin
                .retained_note(Some(&seat), sent.seq + 1, id)
                .await
                .unwrap()
                .is_none()
        );
    } else if generation == 1 {
        // Later handoffs also have bridge disk reports in the inbox. Their
        // pending acknowledgements can hold the floor below this delivery.
        assert_eq!(admin.inbox_settled_through(&seat).await.unwrap(), Some(seq));
    }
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
            .filter(|l| l.contains("carrying out saved release decision")
                && l.contains(&format!("seq={seq}")))
            .count(),
        1,
        "{lines:?}"
    );
    if notice.is_some() {
        assert!(
            lines
                .iter()
                .any(|l| l.contains("previous release key at startup") && l.contains("used=true")),
            "{lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|l| l.contains("ignoring unauthenticated inbox release")),
            "{lines:?}"
        );
    } else {
        let prompts = std::fs::read_to_string(codex_home(dir).join("prompts")).unwrap_or_default();
        assert!(!prompts.contains("already handled"), "{prompts}");
    }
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
    let hub = start(root, &users);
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
    let staged = stage(&admin, &authority, &new, 7, true).await;
    let old_public = users.get("release").unwrap().nkey.clone();
    let replacement = users
        .issue("release", HubRole::ControllerBridge, true)
        .unwrap();
    let new_public = &users.get("release").unwrap().nkey;
    let conf = hub.inner.conf_path();
    let text = std::fs::read_to_string(conf).unwrap();
    std::fs::write(conf, text.replace(&old_public, new_public)).unwrap();

    let Some(hgl_ai_bus::Credential::Nkey { seed, .. }) = parse_credential(&original).unwrap()
    else {
        panic!()
    };
    let (tx, mut disconnected) = tokio::sync::mpsc::unbounded_channel();
    let old = async_nats::ConnectOptions::with_nkey(seed.clone())
        .max_reconnects(1)
        .event_callback(move |event| {
            let tx = tx.clone();
            async move {
                if matches!(event, async_nats::Event::Disconnected) {
                    let _ = tx.send(());
                }
            }
        })
        .connect(hub.url.clone())
        .await
        .unwrap();
    assert!(
        Command::new("kill")
            .args(["-HUP", &hub.pid().to_string()])
            .status()
            .unwrap()
            .success()
    );
    disconnected.recv().await.unwrap();
    // The failed reconnect drops the event handler and its last sender.
    assert!(disconnected.recv().await.is_none());
    let seat = retired.controller().unwrap();
    let subject = format!(
        "$KV.{}.{}",
        hgl_ai_proto::KV_STATE,
        hgl_ai_bus::inbox_release_key(&seat)
    );
    assert!(old.publish(subject, "stale".into()).await.is_err());
    assert!(
        Bus::connect_with(&hub.url, parse_credential(&original).unwrap())
            .await
            .is_err()
    );
    let current = Bus::connect_with(&hub.url, parse_credential(&replacement).unwrap())
        .await
        .unwrap();
    use hgl_ai_install::Hub as _;
    let through = hgl_ai_install::BusHub
        .state_sequence(&retired, parse_credential(&admin_key).unwrap().unwrap())
        .await
        .unwrap();
    assert!(through >= staged.1);
    std::fs::write(&release, &replacement).unwrap();
    let pin = hgl_ai_bus::release_pin_path(&release);
    for invalid in [
        format!("{new_public} {through}"),
        format!("{seed} {through}"),
        format!("{old_public} {through} extra"),
    ] {
        std::fs::write(&pin, invalid).unwrap();
        assert!(
            Bus::connect_with(&hub.url, parse_credential(&replacement).unwrap())
                .await
                .unwrap()
                .with_release_predecessor(&release)
                .is_err()
        );
    }
    std::fs::remove_file(&pin).unwrap();
    let meta = staged.0.notices.values().next().unwrap();
    let read = async |bus: &Bus| {
        let (index, rev) = bus.inbox_release_get(&seat).await.unwrap();
        assert_eq!(rev, staged.1);
        let (notice, slot_rev) = bus
            .inbox_release_notice_get(&seat, meta.slot, &meta.id)
            .await
            .unwrap();
        assert_eq!(slot_rev, meta.slot_rev);
        (index, notice)
    };
    for third in [None, admin.nkey_public()] {
        if let Some(key) = third {
            std::fs::write(&pin, format!("{key} {through}")).unwrap();
        }
        let other = Bus::connect_with(&hub.url, parse_credential(&replacement).unwrap())
            .await
            .unwrap()
            .with_release_predecessor(&release)
            .unwrap();
        assert_eq!(read(&other).await, (InboxRelease::default(), None));
    }
    std::fs::write(&pin, format!("{old_public} {through}")).unwrap();
    let pinned = Bus::connect_with(&hub.url, parse_credential(&replacement).unwrap())
        .await
        .unwrap()
        .with_release_predecessor(&release)
        .unwrap();
    let (index, notice) = read(&pinned).await;
    assert_eq!(index, staged.0);
    let notice = notice.unwrap();
    serve(&admin, &current, &new, staged.clone(), false).await;
    assert_eq!(pinned.release_pin_used(&seat).await.unwrap(), Some(false));
    assert!(!shared_release.exists());

    // Replay as an authorized transport with the obsolete signer. Both
    // revisions are server-assigned above the pin even with valid signatures.
    let replay = admin.with_release_signer_seed(&seed).unwrap();
    let (_, rev) = current.inbox_release_get(&seat).await.unwrap();
    let (_, slot_rev) = current.inbox_release_notice_state(&seat, 0).await.unwrap();
    assert!(
        replay
            .inbox_release_notice_put(&seat, 0, slot_rev, &notice)
            .await
            .unwrap()
            > through
    );
    assert!(
        replay
            .inbox_release_update(&seat, &staged.0, rev)
            .await
            .unwrap()
            > through
    );
    assert_eq!(
        pinned.inbox_release_get(&seat).await.unwrap().0,
        InboxRelease::default()
    );
    assert!(
        pinned
            .inbox_release_notice_get(&seat, 0, &notice.id)
            .await
            .unwrap()
            .0
            .is_none()
    );
}
