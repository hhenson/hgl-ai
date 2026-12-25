//! Stalls (`evt.watcher.stall.v2`) and tick re-notification (`evt.scheduler.tick.v1`),
//! on the hub in memory with scripted time (no sleeps).

use super::*;
use hgl_ai_kit::{Clock as _, clock::utc_stamp};
use hgl_ai_notifier::{schema, stall};

fn stall_example(name: &str) -> Value {
    let path = format!("watcher/evt.watcher.stall.v2.examples/ok/{name}.json");
    serde_json::from_str(&CONTRACTS[&path]).unwrap()
}

fn pr_doc(repo: &str, number: u64, head: &str, waits: Option<Value>) -> Value {
    let mut v = json!({
        "repo": repo,
        "number": number,
        "head": head,
        "draft": false,
        "bot": "clean",
        "unresolved": 0,
        "checks": "pass",
        "updated": "20261218T000000Z",
        "folded": { "place": 1, "id": format!("pr-{repo}-{number}") },
    });
    if let Some(waits) = waits {
        v["waits"] = waits;
    }
    assert!(schema::accepts("doc.state.pr.v1", &v), "{v}");
    v
}

fn host_doc(host: &str, free_gb: u64, min_free_gb: u64) -> Value {
    let v = json!({
        "host": host,
        "free_measured": true,
        "work_root_free_gb": free_gb,
        "min_free_gb": min_free_gb,
        "folded": { "place": 1, "id": format!("host-{host}") },
    });
    assert!(schema::accepts("doc.state.host.v1", &v), "{v}");
    v
}

fn host_drain_doc(host: &str, boot: &str, hold: u64, outcome: &str) -> Value {
    let v = json!({
        "host": host,
        "boot": boot,
        "drain": { "hold": hold, "boot": boot, "outcome": outcome },
        "folded": { "place": 1, "id": format!("host-drain-{host}-{hold}") },
    });
    assert!(schema::accepts("doc.state.host.v1", &v), "{v}");
    v
}

fn seat_doc(issue: u64, state: &str, binding_number: u64, pending: Vec<Value>) -> Value {
    let mut v = json!({
        "parts": { "kind": "worker", "role": "impl", "repo": "hgl-ai", "issue": issue },
        "role": "implementor",
        "runtime": "claude",
        "family": "claude",
        "model": "claude-opus-5-5",
        "host": "host-a",
        "state": state,
        "task": { "repo": "hgl-ai", "issue": issue },
        "binding": {
            "number": binding_number,
            "host": "host-a",
            "account": "claude-b",
            "model": "claude-opus-5-5",
            "level": "full",
        },
        "folded": { "place": 1, "id": format!("seat-{issue}-{state}") },
    });
    if !pending.is_empty() {
        v["pending"] = Value::Array(pending);
    }
    assert!(schema::accepts("doc.state.seat.v2", &v), "{v}");
    v
}

fn task_doc(issue: u64, landed: bool) -> Value {
    let mut v = json!({
        "repo": "hgl-ai",
        "issue": issue,
        "folded": { "place": 1, "id": format!("task-{issue}") },
    });
    if landed {
        v["landed"] = json!({ "place": 2 });
    }
    assert!(schema::accepts("doc.state.task.v1", &v), "{v}");
    v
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

    async fn stall_tick(&self, id: &str, schedule: &str, seq: u64, not_after_secs: i64) {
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

    async fn set_state_doc(&self, name: &str, value: Value) {
        let state = self.bus.connect("state");
        match state.doc_get(name).await.unwrap() {
            Some(doc) => state.doc_update(name, value, doc.revision).await.unwrap(),
            None => state.doc_create(name, value).await.unwrap(),
        };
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

/// State-backed stall: re-notifies with doubling backoff while `doc.state.pr` confirms the
/// wait is open, records truthful `stall` provenance (without violating `source.id == id`),
/// clears with zero extra push on resolution or a newer wait `since` on the same head, and
/// alerts immediately on recurrence.
#[tokio::test]
async fn state_backed_stall_renotifies_and_clears_without_extra_push_on_resolution() {
    let mut fleet = Fleet::new(&[]).await;
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let pr_key = "doc.state.pr.hgl-ai.2410";
    let wait = json!({ "on": "landing", "since": "20261218T203000Z" });
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2410, head, Some(wait.clone())))
        .await;
    let mut up = fleet.start().await;
    let mut landing = stall_example("ready-stalled-landing");

    // t = 0: initial push.
    let initial_place = fleet.inject_stall(&landing);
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

    // t = 5m: watch tick within 1h repeat wait -> quiet; unrelated tick -> ignored.
    fleet.after(300);
    fleet.stall_tick("tick-watch-1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-watch-1").await, Handled::Done);
    fleet.after(1500);
    fleet.stall_tick("tick-nightly-1", "nightly", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-nightly-1").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // t = 1h (3600s): watch tick confirms active wait in `doc.state.pr` -> re-push #1.
    fleet.after(1800);
    fleet.stall_tick("tick-watch-2", "watch", 2, 300).await;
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
    // Synthetic item omits `source` (keeping `source.id == id` inviolate) and records
    // truthful stall provenance in `stall`.
    assert_eq!(item["id"], expected_id);
    assert!(item.get("source").is_none());
    assert_eq!(
        item["stall"],
        json!({
            "key": stall::key(&landing["body"]),
            "event_id": "coord-ready-stalled-5d1c0a97",
            "event_seq": initial_place.seq,
        })
    );

    // t = 2h (only 1h since re-push #1, wait doubled to 2h) -> quiet.
    fleet.after(3600);
    fleet.stall_tick("tick-watch-3", "watch", 3, 300).await;
    assert_eq!(handled(&mut up, "tick-watch-3").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // t = 2h30m: a NEW landing wait with a later `since` replaces the old wait on the SAME head.
    fleet.after(1800);
    let newer_wait = json!({ "on": "landing", "since": "20261218T230000Z" });
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2410, head, Some(newer_wait)))
        .await;

    // t = 3h: due tick clears the obsolete `203000Z` alert without inheriting it for `230000Z`!
    fleet.after(1800);
    fleet.stall_tick("tick-watch-4", "watch", 4, 300).await;
    assert_eq!(handled(&mut up, "tick-watch-4").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(
        fleet.check("stalls").await,
        (Level::Ok, "no active stall".into())
    );

    // Fresh `ready_stalled` for the newer `since` alerts immediately as a new initial stall.
    landing["env"]["id"] = json!("landing-new-since");
    landing["body"]["since"] = json!("20261218T230000Z");
    fleet.inject_stall(&landing);
    let fresh = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        fresh.title,
        "stall: hgl-ai#2410 waiting on landing since 20261218T230000Z"
    );
    assert_eq!(handled(&mut up, "landing-new-since").await, Handled::Done);

    // Clearing `waits` resolves it cleanly at the next tick with zero extra push.
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2410, head, None))
        .await;
    fleet.after(3600);
    fleet.stall_tick("tick-watch-5", "watch", 5, 300).await;
    assert_eq!(handled(&mut up, "tick-watch-5").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(
        fleet.check("stalls").await,
        (Level::Ok, "no active stall".into())
    );
}

/// Gate `not_run_wait` reconciles current platform ids and title from `doc.state.pr`,
/// keeps detail intact on suppressed subsets, clears when all named work settles (even if
/// unrelated work remains on the same `main`), and build/run keys distinguish `since`.
#[tokio::test]
async fn not_run_wait_gate_and_seat_keys_match_v2_contract() {
    let mut fleet = Fleet::new(&[]).await;
    let head = "081758b904176822cd468d609fe391b124fd07d3";
    let main = "dd89230b3cad6c215c3fa63ace259db25906413a";
    let pr_key = "doc.state.pr.hgl-ai.2420";
    let initial_wait = json!({
        "on": "gate",
        "since": "20261218T164107Z",
        "result": "not-run",
        "main": main,
        "platforms": [
            {
                "platform": "linux-arm64",
                "id": "20261218-172959-0c1d2e",
                "reason": "no builder",
                "work": "build"
            },
            {
                "platform": "linux-x86_64",
                "id": "20261218-172240-4b5c6d",
                "build": "20261127-083000-3fa9c1",
                "reason": "no tester",
                "work": "test"
            }
        ]
    });
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2420, head, Some(initial_wait)))
        .await;
    let mut up = fleet.start().await;

    // Initial gate stall pushes at once.
    let gate1 = stall_example("not-run-wait-gate");
    fleet.inject_stall(&gate1);
    let first = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        first.title,
        "stall: hgl-ai#2420 gate not run (linux-arm64, linux-x86_64) since 20261218T164107Z"
    );
    assert_eq!(
        handled(&mut up, "stall-not-run-gate-2420-dd89230b").await,
        Handled::Done
    );

    // Quiet ticks do not clear a single-report gate stall while `doc.state.pr` holds it.
    fleet.after(300);
    fleet.stall_tick("tick-g1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-g1").await, Handled::Done);
    assert_eq!(
        fleet.check("stalls").await,
        (
            Level::Ok,
            "1 active stall tracked for re-notification".into()
        )
    );

    // Work changes in `doc.state.pr`: old ids settle and new `3b4c5d` appears on `linux-arm64`.
    let new_work_wait = json!({
        "on": "gate",
        "since": "20261218T175530Z",
        "result": "not-run",
        "main": main,
        "platforms": [
            {
                "platform": "linux-arm64",
                "id": "20261218-175530-3b4c5d",
                "reason": "no builder",
                "work": "build"
            }
        ]
    });
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2420, head, Some(new_work_wait)))
        .await;

    // New work on the same gate attempt (`not-run-wait-gate-new-work.json`) alerts immediately.
    let gate2 = stall_example("not-run-wait-gate-new-work");
    fleet.inject_stall(&gate2);
    let second = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        second.title,
        "stall: hgl-ai#2420 gate not run (linux-arm64) since 20261218T175530Z"
    );
    assert_eq!(
        handled(&mut up, "stall-not-run-gate-2420-dd89230b-3b4c5d").await,
        Handled::Done
    );

    // Suppressed subset of already-named gate ids neither pushes nor overwrites saved detail.
    let mut subset = gate1.clone();
    subset["env"]["id"] = json!("gate-subset-replay");
    fleet.inject_stall(&subset);
    assert_eq!(handled(&mut up, "gate-subset-replay").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // After repeat wait with NO further watcher event, tick re-pushes reconciled live detail!
    fleet.after(3600);
    fleet.stall_tick("tick-g2", "watch", 2, 300).await;
    let repush = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        repush.title,
        "stall still open: hgl-ai#2420 gate not run (linux-arm64) since 20261218T175530Z"
    );
    assert_eq!(handled(&mut up, "tick-g2").await, Handled::Done);

    // All named work settles, leaving only an unrelated new id on the same `main`: clears!
    let unrelated_wait = json!({
        "on": "gate",
        "since": "20261218T190000Z",
        "result": "not-run",
        "main": main,
        "platforms": [
            {
                "platform": "macos-arm64",
                "id": "20261218-190000-9f8e7d",
                "reason": "no builder",
                "work": "build"
            }
        ]
    });
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2420, head, Some(unrelated_wait)))
        .await;
    fleet.after(7200);
    fleet.stall_tick("tick-g3", "watch", 3, 300).await;
    assert_eq!(handled(&mut up, "tick-g3").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(
        fleet.check("stalls").await,
        (Level::Ok, "no active stall".into())
    );

    // `not_run_wait` build with a new `since` gets a fresh alert inside backoff.
    let mut build1 = stall_example("not-run-wait");
    fleet.inject_stall(&build1);
    fleet.attempts.recv().await.unwrap();
    assert_eq!(
        handled(&mut up, "stall-not-run-impl-1-1042").await,
        Handled::Done
    );
    build1["env"]["id"] = json!("stall-not-run-impl-1-retry");
    build1["body"]["since"] = json!("20261218T170500Z");
    fleet.inject_stall(&build1);
    let retried = fleet.attempts.recv().await.unwrap();
    assert!(
        retried
            .title
            .starts_with("stall: impl-1 waiting on not-run")
    );
}

/// Seat transitions from `units/state/src/fleet.rs`: `bound_after_task` clears when
/// `state == "cleared"` and `pending` becomes empty, and `handover_open` clears once
/// `binding.number >= to` even when the seat has moved on to `busy` or `idle`.
#[tokio::test]
async fn seat_clearing_and_handover_transitions_resolve_without_false_repeats() {
    let mut fleet = Fleet::new(&[]).await;
    let seat_key = "doc.state.seat.worker.impl.hgl-ai.2448";
    let pending = vec![json!({ "number": 1, "host": "host-b" })];
    fleet
        .set_state_doc(seat_key, seat_doc(2448, "cleared", 2, pending))
        .await;
    let mut up = fleet.start().await;

    // `bound_after_task`: active while `pending` is non-empty, repeats at 1h.
    let bound = stall_example("bound-after-task");
    fleet.inject_stall(&bound);
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "watch-1").await, Handled::Done);

    fleet.after(3600);
    fleet.stall_tick("tick-seat-1", "watch", 1, 300).await;
    let repush = fleet.attempts.recv().await.unwrap();
    let want = "stall still open: impl-hgl-ai#2448";
    assert!(repush.title.starts_with(want));
    assert_eq!(handled(&mut up, "tick-seat-1").await, Handled::Done);

    // Released copy leaves `pending` empty while keeping `state = "cleared"` -> resolves!
    fleet
        .set_state_doc(seat_key, seat_doc(2448, "cleared", 2, vec![]))
        .await;
    fleet.after(7200);
    fleet.stall_tick("tick-seat-2", "watch", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-seat-2").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(
        fleet.check("stalls").await,
        (Level::Ok, "no active stall".into())
    );

    // `handover_open`: confirmed handover that moves to `busy` or `idle` resolves cleanly.
    for (idx, settled_state) in ["busy", "idle"].into_iter().enumerate() {
        fleet
            .set_state_doc(seat_key, seat_doc(2448, "bound", 1, vec![]))
            .await;
        let mut handover = stall_example("handover-open");
        let ev_id = format!("handover-{settled_state}");
        handover["env"]["id"] = json!(ev_id);
        fleet.inject_stall(&handover);
        fleet.attempts.recv().await.unwrap();
        assert_eq!(handled(&mut up, &ev_id).await, Handled::Done);

        fleet
            .set_state_doc(seat_key, seat_doc(2448, settled_state, 2, vec![]))
            .await;
        fleet.after(3600);
        let tick_id = format!("tick-handover-{idx}");
        fleet
            .stall_tick(&tick_id, "watch", (idx + 3) as u64, 300)
            .await;
        assert_eq!(handled(&mut up, &tick_id).await, Handled::Done);
        assert!(fleet.attempts.try_recv().is_err());
        assert_eq!(
            fleet.check("stalls").await,
            (Level::Ok, "no active stall".into())
        );
    }
}

/// Current-state verification clears obsolete conditions: a `low` disk alert clears when
/// free space drops into `critical`, `reboot_pending` clears on a superseding `not-stopped`
/// drain on the same boot, and `unbound_work` clears once `doc.state.task` records `landed`.
#[tokio::test]
async fn disk_level_reboot_drain_and_landed_task_clear_obsolete_stalls() {
    let mut fleet = Fleet::new(&[]).await;
    fleet
        .rule(
            "urgent",
            json!([
                {
                    "event": "evt.watcher.stall",
                    "when": { "kind": ["disk"], "level": ["low", "critical"] }
                },
                {
                    "event": "evt.watcher.stall",
                    "when": { "kind": ["reboot_pending", "unbound_work"] }
                },
            ]),
        )
        .await;
    fleet
        .set_state_doc("doc.state.host.host-d", host_doc("host-d", 300, 200))
        .await;
    fleet
        .set_state_doc(
            "doc.state.host.build-1",
            host_drain_doc("build-1", "20261218T040000Z", 6, "stopped"),
        )
        .await;
    fleet
        .set_state_doc("doc.state.task.hgl-ai.2448", task_doc(2448, false))
        .await;
    let mut up = fleet.start().await;

    // 1. Low disk alert pushed while host is in `low` band (200 <= 300 < 400).
    fleet
        .publish_stall(
            "disk-low-d",
            About::default(),
            json!({
                "kind": "disk", "host": "host-d", "level": "low",
                "free_gb": 300, "min_free_gb": 200
            }),
        )
        .await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "disk-low-d").await, Handled::Done);

    // 2. Reboot pending pushed while `drain.outcome == "stopped"`.
    fleet
        .publish_stall(
            "reboot-b1",
            About::default(),
            json!({
                "kind": "reboot_pending",
                "host": "build-1",
                "boot": "20261218T040000Z",
                "since": "20261218T150000Z",
                "limit": { "name": "reboot_pending", "seconds": 900 }
            }),
        )
        .await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "reboot-b1").await, Handled::Done);

    // 3. Unbound work pushed while task has neither `closed_at` nor `landed`.
    let unbound = stall_example("unbound-work");
    fleet.inject_stall(&unbound);
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "watch-0").await, Handled::Done);

    // Transition all three:
    // - host-d drops to `critical` (50 < 200) and reports `critical`;
    // - build-1 gets a superseding `not-stopped` drain on the SAME boot;
    // - task 2448 lands (`landed` set, still without `closed_at`).
    fleet
        .set_state_doc("doc.state.host.host-d", host_doc("host-d", 50, 200))
        .await;
    fleet
        .publish_stall(
            "disk-crit-d",
            About::default(),
            json!({
                "kind": "disk", "host": "host-d", "level": "critical",
                "free_gb": 50, "min_free_gb": 200
            }),
        )
        .await;
    let crit = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        crit.title,
        "stall: host-d disk critical (50 GB free, min 200 GB)"
    );
    assert_eq!(handled(&mut up, "disk-crit-d").await, Handled::Done);

    fleet
        .set_state_doc(
            "doc.state.host.build-1",
            host_drain_doc("build-1", "20261218T040000Z", 7, "not-stopped"),
        )
        .await;
    fleet
        .set_state_doc("doc.state.task.hgl-ai.2448", task_doc(2448, true))
        .await;

    // Due tick at 1h: `low`, `reboot_pending`, and `unbound_work` ALL clear; ONLY `critical` repeats!
    fleet.after(3600);
    fleet.stall_tick("tick-obsolete-1", "watch", 1, 300).await;
    let repush = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        repush.title,
        "stall still open: host-d disk critical (50 GB free, min 200 GB)"
    );
    assert_eq!(handled(&mut up, "tick-obsolete-1").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(
        fleet.check("stalls").await,
        (
            Level::Ok,
            "1 active stall tracked for re-notification".into()
        )
    );
}

/// Failed repeat reminder is dropped when the stall resolves so channel recovery (even
/// across a restart) never delivers a stale "still open" notification.
#[tokio::test]
async fn failed_repeat_is_dropped_on_resolution_before_channel_recovery() {
    // 1st attempt (initial push) succeeds; 2nd attempt (repeat reminder) fails.
    let mut fleet = Fleet::new(&[None, Some("down")]).await;
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let pr_key = "doc.state.pr.hgl-ai.2410";
    let wait = json!({ "on": "landing", "since": "20261218T203000Z" });
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2410, head, Some(wait.clone())))
        .await;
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

    // t = 1h: due tick creates reminder, channel fails -> stays unsent.
    fleet.after(3600);
    fleet.stall_tick("tick-fail-1", "watch", 1, 300).await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "tick-fail-1").await, Handled::Done);
    let rem_id = stall::reminder_id("tick-fail-1", &stall::key(&landing["body"]));
    fleet.settled(&rem_id, "unsent", "down").await;

    // Stall resolves before retry fires!
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2410, head, None))
        .await;
    fleet.after(10);
    fleet.stall_tick("tick-clear-2", "watch", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-clear-2").await, Handled::Done);
    assert_eq!(fleet.item(&rem_id).await.unwrap()["state"], "dropped");

    // Channel recovers and process restarts; advance past retry backoff -> never sent!
    up.stop().await;
    let _up = fleet.start().await;
    fleet.after(3600);
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(fleet.item(&rem_id).await.unwrap()["state"], "dropped");
}

/// If a process stops after creating an unsent reminder item but BEFORE `finish_tick`
/// commits it to `doc.notifier.stalls`, resolution still drops the reminder via its own
/// `stall` association — both on startup `restore` and on a later tick after restart.
#[tokio::test]
async fn uncommitted_failed_reminder_is_dropped_after_crash_and_resolution() {
    let mut fleet = Fleet::new(&[]).await;
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let pr_key = "doc.state.pr.hgl-ai.2410";
    let wait = json!({ "on": "landing", "since": "20261218T203000Z" });
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2410, head, Some(wait.clone())))
        .await;
    let mut up = fleet.start().await;
    let landing = stall_example("ready-stalled-landing");
    let place = fleet.inject_stall(&landing);
    fleet.attempts.recv().await.unwrap();
    assert_eq!(
        handled(&mut up, "coord-ready-stalled-5d1c0a97").await,
        Handled::Done
    );
    fleet
        .settled("coord-ready-stalled-5d1c0a97", "sent", "")
        .await;
    up.stop().await;

    // Simulate a crash after `tell_item` failed on channel and BEFORE `finish_tick` ran:
    // `rem_a`, `rem_b`, and `rem_c` are uncommitted unsent reminders carrying `stall`
    // provenance, with NO ids recorded in `doc.notifier.stalls`.
    let key = stall::key(&landing["body"]);
    let hub = fleet.notifier();
    let now_stamp = utc_stamp(fleet.clock.now());
    let future_retry = utc_stamp(fleet.clock.now() + Duration::seconds(600));
    let make_reminder = |rem_id: &str, next_at: &str| {
        let doc = json!({
            "id": rem_id,
            "title": "stall still open: hgl-ai#2410 waiting on landing since 20261218T203000Z",
            "priority": "urgent",
            "link": "https://forge.example/o/hgl-ai/issues/2410",
            "stall": {
                "key": key,
                "event_id": "coord-ready-stalled-5d1c0a97",
                "event_seq": place.seq,
            },
            "state": "unsent",
            "failures": [{ "kind": "ntfy", "reason": "down" }],
            "created_at": now_stamp,
            "next_at": next_at,
        });
        assert!(schema::accepts("doc.notifier.item.v1", &doc));
        doc
    };

    // Case 1: state resolves BEFORE restart while ledger still has the active stall ->
    // `restore` checks current state and drops `rem_a` before channel recovery can send it.
    let rem_a = stall::reminder_id("tick-crashed-a", &key);
    hub.doc_create(
        &format!("doc.notifier.item.{rem_a}"),
        make_reminder(&rem_a, &now_stamp),
    )
    .await
    .unwrap();
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2410, head, None))
        .await;
    let up = fleet.start().await;
    fleet.after(10);
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(fleet.item(&rem_a).await.unwrap()["state"], "dropped");
    up.stop().await;

    // Case 2: state is STILL open on restart -> `rem_b` restores into the queue, original
    // tick expires, THEN state resolves and a later watch tick drops `rem_b` via `stall.key`.
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2410, head, Some(wait)))
        .await;
    let rem_b = stall::reminder_id("tick-crashed-b", &key);
    hub.doc_create(
        &format!("doc.notifier.item.{rem_b}"),
        make_reminder(&rem_b, &future_retry),
    )
    .await
    .unwrap();
    let mut up = fleet.start().await;
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2410, head, None))
        .await;
    fleet.after(10);
    fleet.stall_tick("tick-after-crash", "watch", 9, 300).await;
    assert_eq!(handled(&mut up, "tick-after-crash").await, Handled::Done);
    assert_eq!(fleet.item(&rem_b).await.unwrap()["state"], "dropped");
    up.stop().await;

    // Case 3: stall is already cleared from `doc.notifier.stalls` -> `restore` drops an
    // orphaned unsent reminder `rem_c` on startup before channel recovery can send it.
    let rem_c = stall::reminder_id("tick-crashed-c", &key);
    hub.doc_create(
        &format!("doc.notifier.item.{rem_c}"),
        make_reminder(&rem_c, &now_stamp),
    )
    .await
    .unwrap();
    let _up = fleet.start().await;
    fleet.after(1200);
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(fleet.item(&rem_c).await.unwrap()["state"], "dropped");
}

/// `disk_alert_every` governs disk repeat cadence; extreme durations never panic; oversized
/// unknown fields or 40 short extra scalars never crowd out rule fields or evict active state.
#[tokio::test]
async fn disk_stall_respects_rules_bounds_overflow_and_keeps_active_state_on_large_body() {
    let mut fleet = Fleet::new(&[]).await;
    fleet
        .rule("stall_limits", json!({ "disk_alert_every": "10m" }))
        .await;
    fleet
        .set_state_doc("doc.state.host.host-a", host_doc("host-a", 120, 200))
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
    fleet.stall_tick("tick-1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-1").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // At 10m: re-pushed per `disk_alert_every`.
    fleet.after(60);
    fleet.stall_tick("tick-2", "watch", 2, 300).await;
    let repush = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        repush.title,
        "stall still open: host-a disk critical (120 GB free, min 200 GB)"
    );
    assert_eq!(handled(&mut up, "tick-2").await, Handled::Done);

    // Disk recovers in `doc.state.host` -> cleared at next tick without pushing.
    fleet
        .set_state_doc("doc.state.host.host-a", host_doc("host-a", 250, 200))
        .await;
    fleet.after(1800);
    fleet.stall_tick("tick-3", "watch", 3, 300).await;
    assert_eq!(handled(&mut up, "tick-3").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(
        fleet.check("stalls").await,
        (Level::Ok, "no active stall".into())
    );

    // Huge `disk_alert_every` and large ~900 KiB unknown extra field: no panic, active
    // deduplication state stays compact and suppresses a second report inside backoff.
    fleet
        .rule(
            "stall_limits",
            json!({ "disk_alert_every": "10000000000000000" }),
        )
        .await;
    let huge = json!({
        "kind": "disk", "host": "host-b", "level": "critical",
        "free_gb": 10, "min_free_gb": 200,
        "unknown_payload": "z".repeat(900_000),
    });
    fleet
        .publish_stall("disk-huge-1", About::default(), huge.clone())
        .await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "disk-huge-1").await, Handled::Done);
    let hub = fleet.notifier();
    let ledger = hub.doc_get(stall::RECORD).await.unwrap().unwrap();
    assert!(ledger.value.to_string().len() < 16_384);
    assert_eq!(
        fleet.check("stalls").await,
        (
            Level::Ok,
            "1 active stall tracked for re-notification".into()
        )
    );
    fleet
        .publish_stall("disk-huge-2", About::default(), huge)
        .await;
    assert_eq!(handled(&mut up, "disk-huge-2").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
}

/// 40 short unknown scalar fields on a valid stall never crowd out a rule-matched `free_gb`
/// field, so subsequent ticks keep the stall active and re-notify when due.
#[tokio::test]
async fn many_extra_scalars_do_not_crowd_out_rule_fields_or_clear_stall() {
    let mut fleet = Fleet::new(&[]).await;
    fleet
        .rule(
            "urgent",
            json!([{
                "event": "evt.watcher.stall",
                "when": { "kind": ["disk"], "free_gb": ["12"] }
            }]),
        )
        .await;
    fleet
        .set_state_doc("doc.state.host.host-e", host_doc("host-e", 12, 200))
        .await;
    let mut up = fleet.start().await;

    let mut body = serde_json::Map::new();
    for n in 0..40 {
        body.insert(format!("a{n:02}"), json!("extra"));
    }
    body.insert("kind".into(), json!("disk"));
    body.insert("host".into(), json!("host-e"));
    body.insert("level".into(), json!("critical"));
    body.insert("free_gb".into(), json!(12));
    body.insert("min_free_gb".into(), json!(200));

    fleet
        .publish_stall("disk-extras-1", About::default(), Value::Object(body))
        .await;
    let first = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        first.title,
        "stall: host-e disk critical (12 GB free, min 200 GB)"
    );
    assert_eq!(handled(&mut up, "disk-extras-1").await, Handled::Done);

    // Tick at 5m does NOT falsely clear it; tick at 1h re-pushes.
    fleet.after(300);
    fleet.stall_tick("tick-ex-1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-ex-1").await, Handled::Done);
    assert_eq!(
        fleet.check("stalls").await,
        (
            Level::Ok,
            "1 active stall tracked for re-notification".into()
        )
    );

    fleet.after(3300);
    fleet.stall_tick("tick-ex-2", "watch", 2, 300).await;
    let repush = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        repush.title,
        "stall still open: host-e disk critical (12 GB free, min 200 GB)"
    );
    assert_eq!(handled(&mut up, "tick-ex-2").await, Handled::Done);
}

/// Without a backing `doc.state.*` document, re-notification waits for a fresh watcher
/// report after backoff (never pushing prematurely on a tick) and clears after a quiet cycle.
#[tokio::test]
async fn non_state_backed_stall_waits_for_fresh_watcher_report_and_clears_when_quiet() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let mut queued = stall_example("queued-build");

    fleet.inject_stall(&queued);
    let first = fleet.attempts.recv().await.unwrap();
    assert!(
        first
            .title
            .starts_with("stall: build 20261218-164830-8a0f32")
    );
    assert_eq!(
        handled(&mut up, "stall-queued-20261218-164830-8a0f32").await,
        Handled::Done
    );

    // At 1h: tick arrives before watcher runs -> does NOT prematurely push from stale report.
    fleet.after(3600);
    fleet.stall_tick("tick-q1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-q1").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // Fresh watcher report at 1h+1s confirms stall is still open -> re-pushes now!
    fleet.after(1);
    queued["env"]["id"] = json!("queued-2");
    fleet.inject_stall(&queued);
    let repush = fleet.attempts.recv().await.unwrap();
    let want = "stall still open: build 20261218-164830-8a0f32";
    assert!(repush.title.starts_with(want));
    assert_eq!(handled(&mut up, "queued-2").await, Handled::Done);

    // Quiet watch cycle clears it.
    fleet.after(300);
    fleet.stall_tick("tick-q2", "watch", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-q2").await, Handled::Done);
    fleet.after(300);
    fleet.stall_tick("tick-q3", "watch", 3, 300).await;
    assert_eq!(handled(&mut up, "tick-q3").await, Handled::Done);
    assert_eq!(
        fleet.check("stalls").await,
        (Level::Ok, "no active stall".into())
    );
}

/// Restarting persists active stalls; replaying a watch tick or sending an expired one
/// neither duplicates notifications nor falsely clears active stalls.
#[tokio::test]
async fn restart_and_replayed_or_expired_ticks_stay_idempotent() {
    let mut fleet = Fleet::new(&[]).await;
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let wait = json!({ "on": "landing", "since": "20261218T203000Z" });
    fleet
        .set_state_doc(
            "doc.state.pr.hgl-ai.2410",
            pr_doc("hgl-ai", 2410, head, Some(wait)),
        )
        .await;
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

/// With a matching `wakes` row at stage `instead` whose hold exceeds `stall_repeat_min_seconds`,
/// a due `watch` tick never bypasses the hold while the initial item waits for the deputy.
#[tokio::test]
async fn an_instead_hold_blocks_tick_reminders_until_the_hold_ends() {
    let rows = json!([{
        "event": "evt.watcher.stall",
        "when": { "kind": ["ready_stalled"] },
        "stage": "instead",
        "minutes": 60,
        "per_day": 10
    }]);
    let mut fleet = Fleet::waking(rows, 5).await;
    let mut s = settings();
    s.tuning.stall_repeat_min_seconds = 600;
    fleet.live = Arc::new(Live::fixed(s));
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let wait = json!({ "on": "landing", "since": "20261218T203000Z" });
    fleet
        .set_state_doc(
            "doc.state.pr.hgl-ai.2410",
            pr_doc("hgl-ai", 2410, head, Some(wait)),
        )
        .await;
    let mut up = fleet.start().await;
    let landing = stall_example("ready-stalled-landing");

    // t = 0: initial stall is held for the deputy until t = 60m.
    fleet.inject_stall(&landing);
    assert_eq!(
        handled(&mut up, "coord-ready-stalled-5d1c0a97").await,
        Handled::Done
    );
    assert!(fleet.attempts.try_recv().is_err());

    // t = 15m (past 10m repeat wait, still inside 60m hold!): tick must NOT push a reminder.
    fleet.after(900);
    let notes = fleet.noted(1).await;
    assert!(schema::accepts("note.wake.v1", &notes[0].body));
    fleet.stall_tick("tick-during-hold", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-during-hold").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // t = 60m: hold expires and the initial item reaches the owner.
    fleet.after(2700);
    let first = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        first.title,
        "stall: hgl-ai#2410 waiting on landing since 20261218T203000Z"
    );
    fleet
        .settled("coord-ready-stalled-5d1c0a97", "sent", "")
        .await;

    // t = 70m (10m after hold end): tick now sends the reminder.
    fleet.after(600);
    fleet.stall_tick("tick-after-hold", "watch", 2, 300).await;
    let repush = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        repush.title,
        "stall still open: hgl-ai#2410 waiting on landing since 20261218T203000Z"
    );
}
