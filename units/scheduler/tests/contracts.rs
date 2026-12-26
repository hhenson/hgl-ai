//! Contract tests for `units/scheduler/` against `contracts/`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Duration;
use futures::StreamExt;
use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::testing::contract;
use hgl_ai_kit::testing::hub_process::OwnedDir;
use hgl_ai_kit::testing::player::{Fixtures, Player};
use hgl_ai_kit::testing::schema::Schemas;
use hgl_ai_kit::{Hub, Time};
use hgl_ai_scheduler::{Hb, RULES_DOC, TICK_KIND, TickEvent, TriggerBody, rules, schema, service};
use serde_json::{Value, json};

#[path = "support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

const UNITS: [&str; 3] = ["common", "rules", "scheduler"];
const BESIDE: [&str; 1] = ["bridge"];

fn staged() -> OwnedDir {
    let dir = OwnedDir::new("scheduler-contracts").unwrap();
    for (name, text) in CONTRACTS.iter() {
        let unit = name.split('/').next().unwrap();
        if !UNITS.contains(&unit) && !BESIDE.contains(&unit) {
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
    let root = contract::root().join("contracts");
    let root = if UNITS.iter().all(|unit| root.join(unit).is_dir()) {
        root
    } else {
        staged.join("contracts")
    };
    UNITS.map(|name| root.join(name)).into()
}

fn example(path: &str) -> Value {
    serde_json::from_str(&CONTRACTS[path]).unwrap()
}

#[tokio::test]
async fn service() {
    let dir = staged();
    let unit = dir.path().join("unit.toml");
    // Seed fleet rules plus `precheck-harvest` so every ok trigger example finds its schedule.
    let mut rules_doc = example("rules/doc.rules.v2.examples/ok/fleet.json");
    rules_doc["schedules"]["precheck-harvest"] = json!({
        "name": "precheck-harvest",
        "spec": {
            "schedule": { "every": { "period": 300, "offset": 0 } },
            "not_after": 120,
            "grace": 120
        },
        "by": "owner",
        "at": "20261206T120000Z"
    });
    let prepare = |player: &mut Player| {
        player.fixtures = Fixtures::new().doc("doc.rules.v2", "rules", rules_doc);
    };
    contract::service_with(&roots(dir.path()), &unit, prepare, |hub| async move {
        hgl_ai_scheduler::start(hub).await
    })
    .await
    .assert_clean();
}

#[tokio::test]
async fn documents() {
    let dir = staged();
    let unit = dir.path().join("unit.toml");
    contract::documents(&roots(dir.path()), &unit, |hub, name| async move {
        let doc = hub
            .doc_get(&name)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("missing {name}"))?;
        rules::validate_rules_doc(&doc.value).map(|_| ())
    })
    .await
    .assert_clean();
}

#[test]
fn compiled_schemas_and_types_match_every_example() {
    for (unit, id) in [
        ("scheduler", "evt.scheduler.tick.v1"),
        ("scheduler", "doc.scheduler.heartbeat.v1"),
        ("scheduler", "req.scheduler.trigger.v1"),
        ("rules", "doc.rules.v2"),
    ] {
        for (dir, ok) in [("ok", true), ("bad", false)] {
            let prefix = format!("{unit}/{id}.examples/{dir}/");
            let mut count = 0;
            for (name, text) in CONTRACTS.iter().filter(|(k, _)| k.starts_with(&prefix)) {
                let v: Value = serde_json::from_str(text).unwrap();
                let value = if id.starts_with("doc.") {
                    &v
                } else {
                    &v["body"]
                };
                assert_eq!(schema::accepts(id, value), ok, "{name}");
                if ok {
                    match id {
                        "evt.scheduler.tick.v1" => {
                            let parsed: TickEvent = serde_json::from_value(value.clone()).unwrap();
                            let back = serde_json::to_value(&parsed).unwrap();
                            assert!(schema::accepts(id, &back), "{name}");
                        }
                        "doc.scheduler.heartbeat.v1" => {
                            let parsed: Hb = serde_json::from_value(value.clone()).unwrap();
                            let back = serde_json::to_value(&parsed).unwrap();
                            assert!(schema::accepts(id, &back), "{name}");
                        }
                        "req.scheduler.trigger.v1" => {
                            let parsed: TriggerBody =
                                serde_json::from_value(value.clone()).unwrap();
                            parsed.check().unwrap();
                        }
                        "doc.rules.v2" => {
                            rules::validate_rules_doc(value).unwrap();
                        }
                        _ => {}
                    }
                }
                count += 1;
            }
            assert!(count > 0, "no examples in {prefix}");
        }
    }
}

/// Proof from #2393 against the real `doc.rules.v2` fleet example: on scripted/paused
/// time every schedule fires with a contract-valid tick, and a tick missed while down
/// fires once on restart.
#[tokio::test]
async fn every_schedule_of_fleet_example_fires_and_missed_tick_fires_once() {
    let mut schemas = Schemas::built();
    let tick_schema = Path::new("contracts/scheduler/evt.scheduler.tick.v1.schema.json");
    let hb_schema = Path::new("contracts/scheduler/doc.scheduler.heartbeat.v1.schema.json");

    let fleet = example("rules/doc.rules.v2.examples/ok/fleet.json");
    let (memory, clock) = MemoryHub::scripted();
    let start_at: Time = "2026-12-18T00:00:00Z".parse().unwrap();
    clock.set(start_at);
    memory
        .connect("rules")
        .doc_create(RULES_DOC, fleet)
        .await
        .unwrap();

    let watcher = memory.connect("watcher");
    let mut ticks = watcher
        .consume("watcher", &[TICK_KIND.to_string()])
        .await
        .unwrap();

    let sched_hub: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
    let (running, driver) = service::start_with(sched_hub, "host-1:1".into())
        .await
        .unwrap();

    // Heartbeat validates against doc.scheduler.heartbeat.v1.
    let hb_doc = watcher
        .doc_get(hgl_ai_scheduler::HB_DOC)
        .await
        .unwrap()
        .unwrap();
    let hb_errors = schemas.validate(hb_schema, &hb_doc.value);
    assert!(hb_errors.is_empty(), "{hb_errors:?}");

    // Advance to 00:05:00Z -> `watch` fires.
    clock.advance(Duration::minutes(5));
    let d1 = ticks.next().await.unwrap().unwrap();
    let m1 = d1.message.clone().unwrap();
    d1.ack().await.unwrap();
    assert!(schemas.validate(tick_schema, &m1.body).is_empty());
    assert_eq!(m1.body["schedule"], "watch");
    assert_eq!(m1.body["due"], "20261218T000500Z");

    // Advance to 02:00:00Z -> both `watch` and `nightly` fire.
    clock.advance(Duration::minutes(115));
    let mut seen = Vec::new();
    for _ in 0..2 {
        let d = ticks.next().await.unwrap().unwrap();
        let m = d.message.clone().unwrap();
        d.ack().await.unwrap();
        let errs = schemas.validate(tick_schema, &m.body);
        assert!(errs.is_empty(), "{errs:?}");
        seen.push(m.body["schedule"].as_str().unwrap().to_string());
    }
    seen.sort();
    assert_eq!(seen, vec!["nightly", "watch"]);

    // Stop scheduler across missed slots (02:05, 02:10) and restart at 02:12 (within 5m grace).
    running.stop().await.unwrap();
    driver.stop().await.unwrap();
    clock.advance(Duration::minutes(12));

    let sched_hub2: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
    let (running2, driver2) = service::start_with(sched_hub2, "host-1:2".into())
        .await
        .unwrap();
    let d3 = ticks.next().await.unwrap().unwrap();
    let m3 = d3.message.clone().unwrap();
    d3.ack().await.unwrap();
    assert!(schemas.validate(tick_schema, &m3.body).is_empty());
    assert_eq!(m3.body["schedule"], "watch");
    assert_eq!(m3.body["due"], "20261218T021000Z");

    running2.stop().await.unwrap();
    driver2.stop().await.unwrap();
}
