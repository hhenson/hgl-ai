//! The scheduled digest on `evt.scheduler.tick`, and dropping already-answered questions,
//! on scripted time with no sleeps.

use super::*;
use hgl_ai_kit::{Clock as _, clock::utc_stamp};
use hgl_ai_notifier::{digest, schema};

impl Fleet {
    async fn tick(&self, id: &str, schedule: &str, seq: u64, not_after_s: i64) -> u64 {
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
    fleet.tick("tick-watch-1", "watch", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-watch-1").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // Scheduled digest tick delivers one combined digest.
    let tick_seq = fleet.tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.priority, Priority::High);
    assert_eq!(sent.link, "https://console.example/questions");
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
    let tick2_seq = fleet.tick("tick-digest-2", "digest", 2, 300).await;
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

    let seq1 = fleet.tick("tick-digest-1", "digest", 1, 300).await;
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
    let seq2 = fleet.tick("tick-digest-2", "digest", 2, 300).await;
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

/// Restart before delivery keeps the cursor unadvanced and retries once; restart after
/// delivery reconciles the cursor and never duplicates the digest.
#[tokio::test]
async fn a_restart_before_or_after_digest_delivery_neither_loses_nor_duplicates() {
    // 1. Restart BEFORE delivery settles (channel down).
    let mut fleet = Fleet::new(&[Some("HTTP 500")]).await;
    let mut up = fleet.start().await;
    let q = ask("p2", "Survives restart");
    fleet.question("ask-1", "q-00000021", q).await;
    let seq1 = fleet.tick("tick-digest-1", "digest", 1, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-1").await, Handled::Done);
    let first_attempt = fleet.attempts.recv().await.unwrap();
    assert_eq!(first_attempt.title, "p2 question: Survives restart");
    assert_eq!(first_attempt.priority, Priority::High);
    assert_eq!(first_attempt.link, "https://console.example/t/q-00000021");
    fleet.settled("tick-digest-1", "unsent", "HTTP 500").await;

    // Cursor `through` must NOT advance before delivery settles!
    assert_eq!(
        fleet.cursor().await,
        Some(json!({
            "through": 0,
            "pending": { "item": "tick-digest-1", "through": seq1 },
        }))
    );

    // Restart while still unsent.
    up.stop().await;
    let mut up = fleet.start().await;
    assert!(fleet.attempts.try_recv().is_err(), "keeps backoff");

    // A second tick while the first is still unsent does not overwrite or duplicate it.
    fleet
        .landed("land-after", "demo", 9, "notifier", "rules")
        .await;
    fleet.tick("tick-digest-2", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-digest-2").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());

    // Backoff expires: first digest delivers and advances cursor to `seq1`.
    fleet.after(30);
    let retry = fleet.attempts.recv().await.unwrap();
    assert_eq!(retry, first_attempt);
    fleet.settled("tick-digest-1", "sent", "").await;
    fleet
        .once(digest::RECORD, |v| {
            v["through"] == seq1 && v.get("pending").is_none()
        })
        .await;

    // 2. Crash AFTER `item` is written `sent` and BEFORE `doc.notifier.digest` is updated.
    let point = format!("put:{}", digest::RECORD);
    let (pending_gate, settle_gate) = (fleet.bus.gate(&point), fleet.bus.gate(&point));
    let seq3 = fleet.tick("tick-digest-3", "digest", 3, 300).await;
    // The first `put:doc.notifier.digest` records `pending`; open it so delivery starts.
    pending_gate.reached().await;
    pending_gate.open();
    assert_eq!(handled(&mut up, "tick-digest-3").await, Handled::Done);
    let third = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        third.title,
        "Digest: 1 landed\nLanded:\n- demo#9 (notifier)"
    );
    fleet.settled("tick-digest-3", "sent", "").await;
    settle_gate.reached().await;
    // Kill before cursor advances!
    up.stop().await;
    settle_gate.open();
    assert_eq!(
        fleet.cursor().await,
        Some(json!({
            "through": seq1,
            "pending": { "item": "tick-digest-3", "through": seq3 },
        }))
    );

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
    fleet.tick("tick-stale", "digest", 1, -1).await;
    assert_eq!(handled(&mut up, "tick-stale").await, Handled::Done);
    assert!(fleet.attempts.try_recv().is_err());
    assert_eq!(fleet.cursor().await, None);

    fleet.tick("tick-fresh", "digest", 2, 300).await;
    assert_eq!(handled(&mut up, "tick-fresh").await, Handled::Done);
    let sent = fleet.attempts.recv().await.unwrap();
    assert_eq!(sent.title, "p2 question: Not lost");
    fleet.settled("tick-fresh", "sent", "").await;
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
