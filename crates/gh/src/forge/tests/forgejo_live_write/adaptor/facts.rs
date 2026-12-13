use hgl_ai_proto::events::forge::{ForgeFact, ReviewVerdict, Revision, timestamp};

use super::*;

const REPO: &str = "repos/fleet/alpha";
const ZERO: &str = "0000000000000000000000000000000000000000";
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

async fn synchronized(bus: &Bus) -> Vec<Event> {
    let subject = EventKind::PullRequest.subject();
    let mut seq = 0;
    let mut events = Vec::new();
    while let Some(message) = bus.event_next(&subject, seq).await.unwrap() {
        seq = message.seq;
        let event: Event = serde_json::from_slice(&message.payload).unwrap();
        if matches!(
            &event.forge,
            Some(ForgeFact::PullRequestSynchronized { .. })
        ) {
            event.check().unwrap();
            events.push(event);
        }
    }
    events
}

async fn wait_for_sync(
    bus: &Bus,
    stats: &crate::forge::forgejo::adaptor::Stats,
    commit: &str,
    count: usize,
) -> Vec<Event> {
    wait_for("recorded PR head updates", async || {
        assert_eq!(stats.rejected(), 0);
        let events = synchronized(bus).await;
        let matching = events
            .iter()
            .filter(|event| event.commit.as_deref() == Some(commit));
        (matching.count() >= count).then_some(events)
    })
    .await
}

fn git(dir: &Path, (user, token): (&str, &str), args: &[&str]) -> String {
    let auth = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{token}"));
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "http.extraHeader")
        .env("GIT_CONFIG_VALUE_0", format!("Authorization: Basic {auth}"))
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "fixture git {} failed: {}",
        args[0],
        output.status
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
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
    let access_token = |user: &str, name: &str, scope: &str| {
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
                name,
                "--scopes",
                scope,
                "--raw",
            ],
        )
    };
    let reader = access_token("reviewer", "fixture-read", "read:repository,read:issue");
    let reviewer = access_token("reviewer", "fixture-review", "write:repository");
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
    let reviews = format!("{pr_path}/reviews");
    let draft = forge
        .call(
            Method::Post,
            &reviews,
            json!({
                "commit_id": head, "body": "private draft"
            }),
        )
        .await;
    assert_eq!(draft["state"], "PENDING");
    let made_review = call(
        &forge.http,
        &api,
        &reviewer,
        Method::Post,
        &format!("{REPO}/{reviews}"),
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
    let auth = format!("token {reader}");
    let listed = forge
        .http
        .send(HttpRequest::get(
            &format!("{api}/{REPO}/{reviews}?page=0"),
            http::JSON,
            Some(&auth),
            1 << 20,
        ))
        .await
        .unwrap();
    assert_eq!(listed.status, 200);
    assert_eq!(listed.header("x-total-count"), Some("2"));
    let visible: Value = serde_json::from_str(&listed.body).unwrap();
    assert_eq!(visible.as_array().unwrap().len(), 1);
    assert_eq!(visible[0]["id"].as_u64(), Some(review));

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
            after: later_head.into(),
        },
        None,
        Some(later_head),
    )
    .await;
    wait_for_sync(&admin, &stats, later_head, 1).await;
    forge.add_file("feature", "third.txt").await;
    let third = forge.get(&pr_path).await;
    let third_head = third["head"]["sha"].as_str().unwrap();
    assert_ne!(third_head, later_head);
    wait_for_sync(&admin, &stats, third_head, 1).await;

    let owner = ("fleet", token.as_str());
    git(
        dir.path(),
        owner,
        &[
            "clone",
            "--no-checkout",
            &format!("{web}/fleet/alpha.git"),
            "push-fixture",
        ],
    );
    let checkout = dir.path().join("push-fixture");
    git(
        &checkout,
        owner,
        &[
            "push",
            "--force",
            "origin",
            &format!("{later_head}:refs/heads/feature"),
        ],
    );
    let updates = wait_for_sync(&admin, &stats, later_head, 2).await;
    assert_eq!(
        updates
            .iter()
            .map(|event| event.commit.as_deref().unwrap())
            .collect::<Vec<_>>(),
        [later_head, third_head, later_head],
    );
    assert_ne!(updates[0].id, updates[2].id);

    git(
        &checkout,
        owner,
        &[
            "push",
            "--force",
            "origin",
            &format!("{head}:refs/heads/feature"),
        ],
    );
    let updates = wait_for_sync(&admin, &stats, head, 1).await;
    assert_eq!(
        updates
            .iter()
            .map(|event| event.commit.as_deref().unwrap())
            .collect::<Vec<_>>(),
        [later_head, third_head, later_head, head],
    );
    assert!(updates.iter().all(|event| event.pr == Some(pr)));

    git(&checkout, owner, &["tag", "lightweight", later_head]);
    git(
        &checkout,
        owner,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@users.invalid",
            "tag",
            "-a",
            "annotated",
            "-m",
            "fixture",
            later_head,
        ],
    );
    let annotated = git(&checkout, owner, &["rev-parse", "refs/tags/annotated"]);
    assert_ne!(annotated, later_head);
    git(
        &checkout,
        owner,
        &[
            "push",
            "origin",
            "refs/tags/lightweight",
            "refs/tags/annotated",
        ],
    );
    for (tag, after) in [("lightweight", later_head), ("annotated", &annotated)] {
        observed(
            &admin,
            &stats,
            ForgeFact::Push {
                reference: format!("refs/tags/{tag}"),
                before: ZERO.into(),
                after: after.into(),
            },
            None,
            Some(later_head),
        )
        .await;
    }

    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(WATCHDOG)
        .build()
        .unwrap();
    let after_return = forge.get(&pr_path).await;
    let replay_sync = json!({
        "action": "synchronized", "repository": {"full_name": "fleet/alpha"},
        "number": pr, "pull_request": after_return, "sender": first["user"],
    })
    .to_string();
    assert_eq!(
        post(
            &http,
            &url,
            "pull_request",
            "sync-replay",
            &replay_sync,
            Some(&sign(&replay_sync))
        )
        .await,
        204
    );
    assert_eq!(synchronized(&admin).await, updates);

    forge
        .call(Method::Delete, &format!("{reviews}/{review}"), Value::Null)
        .await;
    let replacement = call(
        &forge.http,
        &api,
        &reviewer,
        Method::Post,
        &format!("{REPO}/{reviews}"),
        json!({
            "event": "APPROVED", "commit_id": later_head, "body": "verified"
        }),
    )
    .await;
    let replacement_id = replacement["id"].as_u64().unwrap();
    assert_ne!(replacement_id, review);
    let replacement = observed(
        &admin,
        &stats,
        ForgeFact::Review {
            review: replacement_id,
            verdict: ReviewVerdict::Approved,
        },
        Some(pr),
        Some(later_head),
    )
    .await;
    let replacement_subject = EventKind::Review.subject();
    let first_review = admin
        .event_next(&replacement_subject, 0)
        .await
        .unwrap()
        .unwrap();
    let second_review = admin
        .event_next(&replacement_subject, first_review.seq)
        .await
        .unwrap()
        .unwrap();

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
        Some(head),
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
        Some(head),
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
        "number": pr, "pull_request": first, "sender": made_review["user"],
        "commit_id": "", "review": {"type": "pull_request_review_approved", "content": "verified"}
    })
    .to_string();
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
    assert_eq!(
        admin.event_find(&replacement.id).await.unwrap(),
        Some(replacement)
    );
    assert!(
        admin
            .event_next(&replacement_subject, second_review.seq)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(stats.rejected(), 0);

    // Open a PR whose head is already on the base. It has no creation push
    // row. The opener's first real update must still be delivered.
    let main = git(&checkout, owner, &["rev-parse", "refs/remotes/origin/main"]);
    git(
        &checkout,
        owner,
        &["push", "origin", &format!("{main}:refs/heads/even")],
    );
    wait_for("the branch's initial activity record", async || {
        let feed = forge.get("activities/feeds?page=1&limit=50").await;
        feed.as_array()
            .unwrap()
            .iter()
            .any(|action| {
                action["ref_name"] == "refs/heads/even"
                    && action["content"]
                        .as_str()
                        .and_then(|body| serde_json::from_str::<Value>(body).ok())
                        .is_some_and(|push| push["HeadCommit"]["Sha1"] == main)
            })
            .then_some(())
    })
    .await;
    let even = forge
        .call(
            Method::Post,
            "pulls",
            json!({
                "head": "even", "base": "main", "title": "opened even with base",
            }),
        )
        .await;
    let even_pr = even["number"].as_u64().unwrap();
    let even_path = format!("pulls/{even_pr}");
    let timeline_path = format!("issues/{even_pr}/timeline?page=0");
    assert_eq!(even["head"]["sha"], even["base"]["sha"]);
    let timeline = forge.get(&timeline_path).await;
    assert!(
        timeline.is_null()
            || timeline
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["type"] != "pull_push")
    );
    forge.add_file("even", "first-real-push.txt").await;
    let first_real = forge.get(&even_path).await;
    let first_head = first_real["head"]["sha"].as_str().unwrap();
    let complete = wait_for_sync(&admin, &stats, first_head, 1).await;
    assert_eq!(complete.len(), 5);
    assert_eq!(&complete[..4], &updates);
    assert_eq!(complete[4].pr, Some(even_pr));
    let timeline = forge.get(&timeline_path).await;
    let push = timeline
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["type"] == "pull_push")
        .unwrap();
    assert_eq!(
        complete[4].forge,
        Some(ForgeFact::PullRequestSynchronized {
            push: push["id"].as_u64().unwrap(),
        })
    );
    assert_eq!(complete[4].commit.as_deref(), Some(first_head));
    let first_replay = json!({
        "action": "synchronized", "repository": {"full_name": "fleet/alpha"},
        "number": even_pr, "pull_request": forge.get(&even_path).await, "sender": even["user"],
    })
    .to_string();
    assert_eq!(
        post(
            &http,
            &url,
            "pull_request",
            "first-real-replay",
            &first_replay,
            Some(&sign(&first_replay))
        )
        .await,
        204
    );
    assert_eq!(synchronized(&admin).await, complete);

    // Advance the base past two commits and then push both from different
    // users. Their PR timeline ranges are empty. Forgejo updates the PR for
    // each push on a goroutine of its own and drops a push row it fails to
    // write (for one, when a concurrent push holds the PR's head ref), so the
    // second push waits until the first is recorded and delivered (hgl-ai#1920).
    let omitted_rows = async |n: usize| {
        wait_for("the omitted pushes on the PR timeline", async || {
            let timeline = forge.get(&timeline_path).await;
            let omitted =
                timeline
                    .as_array()?
                    .iter()
                    .filter(|row| {
                        row["type"] == "pull_push"
                            && serde_json::from_str::<Value>(row["body"].as_str().unwrap()).unwrap()
                                ["commit_ids"]
                                == json!([])
                    })
                    .cloned()
                    .collect::<Vec<_>>();
            (omitted.len() >= n).then_some(omitted)
        })
        .await
    };
    git(&checkout, owner, &["fetch", "origin", "even"]);
    git(
        &checkout,
        owner,
        &["push", "origin", &format!("{first_head}:refs/heads/main")],
    );
    forge.add_file("main", "base-only-b.txt").await;
    forge.add_file("main", "base-only-c.txt").await;
    git(&checkout, owner, &["fetch", "origin", "main"]);
    let base_c = git(&checkout, owner, &["rev-parse", "refs/remotes/origin/main"]);
    let base_b = git(
        &checkout,
        owner,
        &["rev-parse", "refs/remotes/origin/main^"],
    );
    git(
        &checkout,
        owner,
        &["push", "origin", &format!("{base_b}:refs/heads/even")],
    );
    wait_for(
        "the first unresolved native synchronization delivery",
        async || (stats.rejected() >= 1).then_some(()),
    )
    .await;
    assert_eq!(stats.rejected(), 1);
    assert_eq!(omitted_rows(1).await.len(), 1);
    git(
        &checkout,
        ("reviewer", &reviewer),
        &["push", "origin", &format!("{base_c}:refs/heads/even")],
    );
    wait_for(
        "both unresolved native synchronization deliveries",
        async || (stats.rejected() >= 2).then_some(()),
    )
    .await;
    assert_eq!(stats.rejected(), 2);
    let omitted = omitted_rows(2).await;
    assert_eq!(omitted.len(), 2);
    let snapshot = forge.get(&even_path).await;
    assert_eq!(snapshot["head"]["sha"], base_c);
    for (delivery, sender) in [
        ("first-base-only-replay", &even["user"]),
        ("second-base-only-replay", &made_review["user"]),
    ] {
        assert!(omitted.iter().any(|row| row["user"]["id"] == sender["id"]));
        let replay = json!({
            "action": "synchronized", "repository": {"full_name": "fleet/alpha"},
            "number": even_pr, "pull_request": snapshot, "sender": sender,
        })
        .to_string();
        assert_eq!(
            post(
                &http,
                &url,
                "pull_request",
                delivery,
                &replay,
                Some(&sign(&replay))
            )
            .await,
            502
        );
    }
    let mut stale = after_return;
    stale["head"]["sha"] = json!(third_head);
    let conflicting = json!({
        "action": "synchronized", "repository": {"full_name": "fleet/alpha"},
        "number": pr, "pull_request": stale, "sender": even["user"],
    })
    .to_string();
    for delivery in [
        "older-match-with-conflict",
        "older-match-with-conflict-replay",
    ] {
        assert_eq!(
            post(
                &http,
                &url,
                "pull_request",
                delivery,
                &conflicting,
                Some(&sign(&conflicting))
            )
            .await,
            502
        );
    }
    assert_eq!(stats.rejected(), 6);
    assert_eq!(synchronized(&admin).await, complete);

    stop.send(()).unwrap();
    tokio::time::timeout(WATCHDOG, server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
