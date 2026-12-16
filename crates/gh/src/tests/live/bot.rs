use super::*;

const COMMENT_READ: &str = "--include repos/owner/alpha/issues/7/comments?per_page=100";
const COMMENT_POST: &str = "-X POST repos/owner/alpha/issues/7/comments --input - --include";

#[tokio::test]
async fn bot_request_refuses_a_push_between_intent_and_post() {
    use crate::bot_request::{self, Request};

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    let pr = fixture("pr-open.json");
    let moved = pr.replace(HEAD, &"b".repeat(40));
    let gh = FakeGh::default()
        .on("api user", r#"{"login":"owner"}"#)
        .on("pulls/7/reviews", "[]")
        .on(COMMENT_READ, "[]")
        .once("pulls/7", &pr)
        .on("pulls/7", &moved);
    assert!(matches!(
        bot_request::request(&gh, &s, &b, "alpha", 7, HEAD)
            .await
            .unwrap(),
        Request::Refused(_)
    ));
    assert!(!gh.calls().iter().any(|call| call.contains("-X POST")));
    assert!(b.state_keys("botreq.").await.unwrap().is_empty());
    assert!(b.state_get("decisions.log").await.unwrap().is_none());
}

#[tokio::test]
async fn bot_pass_continues_after_invalid_intents() {
    use crate::bot_request::{self, Request};
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    let head = "1f461fa77bba922fe81383df4c475feb58b7c233";
    store::put_latest(&b, "botreq.bad", "not json")
        .await
        .unwrap();
    let removed = serde_json::json!({"repo":"removed", "pr":7, "head":head}).to_string();
    store::put_latest(&b, "botreq.removed", &removed)
        .await
        .unwrap();
    let mismatched = serde_json::json!({"repo":"alpha", "pr":7, "head":head}).to_string();
    store::put_latest(&b, "botreq.mismatch", &mismatched)
        .await
        .unwrap();
    let now = hgl_ai_proto::utc_now_stamp();
    store::put_latest(
        &b,
        state::KEY_PRS,
        &format!("# read {now}\nalpha\t7\t{head}\topen\tnone\t0\tpending\t20261128T000000Z\n"),
    )
    .await
    .unwrap();
    let gh = FakeGh::default()
        .on("api user", r#"{"login":"owner"}"#)
        .on(COMMENT_READ, "[]")
        .on("pulls/7/reviews", "[]")
        .on("pulls/7", &fixture("pr-open.json"));
    let results = bot_request::pass(&gh, &s, &b, true).await.unwrap();
    assert_eq!(results.len(), 4);
    assert_eq!(results.iter().filter(|r| r.3.is_err()).count(), 3);
    assert!(
        results
            .iter()
            .any(|r| r.0 == "alpha" && matches!(r.3, Ok(Request::Needed)))
    );
    assert_eq!(b.state_keys("botreq.").await.unwrap().len(), 3);
}

#[tokio::test]
async fn bot_request_repeated_passes_use_hub_lease_and_scripted_github() {
    use crate::bot_request::{self, Request};
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    let head = "1f461fa77bba922fe81383df4c475feb58b7c233";
    let created = "2026-01-01T00:00:00Z";
    let comment = serde_json::json!([{"user":{"login":"owner"}, "created_at":created, "body":bot_request::body(head)}]).to_string();
    let gh = FakeGh::default()
        .on("api user", r#"{"login":"owner"}"#)
        .on("pulls/7/reviews", "[]")
        .on("pulls/7", &fixture("pr-open.json"))
        .once(COMMENT_READ, "[]")
        .on(COMMENT_READ, &comment)
        .on(
            COMMENT_POST,
            &serde_json::json!({"created_at":created}).to_string(),
        );
    let held = LandLock::acquire_named(&b, "lock.bot.alpha.7", "other", Duration::ZERO)
        .await
        .unwrap();
    assert!(matches!(
        bot_request::request(&gh, &s, &b, "alpha", 7, head).await,
        Err(Error::Locked(_))
    ));
    assert!(!gh.calls().iter().any(|c| c.contains("-X POST")));
    held.release().await;
    let now = hgl_ai_proto::utc_now_stamp();
    store::put_latest(&b, state::KEY_PRS, &format!("# read {now}\nalpha\t7\t{head}\topen\tnone\t0\tpending\t20261128T000000Z\nalpha\t8\t{head}\tdraft\tnone\t0\tpending\t20261128T000000Z\nalpha\t9\t{head}\topen\trequested\t0\tpending\t20261128T000000Z\n")).await.unwrap();
    let pass = bot_request::pass(&gh, &s, &b, false).await.unwrap();
    assert_eq!(pass.len(), 1);
    assert!(matches!(pass[0].3, Ok(Request::Posted)));
    let pass = bot_request::pass(&gh, &s, &b, false).await.unwrap();
    assert_eq!(pass.len(), 1);
    assert!(matches!(pass[0].3, Ok(Request::Already)));
    assert_eq!(
        gh.calls().iter().filter(|c| c.contains("-X POST")).count(),
        1
    );
    let log = b.state_get("decisions.log").await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1);
    assert!(log.contains(head));
}

#[tokio::test]
async fn bot_request_failure_never_records_a_post_and_retry_repairs_log() {
    use crate::bot_request::{self, Request};
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    let head = "1f461fa77bba922fe81383df4c475feb58b7c233";
    let gh = FakeGh::default()
        .on("api user", r#"{"login":"owner"}"#)
        .on("pulls/7/reviews", "[]")
        .on("pulls/7", &fixture("pr-open.json"))
        .on(COMMENT_READ, "[]")
        .fail(COMMENT_POST, "post failed");
    assert!(
        bot_request::request(&gh, &s, &b, "alpha", 7, head)
            .await
            .is_err()
    );
    assert!(b.state_get("decisions.log").await.unwrap().is_none());
    assert_eq!(b.state_keys("botreq.").await.unwrap().len(), 1);
    // The POST may have succeeded despite its failed response. By the next coordinator
    // round the bot is clean, or the PR has disappeared from the table altogether.
    store::put_latest(
        &b,
        state::KEY_PRS,
        &format!(
            "# read 20261128T000000Z\nalpha\t7\t{head}\topen\tclean\t0\tpass\t20261128T000000Z\n"
        ),
    )
    .await
    .unwrap();
    let comment = serde_json::json!([{"user":{"login":"owner"}, "created_at":"2026-01-01T00:00:00Z", "body":bot_request::body(head)}]).to_string();
    let gh = FakeGh::default()
        .on("api user", r#"{"login":"owner"}"#)
        .on(COMMENT_READ, &comment);
    let results = bot_request::pass(&gh, &s, &b, false).await.unwrap();
    assert_eq!(results.len(), 1);
    assert!(matches!(results[0].3, Ok(Request::Already)));
    assert!(b.state_keys("botreq.").await.unwrap().is_empty());
    assert!(
        bot_request::pass(&gh, &s, &b, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!gh.calls().iter().any(|c| c.contains("-X POST")));
    assert!(
        b.state_get("decisions.log")
            .await
            .unwrap()
            .unwrap()
            .value
            .contains(head)
    );
}

#[tokio::test]
async fn bot_intents_are_cleaned_after_pr_moves_or_bot_reviews_without_table() {
    use crate::bot_request::{self, Request};
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    s.review_bot = "chatgpt-codex-connector".into();
    let head = "1f461fa77bba922fe81383df4c475feb58b7c233";
    for outcome in ["moved", "draft", "closed", "reviewed"] {
        let gh = FakeGh::default()
            .on("api user", r#"{"login":"owner"}"#)
            .on("pulls/7/reviews", "[]")
            .on("pulls/7", &fixture("pr-open.json"))
            .on(COMMENT_READ, "[]")
            .fail(COMMENT_POST, "failed before posting");
        assert!(
            bot_request::request(&gh, &s, &b, "alpha", 7, head)
                .await
                .is_err()
        );
        assert_eq!(b.state_keys("botreq.").await.unwrap().len(), 1);
        let pr = match outcome {
            "moved" => {
                fixture("pr-open.json").replace(head, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            }
            "draft" => fixture("pr-open.json").replace("\"draft\": false", "\"draft\": true"),
            "closed" => {
                fixture("pr-open.json").replace("\"state\": \"open\"", "\"state\": \"closed\"")
            }
            _ => fixture("pr-open.json"),
        };
        let reviews = if outcome == "reviewed" {
            serde_json::json!([{"user":{"login":"chatgpt-codex-connector[bot]"},"commit_id":head}])
                .to_string()
        } else {
            "[]".into()
        };
        let gh = FakeGh::default()
            .on("api user", r#"{"login":"owner"}"#)
            .on("pulls/7/reviews", &reviews)
            .on("pulls/7", &pr)
            .on(COMMENT_READ, "[]");
        let result = bot_request::pass(&gh, &s, &b, false).await.unwrap();
        assert_eq!(result.len(), 1, "{outcome}");
        if outcome == "reviewed" {
            assert!(matches!(result[0].3, Ok(Request::Already)));
        } else {
            assert!(
                matches!(result[0].3, Ok(Request::Refused(_))),
                "{outcome}: {:?}",
                result[0].3
            );
        }
        assert!(
            b.state_keys("botreq.").await.unwrap().is_empty(),
            "{outcome}"
        );
        assert!(!gh.calls().iter().any(|c| c.contains("-X POST")));
        assert!(b.state_get("decisions.log").await.unwrap().is_none());
    }
}

#[tokio::test]
async fn bot_pass_obeys_hold_and_ignores_stale_table() {
    use crate::bot_request;
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    let head = "1f461fa77bba922fe81383df4c475feb58b7c233";
    let row = |stamp: &str| {
        format!("# read {stamp}\nalpha\t7\t{head}\topen\tnone\t0\tpending\t{stamp}\n")
    };
    store::put_latest(&b, state::KEY_PRS, &row("20200101T000000Z"))
        .await
        .unwrap();
    let gh = FakeGh::default();
    assert!(
        bot_request::pass(&gh, &s, &b, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(gh.calls().is_empty());
    store::put_latest(&b, state::KEY_PRS, &row(&hgl_ai_proto::utc_now_stamp()))
        .await
        .unwrap();
    store::put_latest(&b, state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    assert!(matches!(
        bot_request::pass(&gh, &s, &b, false).await,
        Err(Error::Locked(_))
    ));
    assert!(matches!(
        bot_request::request(&gh, &s, &b, "alpha", 7, head).await,
        Err(Error::Locked(_))
    ));
    assert!(gh.calls().is_empty());
}

#[tokio::test]
async fn bot_two_concurrent_requests_contend_on_one_lease() {
    use crate::{
        bot_request::{self, Request},
        exec::{Gh, Output},
    };
    struct PausePost {
        inner: FakeGh,
        started: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }
    impl Gh for PausePost {
        async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> crate::Result<Output> {
            if args.iter().any(|a| a == "POST") {
                self.started.notify_one();
                self.resume.notified().await;
            }
            self.inner.exec(args, stdin).await
        }
    }
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    let head = "1f461fa77bba922fe81383df4c475feb58b7c233";
    let created = "2026-01-01T00:00:00Z";
    let gh = PausePost {
        inner: FakeGh::default()
            .on("api user", r#"{"login":"owner"}"#)
            .on("pulls/7/reviews", "[]")
            .on("pulls/7", &fixture("pr-open.json"))
            .on(COMMENT_READ, "[]")
            .on(
                COMMENT_POST,
                &format!(
                    "HTTP/2 201 Created\n\n{}",
                    serde_json::json!({"created_at": created})
                ),
            ),
        started: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
    };
    let first = bot_request::request(&gh, &s, &b, "alpha", 7, head);
    let other = async {
        gh.started.notified().await;
        let result = bot_request::request(&gh, &s, &b, "alpha", 7, head).await;
        gh.resume.notify_one();
        result
    };
    let (first, second) = tokio::join!(first, other);
    assert_eq!(first.unwrap(), Request::Posted);
    assert!(matches!(second, Err(Error::Locked(_))));
    assert_eq!(
        gh.inner
            .calls()
            .iter()
            .filter(|c| c.contains("-X POST"))
            .count(),
        1
    );
    let log = b.state_get("decisions.log").await.unwrap().unwrap().value;
    let receipt = format!(
        "{created} {}: bot review request for alpha#7 at {head} (owner action)",
        s.controller
    );
    assert_eq!(log.lines().collect::<Vec<_>>(), [receipt]);
}

#[tokio::test]
async fn disabled_bot_ignores_queued_intents_and_never_requests() {
    use crate::bot_request::{self, Request};

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let fx = crate::testutil::forgejo::Fixture::new(&["alpha"]);
    let mut s = fx.s.clone();
    bot_request::enqueue(&b, &s, "alpha", 7, HEAD)
        .await
        .unwrap();
    let pending = b.state_keys("botreq.").await.unwrap();
    assert_eq!(pending.len(), 1);
    s.review_bot.clear();
    let gh = fx.gh.clone();
    fx.run(async {
        let now = hgl_ai_proto::utc_now_stamp();
        b.state_put(
            state::KEY_PRS,
            &format!("# read {now}\nalpha\t8\t{HEAD}\topen\tnone\t0\tpass\t{now}"),
        )
        .await
        .unwrap();
        assert!(matches!(
            bot_request::check(&gh, &s, "alpha", 8, HEAD).await.unwrap(),
            Request::Refused(why) if why == "review bot is disabled"
        ));
        assert!(matches!(
            bot_request::request(&gh, &s, &b, "alpha", 8, HEAD).await.unwrap(),
            Request::Refused(why) if why == "review bot is disabled"
        ));
        bot_request::enqueue(&b, &s, "alpha", 8, HEAD)
            .await
            .unwrap();
        for dry_run in [false, true] {
            assert!(
                bot_request::pass(&gh, &s, &b, dry_run)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    })
    .await;
    assert!(fx.api.calls().is_empty());
    assert_eq!(b.state_keys("botreq.").await.unwrap(), pending);
    assert!(b.state_get("decisions.log").await.unwrap().is_none());
}
