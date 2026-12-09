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
use crate::coord::fleet_health::{BusHub, KEY_FLEET_HEALTH, handle_tick};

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
