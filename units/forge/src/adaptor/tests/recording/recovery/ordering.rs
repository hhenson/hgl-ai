use super::*;
use hgl_ai_kit::{Answer, Draft};

#[tokio::test(start_paused = true)]
async fn committed_override_finishes_before_the_kit_caches_its_outcome() {
    let (bus, _) = MemoryHub::scripted();
    bus.only("req.forge.override", &["operator"]);
    let script = Arc::new(Scripted::new(API).ok(ISSUE, &issue(12).to_string()));
    let hub = Arc::new(bus.connect(ROLE));
    let ingress = fixture(hub.clone(), provider(script.clone()));
    let now = hub.clock().now();
    let running = Service::new(ROLE, "test", hub)
        .boot(now, None)
        .started(now)
        .ways(&["read"])
        .start(read::Reader(ingress))
        .await
        .unwrap();
    bus.cut("evt.forge.issue", 1);
    let operator = bus.connect("operator");
    let ask = Draft::new(
        "req.forge.override",
        json!({"way":"read","item":{"repo":"alpha","number":12},"reason":"missing update"}),
    )
    .id("read-one");
    for _ in 0..2 {
        let Answer::Reply(reply) = operator
            .request(ask.clone(), now + chrono::Duration::minutes(1))
            .await
            .unwrap()
        else {
            panic!("missing reply")
        };
        assert_eq!(reply.body["state"], "done", "{:?}", reply.body);
    }
    running.stop().await.unwrap();
    let events = bus
        .stored()
        .into_iter()
        .filter(|s| matches!(s.subject.as_str(), "evt.forge.issue" | "evt.forge.override"))
        .map(|s| s.decode().unwrap().body)
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["kind"], "issue-opened");
    assert_eq!(events[1]["labels"], json!([1, 8]));
    assert_eq!(events[2]["outcome"], "done");
    assert_eq!(script.calls(), [ISSUE]);
}

#[tokio::test(start_paused = true)]
async fn delayed_comment_cannot_revert_an_edit_or_resurrect_a_deletion() {
    for pull in [true, false] {
        let (bus, _) = MemoryHub::scripted();
        let comment = |action: &str| {
            signed(
                "issue_comment",
                json!({
                    "action":action, "issue":issue(12), "is_pull":pull, "comment":{"id":4,"body":"original"}
                }),
            )
        };
        let ingress = scripted(
            &bus,
            Scripted::new(API).ok(
                "repos/Owner/alpha/issues/comments/4",
                &json!({"id":4,"body":"current","updated_at":DATE}).to_string(),
            ),
        );

        delivery(&ingress, comment("edited")).await.unwrap();
        assert_eq!(bus.stored()[0].decode().unwrap().body["body"], "current");
        let restart = scripted(&bus, Scripted::new(API));

        for action in ["created", "deleted", "created", "edited", "deleted"] {
            delivery(&restart, comment(action)).await.unwrap();
        }
        assert_eq!(bus.stored().len(), 2);
        assert_eq!(
            bus.stored()[1].decode().unwrap().body["kind"],
            "comment-deleted"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn closed_items_still_publish_edits_and_labels() {
    for (header, path, key, mut row, kind) in [
        ("issues", ISSUE, "issue", issue(12), "issue"),
        ("pull_request", PR, "pull_request", pr(), "pull-request"),
    ] {
        let (bus, _) = MemoryHub::scripted();
        row["state"] = json!("closed");
        row["closed_at"] = json!(DATE);
        row["title"] = json!("corrected");
        row["body"] = json!("updated");
        row["base"] = json!({"ref":"main"});
        row["labels"] = json!([{"id":2,"name":"done"}]);
        let ingress = scripted(&bus, Scripted::new(API).ok(path, &row.to_string()));
        for action in ["edited", "label_updated"] {
            let mut payload = json!({"action":action});
            payload[key] = json!({"number":row["number"]});
            delivery(&ingress, signed(header, payload)).await.unwrap();
        }
        let events = bus.stored();
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0].decode().unwrap().body["kind"],
            format!("{kind}-edited")
        );
        let labels = events[1].decode().unwrap();
        assert_eq!(labels.body["kind"], format!("{kind}-labelled"));
        assert_eq!(labels.body["names"], json!(["done"]));
    }
}

#[tokio::test(start_paused = true)]
async fn changing_listing_restarts_at_page_one_before_reading_any_items() {
    let (bus, _) = MemoryHub::scripted();
    let next = format!("{OPEN}&page=2");
    let script = Arc::new(
        Scripted::new(API)
            .page(OPEN, r#"[{"number":11}]"#, 2, None)
            .page(&next, "[]", 1, None)
            .page(OPEN, r#"[{"number":12}]"#, 1, None)
            .ok(ISSUE, &issue(12).to_string()),
    );
    let ingress = fixture(Arc::new(bus.connect(ROLE)), provider(script.clone()));
    ingress.reconcile().await.unwrap();
    assert_eq!(script.calls(), [OPEN, &next, OPEN, ISSUE]);
    assert_eq!(bus.stored().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn timeline_push_and_same_second_return_to_previous_head_survive_replay() {
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let local = |head: &str| {
        let mut row = pr();
        row["head"] = json!({"sha":head,"repo":{"full_name":"Owner/alpha"}});
        row["user"] = json!({"id":1});
        row["mergeable"] = json!(true);
        row
    };
    let sync = || {
        signed(
            "pull_request",
            json!({
                "action":"synchronized","sender":{"id":2},"pull_request":local(B)
            }),
        )
    };
    let push = json!({"is_force_push":false,"commit_ids":[B]});
    let timeline = json!([{"id":17,"type":"pull_push","user":{"id":2},"created_at":DATE,"body":push.to_string()}]);
    for delayed in [false, true] {
        let (bus, _) = MemoryHub::scripted();
        let current = if delayed { HEAD } else { B };
        let script = Scripted::new(API)
            .ok(PR_ISSUE, r#"{"number":40,"pull_request":{}}"#)
            .ok(PR, &local(HEAD).to_string())
            .ok(PR, &local(current).to_string())
            .ok(PR, &local(current).to_string())
            .ok(PR, &local(HEAD).to_string())
            .ok(
                "repos/Owner/alpha/issues/40/timeline?page=0",
                &timeline.to_string(),
            );
        let ingress = scripted(&bus, script);
        read(&ingress, 40, None).await.unwrap();
        if delayed {
            // A stop between the signed push and current snapshot must
            // leave both in the same committed batch.
            bus.cut("evt.forge.pr", 1);
            assert_eq!(
                delivery(&ingress, sync()).await,
                Err(StatusCode::SERVICE_UNAVAILABLE)
            );
            record::resume(ingress.hub.as_ref(), &record::key("alpha", 40))
                .await
                .unwrap();
        } else {
            delivery(&ingress, sync()).await.unwrap();
            // The same head was already recorded by the push.
            read(&ingress, 40, None).await.unwrap();
            read(&ingress, 40, None).await.unwrap();
        }
        delivery(&ingress, sync()).await.unwrap();
        read(&ingress, 40, None).await.unwrap();
        let events = bus
            .stored()
            .into_iter()
            .map(|s| s.decode().unwrap())
            .filter(|m| m.body["kind"] != "pull-request-labelled")
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 3);
        assert_eq!(events[1].body["push"], 17);
        assert_eq!(events[1].body.get("mergeable").is_some(), !delayed);
        assert_eq!(events[2].body["mergeable"], true);
        assert_ne!(events[0].env.id, events[2].env.id);
        let heads = events
            .iter()
            .map(|m| m.env.about.as_ref().unwrap().head.as_deref().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(heads, [HEAD, B, HEAD]);
    }
}

#[tokio::test(start_paused = true)]
async fn escaped_text_keeps_the_longest_wire_prefix_and_original_byte_length() {
    let (bus, _) = MemoryHub::scripted();
    let original = format!(
        "{}{}",
        "\u{1}".repeat(170_000),
        "é\t\"\\\u{1}".repeat(18_000)
    );
    let mut row = issue(12);
    row["body"] = json!(&original);
    let ingress = scripted(
        &bus,
        Scripted::new(API).ok(ISSUE, &row.to_string()).ok(
            "repos/Owner/alpha/issues/comments/4",
            &json!({"id":4,"body":original}).to_string(),
        ),
    );
    for (header, payload) in [
        ("issues", json!({"action":"opened","issue":issue(12)})),
        (
            "issue_comment",
            json!({"action":"created","issue":issue(12),"comment":{"id":4}}),
        ),
        (
            "pull_request_approved",
            json!({"action":"reviewed","pull_request":pr(),"sender":{"id":2},
            "review":{"id":8,"type":"pull_request_review_approved","commit_id":HEAD,"content":original}}),
        ),
    ] {
        delivery(&ingress, signed(header, payload)).await.unwrap();
    }
    assert_eq!(bus.stored().len(), 3);
    for event in bus.stored() {
        let mut message = event.decode().unwrap();
        let errors = contract::check(
            &roots(),
            &format!("{}.v1", message.env.kind),
            &message.to_json(),
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(message.body["cut"], original.len());
        let prefix = message.body["body"].as_str().unwrap();
        assert!(!prefix.is_empty() && original.starts_with(prefix));
        assert!(event.bytes.len() <= MAX_MESSAGE_BYTES);
        let next = original[prefix.len()..].chars().next().unwrap();
        message.body["body"] = json!(format!("{prefix}{next}"));
        assert!(message.encode().len() > MAX_MESSAGE_BYTES);
    }
}
