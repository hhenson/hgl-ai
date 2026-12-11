use hgl_ai_proto::events::forge::{ForgeFact, ReviewVerdict, Revision, timestamp};

use super::*;

const REPO: &str = "repos/fleet/alpha";
const EVENTS: &[&str] = &[
    "issues",
    "issue_label",
    "issue_comment",
    "pull_request_comment",
    "pull_request_review",
    "pull_request_sync",
    "pull_request",
    "push",
];

struct ForgeApi<'a> {
    http: Http,
    api: &'a str,
    token: &'a str,
}

impl ForgeApi<'_> {
    async fn call(&self, method: Method, relative: &str, body: Value) -> Value {
        call(
            &self.http,
            self.api,
            self.token,
            method,
            &format!("{REPO}/{relative}"),
            body,
        )
        .await
    }

    async fn get(&self, relative: &str) -> Value {
        get(
            &self.http,
            self.api,
            self.token,
            &format!("{REPO}/{relative}"),
        )
        .await
    }

    async fn add_file(&self, branch: &str, path: &str) {
        self.call(
            Method::Post,
            "contents",
            json!({
                "branch": branch, "message": path, "files": [file(path, "change\n")]
            }),
        )
        .await;
    }
}

async fn observed(
    bus: &Bus,
    stats: &crate::forge::forgejo::adaptor::Stats,
    fact: ForgeFact,
    pr: Option<u64>,
    commit: Option<&str>,
) -> Event {
    let expected = fact
        .into_event(
            "alpha",
            pr,
            commit,
            "20261205T041100Z".into(),
            "forge-adaptor".into(),
        )
        .unwrap();
    let event = wait_for(
        &format!("{} {:?}", expected.kind, expected.forge),
        async || {
            assert_eq!(stats.rejected(), 0, "Forgejo rejected {:?}", expected.forge);
            bus.event_find(&expected.id).await.unwrap()
        },
    )
    .await;
    assert_eq!(event.forge, expected.forge);
    assert_eq!(event.pr, pr);
    assert_eq!(event.commit.as_deref(), commit);
    event
}

#[tokio::test]
async fn live_signed_issue_comment_review_push_and_pull_request_deliveries() {
    let Some(bin) = forgejo_bin() else {
        eprintln!("skipped: no forgejo binary (PATH or HGL_FORGEJO_BIN)");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (_forge, api, web, token) = start(&bin, dir.path());
    let ini = dir.path().join("app.ini");
    run(
        &bin,
        &ini,
        dir.path(),
        &[
            "admin",
            "user",
            "create",
            "--username",
            "reviewer",
            "--email",
            "reviewer@users.invalid",
            "--random-password",
            "--must-change-password=false",
        ],
    );
    let access_token = |user: &str, scope: &str| {
        run(
            &bin,
            &ini,
            dir.path(),
            &[
                "admin",
                "user",
                "generate-access-token",
                "--username",
                user,
                "--token-name",
                "fixture",
                "--scopes",
                scope,
                "--raw",
            ],
        )
    };
    let reader = access_token("fleet", "read:repository");
    let reviewer = access_token("reviewer", "write:repository");
    let secret_file = write_secret_file(dir.path(), "webhook.secret", SECRET);
    let token_file = write_secret_file(dir.path(), "forge.token", &reader);
    let mut cfg = config(&web, &api, &secret_file, &token_file);
    cfg.forge
        .as_mut()
        .unwrap()
        .webhooks
        .get_mut("adaptor")
        .unwrap()
        .events = EVENTS.iter().map(|event| (*event).into()).collect();
    cfg.validate().unwrap();

    let mut registry = Registry::default();
    let admin_cred = issue(&mut registry, "fixture-admin", Role::Admin);
    let adaptor_cred = issue(&mut registry, "forge-adaptor", Role::ForgeAdaptor);
    let store = dir.path().join("jetstream");
    std::fs::create_dir(&store).unwrap();
    let hub =
        HubOptions::conf(render_conf("127.0.0.1", 0, &store, &Auth::Users(&registry))).start();
    let admin = Bus::connect_with(hub.url(), Some(admin_cred))
        .await
        .unwrap();
    admin.provision().await.unwrap();
    let ingress = Bus::connect_with(hub.url(), Some(adaptor_cred))
        .await
        .unwrap();
    let receiver = Receiver::bind(&cfg, "adaptor", ingress).await.unwrap();
    let url = format!("http://{}/merges", receiver.local_addr().unwrap());
    let stats = receiver.stats();
    let (stop, done) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(receiver.serve(async {
        let _ = done.await;
    }));

    let forge = ForgeApi {
        http: Http::new().unwrap(),
        api: &api,
        token: &token,
    };
    call(
        &forge.http,
        &api,
        &token,
        Method::Post,
        "user/repos",
        json!({
            "name": "alpha", "private": true, "auto_init": true, "default_branch": "main"
        }),
    )
    .await;
    forge
        .call(
            Method::Post,
            "hooks",
            json!({
                "type": "forgejo", "active": true, "events": EVENTS,
                "config": {"url": url, "content_type": "json", "secret": SECRET}
            }),
        )
        .await;

    let issue = forge
        .call(Method::Post, "issues", json!({"title": "fixture"}))
        .await;
    let number = issue["number"].as_u64().unwrap();
    let issue_path = format!("issues/{number}");
    observed(
        &admin,
        &stats,
        ForgeFact::IssueOpened { number },
        None,
        None,
    )
    .await;

    let edited = forge
        .call(Method::Patch, &issue_path, json!({"title": "edited"}))
        .await;
    let revision = Revision::new(edited["updated_at"].as_str().unwrap(), &["edited", ""]).unwrap();
    observed(
        &admin,
        &stats,
        ForgeFact::IssueEdited { number, revision },
        None,
        None,
    )
    .await;

    let label = forge
        .call(
            Method::Post,
            "labels",
            json!({"name": "fixture", "color": "abcdef"}),
        )
        .await;
    let label = label["id"].as_u64().unwrap();
    forge
        .call(
            Method::Post,
            &format!("{issue_path}/labels"),
            json!({"labels": [label]}),
        )
        .await;
    let labelled = wait_for("the signed issue label change", async || {
        assert_eq!(stats.rejected(), 0);
        let message = admin
            .event_next(&EventKind::Issue.subject(), 0)
            .await
            .unwrap()?;
        let mut seq = message.seq;
        while let Some(message) = admin
            .event_next(&EventKind::Issue.subject(), seq)
            .await
            .unwrap()
        {
            seq = message.seq;
            let event: Event = serde_json::from_slice(&message.payload).unwrap();
            if matches!(&event.forge, Some(ForgeFact::IssueLabelled { .. })) {
                return Some(event);
            }
        }
        None
    })
    .await;
    labelled.check().unwrap();
    assert!(matches!(labelled.forge, Some(ForgeFact::IssueLabelled {
        number: n, labels, ..
    }) if n == number && labels == vec![label]));

    let comment = forge
        .call(
            Method::Post,
            &format!("{issue_path}/comments"),
            json!({"body": "comment"}),
        )
        .await;
    let comment = comment["id"].as_u64().unwrap();
    observed(
        &admin,
        &stats,
        ForgeFact::CommentCreated { number, comment },
        None,
        None,
    )
    .await;
    let comment_path = format!("issues/comments/{comment}");
    let edited = forge
        .call(Method::Patch, &comment_path, json!({"body": "changed"}))
        .await;
    let revision = Revision::new(edited["updated_at"].as_str().unwrap(), &["changed"]).unwrap();
    observed(
        &admin,
        &stats,
        ForgeFact::CommentEdited {
            number,
            comment,
            revision,
        },
        None,
        None,
    )
    .await;
    forge.call(Method::Delete, &comment_path, Value::Null).await;
    observed(
        &admin,
        &stats,
        ForgeFact::CommentDeleted { number, comment },
        None,
        None,
    )
    .await;

    let closed = forge
        .call(Method::Patch, &issue_path, json!({"state": "closed"}))
        .await;
    let closed_at = timestamp(closed["closed_at"].as_str().unwrap()).unwrap();
    observed(
        &admin,
        &stats,
        ForgeFact::IssueClosed { number, closed_at },
        None,
        None,
    )
    .await;

    forge
        .call(
            Method::Post,
            "contents",
            json!({
                "branch": "main", "new_branch": "feature", "message": "feature",
                "files": [file("feature.txt", "feature\n")]
            }),
        )
        .await;
    let pr = forge
        .call(
            Method::Post,
            "pulls",
            json!({
                "head": "feature", "base": "main", "title": "ordinary close"
            }),
        )
        .await;
    let pr = pr["number"].as_u64().unwrap();
    let pr_path = format!("pulls/{pr}");
    let first = forge.get(&pr_path).await;
    let head = first["head"]["sha"].as_str().unwrap();
    observed(
        &admin,
        &stats,
        ForgeFact::PullRequestOpened,
        Some(pr),
        Some(head),
    )
    .await;

    forge
        .call(
            Method::Put,
            "collaborators/reviewer",
            json!({"permission": "write"}),
        )
        .await;
    let made_review = call(
        &forge.http,
        &api,
        &reviewer,
        Method::Post,
        &format!("{REPO}/{pr_path}/reviews"),
        json!({
            "event": "APPROVED", "commit_id": head, "body": "verified"
        }),
    )
    .await;
    let review = made_review["id"].as_u64().unwrap();
    let expected_review = ForgeFact::Review {
        review,
        verdict: ReviewVerdict::Approved,
    };
    let original = observed(&admin, &stats, expected_review, Some(pr), Some(head)).await;

    forge.add_file("feature", "next.txt").await;
    let later = forge.get(&pr_path).await;
    let later_head = later["head"]["sha"].as_str().unwrap();
    assert_ne!(later_head, head);
    observed(
        &admin,
        &stats,
        ForgeFact::Push {
            reference: "refs/heads/feature".into(),
            before: head.into(),
        },
        None,
        Some(later_head),
    )
    .await;
    observed(
        &admin,
        &stats,
        ForgeFact::PullRequestSynchronized,
        Some(pr),
        Some(later_head),
    )
    .await;

    let edited = forge
        .call(Method::Patch, &pr_path, json!({"title": "edited PR"}))
        .await;
    let revision = Revision::new(
        edited["updated_at"].as_str().unwrap(),
        &["edited PR", "", "main"],
    )
    .unwrap();
    observed(
        &admin,
        &stats,
        ForgeFact::PullRequestEdited { revision },
        Some(pr),
        Some(later_head),
    )
    .await;

    forge
        .call(Method::Patch, &pr_path, json!({"state": "closed"}))
        .await;
    let closed = forge.get(&pr_path).await;
    let closed_at = timestamp(closed["closed_at"].as_str().unwrap()).unwrap();
    observed(
        &admin,
        &stats,
        ForgeFact::PullRequestClosed { closed_at },
        Some(pr),
        Some(later_head),
    )
    .await;
    assert!(
        admin
            .event_next(&EventKind::Merged.subject(), 0)
            .await
            .unwrap()
            .is_none()
    );

    let replay = json!({
        "action": "reviewed", "repository": {"full_name": "fleet/alpha"},
        "number": pr, "pull_request": closed, "sender": made_review["user"],
        "commit_id": "", "review": {"type": "pull_request_review_approved", "content": "verified"}
    })
    .to_string();
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(WATCHDOG)
        .build()
        .unwrap();
    let review_subject = EventKind::Review.subject();
    let before = admin.event_next(&review_subject, 0).await.unwrap().unwrap();
    for delivery in ["replay", "different-delivery"] {
        assert_eq!(
            post(
                &http,
                &url,
                "pull_request_approved",
                delivery,
                &replay,
                Some(&sign(&replay))
            )
            .await,
            204
        );
    }
    assert_eq!(
        admin.event_find(&original.id).await.unwrap(),
        Some(original)
    );
    assert!(
        admin
            .event_next(&review_subject, before.seq)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(stats.rejected(), 0);

    stop.send(()).unwrap();
    tokio::time::timeout(WATCHDOG, server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
