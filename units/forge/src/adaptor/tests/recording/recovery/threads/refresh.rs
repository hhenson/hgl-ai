use super::*;

fn human() -> String {
    json!([{"id":9, "user":{"login":"person"},"path":"lib.rs","position":1,
            "original_position":0,"body":"needs work"}])
    .to_string()
}

#[tokio::test(start_paused = true)]
async fn delayed_review_requires_a_verified_current_head() {
    let mut live = pr();
    live["head"]["sha"] = json!(B);
    for bad in [
        None,
        Some(json!({"state":"open","number":41,"head":{"sha":HEAD}})),
        Some(json!({"state":"open","number":40})),
    ] {
        let (bus, _) = MemoryHub::scripted();
        let script = Scripted::new(API)
            .ok(PR, &live.to_string())
            .ok(PR_ISSUE, r#"{"number":40,"pull_request":{}}"#)
            .page(LIST, ZERO, 1, None);
        let script = match bad {
            None => script.status(PR, 503),
            Some(row) => script.ok(PR, &row.to_string()),
        };
        let ingress = scripted(
            &bus,
            script
                .ok(PR, &live.to_string())
                .page(LIST, ONE, 1, None)
                .ok(COMMENTS, &human()),
        );
        read(&ingress, 40, None).await.unwrap();
        assert_eq!(
            delivery(&ingress, approval()).await,
            Err(StatusCode::BAD_GATEWAY)
        );
        assert_eq!(counts(&bus).len(), 1);
        delivery(&ingress, approval()).await.unwrap();
        let seen = counts(&bus)
            .into_iter()
            .map(|(h, b)| (h, b["blocking"].clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            seen,
            [
                (B.into(), json!(0)),
                (HEAD.into(), json!(1)),
                (B.into(), json!(1))
            ]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_deduplicated_hook_still_precedes_startup_thread_reads() {
    use crate::http::Reply;
    use std::sync::atomic::{AtomicBool, Ordering};
    let (bus, _) = MemoryHub::scripted();
    let visible = Arc::new(AtomicBool::new(true));
    let now = visible.clone();
    let script = Scripted::handler(API, move |req| {
        let path = req.url.strip_prefix(API).unwrap().trim_start_matches('/');
        let reply = match path {
            PR_ISSUE => Reply::new(200, r#"{"number":40,"pull_request":{}}"#),
            PR => Reply::new(200, pr().to_string()),
            LIST => Reply::new(
                200,
                if now.load(Ordering::SeqCst) {
                    ONE
                } else {
                    ZERO
                },
            )
            .with_header("x-total-count", "1"),
            COMMENTS => Reply::new(200, human()),
            _ => panic!("unexpected path {path}"),
        };
        Ok(reply)
    });
    let ingress = scripted(&bus, script);
    read(&ingress, 40, None).await.unwrap();
    let before = bus.stored().len();
    visible.store(false, Ordering::SeqCst);
    let key = record::key("alpha", 40);
    let guard = ingress.lock(&key).await;
    let hook = delivery(
        &ingress,
        signed(
            "pull_request_review_comment",
            json!({"action":"created","pull_request":pr(),"comment":{"id":9}}),
        ),
    );
    let startup = read(&ingress, 40, None);
    tokio::pin!(hook, startup);
    // Queue the hook first, then allow startup to do its unlocked reads.
    assert!(futures::poll!(&mut hook).is_pending());
    assert!(futures::poll!(&mut startup).is_pending());
    visible.store(true, Ordering::SeqCst);
    drop(guard);
    hook.await.unwrap();
    startup.await.unwrap();
    assert_eq!(bus.stored().len(), before);
    assert_eq!(counts(&bus)[0].1["blocking"], 1);
}

#[tokio::test(start_paused = true)]
async fn stale_or_unconfirmed_edits_cannot_clear_a_priority_finding() {
    let mut signed_row = serde_json::from_str::<Value>(&finding()).unwrap()[0].clone();
    signed_row["updated_at"] = json!(DATE);
    for (at, body) in [
        ("2026-12-17T17:00:00Z", "![P2 Badge](url)"),
        (DATE, "![P2 Badge](url)"),
        ("2026-12-17T17:00:00Z", "![P1 Badge](url)"),
    ] {
        let (bus, _) = MemoryHub::scripted();
        let mut stale = signed_row.clone();
        stale["updated_at"] = json!(at);
        stale["body"] = json!(body);
        let ingress = scripted(
            &bus,
            Scripted::new(API)
                .ok(PR, &pr().to_string())
                .page(LIST, ONE, 1, None)
                .ok(COMMENTS, &json!([stale]).to_string())
                .ok(COMMENTS, &json!([signed_row]).to_string()),
        );
        for _ in 0..2 {
            delivery(
                &ingress,
                signed(
                    "pull_request_review_comment",
                    json!({
                        "action":"edited","pull_request":pr(),"comment":signed_row
                    }),
                ),
            )
            .await
            .unwrap();
        }
        let rows = counts(&bus);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].1.get("blocking"), Some(&Value::Null));
        assert_eq!(rows[1].1["blocking"], 1);
    }
}

fn pr_issue_comment(action: &str, comment: &Value) -> Request {
    signed(
        "issue_comment",
        json!({"action":action,"issue":{"number":40},"is_pull":true,"comment":comment}),
    )
}

const INLINE: &str = "repos/Owner/alpha/issues/comments/9";

fn comment_edits(bus: &MemoryHub) -> Vec<String> {
    bus.stored()
        .into_iter()
        .filter(|s| s.subject == "evt.forge.comment")
        .map(|s| {
            let m = s.decode().unwrap();
            assert_eq!(m.body["kind"], "comment-edited");
            assert_eq!(m.body["comment"], 9);
            assert_eq!(m.env.about.unwrap().pr, Some(40));
            m.body["body"].as_str().unwrap().to_owned()
        })
        .collect()
}

/// The bot's finding 9 at `priority`, edited at 17:00:`second`.
fn badge(priority: &str, second: u32) -> Value {
    let mut row = serde_json::from_str::<Value>(&finding()).unwrap()[0].clone();
    row["body"] = json!(format!("![{priority} Badge](url)"));
    row["updated_at"] = json!(format!("2026-12-18T17:00:{second:02}Z"));
    row
}

// Forgejo 15 answers 204 with no body for a comment that is not a plain
// one, and sends an inline comment's edit as a PR issue comment.
#[tokio::test(start_paused = true)]
async fn an_inline_comment_edit_is_read_from_the_reviews_of_its_pr() {
    let (bus, _) = MemoryHub::scripted();
    let (high, low) = (badge("P1", 1), badge("P2", 2));
    let rows = |row: &Value| json!([row]).to_string();
    let ingress = scripted(
        &bus,
        Scripted::new(API)
            .ok(PR, &pr().to_string())
            .reply(INLINE, 204, "", None, None)
            .page(LIST, ONE, 1, None)
            // Each delivery resolves the comment, then counts the threads.
            .ok(COMMENTS, &rows(&high))
            .ok(COMMENTS, &rows(&high))
            .ok(COMMENTS, &rows(&low)),
    );
    for signed_row in [&high, &low, &high] {
        // The last delivery is late: the forge already has the later edit.
        delivery(&ingress, pr_issue_comment("edited", signed_row))
            .await
            .unwrap();
    }
    assert_eq!(
        comment_edits(&bus),
        ["![P1 Badge](url)", "![P2 Badge](url)"]
    );
    let blocking = counts(&bus)
        .into_iter()
        .map(|(_, body)| body["blocking"].clone())
        .collect::<Vec<_>>();
    assert_eq!(blocking, [json!(1), json!(0)]);
}

#[tokio::test(start_paused = true)]
async fn an_inline_edit_between_its_two_reads_leaves_the_count_unknown() {
    let (bus, _) = MemoryHub::scripted();
    let (high, low) = (badge("P1", 1), badge("P2", 2));
    let ingress = scripted(
        &bus,
        Scripted::new(API)
            .ok(PR, &pr().to_string())
            .reply(INLINE, 204, "", None, None)
            .page(LIST, ONE, 1, None)
            .ok(COMMENTS, &json!([high]).to_string())
            .ok(COMMENTS, &json!([low]).to_string()),
    );
    for _ in 0..2 {
        delivery(&ingress, pr_issue_comment("edited", &high))
            .await
            .unwrap();
    }
    let rows = counts(&bus);
    assert_eq!(rows[0].1.get("blocking"), Some(&Value::Null));
    assert_eq!(rows[1].1["blocking"], 0);
}

#[tokio::test(start_paused = true)]
async fn a_comment_in_neither_list_is_refused_for_retry() {
    let edited = badge("P1", 1);
    for (pull, comments) in [(true, "[]"), (false, ONE)] {
        let (bus, _) = MemoryHub::scripted();
        let ingress = scripted(
            &bus,
            Scripted::new(API)
                .ok(PR, &pr().to_string())
                .reply(INLINE, 204, "", None, None)
                .page(LIST, if pull { ZERO } else { ONE }, 1, None)
                .ok(COMMENTS, comments),
        );
        let hook = signed(
            "issue_comment",
            json!({"action":"edited","issue":{"number":40},"is_pull":pull,"comment":edited}),
        );
        assert_eq!(
            delivery(&ingress, hook).await,
            Err(StatusCode::BAD_GATEWAY),
            "{pull}"
        );
        assert!(bus.stored().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn pr_issue_comment_deletion_requires_absence_from_inline_rows() {
    let (bus, _) = MemoryHub::scripted();
    let ingress = scripted(
        &bus,
        Scripted::new(API)
            .ok(PR, &pr().to_string())
            .page(LIST, ONE, 1, None)
            .page(LIST, ZERO, 1, None)
            .ok(COMMENTS, &human()),
    );
    for _ in 0..2 {
        delivery(&ingress, pr_issue_comment("deleted", &json!({"id":9})))
            .await
            .unwrap();
    }
    let rows = counts(&bus);
    assert_eq!(rows[0].1.get("blocking"), Some(&Value::Null));
    assert_eq!(rows[1].1["blocking"], 0);
}

#[tokio::test(start_paused = true)]
async fn pr_issue_comment_outside_the_inline_list_preserves_the_count() {
    let (bus, _) = MemoryHub::scripted();
    let comment = json!({"id":11,"body":"discussion","updated_at":DATE});
    let ingress = scripted(
        &bus,
        Scripted::new(API)
            .ok(PR, &pr().to_string())
            .ok("repos/Owner/alpha/issues/comments/11", &comment.to_string())
            .page(LIST, ONE, 1, None)
            .ok(COMMENTS, &human()),
    );
    for action in ["edited", "deleted"] {
        delivery(&ingress, pr_issue_comment(action, &comment))
            .await
            .unwrap();
        assert_eq!(counts(&bus).last().unwrap().1["blocking"], 1);
    }
}

#[tokio::test(start_paused = true)]
async fn omitted_bot_verdict_still_needs_a_matching_review() {
    let (bus, _) = MemoryHub::scripted();
    let mut row =
        json!({"id":10,"state":"COMMENT","user":{"id":8},"comments_count":0,"commit_id":B});
    let script =
        Scripted::new(API)
            .ok(PR, &pr().to_string())
            .page(LIST, &json!([row]).to_string(), 1, None);
    row["commit_id"] = json!(HEAD);
    let ingress = scripted(&bus, script.page(LIST, &json!([row]).to_string(), 1, None));
    for _ in 0..2 {
        delivery(
            &ingress,
            signed(
                "pull_request_comment",
                json!({"action":"reviewed",
            "pull_request":pr(),"sender":{"id":8,"login":"advisory"},
            "review":{"type":"pull_request_review_comment","commit_id":HEAD}}),
            ),
        )
        .await
        .unwrap();
    }
    assert_eq!(
        counts(&bus),
        [
            (
                HEAD.into(),
                json!({"kind":"review-threads","blocking":null})
            ),
            (HEAD.into(), json!({"kind":"review-threads","blocking":0})),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn idless_review_requires_consistent_visible_evidence() {
    for empty in [true, false] {
        let (bus, _) = MemoryHub::scripted();
        let mut row = json!({"id":10,"state":"APPROVED","user":{"id":8},
            "comments_count":1,"commit_id":HEAD});
        let page_zero = if empty { json!([]) } else { json!([row]) };
        row["comments_count"] = json!(0);
        let listing = if empty { json!([]) } else { json!([row]) };
        let ingress = scripted(
            &bus,
            Scripted::new(API)
                .ok(PR, &pr().to_string())
                .ok(&format!("{PR}/reviews?page=0"), &page_zero.to_string())
                .page(LIST, &listing.to_string(), usize::from(!empty), None)
                .ok(&format!("{PR}/reviews?page=0"), &json!([row]).to_string())
                .page(LIST, &json!([row]).to_string(), 1, None),
        );
        let signal = || {
            signed(
                "pull_request_approved",
                json!({"action":"reviewed",
            "pull_request":pr(),"sender":{"id":8},"review":{"type":"pull_request_review_approved"}}),
            )
        };
        delivery(&ingress, signal()).await.unwrap();
        let rows = counts(&bus);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].1["kind"],
            if empty { "review-threads" } else { "review" }
        );
        assert_eq!(rows[0].1.get("blocking"), Some(&Value::Null));
        delivery(&ingress, signal()).await.unwrap();
        assert_eq!(counts(&bus)[1].1["blocking"], 0);
    }
}
