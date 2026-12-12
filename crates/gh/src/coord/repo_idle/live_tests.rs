use super::*;
use crate::forge::{IssueRef, intake::UnassignedIssue};
use crate::live_tests::{bus, hub};
use hgl_ai_bus::ScriptedClock;
use hgl_ai_proto::{CAP_VERSION, HostRecord, STREAM_NOTES};
use serde_json::json;

struct Issues;

impl Inventory for Issues {
    async fn unassigned(&self, _: &str) -> Result<Vec<UnassignedIssue>> {
        Ok(vec![
            UnassignedIssue {
                number: 7,
                labels: vec![],
            },
            UnassignedIssue {
                number: 8,
                labels: vec!["blocked".into()],
            },
            UnassignedIssue {
                number: 9,
                labels: vec!["ready".into()],
            },
            UnassignedIssue {
                number: 10,
                labels: vec!["complexity:complex".into(), "risk:ordinary".into()],
            },
        ])
    }
    async fn pending_dependencies(&self, _: &str, number: u64) -> Result<Vec<IssueRef>> {
        Ok(if number == 8 {
            vec![IssueRef::new("org/spec", 23)]
        } else {
            vec![]
        })
    }
}

fn observations(alpha: usize, beta: usize) -> (Snapshot, crate::cap::Work) {
    let mut snapshot = Snapshot::default();
    for (name, cap, count) in [("alpha", 1, alpha), ("beta", 3, beta)] {
        snapshot.repos.insert(
            name.into(),
            hgl_ai_proto::capacity::Row {
                cap: Some(cap),
                count,
                tasks: (1..=count as u64).collect(),
                ..Default::default()
            },
        );
    }
    (snapshot, crate::cap::Work::default())
}

async fn notes(bus: &Bus, seat: &Seat) -> Vec<Note> {
    bus.history(STREAM_NOTES, &seat.subject(), DateTime::UNIX_EPOCH, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|m| serde_json::from_slice(&m.payload).unwrap())
        .collect()
}

#[tokio::test]
async fn repo_caps_blockers_skipped_seats_acknowledgement_and_recurrence() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let mut s = crate::testutil::settings();
    s.controller = Seat::new("lead").unwrap();
    s.open_pr_caps = [("alpha".into(), 1), ("beta".into(), 3)].into();
    s.idle_intake_minutes = 10u32.try_into().unwrap();
    let ids = [
        "available",
        "held",
        "family",
        "elsewhere",
        "busy",
        "excluded",
    ];
    let mut records: Vec<_> = ids.iter().map(|id| json!({"seat":id,"role":"implementor","runtime":"codex","family":"gpt","model":"test"})).collect();
    records[4]["turn"] = json!({"task":{"repo":"beta","issue":9},"started_at":"20260401T080000Z"});
    let host: HostRecord = serde_json::from_value(json!({"host":"test","seats":records,"memcap_gb":10,"work_root_free_gb":20,"updated_at":"20260401T080000Z"})).unwrap();
    bus.host_put(&host).await.unwrap();
    s.implementor_pool.seats = ids.map(|id| Seat::new(id).unwrap()).into();
    s.implementor_pool
        .exclude
        .push(Seat::new("excluded").unwrap());
    s.intake_seats.insert(
        "beta".into(),
        ids[..3].iter().map(|id| Seat::new(*id).unwrap()).collect(),
    );
    bus.state_put("dispatch.hold", &json!({"holds":[{"id":12,"seats":["held"],"reason":"maintenance","by":"lead","at":"20260401T080000Z"}]}).to_string()).await.unwrap();
    bus.caps_set(&serde_json::from_value(json!({"v":CAP_VERSION,"role":"implementor","seat":"family","family":"kimi","complexity":"any","risk":"any"})).unwrap(),"test", None).await.unwrap();
    bus.thread_put("q-00112233",&json!({"id":"q-00112233","kind":"question","state":"open","issue":"BETA#8","title":"design","seat":"family","seq":1,"created_at":"20260401T080000Z","updated_at":"20260401T080000Z"}),0).await.unwrap();
    let start = hgl_ai_proto::parse_stamp("20260401T080000Z")
        .unwrap()
        .timestamp();
    let clock = ScriptedClock::new(start);
    let cadence = Duration::from_secs(300);
    let tick = async |minute: i64, alpha, beta| {
        clock.set(start + minute * 60);
        round(
            &bus,
            &s,
            Some(&observations(alpha, beta)),
            &clock,
            cadence,
            |_| Ok(Issues),
        )
        .await
        .unwrap();
    };
    let operator = Seat::new("operator").unwrap();
    tick(0, 1, 0).await;
    tick(9, 1, 0).await;
    assert!(notes(&bus, &s.controller).await.is_empty());
    tick(10, 1, 0).await;
    let initial = notes(&bus, &s.controller).await;
    assert_eq!(initial.len(), 1);
    let body = &initial[0].body;
    for expected in [
        "beta#7: eligible (unlabelled)",
        "beta#8: label blocked, needs org/spec#23, owner question q-00112233",
        "held: dispatch hold #12",
        "family: requires family kimi",
        "elsewhere: ineligible for beta",
        "beta#10: no free seat meets complexity/risk",
        "available: free (gpt), complexity/risk excludes #10",
    ] {
        assert!(body.contains(expected), "{expected} missing from {body}");
    }
    for absent in ["alpha#", "beta#9:", "busy:", "excluded:"] {
        assert!(!body.contains(absent));
    }

    // A crash after publishing but before committing the controller-delivery flag.
    let (entry, rev) = bus.state_last("idle-intake.beta").await.unwrap();
    let mut cursor: Cursor = serde_json::from_str(&entry.unwrap().value).unwrap();
    cursor.active.as_mut().unwrap().stage = Stage::SendingController;
    cursor.save(&bus, "idle-intake.beta", rev).await.unwrap();
    tick(11, 1, 0).await;
    assert_eq!(notes(&bus, &s.controller).await.len(), 1);
    tick(19, 1, 0).await;
    assert!(notes(&bus, &operator).await.is_empty());
    // An old acknowledgement cannot silence this incident.
    bus.state_put("idle-intake-ack.beta", "0").await.unwrap();
    tick(20, 1, 0).await;
    assert_eq!(notes(&bus, &operator).await.len(), 1);
    tick(29, 1, 0).await;
    tick(30, 1, 0).await;
    tick(31, 1, 0).await;
    assert_eq!(notes(&bus, &operator).await.len(), 1);
    tick(32, 1, 3).await;
    tick(33, 1, 0).await;
    tick(43, 1, 0).await;
    let second = notes(&bus, &s.controller).await;
    assert_eq!(second.len(), 2);
    let token = second[1].body.split_whitespace().last().unwrap();
    assert_ne!(token, initial[0].body.split_whitespace().last().unwrap());
    bus.state_put("idle-intake-ack.beta", token).await.unwrap();
    tick(53, 0, 0).await;
    tick(63, 0, 0).await;
    assert_eq!(notes(&bus, &operator).await.len(), 1);
    assert!(
        notes(&bus, &s.controller)
            .await
            .last()
            .unwrap()
            .body
            .contains("alpha#7")
    );
}

#[tokio::test]
async fn capacity_round_includes_pending_assignments_recovers_and_drops_incomplete_lists() {
    use crate::forge::{RateLimit, RepoRound, Round};
    let Some(hub) = hub() else {
        return;
    };
    let bus = bus(&hub).await;
    let mut settings = crate::testutil::settings();
    let worker = Seat::new("worker").unwrap();
    settings.implementor_pool.seats.push(worker.clone());
    settings.open_pr_caps.insert("demo".into(), 1);
    let gh = crate::exec::fake::FakeGh::default().on("pulls?state=open", "[]");
    let forge = crate::forge::by_repo(&gh, &settings, &bus);
    let cadence = Duration::from_secs(60);
    let mut history = crate::cap::History::default();
    let mut round = Round {
        repos: vec![RepoRound {
            repo: "demo".into(),
            complete: true,
            pulls: Some(vec![]),
            ..Default::default()
        }],
        missing: vec![],
        allowance: RateLimit::unmetered(),
    };
    let mut note = Note::new(settings.controller.clone(), worker, Kind::Assign, "work");
    note.repo = Some("demo".into());
    note.issue = 99;
    bus.send(&note).await.unwrap();
    for _ in 0..2 {
        let (snapshot, _) = history
            .publish(&forge, &bus, &settings, &round, cadence)
            .await
            .unwrap();
        assert_eq!(snapshot.repos["demo"].tasks, [99]);
        let (read, work) = crate::cap::refresh(&forge, &bus, &settings, &[], "demo")
            .await
            .unwrap();
        assert_eq!(work.pending.len(), 1);
        assert!(!read.repos["demo"].available());
        history = crate::cap::History::default();
    }
    note.kind = Kind::Closed;
    bus.send(&note).await.unwrap();
    let (read, _) = crate::cap::refresh(&forge, &bus, &settings, &[], "demo")
        .await
        .unwrap();
    assert!(read.repos["demo"].available());
    round.repos[0].complete = false;
    let (incomplete, _) = history
        .publish(&forge, &bus, &settings, &round, cadence)
        .await
        .unwrap();
    assert!(crate::cap::check_limit(&settings, &incomplete, "demo").is_err());
}
