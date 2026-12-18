use std::collections::BTreeSet;
use std::sync::Arc;

use chrono::{TimeDelta, Utc};
use hgl_ai_config::Config;
use hgl_ai_proto::build::{BuildStatus, Summary, run_key};
use hgl_ai_proto::{SeatActivity, SeatTurn, TreeRecord, utc_stamp};
use serde_json::json;

use super::sequence::{Fixture, configure_forge, serve};
use super::*;

/// hgl-ai#1467: the read-only CLI joins a current assignment to its open owner-priority
/// parent on Forge and reports the idle seat once its last turn is older than the threshold.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fleet_health_cli_reports_an_idle_seat_holding_an_owner_priority_task() {
    let mut registry = Registry::default();
    let admin = registry.issue("test-admin", HubRole::Admin, false).unwrap();
    let controller = registry
        .issue("test-controller", HubRole::Controller, false)
        .unwrap();
    let auth = Auth::Users(&registry);
    let hub = Hub::start_conf("fleet-priority", &controller, |dir| {
        let store = dir.join("store");
        std::fs::create_dir_all(&store).unwrap();
        render_conf("127.0.0.1", 0, &store, &auth)
    })
    .unwrap();
    let bus = Bus::connect_with(&hub.url, parse_credential(&admin).unwrap())
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let fixture = Arc::new(Fixture::default());
    let parent = |state: &str, labels: &[&str]| {
        let labels: Vec<_> = labels.iter().map(|name| json!({"name": name})).collect();
        json!({"number": 7, "state": state, "labels": labels, "title": "priority in a title"})
    };
    *fixture.parent.lock().unwrap() = parent("open", &["priority"]);
    configure_forge(&hub, &serve(fixture.clone()).await);
    let mut cfg = Config::load(&hub.config).unwrap();
    cfg.fleet.bridge_hosts.insert(
        "fixture-bridge".into(),
        BTreeSet::from([Seat::new("w1").unwrap()]),
    );
    cfg.save(&hub.config).unwrap();

    let now = Utc::now();
    let assigned = utc_stamp(now - TimeDelta::hours(2));
    let tree: TreeRecord = serde_json::from_value(json!({
        "host": "fixture-bridge", "seat": "w1", "task": {"repo": "alpha", "issue": 7},
        "path": "fixture", "branch": "codex/q7-item", "created_at": assigned,
    }))
    .unwrap();
    bus.tree_put(&tree).await.unwrap();
    let beat = |last_turn: TimeDelta, turn: Option<SeatTurn>| HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "fixture-bridge".into(),
        bridge: Some(hgl_ai_proto::BridgeInstance {
            running_version: String::new(),
            running_commit: None,
            started_at: String::new(),
            id: "fixture.instance".into(),
            pid: 42,
            upgrading: false,
            draining_since: None,
        }),
        seats: vec![SeatRecord {
            profile: None,
            seat: Seat::new("w1").unwrap(),
            role: Role::Implementor,
            runtime: Runtime::Claude,
            family: Family::Claude,
            model: "test-model".into(),
            effort: None,
            turn,
            held: None,
            activity: Some(SeatActivity {
                observed_since: utc_stamp(now - TimeDelta::hours(3)),
                last_turn_ended_at: Some(utc_stamp(now - last_turn)),
            }),
        }],
        memcap_gb: 32,
        work_root_free_gb: 100,
        min_free_gb: None,
        free_measured: true,
        updated_at: hgl_ai_proto::utc_now_stamp(),
        accounts_capable: true,
        seat_builds: None,
    };
    let health = || {
        let out = hub.run(&["--json", "fleet", "health"]);
        let findings: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        (out.status.code(), findings)
    };

    bus.host_put(&beat(TimeDelta::minutes(40), None))
        .await
        .unwrap();
    let (code, findings) = health();
    assert_eq!(code, Some(1), "{findings}");
    let found = &findings[0];
    assert_eq!(findings.as_array().unwrap().len(), 1, "{findings}");
    assert_eq!(found["kind"], "idle_priority_seat");
    assert_eq!(found["seat"], "w1");
    assert_eq!(found["host"], "fixture-bridge");
    assert_eq!(found["task"], json!({"repo": "alpha", "issue": 7}));
    assert_eq!(found["priority"], "label priority");
    assert_eq!(
        found["incident"],
        format!("assigned-idle:w1:alpha#7:tree {assigned}")
    );
    assert_eq!(found["threshold_secs"], 1800);
    let text = String::from_utf8_lossy(&hub.run(&["fleet", "health"]).stdout).into_owned();
    assert!(
        text.contains("seat w1 on fixture-bridge holds owner-priority alpha#7"),
        "{text}"
    );

    // A running turn, a recent turn, a closed or deprioritized parent, or a covering hold:
    // no exception.
    let running = SeatTurn {
        handoff_seq: None,
        notes_stream: None,
        through: Some(3),
        task: Some(tree.task.clone()),
        review: false,
        started_at: utc_stamp(now - TimeDelta::hours(1)),
        runbook: None,
    };
    bus.host_put(&beat(TimeDelta::minutes(90), Some(running)))
        .await
        .unwrap();
    assert_eq!(health(), (Some(0), json!([])));
    bus.host_put(&beat(TimeDelta::minutes(5), None))
        .await
        .unwrap();
    assert_eq!(health(), (Some(0), json!([])));
    bus.host_put(&beat(TimeDelta::minutes(40), None))
        .await
        .unwrap();
    *fixture.parent.lock().unwrap() = parent("closed", &["priority"]);
    assert_eq!(health(), (Some(0), json!([])));
    *fixture.parent.lock().unwrap() = parent("open", &["ready"]);
    assert_eq!(health(), (Some(0), json!([])));
    *fixture.parent.lock().unwrap() = parent("open", &["priority"]);
    assert_eq!(health().0, Some(1));
    bus.state_put(
        "dispatch.hold",
        &json!({"next": 2, "holds": [{"id": 1, "seats": ["w1"], "reason": "maintenance",
            "by": "controller", "at": utc_stamp(now)}]})
        .to_string(),
    )
    .await
    .unwrap();
    assert_eq!(health(), (Some(0), json!([])));
}

#[tokio::test]
async fn fleet_health_cli_exits_and_reports_requeues_after_builds_resume() {
    for accounts in [false, true] {
        let mut registry = Registry::default();
        let admin = registry.issue("test-admin", HubRole::Admin, false).unwrap();
        let controller = registry
            .issue("test-controller", HubRole::Controller, false)
            .unwrap();
        let auth = if accounts {
            Auth::Accounts(&registry)
        } else {
            Auth::Users(&registry)
        };
        let hub = Hub::start_conf("fleet-health", &controller, |dir| {
            let store = dir.join("store");
            std::fs::create_dir_all(&store).unwrap();
            render_conf("127.0.0.1", 0, &store, &auth)
        })
        .unwrap();
        let bus = Bus::connect_with(&hub.url, parse_credential(&admin).unwrap())
            .await
            .unwrap();
        bus.provision().await.unwrap();
        bus.build_put("run.e.fixture-builder", br#"{"generation":1}"#)
            .await
            .unwrap();
        let mut cfg = Config::load(&hub.config).unwrap();
        cfg.fleet.bridge_hosts.insert(
            "fixture-bridge".into(),
            BTreeSet::from([Seat::new("w1").unwrap()]),
        );
        cfg.save(&hub.config).unwrap();
        let host = HostRecord {
            policy: Default::default(),
            power: Default::default(),
            host: "fixture-bridge".into(),
            bridge: Some(hgl_ai_proto::BridgeInstance {
                running_version: String::new(),
                running_commit: None,
                started_at: String::new(),
                id: "fixture.instance".into(),
                pid: 42,
                upgrading: false,
                draining_since: None,
            }),
            seats: vec![SeatRecord {
                profile: None,
                seat: Seat::new("w1").unwrap(),
                role: Role::Implementor,
                runtime: Runtime::Codex,
                family: Family::Gpt,
                model: "test-model".into(),
                effort: None,
                turn: None,
                held: None,
                activity: None,
            }],
            memcap_gb: 32,
            work_root_free_gb: 100,
            min_free_gb: None,
            free_measured: true,
            updated_at: hgl_ai_proto::utc_now_stamp(),
            accounts_capable: true,
            seat_builds: None,
        };
        bus.host_put(&host).await.unwrap();
        assert_eq!(ok(&hub.run(&["fleet", "health"])).trim(), "fleet healthy");

        for id in ["20261208-110000-abcdef", "20261208-110100-abcdef"] {
            let mut run: Summary = serde_json::from_value(serde_json::json!({
                "v": 1,
                "id": id,
                "repo": "demo",
                "host": "fixture-builder",
                "platform": "linux",
                "executor": "local",
                "status": "queued",
                "reason": hgl_ai_build::store::SHUTDOWN_REQUEUE,
                "started_at": "20261208T110000Z",
                "log_dir": "",
                "steps": [],
            }))
            .unwrap();
            bus.build_put(&run_key(id), &serde_json::to_vec(&run).unwrap())
                .await
                .unwrap();
            run.status = BuildStatus::Pass;
            run.reason = None;
            bus.build_put(&run_key(id), &serde_json::to_vec(&run).unwrap())
                .await
                .unwrap();
        }
        let out = hub.run(&["fleet", "health", "--json"]);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let findings: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            findings,
            serde_json::json!([{
                "kind": "shutdown_requeues",
                "builder": "fixture-builder",
                "build_ids": ["20261208-110000-abcdef", "20261208-110100-abcdef"]
            }])
        );
    }
}
