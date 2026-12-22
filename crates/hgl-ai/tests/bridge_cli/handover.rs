use super::*;
use hgl_ai_proto::HostRecord;

fn signal(daemon: &Daemon, name: &str) {
    assert!(
        Command::new("kill")
            .args([name, &daemon.0.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
}

fn status(cfg: &Path) -> Vec<HostRecord> {
    let o = hgl(cfg, &["--json", "bridge", "status"]).output().unwrap();
    assert!(o.status.success(), "{}", err(&o));
    out(&o)
        .lines()
        .filter_map(|line| {
            let record: serde_json::Value = serde_json::from_str(line).unwrap();
            record
                .get("down_since")
                .is_none()
                .then(|| serde_json::from_value(record).unwrap())
        })
        .collect()
}

fn send(cfg: &Path, to: &str, body: &str) {
    let o = hgl(
        cfg,
        &[
            "note", "send", "--from", "claude", "--to", to, "--kind", "note", "--body", body,
        ],
    )
    .output()
    .unwrap();
    assert!(o.status.success(), "{}", err(&o));
}

fn passed(daemon: &mut Daemon, logs: &dyn Fn() -> String) {
    until("the old bridge exits successfully", 35, logs, || {
        daemon.0.try_wait().unwrap().is_some_and(|s| {
            assert!(s.success(), "{}", logs());
            true
        })
    });
}

fn deploy_paths(root: &Path, hub: &Hub, old_body: &str) -> (PathBuf, PathBuf, PathBuf) {
    let token = root.join("hub.token");
    std::fs::write(&token, format!("{}\n", hub.token)).unwrap();
    let (a, cfg) = seat_host(root, hub, &token, "host-a", old_body);
    let (b, _) = seat_host(root, hub, &token, "host-b", "");
    assert!(hgl(&cfg, &["init"]).output().unwrap().status.success());
    (a, b, cfg)
}

fn start_bridge(root: &Path, dir: &Path, p: &Path) -> Daemon {
    start_bridge_with(root, dir, p, &["--seat", "w1"])
}

fn start_bridge_with(root: &Path, dir: &Path, p: &Path, args: &[&str]) -> Daemon {
    let mut bridge = super::bridge_command_with(root, dir, p, args);
    isolate_runtime(&mut bridge, dir);
    Daemon(bridge.spawn().unwrap())
}

fn log(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("bridge.log")).unwrap_or_default()
}

#[test]
fn handover_moves_idle_seats_while_a_turn_finishes_and_takes_notes_once() {
    let d = Scratch::new("handover");
    let Some(hub) = Hub::start(&d.0) else { return };
    let gate = codex_home(&d.0.join("host-a")).join("release");
    let finished = codex_home(&d.0.join("host-a")).join("finished");
    let (a, b, cfg) = deploy_paths(
        &d.0,
        &hub,
        &format!(
            "for i in $(seq 1 1200); do
                 if [ -e '{}' ]; then touch '{}'; break; fi
                 sleep 0.05
             done",
            gate.display(),
            finished.display()
        ),
    );
    let mut conf = Config::load(&cfg).unwrap();
    let mut reviewer = conf.seats[0].clone();
    reviewer.name = Seat::new("r1").unwrap();
    reviewer.role = Role::Reviewer;
    conf.seats.push(reviewer);
    conf.save(&cfg).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let locks = rt.block_on(async {
        let bus = hub.bus().await;
        bus.provision_with(hgl_ai_bus::ProvisionOptions {
            locks_max_age: Duration::from_secs(12),
        })
        .await
        .unwrap();
        let client = async_nats::ConnectOptions::with_token(hub.token.clone())
            .connect(&hub.url)
            .await
            .unwrap();
        async_nats::jetstream::new(client)
            .get_key_value(hgl_ai_proto::KV_LOCKS)
            .await
            .unwrap()
    });
    let logs = || format!("old:\n{}\nnew:\n{}", log(&a), log(&b));
    let mut old = start_bridge_with(&d.0, &a, &cfg, &["--handover-timeout", "60s"]);
    let old_pid = old.0.id();
    until("A serves both seats", 20, &logs, || {
        status(&cfg).iter().any(|h| h.seats.len() == 2)
    });
    send(&cfg, "w1", "The turn that should finish on A");
    until("A's agent started", 20, &logs, || call_count(&a) == 1);

    // Start the successor before signaling A, as both service managers do.
    let new = start_bridge_with(&d.0, &b, &cfg, &[]);
    let new_pid = new.0.id();
    until(
        "B connects while A still owns both seats",
        20,
        &logs,
        || {
            let hosts = status(&cfg);
            hosts
                .iter()
                .any(|h| h.bridge.as_ref().is_some_and(|b| b.pid == new_pid) && h.seats.is_empty())
                && hosts.iter().any(|h| {
                    h.bridge.as_ref().is_some_and(|b| b.pid == old_pid) && h.seats.len() == 2
                })
        },
    );
    signal(&old, "-HUP");
    until("handover is visible", 20, &logs, || {
        out(&hgl(&cfg, &["bridge", "status"]).output().unwrap()).contains("upgrading: 1 turns left")
    });
    send(&cfg, "w1", "The note sent during handover");
    until(
        "B serves the idle reviewer while A retains w1",
        20,
        &logs,
        || {
            let hosts = status(&cfg);
            let owners = |name: &str| {
                hosts
                    .iter()
                    .filter(|h| h.seats.iter().any(|s| s.seat.as_str() == name))
                    .map(|h| h.bridge.as_ref().unwrap().pid)
                    .collect::<Vec<_>>()
            };
            owners("r1") == [new_pid] && owners("w1") == [old_pid]
        },
    );
    send(&cfg, "r1", "Reviewer inbox during the handover");
    until(
        "B handles the reviewer before A finishes",
        20,
        &logs,
        || call_count(&b) == 1 && log(&b).contains("outcome=Clean"),
    );
    let lease = || rt.block_on(locks.entry("seat.w1")).unwrap().unwrap();
    let held = lease();
    until(
        "A renews its busy seat lease during handover",
        10,
        &logs,
        || {
            let now = lease();
            now.revision > held.revision && now.value == held.value
        },
    );
    assert!(!finished.exists());
    assert!(old.0.try_wait().unwrap().is_none());
    assert_eq!(call_count(&a), 1);

    std::fs::write(gate, "").unwrap();
    passed(&mut old, &logs);
    assert!(finished.exists(), "A's turn was interrupted\n{}", logs());
    assert!(log(&a).contains("outcome=Clean"), "{}", logs());
    until("B handles the waiting w1 note", 20, &logs, || {
        call_count(&b) == 2 && log(&b).matches("outcome=Clean").count() == 2
    });
    let hosts = status(&cfg);
    assert_eq!(hosts.len(), 1);
    let bridge = hosts[0].bridge.as_ref().unwrap();
    assert_eq!(bridge.pid, new_pid);
    assert_eq!(
        bridge.running_commit.as_deref(),
        option_env!("HGL_AI_BUILD_COMMIT")
    );
    assert_eq!(hosts[0].seats.len(), 2);
    stop_bridge(new, &logs);
    assert_eq!(call_count(&a), 1, "{}", logs());
    assert_eq!(call_count(&b), 2, "{}", logs());
}

#[test]
fn seat_edits_take_effect_while_a_removed_seat_finishes_its_turn() {
    let d = Scratch::new("seat-reload");
    let Some(hub) = Hub::start(&d.0) else { return };
    let (host, _, cfg) = deploy_paths(
        &d.0,
        &hub,
        r#"if [ ! -e "$CODEX_HOME/entered" ]; then
               touch "$CODEX_HOME/entered"
               for i in $(seq 1 3600); do
                   [ ! -e "$CODEX_HOME/release" ] || break
                   test -e "$CODEX_HOME/entered"
                   sleep 0.05
               done
               test -e "$CODEX_HOME/release"
               touch "$CODEX_HOME/finished"
           fi"#,
    );
    let logs = || log(&host);
    let edit = |args: &[&str]| {
        let o = hgl(&cfg, &[&["seat"], args].concat()).output().unwrap();
        assert!(o.status.success(), "{}", err(&o));
    };
    let add = |name, model| {
        edit(&[
            "add",
            name,
            "--role",
            "implementor",
            "--runtime",
            "codex",
            "--model",
            model,
        ]);
    };
    add("w2", "gpt-test-fast");
    let daemon = start_bridge_with(&d.0, &host, &cfg, &["--daemon"]);
    let pid = daemon.0.id();
    let bridge = || {
        status(&cfg)
            .into_iter()
            .find(|h| h.bridge.as_ref().is_some_and(|b| b.pid == pid))
    };
    let names = |expected: &[&str]| {
        bridge().is_some_and(|h| {
            h.seats.iter().map(|s| s.seat.as_str()).collect::<Vec<_>>() == expected
        })
    };
    until("one daemon serves w1 and w2", 30, &logs, || {
        names(&["w1", "w2"])
    });
    send(&cfg, "w1", "Finish this turn after removal");
    let state = codex_home(&host);
    until("w1 begins a turn", 30, &logs, || {
        state.join("entered").exists()
            && bridge().is_some_and(|h| {
                h.seats
                    .iter()
                    .any(|s| s.seat.as_str() == "w1" && s.turn.is_some())
            })
    });

    add("w3", "gpt-test-fast");
    edit(&["remove", "w1"]);
    edit(&["remove", "w2"]);
    until(
        "w3 starts and idle w2 leaves while w1 is still busy",
        30,
        &logs,
        || {
            bridge().is_some_and(|h| {
                h.seats.len() == 2
                    && h.seats
                        .iter()
                        .any(|s| s.seat.as_str() == "w1" && s.turn.is_some())
                    && h.seats.iter().any(|s| s.seat.as_str() == "w3")
            })
        },
    );
    send(&cfg, "w1", "Wait for w1 to be added again");
    send(&cfg, "w3", "Run while w1 drains");
    until("w3 runs before w1 finishes", 30, &logs, || {
        call_count(&host) == 2 && logs().matches("outcome=Clean").count() == 1
    });
    assert!(!state.join("finished").exists());

    add("w1", "gpt-test-balanced");
    edit(&["remove", "w3"]);
    until(
        "re-added w1 keeps its original turn and binding until release",
        30,
        &logs,
        || {
            bridge().is_some_and(|h| {
                h.seats.len() == 1
                    && h.seats.iter().any(|s| {
                        s.seat.as_str() == "w1" && s.model == "gpt-test-fast" && s.turn.is_some()
                    })
            })
        },
    );
    std::fs::write(state.join("release"), "").unwrap();
    until(
        "the queued note runs on the re-added seat",
        30,
        &logs,
        || {
            bridge().is_some_and(|h| {
                h.seats
                    .iter()
                    .any(|s| s.seat.as_str() == "w1" && s.model == "gpt-test-balanced")
            }) && logs().matches("outcome=Clean").count() == 3
        },
    );
    assert!(state.join("finished").exists());
    edit(&["remove", "w1"]);
    until("the same daemon stays up with no seats", 30, &logs, || {
        names(&[])
    });
    add("w2", "gpt-test-fast");
    until(
        "the same daemon serves the added seat after being empty",
        30,
        &logs,
        || names(&["w2"]),
    );
    stop_bridge(daemon, &logs);
    assert_eq!(call_count(&host), 3, "{}", logs());
}

#[test]
fn seat_reload_observes_a_saved_login_when_a_native_fallback_is_added() {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let d = Scratch::new("sign-in-reload");
    let Some(hub) = Hub::start(&d.0) else { return };
    let (host, _, cfg_path) = deploy_paths(&d.0, &hub, "");
    let home = host.join("home");
    let claude_home = home.join(".claude");
    std::fs::create_dir_all(&claude_home).unwrap();
    std::fs::write(
        claude_home.join(".credentials.json"),
        br#"{"claudeAiOauth":{"accessToken":"fixture"}}"#,
    )
    .unwrap();
    let claude = host.join("bin/claude");
    std::fs::write(
        &claude,
        "#!/bin/sh\ncase \"$*\" in\n  'auth status --json') echo '{\"loggedIn\":true}' ;;\n  *) exit 1 ;;\nesac\n",
    )
    .unwrap();
    std::fs::set_permissions(claude, std::fs::Permissions::from_mode(0o755)).unwrap();

    let token = home.join("profile.token");
    std::io::Write::write_all(
        &mut std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&token)
            .unwrap(),
        b"fixture-profile-token\n",
    )
    .unwrap();
    let mut cfg = Config::load(&cfg_path).unwrap();
    cfg.profile.insert(
        "token".into(),
        hgl_ai_config::Profile {
            runtime: Runtime::Claude,
            family: None,
            env_file: None,
            config_dir: None,
            oauth_token_file: Some(token.display().to_string()),
            rotation_limit: None,
        },
    );
    let native = Binding {
        runtime: Runtime::Claude,
        profile: None,
        family: None,
        tier: None,
        model: Some("claude-test-fast".into()),
        effort: None,
    };
    cfg.seats[0].binding = Binding {
        profile: Some("token".into()),
        ..native.clone()
    };
    cfg.save(&cfg_path).unwrap();

    let mut cmd = bridge_command_with(&d.0, &host, &cfg_path, &["--record-sign-in"]);
    isolate_runtime(&mut cmd, &host);
    cmd.env("HOME", &home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN");
    let daemon = Daemon(cmd.spawn().unwrap());
    let pid = daemon.0.id();
    let logs = || log(&host);
    let report = || {
        let data = std::fs::read(host.join("bridge-sign-in.json")).ok()?;
        let report: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(report["pid"], pid);
        Some(report["runtimes"].clone())
    };
    until("the daemon serves profiled Claude", 30, &logs, || {
        status(&cfg_path).iter().any(|host| {
            host.bridge.as_ref().is_some_and(|bridge| bridge.pid == pid) && host.seats.len() == 1
        })
    });
    assert_eq!(report(), Some(serde_json::json!({})));

    // A `[cap]` change with it needs no handover: the bridge does not use it.
    cfg.cap.total_gib = 300;
    cfg.seats[0].fallback.push(native);
    cfg.save(&cfg_path).unwrap();
    until(
        "the same daemon observes its default Claude login",
        30,
        &logs,
        || report() == Some(serde_json::json!({"claude": true})),
    );

    cfg.seats[0].fallback.clear();
    cfg.save(&cfg_path).unwrap();
    until(
        "the daemon drops the unused login observation",
        30,
        &logs,
        || report() == Some(serde_json::json!({})),
    );
    stop_bridge(daemon, &logs);
}

#[test]
fn bridge_status_reports_a_stopped_host_until_a_successor_appears() {
    let d = Scratch::new("bridge-down");
    let Some(hub) = Hub::start(&d.0) else { return };
    let (host, _, cfg) = deploy_paths(&d.0, &hub, "");
    let logs = || log(&host);
    let serve = |daemon: &Daemon| {
        let pid = daemon.0.id();
        until("the bridge serves w1", 30, &logs, || {
            status(&cfg).iter().any(|h| {
                h.bridge.as_ref().is_some_and(|b| b.pid == pid)
                    && h.seats.iter().any(|s| s.seat.as_str() == "w1")
            })
        });
    };
    let daemon = start_bridge(&d.0, &host, &cfg);
    serve(&daemon);
    stop_bridge(daemon, &logs);

    let report = || {
        let o = hgl(&cfg, &["bridge", "status"]).output().unwrap();
        assert!(o.status.success(), "{}", err(&o));
        out(&o)
    };
    let down = report();
    let stamp = down
        .trim()
        .strip_prefix("host-a down since ")
        .unwrap_or_default();
    assert!(hgl_ai_proto::parse_stamp(stamp).is_some(), "{down:?}");
    let o = hgl(&cfg, &["--json", "bridge", "status"]).output().unwrap();
    assert!(o.status.success(), "{}", err(&o));
    let row: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(row["down_since"], stamp);
    assert_eq!(row["seats"], serde_json::json!([]));
    let o = hgl(&cfg, &["hosts"]).output().unwrap();
    assert!(o.status.success() && o.stdout.is_empty(), "{}", err(&o));

    let successor = start_bridge(&d.0, &host, &cfg);
    serve(&successor);
    assert!(!report().contains("host-a down since "));
    stop_bridge(successor, &logs);
}

#[test]
fn a_handover_timeout_stops_the_stuck_turn_and_a_restart_takes_its_note() {
    let d = Scratch::new("handover-timeout");
    let Some(hub) = Hub::start(&d.0) else { return };
    let pid = codex_home(&d.0.join("host-a")).join("agent.pid");
    let (a, b, cfg) = deploy_paths(
        &d.0,
        &hub,
        &format!("echo $$ > '{}'; exec sleep 120", pid.display()),
    );
    let logs = || format!("old:\n{}\nnew:\n{}", log(&a), log(&b));
    let mut old = start_bridge_with(&d.0, &a, &cfg, &["--handover-timeout", "1s"]);
    send(&cfg, "w1", "Retry after the handover timeout");
    until("the stuck agent started", 20, &logs, || {
        std::fs::read_to_string(&pid).is_ok_and(|s| s.trim().parse::<i32>().is_ok())
    });
    let agent = std::fs::read_to_string(pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    signal(&old, "-HUP");
    passed(&mut old, &logs);
    assert!(
        !running(agent),
        "A's agent survived the timeout\n{}",
        logs()
    );
    assert!(log(&a).contains("handover timed out"), "{}", logs());
    assert!(status(&cfg).is_empty());
    let alerts = hgl(&cfg, &["note", "peek", "claude"]).output().unwrap();
    assert!(alerts.status.success(), "{}", err(&alerts));
    assert_eq!(
        out(&alerts)
            .matches("[bridge] host-a/w1: handover timed out")
            .count(),
        1
    );

    // Restart after A has returned the note and released its seat. No B was needed
    // to finish A's shutdown, and the durable inbox still carries the note.
    let new = start_bridge_with(&d.0, &b, &cfg, &[]);
    let new_pid = new.0.id();
    until("B owns w1", 20, &logs, || {
        status(&cfg).iter().any(|h| {
            h.bridge.as_ref().is_some_and(|b| b.pid == new_pid)
                && h.seats.iter().any(|s| s.seat.as_str() == "w1")
        })
    });
    until("B finishes the redelivered note", 30, &logs, || {
        call_count(&b) == 1 && log(&b).contains("outcome=Clean")
    });
    stop_bridge(new, &logs);
    assert_eq!(call_count(&a), 1, "{}", logs());
    assert_eq!(call_count(&b), 1, "{}", logs());
}

#[test]
fn a_replacement_removes_the_sigkilled_bridge_heartbeat_before_serving() {
    let d = Scratch::new("handover-crash");
    let Some(hub) = Hub::start(&d.0) else { return };
    let (a, b, cfg) = deploy_paths(&d.0, &hub, ":");
    let logs = || format!("old:\n{}\nnew:\n{}", log(&a), log(&b));
    let mut old = start_bridge_with(&d.0, &a, &cfg, &[]);
    until("the old bridge owns w1", 20, &logs, || {
        status(&cfg).iter().any(|h| h.seats.len() == 1)
    });
    let old_pid = old.0.id();
    old.0.kill().unwrap();
    old.0.wait().unwrap();
    assert!(
        status(&cfg)
            .iter()
            .any(|h| h.bridge.as_ref().is_some_and(|b| b.pid == old_pid))
    );
    let new = start_bridge_with(&d.0, &b, &cfg, &[]);
    let new_pid = new.0.id();
    until("the replacement owns w1", 20, &logs, || {
        status(&cfg)
            .iter()
            .any(|h| h.bridge.as_ref().is_some_and(|b| b.pid == new_pid) && h.seats.len() == 1)
    });
    let hosts = status(&cfg);
    assert_eq!(hosts.len(), 1, "{hosts:?}");
    assert_eq!(hosts[0].bridge.as_ref().unwrap().pid, new_pid);
    stop_bridge(new, &logs);
}

#[cfg(target_os = "linux")]
#[test]
fn systemd_readiness_environment_does_not_reach_turns_or_notify_manual_bridges() {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};

    let d = Scratch::new("readiness-env");
    let Some(hub) = Hub::start(&d.0) else { return };
    let leaked = codex_home(&d.0.join("host-a")).join("service-vars");
    let variables = [
        "NOTIFY_SOCKET",
        "WATCHDOG_PID",
        "WATCHDOG_USEC",
        "LISTEN_PID",
        "LISTEN_PIDFDID",
        "LISTEN_FDS",
        "LISTEN_FDNAMES",
    ];
    let (a, _, cfg) = deploy_paths(
        &d.0,
        &hub,
        &format!(
            "for name in {}; do if printenv \"$name\" >/dev/null; then echo \"$name\"; fi; done > '{}'",
            variables.join(" "),
            leaked.display()
        ),
    );
    let name = format!("hgl-bridge-cli-readiness-{}", std::process::id());
    let receiver =
        UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes()).unwrap()).unwrap();
    receiver
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let socket = format!("@{name}");
    let mut managed = hgl(&cfg, &["bridge", "run", "--systemd-notify"]);
    isolate(&mut managed, &d.0);
    isolate_runtime(&mut managed, &a);
    for name in variables {
        managed.env(
            name,
            if name == "NOTIFY_SOCKET" {
                socket.as_str()
            } else {
                "123"
            },
        );
    }
    let path = std::env::join_paths(std::iter::once(a.join("bin")).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    let daemon = Daemon(
        managed
            .env("PATH", path)
            .env("NO_COLOR", "1")
            .env("HGL_AI_LOG", "info")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(a.join("bridge.log")).unwrap())
            .spawn()
            .unwrap(),
    );
    let logs = || log(&a);
    let mut message = [0; 32];
    let len = receiver
        .recv(&mut message)
        .unwrap_or_else(|e| panic!("expected service readiness: {e}\n{}", logs()));
    assert_eq!(&message[..len], b"READY=1");
    send(&cfg, "w1", "inspect the capped agent environment");
    until("the capped agent turn finishes", 20, &logs, || {
        logs().contains("outcome=Clean")
    });
    assert_eq!(std::fs::read_to_string(leaked).unwrap(), "");
    stop_bridge(daemon, &logs);

    let mut empty = Config::load(&cfg).unwrap();
    empty.seats.clear();
    empty.save(&cfg).unwrap();
    // A manual child may be launched from another service that still exports
    // a notification socket. Only the managed bridge performs the handshake.
    let mut manual = Daemon({
        let mut cmd = hgl(&cfg, &["bridge", "run"]);
        isolate_runtime(&mut cmd, &a);
        cmd.env("NOTIFY_SOCKET", &socket)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    });
    until("manual bridge without seats exits", 10, &logs, || {
        manual.0.try_wait().unwrap().is_some()
    });
    assert!(!manual.0.wait().unwrap().success());
    let mut error = String::new();
    use std::io::Read as _;
    manual
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut error)
        .unwrap();
    assert!(error.contains("no seats to serve"), "{error}");
    receiver.set_nonblocking(true).unwrap();
    assert_eq!(
        receiver.recv(&mut message).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn short_sleep_keeps_a_running_turn_and_delivers_queued_work_once() {
    use hgl_ai_bus::power::PowerEvent;
    let d = Scratch::new("sleep");
    let Some(hub) = Hub::start(&d.0) else { return };
    // The confined agent reads only its own CLI state: release it from there.
    let (a, _, cfg) = deploy_paths(
        &d.0,
        &hub,
        "while [ ! -e \"$CODEX_HOME/release\" ]; do sleep 0.05; done",
    );
    let gate = codex_home(&a).join("release");
    let mut conf = Config::load(&cfg).unwrap();
    conf.power.can_sleep = true;
    conf.save(&cfg).unwrap();
    let logs = || log(&a);
    let daemon = start_bridge(&d.0, &a, &cfg);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let bus = rt
        .block_on(hgl_ai_bus::Bus::connect_url(
            &hub.url,
            Some(hub.token.clone()),
        ))
        .unwrap();
    send(&cfg, "w1", "First turn");
    until("first turn running", 30, &logs, || call_count(&a) == 1);
    let event = |ev| {
        rt.block_on(async {
            let e = bus.power_entries().await.unwrap().pop().unwrap();
            bus.power_event(e.key.strip_prefix("power.").unwrap(), e.presence, ev)
                .await
                .unwrap()
        })
    };
    let claim = rt.block_on(bus.lock_get("seat.w1")).unwrap().unwrap();
    assert!(!event(PowerEvent::Sleep).awake());
    send(&cfg, "w1", "Second turn");
    assert!(
        rt.block_on(bus.lock_take_over("seat.w1", "other", &claim.holder))
            .is_err()
    );
    assert!(event(PowerEvent::Wake).awake());
    std::fs::write(&gate, "").unwrap();
    until("both turns completed", 40, &logs, || {
        log(&a).matches("outcome=Clean").count() == 2
    });
    assert_eq!(call_count(&a), 2);
    assert_eq!(rt.block_on(bus.lock_get("seat.w1")).unwrap(), Some(claim));
    stop_bridge(daemon, &logs);
    assert!(rt.block_on(bus.power_entries()).unwrap().is_empty());
}

#[test]
fn late_wake_stops_the_bridge_and_salvages_the_running_tree_before_restart() {
    use hgl_ai_bus::power::PowerEvent;
    let d = Scratch::new("late-wake");
    let Some(hub) = Hub::start(&d.0) else { return };
    let g = git(&d.0);
    let (bare, _) = remote(&g, &d.0, "demo");
    let (a, _, cfg) = deploy_paths(
        &d.0,
        &hub,
        "echo 'private edit' > private.txt\nwhile [ ! -e proceed ]; do sleep 0.1; done\ngit push origin HEAD:refs/heads/displaced",
    );
    let mut conf = Config::load(&cfg).unwrap();
    conf.power.can_sleep = true;
    conf.save(&cfg).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let bus = rt
        .block_on(hgl_ai_bus::Bus::connect_url(
            &hub.url,
            Some(hub.token.clone()),
        ))
        .unwrap();
    rt.block_on(bus.provision_with(hgl_ai_bus::ProvisionOptions {
        locks_max_age: Duration::from_secs(12),
    }))
    .unwrap();
    let logs = || log(&a);
    let mut daemon = start_bridge(&d.0, &a, &cfg);
    hub.enable_demo_intake();
    send_w1(&cfg, "assign", "17", "[codex] Assign: demo#17 Sleep");
    let task = conf.work_root().unwrap().join("w1/demo-17");
    until("old turn made a private edit", 30, &logs, || {
        task.join("src/private.txt").is_file()
    });
    rt.block_on(async {
        let entry = bus.power_entries().await.unwrap().pop().unwrap();
        let id = entry.key.strip_prefix("power.").unwrap();
        let sleep = bus
            .power_event(id, entry.presence.clone(), PowerEvent::Sleep)
            .await
            .unwrap();
        let s = hgl_ai_gh::Settings::from_config(&conf).unwrap();
        hgl_ai_gh::power::reconcile(&bus, &s, sleep.grace_until().unwrap())
            .await
            .unwrap();
        assert!(
            bus.power_event(id, entry.presence, PowerEvent::Wake)
                .await
                .is_err()
        );
        let _replacement = bus.lock_acquire("seat.w1", "new owner").await.unwrap();
    });
    until(
        "bridge exits for restart after stopping its turn",
        25,
        &logs,
        || daemon.0.try_wait().unwrap().is_some_and(|s| !s.success()),
    );
    assert!(!task.exists(), "{}", logs());
    let saved: Vec<_> = std::fs::read_dir(conf.work_root().unwrap().join("salvage"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "patch"))
        .collect();
    assert_eq!(saved.len(), 1);
    assert!(
        std::fs::read_to_string(&saved[0])
            .unwrap()
            .contains("private edit")
    );
    assert_eq!(
        g.run(&bare, ["branch", "--list", "displaced"])
            .unwrap()
            .trim(),
        ""
    );
    assert_eq!(call_count(&a), 1);
}

#[test]
fn daemon_without_seats_logs_once_stays_idle_and_reloads_when_seats_are_added() {
    let d = Scratch::new("daemon-empty");
    let Some(hub) = Hub::start(&d.0) else { return };
    let (a, _, cfg) = deploy_paths(&d.0, &hub, ":");
    let mut conf = Config::load(&cfg).unwrap();
    let seat = conf.seats.pop().unwrap();
    conf.save(&cfg).unwrap();

    fake_gh(&a.join("bin"));
    let path = format!(
        "{}:{}",
        a.join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let log_path = a.join("bridge.log");
    let mut cmd = hgl(&cfg, &["bridge", "run", "--daemon"]);
    cmd.env("CODEX_HOME", codex_home(&a));
    isolate(&mut cmd, &d.0);
    isolate_runtime(&mut cmd, &a);
    let mut daemon = Daemon(
        cmd.env("PATH", &path)
            .env("NO_COLOR", "1")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap(),
    );
    let logs = || log(&a);
    until("daemon logs once while idle", 15, &logs, || {
        logs().contains("no seats configured")
    });
    until("the idle daemon advertises its presence", 20, &logs, || {
        status(&cfg).iter().any(|h| {
            h.bridge.as_ref().is_some_and(|b| b.pid == daemon.0.id()) && h.seats.is_empty()
        })
    });
    std::thread::sleep(Duration::from_millis(700));
    assert!(
        daemon.0.try_wait().unwrap().is_none(),
        "daemon exited while idle:\n{}",
        logs()
    );
    assert_eq!(logs().matches("no seats configured").count(), 1);
    assert!(!logs().contains("no seats to serve"));

    // Adding a seat reloads the daemon automatically and serves turns.
    conf.seats.push(seat);
    conf.save(&cfg).unwrap();
    until("daemon serves added seat", 15, &logs, || {
        status(&cfg)
            .iter()
            .any(|h| h.seats.iter().any(|s| s.seat.as_str() == "w1"))
    });
    send(&cfg, "w1", "Turn after idle reload");
    until("turn finishes after reload", 20, &logs, || {
        call_count(&a) == 1
    });
    stop_bridge(daemon, &logs);

    // SIGHUP while idle reloads immediately when seats were added.
    let mut conf = Config::load(&cfg).unwrap();
    let seat = conf.seats.pop().unwrap();
    conf.save(&cfg).unwrap();
    let mut cmd = hgl(&cfg, &["bridge", "run", "--daemon"]);
    cmd.env("CODEX_HOME", codex_home(&a));
    isolate(&mut cmd, &d.0);
    isolate_runtime(&mut cmd, &a);
    let mut daemon = Daemon(
        cmd.env("PATH", &path)
            .env("NO_COLOR", "1")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap(),
    );
    until("second daemon logs once while idle", 15, &logs, || {
        logs().contains("no seats configured")
    });
    conf.seats.push(seat);
    // The config poll must not load the seats first: it would reload without the signal,
    // which would then drain the serving bridge (hgl-ai#1591). So the new file arrives
    // broken and, once the poll has rejected it, is repaired where the poll cannot tell.
    let next = cfg.with_extension("next");
    conf.save(&next).unwrap();
    let valid = std::fs::read(&next).unwrap();
    let mut broken = valid.clone();
    broken[0] = b'=';
    std::fs::write(&next, broken).unwrap();
    std::fs::rename(&next, &cfg).unwrap();
    until("the config poll rejects the new file", 15, &logs, || {
        logs().contains("ignoring invalid configuration while idle")
    });
    let id = hgl_ai_bus::upgrade::BinaryId::of(&cfg).unwrap();
    let mtime = std::fs::metadata(&cfg).unwrap().modified().unwrap();
    // Stopped, so that no poll sees the file between the write and its old mtime.
    signal(&daemon, "-STOP");
    // `kill` only queues the signal: a poll in flight could still sample the file.
    let pid = libc::pid_t::try_from(daemon.0.id()).unwrap();
    until("the daemon has stopped", 15, &logs, || {
        let mut status = 0;
        // SAFETY: waitpid writes only the status of this test's own child.
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG | libc::WUNTRACED) };
        waited == pid && libc::WIFSTOPPED(status)
    });
    let mut file = std::fs::File::options().write(true).open(&cfg).unwrap();
    std::io::Write::write_all(&mut file, &valid[..1]).unwrap();
    file.set_modified(mtime).unwrap();
    drop(file);
    assert_eq!(hgl_ai_bus::upgrade::BinaryId::of(&cfg).unwrap(), id);
    signal(&daemon, "-CONT");
    signal(&daemon, "-HUP");
    until(
        "daemon reloads on SIGHUP and serves seat",
        15,
        &logs,
        || {
            status(&cfg)
                .iter()
                .any(|h| h.seats.iter().any(|s| s.seat.as_str() == "w1"))
        },
    );
    assert!(daemon.0.try_wait().unwrap().is_none());
    stop_bridge(daemon, &logs);

    // Under --systemd-notify, empty seats notify READY=1, stay idle, and exit 0 on SIGHUP handover.
    #[cfg(target_os = "linux")]
    {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixDatagram};

        let mut conf = Config::load(&cfg).unwrap();
        conf.seats.clear();
        conf.save(&cfg).unwrap();
        let name = format!("hgl-bridge-empty-notify-{}", std::process::id());
        let receiver =
            UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes()).unwrap())
                .unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let mut cmd = hgl(&cfg, &["bridge", "run", "--systemd-notify"]);
        cmd.env("NOTIFY_SOCKET", format!("@{name}"));
        cmd.env("CODEX_HOME", codex_home(&a));
        isolate(&mut cmd, &d.0);
        isolate_runtime(&mut cmd, &a);
        let mut daemon = Daemon(
            cmd.env("PATH", &path)
                .env("NO_COLOR", "1")
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(&log_path).unwrap())
                .spawn()
                .unwrap(),
        );
        let mut msg = [0; 32];
        let len = receiver.recv(&mut msg).unwrap();
        assert_eq!(&msg[..len], b"READY=1");
        until(
            "systemd-notify daemon logs once while idle",
            15,
            &logs,
            || logs().contains("no seats configured"),
        );
        assert!(daemon.0.try_wait().unwrap().is_none());
        signal(&daemon, "-HUP");
        passed(&mut daemon, &logs);
    }
}
