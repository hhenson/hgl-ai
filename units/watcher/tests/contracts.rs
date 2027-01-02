//! Contract tests for `units/watcher/` against `contracts/`.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use hgl_ai_kit::testing::{
    contract,
    hub_process::OwnedDir,
    player::{Fixtures, Player, UnitToml},
    schema::Schemas,
};
use hgl_ai_watcher::{command, schema, service, way};
use serde_json::{Value, json};

#[path = "support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

const UNITS: [&str; 9] = [
    "common",
    "deploy",
    "watcher",
    "scheduler",
    "rules",
    "state",
    "bridge",
    "usage",
    "tester",
];

fn staged() -> OwnedDir {
    let dir = OwnedDir::new("watcher-contracts").unwrap();
    for (name, text) in CONTRACTS.iter() {
        let unit = name.split('/').next().unwrap();
        if !UNITS.contains(&unit) {
            continue;
        }
        let path = dir.path().join("contracts").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fs::write(dir.path().join("unit.toml"), include_str!("../unit.toml")).unwrap();
    dir
}

fn roots(staged: &Path) -> Vec<PathBuf> {
    UNITS.map(|name| staged.join("contracts").join(name)).into()
}

fn example(path: &str) -> Value {
    serde_json::from_str(&CONTRACTS[path]).unwrap()
}

/// The kit player checks consumed events and validates every published stall.
#[tokio::test]
async fn the_service() {
    let dir = staged();
    let unit = dir.path().join("unit.toml");
    let mut rules = example("rules/doc.rules.v2.examples/ok/fleet.json");
    rules["stall_limits"]["not_run_wait"] = json!("5m");
    rules["stall_limits"]["forge_aside"] = json!("5m");
    rules["stall_limits"]["restart_hold"] = json!("5m");
    rules["stall_limits"]["reboot_pending"] = json!("5m");
    rules["stall_limits"]["schedule_missed"] = json!("5m");
    rules["stall_limits"]["unbound_work"] = json!("5m");
    rules["stall_limits"]["bound_after_task"] = json!("5m");
    rules["stall_limits"]["handover"] = json!("5m");
    rules["stall_limits"]["round_end_owed"] = json!("5m");
    let hb = example("scheduler/doc.scheduler.heartbeat.v1.examples/ok/live.json");
    let host = example("state/doc.state.host.v1.examples/ok/draining.json");
    let pr = example("state/doc.state.pr.v1.examples/ok/gate-not-run.json");
    let seat_build = example("state/doc.state.seat.v2.examples/ok/waits-build-not-run.json");
    let seat_cleared = example("state/doc.state.seat.v2.examples/ok/v3-worker-cleared.json");
    let task = example("state/doc.state.task.v1.examples/ok/ready.json");
    let forge = example("state/doc.state.unit.v1.examples/ok/one-aside.json");

    let prepare = |player: &mut hgl_ai_kit::testing::player::Player| {
        player
            .clock
            .set("2026-12-20T00:00:00Z".parse().expect("valid time"));
        player.fixtures = Fixtures::new()
            .doc("doc.rules.v2", "rules", rules)
            .doc("doc.scheduler.heartbeat.v1", "", hb)
            .doc("doc.state.host.v1", "build-1", host)
            .doc("doc.state.pr.v1", "demo.2420", pr)
            .doc("doc.state.seat.v2", "impl-1", seat_build)
            .doc("doc.state.seat.v2", "worker.impl.demo.2448", seat_cleared)
            .doc("doc.state.task.v1", "demo.2399", task)
            .doc("doc.state.unit.v1", "forge", forge);
    };
    let report = contract::service_with(&roots(dir.path()), &unit, prepare, service::start).await;
    report.assert_clean();
}

const HOSTS: [&str; 2] = ["doc.state.host.v1", "doc.state.host.v2"];

/// Bad as `doc.state.host.v2`, and good as v1, which has the same key. A reader of both
/// refuses only what is bad as each (the ruling on hgl-ai#8009).
const BAD_V2_GOOD_V1: [&str; 2] = ["main-with-string-user", "task-with-forged-seat"];

/// Every consumed document contract (`doc.*` in `unit.toml`): all `ok` examples accepted
/// (with unknown fields) and all `bad` examples refused, but for [`BAD_V2_GOOD_V1`].
#[tokio::test]
async fn the_consumed_documents() {
    let dir = staged();
    let unit = dir.path().join("unit.toml");
    let prepare = |player: &mut Player| {
        player.fixtures = Fixtures::new()
            .key("doc.rules.v2", "rules")
            .key("doc.scheduler.heartbeat.v1", "");
    };
    let mut report =
        contract::documents_with(&roots(dir.path()), &unit, prepare, service::read_doc).await;
    for name in BAD_V2_GOOD_V1 {
        let read = format!("the unit reads doc.state.host.bad-{name}, which is bad");
        let before = report.findings.len();
        report.findings.retain(|f| !f.ends_with(&read));
        assert_eq!(report.findings.len() + 1, before, "{name}");
    }
    report.assert_clean();
}

/// A check takes a host document that either version takes, and names any other as unread.
#[tokio::test]
async fn a_check_reads_the_host_examples_of_v1_and_v2_under_one_key() {
    let dir = staged();
    let unit = UnitToml::load(&dir.path().join("unit.toml")).unwrap();
    let mut player = Player::new(&roots(dir.path())).unwrap();
    let (mut cases, findings) = player.doc_cases(&unit);
    assert!(findings.is_empty(), "{findings:?}");
    cases.retain(|case| HOSTS.contains(&case.id.as_str()));
    let hub = player.connect(&player.identity("watcher"));
    let rules = player.connect(&player.identity("rules"));
    let (mut seen, mut overlaps) = (BTreeSet::new(), BTreeSet::new());
    for case in cases {
        player.give_doc(&case).await.unwrap();
        rules
            .doc_create("doc.rules.rules", json!({}))
            .await
            .unwrap();
        let taken = HOSTS.iter().any(|id| schema::accepts(id, &case.value));
        let (_, picture) = service::check_once(hub.as_ref()).await.unwrap();
        assert_eq!(picture.hosts.len(), usize::from(taken), "{}", case.from);
        let err = command::run_check(hub.as_ref()).await.err();
        let refused = err.is_some_and(|e| e.to_string().contains(&case.name));
        assert_eq!(refused, !taken, "{}", case.from);
        assert!(taken || !case.good, "{}", case.from);
        if taken && !case.good {
            overlaps.insert(case.name.replace("doc.state.host.bad-", ""));
        }
        seen.insert((case.id, case.good));
    }
    assert_eq!(seen.len(), 4, "{seen:?}");
    assert_eq!(overlaps, BAD_V2_GOOD_V1.map(str::to_owned).into());
}

/// The examples of each provided stall version pass or fail the embedded schema checker as
/// marked. Each `ok` one of an older version passes v9 too, which the watcher writes for
/// every kind.
#[test]
fn the_stall_examples_match_the_embedded_schema() {
    for id in [
        "evt.watcher.stall.v2",
        "evt.watcher.stall.v4",
        "evt.watcher.stall.v6",
        "evt.watcher.stall.v9",
    ] {
        let (mut ok, mut bad) = (0, 0);
        for (name, text) in CONTRACTS.iter() {
            let Some(rest) = name.strip_prefix(&format!("watcher/{id}.examples/")) else {
                continue;
            };
            let value: Value = serde_json::from_str(text).unwrap();
            let body = &value["body"];
            if rest.starts_with("ok/") {
                assert!(schema::accepts(id, body), "{name}");
                assert!(schema::accepts("evt.watcher.stall.v9", body), "{name}");
                ok += 1;
            } else if rest.starts_with("bad/") {
                assert!(!schema::accepts(id, body), "{name}");
                bad += 1;
            }
        }
        assert!(ok > 0 && bad > 0, "{id}");
    }
}

#[test]
fn the_ways_match_their_contract() {
    let dir = staged();
    let mut schemas = Schemas::new(&roots(dir.path()));
    let schema_path = dir.path().join("contracts/common/override.v1.schema.json");
    for w in ["skip", "unskip"] {
        let order = way::parse(&[w, "tick-1", "--thread", "q-1", "--reason", "it is stuck"]);
        let errors = schemas.validate(&schema_path, order.unwrap().body());
        assert!(errors.is_empty(), "{w}: {errors:?}");
    }
    for bad in [
        &["skip"][..],
        &["skip", "tick-1"],
        &["skip", "tick-1", "--reason", " "],
        &["skip", "tick 1", "--reason", "r"],
        &["merge", "tick-1", "--reason", "r"],
        &["skip", "tick-1", "--reason", "r", "--reason", "r"],
        &["skip", "tick-1", "--reason", "r", "--id", "a b"],
        &["skip", "tick-1", "--reason"],
        &["skip", "tick-1", "--reason", "r", "--now", "1"],
    ] {
        assert!(way::parse(bad).is_err(), "{bad:?}");
    }
}
