use hgl_ai_proto::dispatch_hold::Hold;
use hgl_ai_proto::{BridgeInstance, Family, Role, Runtime, SeatRecord};
use serde_json::json;

use super::*;
use crate::testutil::settings;

fn tree(seat: &str, issue: u64, handoff: Option<u64>) -> TreeRecord {
    serde_json::from_value(json!({
        "host": "host-a", "seat": seat, "task": {"repo": "hgl_spec", "issue": issue},
        "path": "/scratch", "branch": "codex/q365", "created_at": "20261209T100000Z",
        "seq": 5, "handoff_seq": handoff,
    }))
    .unwrap()
}

fn parent(issue: u64, state: &str, labels: &[&str]) -> IssueSummary {
    IssueSummary {
        number: issue,
        title: Some("Priority: a word in the title is not a priority".into()),
        state: state.into(),
        is_pull_request: false,
        labels: labels.iter().map(|l| l.to_string()).collect(),
        body: None,
        author: None,
        created_at: None,
    }
}

fn records(parent: IssueSummary) -> TaskRecords {
    TaskRecords {
        parent: Some(parent),
        ..TaskRecords::default()
    }
}

fn host(name: &str, seat: &str) -> HostRecord {
    HostRecord {
        host: name.into(),
        bridge: Some(BridgeInstance {
            running_version: String::new(),
            running_commit: None,
            started_at: String::new(),
            id: format!("{name}.1"),
            pid: 1,
            upgrading: false,
            draining_since: None,
        }),
        seats: vec![SeatRecord {
            profile: None,
            seat: Seat::new(seat).unwrap(),
            role: Role::Implementor,
            runtime: Runtime::Claude,
            family: Family::Claude,
            model: "m".into(),
            effort: None,
            turn: None,
            held: None,
            activity: None,
        }],
        updated_at: "20261209T120000Z".into(),
        policy: Default::default(),
        power: Default::default(),
        memcap_gb: 1,
        work_root_free_gb: 1,
        min_free_gb: None,
        free_measured: true,
        accounts_capable: true,
        seat_builds: None,
    }
}

fn question(issue: &str, state: &str) -> Thread {
    serde_json::from_value(json!({
        "id": "q-20261209-abc", "kind": "question", "title": "t", "issue": issue,
        "state": state, "seat": "w1", "created_at": "20261209T090000Z",
        "updated_at": "20261209T090000Z", "messages": [], "seq": 1,
    }))
    .unwrap()
}

struct Fixture {
    settings: Settings,
    hosts: Vec<HostRecord>,
    holds: Holds,
    threads: Vec<Thread>,
}

impl Fixture {
    fn new() -> Self {
        Fixture {
            settings: settings(),
            hosts: vec![host("host-a", "w1")],
            holds: Holds::default(),
            threads: Vec::new(),
        }
    }

    fn join(&self, tree: &TreeRecord, records: TaskRecords) -> Option<PriorityAssignment> {
        let shared = Shared {
            settings: &self.settings,
            hosts: &self.hosts,
            holds: &self.holds,
            threads: Some(&self.threads),
        };
        join(&shared, tree, records).unwrap()
    }
}

#[test]
fn the_configured_label_or_a_sequence_priority_makes_an_owner_priority() {
    let f = Fixture::new();
    let a = f
        .join(
            &tree("w1", 365, Some(9)),
            records(parent(365, "open", &["priority"])),
        )
        .unwrap();
    assert_eq!(a.priority, "label priority");
    assert_eq!(a.assignment, "note #9");
    // The legacy spelling is a read alias for one release.
    assert!(
        f.join(
            &tree("w1", 365, None),
            records(parent(365, "open", &["codex-priority"]))
        )
        .is_some()
    );
    // An unlabelled task enrolled in a sequence with an explicit priority (Spec #365).
    let mut enrolled = records(parent(365, "open", &["ready"]));
    enrolled.sequence = Some(sequence::Priority {
        level: "owner-priority".into(),
        source: "owner request hgl-ai#1463".into(),
    });
    // A tree with no recorded handoff is identified by its creation.
    let mut unsequenced = tree("w1", 365, None);
    unsequenced.seq = None;
    let a = f.join(&unsequenced, enrolled).unwrap();
    assert_eq!(
        a.priority,
        "sequence owner-priority (owner request hgl-ai#1463)"
    );
    assert_eq!(a.assignment, "tree 20261209T100000Z");
    // Without a handoff_seq the tree's own note is the handoff.
    let a = f
        .join(
            &tree("w1", 365, None),
            records(parent(365, "open", &["priority"])),
        )
        .unwrap();
    assert_eq!(a.assignment, "note #5");
}

#[test]
fn closed_deprioritized_pull_request_and_title_only_tasks_are_not_priority_assignments() {
    let f = Fixture::new();
    let t = tree("w1", 365, Some(9));
    assert!(
        f.join(&t, records(parent(365, "closed", &["priority"])))
            .is_none()
    );
    // The priority label was removed; the title still says priority.
    assert!(
        f.join(&t, records(parent(365, "open", &["ready"])))
            .is_none()
    );
    let mut pull = parent(365, "open", &["priority"]);
    pull.is_pull_request = true;
    assert!(f.join(&t, records(pull)).is_none());
    // Forge answered with another number, or has no such issue.
    assert!(
        f.join(&t, records(parent(366, "open", &["priority"])))
            .is_none()
    );
    assert!(f.join(&t, TaskRecords::default()).is_none());
}

#[test]
fn an_ended_assignment_is_a_stale_tree_until_a_later_handoff() {
    let f = Fixture::new();
    let ended = |seq| TaskRecords {
        ended: Some(EndedRecord {
            seq,
            ended_at: "20261209T110000Z".into(),
        }),
        ..records(parent(365, "open", &["priority"]))
    };
    assert!(f.join(&tree("w1", 365, Some(9)), ended(9)).is_none());
    assert!(f.join(&tree("w1", 365, None), ended(5)).is_none());
    // Assigned again after the end.
    assert!(f.join(&tree("w1", 365, Some(12)), ended(9)).is_some());
}

#[test]
fn the_assignment_time_is_the_later_of_the_tree_and_its_handoff_note() {
    let f = Fixture::new();
    let mut r = records(parent(365, "open", &["priority"]));
    r.handoff_at = Some("20261209T113000Z".into());
    let a = f.join(&tree("w1", 365, Some(9)), r).unwrap();
    assert_eq!(a.assigned_at, parse_stamp("20261209T113000Z").unwrap());
    let mut r = records(parent(365, "open", &["priority"]));
    r.handoff_at = Some("not a stamp".into());
    let a = f.join(&tree("w1", 365, Some(9)), r).unwrap();
    assert_eq!(a.assigned_at, parse_stamp("20261209T100000Z").unwrap());
    let mut broken = tree("w1", 365, Some(9));
    broken.created_at = "garbled".into();
    let shared = Shared {
        settings: &f.settings,
        hosts: &f.hosts,
        holds: &f.holds,
        threads: Some(&f.threads),
    };
    let gap = join(
        &shared,
        &broken,
        records(parent(365, "open", &["priority"])),
    )
    .unwrap_err();
    assert_eq!(gap.reference, "hgl_spec#365");
}

#[test]
fn a_hold_on_the_serving_host_is_recorded_and_one_elsewhere_is_not() {
    let mut f = Fixture::new();
    f.holds.holds.push(Hold {
        id: 4,
        host: Some("host-b".into()),
        seats: Vec::new(),
        reason: "maintenance".into(),
        by: "controller".into(),
        at: "20261209T110000Z".into(),
    });
    let t = tree("w1", 365, Some(9));
    let r = || records(parent(365, "open", &["priority"]));
    assert_eq!(f.join(&t, r()).unwrap().hold, None);
    f.holds.holds.push(Hold {
        id: 5,
        host: Some("host-a".into()),
        seats: vec![Seat::new("w1").unwrap()],
        reason: "deploy".into(),
        by: "controller".into(),
        at: "20261209T110000Z".into(),
    });
    assert_eq!(
        f.join(&t, r()).unwrap().hold.as_deref(),
        Some("#5 seats w1 on host-a: deploy (by controller at 20261209T110000Z)")
    );
}

#[test]
fn known_waits_name_owner_questions_and_usage() {
    let mut f = Fixture::new();
    f.threads = vec![
        question("hgl_spec#365", "open"),
        question("hgl_spec#366", "open"),
        question("hgl_spec#365", "answered"),
    ];
    let mut r = records(parent(365, "open", &["priority"]));
    r.usage = vec!["usage all/week exhausted until 20261209T180000Z".into()];
    let a = f.join(&tree("w1", 365, Some(9)), r).unwrap();
    assert_eq!(
        a.waits,
        vec![
            "owner question q-20261209-abc open since 20261209T090000Z".to_string(),
            "usage all/week exhausted until 20261209T180000Z".into(),
        ]
    );
    let shared = Shared {
        settings: &f.settings,
        hosts: &f.hosts,
        holds: &f.holds,
        threads: None,
    };
    let a = join(
        &shared,
        &tree("w1", 365, Some(9)),
        records(parent(365, "open", &["priority"])),
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        a.waits,
        vec!["owner questions unreadable (HGL_THREADS)".to_string()]
    );
}
