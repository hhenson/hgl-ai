//! The scheduled digest on `evt.scheduler.tick`, and dropping already-answered questions,
//! on scripted time with no sleeps.

use super::*;
use hgl_ai_kit::{Clock as _, clock::utc_stamp};
use hgl_ai_notifier::{digest, schema};

impl Fleet {
    async fn schedule_tick(&self, id: &str, schedule: &str, seq: u64, not_after_s: i64) -> u64 {
        let now = self.clock.now();
        let body = json!({
            "schedule": schedule,
            "seq": seq,
            "due": utc_stamp(now),
            "not_after": utc_stamp(now + Duration::seconds(not_after_s)),
        });
        let draft = Draft::new("evt.scheduler.tick", body).id(id);
        let scheduler = self.bus.connect("scheduler");
        scheduler.publish(draft).await.unwrap().place.seq
    }

    async fn answer(&self, id: &str, thread: &str) {
        let body = json!({
            "id": thread,
            "type": "answer",
            "user": "github:owner",
            "choice": "accept",
        });
        let draft = Draft::new("evt.owner.answer", body).id(id);
        self.bus.connect("owner").publish(draft).await.unwrap();
    }

    async fn landed(&self, id: &str, repo: &str, pr: u64, unit: &str, mark: &str) {
        let sha = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
        let prev = "1b2c3d4e5f60718293a4b5c6d7e8f90123456789";
        let about = About {
            repo: Some(repo.into()),
            pr: Some(pr),
            head: Some(sha.into()),
            ..About::default()
        };
        let mut body = json!({
            "merge": {
                "merge_commit": sha,
                "resulting_main": sha,
                "previous_main": prev,
            },
            "units": [{ "unit": unit, "platforms": ["linux-x86_64"] }],
            "mark": mark,
        });
        if mark == "override" {
            body["override"] = json!({
                "request": format!("ov-{id}"),
                "by": "operator",
                "reason": "urgent fix",
                "unmet": [{
                    "item": 5,
                    "name": "gate",
                    "status": "fails",
                    "record": "one unit",
                }],
            });
        }
        self.publish("lander", "evt.lander.landed", id, about, body)
            .await;
    }

    async fn override_event(&self, unit: &str, id: &str, way: &str, outcome: &str, reason: &str) {
        let mut body = json!({
            "request": format!("req-{id}"),
            "by": "operator",
            "way": way,
            "item": { "id": format!("msg-{id}") },
            "reason": reason,
            "outcome": outcome,
        });
        if outcome == "refused" {
            body["refusal"] = json!("not allowed");
        }
        let kind = format!("evt.{unit}.override");
        self.publish(unit, &kind, id, About::default(), body).await;
    }

    async fn thread_doc(&self, id: &str, state: &str) {
        let doc = json!({
            "id": id,
            "kind": "question",
            "title": "Pick",
            "priority": "p1",
            "state": state,
            "seat": "seat-a",
            "created_at": "20261218T000000Z",
            "updated_at": "20261218T000000Z",
            "seq": 1,
        });
        let owner = self.bus.connect("owner");
        let name = format!("doc.owner.thread.{id}");
        match owner.doc_get(&name).await.unwrap() {
            Some(existing) => {
                let rev = existing.revision;
                owner.doc_update(&name, doc, rev).await.unwrap();
            }
            None => {
                owner.doc_create(&name, doc).await.unwrap();
            }
        }
    }

    async fn cursor(&self) -> Option<Value> {
        self.notifier()
            .doc_get(digest::RECORD)
            .await
            .unwrap()
            .map(|d| d.value)
    }
}

/// Scheduled tick produces one digest with p2 batch, landings, non-urgent overrides and
/// set-aside items (including multi-part `doc.state.unit.*`), while pruning answered and
/// withdrawn p2 questions and skipping urgent overrides.
#[tokio::test]
async fn a_scheduled_digest_combines_p2_landings_overrides_and_set_aside() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;

    // Two open p2 questions, one answered by event, one answered in thread doc, one withdrawn
    // by its own seat, one withdrawn by another seat (still open), plus a p3 question.
    let q1 = ask("p2", "First open");
    fleet.question("ask-open-1", "q-00000001", q1).await;
    let q2 = ask("p2", "Answered by event");
    fleet.question("ask-answered-evt", "q-00000002", q2).await;
    fleet.answer("ans-2", "q-00000002").await;
    let q3 = ask("p2", "Answered in doc");
    fleet.question("ask-answered-doc", "q-00000003", q3).await;
    fleet.thread_doc("q-00000003", "answered").await;
    let q4 = ask("p2", "Withdrawn");
    fleet.question("ask-withdrawn", "q-00000004", q4).await;
    fleet
        .question(
            "gone-4",
            "q-00000004",
            json!({ "type": "withdraw", "reason": "obsolete" }),
        )
        .await;
    let q5 = ask("p2", "Second open");
    fleet.question("ask-open-2", "q-00000005", q5).await;
    fleet
        .question_of(
            "seat-b",
            "bad-gone-5",
            "q-00000005",
            json!({ "type": "withdraw", "reason": "wrong seat" }),
        )
        .await;
    fleet
        .question("ask-p3", "q-00000006", ask("p3", "Low priority"))
        .await;

    // Two landings.
    fleet
        .landed("land-1", "hgl-ai", 101, "notifier", "rules")
        .await;
    fleet
        .landed("land-2", "hgl-ai", 102, "rules", "override")
        .await;

    // Non-urgent overrides (go in digest) and an urgent override (goes at once, not in digest).
    fleet
        .override_event("forge", "ov-1", "skip", "done", "stuck")
        .await;
    fleet
        .override_event("forge", "ov-2", "skip", "refused", "bad")
        .await;
    fleet
        .override_event("lander", "ov-u", "merge", "done", "now")
        .await;
    let urgent = fleet.attempts.recv().await.unwrap();
    assert!(
        urgent.title.starts_with("override lander merge"),
        "{urgent:?}"
    );
    fleet.settled("ov-u", "sent", "").await;

    // Multi-part `doc.state.unit.forge` and a withdrawn `doc.state.unit.old`.
    let state = fleet.bus.connect("state");
    let raw = &CONTRACTS["state/doc.state.unit.v1.examples/ok/two-parts-first.json"];
    let first: Value = serde_json::from_str(raw).unwrap();
    let raw = &CONTRACTS["state/doc.state.unit.v1.examples/ok/two-parts-second.json"];
    let second: Value = serde_json::from_str(raw).unwrap();
    let raw = &CONTRACTS["state/doc.state.unit.v1.examples/ok/part-withdrawn.json"];
    let withdrawn: Value = serde_json::from_str(raw).unwrap();
    state
        .doc_create("doc.state.unit.forge", first)
        .await
        .unwrap();
    state
        .doc_create("doc.state.unit.forge.2", second)
        .await
        .unwrap();
    state
        .doc_create("doc.state.unit.old", withdrawn)
        .await
        .unwrap();

    // Another schedule triggers no digest.
    fleet.schedule_tick("tick-watch-1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-watch-1").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // Scheduled digest tick delivers one combined digest.
    let tick_seq = fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.priority, Priority::High);
    assert_eq!(sent.link, "https://console.example/#questions");
    assert_eq!(
        sent.title,
        "Digest: 2 p2 questions, 2 landed, 2 overrides, 1 set aside\n\
         Questions (p2):\n\
         - First open\n\
         - Second open\n\
         Landed:\n\
         - hgl-ai#101 (notifier)\n\
         - hgl-ai#102 (rules; override)\n\
         Overrides:\n\
         - forge skip: 2 (1 refused)\n\
         Set aside:\n\
         - forge: evt.lander.landed merged-5bd2d98148f97c5a4ad2db72"
    );
    let item = fleet.settled("tick-digest-1", "sent", "").await;
    assert!(schema::accepts("doc.notifier.item.v1", &item));
    // Wait for cursor settlement after `sent`.
    let settled = fleet
        .once(digest::RECORD, |v| {
            v["through"] == tick_seq && v.get("pending").is_none()
        })
        .await;
    assert_eq!(settled, json!({ "through": tick_seq }));
    assert!(fleet.attempts.try_recv().is_err());

    // Clear the set-aside item; a quiet tick sends nothing and still advances the cursor.
    let raw = &CONTRACTS["state/doc.state.unit.v1.examples/ok/quiet.json"];
    let quiet: Value = serde_json::from_str(raw).unwrap();
    let cur = state.doc_get("doc.state.unit.forge").await.unwrap();
    let rev = cur.unwrap().revision;
    state
        .doc_update("doc.state.unit.forge", quiet, rev)
        .await
        .unwrap();
    let tick2_seq = fleet.schedule_tick("tick-digest-2", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-2").await, Handled::Done);
    assert_eq!(fleet.cursor().await, Some(json!({ "through": tick2_seq })));
    assert_eq!(fleet.item("tick-digest-2").await, None);
    assert!(fleet.attempts.try_recv().is_err());
}

/// Events passed over before the notifier started (within `first_start_minutes`) are read
/// by place so nothing is lost, and a later digest does not repeat them.
#[tokio::test]
async fn a_digest_reads_events_by_place_and_does_not_repeat_them() {
    let mut fleet = Fleet::new(&[]).await;
    // Published before the service starts.
    fleet
        .question("ask-1", "q-00000011", ask("p2", "Before start"))
        .await;
    fleet.landed("land-1", "demo", 7, "state", "rules").await;
    let mut up = fleet.start().await;

    let seq1 = fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    let first = fleet.attempts.recv().await.unwrap();
    assert!(first.title.contains("Before start"), "{}", first.title);
    assert!(first.title.contains("demo#7 (state)"), "{}", first.title);
    fleet.settled("tick-digest-1", "sent", "").await;
    fleet
        .once(digest::RECORD, |v| {
            v["through"] == seq1 && v.get("pending").is_none()
        })
        .await;

    // A second landing arrives: the next digest has only the new landing.
    fleet.landed("land-2", "demo", 8, "rules", "owner").await;
    let seq2 = fleet.schedule_tick("tick-digest-2", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-2").await, Handled::Done);
    let second = fleet.attempts.recv().await.unwrap();
    assert_eq!(second.priority, Priority::Normal);
    assert_eq!(second.link, "https://console.example/");
    assert_eq!(
        second.title,
        "Digest: 1 landed\nLanded:\n- demo#8 (rules; owner)"
    );
    fleet.settled("tick-digest-2", "sent", "").await;
    fleet
        .once(digest::RECORD, |v| {
            v["through"] == seq2 && v.get("pending").is_none()
        })
        .await;
}

/// With a row for the level `critical` alone, `high` is in the next digest, once, and what was
/// told at once is not. No other stall is there.
#[tokio::test]
async fn a_hub_store_that_is_not_urgent_is_in_the_digest() {
    let mut fleet = Fleet::new(&[]).await;
    let when = json!({ "kind": ["hub_store"], "level": ["critical"] });
    let row = json!({ "event": "evt.watcher.stall", "when": when });
    fleet.rule("urgent", json!([row])).await;
    let mut up = fleet.start().await;
    for (name, id) in [
        ("hub-store-file-high", "high"),
        ("hub-store-file-high", "high-again"),
        ("disk", "disk"),
        ("hub-store-file-critical", "critical"),
    ] {
        let mut event = example("watcher/evt.watcher.stall.v9", name);
        event["env"]["id"] = json!(id);
        fleet.inject(&event);
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        assert_eq!(fleet.item(id).await.is_some(), id == "critical", "{id}");
    }
    let now = fleet.attempts.recv().await.unwrap();
    assert!(now.title.starts_with("stall: hub file store critical"));

    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    assert_eq!(
        fleet.attempts.recv().await.unwrap().title,
        "Digest: 1 hub store warning\nHub store:\n\
         - hub file store high: 70% of 68.7 GB used, grows 2.1 GB an hour, 9h left; \
         largest: KV_doc_state 21.5 GB, EVT 15.0 GB, KV_doc_forge 9.7 GB"
    );
    fleet.settled("tick-digest-1", "sent", "").await;
    fleet
        .once(digest::RECORD, |v| v.get("pending").is_none())
        .await;

    // Later reports of both crossings, also where each is urgent by now.
    for (n, urgent) in [
        (2, json!([row])),
        (3, json!([{ "event": "evt.watcher.stall" }])),
    ] {
        fleet.rule("urgent", urgent).await;
        for name in ["hub-store-file-high", "hub-store-file-critical"] {
            let id = format!("{name}-{n}");
            let mut event = example("watcher/evt.watcher.stall.v9", name);
            event["env"]["id"] = json!(id);
            fleet.inject(&event);
            assert_eq!(handled(&mut up, &id).await, Handled::Done);
            assert_eq!(fleet.item(&id).await, None, "{id}");
        }
        let tick = format!("tick-digest-{n}");
        fleet.schedule_tick(&tick, "digest", n, 300).await;
        assert_eq!(handled(&mut up, &tick).await, Handled::Done);
        assert_eq!(fleet.item(&tick).await, None);
    }
    assert!(fleet.attempts.try_recv().is_err());
}

/// A long name hides neither its size nor the other streams, and is whole where there is room.
#[tokio::test]
async fn long_stream_names_of_the_hub_store_are_in_the_digest() {
    let mut fleet = Fleet::new(&[]).await;
    fleet.rule("urgent", json!([])).await;
    let mut up = fleet.start().await;
    let mut event = example("watcher/evt.watcher.stall.v9", "hub-store-file-high");
    let names = ["a", "b", "c"].map(|c| c.repeat(255));
    for (n, name) in names.iter().enumerate() {
        event["body"]["largest"][n]["stream"] = json!(name);
    }
    // Both one crossing and ten crossings keep stream names whole (carrying overflow forward).
    for (n, count) in [(1, 1), (2, 10)] {
        for crossing in 0..count {
            let id = format!("store-{n}-{crossing}");
            event["env"]["id"] = json!(id);
            event["body"]["since"] = json!(format!("2027010{n}T16390{crossing}Z"));
            fleet.inject(&event);
            assert_eq!(handled(&mut up, &id).await, Handled::Done);
        }
        let tick = format!("tick-digest-{n}");
        fleet.schedule_tick(&tick, "digest", n, 300).await;
        let title = fleet.attempts.recv().await.unwrap().title;
        fleet.settled(&tick, "sent", "").await;
        fleet
            .once(digest::RECORD, |v| v.get("pending").is_none())
            .await;
        let line = "- hub file store high: 70% of 68.7 GB used, grows 2.1 GB an hour, 9h left\n";
        assert!(title.contains(line), "{title}");
        let [a, b, c] = &names;
        let whole = format!("  Largest streams: {a} 21.5 GB, {b} 15.0 GB, {c} 9.7 GB");
        assert!(title.contains(&whole), "{title}");
        let shown = title.matches(line).count();
        assert_eq!(title.matches(" 9.7 GB").count(), shown, "{title}");
        assert!(title.len() <= 4000, "{title}");
        if shown < count {
            assert!(title.ends_with(&format!("and {} more", count - shown)));
        }
    }
}

/// Without a matching urgent rule, `bucket_size` and `train_held` reach the next digest (with
/// `train_held`'s command whole), while other stalls stay out. When urgent, neither is duplicated
/// into the digest, including repeat reports suppressed by backoff.
#[tokio::test]
async fn non_urgent_bucket_size_and_train_held_reach_the_digest() {
    let mut fleet = Fleet::new(&[]).await;
    fleet.rule("urgent", json!([])).await;
    let mut up = fleet.start().await;

    let mut bucket = example("watcher/evt.watcher.stall.v9", "bucket-size-keys");
    bucket["env"]["id"] = json!("bucket-1");
    let mut held = example("watcher/evt.watcher.stall.v9", "train-held");
    held["env"]["id"] = json!("held-1");
    let held_cmd = "hgl-ai rules set lander.figures.red_builds 63 --reason 'red  build'";
    held["body"]["command"] = json!(held_cmd);
    let mut disk = example("watcher/evt.watcher.stall.v9", "disk");
    disk["env"]["id"] = json!("disk-1");

    for event in [&bucket, &held, &disk] {
        let id = event["env"]["id"].as_str().unwrap();
        fleet.inject(event);
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        assert_eq!(fleet.item(id).await, None, "{id}");
    }
    assert!(fleet.attempts.try_recv().is_err());

    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    let title = fleet.attempts.recv().await.unwrap().title;
    assert_eq!(
        title,
        format!(
            "Digest: 1 large bucket, 1 held train\n\
             Large buckets:\n\
             - forge bucket has 283,566 keys (limit 150,000) since 20270101T080000Z\n\
             Held trains:\n\
             - demo train held by the red build limit since 20270101T082300Z: \
             20 spent, next step 43, limit 24 (#34, #36, #41)\n  To go on: {held_cmd}"
        )
    );
    fleet.settled("tick-digest-1", "sent", "").await;
    fleet
        .once(digest::RECORD, |v| v.get("pending").is_none())
        .await;

    // Under urgent rules, both go out immediately and neither enters the digest, even if a
    // repeat report arrives inside backoff in a later digest window.
    fleet
        .rule("urgent", json!([{ "event": "evt.watcher.stall" }]))
        .await;
    let mut bucket_u = bucket.clone();
    bucket_u["env"]["id"] = json!("bucket-urgent");
    let mut held_u = held.clone();
    held_u["env"]["id"] = json!("held-urgent");
    for event in [&bucket_u, &held_u] {
        let id = event["env"]["id"].as_str().unwrap();
        fleet.inject(event);
        assert_eq!(handled(&mut up, id).await, Handled::Done);
        assert!(fleet.attempts.recv().await.is_some());
    }
    fleet.schedule_tick("tick-digest-2", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-2").await, Handled::Done);
    assert_eq!(fleet.item("tick-digest-2").await, None);

    // Repeat report inside backoff has no item of its own, yet must stay out of the digest.
    let mut bucket_repeat = bucket.clone();
    bucket_repeat["env"]["id"] = json!("bucket-backoff");
    fleet.inject(&bucket_repeat);
    assert_eq!(handled(&mut up, "bucket-backoff").await, Handled::Done);
    assert_eq!(fleet.item("bucket-backoff").await, None);
    fleet.schedule_tick("tick-digest-3", "digest", 3, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-3").await, Handled::Done);
    assert_eq!(fleet.item("tick-digest-3").await, None);
    assert!(fleet.attempts.try_recv().is_err());
}

/// Six `hub_store` crossings with three 255-character stream names (including two names differing
/// only at the end) reduce the list count before shortening names, never mark shortened rows as
/// delivered, and deliver every crossing with whole distinct stream names across digests.
#[tokio::test]
async fn six_hub_store_crossings_with_long_distinct_end_names_deliver_whole_names_across_digests() {
    let mut fleet = Fleet::new(&[]).await;
    fleet.rule("urgent", json!([])).await;
    let mut up = fleet.start().await;

    let prefix = "s".repeat(250);
    let name_a = format!("{prefix}-one1");
    let name_b = format!("{prefix}-two2");
    let name_c = format!("{prefix}-thr3");
    assert_eq!(name_a.len(), 255);
    assert_eq!(name_b.len(), 255);
    assert_eq!(name_c.len(), 255);

    let mut base = example("watcher/evt.watcher.stall.v9", "hub-store-file-high");
    for (n, name) in [&name_a, &name_b, &name_c].into_iter().enumerate() {
        base["body"]["largest"][n]["stream"] = json!(name);
    }

    // Also include a non-urgent bucket_size in window 1 to verify hub_store_after carry-forward
    // never re-delivers settled bucket_size stalls in window 2.
    let mut bucket = example("watcher/evt.watcher.stall.v9", "bucket-size-keys");
    bucket["env"]["id"] = json!("bucket-with-stores");
    fleet.inject(&bucket);
    assert_eq!(handled(&mut up, "bucket-with-stores").await, Handled::Done);

    for i in 0..6_usize {
        let mut event = base.clone();
        let id = format!("long-store-{i}");
        event["env"]["id"] = json!(id);
        event["body"]["since"] = json!(format!("20270102T1639{i:02}Z"));
        fleet.inject(&event);
        assert_eq!(handled(&mut up, &id).await, Handled::Done);
    }

    let whole = format!("  Largest streams: {name_a} 21.5 GB, {name_b} 15.0 GB, {name_c} 9.7 GB");
    let mut delivered = 0_usize;
    let mut bucket_deliveries = 0_usize;
    for tick_n in 1_u64..=4 {
        let tick = format!("tick-digest-{tick_n}");
        fleet.schedule_tick(&tick, "digest", tick_n, 300).await;
        assert_eq!(handled(&mut up, &tick).await, Handled::Done);
        if fleet.item(&tick).await.is_none() {
            break;
        }
        let title = fleet.attempts.recv().await.unwrap().title;
        assert!(title.len() <= 4000, "{tick}: {} bytes", title.len());
        let rows = title.matches("- hub file store high:").count();
        assert!(rows > 0, "{tick}: {title}");
        assert_eq!(
            title.matches(&whole).count(),
            rows,
            "{tick}: every shown row must keep all three 255-char stream names whole:\n{title}"
        );
        bucket_deliveries += title.matches("forge bucket has 283,566 keys").count();
        delivered += rows;
        fleet.settled(&tick, "sent", "").await;
        fleet
            .once(digest::RECORD, |v| v.get("pending").is_none())
            .await;
    }
    assert_eq!(delivered, 6);
    assert_eq!(bucket_deliveries, 1);
    assert_eq!(fleet.cursor().await.unwrap().get("hub_store_after"), None);
    assert_eq!(
        fleet
            .notifier()
            .doc_keys(hgl_ai_notifier::stall::TOLD_PREFIX)
            .await
            .unwrap()
            .len(),
        6
    );
}

/// An unhandled (set-aside) `hub_store` event delivered by a digest records its crossing identity
/// at settlement so later reports of the same store, level and `since` are neither sent urgently
/// nor listed in a later digest.
#[tokio::test]
async fn an_unhandled_hub_store_delivered_in_a_digest_is_not_told_again() {
    let mut fleet = Fleet::new(&[]).await;
    fleet.bus.only("req.notifier.override", &["operator"]);
    fleet
        .rule("urgent", json!([{ "event": "evt.watcher.stall" }]))
        .await;
    let mut up = fleet.start().await;

    // Set aside the first report before any item or told record is created.
    fleet.bus.cut("doc.notifier.item.aside-high", 0);
    let mut event = example("watcher/evt.watcher.stall.v9", "hub-store-file-high");
    event["env"]["id"] = json!("aside-high");
    fleet.inject(&event);
    stuck(&mut up, "aside-high").await;
    assert_eq!(fleet.item("aside-high").await, None);
    let operator = fleet.bus.connect("operator");
    hgl_ai_notifier::way::parse(&["skip", "aside-high", "--reason", "set aside for test"])
        .unwrap()
        .send(&operator)
        .await
        .unwrap();
    assert_eq!(
        fleet
            .notifier()
            .doc_keys(hgl_ai_notifier::stall::TOLD_PREFIX)
            .await
            .unwrap()
            .len(),
        0
    );

    // Digest delivers the set-aside warning and records its durable crossing identity.
    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    let title = fleet.attempts.recv().await.unwrap().title;
    assert!(title.contains("hub file store high: 70%"), "{title}");
    fleet.settled("tick-digest-1", "sent", "").await;
    fleet
        .once(digest::RECORD, |v| v.get("pending").is_none())
        .await;
    assert_eq!(
        fleet
            .notifier()
            .doc_keys(hgl_ai_notifier::stall::TOLD_PREFIX)
            .await
            .unwrap()
            .len(),
        1
    );

    // A later report of the same store, level and `since` is suppressed urgently and in digests.
    event["env"]["id"] = json!("aside-high-urgent");
    fleet.inject(&event);
    assert_eq!(handled(&mut up, "aside-high-urgent").await, Handled::Done);
    assert_eq!(fleet.item("aside-high-urgent").await, None);

    fleet.rule("urgent", json!([])).await;
    event["env"]["id"] = json!("aside-high-digest");
    fleet.inject(&event);
    assert_eq!(handled(&mut up, "aside-high-digest").await, Handled::Done);
    fleet.schedule_tick("tick-digest-2", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-2").await, Handled::Done);
    assert_eq!(fleet.item("tick-digest-2").await, None);
    assert!(fleet.attempts.try_recv().is_err());
}

/// Crossings omitted from a digest by rendering or compaction get no told record yet, remain
/// eligible for immediate urgent delivery, and otherwise carry forward to the next digest.
#[tokio::test]
async fn omitted_hub_store_warnings_carry_forward_and_stay_eligible_for_urgent_delivery() {
    let mut fleet = Fleet::new(&[]).await;
    fleet.rule("urgent", json!([])).await;
    let mut up = fleet.start().await;

    let mut base = example("watcher/evt.watcher.stall.v9", "hub-store-file-high");
    for (n, c) in ["a", "b", "c"].into_iter().enumerate() {
        base["body"]["largest"][n]["stream"] = json!(c.repeat(255));
    }
    let count = 10_usize;
    for i in 0..count {
        let mut event = base.clone();
        let id = format!("store-{i}");
        event["env"]["id"] = json!(id);
        event["body"]["since"] = json!(format!("20270102T1639{i:02}Z"));
        // Distinct percentage so we can identify each crossing in digest titles.
        let used = 48_000_000_000_u64 + (i as u64) * 1_000_000_000;
        event["body"]["used_bytes"] = json!(used);
        fleet.inject(&event);
        assert_eq!(handled(&mut up, &id).await, Handled::Done);
    }

    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    let title1 = fleet.attempts.recv().await.unwrap().title;
    fleet.settled("tick-digest-1", "sent", "").await;
    fleet
        .once(digest::RECORD, |v| v.get("pending").is_none())
        .await;

    let shown1 = title1.matches("- hub file store high:").count();
    assert!(shown1 > 0 && shown1 < count, "{title1}");
    assert!(
        title1.ends_with(&format!("and {} more", count - shown1)),
        "{title1}"
    );
    let told_count = fleet
        .notifier()
        .doc_keys(hgl_ai_notifier::stall::TOLD_PREFIX)
        .await
        .unwrap()
        .len();
    assert_eq!(told_count, shown1);
    assert!(
        fleet
            .cursor()
            .await
            .unwrap()
            .get("hub_store_after")
            .is_some()
    );

    // An omitted crossing reported under urgent rules goes out at once instead of being lost.
    let urgent_idx = shown1;
    fleet
        .rule("urgent", json!([{ "event": "evt.watcher.stall" }]))
        .await;
    let mut urgent_event = base.clone();
    urgent_event["env"]["id"] = json!("store-urgent-omitted");
    urgent_event["body"]["since"] = json!(format!("20270102T1639{urgent_idx:02}Z"));
    urgent_event["body"]["used_bytes"] =
        json!(48_000_000_000_u64 + (urgent_idx as u64) * 1_000_000_000);
    fleet.inject(&urgent_event);
    assert_eq!(
        handled(&mut up, "store-urgent-omitted").await,
        Handled::Done
    );
    let urgent_sent = fleet.attempts.recv().await.unwrap();
    assert!(
        urgent_sent.title.starts_with("stall: hub file store high:"),
        "{}",
        urgent_sent.title
    );

    // Remaining omitted crossings carry forward across subsequent digests with no new events.
    fleet.rule("urgent", json!([])).await;
    let mut delivered = shown1 + 1;
    for tick_n in 2_u64..=6 {
        let tick = format!("tick-digest-{tick_n}");
        fleet.schedule_tick(&tick, "digest", tick_n, 300).await;
        assert_eq!(handled(&mut up, &tick).await, Handled::Done);
        if fleet.item(&tick).await.is_none() {
            break;
        }
        let title = fleet.attempts.recv().await.unwrap().title;
        fleet.settled(&tick, "sent", "").await;
        fleet
            .once(digest::RECORD, |v| v.get("pending").is_none())
            .await;
        delivered += title.matches("- hub file store high:").count();
    }
    assert_eq!(delivered, count);
    assert_eq!(fleet.cursor().await.unwrap().get("hub_store_after"), None);
    assert_eq!(
        fleet
            .notifier()
            .doc_keys(hgl_ai_notifier::stall::TOLD_PREFIX)
            .await
            .unwrap()
            .len(),
        count
    );

    // A later tick sends nothing, and later urgent reports of any crossing are suppressed.
    fleet
        .rule("urgent", json!([{ "event": "evt.watcher.stall" }]))
        .await;
    for i in 0..count {
        let mut event = base.clone();
        let id = format!("store-after-{i}");
        event["env"]["id"] = json!(id);
        event["body"]["since"] = json!(format!("20270102T1639{i:02}Z"));
        fleet.inject(&event);
        assert_eq!(handled(&mut up, &id).await, Handled::Done);
        assert_eq!(fleet.item(&id).await, None, "{id}");
    }
    fleet
        .schedule_tick("tick-digest-final", "digest", 7, 300)
        .await;
    assert_eq!(handled(&mut up, "tick-digest-final").await, Handled::Done);
    assert_eq!(fleet.item("tick-digest-final").await, None);
    assert!(fleet.attempts.try_recv().is_err());
}

/// While a digest with compacted `hub_store` warnings waits to retry, urgent delivery of either a
/// listed or an overflowed crossing prunes the pending digest before retry so nothing duplicates
/// and the count stays exact.
#[tokio::test]
async fn a_pending_digest_prunes_listed_and_overflowed_hub_stores_told_urgently() {
    let mut fleet = Fleet::new(&[Some("down")]).await;
    fleet.rule("urgent", json!([])).await;
    let mut up = fleet.start().await;

    let base = example("watcher/evt.watcher.stall.v9", "hub-store-file-high");
    // 12 crossings > default digest_listed (10): 10 listed, 2 in extra_hub_stores.
    for i in 0..12_usize {
        let mut event = base.clone();
        let id = format!("compacted-{i}");
        event["env"]["id"] = json!(id);
        event["body"]["since"] = json!(format!("20270103T1639{i:02}Z"));
        fleet.inject(&event);
        assert_eq!(handled(&mut up, &id).await, Handled::Done);
    }

    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    let first = fleet.attempts.recv().await.unwrap();
    assert!(
        first.title.contains("12 hub store warnings"),
        "{}",
        first.title
    );
    assert!(first.title.ends_with("and 2 more"), "{}", first.title);
    fleet.settled("tick-digest-1", "unsent", "down").await;

    // Report crossing 0 (listed) and crossing 11 (overflowed) urgently while Digest 1 retries.
    fleet
        .rule("urgent", json!([{ "event": "evt.watcher.stall" }]))
        .await;
    for i in [0_usize, 11] {
        let mut event = base.clone();
        let id = format!("urgent-{i}");
        event["env"]["id"] = json!(id);
        event["body"]["since"] = json!(format!("20270103T1639{i:02}Z"));
        fleet.inject(&event);
        assert_eq!(handled(&mut up, &id).await, Handled::Done);
        let sent = fleet.attempts.recv().await.unwrap();
        assert!(sent.title.starts_with("stall: hub file store high:"));
        fleet.settled(&id, "sent", "").await;
    }

    // Retry sends all 10 remaining crossings with no "and N more" and clears hub_store_after.
    fleet.after(30);
    let retried = fleet.attempts.recv().await.unwrap();
    assert!(
        retried.title.contains("10 hub store warnings"),
        "{}",
        retried.title
    );
    assert!(!retried.title.contains("and "), "{}", retried.title);
    assert_eq!(retried.title.matches("- hub file store high:").count(), 10);
    fleet.settled("tick-digest-1", "sent", "").await;
    fleet
        .once(digest::RECORD, |v| v.get("pending").is_none())
        .await;
    assert_eq!(fleet.cursor().await.unwrap().get("hub_store_after"), None);
    assert_eq!(
        fleet
            .notifier()
            .doc_keys(hgl_ai_notifier::stall::TOLD_PREFIX)
            .await
            .unwrap()
            .len(),
        12
    );
}

/// While a digest is paused inside the channel send, an urgent report of the same `hub_store`
/// crossing may arrive and queue an urgent item. If the digest send succeeds, the urgent item
/// is dropped without sending; if the digest send fails, the urgent item delivers it once.
#[tokio::test]
async fn an_in_flight_digest_and_urgent_hub_store_deliver_each_crossing_once() {
    use tokio::sync::{Notify, mpsc};

    struct GatedDeliver {
        started: mpsc::UnboundedSender<Notification>,
        release: Arc<Notify>,
        gate_next: Arc<std::sync::atomic::AtomicBool>,
        answers: Arc<Mutex<VecDeque<Option<&'static str>>>>,
    }

    #[async_trait]
    impl Deliver for GatedDeliver {
        async fn send(&self, n: &Notification) -> Result<&'static str, Error> {
            self.started.send(n.clone()).unwrap();
            if self
                .gate_next
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                self.release.notified().await;
            }
            match self.answers.lock().unwrap().pop_front().flatten() {
                None => Ok("ntfy"),
                Some(reason) => Err(Error::Failed(vec![Failure {
                    kind: "ntfy",
                    reason: reason.into(),
                }])),
            }
        }
    }

    enum Case {
        Sent,
        ToldWriteFails,
        ChannelFails,
    }

    for case in [Case::Sent, Case::ToldWriteFails, Case::ChannelFails] {
        let fleet = Fleet::new(&[]).await;
        fleet.rule("urgent", json!([])).await;
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        let gate_next = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let first_answer = match case {
            Case::ChannelFails => Some("down"),
            Case::Sent | Case::ToldWriteFails => None,
        };
        let answers = Arc::new(Mutex::new(VecDeque::from([first_answer, None])));
        let channels: Channels = {
            let release = release.clone();
            let gate_next = gate_next.clone();
            let answers = answers.clone();
            Box::new(move |_| {
                Ok(Box::new(GatedDeliver {
                    started: started_tx.clone(),
                    release: release.clone(),
                    gate_next: gate_next.clone(),
                    answers: answers.clone(),
                }))
            })
        };
        let hub: Arc<dyn Hub> = Arc::new(fleet.notifier());
        let (running, sender) = service::start(hub, fleet.live.clone(), channels)
            .await
            .unwrap();
        let sender = tokio::spawn(sender.run());
        let mut up = Up { running, sender };

        let mut event = example("watcher/evt.watcher.stall.v9", "hub-store-file-high");
        event["env"]["id"] = json!("nonurgent-1");
        fleet.inject(&event);
        assert_eq!(handled(&mut up, "nonurgent-1").await, Handled::Done);

        fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
        assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
        // Digest 1 is now paused inside `channels.send`.
        let digest_attempt = started_rx.recv().await.unwrap();
        assert!(digest_attempt.title.contains("hub file store high: 70%"));

        // While Digest 1 is in flight, rules make hub_store urgent and a second report arrives.
        fleet
            .rule("urgent", json!([{ "event": "evt.watcher.stall" }]))
            .await;
        event["env"]["id"] = json!("urgent-race-1");
        fleet.inject(&event);
        assert_eq!(handled(&mut up, "urgent-race-1").await, Handled::Done);
        assert!(fleet.item("urgent-race-1").await.is_some());

        // Inject a hub failure on recording `delivered_by` after channel acceptance.
        if matches!(case, Case::ToldWriteFails) {
            let told = fleet
                .notifier()
                .doc_keys(hgl_ai_notifier::stall::TOLD_PREFIX)
                .await
                .unwrap();
            assert_eq!(told.len(), 1);
            fleet.bus.cut(&told[0], 0);
        }

        // Release the in-flight digest send.
        release.notify_one();

        match case {
            Case::Sent => {
                fleet.settled("tick-digest-1", "sent", "").await;
                fleet.settled("urgent-race-1", "dropped", "").await;
                fleet
                    .once(digest::RECORD, |v| v.get("pending").is_none())
                    .await;
                assert!(
                    started_rx.try_recv().is_err(),
                    "urgent item must not send after in-flight digest delivered the crossing"
                );
            }
            Case::ToldWriteFails => {
                // Digest backs off on the hub write error; urgent item is still dropped via the
                // accepted in-memory `Took` record instead of sending a duplicate.
                fleet.settled("urgent-race-1", "dropped", "").await;
                assert!(
                    started_rx.try_recv().is_err(),
                    "urgent item must not send while accepted digest awaits durable told write"
                );
                // After backoff, the accepted digest finishes recording `sent` without resending.
                fleet.after(30);
                fleet.settled("tick-digest-1", "sent", "").await;
                fleet
                    .once(digest::RECORD, |v| v.get("pending").is_none())
                    .await;
                assert!(started_rx.try_recv().is_err());
            }
            Case::ChannelFails => {
                let urgent_sent = started_rx.recv().await.unwrap();
                assert!(urgent_sent.title.starts_with("stall: hub file store high:"));
                fleet.settled("urgent-race-1", "sent", "").await;
                fleet
                    .once(digest::RECORD, |v| v.get("pending").is_none())
                    .await;
                assert!(started_rx.try_recv().is_err());
            }
        }
        up.stop().await;
    }
}

/// Settling a dropped digest that still holds undelivered `hub_store` warnings preserves its
/// scan start on `doc.notifier.digest` so the next digest still delivers them.
#[tokio::test]
async fn settling_a_dropped_digest_preserves_undelivered_hub_store_warnings() {
    let mut fleet = Fleet::new(&[Some("down")]).await;
    fleet.rule("urgent", json!([])).await;
    let mut up = fleet.start().await;

    let mut event = example("watcher/evt.watcher.stall.v9", "hub-store-file-high");
    event["env"]["id"] = json!("dropped-high");
    fleet.inject(&event);
    assert_eq!(handled(&mut up, "dropped-high").await, Handled::Done);

    let seq1 = fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    let _ = fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-digest-1", "unsent", "down").await;
    up.stop().await;

    // Mark the pending digest item dropped with its undelivered warning still in `summary`.
    let client = fleet.notifier();
    let name = "doc.notifier.item.tick-digest-1";
    let mut doc = client.doc_get(name).await.unwrap().unwrap();
    doc.value["state"] = json!("dropped");
    doc.value.as_object_mut().unwrap().remove("next_at");
    client
        .doc_update(name, doc.value, doc.revision)
        .await
        .unwrap();

    // Restart reconciles the dropped digest, advances `through`, and keeps `hub_store_after`.
    let mut up = fleet.start().await;
    let cursor = fleet.cursor().await.unwrap();
    assert_eq!(cursor["through"], seq1);
    assert!(cursor.get("pending").is_none());
    assert_eq!(cursor.get("hub_store_after"), Some(&json!(0)));
    assert_eq!(
        client
            .doc_keys(hgl_ai_notifier::stall::TOLD_PREFIX)
            .await
            .unwrap()
            .len(),
        0
    );

    // Next digest tick picks up the preserved warning even with no new events.
    fleet.schedule_tick("tick-digest-2", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-2").await, Handled::Done);
    let title = fleet.attempts.recv().await.unwrap().title;
    assert!(title.contains("hub file store high: 70%"), "{title}");
    fleet.settled("tick-digest-2", "sent", "").await;
    fleet
        .once(digest::RECORD, |v| v.get("pending").is_none())
        .await;
    assert_eq!(fleet.cursor().await.unwrap().get("hub_store_after"), None);
    assert_eq!(
        client
            .doc_keys(hgl_ai_notifier::stall::TOLD_PREFIX)
            .await
            .unwrap()
            .len(),
        1
    );
}

/// Restart before delivery keeps the cursor unadvanced and retries once; a later valid tick
/// while a digest is pending is retained as deferred and materializes on settlement (even
/// across restarts) without a third tick; restart after `sent` reconciles without duplicating.
#[tokio::test]
async fn a_restart_before_or_after_digest_delivery_neither_loses_nor_duplicates() {
    // 1. Restart BEFORE delivery settles (channel down).
    let mut fleet = Fleet::new(&[Some("HTTP 500")]).await;
    let mut up = fleet.start().await;
    let q = ask("p2", "Survives restart");
    fleet.question("ask-1", "q-00000021", q).await;
    let seq1 = fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    let first_attempt = fleet.attempts.recv().await.unwrap();
    assert_eq!(first_attempt.title, "p2 question: Survives restart");
    assert_eq!(first_attempt.priority, Priority::High);
    let expected_link = "https://console.example/#thread/q-00000021";
    assert_eq!(first_attempt.link, expected_link);
    fleet.settled("tick-digest-1", "unsent", "HTTP 500").await;

    // Cursor `through` must NOT advance before delivery settles!
    let cur = fleet.cursor().await.unwrap();
    assert_eq!(cur["through"], 0);
    assert_eq!(cur["pending"]["item"], "tick-digest-1");
    assert_eq!(cur["pending"]["through"], seq1);
    assert!(cur.get("deferred").is_none());

    // Restart while still unsent.
    up.stop().await;
    let mut up = fleet.start().await;
    assert!(fleet.attempts.try_recv().is_err(), "keeps backoff");

    // A second valid tick while the first is still unsent is retained in `deferred` and
    // survives another restart without overwriting or duplicating the first digest.
    fleet
        .landed("land-after", "demo", 9, "notifier", "rules")
        .await;
    let seq2 = fleet.schedule_tick("tick-digest-2", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-2").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    let cur = fleet.cursor().await.unwrap();
    let deferred_doc = json!({ "item": "tick-digest-2", "through": seq2 });
    assert_eq!(cur["deferred"], deferred_doc);

    // Restart again: both pending backoff and deferred tick survive.
    up.stop().await;
    let mut up = fleet.start().await;
    assert!(fleet.attempts.try_recv().is_err(), "keeps backoff");

    // Backoff expires: first digest delivers, then the deferred second tick materializes and
    // delivers automatically without needing a third tick.
    fleet.after(30);
    let retry = fleet.attempts.recv().await.unwrap();
    assert_eq!(retry, first_attempt);
    fleet.settled("tick-digest-1", "sent", "").await;
    let second = fleet.attempts.recv().await.unwrap();
    assert_eq!(second.priority, Priority::Normal);
    assert_eq!(second.link, "https://console.example/");
    let expected = "Digest: 1 landed\nLanded:\n- demo#9 (notifier)";
    assert_eq!(second.title, expected);
    fleet.settled("tick-digest-2", "sent", "").await;
    fleet
        .once(digest::RECORD, |v| {
            v["through"] == seq2 && v.get("pending").is_none() && v.get("deferred").is_none()
        })
        .await;

    // 2. Crash AFTER `item` is written `sent` and BEFORE `doc.notifier.digest` is updated.
    fleet
        .landed("land-3", "demo", 10, "notifier", "rules")
        .await;
    let point = format!("put:{}", digest::RECORD);
    let (pending_gate, settle_gate) = (fleet.bus.gate(&point), fleet.bus.gate(&point));
    let seq3 = fleet.schedule_tick("tick-digest-3", "digest", 3, 300).await;
    // The first `put:doc.notifier.digest` records `pending`; open it so delivery starts.
    pending_gate.reached().await;
    pending_gate.open();
    assert_eq!(handled(&mut up, "tick-digest-3").await, Handled::Done);
    let third = fleet.attempts.recv().await.unwrap();
    let expected = "Digest: 1 landed\nLanded:\n- demo#10 (notifier)";
    assert_eq!(third.title, expected);
    fleet.settled("tick-digest-3", "sent", "").await;
    settle_gate.reached().await;
    // Kill before cursor advances!
    up.stop().await;
    settle_gate.open();
    let cur = fleet.cursor().await.unwrap();
    assert_eq!(cur["through"], seq2);
    assert_eq!(cur["pending"]["item"], "tick-digest-3");
    assert_eq!(cur["pending"]["through"], seq3);

    // Restart reconciles the settled item into the cursor without sending again.
    let _up = fleet.start().await;
    assert_eq!(fleet.cursor().await, Some(json!({ "through": seq3 })));
    fleet.check("digest").await;
    assert!(fleet.attempts.try_recv().is_err(), "never duplicated");
}

/// A stale tick past `not_after` is ignored without advancing the cursor, so the next fresh
/// tick still picks up every event.
#[tokio::test]
async fn a_stale_digest_tick_does_not_lose_events() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    fleet
        .question("ask-1", "q-00000031", ask("p2", "Not lost"))
        .await;
    let missed = fleet.schedule_tick("tick-stale", "digest", 1, -1).await;
    assert_eq!(handled(&mut up, "tick-stale").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    let (level, detail) = fleet.check("digest").await;
    assert_eq!(level, Level::Warn);
    assert!(detail.contains(&format!("skipped expired tick at {missed}")));
    assert_eq!(
        fleet.cursor().await,
        Some(json!({"through":0,"missed":missed}))
    );

    let fresh = fleet.schedule_tick("tick-fresh", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-fresh").await, Handled::Done);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.title, "p2 question: Not lost");
    fleet.settled("tick-fresh", "sent", "").await;
    fleet.once(digest::RECORD, |v| v["through"] == fresh).await;
    assert_eq!(fleet.check("digest").await.0, Level::Ok);
    assert_eq!(fleet.cursor().await, Some(json!({"through":fresh})));
}

#[tokio::test]
async fn settling_an_older_digest_does_not_clear_a_missed_tick() {
    let mut fleet = Fleet::new(&[Some("down")]).await;
    let mut up = fleet.start().await;
    fleet
        .question("ask-1", "q-00000031", ask("p2", "Pending"))
        .await;
    let first = fleet.schedule_tick("tick-first", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-first").await, Handled::Done);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-first", "unsent", "down").await;
    let missed = fleet.schedule_tick("tick-missed", "digest", 2, -1).await;
    assert_eq!(handled(&mut up, "tick-missed").await, Handled::Done);
    up.stop().await;
    let mut up = fleet.start().await;
    fleet.after(30);
    fleet.attempts.recv().await.unwrap();
    let cursor = fleet.once(digest::RECORD, |v| v["through"] == first).await;
    assert_eq!(cursor["missed"], missed);
    assert_eq!(fleet.check("digest").await.0, Level::Warn);
    let fresh = fleet.schedule_tick("tick-empty", "digest", 3, 300).await;
    assert_eq!(handled(&mut up, "tick-empty").await, Handled::Done);
    assert_eq!(fleet.cursor().await, Some(json!({"through":fresh})));
    assert_eq!(fleet.check("digest").await.0, Level::Ok);
}

/// A queued urgent question answered by `evt.owner.answer` before a channel takes it is
/// dropped without retrying; another open question is still sent.
#[tokio::test]
async fn an_answered_question_is_not_tried_again() {
    let mut fleet = Fleet::new(&[Some("down"), Some("down")]).await;
    let mut up = fleet.start().await;
    fleet
        .question("ask-1", "q-00000041", ask("p1", "Answered"))
        .await;
    fleet
        .question("ask-2", "q-00000042", ask("p1", "Still open"))
        .await;
    for id in ["ask-1", "ask-2"] {
        fleet.attempts.recv().await.unwrap();
        fleet.settled(id, "unsent", "down").await;
    }
    fleet.answer("ans-1", "q-00000041").await;
    assert_eq!(handled(&mut up, "ans-1").await, Handled::Done);
    assert_eq!(fleet.item("ask-1").await.unwrap()["state"], "dropped");

    fleet.after(30);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.title, "p1 question: Still open");
    fleet.settled("ask-2", "sent", "").await;
    assert!(fleet.attempts.try_recv().is_err());
}

/// If `doc.owner.thread.<id>` is already answered (or closed) before the first send attempt,
/// the question item is dropped without ever calling a channel, while a follow-up message on
/// that same thread is still sent when urgent.
#[tokio::test]
async fn a_question_already_answered_in_thread_state_is_dropped_without_sending() {
    let mut fleet = Fleet::new(&[]).await;
    let rules = fleet.bus.connect("rules");
    let now = rules.doc_get(RULES).await.unwrap().unwrap();
    let urgent = json!({ "urgent": [
        { "event": "evt.roles.question", "when": { "type": ["ask"], "priority": ["p1"] } },
        { "event": "evt.roles.question", "when": { "type": ["message"] } },
    ]});
    rules.doc_update(RULES, urgent, now.revision).await.unwrap();

    fleet.thread_doc("q-00000051", "answered").await;
    fleet.thread_doc("q-00000052", "closed").await;
    let mut up = fleet.start().await;

    let q1 = ask("p1", "Already answered");
    fleet.question("ask-1", "q-00000051", q1).await;
    let q2 = ask("p1", "Already closed");
    fleet.question("ask-2", "q-00000052", q2).await;
    fleet.settled("ask-1", "dropped", "").await;
    fleet.settled("ask-2", "dropped", "").await;
    assert!(fleet.attempts.try_recv().is_err(), "never sent");

    // A follow-up `message` on the answered thread is NOT dropped.
    let msg = json!({ "type": "message", "text": "Outcome recorded." });
    fleet.question("msg-1", "q-00000051", msg).await;
    assert_eq!(handled(&mut up, "msg-1").await, Handled::Done);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.title, "the fleet: a message to you: Outcome recorded.");
    fleet.settled("msg-1", "sent", "").await;
}

/// Answered while the channel already took it: the record converges to `sent`.
#[tokio::test]
async fn a_question_taken_as_it_is_answered_is_recorded_as_sent() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let gate = fleet.bus.gate("put:doc.notifier.item.ask-1");
    fleet
        .question("ask-1", "q-00000061", ask("p1", "In flight"))
        .await;
    fleet.attempts.recv().await.unwrap();
    gate.reached().await;
    fleet.answer("ans-1", "q-00000061").await;
    assert_eq!(handled(&mut up, "ans-1").await, Handled::Done);
    assert_eq!(fleet.item("ask-1").await.unwrap()["state"], "dropped");
    gate.open();
    fleet.settled("ask-1", "sent", "").await;
}

/// Channels were down past event expiry: `evt.owner.answer` still drops via `item.asked`.
#[tokio::test]
async fn a_question_is_answered_after_its_event_has_expired() {
    let mut fleet = Fleet::new(&[Some("down")]).await;
    let mut up = fleet.start().await;
    fleet
        .question("ask-1", "q-00000071", ask("p1", "Expired ask"))
        .await;
    fleet.attempts.recv().await.unwrap();
    fleet.settled("ask-1", "unsent", "down").await;
    fleet.expired("ask-1");
    fleet.answer("ans-1", "q-00000071").await;
    assert_eq!(handled(&mut up, "ans-1").await, Handled::Done);
    assert_eq!(fleet.item("ask-1").await.unwrap()["state"], "dropped");
}

/// Invalid landed all-zero head and spoofed tick/answer senders are refused.
#[tokio::test]
async fn invalid_landed_head_and_wrong_senders_are_refused() {
    let fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;

    // All-zero `env.about.head` on `evt.lander.landed`.
    let zero_about = About {
        repo: Some("demo".into()),
        pr: Some(1),
        head: Some("0".repeat(40)),
        ..About::default()
    };
    let body = json!({
        "merge": {
            "merge_commit": "a".repeat(40),
            "resulting_main": "a".repeat(40),
            "previous_main": "b".repeat(40),
        },
        "units": [],
        "mark": "rules",
    });
    let kind = "evt.lander.landed";
    fleet
        .publish("lander", kind, "land-zero", zero_about, body)
        .await;
    assert!(matches!(
        handled(&mut up, "land-zero").await,
        Handled::Refused(_)
    ));

    // Spoofed `evt.scheduler.tick` sender.
    let now = fleet.clock.now();
    let tick = json!({
        "env": {
            "id": "spoof-tick",
            "kind": "evt.scheduler.tick",
            "v": 1,
            "time": utc_stamp(now),
            "sender": "not-scheduler",
        },
        "body": {
            "schedule": "digest",
            "seq": 1,
            "due": utc_stamp(now),
            "not_after": utc_stamp(now + Duration::seconds(60)),
        },
    });
    let bytes = serde_json::to_vec(&tick).unwrap();
    fleet.bus.inject("evt.scheduler.tick", bytes);
    assert!(matches!(
        handled(&mut up, "spoof-tick").await,
        Handled::Refused(_)
    ));

    // Spoofed `evt.owner.answer` sender.
    let ans = json!({
        "env": {
            "id": "spoof-ans",
            "kind": "evt.owner.answer",
            "v": 1,
            "time": utc_stamp(now),
            "sender": "not-owner",
        },
        "body": {
            "id": "q-00000001",
            "type": "answer",
            "choice": "accept",
        },
    });
    let bytes = serde_json::to_vec(&ans).unwrap();
    fleet.bus.inject("evt.owner.answer", bytes);
    assert!(matches!(
        handled(&mut up, "spoof-ans").await,
        Handled::Refused(_)
    ));
}

/// Failing the first attempt of a p2-only digest and answering its question drops the digest
/// without resending, whether the answer arrives via `evt.owner.answer` or `doc.owner.thread`.
#[tokio::test]
async fn a_pending_p2_digest_is_dropped_when_its_question_is_answered() {
    let mut fleet = Fleet::new(&[Some("HTTP 500"), Some("HTTP 500")]).await;
    let mut up = fleet.start().await;

    // 1. Answered via `evt.owner.answer`: dropped immediately without waiting for backoff.
    let q1 = ask("p2", "Answered by event");
    fleet.question("ask-1", "q-00000101", q1).await;
    let seq1 = fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-digest-1", "unsent", "HTTP 500").await;

    fleet.answer("ans-1", "q-00000101").await;
    assert_eq!(handled(&mut up, "ans-1").await, Handled::Done);
    let item = fleet.item("tick-digest-1").await.unwrap();
    assert_eq!(item["state"], "dropped");
    assert_eq!(fleet.cursor().await, Some(json!({ "through": seq1 })));
    fleet.after(30);
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err(), "never resent");

    // 2. Answered only in `doc.owner.thread.<id>`: pruned and dropped right before retry.
    let q2 = ask("p2", "Answered in thread doc");
    fleet.question("ask-2", "q-00000102", q2).await;
    let seq2 = fleet.schedule_tick("tick-digest-2", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-2").await, Handled::Done);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-digest-2", "unsent", "HTTP 500").await;

    fleet.thread_doc("q-00000102", "answered").await;
    fleet.after(30);
    fleet.settled("tick-digest-2", "dropped", "HTTP 500").await;
    fleet
        .once(digest::RECORD, |v| {
            v["through"] == seq2 && v.get("pending").is_none()
        })
        .await;
    assert!(fleet.attempts.try_recv().is_err(), "never resent");
}

/// Failing the first attempt of a mixed digest and answering its p2 question prunes that
/// question while keeping the other entries on retry.
#[tokio::test]
async fn a_retrying_mixed_digest_prunes_an_answered_p2_question_and_keeps_other_entries() {
    for via_event in [false, true] {
        let mut fleet = Fleet::new(&[Some("HTTP 500")]).await;
        let mut up = fleet.start().await;

        let q = ask("p2", "Drop on retry");
        fleet.question("ask-1", "q-00000111", q).await;
        fleet
            .landed("land-1", "demo", 42, "notifier", "rules")
            .await;
        let seq1 = fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
        assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);

        let first = fleet.attempts.recv().await.unwrap();
        assert_eq!(first.priority, Priority::High);
        assert_eq!(first.link, "https://console.example/#questions");
        assert!(first.title.contains("Drop on retry"), "{}", first.title);
        let has_land = first.title.contains("demo#42 (notifier)");
        assert!(has_land, "{}", first.title);
        fleet.settled("tick-digest-1", "unsent", "HTTP 500").await;

        if via_event {
            fleet.answer("ans-1", "q-00000111").await;
            assert_eq!(handled(&mut up, "ans-1").await, Handled::Done);
        } else {
            fleet.thread_doc("q-00000111", "answered").await;
        }

        fleet.after(30);
        let retry = fleet.attempts.recv().await.unwrap();
        assert_eq!(retry.priority, Priority::Normal);
        assert_eq!(retry.link, "https://console.example/");
        let expected = "Digest: 1 landed\nLanded:\n- demo#42 (notifier)";
        assert_eq!(retry.title, expected);
        fleet.settled("tick-digest-1", "sent", "").await;
        fleet
            .once(digest::RECORD, |v| {
                v["through"] == seq1 && v.get("pending").is_none()
            })
            .await;
    }
}

/// Changing `urgent` rules between event arrival and the digest tick neither drops earlier
/// non-urgent events nor repeats events that were already delivered immediately.
#[tokio::test]
async fn a_digest_preserves_the_routing_decision_made_when_events_were_handled() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;

    // Non-urgent when handled: must stay in the digest even if made urgent later.
    fleet
        .landed("land-nonurgent", "demo", 50, "notifier", "rules")
        .await;
    let q1 = ask("p2", "Nonurgent p2");
    fleet.question("ask-nonurgent", "q-00000121", q1).await;
    assert_eq!(handled(&mut up, "land-nonurgent").await, Handled::Done);
    assert_eq!(handled(&mut up, "ask-nonurgent").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // Make landings and p2 questions urgent, then send one of each (delivered immediately).
    let rules = fleet.bus.connect("rules");
    let orig = rules.doc_get(RULES).await.unwrap().unwrap();
    let urgent = json!({ "urgent": [
        { "event": "evt.lander.landed" },
        { "event": "evt.roles.question", "when": { "priority": ["p2"] } },
    ]});
    let rev = rules.doc_update(RULES, urgent, orig.revision).await;
    let rev = rev.unwrap();

    fleet
        .landed("land-urgent", "demo", 51, "notifier", "rules")
        .await;
    let q2 = ask("p2", "Urgent p2");
    fleet.question("ask-urgent", "q-00000122", q2).await;
    for _ in 0..2 {
        fleet.attempts.recv().await.unwrap();
    }
    fleet.settled("land-urgent", "sent", "").await;
    fleet.settled("ask-urgent", "sent", "").await;

    // Remove those urgent rules before the tick runs.
    rules.doc_update(RULES, orig.value, rev).await.unwrap();

    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent.title,
        "Digest: 1 p2 question, 1 landed\n\
         Questions (p2):\n\
         - Nonurgent p2\n\
         Landed:\n\
         - demo#50 (notifier)"
    );
    fleet.settled("tick-digest-1", "sent", "").await;
}

/// An `evt.owner.answer` already in `EVT` drops the question before sending even when
/// `doc.owner.thread.<id>` is absent or still `open` (both on restart and in initial backlog).
#[tokio::test]
async fn an_answer_already_in_evt_drops_a_question_even_without_a_closed_thread_doc() {
    // 1. Downtime restart: answer published while stopped, thread doc still `open`, backoff
    // already elapsed so the sender wakes before the consumer processes the answer event.
    let mut fleet = Fleet::new(&[Some("down")]).await;
    fleet.thread_doc("q-00000131", "open").await;
    let up = fleet.start().await;
    let q1 = ask("p1", "Answered while down");
    fleet.question("ask-1", "q-00000131", q1).await;
    fleet.attempts.recv().await.unwrap();
    fleet.settled("ask-1", "unsent", "down").await;
    up.stop().await;

    fleet.answer("ans-1", "q-00000131").await;
    fleet.after(30);
    let _up = fleet.start().await;
    fleet.settled("ask-1", "dropped", "down").await;
    assert!(fleet.attempts.try_recv().is_err(), "never resent");

    // 2. First-delivery backlog: both ask and answer already in EVT, no thread document.
    let mut fleet = Fleet::new(&[]).await;
    let q2 = ask("p1", "Answered in backlog");
    fleet.question("ask-2", "q-00000132", q2).await;
    fleet.answer("ans-2", "q-00000132").await;
    let mut up = fleet.start().await;
    fleet.settled("ask-2", "dropped", "").await;
    assert_eq!(handled(&mut up, "ans-2").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err(), "never sent");
}

/// A `wakes` row for `evt.scheduler.tick` counts and wakes the deputy for both non-digest
/// and `digest` schedules.
#[tokio::test]
async fn a_wakes_row_for_scheduler_tick_counts_and_wakes_the_deputy() {
    let rows = json!([{ "event": "evt.scheduler.tick", "stage": "beside", "per_day": 10 }]);
    let fleet = Fleet::waking(rows, 0).await;
    let mut up = fleet.start().await;

    fleet.schedule_tick("tick-watch-1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-watch-1").await, Handled::Done);
    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);

    assert_eq!(fleet.counted("20261218", 2).await, [2, 2, 2]);
    let notes = fleet.noted(2).await;
    assert_eq!(notes.len(), 2);
}

/// Crash between creating `doc.notifier.item.<tick>` and recording `pending` in
/// `doc.notifier.digest`: an answer during downtime still drops the digest before send.
#[tokio::test]
async fn a_crash_before_pending_record_still_prunes_answered_p2_on_restart() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;

    let q = ask("p2", "Answered while pending unwritten");
    fleet.question("ask-1", "q-00000201", q).await;
    // Fail the `doc.notifier.digest` create right after `doc.notifier.item.<tick>` is written.
    fleet.bus.cut(digest::RECORD, 0);
    let seq1 = fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    stuck(&mut up, "tick-digest-1").await;
    up.stop().await;

    assert_eq!(fleet.cursor().await, None);
    let item = fleet.item("tick-digest-1").await.unwrap();
    assert_eq!(item["state"], "unsent");
    assert!(fleet.attempts.try_recv().is_err());

    // Answered during downtime with no `doc.owner.thread` document.
    fleet.answer("ans-1", "q-00000201").await;
    let _up = fleet.start().await;
    fleet.settled("tick-digest-1", "dropped", "").await;
    fleet
        .once(digest::RECORD, |v| {
            v["through"] == seq1 && v.get("pending").is_none()
        })
        .await;
    assert!(fleet.attempts.try_recv().is_err(), "never sent");
}

/// A later tick that reads an active `pending` right as the sender settles it is not stranded
/// in `deferred`; it loops and delivers its window immediately.
#[tokio::test]
async fn a_tick_arriving_as_pending_settles_is_not_stranded_in_deferred() {
    let mut fleet = Fleet::new(&[Some("HTTP 500")]).await;
    let mut up = fleet.start().await;

    let q = ask("p2", "First pending");
    fleet.question("ask-1", "q-00000211", q).await;
    let seq1 = fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-digest-1", "unsent", "HTTP 500").await;

    fleet
        .landed("land-1", "demo", 60, "notifier", "rules")
        .await;
    // Pause tick-2 inside `reconcile` after it reads `tick-digest-1` as still `unsent`.
    let gate = fleet.bus.gate("get:doc.notifier.item.tick-digest-1");
    let seq2 = fleet.schedule_tick("tick-digest-2", "digest", 2, 300).await;
    gate.reached().await;

    // Let tick-1 retry, settle, and drain an empty `deferred` slot while tick-2 is paused.
    fleet.after(30);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-digest-1", "sent", "").await;
    fleet
        .once(digest::RECORD, |v| {
            v["through"] == seq1 && v.get("pending").is_none()
        })
        .await;

    // Resume tick-2: `record_deferred` sees no pending and tick-2 delivers immediately.
    gate.open();
    assert_eq!(handled(&mut up, "tick-digest-2").await, Handled::Done);
    let second = fleet.attempts.recv().await.unwrap();
    let expected = "Digest: 1 landed\nLanded:\n- demo#60 (notifier)";
    assert_eq!(second.title, expected);
    fleet.settled("tick-digest-2", "sent", "").await;
    fleet
        .once(digest::RECORD, |v| {
            v["through"] == seq2 && v.get("pending").is_none() && v.get("deferred").is_none()
        })
        .await;
}

/// Concurrent drain of an empty deferred tick B by both sender and handler cannot clear a
/// newer pending tick C materialized by the handler.
#[tokio::test]
async fn a_stale_empty_deferred_drain_does_not_clear_a_newer_pending_digest() {
    let mut fleet = Fleet::new(&[Some("HTTP 500")]).await;
    let mut up = fleet.start().await;

    let q = ask("p2", "Pending A");
    fleet.question("ask-1", "q-00000251", q).await;
    fleet.schedule_tick("tick-a", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-a").await, Handled::Done);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-a", "unsent", "HTTP 500").await;

    // Empty deferred tick B arrives while A is pending.
    let seq_b = fleet.schedule_tick("tick-b", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-b").await, Handled::Done);

    // Gate A's settle write and the sender's subsequent empty-B advance write.
    let point = format!("put:{}", digest::RECORD);
    let (settle_a, sender_b) = (fleet.bus.gate(&point), fleet.bus.gate(&point));
    fleet.after(30);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-a", "sent", "").await;
    settle_a.reached().await;
    settle_a.open();
    sender_b.reached().await;

    // While sender's empty-B advance is paused, handler drains B and materializes C.
    fleet
        .landed("land-c", "demo", 99, "notifier", "rules")
        .await;
    let seq_c = fleet.schedule_tick("tick-c", "digest", 3, 300).await;
    assert_eq!(handled(&mut up, "tick-c").await, Handled::Done);
    let cur = fleet.cursor().await.unwrap();
    assert_eq!(cur["through"], seq_b);
    assert_eq!(cur["pending"]["item"], "tick-c");

    // Resume stale sender write for B: pending C stays intact and delivers cleanly.
    sender_b.open();
    let third = fleet.attempts.recv().await.unwrap();
    let expected = "Digest: 1 landed\nLanded:\n- demo#99 (notifier)";
    assert_eq!(third.title, expected);
    fleet.settled("tick-c", "sent", "").await;
    fleet
        .once(digest::RECORD, |v| {
            v["through"] == seq_c && v.get("pending").is_none()
        })
        .await;
}

/// If settling the cursor fails after pruning the last p2 question of a pending digest,
/// replaying the answer still settles the cursor and drains any deferred tick.
#[tokio::test]
async fn a_failed_settlement_during_answer_prune_retries_and_drains_deferred_tick() {
    let mut fleet = Fleet::new(&[Some("HTTP 500")]).await;
    let mut up = fleet.start().await;

    let q = ask("p2", "Pruned before cut");
    fleet.question("ask-1", "q-00000221", q).await;
    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-digest-1", "unsent", "HTTP 500").await;

    fleet
        .landed("land-1", "demo", 70, "notifier", "rules")
        .await;
    let seq2 = fleet.schedule_tick("tick-digest-2", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-2").await, Handled::Done);

    // Cut the next write to `doc.notifier.digest` so settlement fails after dropping item 1.
    fleet.bus.cut(digest::RECORD, 0);
    fleet.answer("ans-1", "q-00000221").await;
    stuck(&mut up, "ans-1").await;
    let item1 = fleet.item("tick-digest-1").await.unwrap();
    assert_eq!(item1["state"], "dropped");

    // On retry after backoff, settlement succeeds and drains deferred tick-digest-2.
    fleet.after(30);
    assert_eq!(handled(&mut up, "ans-1").await, Handled::Done);
    let second = fleet.attempts.recv().await.unwrap();
    let expected = "Digest: 1 landed\nLanded:\n- demo#70 (notifier)";
    assert_eq!(second.title, expected);
    fleet.settled("tick-digest-2", "sent", "").await;
    fleet
        .once(digest::RECORD, |v| {
            v["through"] == seq2 && v.get("pending").is_none() && v.get("deferred").is_none()
        })
        .await;
}

/// Races between the sender and answer pruning on a mixed digest neither send a stale
/// unpruned title nor record a pruned title when the channel already took the original one.
#[tokio::test]
async fn a_mixed_digest_race_between_sender_and_answer_prune_is_consistent() {
    // 1. Sender reads old mixed item, paused while answer handler writes pruned item.
    let mut fleet = Fleet::new(&[Some("HTTP 500")]).await;
    let mut up = fleet.start().await;
    let q1 = ask("p2", "Race prune");
    fleet.question("ask-1", "q-00000231", q1).await;
    fleet
        .landed("land-1", "demo", 80, "notifier", "rules")
        .await;
    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-digest-1", "unsent", "HTTP 500").await;

    let gate = fleet.bus.gate("get:doc.notifier.item.tick-digest-1");
    fleet.after(30);
    gate.reached().await;
    fleet.answer("ans-1", "q-00000231").await;
    assert_eq!(handled(&mut up, "ans-1").await, Handled::Done);
    gate.open();

    let retry = fleet.attempts.recv().await.unwrap();
    let expected = "Digest: 1 landed\nLanded:\n- demo#80 (notifier)";
    assert_eq!(retry.title, expected);
    assert_eq!(retry.priority, Priority::Normal);
    let item = fleet.settled("tick-digest-1", "sent", "").await;
    assert_eq!(item["title"], expected);

    // 2. Channel takes original mixed digest while answer handler prunes before `sent` write.
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let q2 = ask("p2", "In flight mix");
    fleet.question("ask-2", "q-00000232", q2).await;
    fleet
        .landed("land-2", "demo", 81, "notifier", "rules")
        .await;
    let gate = fleet.bus.gate("put:doc.notifier.item.tick-digest-1");
    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    let sent = fleet.attempts.recv().await.unwrap();
    assert!(sent.title.contains("In flight mix"), "{}", sent.title);
    gate.reached().await;
    fleet.answer("ans-2", "q-00000232").await;
    assert_eq!(handled(&mut up, "ans-2").await, Handled::Done);
    gate.open();
    let item = fleet.settled("tick-digest-1", "sent", "").await;
    assert_eq!(item["title"], sent.title);
    assert_eq!(item["priority"], "high");
}

/// An urgent non-digest `evt.scheduler.tick` does not advance `doc.notifier.digest` or skip
/// preceding undigested events.
#[tokio::test]
async fn an_urgent_non_digest_tick_does_not_advance_the_digest_cursor() {
    let mut fleet = Fleet::new(&[]).await;
    let rules = fleet.bus.connect("rules");
    let now = rules.doc_get(RULES).await.unwrap().unwrap();
    let urgent = json!({ "urgent": [{ "event": "evt.scheduler.tick" }] });
    rules.doc_update(RULES, urgent, now.revision).await.unwrap();
    let mut up = fleet.start().await;

    fleet
        .landed("land-1", "demo", 90, "notifier", "rules")
        .await;
    let q = ask("p2", "Not skipped by watch");
    fleet.question("ask-1", "q-00000241", q).await;
    fleet.schedule_tick("tick-watch-1", "watch", 1, 300).await;
    let watch = fleet.attempts.recv().await.unwrap();
    assert_eq!(watch.title, "tick watch #1");
    fleet.settled("tick-watch-1", "sent", "").await;
    assert_eq!(fleet.cursor().await, None);

    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent.title,
        "Digest: 1 p2 question, 1 landed\n\
         Questions (p2):\n\
         - Not skipped by watch\n\
         Landed:\n\
         - demo#90 (notifier)"
    );
    fleet.settled("tick-digest-1", "sent", "").await;
}

/// A `wakes` row at stage `instead` holds a digest for the deputy and sends the deputy's
/// message above it.
#[tokio::test]
async fn a_digest_tick_honors_instead_wakes_for_the_deputy() {
    let rows = json!([{
        "event": "evt.scheduler.tick",
        "stage": "instead",
        "per_day": 10,
        "minutes": 10,
    }]);
    let mut fleet = Fleet::waking(rows.clone(), 0).await;
    let mut up = fleet.start().await;

    fleet
        .landed("land-1", "demo", 95, "notifier", "rules")
        .await;
    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err(), "held for deputy");

    let note = fleet.noted(1).await[0].env.id.clone();
    let body = json!({ "type": "message", "note": note, "text": "All clear." });
    let about = About {
        ask: Some("c-00000095".into()),
        ..About::default()
    };
    let draft = Draft::new("evt.roles.question", body).id("dep-1");
    let draft = draft.about(about).from_seat("deputy", "deputy");
    let bridge = fleet.bus.connect("bridge.host-a");
    bridge.publish(draft).await.unwrap();
    assert_eq!(handled(&mut up, "dep-1").await, Handled::Done);

    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.said.as_deref(), Some("All clear."));
    let expected = "Digest: 1 landed\nLanded:\n- demo#95 (notifier)";
    assert_eq!(sent.title, expected);
    fleet.settled("tick-digest-1", "sent", "").await;

    // 2. Deferred tick B arriving while A is pending is also held for `instead` once A settles.
    let mut fleet = Fleet::waking(rows, 0).await;
    fleet.script.answers = Arc::new(Mutex::new([Some("HTTP 500")].into()));
    let mut up = fleet.start().await;

    let q = ask("p2", "Pending A");
    fleet.question("ask-a", "q-00000331", q).await;
    fleet.schedule_tick("tick-a", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-a").await, Handled::Done);
    let note_a = fleet.noted(1).await[0].env.id.clone();
    let body_a = json!({ "type": "message", "note": note_a, "text": "A clear." });
    let about_a = About {
        ask: Some("c-00000096".into()),
        ..About::default()
    };
    let draft = Draft::new("evt.roles.question", body_a).id("dep-a");
    let draft = draft.about(about_a).from_seat("deputy", "deputy");
    let bridge = fleet.bus.connect("bridge.host-a");
    bridge.publish(draft).await.unwrap();
    assert_eq!(handled(&mut up, "dep-a").await, Handled::Done);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-a", "unsent", "HTTP 500").await;

    fleet
        .landed("land-b", "demo", 96, "notifier", "rules")
        .await;
    fleet.schedule_tick("tick-b", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-b").await, Handled::Done);

    // A retries and settles 30s later, well before B's 10-minute `instead` deadline.
    // Gate item creation to prove `Waker::send` waits until the held item exists and is queued.
    let create_b = fleet.bus.gate("create:doc.notifier.item.tick-b");
    fleet.after(30);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-a", "sent", "").await;
    create_b.reached().await;
    fleet.check("wakes").await;
    assert_eq!(super::wakes::notes_of(&fleet.bus).len(), 1);
    create_b.open();
    let notes = fleet.noted(2).await;
    assert!(fleet.attempts.try_recv().is_err(), "deferred tick held");

    let note_b = notes[1].env.id.clone();
    let body_b = json!({ "type": "message", "note": note_b, "text": "Deferred clear." });
    let about_b = About {
        ask: Some("c-00000097".into()),
        ..About::default()
    };
    let draft = Draft::new("evt.roles.question", body_b).id("dep-b");
    let draft = draft.about(about_b).from_seat("deputy", "deputy");
    let bridge = fleet.bus.connect("bridge.host-a");
    bridge.publish(draft).await.unwrap();
    assert_eq!(handled(&mut up, "dep-b").await, Handled::Done);

    let sent_b = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent_b.said.as_deref(), Some("Deferred clear."));
    let expected = "Digest: 1 landed\nLanded:\n- demo#96 (notifier)";
    assert_eq!(sent_b.title, expected);
    fleet.settled("tick-b", "sent", "").await;
}

/// If a channel takes a p2-only digest, the answer handler drops it, and the sender's `sent`
/// write fails with a hub error, the sender preserves `Took` and records `sent` on retry.
#[tokio::test]
async fn a_taken_digest_still_records_sent_after_drop_and_hub_error() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;

    let q = ask("p2", "Taken before drop");
    fleet.question("ask-1", "q-00000301", q).await;
    let gate = fleet.bus.gate("put:doc.notifier.item.tick-digest-1");
    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    fleet.attempts.recv().await.unwrap();
    gate.reached().await;

    fleet.answer("ans-1", "q-00000301").await;
    assert_eq!(handled(&mut up, "ans-1").await, Handled::Done);
    let item = fleet.item("tick-digest-1").await.unwrap();
    assert_eq!(item["state"], "dropped");

    // Fail the sender's `sent` write once with a hub error after the concurrent drop.
    let failed = fleet.bus.gate("wrote:doc.notifier.item.tick-digest-1");
    fleet.bus.cut("doc.notifier.item.tick-digest-1", 0);
    gate.open();
    failed.reached().await;
    failed.open();
    fleet.check("delivery").await;
    fleet.after(30);
    fleet.settled("tick-digest-1", "sent", "").await;
    assert!(fleet.attempts.try_recv().is_err(), "never resent");
}

/// If `prepare_send` returns `Send` against an earlier scan while `prune_pending` persisted a
/// pruned mixed digest, the sender catches the revision change before calling the channel.
#[tokio::test]
async fn a_mixed_digest_rechecks_revision_after_answer_scan() {
    let mut fleet = Fleet::new(&[Some("HTTP 500")]).await;
    let mut up = fleet.start().await;

    let q = ask("p2", "Pruned after thread read");
    fleet.question("ask-1", "q-00000311", q).await;
    fleet
        .landed("land-1", "demo", 82, "notifier", "rules")
        .await;
    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-digest-1", "unsent", "HTTP 500").await;

    // Pause sender right after it reads `doc.owner.thread.q-00000311` as absent.
    let gate = fleet.bus.gate("get:doc.owner.thread.q-00000311");
    fleet.after(30);
    gate.reached().await;

    // Mark the thread answered and trigger `prune_pending` via an unrelated answer event so
    // `EVT` has no answer for `q-00000311` while `doc.notifier.item.tick-digest-1` is pruned.
    fleet.thread_doc("q-00000311", "answered").await;
    fleet.answer("ans-other", "q-99999999").await;
    assert_eq!(handled(&mut up, "ans-other").await, Handled::Done);
    gate.open();

    // Sender's `prepare_send` returns `Send`, then its revision check reloads the pruned item.
    let retry = fleet.attempts.recv().await.unwrap();
    let expected = "Digest: 1 landed\nLanded:\n- demo#82 (notifier)";
    assert_eq!(retry.title, expected);
    assert_eq!(retry.priority, Priority::Normal);
    fleet.settled("tick-digest-1", "sent", "").await;
}

/// A pre-upgrade unsent urgent `message` item that populated `asked` is NOT dropped when its
/// thread is answered (both while its event is in `EVT` and after its event has expired).
#[tokio::test]
async fn a_pre_upgrade_urgent_message_with_asked_is_not_dropped_when_thread_is_answered() {
    let mut fleet = Fleet::new(&[Some("down"), Some("down")]).await;
    let rules = fleet.bus.connect("rules");
    let now = rules.doc_get(RULES).await.unwrap().unwrap();
    let urgent = json!({ "urgent": [
        { "event": "evt.roles.question", "when": { "type": ["message"] } },
    ]});
    rules.doc_update(RULES, urgent, now.revision).await.unwrap();

    let up = fleet.start().await;
    let body = json!({ "type": "message", "text": "Outcome recorded." });
    fleet.question("msg-1", "q-00000321", body.clone()).await;
    fleet.question("msg-2", "q-00000322", body).await;
    for id in ["msg-1", "msg-2"] {
        fleet.attempts.recv().await.unwrap();
        fleet.settled(id, "unsent", "down").await;
    }
    up.stop().await;

    // Simulate pre-upgrade items that stored `asked` on `message` events.
    let hub = fleet.notifier();
    for (id, ask_id) in [("msg-1", "q-00000321"), ("msg-2", "q-00000322")] {
        let name = format!("doc.notifier.item.{id}");
        let mut doc = hub.doc_get(&name).await.unwrap().unwrap();
        doc.value["asked"] = json!({ "ask": ask_id, "seat": "seat-a" });
        hub.doc_update(&name, doc.value, doc.revision)
            .await
            .unwrap();
    }
    fleet.expired("msg-2");

    fleet.thread_doc("q-00000321", "answered").await;
    fleet.thread_doc("q-00000322", "answered").await;
    fleet.answer("ans-1", "q-00000321").await;
    fleet.answer("ans-2", "q-00000322").await;
    fleet.after(30);

    let mut up = fleet.start().await;
    for _ in 0..2 {
        let sent = fleet.attempts.recv().await.unwrap();
        assert_eq!(sent.title, "the fleet: a message to you: Outcome recorded.");
    }
    fleet.settled("msg-1", "sent", "").await;
    fleet.settled("msg-2", "sent", "").await;
    assert_eq!(handled(&mut up, "ans-2").await, Handled::Done);
}

/// A landing or override stored twice under the same event ID is counted once in a digest.
#[tokio::test]
async fn duplicate_landed_and_override_events_are_counted_once_in_digest() {
    let mut fleet = Fleet::new(&[]).await;
    let mut up = fleet.start().await;
    let now = utc_stamp(fleet.clock.now());
    let sha = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
    let prev = "1b2c3d4e5f60718293a4b5c6d7e8f90123456789";

    let landed = json!({
        "env": {
            "id": "dup-land-1",
            "kind": "evt.lander.landed",
            "v": 1,
            "time": now,
            "sender": "lander",
            "about": { "repo": "demo", "pr": 77, "head": sha },
        },
        "body": {
            "merge": { "merge_commit": sha, "resulting_main": sha, "previous_main": prev },
            "units": [{ "unit": "notifier", "platforms": ["linux-x86_64"] }],
            "mark": "rules",
        },
    });
    let bytes = serde_json::to_vec(&landed).unwrap();
    fleet.bus.inject("evt.lander.landed", bytes.clone());
    fleet.bus.inject("evt.lander.landed", bytes);

    let ov = json!({
        "env": {
            "id": "dup-ov-1",
            "kind": "evt.forge.override",
            "v": 1,
            "time": now,
            "sender": "forge",
        },
        "body": {
            "request": "req-dup",
            "by": "operator",
            "way": "skip",
            "item": { "id": "msg-dup" },
            "reason": "stuck",
            "outcome": "done",
        },
    });
    let bytes = serde_json::to_vec(&ov).unwrap();
    fleet.bus.inject("evt.forge.override", bytes.clone());
    fleet.bus.inject("evt.forge.override", bytes);

    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        sent.title,
        "Digest: 1 landed, 1 override\n\
         Landed:\n\
         - demo#77 (notifier)\n\
         Overrides:\n\
         - forge skip: 1"
    );
    fleet.settled("tick-digest-1", "sent", "").await;
}

/// Even if the final `doc_get` in `DigestSend::Send` snapshots the old revision right before
/// `prune_pending` persists the pruned mixed digest, the queue epoch makes the sender reload
/// before calling the channel.
#[tokio::test]
async fn a_mixed_digest_catches_prune_after_final_get_snapshot() {
    let mut fleet = Fleet::new(&[Some("HTTP 500")]).await;
    let mut up = fleet.start().await;

    let q = ask("p2", "Pruned after final get");
    fleet.question("ask-1", "q-00000341", q).await;
    fleet
        .landed("land-1", "demo", 83, "notifier", "rules")
        .await;
    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-digest-1", "unsent", "HTTP 500").await;

    let pt = "get:doc.notifier.item.tick-digest-1";
    let (first_get, final_get) = (fleet.bus.gate(pt), fleet.bus.gate(pt));
    fleet.after(30);
    first_get.reached().await;
    first_get.open();
    final_get.reached().await;

    fleet.answer("ans-1", "q-00000341").await;
    assert_eq!(handled(&mut up, "ans-1").await, Handled::Done);
    final_get.open();

    let retry = fleet.attempts.recv().await.unwrap();
    let expected = "Digest: 1 landed\nLanded:\n- demo#83 (notifier)";
    assert_eq!(retry.title, expected);
    assert_eq!(retry.priority, Priority::Normal);
    fleet.settled("tick-digest-1", "sent", "").await;
}

/// A transient hub error writing `doc.notifier.wakes` while materializing a deferred digest
/// retains the deferred tick and retries instead of releasing it without its `instead` hold.
#[tokio::test]
async fn a_deferred_digest_retains_work_when_wakes_write_fails() {
    let rows = json!([{
        "event": "evt.scheduler.tick",
        "stage": "instead",
        "per_day": 10,
        "minutes": 10,
    }]);
    let mut fleet = Fleet::waking(rows, 0).await;
    fleet.script.answers = Arc::new(Mutex::new([Some("HTTP 500")].into()));
    let mut up = fleet.start().await;

    let q = ask("p2", "Pending A");
    fleet.question("ask-a", "q-00000351", q).await;
    fleet.schedule_tick("tick-a", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-a").await, Handled::Done);
    let note_a = fleet.noted(1).await[0].env.id.clone();
    let body_a = json!({ "type": "message", "note": note_a, "text": "A clear." });
    let about_a = About {
        ask: Some("c-00000098".into()),
        ..About::default()
    };
    let draft = Draft::new("evt.roles.question", body_a).id("dep-a");
    let draft = draft.about(about_a).from_seat("deputy", "deputy");
    let bridge = fleet.bus.connect("bridge.host-a");
    bridge.publish(draft).await.unwrap();
    assert_eq!(handled(&mut up, "dep-a").await, Handled::Done);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-a", "unsent", "HTTP 500").await;

    fleet
        .landed("land-b", "demo", 97, "notifier", "rules")
        .await;
    fleet.schedule_tick("tick-b", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-b").await, Handled::Done);

    // Fail `doc.notifier.wakes` once when `drain_deferred` runs after A settles.
    let failed = fleet.bus.gate("wrote:doc.notifier.wakes");
    fleet.bus.cut("doc.notifier.wakes", 0);
    fleet.after(30);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-a", "sent", "").await;
    failed.reached().await;
    failed.open();
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err(), "not released early");
    let cur = fleet.cursor().await.unwrap();
    assert_eq!(cur["deferred"]["item"], "tick-b");

    // On retry, `waker.take` succeeds and B is held for the deputy.
    fleet.after(30);
    let notes = fleet.noted(2).await;
    assert!(fleet.attempts.try_recv().is_err(), "held after retry");
    let note_b = notes[1].env.id.clone();
    let body_b = json!({ "type": "message", "note": note_b, "text": "Retried wake." });
    let about_b = About {
        ask: Some("c-00000099".into()),
        ..About::default()
    };
    let draft = Draft::new("evt.roles.question", body_b).id("dep-b");
    let draft = draft.about(about_b).from_seat("deputy", "deputy");
    bridge.publish(draft).await.unwrap();
    assert_eq!(handled(&mut up, "dep-b").await, Handled::Done);

    let sent_b = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent_b.said.as_deref(), Some("Retried wake."));
    let expected = "Digest: 1 landed\nLanded:\n- demo#97 (notifier)";
    assert_eq!(sent_b.title, expected);
    fleet.settled("tick-b", "sent", "").await;
}

/// If creating or claiming a deferred `instead` digest fails after `waker.take`, `Waker`
/// waits for registration on retry before publishing `note.wake` so a timely deputy reply is
/// not consumed and lost.
#[tokio::test]
async fn a_deferred_digest_waits_for_item_creation_and_claim_before_waking_deputy() {
    let rows = json!([{
        "event": "evt.scheduler.tick",
        "stage": "instead",
        "per_day": 10,
        "minutes": 10,
    }]);

    // 1. Cut the first `doc_create` of `doc.notifier.item.tick-b`.
    let mut fleet = Fleet::waking(rows.clone(), 0).await;
    fleet.script.answers = Arc::new(Mutex::new([Some("HTTP 500")].into()));
    let mut up = fleet.start().await;

    let q = ask("p2", "Pending A");
    fleet.question("ask-a", "q-00000371", q).await;
    fleet.schedule_tick("tick-a", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-a").await, Handled::Done);
    let note_a = fleet.noted(1).await[0].env.id.clone();
    let body_a = json!({ "type": "message", "note": note_a, "text": "A clear." });
    let about_a = About {
        ask: Some("c-00000101".into()),
        ..About::default()
    };
    let draft = Draft::new("evt.roles.question", body_a).id("dep-a");
    let draft = draft.about(about_a).from_seat("deputy", "deputy");
    let bridge = fleet.bus.connect("bridge.host-a");
    bridge.publish(draft).await.unwrap();
    assert_eq!(handled(&mut up, "dep-a").await, Handled::Done);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-a", "unsent", "HTTP 500").await;

    fleet
        .landed("land-b", "demo", 98, "notifier", "rules")
        .await;
    fleet.schedule_tick("tick-b", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-b").await, Handled::Done);

    let create_b = fleet.bus.gate("create:doc.notifier.item.tick-b");
    fleet.bus.cut("doc.notifier.item.tick-b", 0);
    fleet.after(30);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-a", "sent", "").await;
    create_b.reached().await;
    create_b.open();
    fleet.check("delivery").await;
    fleet.check("wakes").await;
    assert!(fleet.item("tick-b").await.is_none());
    assert_eq!(super::wakes::notes_of(&fleet.bus).len(), 1);

    fleet.after(30);
    let notes = fleet.noted(2).await;
    assert!(fleet.attempts.try_recv().is_err(), "held after create");
    let note_b = notes[1].env.id.clone();
    let body_b = json!({ "type": "message", "note": note_b, "text": "After create retry." });
    let about_b = About {
        ask: Some("c-00000102".into()),
        ..About::default()
    };
    let draft = Draft::new("evt.roles.question", body_b).id("dep-b");
    let draft = draft.about(about_b).from_seat("deputy", "deputy");
    bridge.publish(draft).await.unwrap();
    assert_eq!(handled(&mut up, "dep-b").await, Handled::Done);

    let sent_b = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent_b.said.as_deref(), Some("After create retry."));
    let expected = "Digest: 1 landed\nLanded:\n- demo#98 (notifier)";
    assert_eq!(sent_b.title, expected);
    fleet.settled("tick-b", "sent", "").await;

    // 2. Cut `claim_pending` on `doc.notifier.digest` after `doc_create` succeeds.
    let mut fleet = Fleet::waking(rows, 0).await;
    fleet.script.answers = Arc::new(Mutex::new([Some("HTTP 500")].into()));
    let mut up = fleet.start().await;

    let q = ask("p2", "Pending A");
    fleet.question("ask-a", "q-00000372", q).await;
    fleet.schedule_tick("tick-a", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-a").await, Handled::Done);
    let note_a = fleet.noted(1).await[0].env.id.clone();
    let body_a = json!({ "type": "message", "note": note_a, "text": "A clear." });
    let about_a = About {
        ask: Some("c-00000103".into()),
        ..About::default()
    };
    let draft = Draft::new("evt.roles.question", body_a).id("dep-a");
    let draft = draft.about(about_a).from_seat("deputy", "deputy");
    let bridge = fleet.bus.connect("bridge.host-a");
    bridge.publish(draft).await.unwrap();
    assert_eq!(handled(&mut up, "dep-a").await, Handled::Done);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-a", "unsent", "HTTP 500").await;

    fleet
        .landed("land-b", "demo", 99, "notifier", "rules")
        .await;
    fleet.schedule_tick("tick-b", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-b").await, Handled::Done);

    let create_b = fleet.bus.gate("create:doc.notifier.item.tick-b");
    fleet.after(30);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("tick-a", "sent", "").await;
    create_b.reached().await;
    let claim_failed = fleet.bus.gate("wrote:doc.notifier.digest");
    fleet.bus.cut("doc.notifier.digest", 0);
    create_b.open();
    claim_failed.reached().await;
    claim_failed.open();
    fleet.check("delivery").await;
    fleet.check("wakes").await;
    assert!(fleet.item("tick-b").await.is_some());
    assert_eq!(super::wakes::notes_of(&fleet.bus).len(), 1);

    fleet.after(30);
    let notes = fleet.noted(2).await;
    assert!(fleet.attempts.try_recv().is_err(), "held after claim");
    let note_b = notes[1].env.id.clone();
    let body_b = json!({ "type": "message", "note": note_b, "text": "After claim retry." });
    let about_b = About {
        ask: Some("c-00000104".into()),
        ..About::default()
    };
    let draft = Draft::new("evt.roles.question", body_b).id("dep-b");
    let draft = draft.about(about_b).from_seat("deputy", "deputy");
    bridge.publish(draft).await.unwrap();
    assert_eq!(handled(&mut up, "dep-b").await, Handled::Done);

    let sent_b = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent_b.said.as_deref(), Some("After claim retry."));
    let expected = "Digest: 1 landed\nLanded:\n- demo#99 (notifier)";
    assert_eq!(sent_b.title, expected);
    fleet.settled("tick-b", "sent", "").await;
}

/// If the answer handler drops a standalone `ask` item while `Sender::one` is mid-check and
/// the scan misses the answer, the queue epoch forces a reload before channel dispatch.
#[tokio::test]
async fn a_standalone_ask_catches_drop_after_thread_check_before_dispatch() {
    let mut fleet = Fleet::new(&[Some("HTTP 500")]).await;
    let mut up = fleet.start().await;

    let q = ask("p1", "Dropped during thread check");
    fleet.question("ask-1", "q-00000361", q).await;
    assert_eq!(handled(&mut up, "ask-1").await, Handled::Done);
    fleet.attempts.recv().await.unwrap();
    fleet.settled("ask-1", "unsent", "HTTP 500").await;

    let gate = fleet.bus.gate("get:doc.owner.thread.q-00000361");
    fleet.after(30);
    gate.reached().await;

    fleet.answer("ans-1", "q-00000361").await;
    assert_eq!(handled(&mut up, "ans-1").await, Handled::Done);
    // Expire the answer event so `question_resolved`'s subsequent EVT scan returns `false`.
    fleet.expired("ans-1");

    let reload = fleet.bus.gate("get:doc.notifier.item.ask-1");
    gate.open();
    reload.reached().await;
    reload.open();
    fleet.check("delivery").await;
    assert!(fleet.attempts.try_recv().is_err(), "dropped ask not sent");
    fleet.settled("ask-1", "dropped", "HTTP 500").await;
}

/// A transient hub error writing `doc.notifier.wakes` on a fresh `instead` digest tick
/// propagates `Stuck` before creating the item so retry still holds the digest for the deputy.
#[tokio::test]
async fn a_fresh_instead_digest_retains_hold_when_wakes_write_fails() {
    let rows = json!([{
        "event": "evt.scheduler.tick",
        "stage": "instead",
        "per_day": 10,
        "minutes": 10,
    }]);
    let mut fleet = Fleet::waking(rows, 0).await;
    let mut up = fleet.start().await;

    fleet
        .landed("land-1", "demo", 100, "notifier", "rules")
        .await;
    fleet.bus.cut("doc.notifier.wakes", 0);
    fleet.schedule_tick("tick-digest-1", "digest", 1, 300).await;
    stuck(&mut up, "tick-digest-1").await;
    assert!(fleet.item("tick-digest-1").await.is_none());
    assert!(fleet.attempts.try_recv().is_err(), "not sent without hold");

    // On retry, `waker.take` succeeds and the digest waits for the deputy's message.
    fleet.after(30);
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    let notes = fleet.noted(1).await;
    assert!(fleet.attempts.try_recv().is_err(), "held after retry");
    let note = notes[0].env.id.clone();
    let body = json!({ "type": "message", "note": note, "text": "Fresh retry clear." });
    let about = About {
        ask: Some("c-00000105".into()),
        ..About::default()
    };
    let draft = Draft::new("evt.roles.question", body).id("dep-1");
    let draft = draft.about(about).from_seat("deputy", "deputy");
    let bridge = fleet.bus.connect("bridge.host-a");
    bridge.publish(draft).await.unwrap();
    assert_eq!(handled(&mut up, "dep-1").await, Handled::Done);

    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.said.as_deref(), Some("Fresh retry clear."));
    let expected = "Digest: 1 landed\nLanded:\n- demo#100 (notifier)";
    assert_eq!(sent.title, expected);
    fleet.settled("tick-digest-1", "sent", "").await;
}
