use super::*;
use crate::forge::{IssueRef, http::Method, intake::UnassignedIssue};
use crate::live_tests::{bus, hub};
use crate::testutil::forgejo::{Fixture, Hook};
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

async fn refresh(
    fx: &Fixture,
    bus: &Bus,
    hosts: &[HostRecord],
) -> Result<(Snapshot, crate::cap::Work)> {
    fx.run(async {
        let forge = crate::forge::by_repo(&fx.gh, &fx.s, bus);
        let (mut snapshot, work, releases) =
            crate::cap::observe(&forge, bus, &fx.s, hosts, "demo").await?;
        releases.confirm(&forge, &mut snapshot).await?;
        Ok((snapshot, work))
    })
    .await
}

#[tokio::test]
async fn fresh_capacity_ignores_settled_history_without_end_markers() {
    use crate::forge::{RateLimit, RepoRound, Round};
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let mut s = crate::testutil::settings();
    s.open_pr_caps.insert("demo".into(), 2);
    let fx = Fixture::with_settings(s, &["demo"]);
    fx.api.set(|r| {
        r.issue(900);
        r.issue(901);
    });
    let forge = crate::forge::by_repo(&fx.gh, &fx.s, &bus);
    let round = Round {
        repos: vec![RepoRound {
            repo: "demo".into(),
            complete: true,
            pulls: Some(vec![]),
            ..Default::default()
        }],
        missing: vec![],
        allowance: RateLimit::unmetered(),
    };
    let worker = Seat::new("worker").unwrap();
    let mut inbox = bus.inbox(&worker).await.unwrap();
    let mut note = Note::new(fx.s.controller.clone(), worker, Kind::Assign, "work");
    note.repo = Some("demo".into());
    for issue in [42, 341, 839] {
        note.issue = issue;
        bus.send(&note).await.unwrap();
    }
    let deliveries = inbox.fetch(3, Duration::ZERO).await.unwrap();
    assert_eq!(deliveries.len(), 3);
    for delivery in &deliveries {
        delivery.ack().await.unwrap();
    }

    let mut history = crate::cap::History::default();
    let cadence = Duration::from_secs(60);
    let (first, _) = fx
        .run(history.publish(&forge, &bus, &fx.s, &round, |_| cadence.as_secs()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.repos["demo"].count, 0);
    assert!(first.pending.is_empty());

    // A new assignment on the same inbox reserves a slot until settled.
    note.issue = 900;
    bus.send(&note).await.unwrap();
    let delivery = inbox.fetch(1, Duration::ZERO).await.unwrap().pop().unwrap();
    let (next, _) = fx
        .run(history.publish(&forge, &bus, &fx.s, &round, |_| cadence.as_secs()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.repos["demo"].tasks, [900]);
    delivery.ack().await.unwrap();
    let (read, work) = refresh(&fx, &bus, &[]).await.unwrap();
    assert_eq!(read.repos["demo"].count, 0);
    assert!(work.pending.is_empty());

    // An admitted tree still counts independently of the settled note.
    bus.tree_put(
        &serde_json::from_value(json!({
            "host":"test","seat":"worker","task":note.task(),"seq":delivery.seq,
            "path":"unused","branch":"work","created_at":"20260401T080000Z"
        }))
        .unwrap(),
    )
    .await
    .unwrap();
    let (admitted, work) = fx
        .run(history.publish(&forge, &bus, &fx.s, &round, |_| cadence.as_secs()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(admitted.repos["demo"].tasks, [900]);
    assert!(work.pending.is_empty());

    // Losing the tree after publication must not turn the bridge's earlier
    // acknowledgement into an end. Only a matching end releases this slot.
    let tree = &work.trees[0];
    bus.tree_del(&tree.key()).await.unwrap();
    // Even an expired admission snapshot is the durable work checkpoint.
    let mut expired = admitted;
    expired.observed = 1;
    bus.state_put("caps", &serde_json::to_string(&expired).unwrap())
        .await
        .unwrap();
    let mut history = crate::cap::History::default();
    let (recovered, _) = fx
        .run(history.publish(&forge, &bus, &fx.s, &round, |_| cadence.as_secs()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.repos["demo"].tasks, [900]);
    assert_eq!(recovered.pending[0].seq, delivery.seq);
    assert!(!recovered.pending[0].in_flight);
    let (held, work) = refresh(&fx, &bus, &[]).await.unwrap();
    assert_eq!(held.repos["demo"].tasks, [900]);
    assert_eq!(work.pending.len(), 1);
    bus.ended_put(&tree.seat, &tree.task, delivery.seq)
        .await
        .unwrap();
    let (released, work) = refresh(&fx, &bus, &[]).await.unwrap();
    assert!(released.repos["demo"].tasks.is_empty());
    assert!(work.pending.is_empty());
    let (after_end, _) = fx
        .run(history.publish(&forge, &bus, &fx.s, &round, |_| cadence.as_secs()))
        .await
        .unwrap()
        .unwrap();
    assert!(after_end.pending.is_empty());

    // A legacy tree may have no note sequence at all.
    let mut legacy = tree.clone();
    legacy.task.issue = 901;
    legacy.seq = None;
    bus.tree_put(&legacy).await.unwrap();
    fx.run(history.publish(&forge, &bus, &fx.s, &round, |_| cadence.as_secs()))
        .await
        .unwrap()
        .unwrap();
    bus.tree_del(&legacy.key()).await.unwrap();
    let (held, _) = refresh(&fx, &bus, &[]).await.unwrap();
    assert_eq!(held.repos["demo"].tasks, [901]);
    note.issue = 901;
    note.kind = Kind::Closed;
    bus.send(&note).await.unwrap();
    let (closed, _) = refresh(&fx, &bus, &[]).await.unwrap();
    assert!(closed.repos["demo"].tasks.is_empty());
}

async fn replace_notes(url: &str) {
    let js = async_nats::jetstream::new(async_nats::connect(url).await.unwrap());
    let stream = js.get_stream(STREAM_NOTES).await.unwrap();
    js.delete_stream(STREAM_NOTES).await.unwrap();
    js.create_stream(stream.cached_info().config.clone())
        .await
        .unwrap();
}

/// A hold set, or a stream replaced, while the recount reads the forge leaves no count.
#[tokio::test]
async fn a_recount_overtaken_by_a_hold_or_a_new_stream_is_dropped() {
    use crate::forge::{RateLimit, RepoRound, Round};
    let Some(hub) = hub() else {
        return;
    };
    let bus = bus(&hub).await;
    let mut settings = crate::testutil::settings();
    settings.open_pr_caps.insert("demo".into(), 1);
    let fx = Fixture::with_settings(settings, &["demo"]);
    fx.api.set(|r| {
        r.issue(99);
    });
    let settings = &fx.s;
    let forge = crate::forge::by_repo(&fx.gh, settings, &bus);
    let mut history = crate::cap::History::default();
    let round = Round {
        repos: vec![RepoRound {
            repo: "demo".into(),
            complete: true,
            pulls: Some(vec![]),
            ..Default::default()
        }],
        missing: vec![],
        allowance: RateLimit::unmetered(),
    };
    let worker = Seat::new("worker").unwrap();
    let mut note = Note::new(settings.controller.clone(), worker, Kind::Assign, "work");
    note.repo = Some("demo".into());
    note.issue = 99;
    bus.send(&note).await.unwrap();
    // Publishing reads the issue once, and each count once more.
    for (reads, hold) in [(2, Some(true)), (3, None), (4, Some(false))] {
        if reads == 2 {
            let publish = history.publish(&forge, &bus, settings, &round, |_| 60);
            fx.run(publish).await.unwrap().unwrap();
        }
        let row = bus.state_get(hgl_ai_proto::capacity::KEY).await.unwrap();
        let row: Snapshot = serde_json::from_str(&row.unwrap().value).unwrap();
        if let Some(hold) = hold {
            let other = Bus::connect_url(&hub.url, None).await.unwrap();
            let url = hub.url.clone();
            let change = async move {
                if hold {
                    let until = "2100-01-01T00:00:00Z";
                    other
                        .state_put(crate::state::KEY_HOLD, until)
                        .await
                        .unwrap();
                } else {
                    replace_notes(&url).await;
                }
            };
            let hook = Hook::BeforeAsync(Box::pin(change));
            fx.api.on(Method::Get, "issues/99", reads, hook);
        }
        let recount = history.refresh(&forge, &bus, settings, row);
        let counted = fx.run(recount).await.unwrap();
        assert_eq!(counted.is_none(), hold.is_some(), "read {reads}");
        let issue = fx.api.calls();
        let issue = issue.iter().filter(|c| c.path.ends_with("issues/99"));
        assert_eq!(issue.count(), reads);
        bus.state_del(crate::state::KEY_HOLD).await.unwrap();
    }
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
    let fx = Fixture::with_settings(settings, &["demo"]);
    fx.api.set(|r| {
        r.issue(98);
        r.issue(99);
    });
    let settings = &fx.s;
    let forge = crate::forge::by_repo(&fx.gh, settings, &bus);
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
        let (snapshot, _) = fx
            .run(history.publish(&forge, &bus, settings, &round, |_| cadence.as_secs()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.repos["demo"].tasks, [99]);
        let (read, work) = refresh(&fx, &bus, &[]).await.unwrap();
        assert_eq!(work.pending.len(), 1);
        assert!(!read.repos["demo"].available());
        history = crate::cap::History::default();
    }
    // Routing assigns after the row is published: idle intake counts that work too.
    let (row, _) = fx
        .run(history.publish(&forge, &bus, settings, &round, |_| cadence.as_secs()))
        .await
        .unwrap()
        .unwrap();
    let mut routed = note.clone();
    routed.issue = 98;
    bus.send(&routed).await.unwrap();
    let recount = history.refresh(&forge, &bus, settings, row);
    let (counted, work) = fx.run(recount).await.unwrap().unwrap();
    assert_eq!(counted.repos["demo"].tasks, [98, 99]);
    assert_eq!(work.pending.len(), 2);
    routed.kind = Kind::Closed;
    bus.send(&routed).await.unwrap();
    let recount = history.refresh(&forge, &bus, settings, counted);
    let (ended, _) = fx.run(recount).await.unwrap().unwrap();
    assert_eq!(ended.repos["demo"].tasks, [99]);
    let mut late = note.clone();
    late.kind = Kind::Landed;
    late.branch = Some("old-branch".into());
    late.head = Some("a".repeat(40));
    late.pr = Some(88);
    bus.send(&late).await.unwrap();
    let host:HostRecord=serde_json::from_value(json!({"host":"test","seats":[{"seat":"worker","role":"implementor","runtime":"codex","family":"gpt","model":"test"}],"memcap_gb":10,"work_root_free_gb":20,"updated_at":"20260401T080000Z"})).unwrap();
    let (read, held) = refresh(&fx, &bus, &[host]).await.unwrap();
    assert_eq!(held.pending.len(), 1);
    assert_eq!(read.repos["demo"].tasks, [99]);
    note.kind = Kind::Closed;
    bus.send(&note).await.unwrap();
    let (read, _) = refresh(&fx, &bus, &[]).await.unwrap();
    assert!(read.repos["demo"].available());
    round.repos[0].complete = false;
    let (incomplete, _) = fx
        .run(history.publish(&forge, &bus, settings, &round, |_| cadence.as_secs()))
        .await
        .unwrap()
        .unwrap();
    assert!(crate::cap::check_limit(settings, &incomplete, "demo").is_err());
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
    let fx = Fixture::with_settings(s, &["demo"]);
    fx.api.set(|r| {
        let pull = r.pull(7, &head);
        pull.branch = Some("work".into());
        pull.draft = true;
    });
    let (read, _) = refresh(&fx, &bus, &[]).await.unwrap();
    assert_eq!(read.repos["demo"].count, 1);
    assert!(read.repos["demo"].tasks.is_empty());
}

#[tokio::test]
async fn clean_waits_at_cap_even_with_stable_main_and_pull() {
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
            "branch":"work","created_at":"20260401T080000Z","families":["kimi"]
        }))
        .unwrap(),
    )
    .await
    .unwrap();
    let mut snap = json!({
        "observed":chrono::Utc::now().timestamp(),"cadence_secs":300,"through":1,"pending":[],
        "repos":{"demo":{"main":main,"cap":1,"count":1,"tasks":[],"pulls":[{
            "number":7,"head":head,"branch":"work","draft":false,"ready":true,"clean":true,
            "exempt":false,"reason":"clean","release":{"authors":["kimi"],"skipped_verdicts":false}
        }]}}
    });
    // The seat check also has to read a later repository. Even its final
    // pull read must finish before trusting the first repository's main.
    snap["repos"]["other"] = snap["repos"]["demo"].clone();
    let mut other = bus.trees_strict().await.unwrap().pop().unwrap();
    other.task.repo = "other".into();
    bus.tree_put(&other).await.unwrap();
    bus.state_put("caps", &snap.to_string()).await.unwrap();
    for (last_main, last_head, clean) in [
        (&main, &head, true),
        (&moved, &head, false),
        (&main, &moved, false),
    ] {
        let fx = Fixture::with_settings(s.clone(), &["demo", "other"]);
        for repo in ["demo", "other"] {
            let mut r = fx.api.repo(&fx.s.full(repo));
            r.main.clone_from(&main);
            r.pull(7, &head).branch = Some("work".into());
        }
        let final_main = last_main.clone();
        let final_head = last_head.clone();
        fx.api
            .change_on_read("branches/main", 2, move |r| r.main = final_main);
        fx.api.change_on_read("pulls/7", 2, move |r| {
            r.pulls.get_mut(&7).unwrap().head = final_head;
        });
        let (read, _) = refresh(&fx, &bus, &[]).await.unwrap();
        let row = &read.repos["demo"];
        assert!(!row.available(), "{}", row.pulls[0].reason);
        assert_eq!(row.pulls[0].clean, clean);
        let calls = fx.api.calls();
        let reads = |path: &str| {
            calls
                .iter()
                .enumerate()
                .filter_map(|(i, c)| c.path.ends_with(path).then_some(i))
                .collect::<Vec<_>>()
        };
        let other = reads("other/pulls/7");
        let demo = reads("demo/branches/main");
        assert_eq!(other.len(), 2);
        assert_eq!(demo.len(), 2);
        assert!(other[1] < demo[1]);
        let threads = calls
            .iter()
            .position(|c| c.path.ends_with("pulls/7/reviews"))
            .unwrap();
        for path in ["pulls/7", "branches/main"] {
            let indices = reads(path);
            assert!(indices[0] < threads);
            assert!(*indices.last().unwrap() > threads);
        }
    }
}

#[tokio::test]
async fn assign_holds_the_lease_until_publish_returns_and_logs_attempts() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let s = crate::testutil::settings();
    let mut snapshot = Snapshot {
        observed: chrono::Utc::now().timestamp(),
        cadence_secs: 60,
        ..Default::default()
    };
    snapshot.repos.insert("demo".into(), Default::default());
    bus.state_put("caps", &serde_json::to_string(&snapshot).unwrap())
        .await
        .unwrap();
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
    let result = Box::pin(dispatch.send(
        &note,
        Some("landing general | verdict lookup fails | restore lookup"),
        Some("landing general | gate drops receipts | preserve receipt key"),
        async |_| {
            assert!(matches!(
                bus.lock_acquire(key, "other").await,
                Err(hgl_ai_bus::BusError::Held { .. })
            ));
            Err(hgl_ai_bus::BusError::Nats("no acknowledgement".into()))
        },
    ))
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
            "attempted assign demo#99 to worker --over-cap landing general | verdict lookup fails | restore lookup --second-task landing general | gate drops receipts | preserve receipt key"
        ),
        "{log}"
    );
}
