//! hgl-ai#1423: scheduler ticks reach the durable `fleet-health` subscriber, and a fixture
//! fault reaches the controller once. Live NATS JetStream, scripted time.

use std::collections::BTreeSet;

use hgl_ai_bus::scheduler::{BusSchedulerBackend, SchedulerEngine};
use hgl_ai_bus::timers::TimerStore;
use hgl_ai_bus::{BusTickSource, ScriptedClock, TickSubscriber};
use hgl_ai_config::Fleet;
use hgl_ai_proto::timer::{
    DesiredSchedule, SCHEDULE_FLEET_HEALTH, Schedule, ScheduleSource, ScheduleSpec, TimerName,
};

use super::*;
use crate::coord::fleet_health::{BusHub, KEY_FLEET_HEALTH, check_now, handle_tick};

fn policy(hosts: &[&str]) -> Fleet {
    Fleet {
        bridge_hosts: hosts
            .iter()
            .map(|h| ((*h).to_string(), BTreeSet::from([Seat::new("w1").unwrap()])))
            .collect(),
        ..Fleet::default()
    }
}

async fn controller_notes(b: &Bus, s: &crate::Settings) -> Vec<Note> {
    b.read_page(std::slice::from_ref(&s.controller), 1, 50)
        .await
        .unwrap()
        .0
        .into_iter()
        .map(|n| n.note)
        .collect()
}

#[tokio::test]
async fn overdue_local_builds_are_reported_once_with_their_host_without_inventory() {
    use hgl_ai_build_client::store;
    use hgl_ai_proto::build::Summary;
    use hgl_ai_proto::timer::secs_to_stamp;

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let fleet = Fleet::default();
    let hub = || BusHub {
        bus: &b,
        settings: &s,
        fleet: &fleet,
        turn_timeout: Duration::from_secs(3600),
    };
    let recipe = r#"
repo = "demo"
[[step]]
name = "quick"
run = "true"
time = "10s"
[[step]]
name = "long"
run = "true"
time = "40s"
[[step]]
name = "linux-only"
platforms = ["linux"]
run = "true"
time = "5m"
"#;
    let (_, revision) = store::recipe_put(&b, recipe, None).await.unwrap();
    store::recipe_put(&b, &recipe.replace("40s", "5m"), None)
        .await
        .unwrap();

    let start = 1000;
    let builds = [
        ("20990101-000001-aaaaaa", "mac-a"),
        ("20990101-000001-bbbbbb", "mac-b"),
    ];
    for (id, host) in builds {
        let run: Summary = serde_json::from_value(serde_json::json!({
            "v": 1, "id": id, "repo": "demo", "host": host,
            "platform": "macos", "executor": "local", "requester": "w1",
            "status": "running", "recipe_rev": revision,
            "started_at": secs_to_stamp(start), "log_dir": "", "steps": []
        }))
        .unwrap();
        store::run_put(&b, &run).await.unwrap();
    }
    check_now(&hub(), start + 80).await.unwrap();
    assert!(controller_notes(&b, &s).await.is_empty());

    for now in [start + 81, start + 81, start + 100] {
        check_now(&hub(), now).await.unwrap();
    }
    let notes = controller_notes(&b, &s).await;
    assert_eq!(notes.len(), builds.len());
    for (id, host) in builds {
        let expected = format!("build {id} on {host} has been running for 81s (threshold 80s)");
        assert_eq!(
            notes.iter().filter(|n| n.body.contains(&expected)).count(),
            1
        );
    }

    let active = async || {
        let state = b.state_get(KEY_FLEET_HEALTH).await.unwrap().unwrap();
        let ledger: serde_json::Value = serde_json::from_str(&state.value).unwrap();
        ledger["active"].clone()
    };
    let reported = active().await;
    let replacement = recipe.replace("40s", "5m");
    for _ in 0..hgl_ai_bus::BUILD_HISTORY {
        store::recipe_put(&b, &replacement, None).await.unwrap();
    }
    assert!(
        store::recipe_get(&b, "demo", Some(revision))
            .await
            .unwrap()
            .is_none()
    );

    check_now(&hub(), start + 600).await.unwrap();
    let interim = active().await;
    check_now(&hub(), start + 3601).await.unwrap();
    assert_eq!(controller_notes(&b, &s).await.len(), builds.len());
    assert_eq!(interim, reported);
    assert_eq!(active().await, reported);

    let (id, host) = builds[0];
    let mut settled = store::run_get(&b, id).await.unwrap().unwrap();
    settled.status = hgl_ai_proto::build::BuildStatus::Pass;
    store::run_put(&b, &settled).await.unwrap();
    check_now(&hub(), start + 3602).await.unwrap();
    let mut expected = reported;
    assert!(
        expected
            .as_object_mut()
            .unwrap()
            .remove(&format!("overdue-build:{host}:{id}"))
            .is_some()
    );
    assert_eq!(active().await, expected);
    assert_eq!(controller_notes(&b, &s).await.len(), builds.len());
}

#[tokio::test]
async fn a_pending_overdue_alert_survives_recipe_eviction_and_a_failed_final_save() {
    use std::collections::BTreeMap;

    use hgl_ai_build_client::store;
    use hgl_ai_proto::build::{BuildStatus, Summary};
    use hgl_ai_proto::timer::secs_to_stamp;

    // The previous binary rejects unknown fields at both levels.
    #[derive(serde::Deserialize, serde::Serialize)]
    #[serde(deny_unknown_fields)]
    struct PreviousLedger {
        #[serde(default)]
        nightly_through: i64,
        next: u64,
        active: BTreeMap<String, PreviousFault>,
    }

    #[derive(serde::Deserialize, serde::Serialize)]
    #[serde(deny_unknown_fields)]
    struct PreviousFault {
        note_id: String,
        since: String,
        notified: bool,
    }

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let fleet = policy(&["host-b"]);
    let hub = BusHub {
        bus: &b,
        settings: &s,
        fleet: &fleet,
        turn_timeout: Duration::from_secs(3600),
    };
    let recipe = "repo = 'demo'\n[[step]]\nname = 'test'\nrun = 'true'\ntime = '40s'";
    let (_, revision) = store::recipe_put(&b, recipe, None).await.unwrap();
    let start = 1000;
    let id = "20990101-000001-aaaaaa";
    let mut run: Summary = serde_json::from_value(serde_json::json!({
        "v": 1, "id": id, "repo": "demo", "host": "mac-a",
        "platform": "macos", "executor": "local", "requester": "w1",
        "status": "running", "recipe_rev": revision,
        "started_at": secs_to_stamp(start), "log_dir": "", "steps": []
    }))
    .unwrap();
    store::run_put(&b, &run).await.unwrap();
    check_now(&hub, start + 10).await.unwrap();
    let load_active = async |b: &Bus| {
        let state = b.state_get(KEY_FLEET_HEALTH).await.unwrap().unwrap();
        let ledger: PreviousLedger = serde_json::from_str(&state.value).unwrap();
        serde_json::to_value(ledger).unwrap()["active"].clone()
    };
    let bridge_fault = load_active(&b).await["missing-bridge:host-b"].clone();
    assert_eq!(bridge_fault["notified"], true);

    // Stop the first coordinator after the initial ledger save, before note submission.
    let subject = s.controller.subject();
    let publish = b.pause_write_fixture(&subject, 0);
    tokio::select! {
        _ = publish.wait() => {}
        result = check_now(&hub, start + 81) => panic!("expected a pending send, got {result:?}"),
    }
    assert_eq!(controller_notes(&b, &s).await.len(), 1);
    let key = format!("overdue-build:mac-a:{id}");
    let saved = load_active(&b).await;
    assert_eq!(saved["missing-bridge:host-b"], bridge_fault);
    let pending = &saved[&key];
    let note_id = pending["note_id"].as_str().unwrap();
    assert_eq!(pending["notified"], false);
    for _ in 0..hgl_ai_bus::BUILD_HISTORY {
        store::recipe_put(&b, recipe, None).await.unwrap();
    }
    assert!(
        store::recipe_get(&b, "demo", Some(revision))
            .await
            .unwrap()
            .is_none()
    );

    // Let the restarted coordinator publish using the original ID, then lose the final CAS.
    let peer = bus(&h).await;
    let restarted = BusHub { bus: &peer, ..hub };
    let save = peer.pause_write_fixture(KEY_FLEET_HEALTH, 0);
    let retry = check_now(&restarted, start + 600);
    tokio::pin!(retry);
    tokio::select! {
        _ = save.wait() => {}
        result = &mut retry => panic!("expected a final save, got {result:?}"),
    }
    let notes = controller_notes(&b, &s).await;
    assert_eq!(notes.len(), 2);
    let original = format!("build {id} on mac-a has been running for 81s (threshold 80s)");
    assert!(notes.iter().any(|note| note.body.contains(&original)));
    assert!(
        b.retained_note(Some(&s.controller), 1, note_id)
            .await
            .unwrap()
            .is_some()
    );
    let state = b.state_get(KEY_FLEET_HEALTH).await.unwrap().unwrap();
    b.state_replace(KEY_FLEET_HEALTH, &state.value, state.revision)
        .await
        .unwrap();
    let (result, _) = tokio::join!(retry, save.wait());
    assert!(result.is_err());
    assert_eq!(load_active(&b).await, saved);

    // The next restart finds the retained note and marks the original incident delivered.
    let peer = bus(&h).await;
    let restarted = BusHub { bus: &peer, ..hub };
    let publish = peer.pause_write_fixture(&subject, 0);
    tokio::select! {
        result = check_now(&restarted, start + 601) => result.unwrap(),
        _ = publish.wait() => panic!("attempted to republish a retained note"),
    }
    let delivered = &load_active(&b).await[&key];
    assert_eq!(delivered["note_id"], note_id);
    assert_eq!(delivered["notified"], true);

    run.status = BuildStatus::Pass;
    store::run_put(&b, &run).await.unwrap();
    check_now(&restarted, start + 900).await.unwrap();
    let settled = load_active(&b).await;
    assert!(settled[&key].is_null());
    assert_eq!(settled["missing-bridge:host-b"], bridge_fault);
    assert_eq!(controller_notes(&b, &s).await.len(), 2);
}

#[tokio::test]
async fn a_scheduled_tick_delivers_a_fixture_fault_to_the_controller_once() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let name = TimerName::new(SCHEDULE_FLEET_HEALTH).unwrap();
    let desired = vec![DesiredSchedule {
        name,
        source: ScheduleSource::Config,
        spec: ScheduleSpec {
            schedule: Schedule::Every {
                period: 300,
                offset: 0,
            },
            not_after: 120,
            grace: 60,
        },
        registered_at: None,
    }];
    let store = TimerStore::try_acquire(&b, "fleet-health-test:1")
        .await
        .unwrap();
    let mut backend = BusSchedulerBackend::new(&b, store);
    let mut engine = SchedulerEngine::new("fleet-health-test:1", desired);
    let clock = ScriptedClock::new(1000);
    let mut ticks = async |at: i64| {
        clock.set(at);
        engine.step(&mut backend, at).await.unwrap().ticks_published
    };
    assert_eq!(ticks(1000).await, 0, "reconcile only");

    let fault = policy(&["host-a"]);
    let healthy = policy(&[]);
    let open = async || {
        TickSubscriber::durable(&b, SCHEDULE_FLEET_HEALTH, [SCHEDULE_FLEET_HEALTH])
            .await
            .unwrap()
            .with_clock(clock.clone())
    };
    let handle = async |sub: &mut TickSubscriber<BusTickSource<'_>, ScriptedClock>,
                        fleet: &Fleet| {
        let hub = BusHub {
            bus: &b,
            settings: &s,
            fleet,
            turn_timeout: Duration::from_secs(3600),
        };
        let tick = sub
            .next(Duration::from_secs(5))
            .await
            .unwrap()
            .expect("a tick");
        assert_eq!(tick.schedule(), SCHEDULE_FLEET_HEALTH);
        handle_tick(&tick, &hub, &clock).await.unwrap();
    };

    // First tick: the missing bridge is a new fault and reaches the controller.
    let mut sub = open().await;
    assert_eq!(ticks(1210).await, 1);
    handle(&mut sub, &fault).await;
    let notes = controller_notes(&b, &s).await;
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].sender, s.coord_seat);
    assert!(
        notes[0]
            .body
            .starts_with("[coord] Priority: fleet-health fault: bridge host-a has no heartbeat"),
        "{}",
        notes[0].body
    );

    // A continued fault and a restarted subscriber stay silent.
    assert_eq!(ticks(1510).await, 1);
    handle(&mut sub, &fault).await;
    drop(sub);
    let mut restarted = open().await;
    assert_eq!(ticks(1810).await, 1);
    handle(&mut restarted, &fault).await;
    assert_eq!(controller_notes(&b, &s).await.len(), 1);
    let ledger = b.state_get(KEY_FLEET_HEALTH).await.unwrap().unwrap();
    assert!(
        ledger.value.contains("missing-bridge:host-a"),
        "{}",
        ledger.value
    );

    // Healthy clears it; the fault returning is new.
    assert_eq!(ticks(2110).await, 1);
    handle(&mut restarted, &healthy).await;
    assert_eq!(controller_notes(&b, &s).await.len(), 1);
    assert_eq!(ticks(2410).await, 1);
    handle(&mut restarted, &fault).await;
    assert_eq!(controller_notes(&b, &s).await.len(), 2);
}
