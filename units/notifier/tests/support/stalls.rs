//! Stalls (`evt.watcher.stall.v2`) and tick re-notification (`evt.scheduler.tick.v1`),
//! on the hub in memory with scripted time (no sleeps).

use super::*;
use hgl_ai_kit::{Clock as _, clock::utc_stamp};
use hgl_ai_notifier::{schema, stall};

fn stall_example(name: &str) -> Value {
    let path = format!("watcher/evt.watcher.stall.v2.examples/ok/{name}.json");
    serde_json::from_str(&CONTRACTS[&path]).unwrap()
}

impl Fleet {
    fn inject_stall(&self, event: &Value) -> hgl_ai_kit::Place {
        let bytes = serde_json::to_vec(event).unwrap();
        self.bus.inject(stall::KIND, bytes)
    }

    async fn publish_stall(&self, id: &str, about: About, body: Value) {
        let mut draft = Draft::new(stall::KIND, body).id(id);
        (draft.v, draft.about) = (2, Some(about));
        let watcher = self.bus.connect("watcher");
        watcher.publish(draft).await.unwrap();
    }

    async fn tick(&self, id: &str, schedule: &str, seq: u64, not_after_secs: i64) {
        let now = self.clock.now();
        let body = json!({
            "schedule": schedule,
            "seq": seq,
            "due": utc_stamp(now),
            "not_after": utc_stamp(now + Duration::seconds(not_after_secs)),
        });
        let draft = Draft::new(stall::TICK, body).id(id);
        let scheduler = self.bus.connect("scheduler");
        scheduler.publish(draft).await.unwrap();
    }
}

/// Every `ok` example of `evt.watcher.stall.v2` is accepted and every `bad` example of
/// `evt.watcher.stall.v2` and `evt.scheduler.tick.v1` is refused.
#[tokio::test]
async fn all_v2_stall_examples_are_accepted_and_bad_examples_rejected() {
    let fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let mut ok_count = 0_usize;
    let mut bad_count = 0_usize;
    for (name, text) in CONTRACTS.iter() {
        let Some(rest) = name.strip_prefix("watcher/evt.watcher.stall.v2.examples/") else {
            continue;
        };
        let value: Value = serde_json::from_str(text).unwrap();
        let place = fleet.inject_stall(&value);
        let status = up
            .running
            .wait(|s| s.handled.iter().any(|(at, ..)| *at == place))
            .await;
        let mut found = status.handled.iter();
        let (_, _, outcome) = found.find(|(at, ..)| *at == place).unwrap();
        if rest.starts_with("ok/") {
            assert_eq!(*outcome, Handled::Done, "{name}");
            ok_count += 1;
        } else {
            assert!(
                matches!(outcome, Handled::Refused(_)),
                "{name}: {outcome:?}"
            );
            let id = value["env"]["id"].as_str().unwrap_or_default();
            assert_eq!(fleet.item(id).await, None, "{name}");
            bad_count += 1;
        }
    }
    assert!(ok_count > 0 && bad_count > 0);
    // Every produced item matches `doc.notifier.item.v1`.
    let hub = fleet.notifier();
    let keys = hub.doc_keys("doc.notifier.item.").await.unwrap();
    assert!(!keys.is_empty());
    for key in &keys {
        let doc = hub.doc_get(key).await.unwrap().unwrap();
        assert!(schema::accepts("doc.notifier.item.v1", &doc.value), "{key}");
        let title = doc.value["title"].as_str().unwrap();
        assert!(title.starts_with("stall: "), "{key}: {title}");
    }
    // Bad `evt.scheduler.tick.v1` examples are refused too.
    let mut bad_ticks = 0_usize;
    for (name, text) in CONTRACTS.iter() {
        if !name.starts_with("scheduler/evt.scheduler.tick.v1.examples/bad/") {
            continue;
        }
        let place = fleet.bus.inject(stall::TICK, text.as_bytes().to_vec());
        let status = up
            .running
            .wait(|s| s.handled.iter().any(|(at, ..)| *at == place))
            .await;
        let mut found = status.handled.iter();
        let (_, _, outcome) = found.find(|(at, ..)| *at == place).unwrap();
        assert!(
            matches!(outcome, Handled::Refused(_)),
            "{name}: {outcome:?}"
        );
        bad_ticks += 1;
    }
    assert!(bad_ticks > 0);
}

/// Only stalls matching a `doc.rules.v2` `urgent` row are pushed.
#[tokio::test]
async fn urgent_rules_filter_which_stalls_are_pushed() {
    let mut fleet = Fleet::new(&[]).await;
    fleet
        .rule(
            "urgent",
            json!([
                {
                    "event": "evt.watcher.stall",
                    "when": { "kind": ["disk"], "level": ["critical"] }
                },
                {
                    "event": "evt.watcher.stall",
                    "when": { "kind": ["ready_stalled"], "on": ["landing"] }
                },
            ]),
        )
        .await;
    let mut up = fleet.start().await;

    // Review stall and low disk match no urgent row: quiet.
    let review = stall_example("ready-stalled");
    fleet.inject_stall(&review);
    assert_eq!(
        handled(&mut up, "coord-ready-stalled-5d1c0a9e").await,
        Handled::Done
    );
    fleet
        .publish_stall(
            "disk-low-1",
            About::default(),
            json!({
                "kind": "disk", "host": "host-a", "level": "low",
                "free_gb": 300, "min_free_gb": 200
            }),
        )
        .await;
    assert_eq!(handled(&mut up, "disk-low-1").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(
        fleet.check("stalls").await,
        (Level::Ok, "no active stall".into())
    );

    // Landing stall and critical disk match: pushed immediately.
    let landing = stall_example("ready-stalled-landing");
    fleet.inject_stall(&landing);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent.title,
        "stall: hgl-ai#2410 waiting on landing since 20261218T203000Z"
    );
    assert_eq!(sent.priority, Priority::Urgent);
    assert_eq!(sent.link, "https://forge.example/o/hgl-ai/issues/2410");
    assert_eq!(
        handled(&mut up, "coord-ready-stalled-5d1c0a97").await,
        Handled::Done
    );
    fleet
        .settled("coord-ready-stalled-5d1c0a97", "sent", "")
        .await;

    fleet
        .publish_stall(
            "disk-crit-1",
            About::default(),
            json!({
                "kind": "disk", "host": "host-a", "level": "critical",
                "free_gb": 50, "min_free_gb": 200
            }),
        )
        .await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent.title,
        "stall: host-a disk critical (50 GB free, min 200 GB)"
    );
    assert_eq!(sent.priority, Priority::Urgent);
    assert_eq!(handled(&mut up, "disk-crit-1").await, Handled::Done);
    fleet.settled("disk-crit-1", "sent", "").await;
    assert_eq!(
        fleet.check("stalls").await,
        (
            Level::Ok,
            "2 active stalls tracked for re-notification".into()
        )
    );
}

/// Initial push, deduplication within backoff, doubling re-notification on later `watch`
/// ticks while open, silence once resolved, and fresh push if the stall recurs.
#[tokio::test]
async fn an_active_stall_renotifies_on_later_ticks_and_clears_when_resolved() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let mut landing = stall_example("ready-stalled-landing");

    // t = 0: initial push.
    fleet.inject_stall(&landing);
    let first = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        first.title,
        "stall: hgl-ai#2410 waiting on landing since 20261218T203000Z"
    );
    assert_eq!(
        handled(&mut up, "coord-ready-stalled-5d1c0a97").await,
        Handled::Done
    );
    fleet
        .settled("coord-ready-stalled-5d1c0a97", "sent", "")
        .await;

    // t = 5m: watch tick within 1h repeat wait -> no re-push; repeated stall -> deduplicated.
    fleet.after(300);
    fleet.tick("tick-watch-1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-watch-1").await, Handled::Done);
    fleet.after(1);
    landing["env"]["id"] = json!("landing-2");
    fleet.inject_stall(&landing);
    assert_eq!(handled(&mut up, "landing-2").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // t = 30m: unrelated schedule tick neither pushes nor clears the watch cycle.
    fleet.after(1500);
    fleet.tick("tick-nightly-1", "nightly", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-nightly-1").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // t = 1h (3600s): watch tick sees stall active and repeat wait elapsed -> re-push #1.
    fleet.after(1799);
    fleet.tick("tick-watch-2", "watch", 2, 300).await;
    let repush = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        repush.title,
        "stall still open: hgl-ai#2410 waiting on landing since 20261218T203000Z"
    );
    assert_eq!(repush.link, "https://forge.example/o/hgl-ai/issues/2410");
    assert_eq!(handled(&mut up, "tick-watch-2").await, Handled::Done);
    let expected_id = stall::reminder_id("tick-watch-2", &stall::key(&landing["body"]));
    let item = fleet.settled(&expected_id, "sent", "").await;
    assert!(schema::accepts("doc.notifier.item.v1", &item));

    // Watcher reports stall again right after tick 2 -> deduplicated; next wait doubled to 2h.
    fleet.after(1);
    landing["env"]["id"] = json!("landing-3");
    fleet.inject_stall(&landing);
    assert_eq!(handled(&mut up, "landing-3").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // t = 2h (only 1h since re-push #1, wait is 2h) -> no push.
    fleet.after(3599);
    fleet.tick("tick-watch-3", "watch", 3, 300).await;
    assert_eq!(handled(&mut up, "tick-watch-3").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    fleet.after(1);
    landing["env"]["id"] = json!("landing-4");
    fleet.inject_stall(&landing);
    assert_eq!(handled(&mut up, "landing-4").await, Handled::Done);

    // t = 3h (2h since re-push #1) -> re-push #2.
    fleet.after(3599);
    fleet.tick("tick-watch-4", "watch", 4, 300).await;
    let repush2 = fleet.attempts.recv().await.unwrap();
    assert_eq!(repush2.title, repush.title);
    assert_eq!(handled(&mut up, "tick-watch-4").await, Handled::Done);

    // Now the stall resolves: no watcher report arrives after tick 4.
    // Next watch tick clears it and stays silent thereafter.
    fleet.after(300);
    fleet.tick("tick-watch-5", "watch", 5, 300).await;
    assert_eq!(handled(&mut up, "tick-watch-5").await, Handled::Done);
    assert_eq!(
        fleet.check("stalls").await,
        (Level::Ok, "no active stall".into())
    );
    fleet.after(28_800);
    fleet.tick("tick-watch-6", "watch", 6, 300).await;
    assert_eq!(handled(&mut up, "tick-watch-6").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // If the same stall recurs later, it is pushed immediately as a fresh stall.
    landing["env"]["id"] = json!("landing-5");
    fleet.inject_stall(&landing);
    let fresh = fleet.attempts.recv().await.unwrap();
    assert_eq!(fresh.title, first.title);
}

/// `doc.rules.stall_limits` `disk_alert_every` governs disk stall re-notification cadence.
#[tokio::test]
async fn disk_stall_respects_rules_disk_alert_every() {
    let mut fleet = Fleet::new(&[]).await;
    fleet
        .rule("stall_limits", json!({ "disk_alert_every": "10m" }))
        .await;
    let mut up = fleet.start().await;
    let disk = json!({
        "kind": "disk", "host": "host-a", "level": "critical",
        "free_gb": 120, "min_free_gb": 200
    });
    fleet
        .publish_stall("disk-1", About::default(), disk.clone())
        .await;
    let first = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        first.title,
        "stall: host-a disk critical (120 GB free, min 200 GB)"
    );
    assert_eq!(handled(&mut up, "disk-1").await, Handled::Done);
    fleet.settled("disk-1", "sent", "").await;

    // At 9m: too early for 10m cadence.
    fleet.after(540);
    fleet.tick("tick-1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-1").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    fleet.publish_stall("d2", About::default(), disk).await;
    assert_eq!(handled(&mut up, "d2").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // At 10m: re-pushed per `disk_alert_every`.
    fleet.after(60);
    fleet.tick("tick-2", "watch", 2, 300).await;
    let repush = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        repush.title,
        "stall still open: host-a disk critical (120 GB free, min 200 GB)"
    );
}

/// Restarting persists active stalls; replaying a watch tick or sending an expired one
/// neither duplicates notifications nor falsely clears active stalls.
#[tokio::test]
async fn restart_and_replayed_or_expired_ticks_stay_idempotent() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let landing = stall_example("ready-stalled-landing");
    fleet.inject_stall(&landing);
    fleet.attempts.recv().await.unwrap();
    assert_eq!(
        handled(&mut up, "coord-ready-stalled-5d1c0a97").await,
        Handled::Done
    );
    fleet
        .settled("coord-ready-stalled-5d1c0a97", "sent", "")
        .await;

    // Restart notifier while stall is active.
    up.stop().await;
    let mut up = fleet.start().await;
    assert_eq!(
        fleet.check("stalls").await,
        (
            Level::Ok,
            "1 active stall tracked for re-notification".into()
        )
    );

    // An expired watch tick (`not_after` in the past) is dropped without pushing or clearing.
    fleet.after(3600);
    let stale_tick = json!({
        "env": {
            "id": "tick-stale", "kind": "evt.scheduler.tick", "v": 1,
            "time": "20261218T000500Z", "sender": "scheduler"
        },
        "body": {
            "schedule": "watch", "seq": 1,
            "due": "20261218T000500Z", "not_after": "20261218T001000Z"
        }
    });
    fleet
        .bus
        .inject(stall::TICK, serde_json::to_vec(&stale_tick).unwrap());
    assert_eq!(handled(&mut up, "tick-stale").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // Fresh watch tick at 1h triggers re-push once.
    let tick_at_1h = json!({
        "env": {
            "id": "tick-watch-1h", "kind": "evt.scheduler.tick", "v": 1,
            "time": utc_stamp(fleet.clock.now()), "sender": "scheduler"
        },
        "body": {
            "schedule": "watch", "seq": 2,
            "due": utc_stamp(fleet.clock.now()),
            "not_after": utc_stamp(fleet.clock.now() + Duration::seconds(300))
        }
    });
    let bytes = serde_json::to_vec(&tick_at_1h).unwrap();
    fleet.bus.inject(stall::TICK, bytes.clone());
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "tick-watch-1h").await, Handled::Done);
    let expected_id = stall::reminder_id("tick-watch-1h", &stall::key(&landing["body"]));
    fleet.settled(&expected_id, "sent", "").await;

    // Replaying the same tick id neither pushes again nor clears the stall.
    let replay = fleet.bus.inject(stall::TICK, bytes);
    up.running
        .wait(|s| s.handled.iter().any(|(at, ..)| at.seq == replay.seq))
        .await;
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(
        fleet.check("stalls").await,
        (
            Level::Ok,
            "1 active stall tracked for re-notification".into()
        )
    );
}

/// A stall wakes the deputy when a `wakes` row names `evt.watcher.stall`.
#[tokio::test]
async fn a_stall_wakes_the_deputy() {
    let rows = json!([{
        "event": "evt.watcher.stall",
        "when": { "kind": ["ready_stalled"] },
        "stage": "beside",
        "per_day": 10
    }]);
    let mut fleet = Fleet::waking(rows, 0).await;
    let mut up = fleet.start().await;
    let landing = stall_example("ready-stalled-landing");
    fleet.inject_stall(&landing);
    fleet.attempts.recv().await.unwrap();
    assert_eq!(
        handled(&mut up, "coord-ready-stalled-5d1c0a97").await,
        Handled::Done
    );
    let notes = fleet.noted(1).await;
    assert!(schema::accepts("note.wake.v1", &notes[0].body));
    assert_eq!(notes[0].body["event"]["kind"], "evt.watcher.stall");
    assert_eq!(notes[0].body["event"]["id"], "coord-ready-stalled-5d1c0a97");
}
