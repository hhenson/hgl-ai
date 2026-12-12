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

async fn refresh<F: crate::forge::Forge>(
    forge_for: &impl Fn(&str) -> Result<F>,
    bus: &Bus,
    settings: &Settings,
    hosts: &[HostRecord],
    repo: &str,
) -> Result<(Snapshot, crate::cap::Work)> {
    let (mut snapshot, work, releases) =
        crate::cap::observe(forge_for, bus, settings, hosts, repo).await?;
    releases.confirm(forge_for, &mut snapshot).await?;
    Ok((snapshot, work))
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
    // The recipient is outside the picker and its heartbeat is absent while folding.
    settings.implementor_pool.seats.clear();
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
        let (read, work) = refresh(&forge, &bus, &settings, &[], "demo").await.unwrap();
        assert_eq!(work.pending.len(), 1);
        assert!(!read.repos["demo"].available());
        history = crate::cap::History::default();
    }
    let mut late = note.clone();
    late.kind = Kind::Landed;
    late.branch = Some("old-branch".into());
    late.head = Some("a".repeat(40));
    late.pr = Some(88);
    bus.send(&late).await.unwrap();
    let host:HostRecord=serde_json::from_value(json!({"host":"test","seats":[{"seat":"worker","role":"implementor","runtime":"codex","family":"gpt","model":"test"}],"memcap_gb":10,"work_root_free_gb":20,"updated_at":"20260401T080000Z"})).unwrap();
    let (read, held) = refresh(&forge, &bus, &settings, &[host], "demo")
        .await
        .unwrap();
    assert_eq!(held.pending.len(), 1);
    assert_eq!(read.repos["demo"].tasks, [99]);
    note.kind = Kind::Closed;
    bus.send(&note).await.unwrap();
    let (read, _) = refresh(&forge, &bus, &settings, &[], "demo").await.unwrap();
    assert!(read.repos["demo"].available());
    round.repos[0].complete = false;
    let (incomplete, _) = history
        .publish(&forge, &bus, &settings, &round, cadence)
        .await
        .unwrap();
    assert!(crate::cap::check_limit(&settings, &incomplete, "demo").is_err());
}

#[tokio::test]
async fn a_new_tree_binds_a_pending_snapshot_task_to_an_existing_pull_once() {
    let Some(hub) = hub() else {
        return;
    };
    let bus = bus(&hub).await;
    let mut s = crate::testutil::settings();
    s.open_pr_caps.insert("demo".into(), 2);
    let head = "a".repeat(40);
    let task = json!({"repo":"demo","issue":99});
    let snap = json!({"observed":chrono::Utc::now().timestamp(),"cadence_secs":300,"through":1,
        "pending":[{"task":task,"seat":"worker","seq":1,"class":null}],
        "repos":{"demo":{"main":head,"cap":2,"count":2,"tasks":[99],"pulls":[
            {"number":7,"head":head,"branch":"work","draft":true,"ready":false,"clean":false,"exempt":false,"reason":"draft"}]}}});
    bus.state_put("caps", &snap.to_string()).await.unwrap();
    bus.tree_put(&serde_json::from_value(json!({"host":"test","seat":"worker","task":task,"seq":1,"path":"unused","branch":"work","created_at":"20260401T080000Z"})).unwrap()).await.unwrap();
    let pulls = json!([{"number":7,"head":{"sha":head,"ref":"work","repo":{"full_name":s.full("demo")}},"state":"open","draft":true}]);
    let gh = crate::exec::fake::FakeGh::default().on("pulls?state=open", &pulls.to_string());
    let (read, _) = refresh(&crate::forge::by_repo(&gh, &s, &bus), &bus, &s, &[], "demo")
        .await
        .unwrap();
    assert_eq!(read.repos["demo"].count, 1);
    assert!(read.repos["demo"].tasks.is_empty());
}

#[tokio::test]
async fn clean_capacity_requires_stable_main_and_pull_through_the_land_reads() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let mut s = crate::testutil::settings();
    s.open_pr_caps.insert("demo".into(), 1);
    let head = "a".repeat(40);
    let main = "b".repeat(40);
    let moved = "c".repeat(40);
    let task = json!({"repo":"demo","issue":99});
    bus.tree_put(
        &serde_json::from_value(json!({
            "host":"test","seat":"worker","task":task,"seq":1,"path":"unused",
            "branch":"work","created_at":"20260401T080000Z","families":["gpt"]
        }))
        .unwrap(),
    )
    .await
    .unwrap();
    let mut snap = json!({
        "observed":chrono::Utc::now().timestamp(),"cadence_secs":300,"through":1,"pending":[],
        "repos":{"demo":{"main":main,"cap":1,"count":0,"tasks":[],"pulls":[{
            "number":7,"head":head,"branch":"work","draft":false,"ready":true,"clean":true,
            "exempt":false,"reason":"clean","release":{"authors":["gpt"],"skipped_verdicts":false}
        }]}}
    });
    // The seat check also has to read a later repository. Even its final
    // pull read must finish before trusting the first repository's main.
    snap["repos"]["other"] = snap["repos"]["demo"].clone();
    let mut other = bus.trees_strict().await.unwrap().pop().unwrap();
    other.task.repo = "other".into();
    bus.tree_put(&other).await.unwrap();
    bus.state_put("caps", &snap.to_string()).await.unwrap();
    let pull = |repo: &str, sha: &str| {
        json!({
            "number":7,"state":"open","merged":false,"draft":false,"labels":[],
            "head":{"sha":sha,"ref":"work","repo":{"full_name":s.full(repo)}},
            "base":{"ref":"main"}
        })
    };
    for (last_main, last_head, free) in [
        (&main, &head, true),
        (&moved, &head, false),
        (&main, &moved, false),
    ] {
        let gh = crate::exec::fake::FakeGh::default()
            .on("other/git/ref/heads/main", &json!({"object":{"sha":main}}).to_string())
            .on("other/pulls/7", &pull("other", &head).to_string())
            .on("other/pulls?state=open", &json!([pull("other", &head)]).to_string())
            .once("git/ref/heads/main", &json!({"object":{"sha":main}}).to_string())
            .on("git/ref/heads/main", &json!({"object":{"sha":last_main}}).to_string())
            .once("pulls/7", &pull("demo", &head).to_string())
            .on("pulls/7", &pull("demo", last_head).to_string())
            .on("pulls?state=open", &json!([pull("demo", &head)]).to_string())
            .on("reviewThreads", r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#)
            .on("/check-runs?", r#"{"total_count":0,"check_runs":[]}"#)
            .on("/status?", r#"{"total_count":0,"statuses":[]}"#);
        let (read, _) = refresh(&crate::forge::by_repo(&gh, &s, &bus), &bus, &s, &[], "demo")
            .await
            .unwrap();
        let row = &read.repos["demo"];
        assert_eq!(row.available(), free, "{}", row.pulls[0].reason);
        assert_eq!(row.pulls[0].clean, free);
        let calls = gh.calls();
        let reads = |path: &str| {
            calls
                .iter()
                .enumerate()
                .filter_map(|(i, c)| c.contains(path).then_some(i))
                .collect::<Vec<_>>()
        };
        let other = reads("other/pulls/7");
        let demo = reads("demo/git/ref/heads/main");
        assert_eq!(other.len(), 2);
        assert_eq!(demo.len(), 2);
        assert!(other[1] < demo[1]);
        let threads = calls
            .iter()
            .position(|c| c.contains("reviewThreads"))
            .unwrap();
        for path in ["pulls/7", "git/ref/heads/main"] {
            assert!(calls.iter().position(|c| c.contains(path)).unwrap() < threads);
            assert!(calls.iter().rposition(|c| c.contains(path)).unwrap() > threads);
        }
    }
}

#[tokio::test]
async fn assign_holds_the_lease_until_publish_returns_and_logs_attempts() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let s = crate::testutil::settings();
    let mut note = Note::new(
        s.controller.clone(),
        Seat::new("worker").unwrap(),
        Kind::Assign,
        "work",
    );
    note.repo = Some("demo".into());
    note.issue = 99;
    let dispatch = crate::cap::Dispatch::new(&s, &bus, crate::exec::GhLaunch::Unattended);
    let key = "lock.dispatch.assign";
    let result = Box::pin(
        dispatch.send(&note, Some("extra slot"), Some("extra task"), async {
            assert!(matches!(
                bus.lock_acquire(key, "other").await,
                Err(hgl_ai_bus::BusError::Held { .. })
            ));
            Err(hgl_ai_bus::BusError::Nats("no acknowledgement".into()))
        }),
    )
    .await;
    assert!(matches!(result,Err(e) if e.to_string().contains("no acknowledgement")));
    bus.lock_acquire(key, "other")
        .await
        .unwrap()
        .release()
        .await
        .unwrap();
    let log = bus.state_get("decisions.log").await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1);
    assert!(
        log.contains(
            "attempted assign demo#99 to worker --over-cap extra slot --second-task extra task"
        ),
        "{log}"
    );
}
