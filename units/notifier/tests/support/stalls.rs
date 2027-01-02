//! Stalls (`evt.watcher.stall`) and tick re-notification (`evt.scheduler.tick.v1`),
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
    let binding = json!({
        "number": binding_number,
        "host": "host-a",
        "account": "claude-b",
        "model": "claude-opus-5-5",
        "level": "full",
    });
    seat_doc_binding(issue, state, binding, pending)
}

fn seat_doc_binding(issue: u64, state: &str, binding: Value, pending: Vec<Value>) -> Value {
    let mut v = json!({
        "parts": { "kind": "worker", "role": "impl", "repo": "hgl-ai", "issue": issue },
        "role": "implementor",
        "runtime": "claude",
        "family": "claude",
        "model": "claude-opus-5-5",
        "host": "host-a",
        "state": state,
        "task": { "repo": "hgl-ai", "issue": issue },
        "binding": binding,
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

fn unsent_pr_ready_reminder(
    id: &str,
    key: &str,
    pr: u64,
    head: &str,
    seq: u64,
    created_at: &str,
    next_at: &str,
) -> Value {
    let doc = json!({
        "id": id,
        "title": format!("stall still open: hgl-ai#{pr} waiting on landing since 20261218T203000Z"),
        "priority": "urgent",
        "link": format!("https://forge.example/o/hgl-ai/issues/{pr}"),
        "stall": {
            "key": key,
            "event_id": "coord-ready-stalled-5d1c0a97",
            "event_seq": seq,
            "state_backed": true,
            "target": {
                "type": "pr_ready",
                "doc_key": format!("doc.state.pr.hgl-ai.{pr}"),
                "head": head,
                "on": "landing",
                "since": "20261218T203000Z"
            }
        },
        "state": "unsent",
        "failures": [{ "kind": "ntfy", "reason": "down" }],
        "created_at": created_at,
        "next_at": next_at,
    });
    assert!(schema::accepts("doc.notifier.item.v1", &doc));
    doc
}

impl Fleet {
    pub fn inject_stall(&self, event: &Value) -> hgl_ai_kit::Place {
        let bytes = serde_json::to_vec(event).unwrap();
        self.bus.inject(stall::KIND, bytes)
    }

    async fn publish_stall(&self, id: &str, about: About, body: Value) -> hgl_ai_kit::Place {
        let mut draft = Draft::new(stall::KIND, body).id(id);
        (draft.v, draft.about) = (2, Some(about));
        let watcher = self.bus.connect("watcher");
        watcher.publish(draft).await.unwrap().place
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

    /// Inject a stall event, assert its initial push title, wait for handling and settle
    /// delivery, returning the initial stream place for provenance checks.
    async fn push_initial_stall(
        &mut self,
        up: &mut Up,
        event: &Value,
        want_title: &str,
    ) -> hgl_ai_kit::Place {
        let place = self.inject_stall(event);
        let first = self.attempts.recv().await.unwrap();
        assert_eq!(first.title, want_title);
        let id = event["env"]["id"].as_str().unwrap();
        assert_eq!(handled(up, id).await, Handled::Done);
        self.settled(id, "sent", "").await;
        place
    }

    /// Verify a single tracked stall stays active across an early `watch` tick (+5m) and
    /// re-notifies with `want_title` on the due `watch` tick (+1h total).
    async fn expect_early_then_due_reminder(
        &mut self,
        up: &mut Up,
        early_tick: (&str, u64),
        due_tick: (&str, u64),
        event: &Value,
        want_title: &str,
    ) {
        self.after(300);
        self.stall_tick(early_tick.0, "watch", early_tick.1, 300)
            .await;
        assert_eq!(handled(up, early_tick.0).await, Handled::Done);
        assert!(self.attempts.try_recv().is_err());
        assert_eq!(
            self.check("stalls").await,
            (
                Level::Ok,
                "1 active stall tracked for re-notification".into()
            )
        );
        self.after(3300);
        self.stall_tick(due_tick.0, "watch", due_tick.1, 300).await;
        let repush = self.attempts.recv().await.unwrap();
        assert_eq!(repush.title, want_title);
        assert_eq!(handled(up, due_tick.0).await, Handled::Done);
        let rem_id = stall::reminder_id(due_tick.0, &stall::key(&event["body"]));
        self.settled(&rem_id, "sent", "").await;
    }

    /// Advance 5m, run a `watch` tick, and verify no push fires and no active stall remains.
    async fn expect_resolved_on_tick(&mut self, up: &mut Up, tick_id: &str, seq: u64) {
        self.after(300);
        self.stall_tick(tick_id, "watch", seq, 300).await;
        assert_eq!(handled(up, tick_id).await, Handled::Done);
        assert!(self.attempts.try_recv().is_err());
        assert_eq!(
            self.check("stalls").await,
            (Level::Ok, "no active stall".into())
        );
    }
}

#[tokio::test]
async fn reader_stopped_examples_name_the_wait_and_group_replays() {
    let example = |name| {
        let path = format!("watcher/evt.watcher.stall.v9.examples/ok/{name}.json");
        serde_json::from_str::<Value>(&CONTRACTS[&path]).unwrap()
    };
    let full = example("reader-stopped");
    let minimal = example("reader-stopped-minimal");
    let mut other = full.clone();
    other["body"]["reader"] = json!("state~other");
    let mut later = full.clone();
    later["body"]["since"] = json!("20261228T222300Z");
    for (first, second) in [(&full, &minimal), (&minimal, &full)] {
        let fleet = Fleet::new(&[]).await;
        let mut up = fleet.start().await;
        for (id, fixture, waiting, expected_count) in [
            ("reader-wait", first, 12, Some(1)),
            ("reader-wait-replay", second, 13, None),
            ("other-reader", &other, 12, Some(2)),
            ("later-wait", &later, 12, Some(3)),
            ("ambiguous-replay", &minimal, 12, Some(4)),
            ("full-replay", &full, 13, None),
            ("other-replay", &other, 13, None),
        ] {
            let mut event = fixture.clone();
            event["env"]["id"] = json!(id);
            event["body"]["waiting"] = json!(waiting);
            let place = fleet.inject_stall(&event);
            let status = up
                .running
                .wait(|s| s.handled.iter().any(|(at, ..)| *at == place))
                .await;
            let (_, _, outcome) = status.handled.iter().find(|(at, ..)| *at == place).unwrap();
            assert_eq!(*outcome, Handled::Done, "{id}");
            let item = fleet.item(id).await;
            if let Some(count) = expected_count {
                let since = event["body"]["since"].as_str().unwrap();
                let title = format!("stall: State reader stopped (12 waiting) since {since}");
                assert_eq!(item.unwrap()["title"].as_str(), Some(title.as_str()));
                assert_eq!(
                    stall::load(&fleet.notifier()).await.unwrap().0.active.len(),
                    count
                );
            } else {
                assert!(item.is_none(), "{id}");
            }
        }
        up.stop().await;
    }
}

#[tokio::test]
async fn partial_reader_wait_rejoins_the_remaining_reader_after_a_quiet_cycle() {
    reader_wait_after_quiet_cycle(false).await;
}

#[tokio::test]
async fn non_urgent_partial_reader_wait_preserves_the_identified_readers_backoff() {
    reader_wait_after_quiet_cycle(true).await;
}

async fn reader_wait_after_quiet_cycle(narrow_urgency: bool) {
    let example = |name| {
        let path = format!("watcher/evt.watcher.stall.v9.examples/ok/{name}.json");
        serde_json::from_str::<Value>(&CONTRACTS[&path]).unwrap()
    };
    let full = example("reader-stopped");
    let partial = example("reader-stopped-minimal");
    let mut other = full.clone();
    other["body"]["reader"] = json!("state~other");
    let fleet = Fleet::new(&[None, None, None, None, Some("down")]).await;
    let mut up = fleet.start().await;
    for (id, fixture) in [
        ("reader-a", &full),
        ("reader-b", &other),
        ("partial-reader", &partial),
    ] {
        let mut event = fixture.clone();
        event["env"]["id"] = json!(id);
        fleet.inject_stall(&event);
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        fleet.settled(id, "sent", "").await;
    }
    fleet.stall_tick("reader-cycle-1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "reader-cycle-1").await, Handled::Done);

    fleet.after(3600);
    for (id, fixture, state, why) in [
        ("reader-a-repeat", &full, "sent", ""),
        ("partial-repeat", &partial, "unsent", "down"),
    ] {
        let mut event = fixture.clone();
        event["env"]["id"] = json!(id);
        fleet.inject_stall(&event);
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        fleet.settled(id, state, why).await;
    }
    fleet.stall_tick("reader-cycle-2", "watch", 2, 300).await;
    assert_eq!(handled(&mut up, "reader-cycle-2").await, Handled::Done);
    let hub = fleet.notifier();
    let (ledger, _) = stall::load(&hub).await.unwrap();
    assert_eq!(ledger.active.len(), 2);
    assert!(!ledger.active.contains_key(&stall::key(&other["body"])));
    assert_eq!(
        fleet.item("partial-repeat").await.unwrap()["state"],
        "unsent"
    );

    let full_key = stall::key(&full["body"]);
    let next_push = ledger.active[&full_key].next_push;
    if narrow_urgency {
        let rules = fleet.bus.connect("rules");
        let prior = rules.doc_get(RULES).await.unwrap().unwrap();
        let narrowed = json!({
            "urgent": [{
                "event": "evt.watcher.stall",
                "when": { "reader": ["state~state"] }
            }]
        });
        rules
            .doc_update(RULES, narrowed, prior.revision)
            .await
            .unwrap();
    }

    let mut event = partial;
    event["env"]["id"] = json!("partial-reconciled");
    fleet.inject_stall(&event);
    assert_eq!(handled(&mut up, "partial-reconciled").await, Handled::Done);
    let (ledger, _) = stall::load(&hub).await.unwrap();
    assert_eq!(ledger.active.len(), 1);
    let remaining = &ledger.active[&full_key];
    let last_observation = if narrow_urgency {
        "reader-a-repeat"
    } else {
        "partial-reconciled"
    };
    assert_eq!(remaining.event_id, last_observation);
    assert_eq!(remaining.last_item, "reader-a-repeat");
    assert_eq!(remaining.next_push, next_push);
    assert!(fleet.item("partial-reconciled").await.is_none());
    assert_eq!(
        fleet.item("partial-repeat").await.unwrap()["state"],
        "dropped"
    );
    if narrow_urgency {
        let mut fresh = full;
        fresh["env"]["id"] = json!("reader-a-fresh");
        fleet.inject_stall(&fresh);
        assert_eq!(handled(&mut up, "reader-a-fresh").await, Handled::Done);
        assert!(fleet.item("reader-a-fresh").await.is_none());
    }
    up.stop().await;
}

/// Play each example of the stall contract `version`: an `ok` one is taken, and every other
/// one is refused and leaves no item. The groups that there are.
async fn play_stall_examples(fleet: &Fleet, up: &mut Up, version: &str) -> Vec<String> {
    let prefix = format!("watcher/evt.watcher.stall.{version}.examples/");
    let mut examples: Vec<_> = CONTRACTS
        .iter()
        .filter_map(|(name, text)| {
            let (group, _) = name.strip_prefix(&prefix)?.split_once('/')?;
            Some((group, name, text))
        })
        .collect();
    // An `ok` example can share its id with a refused one, and would leave the item of that id.
    examples.sort_by_key(|(group, ..)| *group == "ok");
    for (group, name, text) in &examples {
        let value: Value = serde_json::from_str(text).unwrap();
        let place = fleet.inject_stall(&value);
        let status = up
            .running
            .wait(|s| s.handled.iter().any(|(at, ..)| *at == place))
            .await;
        let mut found = status.handled.iter();
        let (_, _, outcome) = found.find(|(at, ..)| *at == place).unwrap();
        if *group == "ok" {
            assert_eq!(*outcome, Handled::Done, "{name}");
        } else {
            assert!(
                matches!(outcome, Handled::Refused(_)),
                "{name}: {outcome:?}"
            );
            let id = value["env"]["id"].as_str().unwrap_or_default();
            assert_eq!(fleet.item(id).await, None, "{name}");
        }
    }
    let mut groups: Vec<_> = examples.iter().map(|(g, ..)| (*g).to_owned()).collect();
    groups.sort();
    groups.dedup();
    groups
}

/// Every `ok` example of `evt.watcher.stall.v2` is accepted and every `bad` example of
/// `evt.watcher.stall.v2` and `evt.scheduler.tick.v1` is refused.
#[tokio::test]
async fn all_v2_stall_examples_are_accepted_and_bad_examples_rejected() {
    let fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let groups = play_stall_examples(&fleet, &mut up, "v2").await;
    assert_eq!(groups, ["bad", "ok"]);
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
    let initial_place = fleet
        .push_initial_stall(
            &mut up,
            &landing,
            "stall: hgl-ai#2410 waiting on landing since 20261218T203000Z",
        )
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
    // truthful stall provenance and state target in `stall`.
    assert_eq!(item["id"], expected_id);
    assert!(item.get("source").is_none());
    assert_eq!(item["stall"]["key"], stall::key(&landing["body"]));
    assert_eq!(item["stall"]["event_id"], "coord-ready-stalled-5d1c0a97");
    assert_eq!(item["stall"]["event_seq"], initial_place.seq);
    assert_eq!(item["stall"]["state_backed"], true);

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

/// A running gate on `doc.state.pr` (`waits.on == "gate"`) keeps a `ready_stalled`
/// (`on == "landing"`) alarm active across `watch` ticks and clears it when the gate ends
/// or the PR turns draft.
#[tokio::test]
async fn pr_gate_wait_keeps_landing_ready_stalled_active_and_clears_on_resolution() {
    let mut fleet = Fleet::new(&[]).await;
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let pr_key = "doc.state.pr.hgl-ai.2410";
    let gate_wait = json!({ "on": "gate", "since": "20261218T203000Z" });
    fleet
        .set_state_doc(
            pr_key,
            pr_doc("hgl-ai", 2410, head, Some(gate_wait.clone())),
        )
        .await;
    let mut up = fleet.start().await;
    let mut landing = stall_example("ready-stalled-landing");

    fleet
        .push_initial_stall(
            &mut up,
            &landing,
            "stall: hgl-ai#2410 waiting on landing since 20261218T203000Z",
        )
        .await;
    fleet
        .expect_early_then_due_reminder(
            &mut up,
            ("tick-gate-1", 1),
            ("tick-gate-2", 2),
            &landing,
            "stall still open: hgl-ai#2410 waiting on landing since 20261218T203000Z",
        )
        .await;

    // Turning the PR draft resolves the alarm cleanly with no extra push.
    let mut draft_pr = pr_doc("hgl-ai", 2410, head, Some(gate_wait.clone()));
    draft_pr["draft"] = json!(true);
    assert!(schema::accepts("doc.state.pr.v1", &draft_pr));
    fleet.set_state_doc(pr_key, draft_pr).await;
    fleet
        .expect_resolved_on_tick(&mut up, "tick-gate-3", 3)
        .await;

    // Re-entering a non-draft gate wait alerts again and clears once `waits` leaves gate/landing.
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2410, head, Some(gate_wait)))
        .await;
    landing["env"]["id"] = json!("coord-ready-stalled-gate-again");
    fleet
        .push_initial_stall(
            &mut up,
            &landing,
            "stall: hgl-ai#2410 waiting on landing since 20261218T203000Z",
        )
        .await;
    fleet
        .set_state_doc(
            pr_key,
            pr_doc(
                "hgl-ai",
                2410,
                head,
                Some(json!({ "on": "review", "since": "20261218T203000Z" })),
            ),
        )
        .await;
    fleet
        .expect_resolved_on_tick(&mut up, "tick-gate-4", 4)
        .await;
}

/// Task-backed `gate` and `review` waits (`doc.state.task` `open_waits` and legacy `waits`)
/// keep `ready_stalled` active across `watch` ticks even when `doc.state.pr` shows another
/// wait or an older `since`, and clear once the task wait ends or the task lands.
#[tokio::test]
async fn task_backed_ready_stalled_gate_and_review_waits_renotify_and_clear() {
    let mut fleet = Fleet::new(&[]).await;
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let pr_key = "doc.state.pr.hgl-ai.2410";
    let task_key = "doc.state.task.hgl-ai.42";
    let make_task = |open_waits: Option<Value>, waits: Option<Value>, landed: bool| {
        let mut t = task_doc(42, landed);
        t["pr"] = json!({ "number": 2410, "head": head });
        if let Some(open_waits) = open_waits {
            t["open_waits"] = open_waits;
        }
        if let Some(waits) = waits {
            t["waits"] = waits;
        }
        assert!(schema::accepts("doc.state.task.v1", &t), "{t}");
        t
    };

    // Part A: `open_waits` carries both `review` and `gate` while `doc.state.pr` shows an
    // older `review` wait and omits `task` (resolved via `doc.state.task.hgl-ai.*`).
    let pr_old_review = pr_doc(
        "hgl-ai",
        2410,
        head,
        Some(json!({ "on": "review", "since": "20261218T190000Z" })),
    );
    fleet.set_state_doc(pr_key, pr_old_review.clone()).await;
    fleet
        .set_state_doc(
            task_key,
            make_task(
                Some(json!([
                    { "on": "review", "since": "20261218T200000Z" },
                    { "on": "gate", "since": "20261218T203000Z" }
                ])),
                None,
                false,
            ),
        )
        .await;
    let mut up = fleet.start().await;

    let mut landing = stall_example("ready-stalled-landing");
    fleet
        .push_initial_stall(
            &mut up,
            &landing,
            "stall: hgl-ai#2410 waiting on landing since 20261218T203000Z",
        )
        .await;
    fleet
        .expect_early_then_due_reminder(
            &mut up,
            ("tick-task-1", 1),
            ("tick-task-2", 2),
            &landing,
            "stall still open: hgl-ai#2410 waiting on landing since 20261218T203000Z",
        )
        .await;

    // Removing the gate wait from `task.open_waits` clears the landing alarm cleanly.
    fleet
        .set_state_doc(
            task_key,
            make_task(
                Some(json!([{ "on": "review", "since": "20261218T200000Z" }])),
                None,
                false,
            ),
        )
        .await;
    fleet
        .expect_resolved_on_tick(&mut up, "tick-task-3", 3)
        .await;

    // Part B: task-backed `review` wait with newer `since` than `pr.waits` (with `pr.task`
    // link set) stays active, re-notifies, and clears once `open_waits` empties even if
    // `pr.waits` still shows `review`.
    let mut pr_linked = pr_old_review;
    pr_linked["task"] = json!({ "repo": "hgl-ai", "issue": 42 });
    assert!(schema::accepts("doc.state.pr.v1", &pr_linked));
    fleet.set_state_doc(pr_key, pr_linked).await;

    let review = stall_example("ready-stalled");
    fleet
        .push_initial_stall(
            &mut up,
            &review,
            "stall: hgl-ai#2410 waiting on review since 20261218T200000Z",
        )
        .await;
    fleet
        .expect_early_then_due_reminder(
            &mut up,
            ("tick-task-4", 4),
            ("tick-task-5", 5),
            &review,
            "stall still open: hgl-ai#2410 waiting on review since 20261218T200000Z",
        )
        .await;

    // Emptying `open_waits` clears the review alarm even while `pr.waits` still shows review.
    fleet
        .set_state_doc(task_key, make_task(Some(json!([])), None, false))
        .await;
    fleet
        .expect_resolved_on_tick(&mut up, "tick-task-6", 6)
        .await;

    // Part C: legacy task without `open_waits` using `task.waits` (`on == "gate"`) while
    // `pr.waits` shows `review` stays active, re-notifies, and clears once the task lands.
    fleet
        .set_state_doc(
            task_key,
            make_task(
                None,
                Some(json!({ "on": "gate", "since": "20261218T210000Z" })),
                false,
            ),
        )
        .await;
    landing["env"]["id"] = json!("coord-ready-stalled-legacy-task-gate");
    landing["body"]["since"] = json!("20261218T210000Z");
    fleet
        .push_initial_stall(
            &mut up,
            &landing,
            "stall: hgl-ai#2410 waiting on landing since 20261218T210000Z",
        )
        .await;
    fleet
        .expect_early_then_due_reminder(
            &mut up,
            ("tick-task-7", 7),
            ("tick-task-8", 8),
            &landing,
            "stall still open: hgl-ai#2410 waiting on landing since 20261218T210000Z",
        )
        .await;

    // Once the task is landed, watcher ignores it and the task-backed landing alarm clears.
    fleet
        .set_state_doc(
            task_key,
            make_task(
                None,
                Some(json!({ "on": "gate", "since": "20261218T210000Z" })),
                true,
            ),
        )
        .await;
    fleet
        .expect_resolved_on_tick(&mut up, "tick-task-9", 9)
        .await;
}

/// Fault hooks returning persistent `HubError::Invalid` on scripted document keys,
/// reproducing a corrupt JSON document in KV (`kit/src/hub/nats.rs:3305`).
struct InvalidDocHooks(Arc<Mutex<std::collections::BTreeSet<String>>>);

impl test_hub::Hooks for InvalidDocHooks {
    fn before_doc_get(&self, name: &str) -> hgl_ai_kit::hub::Result<()> {
        if self.0.lock().unwrap().contains(name) {
            return Err(hgl_ai_kit::HubError::Invalid(format!(
                "{name} at 1 is not JSON: unexpected EOF"
            )));
        }
        Ok(())
    }
}

fn gate_task_doc(issue: u64, pr: u64, head: &str) -> Value {
    let mut t = task_doc(issue, false);
    t["pr"] = json!({ "number": pr, "head": head });
    t["open_waits"] = json!([{ "on": "gate", "since": "20261218T203000Z" }]);
    assert!(schema::accepts("doc.state.task.v1", &t), "{t}");
    t
}

fn pr_review_doc(pr: u64, head: &str, linked_issue: Option<u64>) -> Value {
    let mut p = pr_doc(
        "hgl-ai",
        pr,
        head,
        Some(json!({ "on": "review", "since": "20261218T190000Z" })),
    );
    if let Some(issue) = linked_issue {
        p["task"] = json!({ "repo": "hgl-ai", "issue": issue });
    }
    assert!(schema::accepts("doc.state.pr.v1", &p), "{p}");
    p
}

/// A failed or schema-invalid `doc.state.task.*` read scopes uncertainty to affected PRs
/// (preserving active alarms and deferring active pushes, overdue restart retries, and
/// retries becoming due between ticks) without aborting ticks or blocking healthy targets.
#[tokio::test]
async fn unreadable_task_defers_affected_pr_while_other_targets_and_queued_reminders_proceed() {
    let mut fleet = Fleet::new(&[]).await;
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let invalid = Arc::new(Mutex::new(std::collections::BTreeSet::from([
        "doc.state.task.hgl-ai.99".to_owned(),
    ])));
    let hub = |fleet: &Fleet| -> Arc<dyn Hub> {
        Arc::new(test_hub::FaultHub::wrap(
            Arc::new(fleet.notifier()),
            InvalidDocHooks(invalid.clone()),
        ))
    };

    // Unlinked PR #2410 with a matching task #42 plus an unreadable unrelated task #99 in
    // the same repo, alongside linked PR #2411 pointing directly to healthy task #43.
    fleet
        .set_state_doc("doc.state.pr.hgl-ai.2410", pr_review_doc(2410, head, None))
        .await;
    fleet
        .set_state_doc("doc.state.task.hgl-ai.42", gate_task_doc(42, 2410, head))
        .await;
    fleet
        .set_state_doc("doc.state.task.hgl-ai.99", task_doc(99, false))
        .await;

    fleet
        .set_state_doc(
            "doc.state.pr.hgl-ai.2411",
            pr_review_doc(2411, head, Some(43)),
        )
        .await;
    fleet
        .set_state_doc("doc.state.task.hgl-ai.43", gate_task_doc(43, 2411, head))
        .await;

    let mut up = fleet.start_with(hub(&fleet)).await;
    let landing_unlinked = stall_example("ready-stalled-landing");
    let mut landing_linked = landing_unlinked.clone();
    landing_linked["env"]["id"] = json!("coord-ready-stalled-linked-2411");
    landing_linked["env"]["about"]["pr"] = json!(2411);
    landing_linked["body"]["pr"] = json!(2411);

    let place_unlinked = fleet
        .push_initial_stall(
            &mut up,
            &landing_unlinked,
            "stall: hgl-ai#2410 waiting on landing since 20261218T203000Z",
        )
        .await;
    fleet
        .push_initial_stall(
            &mut up,
            &landing_linked,
            "stall: hgl-ai#2411 waiting on landing since 20261218T203000Z",
        )
        .await;

    // At t = 1h both are due: corrupt `hgl-ai.99` defers unlinked #2410 (preserving its
    // alarm), while linked #2411 proceeds and pushes its due reminder on the same tick.
    fleet.after(3600);
    fleet.stall_tick("tick-uncertain-1", "watch", 1, 300).await;
    let pushed = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        pushed.title,
        "stall still open: hgl-ai#2411 waiting on landing since 20261218T203000Z"
    );
    assert_eq!(handled(&mut up, "tick-uncertain-1").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    let rem_2411 = stall::reminder_id("tick-uncertain-1", &stall::key(&landing_linked["body"]));
    fleet.settled(&rem_2411, "sent", "").await;
    assert_eq!(
        fleet.check("stalls").await,
        (
            Level::Ok,
            "2 active stalls tracked for re-notification".into()
        )
    );

    // Overdue retries on restart during the fault: seed already-due reminders for uncertain
    // #2410 and healthy #2411, plus a future reminder for linked #2412. On restart, #2411
    // sends immediately while #2410 stays deferred without sending.
    up.stop().await;
    let now_stamp = utc_stamp(fleet.clock.now());
    let future_retry = utc_stamp(fleet.clock.now() + Duration::seconds(3600));
    let key_2410 = stall::key(&landing_unlinked["body"]);
    let key_2411 = stall::key(&landing_linked["body"]);
    let rem_2410 = stall::reminder_id("tick-queued-2410", &key_2410);
    let rem_2411_due = stall::reminder_id("tick-queued-2411", &key_2411);
    let rem_resolved = stall::reminder_id("tick-queued-2412", "ready_stalled:hgl-ai#2412");
    let mut pr_2412 = pr_doc(
        "hgl-ai",
        2412,
        head,
        Some(json!({ "on": "gate", "since": "20261218T203000Z" })),
    );
    pr_2412["task"] = json!({ "repo": "hgl-ai", "issue": 44 });
    assert!(schema::accepts("doc.state.pr.v1", &pr_2412));
    fleet
        .set_state_doc("doc.state.pr.hgl-ai.2412", pr_2412)
        .await;
    let raw = fleet.notifier();
    for (id, key, pr, next_at) in [
        (&rem_2410, key_2410.as_str(), 2410, now_stamp.as_str()),
        (&rem_2411_due, key_2411.as_str(), 2411, now_stamp.as_str()),
        (
            &rem_resolved,
            "ready_stalled:hgl-ai#2412",
            2412,
            future_retry.as_str(),
        ),
    ] {
        raw.doc_create(
            &format!("doc.notifier.item.{id}"),
            unsent_pr_ready_reminder(id, key, pr, head, place_unlinked.seq, &now_stamp, next_at),
        )
        .await
        .unwrap();
    }

    // Restart while `hgl-ai.99` is still corrupt: healthy overdue #2411 delivers at once,
    // while uncertain overdue #2410 stays deferred and unsent.
    let mut up = fleet.start_with(hub(&fleet)).await;
    let sent_2411 = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent_2411.title,
        "stall still open: hgl-ai#2411 waiting on landing since 20261218T203000Z"
    );
    fleet.settled(&rem_2411_due, "sent", "").await;
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(fleet.item(&rem_2410).await.unwrap()["state"], "unsent");
    assert_eq!(fleet.item(&rem_resolved).await.unwrap()["state"], "unsent");

    // Resolve #2412 and tick while `hgl-ai.99` is still corrupt: `reconcile_reminders`
    // drops #2412 while keeping overdue #2410 deferred and unsent.
    let mut pr_2412_done = pr_doc("hgl-ai", 2412, head, None);
    pr_2412_done["task"] = json!({ "repo": "hgl-ai", "issue": 44 });
    assert!(schema::accepts("doc.state.pr.v1", &pr_2412_done));
    fleet
        .set_state_doc("doc.state.pr.hgl-ai.2412", pr_2412_done)
        .await;
    fleet.after(300);
    fleet.stall_tick("tick-uncertain-2", "watch", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-uncertain-2").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(fleet.item(&rem_resolved).await.unwrap()["state"], "dropped");
    assert_eq!(fleet.item(&rem_2410).await.unwrap()["state"], "unsent");

    // Once `hgl-ai.99` is readable again, tick 3 un-defers `rem_2410` and coalesces it
    // with #2410's due active repeat into a single delivery (no duplicate item created).
    invalid.lock().unwrap().remove("doc.state.task.hgl-ai.99");
    fleet.after(300);
    fleet.stall_tick("tick-uncertain-3", "watch", 3, 300).await;
    let recovered = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        recovered.title,
        "stall still open: hgl-ai#2410 waiting on landing since 20261218T203000Z"
    );
    assert_eq!(handled(&mut up, "tick-uncertain-3").await, Handled::Done);
    fleet.settled(&rem_2410, "sent", "").await;
    assert!(fleet.attempts.try_recv().is_err());
    let rem_2410_due = stall::reminder_id("tick-uncertain-3", &key_2410);
    assert!(fleet.item(&rem_2410_due).await.is_none());

    // Retries becoming due BETWEEN ticks during a fault: link #2410 to healthy #42, enqueue
    // two retries due in 60s while both #42 and #43 are healthy, then corrupt #43 BEFORE
    // advancing 60s with no tick in between. Healthy #2410 sends; uncertain #2411 defers.
    up.stop().await;
    let mut pr_2410_linked = pr_doc(
        "hgl-ai",
        2410,
        head,
        Some(json!({ "on": "review", "since": "20261218T190000Z" })),
    );
    pr_2410_linked["task"] = json!({ "repo": "hgl-ai", "issue": 42 });
    assert!(schema::accepts("doc.state.pr.v1", &pr_2410_linked));
    fleet
        .set_state_doc("doc.state.pr.hgl-ai.2410", pr_2410_linked)
        .await;
    let mid_now = utc_stamp(fleet.clock.now());
    let mid_due = utc_stamp(fleet.clock.now() + Duration::seconds(60));
    let rem_mid_2411 = stall::reminder_id("tick-mid-2411", &key_2411);
    let rem_mid_2410 = stall::reminder_id("tick-mid-2410", &key_2410);
    for (id, key, pr) in [
        (&rem_mid_2411, key_2411.as_str(), 2411),
        (&rem_mid_2410, key_2410.as_str(), 2410),
    ] {
        raw.doc_create(
            &format!("doc.notifier.item.{id}"),
            unsent_pr_ready_reminder(id, key, pr, head, place_unlinked.seq, &mid_now, &mid_due),
        )
        .await
        .unwrap();
    }
    let mut up = fleet.start_with(hub(&fleet)).await;
    invalid
        .lock()
        .unwrap()
        .insert("doc.state.task.hgl-ai.43".to_owned());
    fleet.after(60);
    let sent_mid_2410 = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent_mid_2410.title,
        "stall still open: hgl-ai#2410 waiting on landing since 20261218T203000Z"
    );
    fleet.settled(&rem_mid_2410, "sent", "").await;
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(fleet.item(&rem_mid_2411).await.unwrap()["state"], "unsent");

    // Schema-invalid `{}` on linked #43 also defers #2411's due active push and queued
    // retry while healthy #2410 proceeds on tick 4.
    invalid.lock().unwrap().remove("doc.state.task.hgl-ai.43");
    fleet
        .set_state_doc("doc.state.task.hgl-ai.43", json!({}))
        .await;
    fleet.after(7200);
    fleet.stall_tick("tick-uncertain-4", "watch", 4, 300).await;
    let pushed_2410 = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        pushed_2410.title,
        "stall still open: hgl-ai#2410 waiting on landing since 20261218T203000Z"
    );
    assert_eq!(handled(&mut up, "tick-uncertain-4").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(fleet.item(&rem_mid_2411).await.unwrap()["state"], "unsent");
    assert_eq!(
        fleet.check("stalls").await,
        (
            Level::Ok,
            "2 active stalls tracked for re-notification".into()
        )
    );

    // Once #43 is readable again with its gate wait cleared, `rem_mid_2411` is dropped
    // cleanly without ever pushing a stale alert during the fault.
    let mut task_43_cleared = task_doc(43, false);
    task_43_cleared["pr"] = json!({ "number": 2411, "head": head });
    task_43_cleared["open_waits"] = json!([]);
    assert!(schema::accepts("doc.state.task.v1", &task_43_cleared));
    fleet
        .set_state_doc("doc.state.task.hgl-ai.43", task_43_cleared)
        .await;
    fleet.after(300);
    fleet.stall_tick("tick-uncertain-5", "watch", 5, 300).await;
    assert_eq!(handled(&mut up, "tick-uncertain-5").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(fleet.item(&rem_mid_2411).await.unwrap()["state"], "dropped");
    assert_eq!(
        fleet.check("stalls").await,
        (
            Level::Ok,
            "1 active stall tracked for re-notification".into()
        )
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

    // Real subset of `gate1` (`0c1d2e` only) is suppressed AND preserves saved provenance/detail.
    let mut real_subset = gate1.clone();
    real_subset["env"]["id"] = json!("gate-real-subset");
    real_subset["body"]["ids"] = json!(["20261218-172959-0c1d2e"]);
    real_subset["body"]["platforms"] = json!(["linux-arm64"]);
    fleet.inject_stall(&real_subset);
    assert_eq!(handled(&mut up, "gate-real-subset").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    let gate_key = stall::key(&gate1["body"]);
    let hub = fleet.notifier();
    let ledger = hub.doc_get(stall::RECORD).await.unwrap().unwrap();
    let saved = &ledger.value["active"][&gate_key];
    assert_eq!(saved["event_id"], "stall-not-run-gate-2420-dd89230b");
    assert_eq!(
        saved["detail"],
        "hgl-ai#2420 gate not run (linux-arm64, linux-x86_64) since 20261218T164107Z"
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

    // Suppressed duplicate/subset after `gate2` neither pushes nor overwrites `event_id`.
    let mut subset = gate2.clone();
    subset["env"]["id"] = json!("gate-subset-replay");
    fleet.inject_stall(&subset);
    assert_eq!(handled(&mut up, "gate-subset-replay").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // After repeat wait with NO further watcher event, tick re-pushes reconciled live detail
    // and keeps `gate2`'s `event_id` in `item.stall`.
    fleet.after(3600);
    fleet.stall_tick("tick-g2", "watch", 2, 300).await;
    let repush = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        repush.title,
        "stall still open: hgl-ai#2420 gate not run (linux-arm64) since 20261218T175530Z"
    );
    assert_eq!(handled(&mut up, "tick-g2").await, Handled::Done);
    let g2_rem = stall::reminder_id("tick-g2", &gate_key);
    let g2_item = fleet.settled(&g2_rem, "sent", "").await;
    assert_eq!(
        g2_item["stall"]["event_id"],
        "stall-not-run-gate-2420-dd89230b-3b4c5d"
    );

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

    // `handover_open`: applied coordinator decision replaces `binding.number = 2` without
    // confirmation fields (`level`/`kept`) while retaining `busy`/`idle`/`waiting`/`held` ->
    // MUST stay active! Once `evt.bridge.seat` `bound` adds `level` (or `kept`), subsequent
    // states (`busy`, `idle`, `waiting`, `held`) all keep the confirmation and resolve!
    for (idx, settled_state) in ["busy", "idle", "waiting", "held"].into_iter().enumerate() {
        let decision_binding = json!({
            "number": 2,
            "host": "host-a",
            "account": "claude-b",
            "model": "claude-opus-5-5",
        });
        fleet
            .set_state_doc(
                seat_key,
                seat_doc_binding(2448, settled_state, decision_binding, vec![]),
            )
            .await;
        let mut handover = stall_example("handover-open");
        let ev_id = format!("handover-{settled_state}");
        handover["env"]["id"] = json!(ev_id);
        fleet.inject_stall(&handover);
        fleet.attempts.recv().await.unwrap();
        assert_eq!(handled(&mut up, &ev_id).await, Handled::Done);

        // Unconfirmed decision binding at `number = 2`: still active at 1h -> MUST repeat!
        fleet.after(3600);
        let open_tick = format!("tick-handover-open-{idx}");
        fleet
            .stall_tick(&open_tick, "watch", (idx * 2 + 3) as u64, 300)
            .await;
        let repush = fleet.attempts.recv().await.unwrap();
        let want = "stall still open: impl-hgl-ai#2448 handover";
        assert!(repush.title.starts_with(want));
        assert_eq!(handled(&mut up, &open_tick).await, Handled::Done);

        // Bridge `bound` confirms binding 2 with `level: "full"` (or `kept: false`): resolves!
        let confirmed_binding = if idx % 2 == 0 {
            json!({
                "number": 2, "host": "host-a", "account": "claude-b",
                "model": "claude-opus-5-5", "level": "full",
            })
        } else {
            json!({
                "number": 2, "host": "host-a", "account": "claude-b",
                "model": "claude-opus-5-5", "kept": false, "reason": "reset",
            })
        };
        fleet
            .set_state_doc(
                seat_key,
                seat_doc_binding(2448, settled_state, confirmed_binding, vec![]),
            )
            .await;
        fleet.after(7200);
        let done_tick = format!("tick-handover-done-{idx}");
        fleet
            .stall_tick(&done_tick, "watch", (idx * 2 + 4) as u64, 300)
            .await;
        assert_eq!(handled(&mut up, &done_tick).await, Handled::Done);
        assert!(fleet.attempts.try_recv().is_err());
        assert_eq!(
            fleet.check("stalls").await,
            (Level::Ok, "no active stall".into())
        );
    }
}

/// When `gate1`'s failed reminder is pending, all `gate1` work settles, and `gate2` arrives
/// on the same `main` before the next tick or restart, `gate1`'s old reminder is DROPPED
/// (checked against its own `named_ids`) rather than retitled to `gate2`'s work.
#[tokio::test]
async fn settled_gate1_reminder_is_dropped_even_after_gate2_arrives_on_same_main() {
    // 1st attempt (`gate1`) succeeds, 2nd (`gate1` reminder) fails, 3rd (`gate2`) succeeds.
    let mut fleet = Fleet::new(&[None, Some("down"), None]).await;
    let head = "081758b904176822cd468d609fe391b124fd07d3";
    let main = "dd89230b3cad6c215c3fa63ace259db25906413a";
    let pr_key = "doc.state.pr.hgl-ai.2420";
    let gate1_wait = json!({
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
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2420, head, Some(gate1_wait)))
        .await;
    let mut up = fleet.start().await;
    let gate1 = stall_example("not-run-wait-gate");
    fleet.inject_stall(&gate1);
    fleet.attempts.recv().await.unwrap();
    assert_eq!(
        handled(&mut up, "stall-not-run-gate-2420-dd89230b").await,
        Handled::Done
    );
    fleet
        .settled("stall-not-run-gate-2420-dd89230b", "sent", "")
        .await;

    // t = 1h: `gate1` reminder fails and waits for retry.
    fleet.after(3600);
    fleet.stall_tick("tick-g1-fail", "watch", 1, 300).await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "tick-g1-fail").await, Handled::Done);
    let rem_g1 = stall::reminder_id("tick-g1-fail", &stall::key(&gate1["body"]));
    fleet.settled(&rem_g1, "unsent", "down").await;

    // All `gate1` work settles and `gate2` (`3b4c5d`) arrives on the SAME `main` before tick!
    let gate2_wait = json!({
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
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2420, head, Some(gate2_wait)))
        .await;
    let gate2 = stall_example("not-run-wait-gate-new-work");
    fleet.inject_stall(&gate2);
    let g2_push = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        g2_push.title,
        "stall: hgl-ai#2420 gate not run (linux-arm64) since 20261218T175530Z"
    );
    assert_eq!(
        handled(&mut up, "stall-not-run-gate-2420-dd89230b-3b4c5d").await,
        Handled::Done
    );

    // Next tick drops `rem_g1` (its own named ids settled) without retitling it to `gate2`!
    fleet.after(5);
    fleet.stall_tick("tick-g1-drop", "watch", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-g1-drop").await, Handled::Done);
    assert_eq!(fleet.item(&rem_g1).await.unwrap()["state"], "dropped");

    // Also verify startup `restore` drops an unsent `gate1` reminder when `gate2` is active.
    up.stop().await;
    let rem_g1_restart = stall::reminder_id("tick-g1-restart", &stall::key(&gate1["body"]));
    let stale_g1 = json!({
        "id": rem_g1_restart,
        "title": "stall still open: hgl-ai#2420 gate not run (linux-arm64, linux-x86_64) since 20261218T164107Z",
        "priority": "urgent",
        "link": "https://forge.example/o/hgl-ai/issues/2420",
        "stall": {
            "key": stall::key(&gate1["body"]),
            "event_id": "stall-not-run-gate-2420-dd89230b",
            "state_backed": true,
            "named_ids": ["20261218-172959-0c1d2e", "20261218-172240-4b5c6d"],
            "target": {
                "type": "pr_gate",
                "doc_key": pr_key,
                "repo": "hgl-ai",
                "pr": 2420,
                "head": head,
                "main": main
            }
        },
        "state": "unsent",
        "created_at": utc_stamp(fleet.clock.now()),
        "next_at": utc_stamp(fleet.clock.now()),
    });
    fleet
        .notifier()
        .doc_create(&format!("doc.notifier.item.{rem_g1_restart}"), stale_g1)
        .await
        .unwrap();
    let _up = fleet.start().await;
    fleet.after(120);
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(
        fleet.item(&rem_g1_restart).await.unwrap()["state"],
        "dropped"
    );
}

/// A failed gate reminder naming both platforms is reconciled in place when one platform
/// settles — both on a later tick and on restart — so channel recovery delivers only the
/// still-unsettled platform.
#[tokio::test]
async fn failed_gate_reminder_reconciles_settled_platform_before_recovery() {
    // 1st attempt (initial push) succeeds; 2nd attempt (reminder) fails; 3rd (recovery) succeeds.
    let mut fleet = Fleet::new(&[None, Some("down")]).await;
    let head = "081758b904176822cd468d609fe391b124fd07d3";
    let main = "dd89230b3cad6c215c3fa63ace259db25906413a";
    let pr_key = "doc.state.pr.hgl-ai.2420";
    let both = json!({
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
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2420, head, Some(both)))
        .await;
    let mut up = fleet.start().await;
    let gate1 = stall_example("not-run-wait-gate");
    fleet.inject_stall(&gate1);
    fleet.attempts.recv().await.unwrap();
    assert_eq!(
        handled(&mut up, "stall-not-run-gate-2420-dd89230b").await,
        Handled::Done
    );
    fleet
        .settled("stall-not-run-gate-2420-dd89230b", "sent", "")
        .await;

    // t = 1h: reminder naming both platforms fails on channel and stays unsent.
    fleet.after(3600);
    fleet.stall_tick("tick-gate-fail", "watch", 1, 300).await;
    let failed_attempt = fleet.attempts.recv().await.unwrap();
    assert!(failed_attempt.title.contains("(linux-arm64, linux-x86_64)"));
    assert_eq!(handled(&mut up, "tick-gate-fail").await, Handled::Done);
    let rem_id = stall::reminder_id("tick-gate-fail", &stall::key(&gate1["body"]));
    fleet.settled(&rem_id, "unsent", "down").await;

    // `linux-x86_64` settles, leaving only `linux-arm64` open.
    let arm_only = json!({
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
            }
        ]
    });
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2420, head, Some(arm_only)))
        .await;

    // Next tick reconciles the pending failed reminder's title before retry fires.
    fleet.after(5);
    fleet
        .stall_tick("tick-gate-reconcile", "watch", 2, 300)
        .await;
    assert_eq!(handled(&mut up, "tick-gate-reconcile").await, Handled::Done);
    let want = "stall still open: hgl-ai#2420 gate not run (linux-arm64) since 20261218T164107Z";
    assert_eq!(fleet.item(&rem_id).await.unwrap()["title"], want);

    // Channel recovers and delivers ONLY the reconciled live platform!
    fleet.after(60);
    let delivered = fleet.attempts.recv().await.unwrap();
    assert_eq!(delivered.title, want);
    fleet.settled(&rem_id, "sent", "").await;

    // Also verify startup `restore` reconciles a stale pending gate reminder on restart
    // before channel recovery delivers it (without waiting for another tick).
    up.stop().await;
    let rem_restart = stall::reminder_id("tick-gate-restart", &stall::key(&gate1["body"]));
    let stale_doc = json!({
        "id": rem_restart,
        "title": "stall still open: hgl-ai#2420 gate not run (linux-arm64, linux-x86_64) since 20261218T164107Z",
        "priority": "urgent",
        "link": "https://forge.example/o/hgl-ai/issues/2420",
        "stall": {
            "key": stall::key(&gate1["body"]),
            "event_id": "stall-not-run-gate-2420-dd89230b",
            "state_backed": true,
            "named_ids": ["20261218-172959-0c1d2e", "20261218-172240-4b5c6d"],
            "target": {
                "type": "pr_gate",
                "doc_key": pr_key,
                "repo": "hgl-ai",
                "pr": 2420,
                "head": head,
                "main": main
            }
        },
        "state": "unsent",
        "created_at": utc_stamp(fleet.clock.now()),
        "next_at": utc_stamp(fleet.clock.now()),
    });
    fleet
        .notifier()
        .doc_create(&format!("doc.notifier.item.{rem_restart}"), stale_doc)
        .await
        .unwrap();
    let _up = fleet.start().await;
    let recovered = fleet.attempts.recv().await.unwrap();
    assert_eq!(recovered.title, want);
    fleet.settled(&rem_restart, "sent", "").await;
}

/// Evicting an active stall from `doc.notifier.stalls` is distinct from resolution:
/// restart preserves an evicted still-active reminder via its own `stall.target`, and a
/// later tick drops it once `doc.state.*` resolves even when `ledger.active` is empty.
#[tokio::test]
async fn evicted_stall_reminder_stays_live_on_restart_and_drops_when_resolved() {
    let mut fleet = Fleet::new(&[None, Some("down")]).await;
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let pr_key = "doc.state.pr.hgl-ai.2410";
    let wait = json!({ "on": "landing", "since": "20261218T203000Z" });
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2410, head, Some(wait)))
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

    // t = 1h: reminder fails on channel -> stays unsent with `next_at` 30s ahead.
    fleet.after(3600);
    fleet.stall_tick("tick-evict-1", "watch", 1, 300).await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "tick-evict-1").await, Handled::Done);
    let rem_id = stall::reminder_id("tick-evict-1", &stall::key(&landing["body"]));
    fleet.settled(&rem_id, "unsent", "down").await;
    up.stop().await;

    // Simulate eviction from `doc.notifier.stalls`: `active` is empty, `dropped = 1`,
    // and `evicted` records the specific evicted key.
    let pr_stall_key = stall::key(&landing["body"]);
    let hub = fleet.notifier();
    let doc = hub.doc_get(stall::RECORD).await.unwrap().unwrap();
    let mut ledger = doc.value;
    ledger["active"] = json!({});
    ledger["dropped"] = json!(1);
    ledger["evicted"] = json!([pr_stall_key]);
    hub.doc_update(stall::RECORD, ledger, doc.revision)
        .await
        .unwrap();

    // Also add an unrelated quiet-cycle-cleared `Unknown` reminder (NOT in `evicted`):
    // startup `restore` MUST drop it while preserving the actually-evicted `rem_id`!
    let cleared_rem = stall::reminder_id("tick-old-quiet", "queued_build:old-1");
    let cleared_doc = json!({
        "id": cleared_rem,
        "title": "stall still open: build old-1 queued",
        "priority": "urgent",
        "link": "https://console.example/",
        "stall": {
            "key": "queued_build:old-1",
            "event_id": "old-ev-1",
            "fields": { "kind": "queued_build" }
        },
        "state": "unsent",
        "created_at": utc_stamp(fleet.clock.now()),
        "next_at": utc_stamp(fleet.clock.now()),
    });
    hub.doc_create(&format!("doc.notifier.item.{cleared_rem}"), cleared_doc)
        .await
        .unwrap();

    // Restart while `doc.state.pr` is STILL open: `restore` keeps evicted `rem_id` live,
    // and drops the unrelated quiet-cycle-cleared `cleared_rem`!
    let mut up = fleet.start().await;
    assert_eq!(fleet.check("stalls").await.0, Level::Warn);
    assert_eq!(fleet.item(&rem_id).await.unwrap()["state"], "unsent");
    assert_eq!(fleet.item(&cleared_rem).await.unwrap()["state"], "dropped");

    // Now `doc.state.pr` resolves while `ledger.active` is empty; watch tick drops `rem_id`!
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2410, head, None))
        .await;
    fleet.after(5);
    fleet.stall_tick("tick-evict-2", "watch", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-evict-2").await, Handled::Done);
    assert_eq!(fleet.item(&rem_id).await.unwrap()["state"], "dropped");

    // Advance past retry backoff: channel recovery never delivers either dropped reminder.
    fleet.after(3600);
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err());

    // Even if `evicted` becomes empty (e.g. after the evicted key reports again) while
    // lifetime `dropped` stays 1, another unrelated absent `Unknown` reminder STILL drops!
    up.stop().await;
    let doc = hub.doc_get(stall::RECORD).await.unwrap().unwrap();
    let mut ledger = doc.value;
    ledger["evicted"] = json!([]);
    ledger["dropped"] = json!(1);
    hub.doc_update(stall::RECORD, ledger, doc.revision)
        .await
        .unwrap();
    let cleared_rem2 = stall::reminder_id("tick-old-quiet-2", "queued_build:old-2");
    let cleared_doc2 = json!({
        "id": cleared_rem2,
        "title": "stall still open: build old-2 queued",
        "priority": "urgent",
        "link": "https://console.example/",
        "stall": {
            "key": "queued_build:old-2",
            "event_id": "old-ev-2",
            "fields": { "kind": "queued_build" }
        },
        "state": "unsent",
        "created_at": utc_stamp(fleet.clock.now()),
        "next_at": utc_stamp(fleet.clock.now()),
    });
    hub.doc_create(&format!("doc.notifier.item.{cleared_rem2}"), cleared_doc2)
        .await
        .unwrap();
    let _up = fleet.start().await;
    fleet.after(120);
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(fleet.item(&cleared_rem2).await.unwrap()["state"], "dropped");
}

/// Evicted disk reminder under `free_gb=["12"]` is still dropped on both tick and restart
/// when live `doc.state.host` moves to `50 GB free`, and suppressed/non-urgent fresh disk
/// reports reconcile pending failed reminders immediately before retry fires.
#[tokio::test]
async fn evicted_and_pending_disk_reminders_reconcile_on_live_state_and_reports() {
    // Attempts: 1=host-e initial (ok), 2=host-f initial (ok), 3=host-e reminder (fail),
    // 4=host-f reminder (fail), 5=host-f recovered retry (ok).
    let mut fleet = Fleet::new(&[None, None, Some("down"), Some("down")]).await;
    fleet
        .rule(
            "urgent",
            json!([
                {
                    "event": "evt.watcher.stall",
                    "when": { "kind": ["disk"], "host": ["host-e"], "free_gb": ["12"] }
                },
                {
                    "event": "evt.watcher.stall",
                    "when": { "kind": ["disk"], "host": ["host-f"], "level": ["critical"] }
                }
            ]),
        )
        .await;
    fleet
        .set_state_doc("doc.state.host.host-e", host_doc("host-e", 12, 200))
        .await;
    fleet
        .set_state_doc("doc.state.host.host-f", host_doc("host-f", 12, 200))
        .await;
    let mut up = fleet.start().await;

    let disk_e = json!({
        "kind": "disk", "host": "host-e", "level": "critical",
        "free_gb": 12, "min_free_gb": 200
    });
    let disk_f = json!({
        "kind": "disk", "host": "host-f", "level": "critical",
        "free_gb": 12, "min_free_gb": 200
    });
    fleet
        .publish_stall("disk-e-init", About::default(), disk_e.clone())
        .await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "disk-e-init").await, Handled::Done);
    fleet.settled("disk-e-init", "sent", "").await;

    fleet
        .publish_stall("disk-f-init", About::default(), disk_f.clone())
        .await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "disk-f-init").await, Handled::Done);
    fleet.settled("disk-f-init", "sent", "").await;

    // t = 1h: both reminders fail on channel and wait 30s for retry.
    fleet.after(3600);
    fleet.stall_tick("tick-disk-fail", "watch", 1, 300).await;
    fleet.attempts.recv().await.unwrap();
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "tick-disk-fail").await, Handled::Done);
    let rem_e = stall::reminder_id("tick-disk-fail", &stall::key(&disk_e));
    let rem_f = stall::reminder_id("tick-disk-fail", &stall::key(&disk_f));
    fleet.settled(&rem_e, "unsent", "down").await;
    fleet.settled(&rem_f, "unsent", "down").await;

    // 5s later (BEFORE retry and with NO watch tick!):
    // - host-f gets a suppressed 50 GB report -> pending `rem_f` is retitled IMMEDIATELY!
    // - host-e gets a non-urgent 50 GB report -> pending `rem_e` is dropped IMMEDIATELY!
    fleet.after(5);
    fleet
        .publish_stall(
            "disk-f-50",
            About::default(),
            json!({
                "kind": "disk", "host": "host-f", "level": "critical",
                "free_gb": 50, "min_free_gb": 200
            }),
        )
        .await;
    assert_eq!(handled(&mut up, "disk-f-50").await, Handled::Done);
    let want_f = "stall still open: host-f disk critical (50 GB free, min 200 GB)";
    assert_eq!(fleet.item(&rem_f).await.unwrap()["title"], want_f);

    fleet
        .publish_stall(
            "disk-e-50",
            About::default(),
            json!({
                "kind": "disk", "host": "host-e", "level": "critical",
                "free_gb": 50, "min_free_gb": 200
            }),
        )
        .await;
    assert_eq!(handled(&mut up, "disk-e-50").await, Handled::Done);
    assert_eq!(fleet.item(&rem_e).await.unwrap()["state"], "dropped");

    // Advance 30s (still NO watch tick!): retry delivers `rem_f` with live `50 GB free`!
    fleet
        .set_state_doc("doc.state.host.host-f", host_doc("host-f", 50, 200))
        .await;
    fleet.after(30);
    let recovered_f = fleet.attempts.recv().await.unwrap();
    assert_eq!(recovered_f.title, want_f);
    fleet.settled(&rem_f, "sent", "").await;
    assert!(fleet.attempts.try_recv().is_err());

    // Now test evicted `host-e` disk reminder on restart when `doc.state.host` moves to 50 GB:
    up.stop().await;
    let rem_e_evicted = stall::reminder_id("tick-disk-evicted", &stall::key(&disk_e));
    let hub = fleet.notifier();
    let doc = hub.doc_get(stall::RECORD).await.unwrap().unwrap();
    let mut ledger = doc.value;
    ledger["active"] = json!({});
    ledger["dropped"] = json!(1);
    ledger["evicted"] = json!([stall::key(&disk_e)]);
    hub.doc_update(stall::RECORD, ledger, doc.revision)
        .await
        .unwrap();
    let evicted_disk_doc = json!({
        "id": rem_e_evicted,
        "title": "stall still open: host-e disk critical (12 GB free, min 200 GB)",
        "priority": "urgent",
        "link": "https://console.example/",
        "stall": {
            "key": stall::key(&disk_e),
            "event_id": "disk-e-init",
            "state_backed": true,
            "fields": {
                "kind": "disk",
                "host": "host-e",
                "level": "critical",
                "free_gb": "12"
            },
            "target": {
                "type": "host_disk",
                "doc_key": "doc.state.host.host-e",
                "host": "host-e",
                "level": "critical",
                "min_free_gb": 200
            }
        },
        "state": "unsent",
        "created_at": utc_stamp(fleet.clock.now()),
        "next_at": utc_stamp(fleet.clock.now()),
    });
    hub.doc_create(
        &format!("doc.notifier.item.{rem_e_evicted}"),
        evicted_disk_doc,
    )
    .await
    .unwrap();
    fleet
        .set_state_doc("doc.state.host.host-e", host_doc("host-e", 50, 200))
        .await;
    let _up = fleet.start().await;
    fleet.after(120);
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(
        fleet.item(&rem_e_evicted).await.unwrap()["state"],
        "dropped"
    );
}

/// With 260 distinct live predicates (`["12", str(n)]` for `n=100..359`) on distinct
/// 65-byte fields plus an absent-tag `["50"]` row and a 261st distinct `["50"]` row:
/// after `MemoryHub::remove` simulates 14-day expiry, the absent-tag row NEVER matches,
/// while the 261st distinct live predicate IS preserved via `doc.notifier.stall-rows.*`
/// and matches at `50 GB free` (for both ticks and restarted pending reminders). Also
/// verifies that an event omitting `free_gb` with no `doc.state.host` drops a queued
/// repeat once the unconditional row is removed.
#[tokio::test]
async fn many_long_named_matching_rows_preserve_match_across_live_changes() {
    // Part A: 260 distinct `["12", str(n)]` matches + 1 `["50"]` row with an ABSENT tag ->
    // at 50 GB after event expiry, MUST clear (absent-tag row must never falsely match).
    let mut fleet = Fleet::new(&[]).await;
    let mut urgent_rows = Vec::new();
    let mut body = serde_json::Map::new();
    body.insert("kind".into(), json!("disk"));
    body.insert("host".into(), json!("host-m"));
    body.insert("level".into(), json!("critical"));
    body.insert("free_gb".into(), json!(12));
    body.insert("min_free_gb".into(), json!(200));
    for n in 0..260_usize {
        let name = format!("f{n:03}_{}", "x".repeat(60));
        assert_eq!(name.len(), 65);
        body.insert(name.clone(), json!("yes"));
        let mut when = serde_json::Map::new();
        when.insert("kind".into(), json!(["disk"]));
        when.insert("free_gb".into(), json!(["12", (100 + n).to_string()]));
        when.insert(name, json!(["yes"]));
        urgent_rows.push(json!({ "event": "evt.watcher.stall", "when": when }));
    }
    urgent_rows.push(json!({
        "event": "evt.watcher.stall",
        "when": {
            "kind": ["disk"],
            "free_gb": ["50"],
            "missing_tag": ["absent"]
        }
    }));
    fleet
        .rule("urgent", Value::Array(urgent_rows.clone()))
        .await;
    fleet
        .set_state_doc("doc.state.host.host-m", host_doc("host-m", 12, 200))
        .await;
    let mut up = fleet.start().await;

    let body_fp = Value::Object(body.clone());
    let place = fleet
        .publish_stall("disk-fp-check", About::default(), body_fp)
        .await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "disk-fp-check").await, Handled::Done);
    fleet.bus.remove(&place);

    fleet
        .set_state_doc("doc.state.host.host-m", host_doc("host-m", 50, 200))
        .await;
    fleet.after(3600);
    fleet.stall_tick("tick-fp-1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-fp-1").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(
        fleet.check("stalls").await,
        (Level::Ok, "no active stall".into())
    );
    up.stop().await;

    // Part B: add row 261 with the 261st distinct live predicate `["50"]` and row 262
    // with `["12", "50"]` on unprojected 65-byte fields -> after event expiry, row 261
    // stays matched at 50 GB (tick + restarted pending reminder), narrowing row 262 to
    // `["50"]` preserves static-predicate proof at 50 GB, and 80 GB clears cleanly.
    let mut fleet = Fleet::new(&[None, Some("down")]).await;
    let name261 = format!("f261_{}", "y".repeat(60));
    body.insert(name261.clone(), json!("yes"));
    let mut when261 = serde_json::Map::new();
    when261.insert("kind".into(), json!(["disk"]));
    when261.insert("free_gb".into(), json!(["50"]));
    when261.insert(name261, json!(["yes"]));
    urgent_rows.push(json!({ "event": "evt.watcher.stall", "when": when261 }));
    let name262 = format!("f262_{}", "w".repeat(60));
    body.insert(name262.clone(), json!("yes"));
    let mut when262 = serde_json::Map::new();
    when262.insert("kind".into(), json!(["disk"]));
    when262.insert("free_gb".into(), json!(["12", "50"]));
    when262.insert(name262.clone(), json!(["yes"]));
    urgent_rows.push(json!({ "event": "evt.watcher.stall", "when": when262 }));
    fleet.rule("urgent", Value::Array(urgent_rows)).await;
    fleet
        .set_state_doc("doc.state.host.host-m", host_doc("host-m", 12, 200))
        .await;
    let mut up = fleet.start().await;

    let body_val = Value::Object(body);
    let place = fleet
        .publish_stall("disk-261rows", About::default(), body_val.clone())
        .await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "disk-261rows").await, Handled::Done);
    fleet.settled("disk-261rows", "sent", "").await;
    fleet.bus.remove(&place);

    fleet
        .set_state_doc("doc.state.host.host-m", host_doc("host-m", 50, 200))
        .await;
    fleet.after(3600);
    fleet.stall_tick("tick-261-1", "watch", 1, 300).await;
    let repush = fleet.attempts.recv().await.unwrap();
    let want_50 = "stall still open: host-m disk critical (50 GB free, min 200 GB)";
    assert_eq!(repush.title, want_50);
    assert_eq!(handled(&mut up, "tick-261-1").await, Handled::Done);
    let rem_261 = stall::reminder_id("tick-261-1", &stall::key(&body_val));
    fleet.settled(&rem_261, "unsent", "down").await;

    // Restart while still at 50 GB (and source event expired): pending reminder stays live!
    up.stop().await;
    let mut up = fleet.start().await;
    fleet.after(60);
    let recovered = fleet.attempts.recv().await.unwrap();
    assert_eq!(recovered.title, want_50);
    fleet.settled(&rem_261, "sent", "").await;

    // Narrow row 262 from `free_gb=["12", "50"]` to `["50"]` (dropping all other rows)
    // while still at 50 GB and after event expiry: static-predicate proof stays valid!
    let mut narrowed262 = serde_json::Map::new();
    narrowed262.insert("kind".into(), json!(["disk"]));
    narrowed262.insert("free_gb".into(), json!(["50"]));
    narrowed262.insert(name262, json!(["yes"]));
    let narrowed_rule = json!([{ "event": "evt.watcher.stall", "when": narrowed262 }]);
    fleet.rule("urgent", narrowed_rule).await;
    fleet.after(7200);
    fleet.stall_tick("tick-261-narrow", "watch", 2, 300).await;
    let repush2 = fleet.attempts.recv().await.unwrap();
    assert_eq!(repush2.title, want_50);
    assert_eq!(handled(&mut up, "tick-261-narrow").await, Handled::Done);

    // At 80 GB free: narrowed row fails -> clears cleanly!
    fleet
        .set_state_doc("doc.state.host.host-m", host_doc("host-m", 80, 200))
        .await;
    fleet.after(14400);
    fleet.stall_tick("tick-261-2", "watch", 3, 300).await;
    assert_eq!(handled(&mut up, "tick-261-2").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(
        fleet.check("stalls").await,
        (Level::Ok, "no active stall".into())
    );
    up.stop().await;

    // Part C: valid disk event omitting `free_gb` with NO `doc.state.host`, unconditional
    // row + overflow `free_gb=["50"]` rows; expire event, fail repeat, remove unconditional
    // row, restart -> missing `free_gb` MUST reject the `free_gb=["50"]` rows and drop!
    let mut fleet = Fleet::new(&[None, Some("down")]).await;
    let mut rows_c = vec![json!({
        "event": "evt.watcher.stall",
        "when": { "kind": ["disk"] }
    })];
    let mut no_free_body = serde_json::Map::new();
    no_free_body.insert("kind".into(), json!("disk"));
    no_free_body.insert("host".into(), json!("host-z"));
    no_free_body.insert("level".into(), json!("critical"));
    for n in 0..30_usize {
        let name = format!("g{n:03}_{}", "q".repeat(60));
        no_free_body.insert(name.clone(), json!("yes"));
        let mut when = serde_json::Map::new();
        when.insert("kind".into(), json!(["disk"]));
        when.insert("free_gb".into(), json!(["50"]));
        when.insert(name, json!(["yes"]));
        rows_c.push(json!({ "event": "evt.watcher.stall", "when": when }));
    }
    fleet.rule("urgent", Value::Array(rows_c.clone())).await;
    let mut up = fleet.start().await;
    let body_c = Value::Object(no_free_body);
    let place1 = fleet
        .publish_stall("disk-z-1", About::default(), body_c.clone())
        .await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "disk-z-1").await, Handled::Done);
    fleet.settled("disk-z-1", "sent", "").await;

    fleet.after(3600);
    let place2 = fleet
        .publish_stall("disk-z-2", About::default(), body_c)
        .await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "disk-z-2").await, Handled::Done);
    fleet.settled("disk-z-2", "unsent", "down").await;
    fleet.bus.remove(&place1);
    fleet.bus.remove(&place2);
    up.stop().await;

    // Remove the unconditional row (leaving only `free_gb=["50"]` rows) and restart.
    rows_c.remove(0);
    fleet.rule("urgent", Value::Array(rows_c)).await;
    let _up = fleet.start().await;
    fleet.after(120);
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(fleet.item("disk-z-2").await.unwrap()["state"], "dropped");
}

/// A disk row that only becomes applicable after a live measurement changes (e.g.
/// `free_gb=50` + non-core `tag="B"`, when the event arrived at `free_gb=12, tag="B"`)
/// retains its non-measured condition so the stall and pending reminders stay active at 50 GB.
#[tokio::test]
async fn disk_transition_matches_newly_applicable_row_with_non_core_tag() {
    let mut fleet = Fleet::new(&[None, Some("down")]).await;
    fleet
        .rule(
            "urgent",
            json!([
                {
                    "event": "evt.watcher.stall",
                    "when": { "kind": ["disk"], "host": ["host-n"], "free_gb": ["12"] }
                },
                {
                    "event": "evt.watcher.stall",
                    "when": {
                        "kind": ["disk"],
                        "host": ["host-n"],
                        "free_gb": ["50"],
                        "tag": ["B"]
                    }
                }
            ]),
        )
        .await;
    fleet
        .set_state_doc("doc.state.host.host-n", host_doc("host-n", 12, 200))
        .await;
    let mut up = fleet.start().await;

    let body = json!({
        "kind": "disk", "host": "host-n", "level": "critical",
        "free_gb": 12, "min_free_gb": 200, "tag": "B"
    });
    fleet
        .publish_stall("disk-n-init", About::default(), body.clone())
        .await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "disk-n-init").await, Handled::Done);
    fleet.settled("disk-n-init", "sent", "").await;

    // Change host-n from 12 -> 50 GB free: row 1 fails, row 2 (`free_gb=50, tag="B"`) matches!
    fleet
        .set_state_doc("doc.state.host.host-n", host_doc("host-n", 50, 200))
        .await;
    fleet.after(3600);
    fleet.stall_tick("tick-n-1", "watch", 1, 300).await;
    let repush = fleet.attempts.recv().await.unwrap();
    let want_50 = "stall still open: host-n disk critical (50 GB free, min 200 GB)";
    assert_eq!(repush.title, want_50);
    assert_eq!(handled(&mut up, "tick-n-1").await, Handled::Done);
    let rem_n = stall::reminder_id("tick-n-1", &stall::key(&body));
    fleet.settled(&rem_n, "unsent", "down").await;

    // Pending reminder also stays live on restart at 50 GB and delivers on recovery.
    up.stop().await;
    let mut up = fleet.start().await;
    fleet.after(60);
    let delivered = fleet.attempts.recv().await.unwrap();
    assert_eq!(delivered.title, want_50);
    fleet.settled(&rem_n, "sent", "").await;

    // At 80 GB: neither row matches -> clears cleanly.
    fleet
        .set_state_doc("doc.state.host.host-n", host_doc("host-n", 80, 200))
        .await;
    fleet.after(7200);
    fleet.stall_tick("tick-n-2", "watch", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-n-2").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(
        fleet.check("stalls").await,
        (Level::Ok, "no active stall".into())
    );
}

/// A suppressed fresh non-gate report refreshes the pending reminder's reconciliation
/// evidence (`fields`, `obs_event_id`) alongside its title while keeping original
/// `event_id` provenance separate, so narrowing rules before tick or restart behaves
/// accurately in both directions.
#[tokio::test]
async fn suppressed_report_refreshes_pending_reminder_evidence_keeping_provenance() {
    // 1st attempt (initial push) ok; 2nd (1h reminder) fails; 3rd (recovery after restart) ok.
    let mut fleet = Fleet::new(&[None, Some("down")]).await;
    fleet
        .rule(
            "urgent",
            json!([{
                "event": "evt.watcher.stall",
                "when": { "kind": ["disk"], "host": ["host-t"], "tag": ["A", "B"] }
            }]),
        )
        .await;
    fleet
        .set_state_doc("doc.state.host.host-t", host_doc("host-t", 12, 200))
        .await;
    let mut up = fleet.start().await;

    let disk_a = json!({
        "kind": "disk", "host": "host-t", "level": "critical",
        "free_gb": 12, "min_free_gb": 200, "tag": "A"
    });
    fleet
        .publish_stall("disk-tag-init", About::default(), disk_a.clone())
        .await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "disk-tag-init").await, Handled::Done);
    fleet.settled("disk-tag-init", "sent", "").await;

    // t = 1h: reminder fails and waits 30s for retry.
    fleet.after(3600);
    fleet.stall_tick("tick-tag-1", "watch", 1, 300).await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "tick-tag-1").await, Handled::Done);
    let rem_id = stall::reminder_id("tick-tag-1", &stall::key(&disk_a));
    fleet.settled(&rem_id, "unsent", "down").await;

    // Suppressed fresh report changes `tag` from A -> B and `free_gb` 12 -> 50.
    fleet.after(5);
    fleet
        .publish_stall(
            "disk-tag-b",
            About::default(),
            json!({
                "kind": "disk", "host": "host-t", "level": "critical",
                "free_gb": 50, "min_free_gb": 200, "tag": "B"
            }),
        )
        .await;
    assert_eq!(handled(&mut up, "disk-tag-b").await, Handled::Done);
    let item = fleet.item(&rem_id).await.unwrap();
    let want = "stall still open: host-t disk critical (50 GB free, min 200 GB)";
    assert_eq!(item["title"], want);
    assert_eq!(item["stall"]["event_id"], "disk-tag-init");
    assert_eq!(item["stall"]["obs_event_id"], "disk-tag-b");
    assert_eq!(item["stall"]["fields"]["tag"], "B");

    // Case A: narrow rule to `tag: ["B"]` before restart -> MUST stay live and deliver!
    up.stop().await;
    fleet
        .set_state_doc("doc.state.host.host-t", host_doc("host-t", 50, 200))
        .await;
    fleet
        .rule(
            "urgent",
            json!([{
                "event": "evt.watcher.stall",
                "when": { "kind": ["disk"], "host": ["host-t"], "tag": ["B"] }
            }]),
        )
        .await;
    let up = fleet.start().await;
    fleet.after(60);
    let delivered = fleet.attempts.recv().await.unwrap();
    assert_eq!(delivered.title, want);
    fleet.settled(&rem_id, "sent", "").await;

    // Case B: narrow rule to `tag: ["A"]` while a refreshed `tag: "B"` reminder is unsent ->
    // MUST drop on tick/restart instead of restoring a stale `tag: "A"` match!
    up.stop().await;
    let rem_b = stall::reminder_id("tick-tag-2", &stall::key(&disk_a));
    let mut refreshed_doc = item;
    refreshed_doc["id"] = json!(rem_b);
    refreshed_doc["state"] = json!("unsent");
    refreshed_doc["next_at"] = json!(utc_stamp(fleet.clock.now()));
    fleet
        .notifier()
        .doc_create(&format!("doc.notifier.item.{rem_b}"), refreshed_doc)
        .await
        .unwrap();
    fleet
        .rule(
            "urgent",
            json!([{
                "event": "evt.watcher.stall",
                "when": { "kind": ["disk"], "host": ["host-t"], "tag": ["A"] }
            }]),
        )
        .await;
    let _up = fleet.start().await;
    fleet.after(120);
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(fleet.item(&rem_b).await.unwrap()["state"], "dropped");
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
        unsent_pr_ready_reminder(rem_id, &key, 2410, head, place.seq, &now_stamp, next_at)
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
/// field; when live free space changes from 12 to 50 GB, a `free_gb=["12"]` rule clears
/// instead of repeating stale `12 GB free`, while a `level=["critical"]` rule repeats
/// the live `50 GB free` reading. A 321-byte `reference` rule also matches across ticks.
#[tokio::test]
async fn many_extra_scalars_do_not_crowd_out_rule_fields_or_clear_stall() {
    let long_ref = "r".repeat(321);
    let mut fleet = Fleet::new(&[]).await;
    fleet
        .rule(
            "urgent",
            json!([
                {
                    "event": "evt.watcher.stall",
                    "when": { "kind": ["disk"], "host": ["host-e"], "free_gb": ["12"] }
                },
                {
                    "event": "evt.watcher.stall",
                    "when": { "kind": ["disk"], "host": ["host-f"], "level": ["critical"] }
                },
                {
                    "event": "evt.watcher.stall",
                    "when": {
                        "kind": ["priority_evidence_unavailable"],
                        "reference": [long_ref]
                    }
                }
            ]),
        )
        .await;
    fleet
        .set_state_doc("doc.state.host.host-e", host_doc("host-e", 12, 200))
        .await;
    fleet
        .set_state_doc("doc.state.host.host-f", host_doc("host-f", 12, 200))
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

    fleet
        .publish_stall(
            "disk-f-1",
            About::default(),
            json!({
                "kind": "disk", "host": "host-f", "level": "critical",
                "free_gb": 12, "min_free_gb": 200
            }),
        )
        .await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "disk-f-1").await, Handled::Done);

    // 321-byte `reference` matches initially and survives quiet watch ticks.
    fleet
        .publish_stall(
            "prio-long-1",
            About::default(),
            json!({
                "kind": "priority_evidence_unavailable",
                "reference": long_ref,
                "detail": "missing"
            }),
        )
        .await;
    fleet.attempts.recv().await.unwrap();
    assert_eq!(handled(&mut up, "prio-long-1").await, Handled::Done);

    // Tick at 5m keeps all 3 active (none falsely cleared by extra scalars or 321-byte value).
    fleet.after(300);
    fleet.stall_tick("tick-ex-1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-ex-1").await, Handled::Done);
    assert_eq!(
        fleet.check("stalls").await,
        (
            Level::Ok,
            "3 active stalls tracked for re-notification".into()
        )
    );

    // Both hosts change from 12 to 50 GB free (still critical with min 200):
    // - host-e (`free_gb=["12"]`) clears on the due tick (no stale "12 GB free" repeat!);
    // - host-f (`level=["critical"]`) repeats with the live "50 GB free" reading!
    fleet
        .set_state_doc("doc.state.host.host-e", host_doc("host-e", 50, 200))
        .await;
    fleet
        .set_state_doc("doc.state.host.host-f", host_doc("host-f", 50, 200))
        .await;
    fleet
        .publish_stall(
            "disk-f-suppressed-50",
            About::default(),
            json!({
                "kind": "disk", "host": "host-f", "level": "critical",
                "free_gb": 50, "min_free_gb": 200
            }),
        )
        .await;
    assert_eq!(
        handled(&mut up, "disk-f-suppressed-50").await,
        Handled::Done
    );
    assert!(fleet.attempts.try_recv().is_err());

    fleet.after(3300);
    fleet.stall_tick("tick-ex-2", "watch", 2, 300).await;
    let repush = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        repush.title,
        "stall still open: host-f disk critical (50 GB free, min 200 GB)"
    );
    assert_eq!(handled(&mut up, "tick-ex-2").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(
        fleet.check("stalls").await,
        (
            Level::Ok,
            "1 active stall tracked for re-notification".into()
        )
    );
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

/// Every `ok` example of v9 is taken, and every `bad` and `reader-bad` one is refused.
#[tokio::test]
async fn the_v9_stall_examples_are_taken_or_refused() {
    let fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let groups = play_stall_examples(&fleet, &mut up, "v9").await;
    assert_eq!(groups, ["bad", "ok", "reader-bad"]);
}

/// Every `ok` example of v10 is taken, and every `bad` and `reader-bad` one is refused.
#[tokio::test]
async fn the_v10_stall_examples_are_taken_or_refused() {
    let fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let groups = play_stall_examples(&fleet, &mut up, "v10").await;
    assert_eq!(groups, ["bad", "ok", "reader-bad"]);
}

/// Only v2, v9 and v10 are read; other versions are refused rather than read as another version.
#[tokio::test]
async fn a_stall_of_an_unsupported_version_is_refused() {
    let fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    for version in [4, 6, 7, 8] {
        let id = format!("of-v{version}");
        let mut event = v9_example("disk", &id);
        event["env"]["v"] = json!(version);
        fleet.inject_stall(&event);
        let outcome = handled(&mut up, &id).await;
        assert!(matches!(outcome, Handled::Refused(_)), "{id}: {outcome:?}");
    }
}

fn v10_example(name: &str, id: &str) -> Value {
    let mut event = example("watcher/evt.watcher.stall.v10", name);
    event["env"]["id"] = json!(id);
    event
}

#[tokio::test]
async fn wait_overdue_v10_uses_event_key_and_formats_causes() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    for (name, id, expected_title, expected_key) in [
        (
            "wait-overdue-late",
            "wo-late",
            "stall: demo#12 waits for the lander to admit its pull request. (owed by lander on host-a, due 20270102T110000Z)\nTo go on: hgl-ai land override merge demo#40 --reason TEXT",
            "wait:coordinator:task.demo.12",
        ),
        (
            "wait-overdue-message-operator",
            "wo-msg",
            "stall: The lander cannot finish message evt-0022-7c1e and holds what comes after it. (owed by operator, since 20270101T090000Z)\nTo go on: hgl-ai land override skip evt-0022-7c1e --reason TEXT",
            "wait:lander:message.evt-0022-7c1e",
        ),
        (
            "wait-overdue-old",
            "wo-old",
            "stall: demo#40 waiting on review (owed by review-demo#12, since 20270101T100000Z)",
            "wait:coordinator:pull.demo.40",
        ),
        (
            "wait-overdue-unknown-on",
            "wo-pass",
            "stall: pass demo waiting on answer (owed by owner, due 20270102T110000Z)",
            "wait:coordinator:pass.demo",
        ),
        (
            "wait-overdue-unnamed",
            "wo-unnamed",
            "stall: demo#15 (coordinator) has no wait record since 20270102T113000Z",
            "wait:coordinator:task.demo.15",
        ),
    ] {
        fleet.inject_stall(&v10_example(name, id));
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        let sent = fleet.attempts.recv().await.unwrap();
        assert_eq!(sent.title, expected_title, "{name}");
        let (ledger, _) = stall::load(&fleet.notifier()).await.unwrap();
        assert!(ledger.active.contains_key(expected_key), "{name}");
    }

    // A repeat with another event id and the same v10 `key` is deduplicated.
    let replay = v10_example("wait-overdue-late", "wo-late-repeat");
    fleet.inject_stall(&replay);
    assert_eq!(handled(&mut up, "wo-late-repeat").await, Handled::Done);
    assert_eq!(fleet.item("wo-late-repeat").await, None);
    assert!(fleet.attempts.try_recv().is_err());

    // Another v10 stall kind also keys by its own event `key`.
    let mut disk = v10_example("disk", "v10-disk-1");
    disk["body"]["key"] = json!("disk:custom:host-a");
    fleet.inject_stall(&disk);
    assert_eq!(handled(&mut up, "v10-disk-1").await, Handled::Done);
    assert!(fleet.attempts.recv().await.is_some());
    let (ledger, _) = stall::load(&fleet.notifier()).await.unwrap();
    assert!(ledger.active.contains_key("disk:custom:host-a"));

    // Whitespace/control-only `way` is omitted rather than emitting a trailing `To go on: `.
    let mut blank_way = v10_example("wait-overdue-late", "wo-blank-way");
    blank_way["body"]["key"] = json!("wait:coordinator:task.demo.99");
    blank_way["body"]["item"] = json!({ "task": { "repo": "demo", "issue": 99 } });
    blank_way["body"]["way"] = json!(" \t\r\n\u{7}");
    fleet.inject_stall(&blank_way);
    assert_eq!(handled(&mut up, "wo-blank-way").await, Handled::Done);
    let sent = fleet.attempts.recv().await.unwrap();
    assert!(!sent.title.contains("To go on:"), "{}", sent.title);

    // Unknown open-list item kind is accepted and formatted as "other".
    let mut open_item = v10_example("wait-overdue-unnamed", "wo-open-item");
    open_item["body"]["key"] = json!("wait:coordinator:custom.1");
    open_item["body"]["item"] = json!({ "custom": { "id": "1" } });
    fleet.inject_stall(&open_item);
    assert_eq!(handled(&mut up, "wo-open-item").await, Handled::Done);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent.title,
        "stall: other (coordinator) has no wait record since 20270102T113000Z"
    );

    // Additional wait_overdue reader checks: mismatched item key, invalid key_token on a known
    // item kind, empty owed_by, bad timestamps.
    let mut bad_item_key = v10_example("wait-overdue-late", "wo-bad-item-key");
    bad_item_key["body"]["key"] = json!("wait:coordinator:task.demo.99");
    let mut bad_token = v10_example("wait-overdue-message-operator", "wo-bad-token");
    bad_token["body"]["item"] = json!({ "message": { "id": "_".repeat(120) } });
    let mut bad_owed = v10_example("wait-overdue-late", "wo-bad-owed");
    bad_owed["body"]["owed_by"] = json!({});
    let mut bad_since = v10_example("wait-overdue-unnamed", "wo-bad-since");
    bad_since["body"]["since"] = json!("20271399T000000Z");
    let mut bad_until = v10_example("wait-overdue-late", "wo-bad-until");
    bad_until["body"]["until"] = json!("20271399T000000Z");
    for (id, event) in [
        ("wo-bad-item-key", bad_item_key),
        ("wo-bad-token", bad_token),
        ("wo-bad-owed", bad_owed),
        ("wo-bad-since", bad_since),
        ("wo-bad-until", bad_until),
    ] {
        fleet.inject_stall(&event);
        let outcome = handled(&mut up, id).await;
        assert!(matches!(outcome, Handled::Refused(_)), "{id}: {outcome:?}");
    }
}

/// Under v10 keys, `disk` (`disk:<host>`) shares one key across `low` and `critical`, and
/// `ready_stalled` (`ready-stalled:<repo>#<pr>:<head>:<on>`) shares one key across distinct
/// `since` waits. Escalating disk level or reopening `ready_stalled` with a new `since` inside
/// backoff must push immediately, update `StateTarget`, and stay active across `watch` ticks.
#[tokio::test]
async fn v10_disk_escalation_and_ready_stalled_reopen_push_and_stay_active() {
    let mut fleet = Fleet::new(&[]).await;
    fleet
        .set_state_doc("doc.state.host.host-a", host_doc("host-a", 31, 20))
        .await;
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    fleet
        .set_state_doc(
            "doc.state.pr.hgl-ai.2410",
            pr_doc(
                "hgl-ai",
                2410,
                head,
                Some(json!({ "on": "landing", "since": "20261218T203000Z" })),
            ),
        )
        .await;
    let mut up = fleet.start().await;

    // Initial v10 `disk` (`low`, key `disk:host-a`) and `ready_stalled` push immediately.
    let disk_low = v10_example("disk", "v10-disk-low");
    fleet.inject_stall(&disk_low);
    assert_eq!(handled(&mut up, "v10-disk-low").await, Handled::Done);
    assert_eq!(
        fleet.attempts.recv().await.unwrap().title,
        "stall: host-a disk low (31 GB free, min 20 GB)"
    );

    let ready_1 = v10_example("ready-stalled-landing", "v10-ready-1");
    fleet.inject_stall(&ready_1);
    assert_eq!(handled(&mut up, "v10-ready-1").await, Handled::Done);
    assert_eq!(
        fleet.attempts.recv().await.unwrap().title,
        "stall: hgl-ai#2410 waiting on landing since 20261218T203000Z"
    );

    // Within backoff (5 min later), host-a escalates to `critical` under the same `disk:host-a`
    // key, and the PR re-opens landing with a newer `since` under the same `ready-stalled:...` key.
    fleet.after(300);
    fleet
        .set_state_doc("doc.state.host.host-a", host_doc("host-a", 12, 20))
        .await;
    let mut disk_crit = disk_low.clone();
    disk_crit["env"]["id"] = json!("v10-disk-crit");
    disk_crit["body"]["level"] = json!("critical");
    disk_crit["body"]["free_gb"] = json!(12);
    fleet.inject_stall(&disk_crit);
    assert_eq!(handled(&mut up, "v10-disk-crit").await, Handled::Done);
    assert_eq!(
        fleet.attempts.recv().await.unwrap().title,
        "stall: host-a disk critical (12 GB free, min 20 GB)"
    );

    fleet
        .set_state_doc(
            "doc.state.pr.hgl-ai.2410",
            pr_doc(
                "hgl-ai",
                2410,
                head,
                Some(json!({ "on": "landing", "since": "20261218T210000Z" })),
            ),
        )
        .await;
    let mut ready_2 = ready_1.clone();
    ready_2["env"]["id"] = json!("v10-ready-2");
    ready_2["body"]["since"] = json!("20261218T210000Z");
    fleet.inject_stall(&ready_2);
    assert_eq!(handled(&mut up, "v10-ready-2").await, Handled::Done);
    assert_eq!(
        fleet.attempts.recv().await.unwrap().title,
        "stall: hgl-ai#2410 waiting on landing since 20261218T210000Z"
    );

    // Next watch tick still inside backoff verifies live state and keeps BOTH stalls active
    // rather than resolving them against stale `low` / old `since` targets.
    fleet.after(300);
    fleet.stall_tick("v10-tick-1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "v10-tick-1").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    let (ledger, _) = stall::load(&fleet.notifier()).await.unwrap();
    assert!(ledger.active.contains_key("disk:host-a"));
    assert!(ledger.active.contains_key(
        "ready-stalled:hgl-ai#2410:1f0d3c4b5a69788796a5b4c3d2e1f00112233445:landing"
    ));

    // Once backoff elapses, the watch tick reminds for the escalated `critical` disk and newer
    // `ready_stalled` wait.
    fleet.after(3600);
    fleet.stall_tick("v10-tick-2", "watch", 2, 300).await;
    assert_eq!(handled(&mut up, "v10-tick-2").await, Handled::Done);
    let mut reminders = vec![
        fleet.attempts.recv().await.unwrap().title,
        fleet.attempts.recv().await.unwrap().title,
    ];
    reminders.sort();
    assert_eq!(
        reminders,
        [
            "stall still open: hgl-ai#2410 waiting on landing since 20261218T210000Z",
            "stall still open: host-a disk critical (12 GB free, min 20 GB)",
        ]
    );
}

fn v9_example(name: &str, id: &str) -> Value {
    let mut event = example("watcher/evt.watcher.stall.v9", name);
    event["env"]["id"] = json!(id);
    event
}

const FORGE_KEYS: &str = "forge bucket has 283,566 keys (limit 150,000) since 20270101T080000Z";

/// The title says the unit, the size and the limit. The unit and the limit's name are the key:
/// another limit and another unit are told at once, and the same one is not told again.
#[tokio::test]
async fn a_large_bucket_is_told_for_each_unit_and_limit() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let keys = v9_example("bucket-size-keys", "forge-keys");
    let mut gb = v9_example("bucket-size-gb", "forge-gb");
    gb["body"]["unit"] = json!("forge");
    // One byte past the limit is not shown as the limit.
    gb["body"]["bytes"] = json!(40_000_000_001_u64);
    let mut again = keys.clone();
    again["env"]["id"] = json!("forge-keys-again");
    again["body"]["keys"] = json!(290_000);
    let state = v9_example("bucket-size-gb", "state-gb");
    let forge_gb = "forge bucket has 40.1 GB (limit 40 GB) since 20270101T080000Z";
    let state_gb = "state bucket has 41.5 GB (limit 40 GB) since 20270101T080000Z";
    for (event, detail) in [
        (&keys, Some(FORGE_KEYS)),
        (&gb, Some(forge_gb)),
        (&again, None),
        (&state, Some(state_gb)),
    ] {
        fleet.inject_stall(event);
        let id = event["env"]["id"].as_str().unwrap();
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        match detail {
            Some(detail) => {
                let sent = fleet.attempts.recv().await.unwrap();
                assert_eq!(sent.title, format!("stall: {detail}"));
            }
            None => assert_eq!(fleet.item(id).await, None),
        }
    }
}

const TRACKED: &str = "1 active stall tracked for re-notification";

impl Fleet {
    /// Report the keys of forge's bucket as the event `id`, and expect this start of a title, or
    /// no message.
    async fn bucket(&mut self, up: &mut Up, id: &str, told: Option<&str>) {
        self.inject_stall(&v9_example("bucket-size-keys", id));
        assert_eq!(handled(up, id).await, Handled::Done);
        match told {
            Some(start) => {
                let sent = self.attempts.recv().await.unwrap();
                assert_eq!(sent.title, format!("{start}: {FORGE_KEYS}"), "{id}");
            }
            None => assert_eq!(self.item(id).await, None, "{id}"),
        }
    }

    /// A `watch` tick, and what the health check `stalls` says after it.
    async fn watched(&self, up: &mut Up, seq: u64, want: &str) {
        let tick = format!("tick-{seq}");
        self.stall_tick(&tick, "watch", seq, 300).await;
        assert_eq!(handled(up, &tick).await, Handled::Done);
        let check = self.check("stalls").await;
        assert_eq!(check, (Level::Ok, want.into()), "{tick}");
    }

    async fn bucket_rule(&self, every: &str) {
        let limits = json!({ "bucket_alert_every": every });
        self.rule("stall_limits", limits).await;
    }
}

/// The watcher reports a bucket once in each interval, with `watch` ticks in between. Each
/// report is told, as still open, also one that comes some seconds early. One inside the
/// interval is not, but it keeps the stall: that is over two intervals after the last report.
#[tokio::test]
async fn a_large_bucket_is_told_again_after_each_interval() {
    const DAY: i64 = 86_400;
    for (rule, every) in [(None, DAY), (Some("12h"), DAY / 2), (Some("30d"), 30 * DAY)] {
        let mut fleet = Fleet::new(&[]).await;
        if let Some(rule) = rule {
            fleet.bucket_rule(rule).await;
        }
        let mut up = fleet.start().await;
        fleet.bucket(&mut up, "first", Some("stall")).await;
        for seq in [1, 2] {
            fleet.after(every / 4);
            fleet.watched(&mut up, seq, TRACKED).await;
        }
        fleet.after(every / 2 - 5);
        let again = Some("stall still open");
        fleet.bucket(&mut up, "second", again).await;
        fleet.after(every / 2);
        fleet.bucket(&mut up, "soon", None).await;

        // Two and a half intervals less a second since the last message, two since the last
        // report.
        fleet.after(2 * every - 1);
        fleet.watched(&mut up, 3, TRACKED).await;
        fleet.after(1);
        fleet.watched(&mut up, 4, "no active stall").await;
        fleet.bucket(&mut up, "anew", Some("stall")).await;
        assert!(fleet.attempts.try_recv().is_err());
    }
}

/// A report is judged by the interval that the rules have then. A shorter one does not end the
/// stall before the watcher has reported by it.
#[tokio::test]
async fn a_changed_interval_holds_for_the_next_report_of_a_bucket() {
    const DAY: i64 = 86_400;
    let mut fleet = Fleet::new(&[]).await;
    fleet.bucket_rule("30d").await;
    let mut up = fleet.start().await;
    fleet.bucket(&mut up, "first", Some("stall")).await;
    fleet.after(3 * DAY);
    fleet.bucket_rule("1d").await;
    fleet.watched(&mut up, 1, TRACKED).await;
    let again = Some("stall still open");
    fleet.bucket(&mut up, "by-day", again).await;
    fleet.after(DAY);
    fleet.bucket_rule("30d").await;
    fleet.bucket(&mut up, "longer", None).await;
}

/// The longest interval that the rules take ends at no stamp, and is not cut.
#[tokio::test]
async fn a_bucket_with_the_longest_interval_stays_tracked() {
    let mut fleet = Fleet::new(&[]).await;
    fleet.bucket_rule("9999999d").await;
    let mut up = fleet.start().await;
    fleet.bucket(&mut up, "first", Some("stall")).await;
    fleet.after(300 * 365 * 86_400);
    fleet.watched(&mut up, 1, TRACKED).await;
    fleet.bucket(&mut up, "centuries-later", None).await;
}

/// The title says the store, the level, the share, the limit, the growth, the time left and the
/// largest streams, as far as the watcher knows them.
#[tokio::test]
async fn a_full_hub_store_says_how_full_it_is_and_what_fills_it() {
    const THREE: &str = "; largest: KV_doc_state 21.5 GB, EVT 15.0 GB, KV_doc_forge 9.7 GB";
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    for (n, (name, want, largest)) in [
        (
            "file-high",
            "file store high: 70% of 68.7 GB used, grows 2.1 GB an hour, 9h left",
            THREE,
        ),
        (
            "file-critical",
            "file store critical: 93% of 68.7 GB used, grows 11.8 GB an hour, less than 1h left",
            THREE,
        ),
        (
            "file-critical-below-the-first-share",
            "file store critical: 50% of 68.7 GB used, grows 8.6 GB an hour, 4h left",
            "; largest: KV_doc_state 21.5 GB, EVT 8.6 GB",
        ),
        (
            "growth-rounded-up",
            "file store critical: 99% of 68.7 GB used, grows 1 B an hour, 2h left",
            THREE,
        ),
        (
            "file-shrinks",
            "file store high: 70% of 68.7 GB used, shrinks 1.1 GB an hour",
            THREE,
        ),
        (
            "growth-not-measured",
            "file store high: 70% of 68.7 GB used, growth not measured yet",
            THREE,
        ),
        (
            "memory-critical-over-its-limit",
            "memory store critical: 125% of 4.3 GB used, grows 1.1 GB an hour, full",
            "; largest: KV_lease 5.4 GB",
        ),
        (
            "memory-high-no-stream-known",
            "memory store high: 75% of 4.3 GB used, not growing",
            "",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut event = v9_example(&format!("hub-store-{name}"), name);
        // Each is a crossing of its own.
        event["body"]["since"] = json!(format!("20270101T16390{n}Z"));
        fleet.inject_stall(&event);
        let sent = fleet.attempts.recv().await.unwrap();
        assert_eq!(sent.title, format!("stall: hub {want}{largest}"), "{name}");
    }
}

/// One message for a crossing of a store and level: none for a report of the same crossing with
/// other figures, and no reminder. Another store, another level and a later crossing are told.
#[tokio::test]
async fn each_crossing_of_the_hub_store_is_told_once() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let first = v9_example("hub-store-file-high", "first");
    let change = |id: &str, field: &str, value: Value| {
        let mut event = first.clone();
        event["env"]["id"] = json!(id);
        event["body"][field] = value;
        event
    };
    let figures = change("figures", "used_bytes", json!(50_000_000_000_u64));
    for (event, told) in [
        (&first, true),
        (&figures, false),
        (&change("memory", "store", json!("memory")), true),
        (&v9_example("hub-store-file-critical", "critical"), true),
        (&change("later", "since", json!("20270102T163900Z")), true),
    ] {
        let id = event["env"]["id"].as_str().unwrap();
        fleet.inject_stall(event);
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        assert_eq!(fleet.item(id).await.is_some(), told, "{id}");
        if told {
            assert!(fleet.attempts.recv().await.is_some());
        }
    }
    for seq in [1, 2] {
        fleet.after(86_400);
        fleet.watched(&mut up, seq, "no active stall").await;
    }

    // Also after a restart.
    up.stop().await;
    let mut up = fleet.start().await;
    let mut replay = first.clone();
    replay["env"]["id"] = json!("replay");
    fleet.inject_stall(&replay);
    assert_eq!(handled(&mut up, "replay").await, Handled::Done);
    assert_eq!(fleet.item("replay").await, None);
    assert!(fleet.attempts.try_recv().is_err());
}

/// Stream names that do not fit in the title follow it whole, in the same message.
#[tokio::test]
async fn long_stream_names_of_the_hub_store_are_not_cut() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    let mut event = v9_example("hub-store-file-high", "long-names");
    let mut names = Vec::new();
    for (n, size) in ["21.5 GB", "15.0 GB", "9.7 GB"].into_iter().enumerate() {
        let name = format!("{n}{}", "s".repeat(254));
        event["body"]["largest"][n]["stream"] = json!(name);
        names.push(format!("{name} {size}"));
    }
    fleet.inject_stall(&event);
    let sent = fleet.attempts.recv().await.unwrap();
    let title = "stall: hub file store high: 70% of 68.7 GB used, grows 2.1 GB an hour, 9h left";
    let want = format!("{title}\nLargest streams: {}", names.join(", "));
    assert_eq!(sent.title, want);
}

/// An event that waited in the watcher's outbox for longer than the hub holds one is told, once.
/// Its record takes no field that the contract does not name.
#[tokio::test]
async fn a_late_hub_store_is_told_once() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let mut event = v9_example("hub-store-file-high", "late");
    event["body"]["since"] = json!("20261218T000000Z");
    event["body"]["tasks"] = json!("not of this kind");
    fleet.after(20 * 86_400);
    fleet.inject_stall(&event);
    assert_eq!(handled(&mut up, "late").await, Handled::Done);
    assert!(fleet.attempts.recv().await.is_some());
    let hub = fleet.notifier();
    let told = hub.doc_keys(stall::TOLD_PREFIX).await.unwrap();
    assert_eq!(told.len(), 1);
    let record = hub.doc_get(&told[0]).await.unwrap().unwrap().value;
    assert_eq!(record["key"], "hub_store:file:high");
    assert_eq!(record.get("tasks"), None);

    event["env"]["id"] = json!("late-again");
    fleet.inject_stall(&event);
    assert_eq!(handled(&mut up, "late-again").await, Handled::Done);
    assert_eq!(fleet.item("late-again").await, None);
}

#[tokio::test]
async fn a_hub_store_since_no_time_is_refused() {
    let fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let mut event = v9_example("hub-store-file-high", "no-time");
    event["body"]["since"] = json!("20261399T000000Z");
    fleet.inject_stall(&event);
    let outcome = handled(&mut up, "no-time").await;
    assert!(matches!(outcome, Handled::Refused(_)), "{outcome:?}");
}

/// The spaces of a command can be part of an argument, and a secret in it is masked.
#[tokio::test]
async fn a_held_train_keeps_the_spaces_of_its_command() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    let command = "hgl-ai rules set lander.figures.red_builds 63 --reason 'red  build'";
    let mut event = v9_example("train-held", "spaces");
    event["body"]["command"] = json!(command);
    fleet.inject_stall(&event);
    let title = fleet.attempts.recv().await.unwrap().title;
    assert!(
        title.ends_with(&format!("\nTo go on: {command}")),
        "{title}"
    );

    let secret = ["ghp_", &"a1B2".repeat(9)].concat();
    event["env"]["id"] = json!("secret");
    event["body"]["command"] = json!(format!("hgl-ai rules set --token {secret}"));
    event["body"]["since"] = json!("20270101T092300Z");
    fleet.inject_stall(&event);
    let title = fleet.attempts.recv().await.unwrap().title;
    assert!(
        title.contains("To go on: hgl-ai") && !title.contains(&secret),
        "{title}"
    );
}

/// Another figure is another stall, and the command is shown whole under the title.
#[tokio::test]
async fn a_held_train_is_told_with_its_command() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    for (name, limit) in [
        ("train-held", 24),
        ("train-held-figure-raised-too-little", 40),
    ] {
        let event = v9_example(name, name);
        fleet.inject_stall(&event);
        let want = format!(
            "stall: demo train held by the red build limit since 20270101T082300Z: \
             20 spent, next step 43, limit {limit} (#34, #36, #41)\nTo go on: {}",
            event["body"]["command"].as_str().unwrap()
        );
        assert_eq!(fleet.attempts.recv().await.unwrap().title, want);
    }
}

/// `next == 0` with a non-zero `figure` is refused even when `spent > figure`, matching State.
#[tokio::test]
async fn a_held_train_with_zero_next_and_nonzero_figure_is_refused() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;

    let mut bad = v9_example("train-held", "held-zero-next");
    bad["body"]["spent"] = json!(25);
    bad["body"]["next"] = json!(0);
    bad["body"]["figure"] = json!(24);
    fleet.inject_stall(&bad);
    let outcome = handled(&mut up, "held-zero-next").await;
    assert!(matches!(outcome, Handled::Refused(_)), "{outcome:?}");
    assert_eq!(fleet.item("held-zero-next").await, None);

    // Zero next is allowed when figure is 0 (`ok/no-extra-builds-allowed.json`).
    let mut zero = v9_example("train-held", "held-zero-figure");
    zero["body"]["spent"] = json!(0);
    zero["body"]["next"] = json!(0);
    zero["body"]["figure"] = json!(0);
    fleet.inject_stall(&zero);
    assert_eq!(handled(&mut up, "held-zero-figure").await, Handled::Done);
    assert!(fleet.attempts.recv().await.is_some());
}

/// Before reminding of a held train, `doc.lander.held.<repo>` is read: fresh `members` and
/// `command` come from the document; a failed or invalid read ends nothing; a changed hold
/// figure/since or deleted document resolves the stall and sends no reminder.
#[tokio::test]
async fn a_held_train_reminds_from_doc_lander_held_with_fresh_members_and_command() {
    let mut fleet = Fleet::new(&[]).await;
    let unreadable = Arc::new(Mutex::new(std::collections::BTreeSet::<String>::new()));
    let hub: Arc<dyn Hub> = Arc::new(test_hub::FaultHub::wrap(
        Arc::new(fleet.notifier()),
        InvalidDocHooks(unreadable.clone()),
    ));
    let lander = fleet.bus.connect("lander");
    let mut held: Value =
        serde_json::from_str(&CONTRACTS["lander/doc.lander.held.v1.examples/ok/hold.json"])
            .unwrap();
    let rev = lander
        .doc_create("doc.lander.held.demo", held.clone())
        .await
        .unwrap();

    let mut up = fleet.start_with(hub).await;
    let event = v9_example("train-held", "held-1");
    fleet.inject_stall(&event);
    assert_eq!(handled(&mut up, "held-1").await, Handled::Done);
    assert!(fleet.attempts.recv().await.is_some());

    // Update only `members` and `command` (e.g. a new `--at` revision): Watcher sends no new
    // event, so the reminder takes both from `doc.lander.held.demo`.
    let updated_cmd = "hgl-ai land override drop demo#34 --at 9 --reason 'red  build'";
    held["members"] = json!([34, 41]);
    held["command"] = json!(updated_cmd);
    let rev = lander
        .doc_update("doc.lander.held.demo", held.clone(), rev)
        .await
        .unwrap();

    // A failed read of `doc.lander.held.demo` ends nothing and sends no reminder.
    fleet.after(3600);
    unreadable
        .lock()
        .unwrap()
        .insert("doc.lander.held.demo".into());
    fleet.watched(&mut up, 1, TRACKED).await;
    assert!(fleet.attempts.try_recv().is_err());
    unreadable.lock().unwrap().clear();

    // An invalid document (`next == 0` with non-zero `figure`) also ends nothing.
    let mut corrupt = held.clone();
    corrupt["spent"] = json!(25);
    corrupt["next"] = json!(0);
    let rev = lander
        .doc_update("doc.lander.held.demo", corrupt, rev)
        .await
        .unwrap();
    fleet.watched(&mut up, 2, TRACKED).await;
    assert!(fleet.attempts.try_recv().is_err());

    // Restore valid document with the updated `members` and `command`: next tick reminds with both.
    let rev = lander
        .doc_update("doc.lander.held.demo", held.clone(), rev)
        .await
        .unwrap();
    fleet.watched(&mut up, 3, TRACKED).await;
    let reminder = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        reminder.title,
        format!(
            "stall still open: demo train held by the red build limit since 20270101T082300Z: \
             20 spent, next step 43, limit 24 (#34, #41)\nTo go on: {updated_cmd}"
        )
    );

    // Changing `figure` (or `since`/`spent`/`next`) ends the old hold without reminding.
    let mut raised = held.clone();
    raised["figure"] = json!(40);
    let rev = lander
        .doc_update("doc.lander.held.demo", raised, rev)
        .await
        .unwrap();
    fleet.after(7200);
    fleet.watched(&mut up, 4, "no active stall").await;
    assert!(fleet.attempts.try_recv().is_err());

    // A second hold whose document is deleted when the train goes on also resolves cleanly.
    let second = v9_example("train-held-figure-raised-too-little", "held-2");
    fleet.inject_stall(&second);
    assert_eq!(handled(&mut up, "held-2").await, Handled::Done);
    assert!(fleet.attempts.recv().await.is_some());
    lander
        .doc_delete("doc.lander.held.demo", rev)
        .await
        .unwrap();
    fleet.after(3600);
    fleet.watched(&mut up, 5, "no active stall").await;
    assert!(fleet.attempts.try_recv().is_err());
}

#[tokio::test]
async fn the_stall_kinds_say_what_they_are_about() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    for (name, title) in [
        (
            "version-drift",
            "stall: bridge versions differ since 20261230T201500Z: host-a 9f03a7e5, host-b 4be1c0d2",
        ),
        (
            "test-queue-idle",
            "stall: 12 test run(s) waiting on host-b beside 3 free slot(s) since 20261230T101500Z",
        ),
        (
            "turns-at-limit",
            "stall: 3 turn(s) on host-a ended at the time limit within 4h \
             (number reached 20261231T104500Z): demo#12, demo#15",
        ),
    ] {
        fleet.inject_stall(&example("watcher/evt.watcher.stall.v9", name));
        assert_eq!(fleet.attempts.recv().await.unwrap().title, title);
    }
}

/// Without tasks the title ends with the time.
#[tokio::test]
async fn turns_at_the_limit_without_tasks_name_none() {
    let mut fleet = Fleet::new(&[]).await;
    let _up = fleet.start().await;
    fleet.inject_stall(&example(
        "watcher/evt.watcher.stall.v9",
        "turns-at-limit-without-tasks",
    ));
    let title = fleet.attempts.recv().await.unwrap().title;
    assert!(
        title.ends_with("(number reached 20261231T104500Z)"),
        "{title}"
    );
}

/// One message for a crossing on a host: not for the same event, nor for another event of
/// the same crossing, also after the repeat wait and quiet `watch` cycles.
#[tokio::test]
async fn turns_at_the_limit_are_told_once_for_each_host_and_crossing() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let first = example("watcher/evt.watcher.stall.v9", "turns-at-limit");
    let id = first["env"]["id"].as_str().unwrap();
    fleet.inject_stall(&first);
    assert_eq!(handled(&mut up, id).await, Handled::Done);
    assert!(fleet.attempts.recv().await.is_some());

    // The hub can store an event twice under its id.
    let again = fleet.inject_stall(&first);
    up.running
        .wait(|s| s.handled.iter().any(|(at, ..)| *at == again))
        .await;
    let mut more = first.clone();
    more["env"]["id"] = json!("same-crossing");
    more["body"]["turns"] = json!(4);
    fleet.inject_stall(&more);
    assert_eq!(handled(&mut up, "same-crossing").await, Handled::Done);

    for (n, tick) in ["turns-tick-1", "turns-tick-2"].into_iter().enumerate() {
        fleet.after(30_000);
        fleet.stall_tick(tick, "watch", n as u64 + 1, 300).await;
        assert_eq!(handled(&mut up, tick).await, Handled::Done);
    }
    more["env"]["id"] = json!("same-crossing-later");
    fleet.inject_stall(&more);
    assert_eq!(handled(&mut up, "same-crossing-later").await, Handled::Done);
    for quiet in ["same-crossing", "same-crossing-later"] {
        assert_eq!(fleet.item(quiet).await, None);
    }

    // Another host, and another crossing on the first one in the same second.
    let mut other = first.clone();
    other["env"]["id"] = json!("other-host");
    other["body"]["host"] = json!("host-b");
    let mut crossing = first.clone();
    crossing["env"]["id"] = json!("next-crossing");
    crossing["body"]["turn"] = json!("20261231T084501Z-host-a-impl-demo-16-1-1");
    for (id, event, host) in [
        ("other-host", &other, "host-b"),
        ("next-crossing", &crossing, "host-a"),
    ] {
        fleet.inject_stall(event);
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        // The next message is this one, so nothing before it was sent twice.
        let title = fleet.attempts.recv().await.unwrap().title;
        assert!(
            title.starts_with(&format!("stall: 3 turn(s) on {host} ")),
            "{title}"
        );
    }
    assert!(fleet.attempts.try_recv().is_err());
}

/// One that was not urgent is not told, so it is told where the rules make it urgent.
#[tokio::test]
async fn turns_at_the_limit_that_were_not_urgent_can_be_told_later() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let rules = fleet.bus.connect("rules");
    let mut event = example("watcher/evt.watcher.stall.v9", "turns-at-limit");
    for (id, kind) in [("quiet", "disk"), ("told", "turns_at_limit")] {
        let row = json!({ "event": stall::KIND, "when": { "kind": [kind] } });
        let now = rules.doc_get(RULES).await.unwrap().unwrap();
        let urgent = json!({ "urgent": [row] });
        rules.doc_update(RULES, urgent, now.revision).await.unwrap();
        event["env"]["id"] = json!(id);
        fleet.inject_stall(&event);
        assert_eq!(handled(&mut up, id).await, Handled::Done);
    }
    assert_eq!(fleet.item("quiet").await, None);
    assert!(fleet.attempts.recv().await.is_some());
    fleet.settled("told", "sent", "").await;
}

/// However many crossings came after it, and after a restart: the record of a crossing goes
/// only when the hub has long dropped its event.
#[tokio::test]
async fn a_crossing_stays_told_after_many_others_until_its_record_is_old() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let mut event = example("watcher/evt.watcher.stall.v9", "turns-at-limit");
    event["body"]["since"] = json!("20261218T000000Z");
    let first = event["body"]["turn"].clone();
    for n in 0..300 {
        let id = format!("crossing-{n}");
        event["env"]["id"] = json!(id);
        if n > 0 {
            event["body"]["turn"] = json!(format!("20261231T084500Z-turn-{n}"));
        }
        fleet.inject_stall(&event);
        assert_eq!(handled(&mut up, &id).await, Handled::Done);
        assert!(fleet.attempts.recv().await.is_some());
    }
    event["body"]["turn"] = first;
    event["env"]["id"] = json!("replay");
    fleet.inject_stall(&event);
    assert_eq!(handled(&mut up, "replay").await, Handled::Done);
    assert_eq!(fleet.item("replay").await, None);
    up.stop().await;

    let hub = fleet.notifier();
    for (days, kept) in [(27, 300), (2, 0)] {
        fleet.after(days * 86_400);
        fleet.start().await.stop().await;
        let told = hub.doc_keys(stall::TOLD_PREFIX).await.unwrap();
        assert_eq!(told.len(), kept);
    }
}

/// A replay is not told, however late it comes and is read. Up to 14 days after the crossing
/// its record is there for as long as the hub holds the replay. After that it is too late.
#[tokio::test]
async fn a_replay_that_is_read_after_a_long_stop_is_not_told() {
    // The days after the crossing on which the replay comes, and on which the unit starts.
    for (comes, starts, kept) in [(14, 27, 1), (15, 28, 1), (28, 30, 0), (60, 60, 0)] {
        let mut fleet = Fleet::new(&[]).await;
        let mut up = fleet.start().await;
        let mut event = example("watcher/evt.watcher.stall.v9", "turns-at-limit");
        event["env"]["id"] = json!("first");
        event["body"]["since"] = json!("20261218T000000Z");
        fleet.inject_stall(&event);
        assert!(fleet.attempts.recv().await.is_some());
        assert_eq!(handled(&mut up, "first").await, Handled::Done);
        up.stop().await;

        fleet.after(comes * 86_400);
        event["env"]["id"] = json!("replay");
        fleet.inject_stall(&event);
        fleet.after((starts - comes) * 86_400);
        let mut up = fleet.start().await;
        assert_eq!(handled(&mut up, "replay").await, Handled::Done);
        let told = fleet.notifier().doc_keys(stall::TOLD_PREFIX).await.unwrap();
        assert_eq!(told.len(), kept, "{comes} {starts}");
        assert_eq!(fleet.item("replay").await, None, "{comes} {starts}");
        assert!(fleet.attempts.try_recv().is_err());
        up.stop().await;
    }
}

/// The watcher can count a turn again when its first end is no longer on record. A crossing at
/// the same turn is then a new one, and is told once although the first is still recorded.
#[tokio::test]
async fn a_crossing_at_a_turn_that_counts_again_is_told_once() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let (mut first, _) = with_long_tasks(60);
    first["env"]["id"] = json!("first");
    first["body"]["turn"] = json!("20261217T220000Z-host-a-impl-demo-15-1-1");
    first["body"]["since"] = json!("20261218T000000Z");
    first["body"]["turns"] = json!(60);
    first["body"]["limit"]["turns"] = json!(60);
    let mut second = first.clone();
    second["env"]["id"] = json!("second");
    second["body"]["since"] = json!("20270102T000000Z");
    second["body"]["tasks"][59]["issue"] = json!(8);

    let mut ids = Vec::new();
    for (event, days) in [(&first, 15), (&second, 1)] {
        let id = event["env"]["id"].as_str().unwrap();
        fleet.inject_stall(event);
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        assert!(fleet.item(id).await.is_some(), "{id} is not told");
        let sent = fleet.attempts.recv().await.unwrap();
        ids.push(sent.title.rsplit(' ').next().unwrap().to_owned());

        // The same event once more, and the same crossing under another event ID.
        let again = fleet.inject_stall(event);
        up.running
            .wait(|s| s.handled.iter().any(|(at, ..)| *at == again))
            .await;
        let replay = format!("{id}-replay");
        let mut copy = event.clone();
        copy["env"]["id"] = json!(replay);
        fleet.inject_stall(&copy);
        assert_eq!(handled(&mut up, &replay).await, Handled::Done);
        assert_eq!(fleet.item(&replay).await, None);

        up.stop().await;
        fleet.after(days * 86_400);
        up = fleet.start().await;
    }

    // Late replays of both, after a restart.
    for (event, replay) in [(&first, "first-late"), (&second, "second-late")] {
        let mut copy = event.clone();
        copy["env"]["id"] = json!(replay);
        fleet.inject_stall(&copy);
        assert_eq!(handled(&mut up, replay).await, Handled::Done);
        assert_eq!(fleet.item(replay).await, None);
    }
    assert!(fleet.attempts.try_recv().is_err());

    // Each message names its own tasks.
    assert_ne!(ids[0], ids[1]);
    for (id, event) in ids.iter().zip([&first, &second]) {
        let all = stall::show_tasks(&fleet.notifier(), id).await.unwrap();
        assert_eq!(all.unwrap().value["tasks"], event["body"]["tasks"]);
    }
}

#[tokio::test]
async fn turns_at_the_limit_since_no_time_are_refused() {
    let fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let mut event = example("watcher/evt.watcher.stall.v9", "turns-at-limit");
    event["env"]["id"] = json!("no-time");
    event["body"]["since"] = json!("20261399T000000Z");
    fleet.inject_stall(&event);
    let outcome = handled(&mut up, "no-time").await;
    assert!(matches!(outcome, Handled::Refused(_)), "{outcome:?}");
}

/// `turns-at-limit` with `count` tasks of the longest repository names, and how each is shown.
pub fn with_long_tasks(count: usize) -> (Value, Vec<String>) {
    let repo = |n: usize| format!("{n:03}{}", "r".repeat(97));
    let mut event = example("watcher/evt.watcher.stall.v9", "turns-at-limit");
    event["env"]["id"] = json!(format!("tasks-{count}"));
    event["body"]["turn"] = json!(format!("20261231T084500Z-tasks-{count}"));
    let task = |n| json!({ "repo": repo(n), "issue": 7 });
    event["body"]["tasks"] = (0..count).map(task).collect();
    (
        event,
        (0..count).map(|n| format!("{}#7", repo(n))).collect(),
    )
}

/// Tasks that do not fit in the title follow it whole. Where they are too many for a channel,
/// the message names the command that shows all.
#[tokio::test]
async fn the_tasks_of_turns_at_the_limit_are_not_cut() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    for (count, listed) in [(2, 2), (60, 22)] {
        let (event, tasks) = with_long_tasks(count);
        fleet.inject_stall(&event);
        let sent = fleet.attempts.recv().await.unwrap();
        assert_eq!(
            sent.headline(),
            "stall: 3 turn(s) on host-a ended at the time limit within 4h \
             (number reached 20261231T104500Z)"
        );
        let line = sent.title.lines().nth(1).unwrap();
        let shown = format!("Tasks: {}", tasks[..listed].join(", "));
        let rest = line.strip_prefix(&shown).unwrap();
        if count == listed {
            assert_eq!(rest, "");
            continue;
        }
        let more = format!(", and {} more, see hgl-ai notifier tasks ", count - listed);
        let id = rest.strip_prefix(&more).unwrap();
        assert!(stall::is_told_id(id));
        assert_eq!(
            handled(&mut up, &format!("tasks-{count}")).await,
            Handled::Done
        );
        let all = stall::show_tasks(&fleet.notifier(), id).await.unwrap();
        let all = all.unwrap();
        assert_eq!(all.text, tasks.join("\n"));
        assert_eq!(all.value["tasks"], event["body"]["tasks"]);
    }
    let none = stall::show_tasks(&fleet.notifier(), "0123456789abcdef").await;
    assert!(none.unwrap().is_none());
}

/// Point 1: while `task.open_waits` still lists `review` and `queue`, a running gate on
/// `doc.state.pr` resolves an active `review` alarm on the next watch tick while keeping a
/// `landing` alarm active.
#[tokio::test]
async fn pr_gate_resolves_review_alarm_while_task_open_waits_lists_review_and_queue() {
    let mut fleet = Fleet::new(&[]).await;
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let pr_key = "doc.state.pr.hgl-ai.2410";
    let task_key = "doc.state.task.hgl-ai.42";

    let mut pr_review = pr_doc(
        "hgl-ai",
        2410,
        head,
        Some(json!({ "on": "review", "since": "20261218T200000Z" })),
    );
    pr_review["task"] = json!({ "repo": "hgl-ai", "issue": 42 });
    assert!(schema::accepts("doc.state.pr.v1", &pr_review));

    let mut task = task_doc(42, false);
    task["pr"] = json!({ "number": 2410, "head": head });
    task["open_waits"] = json!([
        { "on": "review", "since": "20261218T200000Z" },
        { "on": "queue", "since": "20261218T203000Z" }
    ]);
    assert!(schema::accepts("doc.state.task.v1", &task));

    fleet.set_state_doc(pr_key, pr_review).await;
    fleet.set_state_doc(task_key, task).await;
    let mut up = fleet.start().await;

    let review = stall_example("ready-stalled");
    fleet
        .push_initial_stall(
            &mut up,
            &review,
            "stall: hgl-ai#2410 waiting on review since 20261218T200000Z",
        )
        .await;

    // The PR starts a gate while `task.open_waits` still lists only `review` and `queue`.
    let mut pr_gate = pr_doc(
        "hgl-ai",
        2410,
        head,
        Some(json!({ "on": "gate", "since": "20261218T203000Z" })),
    );
    pr_gate["task"] = json!({ "repo": "hgl-ai", "issue": 42 });
    assert!(schema::accepts("doc.state.pr.v1", &pr_gate));
    fleet.set_state_doc(pr_key, pr_gate).await;

    let landing = stall_example("ready-stalled-landing");
    fleet
        .push_initial_stall(
            &mut up,
            &landing,
            "stall: hgl-ai#2410 waiting on landing since 20261218T203000Z",
        )
        .await;

    // On the next due watch tick: review resolves without reminding, landing stays and reminds.
    fleet.after(3600);
    fleet.stall_tick("tick-pr-gate-1", "watch", 1, 300).await;
    let repush = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        repush.title,
        "stall still open: hgl-ai#2410 waiting on landing since 20261218T203000Z"
    );
    assert_eq!(handled(&mut up, "tick-pr-gate-1").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(
        fleet.check("stalls").await,
        (
            Level::Ok,
            "1 active stall tracked for re-notification".into()
        )
    );
}

/// Point 2: a schema-invalid `{}` PR document is treated as uncertain (preserving the active
/// alarm and deferring its pending reminder) instead of counting as a changed head.
#[tokio::test]
async fn empty_json_pr_document_defers_alarm_and_reminder_instead_of_resolving() {
    let mut fleet = Fleet::new(&[]).await;
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let pr_key = "doc.state.pr.hgl-ai.2410";
    let wait = json!({ "on": "landing", "since": "20261218T203000Z" });
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2410, head, Some(wait.clone())))
        .await;
    let mut up = fleet.start().await;

    let landing = stall_example("ready-stalled-landing");
    let place = fleet
        .push_initial_stall(
            &mut up,
            &landing,
            "stall: hgl-ai#2410 waiting on landing since 20261218T203000Z",
        )
        .await;
    up.stop().await;

    let key = stall::key(&landing["body"]);
    let rem_id = stall::reminder_id("tick-corrupt-pr", &key);
    let now_stamp = utc_stamp(fleet.clock.now());
    fleet
        .notifier()
        .doc_create(
            &format!("doc.notifier.item.{rem_id}"),
            unsent_pr_ready_reminder(&rem_id, &key, 2410, head, place.seq, &now_stamp, &now_stamp),
        )
        .await
        .unwrap();

    // Replace `doc.state.pr.hgl-ai.2410` with invalid `{}`: must defer, never drop/resolve.
    fleet.set_state_doc(pr_key, json!({})).await;
    let mut up = fleet.start().await;
    fleet.after(3600);
    fleet.stall_tick("tick-empty-pr-1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-empty-pr-1").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(fleet.item(&rem_id).await.unwrap()["state"], "unsent");
    assert_eq!(
        fleet.check("stalls").await,
        (
            Level::Ok,
            "1 active stall tracked for re-notification".into()
        )
    );

    // Once the valid PR document returns, the deferred reminder delivers on the next tick.
    fleet
        .set_state_doc(pr_key, pr_doc("hgl-ai", 2410, head, Some(wait)))
        .await;
    fleet.after(300);
    fleet.stall_tick("tick-empty-pr-2", "watch", 2, 300).await;
    let recovered = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        recovered.title,
        "stall still open: hgl-ai#2410 waiting on landing since 20261218T203000Z"
    );
    assert_eq!(handled(&mut up, "tick-empty-pr-2").await, Handled::Done);
    fleet.settled(&rem_id, "sent", "").await;
}

/// Point 3: a legacy unsent reminder serialized without `stall.target` stays deferred across
/// watch ticks and sender retries while its active alarm's linked task is unreadable.
#[tokio::test]
async fn legacy_reminder_without_target_stays_deferred_while_linked_task_is_unreadable() {
    let mut fleet = Fleet::new(&[]).await;
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let invalid = Arc::new(Mutex::new(std::collections::BTreeSet::<String>::new()));
    let hub = |fleet: &Fleet| -> Arc<dyn Hub> {
        Arc::new(test_hub::FaultHub::wrap(
            Arc::new(fleet.notifier()),
            InvalidDocHooks(invalid.clone()),
        ))
    };

    fleet
        .set_state_doc(
            "doc.state.pr.hgl-ai.2410",
            pr_review_doc(2410, head, Some(42)),
        )
        .await;
    fleet
        .set_state_doc("doc.state.task.hgl-ai.42", gate_task_doc(42, 2410, head))
        .await;

    let mut up = fleet.start_with(hub(&fleet)).await;
    let landing = stall_example("ready-stalled-landing");
    let place = fleet
        .push_initial_stall(
            &mut up,
            &landing,
            "stall: hgl-ai#2410 waiting on landing since 20261218T203000Z",
        )
        .await;
    up.stop().await;

    let key = stall::key(&landing["body"]);
    let legacy_doc = |id: &str, created_at: &str, next_at: &str| {
        let doc = json!({
            "id": id,
            "title": "stall still open: hgl-ai#2410 waiting on landing since 20261218T203000Z",
            "priority": "urgent",
            "link": "https://forge.example/o/hgl-ai/issues/2410",
            "stall": {
                "key": key,
                "event_id": "coord-ready-stalled-5d1c0a97",
                "event_seq": place.seq
            },
            "state": "unsent",
            "failures": [{ "kind": "ntfy", "reason": "down" }],
            "created_at": created_at,
            "next_at": next_at,
        });
        assert!(schema::accepts("doc.notifier.item.v1", &doc));
        doc
    };

    // Part A: unreadable task at restore defers the legacy reminder, and the next watch tick
    // must keep it deferred instead of clearing deferral via `Unknown` and sending it.
    let rem_tick = stall::reminder_id("tick-legacy-1", &key);
    let now_stamp = utc_stamp(fleet.clock.now());
    fleet
        .notifier()
        .doc_create(
            &format!("doc.notifier.item.{rem_tick}"),
            legacy_doc(&rem_tick, &now_stamp, &now_stamp),
        )
        .await
        .unwrap();
    invalid
        .lock()
        .unwrap()
        .insert("doc.state.task.hgl-ai.42".into());

    let mut up = fleet.start_with(hub(&fleet)).await;
    fleet.after(300);
    fleet
        .stall_tick("tick-legacy-watch-1", "watch", 1, 300)
        .await;
    assert_eq!(handled(&mut up, "tick-legacy-watch-1").await, Handled::Done);
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(fleet.item(&rem_tick).await.unwrap()["state"], "unsent");

    // Once readable again, the next tick un-defers and delivers it.
    invalid.lock().unwrap().clear();
    fleet.after(300);
    fleet
        .stall_tick("tick-legacy-watch-2", "watch", 2, 300)
        .await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent.title,
        "stall still open: hgl-ai#2410 waiting on landing since 20261218T203000Z"
    );
    assert_eq!(handled(&mut up, "tick-legacy-watch-2").await, Handled::Done);
    fleet.settled(&rem_tick, "sent", "").await;
    up.stop().await;

    // Part B: task becomes unreadable AFTER restore and BEFORE retry becomes due (no tick):
    // Sender::one must also borrow the active target and defer instead of sending on `Unknown`.
    let rem_sender = stall::reminder_id("tick-legacy-2", &key);
    let mid_now = utc_stamp(fleet.clock.now());
    let mid_due = utc_stamp(fleet.clock.now() + Duration::seconds(60));
    fleet
        .notifier()
        .doc_create(
            &format!("doc.notifier.item.{rem_sender}"),
            legacy_doc(&rem_sender, &mid_now, &mid_due),
        )
        .await
        .unwrap();
    let _up = fleet.start_with(hub(&fleet)).await;
    invalid
        .lock()
        .unwrap()
        .insert("doc.state.task.hgl-ai.42".into());
    fleet.after(60);
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(fleet.item(&rem_sender).await.unwrap()["state"], "unsent");
}

/// Point 4: when a repeat becomes due while a failed earlier reminder is still waiting for a
/// future retry, the tick must not count it as another push or double the repeat backoff.
#[tokio::test]
async fn future_queued_retry_does_not_count_as_repeat_push_or_double_backoff() {
    // 1st attempt (initial push) ok; 2nd (minute-1 repeat) fails; 3rd (minute-11 retry) ok.
    let mut fleet = Fleet::new(&[None, Some("down"), None]).await;
    let mut s = settings();
    s.tuning.stall_repeat_min_seconds = 60;
    s.tuning.retry_min_seconds = 600;
    fleet.live = Arc::new(Live::fixed(s));

    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let pr_key = "doc.state.pr.hgl-ai.2410";
    fleet
        .set_state_doc(
            pr_key,
            pr_doc(
                "hgl-ai",
                2410,
                head,
                Some(json!({ "on": "landing", "since": "20261218T203000Z" })),
            ),
        )
        .await;
    let mut up = fleet.start().await;

    let landing = stall_example("ready-stalled-landing");
    let key = stall::key(&landing["body"]);
    let t0 = fleet.clock.now();
    fleet
        .push_initial_stall(
            &mut up,
            &landing,
            "stall: hgl-ai#2410 waiting on landing since 20261218T203000Z",
        )
        .await;

    // Minute 1: first repeat fires and fails; retry is scheduled for minute 11.
    fleet.after(60);
    fleet.stall_tick("tick-repeat-1", "watch", 1, 300).await;
    let first_repeat = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        first_repeat.title,
        "stall still open: hgl-ai#2410 waiting on landing since 20261218T203000Z"
    );
    assert_eq!(handled(&mut up, "tick-repeat-1").await, Handled::Done);
    let rem_1 = stall::reminder_id("tick-repeat-1", &key);
    fleet.settled(&rem_1, "unsent", "down").await;

    let (ledger_after_1, _) = stall::load(&fleet.notifier()).await.unwrap();
    assert_eq!(ledger_after_1.active[&key].pushed, 2);
    assert_eq!(
        ledger_after_1.active[&key].next_push,
        t0 + Duration::minutes(3)
    );

    // Minute 3: next repeat is due, but `rem_1` still waits until minute 11.
    // No attempt happens, no second item is created, and `pushed`/`next_push` stay unchanged.
    fleet.after(120);
    fleet.stall_tick("tick-repeat-2", "watch", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-repeat-2").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    let rem_2 = stall::reminder_id("tick-repeat-2", &key);
    assert!(fleet.item(&rem_2).await.is_none());

    let (ledger_after_2, _) = stall::load(&fleet.notifier()).await.unwrap();
    assert_eq!(ledger_after_2.active[&key].pushed, 2);
    assert_eq!(
        ledger_after_2.active[&key].last_pushed,
        t0 + Duration::minutes(1)
    );
    assert_eq!(
        ledger_after_2.active[&key].next_push,
        t0 + Duration::minutes(3)
    );

    // Minute 11: the queued retry becomes due and delivers.
    fleet.after(480);
    let delivered = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        delivered.title,
        "stall still open: hgl-ai#2410 waiting on landing since 20261218T203000Z"
    );
    fleet.settled(&rem_1, "sent", "").await;
}

/// Point 5: when a disk reminder fails and free space changes (still critical) before retry
/// with no intervening watch tick or stall event, the sender delivers the live reading.
#[tokio::test]
async fn sender_refreshes_disk_reminder_detail_before_retry_without_intervening_tick() {
    let mut fleet = Fleet::new(&[None, Some("down"), None]).await;
    fleet
        .set_state_doc(
            "doc.state.host.host-disk-retry",
            host_doc("host-disk-retry", 3, 10),
        )
        .await;
    let mut up = fleet.start().await;

    let body = json!({
        "kind": "disk",
        "host": "host-disk-retry",
        "level": "critical",
        "free_gb": 3,
        "min_free_gb": 10
    });
    fleet
        .publish_stall("disk-retry-init", About::default(), body.clone())
        .await;
    let initial = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        initial.title,
        "stall: host-disk-retry disk critical (3 GB free, min 10 GB)"
    );
    assert_eq!(handled(&mut up, "disk-retry-init").await, Handled::Done);
    fleet.settled("disk-retry-init", "sent", "").await;

    // t = 1h: reminder fails with 3 GB free; retry is due in 30s.
    fleet.after(3600);
    fleet.stall_tick("tick-disk-retry-1", "watch", 1, 300).await;
    let failed = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        failed.title,
        "stall still open: host-disk-retry disk critical (3 GB free, min 10 GB)"
    );
    assert_eq!(handled(&mut up, "tick-disk-retry-1").await, Handled::Done);
    let rem_id = stall::reminder_id("tick-disk-retry-1", &stall::key(&body));
    fleet.settled(&rem_id, "unsent", "down").await;

    // Free space rises to 8 GB (still critical) with NO intervening tick or stall event.
    fleet
        .set_state_doc(
            "doc.state.host.host-disk-retry",
            host_doc("host-disk-retry", 8, 10),
        )
        .await;
    fleet.after(30);
    let retried = fleet.attempts.recv().await.unwrap();
    let want = "stall still open: host-disk-retry disk critical (8 GB free, min 10 GB)";
    assert_eq!(retried.title, want);
    let stored = fleet.settled(&rem_id, "sent", "").await;
    assert_eq!(stored["title"], want);
}

type PagedCalls = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// Fault hooks whose full `doc_keys` fails on a configured prefix (simulating exceeding the
/// hub key listing budget) while `doc_keys_from` serves that prefix in 1-key pages.
struct PagedHooks {
    prefix: String,
    calls: PagedCalls,
}

impl test_hub::Hooks for PagedHooks {
    fn before_doc_keys(&self, prefix: &str) -> hgl_ai_kit::hub::Result<()> {
        if prefix == self.prefix {
            return Err(hgl_ai_kit::HubError::Invalid(
                "key listing exceeded budget".into(),
            ));
        }
        Ok(())
    }

    fn doc_keys_page_size(&self, prefix: &str, from: Option<&str>) -> Option<usize> {
        if prefix == self.prefix {
            self.calls
                .lock()
                .unwrap()
                .push((prefix.to_owned(), from.map(str::to_owned)));
            return Some(1);
        }
        None
    }
}

/// Point 6: unlinked PR task lookup pages via `doc_keys_from` when full `doc_keys` exceeds
/// the hub listing budget, so healthy tasks keep reminding instead of staying uncertain.
#[tokio::test]
async fn unlinked_pr_lookup_pages_task_keys_when_full_listing_exceeds_budget() {
    let mut fleet = Fleet::new(&[]).await;
    let head = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
    let paged_calls = Arc::new(Mutex::new(Vec::new()));
    let paged_hub: Arc<dyn Hub> = Arc::new(test_hub::FaultHub::wrap(
        Arc::new(fleet.notifier()),
        PagedHooks {
            prefix: "doc.state.task.hgl-ai.".into(),
            calls: paged_calls.clone(),
        },
    ));

    // Unlinked PR #2410 (no `pr.task` field) with 3 healthy tasks in the repo; task #42 on
    // page 2 holds the open gate wait.
    fleet
        .set_state_doc("doc.state.pr.hgl-ai.2410", pr_review_doc(2410, head, None))
        .await;
    fleet
        .set_state_doc("doc.state.task.hgl-ai.10", task_doc(10, false))
        .await;
    fleet
        .set_state_doc("doc.state.task.hgl-ai.42", gate_task_doc(42, 2410, head))
        .await;
    fleet
        .set_state_doc("doc.state.task.hgl-ai.99", task_doc(99, false))
        .await;

    let mut up = fleet.start_with(paged_hub).await;
    let landing = stall_example("ready-stalled-landing");
    fleet
        .push_initial_stall(
            &mut up,
            &landing,
            "stall: hgl-ai#2410 waiting on landing since 20261218T203000Z",
        )
        .await;

    fleet.after(3600);
    fleet.stall_tick("tick-paged-1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-paged-1").await, Handled::Done);
    let rem_id = stall::reminder_id("tick-paged-1", &stall::key(&landing["body"]));
    assert!(
        fleet.item(&rem_id).await.is_some(),
        "paged task lookup should confirm active gate wait and create reminder"
    );
    let repush = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        repush.title,
        "stall still open: hgl-ai#2410 waiting on landing since 20261218T203000Z"
    );
    fleet.settled(&rem_id, "sent", "").await;
    assert!(
        paged_calls.lock().unwrap().len() >= 3,
        "expected paged doc_keys_from across all 3 tasks: {:?}",
        paged_calls.lock().unwrap()
    );

    // Clearing task #42's gate wait resolves the stall across pages cleanly.
    let mut cleared = task_doc(42, false);
    cleared["pr"] = json!({ "number": 2410, "head": head });
    cleared["open_waits"] = json!([]);
    fleet
        .set_state_doc("doc.state.task.hgl-ai.42", cleared)
        .await;
    fleet
        .expect_resolved_on_tick(&mut up, "tick-paged-2", 2)
        .await;
}

/// Point 7: `FaultHub` forwards `answer_once` (preserving the first reply on a memory hub)
/// and `doc_keys_from` (without falling back to an unpaged `doc_keys` listing).
#[tokio::test]
async fn fault_hub_forwards_answer_once_and_doc_keys_from() {
    use futures::StreamExt;
    struct NoopHooks;
    impl test_hub::Hooks for NoopHooks {}

    let (bus, clock) = MemoryHub::scripted();
    let client = Arc::new(bus.connect("notifier"));
    let wrapped = test_hub::FaultHub::wrap(client.clone(), NoopHooks);

    // `answer_once` forwards to the wrapped memory hub and keeps the first reply.
    let mut requests = wrapped.requests("notifier").await.unwrap();
    let (mut env, body) = Draft::new("req.notifier.health", json!({}))
        .id("once-1")
        .stamp("operator", &clock);
    let subject = "_INBOX.operator.once-1".to_owned();
    env.until = Some(clock.now() + Duration::minutes(1));
    env.reply = Some(subject.clone());
    let injected = hgl_ai_kit::Message {
        env,
        body,
        place: hgl_ai_kit::Place::new("REQ", 0),
    };
    bus.inject(&injected.env.kind, injected.encode());
    let delivery = requests.next().await.unwrap().unwrap();
    let req = delivery.message.as_ref().unwrap();
    let first = Reply::value(json!("first")).body(&req.env.id);
    let second = Reply::value(json!("second")).body(&req.env.id);
    wrapped.answer_once(req, first.clone()).await.unwrap();
    wrapped.answer_once(req, second).await.unwrap();
    assert_eq!(bus.take_reply(&subject).unwrap().body, first);
    delivery.ack().await.unwrap();

    // `doc_keys_from` forwards directly to a paged inner hub without calling `doc_keys`.
    let state = bus.connect("state");
    state
        .doc_create("doc.state.task.hgl-ai.1", task_doc(1, false))
        .await
        .unwrap();
    state
        .doc_create("doc.state.task.hgl-ai.2", task_doc(2, false))
        .await
        .unwrap();
    let paged_calls = Arc::new(Mutex::new(Vec::new()));
    let paged_inner: Arc<dyn Hub> = Arc::new(test_hub::FaultHub::wrap(
        client,
        PagedHooks {
            prefix: "doc.state.task.hgl-ai.".into(),
            calls: paged_calls.clone(),
        },
    ));
    let wrapped_paged = test_hub::FaultHub::wrap(paged_inner, NoopHooks);
    let part = wrapped_paged
        .doc_keys_from("doc.state.task.hgl-ai.", None)
        .await
        .unwrap();
    assert_eq!(part.names, vec!["doc.state.task.hgl-ai.1"]);
    assert_eq!(part.next.as_deref(), Some("doc.state.task.hgl-ai.2"));
    assert_eq!(
        *paged_calls.lock().unwrap(),
        vec![("doc.state.task.hgl-ai.".to_owned(), None)]
    );
}
