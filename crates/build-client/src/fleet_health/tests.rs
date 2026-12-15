use super::*;
use hgl_ai_proto::{BridgeInstance, Family, Role, Runtime, SeatRecord};

fn now() -> DateTime<Utc> {
    parse_stamp("20261208T120000Z").unwrap()
}

fn policy() -> Fleet {
    Fleet {
        bridge_hosts: BTreeMap::from([(
            "bridge-a".into(),
            BTreeSet::from([Seat::new("w1").unwrap(), Seat::new("w2").unwrap()]),
        )]),
        ..Fleet::default()
    }
}

fn seat(name: &str) -> SeatRecord {
    SeatRecord {
        seat: Seat::new(name).unwrap(),
        role: Role::Implementor,
        runtime: Runtime::Codex,
        family: Family::Gpt,
        profile: None,
        model: "test-model".into(),
        effort: None,
        turn: None,
        held: None,
        activity: None,
    }
}

fn bridge(host: &str, id: &str, at: DateTime<Utc>, seats: &[&str]) -> HostRecord {
    HostRecord {
        host: host.into(),
        bridge: Some(BridgeInstance {
            running_version: String::new(),
            running_commit: None,
            started_at: String::new(),
            id: id.into(),
            pid: 42,
            upgrading: false,
            draining_since: None,
        }),
        seats: seats.iter().map(|name| seat(name)).collect(),
        updated_at: utc_stamp(at),
        policy: Default::default(),
        power: Default::default(),
        memcap_gb: 32,
        work_root_free_gb: 100,
        min_free_gb: None,
        free_measured: true,
        accounts_capable: true,
        seat_builds: None,
    }
}

fn builder(label: &str) -> BuilderRecord {
    // The original wire shape continues to work with no restart telemetry.
    serde_json::from_value(serde_json::json!({
        "label": label,
        "inbox": format!("builder-{label}"),
        "platform": "linux",
        "executor": "local",
        "reachable": true,
        "state": "active",
        "slots": 2,
        "busy": 0,
        "updated_at": utc_stamp(now()),
    }))
    .unwrap()
}

fn run(id: &str, status: BuildStatus, started: DateTime<Utc>) -> Summary {
    serde_json::from_value(serde_json::json!({
        "v": 1,
        "id": id,
        "repo": "demo",
        "host": "builder-a",
        "platform": "linux",
        "executor": "local",
        "status": status,
        "started_at": utc_stamp(started),
        "log_dir": "",
        "steps": [],
    }))
    .unwrap()
}

fn check(policy: &Fleet, snapshot: &Snapshot) -> Vec<Finding> {
    evaluate(policy, Duration::from_secs(7200), snapshot, now())
}

#[test]
fn healthy_fleet() {
    let snapshot = Snapshot {
        bridges: vec![bridge("bridge-a", "ab", now(), &["w1", "w2"])],
        builders: vec![builder("builder-a")],
        runs: vec![run(
            "recent",
            BuildStatus::Running,
            now() - TimeDelta::minutes(119),
        )],
        ..Snapshot::default()
    };
    assert!(check(&policy(), &snapshot).is_empty());
}

#[test]
fn missing_policy_host_ignores_a_coordinator_monitor_and_counts_seats_served_elsewhere() {
    let mut monitor = bridge("bridge-a", "", now(), &[]);
    monitor.bridge = None;
    monitor.memcap_gb = 0;
    monitor.policy.main_node = true;
    let snapshot = Snapshot {
        bridges: vec![monitor, bridge("bridge-b", "ac", now(), &["w2"])],
        ..Snapshot::default()
    };
    assert_eq!(
        check(&policy(), &snapshot),
        vec![Finding::MissingBridge {
            host: "bridge-a".into(),
            unserved_seats: vec![Seat::new("w1").unwrap()],
        }],
    );
}

#[test]
fn five_minutes_is_stale_and_a_fresh_successor_restores_coverage() {
    let at = now() - TimeDelta::minutes(5);
    let mut snapshot = Snapshot {
        bridges: vec![bridge("bridge-a", "ab", at, &["w1", "w2"])],
        ..Snapshot::default()
    };
    assert_eq!(
        check(&policy(), &snapshot),
        vec![Finding::StaleBridge {
            host: "bridge-a".into(),
            last_heartbeat: at,
            unserved_seats: policy().bridge_hosts["bridge-a"].iter().cloned().collect(),
        }],
    );
    snapshot.bridges.push(bridge(
        "bridge-a",
        "ac",
        at + TimeDelta::seconds(1),
        &["w1", "w2"],
    ));
    assert!(check(&policy(), &snapshot).is_empty());
}

#[test]
fn drain_and_upgrade_are_stuck_only_after_thirty_minutes() {
    for upgrading in [false, true] {
        let since = now() - TimeDelta::minutes(30);
        let mut outgoing = bridge("bridge-a", "ab", now(), &["w1"]);
        let instance = outgoing.bridge.as_mut().unwrap();
        instance.upgrading = upgrading;
        instance.draining_since = Some(utc_stamp(since));
        let mut snapshot = Snapshot {
            bridges: vec![outgoing, bridge("bridge-a", "ac", now(), &["w2"])],
            ..Snapshot::default()
        };
        assert!(check(&policy(), &snapshot).is_empty());
        let since = since - TimeDelta::seconds(1);
        snapshot.bridges[0].bridge.as_mut().unwrap().draining_since = Some(utc_stamp(since));
        let findings = check(&policy(), &snapshot);
        assert_eq!(
            findings,
            vec![Finding::StuckBridge {
                host: "bridge-a".into(),
                instance: "ab".into(),
                upgrading,
                since,
                last_heartbeat: now(),
                unserved_seats: vec![Seat::new("w1").unwrap()],
            }]
        );
        let diagnostic = findings[0].to_string();
        assert!(diagnostic.contains(if upgrading { "upgrading" } else { "draining" }));
        assert!(diagnostic.contains("last heartbeat 20261208T120000Z, unserved seats: w1"));
    }
}

#[test]
fn a_known_drain_suppresses_only_the_state_fault() {
    let mut policy = policy();
    let mut unknown = builder("unknown");
    unknown.state = "draining".into();
    let mut planned = builder("planned");
    planned.state = "draining".into();
    planned.reachable = false;
    policy
        .builder_drains
        .insert(planned.label.clone(), "operator maintenance".into());
    let mut deploy = builder("deploy");
    deploy.state = "draining".into();
    deploy.outgoing = Some(hgl_ai_proto::build::OutgoingBuilder { pid: 23, jobs: 1 });
    let snapshot = Snapshot {
        bridges: vec![bridge("bridge-a", "ab", now(), &["w1", "w2"])],
        builders: vec![unknown, planned, deploy],
        ..Snapshot::default()
    };
    assert_eq!(
        check(&policy, &snapshot),
        vec![
            Finding::NonActiveBuilder {
                builder: "unknown".into(),
                state: "draining".into()
            },
            Finding::UnreachableBuilder {
                builder: "planned".into()
            },
        ],
    );
}

#[test]
fn only_the_restart_window_suppresses_the_transport_fault() {
    let mut remote = builder("remote");
    remote.state = "draining".into();
    remote.reachable = false;
    remote.restart_window = Some(hgl_ai_proto::build::RestartWindow {
        starts_at: now(),
        ends_at: now() + TimeDelta::minutes(30),
    });
    let fault = [Finding::UnreachableBuilder {
        builder: "remote".into(),
    }];
    let mut findings = Vec::new();
    check_builder(
        &Fleet::default(),
        &remote,
        now() - TimeDelta::seconds(1),
        &mut findings,
    );
    assert_eq!(findings, fault);
    findings.clear();
    check_builder(&Fleet::default(), &remote, now(), &mut findings);
    assert!(findings.is_empty());
    check_builder(
        &Fleet::default(),
        &remote,
        now() + TimeDelta::minutes(30),
        &mut findings,
    );
    assert_eq!(findings, fault);
}

#[test]
fn a_rising_service_restart_count_faults_an_idle_builder() {
    let policy = Fleet::default();
    let evidence = |nrestarts| BuilderRestarts::Systemd {
        unit: "builder.service".into(),
        nrestarts,
    };
    let mut record = builder("builder-a");
    record.restarts = Some(evidence(1));
    let mut snapshot = Snapshot {
        builders: vec![record],
        ..Snapshot::default()
    };
    assert!(check(&policy, &snapshot).is_empty());
    snapshot.builders[0].restarts = Some(evidence(2));
    let findings = check(&policy, &snapshot);
    assert_eq!(
        findings,
        vec![Finding::BuilderRestarts {
            builder: "builder-a".into(),
            evidence: evidence(2)
        }]
    );
    assert!(
        findings[0]
            .to_string()
            .contains("builder-a has repeated service restarts (builder.service NRestarts=2)")
    );
}

#[test]
fn requeue_window_counts_distinct_builds_per_builder() {
    let event = |builder: &str, build: &str, age| ShutdownRequeue {
        builder: builder.into(),
        build_id: build.into(),
        at: now() - TimeDelta::seconds(age),
    };
    let policy = Fleet::default();
    let mut snapshot = Snapshot {
        shutdown_requeues: vec![
            event("builder-a", "one", 120),
            event("builder-a", "one", 60),
            event("builder-a", "old", 3601),
            event("builder-b", "other", 1),
        ],
        ..Snapshot::default()
    };
    assert!(check(&policy, &snapshot).is_empty());
    snapshot
        .shutdown_requeues
        .push(event("builder-a", "two", 3600));
    let findings = check(&policy, &snapshot);
    assert_eq!(
        findings,
        vec![Finding::ShutdownRequeues {
            builder: "builder-a".into(),
            build_ids: vec!["one".into(), "two".into()],
        }]
    );
    assert!(findings[0].to_string().contains("one, two"));
}

#[test]
fn queued_builds_over_fifteen_minutes_have_one_incident_across_moves() {
    let cutoff = now() - TimeDelta::minutes(15);
    let old = cutoff - TimeDelta::seconds(1);
    let mut snapshot = Snapshot {
        runs: vec![
            run("late", BuildStatus::Queued, old),
            run("equal", BuildStatus::Queued, cutoff),
            run("future", BuildStatus::Queued, now() + TimeDelta::minutes(1)),
            run("running", BuildStatus::Running, old),
            run("ended", BuildStatus::Pass, old),
        ],
        ..Snapshot::default()
    };
    let findings = check(&Fleet::default(), &snapshot);
    assert_eq!(
        findings,
        vec![Finding::QueuedBuild {
            builder: "builder-a".into(),
            build_id: "late".into(),
            elapsed_secs: 901,
        }]
    );
    assert!(findings[0].to_string().contains("queued for 901s"));
    snapshot.runs[0].host = "builder-b".into();
    assert_eq!(
        check(&Fleet::default(), &snapshot)[0].incident_key(),
        findings[0].incident_key()
    );
    snapshot.runs[0].status = BuildStatus::Running;
    assert!(check(&Fleet::default(), &snapshot).is_empty());
}

#[test]
fn only_running_builds_older_than_the_turn_timeout_are_orphans() {
    let old = now() - TimeDelta::seconds(7201);
    let snapshot = Snapshot {
        runs: vec![
            run("old", BuildStatus::Running, old),
            run("done", BuildStatus::Pass, old),
            run("queued", BuildStatus::Queued, now()),
            run("equal", BuildStatus::Running, old + TimeDelta::seconds(1)),
            run("recent", BuildStatus::Running, old + TimeDelta::seconds(2)),
        ],
        ..Snapshot::default()
    };
    assert_eq!(
        check(&Fleet::default(), &snapshot),
        vec![Finding::OverdueBuild {
            builder: "builder-a".into(),
            build_id: "old".into(),
            elapsed_secs: 7201,
            timeout_secs: 7200,
        }],
    );
}
