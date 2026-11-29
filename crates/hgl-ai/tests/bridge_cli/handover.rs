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
        .map(|line| serde_json::from_str(line).unwrap())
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
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../bridge/fixtures/codex-ok.jsonl");
    let (a, cfg) = seat_host(
        root,
        hub,
        &token,
        "host-a",
        &format!("{old_body}\ncat '{}'", fixture.display()),
    );
    let (b, _) = seat_host(
        root,
        hub,
        &token,
        "host-b",
        &format!("cat '{}'", fixture.display()),
    );
    assert!(hgl(&cfg, &["init"]).output().unwrap().status.success());
    (a, b, cfg)
}

fn log(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("bridge.log")).unwrap_or_default()
}

#[test]
fn handover_moves_idle_seats_while_a_turn_finishes_and_takes_notes_once() {
    let d = Scratch::new("handover");
    let Some(hub) = Hub::start(&d.0) else { return };
    let gate = d.0.join("release");
    let finished = d.0.join("finished");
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
        let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
            .await
            .unwrap();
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
    until("A's agent started", 20, &logs, || {
        lines(&a.join("calls")) == 1
    });

    signal(&old, "-HUP");
    until("handover is visible", 20, &logs, || {
        out(&hgl(&cfg, &["bridge", "status"]).output().unwrap()).contains("upgrading: 1 turns left")
    });
    send(&cfg, "w1", "The note sent during handover");
    let new = start_bridge_with(&d.0, &b, &cfg, &[]);
    let new_pid = new.0.id();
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
        || lines(&b.join("calls")) == 1 && log(&b).contains("outcome=Clean"),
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
    assert_eq!(lines(&a.join("calls")), 1);

    std::fs::write(gate, "").unwrap();
    passed(&mut old, &logs);
    assert!(finished.exists(), "A's turn was interrupted\n{}", logs());
    assert!(log(&a).contains("outcome=Clean"), "{}", logs());
    until("B handles the waiting w1 note", 20, &logs, || {
        lines(&b.join("calls")) == 2 && log(&b).matches("outcome=Clean").count() == 2
    });
    let hosts = status(&cfg);
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].bridge.as_ref().unwrap().pid, new_pid);
    assert_eq!(hosts[0].seats.len(), 2);
    stop_bridge(new, &logs);
    assert_eq!(lines(&a.join("calls")), 1, "{}", logs());
    assert_eq!(lines(&b.join("calls")), 2, "{}", logs());
}

#[test]
fn a_handover_timeout_stops_the_stuck_turn_and_a_restart_takes_its_note() {
    let d = Scratch::new("handover-timeout");
    let Some(hub) = Hub::start(&d.0) else { return };
    let pid = d.0.join("agent.pid");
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
    until("B finishes the redelivered note", 30, &logs, || {
        lines(&b.join("calls")) == 1 && log(&b).contains("outcome=Clean")
    });
    stop_bridge(new, &logs);
    assert_eq!(lines(&a.join("calls")), 1, "{}", logs());
    assert_eq!(lines(&b.join("calls")), 1, "{}", logs());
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
