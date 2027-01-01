//! Contract tests for `units/watcher/` against `contracts/`.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use hgl_ai_kit::testing::{
    contract,
    hub_process::OwnedDir,
    player::{DocCase, Fixtures, Player, UnitToml},
    schema::Schemas,
};
use hgl_ai_watcher::{command, schema, service, way};
use serde_json::{Value, json};

#[path = "support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

const UNITS: [&str; 8] = [
    "common",
    "deploy",
    "watcher",
    "scheduler",
    "rules",
    "state",
    "bridge",
    "usage",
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

/// Every consumed tick example (good accepted, bad refused), and every `evt.watcher.stall.v2`
/// published on a tick is validated against its schema by the kit player.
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

/// The player, and each example of the documents that the unit consumes.
fn documents(dir: &Path) -> (Player, UnitToml, Vec<DocCase>) {
    let unit = UnitToml::load(&dir.join("unit.toml")).unwrap();
    let mut player = Player::new(&roots(dir)).unwrap();
    player.limit_reads(&unit);
    player.fixtures = Fixtures::new()
        .key("doc.rules.v2", "rules")
        .key("doc.scheduler.heartbeat.v1", "");
    let mut findings = player.check_fixtures(&unit);
    let (cases, more) = player.doc_cases(&unit);
    findings.extend(more);
    assert!(findings.is_empty(), "{findings:?}");
    (player, unit, cases)
}

/// Every consumed document contract (`doc.*` in `unit.toml`), each read as its own version:
/// all `ok` examples accepted (with unknown fields) and all `bad` examples refused.
#[tokio::test]
async fn the_consumed_documents() {
    let dir = staged();
    let (player, unit, cases) = documents(dir.path());
    let hub = player.connect(&player.identity("watcher"));
    let (mut wrong, mut seen) = (Vec::new(), BTreeSet::new());
    for case in cases {
        player.give_doc(&case).await.unwrap();
        let read = service::read_doc(hub.as_ref(), &case.id, &case.name).await;
        if read.is_ok() != case.good {
            wrong.push(format!("{}: {read:?}", case.from));
        }
        seen.insert((case.id, case.good));
    }
    wrong.extend(player.refused_reads(&unit));
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    for id in unit.consumes.iter().filter(|id| id.starts_with("doc.")) {
        for good in [true, false] {
            assert!(seen.contains(&(id.clone(), good)), "{id}: {good}");
        }
    }
}

/// A check reads both versions under one key. A document that names its contract is held to
/// that one. Without a name each version's `ok` examples are taken, and what neither takes
/// is refused.
#[tokio::test]
async fn a_check_reads_the_host_examples_of_v1_and_v2_under_one_key() {
    const IDS: [&str; 2] = ["doc.state.host.v1", "doc.state.host.v2"];
    let dir = staged();
    let (player, _, mut cases) = documents(dir.path());
    cases.retain(|case| IDS.contains(&case.id.as_str()));
    let hub = player.connect(&player.identity("watcher"));
    let rules = player.connect(&player.identity("rules"));
    let (mut only_v1, mut neither) = (0, 0);
    for mut case in cases {
        let value = case.value.clone();
        let passes = IDS.map(|id| schema::accepts(id, &value));
        only_v1 += usize::from(case.id == IDS[1] && !case.good && passes[0]);
        neither += usize::from(passes == [false; 2]);
        let named = [
            (None, case.good || passes.contains(&true)),
            (Some(case.id.clone()), case.good),
            (Some("doc.state.host.v9".to_owned()), false),
        ];
        for (contract, taken) in named {
            case.value = value.clone();
            if let Some(id) = &contract {
                case.value["contract"] = json!(id);
            }
            player.give_doc(&case).await.unwrap();
            rules
                .doc_create("doc.rules.rules", json!({}))
                .await
                .unwrap();
            let at = format!("{} as {contract:?}", case.from);
            let (_, picture) = service::check_once(hub.as_ref()).await.unwrap();
            assert_eq!(picture.hosts.len(), usize::from(taken), "{at}");
            let err = command::run_check(hub.as_ref()).await.err();
            let refused = err.is_some_and(|e| e.to_string().contains(&case.name));
            assert_eq!(refused, !taken, "{at}");
        }
    }
    // Bad v2 examples that are good v1: taken without a name, refused as v2.
    assert!(only_v1 > 0 && neither > 0, "{only_v1} {neither}");
}

/// Every `evt.watcher.stall.v2` example passes or fails the embedded schema checker as marked.
#[test]
fn the_stall_examples_match_the_embedded_schema() {
    let id = "evt.watcher.stall.v2";
    let (mut ok, mut bad) = (0, 0);
    for (name, text) in CONTRACTS.iter() {
        let Some(rest) = name.strip_prefix("watcher/evt.watcher.stall.v2.examples/") else {
            continue;
        };
        let value: Value = serde_json::from_str(text).unwrap();
        let body = &value["body"];
        if rest.starts_with("ok/") {
            assert!(schema::accepts(id, body), "{name}");
            ok += 1;
        } else {
            assert!(!schema::accepts(id, body), "{name}");
            bad += 1;
        }
    }
    assert!(ok > 0 && bad > 0);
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
