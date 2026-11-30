use super::*;
use hgl_ai_proto::{Family, HostRecord, Role, Runtime, SeatRecord, utc_now_stamp};
use serde_json::json;

async fn history(bus: &Bus, settings: &crate::Settings, reviewer: &Seat, previous: &str) {
    register_pr_author(bus, "alpha").await;
    bus.host_put(&HostRecord {
        host: "test".into(),
        seats: vec![SeatRecord {
            seat: reviewer.clone(),
            role: Role::Reviewer,
            runtime: Runtime::Agy,
            family: Family::Claude,
            model: "claude-test".into(),
            effort: None,
            turn: None,
        }],
        memcap_gb: 64,
        work_root_free_gb: 200,
        updated_at: utc_now_stamp(),
        bridge: None,
        accounts_capable: false,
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

#[tokio::test]
async fn merge_only_ready_routes_to_prior_reviewer_and_queues_bot_once_after_restart() {
    let Some(hub) = hub() else { return };
    let bus = self::bus(&hub).await;
    let mut settings = settings();
    settings.repos = vec!["alpha".into()];
    settings.gates.entry("alpha".into()).or_default().train = true;
    let reviewer = Seat::new("r1").unwrap();
    settings.review_pools.insert(
        "alpha".into(),
        hgl_ai_config::ReviewPool {
            seats: vec![reviewer.clone()],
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
                format!("[codex] Ready: alpha#7 at {head} (merge only)"),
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
    let moved_main = FakeGh::default()
        .once("git/ref/heads/main", &main_ref)
        .on(
            "git/ref/heads/main",
            &json!({"object": {"sha": stale_main}}).to_string(),
        )
        .on(
            "pulls/7",
            &fixture("pr-open.json").replace(HEAD, &stale_main),
        );
    let moved_main = commit(moved_main, &stale_main, &previous, &main);
    crate::routing::round(&moved_main, &settings, &bus, &infos(&stale_main))
        .await
        .unwrap();
    assert_eq!(
        bus.routing_last(stale_seq).await.unwrap().unwrap().rule,
        "ready-merge-only-stale"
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
        "ready-merge-only-stale"
    );
    assert!(bus.state_keys("botreq.").await.unwrap().is_empty());

    let head = "1".repeat(40);
    let seq = bus.send(&ready("w1", &head)).await.unwrap().seq;
    let live_pr = fixture("pr-open.json").replace(HEAD, &head);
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
        .once("pulls/7", &live_pr)
        .fail("pulls/7", "gh: read interrupted (HTTP 502)")
        .on(
            "issues/7/comments",
            &mirror(&head, &settings.note_authors[0]),
        );
    assert!(
        crate::routing::round(&midway, &settings, &bus, &current_infos)
            .await
            .is_err()
    );
    let queued_event = bus.routing_last(seq).await.unwrap().unwrap();
    assert_eq!(bus.state_keys("botreq.").await.unwrap().len(), 1);
    assert!(
        bus.read_page(prior_reviewer, seq, 20)
            .await
            .unwrap()
            .0
            .is_empty()
    );

    let restarted = self::bus(&hub).await;
    let github = gh(&head, &previous).on("pulls/7", &live_pr).on(
        "issues/7/comments",
        &mirror(&head, &settings.note_authors[0]),
    );
    let (first, second) = tokio::join!(
        crate::routing::round(&github, &settings, &bus, &current_infos),
        crate::routing::round(&github, &settings, &restarted, &current_infos)
    );
    first.unwrap();
    second.unwrap();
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
    let requests = restarted.state_keys("botreq.").await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(
        restarted
            .state_get(&requests[0])
            .await
            .unwrap()
            .unwrap()
            .value
            .contains(&head)
    );

    // The exact requested predecessor is also valid when it is still stacked.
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
        .on(
            "pulls/7",
            &fixture("pr-open.json").replace(HEAD, &author_merge),
        )
        .on(
            "pulls/8",
            &fixture("pr-open.json")
                .replace(HEAD, &predecessor)
                .replace("\"number\": 7", "\"number\": 8"),
        );
    let github = commit(github, &author_merge, &previous, &predecessor).on(
        "issues/7/comments",
        &mirror(&author_merge, &settings.note_authors[0]),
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
