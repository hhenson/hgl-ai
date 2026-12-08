use std::collections::BTreeSet;

use hgl_ai_config::Config;
use hgl_ai_proto::build::{BuildStatus, Summary, run_key};

use super::*;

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
            }],
            memcap_gb: 32,
            work_root_free_gb: 100,
            min_free_gb: None,
            free_measured: true,
            updated_at: hgl_ai_proto::utc_now_stamp(),
            accounts_capable: true,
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
