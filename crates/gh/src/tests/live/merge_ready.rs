use super::*;
use hgl_ai_proto::{Family, HostRecord, Role, Runtime, SeatRecord, utc_now_stamp};
use serde_json::json;

async fn history(bus: &Bus, settings: &crate::Settings, reviewer: &Seat, previous: &str) {
    register_pr_author(bus, "alpha").await;
    bus.host_put(&HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "test".into(),
        seats: vec![SeatRecord {
            profile: None,
            seat: reviewer.clone(),
            role: Role::Reviewer,
            runtime: Runtime::Agy,
            family: Family::Claude,
            model: "claude-test".into(),
            effort: None,
            turn: None,
            held: None,
            activity: None,
        }],
        memcap_gb: 64,
        work_root_free_gb: 200,
        min_free_gb: None,
        free_measured: false,
        updated_at: utc_now_stamp(),
        bridge: None,
        accounts_capable: false,
        seat_builds: None,
    })
    .await
    .unwrap();
    for head in [HEAD, previous] {
        let review = Note::new(
            settings.controller.clone(),
            reviewer.clone(),
            Kind::Review,
            "Review",
        );
        bus.send(&on_pr(review, head)).await.unwrap();
        let receipt = Note::new(
            reviewer.clone(),
            settings.controller.clone(),
            Kind::Receipt,
            fixture("receipt.json").replace(HEAD, head),
        );
        bus.send(&on_pr(receipt, head)).await.unwrap();
    }
}

fn on_pr(mut note: Note, head: &str) -> Note {
    note.repo = Some("alpha".into());
    note.issue = 7;
    note.head = Some(head.into());
    note
}

fn pr_at(settings: &crate::Settings, head: &str, main: &str) -> String {
    let mut pr = crate::testutil::tiered_pr(settings, head, main, &[]);
    for side in ["base", "head"] {
        pr[side]["repo"]["full_name"] = settings.full("alpha").into();
    }
    pr.to_string()
}

fn tier_reads(
    gh: FakeGh,
    settings: &crate::Settings,
    head: &str,
    main: &str,
    path: &str,
    labels: &[&str],
) -> FakeGh {
    gh.on(
        &format!("compare/{main}...{head}?per_page=1"),
        &json!({"files": [{"filename": path, "status":"modified","additions":1,"deletions":0}]}).to_string(),
    )
    .on("closingIssuesReferences", &json!({"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}).to_string())
    .on("/events?per_page=100", "[]")
    .on("issues/980", &json!({"number":980,"labels":labels.iter().map(|name| json!({"name":name})).collect::<Vec<_>>(),"repository_url":format!("https://api.github.com/repos/{}",settings.full("alpha"))}).to_string())
}

#[tokio::test]
async fn merge_only_ready_routes_to_prior_reviewer_without_queueing_the_bot() {
    let Some(hub) = hub() else { return };
    let bus = self::bus(&hub).await;
    let mut settings = settings();
    settings.repos = vec!["alpha".into()];
    let gate = settings.gates.entry("alpha".into()).or_default();
    gate.train = true;
    gate.tier3_paths = Some(vec!["sensitive/".into()]);
    let reviewer = Seat::new("r1").unwrap();
    settings.review_pools.insert(
        "alpha".into(),
        hgl_ai_config::ReviewPool {
            seats: vec![reviewer.clone()],
            tier3: Some(vec![Seat::new("r2").unwrap()]),
            ..Default::default()
        },
    );
    let previous = "a".repeat(40);
    let main = "b".repeat(40);
    history(&bus, &settings, &reviewer, &previous).await;
    let main_ref = json!({"object": {"sha": main}}).to_string();
    let ready = |sender, head: &str| {
        on_pr(
            Note::new(
                Seat::new(sender).unwrap(),
                settings.coord_seat.clone(),
                Kind::Ready,
                format!("[codex] Ready: alpha#7 at {head}\n\nMerge-only update."),
            ),
            head,
        )
    };
    let infos = |head: &str| {
        let batch = json!({"data": {
            "rateLimit": {"cost": 1, "remaining": 1000, "resetAt": "2100-01-01T00:00:00Z"},
            "r0": {"pullRequests": {"nodes": [{
                "number": 7, "headRefOid": head, "headRefName": "codex/980-format-patterns", "baseRefName": "main"
            }]}}
        }});
        crate::table::parse_batch(
            &batch,
            &settings.repos,
            &settings.review_bot,
            &settings.note_authors,
            &settings.owner,
            &utc_now_stamp(),
        )
        .unwrap()
        .0
    };
    let commit = |start: FakeGh, head: &str, first_parent: &str, second_parent: &str| {
        start.on(
            "git/commits/",
            &json!({"sha": head, "parents": [{"sha": first_parent}, {"sha": second_parent}]})
                .to_string(),
        )
    };
    let gh = |head: &str, first_parent: &str| {
        commit(
            FakeGh::default().on("git/ref/heads/main", &main_ref),
            head,
            first_parent,
            &main,
        )
    };
    let mirror = |head: &str, author: &str| {
        json!([{
            "id": 7,
            "body": ready("w1", head).body,
            "user": {"login": author},
            "created_at": "2026-11-30T18:00:00Z",
        }])
        .to_string()
    };

    let foreign = "c".repeat(40);
    let no_gh = FakeGh::default();
    bus.send(&ready("w2", &foreign)).await.unwrap();
    crate::routing::round(&no_gh, &settings, &bus, &infos(&foreign))
        .await
        .unwrap();
    assert!(no_gh.calls().is_empty());

    let extra_commit = "d".repeat(40);
    let rejected = bus.send(&ready("w1", &extra_commit)).await.unwrap().seq;
    crate::routing::round(
        &gh(&extra_commit, &foreign),
        &settings,
        &bus,
        &infos(&extra_commit),
    )
    .await
    .unwrap();
    let controller = std::slice::from_ref(&settings.controller);
    let (forwarded, _) = bus.read_page(controller, rejected, 20).await.unwrap();
    assert!(
        forwarded
            .iter()
            .any(|item| item.note.body.contains("repeat review escalation"))
    );

    let stale = "e".repeat(40);
    let stale_seq = bus.send(&ready("w1", &stale)).await.unwrap().seq;
    let moved = fixture("pr-open.json").replace(HEAD, &"f".repeat(40));
    crate::routing::round(
        &gh(&stale, &previous).on("pulls/7", &moved),
        &settings,
        &bus,
        &infos(&stale),
    )
    .await
    .unwrap();
    let prior_reviewer = std::slice::from_ref(&reviewer);
    assert!(
        bus.read_page(prior_reviewer, stale_seq, 20)
            .await
            .unwrap()
            .0
            .is_empty()
    );
    let stale_main = "2".repeat(40);
    let stale_seq = bus.send(&ready("w1", &stale_main)).await.unwrap().seq;
    let lock = LandLock::acquire(&bus, "alpha", "concurrent landing", Duration::ZERO)
        .await
        .unwrap();
    let waiting = crate::routing::round(
        &gh(&stale_main, &previous),
        &settings,
        &bus,
        &infos(&stale_main),
    )
    .await;
    assert!(matches!(waiting, Err(Error::Locked(_))));
    let pending = bus.state_get("coord.routing").await.unwrap().unwrap().value;
    lock.release().await;
    let moved_main = FakeGh::default()
        .on(
            "git/ref/heads/main",
            &json!({"object": {"sha": stale_main}}).to_string(),
        )
        .on(
            "pulls/7",
            &fixture("pr-open.json").replace(HEAD, &stale_main),
        );
    crate::routing::round(&moved_main, &settings, &bus, &infos(&stale_main))
        .await
        .unwrap();
    assert_eq!(
        bus.routing_last(stale_seq).await.unwrap().unwrap().rule,
        "ready-merge-only-forward"
    );
    bus.state_put("coord.routing", &pending).await.unwrap();
    crate::routing::round(&FakeGh::default(), &settings, &bus, &infos(&stale_main))
        .await
        .unwrap();
    let forwarded = bus.read_page(controller, stale_seq, 20).await.unwrap().0;
    assert_eq!(
        forwarded
            .iter()
            .filter(|item| item.note.kind == Kind::Ready
                && item.note.head.as_deref() == Some(&stale_main))
            .count(),
        1
    );
    let short = "8".repeat(40);
    let short_seq = bus.send(&ready("w1", &short)).await.unwrap().seq;
    let short_mirror = mirror(&short, &settings.note_authors[0]).replace(&short, &short[..7]);
    let github = gh(&short, &previous)
        .on("pulls/7", &pr_at(&settings, &short, &main))
        .on("issues/7/comments", &short_mirror);
    let github = tier_reads(github, &settings, &short, &main, "src/changed.rs", &[]);
    crate::routing::round(&github, &settings, &bus, &infos(&short))
        .await
        .unwrap();
    assert_eq!(
        bus.routing_last(short_seq).await.unwrap().unwrap().rule,
        "ready-merge-only-forward"
    );

    let untrusted = "5".repeat(40);
    let untrusted_seq = bus.send(&ready("w1", &untrusted)).await.unwrap().seq;
    let github = gh(&untrusted, &previous)
        .on(
            "pulls/7",
            &fixture("pr-open.json").replace(HEAD, &untrusted),
        )
        .on("issues/7/comments", &mirror(&untrusted, "stranger"));
    crate::routing::round(&github, &settings, &bus, &infos(&untrusted))
        .await
        .unwrap();
    assert_eq!(
        bus.routing_last(untrusted_seq).await.unwrap().unwrap().rule,
        "ready-merge-only-forward"
    );
    for (sha, path, labels, rule) in [
        (
            "6",
            "sensitive/changed.rs",
            &[][..],
            "ready-merge-only-forward",
        ),
        ("7", "src/changed.rs", &["risk-high"][..], "ready-risk-high"),
    ] {
        let head = sha.repeat(40);
        let seq = bus.send(&ready("w1", &head)).await.unwrap().seq;
        let github = gh(&head, &previous)
            .on("pulls/7", &pr_at(&settings, &head, &main))
            .on(
                "issues/7/comments",
                &mirror(&head, &settings.note_authors[0]),
            );
        let github = tier_reads(github, &settings, &head, &main, path, labels);
        crate::routing::round(&github, &settings, &bus, &infos(&head))
            .await
            .unwrap();
        assert_eq!(bus.routing_last(seq).await.unwrap().unwrap().rule, rule);
        assert!(
            bus.read_page(controller, seq, 20)
                .await
                .unwrap()
                .0
                .iter()
                .any(|item| item.note.kind == Kind::Ready
                    && item.note.head.as_deref() == Some(&head))
        );
        assert!(
            bus.read_page(prior_reviewer, seq, 20)
                .await
                .unwrap()
                .0
                .is_empty()
        );
    }
    assert!(bus.state_keys("botreq.").await.unwrap().is_empty());

    let head = "1".repeat(40);
    let seq = bus.send(&ready("w1", &head)).await.unwrap().seq;
    let live_pr = pr_at(&settings, &head, &main);
    let ended = gh(&head, &previous).fail("pulls/7", "gh: read interrupted (HTTP 502)");
    let current_infos = infos(&head);
    assert!(
        crate::routing::round(&ended, &settings, &bus, &current_infos)
            .await
            .is_err()
    );
    let planned = bus.state_get("coord.routing").await.unwrap().unwrap().value;
    assert!(planned.contains("MergeReview"));
    assert!(bus.routing_last(seq).await.unwrap().is_none());

    let midway = gh(&head, &previous)
        .on("pulls/7", &live_pr)
        .fail("issues/7/comments", "gh: read interrupted (HTTP 502)");
    assert!(
        crate::routing::round(&midway, &settings, &bus, &current_infos)
            .await
            .is_err()
    );
    assert!(bus.routing_last(seq).await.unwrap().is_none());
    assert!(bus.state_keys("botreq.").await.unwrap().is_empty());
    assert!(
        bus.read_page(prior_reviewer, seq, 20)
            .await
            .unwrap()
            .0
            .is_empty()
    );

    let restarted = self::bus(&hub).await;
    let threads = json!({"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[{
        "id":"PRRT_mr_1","isResolved":false,"comments":{"nodes":[{
            "author":{"login":settings.review_bot,"__typename":"Bot"},"originalCommit":{"oid":head},
            "url":"https://github.com/owner/alpha/pull/7#discussion_r739"
        }]}
    }]}}}}});
    let github = gh(&head, &previous)
        .on("pulls/7", &live_pr)
        .on(
            "issues/7/comments",
            &mirror(&head, &settings.note_authors[0]),
        )
        .on("reviewThreads", &threads.to_string());
    let github = tier_reads(github, &settings, &head, &main, "src/changed.rs", &[]);
    let (first, second) = tokio::join!(
        Box::pin(crate::routing::round(
            &github,
            &settings,
            &bus,
            &current_infos
        )),
        Box::pin(crate::routing::round(
            &github,
            &settings,
            &restarted,
            &current_infos
        ))
    );
    first.unwrap();
    second.unwrap();
    let queued_event = restarted.routing_last(seq).await.unwrap().unwrap();
    // Lose the cursor once more, after the effect was acknowledged.
    restarted
        .state_put("coord.routing", &planned)
        .await
        .unwrap();
    crate::routing::round(&github, &settings, &restarted, &current_infos)
        .await
        .unwrap();
    let reviews = restarted
        .read_page(prior_reviewer, seq, 20)
        .await
        .unwrap()
        .0;
    assert_eq!(reviews.len(), 1);
    let event = restarted.routing_last(seq).await.unwrap().unwrap();
    assert_eq!(event.id, queued_event.id);
    assert_eq!(event.rule, "ready-merge-only-review");
    assert_eq!(event.to.as_deref(), Some(reviewer.as_str()));
    assert_eq!(reviews[0].note.head.as_deref(), Some(head.as_str()));
    assert!(reviews[0].note.body.contains(&format!(
        "Review only the merge of {main} and its resolution since {previous}"
    )));
    assert!(reviews[0].note.body.contains("#discussion_r739"));
    assert!(restarted.state_keys("botreq.").await.unwrap().is_empty());

    // An exact predecessor that landed may still be present in the train snapshot.
    let predecessor = "3".repeat(40);
    let author_merge = "4".repeat(40);
    let lock = LandLock::acquire(&bus, "alpha", "test train", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = crate::train::read(&bus, "alpha").await.unwrap();
    for (pr, sha, asked) in [
        (8, &predecessor, None),
        (7, &previous, Some(predecessor.clone())),
    ] {
        snapshot.train.cars.push(crate::train::Car {
            pr,
            own: sha.clone(),
            head: sha.clone(),
            asked,
            ready_at: utc_now_stamp(),
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            ahead: None,
            merge: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
    }
    crate::train::write(&bus, "alpha", &lock, &mut snapshot)
        .await
        .unwrap();
    lock.release().await;
    let github = FakeGh::default()
        .on("git/ref/heads/main", &main_ref)
        .on("pulls/7", &pr_at(&settings, &author_merge, &main))
        .on(
            "pulls/8",
            &fixture("pr-merged.json")
                .replace(HEAD, &predecessor)
                .replace("\"number\": 7", "\"number\": 8"),
        )
        .on(
            &format!("compare/{predecessor}...{main}"),
            r#"{"status":"ahead"}"#,
        );
    let github = commit(github, &author_merge, &previous, &predecessor).on(
        "issues/7/comments",
        &mirror(&author_merge, &settings.note_authors[0]),
    );
    let github = tier_reads(
        github,
        &settings,
        &author_merge,
        &main,
        "src/changed.rs",
        &[],
    );
    let seq = bus.send(&ready("w1", &author_merge)).await.unwrap().seq;
    crate::routing::round(&github, &settings, &bus, &infos(&author_merge))
        .await
        .unwrap();
    let (reviews, _) = bus.read_page(prior_reviewer, seq, 20).await.unwrap();
    assert_eq!(reviews.len(), 1);
    assert!(
        reviews[0]
            .note
            .body
            .contains(&format!("Review only the merge of {predecessor}"))
    );
}
