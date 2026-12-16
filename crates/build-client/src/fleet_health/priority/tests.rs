use std::time::Duration;

use super::super::evaluate;
use super::*;
use hgl_ai_proto::{
    BridgeInstance, Family, Role, Runtime, SeatActivity, SeatHeld, SeatTurn, utc_stamp,
};

fn now() -> DateTime<Utc> {
    parse_stamp("20261209T120000Z").unwrap()
}

fn ago(mins: i64, secs: i64) -> DateTime<Utc> {
    now() - TimeDelta::minutes(mins) - TimeDelta::seconds(secs)
}

fn seat(name: &str) -> Seat {
    Seat::new(name).unwrap()
}

fn task(issue: u64) -> TaskKey {
    TaskKey {
        repo: "hgl_spec".into(),
        issue,
    }
}

/// A served seat whose host has observed it since two hours ago.
fn record(name: &str, last: Option<DateTime<Utc>>) -> SeatRecord {
    SeatRecord {
        seat: seat(name),
        role: Role::Implementor,
        runtime: Runtime::Claude,
        family: Family::Claude,
        profile: None,
        model: "test-model".into(),
        effort: None,
        turn: None,
        held: None,
        activity: Some(SeatActivity {
            observed_since: utc_stamp(ago(120, 0)),
            last_turn_ended_at: last.map(utc_stamp),
        }),
    }
}

fn host(name: &str, at: DateTime<Utc>, seats: Vec<SeatRecord>) -> HostRecord {
    HostRecord {
        host: name.into(),
        bridge: Some(BridgeInstance {
            running_version: String::new(),
            running_commit: None,
            started_at: String::new(),
            id: format!("{name}.1"),
            pid: 42,
            upgrading: false,
            draining_since: None,
        }),
        seats,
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

fn assignment(name: &str, issue: u64, assigned_at: DateTime<Utc>) -> PriorityAssignment {
    PriorityAssignment {
        task: task(issue),
        seat: seat(name),
        priority: "label priority".into(),
        assignment: "note #7".into(),
        assigned_at,
        hold: None,
        waits: Vec::new(),
    }
}

fn run(bridges: Vec<HostRecord>, priority: Vec<PriorityAssignment>) -> Vec<Finding> {
    let snapshot = Snapshot {
        bridges,
        priority,
        ..Snapshot::default()
    };
    // No bridge inventory: only the priority check speaks.
    evaluate(
        &Fleet::default(),
        Duration::from_secs(3600),
        &snapshot,
        now(),
    )
}

fn idle_since(findings: &[Finding]) -> Vec<(String, DateTime<Utc>)> {
    findings
        .iter()
        .filter_map(|f| match f {
            Finding::IdlePrioritySeat {
                seat, idle_since, ..
            } => Some((seat.to_string(), *idle_since)),
            _ => None,
        })
        .collect()
}

#[test]
fn the_threshold_is_inclusive_and_one_second_short_is_healthy() {
    let at_n = run(
        vec![host("h", now(), vec![record("w1", Some(ago(30, 0)))])],
        vec![assignment("w1", 365, ago(90, 0))],
    );
    assert_eq!(at_n.len(), 1, "{at_n:?}");
    let Finding::IdlePrioritySeat {
        incident,
        host: on,
        last_turn_ended_at,
        elapsed_secs,
        threshold_secs,
        ..
    } = &at_n[0]
    else {
        panic!("{at_n:?}")
    };
    assert_eq!(incident, "assigned-idle:w1:hgl_spec#365:note #7");
    assert_eq!(on, "h");
    assert_eq!(*last_turn_ended_at, Some(ago(30, 0)));
    assert_eq!((*elapsed_secs, *threshold_secs), (1800, 1800));
    assert!(
        run(
            vec![host("h", now(), vec![record("w1", Some(ago(29, 59)))])],
            vec![assignment("w1", 365, ago(90, 0))],
        )
        .is_empty()
    );
}

#[test]
fn the_clock_starts_at_the_later_of_assignment_and_last_turn() {
    // A turn long before a fresh assignment does not make the seat idle.
    let fresh = vec![assignment("w1", 365, ago(10, 0))];
    assert!(
        run(
            vec![host("h", now(), vec![record("w1", Some(ago(100, 0)))])],
            fresh
        )
        .is_empty()
    );
    // No turn since a continuously observed assignment: idle since the assignment.
    let never = run(
        vec![host("h", now(), vec![record("w1", None)])],
        vec![assignment("w1", 365, ago(31, 0))],
    );
    assert_eq!(idle_since(&never), vec![("w1".into(), ago(31, 0))]);
    let Finding::IdlePrioritySeat {
        last_turn_ended_at, ..
    } = &never[0]
    else {
        panic!()
    };
    assert_eq!(*last_turn_ended_at, None);
}

#[test]
fn a_running_long_turn_suppresses_idle() {
    let mut busy = record("w1", Some(ago(300, 0)));
    busy.turn = Some(SeatTurn {
        handoff_seq: None,
        notes_stream: None,
        through: Some(9),
        task: Some(task(365)),
        review: false,
        started_at: utc_stamp(ago(240, 0)),
        runbook: None,
    });
    assert!(
        run(
            vec![host("h", now(), vec![busy])],
            vec![assignment("w1", 365, ago(400, 0))]
        )
        .is_empty()
    );
}

#[test]
fn a_fresh_heartbeat_alone_does_not_reset_the_clock() {
    // The host beat a second ago; the seat's last turn is still 45 minutes old.
    let found = run(
        vec![host(
            "h",
            now() - TimeDelta::seconds(1),
            vec![record("w1", Some(ago(45, 0)))],
        )],
        vec![assignment("w1", 365, ago(90, 0))],
    );
    assert_eq!(idle_since(&found), vec![("w1".into(), ago(45, 0))]);
}

#[test]
fn stale_heartbeats_are_not_evidence_and_unserved_seats_are_left_to_coverage() {
    // Only a stale record serves the seat: the bridge-coverage finding owns it.
    assert!(
        run(
            vec![host("old", ago(6, 0), vec![record("w1", Some(ago(60, 0)))])],
            vec![assignment("w1", 365, ago(90, 0))],
        )
        .is_empty()
    );
    // A stale record's newer turn does not clear what the serving record shows.
    let found = run(
        vec![
            host("old", ago(6, 0), vec![record("w1", Some(ago(7, 0)))]),
            host("new", now(), vec![record("w1", Some(ago(40, 0)))]),
        ],
        vec![assignment("w1", 365, ago(90, 0))],
    );
    assert_eq!(idle_since(&found), vec![("w1".into(), ago(40, 0))]);
    // A seat no bridge advertises is not judged here either.
    assert!(
        run(
            vec![host("h", now(), vec![])],
            vec![assignment("w1", 365, ago(90, 0))]
        )
        .is_empty()
    );
}

#[test]
fn a_covering_hold_suppresses_the_exception() {
    let mut held = record("w1", Some(ago(60, 0)));
    held.held = Some(SeatHeld {
        id: Some(3),
        reason: "maintenance".into(),
        queued: 1,
    });
    assert!(
        run(
            vec![host("h", now(), vec![held])],
            vec![assignment("w1", 365, ago(90, 0))]
        )
        .is_empty()
    );
    let mut on_state = assignment("w1", 365, ago(90, 0));
    on_state.hold = Some("#4 every seat: deploy (by controller at 20261209T110000Z)".into());
    assert!(
        run(
            vec![host("h", now(), vec![record("w1", Some(ago(60, 0)))])],
            vec![on_state]
        )
        .is_empty()
    );
}

#[test]
fn seats_are_judged_independently() {
    let found = run(
        vec![host(
            "h",
            now(),
            vec![
                record("w1", Some(ago(45, 0))),
                record("w2", Some(ago(5, 0))),
                record("w3", Some(ago(31, 0))),
            ],
        )],
        vec![
            assignment("w1", 365, ago(90, 0)),
            assignment("w2", 366, ago(90, 0)),
            assignment("w3", 367, ago(90, 0)),
        ],
    );
    assert_eq!(
        idle_since(&found),
        vec![("w1".into(), ago(45, 0)), ("w3".into(), ago(31, 0))]
    );
}

#[test]
fn activity_clears_and_a_recurrence_reports_again() {
    let a = || vec![assignment("w1", 365, ago(300, 0))];
    let first = run(
        vec![host("h", now(), vec![record("w1", Some(ago(200, 0)))])],
        a(),
    );
    assert_eq!(idle_since(&first), vec![("w1".into(), ago(200, 0))]);
    // A turn ended ten minutes ago: clear.
    assert!(
        run(
            vec![host("h", now(), vec![record("w1", Some(ago(10, 0)))])],
            a()
        )
        .is_empty()
    );
    // Idle again: the same seat and assignment, idle from the later turn.
    let again = run(
        vec![host("h", now(), vec![record("w1", Some(ago(35, 0)))])],
        a(),
    );
    assert_eq!(idle_since(&again), vec![("w1".into(), ago(35, 0))]);
    let key = |f: &[Finding]| match &f[0] {
        Finding::IdlePrioritySeat { incident, .. } => incident.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(key(&first), key(&again));
}

#[test]
fn a_reassignment_is_another_incident() {
    let mut moved = assignment("w2", 365, ago(40, 0));
    moved.assignment = "note #12".into();
    let found = run(
        vec![host(
            "h",
            now(),
            vec![record("w1", Some(ago(100, 0))), record("w2", None)],
        )],
        vec![moved],
    );
    assert_eq!(found.len(), 1);
    let Finding::IdlePrioritySeat { incident, .. } = &found[0] else {
        panic!("{found:?}")
    };
    assert_eq!(incident, "assigned-idle:w2:hgl_spec#365:note #12");
    // The subscriber's key (hgl-ai#1423) is the same incident, also when only the
    // evidence is missing.
    assert_eq!(found[0].incident_key(), *incident);
    let mut old = record("w2", None);
    old.activity = None;
    let mut unknown = assignment("w2", 365, ago(40, 0));
    unknown.assignment = "note #12".into();
    let found = run(vec![host("h", now(), vec![old])], vec![unknown]);
    assert!(
        matches!(&found[..], [Finding::PriorityActivityUnknown { .. }]),
        "{found:?}"
    );
    assert_eq!(found[0].incident_key(), *incident);
    let gap = Finding::PriorityEvidenceUnavailable {
        reference: "hgl_spec#366".into(),
        detail: "could not read the parent issue".into(),
    };
    assert_eq!(gap.incident_key(), "priority-evidence:hgl_spec#366");
}

#[test]
fn missing_evidence_is_reported_once_the_threshold_could_have_passed() {
    let mut old = record("w1", None);
    old.activity = None;
    let found = run(
        vec![host("h", now(), vec![old.clone()])],
        vec![assignment("w1", 365, ago(30, 0))],
    );
    assert!(
        matches!(&found[..], [Finding::PriorityActivityUnknown { elapsed_secs: 1800, reason, .. }]
            if reason.contains("does not advertise")),
        "{found:?}"
    );
    assert!(
        run(
            vec![host("h", now(), vec![old])],
            vec![assignment("w1", 365, ago(29, 0))]
        )
        .is_empty()
    );
    // Observation that began after the assignment, with no turn since: not known idle.
    let mut late = record("w1", None);
    late.activity = Some(SeatActivity {
        observed_since: utc_stamp(ago(20, 0)),
        last_turn_ended_at: None,
    });
    let found = run(
        vec![host("h", now(), vec![late])],
        vec![assignment("w1", 365, ago(60, 0))],
    );
    assert!(
        matches!(&found[..], [Finding::PriorityActivityUnknown { reason, .. }]
            if reason.contains("only since 20261209T114000Z")),
        "{found:?}"
    );
}

#[test]
fn timestamps_ahead_of_the_clock_are_not_idle() {
    assert!(
        run(
            vec![host(
                "h",
                now(),
                vec![record("w1", Some(now() + TimeDelta::minutes(5)))]
            )],
            vec![assignment("w1", 365, ago(90, 0))],
        )
        .is_empty()
    );
}

#[test]
fn gaps_are_reported_and_text_is_bounded() {
    let mut a = assignment("w1", 365, ago(90, 0));
    a.priority = format!("sequence p1 ({})", "x\n".repeat(200));
    a.waits = vec!["owner question q-1 open on hgl_spec#365".into()];
    let snapshot = Snapshot {
        bridges: vec![host("h", now(), vec![record("w1", Some(ago(45, 0)))])],
        priority: vec![a],
        priority_gaps: vec![EvidenceGap {
            reference: "hgl_spec#366".into(),
            detail: "could not read the parent issue".into(),
        }],
        ..Snapshot::default()
    };
    let found = evaluate(
        &Fleet::default(),
        Duration::from_secs(3600),
        &snapshot,
        now(),
    );
    assert_eq!(found.len(), 2);
    assert_eq!(
        found[0].to_string(),
        "owner-priority evidence unavailable at hgl_spec#366: could not read the parent issue"
    );
    let text = found[1].to_string();
    assert!(!text.contains('\n'), "{text}");
    assert!(
        text.contains("waits: owner question q-1 open on hgl_spec#365"),
        "{text}"
    );
    let json = serde_json::to_value(&found[1]).unwrap();
    assert_eq!(json["kind"], "idle_priority_seat");
    assert_eq!(json["task"]["issue"], 365);
}
