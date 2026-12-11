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
const LIST: &str = "repos/Owner/alpha/pulls/7/reviews?page=0";
const ITEM: &str = "repos/Owner/alpha/pulls/7/reviews/42";
const TIMELINE: &str = "repos/Owner/alpha/issues/7/timeline?page=0";
const ACTIVITIES: &str = "repos/Owner/alpha/activities/feeds?page=1&limit=50";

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
    let mut events = normalized(forge, header, payload).await?;
    assert!(events.len() <= 1);
    Ok(events.pop())
}

async fn normalized(
    forge: &ForgejoForge<'_>,
    header: &str,
    payload: &Value,
) -> std::result::Result<Vec<Event>, StatusCode> {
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
                after: HEAD.into(),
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
async fn observations_preserve_distinct_edits_and_labels() {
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
}

#[tokio::test]
async fn tag_pushes_name_the_peeled_commit_and_keep_the_ref_object() {
    let forge = provider(Arc::new(Scripted::new(API)));
    let mut ids = std::collections::BTreeSet::new();
    for target in [HEAD, LATER] {
        let push = json!({"ref": "refs/tags/v1", "before": ZERO, "after": target,
            "head_commit": {"id": HEAD}});
        let event = normalize(&forge, "push", &push).await.unwrap().unwrap();
        assert_eq!(event.commit.as_deref(), Some(HEAD));
        assert_eq!(
            event.forge,
            Some(ForgeFact::Push {
                reference: "refs/tags/v1".into(),
                before: ZERO.into(),
                after: target.into()
            })
        );
        assert!(ids.insert(event.id));
    }
    let unpeeled = json!({"ref": "refs/tags/v1", "before": ZERO, "after": LATER});
    assert_eq!(
        normalize(&forge, "push", &unpeeled).await,
        Err(StatusCode::BAD_REQUEST)
    );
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

fn timeline_push(id: u64, author: i64, date: &str, commits: &[&str], force: bool) -> Value {
    json!({
        "id": id, "type": "pull_push", "created_at": date, "user": {"id": author},
        "body": json!({"is_force_push": force, "commit_ids": commits}).to_string()
    })
}

fn sync_delivery(head: &str, author: i64, opened: &str, revision: &str) -> Value {
    with(
        "synchronized",
        json!({
            "sender": {"id": author},
            "pull_request": {"number": 7, "user": {"id": 8}, "created_at": opened,
                "updated_at": revision, "head": {"sha": head, "ref": "work", "repo": {"full_name": "Owner/alpha"}}}
        }),
    )
}

#[tokio::test]
async fn sync_excludes_a_delayed_opening_snapshot_and_keeps_later_returns() {
    let third = "cccccccccccccccccccccccccccccccccccccccc";
    let published = "2026-12-05T04:11:01Z";
    let timeline = [
        timeline_push(81, 8, published, &[HEAD], false),
        timeline_push(82, 8, published, &[LATER], false),
        timeline_push(83, 8, published, &[third], false),
        timeline_push(84, 8, published, &[third, LATER], true),
        timeline_push(85, 8, published, &[LATER, HEAD], true),
    ];
    let opening_only = json!([
        {"id": 12, "op_type": "create_pull_request", "act_user_id": 8,
            "content": "[\"7\",\"PR\"]"},
        {"id": 11, "op_type": "commit_repo", "act_user_id": 8, "ref_name": "refs/heads/work",
            "content": json!({"HeadCommit": {"Sha1": HEAD}}).to_string()}
    ]);
    let script = Arc::new(
        Scripted::new(API)
            .ok(TIMELINE, &json!(timeline[..1]).to_string())
            .page(ACTIVITIES, &opening_only.to_string(), 2, None)
            .ok(TIMELINE, &json!(timeline[..3]).to_string())
            .ok(TIMELINE, &json!(timeline[..4]).to_string())
            .ok(TIMELINE, &json!(timeline).to_string())
            .ok(TIMELINE, &json!(timeline).to_string()),
    );
    let forge = provider(script.clone());
    let back = sync_delivery(HEAD, 8, DATE, published);
    let later = sync_delivery(LATER, 8, DATE, published);
    assert_eq!(
        normalize(&forge, "pull_request", &back).await,
        Err(StatusCode::BAD_GATEWAY)
    );
    let third_event = normalize(
        &forge,
        "pull_request",
        &sync_delivery(third, 8, DATE, published),
    )
    .await
    .unwrap()
    .unwrap();
    let events = normalized(&forge, "pull_request", &later).await.unwrap();
    let back_event = normalize(&forge, "pull_request", &back)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(events.len(), 2);
    for (event, (push, sha)) in [&events[0], &third_event, &events[1], &back_event]
        .into_iter()
        .zip([(82, LATER), (83, third), (84, LATER), (85, HEAD)])
    {
        let provider = ForgeFact::PullRequestSynchronized { push }
            .into_event(
                "alpha",
                Some(7),
                Some(sha),
                "20261206T041100Z".into(),
                "catch-up".into(),
            )
            .unwrap();
        assert_eq!(event.id, provider.id);
        assert_eq!(event.forge, provider.forge);
        assert_eq!(event.commit, provider.commit);
    }
    assert_ne!(events[0].id, events[1].id);
    assert_eq!(
        normalize(&forge, "pull_request", &back).await.unwrap(),
        Some(back_event)
    );
    assert_eq!(
        script.calls(),
        [TIMELINE, ACTIVITIES, TIMELINE, TIMELINE, TIMELINE, TIMELINE]
    );
}

#[tokio::test]
async fn a_first_real_push_survives_an_absent_opening_row_and_a_split_revision() {
    let pushed_at = DATE;
    let revised_at = "2026-12-05T04:11:01Z";
    let visible = json!([timeline_push(82, 8, pushed_at, &[LATER], false)]).to_string();
    let replay = json!([
        timeline_push(82, 8, pushed_at, &[LATER], false),
        timeline_push(83, 8, "2026-12-06T12:01:00Z", &[HEAD, LATER], true)
    ])
    .to_string();
    let activity_push = |id, before, after| {
        json!({
            "id": id, "op_type": "commit_repo", "act_user_id": 8, "ref_name": "refs/heads/work",
            "content": json!({
                "HeadCommit": {"Sha1": after},
                "CompareURL": format!("Owner/alpha/compare/{before}...{after}")
            }).to_string()
        })
    };
    let opened = json!({
        "id": 12, "op_type": "create_pull_request", "act_user_id": 8, "content": "[\"7\",\"PR\"]"
    });
    let proven = json!([
        activity_push(13, HEAD, LATER),
        opened,
        activity_push(11, ZERO, HEAD)
    ])
    .to_string();
    let unproven = json!([opened, activity_push(11, ZERO, LATER)]).to_string();
    let disconnected = json!([
        activity_push(13, "cccccccccccccccccccccccccccccccccccccccc", LATER),
        opened,
        activity_push(11, ZERO, HEAD)
    ])
    .to_string();
    let same_second = sync_delivery(LATER, 8, DATE, DATE);
    let split = sync_delivery(LATER, 8, DATE, revised_at);
    let forge = provider(Arc::new(
        Scripted::new(API)
            .ok(TIMELINE, &visible)
            .page(ACTIVITIES, &proven, 3, None)
            .ok(TIMELINE, &replay)
            .page(ACTIVITIES, &proven, 3, None)
            .ok(TIMELINE, &replay)
            .page(ACTIVITIES, &proven, 3, None)
            .ok(TIMELINE, &visible)
            .page(ACTIVITIES, &unproven, 2, None)
            .ok(TIMELINE, &visible)
            .page(ACTIVITIES, &disconnected, 3, None),
    ));
    let event = normalize(&forge, "pull_request", &same_second)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        event.forge,
        Some(ForgeFact::PullRequestSynchronized { push: 82 })
    );
    assert_eq!(event.commit.as_deref(), Some(LATER));
    for observed in [&same_second, &split] {
        assert_eq!(
            normalize(&forge, "pull_request", observed)
                .await
                .unwrap()
                .as_ref(),
            Some(&event)
        );
    }
    for _ in 0..2 {
        assert_eq!(
            normalize(&forge, "pull_request", &same_second).await,
            Err(StatusCode::BAD_GATEWAY)
        );
    }
}

#[tokio::test]
async fn a_newer_conflicting_push_prevents_an_old_exact_match_from_acknowledging() {
    let c = "cccccccccccccccccccccccccccccccccccccccc";
    let revision = "2026-12-05T04:12:00Z";
    let timeline = json!([
        timeline_push(81, 8, DATE, &[HEAD], false),
        timeline_push(82, 8, DATE, &[c], false),
        timeline_push(83, 8, revision, &[c, LATER], true),
        timeline_push(84, 9, revision, &[LATER, c], false)
    ])
    .to_string();
    let forge = provider(Arc::new(
        Scripted::new(API)
            .ok(TIMELINE, &timeline)
            .ok(TIMELINE, &timeline)
            .ok(TIMELINE, &timeline)
            .ok(TIMELINE, &timeline),
    ));
    let alice_delivery = sync_delivery(c, 8, DATE, revision);
    let bob_delivery = sync_delivery(c, 9, DATE, revision);
    for _ in 0..2 {
        assert_eq!(
            normalize(&forge, "pull_request", &alice_delivery).await,
            Err(StatusCode::BAD_GATEWAY)
        );
    }
    let bob = normalize(&forge, "pull_request", &bob_delivery)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        bob.forge,
        Some(ForgeFact::PullRequestSynchronized { push: 84 })
    );
    assert_eq!(bob.commit.as_deref(), Some(c));
    assert_eq!(
        normalize(&forge, "pull_request", &bob_delivery)
            .await
            .unwrap(),
        Some(bob)
    );
}

#[tokio::test]
async fn overlapping_base_only_pushes_cannot_borrow_the_live_head() {
    let pushed_at = "2026-12-06T12:00:00Z";
    let revised_at = "2026-12-06T12:00:01Z";
    let old_exact = timeline_push(81, 8, "2026-12-06T11:59:00Z", &[LATER], false);
    let alice = timeline_push(82, 8, pushed_at, &[], false);
    let bob = timeline_push(83, 9, revised_at, &[], false);
    let first = json!([old_exact, alice]).to_string();
    let overlap = json!([old_exact, alice, bob]).to_string();
    let script = Arc::new(
        Scripted::new(API)
            .ok(TIMELINE, &first)
            .ok(TIMELINE, &overlap)
            .ok(TIMELINE, &overlap)
            .ok(TIMELINE, &overlap),
    );
    let forge = provider(script.clone());
    // The head branch has already reached Bob's commit in both signed
    // deliveries. Alice's older exact row for the same head cannot prove
    // the target of either empty row.
    let alice_delivery = sync_delivery(LATER, 8, DATE, revised_at);
    let bob_delivery = sync_delivery(LATER, 9, DATE, revised_at);
    for delivery in [
        &alice_delivery,
        &alice_delivery,
        &bob_delivery,
        &bob_delivery,
    ] {
        assert_eq!(
            normalized(&forge, "pull_request", delivery).await,
            Err(StatusCode::BAD_GATEWAY)
        );
    }
    assert_eq!(script.calls(), [TIMELINE; 4]);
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
async fn review_by_id_reads_the_exact_record_or_refuses_a_replacement() {
    let mut approval = review("pull_request_review_approved");
    approval["review"]["id"] = json!(42);
    let exact = recorded_review(42, HEAD);
    let script = Arc::new(
        Scripted::new(API)
            .ok(ITEM, &exact.to_string())
            .status(ITEM, 404),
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
    assert_eq!(
        normalize(&forge, "pull_request_approved", &approval).await,
        Err(StatusCode::BAD_GATEWAY)
    );
    assert_eq!(script.calls(), [ITEM, ITEM]);
}

#[tokio::test]
async fn review_without_id_reconciles_visible_records_after_deletion_and_replacement() {
    let approval = review("pull_request_review_approved");
    let original = recorded_review(42, HEAD);
    let replacement = recorded_review(43, LATER);
    let same_verdict = json!({"id": 44, "user": {"id": 8}, "state": "APPROVED",
        "body": "different content", "commit_id": HEAD});
    let wrong_reviewer = json!({"id": 45, "user": {"id": 99}, "state": "APPROVED",
        "body": "review", "commit_id": HEAD});
    let pending = json!({"id": 46, "user": {"id": 8}, "state": "PENDING",
        "body": "review", "commit_id": HEAD});
    // The total counts one hidden draft in addition to the visible records.
    let script = Arc::new(
        Scripted::new(API)
            .page(LIST, &json!([original]).to_string(), 2, None)
            .page(LIST, "[]", 1, None)
            .page(
                LIST,
                &json!([replacement, same_verdict, wrong_reviewer, pending]).to_string(),
                5,
                None,
            ),
    );
    let forge = provider(script.clone());
    let original = normalize(&forge, "pull_request_approved", &approval)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.commit.as_deref(), Some(HEAD));
    assert_eq!(
        normalize(&forge, "pull_request_approved", &approval).await,
        Ok(None)
    );

    // The same old delivery now observes independently identified records.
    let events = normalized(&forge, "pull_request_approved", &approval)
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    for (event, (review, commit)) in events.iter().zip([(43, LATER), (44, HEAD)]) {
        let fact = ForgeFact::Review {
            review,
            verdict: ReviewVerdict::Approved,
        };
        let expected = fact
            .clone()
            .into_event("alpha", Some(7), Some(commit), AT.into(), "catch-up".into())
            .unwrap();
        assert_eq!(event.forge, Some(fact));
        assert_eq!(event.commit.as_deref(), Some(commit));
        assert_eq!(event.id, expected.id);
        assert_ne!(event.id, original.id);
    }
    assert_eq!(script.calls(), [LIST, LIST, LIST]);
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
