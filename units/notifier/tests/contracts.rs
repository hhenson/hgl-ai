//! Contract tests for `units/notifier/` against `contracts/`.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use hgl_ai_kit::testing::{contract, hub_process::OwnedDir, player::Fixtures, schema::Schemas};
use hgl_ai_notifier::{
    item::Item,
    notify::{Error, Notification},
    report::Report,
    schema,
    sender::Deliver,
    service,
    settings::Live,
    way,
};
use serde_json::{Value, json};

#[path = "support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

const UNITS: [&str; 17] = [
    "common",
    "coordinator",
    "roles",
    "deploy",
    "receiver",
    "builder",
    "release",
    "watcher",
    "scheduler",
    "state",
    "rules",
    "owner",
    "tester",
    "bridge",
    "usage",
    "notifier",
    "lander",
];

/// The kit's player reads a directory: the contracts and the unit's manifest in one.
fn staged() -> OwnedDir {
    let dir = OwnedDir::new("notifier-contracts").unwrap();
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

struct Taken;

#[async_trait]
impl Deliver for Taken {
    async fn send(&self, _: &Notification) -> Result<&'static str, Error> {
        Ok("email")
    }
}

/// Every good example is taken and every bad one refused. Each kind is urgent here, and
/// a release and a standing role need no row, so each good example leaves an item, checked against its contract.
/// Only a message for its thread alone leaves none.
#[tokio::test]
async fn the_service() {
    let dir = staged();
    let unit = dir.path().join("unit.toml");
    let kinds = [
        "evt.coordinator.decision",
        "evt.roles.question",
        "evt.deploy.rolled_back",
        "evt.receiver.report",
        "evt.builder.fault",
        "evt.release.stopped",
        "evt.watcher.stall",
        "evt.lander.override",
        "evt.state.override",
        "evt.usage.override",
    ];
    let rows: Vec<_> = kinds.iter().map(|k| json!({ "event": k })).collect();
    let mut rules: Value =
        serde_json::from_str(&CONTRACTS["rules/doc.rules.v2.examples/ok/empty.json"]).unwrap();
    rules["urgent"] = json!(rows);
    // Each wakes the deputy too, at once: its notes are checked against their contract.
    let wake = |k: &&str| json!({ "event": k, "stage": "beside", "per_day": 1000 });
    let rows: Vec<_> = kinds
        .iter()
        .chain(&["evt.release.published", "evt.coordinator.place"])
        .map(wake)
        .collect();
    rules["wakes"] = json!({ "rows": rows, "gather_minutes": 0 });
    rules["deputy"] = json!({ "host": "host-a", "default": "quick", "models": {
        "quick": { "model": "model-a", "accounts": ["claude-a"] } } });
    let raw = &CONTRACTS["state/doc.state.unit.v1.examples/ok/one-aside.json"];
    let one_aside: Value = serde_json::from_str(raw).unwrap();
    let prepare = |player: &mut hgl_ai_kit::testing::player::Player| {
        player.fixtures = Fixtures::new().doc("doc.rules.v2", "rules", rules).doc(
            "doc.state.unit.v1",
            "forge",
            one_aside,
        );
    };
    let start = |hub| async move {
        let channels = Box::new(|_: &_| Ok(Box::new(Taken) as Box<dyn Deliver>));
        let (running, sender) = service::start(hub, Arc::new(Live::default()), channels).await?;
        tokio::spawn(sender.run());
        Ok(running)
    };
    let report = contract::service_with(&roots(dir.path()), &unit, prepare, start).await;
    report.assert_clean();
}

#[test]
fn the_item_examples_are_read_and_written_as_the_contract_has_them() {
    let id = "doc.notifier.item.v1";
    let (mut ok, mut bad) = (0, 0);
    for (name, text) in CONTRACTS.iter() {
        let Some(rest) = name.strip_prefix("notifier/doc.notifier.item.v1.examples/") else {
            continue;
        };
        let value: Value = serde_json::from_str(text).unwrap();
        let read = serde_json::from_value::<Item>(value.clone());
        if rest.starts_with("ok/") {
            assert!(schema::accepts(id, &value), "{name}");
            assert_eq!(
                serde_json::to_value(read.unwrap()).unwrap(),
                value,
                "{name}"
            );
            ok += 1;
        } else {
            assert!(!schema::accepts(id, &value), "{name}");
            // The unit makes the id of a wake itself, and reads it as it is.
            assert!(read.is_err() || value.get("wake").is_some(), "{name}");
            bad += 1;
        }
    }
    assert!(ok > 0 && bad > 0);
}

/// Every new contract consumed for the digest and answered questions matches `schema::accepts`.
#[test]
fn the_digest_and_answer_contract_examples_match_their_schemas() {
    for (dir, id) in [
        ("scheduler", "evt.scheduler.tick.v1"),
        ("lander", "evt.lander.landed.v1"),
        ("owner", "evt.owner.answer.v1"),
        ("state", "doc.state.unit.v1"),
        ("owner", "doc.owner.thread.v1"),
    ] {
        let prefix = format!("{dir}/{id}.examples/");
        let (mut ok, mut bad) = (0, 0);
        for (name, text) in CONTRACTS.iter() {
            let Some(rest) = name.strip_prefix(&prefix) else {
                continue;
            };
            let value: Value = serde_json::from_str(text).unwrap();
            let body = if id.starts_with("evt.") {
                &value["body"]
            } else {
                &value
            };
            if rest.starts_with("ok/") {
                assert!(schema::accepts(id, body), "{name}");
                ok += 1;
            } else if rest.starts_with("bad/") {
                assert!(!schema::accepts(id, body), "{name}");
                bad += 1;
            }
        }
        assert!(ok > 0 && bad > 0, "{id}: ok={ok} bad={bad}");
    }
}

#[test]
fn the_report_examples_are_read_and_written_as_the_contract_has_them() {
    let id = "doc.notifier.report.v1";
    let (mut ok, mut bad) = (0, 0);
    for (name, text) in CONTRACTS.iter() {
        let Some(rest) = name.strip_prefix("notifier/doc.notifier.report.v1.examples/") else {
            continue;
        };
        let value: Value = serde_json::from_str(text).unwrap();
        if rest.starts_with("ok/") {
            assert!(schema::accepts(id, &value), "{name}");
            let read: Report = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(read).unwrap(), value, "{name}");
            ok += 1;
        } else {
            assert!(!schema::accepts(id, &value), "{name}");
            bad += 1;
        }
    }
    assert!(ok > 0 && bad > 0);
}

/// The rows that the fleet's rules have, and a bad one.
#[test]
fn the_urgent_rows_of_the_rules_examples() {
    let example = |name: &str| -> Value {
        serde_json::from_str(&CONTRACTS[&format!("rules/doc.rules.v2.examples/{name}")]).unwrap()
    };
    let rows = hgl_ai_notifier::item::rows(&example("ok/fleet.json")).unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows[0].matches("evt.roles.question", &json!({ "priority": "p1" })));
    assert!(hgl_ai_notifier::item::rows(&example("bad/urgent-row-not-an-object.json")).is_err());
}

#[test]
fn the_state_examples_are_accepted_and_bad_ones_refused() {
    for id in [
        "doc.state.task.v1",
        "doc.state.host.v1",
        "doc.state.host.v2",
        "doc.state.day.v1",
    ] {
        let prefix = format!("state/{id}.examples/");
        let (mut ok, mut bad) = (0, 0);
        for (name, text) in CONTRACTS.iter() {
            let Some(rest) = name.strip_prefix(&prefix) else {
                continue;
            };
            let value: Value = serde_json::from_str(text).unwrap();
            if rest.starts_with("ok/") {
                assert!(schema::accepts(id, &value), "{name}");
                ok += 1;
            } else {
                assert!(!schema::accepts(id, &value), "{name}");
                bad += 1;
            }
        }
        assert!(ok > 0 && bad > 0, "{id}");
    }
}

#[test]
fn the_lander_held_examples_match_schema_and_reader_checks() {
    let id = "doc.lander.held.v1";
    let prefix = format!("lander/{id}.examples/");
    let (mut ok, mut bad, mut reader_bad) = (0, 0, 0);
    for (name, text) in CONTRACTS.iter() {
        let Some(rest) = name.strip_prefix(&prefix) else {
            continue;
        };
        let value: Value = serde_json::from_str(text).unwrap();
        if rest.starts_with("ok/") {
            assert!(schema::accepts(id, &value), "{name}");
            assert!(
                hgl_ai_notifier::stall::check_train_held(&value).is_ok(),
                "{name}"
            );
            ok += 1;
        } else if rest.starts_with("bad/") {
            assert!(!schema::accepts(id, &value), "{name}");
            bad += 1;
        } else if rest.starts_with("reader-bad/") {
            assert!(schema::accepts(id, &value), "{name}");
            assert!(
                hgl_ai_notifier::stall::check_train_held(&value).is_err(),
                "{name}"
            );
            reader_bad += 1;
        }
    }
    assert!(ok > 0 && bad > 0 && reader_bad > 0);
}

#[test]
fn the_ways_match_their_contract() {
    let dir = staged();
    let mut schemas = Schemas::new(&roots(dir.path()));
    let schema = dir.path().join("contracts/common/override.v1.schema.json");
    for way in ["skip", "unskip"] {
        let order = way::parse(&[way, "evt-1", "--thread", "q-1", "--reason", "it is stuck"]);
        let errors = schemas.validate(&schema, order.unwrap().body());
        assert!(errors.is_empty(), "{way}: {errors:?}");
    }
    for bad in [
        &["skip"][..],
        &["skip", "evt-1"],
        &["skip", "evt-1", "--reason", " "],
        &["skip", "evt 1", "--reason", "r"],
        &["merge", "evt-1", "--reason", "r"],
        &["skip", "evt-1", "--reason", "r", "--reason", "r"],
        &["skip", "evt-1", "--reason", "r", "--id", "a b"],
        &["skip", "evt-1", "--reason"],
        &["skip", "evt-1", "--reason", "r", "--now", "1"],
    ] {
        assert!(way::parse(bad).is_err(), "{bad:?}");
    }
}
