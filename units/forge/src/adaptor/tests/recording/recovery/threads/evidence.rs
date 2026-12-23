use super::*;

fn review_row(id: u64, user: u64, count: u64) -> Value {
    json!({"id":id,"state":"APPROVED","user":{"id":user},"commit_id":HEAD,"comments_count":count})
}

fn hook(sender: Value, fields: Value) -> Request {
    let mut review = fields;
    review["type"] = json!("pull_request_review_approved");
    signed(
        "pull_request_approved",
        json!({"action":"reviewed","pull_request":pr(),
        "sender":sender,"review":review}),
    )
}

#[tokio::test(start_paused = true)]
async fn page_zero_evidence_includes_other_reviewers_and_omitted_rows() {
    for missing in [false, true] {
        let (bus, _) = MemoryHub::scripted();
        let mine = review_row(10, 8, 0);
        let listed = if missing {
            json!([mine])
        } else {
            json!([mine, review_row(11, 9, 0)])
        };
        let ingress = scripted(
            &bus,
            Scripted::new(API)
                .ok(PR, &pr().to_string())
                .ok(LIST, &json!([mine, review_row(11, 9, 1)]).to_string())
                .ok(LIST, &listed.to_string()),
        );
        for _ in 0..2 {
            delivery(&ingress, hook(json!({"id":8}), json!({})))
                .await
                .unwrap();
        }
        let rows = counts(&bus);
        assert_eq!(rows[0].1["review"], 10);
        assert_eq!(rows[0].1.get("blocking"), Some(&Value::Null));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].1, json!({"kind":"review-threads","blocking":0}));
    }
}

#[tokio::test(start_paused = true)]
async fn bot_detail_is_evidence_even_without_a_verdict() {
    let (bus, _) = MemoryHub::scripted();
    let mut detail = review_row(10, 8, 1);
    detail["user"]["is_bot"] = json!(true);
    let mut listed = detail.clone();
    listed["comments_count"] = json!(0);
    let ingress = scripted(
        &bus,
        Scripted::new(API)
            .ok(PR, &pr().to_string())
            .ok(&format!("{PR}/reviews/10"), &detail.to_string())
            .ok(&format!("{PR}/reviews/10"), &listed.to_string())
            .page(LIST, &json!([listed]).to_string(), 1, None),
    );
    for _ in 0..2 {
        delivery(&ingress, hook(json!({"id":8}), json!({"id":10})))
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

// The two reads of the list agree on what was submitted, whichever of them
// shows a draft, and a hidden one counts in X-Total-Count alone.
#[tokio::test(start_paused = true)]
async fn drafts_do_not_unsettle_a_count_or_block_the_head() {
    let mine = review_row(10, 8, 0);
    let mut draft = review_row(9, 8, 1);
    draft["state"] = json!("PENDING");
    let (with, without) = (json!([draft, mine]).to_string(), json!([mine]).to_string());
    for (evidence, counted) in [(&with, &with), (&with, &without), (&without, &with)] {
        let (bus, _) = MemoryHub::scripted();
        let ingress = scripted(
            &bus,
            Scripted::new(API)
                .ok(PR, &pr().to_string())
                .page(LIST, evidence, 2, None)
                .page(LIST, counted, 2, None),
        );
        delivery(&ingress, hook(json!({"id":8}), json!({})))
            .await
            .unwrap();
        let rows = counts(&bus);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1["review"], 10);
        assert_eq!(rows[0].1["blocking"], 0);
    }
}

async fn signed_count(bot: bool) {
    let (bus, _) = MemoryHub::scripted();
    let listed = json!([review_row(10, 8, 0), review_row(11, 9, 1)]).to_string();
    let ingress = scripted(&bus,Scripted::new(API)
        .ok(PR,&pr().to_string())
        .ok(LIST,&listed)
        .ok(&format!("{PR}/reviews/11/comments"),&json!([{"id":9,"path":"x","position":1,
            "original_position":0,"body":"![P2 Badge](url)","user":{"is_bot":true,"login":"advisory"}}]).to_string()));
    for count in [1, 0] {
        delivery(
            &ingress,
            hook(
                json!({"id":8,"is_bot":bot}),
                json!({"commit_id":HEAD,"comments_count":count}),
            ),
        )
        .await
        .unwrap();
    }
    let rows = counts(&bus);
    assert_eq!(
        rows[0].1["kind"],
        if bot { "review-threads" } else { "review" }
    );
    assert_eq!(rows[0].1.get("blocking"), Some(&Value::Null));
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].1, json!({"kind":"review-threads","blocking":0}));
}

#[tokio::test(start_paused = true)]
async fn idless_human_count_must_match_the_signed_reviewer() {
    signed_count(false).await;
}

#[tokio::test(start_paused = true)]
async fn idless_bot_count_must_match_the_signed_reviewer() {
    signed_count(true).await;
}
