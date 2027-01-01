//! `evt.forge.refused.v1`: once for each refused Ready, before it is settled (#3611).
use super::taken::{ready, record};
use super::*;

const EVENT: &str = "evt.forge.refused";

/// The events of the refused Readies, each as the contract has it.
pub(super) fn events(bus: &MemoryHub) -> Vec<Message> {
    let stored = bus.stored().into_iter().filter(|m| m.subject == EVENT);
    let events = stored.map(|m| m.decode().unwrap()).collect::<Vec<_>>();
    if !events.is_empty() {
        let dir = contracts();
        for event in &events {
            let roots = [dir.path().to_owned()];
            let errors = contract::check(&roots, "evt.forge.refused.v1", &event.to_json());
            assert!(errors.is_empty(), "{errors:?}");
        }
    }
    events
}

fn unlabelled() -> Arc<StdMutex<Forge>> {
    let state = Arc::new(StdMutex::new(Forge::default()));
    state.lock().unwrap().issue["labels"] = json!([]);
    state
}

#[tokio::test(start_paused = true)]
async fn a_stop_between_the_event_and_the_settlement_gives_one_event() {
    const SAVED: &str = "doc.forge.refused.first";
    // Each write of a refusal that can fail, and none. The last to fail leaves an
    // event of which nothing here says that the hub has it.
    for (cut, stored) in [
        (Some((SAVED, 0)), 0),
        (Some((EVENT, 0)), 0),
        (Some((SAVED, 1)), 1),
        (None, 1),
    ] {
        let (bus, _) = MemoryHub::scripted();
        let state = unlabelled();
        let ingress = start(&bus, &state);
        let msg = ready(&ingress, "first", 12, BRANCH, "host-a");
        if let Some((name, after)) = cut {
            bus.cut(name, after);
        }
        let outcome = ready::handle(&ingress, ingress.hub.as_ref(), &msg).await;
        let case = format!("{cut:?}: {outcome:?}");
        // The Ready is tried again until the hub has taken all of it.
        assert_eq!(
            matches!(outcome, Handled::Stuck(_)),
            cut.is_some(),
            "{case}"
        );
        assert_eq!(events(&bus).len(), stored, "{case}");
        drop(ingress);

        let restarted = start(&bus, &state);
        let hub = restarted.hub.as_ref();
        for _ in 0..2 {
            let outcome = ready::handle(&restarted, hub, &msg).await;
            assert!(matches!(outcome, Handled::Refused(_)), "{case}");
        }
        assert_eq!(events(&bus).len(), 1, "{case}");
        let sent = bus.sent_calls();
        let sent = sent.iter().filter(|(subject, _)| subject == EVENT).count();
        // Not sent again: the hub knows a repeated id for a short time only.
        assert_eq!(sent, 1, "{case}");

        // Marked, so a repeat reads no stream.
        let saved = hub.doc_get(SAVED).await.unwrap().unwrap().value;
        assert_eq!(saved["sent"], true, "{case}");

        // It stays refused, also if the label is there now. A new Ready is taken.
        state.lock().unwrap().issue["labels"] = json!([{"name":"unit:demo"}]);
        let outcome = ready::handle(&restarted, hub, &msg).await;
        assert!(matches!(outcome, Handled::Refused(_)), "{case}");
        assert_eq!(state.lock().unwrap().posts, 0, "{case}");
        let new = ready(&restarted, "second", 12, BRANCH, "host-a");
        assert_eq!(ready::handle(&restarted, hub, &new).await, Handled::Done);
        assert_eq!(events(&bus).len(), 1, "{case}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_ready_with_no_readable_task_or_head_is_shown_and_not_published() {
    for case in ["head", "issue", "repo", "about", "text"] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let mut msg = ready(&ingress, "first", 12, BRANCH, "host-a");
        let about = msg.env.about.as_mut().unwrap();
        match case {
            "head" => about.head = None,
            "issue" => about.issue = None,
            "repo" => about.repo = Some("a repo".into()),
            "about" => msg.env.about = None,
            // No valid Ready, for which the contract has no cause.
            _ => msg.body["text"] = json!(""),
        }
        let hub = ingress.hub.as_ref();
        let outcome = ready::handle(&ingress, hub, &msg).await;
        assert!(matches!(outcome, Handled::Refused(_)), "{case}");
        assert!(bus.stored().is_empty(), "{case}");
        assert!(hub.doc_keys("doc.forge.refused.").await.unwrap().is_empty());
        let shown = ready::checks(&ingress, hub).await.pop().unwrap();
        assert!(shown.detail.contains(" refused 2"), "{}", shown.detail);
    }
}

#[tokio::test(start_paused = true)]
async fn a_ready_that_waits_for_the_forge_gives_no_event() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        unavailable: true,
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let hub = ingress.hub.as_ref();
    let msg = ready(&ingress, "first", 12, BRANCH, "host-a");
    // Handed to the queue.
    assert_eq!(ready::handle(&ingress, hub, &msg).await, Handled::Done);
    // Nor one whose worker's record is not readable.
    record(&bus, |doc| doc["bindings"] = json!("host-a")).await;
    assert!(matches!(apply(&ingress, &msg).await, Handled::Stuck(_)));
    assert!(events(&bus).is_empty());
    assert!(hub.doc_keys("doc.forge.refused.").await.unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn non_ready_and_schema_invalid_messages_publish_no_refusal_event() {
    for case in [
        "wrong kind",
        "wrong version",
        "non-object body",
        "empty branch",
        "numeric branch",
        "empty headline",
        "long headline",
        "newline headline",
        "control headline",
        "bad override",
        "authors not object",
        "authors bad repo",
        "authors zero issue",
        "authors bad family",
        "authors wrong task",
    ] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let mut msg = ready(&ingress, "first", 12, BRANCH, "host-a");
        match case {
            "wrong kind" => {
                msg.env.kind = "evt.other.event".into();
                msg.env.sender = "owner".into();
            }
            "wrong version" => {
                msg.env.v = 2;
                msg.env.sender = "owner".into();
            }
            "non-object body" => {
                msg.env.sender = "owner".into();
                msg.body = json!("Ready");
            }
            "empty branch" => msg.body["branch"] = json!(""),
            "numeric branch" => msg.body["branch"] = json!(123),
            "empty headline" => msg.body["headline"] = json!(""),
            "long headline" => msg.body["headline"] = json!("a".repeat(161)),
            "newline headline" => msg.body["headline"] = json!("line 1\nline 2"),
            "control headline" => msg.body["headline"] = json!("bad\u{0007}headline"),
            "bad override" => msg.body["override"] = json!("bad id!"),
            "authors not object" => msg.body["ready_authors"] = json!(123),
            "authors bad repo" => {
                msg.body["ready_authors"] =
                    json!({"task":{"repo":"bad repo","issue":12},"families":["claude"]});
            }
            "authors zero issue" => {
                msg.body["ready_authors"] =
                    json!({"task":{"repo":"demo","issue":0},"families":["claude"]});
            }
            "authors bad family" => {
                msg.body["ready_authors"] =
                    json!({"task":{"repo":"demo","issue":12},"families":["UPPER"]});
            }
            _ => {
                msg.env.sender = "owner".into();
                msg.body["ready_authors"] =
                    json!({"task":{"repo":"demo","issue":99},"families":["claude"]});
            }
        }
        let hub = ingress.hub.as_ref();
        let outcome = ready::handle(&ingress, hub, &msg).await;
        assert!(
            matches!(outcome, Handled::Refused(_)),
            "{case}: {outcome:?}"
        );
        assert!(bus.stored().is_empty(), "{case}");
        let keys = hub.doc_keys("doc.forge.refused.").await.unwrap();
        assert!(keys.is_empty(), "{case}");
    }
}

#[tokio::test(start_paused = true)]
async fn refusal_lines_redact_secrets_in_kv_event_and_health() {
    let home = ["/", "home"].concat();
    let token = "ghp_abcdefghijklmnop0123";
    for (case, leaked) in [
        ("invalid branch", "hunter2"),
        ("missing branch", token),
        ("label secret", "abc123"),
        ("label path", "someone"),
    ] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let mut msg = ready(&ingress, "secret", 12, BRANCH, "host-a");
        match case {
            "invalid branch" => {
                msg.body["branch"] = json!("https://user:hunter2@forge.example/b");
            }
            "missing branch" => {
                let mut f = state.lock().unwrap();
                f.task.branch = token;
                f.task_refs = Some((404, json!([])));
                msg.body["branch"] = json!(token);
            }
            "label secret" => {
                state.lock().unwrap().issue["labels"] = json!([{"name":"token=abc123"}]);
            }
            _ => {
                let path = format!("{home}/someone/work");
                state.lock().unwrap().issue["labels"] = json!([{"name":path}]);
            }
        }
        let hub = ingress.hub.as_ref();
        let Handled::Refused(why) = ready::handle(&ingress, hub, &msg).await else {
            panic!("not refused: {case}");
        };
        assert!(why.contains("[redacted]"), "{case}: {why}");
        assert!(!why.contains(leaked), "{case}: {why}");

        let saved = hub
            .doc_get("doc.forge.refused.secret")
            .await
            .unwrap()
            .unwrap()
            .value;
        let saved_line = saved["refusal"]["line"].as_str().unwrap();
        assert!(saved_line.contains("[redacted]"), "{case}: {saved_line}");
        assert!(!saved_line.contains(leaked), "{case}: {saved_line}");

        let published = events(&bus);
        assert_eq!(published.len(), 1, "{case}");
        let event_line = published[0].body["line"].as_str().unwrap();
        assert!(event_line.contains("[redacted]"), "{case}: {event_line}");
        assert!(!event_line.contains(leaked), "{case}: {event_line}");

        let detail = &ready::checks(&ingress, hub).await.pop().unwrap().detail;
        assert!(detail.contains("[redacted]"), "{case}: {detail}");
        assert!(!detail.contains(leaked), "{case}: {detail}");
    }
}

#[tokio::test(start_paused = true)]
async fn pre_upgrade_unredacted_refusals_are_masked_on_retry() {
    for (case, id, leaked) in [
        ("saved refusal", "legacy-doc", "abc123"),
        ("intent reason", "legacy-intent", "hunter2"),
    ] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let hub = ingress.hub.as_ref();
        if case == "saved refusal" {
            let doc = json!({
                "refusal": {
                    "cause": "no-scope",
                    "to": "operator",
                    "line": "no label (token=abc123)"
                },
                "sent": false
            });
            let key = format!("doc.forge.refused.{id}");
            hub.doc_create(&key, doc).await.unwrap();
        } else {
            let key = format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12)));
            let doc = json!({
                "repository": REPO,
                "issue": 12,
                "branch": BRANCH,
                "base": "main",
                "writer_id": 7,
                "marker": "m1",
                "unsent": true,
                "refused": [id],
                "reasons": {
                    id: {
                        "cause": "forge",
                        "to": "operator",
                        "line": "rejected with password=hunter2"
                    }
                },
                "pr": null
            });
            hub.doc_create(&key, doc).await.unwrap();
        }

        let msg = ready(&ingress, id, 12, BRANCH, "host-a");
        let Handled::Refused(why) = ready::handle(&ingress, hub, &msg).await else {
            panic!("not refused: {case}");
        };
        assert!(why.contains("[redacted]"), "{case}: {why}");
        assert!(!why.contains(leaked), "{case}: {why}");
        assert_eq!(state.lock().unwrap().posts, 0, "{case}");

        let key = format!("doc.forge.refused.{id}");
        let saved = hub.doc_get(&key).await.unwrap().unwrap().value;
        assert_eq!(saved["sent"], true, "{case}");
        let saved_line = saved["refusal"]["line"].as_str().unwrap();
        assert!(saved_line.contains("[redacted]"), "{case}: {saved_line}");
        assert!(!saved_line.contains(leaked), "{case}: {saved_line}");

        let published = events(&bus);
        assert_eq!(published.len(), 1, "{case}");
        let event_line = published[0].body["line"].as_str().unwrap();
        assert!(event_line.contains("[redacted]"), "{case}: {event_line}");
        assert!(!event_line.contains(leaked), "{case}: {event_line}");

        let detail = &ready::checks(&ingress, hub).await.pop().unwrap().detail;
        assert!(detail.contains("[redacted]"), "{case}: {detail}");
        assert!(!detail.contains(leaked), "{case}: {detail}");

        if case == "intent reason" {
            // A fresh Ready for the same task must not persist the old credential back.
            let fresh = ready(&ingress, "fresh-after-legacy", 12, BRANCH, "host-a");
            assert_eq!(ready::handle(&ingress, hub, &fresh).await, Handled::Done);
            assert_eq!(state.lock().unwrap().posts, 1);
            let key = format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12)));
            let binding = hub.doc_get(&key).await.unwrap().unwrap().value;
            let kept = binding["reasons"][id]["line"].as_str().unwrap();
            assert!(kept.contains("[redacted]"), "{kept}");
            assert!(!binding.to_string().contains(leaked), "{binding}");
        }
    }
}
