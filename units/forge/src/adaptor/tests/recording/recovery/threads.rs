use super::*;

mod evidence;
mod refresh;

const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const LIST: &str = "repos/Owner/alpha/pulls/40/reviews?limit=50";
const COMMENTS: &str = "repos/Owner/alpha/pulls/40/reviews/10/comments";
const ONE: &str = r#"[{"id":10,"comments_count":1}]"#;
const ZERO: &str = r#"[{"id":10,"comments_count":0}]"#;

fn finding() -> String {
    json!([{"id":9,"user":{"login":"advisory","is_bot":true},"body":"![P1 Badge](url)",
        "original_commit_id":HEAD,"commit_id":B,"path":"src/lib.rs","position":2,"original_position":0}]).to_string()
}

fn approval() -> Request {
    signed(
        "pull_request_approved",
        json!({"action":"reviewed","pull_request":pr(),"sender":{"id":8},
        "review":{"type":"pull_request_review_approved","commit_id":HEAD,"id":10}}),
    )
}

fn counts(bus: &MemoryHub) -> Vec<(String, Value)> {
    bus.stored()
        .into_iter()
        .filter(|s| s.subject == "evt.forge.review")
        .map(|s| {
            let message = s.decode().unwrap();
            let about = message.env.about.unwrap();
            assert_eq!(about.pr, Some(40));
            assert_eq!(about.repo.as_deref(), Some("alpha"));
            (about.head.unwrap(), message.body)
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn bot_findings_block_the_review_head_even_when_forgejo_blames_an_earlier_commit() {
    let mut current = pr();
    current["head"]["sha"] = json!(B);
    let bot = json!({"id":3,"login":"advisory","is_bot":true});
    let reviews = json!([{"id":10,"user":bot,"state":"COMMENT","commit_id":B,"comments_count":1}]);
    for priority in ["P0", "P1"] {
        let (bus, _) = MemoryHub::scripted();
        // Forgejo 15 blames a.rs on the first commit. The bot reviewed the second.
        let comments = json!([{"id":9,"user":bot,"body":format!("![{priority} Badge](url)"),
            "path":"a.rs","position":2,"original_position":0,
            "original_commit_id":"","commit_id":HEAD}]);
        let ingress = scripted(
            &bus,
            Scripted::new(API)
                .ok(PR, &current.to_string())
                .page(LIST, &reviews.to_string(), 1, None)
                .ok(COMMENTS, &comments.to_string()),
        );
        let payload = json!({"action":"reviewed","pull_request":current,"sender":bot,
            "review":{"type":"pull_request_review_comment","id":10,"commit_id":B}});
        delivery(&ingress, signed("pull_request_comment", payload))
            .await
            .unwrap();
        assert_eq!(
            counts(&bus),
            [(B.into(), json!({"kind":"review-threads","blocking":1}))]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn delayed_review_and_current_head_recover_together_without_rereading() {
    let (bus, _) = MemoryHub::scripted();
    let mut current = pr();
    current["head"]["sha"] = json!(B);
    let ingress = scripted(
        &bus,
        Scripted::new(API)
            .ok(PR, &current.to_string())
            .page(LIST, ONE, 1, None)
            .ok(COMMENTS, &finding()),
    );
    bus.cut("evt.forge.review", 1);
    assert_eq!(
        delivery(&ingress, approval()).await,
        Err(StatusCode::SERVICE_UNAVAILABLE)
    );
    drop(ingress);
    let restarted = scripted(&bus, Scripted::new(API).page(OPEN, "[]", 0, None));
    restarted.reconcile().await.unwrap();
    restarted.reconcile().await.unwrap();
    let rows = counts(&bus);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, HEAD);
    assert_eq!(rows[0].1["review"], 10);
    assert_eq!(rows[0].1["blocking"], 1);
    assert_eq!(
        rows[1],
        (B.into(), json!({"kind":"review-threads","blocking":0}))
    );
}

#[tokio::test(start_paused = true)]
async fn review_replay_refreshes_incomplete_counts_and_thread_hooks_follow_changes() {
    let (bus, _) = MemoryHub::scripted();
    let ingress = scripted(
        &bus,
        Scripted::new(API)
            .ok(PR, &pr().to_string())
            .page(LIST, "[]", 0, None)
            .page(LIST, ONE, 1, None)
            .page(LIST, ONE, 1, None)
            .page(LIST, ONE, 1, None)
            .page(LIST, ZERO, 1, None)
            .page(LIST, ONE, 1, None)
            .ok(COMMENTS, &finding())
            .ok(COMMENTS, &finding())
            .ok(COMMENTS, "[]")
            .ok(COMMENTS, &finding()),
    );
    for _ in 0..3 {
        delivery(&ingress, approval()).await.unwrap();
    }
    for action in ["edited", "deleted", "created"] {
        let payload = json!({"action":action,"pull_request":pr(),"comment":{"id":9}});
        delivery(&ingress, signed("pull_request_review_comment", payload))
            .await
            .unwrap();
    }
    let rows = counts(&bus);
    assert_eq!(rows[0].1["review"], 10);
    assert_eq!(rows[0].1.get("blocking"), Some(&Value::Null));
    let values = rows[1..]
        .iter()
        .map(|(head, body)| {
            assert_eq!(head, HEAD);
            assert_eq!(body["kind"], "review-threads");
            body["blocking"].clone()
        })
        .collect::<Vec<_>>();
    assert_eq!(values, [json!(1), Value::Null, json!(0), json!(1)]);
    let ids = bus
        .stored()
        .into_iter()
        .map(|s| s.decode().unwrap().env.id)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(ids.len(), rows.len());
}

#[tokio::test(start_paused = true)]
async fn a_missing_inline_comment_cannot_clear_the_gate_and_bot_reviews_refresh_it() {
    let (bus, _) = MemoryHub::scripted();
    let ingress = scripted(
        &bus,
        Scripted::new(API)
            .ok(PR, &pr().to_string())
            .page(LIST, ZERO, 1, None)
            .page(LIST, ONE, 1, None)
            .page(LIST, ZERO, 1, None)
            .ok(COMMENTS, &finding()),
    );
    delivery(
        &ingress,
        signed(
            "pull_request_comment",
            json!({
                "action":"created","issue":{"number":40},"comment":{"id":9}
            }),
        ),
    )
    .await
    .unwrap();
    delivery(
        &ingress,
        signed(
            "pull_request_comment",
            json!({
                "action":"reviewed","pull_request":pr(),"sender":{"id":3,"login":"advisory"},
                "review":{"type":"pull_request_review_comment","id":10}
            }),
        ),
    )
    .await
    .unwrap();
    delivery(
        &ingress,
        signed(
            "issue_comment",
            json!({
                "action":"deleted","issue":{"number":40},"is_pull":true,"comment":{"id":11}
            }),
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        counts(&bus),
        [
            (
                HEAD.into(),
                json!({"kind":"review-threads","blocking":null})
            ),
            (HEAD.into(), json!({"kind":"review-threads","blocking":1})),
            (HEAD.into(), json!({"kind":"review-threads","blocking":0})),
        ]
    );
    assert_eq!(
        bus.stored()[2].decode().unwrap().body["kind"],
        "comment-deleted"
    );
}

#[tokio::test(start_paused = true)]
async fn catch_up_and_explicit_reads_refresh_counts_even_without_a_new_review() {
    let (bus, _) = MemoryHub::scripted();
    let mut next = pr();
    next["head"]["sha"] = json!(B);
    let ingress = scripted(
        &bus,
        Scripted::new(API)
            .page(OPEN, r#"[{"number":40}]"#, 1, None)
            .ok(PR_ISSUE, r#"{"number":40,"pull_request":{}}"#)
            .ok(PR, &pr().to_string())
            .ok(PR, &pr().to_string())
            .ok(PR, &next.to_string())
            .page(LIST, ONE, 1, None)
            .status(LIST, 503)
            .page(LIST, ONE, 1, None)
            .ok(COMMENTS, &finding()),
    );
    for _ in 0..4 {
        ingress.reconcile().await.unwrap();
    }
    for _ in 0..2 {
        read(&ingress, 40, Some("refresh")).await.unwrap();
    }
    let rows = counts(&bus);
    assert_eq!(
        rows,
        [
            (HEAD.into(), json!({"kind":"review-threads","blocking":1})),
            (
                HEAD.into(),
                json!({"kind":"review-threads","blocking":null})
            ),
            (B.into(), json!({"kind":"review-threads","blocking":0})),
            (B.into(), json!({"kind":"review-threads","blocking":0})),
        ]
    );
}
