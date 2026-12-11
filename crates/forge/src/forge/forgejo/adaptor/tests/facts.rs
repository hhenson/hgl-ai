use std::sync::Arc;

use hgl_ai_proto::events::forge::{ForgeFact, ReviewVerdict, Revision};
use hgl_ai_proto::{Event, EventKind};
use serde_json::json;

use super::*;
use crate::forge::{ForgeProvider, http::scripted::Scripted};

const API: &str = "https://forge.example.test/api/v1";
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const LATER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const ZERO: &str = "0000000000000000000000000000000000000000";
const DATE: &str = "2026-12-05T04:11:00Z";
const AT: &str = "20261205T041100Z";
const LIST: &str = "repos/Owner/alpha/pulls/7/reviews";
const ITEM: &str = "repos/Owner/alpha/pulls/7/reviews/42";

fn provider(script: Arc<Scripted>) -> ForgejoForge<'static> {
    let repo = ResolvedRepo::new("alpha", ForgeProvider::Forgejo, "Owner", API, API, "");
    let mut forge = ForgejoForge::with_transport(script, repo, RoleCredential::default()).unwrap();
    forge.token = Some("fixture-token".into());
    forge
}

fn with(action: &str, fields: Value) -> Value {
    let mut payload = json!({"action": action, "repository": {"full_name": "Owner/alpha"}});
    payload
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    payload
}

async fn normalize(
    forge: &ForgejoForge<'_>,
    header: &str,
    payload: &Value,
) -> std::result::Result<Option<Event>, StatusCode> {
    Delivery::route(header, payload)
        .unwrap()
        .normalize(forge, "main", "advisory", payload, AT.into())
        .await
}

#[tokio::test]
async fn normalizes_forgejo_actions_and_uses_provider_fact_identity() {
    let issue = json!({"number": 5, "title": "title", "body": "body", "closed_at": DATE,
        "updated_at": DATE, "labels": [{"id": 19}, {"id": 3}]});
    let issue_message = |action| with(action, json!({"number": 5, "issue": issue}));
    let comment = |action, pull| {
        with(
            action,
            json!({
                "is_pull": pull, "issue": {"number": 5},
                "comment": {"id": 33, "body": "comment", "updated_at": DATE}
            }),
        )
    };
    let pull = |action, sha| {
        with(
            action,
            json!({
                "number": 7, "pull_request": {"number": 7, "title": "title", "body": "body",
                    "closed_at": DATE, "updated_at": DATE, "merged": false,
                    "head": {"sha": sha}, "base": {"ref": "main"}}
            }),
        )
    };
    let push = json!({"ref": "refs/heads/work", "before": ZERO, "after": HEAD});
    let issue_revision = Revision::new(DATE, &["title", "body"]).unwrap();
    let fixtures = [
        (
            "issues",
            issue_message("opened"),
            ForgeFact::IssueOpened { number: 5 },
            None,
            None,
        ),
        (
            "issues",
            issue_message("edited"),
            ForgeFact::IssueEdited {
                number: 5,
                revision: issue_revision,
            },
            None,
            None,
        ),
        (
            "issues",
            issue_message("closed"),
            ForgeFact::IssueClosed {
                number: 5,
                closed_at: DATE.into(),
            },
            None,
            None,
        ),
        (
            "issues",
            issue_message("label_updated"),
            ForgeFact::IssueLabelled {
                number: 5,
                updated_at: DATE.into(),
                labels: vec![3, 19],
            },
            None,
            None,
        ),
        (
            "issues",
            with(
                "label_cleared",
                json!({"issue": {"number": 5, "labels": [], "updated_at": DATE}}),
            ),
            ForgeFact::IssueLabelled {
                number: 5,
                updated_at: DATE.into(),
                labels: vec![],
            },
            None,
            None,
        ),
        (
            "issue_comment",
            comment("created", false),
            ForgeFact::CommentCreated {
                number: 5,
                comment: 33,
            },
            None,
            None,
        ),
        (
            "issue_comment",
            comment("edited", true),
            ForgeFact::CommentEdited {
                number: 5,
                comment: 33,
                revision: Revision::new(DATE, &["comment"]).unwrap(),
            },
            Some(5),
            None,
        ),
        (
            "issue_comment",
            comment("deleted", true),
            ForgeFact::CommentDeleted {
                number: 5,
                comment: 33,
            },
            Some(5),
            None,
        ),
        (
            "push",
            push,
            ForgeFact::Push {
                reference: "refs/heads/work".into(),
                before: ZERO.into(),
            },
            None,
            Some(HEAD),
        ),
        (
            "pull_request",
            pull("opened", HEAD),
            ForgeFact::PullRequestOpened,
            Some(7),
            Some(HEAD),
        ),
        (
            "pull_request",
            pull("edited", HEAD),
            ForgeFact::PullRequestEdited {
                revision: Revision::new(DATE, &["title", "body", "main"]).unwrap(),
            },
            Some(7),
            Some(HEAD),
        ),
        (
            "pull_request",
            pull("synchronized", HEAD),
            ForgeFact::PullRequestSynchronized,
            Some(7),
            Some(HEAD),
        ),
        (
            "pull_request",
            pull("closed", LATER),
            ForgeFact::PullRequestClosed {
                closed_at: DATE.into(),
            },
            Some(7),
            Some(LATER),
        ),
    ];
    let script = Arc::new(Scripted::new(API));
    let forge = provider(script.clone());
    let mut ids = std::collections::BTreeSet::new();
    for (header, message, fact, pr, sha) in fixtures {
        let event = normalize(&forge, header, &message).await.unwrap().unwrap();
        let later = fact
            .clone()
            .into_event(
                "alpha",
                pr,
                sha,
                "20261206T041100Z".into(),
                "catch-up".into(),
            )
            .unwrap();
        assert_eq!(event.id, later.id);
        assert_eq!(event.forge, Some(fact));
        assert_eq!(event.commit.as_deref(), sha);
        assert_eq!(event.pr, pr);
        assert!(ids.insert(event.id));
    }
    assert!(script.calls().is_empty());
}

#[tokio::test]
async fn observations_preserve_edits_labels_and_heads_without_ordering_by_delivery() {
    let forge = provider(Arc::new(Scripted::new(API)));
    let mut issue = with(
        "edited",
        json!({"issue": {
            "number": 5, "title": "a", "body": "body", "updated_at": DATE,
        }}),
    );
    let first = normalize(&forge, "issues", &issue).await.unwrap().unwrap();
    issue["issue"]["title"] = json!("b");
    let second = normalize(&forge, "issues", &issue).await.unwrap().unwrap();
    issue["issue"]["title"] = json!("a");
    issue["issue"]["updated_at"] = json!("2026-12-05T05:11:00+01:00");
    assert_eq!(
        first.id,
        normalize(&forge, "issues", &issue)
            .await
            .unwrap()
            .unwrap()
            .id
    );
    assert_ne!(first.id, second.id);

    issue["action"] = json!("label_updated");
    issue["issue"]["labels"] = json!([{"id": 3}, {"id": 9}]);
    let labels = normalize(&forge, "issues", &issue)
        .await
        .unwrap()
        .unwrap()
        .id;
    issue["issue"]["labels"] = json!([{"id": 9}, {"id": 3}]);
    assert_eq!(
        labels,
        normalize(&forge, "issues", &issue)
            .await
            .unwrap()
            .unwrap()
            .id
    );
    issue["issue"]["labels"] = json!([{"id": 9}]);
    assert_ne!(
        labels,
        normalize(&forge, "issues", &issue)
            .await
            .unwrap()
            .unwrap()
            .id
    );

    let mut pull = with(
        "synchronized",
        json!({"pull_request": {"number": 7, "head": {"sha": LATER}}}),
    );
    let latest = normalize(&forge, "pull_request", &pull)
        .await
        .unwrap()
        .unwrap();
    pull["pull_request"]["head"]["sha"] = json!(HEAD);
    let earlier = normalize(&forge, "pull_request", &pull)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(earlier.commit.as_deref(), Some(HEAD));
    assert_ne!(latest.id, earlier.id);

    for after in [ZERO, "", "short"] {
        let push = json!({"ref": "refs/heads/work", "before": HEAD, "after": after});
        let result = normalize(&forge, "push", &push).await;
        if after == ZERO {
            assert_eq!(result, Ok(None));
        } else {
            assert_eq!(result, Err(StatusCode::BAD_REQUEST));
        }
    }
}

#[test]
fn scope_distinguishes_grouped_headers_and_exact_subscriptions() {
    for (header, action, event_type) in [
        ("issues", "label_updated", "issue_label"),
        ("pull_request", "synchronized", "pull_request_sync"),
        (
            "pull_request_comment",
            "reviewed",
            "pull_request_review_comment",
        ),
    ] {
        let route = Delivery::route(header, &json!({"action": action})).unwrap();
        assert!(route.in_scope(Some(event_type), &[event_type.into()]));
        assert!(!route.in_scope(Some(header), &[event_type.into()]));
        assert!(!route.in_scope(None, &[header.into()]));
    }
    let route = Delivery::route(
        "issue_comment",
        &json!({"action": "created", "is_pull": true}),
    )
    .unwrap();
    assert!(!route.in_scope(None, &["issue_comment".into()]));
    assert!(route.in_scope(
        Some("pull_request_comment"),
        &["pull_request_comment".into()]
    ));
    assert!(Delivery::route("pull_request", &json!({"action": "review_requested"})).is_none());
}

fn review(event_type: &str) -> Value {
    with(
        "reviewed",
        json!({
            "number": 7,
            "sender": {"id": 8, "login": "person"},
            "pull_request": {"number": 7, "head": {"sha": LATER}},
            "commit_id": "", "review": {"type": event_type, "content": "review"}
        }),
    )
}

fn recorded_review(id: u64, commit: &str) -> Value {
    json!({"id": id, "user": {"id": 8, "login": "person"}, "state": "APPROVED",
        "body": "review", "commit_id": commit})
}

#[tokio::test]
async fn review_reads_only_the_identified_record_and_never_uses_the_pr_head() {
    let approval = review("pull_request_review_approved");
    let exact = recorded_review(42, HEAD);
    let later = json!({"id": 43, "user": {"id": 8}, "state": "APPROVED",
        "body": "another review", "commit_id": LATER});
    let script = Arc::new(
        Scripted::new(API)
            .page(
                &format!("{LIST}?limit=50"),
                &json!([later, exact]).to_string(),
                2,
                None,
            )
            .ok(ITEM, &exact.to_string()),
    );
    let forge = provider(script.clone());
    let event = normalize(&forge, "pull_request_approved", &approval)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.kind, EventKind::Review);
    assert_eq!(event.commit.as_deref(), Some(HEAD));
    assert_eq!(
        event.forge,
        Some(ForgeFact::Review {
            review: 42,
            verdict: ReviewVerdict::Approved
        })
    );
    assert_eq!(script.calls(), [format!("{LIST}?limit=50"), ITEM.into()]);

    let mut with_id = approval.clone();
    with_id["review"]["id"] = json!(42);
    let script = Arc::new(Scripted::new(API).ok(ITEM, &exact.to_string()));
    let forge = provider(script.clone());
    let by_id = normalize(&forge, "pull_request_approved", &with_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(by_id.id, event.id);
    assert_eq!(script.calls(), [ITEM]);

    let mut newer = recorded_review(43, LATER);
    let script = Arc::new(Scripted::new(API).page(
        &format!("{LIST}?limit=50"),
        &json!([exact, newer]).to_string(),
        2,
        None,
    ));
    let forge = provider(script.clone());
    assert_eq!(
        normalize(&forge, "pull_request_approved", &approval).await,
        Err(StatusCode::BAD_GATEWAY)
    );
    assert_eq!(script.calls(), [format!("{LIST}?limit=50")]);

    newer["id"] = json!(42);
    newer["commit_id"] = json!(ZERO);
    let script = Arc::new(Scripted::new(API).ok(ITEM, &newer.to_string()));
    let forge = provider(script);
    assert_eq!(
        normalize(&forge, "pull_request_approved", &with_id).await,
        Err(StatusCode::BAD_GATEWAY)
    );
}

#[tokio::test]
async fn review_verdicts_and_bot_exclusion() {
    let script = Arc::new(Scripted::new(API));
    let forge = provider(script.clone());
    for (header, event_type, verdict) in [
        (
            "pull_request_approved",
            "pull_request_review_approved",
            ReviewVerdict::Approved,
        ),
        (
            "pull_request_rejected",
            "pull_request_review_rejected",
            ReviewVerdict::ChangesRequested,
        ),
        (
            "pull_request_comment",
            "pull_request_review_comment",
            ReviewVerdict::Commented,
        ),
    ] {
        let mut body = review(event_type);
        body["review"]["id"] = json!(42);
        body["commit_id"] = json!(HEAD);
        let event = normalize(&forge, header, &body).await.unwrap().unwrap();
        assert_eq!(
            event.forge,
            Some(ForgeFact::Review {
                review: 42,
                verdict
            })
        );
        for bot in [
            json!({"id": 8, "login": "advisory"}),
            json!({"id": 8, "login": "other[bot]"}),
            json!({"id": 8, "type": "Bot"}),
            json!({"id": -2}),
        ] {
            body["sender"] = bot;
            assert_eq!(normalize(&forge, header, &body).await, Ok(None));
        }
    }
    assert!(script.calls().is_empty());
}
