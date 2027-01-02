//! Contract tests for `units/watcher/` against `contracts/`.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use chrono::TimeDelta;
use hgl_ai_kit::{
    Clock, Draft, Handled, Hub,
    clock::{ScriptedClock, utc_stamp},
    hub::memory::MemoryHub,
    testing::{
        contract,
        hub_process::OwnedDir,
        player::{Fixtures, Player, UnitToml},
        schema::Schemas,
    },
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

/// The examples of each provided contract pass or fail the embedded schema checker as marked.
#[test]
fn the_provided_examples_match_the_embedded_schema() {
    for id in ["evt.watcher.stall.v10", "evt.watcher.cleared.v1"] {
        let (mut ok, mut bad) = (0, 0);
        for (name, text) in CONTRACTS.iter() {
            let Some(rest) = name.strip_prefix(&format!("watcher/{id}.examples/")) else {
                continue;
            };
            let value: Value = serde_json::from_str(text).unwrap();
            let body = &value["body"];
            if rest.starts_with("ok/") {
                assert!(schema::accepts(id, body), "{name}");
                ok += 1;
            } else if rest.starts_with("bad/") {
                assert!(!schema::accepts(id, body), "{name}");
                bad += 1;
            }
        }
        assert!(ok > 0 && bad > 0, "{id}");
    }
}

/// Every v9 stall example is byte-equal to a valid v10 event once `key` is added, and the
/// live watcher publishes v10 stalls (v9 fields byte-equal plus `key`) followed by matching
/// `evt.watcher.cleared.v1` events when an incident ends.
#[tokio::test]
async fn old_stall_events_are_byte_equal_plus_key_and_cleared_ends_them() {
    // 1. Every v9 ok example becomes a valid v10 body by adding `key` alone; stripping `key`
    //    recovers the exact original bytes.
    let mut checked_v9 = 0;
    for (name, text) in CONTRACTS.iter() {
        let Some(rest) = name.strip_prefix("watcher/evt.watcher.stall.v9.examples/ok/") else {
            continue;
        };
        let value: Value = serde_json::from_str(text).unwrap();
        let old_body = &value["body"];
        assert!(schema::accepts("evt.watcher.stall.v9", old_body), "{name}");
        assert!(
            !schema::accepts("evt.watcher.stall.v10", old_body),
            "{name}"
        );
        let mut with_key = old_body.clone();
        with_key
            .as_object_mut()
            .unwrap()
            .insert("key".into(), json!(format!("example:{rest}")));
        assert!(
            schema::accepts("evt.watcher.stall.v10", &with_key),
            "{name}"
        );
        let mut stripped = with_key;
        stripped.as_object_mut().unwrap().remove("key");
        assert_eq!(
            serde_json::to_vec(&stripped).unwrap(),
            serde_json::to_vec(old_body).unwrap(),
            "{name}"
        );
        checked_v9 += 1;
    }
    assert!(checked_v9 > 0);

    // 2. Live watcher service: publishes v10 stalls (each v9-valid once `key` is removed)
    //    and publishes matching `evt.watcher.cleared.v1` when an incident ends.
    let now: chrono::DateTime<chrono::Utc> = "2026-12-20T00:00:00Z".parse().unwrap();
    let clock = ScriptedClock::new(now);
    let mem = MemoryHub::new(Arc::new(clock.clone()));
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
    mem.connect("rules")
        .doc_create("doc.rules.rules", rules)
        .await
        .unwrap();
    let sched = mem.connect("scheduler");
    let hb_rev = sched
        .doc_create(
            "doc.scheduler.heartbeat",
            example("scheduler/doc.scheduler.heartbeat.v1.examples/ok/live.json"),
        )
        .await
        .unwrap();
    let state = mem.connect("state");
    state
        .doc_create(
            "doc.state.host.build-1",
            example("state/doc.state.host.v1.examples/ok/draining.json"),
        )
        .await
        .unwrap();
    let pr_rev = state
        .doc_create(
            "doc.state.pr.demo.2420",
            example("state/doc.state.pr.v1.examples/ok/gate-not-run.json"),
        )
        .await
        .unwrap();
    state
        .doc_create(
            "doc.state.seat.impl-1",
            example("state/doc.state.seat.v2.examples/ok/waits-build-not-run.json"),
        )
        .await
        .unwrap();
    state
        .doc_create(
            "doc.state.seat.worker.impl.demo.2448",
            example("state/doc.state.seat.v2.examples/ok/v3-worker-cleared.json"),
        )
        .await
        .unwrap();
    state
        .doc_create(
            "doc.state.task.demo.2399",
            example("state/doc.state.task.v1.examples/ok/ready.json"),
        )
        .await
        .unwrap();
    state
        .doc_create(
            "doc.state.unit.forge",
            example("state/doc.state.unit.v1.examples/ok/one-aside.json"),
        )
        .await
        .unwrap();

    let mut running = service::start(Arc::new(mem.connect("watcher")))
        .await
        .unwrap();
    let send_tick = |seq: u64, id: &str| {
        let now = clock.now();
        let body = json!({
            "schedule": "watch",
            "seq": seq,
            "due": utc_stamp(now),
            "not_after": utc_stamp(now + TimeDelta::minutes(5)),
        });
        Draft::new("evt.scheduler.tick", body).id(id)
    };
    sched.publish(send_tick(1, "tick-1")).await.unwrap();
    let seen = running
        .wait(|s| s.handled.iter().any(|(_, id, _)| id == "tick-1"))
        .await;
    assert!(
        seen.handled
            .iter()
            .any(|(_, id, h)| id == "tick-1" && *h == Handled::Done)
    );

    let stalls: Vec<_> = mem
        .stored()
        .into_iter()
        .filter(|m| m.subject == "evt.watcher.stall")
        .map(|m| m.decode().unwrap())
        .collect();
    assert!(!stalls.is_empty());
    for msg in &stalls {
        assert_eq!(msg.env.v, 10);
        assert!(
            schema::accepts("evt.watcher.stall.v10", &msg.body),
            "{}",
            msg.body
        );
        assert!(msg.body["key"].as_str().is_some_and(|k| !k.is_empty()));
        let mut without_key = msg.body.clone();
        without_key.as_object_mut().unwrap().remove("key");
        assert!(
            schema::accepts("evt.watcher.stall.v9", &without_key),
            "removing key should leave a valid v9 body: {}",
            msg.body
        );
    }

    // Clear the gate not-run PR (which has `about`) and refresh the heartbeat.
    let gate_stall = stalls
        .iter()
        .find(|m| m.body["kind"] == "not_run_wait" && m.body["target"] == "gate")
        .expect("gate stall published");
    state
        .doc_delete("doc.state.pr.demo.2420", pr_rev)
        .await
        .unwrap();
    clock.advance(TimeDelta::minutes(1));
    let mut fresh_hb = example("scheduler/doc.scheduler.heartbeat.v1.examples/ok/live.json");
    fresh_hb["at"] = json!(utc_stamp(clock.now()));
    sched
        .doc_update("doc.scheduler.heartbeat", fresh_hb, hb_rev)
        .await
        .unwrap();

    sched.publish(send_tick(2, "tick-2")).await.unwrap();
    let seen = running
        .wait(|s| s.handled.iter().any(|(_, id, _)| id == "tick-2"))
        .await;
    assert!(
        seen.handled
            .iter()
            .any(|(_, id, h)| id == "tick-2" && *h == Handled::Done)
    );
    running.stop().await.unwrap();

    let cleared: Vec<_> = mem
        .stored()
        .into_iter()
        .filter(|m| m.subject == "evt.watcher.cleared")
        .map(|m| m.decode().unwrap())
        .collect();
    assert!(!cleared.is_empty());
    for msg in &cleared {
        assert_eq!(msg.env.v, 1);
        assert!(
            schema::accepts("evt.watcher.cleared.v1", &msg.body),
            "{}",
            msg.body
        );
    }
    let gate_cleared = cleared
        .iter()
        .find(|m| m.body["key"] == gate_stall.body["key"])
        .expect("cleared event for gate stall");
    assert_eq!(gate_cleared.body["event"], gate_stall.env.id);
    assert_eq!(gate_cleared.body["at"], utc_stamp(clock.now()));
    assert_eq!(gate_cleared.env.about, gate_stall.env.about);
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
