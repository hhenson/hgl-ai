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
use crate::coord::fleet_health::{BusHub, KEY_FLEET_HEALTH, KEY_OVERDUE, check_now, handle_tick};

fn policy(hosts: &[&str]) -> Fleet {
    Fleet {
        bridge_hosts: hosts
            .iter()
            .map(|h| ((*h).to_string(), BTreeSet::from([Seat::new("w1").unwrap()])))
            .collect(),
        foreground_recipe_alerts: true,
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
    let fleet = policy(&[]);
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
async fn overdue_alert_survives_deployed_ticks_before_and_after_publish() {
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
    let load_active = async || {
        let state = b.state_get(KEY_FLEET_HEALTH).await.unwrap().unwrap();
        let ledger: PreviousLedger = serde_json::from_str(&state.value).unwrap();
        serde_json::to_value(ledger).unwrap()["active"].clone()
    };
    let bridge_fault = load_active().await["missing-bridge:host-b"].clone();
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
    let saved = load_active().await;
    assert_eq!(saved["missing-bridge:host-b"], bridge_fault);
    let pending = &saved[&key];
    let note_id = pending["note_id"].as_str().unwrap();
    assert_eq!(pending["notified"], false);

    // Model the deployed round's ledger writes on real JetStream. Its timeout
    // hides the overdue finding, while a new missing bridge needs a note.
    let deployed_tick = async |host: &str, age| {
        assert!(age < 3600);
        let state = b.state_get(KEY_FLEET_HEALTH).await.unwrap().unwrap();
        let mut legacy: PreviousLedger = serde_json::from_str(&state.value).unwrap();
        assert!(legacy.active.remove(&key).is_some());
        let since = secs_to_stamp(start + age);
        let id = format!("fleet-health-{since}-{}", legacy.next);
        legacy.next += 1;
        let bridge_key = format!("missing-bridge:{host}");
        legacy.active.insert(
            bridge_key.clone(),
            PreviousFault {
                note_id: id.clone(),
                since,
                notified: false,
            },
        );
        let rev = b
            .state_replace(
                KEY_FLEET_HEALTH,
                &serde_json::to_string(&legacy).unwrap(),
                state.revision,
            )
            .await
            .unwrap();
        let note = Note::new(
            s.coord_seat.clone(),
            s.controller.clone(),
            Kind::Note,
            format!("fixture missing bridge {host}"),
        );
        b.send_with_id(&note, &id).await.unwrap();
        legacy.active.get_mut(&bridge_key).unwrap().notified = true;
        b.state_replace(
            KEY_FLEET_HEALTH,
            &serde_json::to_string(&legacy).unwrap(),
            rev,
        )
        .await
        .unwrap();
        assert!(load_active().await[&key].is_null());
    };
    deployed_tick("host-c", 300).await;
    for _ in 0..hgl_ai_bus::BUILD_HISTORY {
        store::recipe_put(&b, recipe, None).await.unwrap();
    }
    assert!(
        store::recipe_get(&b, "demo", Some(revision))
            .await
            .unwrap()
            .is_none()
    );

    // Let the restarted coordinator publish using the original ID. Roll back
    // again before it can record successful delivery in either ledger.
    let peer = bus(&h).await;
    let fleet = policy(&["host-b", "host-c"]);
    let restarted = BusHub {
        bus: &peer,
        fleet: &fleet,
        ..hub
    };
    let save = peer.pause_write_fixture(KEY_OVERDUE, 0);
    tokio::select! {
        _ = save.wait() => {}
        result = check_now(&restarted, start + 600) => panic!("expected a final save, got {result:?}"),
    }
    let notes = controller_notes(&b, &s).await;
    assert_eq!(notes.len(), 3);
    let original = format!("build {id} on mac-a has been running for 81s (threshold 80s)");
    assert!(notes.iter().any(|note| note.body.contains(&original)));
    assert!(
        b.retained_note(Some(&s.controller), 1, note_id)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(&load_active().await[&key], pending);
    deployed_tick("host-d", 601).await;
    let unrelated = load_active().await;

    // The next restart finds the retained note and marks the original incident delivered.
    let peer = bus(&h).await;
    let fleet = policy(&["host-b", "host-c", "host-d"]);
    let restarted = BusHub {
        bus: &peer,
        fleet: &fleet,
        ..hub
    };
    let publish = peer.pause_write_fixture(&subject, 0);
    tokio::select! {
        result = check_now(&restarted, start + 602) => result.unwrap(),
        _ = publish.wait() => panic!("attempted to republish a retained note"),
    }
    let delivered = &load_active().await[&key];
    assert_eq!(delivered["note_id"], note_id);
    assert_eq!(delivered["notified"], true);

    run.status = BuildStatus::Pass;
    store::run_put(&b, &run).await.unwrap();
    check_now(&restarted, start + 900).await.unwrap();
    let settled = load_active().await;
    assert_eq!(settled, unrelated);
    assert_eq!(settled["missing-bridge:host-b"], bridge_fault);
    let recovery = b.state_get(KEY_OVERDUE).await.unwrap().unwrap();
    let recovery: serde_json::Value = serde_json::from_str(&recovery.value).unwrap();
    assert_eq!(recovery["active"], serde_json::json!({}));
    assert_eq!(controller_notes(&b, &s).await.len(), 4);
}

#[tokio::test]
async fn fleet_health_recognizes_a_deployed_replacement_after_its_final_save() {
    reconcile_deployed_replacement(Some(true), false).await;
}

#[tokio::test]
async fn fleet_health_recognizes_a_deployed_replacement_after_its_final_save_conflicts() {
    reconcile_deployed_replacement(Some(false), false).await;
}

#[tokio::test]
async fn fleet_health_shares_a_pending_replacement_id_on_handoff() {
    for resume in [false, true] {
        reconcile_deployed_replacement(None, resume).await;
    }
}

async fn reconcile_deployed_replacement(final_saved: Option<bool>, resume: bool) {
    use hgl_ai_build_client::store;
    use hgl_ai_proto::build::{BuildStatus, Summary};
    use hgl_ai_proto::timer::secs_to_stamp;

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let hub = BusHub {
        bus: &b,
        settings: &s,
        fleet: &policy(&[]),
        turn_timeout: Duration::from_secs(3600),
    };
    let recipe = "repo = 'demo'\n[[step]]\nname = 'test'\nrun = 'true'\ntime = '40s'";
    let (_, revision) = store::recipe_put(&b, recipe, None).await.unwrap();
    let start = 1000;
    let id = "20990101-000001-aaaaaa";
    let overdue = format!("overdue-build:mac-a:{id}");
    let mut run: Summary = serde_json::from_value(serde_json::json!({
        "v": 1, "id": id, "repo": "demo", "host": "mac-a",
        "platform": "macos", "executor": "local", "requester": "w1",
        "status": "running", "recipe_rev": revision,
        "started_at": secs_to_stamp(start), "log_dir": "", "steps": []
    }))
    .unwrap();
    store::run_put(&b, &run).await.unwrap();

    let subject = s.controller.subject();
    let publish = b.pause_write_fixture(&subject, 0);
    tokio::select! {
        _ = publish.wait() => {}
        result = check_now(&hub, start + 81) => panic!("expected a pending send, got {result:?}"),
    }
    assert!(controller_notes(&b, &s).await.is_empty());

    let state = b.state_get(KEY_FLEET_HEALTH).await.unwrap().unwrap();
    let mut legacy: serde_json::Value = serde_json::from_str(&state.value).unwrap();
    let original = legacy["active"]
        .as_object_mut()
        .unwrap()
        .remove(&overdue)
        .unwrap();
    let original_id = original["note_id"].as_str().unwrap();
    assert_eq!(original["notified"], false);

    // At age 600 the deployed timeout hides the build. The same round sends
    // a fault for an unrelated host and commits the removal of the build.
    let next = legacy["next"].as_u64().unwrap();
    let since = secs_to_stamp(start + 600);
    let bridge_id = format!("fleet-health-{since}-{next}");
    let bridge = "missing-bridge:other-host";
    legacy["active"][bridge] = serde_json::json!({
        "note_id": bridge_id, "since": since, "notified": false
    });
    legacy["next"] = (next + 1).into();
    let mut rev = b
        .state_replace(KEY_FLEET_HEALTH, &legacy.to_string(), state.revision)
        .await
        .unwrap();
    let note = Note::new(
        s.coord_seat.clone(),
        s.controller.clone(),
        Kind::Note,
        "fixture missing bridge other-host",
    );
    b.send_with_id(&note, &bridge_id).await.unwrap();
    legacy["active"][bridge]["notified"] = true.into();
    rev = b
        .state_replace(KEY_FLEET_HEALTH, &legacy.to_string(), rev)
        .await
        .unwrap();
    let unrelated = legacy["active"][bridge].clone();

    // At age 3601 the deployed coordinator reserves a fresh incident ID,
    // publishes it, and attempts its final ledger CAS.
    let since = secs_to_stamp(start + 3601);
    let replacement_id = format!("fleet-health-{since}-{}", next + 1);
    assert_ne!(replacement_id, original_id);
    legacy["active"][&overdue] = serde_json::json!({
        "note_id": replacement_id, "since": since, "notified": false
    });
    legacy["next"] = (next + 2).into();
    let rev = b
        .state_replace(KEY_FLEET_HEALTH, &legacy.to_string(), rev)
        .await
        .unwrap();
    let note = Note::new(
        s.coord_seat.clone(),
        s.controller.clone(),
        Kind::Note,
        format!("fixture build {id} on mac-a has been running for 3601s (threshold 3600s)"),
    );
    if let Some(final_saved) = final_saved {
        b.send_with_id(&note, &replacement_id).await.unwrap();
        if !final_saved {
            b.state_replace(KEY_FLEET_HEALTH, &legacy.to_string(), rev)
                .await
                .unwrap();
        }
        legacy["active"][&overdue]["notified"] = true.into();
        let final_save = b
            .state_replace(KEY_FLEET_HEALTH, &legacy.to_string(), rev)
            .await;
        if final_saved {
            final_save.unwrap();
        } else {
            assert!(matches!(
                final_save,
                Err(hgl_ai_bus::BusError::Conflict { .. })
            ));
        }
    }

    let reopened = bus(&h).await;
    let fleet = policy(&["other-host"]);
    let reopened_hub = BusHub {
        bus: &reopened,
        fleet: &fleet,
        ..hub
    };
    if final_saved.is_some() {
        let publish = reopened.pause_write_fixture(&subject, 0);
        tokio::select! {
            result = check_now(&reopened_hub, start + 3602) => result.unwrap(),
            _ = publish.wait() => panic!("attempted to send an already delivered incident"),
        }
    } else {
        check_now(&reopened_hub, start + 3602).await.unwrap();
        assert!(
            b.retained_note(Some(&s.controller), 1, &replacement_id)
                .await
                .unwrap()
                .is_some()
        );
        if resume {
            b.send_with_id(&note, &replacement_id).await.unwrap();
            legacy["active"][&overdue]["notified"] = true.into();
            assert!(matches!(
                b.state_replace(KEY_FLEET_HEALTH, &legacy.to_string(), rev)
                    .await,
                Err(hgl_ai_bus::BusError::Conflict { .. })
            ));
        }
    }
    let state = b.state_get(KEY_FLEET_HEALTH).await.unwrap().unwrap();
    let restored: serde_json::Value = serde_json::from_str(&state.value).unwrap();
    let delivered_id = if final_saved.is_some() {
        original_id
    } else {
        &replacement_id
    };
    assert_eq!(restored["active"][&overdue]["note_id"], delivered_id);
    assert_eq!(restored["active"][&overdue]["notified"], true);
    assert_eq!(restored["active"][bridge], unrelated);
    let recovery = b.state_get(KEY_OVERDUE).await.unwrap().unwrap();
    let recovery: serde_json::Value = serde_json::from_str(&recovery.value).unwrap();
    assert_eq!(
        recovery["active"][&overdue]["fault"]["note_id"],
        original_id
    );
    assert_eq!(recovery["active"][&overdue]["fault"]["notified"], true);

    run.status = BuildStatus::Pass;
    store::run_put(&b, &run).await.unwrap();
    check_now(&reopened_hub, start + 3603).await.unwrap();
    assert_eq!(controller_notes(&b, &s).await.len(), 2);
    let settled = b.state_get(KEY_FLEET_HEALTH).await.unwrap().unwrap();
    let settled: serde_json::Value = serde_json::from_str(&settled.value).unwrap();
    assert!(settled["active"][&overdue].is_null());
    assert_eq!(settled["active"][bridge], unrelated);
}

#[tokio::test]
async fn fleet_health_can_evaluate_other_rows_with_an_unaddressable_recipe_key() {
    use hgl_ai_build_client::store;
    use hgl_ai_proto::build::Summary;
    use hgl_ai_proto::timer::secs_to_stamp;

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let hub = BusHub {
        bus: &b,
        settings: &s,
        fleet: &policy(&[]),
        turn_timeout: Duration::from_secs(3600),
    };
    let recipe = "repo = 'demo'\n[[step]]\nname = 'test'\nrun = 'true'\ntime = '40s'";
    let (_, revision) = store::recipe_put(&b, recipe, None).await.unwrap();
    let start = 1000;
    let builds = [
        ("20990101-000001-aaaaaa", "demo..archive"),
        ("20990101-000001-bbbbbb", "demo"),
    ];
    for (id, repo) in builds {
        let row: Summary = serde_json::from_value(serde_json::json!({
            "v": 1, "id": id, "repo": repo, "host": "mac-a",
            "platform": "macos", "executor": "local", "requester": "w1",
            "status": "running", "recipe_rev": revision,
            "started_at": secs_to_stamp(start), "log_dir": "", "steps": []
        }))
        .unwrap();
        store::run_put(&b, &row).await.unwrap();
    }
    check_now(&hub, start + 81).await.unwrap();
    let notes = controller_notes(&b, &s).await;
    assert_eq!(notes.len(), 1);
    assert!(notes[0].body.contains(builds[1].0));

    check_now(&hub, start + 3601).await.unwrap();
    let notes = controller_notes(&b, &s).await;
    assert_eq!(notes.len(), 2);
    let expected = format!(
        "build {} on mac-a has been running for 3601s (threshold 3600s)",
        builds[0].0
    );
    assert!(notes.iter().any(|note| note.body.contains(&expected)));
}

#[tokio::test]
async fn fleet_health_adopts_a_shared_pending_alert_below_the_recipe_threshold() {
    use hgl_ai_build_client::store;
    use hgl_ai_proto::build::{BuildStatus, Summary};
    use hgl_ai_proto::timer::secs_to_stamp;

    for published in [false, true] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let s = settings();
        let hub = BusHub {
            bus: &b,
            settings: &s,
            fleet: &policy(&[]),
            turn_timeout: Duration::from_secs(3600),
        };
        let recipe = "repo = 'demo'\n[[step]]\nname = 'test'\nrun = 'true'\ntime = '1h'";
        let (_, revision) = store::recipe_put(&b, recipe, None).await.unwrap();
        let start = 1000;
        let id = "20990101-000001-aaaaaa";
        let key = format!("overdue-build:mac-a:{id}");
        let mut run: Summary = serde_json::from_value(serde_json::json!({
            "v": 1, "id": id, "repo": "demo", "host": "mac-a",
            "platform": "macos", "executor": "local", "requester": "w1",
            "status": "running", "recipe_rev": revision,
            "started_at": secs_to_stamp(start), "log_dir": "", "steps": []
        }))
        .unwrap();
        store::run_put(&b, &run).await.unwrap();
        let since = secs_to_stamp(start + 3601);
        let note_id = format!("fleet-health-{since}-0");
        let ledger = serde_json::json!({
            "next": 1, "active": { (key): { "note_id": note_id, "since": since, "notified": false } }
        });
        b.state_replace(KEY_FLEET_HEALTH, &ledger.to_string(), 0)
            .await
            .unwrap();
        if published {
            let note = Note::new(
                s.coord_seat.clone(),
                s.controller.clone(),
                Kind::Note,
                "deployed alert",
            );
            b.send_with_id(&note, &note_id).await.unwrap();
        }
        check_now(&hub, start + 3900).await.unwrap();
        let note = b
            .retained_note(Some(&s.controller), 1, &note_id)
            .await
            .unwrap()
            .unwrap();
        if !published {
            assert!(note.note.body.contains("3601s (threshold 3600s)"));
        }
        run.status = BuildStatus::Pass;
        store::run_put(&b, &run).await.unwrap();
        check_now(&hub, start + 4200).await.unwrap();
        assert_eq!(controller_notes(&b, &s).await.len(), 1);
        let entry = b.state_get(KEY_OVERDUE).await.unwrap().unwrap();
        let recovery: serde_json::Value = serde_json::from_str(&entry.value).unwrap();
        assert_eq!(recovery["active"], serde_json::json!({}));
    }
}

#[tokio::test]
async fn fleet_health_rolls_back_to_retention_without_recipe_thresholds() {
    for cut in [Some(false), Some(true), None] {
        for evicted in [false, true] {
            Box::pin(staged_rollback(cut, evicted)).await;
        }
    }
}

async fn staged_rollback(cut: Option<bool>, evicted: bool) {
    use hgl_ai_build_client::store;
    use hgl_ai_proto::build::{BuildStatus, Summary};
    use hgl_ai_proto::timer::secs_to_stamp;

    let Some(h) = hub() else { return };
    let outgoing_bus = bus(&h).await;
    let rollback_bus = bus(&h).await;
    let s = settings();
    let enabled = BusHub {
        bus: &outgoing_bus,
        settings: &s,
        fleet: &policy(&[]),
        turn_timeout: Duration::from_secs(3600),
    };
    let rollback = BusHub {
        bus: &rollback_bus,
        fleet: &Fleet::default(),
        ..enabled
    };
    let recipe = "repo = 'demo'\n[[step]]\nname = 'test'\nrun = 'true'\ntime = '40s'";
    let (_, revision) = store::recipe_put(&outgoing_bus, recipe, None)
        .await
        .unwrap();
    let start = 1000;
    let id = "20990101-000001-aaaaaa";
    let key = format!("overdue-build:mac-a:{id}");
    let mut run: Summary = serde_json::from_value(serde_json::json!({
        "v": 1, "id": id, "repo": "demo", "host": "mac-a",
        "platform": "macos", "executor": "local", "requester": "w1",
        "status": "running", "recipe_rev": revision,
        "started_at": secs_to_stamp(start), "log_dir": "", "steps": []
    }))
    .unwrap();
    store::run_put(&outgoing_bus, &run).await.unwrap();
    check_now(&rollback, start + 81).await.unwrap();
    assert!(outgoing_bus.state_get(KEY_OVERDUE).await.unwrap().is_none());
    assert!(controller_notes(&outgoing_bus, &s).await.is_empty());

    let pause = cut.map(|published| {
        if published {
            outgoing_bus.pause_write_fixture(KEY_OVERDUE, 1)
        } else {
            outgoing_bus.pause_write_fixture(&s.controller.subject(), 0)
        }
    });
    let outgoing = check_now(&enabled, start + 81);
    tokio::pin!(outgoing);
    if let Some(pause) = &pause {
        tokio::select! {
            _ = pause.wait() => {}
            result = &mut outgoing => panic!("expected an interrupted publish, got {result:?}"),
        }
    } else {
        (&mut outgoing).await.unwrap();
    }

    let state = outgoing_bus
        .state_get(KEY_FLEET_HEALTH)
        .await
        .unwrap()
        .unwrap();
    let ledger: serde_json::Value = serde_json::from_str(&state.value).unwrap();
    let note_id = ledger["active"][&key]["note_id"].as_str().unwrap();
    if evicted {
        for _ in 0..hgl_ai_bus::BUILD_HISTORY {
            store::recipe_put(&rollback_bus, recipe, None)
                .await
                .unwrap();
        }
        assert!(
            store::recipe_get(&rollback_bus, "demo", Some(revision))
                .await
                .unwrap()
                .is_none()
        );
    }
    // During rollback, the existing incident can finish while the
    // unconfigured coordinator stays quiet about unrelated new faults.
    let mut unrelated = run.clone();
    unrelated.id = "20990101-000001-bbbbbb".into();
    unrelated.recipe_rev = None;
    store::run_put(&rollback_bus, &unrelated).await.unwrap();
    check_now(&rollback, start + 600).await.unwrap();
    if let Some(pause) = &pause {
        // The interrupted publisher resumes after recovery saved its final
        // state. Both publishers address the same broker identity.
        let (result, _) = tokio::join!(outgoing, pause.wait());
        assert!(matches!(
            result,
            Err(crate::Error::Bus(hgl_ai_bus::BusError::Conflict { .. }))
        ));
    }
    check_now(&rollback, start + 3601).await.unwrap();
    assert!(
        rollback_bus
            .retained_note(Some(&s.controller), 1, note_id)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(controller_notes(&rollback_bus, &s).await.len(), 1);
    run.status = BuildStatus::Pass;
    store::run_put(&rollback_bus, &run).await.unwrap();
    check_now(&rollback, start + 3602).await.unwrap();
    let entry = rollback_bus.state_get(KEY_OVERDUE).await.unwrap().unwrap();
    let recovery: serde_json::Value = serde_json::from_str(&entry.value).unwrap();
    assert_eq!(recovery["active"], serde_json::json!({}));
    assert_eq!(controller_notes(&rollback_bus, &s).await.len(), 1);
}

#[tokio::test]
async fn fleet_health_delivers_and_recovers_without_recipe_reads_during_rollout() {
    use hgl_ai_build_client::{fleet_health, store};
    use hgl_ai_proto::build::{Summary, recipe_key};
    use hgl_ai_proto::timer::secs_to_stamp;

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let enabled = BusHub {
        bus: &b,
        settings: &s,
        fleet: &policy(&[]),
        turn_timeout: Duration::from_secs(3600),
    };
    let inventory = Fleet {
        foreground_recipe_alerts: false,
        ..policy(&["mac-a"])
    };
    let disabled = BusHub {
        fleet: &inventory,
        ..enabled
    };
    let recipe = "repo = 'demo'\n[[step]]\nname = 'test'\nrun = 'true'\ntime = '40s'";
    let (_, revision) = store::recipe_put(&b, recipe, None).await.unwrap();
    let start = 10_000;
    let pinned = "20990101-000001-aaaaaa";
    let unrelated = "20990101-000001-bbbbbb";
    let running = |id, started, recipe_rev| -> Summary {
        serde_json::from_value(serde_json::json!({
            "v": 1, "id": id, "repo": "demo", "host": "mac-a",
            "platform": "macos", "executor": "local", "requester": "w1",
            "status": "running", "recipe_rev": recipe_rev,
            "started_at": secs_to_stamp(started), "log_dir": "", "steps": []
        }))
        .unwrap()
    };
    store::run_put(&b, &running(pinned, start, Some(revision)))
        .await
        .unwrap();

    let publish = b.pause_write_fixture(&s.controller.subject(), 0);
    tokio::select! {
        _ = publish.wait() => {}
        result = check_now(&enabled, start + 81) => panic!("expected a pending alert, got {result:?}"),
    }
    let state = b.state_get(KEY_FLEET_HEALTH).await.unwrap().unwrap();
    let ledger: serde_json::Value = serde_json::from_str(&state.value).unwrap();
    let key = format!("overdue-build:mac-a:{pinned}");
    let note_id = ledger["active"][&key]["note_id"].as_str().unwrap();
    assert_eq!(ledger["active"][&key]["notified"], false);
    assert!(controller_notes(&b, &s).await.is_empty());
    store::run_put(&b, &running(unrelated, start - 3400, None))
        .await
        .unwrap();
    b.host_put(
        &serde_json::from_value(serde_json::json!({
            "host": "mac-a", "updated_at": secs_to_stamp(start + 600),
            "seats": [], "memcap_gb": 64, "work_root_free_gb": 100
        }))
        .unwrap(),
    )
    .await
    .unwrap();

    // Leave the pinned read blocked throughout the default-off tick.
    let lookup_key = format!("before-revision:{}", recipe_key("demo"));
    let lookup = b.pause_write_fixture(&lookup_key, 0);
    tokio::select! {
        result = check_now(&disabled, start + 600) => result.unwrap(),
        _ = lookup.wait() => panic!("the default-off tick tried to fetch a pinned recipe"),
    }
    let notes = controller_notes(&b, &s).await;
    assert_eq!(notes.len(), 2);
    assert!(notes.iter().any(|note| note.body.contains(&format!(
        "build {unrelated} on mac-a has been running for 4000s (threshold 3600s)"
    ))));
    let recovered = b
        .retained_note(Some(&s.controller), 1, note_id)
        .await
        .unwrap()
        .unwrap();
    assert!(recovered.note.body.contains("81s (threshold 80s)"));

    // The same read remains available to callers that use recipe thresholds.
    let now = chrono::DateTime::from_timestamp(start + 600, 0).unwrap();
    let diagnostics = bus(&h).await;
    let snapshot = fleet_health::read(&diagnostics, now).await.unwrap();
    assert_eq!(
        snapshot.local_run_timeouts.get(pinned),
        Some(&Duration::from_secs(80))
    );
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
