use super::*;
use crate::{http::scripted::Scripted, provider};
use serde_json::json;
use std::sync::Arc;

const API: &str = "https://forge.example/api/v1";
const LIST: &str = "repos/Owner/alpha/pulls/7/reviews?limit=50";
const TEN: &str = "repos/Owner/alpha/pulls/7/reviews/10/comments";
const ELEVEN: &str = "repos/Owner/alpha/pulls/7/reviews/11/comments";
const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn comment(id: u64, path: &str, new: u64, old: u64) -> Value {
    json!({"id":id,"path":path,"position":new,"original_position":old,
           "user":{"login":"reviewer"},"resolver":{"login":"anyone"},"body":"finding"})
}

#[tokio::test(start_paused = true)]
async fn review_threads_are_complete_conversations() {
    let mut opener = comment(100, "a.rs", 3, 0);
    opener["user"] = json!({"login":"advisory[bot]","is_bot":true});
    opener["body"] = json!("**![P1 Badge](url)**");
    opener["commit_id"] = json!(A);
    opener["original_commit_id"] = json!(B);
    let script = Arc::new(
        Scripted::new(API)
            .page(
                LIST,
                &json!([{"id":11,"comments_count":1},{"id":12,"comments_count":0}]).to_string(),
                3,
                None,
            )
            .page(
                &format!("{LIST}&page=2"),
                &json!([{"id":10,"comments_count":4,"commit_id":A}]).to_string(),
                3,
                None,
            )
            .ok(ELEVEN, &json!([comment(102, "a.rs", 3, 0)]).to_string())
            .ok(
                TEN,
                &json!([
                    comment(104, "a.rs", 3, 0),
                    comment(101, "a.rs", 0, 3),
                    comment(103, "b.rs", 3, 0),
                    opener
                ])
                .to_string(),
            ),
    );
    let counts = read(&provider(script.clone()), 7, "advisory", None)
        .await
        .unwrap();
    assert_eq!(counts.at(A), 2);
    assert_eq!(counts.at(B), 3);
    assert_eq!(
        script.calls(),
        [LIST, &format!("{LIST}&page=2"), ELEVEN, TEN]
    );
}

#[tokio::test(start_paused = true)]
async fn repeated_disagreeing_and_partial_replies_are_refused() {
    let c = comment(100, "a.rs", 3, 0);
    let reviews = json!([{"id":10,"comments_count":2}]).to_string();
    let page = || Scripted::new(API).page(LIST, &reviews, 1, None);
    let single = json!([c]).to_string();
    for script in [
        page().ok(TEN, &single),
        page().ok(TEN, &json!([c, c]).to_string()),
        page().ok(TEN, "null"),
        page().status(TEN, 503),
        Scripted::new(API)
            .page(
                LIST,
                &json!([{"id":10,"comments_count":1},
            {"id":11,"comments_count":1}])
                .to_string(),
                2,
                None,
            )
            .ok(TEN, &single)
            .ok(ELEVEN, &single),
        Scripted::new(API).ok(LIST, "[]"),
        Scripted::new(API).page(LIST, r#"[{"id":10}]"#, 1, None),
        Scripted::new(API).page(LIST, r#"[{"comments_count":0}]"#, 1, None),
        Scripted::new(API)
            .page(LIST, &reviews, 2, None)
            .status(&format!("{LIST}&page=2"), 502),
        Scripted::new(API).page(LIST, &reviews, 2, None).page(
            &format!("{LIST}&page=2"),
            &reviews,
            2,
            None,
        ),
    ] {
        assert!(
            read(&provider(Arc::new(script)), 7, "advisory", None)
                .await
                .is_err()
        );
    }
    for (field, bad) in [
        ("id", json!(0)),
        ("path", json!("")),
        ("position", Value::Null),
        ("original_position", json!(-1)),
        ("position", json!(u64::MAX)),
    ] {
        let mut bad_row = comment(101, "a.rs", 4, 0);
        bad_row[field] = bad;
        let script = page().ok(TEN, &json!([c, bad_row]).to_string());
        assert!(
            read(&provider(Arc::new(script)), 7, "", None)
                .await
                .is_err()
        );
    }
}

#[test]
fn only_proven_configured_bots_get_priority_and_head_filtering() {
    let advisory = json!({"type":"Bot","login":"advisory"});
    for (user, configured, body, expected) in [
        (advisory.clone(), "advisory", "![P0 Badge](url)", (1, 0)),
        (advisory.clone(), "advisory", "![P1 Badge](url)", (1, 0)),
        (advisory.clone(), "advisory", "![P2 Badge](url)", (0, 0)),
        (
            advisory.clone(),
            "advisory",
            "note\n![P1 Badge](url)",
            (0, 0),
        ),
        (advisory.clone(), "", "![P1 Badge](url)", (0, 0)),
        (advisory.clone(), "other", "![P2 Badge](url)", (1, 1)),
        (
            json!({"login":"advisory"}),
            "advisory",
            "![P2 Badge](url)",
            (1, 1),
        ),
        (
            json!({"login":"reviewer","type":"User"}),
            "",
            "![P2 Badge](url)",
            (1, 1),
        ),
    ] {
        let mut counts = Counts::default();
        counts.reviews.insert(10, json!({"id":10}));
        counts
            .add(
                &json!({"body":body,"user":user,"commit_id":A.to_ascii_uppercase()}),
                10,
                configured,
            )
            .unwrap();
        assert_eq!((counts.at(A), counts.at(B)), expected);
    }
    for bad in [
        json!({"user":advisory}),
        json!({"user":advisory,"body":"![P1 Badge](url)"}),
    ] {
        let mut counts = Counts::default();
        counts.reviews.insert(10, json!({"id":10}));
        assert!(counts.add(&bad, 10, "advisory").is_err());
    }
}

#[test]
fn invalid_review_commit_cannot_fall_back_to_line_blame() {
    let opener = json!({"user":{"login":"advisory","type":"Bot"},"body":"![P1 Badge](url)",
        "original_commit_id":"","commit_id":A});
    for invalid in [json!("short"), json!(""), json!(42), Value::Null] {
        let mut counts = Counts::default();
        counts
            .reviews
            .insert(10, json!({"id":10,"commit_id":invalid}));
        assert!(counts.add(&opener, 10, "advisory").is_err());
    }
}
