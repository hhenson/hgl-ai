//! Unit tests for `units/watcher/` (no wall clock, no real processes, no sleeps).
//!
//! Carries the v2 logic tests from `fleet_health`, `fleet_priority`, `coord/fleet_health`,
//! `coord/idle`, `disk_watch`, `host_disk` and `timer/engine`, plus every v3 stall kind and
//! the unit's own proof (stalls on tick, none with limits raised).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use crate::checks::idle::IdleSnapshot;
use crate::checks::{
    FirstSeen, check_forge_aside, check_not_run_wait, check_ready_stalled,
    check_restart_and_reboot, check_scheduler_stale, check_schedules_missed, check_unread_inbox,
    check_workers_scoped, next_slot_after,
};
use crate::disk::{
    self, DiskLevel, HostDisk, HostTree, host_disks, human_bytes, largest, level, over_budget,
};
use crate::fleet_health::priority_join::{
    EndedInfo, SequencePriority, Shared as PriorityShared, TaskRecords, TreeInfo, join,
};
use crate::fleet_health::{
    BridgeInstance, BuildStatus, BuilderRecord, BuilderRestarts, EvidenceGap, Finding,
    HealthLimits, HostRecord, OutgoingBuilder, Power, PriorityAssignment, RestartWindow,
    SeatActivity, SeatHeld, SeatRecord, SeatTurn, ShutdownRequeue, Snapshot, Summary, TaskKey,
    assigned_idle_incident, check_builder, evaluate,
};
use crate::hub_store::Absent;
use crate::ledger::{self, LEDGER_KEY, Ledger};
use crate::rules::{FleetRules, Hold, Holds, Limits, Rules, ScheduleKind};
use crate::stall::Stall;
use crate::{Placements, command as cmd, schema, service};
use chrono::{DateTime, TimeDelta, Utc};
use futures::StreamExt;
use hgl_ai_kit::clock::{ScriptedClock, parse_stamp, utc_stamp};
use hgl_ai_kit::hub::Place;
use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::hub::nats::MAX_DOC_BYTES;
use hgl_ai_kit::{Check, Clock, Draft, Hub, HubError, Revision, command};
use serde_json::{Value, json};

fn t(stamp: &str) -> DateTime<Utc> {
    parse_stamp(stamp).unwrap()
}

/// Publish `stalls` as a round that sees every incident.
async fn publish_stalls(
    hub: &dyn Hub,
    ledger: &mut Ledger,
    revision: Revision,
    stalls: &[Stall],
    now: DateTime<Utc>,
    force_save: bool,
) -> Result<usize, HubError> {
    ledger::publish_scoped(hub, ledger, revision, stalls, now, force_save, |_| true).await
}

fn reconcile(ledger: &mut Ledger, stalls: &[Stall], now: DateTime<Utc>) -> bool {
    ledger.reconcile_scoped(stalls, now, |_| true)
}

fn check_v3_workers(
    tasks: &[Value],
    seats: &[Value],
    rules: &Rules,
    limits: &Limits,
    now: DateTime<Utc>,
    first_seen: &mut FirstSeen,
) -> Vec<Stall> {
    check_workers_scoped(tasks, seats, rules, limits, now, first_seen, |_| true)
}

async fn health_checks(hub: &dyn Hub) -> Vec<Check> {
    service::health_checks_with(hub, Some(&Placements::new()), Err(Absent::Unnamed)).await
}

fn default_health_limits() -> HealthLimits {
    HealthLimits {
        heartbeat_limit: Some(TimeDelta::minutes(5)),
        drain_limit: Some(TimeDelta::minutes(30)),
        requeue_window: Some(TimeDelta::hours(1)),
        queue_limit: Some(TimeDelta::minutes(15)),
        turn_timeout: Some(Duration::from_secs(7200)),
        priority_idle: Some(TimeDelta::minutes(30)),
    }
}

fn bridge_policy() -> FleetRules {
    FleetRules {
        bridge_hosts: BTreeMap::from([(
            "bridge-a".into(),
            BTreeSet::from(["w1".into(), "w2".into()]),
        )]),
        ..FleetRules::default()
    }
}

fn seat_rec(name: &str) -> SeatRecord {
    SeatRecord {
        seat: name.into(),
        role: "implementor".into(),
        turn: None,
        held: None,
        activity: None,
    }
}

fn bridge_rec(host: &str, id: &str, at: DateTime<Utc>, seats: &[&str]) -> HostRecord {
    HostRecord {
        host: host.into(),
        main_node: false,
        power: Power::Awake,
        bridge: Some(BridgeInstance {
            running_version: String::new(),
            running_commit: None,
            started_at: String::new(),
            id: id.into(),
            pid: 42,
            upgrading: false,
            draining_since: None,
        }),
        seats: seats.iter().map(|n| seat_rec(n)).collect(),
        memcap_gb: 32,
        work_root_free_gb: 100,
        min_free_gb: None,
        free_measured: true,
        updated_at: utc_stamp(at),
    }
}

fn builder_rec(label: &str) -> BuilderRecord {
    BuilderRecord {
        label: label.into(),
        reachable: true,
        state: "active".into(),
        image_digest: None,
        outgoing: None,
        restart_window: None,
        restarts: None,
    }
}

fn run_rec(id: &str, status: BuildStatus, started: DateTime<Utc>) -> Summary {
    Summary {
        id: id.into(),
        repo: "demo".into(),
        host: "builder-a".into(),
        status,
        started_at: utc_stamp(started),
    }
}

// --- v2 fleet_health tests ---

#[test]
fn healthy_fleet_produces_no_findings() {
    let now = t("20261208T120000Z");
    let snapshot = Snapshot {
        bridges: vec![bridge_rec("bridge-a", "ab", now, &["w1", "w2"])],
        builders: vec![builder_rec("builder-a")],
        runs: vec![run_rec(
            "20261208-100100-abcdef",
            BuildStatus::Running,
            now - TimeDelta::minutes(119),
        )],
        ..Snapshot::default()
    };
    let findings = evaluate(&bridge_policy(), &default_health_limits(), &snapshot, now);
    assert!(findings.is_empty());
}

#[test]
fn missing_policy_host_ignores_monitor_and_counts_seats_served_elsewhere() {
    let now = t("20261208T120000Z");
    let mut monitor = bridge_rec("bridge-a", "", now, &[]);
    monitor.bridge = None;
    monitor.memcap_gb = 0;
    monitor.main_node = true;
    let snapshot = Snapshot {
        bridges: vec![monitor, bridge_rec("bridge-b", "ac", now, &["w2"])],
        ..Snapshot::default()
    };
    let findings = evaluate(&bridge_policy(), &default_health_limits(), &snapshot, now);
    assert_eq!(
        findings,
        vec![Finding::MissingBridge {
            host: "bridge-a".into(),
            unserved_seats: vec!["w1".into()],
        }]
    );
    let stall = findings[0].to_stall(&default_health_limits(), now);
    assert!(schema::accepts("evt.watcher.stall.v10", &stall.body));
}

#[test]
fn five_minutes_is_stale_and_fresh_successor_restores_coverage() {
    let now = t("20261208T120000Z");
    let at = now - TimeDelta::minutes(5);
    let mut snapshot = Snapshot {
        bridges: vec![bridge_rec("bridge-a", "ab", at, &["w1", "w2"])],
        ..Snapshot::default()
    };
    let limits = default_health_limits();
    let findings = evaluate(&bridge_policy(), &limits, &snapshot, now);
    assert_eq!(
        findings,
        vec![Finding::StaleBridge {
            host: "bridge-a".into(),
            last_heartbeat: at,
            unserved_seats: vec!["w1".into(), "w2".into()],
        }]
    );
    assert!(schema::accepts(
        "evt.watcher.stall.v10",
        &findings[0].to_stall(&limits, now).body
    ));
    snapshot.bridges.push(bridge_rec(
        "bridge-a",
        "ac",
        at + TimeDelta::seconds(1),
        &["w1", "w2"],
    ));
    assert!(evaluate(&bridge_policy(), &limits, &snapshot, now).is_empty());
}

#[test]
fn drain_and_upgrade_are_stuck_only_after_limit() {
    let now = t("20261208T120000Z");
    let limits = default_health_limits();
    for upgrading in [false, true] {
        let since = now - TimeDelta::minutes(30);
        let mut outgoing = bridge_rec("bridge-a", "ab", now, &["w1"]);
        let instance = outgoing.bridge.as_mut().unwrap();
        instance.upgrading = upgrading;
        instance.draining_since = Some(utc_stamp(since));
        let mut snapshot = Snapshot {
            bridges: vec![outgoing, bridge_rec("bridge-a", "ac", now, &["w2"])],
            ..Snapshot::default()
        };
        assert!(evaluate(&bridge_policy(), &limits, &snapshot, now).is_empty());
        let since = since - TimeDelta::seconds(1);
        snapshot.bridges[0].bridge.as_mut().unwrap().draining_since = Some(utc_stamp(since));
        let findings = evaluate(&bridge_policy(), &limits, &snapshot, now);
        assert_eq!(
            findings,
            vec![Finding::StuckBridge {
                host: "bridge-a".into(),
                instance: "ab".into(),
                upgrading,
                since,
                last_heartbeat: now,
                unserved_seats: vec!["w1".into()],
            }]
        );
        assert!(schema::accepts(
            "evt.watcher.stall.v10",
            &findings[0].to_stall(&limits, now).body
        ));
    }
}

#[test]
fn builder_drains_restart_window_restarts_requeues_and_builds() {
    let now = t("20261208T120000Z");
    let limits = default_health_limits();
    let mut policy = bridge_policy();
    let mut unknown = builder_rec("unknown");
    unknown.state = "draining".into();
    let mut planned = builder_rec("planned");
    planned.state = "draining".into();
    planned.reachable = false;
    policy
        .builder_drains
        .insert("planned".into(), "maintenance".into());
    let mut deploy = builder_rec("deploy");
    deploy.state = "draining".into();
    deploy.outgoing = Some(OutgoingBuilder { pid: 23, jobs: 1 });
    let snapshot = Snapshot {
        bridges: vec![bridge_rec("bridge-a", "ab", now, &["w1", "w2"])],
        builders: vec![unknown, planned, deploy],
        ..Snapshot::default()
    };
    let findings = evaluate(&policy, &limits, &snapshot, now);
    assert_eq!(
        findings,
        vec![
            Finding::NonActiveBuilder {
                builder: "unknown".into(),
                state: "draining".into()
            },
            Finding::UnreachableBuilder {
                builder: "planned".into()
            },
        ]
    );
    for f in &findings {
        assert!(schema::accepts(
            "evt.watcher.stall.v10",
            &f.to_stall(&limits, now).body
        ));
    }

    // Restart window suppresses unreachable only inside [starts_at, ends_at).
    let mut remote = builder_rec("remote");
    remote.state = "draining".into();
    remote.reachable = false;
    remote.restart_window = Some(RestartWindow {
        starts_at: now,
        ends_at: now + TimeDelta::minutes(30),
    });
    let mut out = Vec::new();
    check_builder(
        &FleetRules::default(),
        &remote,
        now - TimeDelta::seconds(1),
        &mut out,
    );
    assert_eq!(out.len(), 1);
    out.clear();
    check_builder(&FleetRules::default(), &remote, now, &mut out);
    assert!(out.is_empty());
    check_builder(
        &FleetRules::default(),
        &remote,
        now + TimeDelta::minutes(30),
        &mut out,
    );
    assert_eq!(out.len(), 1);

    // Rising restart count >= 2 faults an idle builder.
    let mut restarted = builder_rec("builder-a");
    restarted.restarts = Some(BuilderRestarts::Systemd {
        unit: "builder.service".into(),
        nrestarts: 1,
    });
    let mut snap = Snapshot {
        builders: vec![restarted],
        ..Snapshot::default()
    };
    assert!(evaluate(&FleetRules::default(), &limits, &snap, now).is_empty());
    snap.builders[0].restarts = Some(BuilderRestarts::Systemd {
        unit: "builder.service".into(),
        nrestarts: 2,
    });
    let findings = evaluate(&FleetRules::default(), &limits, &snap, now);
    assert_eq!(findings.len(), 1);
    assert!(schema::accepts(
        "evt.watcher.stall.v10",
        &findings[0].to_stall(&limits, now).body
    ));

    // Requeue window counts distinct builds per builder.
    let ev = |builder: &str, id: &str, age: i64| ShutdownRequeue {
        builder: builder.into(),
        build_id: id.into(),
        at: now - TimeDelta::seconds(age),
    };
    let mut snap = Snapshot {
        shutdown_requeues: vec![
            ev("builder-a", "20261208-115800-000001", 120),
            ev("builder-a", "20261208-115800-000001", 60),
            ev("builder-a", "20261208-105900-000002", 3601),
            ev("builder-b", "20261208-115959-000003", 1),
        ],
        ..Snapshot::default()
    };
    assert!(evaluate(&FleetRules::default(), &limits, &snap, now).is_empty());
    snap.shutdown_requeues
        .push(ev("builder-a", "20261208-110000-000004", 3600));
    let findings = evaluate(&FleetRules::default(), &limits, &snap, now);
    assert_eq!(
        findings,
        vec![Finding::ShutdownRequeues {
            builder: "builder-a".into(),
            build_ids: vec![
                "20261208-110000-000004".into(),
                "20261208-115800-000001".into(),
            ],
        }]
    );
    assert!(schema::accepts(
        "evt.watcher.stall.v10",
        &findings[0].to_stall(&limits, now).body
    ));

    // Queued build > 15m and overdue running build > turn_timeout / local recipe timeout.
    let cutoff = now - TimeDelta::minutes(15);
    let snap = Snapshot {
        runs: vec![
            run_rec(
                "20261208-114459-000001",
                BuildStatus::Queued,
                cutoff - TimeDelta::seconds(1),
            ),
            run_rec("20261208-114500-000002", BuildStatus::Queued, cutoff),
            run_rec(
                "20261208-095959-000003",
                BuildStatus::Running,
                now - TimeDelta::seconds(7201),
            ),
            run_rec(
                "20261208-112959-000004",
                BuildStatus::Running,
                now - TimeDelta::seconds(1801),
            ),
        ],
        local_run_timeouts: BTreeMap::from([(
            "20261208-112959-000004".into(),
            Duration::from_secs(1800),
        )]),
        ..Snapshot::default()
    };
    let findings = evaluate(&FleetRules::default(), &limits, &snap, now);
    assert_eq!(findings.len(), 3);
    for f in &findings {
        assert!(schema::accepts(
            "evt.watcher.stall.v10",
            &f.to_stall(&limits, now).body
        ));
    }
}

// --- v2 priority idle + fleet_priority::join tests ---

#[test]
fn priority_idle_threshold_clock_holds_and_missing_evidence() {
    let now = t("20261209T120000Z");
    let ago = |mins: i64, secs: i64| now - TimeDelta::minutes(mins) - TimeDelta::seconds(secs);
    let limits = default_health_limits();
    let rec = |name: &str, last: Option<DateTime<Utc>>| SeatRecord {
        seat: name.into(),
        role: "implementor".into(),
        turn: None,
        held: None,
        activity: Some(SeatActivity {
            observed_since: utc_stamp(ago(120, 0)),
            last_turn_ended_at: last.map(utc_stamp),
        }),
    };
    let host_with = |name: &str, at: DateTime<Utc>, seats: Vec<SeatRecord>| HostRecord {
        seats,
        ..bridge_rec(name, "h.1", at, &[])
    };
    let assign = |name: &str, issue: u64, assigned_at: DateTime<Utc>| PriorityAssignment {
        task: TaskKey {
            repo: "demo".into(),
            issue,
        },
        seat: name.into(),
        priority: "label priority".into(),
        assignment: "note #7".into(),
        assigned_at,
        hold: None,
        waits: Vec::new(),
    };
    let run = |bridges: Vec<HostRecord>, priority: Vec<PriorityAssignment>| {
        let snap = Snapshot {
            bridges,
            priority,
            ..Snapshot::default()
        };
        evaluate(&FleetRules::default(), &limits, &snap, now)
    };

    // Inclusive at 30m, healthy at 29m59s.
    let at_n = run(
        vec![host_with("h", now, vec![rec("w1", Some(ago(30, 0)))])],
        vec![assign("w1", 365, ago(90, 0))],
    );
    assert_eq!(at_n.len(), 1);
    assert_eq!(at_n[0].incident_key(), "assigned-idle:w1:demo#365:note #7");
    assert!(schema::accepts(
        "evt.watcher.stall.v10",
        &at_n[0].to_stall(&limits, now).body
    ));
    assert!(
        run(
            vec![host_with("h", now, vec![rec("w1", Some(ago(29, 59)))])],
            vec![assign("w1", 365, ago(90, 0))],
        )
        .is_empty()
    );

    // Running turn suppresses idle.
    let mut busy = rec("w1", Some(ago(300, 0)));
    busy.turn = Some(SeatTurn {
        task: Some(TaskKey {
            repo: "demo".into(),
            issue: 365,
        }),
        review: false,
        started_at: utc_stamp(ago(240, 0)),
    });
    assert!(
        run(
            vec![host_with("h", now, vec![busy])],
            vec![assign("w1", 365, ago(400, 0))],
        )
        .is_empty()
    );

    // Covering hold suppresses idle.
    let mut held = rec("w1", Some(ago(60, 0)));
    held.held = Some(SeatHeld {
        id: Some(3),
        reason: "maintenance".into(),
        queued: 1,
    });
    assert!(
        run(
            vec![host_with("h", now, vec![held])],
            vec![assign("w1", 365, ago(90, 0))],
        )
        .is_empty()
    );

    // Missing activity evidence reports PriorityActivityUnknown after threshold.
    let mut no_act = rec("w1", None);
    no_act.activity = None;
    let unknown = run(
        vec![host_with("h", now, vec![no_act])],
        vec![assign("w1", 365, ago(30, 0))],
    );
    assert!(matches!(
        &unknown[..],
        [Finding::PriorityActivityUnknown { .. }]
    ));
    assert!(schema::accepts(
        "evt.watcher.stall.v10",
        &unknown[0].to_stall(&limits, now).body
    ));
    assert_eq!(
        assigned_idle_incident(
            "w1",
            &TaskKey {
                repo: "demo".into(),
                issue: 365
            },
            "note #7"
        ),
        "assigned-idle:w1:demo#365:note #7"
    );

    // Evidence gap produces PriorityEvidenceUnavailable.
    let snap = Snapshot {
        priority_gaps: vec![EvidenceGap {
            reference: "demo#366".into(),
            detail: "could not read".into(),
        }],
        ..Snapshot::default()
    };
    let gaps = evaluate(&FleetRules::default(), &limits, &snap, now);
    assert_eq!(gaps.len(), 1);
    assert!(schema::accepts(
        "evt.watcher.stall.v10",
        &gaps[0].to_stall(&limits, now).body
    ));
}

#[test]
fn fleet_priority_join_rules() {
    let hosts = vec![bridge_rec("host-a", "h.1", t("20261209T120000Z"), &["w1"])];
    let mut holds = Holds::default();
    let tree = |seq: Option<u64>, handoff: Option<u64>| TreeInfo {
        host: "host-a".into(),
        seat: "w1".into(),
        task: TaskKey {
            repo: "demo".into(),
            issue: 365,
        },
        review: false,
        created_at: "20261209T100000Z".into(),
        seq,
        handoff_seq: handoff,
    };
    let shared = PriorityShared {
        controller: "controller",
        hosts: &hosts,
        holds: &holds,
    };
    let a = join(
        &shared,
        &tree(Some(5), Some(9)),
        TaskRecords {
            open_issue: true,
            priority_labels: vec!["priority".into()],
            handoff_at: Some("20261209T113000Z".into()),
            ..TaskRecords::default()
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(a.priority, "label priority");
    assert_eq!(a.assignment, "note #9");
    assert_eq!(a.assigned_at, t("20261209T113000Z"));

    // Ended assignment is stale until a later handoff.
    assert!(
        join(
            &shared,
            &tree(Some(5), Some(9)),
            TaskRecords {
                ended: Some(EndedInfo { seq: 9 }),
                open_issue: true,
                priority_labels: vec!["priority".into()],
                ..TaskRecords::default()
            }
        )
        .unwrap()
        .is_none()
    );
    assert!(
        join(
            &shared,
            &tree(Some(5), Some(12)),
            TaskRecords {
                ended: Some(EndedInfo { seq: 9 }),
                open_issue: true,
                sequence: Some(SequencePriority {
                    level: "p1".into(),
                    source: "owner".into(),
                }),
                ..TaskRecords::default()
            }
        )
        .unwrap()
        .is_some()
    );

    // Hold on host-a is recorded; hold on host-b is not.
    holds.holds.push(Hold {
        id: 4,
        host: Some("host-b".into()),
        seats: Vec::new(),
        reason: "other".into(),
        by: "controller".into(),
        at: "20261209T110000Z".into(),
        until: None,
        restart: false,
        covers: None,
    });
    let shared2 = PriorityShared {
        controller: "controller",
        hosts: &hosts,
        holds: &holds,
    };
    assert_eq!(
        join(
            &shared2,
            &tree(Some(5), None),
            TaskRecords {
                open_issue: true,
                priority_labels: vec!["priority".into()],
                ..TaskRecords::default()
            }
        )
        .unwrap()
        .unwrap()
        .hold,
        None
    );
    holds.holds.push(Hold {
        id: 5,
        host: Some("host-a".into()),
        seats: vec!["w1".into()],
        reason: "deploy".into(),
        by: "controller".into(),
        at: "20261209T110000Z".into(),
        until: None,
        restart: false,
        covers: None,
    });
    let shared3 = PriorityShared {
        controller: "controller",
        hosts: &hosts,
        holds: &holds,
    };
    assert!(
        join(
            &shared3,
            &tree(Some(5), None),
            TaskRecords {
                open_issue: true,
                priority_labels: vec!["priority".into()],
                ..TaskRecords::default()
            }
        )
        .unwrap()
        .unwrap()
        .hold
        .is_some()
    );
}

// --- v2 disk_watch + host_disk tests ---

#[test]
fn disk_levels_newest_host_reading_largest_and_over_budget() {
    assert_eq!(level(500, 200), None);
    assert_eq!(level(399, 200), Some(DiskLevel::Low));
    assert_eq!(level(199, 200), Some(DiskLevel::Critical));
    assert_eq!(level(0, 0), None);

    let now = t("20261130T120000Z");
    let mk = |host: &str, free: u64, min: Option<u64>, at: &str, measured: bool| HostRecord {
        host: host.into(),
        work_root_free_gb: free,
        min_free_gb: min,
        free_measured: measured,
        updated_at: at.into(),
        ..HostRecord::default()
    };
    let disks = host_disks(
        &[
            mk("hub", 500, Some(200), "20261130T115000Z", true),
            mk("hub", 300, Some(200), "20261130T115900Z", true),
            mk("old", 1, Some(200), "20261130T100000Z", true),
            mk("legacy", 150, None, "20261130T115900Z", true),
            mk("off", 0, Some(0), "20261130T115900Z", true),
            mk("unread", 0, Some(200), "20261130T115900Z", false),
        ],
        100,
        now,
        Some(TimeDelta::minutes(30)),
    );
    assert_eq!(
        disks,
        vec![
            HostDisk {
                host: "hub".into(),
                free_gb: 300,
                min_free_gb: 200,
                updated_at: Some("20261130T115900Z".into()),
            },
            HostDisk {
                host: "legacy".into(),
                free_gb: 150,
                min_free_gb: 100,
                updated_at: Some("20261130T115900Z".into()),
            },
        ]
    );

    // largest and over_budget compare `build_bytes` from `doc.state.host.trees`.
    let trees = vec![
        HostTree {
            host: "h".into(),
            label: "h=demo=1".into(),
            size_bytes: 9_000_000_000,
            build_bytes: Some(3_000_000_000),
        },
        HostTree {
            host: "h".into(),
            label: "h=demo=2".into(),
            size_bytes: 5_000_000_000,
            build_bytes: Some(60_000_000_000),
        },
        HostTree {
            host: "h".into(),
            label: "h=demo=3".into(),
            size_bytes: 70_000_000_000,
            build_bytes: None,
        },
    ];
    assert_eq!(largest(&trees, 2)[0].0, "h=demo=3");
    assert_eq!(
        over_budget(&trees, 50, 5),
        vec![("h=demo=2".into(), 60_000_000_000)]
    );
    assert_eq!(human_bytes(60_000_000_000), "60.0 GB");
}

// --- v2 coord/idle + timer tests ---

#[test]
fn idle_snapshot_behavior() {
    let start = t("20260401T080000Z");
    let mut host = bridge_rec("host-a", "h.1", start, &["w1", "w2"]);
    let mut snap = IdleSnapshot::default();
    let max_gap = Some(TimeDelta::minutes(10));
    let busy = BTreeSet::from(["w2".into()]);
    let excl = BTreeSet::new();
    snap.observe(start, max_gap, &[host.clone()], &busy, &excl);
    assert_eq!(snap.seats.keys().cloned().collect::<Vec<_>>(), vec!["w1"]);

    // Turn ends idleness; sleep ends idleness; gap restarts idleness.
    host.seats[0].turn = Some(SeatTurn {
        task: None,
        review: false,
        started_at: utc_stamp(start),
    });
    snap.observe(
        start + TimeDelta::minutes(5),
        max_gap,
        &[host.clone()],
        &busy,
        &excl,
    );
    assert!(snap.seats.is_empty());
    host.seats[0].turn = None;
    snap.observe(
        start + TimeDelta::minutes(10),
        max_gap,
        &[host.clone()],
        &busy,
        &excl,
    );
    assert_eq!(snap.seats["w1"].since, "20260401T081000Z");

    // Excluded seat drops immediately.
    let excl_w1 = BTreeSet::from(["w1".into()]);
    snap.observe(
        start + TimeDelta::minutes(15),
        max_gap,
        &[host],
        &busy,
        &excl_w1,
    );
    assert!(!snap.seats.contains_key("w1"));
}

#[test]
fn next_slot_of_every_and_at() {
    assert_eq!(
        next_slot_after(
            &ScheduleKind::Every {
                period: 300,
                offset: 0
            },
            300
        ),
        Some(600)
    );
    assert_eq!(
        next_slot_after(&ScheduleKind::At { at: 500 }, 400),
        Some(500)
    );
    assert_eq!(next_slot_after(&ScheduleKind::At { at: 500 }, 500), None);
}

// --- v3 stall kinds + ledger + end-to-end service on MemoryHub ---

#[test]
fn every_v3_stall_kind_emits_schema_valid_events_and_clears_when_limits_raised() {
    let now = t("20261220T120000Z");
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let main = "dd89230b3cad6c215c3fa63ace259db25906413a";
    let mut rules_val = json!({
        "dispatch_hold": {
            "next": 10,
            "holds": [{
                "id": 6,
                "host": "host-a",
                "reason": "kernel reboot",
                "by": "deploy",
                "at": "20261220T100000Z",
                "restart": true
            }]
        },
        "schedules": {
            "nightly": {
                "name": "nightly",
                "spec": { "schedule": { "every": { "period": 300, "offset": 0 } }, "not_after": 300, "grace": 60 },
                "by": "owner",
                "at": "20261220T110000Z"
            }
        },
        "tasks_in_hand": 4,
        "accounts": {
            "acct-a": { "host": "host-a", "user": "hgl", "runtime": "claude", "workers": 4 }
        },
        "models": {
            "model-a": { "family": "claude" }
        },
        "mix": [{
            "role": "impl",
            "class": "standard",
            "models": [{ "model": "model-a", "accounts": ["acct-a"] }]
        }],
        "stall_limits": {
            "stale_bridge": "5m",
            "stuck_bridge": "30m",
            "ready_stalled": "15m",
            "operator_silent": "20m",
            "not_run_wait": "10m",
            "scheduler_stale": "2m",
            "schedule_missed": "10m",
            "restart_hold": "15m",
            "reboot_pending": "15m",
            "forge_aside": "10m",
            "controller_inbox_overdue": "20m",
            "controller_inbox_alert_every": "1h",
            "min_free_gb": 200,
            "disk_alert_every": "1h",
            "unbound_work": "15m",
            "bound_after_task": "15m",
            "handover": "15m",
            "round_end_owed": "15m"
        }
    });
    let rules = Rules::from_value(&rules_val).unwrap();
    let limits = rules.limits();

    // 1. ready_stalled (review + landing)
    let prs = vec![
        json!({
            "repo": "demo", "number": 10, "head": head, "draft": false,
            "waits": { "on": "review", "since": "20261220T110000Z" },
            "folded": { "place": 1, "id": "e1" }
        }),
        json!({
            "repo": "demo", "number": 11, "head": head, "draft": false,
            "waits": { "on": "landing", "since": "20261220T110000Z" },
            "folded": { "place": 2, "id": "e2" }
        }),
        json!({
            "repo": "demo", "number": 12, "head": head, "draft": false,
            "gate_main": main,
            "waits": {
                "on": "gate", "since": "20261220T110000Z", "result": "not-run",
                "main": main,
                "platforms": [
                    { "work": "build", "platform": "linux-arm64", "id": "20261220-110000-0a0b0c", "reason": "no builder", "cause": "no-builder" }
                ]
            },
            "gate_held": [
                { "work": "build", "platform": "linux-x86_64", "id": "20261220-100000-ffffff", "reason": "old main", "main": head, "since": "20261220T100000Z" }
            ],
            "folded": { "place": 3, "id": "e3" }
        }),
    ];
    let ready = check_ready_stalled(&prs, &[], &rules, &limits, now, &mut FirstSeen::new());
    assert_eq!(ready.len(), 3);
    assert!(
        ready
            .iter()
            .all(|s| schema::accepts("evt.watcher.stall.v10", &s.body))
    );
    assert!(ready.iter().any(|s| s.body["on"] == "landing"));
    assert!(ready.iter().any(|s| s.summary.contains("the landing gate")));
    assert!(ready.iter().any(|s| s.body.get("on").is_none()));

    // 2. not_run_wait: build, run (v2 seat + v3 parts), and gate (ignores gate_held)
    let seats = vec![
        json!({
            "seat": "impl-1", "role": "implementor", "runtime": "codex", "family": "gpt", "model": "model-a",
            "waits": { "on": "build", "result": "not-run", "ask": "a1", "build_id": "20261220-110000-111111", "builder": "b1", "reason": "none", "since": "20261220T110000Z" },
            "folded": { "place": 1, "id": "s1" }
        }),
        json!({
            "parts": { "kind": "worker", "role": "impl", "repo": "demo", "issue": 20 },
            "role": "implementor", "runtime": "claude", "family": "claude", "model": "model-a",
            "task": { "repo": "demo", "issue": 20 },
            "binding": { "number": 1, "host": "host-a", "account": "acct-a", "model": "model-a" },
            "waits": { "on": "test", "result": "not-run", "ask": "a2", "run_id": "20261220-110000-222222", "tester": "t1", "reason": "none", "since": "20261220T110000Z" },
            "folded": { "place": 2, "id": "s2" }
        }),
        json!({
            "parts": { "kind": "worker", "role": "impl", "repo": "demo", "issue": 21 },
            "role": "implementor", "runtime": "claude", "family": "claude", "model": "model-a",
            "task": { "repo": "demo", "issue": 21 },
            "binding": { "number": 1, "host": "host-a", "account": "acct-a", "model": "model-a" },
            "state": "cleared",
            "pending": [{ "number": 1, "host": "host-b" }],
            "folded": { "place": 3, "id": "s3" }
        }),
        json!({
            "parts": { "kind": "control", "name": "controller" },
            "role": "controller", "runtime": "claude", "family": "claude", "model": "model-a",
            "state": "waiting",
            "waits": { "on": "seat", "since": "20261220T110000Z" },
            "folded": { "place": 4, "id": "s4" }
        }),
    ];
    let not_run = check_not_run_wait(&seats, &prs, &limits, now);
    assert_eq!(not_run.len(), 3);
    for s in &not_run {
        assert!(
            schema::accepts("evt.watcher.stall.v10", &s.body),
            "{}",
            s.body
        );
    }
    let gate_stall = not_run.iter().find(|s| s.body["target"] == "gate").unwrap();
    assert_eq!(gate_stall.gate_ids, vec!["20261220-110000-0a0b0c"]);
    assert!(gate_stall.body.get("seat").is_none());
    assert!(gate_stall.body.get("parts").is_none());

    // 3. scheduler_stale (stale & missing) and schedule_missed
    let mut fs = FirstSeen::new();
    let stale_hb = json!({
        "instance": "host-1:9", "lease": 4, "at": "20261220T115000Z",
        "schedules": 1, "armed": 1, "overdue": 0
    });
    let s_stale = check_scheduler_stale(Some(&stale_hb), &limits, now, &mut fs).unwrap();
    assert!(schema::accepts("evt.watcher.stall.v10", &s_stale.body));
    assert!(check_scheduler_stale(None, &limits, now, &mut fs).is_none());
    let later = now + limits.scheduler_stale.unwrap() + TimeDelta::seconds(1);
    let s_missing = check_scheduler_stale(None, &limits, later, &mut fs).unwrap();
    assert!(schema::accepts("evt.watcher.stall.v10", &s_missing.body));
    assert_eq!(s_missing.body["instance"], Value::Null);
    let missed = check_schedules_missed(&rules, &limits, &BTreeMap::new(), now);
    assert_eq!(missed.len(), 1);
    assert!(schema::accepts("evt.watcher.stall.v10", &missed[0].body));

    // 4. restart_hold, reboot_pending, disk
    let hosts = vec![json!({
        "host": "host-a",
        "boot": "20261220T040000Z",
        "work_root_free_gb": 50,
        "min_free_gb": 200,
        "free_measured": true,
        "updated_at": "20261220T115900Z",
        "drain": { "hold": 6, "boot": "20261220T040000Z", "outcome": "stopped" },
        "folded": { "place": 10, "id": "h1" }
    })];
    let rr = check_restart_and_reboot(&rules, &hosts, &limits, now, &mut fs);
    assert_eq!(rr.len(), 2);
    assert!(
        rr.iter()
            .all(|s| schema::accepts("evt.watcher.stall.v10", &s.body))
    );
    let disks = disk::check_hosts(&hosts, &limits, now);
    assert_eq!(disks.len(), 1);
    assert_eq!(disks[0].body["level"], "critical");
    assert!(schema::accepts("evt.watcher.stall.v10", &disks[0].body));

    // 5. forge_aside
    let forge = json!({
        "unit": "forge",
        "overrides": [{ "request": "ov-1", "way": "skip", "outcome": "done", "place": { "stream": "EVT", "seq": 100 }, "time": "20261220T110000Z" }],
        "aside": [{
            "message": { "env": { "id": "msg-1", "kind": "evt.lander.landed", "v": 1, "time": "20261220T105900Z", "sender": "lander" }, "body": {} },
            "place": { "stream": "EVT", "seq": 99 },
            "since": { "stream": "EVT", "seq": 100 },
            "skip": "ov-1"
        }],
        "folded": { "place": 100, "id": "ov-1" }
    });
    let fa = check_forge_aside(Some(&forge), &limits, now, &mut fs);
    assert_eq!(fa.len(), 1);
    assert!(schema::accepts("evt.watcher.stall.v10", &fa[0].body));

    // 6. unread_inbox
    let inbox = check_unread_inbox(&seats, &[], &rules, &limits, now);
    assert_eq!(inbox.len(), 1);
    assert!(schema::accepts("evt.watcher.stall.v10", &inbox[0].body));

    // 7. v3 workers: unbound_work, bound_after_task, handover_open, round_end_owed
    let tasks = vec![
        json!({
            "repo": "demo", "issue": 100,
            "queue": { "priority": false, "created_at": "2026-12-20T11:00:00Z" },
            "folded": { "place": 1, "id": "t1" }
        }),
        json!({
            "repo": "demo", "issue": 21,
            "closed_at": "2026-12-20T11:00:00Z",
            "state": { "name": "DONE", "since": "20261220T110000Z", "place": 2 },
            "folded": { "place": 2, "id": "t2" }
        }),
        json!({
            "repo": "demo", "issue": 20,
            "state": { "name": "WAITING", "for": "push", "detail": "round end", "since": "20261220T110000Z", "place": 3 },
            "workers": [{
                "worker": { "kind": "worker", "role": "impl", "repo": "demo", "issue": 20 },
                "number": 2, "host": "host-b", "account": "acct-a", "model": "model-a"
            }],
            "folded": { "place": 3, "id": "t3" }
        }),
    ];
    let v3 = check_v3_workers(&tasks, &seats, &rules, &limits, now, &mut fs);
    let kinds: BTreeSet<&str> = v3
        .iter()
        .map(|s| s.body["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        BTreeSet::from([
            "unbound_work",
            "bound_after_task",
            "handover_open",
            "round_end_owed"
        ])
    );
    for s in &v3 {
        assert!(
            schema::accepts("evt.watcher.stall.v10", &s.body),
            "{}",
            s.body
        );
    }

    // Raising every limit in doc.rules clears every timed stall!
    for k in [
        "ready_stalled",
        "operator_silent",
        "not_run_wait",
        "scheduler_stale",
        "schedule_missed",
        "restart_hold",
        "reboot_pending",
        "forge_aside",
        "controller_inbox_overdue",
        "unbound_work",
        "bound_after_task",
        "handover",
        "round_end_owed",
    ] {
        rules_val["stall_limits"][k] = json!("10d");
    }
    let raised = Rules::from_value(&rules_val).unwrap().limits();
    assert!(check_ready_stalled(&prs, &[], &rules, &raised, now, &mut FirstSeen::new()).is_empty());
    assert!(check_not_run_wait(&seats, &prs, &raised, now).is_empty());
    assert!(check_scheduler_stale(Some(&stale_hb), &raised, now, &mut fs).is_none());
    assert!(check_schedules_missed(&rules, &raised, &BTreeMap::new(), now).is_empty());
    assert!(check_restart_and_reboot(&rules, &hosts, &raised, now, &mut fs).is_empty());
    assert!(check_forge_aside(Some(&forge), &raised, now, &mut fs).is_empty());
    assert!(check_unread_inbox(&seats, &[], &rules, &raised, now).is_empty());
    assert!(check_v3_workers(&tasks, &seats, &rules, &raised, now, &mut fs).is_empty());
}

#[test]
fn landing_limit_uses_the_larger_live_value_only_for_active_waits() {
    let now = t("20261220T120020Z");
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let pr = json!({
        "repo": "demo", "number": 5, "head": head,
        "waits": { "on": "landing", "since": "20261220T120000Z" }
    });
    let mut task = json!({
        "repo": "demo", "issue": 42, "pr": { "number": 5, "head": head },
        "open_waits": [{ "on": "turn", "detail": "debug", "since": "20261220T120000Z" }]
    });
    let mut rules = Rules::from_value(&json!({
        "stall_limits": { "operator_silent": "20s" },
        "lander": { "review_wait": { "demo": 1 } }
    }))
    .unwrap();
    let check = |task: &Value, rules: &Rules, now| {
        check_ready_stalled(
            std::slice::from_ref(&pr),
            std::slice::from_ref(task),
            rules,
            &rules.limits(),
            now,
            &mut FirstSeen::new(),
        )
    };
    assert_eq!(
        check(&task, &rules, now)[0].body["limit"]["name"],
        "operator_silent"
    );

    task["open_waits"][0]["detail"] = json!("sendback");
    assert!(check(&task, &rules, now).is_empty());
    let stall = &check(&task, &rules, t("20261220T120100Z"))[0];
    assert_eq!(
        stall.body["limit"],
        json!({ "name": "review_wait", "seconds": 60 })
    );
    assert!(stall.summary.contains("the author's turn"));

    task["open_waits"][0]["on"] = json!("queue");
    assert!(
        check(&task, &rules, t("20261220T120100Z"))[0]
            .summary
            .contains("the landing queue")
    );

    rules.lander.review_wait.clear();
    assert_eq!(
        check(&task, &rules, now)[0].body["limit"]["name"],
        "operator_silent"
    );
}

/// Checks one pull request with the waits `pr_waits` and its task with the fields `task`,
/// or no task where that is null. The first-seen store lives from one call to the next.
fn gate_review_check() -> impl FnMut(&Value, &Value, &str) -> Vec<Stall> {
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let rules = Rules::from_value(&json!({
        "stall_limits": { "ready_stalled": "15m", "operator_silent": "20m" },
        "lander": { "review_wait": { "demo": 30 } }
    }))
    .unwrap();
    let mut first_seen = FirstSeen::new();
    move |pr_waits, task, at| {
        let pr = json!({ "repo": "demo", "number": 5, "head": head, "waits": pr_waits });
        let mut task = task.clone();
        if let Some(task) = task.as_object_mut() {
            task.insert("repo".to_owned(), json!("demo"));
            task.insert("issue".to_owned(), json!(42));
            task.insert("pr".to_owned(), json!({ "number": 5, "head": head }));
        }
        check_ready_stalled(
            &[pr],
            &[task],
            &rules,
            &rules.limits(),
            t(at),
            &mut first_seen,
        )
    }
}

#[test]
fn review_stall_uses_its_own_wait_and_waits_for_the_gate() {
    let pr_waits = json!({ "on": "review", "since": "20261220T110000Z", "queue": { "place": 1 } });
    let mut task = json!({
        "open_waits": [
            { "on": "review", "since": "20261220T120000Z" },
            { "on": "gate", "since": "20261220T115900Z" }
        ]
    });
    let mut check_waits = gate_review_check();
    // The gate of the full list goes before the pull request's own.
    let pr_gate = json!({ "on": "gate", "since": "20261220T115000Z" });
    let gate = check_waits(&pr_gate, &task, "20261220T124459Z");
    assert_eq!(gate[0].body["since"], "20261220T115900Z");

    let mut check = |task: &Value, at| check_waits(&pr_waits, task, at);
    let gate = check(&task, "20261220T124459Z");
    assert_eq!(gate.len(), 1);
    assert_eq!(gate[0].body["on"], "landing");
    assert_eq!(gate[0].body["since"], "20261220T115900Z");
    assert!(gate[0].summary.contains("the landing gate"));
    task["open_waits"].as_array_mut().unwrap().pop();
    assert!(check(&task, "20261220T124500Z").is_empty());
    assert!(check(&task, "20261220T131459Z").is_empty());
    let stalls = check(&task, "20261220T131500Z");
    assert_eq!(stalls.len(), 1);
    assert_eq!(stalls[0].body["since"], "20261220T120000Z");
    assert_eq!(
        stalls[0].body["limit"],
        json!({ "name": "review_wait", "seconds": 1800 })
    );
    assert!(schema::accepts("evt.watcher.stall.v10", &stalls[0].body));

    // Without an open task the pull request's own wait is all there is.
    let alone = check(&Value::Null, "20261220T113000Z");
    assert_eq!(alone.len(), 1);
    assert_eq!(alone[0].body["since"], "20261220T110000Z");
    assert_eq!(alone[0].body["limit"], stalls[0].body["limit"]);
}

#[test]
fn review_stall_reads_the_summary_of_a_task_without_open_waits() {
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let mut pr = json!({ "repo": "demo", "number": 5, "head": head, "draft": false });
    let mut task = json!({
        "repo": "demo", "issue": 42, "pr": { "number": 5, "head": head },
        "waits": { "on": "review", "since": "20261220T110000Z" }
    });
    let rules = Rules::from_value(&json!({ "stall_limits": { "ready_stalled": "15m" } })).unwrap();
    let check = |pr: &Value, task: &Value, at| {
        check_ready_stalled(
            std::slice::from_ref(pr),
            std::slice::from_ref(task),
            &rules,
            &rules.limits(),
            t(at),
            &mut FirstSeen::new(),
        )
    };
    assert!(check(&pr, &task, "20261220T111459Z").is_empty());
    let stalls = check(&pr, &task, "20261220T113000Z");
    assert_eq!(stalls.len(), 1);
    assert_eq!(stalls[0].body["since"], "20261220T110000Z");
    assert!(schema::accepts("evt.watcher.stall.v10", &stalls[0].body));

    // A summary of another wait does not hide the pull request's own review.
    pr["waits"] = json!({ "on": "review", "since": "20261220T110500Z" });
    task["waits"]["on"] = json!("build");
    let stalls = check(&pr, &task, "20261220T113000Z");
    assert_eq!(stalls.len(), 1);
    assert_eq!(stalls[0].body["since"], "20261220T110500Z");

    // An empty list means that no wait is open, whatever the summaries say.
    task["waits"]["on"] = json!("review");
    task["open_waits"] = json!([]);
    assert!(check(&pr, &task, "20261220T113000Z").is_empty());
}

#[test]
fn review_stall_waits_for_the_gate_of_a_task_without_open_waits() {
    let none = Value::Null;
    let review = json!({ "on": "review", "since": "20261220T110000Z" });
    let gate = json!({ "on": "gate", "since": "20261220T120000Z" });
    // Each row has the waits of the pull request and of the task, first with the gate and
    // then with the gate alone cleared.
    for (with_gate, cleared) in [
        ([&gate, &review], [&none, &review]),
        ([&review, &gate], [&review, &none]),
    ] {
        let mut check_waits = gate_review_check();
        let mut check =
            |[pr, task]: [&Value; 2], at| check_waits(pr, &json!({ "waits": task }), at);
        assert!(check(with_gate, "20261220T120100Z").is_empty());
        let stalls = check(with_gate, "20261220T123000Z");
        assert_eq!(stalls.len(), 1);
        assert_eq!(stalls[0].body["on"], "landing");
        assert_eq!(stalls[0].body["since"], "20261220T120000Z");
        assert!(stalls[0].summary.contains("the landing gate"));

        // The review gets a fresh budget once the gate clears.
        assert!(check(cleared, "20261220T123100Z").is_empty());
        assert!(check(cleared, "20261220T124559Z").is_empty());
        let stalls = check(cleared, "20261220T124600Z");
        assert_eq!(stalls.len(), 1);
        assert_eq!(stalls[0].body["since"], "20261220T110000Z");
        assert_eq!(stalls[0].body["limit"]["name"], "ready_stalled");
    }

    // Where both summaries name a gate, the pull request's own start counts.
    let later = json!({ "waits": { "on": "gate", "since": "20261220T121000Z" } });
    let mut check = gate_review_check();
    assert!(check(&gate, &later, "20261220T122959Z").is_empty());
    let stalls = check(&gate, &later, "20261220T123000Z");
    assert_eq!(stalls.len(), 1);
    assert_eq!(stalls[0].body["since"], "20261220T120000Z");
}

#[test]
fn review_stall_waits_for_the_pr_gate_when_task_open_waits_lists_queue() {
    let pr_gate = json!({ "on": "gate", "since": "20261220T120000Z", "queue": { "place": 1 } });
    let pr_review = json!({ "on": "review", "since": "20261220T110000Z", "queue": { "place": 1 } });
    let task_queued = json!({
        "open_waits": [
            { "on": "review", "since": "20261220T110000Z" },
            { "on": "queue", "since": "20261220T120000Z" }
        ]
    });
    let task_review = json!({
        "open_waits": [{ "on": "review", "since": "20261220T110000Z" }]
    });

    // State puts `gate` on the PR and `review` + `queue` in `task.open_waits`.
    let mut check = gate_review_check();
    assert!(check(&pr_gate, &task_queued, "20261220T120100Z").is_empty());
    let stalls = check(&pr_gate, &task_queued, "20261220T123000Z");
    assert_eq!(stalls.len(), 1);
    assert_eq!(stalls[0].body["on"], "landing");
    assert_eq!(stalls[0].body["since"], "20261220T120000Z");
    assert!(stalls[0].summary.contains("the landing gate"));

    // When the PR gate clears while still queued, review gets a fresh budget.
    assert!(check(&pr_review, &task_queued, "20261220T123100Z").is_empty());
    assert!(check(&pr_review, &task_queued, "20261220T130059Z").is_empty());
    let stalls = check(&pr_review, &task_queued, "20261220T130100Z");
    assert_eq!(stalls.len(), 1);
    assert!(stalls[0].body.get("on").is_none());
    assert_eq!(stalls[0].body["since"], "20261220T110000Z");
    assert_eq!(
        stalls[0].body["limit"],
        json!({ "name": "review_wait", "seconds": 1800 })
    );

    // When the PR gate clears and leaves the queue, the fresh budget uses ready_stalled.
    let mut check = gate_review_check();
    assert!(check(&pr_gate, &task_queued, "20261220T120100Z").is_empty());
    assert!(check(&Value::Null, &task_review, "20261220T123100Z").is_empty());
    assert!(check(&Value::Null, &task_review, "20261220T124559Z").is_empty());
    let stalls = check(&Value::Null, &task_review, "20261220T124600Z");
    assert_eq!(stalls.len(), 1);
    assert!(stalls[0].body.get("on").is_none());
    assert_eq!(stalls[0].body["since"], "20261220T110000Z");
    assert_eq!(stalls[0].body["limit"]["name"], "ready_stalled");

    // Also under default rules (20m operator_silent, no lander.review_wait).
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let rules = Rules::from_value(&json!({
        "stall_limits": { "ready_stalled": "15m", "operator_silent": "20m" }
    }))
    .unwrap();
    let pr = json!({ "repo": "demo", "number": 5, "head": head, "waits": pr_gate });
    let mut task = task_queued.clone();
    task["repo"] = json!("demo");
    task["issue"] = json!(42);
    task["pr"] = json!({ "number": 5, "head": head });
    let mut first_seen = FirstSeen::new();
    let check_default = |pr: &Value, at, first_seen: &mut FirstSeen| {
        check_ready_stalled(
            std::slice::from_ref(pr),
            std::slice::from_ref(&task),
            &rules,
            &rules.limits(),
            t(at),
            first_seen,
        )
    };
    assert!(check_default(&pr, "20261220T120100Z", &mut first_seen).is_empty());
    let stalls = check_default(&pr, "20261220T122000Z", &mut first_seen);
    assert_eq!(stalls.len(), 1);
    assert_eq!(stalls[0].body["on"], "landing");
    assert_eq!(stalls[0].body["since"], "20261220T120000Z");
    assert_eq!(stalls[0].body["limit"]["name"], "operator_silent");
    let pr_after = json!({ "repo": "demo", "number": 5, "head": head, "waits": pr_review });
    assert!(check_default(&pr_after, "20261220T122100Z", &mut first_seen).is_empty());
    assert!(check_default(&pr_after, "20261220T124059Z", &mut first_seen).is_empty());
    let stalls = check_default(&pr_after, "20261220T124100Z", &mut first_seen);
    assert_eq!(stalls.len(), 1);
    assert!(stalls[0].body.get("on").is_none());
    assert_eq!(stalls[0].body["since"], "20261220T110000Z");
    assert_eq!(stalls[0].body["limit"]["name"], "operator_silent");
}

#[tokio::test]
async fn landing_wait_is_reported_at_the_live_limit() {
    let clock = ScriptedClock::new(t("20261220T120000Z"));
    let mem = MemoryHub::new(Arc::new(clock.clone()));
    let rules = mem.connect("rules");
    let state = mem.connect("state");
    let watcher = mem.connect("watcher");
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let since = utc_stamp(clock.now());
    rules
        .doc_create(
            "doc.rules.rules",
            json!({
                "stall_limits": { "operator_silent": "20m" },
                "lander": { "review_wait": { "demo": 45 } }
            }),
        )
        .await
        .unwrap();
    state
        .doc_create(
            "doc.state.pr.demo.5",
            json!({
                "repo": "demo", "number": 5, "head": head,
                "task": { "repo": "demo", "issue": 42 },
                "waits": { "on": "landing", "since": since },
                "folded": { "place": 1, "id": "p5" }
            }),
        )
        .await
        .unwrap();
    state
        .doc_create(
            "doc.state.task.demo.42",
            json!({
                "repo": "demo", "issue": 42, "pr": { "number": 5, "head": head },
                "state": { "name": "FIXING", "since": since, "place": 2 },
                "folded": { "place": 2, "id": "t42" }
            }),
        )
        .await
        .unwrap();

    clock.advance(TimeDelta::minutes(44));
    assert!(service::check_once(&watcher).await.unwrap().0.is_empty());
    clock.advance(TimeDelta::minutes(1));
    let (stalls, _) = service::check_once(&watcher).await.unwrap();
    assert_eq!(stalls.len(), 1);
    assert_eq!(stalls[0].body["limit"]["seconds"], 2700);
    assert!(stalls[0].summary.contains("the author's turn"));

    assert_eq!(stalls[0].body["on"], "landing");
    assert!(schema::accepts("evt.watcher.stall.v10", &stalls[0].body));
}

/// The stalls of a pull request whose gate waits for the build work `ids`.
fn gate_stalls(ids: &[&str], now: DateTime<Utc>) -> Vec<Stall> {
    let platforms: Vec<Value> = ids
        .iter()
        .map(|id| {
            json!({
                "work": "build", "platform": "linux-arm64", "id": id,
                "reason": "no builder", "cause": "no-builder"
            })
        })
        .collect();
    let pr = json!({
        "repo": "demo", "number": 42, "draft": false,
        "head": "1f0d3c4b5a69788796a5b4c3d2e1f00112233445",
        "waits": {
            "on": "gate", "since": "20261220T110000Z", "result": "not-run",
            "main": "dd89230b3cad6c215c3fa63ace259db25906413a", "platforms": platforms
        },
        "folded": { "place": 1, "id": "p1" }
    });
    let limits = Limits {
        not_run_wait: Some(TimeDelta::minutes(5)),
        ..Limits::default()
    };
    check_not_run_wait(&[], &[pr], &limits, now)
}

/// Gate `not_run_wait` ledger rule: deduplicates same ids, reopens when a new work id
/// appears on the same `(repo, pr, head, main)` without the wait ending, and drops when gone.
#[tokio::test]
async fn gate_not_run_wait_reopens_on_new_work_id_and_deduplicates_replays() {
    let clock = ScriptedClock::new(t("20261220T120000Z"));
    let mem = MemoryHub::new(Arc::new(clock.clone()));
    let hub = mem.connect("watcher");
    let mut sub = mem
        .connect("state")
        .consume("gate-check", &["evt.watcher.stall".to_owned()])
        .await
        .unwrap();

    // Tick 1: work A -> publishes once.
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    let s1 = gate_stalls(&["20261220-110000-aaaaaa"], clock.now());
    assert_eq!(
        publish_stalls(&hub, &mut l, rev, &s1, clock.now(), false)
            .await
            .unwrap(),
        1
    );
    let d1 = sub.next().await.unwrap().unwrap();
    d1.ack().await.unwrap();
    let id1 = d1.message.unwrap().env.id;

    // Tick 2: same work A -> silent.
    clock.advance(TimeDelta::minutes(5));
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    assert_eq!(
        publish_stalls(&hub, &mut l, rev, &s1, clock.now(), false)
            .await
            .unwrap(),
        0
    );

    // Tick 3: new work B joins without wait ending -> reopens with a new event id.
    clock.advance(TimeDelta::minutes(5));
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    let s3 = gate_stalls(
        &["20261220-110000-aaaaaa", "20261220-111000-bbbbbb"],
        clock.now(),
    );
    assert_eq!(
        publish_stalls(&hub, &mut l, rev, &s3, clock.now(), false)
            .await
            .unwrap(),
        1
    );
    let d2 = sub.next().await.unwrap().unwrap();
    d2.ack().await.unwrap();
    let id2 = d2.message.unwrap().env.id;
    assert_ne!(id2, id1);
    assert!(published_cleared(&mem).is_empty());

    // Tick 4: only work B remains (A settled) -> already named, silent!
    clock.advance(TimeDelta::minutes(5));
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    let s4 = gate_stalls(&["20261220-111000-bbbbbb"], clock.now());
    assert_eq!(
        publish_stalls(&hub, &mut l, rev, &s4, clock.now(), false)
            .await
            .unwrap(),
        0
    );

    // Tick 5: wait clears -> ledger drops key and publishes evt.watcher.cleared for the last stall.
    clock.advance(TimeDelta::minutes(5));
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    assert_eq!(
        publish_stalls(&hub, &mut l, rev, &[], clock.now(), false)
            .await
            .unwrap(),
        1
    );
    let (saved, _) = ledger::load(&hub).await.unwrap();
    assert!(saved.active.is_empty());
    let cleared = published_cleared(&mem);
    assert_eq!(cleared.len(), 1);
    assert_eq!(cleared[0].body["key"], s1[0].key);
    assert_eq!(cleared[0].body["event"], id2);
    assert_eq!(cleared[0].body["at"], utc_stamp(clock.now()));
    assert_eq!(cleared[0].env.about, s1[0].about);
}

/// Multi-part `doc.state.unit.forge` assembly and `withdrawn: true` handling.
#[tokio::test]
async fn multipart_forge_unit_document_is_assembled_and_withdrawn_ignored() {
    let clock = ScriptedClock::new(t("20261220T120000Z"));
    let mem = MemoryHub::new(Arc::new(clock));
    let state = mem.connect("state");
    let watcher = mem.connect("watcher");
    let set_id = "a".repeat(64);
    let part1 = json!({
        "unit": "forge",
        "parts": 2,
        "set_id": set_id,
        "overrides": [{ "request": "ov-1", "way": "skip", "outcome": "done", "place": { "stream": "EVT", "seq": 10 }, "time": "20261220T110000Z" }],
        "aside": [],
        "folded": { "place": 10, "id": "ov-1" }
    });
    let part2 = json!({
        "unit": "forge",
        "part": 2,
        "set_id": set_id,
        "overrides": [],
        "aside": [{
            "message": { "env": { "id": "m-part2", "kind": "evt.lander.landed", "v": 1, "time": "20261220T105000Z", "sender": "lander" }, "body": {} },
            "place": { "stream": "EVT", "seq": 9 },
            "since": { "stream": "EVT", "seq": 10 },
            "skip": "ov-1"
        }],
        "folded": { "place": 10, "id": "ov-1" }
    });
    state
        .doc_create("doc.state.unit.forge", part1)
        .await
        .unwrap();
    state
        .doc_create("doc.state.unit.forge.2", part2)
        .await
        .unwrap();
    let merged = ledger::read_unit_doc(&watcher, "forge")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(merged["aside"].as_array().unwrap().len(), 1);
    assert_eq!(merged["aside"][0]["message"]["env"]["id"], "m-part2");
}

const WAITING_HEAD: &str = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";

/// A pull request that waits for its review since 11:00.
async fn write_waiting_pr(state: &dyn Hub) {
    state
        .doc_create(
            "doc.state.pr.demo.5",
            json!({
                "repo": "demo", "number": 5, "head": WAITING_HEAD, "draft": false,
                "waits": { "on": "review", "since": "20261220T110000Z" },
                "folded": { "place": 2, "id": "p5" }
            }),
        )
        .await
        .unwrap();
}

async fn write_heartbeat(scheduler: &dyn Hub, at: &str) -> hgl_ai_kit::Revision {
    scheduler
        .doc_create(
            "doc.scheduler.heartbeat",
            json!({
                "instance": "host-1:42",
                "lease": 1,
                "at": at,
                "schedules": 1,
                "armed": 1,
                "overdue": 0
            }),
        )
        .await
        .unwrap()
}

/// Service proof on MemoryHub: tick publishes one stall per condition, second tick stays
/// silent, raised limits clear, `scheduler_stale` comes and goes with no tick and no write
/// of another unit, and `watcher check` is read-only.
#[tokio::test]
async fn service_tick_heartbeat_deadline_raised_limits_and_check_command() {
    let clock = ScriptedClock::new(t("20261220T120000Z"));
    let mem = MemoryHub::new(Arc::new(clock.clone()));
    let rules_hub = mem.connect("rules");
    let state_hub = mem.connect("state");
    let sched_hub = mem.connect("scheduler");
    let watcher_hub: Arc<dyn Hub> = Arc::new(mem.connect("watcher"));

    let rules = json!({
        "stall_limits": {
            "scheduler_stale": "2m",
            "ready_stalled": "15m"
        }
    });
    let r_rev = rules_hub
        .doc_create("doc.rules.rules", rules)
        .await
        .unwrap();
    let hb_rev = write_heartbeat(&sched_hub, "20261220T115900Z").await;
    write_waiting_pr(&state_hub).await;

    // `watcher check` finds ready_stalled, publishes nothing, writes no ledger.
    let err = cmd::run_check(watcher_hub.as_ref()).await.unwrap_err();
    let with_val = err
        .downcast_ref::<hgl_ai_kit::command::WithValue>()
        .unwrap();
    assert_eq!(with_val.value.as_array().unwrap().len(), 1);
    assert_eq!(with_val.value[0]["kind"], "ready_stalled");
    assert!(watcher_hub.doc_get(LEDGER_KEY).await.unwrap().is_none());

    // Start the watcher service.
    let mut stalls = state_hub
        .consume("test-stalls", &["evt.watcher.stall".to_owned()])
        .await
        .unwrap();
    let mut running = service::start(watcher_hub.clone()).await.unwrap();

    // Tick 1: publishes ready_stalled once (heartbeat is fresh at 115900Z).
    let tick = |seq: u64, at: DateTime<Utc>| {
        json!({
            "schedule": "watch",
            "seq": seq,
            "due": utc_stamp(at),
            "not_after": utc_stamp(at + TimeDelta::minutes(5)),
        })
    };
    sched_hub
        .publish(Draft::new("evt.scheduler.tick", tick(1, clock.now())).id("tick-1"))
        .await
        .unwrap();
    let d = stalls.next().await.unwrap().unwrap();
    d.ack().await.unwrap();
    assert_eq!(d.message.unwrap().body["kind"], "ready_stalled");

    // Nothing is written and no tick comes: the deadline alone reports, just past 2m.
    clock.advance(TimeDelta::seconds(61));
    let d_hb = stalls.next().await.unwrap().unwrap();
    d_hb.ack().await.unwrap();
    let stale = d_hb.message.unwrap().body;
    assert_eq!(stale["kind"], "scheduler_stale");
    assert_eq!(stale["last_heartbeat"], "20261220T115900Z");

    // A fresh heartbeat clears the incident, again without a tick.
    clock.advance(TimeDelta::minutes(4));
    let beat = |at: DateTime<Utc>| {
        json!({
            "instance": "host-1:42",
            "lease": 1,
            "at": utc_stamp(at),
            "schedules": 1,
            "armed": 1,
            "overdue": 0
        })
    };
    let hb_rev = sched_hub
        .doc_update("doc.scheduler.heartbeat", beat(clock.now()), hb_rev)
        .await
        .unwrap();
    mem.until(|mem| {
        !active(mem)
            .iter()
            .any(|key| key.starts_with("scheduler-stale:"))
    })
    .await;
    assert_eq!(published(&mem).len(), 2);

    // Written again inside the limit, the deadline moves: nothing at the first one's end.
    // A second silence is a new event, and it is the next one.
    clock.advance(TimeDelta::seconds(90));
    let last = clock.now();
    let hb_rev = sched_hub
        .doc_update("doc.scheduler.heartbeat", beat(last), hb_rev)
        .await
        .unwrap();
    clock.advance(TimeDelta::seconds(121));
    let again = stalls.next().await.unwrap().unwrap();
    again.ack().await.unwrap();
    assert_eq!(
        again.message.unwrap().body["last_heartbeat"],
        utc_stamp(last)
    );
    assert_eq!(published(&mem).len(), 3);

    // Raise limits and refresh heartbeat: check is healthy (exit 0) and tick clears ledger.
    sched_hub
        .doc_update("doc.scheduler.heartbeat", beat(clock.now()), hb_rev)
        .await
        .unwrap();
    rules_hub
        .doc_update(
            "doc.rules.rules",
            json!({
                "stall_limits": {
                    "scheduler_stale": "10d",
                    "ready_stalled": "10d"
                }
            }),
            r_rev,
        )
        .await
        .unwrap();
    let done = cmd::run_check(watcher_hub.as_ref()).await.unwrap();
    assert_eq!(done.value, json!([]));
    assert_eq!(
        done.text,
        "fleet healthy\n\
         the hub's store is not checked: the host file has no [hub_store] monitor\n"
    );

    sched_hub
        .publish(Draft::new("evt.scheduler.tick", tick(2, clock.now())).id("tick-2"))
        .await
        .unwrap();
    running
        .wait(|s| s.handled.iter().any(|(_, id, _)| id == "tick-2"))
        .await;
    let (saved, _) = ledger::load(watcher_hub.as_ref()).await.unwrap();
    assert!(saved.active.is_empty());

    running.stop().await.unwrap();
}

/// The id and body of each stall event that the hub stored, in order. Each is a v9.
pub(crate) fn published(mem: &MemoryHub) -> Vec<(String, Value)> {
    mem.stored()
        .iter()
        .filter(|m| m.subject == "evt.watcher.stall")
        .map(|m| m.decode().unwrap())
        .inspect(|m| assert_eq!(m.env.v, 10, "{}", m.body))
        .map(|m| (m.env.id, m.body))
        .collect()
}

pub(crate) fn published_cleared(mem: &MemoryHub) -> Vec<hgl_ai_kit::Message> {
    mem.stored()
        .iter()
        .filter(|m| m.subject == "evt.watcher.cleared")
        .map(|m| m.decode().unwrap())
        .inspect(|m| {
            assert_eq!(m.env.v, 1, "{}", m.body);
            assert!(
                schema::accepts("evt.watcher.cleared.v1", &m.body),
                "{}",
                m.body
            );
        })
        .collect()
}

/// The incidents of the ledger as it was last written.
pub(crate) fn active(mem: &MemoryHub) -> Vec<String> {
    let writes = mem.writes();
    let last = writes.iter().rev().find(|w| w.name == LEDGER_KEY);
    last.and_then(|w| w.value["active"].as_object())
        .map(|active| active.keys().cloned().collect())
        .unwrap_or_default()
}

/// A scheduler that never wrote a heartbeat has the limit to start in, from when the
/// watcher first missed it. A tick in that time does not report it, and neither does
/// `watcher check`. The time outlives a restart.
#[tokio::test]
async fn a_scheduler_that_never_starts_is_reported_after_the_limit() {
    let (mem, clock) = MemoryHub::scripted();
    let watcher_hub: Arc<dyn Hub> = Arc::new(mem.connect("watcher"));
    mem.connect("rules")
        .doc_create(
            "doc.rules.rules",
            json!({ "stall_limits": { "scheduler_stale": "2m" } }),
        )
        .await
        .unwrap();
    let first = utc_stamp(clock.now());
    let mut running = service::start(watcher_hub.clone()).await.unwrap();
    mem.until(|mem| mem.writes().iter().any(|w| w.name == LEDGER_KEY))
        .await;
    clock.advance(TimeDelta::seconds(60));
    let tick = json!({
        "schedule": "watch", "seq": 1, "due": utc_stamp(clock.now()),
        "not_after": utc_stamp(clock.now() + TimeDelta::minutes(5)),
    });
    mem.connect("scheduler")
        .publish(Draft::new("evt.scheduler.tick", tick).id("tick-1"))
        .await
        .unwrap();
    running
        .wait(|s| s.handled.iter().any(|(_, id, _)| id == "tick-1"))
        .await;
    let done = cmd::run_check(watcher_hub.as_ref()).await.unwrap();
    assert_eq!(done.value, json!([]));
    running.stop().await.unwrap();
    assert!(published(&mem).is_empty());

    clock.advance(TimeDelta::seconds(61));
    cmd::run_check(watcher_hub.as_ref()).await.unwrap_err();
    let running = service::start(watcher_hub).await.unwrap();
    mem.until(|mem| !published(mem).is_empty()).await;
    running.stop().await.unwrap();
    let events = published(&mem);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].1["last_heartbeat"], Value::Null);
    assert_eq!(events[0].1["since"], first);
}

/// A restart and a malformed sibling leave the original incident alone.
#[tokio::test]
async fn an_unchanged_tick_after_a_restart_is_silent_and_a_bad_picture_clears_nothing() {
    let clock = ScriptedClock::new(t("20261220T120000Z"));
    let mem = MemoryHub::new(Arc::new(clock.clone()));
    let state = mem.connect("state");
    let scheduler = mem.connect("scheduler");
    let watcher_hub: Arc<dyn Hub> = Arc::new(mem.connect("watcher"));
    mem.connect("rules")
        .doc_create(
            "doc.rules.rules",
            json!({ "stall_limits": { "ready_stalled": "15m" } }),
        )
        .await
        .unwrap();
    write_waiting_pr(&state).await;
    let tick = |seq: u64| {
        let body = json!({
            "schedule": "watch",
            "seq": seq,
            "due": utc_stamp(clock.now()),
            "not_after": utc_stamp(clock.now() + TimeDelta::minutes(5)),
        });
        Draft::new("evt.scheduler.tick", body).id(format!("tick-{seq}"))
    };
    let key = format!("ready-stalled:demo#5:{WAITING_HEAD}:review");

    let mut first = None;
    for seq in [1, 2] {
        let mut running = service::start(watcher_hub.clone()).await.unwrap();
        let id = format!("tick-{seq}");
        scheduler.publish(tick(seq)).await.unwrap();
        running
            .wait(|s| s.handled.iter().any(|(_, done, _)| *done == id))
            .await;
        running.stop().await.unwrap();
        let events = published(&mem);
        assert_eq!(events.len(), 1, "tick {seq}");
        let (saved, _) = ledger::load(watcher_hub.as_ref()).await.unwrap();
        assert_eq!(saved.active[&key].event_id, events[0].0);
        assert!(saved.outbox.is_empty());
        assert_eq!(*first.get_or_insert(events.clone()), events);
        clock.advance(TimeDelta::minutes(5));
    }

    state
        .doc_create("doc.state.pr.demo.6", json!({ "repo": "demo" }))
        .await
        .unwrap();
    let mut running = service::start(watcher_hub.clone()).await.unwrap();
    scheduler.publish(tick(3)).await.unwrap();
    handled(&mut running, "tick-3").await;
    assert!(
        health_checks(watcher_hub.as_ref())
            .await
            .iter()
            .any(|c| c.line().contains("doc.state.pr.demo.6"))
    );
    running.stop().await.unwrap();
    assert_eq!(active(&mem), [key]);
    assert_eq!(published(&mem).len(), 1);
}

/// A scripted clock that tells which times were waited for. A wait ends `late` after its
/// time, by what `late` is as it begins: so of two deadlines of one time, one is the first.
struct Waits {
    clock: ScriptedClock,
    late: std::sync::Mutex<TimeDelta>,
    until: tokio::sync::watch::Sender<Vec<DateTime<Utc>>>,
}

#[async_trait::async_trait]
impl Clock for Waits {
    fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    async fn until(&self, time: DateTime<Utc>) {
        let late = *self.late.lock().unwrap();
        self.until.send_modify(|times| times.push(time));
        self.clock.until(time + late).await;
    }
}

/// One hub for two instances of the service, with a pull request that waits too long and a
/// scheduler that has just written its heartbeat.
struct Pair {
    mem: MemoryHub,
    clock: ScriptedClock,
    waits: Arc<Waits>,
    rules: hgl_ai_kit::Revision,
    beat: hgl_ai_kit::Revision,
}

impl Pair {
    async fn new() -> Self {
        let clock = ScriptedClock::new(t("20261220T120000Z"));
        let waits = Arc::new(Waits {
            clock: clock.clone(),
            late: std::sync::Mutex::default(),
            until: tokio::sync::watch::Sender::default(),
        });
        let mem = MemoryHub::new(waits.clone());
        mem.unit("bridge", "bridge", true);
        let rules = mem
            .connect("rules")
            .doc_create(
                "doc.rules.rules",
                json!({ "stall_limits": { "scheduler_stale": "2m", "ready_stalled": "15m" } }),
            )
            .await
            .unwrap();
        write_waiting_pr(&mem.connect("state")).await;
        let beat = write_heartbeat(&mem.connect("scheduler"), &utc_stamp(clock.now())).await;
        Self {
            mem,
            clock,
            waits,
            rules,
            beat,
        }
    }

    async fn start(&self) -> hgl_ai_kit::Running {
        let hub = Arc::new(self.mem.connect("watcher"));
        service::start(hub).await.unwrap()
    }

    /// Start an instance, and wait until its deadline is armed for [`PASSED`] after the
    /// heartbeat. It fires `late` after that.
    async fn start_armed(&self, late: TimeDelta) -> hgl_ai_kit::Running {
        *self.waits.late.lock().unwrap() = late;
        self.waits.until.send_replace(Vec::new());
        let mut waited = self.waits.until.subscribe();
        let running = self.start().await;
        let due = t("20261220T120000Z") + PASSED;
        waited.wait_for(|u| u.contains(&due)).await.unwrap();
        running
    }

    /// The scheduler writes its heartbeat again, and that clears its incident.
    async fn beats_again(&self) {
        let beat = json!({
            "instance": "host-1:42", "lease": 1, "at": utc_stamp(self.clock.now()),
            "schedules": 1, "armed": 1, "overdue": 0
        });
        self.mem
            .connect("scheduler")
            .doc_update("doc.scheduler.heartbeat", beat, self.beat)
            .await
            .unwrap();
        let stale = |key: &String| key.starts_with("scheduler-stale:");
        self.mem
            .until(|mem| !active(mem).iter().any(stale) && owed_by_write(mem).last() == Some(&0))
            .await;
    }

    async fn tick(&self, id: &str, schedule: &str) -> Place {
        let now = self.clock.now();
        let body = json!({
            "schedule": schedule, "seq": 1, "due": utc_stamp(now),
            "not_after": utc_stamp(now + TimeDelta::minutes(5)),
        });
        let tick = Draft::new("evt.scheduler.tick", body).id(id);
        let sent = self.mem.connect("scheduler").publish(tick).await;
        sent.unwrap().place
    }

    /// The ledger, in which nothing is owed.
    async fn ledger(&self) -> Ledger {
        let (ledger, _) = ledger::load(&self.mem.connect("watcher")).await.unwrap();
        assert!(ledger.outbox.is_empty());
        ledger
    }

    /// The kind of each stall event that the hub stored.
    fn kinds(&self) -> Vec<String> {
        let events = published(&self.mem);
        let kinds = events.iter().map(|(_, body)| body["kind"].as_str());
        kinds.map(|kind| kind.unwrap().to_owned()).collect()
    }
}

async fn handled(running: &mut hgl_ai_kit::Running, id: &str) {
    let status = running
        .wait(|s| s.stuck.is_some() || s.handled.iter().any(|(_, done, _)| done == id))
        .await;
    assert_eq!(status.stuck, None);
    let done = status.handled.iter().find(|(_, done, _)| done == id);
    assert_eq!(done.unwrap().2, hgl_ai_kit::Handled::Done);
}

/// How long after the heartbeat of a [`Pair`] it is stale.
const PASSED: TimeDelta = TimeDelta::seconds(121);

/// Where the first tick of a [`Pair`] is stored: the start of the first instance is before it.
const TICK_PLACE: &str = "EVT/2";

/// An instance ends in the middle of a tick, before or after each of its writes, and the
/// tick is given to the other: one event, and nothing owed.
#[tokio::test]
async fn a_tick_that_one_instance_leaves_half_done_gives_one_event() {
    for point in [
        format!("create:{LEDGER_KEY}"),
        "publish:evt.watcher.stall".into(),
        format!("put:{LEDGER_KEY}"),
        format!("wrote:{LEDGER_KEY}"),
        format!("ack:{TICK_PLACE}"),
    ] {
        let pair = Pair::new().await;
        let held = pair.mem.gate(&point);
        let first = pair.start().await;
        let place = pair.tick("tick-1", "watch").await;
        assert_eq!(place.to_string(), TICK_PLACE);
        held.reached().await;
        // Of another second, so that an event made anew has another id.
        pair.clock.advance(TimeDelta::seconds(5));
        let mut second = pair.start().await;
        let ended = first.stop_unless(std::future::ready(())).await;
        assert!(ended.is_none(), "{point}");
        pair.mem.redeliver(&place);
        handled(&mut second, "tick-1").await;
        second.stop().await.unwrap();

        assert_eq!(pair.kinds(), ["ready_stalled"], "{point}");
        let ledger = pair.ledger().await;
        assert_eq!(ledger.active.len(), 1, "{point}");
        assert!(ledger.active.values().all(|f| f.notified), "{point}");
    }
}

/// An instance is overtaken before it writes the ledger: by the other one with the same
/// tick, and with the tick of another schedule. It goes on at once from what is there now,
/// is not stuck, and what the other wrote stays.
#[tokio::test]
async fn an_instance_that_is_overtaken_in_a_tick_goes_on_at_once() {
    for other in [None, Some("nightly")] {
        let pair = Pair::new().await;
        let held = pair.mem.gate(&format!("create:{LEDGER_KEY}"));
        let mut first = pair.start().await;
        let place = pair.tick("tick-1", "watch").await;
        held.reached().await;
        pair.clock.advance(TimeDelta::seconds(5));
        let mut second = pair.start().await;
        match other {
            None => {
                pair.mem.redeliver(&place);
                handled(&mut second, "tick-1").await;
            }
            Some(schedule) => {
                pair.tick("tick-2", schedule).await;
                handled(&mut second, "tick-2").await;
            }
        }
        held.open();
        handled(&mut first, "tick-1").await;
        first.stop().await.unwrap();
        second.stop().await.unwrap();

        assert_eq!(pair.kinds(), ["ready_stalled"]);
        let ledger = pair.ledger().await;
        assert_eq!(ledger.active.len(), 1);
        let schedules: Vec<_> = ledger.schedules.keys().map(String::as_str).collect();
        let expected: Vec<_> = other.into_iter().chain(["watch"]).collect();
        assert_eq!(schedules, expected);
    }
}

/// Both instances keep the deadline of the heartbeat, which passes with time or by a lower
/// limit in the rules. One that is overtaken as it reports still keeps it: with the other
/// gone, a fresh heartbeat clears the incident at once.
#[tokio::test]
async fn two_deadlines_report_a_stopped_scheduler_once() {
    for lowered in [false, true] {
        let pair = Pair::new().await;
        let held = pair.mem.gate(&format!("create:{LEDGER_KEY}"));
        let first = pair.start_armed(TimeDelta::zero()).await;
        if lowered {
            pair.clock.advance(TimeDelta::seconds(60));
            let rules = json!({ "stall_limits": { "scheduler_stale": "30s" } });
            pair.mem
                .connect("rules")
                .doc_update("doc.rules.rules", rules, pair.rules)
                .await
                .unwrap();
        } else {
            pair.clock.advance(PASSED);
        }
        held.reached().await;
        pair.clock.advance(TimeDelta::seconds(5));
        let second = pair.start().await;
        pair.mem.until(|mem| owed_by_write(mem) == [1, 0]).await;
        held.open();
        second.stop().await.unwrap();

        pair.beats_again().await;
        first.stop().await.unwrap();
        assert_eq!(pair.kinds(), ["scheduler_stale"]);
        pair.ledger().await;
    }
}

/// An instance is overtaken in a tick by the deadline of the other: its round starts again
/// at once, each incident gives one event, and it is not stuck.
#[tokio::test]
async fn a_tick_that_the_other_deadline_overtakes_goes_on_at_once() {
    let pair = Pair::new().await;
    let held = pair.mem.gate(&format!("create:{LEDGER_KEY}"));
    let mut first = pair.start().await;
    pair.tick("tick-1", "watch").await;
    held.reached().await;
    let second = pair.start_armed(TimeDelta::zero()).await;
    // The deadline of the first waits for the round of its tick.
    pair.clock.advance(PASSED);
    pair.mem.until(|mem| owed_by_write(mem) == [1, 0]).await;
    assert_eq!(pair.kinds(), ["scheduler_stale"]);
    held.open();
    handled(&mut first, "tick-1").await;
    first.stop().await.unwrap();
    second.stop().await.unwrap();
    assert_eq!(pair.kinds(), ["scheduler_stale", "ready_stalled"]);
    assert_eq!(pair.ledger().await.active.len(), 2);
}

/// Both instances run with their deadlines armed, and one ends as it reports, before or
/// after each of its writes: the other finishes, with one event, and keeps the deadline.
#[tokio::test]
async fn a_deadline_that_one_instance_leaves_half_done_gives_one_event() {
    for point in [
        format!("create:{LEDGER_KEY}"),
        "publish:evt.watcher.stall".into(),
        format!("put:{LEDGER_KEY}"),
        format!("wrote:{LEDGER_KEY}"),
    ] {
        let pair = Pair::new().await;
        let held = pair.mem.gate(&point);
        let late = TimeDelta::seconds(5);
        let first = pair.start_armed(TimeDelta::zero()).await;
        let mut second = pair.start_armed(late).await;
        pair.clock.advance(PASSED);
        held.reached().await;
        // The deadline is no work of the service's messages: it ends with the service.
        first.stop().await.unwrap();
        pair.clock.advance(late);
        pair.mem.until(|mem| owed_by_write(mem) == [1, 0]).await;
        assert_eq!(pair.kinds(), ["scheduler_stale"], "{point}");
        // A tick finds the same incident: of it, nothing new.
        pair.tick("tick-1", "watch").await;
        handled(&mut second, "tick-1").await;
        pair.beats_again().await;
        second.stop().await.unwrap();
        assert_eq!(
            pair.kinds(),
            ["scheduler_stale", "ready_stalled"],
            "{point}"
        );
        pair.ledger().await;
    }
}

/// The disk stall of a host with `free` GB of the 200 it has to keep.
fn disk_stall(free: u64, now: DateTime<Utc>) -> Stall {
    let host = json!({
        "host": "host-a", "work_root_free_gb": free, "min_free_gb": 200,
        "free_measured": true, "updated_at": utc_stamp(now)
    });
    let mut stalls = disk::check_hosts(&[host], &Limits::default(), now);
    assert_eq!(stalls.len(), 1);
    stalls.remove(0)
}

/// The round on `stall` that fails where the test has cut the hub, and the ledger after it.
async fn failed_round(hub: &dyn Hub, stall: &Stall) -> (Ledger, hgl_ai_kit::Revision) {
    let (mut l, rev) = ledger::load(hub).await.unwrap();
    let one = std::slice::from_ref(stall);
    publish_stalls(hub, &mut l, rev, one, hub.clock().now(), false)
        .await
        .unwrap_err();
    let (l, rev) = ledger::load(hub).await.unwrap();
    assert!(!l.active[&stall.key].notified);
    assert_eq!(l.outbox.len(), 1);
    assert_eq!(l.outbox[0].event_id, l.active[&stall.key].event_id);
    assert_eq!(l.outbox[0].body, stall.body);
    (l, rev)
}

/// How many events the outbox held in each write of the ledger.
fn owed_by_write(mem: &MemoryHub) -> Vec<usize> {
    let writes = mem.writes();
    let ledgers = writes.iter().filter(|w| w.name == LEDGER_KEY);
    ledgers
        .map(|w| w.value["outbox"].as_array().map_or(0, Vec::len))
        .collect()
}

/// A crash after the hub took an event and before the ledger says so: the next round
/// sends that event as it was, also where its condition has another level or other work
/// by then, and the change is an event of its own. No write holds both.
#[tokio::test]
async fn an_unconfirmed_event_keeps_its_id_and_body_when_the_condition_changes() {
    let now = t("20261220T120000Z");
    let gate = |id: &str| gate_stalls(&[id], now).remove(0);
    for (old, new) in [
        (disk_stall(300, now), disk_stall(50, now)),
        (
            gate("20261220-110000-aaaaaa"),
            gate("20261220-111000-bbbbbb"),
        ),
    ] {
        assert_eq!(old.key, new.key);
        assert_ne!(old.body, new.body);
        let clock = ScriptedClock::new(now);
        let mem = MemoryHub::new(Arc::new(clock.clone()));
        let hub = mem.connect("watcher");
        // The write before the publication passes, and the one after it does not.
        mem.cut(LEDGER_KEY, 1);
        let (mut l, rev) = failed_round(&hub, &old).await;
        let sent = published(&mem);
        assert_eq!(sent, [(l.outbox[0].event_id.clone(), old.body.clone())]);

        clock.advance(TimeDelta::minutes(5));
        let one = std::slice::from_ref(&new);
        publish_stalls(&hub, &mut l, rev, one, clock.now(), false)
            .await
            .unwrap();
        // The hub had the first already, so its second sending stored nothing.
        let calls = mem.sent_calls();
        let resent = calls.iter().filter(|(_, id)| *id == sent[0].0);
        assert_eq!(resent.count(), 2);
        let events = published(&mem);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], sent[0]);
        assert_eq!(events[1].1, new.body);
        let (saved, _) = ledger::load(&hub).await.unwrap();
        assert!(saved.outbox.is_empty());
        assert!(saved.active[&new.key].notified);
        assert_eq!(saved.active[&new.key].event_id, events[1].0);
        assert!(owed_by_write(&mem).iter().all(|owed| *owed <= 1));
    }
}

/// An event that the hub did not take is still owed when its condition has cleared.
#[tokio::test]
async fn an_event_that_was_not_sent_outlives_its_condition() {
    let (mem, clock) = MemoryHub::scripted();
    let hub = mem.connect("watcher");
    let low = disk_stall(300, clock.now());
    mem.cut("evt.watcher.stall", 0);
    let (mut l, mut rev) = failed_round(&hub, &low).await;
    assert!(published(&mem).is_empty());
    let owed = l.outbox[0].event_id.clone();

    for expected in [2, 0] {
        let sent = publish_stalls(&hub, &mut l, rev, &[], clock.now(), false).await;
        assert_eq!(sent.unwrap(), expected);
        (l, rev) = ledger::load(&hub).await.unwrap();
        assert!(l.active.is_empty() && l.outbox.is_empty());
    }
    assert_eq!(published(&mem), [(owed.clone(), low.body)]);
    let cleared = published_cleared(&mem);
    assert_eq!(cleared.len(), 1);
    assert_eq!(cleared[0].body["key"], low.key);
    assert_eq!(cleared[0].body["event"], owed);
}

/// An event that is owed goes out when the service starts, with no tick and no rules.
#[tokio::test]
async fn an_owed_event_waits_for_no_rules() {
    let (mem, clock) = MemoryHub::scripted();
    let hub: Arc<dyn Hub> = Arc::new(mem.connect("watcher"));
    let low = disk_stall(300, clock.now());
    mem.cut("evt.watcher.stall", 0);
    let (l, _) = failed_round(hub.as_ref(), &low).await;

    let running = service::start(hub).await.unwrap();
    mem.until(|mem| owed_by_write(mem).last() == Some(&0)).await;
    running.stop().await.unwrap();
    let owed = l.outbox[0].event_id.clone();
    assert_eq!(published(&mem), [(owed, low.body)]);
    assert_eq!(active(&mem), [low.key]);
}

/// An event that an earlier version owed, as v2, v4, v6 or v9 without `key`, goes out as
/// v10 under its id with `key` stamped and every other field unchanged.
#[tokio::test]
async fn an_event_owed_by_an_earlier_version_goes_out_as_v10() {
    let owed: Vec<(String, Value)> = [
        "v2.examples/ok/scheduler-stale",
        "v2.examples/ok/not-run-wait",
        "v2.examples/ok/not-run-wait-run",
        "v2.examples/ok/not-run-wait-worker-build",
        "v2.examples/ok/not-run-wait-worker-run",
        "v2.examples/ok/not-run-wait-gate",
        "v4.examples/ok/reader-stopped",
        "v6.examples/ok/test-queue-idle",
        "v6.examples/ok/turns-at-limit",
    ]
    .iter()
    .enumerate()
    .map(|(n, name)| {
        let example = state_example(&format!("watcher/evt.watcher.stall.{name}.json"));
        (
            format!("stall-20261220T120000Z-{n}"),
            example["body"].clone(),
        )
    })
    .collect();
    let (mem, _) = MemoryHub::scripted();
    let hub = mem.connect("watcher");
    let outbox: Vec<Value> = owed
        .iter()
        .map(|(id, body)| json!({"key": id, "event_id": id, "body": body}))
        .collect();
    hub.doc_create(LEDGER_KEY, json!({"next": owed.len(), "outbox": outbox}))
        .await
        .unwrap();

    let (ledger, _) = ledger::open(&hub).await.unwrap();
    assert!(ledger.outbox.is_empty());
    let sent = published(&mem);
    let expected: Vec<(String, Value)> = owed
        .into_iter()
        .map(|(id, mut body)| {
            body.as_object_mut()
                .unwrap()
                .insert("key".into(), json!(id));
            (id, body)
        })
        .collect();
    assert_eq!(sent, expected);
    for (_, body) in &sent {
        assert!(schema::accepts("evt.watcher.stall.v10", body), "{body}");
    }
}

/// A ledger from before the outbox kept the id of an unconfirmed event and not its body.
/// The id is used while the condition is the same, with the figures of now; a changed one is
/// a new event.
#[tokio::test]
async fn an_unconfirmed_event_from_before_the_outbox_keeps_its_id_while_unchanged() {
    for (free, same) in [(300, true), (290, true), (50, false)] {
        let (mem, clock) = MemoryHub::scripted();
        let hub = mem.connect("watcher");
        mem.cut("evt.watcher.stall", 0);
        let (mut l, rev) = failed_round(&hub, &disk_stall(300, clock.now())).await;
        let old = l.outbox.remove(0).event_id;

        let stall = disk_stall(free, clock.now());
        let one = std::slice::from_ref(&stall);
        let sent = publish_stalls(&hub, &mut l, rev, one, clock.now(), false).await;
        assert_eq!(sent.unwrap(), 1);
        let events = published(&mem);
        assert_eq!(events[0].0 == old, same);
        assert_eq!(events[0].1, stall.body);
    }
}

/// A ledger that is larger than a document, with the disk stalls of three hosts, which are
/// due again at once.
fn oversized(hub: &dyn Hub) -> (Ledger, Vec<Stall>) {
    let now = hub.clock().now();
    let mut l = Ledger::default();
    l.first_seen
        .insert("\"ä".repeat(MAX_DOC_BYTES / 2), utc_stamp(now));
    let stalls = ["host-a", "host-b", "host-c"].map(|host| {
        let mut stall = disk_stall(300, now);
        stall.key = format!("disk:{host}");
        stall.body["host"] = json!(host);
        stall.repeat_every = Some(TimeDelta::zero());
        stall
    });
    (l, stalls.into())
}

/// The whole round is kept before any of it goes out, also in a ledger that no document
/// holds. So events that failed go out when their conditions have cleared.
#[tokio::test]
async fn a_large_round_that_fails_outlives_its_conditions() {
    let (mem, clock) = MemoryHub::scripted();
    let hub = mem.connect("watcher");
    let (mut l, stalls) = oversized(&hub);
    for _ in &stalls {
        mem.cut("evt.watcher.stall", 0);
    }
    let none = hgl_ai_kit::Revision(0);
    publish_stalls(&hub, &mut l, none, &stalls, clock.now(), false)
        .await
        .unwrap_err();
    assert!(published(&mem).is_empty());
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    let owed: Vec<_> = l.outbox.iter().map(|p| p.event_id.clone()).collect();
    assert_eq!(owed.len(), 3);

    let sent = publish_stalls(&hub, &mut l, rev, &[], clock.now(), false).await;
    assert_eq!(sent.unwrap(), 6);
    let ids: Vec<_> = published(&mem).into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, owed);
    let cleared: Vec<_> = published_cleared(&mem)
        .into_iter()
        .map(|m| m.body["event"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(cleared, owed);
    let (mut saved, rev) = ledger::load(&hub).await.unwrap();
    assert_eq!(saved, l);
    for write in mem.writes() {
        assert!(write.value.to_string().len() < MAX_DOC_BYTES);
    }

    // Small again, it is one document, and no part is left.
    let under = format!("{LEDGER_KEY}.");
    assert!(!hub.doc_keys(&under).await.unwrap().is_empty());
    saved.first_seen.clear();
    ledger::save(&hub, &saved, rev).await.unwrap();
    assert!(hub.doc_keys(&under).await.unwrap().is_empty());
    assert_eq!(ledger::load(&hub).await.unwrap().0, saved);
}

/// With `disk_alert_every` at zero each round reports each incident once, and it ends.
#[tokio::test]
async fn a_zero_repeat_reports_each_incident_once_a_round() {
    let (mem, clock) = MemoryHub::scripted();
    let hub = mem.connect("watcher");
    let (mut l, stalls) = oversized(&hub);
    let mut rev = hgl_ai_kit::Revision(0);
    for round in 1..=2 {
        let sent = publish_stalls(&hub, &mut l, rev, &stalls, clock.now(), false).await;
        assert_eq!(sent.unwrap(), 3);
        assert_eq!(published(&mem).len(), 3 * round);
        (l, rev) = ledger::load(&hub).await.unwrap();
    }
}

/// The names of the parts that are there, and those that the ledger names.
async fn parts(hub: &dyn Hub) -> (Vec<String>, Vec<String>) {
    let there = hub.doc_keys(&format!("{LEDGER_KEY}.")).await.unwrap();
    let root = hub.doc_get(LEDGER_KEY).await.unwrap().unwrap().value;
    let named = root.get("parts").cloned().unwrap_or(json!([]));
    (there, serde_json::from_value(named).unwrap())
}

/// A write that stops before the ledger names its parts leaves the last ledger whole, and
/// the next write takes away what it left. So does the next one of a small ledger with
/// parts that were to go and did not.
#[tokio::test]
async fn a_large_write_that_stops_half_way_leaves_the_last_ledger() {
    let (mem, _) = MemoryHub::scripted();
    let hub = mem.connect("watcher");
    let (mut l, _) = oversized(&hub);
    let none = hgl_ai_kit::Revision(0);
    let rev = ledger::save(&hub, &l, none).await.unwrap();
    let whole = parts(&hub).await;
    assert_eq!(whole.0, whole.1);

    l.next = 1;
    mem.cut(LEDGER_KEY, 0);
    ledger::save(&hub, &l, rev).await.unwrap_err();
    let (there, named) = parts(&hub).await;
    assert_eq!(named, whole.1);
    assert_eq!(there.len(), 2 * named.len());
    assert_eq!(ledger::load(&hub).await.unwrap().0.next, 0);

    let rev = ledger::save(&hub, &l, rev).await.unwrap();
    let (there, named) = parts(&hub).await;
    assert_eq!(there, named);
    assert_eq!(ledger::load(&hub).await.unwrap().0, l);

    l.first_seen.clear();
    mem.cut(&there[0], 0);
    let rev = ledger::save(&hub, &l, rev).await.unwrap();
    assert_eq!(parts(&hub).await.0, there[..1]);
    ledger::save(&hub, &l, rev).await.unwrap();
    assert!(parts(&hub).await.0.is_empty());
}

/// Two services write at once, as when one takes over from another. What the first cleans
/// up late is no part of what the second has written, and a write on an old revision fails.
#[tokio::test]
async fn overlapping_large_writes_leave_the_last_ledger_whole() {
    let (mem, _) = MemoryHub::scripted();
    let (one, two) = (mem.connect("watcher"), mem.connect("watcher"));
    let (mut first, _) = oversized(&one);
    let none = hgl_ai_kit::Revision(0);
    let rev = ledger::save(&one, &first, none).await.unwrap();

    first.next = 1;
    let written = mem.gate(&format!("wrote:{LEDGER_KEY}"));
    let (saved, second) = tokio::join!(ledger::save(&one, &first, rev), async {
        written.reached().await;
        let (mut second, now) = ledger::load(&two).await.unwrap();
        assert_eq!(second, first);
        second.next = 2;
        ledger::save(&two, &second, now).await.unwrap();
        written.open();
        second
    });
    let late = ledger::save(&one, &first, saved.unwrap()).await;
    assert!(matches!(late, Err(hgl_ai_kit::HubError::Conflict { .. })));
    assert_eq!(ledger::load(&one).await.unwrap().0, second);
}

/// The ledger of a program from before the outbox and the parts.
#[derive(serde::Deserialize)]
struct OldLedger {
    #[serde(default)]
    active: BTreeMap<String, Value>,
}

/// An older program reads a ledger in one document and refuses one in parts. It would take
/// that for empty and write over what is owed.
#[tokio::test]
async fn an_older_program_refuses_a_ledger_in_parts() {
    let (mem, clock) = MemoryHub::scripted();
    let hub = mem.connect("watcher");
    let (mut l, stalls) = oversized(&hub);
    reconcile(&mut l, &stalls, clock.now());
    let none = hgl_ai_kit::Revision(0);
    let rev = ledger::save(&hub, &l, none).await.unwrap();
    let root = hub.doc_get(LEDGER_KEY).await.unwrap().unwrap().value;
    assert!(serde_json::from_value::<OldLedger>(root).is_err());

    l.first_seen.clear();
    ledger::save(&hub, &l, rev).await.unwrap();
    let root = hub.doc_get(LEDGER_KEY).await.unwrap().unwrap().value;
    let old: OldLedger = serde_json::from_value(root).unwrap();
    assert_eq!(old.active.len(), 3);
}

/// A stall that does not pass the contract is refused before it is recorded. It holds back
/// no other, and the incident that it is about stays as it was.
#[tokio::test]
async fn an_invalid_stall_is_never_owed() {
    let clock = ScriptedClock::new(t("20261220T120000Z"));
    let mem = MemoryHub::new(Arc::new(clock.clone()));
    let hub = mem.connect("watcher");
    let low = disk_stall(300, clock.now());
    let mut other = low.clone();
    other.key = "disk:host-b".into();
    other.body["host"] = json!("host-b");
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    publish_stalls(
        &hub,
        &mut l,
        rev,
        std::slice::from_ref(&low),
        clock.now(),
        false,
    )
    .await
    .unwrap();

    let mut bad = low.clone();
    bad.level_tag = Some("critical".into());
    bad.body["level"] = json!("none such");
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    let before = l.active[&low.key].clone();
    publish_stalls(&hub, &mut l, rev, &[bad, other], clock.now(), false)
        .await
        .unwrap_err();
    let (saved, _) = ledger::load(&hub).await.unwrap();
    assert_eq!(saved.active[&low.key], before);
    assert!(saved.active["disk:host-b"].notified);
    assert!(saved.outbox.is_empty());
    assert_eq!(published(&mem).len(), 2);
}

/// The service's own checks. The way back to an older program (README) rests on the count
/// of owed events, and on none where the ledger cannot be read.
#[tokio::test]
async fn incomplete_reader_check_preserves_other_stalls() {
    let (mem, clock) = MemoryHub::scripted();
    clock.set(t("20261220T120000Z"));
    let hub = mem.connect("watcher");
    mem.connect("rules")
        .doc_create(
            "doc.rules.rules",
            json!({"stall_limits": {"reader_stopped": "3m", "scheduler_stale": "2m"}}),
        )
        .await
        .unwrap();

    let checks = health_checks(&hub).await;
    assert!(
        checks
            .iter()
            .any(|c| c.name == "reader-placements" && c.level == hgl_ai_kit::Level::Fail)
    );
    let err = cmd::run_check(&hub).await.unwrap_err();
    let result = err.downcast_ref::<command::WithValue>().unwrap();
    assert_eq!(result.value["stalls"], json!([]));
    assert!(result.error.to_string().contains("watcher.placements"));
    assert!(!result.text.contains("fleet healthy"));

    write_heartbeat(&mem.connect("scheduler"), "20261220T115500Z").await;
    let rules = mem.connect("rules");
    let mut doc = rules.doc_get("doc.rules.rules").await.unwrap().unwrap();
    doc.value["watcher"] = json!({"placements": {"host-a": {"state": "state"}}});
    rules
        .doc_update("doc.rules.rules", doc.value, doc.revision)
        .await
        .unwrap();
    let err = cmd::run_check(&hub).await.unwrap_err();
    let result = err.downcast_ref::<command::WithValue>().unwrap();
    assert!(result.error.to_string().contains("state~state"));
    assert_eq!(result.value["stalls"][0]["kind"], "scheduler_stale");
    assert!(result.text.contains("scheduler heartbeat stale"));
    assert!(hub.doc_get(LEDGER_KEY).await.unwrap().is_none());
}

#[tokio::test]
async fn placement_entries_override_and_fall_back_individually() {
    let (mem, _) = MemoryHub::scripted();
    let watcher = mem.connect("watcher");
    let rules = mem.connect("rules");
    let fallback = BTreeMap::from([
        (
            "host-a".into(),
            BTreeMap::from([
                ("builder".into(), "builder.old".into()),
                ("state".into(), "state".into()),
            ]),
        ),
        (
            "host-b".into(),
            BTreeMap::from([("builder".into(), "builder.host-b".into())]),
        ),
    ]);
    let rev = rules
        .doc_create("doc.rules.rules", json!({}))
        .await
        .unwrap();
    let current = || async {
        service::check_once_with(&watcher, &fallback, Err(Absent::Unnamed))
            .await
            .unwrap()
            .1
            .rules
            .watcher
            .placements
    };
    assert_eq!(current().await, fallback);
    let rev = rules
        .doc_update(
            "doc.rules.rules",
            json!({"watcher": {
                "placements": {"host-a": {"builder": "builder.new"}}
            }}),
            rev,
        )
        .await
        .unwrap();
    let mut expected = fallback.clone();
    expected
        .get_mut("host-a")
        .unwrap()
        .insert("builder".into(), "builder.new".into());
    assert_eq!(current().await, expected);
    rules
        .doc_update(
            "doc.rules.rules",
            json!({"watcher": {"placements": {}}}),
            rev,
        )
        .await
        .unwrap();
    assert_eq!(current().await, fallback);
}

#[tokio::test]
async fn disk_output_uses_the_current_rules_count() {
    let (mem, clock) = MemoryHub::scripted();
    let watcher = mem.connect("watcher");
    let rules = mem.connect("rules");
    let mut body = json!({
        "stall_limits": {"target_budget_gb": 1},
        "watcher": {"largest": 1}
    });
    let rev = rules
        .doc_create("doc.rules.rules", body.clone())
        .await
        .unwrap();
    mem.connect("state")
        .doc_create(
            "doc.state.host.host-a",
            json!({
                "host": "host-a", "updated_at": utc_stamp(clock.now()),
                "folded": {"place": 1, "id": "h1"},
                "trees": [
                    {"kind": "main", "key": "host-a=large", "repo": "large", "size_bytes": 4_000_000_000_u64, "build_bytes": 3_000_000_000_u64},
                    {"kind": "main", "key": "host-a=small", "repo": "small", "size_bytes": 3_000_000_000_u64, "build_bytes": 2_000_000_000_u64}
                ]
            }),
        )
        .await
        .unwrap();

    let with_override = cmd::run_check(&watcher).await.unwrap().text;
    assert!(with_override.contains("host-a=large"));
    assert!(!with_override.contains("host-a=small"));

    body.as_object_mut().unwrap().remove("watcher");
    rules
        .doc_update("doc.rules.rules", body, rev)
        .await
        .unwrap();
    let with_default = cmd::run_check(&watcher).await.unwrap().text;
    assert!(with_default.contains("host-a=large"));
    assert!(with_default.contains("host-a=small"));
}

/// `watcher check` of one host with `trees` and `free` GB, with State's `inventory` beside it.
async fn disk_check(trees: Value, free: u64, inventory: Option<Value>) -> command::WithValue {
    let (mem, clock) = MemoryHub::scripted();
    mem.connect("rules")
        .doc_create(
            "doc.rules.rules",
            json!({"stall_limits": {"target_budget_gb": 1}}),
        )
        .await
        .unwrap();
    let mut host = json!({
        "host": "host-a", "updated_at": utc_stamp(clock.now()), "free_measured": true,
        "work_root_free_gb": free, "min_free_gb": 10,
        "folded": {"place": 1, "id": "h1"}, "trees": trees
    });
    if let Some(rows) = inventory {
        host["tree_inventory"] = rows;
    }
    mem.connect("state")
        .doc_create("doc.state.host.host-a", host)
        .await
        .unwrap();
    cmd::run_check(&mem.connect("watcher"))
        .await
        .unwrap_err()
        .downcast()
        .unwrap()
}

/// The text of that check on a full disk.
async fn disk_lists(trees: Value, inventory: Option<Value>) -> String {
    let text = disk_check(trees, 1, inventory).await.text;
    assert!(text.contains("disk critical on host-a"), "{text}");
    text
}

#[tokio::test]
async fn disk_lists_are_of_a_host_whose_document_leaves_no_tree_out() {
    let main = json!({"kind": "main", "key": "host-a=demo", "repo": "demo",
        "size_bytes": 4_000_000_000_u64, "build_bytes": 3_000_000_000_u64});
    let idle = json!({"kind": "task", "key": "host-a=demo=1",
        "task": {"repo": "demo", "issue": 1}, "review": false,
        "size_bytes": 9_000_000_000_u64, "build_bytes": 8_000_000_000_u64});
    let listed = |text: &str| {
        let lists = ["build output over 1 GB: ", "largest trees: "];
        lists.map(|list| text.contains(&format!("{list}host-a=demo")))
    };
    // An idle main row passes both versions.
    for id in ["doc.state.host.v1", "doc.state.host.v2"] {
        let doc = json!({"host": "host-a", "folded": {"place": 1, "id": "h1"}, "trees": [main]});
        assert!(schema::accepts(id, &doc), "{id}");
    }
    let mut built = main.clone();
    built["user"] = json!("builder");
    for (what, trees, inventory, lists) in [
        (
            "passes both, whole",
            json!([main]),
            Some(json!([main])),
            true,
        ),
        (
            "passes both, one dropped",
            json!([main]),
            Some(json!([idle, main])),
            false,
        ),
        ("passes both, no inventory", json!([main]), None, true),
        ("inventory null", json!([main]), Some(Value::Null), false),
        (
            "inventory no list",
            json!([main]),
            Some(json!({"rows": 1})),
            false,
        ),
        ("v2 alone", json!([idle, main]), None, true),
        ("v1 alone", json!([built]), Some(json!([main])), false),
    ] {
        let text = disk_lists(trees, inventory).await;
        assert_eq!(listed(&text), [lists; 2], "{what}: {text}");
    }
}

#[tokio::test]
async fn a_tree_whose_key_names_another_row_is_left_out_and_named() {
    let row = |key: &str, more: Value| {
        let mut row = json!({"key": key, "task": {"repo": "demo", "issue": 12},
            "review": false, "size_bytes": 4_000_000_000_u64, "build_bytes": 3_000_000_000_u64});
        row.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        row
    };
    let main = |key: &str| {
        let mut row = row(key, json!({"kind": "main", "repo": "demo"}));
        row.as_object_mut().unwrap().remove("task");
        row
    };
    let good = [
        row("host-a=demo=12", json!({})),
        row("host-a=demo=12=gate", json!({"kind": "gate"})),
        row("host-a.w1.demo-12", json!({"seat": "w1"})),
        row(
            "host-a.w1.demo-12-review",
            json!({"seat": "w1", "review": true}),
        ),
        main("host-a=demo"),
    ];
    let bad = [
        row("host-b=demo=12", json!({})),
        row("host-a=other=12", json!({})),
        row("host-a=demo=13", json!({})),
        row("host-b=demo=12=gate", json!({"kind": "gate"})),
        row("host-a.w2.demo-12", json!({"seat": "w1"})),
        row("host-a.w1.demo-13", json!({"seat": "w1"})),
        row("host-a.w3.demo-12-review", json!({"seat": "w3"})),
        main("host-a=other"),
        main("host-b=demo"),
    ];
    let key = |row: &Value| row["key"].as_str().unwrap().to_owned();
    let doc = json!({"host": "host-a", "folded": {"place": 1, "id": "h1"},
        "trees": good.iter().chain(&bad).collect::<Vec<_>>()});
    // The schema cannot tell them apart.
    assert!(schema::accepts("doc.state.host.v2", &doc));
    let (trees, misnamed) = disk::trees_from_host(&doc);
    let labels: Vec<_> = trees.into_iter().map(|t| t.label).collect();
    assert_eq!(labels, good.iter().map(key).collect::<Vec<_>>());
    assert_eq!(misnamed, bad.iter().map(key).collect::<Vec<_>>());

    // The check is incomplete, also where nothing else is wrong, and its disk check goes on.
    for (free, stalls) in [(1, 1), (100, 0)] {
        let err = disk_check(json!([good[0], bad[2]]), free, None).await;
        let fault = "doc.state.host.host-a: tree key host-a=demo=13 names another tree";
        assert_eq!(err.value["state_errors"], json!([fault]));
        assert_eq!(err.value["stalls"].as_array().unwrap().len(), stalls);
        assert!(!err.text.contains("fleet healthy"), "{}", err.text);
        assert!(!err.text.contains("host-a=demo=13"), "{}", err.text);
        assert!(err.text.contains("host-a=demo=12"), "{}", err.text);
    }
}

#[test]
fn a_tree_row_is_read_by_the_value_of_its_numbers() {
    let read = |key: &str, issue: Value| {
        let doc = json!({"host": "host-a", "folded": {"place": 1, "id": "h1"}, "trees": [
            {"key": key, "task": {"repo": "demo", "issue": issue}, "review": false,
             "size_bytes": 4e9, "build_bytes": 3e9}]});
        assert!(schema::accepts("doc.state.host.v2", &doc), "{doc}");
        disk::trees_from_host(&doc)
    };
    let (trees, misnamed) = read("host-a=demo=12", json!(12.0));
    assert!(misnamed.is_empty(), "{misnamed:?}");
    assert_eq!(
        (trees[0].size_bytes, trees[0].build_bytes),
        (4_000_000_000, Some(3_000_000_000))
    );
    // From 2^53 on a float can stand for another integer of the wire, so it names no row.
    let wire = |text: &str| serde_json::from_str::<Value>(text).unwrap();
    for (key, issue, same) in [
        ("9007199254740991", "9007199254740991.0", true),
        ("9007199254740992", "9007199254740992.0", false),
        ("9007199254740992", "9007199254740993.0", false),
        ("9007199254740993", "9007199254740993", true),
        ("9007199254740992", "9007199254740993", false),
    ] {
        let (trees, misnamed) = read(&format!("host-a=demo={key}"), wire(issue));
        let counts = (usize::from(same), usize::from(!same));
        assert_eq!((trees.len(), misnamed.len()), counts, "{key} {issue}");
    }
    // A size names nothing, so no size that the schema takes is lost. Nor is a row without a key.
    for (bytes, read) in [
        ("9007199254740991.0", (1 << 53) - 1),
        ("9007199254740992.0", 1 << 53),
        ("1e30", u64::MAX),
    ] {
        let doc = json!({"host": "host-a", "folded": {"place": 1, "id": "h1"}, "trees": [
            {"seat": "w1", "task": {"repo": "demo", "issue": wire(bytes)}, "review": false,
             "size_bytes": wire(bytes), "build_bytes": wire(bytes)}]});
        assert!(schema::accepts("doc.state.host.v2", &doc), "{doc}");
        let (trees, misnamed) = disk::trees_from_host(&doc);
        assert!(misnamed.is_empty(), "{misnamed:?}");
        for list in [largest(&trees, 5), over_budget(&trees, 1, 5)] {
            assert_eq!(list.len(), 1, "{bytes}");
            assert_eq!(list[0].1, read, "{bytes}");
            assert!(list[0].0.starts_with("demo#"), "{list:?}");
        }
    }
}

#[tokio::test]
async fn health_checks_are_of_the_rules_the_ledger_and_the_hubs_store() {
    let (mem, clock) = MemoryHub::scripted();
    let hub = mem.connect("watcher");
    let checks = health_checks(&hub).await;
    let lines: Vec<String> = checks.iter().map(hgl_ai_kit::Check::line).collect();
    assert_eq!(lines.len(), 3);
    assert!(lines[2].starts_with("warn") && lines[2].contains("[hub_store]"));
    assert!(lines[0].contains("rules"), "{lines:?}");
    assert!(lines[1].contains("ledger"), "{lines:?}");
    assert!(lines[1].contains(", 0 owed event(s)"), "{lines:?}");

    mem.cut("evt.watcher.stall", 0);
    let (_, rev) = failed_round(&hub, &disk_stall(300, clock.now())).await;
    let owed = health_checks(&hub).await[1].line();
    assert!(owed.contains(", 1 owed event(s)"), "{owed}");

    hub.doc_update(LEDGER_KEY, json!({ "active": "broken" }), rev)
        .await
        .unwrap();
    let broken = health_checks(&hub).await[1].line();
    assert!(broken.starts_with("warn"), "{broken}");
    assert!(!broken.contains("owed"), "{broken}");
}

/// A command whose one check is `check`, with the group word before `health`.
struct Checked(hgl_ai_kit::Check);

impl command::Command for Checked {
    fn unit(&self) -> &str {
        "watcher"
    }

    fn version(&self) -> &str {
        "0"
    }

    fn checks(&self, _: &command::Ctx) -> Vec<hgl_ai_kit::Check> {
        vec![self.0.clone()]
    }

    fn run(&self, ctx: &command::Ctx) -> anyhow::Result<command::Done> {
        cmd::grouped_health(self, ctx)
    }
}

/// `watcher health` prints and exits as the kit's bare `health`. It takes no request.
#[test]
fn health_is_the_same_under_both_spellings() {
    let run = |check: &hgl_ai_kit::Check, args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let stdin = &mut "{}".as_bytes();
        let code = command::run(&Checked(check.clone()), &args, stdin, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    };
    for (check, code) in [
        (hgl_ai_kit::Check::ok("hub", "it answers"), 0),
        (hgl_ai_kit::Check::fail("hub", "it is away", "start it"), 1),
    ] {
        let bare = run(&check, &["health"]);
        assert_eq!(bare.0, code);
        assert_eq!(run(&check, &["watcher", "health"]), bare);
        let bare = run(&check, &["--json", "health"]);
        assert_eq!(run(&check, &["--json", "watcher", "health"]), bare);
        let refused = run(&check, &["watcher", "health", "--request", "-"]);
        assert_eq!(refused.0, command::EXIT_USAGE);
        assert!(refused.1.is_empty() && refused.2.contains("--request"));
    }
}

/// Ledger reconciliation: recurrence after clearing gets a new event_id, healthy tick
/// creates no ledger document.
#[tokio::test]
async fn ledger_suppresses_repeats_and_reissues_after_clearing() {
    let clock = ScriptedClock::new(t("20261220T120000Z"));
    let mem = MemoryHub::new(Arc::new(clock.clone()));
    let hub = mem.connect("watcher");

    // Healthy tick writes no ledger.
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    assert_eq!(
        publish_stalls(&hub, &mut l, rev, &[], clock.now(), false)
            .await
            .unwrap(),
        0
    );
    assert!(hub.doc_get(LEDGER_KEY).await.unwrap().is_none());

    // Fault appears -> published once, second tick silent, clears, returns -> new id.
    let stall = Finding::MissingBridge {
        host: "host-a".into(),
        unserved_seats: vec!["w1".into()],
    }
    .to_stall(&HealthLimits::default(), clock.now());
    let one = std::slice::from_ref(&stall);
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    assert_eq!(
        publish_stalls(&hub, &mut l, rev, one, clock.now(), false)
            .await
            .unwrap(),
        1
    );
    let first_id = l.active[&stall.key].event_id.clone();
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    assert_eq!(
        publish_stalls(&hub, &mut l, rev, one, clock.now(), false)
            .await
            .unwrap(),
        0
    );
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    assert_eq!(
        publish_stalls(&hub, &mut l, rev, &[], clock.now(), false)
            .await
            .unwrap(),
        1
    );
    assert!(l.active.is_empty());
    let cleared = published_cleared(&mem);
    assert_eq!(cleared.len(), 1);
    assert_eq!(cleared[0].body["key"], stall.key);
    assert_eq!(cleared[0].body["event"], first_id);
    assert_eq!(cleared[0].body["at"], utc_stamp(clock.now()));
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    assert_eq!(
        publish_stalls(&hub, &mut l, rev, one, clock.now(), false)
            .await
            .unwrap(),
        1
    );
    assert_ne!(l.active[&stall.key].event_id, first_id);
}

/// A cleared event goes through the durable outbox: a failed publish keeps its fixed id
/// and original `at`, and a later recurrence sends the owed clear before the new stall.
#[tokio::test]
async fn cleared_event_survives_publish_failure_and_precedes_recurrence() {
    let clock = ScriptedClock::new(t("20261220T120000Z"));
    let mem = MemoryHub::new(Arc::new(clock.clone()));
    let hub = mem.connect("watcher");
    let stall = gate_stalls(&["20261220-110000-aaaaaa"], clock.now()).remove(0);

    // Round 1: stall opens and is published.
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    assert_eq!(
        publish_stalls(
            &hub,
            &mut l,
            rev,
            std::slice::from_ref(&stall),
            clock.now(),
            false
        )
        .await
        .unwrap(),
        1
    );
    let stall_id = l.active[&stall.key].event_id.clone();

    // Round 2: condition clears, but publishing `evt.watcher.cleared` fails.
    clock.advance(TimeDelta::minutes(5));
    let cleared_at = utc_stamp(clock.now());
    mem.cut("evt.watcher.cleared", 0);
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    publish_stalls(&hub, &mut l, rev, &[], clock.now(), false)
        .await
        .unwrap_err();
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    assert!(l.active.is_empty());
    assert_eq!(l.outbox.len(), 1);
    let cleared_id = l.outbox[0].event_id.clone();
    assert!(published_cleared(&mem).is_empty());

    // Round 3: condition recurs before the owed clear went out. The owed clear goes out
    // first under its original id and `at`, then the new stall is published.
    clock.advance(TimeDelta::minutes(5));
    assert_eq!(
        publish_stalls(
            &hub,
            &mut l,
            rev,
            std::slice::from_ref(&stall),
            clock.now(),
            false
        )
        .await
        .unwrap(),
        2
    );
    let (saved, _) = ledger::load(&hub).await.unwrap();
    assert!(saved.outbox.is_empty());
    let new_stall_id = saved.active[&stall.key].event_id.clone();
    assert_ne!(new_stall_id, stall_id);

    let cleared = published_cleared(&mem);
    assert_eq!(cleared.len(), 1);
    assert_eq!(cleared[0].env.id, cleared_id);
    assert_eq!(cleared[0].body["key"], stall.key);
    assert_eq!(cleared[0].body["event"], stall_id);
    assert_eq!(cleared[0].body["at"], cleared_at);
    assert_eq!(cleared[0].env.about, stall.about);

    // Causal order on the hub stream: first stall -> owed clear -> new stall.
    let order: Vec<(String, String)> = mem
        .stored()
        .into_iter()
        .map(|m| {
            let msg = m.decode().unwrap();
            (msg.env.kind, msg.env.id)
        })
        .collect();
    assert_eq!(
        order,
        [
            ("evt.watcher.stall".into(), stall_id),
            ("evt.watcher.cleared".into(), cleared_id),
            ("evt.watcher.stall".into(), new_stall_id),
        ]
    );
}

/// Escalation/repeat emits no cleared event; clearing afterward names the last stall id.
/// Out-of-scope incidents stay active and emit no cleared event; a pre-upgrade Fault
/// without `about` clears cleanly.
#[tokio::test]
async fn cleared_tracks_last_stall_and_respects_scope_and_legacy_faults() {
    let clock = ScriptedClock::new(t("20261220T120000Z"));
    let mem = MemoryHub::new(Arc::new(clock.clone()));
    let hub = mem.connect("watcher");

    // Pre-upgrade active fault without `about` field in the ledger JSON.
    hub.doc_create(
        LEDGER_KEY,
        json!({
            "next": 2,
            "active": {
                "legacy:key": {
                    "event_id": "stall-20261220T110000Z-0",
                    "since": "20261220T110000Z",
                    "notified": true
                }
            }
        }),
    )
    .await
    .unwrap();

    // Out-of-scope round leaves `legacy:key` active and emits no cleared event.
    let low = disk_stall(300, clock.now());
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    assert_eq!(
        ledger::publish_scoped(
            &hub,
            &mut l,
            rev,
            std::slice::from_ref(&low),
            clock.now(),
            false,
            |key| key.starts_with("disk:"),
        )
        .await
        .unwrap(),
        1
    );
    assert!(l.active.contains_key("legacy:key"));
    assert!(published_cleared(&mem).is_empty());

    // Escalate disk low -> critical: re-reports stall, no cleared event.
    clock.advance(TimeDelta::minutes(1));
    let crit = disk_stall(50, clock.now());
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    assert_eq!(
        ledger::publish_scoped(
            &hub,
            &mut l,
            rev,
            std::slice::from_ref(&crit),
            clock.now(),
            false,
            |key| key.starts_with("disk:"),
        )
        .await
        .unwrap(),
        1
    );
    let crit_id = l.active[&crit.key].event_id.clone();
    assert!(published_cleared(&mem).is_empty());

    // Full-scope clear removes both `disk:host-a` (naming `crit_id`) and `legacy:key`.
    clock.advance(TimeDelta::minutes(1));
    let (mut l, rev) = ledger::load(&hub).await.unwrap();
    assert_eq!(
        publish_stalls(&hub, &mut l, rev, &[], clock.now(), false)
            .await
            .unwrap(),
        2
    );
    let cleared = published_cleared(&mem);
    assert_eq!(cleared.len(), 2);
    let disk_clear = cleared.iter().find(|m| m.body["key"] == crit.key).unwrap();
    assert_eq!(disk_clear.body["event"], crit_id);
    assert_eq!(disk_clear.env.about, None);
    let legacy_clear = cleared
        .iter()
        .find(|m| m.body["key"] == "legacy:key")
        .unwrap();
    assert_eq!(legacy_clear.body["event"], "stall-20261220T110000Z-0");
    assert_eq!(legacy_clear.env.about, None);
}

/// Ledger unit struct check for `Ledger::reconcile` level transitions and repeat cadence.
#[test]
fn ledger_reconcile_handles_disk_level_changes_and_repeat_cadence() {
    let mut ledger = Ledger::default();
    let t0 = t("20261220T120000Z");
    let low = Stall {
        key: "disk:host-a".into(),
        gate_ids: Vec::new(),
        repeat_every: Some(TimeDelta::hours(1)),
        level_tag: Some("low".into()),
        about: None,
        body: json!({ "kind": "disk", "host": "host-a", "level": "low" }),
        summary: "low".into(),
    };
    assert!(reconcile(&mut ledger, std::slice::from_ref(&low), t0));
    let id1 = ledger.active["disk:host-a"].event_id.clone();
    ledger.active.get_mut("disk:host-a").unwrap().notified = true;
    ledger.active.get_mut("disk:host-a").unwrap().notified_at = Some(utc_stamp(t0));

    // Before 1h: stays notified.
    assert!(!reconcile(
        &mut ledger,
        std::slice::from_ref(&low),
        t0 + TimeDelta::minutes(59)
    ));
    assert!(ledger.active["disk:host-a"].notified);

    // At 1h: re-arms for repeat.
    assert!(reconcile(
        &mut ledger,
        std::slice::from_ref(&low),
        t0 + TimeDelta::hours(1)
    ));
    assert!(!ledger.active["disk:host-a"].notified);
    assert_ne!(ledger.active["disk:host-a"].event_id, id1);
    ledger.active.get_mut("disk:host-a").unwrap().notified = true;
    ledger.active.get_mut("disk:host-a").unwrap().notified_at =
        Some(utc_stamp(t0 + TimeDelta::hours(1)));

    // Level escalates to critical: re-arms immediately even 1 minute later.
    let mut crit = low;
    crit.level_tag = Some("critical".into());
    assert!(reconcile(&mut ledger, &[crit], t0 + TimeDelta::minutes(61)));
    assert!(!ledger.active["disk:host-a"].notified);
}

#[tokio::test]
async fn expired_tick_records_only_the_slot_and_leaves_catch_up_for_live_work() {
    let pair = Pair::new().await;
    let mut running = pair.start().await;
    let due = utc_stamp(pair.clock.now() - TimeDelta::minutes(10));
    let body = json!({"schedule":"watch", "seq":1, "due":due,
        "not_after":utc_stamp(pair.clock.now() - TimeDelta::minutes(5))});
    pair.mem.cut("newest:doc.state.pr.", 0);
    pair.mem
        .connect("scheduler")
        .publish(Draft::new("evt.scheduler.tick", body).id("expired"))
        .await
        .unwrap();
    handled(&mut running, "expired").await;
    assert_eq!(pair.ledger().await.schedules["watch"], due);
    assert!(pair.kinds().is_empty());
    pair.tick("cut", "watch").await;
    handled(&mut running, "cut").await;
    assert!(pair.kinds().is_empty());
    pair.tick("live", "watch").await;
    handled(&mut running, "live").await;
    assert_eq!(pair.kinds(), ["ready_stalled"]);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn live_ticks_follow_hosts_through_changes_read_failure_and_bucket_replacement() {
    let pair = Pair::new().await;
    let mut running = pair.start().await;
    let state = pair.mem.connect("state");
    let host = |free: u64| {
        json!({"host":"host-a", "updated_at":utc_stamp(pair.clock.now()),
        "free_measured":true,"min_free_gb":10,"work_root_free_gb":free,
        "folded":{"place":1,"id":"h1"}})
    };
    let name = "doc.state.host.host-a";
    let task = "doc.state.task.demo.42";
    pair.tick("empty", "watch").await;
    handled(&mut running, "empty").await;
    let first = pair.ledger().await.active;
    assert_eq!(first.len(), 1);
    let bad = state
        .doc_create(task, json!({"repo":"demo"}))
        .await
        .unwrap();
    let rev = state.doc_create(name, host(1)).await.unwrap();
    pair.tick("added", "watch").await;
    handled(&mut running, "added").await;
    let active = pair.ledger().await.active;
    assert!(active.contains_key("disk:host-a"));
    assert!(first.iter().all(|(k, v)| active.get(k) == Some(v)));
    let watcher = pair.mem.connect("watcher");
    assert!(
        health_checks(&watcher)
            .await
            .iter()
            .any(|c| c.line().contains(task))
    );
    state
        .doc_update(
            task,
            json!({"repo":"demo","issue":42,
        "state":{"name":"FIXING","since":utc_stamp(pair.clock.now()),"place":2},
        "folded":{"place":2,"id":"t42"}}),
            bad,
        )
        .await
        .unwrap();
    assert!(
        !health_checks(&watcher)
            .await
            .iter()
            .any(|c| c.line().contains(task))
    );
    pair.mem.cut("newest:doc.state.host.", 0);
    for id in ["unavailable", "recovered"] {
        pair.tick(id, "watch").await;
        handled(&mut running, id).await;
        assert_eq!(pair.ledger().await.active, active);
        assert_eq!(pair.kinds().len(), 2);
    }
    let rev = state.doc_update(name, host(50), rev).await.unwrap();
    pair.tick("changed", "watch").await;
    handled(&mut running, "changed").await;
    assert_eq!(pair.ledger().await.active, first);
    state.doc_update(name, host(1), rev).await.unwrap();
    pair.tick("low", "watch").await;
    handled(&mut running, "low").await;
    assert_eq!(pair.kinds().len(), 3);
    pair.mem.remake_stream("KV_doc_state");
    let rev = state.doc_create(name, host(15)).await.unwrap();
    pair.tick("replaced", "watch").await;
    handled(&mut running, "replaced").await;
    assert_eq!(pair.kinds().len(), 4);
    assert_eq!(
        pair.ledger().await.active["disk:host-a"].level.as_deref(),
        Some("low")
    );
    assert_eq!(
        pair.ledger().await.active.into_keys().collect::<Vec<_>>(),
        ["disk:host-a"]
    );
    state.doc_delete(name, rev).await.unwrap();
    pair.tick("deleted", "watch").await;
    handled(&mut running, "deleted").await;
    assert!(pair.ledger().await.active.is_empty());
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_bad_pr_preserves_its_incident_but_a_valid_sibling_can_clear() {
    let pair = Pair::new().await;
    let state = pair.mem.connect("state");
    let mut running = pair.start().await;
    let name = "doc.state.pr.demo.5";
    let other = "doc.state.pr.demo.6";
    let pr = state.doc_get(name).await.unwrap().unwrap();
    let mut sibling = pr.value.clone();
    sibling["number"] = json!(6);
    let rev = state.doc_create(other, sibling).await.unwrap();
    pair.tick("both", "watch").await;
    handled(&mut running, "both").await;
    let first = pair.ledger().await.active;
    assert_eq!(first.len(), 2);
    let bad = state
        .doc_update(name, json!({}), pr.revision)
        .await
        .unwrap();
    state.doc_delete(other, rev).await.unwrap();
    let watcher = pair.mem.connect("watcher");
    let err = cmd::run_check(&watcher).await.unwrap_err();
    let result = err.downcast_ref::<command::WithValue>().unwrap();
    assert!(
        result.value["state_errors"][0]
            .as_str()
            .unwrap()
            .contains(name)
    );
    assert!(!result.text.contains("fleet healthy"));
    let key = format!("ready-stalled:demo#5:{WAITING_HEAD}:review");
    for id in ["partial", "unchanged", "repaired"] {
        if id == "repaired" {
            state.doc_update(name, pr.value.clone(), bad).await.unwrap();
        }
        pair.tick(id, "watch").await;
        handled(&mut running, id).await;
        let current = pair.ledger().await.active;
        assert_eq!(current.len(), 1);
        assert_eq!(current[&key], first[&key]);
        assert_eq!(pair.kinds().len(), 2);
    }
    running.stop().await.unwrap();
}

#[tokio::test]
async fn unknown_task_cannot_clear_or_reopen_a_linked_review() {
    let pair = Pair::new().await;
    let state = pair.mem.connect("state");
    let mut pr = state.doc_get("doc.state.pr.demo.5").await.unwrap().unwrap();
    pr.value["task"] = json!({"repo":"demo","issue":42});
    state
        .doc_update(&pr.name, pr.value, pr.revision)
        .await
        .unwrap();
    let mut running = pair.start().await;
    pair.tick("review", "watch").await;
    handled(&mut running, "review").await;
    let first = pair.ledger().await.active;
    assert_eq!(first.len(), 1);
    let task = "doc.state.task.demo.42";
    let bad = state.doc_create(task, json!({})).await.unwrap();
    pair.tick("incompatible", "watch").await;
    handled(&mut running, "incompatible").await;
    assert_eq!(pair.ledger().await.active, first);
    state.doc_update(task,json!({"repo":"demo","issue":42,
        "folded":{"place":3,"id":"t42"},"state":{"name":"FIXING","since":"20261220T110000Z","place":3}}),bad).await.unwrap();
    pair.mem.cut("newest:doc.state.task.", 0);
    for id in ["failed", "recovered"] {
        pair.tick(id, "watch").await;
        handled(&mut running, id).await;
        assert_eq!(pair.ledger().await.active, first);
        assert_eq!(pair.kinds(), ["ready_stalled"]);
    }
    running.stop().await.unwrap();
}

#[path = "../tests/support/inputs.rs"]
mod inputs;

fn state_example(path: &str) -> Value {
    serde_json::from_str(&inputs::CONTRACTS[path]).unwrap()
}

impl Pair {
    async fn turn_limits(&self, limits: Value) {
        let rules = self.mem.connect("rules");
        let doc = rules.doc_get("doc.rules.rules").await.unwrap().unwrap();
        rules
            .doc_update(&doc.name, json!({"stall_limits": limits}), doc.revision)
            .await
            .unwrap();
    }

    async fn send_turn(
        &self,
        event: &str,
        host: &str,
        number: u32,
        version: u32,
        limit: &str,
    ) -> Place {
        let mut body =
            state_example("bridge/evt.bridge.turn.v3.examples/ok/ended.json")["body"].clone();
        body["id"] = json!(format!("20261219T083000Z-{host}-impl-demo-12-1-{number}"));
        body["host"] = json!(host);
        body["ending"] = json!({"kind":"limit","limit":limit});
        if version == 3 {
            body["phase"] = json!("failed");
            body["outcome"] = json!("failed");
        }
        if number == 6 {
            body["task"]["issue"] = json!(1e20);
        } else if number == 7 {
            body["task"]["issue"] = json!(2e20);
        } else if number == 2 {
            body["task"]["issue"] = json!(12.0);
        } else if number == 3 {
            body.as_object_mut().unwrap().remove("task");
        } else if number == 5 {
            body["task"]["issue"] = json!(15);
        }
        let draft = Draft::new("evt.bridge.turn", body).v(version).id(event);
        self.mem
            .connect("bridge.host-a")
            .publish(draft)
            .await
            .unwrap()
            .place
    }

    async fn turn(
        &self,
        running: &mut hgl_ai_kit::Running,
        event: &str,
        host: &str,
        number: u32,
        version: u32,
        limit: &str,
    ) {
        self.send_turn(event, host, number, version, limit).await;
        handled(running, event).await;
    }

    async fn checked_tick(&self, running: &mut hgl_ai_kit::Running, id: &str) -> Ledger {
        self.tick(id, "watch").await;
        handled(running, id).await;
        self.ledger().await
    }

    async fn skip_original(&self, running: &mut hgl_ai_kit::Running) -> Place {
        self.mem.cut(LEDGER_KEY, 0);
        let place = self.send_turn("original", "host-a", 1, 2, "time").await;
        let status = running.wait(|s| s.stuck.is_some()).await;
        assert_eq!(status.stuck.unwrap().0, "original");
        crate::way::parse(&["skip", "original", "--reason", "repair"])
            .unwrap()
            .send(&self.mem.connect("operator"))
            .await
            .unwrap();
        place
    }
}

#[tokio::test]
async fn upgrade_seeds_turns_before_the_tick_floor_without_reporting_history() {
    let pair = Pair::new().await;
    pair.turn_limits(json!({"turns_at_limit":2,"turns_at_limit_period":"1m"}))
        .await;
    let hub = pair.mem.connect("watcher");
    let mut ticks = hub
        .consume("watcher", &[service::TICK_KIND.to_owned()])
        .await
        .unwrap();
    pair.send_turn("before", "host-a", 1, 2, "time").await;
    pair.send_turn("older", "host-b", 1, 3, "time").await;
    pair.send_turn("older-again", "host-b", 2, 3, "time").await;
    let floor = pair.tick("last-tick", "watch").await;
    ticks.next().await.unwrap().unwrap().ack().await.unwrap();
    drop(ticks);
    assert_eq!(
        hub.reader_state("watcher", "watcher", "EVT")
            .await
            .unwrap()
            .unwrap()
            .settled,
        floor.seq
    );
    pair.send_turn("after", "host-a", 2, 3, "time").await;
    let mut running = pair.start().await;
    handled(&mut running, "after").await;
    let events = published(&pair.mem);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].1["host"], "host-a");
    assert_eq!(events[0].1["tasks"], json!([{"repo":"demo","issue":12}]));
    running.stop().await.unwrap();
    pair.clock.advance(TimeDelta::minutes(2));
    let mut running = pair.start().await;
    pair.turn(&mut running, "override", "host-a", 1, 3, "time")
        .await;
    pair.turn(&mut running, "new", "host-a", 3, 3, "time").await;
    assert_eq!(published(&pair.mem), events);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn upgrade_includes_turns_passed_before_an_outstanding_tick() {
    let pair = Pair::new().await;
    pair.turn_limits(json!({"turns_at_limit":2,"turns_at_limit_period":"1m"}))
        .await;
    let hub = pair.mem.connect("watcher");
    let mut ticks = hub
        .consume("watcher", &[service::TICK_KIND.to_owned()])
        .await
        .unwrap();
    let floor = pair.tick("settled", "watch").await;
    ticks.next().await.unwrap().unwrap().ack().await.unwrap();
    pair.send_turn("passed", "host-a", 1, 2, "time").await;
    let pending = pair.tick("pending", "watch").await;
    let delivery = ticks.next().await.unwrap().unwrap();
    assert_eq!(delivery.place(), &pending);
    drop(delivery);
    drop(ticks);
    assert_eq!(
        hub.reader_state("watcher", "watcher", "EVT")
            .await
            .unwrap()
            .unwrap()
            .settled,
        floor.seq
    );
    pair.send_turn("live", "host-a", 2, 3, "time").await;
    let mut running = pair.start().await;
    handled(&mut running, "pending").await;
    handled(&mut running, "live").await;
    let events = published(&pair.mem);
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].1["turn"],
        "20261219T083000Z-host-a-impl-demo-12-1-2"
    );
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_skipped_first_end_is_not_imported_by_the_history_scan() {
    let pair = Pair::new().await;
    pair.mem.only("req.watcher.override", &["operator"]);
    pair.turn_limits(json!({"turns_at_limit":2,"turns_at_limit_period":"1m"}))
        .await;
    let mut running = pair.start().await;
    pair.skip_original(&mut running).await;
    pair.turn(&mut running, "second", "host-a", 2, 3, "time")
        .await;
    assert!(published(&pair.mem).is_empty());
    let saved = serde_json::to_value(pair.ledger().await).unwrap();
    assert_eq!(saved["ends"].as_object().unwrap().len(), 1);
    pair.turn(&mut running, "third", "host-a", 3, 3, "time")
        .await;
    assert_eq!(pair.kinds(), ["turns_at_limit"]);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn unskip_restores_the_original_time_without_losing_the_newer_copy() {
    let pair = Pair::new().await;
    pair.mem.only("req.watcher.override", &["operator"]);
    let operator = pair.mem.connect("operator");
    pair.turn_limits(json!({"turns_at_limit":2,"turns_at_limit_period":"1m"}))
        .await;
    let mut running = pair.start().await;
    let initial = serde_json::to_value(pair.checked_tick(&mut running, "seed").await).unwrap();
    assert_eq!(initial["turns_seeded"], true);
    let original_at = pair.clock.now();
    let original = pair.skip_original(&mut running).await;
    pair.clock.advance(TimeDelta::minutes(10));
    pair.turn(&mut running, "copy", "host-a", 1, 3, "time")
        .await;
    let id = "20261219T083000Z-host-a-impl-demo-12-1-1";
    let before = serde_json::to_value(pair.ledger().await).unwrap();
    assert_eq!(before["ends"][id]["at"], json!(pair.clock.now()));
    crate::way::parse(&["unskip", "original", "--reason", "repaired"])
        .unwrap()
        .send(&operator)
        .await
        .unwrap();
    let after = serde_json::to_value(pair.ledger().await).unwrap();
    assert_eq!(after["ends"][id]["at"], json!(original_at));
    assert_eq!(after["ends"][id]["last"], before["ends"][id]["last"]);
    pair.mem.remove(&original);
    pair.clock.advance(TimeDelta::seconds(30));
    pair.turn(&mut running, "next", "host-a", 2, 3, "time")
        .await;
    pair.turn(&mut running, "copy-again", "host-a", 1, 3, "time")
        .await;
    assert!(published(&pair.mem).is_empty());
    pair.turn(&mut running, "crossing", "host-a", 3, 3, "time")
        .await;
    assert_eq!(pair.kinds(), ["turns_at_limit"]);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn large_issue_numbers_count_as_turns_without_unreadable_task_references() {
    let pair = Pair::new().await;
    pair.turn_limits(json!({"turns_at_limit":3,"turns_at_limit_period":"1m"}))
        .await;
    let mut running = pair.start().await;
    pair.turn(&mut running, "large", "host-a", 6, 2, "time")
        .await;
    pair.turn(&mut running, "larger", "host-a", 7, 3, "time")
        .await;
    pair.turn(&mut running, "normal", "host-a", 2, 3, "time")
        .await;
    let events = published(&pair.mem);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].1["turns"], 3);
    assert_eq!(events[0].1["tasks"], json!([{"repo":"demo","issue":12}]));
    running.stop().await.unwrap();
}

#[tokio::test]
async fn unskip_cannot_count_a_later_end_or_rewind_a_crossing() {
    let pair = Pair::new().await;
    pair.mem.only("req.watcher.override", &["operator"]);
    let operator = pair.mem.connect("operator");
    pair.turn_limits(json!({"turns_at_limit":2,"turns_at_limit_period":"1m"}))
        .await;
    let mut running = pair.start().await;
    for id in ["old", "older"] {
        pair.mem.cut(LEDGER_KEY, 0);
        pair.send_turn(id, "host-a", if id == "old" { 1 } else { 2 }, 2, "time")
            .await;
        let status = running
            .wait(|s| s.stuck.as_ref().is_some_and(|(name, _)| name == id))
            .await;
        assert!(status.stuck.is_some());
        crate::way::parse(&["skip", id, "--reason", "repair"])
            .unwrap()
            .send(&operator)
            .await
            .unwrap();
    }
    pair.clock.advance(TimeDelta::minutes(10));
    pair.turn(&mut running, "later", "host-a", 3, 3, "time")
        .await;
    crate::way::parse(&["unskip", "old", "--reason", "repaired"])
        .unwrap()
        .send(&operator)
        .await
        .unwrap();
    assert!(published(&pair.mem).is_empty());
    pair.turn(&mut running, "crossing", "host-a", 4, 2, "time")
        .await;
    let events = published(&pair.mem);
    assert_eq!(events.len(), 1);
    crate::way::parse(&["unskip", "older", "--reason", "repaired"])
        .unwrap()
        .send(&operator)
        .await
        .unwrap();
    pair.turn(&mut running, "next", "host-a", 5, 2, "time")
        .await;
    assert_eq!(published(&pair.mem), events);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_pruned_id_can_cross_again_even_if_its_old_incident_is_active() {
    let pair = Pair::new().await;
    pair.turn_limits(json!({"turns_at_limit":1,"turns_at_limit_period":"1m"}))
        .await;
    let mut running = pair.start().await;
    let place = pair.send_turn("first", "host-a", 1, 2, "time").await;
    handled(&mut running, "first").await;
    pair.mem.remove(&place);
    pair.clock.advance(TimeDelta::minutes(2));
    pair.turn(&mut running, "other", "host-b", 1, 3, "time")
        .await;
    pair.turn(&mut running, "again", "host-a", 1, 3, "time")
        .await;
    let events = published(&pair.mem);
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].1["turn"], events[2].1["turn"]);
    assert_ne!(events[0].0, events[2].0);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn the_period_retains_a_dropped_end_while_the_threshold_is_absent() {
    let pair = Pair::new().await;
    pair.turn_limits(json!({"turns_at_limit_period":"1m"}))
        .await;
    let mut running = pair.start().await;
    let place = pair.send_turn("first", "host-a", 1, 2, "time").await;
    handled(&mut running, "first").await;
    pair.mem.remove(&place);
    pair.clock.advance(TimeDelta::seconds(30));
    pair.turn(&mut running, "other", "host-b", 1, 3, "time")
        .await;
    pair.turn_limits(json!({"turns_at_limit":1,"turns_at_limit_period":"1m"}))
        .await;
    pair.turn(&mut running, "replay", "host-a", 1, 3, "time")
        .await;
    assert!(published(&pair.mem).is_empty());
    running.stop().await.unwrap();
}

#[tokio::test]
async fn time_limits_cross_per_host_at_the_hub_time_and_rearm_between_ticks() {
    let pair = Pair::new().await;
    pair.turn_limits(json!({"turns_at_limit": 3, "turns_at_limit_period":"1m"}))
        .await;
    let mut running = pair.start().await;
    pair.turn(&mut running, "a1", "host-a", 1, 2, "time").await;
    running.stop().await.unwrap();
    // Recreate the durable so the already acknowledged event is delivered again.
    pair.mem.remove_reader("watcher", "watcher", "EVT");
    let mut running = pair.start().await;
    handled(&mut running, "a1").await;
    pair.turn(&mut running, "b1", "host-b", 1, 3, "time").await;
    pair.turn(&mut running, "memory", "host-a", 9, 3, "memory")
        .await;
    pair.turn(&mut running, "a2", "host-a", 2, 3, "time").await;
    assert!(published(&pair.mem).is_empty());
    pair.clock.advance(TimeDelta::minutes(1));
    pair.turn(&mut running, "a3", "host-a", 3, 3, "time").await;
    let events = published(&pair.mem);
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].1,
        json!({
            "key": "turns-at-limit:host-a:20261219T083000Z-host-a-impl-demo-12-1-3",
            "kind":"turns_at_limit", "host":"host-a", "turns":3,
            "tasks":[{"repo":"demo","issue":12}],
            "turn":"20261219T083000Z-host-a-impl-demo-12-1-3", "since":"20261220T120100Z",
            "limit":{"name":"turns_at_limit","turns":3,"seconds":60}
        })
    );
    let stored = pair
        .mem
        .stored()
        .into_iter()
        .find(|m| m.subject == "evt.watcher.stall")
        .unwrap();
    assert_eq!(stored.decode().unwrap().env.v, 10);
    pair.checked_tick(&mut running, "tick").await;
    pair.turn(&mut running, "a4", "host-a", 4, 2, "time").await;
    assert_eq!(published(&pair.mem), events);
    pair.clock.advance(TimeDelta::seconds(1));
    pair.turn(&mut running, "b2", "host-b", 2, 2, "time").await;
    pair.turn(&mut running, "b3", "host-b", 3, 3, "time").await;
    assert_eq!(published(&pair.mem), events);
    pair.turn(&mut running, "a5", "host-a", 5, 3, "time").await;
    pair.turn(&mut running, "b4", "host-b", 4, 2, "time").await;
    let events = published(&pair.mem);
    assert_eq!(events.len(), 3);
    assert_eq!(
        events[1].1["turn"],
        "20261219T083000Z-host-a-impl-demo-12-1-5"
    );
    assert_eq!(events[2].1["host"], "host-b");
    assert_eq!(
        events[1].1["tasks"],
        json!([
            {"repo":"demo","issue":12}, {"repo":"demo","issue":15}
        ])
    );
    pair.clock.advance(TimeDelta::minutes(2));
    for n in 1..=3 {
        pair.turn(&mut running, &format!("again-{n}"), "host-a", n, 3, "time")
            .await;
    }
    assert_eq!(published(&pair.mem), events);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn disabled_checks_record_ids_and_old_replays_stay_silent_after_restart() {
    let pair = Pair::new().await;
    let mut running = pair.start().await;
    for (n, limits) in [
        json!({"turns_at_limit":1}),
        json!({"turns_at_limit_period":"1m"}),
        json!({"turns_at_limit":1,"turns_at_limit_period":"0s"}),
    ]
    .into_iter()
    .enumerate()
    {
        pair.turn_limits(limits).await;
        pair.turn(
            &mut running,
            &format!("off-{n}"),
            "host-a",
            n as u32,
            2,
            "time",
        )
        .await;
    }
    assert!(published(&pair.mem).is_empty());
    running.stop().await.unwrap();
    pair.clock.advance(TimeDelta::hours(2));
    pair.turn_limits(json!({"turns_at_limit":1,"turns_at_limit_period":"1m"}))
        .await;
    let mut running = pair.start().await;
    for n in 0..3 {
        pair.turn(&mut running, &format!("replay-{n}"), "host-a", n, 3, "time")
            .await;
    }
    assert!(published(&pair.mem).is_empty());
    pair.turn(&mut running, "new", "host-a", 4, 2, "time").await;
    assert_eq!(pair.kinds(), ["turns_at_limit"]);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_dropped_end_stays_on_record_through_the_period() {
    let pair = Pair::new().await;
    pair.turn_limits(json!({"turns_at_limit": 2.0, "turns_at_limit_period":"1m"}))
        .await;
    let mut running = pair.start().await;
    pair.turn(&mut running, "first", "host-a", 1, 2, "time")
        .await;
    let first = pair
        .mem
        .stored()
        .into_iter()
        .find(|m| m.subject == "evt.bridge.turn")
        .unwrap();
    pair.mem.remove(&first.place);
    pair.clock.advance(TimeDelta::minutes(1));
    pair.turn(&mut running, "second", "host-a", 2, 3, "time")
        .await;
    assert_eq!(pair.kinds(), ["turns_at_limit"]);
    pair.clock.advance(TimeDelta::seconds(1));
    pair.turn(&mut running, "third", "host-a", 3, 3, "time")
        .await;
    assert_eq!(pair.kinds(), ["turns_at_limit", "turns_at_limit"]);
    let (ledger, _) = ledger::load(&pair.mem.connect("watcher")).await.unwrap();
    let ends = serde_json::to_value(ledger).unwrap();
    assert_eq!(ends["ends"].as_object().unwrap().len(), 2);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn partial_implicit_task_join_keeps_the_gate_until_repair() {
    let pair = Pair::new().await;
    let state = pair.mem.connect("state");
    let name = "doc.state.task.demo.42";
    let task = json!({
        "repo":"demo","issue":42,"pr":{"number":5,"head":WAITING_HEAD},
        "open_waits":[{"on":"review","since":"20261220T110000Z"},
                      {"on":"gate","since":"20261220T110100Z"}],
        "folded":{"place":2,"id":"task"}
    });
    let rev = state.doc_create(name, task.clone()).await.unwrap();
    let mut running = pair.start().await;
    let first = pair.checked_tick(&mut running, "gated").await;
    assert!(first.first_seen.values().any(|value| value == "gate"));
    let bad = state.doc_update(name, json!({}), rev).await.unwrap();
    let during = pair.checked_tick(&mut running, "broken").await;
    assert!(during.active.is_empty());
    assert_eq!(during.first_seen, first.first_seen);
    state.doc_update(name, task, bad).await.unwrap();
    let after = pair.checked_tick(&mut running, "fixed").await;
    assert_eq!(after.first_seen, first.first_seen);
    assert!(pair.kinds().is_empty());
    running.stop().await.unwrap();
}

#[tokio::test]
async fn partial_siblings_do_not_freeze_review_timers_or_build_waits() {
    let pair = Pair::new().await;
    pair.mem
        .connect("rules")
        .doc_update(
            "doc.rules.rules",
            json!({"stall_limits":{"ready_stalled":"15m","not_run_wait":"5m"}}),
            pair.rules,
        )
        .await
        .unwrap();
    let state = pair.mem.connect("state");
    let mut pr = state.doc_get("doc.state.pr.demo.5").await.unwrap().unwrap();
    pr.value["task"] = json!({"repo":"demo","issue":42});
    let rev = state
        .doc_update(&pr.name, pr.value.clone(), pr.revision)
        .await
        .unwrap();
    let task = "doc.state.task.demo.42";
    let mut row = json!({
        "repo":"demo","issue":42,"pr":{"number":5,"head":WAITING_HEAD},
        "open_waits":[{"on":"review","since":"20261220T110000Z"},
                      {"on":"gate","since":"20261220T110100Z"}],
        "folded":{"place":2,"id":"t42"}
    });
    let task_rev = state.doc_create(task, row.clone()).await.unwrap();
    let seat = "doc.state.seat.impl-1";
    let wait = state_example("state/doc.state.seat.v2.examples/ok/waits-build-not-run.json");
    let seat_rev = state.doc_create(seat, wait.clone()).await.unwrap();
    let mut running = pair.start().await;
    let gated = pair.checked_tick(&mut running, "gated").await;
    assert!(gated.first_seen.values().any(|v| v == "gate"));
    row["open_waits"].as_array_mut().unwrap().pop();
    state.doc_update(task, row, task_rev).await.unwrap();
    pair.checked_tick(&mut running, "ungated").await;
    pair.clock.advance(TimeDelta::minutes(16));
    let first = pair.checked_tick(&mut running, "stalls").await;
    assert_eq!(first.active.len(), 2);
    assert!(
        first
            .first_seen
            .keys()
            .any(|k| k.starts_with("ready-review-gate:"))
    );
    state
        .doc_create("doc.state.task.demo.43", json!({}))
        .await
        .unwrap();
    state
        .doc_create("doc.state.seat.impl-2", json!({}))
        .await
        .unwrap();
    pr.value["draft"] = json!(true);
    let rev = state
        .doc_update(&pr.name, pr.value.clone(), rev)
        .await
        .unwrap();
    state.doc_delete(seat, seat_rev).await.unwrap();
    let cleared = pair.checked_tick(&mut running, "cleared").await;
    assert!(cleared.active.is_empty());
    assert!(
        !cleared
            .first_seen
            .keys()
            .any(|k| k.starts_with("ready-review-gate:"))
    );
    pr.value["draft"] = json!(false);
    state.doc_update(&pr.name, pr.value, rev).await.unwrap();
    state.doc_create(seat, wait).await.unwrap();
    let again = pair.checked_tick(&mut running, "again").await;
    for (key, old) in first.active {
        assert_ne!(again.active[&key].event_id, old.event_id);
    }
    assert_eq!(pair.kinds().len(), 4);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn partial_task_set_keeps_inline_worker_and_priority_checks_live() {
    let pair = Pair::new().await;
    pair.mem
        .connect("rules")
        .doc_update(
            "doc.rules.rules",
            json!({"stall_limits":{"round_end_owed":"15m","handover":"15m"},
                   "fleet":{"priority_idle_minutes":30}}),
            pair.rules,
        )
        .await
        .unwrap();
    let state = pair.mem.connect("state");
    let bad = "doc.state.task.demo.43";
    let rev = state.doc_create(bad, json!({})).await.unwrap();
    // The inline binding proves the round is overdue. A broken seat does
    // not prove that the handover to that binding is still open.
    let worker = "doc.state.seat.worker.impl.demo.20";
    let seat_rev = state.doc_create(worker, json!({})).await.unwrap();
    let task = "doc.state.task.demo.20";
    let mut row = json!({
        "repo":"demo","issue":20,"priority":true,
        "state":{"name":"WAITING","for":"push","since":"20261220T110000Z","place":3},
        "workers":[{"worker":{"kind":"worker","role":"impl","repo":"demo","issue":20},
                    "number":2,"host":"host-b","account":"acct-a","model":"model-a"}],
        "trees":[{"host":"host-b","seat":"impl_a","review":false,"created_at":"20261220T110000Z"}],
        "folded":{"place":3,"id":"t3"}
    });
    assert!(schema::accepts("doc.state.task.v1", &row));
    let task_rev = state.doc_create(task, row.clone()).await.unwrap();
    let mut host = state_example("state/doc.state.host.v1.examples/ok/draining.json");
    host["host"] = json!("host-b");
    host["updated_at"] = json!("20261220T120000Z");
    host["seats"][0]["seat"] = json!("impl_a");
    host["seats"][0].as_object_mut().unwrap().remove("held");
    for field in ["bridge", "drain"] {
        host.as_object_mut().unwrap().remove(field);
    }
    assert!(schema::accepts("doc.state.host.v1", &host));
    state
        .doc_create("doc.state.host.host-b", host)
        .await
        .unwrap();
    let mut running = pair.start().await;
    let first = pair.checked_tick(&mut running, "sibling").await;
    assert_eq!(pair.kinds(), ["idle_priority_seat", "round_end_owed"]);
    state
        .doc_update(
            bad,
            json!({"repo":"demo","issue":43,"folded":{"place":1,"id":"t43"}}),
            rev,
        )
        .await
        .unwrap();
    row["state"]["for"] = json!("review");
    let task_rev = state.doc_update(task, row.clone(), task_rev).await.unwrap();
    let ended = pair.checked_tick(&mut running, "ended").await;
    assert_eq!(ended.active.len(), 1);
    assert!(
        ended
            .active
            .keys()
            .all(|key| key.starts_with("assigned-idle:"))
    );
    row["state"]["for"] = json!("push");
    let task_rev = state.doc_update(task, row.clone(), task_rev).await.unwrap();
    let reopened = pair.checked_tick(&mut running, "reopened").await;
    assert_eq!(
        pair.kinds(),
        ["idle_priority_seat", "round_end_owed", "round_end_owed"]
    );
    let round = "round-end-owed:worker.impl.demo.20:2";
    assert_ne!(
        first.active[round].event_id,
        reopened.active[round].event_id
    );
    let mut seat = state_example("state/doc.state.seat.v2.examples/ok/v3-worker-bound.json");
    seat["parts"] = row["workers"][0]["worker"].clone();
    seat["task"] = json!({"repo":"demo","issue":20});
    seat["binding"]["number"] = json!(2);
    assert!(schema::accepts("doc.state.seat.v2", &seat));
    state.doc_update(worker, seat, seat_rev).await.unwrap();
    let repaired = pair.checked_tick(&mut running, "repair").await;
    assert_eq!(reopened.active, repaired.active);
    assert_eq!(pair.kinds().len(), 3);
    state
        .doc_create("doc.state.task.demo.44", json!({}))
        .await
        .unwrap();
    row["priority"] = json!(false);
    row["state"]["for"] = json!("review");
    let task_rev = state.doc_update(task, row.clone(), task_rev).await.unwrap();
    assert!(
        pair.checked_tick(&mut running, "resolved")
            .await
            .active
            .is_empty()
    );
    // The host alone cannot establish idle activity when the seat that
    // could supply its running turn is unreadable.
    row["priority"] = json!(true);
    state.doc_update(task, row, task_rev).await.unwrap();
    let raw = "doc.state.seat.impl_a";
    let broken = state.doc_create(raw, json!({})).await.unwrap();
    assert!(
        pair.checked_tick(&mut running, "no-turn-evidence")
            .await
            .active
            .is_empty()
    );
    state.doc_delete(raw, broken).await.unwrap();
    assert_eq!(
        pair.checked_tick(&mut running, "idle").await.active.len(),
        1
    );
    running.stop().await.unwrap();
}

async fn seat_wait_survives_repair(suffix: &str, row: Value, kind: &str) {
    let pair = Pair::new().await;
    pair.mem
        .connect("rules")
        .doc_update(
            "doc.rules.rules",
            json!({
                "stall_limits":{"controller_inbox_overdue":"15m","not_run_wait":"15m"}
            }),
            pair.rules,
        )
        .await
        .unwrap();
    let state = pair.mem.connect("state");
    let key = format!("doc.state.seat.{suffix}");
    assert!(schema::accepts("doc.state.seat.v2", &row));
    let rev = state.doc_create(&key, row.clone()).await.unwrap();
    let mut running = pair.start().await;
    let first = pair.checked_tick(&mut running, "waiting").await;
    assert_eq!(pair.kinds(), [kind]);
    let bad = state.doc_update(&key, json!({}), rev).await.unwrap();
    let unknown = pair.checked_tick(&mut running, "unknown").await;
    assert_eq!(unknown.active, first.active, "{suffix}");
    state.doc_update(&key, row, bad).await.unwrap();
    let repaired = pair.checked_tick(&mut running, "repaired").await;
    assert_eq!(repaired.active, first.active);
    assert_eq!(pair.kinds(), [kind]);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn unread_control_inbox_survives_corruption_and_repair() {
    let mut row =
        state_example("state/doc.state.seat.v2.examples/ok/v3-control-seat-with-topics.json");
    row["state"] = json!("waiting");
    row["waits"] = json!({"on":"seat","since":"20261220T110000Z"});
    seat_wait_survives_repair("control.designer", row, "unread_inbox").await;
}

#[tokio::test]
async fn both_legacy_seat_spellings_preserve_build_waits() {
    let mut row = state_example("state/doc.state.seat.v2.examples/ok/waits-build-not-run.json");
    row["seat"] = json!("impl_a");
    for suffix in ["impl_5fa", "impl_a"] {
        seat_wait_survives_repair(suffix, row.clone(), "not_run_wait").await;
    }
}

#[tokio::test]
async fn round_fallback_does_not_switch_workers_during_seat_repair() {
    let pair = Pair::new().await;
    pair.mem
        .connect("rules")
        .doc_update(
            "doc.rules.rules",
            json!({"stall_limits":{"round_end_owed":"15m"}}),
            pair.rules,
        )
        .await
        .unwrap();
    let state = pair.mem.connect("state");
    state
        .doc_create(
            "doc.state.task.demo.20",
            json!({
                "repo":"demo","issue":20,
                "state":{"name":"WAITING","for":"push","since":"20261220T110000Z","place":3},
                "folded":{"place":3,"id":"t3"}
            }),
        )
        .await
        .unwrap();
    let mut seat = state_example("state/doc.state.seat.v2.examples/ok/v3-worker-bound.json");
    seat["parts"]["repo"] = json!("demo");
    seat["parts"]["issue"] = json!(20);
    seat["task"] = json!({"repo":"demo","issue":20});
    let key = "doc.state.seat.worker.impl.demo.20";
    let rev = state.doc_create(key, seat.clone()).await.unwrap();
    let mut reviewer = seat.clone();
    reviewer["parts"]["role"] = json!("review");
    reviewer["role"] = json!("reviewer");
    assert!(schema::accepts("doc.state.seat.v2", &reviewer));
    let review_key = "doc.state.seat.worker.review.demo.20";
    // A later candidate cannot displace the first worker.
    let broken = state.doc_create(review_key, json!({})).await.unwrap();
    let mut running = pair.start().await;
    let first = pair.checked_tick(&mut running, "impl").await;
    state
        .doc_update(review_key, reviewer, broken)
        .await
        .unwrap();
    assert!(
        first
            .active
            .contains_key("round-end-owed:worker.impl.demo.20:2")
    );
    let bad = state.doc_update(key, json!({}), rev).await.unwrap();
    let during = pair.checked_tick(&mut running, "missing").await;
    assert_eq!(during.active, first.active);
    pair.mem.cut("newest:doc.state.seat.", 0);
    let unreadable = pair.checked_tick(&mut running, "unreadable").await;
    assert_eq!(unreadable.active, first.active);
    state.doc_update(key, seat, bad).await.unwrap();
    let after = pair.checked_tick(&mut running, "restored").await;
    assert_eq!(after.active, first.active);
    assert_eq!(pair.kinds(), ["round_end_owed"]);
    running.stop().await.unwrap();
}

/// A tester's row with twelve runs that wait beside three free places since noon.
fn idle_tester() -> Value {
    json!({
        "host": "host-b", "used": 1, "waiting": 12,
        "idle_since": "20261220T120000Z", "queue_stall_seconds": 180,
        "in_force": {
            "figures": {"slots": 4}, "pool_bytes": null, "since": "20261220T090000Z",
            "rules_revision": null, "set": {}
        },
        "refused": null, "unknown": []
    })
}

const TESTER: &str = "doc.tester.resources.host-b";

impl Pair {
    /// The tester writes `row`, over what it wrote before.
    async fn tester_writes(&self, row: Value) {
        let hub = self.mem.connect("tester");
        match hub.doc_get(TESTER).await.unwrap() {
            Some(doc) => hub.doc_update(TESTER, row, doc.revision).await,
            None => hub.doc_create(TESTER, row).await,
        }
        .unwrap();
    }

    fn idle_queues(&self) -> Vec<Value> {
        let events = published(&self.mem).into_iter().map(|(_, body)| body);
        events.filter(|b| b["kind"] == "test_queue_idle").collect()
    }
}

#[tokio::test]
async fn an_idle_test_queue_is_reported_once_at_the_limit_and_again_after_a_step_start() {
    let pair = Pair::new().await;
    let mut running = pair.start().await;
    pair.tester_writes(idle_tester()).await;
    pair.clock.advance(TimeDelta::seconds(179));
    pair.checked_tick(&mut running, "before").await;
    assert!(pair.idle_queues().is_empty());

    pair.clock.advance(TimeDelta::seconds(1));
    pair.checked_tick(&mut running, "at").await;
    let first = json!({
        "key": "test-queue-idle:host-b:20261220T120000Z",
        "kind": "test_queue_idle", "host": "host-b", "waiting": 12, "free": 3,
        "since": "20261220T120000Z",
        "limit": {"name": "queue_stall_seconds", "seconds": 180}
    });
    assert_eq!(pair.idle_queues(), std::slice::from_ref(&first));
    let stored = pair.mem.stored();
    let event = stored
        .iter()
        .filter(|m| m.subject == "evt.watcher.stall")
        .map(|m| m.decode().unwrap())
        .find(|m| m.body == first)
        .unwrap();
    assert_eq!(event.env.v, 10);

    // Other figures of the same wait, a tester that drains and a restart add no event.
    let mut row = idle_tester();
    row["waiting"] = json!(13);
    row["draining"] = json!(true);
    pair.tester_writes(row.clone()).await;
    pair.clock.advance(TimeDelta::seconds(60));
    pair.checked_tick(&mut running, "same").await;
    running.stop().await.unwrap();
    let mut running = pair.start().await;
    pair.checked_tick(&mut running, "restarted").await;
    assert_eq!(pair.idle_queues().len(), 1);

    // A step start counts the time anew.
    row["idle_since"] = json!(utc_stamp(pair.clock.now()));
    pair.tester_writes(row.clone()).await;
    pair.clock.advance(TimeDelta::seconds(179));
    let ledger = pair.checked_tick(&mut running, "started").await;
    assert!(!ledger.active.keys().any(|k| k.starts_with("test-queue-")));
    assert_eq!(pair.idle_queues().len(), 1);
    pair.clock.advance(TimeDelta::seconds(1));
    pair.checked_tick(&mut running, "again").await;
    assert_eq!(pair.idle_queues().len(), 2);
    assert_eq!(pair.idle_queues()[1]["since"], row["idle_since"]);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_raised_limit_or_other_counts_give_no_second_report_of_one_idle_wait() {
    let pair = Pair::new().await;
    let mut running = pair.start().await;
    let key = "test-queue-idle:host-b:20261220T120000Z";
    pair.tester_writes(idle_tester()).await;
    pair.clock.advance(TimeDelta::seconds(180));
    pair.checked_tick(&mut running, "at-180").await;
    assert_eq!(pair.idle_queues().len(), 1);

    let mut raised = idle_tester();
    raised["queue_stall_seconds"] = json!(300);
    // The ordinary places are full and an extra one is free: the tester keeps the time.
    let mut full = raised.clone();
    full["used"] = json!(4);
    let mut no_used = raised.clone();
    no_used.as_object_mut().unwrap().remove("used");
    let mut no_slots = raised.clone();
    no_slots["in_force"]["figures"] = json!({});
    for (id, row) in [
        ("at-240", &raised),
        ("at-300", &raised),
        ("at-360", &full),
        ("at-420", &raised),
        ("at-480", &no_used),
        ("at-540", &no_slots),
        ("at-600", &raised),
    ] {
        pair.tester_writes(row.clone()).await;
        pair.clock.advance(TimeDelta::seconds(60));
        let ledger = pair.checked_tick(&mut running, id).await;
        assert!(ledger.active.contains_key(key), "{id}");
        assert_eq!(pair.idle_queues().len(), 1, "{id}");
    }

    raised["queue_stall_seconds"] = json!(0);
    pair.tester_writes(raised).await;
    let ledger = pair.checked_tick(&mut running, "off").await;
    assert!(!ledger.active.contains_key(key));
    running.stop().await.unwrap();
}

#[tokio::test]
async fn an_unreadable_tester_row_keeps_its_incident_and_an_empty_queue_ends_it() {
    let pair = Pair::new().await;
    let mut running = pair.start().await;
    let key = "test-queue-idle:host-b:20261220T120000Z";
    pair.tester_writes(idle_tester()).await;
    pair.clock.advance(TimeDelta::seconds(180));
    let ledger = pair.checked_tick(&mut running, "idle").await;
    assert!(ledger.active.contains_key(key));

    pair.tester_writes(json!({"host": "host-b"})).await;
    let ledger = pair.checked_tick(&mut running, "bad").await;
    assert!(ledger.active.contains_key(key));
    let watcher = pair.mem.connect("watcher");
    let checks = health_checks(&watcher).await;
    assert!(checks.iter().any(|c| c.line().contains(TESTER)));

    pair.tester_writes(idle_tester()).await;
    pair.mem.cut("newest:doc.tester.resources.", 0);
    let ledger = pair.checked_tick(&mut running, "unavailable").await;
    assert!(ledger.active.contains_key(key));
    pair.checked_tick(&mut running, "repaired").await;
    assert_eq!(pair.idle_queues().len(), 1);

    let mut row = idle_tester();
    row["waiting"] = json!(0);
    row.as_object_mut().unwrap().remove("idle_since");
    pair.tester_writes(row).await;
    let ledger = pair.checked_tick(&mut running, "drained").await;
    assert!(!ledger.active.contains_key(key));
    assert_eq!(pair.idle_queues().len(), 1);
    running.stop().await.unwrap();
}

#[test]
fn an_idle_test_queue_needs_a_limit_a_waiting_run_and_a_free_place() {
    let check = |change: &dyn Fn(&mut Value)| {
        let mut row = idle_tester();
        change(&mut row);
        assert!(schema::accepts("doc.tester.resources.v1", &row), "{row}");
        crate::test_queue::check(&[row], t("20261220T120300Z"))
    };
    let without = |name: &'static str| {
        check(&move |row: &mut Value| {
            row.as_object_mut().unwrap().remove(name);
        })
    };
    assert_eq!(check(&|_| {}).len(), 1);
    // The schema's integers can be written as 180.0.
    let stalls = check(&|row| row["queue_stall_seconds"] = json!(180.0));
    assert_eq!(stalls[0].body["limit"]["seconds"], 180);
    assert!(schema::accepts("evt.watcher.stall.v10", &stalls[0].body));

    for name in ["idle_since", "queue_stall_seconds", "waiting", "used"] {
        assert!(without(name).is_empty(), "{name}");
    }
    assert!(check(&|row| row["queue_stall_seconds"] = json!(0)).is_empty());
    assert!(check(&|row| row["queue_stall_seconds"] = json!(181)).is_empty());
    assert!(check(&|row| row["waiting"] = json!(0)).is_empty());
    for used in [4, 5] {
        assert!(check(&|row| row["used"] = json!(used)).is_empty(), "{used}");
    }
    assert!(check(&|row| row["in_force"] = Value::Null).is_empty());
}
