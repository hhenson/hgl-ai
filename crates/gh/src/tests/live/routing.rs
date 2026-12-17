use super::*;

#[tokio::test]
async fn manual_sendback_carries_the_split_pr_branch_and_refuses_an_intervening_push() {
    use hgl_ai_proto::{Kind, TaskKey};

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    register_pr_author(&b, "alpha").await;
    let mut child = b.trees().await.unwrap().pop().unwrap();
    child.seat = Seat::new("w6").unwrap();
    child.task = TaskKey {
        repo: "alpha".into(),
        issue: 7,
    };
    child.branch = Some("codex/q7-title-derived".into());
    b.tree_put(&child).await.unwrap();
    let pr = fixture("pr-open.json");
    let opts = crate::verdict::VerdictOpts {
        kind: Kind::Sendback,
        to: Vec::new(),
        issue: None,
        body: "Fix the regression.".into(),
        class: None,
        comment: false,
        dry_run: false,
    };
    let moved = pr.replace(HEAD, &"b".repeat(40));
    let gh = FakeGh::default()
        .once("pulls/7", &pr)
        .on("pulls/7", &moved)
        .on("issues/7/comments", "[]");
    let result = crate::verdict::verdict(&gh, &s, Some(&b), "alpha", 7, HEAD, &opts)
        .await
        .unwrap();
    assert!(matches!(result, crate::verdict::VerdictOutcome::Refused(_)));
    let gh = FakeGh::default()
        .on("pulls/7", &pr)
        .on("issues/7/comments", "[]");
    let result = crate::verdict::verdict(&gh, &s, Some(&b), "alpha", 7, HEAD, &opts)
        .await
        .unwrap();
    assert!(matches!(result, crate::verdict::VerdictOutcome::Sent(_)));
    let notes = b
        .read_notes(
            &[child.seat, Seat::new("w1").unwrap()],
            1,
            10,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    let note = &notes[0].note;
    assert_eq!(note.recipient.as_str(), "w6");
    assert_eq!(note.issue, 7);
    assert_eq!(note.head.as_deref(), Some(HEAD));
    assert_eq!(note.branch.as_deref(), Some("codex/980-format-patterns"));
}

#[tokio::test]
async fn coordinator_routes_first_findings_and_keeps_escalation_with_controller() {
    use hgl_ai_config::ReviewPool;
    use hgl_ai_proto::{
        Family, HostRecord, Note, ReviewReceipt, Role, Runtime, SeatRecord, TaskKey, TreeRecord,
        Verdict, utc_now_stamp,
    };

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.note_authors = vec!["fleet".into()];
    let seat = |name| Seat::new(name).unwrap();
    let (r1, r2, r3, w1, w2) = (seat("r1"), seat("r2"), seat("r3"), seat("w1"), seat("w2"));
    s.review_pools.insert(
        "alpha".into(),
        ReviewPool {
            seats: vec![r1.clone(), r2.clone(), r3.clone()],
            // These cases test the review sent at Ready: no review set window.
            review_window_minutes: 0,
            ..Default::default()
        },
    );
    let h = HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "test".into(),
        seats: [
            (&r1, Family::Claude),
            (&r2, Family::Gemini),
            (&r3, Family::Kimi),
        ]
        .into_iter()
        .map(|(reviewer, family)| SeatRecord {
            profile: None,
            seat: reviewer.clone(),
            role: Role::Reviewer,
            runtime: Runtime::Agy,
            family,
            model: family.to_string(),
            effort: None,
            turn: None,
            held: None,
            activity: None,
        })
        .collect(),
        memcap_gb: 64,
        work_root_free_gb: 200,
        min_free_gb: None,
        free_measured: false,
        updated_at: utc_now_stamp(),
        bridge: None,
        accounts_capable: false,
        seat_builds: None,
    };
    b.host_put(&h).await.unwrap();

    let tree = |seat: &Seat, handoff| TreeRecord {
        host: "test".into(),
        seat: seat.clone(),
        task: TaskKey {
            repo: "alpha".into(),
            issue: 980,
        },
        review: false,
        path: "tree".into(),
        branch: Some("codex/q980-fix".into()),
        created_at: utc_now_stamp(),
        size_bytes: 0,
        families: vec![Family::Kimi],
        class: None,
        class_seq: None,
        class_stream: None,
        created_stream: None,
        seq: Some(handoff),
        notes_stream: None,
        handoff_seq: Some(handoff),
        assign_seq: None,
        assign_done_stream: None,
        assign_done_seq: None,
        sequence_start: None,
    };
    b.tree_put(&tree(&w1, 1)).await.unwrap();

    let note = |kind, from: &Seat, to: &Seat, issue, head: &str, body: &str| {
        let mut n = Note::new(from.clone(), to.clone(), kind, body);
        n.repo = Some("alpha".into());
        n.issue = issue;
        n.head = Some(head.into());
        n
    };
    let read = |head: &str| {
        let response = serde_json::json!({
            "data": {
                "rateLimit": {"cost": 1, "remaining": 1000, "resetAt": "2100-01-01T00:00:00Z"},
                "r0": {"pullRequests": {"nodes": [
                    {"number": 7, "headRefOid": head, "headRefName": "codex/q980-fix", "baseRefName": "main"},
                    {"number": 8, "headRefOid": HEAD, "headRefName": "codex/q981-other", "baseRefName": "main"},
                    {"number": 9, "headRefOid": HEAD, "headRefName": "codex/q982-other", "baseRefName": "main"}
                ]}}
            }
        });
        crate::table::parse_batch(
            &response,
            &s.repos,
            &s.review_bot,
            &s.note_authors,
            &s.owner,
            &utc_now_stamp(),
        )
        .unwrap()
        .0
    };
    let ready = |from, head| {
        note(
            Kind::Ready,
            from,
            &s.coord_seat,
            980,
            head,
            "Ready to review",
        )
    };
    let receipt = |head: &str, verdict| {
        let body = serde_json::to_string(&ReviewReceipt {
            kind: hgl_ai_proto::ReceiptKind::Review,
            repo: "alpha".into(),
            pr: 7,
            head: head.into(),
            main: "a".repeat(40),
            review_base: None,
            reviewer: r2.clone(),
            family: Family::Gemini,
            model: "gemini-test".into(),
            verdict,
            evidence: "The retry loses a checkpoint.".into(),
            limitations: "Linux".into(),
            findings: Vec::new(),
            disputes: Default::default(),
        })
        .unwrap();
        note(Kind::Receipt, &r2, &s.coord_seat, 7, head, &body)
    };
    let threads = serde_json::json!({"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[{
        "id":"PRRT_rt_1","isResolved":false,"comments":{"nodes":[{
            "author":{"login":s.review_bot,"__typename":"Bot"},"originalCommit":{"oid":HEAD},
            "url":"https://github.com/owner/alpha/pull/7#discussion_r738"
        }]}
    }]}}}}});
    let no_gh = FakeGh::default().on("reviewThreads", &threads.to_string());
    b.send(&note(Kind::Review, &s.controller, &r1, 8, HEAD, "Queued"))
        .await
        .unwrap();
    let first = b.send(&ready(&w1, HEAD)).await.unwrap();
    crate::routing::round(&no_gh, &s, &b, &read(HEAD))
        .await
        .unwrap();
    let notes = b
        .read_notes(
            &[r1.clone(), r2.clone(), r3.clone(), s.controller.clone()],
            first.seq,
            10,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(notes.len(), 2);
    assert_eq!(
        notes[0].note.recipient, r2,
        "same-family r3 is ineligible and r1 has queued work"
    );
    assert_eq!(notes[0].note.kind, Kind::Review);
    assert_eq!(notes[0].note.issue, 7);
    assert_eq!(notes[0].note.head.as_deref(), Some(HEAD));
    assert!(notes[0].note.body.contains("#discussion_r738"));
    assert!(notes[1].note.body.contains("review by r2"));
    assert!(
        no_gh
            .calls()
            .iter()
            .all(|call| call.contains("reviewThreads"))
    );

    // Replaying the Ready does not queue a review bot request.
    let mut duplicate = ready(&w1, HEAD);
    duplicate.body.push_str("Same head.\n");
    b.send(&duplicate).await.unwrap();
    b.state_del("coord.routing").await.unwrap();
    crate::routing::round(&no_gh, &s, &b, &read(HEAD))
        .await
        .unwrap();
    assert!(b.state_get(state::KEY_PRS).await.unwrap().is_none());
    assert!(b.state_keys("botreq.").await.unwrap().is_empty());

    // GitHub accepts the comment but loses its response, leaving a pending sendback.
    let sequence = b.send(&receipt(HEAD, Verdict::Findings)).await.unwrap().seq;
    let pr = fixture("pr-open.json").replace("codex/980-format-patterns", "codex/q980-fix");
    let foreign = serde_json::json!([{
        "user": {"login": "foreign"},
        "body": format!("[coord] Sent back: alpha#7\n\n<!-- hgl-ai coordinator sendback {HEAD} {sequence} -->")
    }]);
    let gh = FakeGh::default()
        .on("comments?per_page", &foreign.to_string())
        .on("pulls/7", &pr)
        .fail("-X POST", "connection reset after sending the request");
    assert!(
        crate::routing::round(&gh, &s, &b, &read(HEAD))
            .await
            .is_err()
    );
    let inputs = gh.inputs.lock().unwrap().clone();
    assert_eq!(inputs.len(), 1);
    let mut posted: serde_json::Value = serde_json::from_str(&inputs[0].1).unwrap();
    posted["user"] = serde_json::json!({"login": "fleet"});
    assert!(
        posted["body"]
            .as_str()
            .unwrap()
            .contains("The retry loses a checkpoint.")
    );
    let events = b
        .history(
            hgl_ai_proto::STREAM_ROUTING,
            "hgl.routing.event.alpha.7",
            chrono::DateTime::UNIX_EPOCH,
            100,
        )
        .await
        .unwrap();
    let before: Vec<hgl_ai_proto::routing::RoutingEvent> = events
        .iter()
        .map(|e| serde_json::from_slice(&e.payload).unwrap())
        .filter(|e: &hgl_ai_proto::routing::RoutingEvent| e.trigger == sequence)
        .collect();
    assert_eq!(before.len(), 1, "decision precedes the failed comment");
    assert_eq!(before[0].to.as_deref(), Some("w1"));
    let checkpoint = b.state_get("coord.routing").await.unwrap().unwrap().value;
    let mut moved = tree(&w2, first.seq + 10);
    moved.task.issue = 981; // The new tree matches by branch, using its own task key.
    b.tree_put(&moved).await.unwrap();

    let recovered = FakeGh::default()
        .on(
            "comments?per_page",
            &serde_json::json!([posted]).to_string(),
        )
        .on("pulls/7", &pr);
    // The accepted comment is recoverable when the PR is still open at the same head,
    // even if the PR is missing from the batch.
    crate::routing::round(&recovered, &s, &b, &[])
        .await
        .unwrap();
    // Replaying after a lost checkpoint write recovers the already delivered recipient.
    b.state_put("coord.routing", &checkpoint).await.unwrap();
    crate::routing::round(&recovered, &s, &b, &read(HEAD))
        .await
        .unwrap();
    let events = b
        .history(
            hgl_ai_proto::STREAM_ROUTING,
            "hgl.routing.event.alpha.7",
            chrono::DateTime::UNIX_EPOCH,
            100,
        )
        .await
        .unwrap();
    let after: Vec<hgl_ai_proto::routing::RoutingEvent> = events
        .iter()
        .map(|e| serde_json::from_slice(&e.payload).unwrap())
        .filter(|e: &hgl_ai_proto::routing::RoutingEvent| e.trigger == sequence)
        .collect();
    assert_eq!(after.len(), 2, "replan creates one linked decision");
    assert_eq!(after[1].supersedes.as_deref(), Some(before[0].id.as_str()));
    assert_eq!(after[1].to.as_deref(), Some("w2"));
    let notes = b
        .read_notes(
            &[w1.clone(), w2.clone(), s.controller.clone()],
            sequence,
            10,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(notes.len(), 2);
    let sendback = &notes[0].note;
    assert_eq!((sendback.kind, &sendback.recipient), (Kind::Sendback, &w2));
    assert_eq!(sendback.task().as_ref(), Some(&moved.task));
    assert_eq!(sendback.head.as_deref(), Some(HEAD));
    assert_eq!(sendback.branch.as_deref(), Some("codex/q980-fix"));
    assert_eq!(sendback.class, None);
    assert!(
        notes[1]
            .note
            .body
            .contains(&format!("alpha#7 at {HEAD} → sendback to w2"))
    );
    assert_eq!(
        recovered.calls().len(),
        2,
        "read the accepted comment and current PR once without posting again"
    );

    // The earlier reviewer gets the rerun even though r1 would win the load tie.
    b.send(&note(Kind::Review, &s.controller, &r2, 8, HEAD, "Queued"))
        .await
        .unwrap();
    let w3 = seat("w3");
    b.tree_del(&moved.key()).await.unwrap();
    b.tree_put(&tree(&w3, sequence + 10)).await.unwrap();
    let head = "b".repeat(40);
    let sequence = b.send(&ready(&w3, &head)).await.unwrap().seq;
    crate::routing::round(&no_gh, &s, &b, &read(&head))
        .await
        .unwrap();
    let notes = b
        .read_notes(&[r1, r2.clone()], sequence, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].note.recipient, r2);
    // r2's findings receipt at HEAD (not the `Queued` request for #8) makes this its round 2
    // (hgl-ai#1798), whatever the repository: the earlier head and that receipt's finding.
    let stamp = notes[0].note.review.as_ref().expect("a stamped request");
    assert_eq!((stamp.round, stamp.earlier.as_deref()), (2, Some(HEAD)));
    assert_eq!(stamp.findings.len(), 1);
    assert_eq!(stamp.findings[0].reviewer, r2);
    assert_eq!(stamp.findings[0].text, "The retry loses a checkpoint.");
    assert!(
        notes[0]
            .note
            .body
            .contains(&format!("Round 2. Earlier reviewed head: {HEAD}.")),
        "{}",
        notes[0].note.body
    );
    assert!(b.state_keys("botreq.").await.unwrap().is_empty());

    let mut second = receipt(&head, Verdict::Findings);
    let sequence = b.send(&second).await.unwrap().seq;
    second.recipient = s.controller.clone();
    crate::routing::round(&no_gh, &s, &b, &read(&head))
        .await
        .unwrap();
    let notes = b
        .read_notes(&[s.controller.clone(), w2], sequence, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(
        notes[0].note, second,
        "the controller judges repeat findings"
    );

    let mut wrong_family = receipt(&head, Verdict::Clean);
    let mut body = state::routed_receipt(&s.owner, &wrong_family).unwrap();
    body.family = Family::Claude;
    wrong_family.body = serde_json::to_string(&body).unwrap();
    let sequence = b.send(&wrong_family).await.unwrap().seq;
    crate::routing::round(&no_gh, &s, &b, &read(&head))
        .await
        .unwrap();
    wrong_family.recipient = s.controller.clone();
    let notes = b
        .read_notes(
            std::slice::from_ref(&s.controller),
            sequence,
            10,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].note, wrong_family);

    let mut qualified = receipt(&head, Verdict::Clean);
    qualified.repo = Some(format!("{}/alpha", s.owner));
    qualified.body = qualified
        .body
        .replace(
            r#""repo":"alpha""#,
            &format!(r#""repo":"{}/alpha""#, s.owner),
        )
        .replace(r#""family":"gemini""#, r#""family":"Gemini""#);
    let sequence = b.send(&qualified).await.unwrap().seq;
    crate::routing::round(&no_gh, &s, &b, &read(&head))
        .await
        .unwrap();
    let notes = b
        .read_notes(
            std::slice::from_ref(&s.controller),
            sequence,
            10,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].note.body.contains("landing candidate"));
    let receipts = crate::gate::receipts(&b, &s, "alpha", 7).await.unwrap();
    assert_eq!(
        receipts.len(),
        3,
        "the gate rejects the mismatched family and counts a forwarded receipt once"
    );
    assert!(
        receipts
            .iter()
            .any(|r| r.receipt.head == head && r.receipt.verdict == Verdict::Clean)
    );

    for (body, diagnostic) in [
        (
            qualified.body.replace(&s.owner, "secret-owner"),
            "owner does not match",
        ),
        (
            qualified.body.replace("Gemini", "secret_family"),
            "invalid receipt family",
        ),
    ] {
        qualified.body = body;
        let seq = b.send(&qualified).await.unwrap().seq;
        crate::routing::round(&no_gh, &s, &b, &read(&head))
            .await
            .unwrap();
        let notes = b
            .read_notes(&[r2.clone(), s.controller.clone()], seq, 10, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].note.recipient, s.controller);
        assert_eq!(notes[1].note.recipient, r2);
        for note in notes {
            assert!(note.note.body.contains(diagnostic));
            assert!(!note.note.body.contains("secret"));
        }
    }

    // The accepted comment is still present, but the PR has moved or closed since
    // the outbox entry was saved. Even a stale batch can say it is still current.
    let closed_head = "e".repeat(40);
    let closed = fixture("pr-open.json")
        .replace(HEAD, &closed_head)
        .replace("\"state\": \"open\"", "\"state\": \"closed\"");
    for (reviewed, current_pr) in [
        ("d".repeat(40), fixture("pr-open.json")),
        (closed_head, closed),
    ] {
        let mut findings = receipt(&reviewed, Verdict::Findings);
        let seq = b.send(&findings).await.unwrap().seq;
        let cursor = serde_json::json!({
            "after": seq - 1,
            "digest": [],
            "outbox": {
                "seq": seq,
                "action": {"Sendback": {"pr": 7, "issue": 980, "branch": "codex/q980-fix", "fallback": s.controller}},
                "line": null
            }
        });
        b.state_put("coord.routing", &cursor.to_string())
            .await
            .unwrap();
        let comments = serde_json::json!([{
            "body": format!("<!-- hgl-ai coordinator sendback {reviewed} {seq} -->\n"),
        }]);
        let gh = FakeGh::default()
            .on("comments?per_page", &comments.to_string())
            .on("pulls/7", &current_pr);
        crate::routing::round(&gh, &s, &b, &read(&reviewed))
            .await
            .unwrap();
        findings.recipient = s.controller.clone();
        let notes = b
            .read_notes(
                &[s.controller.clone(), w1.clone(), w3.clone()],
                seq,
                10,
                Duration::ZERO,
            )
            .await
            .unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(
            notes[0].note, findings,
            "a stale sendback goes to the controller as the original receipt"
        );
        assert_eq!(gh.calls().len(), 2);
    }

    // An old outbox without a branch cannot rule out a branch-based handoff when
    // GitHub omits the PR from its batch. Forward the original findings in that case.
    let mut old = receipt(&"c".repeat(40), Verdict::Findings);
    let seq = b.send(&old).await.unwrap().seq;
    let cursor = serde_json::json!({
        "after": seq - 1,
        "digest": [],
        "outbox": {
            "seq": seq,
            "action": {"Sendback": {"pr": 7, "issue": 980, "to": w1, "fallback": s.controller}},
            "line": "alpha#7 → sendback to w1"
        }
    });
    b.state_put("coord.routing", &cursor.to_string())
        .await
        .unwrap();
    let calls = no_gh.calls().len();
    crate::routing::round(&no_gh, &s, &b, &[]).await.unwrap();
    old.recipient = s.controller.clone();
    let notes = b
        .read_notes(&[s.controller.clone(), w1, w3], seq, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].note, old);
    assert_eq!(no_gh.calls().len(), calls);
}

#[tokio::test]
async fn routing_replans_unsent_reviews_on_recovery() {
    use hgl_ai_config::ReviewPool;
    use hgl_ai_proto::{
        Family, HostRecord, Note, Role, Runtime, SeatRecord, TaskKey, TreeRecord, utc_now_stamp,
    };
    use serde_json::json;

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let author = Seat::new("w1").unwrap();
    let removed = Seat::new("removed").unwrap();
    let reviewer = Seat::new("r1").unwrap();
    s.review_pools.insert(
        "alpha".into(),
        ReviewPool {
            seats: vec![reviewer.clone()],
            // These cases test the review sent at Ready: no review set window.
            review_window_minutes: 0,
            ..Default::default()
        },
    );
    b.host_put(&HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "test".into(),
        seats: vec![SeatRecord {
            profile: None,
            seat: reviewer.clone(),
            role: Role::Reviewer,
            runtime: Runtime::Agy,
            family: Family::Claude,
            model: "test".into(),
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
    b.tree_put(&TreeRecord {
        host: "test".into(),
        seat: author.clone(),
        task: TaskKey {
            repo: "alpha".into(),
            issue: 980,
        },
        review: false,
        path: "tree".into(),
        branch: Some("codex/q980-fix".into()),
        created_at: utc_now_stamp(),
        size_bytes: 0,
        families: vec![Family::Kimi],
        class: None,
        class_seq: None,
        class_stream: None,
        created_stream: None,
        seq: Some(1),
        notes_stream: None,
        handoff_seq: Some(1),
        assign_seq: None,
        assign_done_stream: None,
        assign_done_seq: None,
        sequence_start: None,
    })
    .await
    .unwrap();
    let response = json!({"data": {
        "rateLimit": {"cost": 1, "remaining": 1000, "resetAt": "2100-01-01T00:00:00Z"},
        "r0": {"pullRequests": {"nodes": [{"number": 7, "headRefOid": HEAD, "headRefName": "codex/q980-fix", "baseRefName": "main"}]}}
    }});
    let infos = crate::table::parse_batch(
        &response,
        &s.repos,
        &s.review_bot,
        &s.note_authors,
        &s.owner,
        &utc_now_stamp(),
    )
    .unwrap()
    .0;
    let mut ready = Note::new(author, s.coord_seat.clone(), Kind::Ready, "Ready");
    ready.repo = Some("alpha".into());
    ready.issue = 980;
    ready.head = Some(HEAD.into());
    let gh = FakeGh::default();

    for disabled in [false, true] {
        if disabled {
            s.review_pools.get_mut("alpha").unwrap().manual = true;
        }
        let seq = b
            .send_with_id(
                &ready,
                if disabled {
                    "ready-disabled"
                } else {
                    "ready-active"
                },
            )
            .await
            .unwrap()
            .seq;
        b.state_put("coord.routing", &json!({
            "after": seq - 1, "digest": [], "outbox": {
                "seq": seq, "action": {"Review": {"pr": 7, "to": removed, "earlier": null, "url": ""}},
                "line": "alpha#7 → review by removed"
            }
        }).to_string()).await.unwrap();
        crate::routing::round(&gh, &s, &b, &infos).await.unwrap();
        let notes = b
            .read_notes(
                &[removed.clone(), reviewer.clone(), s.controller.clone()],
                seq,
                10,
                Duration::ZERO,
            )
            .await
            .unwrap();
        assert!(notes.iter().all(|n| n.note.recipient != removed));
        if disabled {
            assert!(
                notes
                    .iter()
                    .any(|n| n.note.kind == Kind::Ready && n.note.recipient == s.controller),
                "{notes:?}"
            );
        } else {
            assert!(
                notes
                    .iter()
                    .any(|n| n.note.kind == Kind::Review && n.note.recipient == reviewer)
            );
            assert!(notes.iter().any(|n| n.note.body.contains("review by r1")));
        }
    }
}

/// hgl-ai#688: alpha's pool has reviewer r1; implementor w1 owns alpha#980, open as PR 7
/// on the fixture's branch.
struct Parked {
    _h: Hub,
    b: Bus,
    s: crate::Settings,
    author: Seat,
    reviewer: Seat,
}

impl Parked {
    async fn new() -> Option<Self> {
        use hgl_ai_config::ReviewPool;
        use hgl_ai_proto::{
            Family, HostRecord, Role, Runtime, SeatRecord, TaskKey, TreeRecord, utc_now_stamp,
        };

        let h = hub()?;
        let b = bus(&h).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        let author = Seat::new("w1").unwrap();
        let reviewer = Seat::new("r1").unwrap();
        s.review_pools.insert(
            "alpha".into(),
            ReviewPool {
                seats: vec![reviewer.clone()],
                // These cases test the review sent at Ready: no review set window.
                review_window_minutes: 0,
                ..Default::default()
            },
        );
        b.host_put(&HostRecord {
            policy: Default::default(),
            power: Default::default(),
            host: "test".into(),
            seats: vec![SeatRecord {
                profile: None,
                seat: reviewer.clone(),
                role: Role::Reviewer,
                runtime: Runtime::Agy,
                family: Family::Claude,
                model: "test".into(),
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
        b.tree_put(&TreeRecord {
            host: "test".into(),
            seat: author.clone(),
            task: TaskKey {
                repo: "alpha".into(),
                issue: 980,
            },
            review: false,
            path: "tree".into(),
            branch: Some("codex/980-format-patterns".into()),
            created_at: utc_now_stamp(),
            size_bytes: 0,
            families: vec![Family::Kimi],
            class: None,
            class_seq: None,
            class_stream: None,
            created_stream: None,
            seq: Some(1),
            assign_seq: None,
            notes_stream: None,
            handoff_seq: Some(1),
            assign_done_stream: None,
            assign_done_seq: None,
            sequence_start: None,
        })
        .await
        .unwrap();
        Some(Self {
            _h: h,
            b,
            s,
            author,
            reviewer,
        })
    }

    /// The open-PR snapshot: PR 7 at `head`, or no open PR.
    fn infos(&self, pr: Option<(bool, &str)>) -> Vec<crate::table::PrInfo> {
        let nodes: Vec<_> = pr
            .map(|(draft, head)| {
                serde_json::json!({"number": 7, "isDraft": draft, "headRefOid": head,
                    "headRefName": "codex/980-format-patterns", "baseRefName": "main"})
            })
            .into_iter()
            .collect();
        let response = serde_json::json!({"data": {
            "rateLimit": {"cost": 1, "remaining": 1000, "resetAt": "2100-01-01T00:00:00Z"},
            "r0": {"pullRequests": {"nodes": nodes}}
        }});
        let s = &self.s;
        crate::table::parse_batch(
            &response,
            &s.repos,
            &s.review_bot,
            &s.note_authors,
            &s.owner,
            &hgl_ai_proto::utc_now_stamp(),
        )
        .unwrap()
        .0
    }

    async fn send_ready(&self, id: &str) -> u64 {
        let mut ready = Note::new(
            self.author.clone(),
            self.s.coord_seat.clone(),
            Kind::Ready,
            "Ready",
        );
        ready.repo = Some("alpha".into());
        ready.issue = 980;
        ready.head = Some(HEAD.into());
        self.b.send_with_id(&ready, id).await.unwrap().seq
    }

    async fn round(&self, gh: &FakeGh, pr: Option<(bool, &str)>) {
        crate::routing::round(gh, &self.s, &self.b, &self.infos(pr))
            .await
            .unwrap();
    }

    /// Everything sent to the author, the reviewer or the controller after `seq`.
    async fn outputs(&self, seq: u64) -> Vec<hgl_ai_bus::StreamNote> {
        let seats = [
            self.author.clone(),
            self.reviewer.clone(),
            self.s.controller.clone(),
        ];
        self.b
            .read_notes(&seats, seq + 1, 50, Duration::ZERO)
            .await
            .unwrap()
    }

    async fn checkpoint(&self) -> String {
        self.b
            .state_get("coord.routing")
            .await
            .unwrap()
            .unwrap()
            .value
    }
}

fn parked_notices(notes: &[hgl_ai_bus::StreamNote]) -> usize {
    notes
        .iter()
        .filter(|n| n.note.recipient.as_str() == "w1" && n.note.body.starts_with("[coord] Parked:"))
        .count()
}

fn routing_digests(notes: &[hgl_ai_bus::StreamNote]) -> Vec<&str> {
    notes
        .iter()
        .filter(|n| n.note.body.starts_with("[coord] Review routing"))
        .map(|n| n.note.body.as_str())
        .collect()
}

/// hgl-ai#688: a Ready sent while its PR is a draft is parked, its author is told once,
/// and it is routed in the first round that sees the PR marked ready. Routed in the
/// round right after parking, with no other inbox traffic, its digest still reaches the
/// controller (one under the parking round's ID would be dropped as a duplicate).
/// `a_replayed_draft_outbox_parks_once` covers repeated draft rounds.
#[tokio::test]
async fn ready_on_a_draft_routes_once_the_pr_is_marked_ready() {
    let Some(p) = Parked::new().await else { return };
    let gh = FakeGh::default();
    let seq = p.send_ready("ready-draft").await;
    p.round(&gh, Some((true, HEAD))).await;
    let notes = p.outputs(seq).await;
    assert_eq!(parked_notices(&notes), 1, "{notes:?}");
    assert!(
        notes.iter().all(|n| n.note.kind != Kind::Review
            && !(n.note.kind == Kind::Ready && n.note.recipient == p.s.controller)),
        "{notes:?}"
    );
    let digests = routing_digests(&notes);
    assert_eq!(digests.len(), 1, "{notes:?}");
    assert!(digests[0].contains("parked: draft"), "{digests:?}");

    p.round(&gh, Some((false, HEAD))).await;
    let notes = p.outputs(seq).await;
    let reviews = notes
        .iter()
        .filter(|n| n.note.kind == Kind::Review && n.note.recipient == p.reviewer)
        .count();
    assert_eq!(reviews, 1, "{notes:?}");
    let digests = routing_digests(&notes);
    assert_eq!(digests.len(), 2, "{notes:?}");
    assert!(digests[1].contains("review by r1"), "{digests:?}");
    let checkpoint = p.checkpoint().await;
    assert!(!checkpoint.contains("drafts"), "{checkpoint}");
    assert!(!checkpoint.contains("undraft"), "{checkpoint}");
}

/// hgl-ai#688: a parked Ready whose PR moved on is dropped, one whose PR closed goes to
/// the controller, and one no longer retained is reported; each outcome is in a digest.
#[tokio::test]
async fn a_parked_ready_reports_every_outcome_in_the_digest() {
    let moved = "b".repeat(40);
    for case in ["superseded", "closed", "expired"] {
        let Some(p) = Parked::new().await else { return };
        let gh = FakeGh::default().on("pulls/7", &fixture("pr-open.json").replace(HEAD, &moved));
        let seq = if case == "expired" {
            // A parked entry whose source note is gone: an unrelated note's sequence.
            let other = Note::new(p.s.controller.clone(), p.author.clone(), Kind::Note, "x");
            let seq = p.b.send_with_id(&other, "other").await.unwrap().seq;
            let checkpoint = serde_json::json!({
                "after": seq, "digest": [], "drafts": {seq.to_string(): ["alpha", 7]}
            });
            p.b.state_put("coord.routing", &checkpoint.to_string())
                .await
                .unwrap();
            seq
        } else {
            let seq = p.send_ready("ready-draft").await;
            p.round(&gh, Some((true, HEAD))).await;
            seq
        };
        let snapshot = match case {
            "superseded" => Some((false, moved.as_str())),
            "closed" => None,
            _ => Some((true, HEAD)),
        };
        p.round(&gh, snapshot).await;
        let notes = p.outputs(seq).await;
        let digests = routing_digests(&notes);
        let last = digests.last().copied().unwrap_or_default();
        let forwarded = notes
            .iter()
            .any(|n| n.note.kind == Kind::Ready && n.note.recipient == p.s.controller);
        assert!(
            notes.iter().all(|n| n.note.kind != Kind::Review),
            "{case}: {notes:?}"
        );
        match case {
            "superseded" => {
                assert_eq!(digests.len(), 2, "{case}: {notes:?}");
                assert!(last.contains("superseded by"), "{case}: {last}");
                assert!(!forwarded, "{case}: {notes:?}");
            }
            "closed" => {
                assert_eq!(digests.len(), 2, "{case}: {notes:?}");
                assert!(forwarded, "{case}: {notes:?}");
            }
            _ => {
                assert_eq!(digests.len(), 1, "{case}: {notes:?}");
                assert!(
                    last.contains(&format!(
                        "alpha#7 → parked Ready at note {seq} expired before the PR left draft"
                    )),
                    "{case}: {last}"
                );
            }
        }
        let checkpoint = p.checkpoint().await;
        assert!(!checkpoint.contains("drafts"), "{case}: {checkpoint}");
    }
}

/// hgl-ai#688: a Draft plan saved in the outbox before or after its notice went out
/// parks the Ready once, tells the author once, and still routes it later.
#[tokio::test]
async fn a_replayed_draft_outbox_parks_once() {
    for notice_sent in [false, true] {
        let Some(p) = Parked::new().await else { return };
        let gh = FakeGh::default();
        let seq = p.send_ready("ready-draft").await;
        if notice_sent {
            let mut notice = Note::new(
                p.s.coord_seat.clone(),
                p.author.clone(),
                Kind::Note,
                "[coord] Parked: before the restart",
            );
            notice.repo = Some("alpha".into());
            p.b.send_with_id(&notice, &format!("coord-draft-{seq}"))
                .await
                .unwrap();
        }
        let checkpoint = serde_json::json!({
            "after": seq - 1, "digest": [], "outbox": {
                "seq": seq, "action": {"Draft": {"repo": "alpha", "pr": 7}},
                "line": "alpha#7 → parked: draft, routed once marked ready"
            }
        });
        p.b.state_put("coord.routing", &checkpoint.to_string())
            .await
            .unwrap();
        p.round(&gh, Some((true, HEAD))).await;
        p.round(&gh, Some((true, HEAD))).await;
        let notes = p.outputs(seq).await;
        assert_eq!(parked_notices(&notes), 1, "{notice_sent}: {notes:?}");
        let checkpoint = p.checkpoint().await;
        assert!(
            checkpoint.contains(&format!("\"drafts\":{{\"{seq}\":[\"alpha\",7]}}")),
            "{notice_sent}: {checkpoint}"
        );
        p.round(&gh, Some((false, HEAD))).await;
        let notes = p.outputs(seq).await;
        assert!(
            notes
                .iter()
                .any(|n| n.note.kind == Kind::Review && n.note.recipient == p.reviewer),
            "{notice_sent}: {notes:?}"
        );
    }
}

#[tokio::test]
async fn routing_recovers_retained_outputs_and_drains_a_disabled_pool() {
    use hgl_ai_proto::Note;
    use serde_json::{Value, json};

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let mut config: Value =
        serde_json::from_str(&js_api(&h.url, "$JS.API.STREAM.INFO.HGL_NOTES", "")).unwrap();
    let config = &mut config["config"];
    config["duplicate_window"] = json!(100_000_000);
    let updated: Value = serde_json::from_str(&js_api(
        &h.url,
        "$JS.API.STREAM.UPDATE.HGL_NOTES",
        &config.to_string(),
    ))
    .unwrap();
    assert!(updated.get("error").is_none(), "{updated}");

    let reviewer = Seat::new("removed").unwrap();
    let author = Seat::new("w1").unwrap();
    let mut ready = Note::new(author, s.coord_seat.clone(), Kind::Ready, "Ready");
    ready.repo = Some("alpha".into());
    ready.issue = 7;
    ready.head = Some(HEAD.into());
    let first = b.send(&ready).await.unwrap().seq;
    let mut review = ready.clone();
    review.sender = s.coord_seat.clone();
    review.recipient = reviewer.clone();
    review.kind = Kind::Review;
    let routed = b
        .send_with_id(&review, &format!("coord-routing-{first}"))
        .await
        .unwrap()
        .seq;
    let gh = FakeGh::default();
    let checkpoint = "coord.routing";
    b.state_put(
        checkpoint,
        &json!({
            "after": first - 1,
            "digest": [],
            "outbox": {
                "seq": first,
                "action": { "Review": { "pr": 7, "to": reviewer, "earlier": null, "url": "" } },
                "line": "alpha#7 → review by removed"
            }
        })
        .to_string(),
    )
    .await
    .unwrap();

    let queued = Note::new(
        ready.sender.clone(),
        s.coord_seat.clone(),
        Kind::Question,
        "Queued",
    );
    b.send(&queued).await.unwrap();
    let probe = b
        .send_with_id(&queued, "duplicate-window-probe")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let probe_again = b
        .send_with_id(&queued, "duplicate-window-probe")
        .await
        .unwrap();
    assert!(!probe_again.duplicate && probe.seq != probe_again.seq);

    crate::routing::round(&gh, &s, &b, &[]).await.unwrap();
    let reviews = b
        .read_notes(&[reviewer], first, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].seq, routed);
    let notes = b
        .read_notes(
            std::slice::from_ref(&s.controller),
            first,
            10,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(notes.len(), 4);
    assert_eq!(
        notes
            .iter()
            .filter(|n| n.note.body.trim_end() == "Queued")
            .count(),
        3
    );
    assert!(notes[3].note.body.contains("review by removed"));

    // Lose the cursor update after sending the digest.
    b.state_put(
        checkpoint,
        &json!({
            "after": probe_again.seq,
            "digest": ["alpha#7 → review by removed"],
        })
        .to_string(),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    crate::routing::round(&gh, &s, &b, &[]).await.unwrap();

    // Lose the cursor update after forwarding a new input.
    let next = b.send(&queued).await.unwrap().seq;
    let mut forwarded = queued;
    forwarded.recipient = s.controller.clone();
    b.send_with_id(&forwarded, &format!("coord-routing-{next}"))
        .await
        .unwrap();
    b.state_put(
        checkpoint,
        &json!({
            "after": probe_again.seq,
            "digest": [],
            "outbox": {
                "seq": next,
                "action": { "Forward": { "to": s.controller } },
                "line": null
            }
        })
        .to_string(),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    crate::routing::round(&gh, &s, &b, &[]).await.unwrap();
    let recovered = b
        .read_notes(&[s.controller], first, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(recovered.len(), 5);
    assert_eq!(
        recovered
            .iter()
            .filter(|n| n.note.body.contains("review by removed"))
            .count(),
        1
    );
    assert_eq!(
        recovered
            .iter()
            .filter(|n| n.note.body.trim_end() == "Queued")
            .count(),
        4
    );
    assert!(gh.calls().is_empty());
}

#[tokio::test]
async fn dotted_repositories_and_forwarded_note_kinds_do_not_wedge_routing() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let gh = FakeGh::default();
    for (repo, kind) in [
        ("alpha.", Kind::Note),
        ("a..b", Kind::Sendback),
        ("foo.bar", Kind::Review),
    ] {
        let mut note = Note::new(
            Seat::new("w1").unwrap(),
            s.coord_seat.clone(),
            kind,
            "forward this",
        );
        note.repo = Some(repo.into());
        note.issue = 7;
        note.head = Some(HEAD.into());
        let seq = b.send(&note).await.unwrap().seq;
        crate::routing::round(&gh, &s, &b, &[]).await.unwrap();
        let event = b.routing_last(seq).await.unwrap().unwrap();
        assert_eq!(event.task.repo, repo);
        assert_eq!(event.action, "forward");
        let token = hgl_ai_proto::routing::repo_token(repo).unwrap();
        let subject = format!("hgl.routing.event.{token}.7");
        assert_eq!(
            b.history(
                hgl_ai_proto::STREAM_ROUTING,
                &subject,
                chrono::DateTime::UNIX_EPOCH,
                10
            )
            .await
            .unwrap()
            .len(),
            1
        );
    }
    for subject in [
        "hgl.routing.event.alpha..7",
        "hgl.routing.event.*.7",
        "hgl.routing.event.alpha .7",
        "hgl.routing.event.alpha.7.extra",
    ] {
        assert!(b.publish_routing(subject, b"{}", "invalid").await.is_err());
    }
}

#[tokio::test]
async fn a_reviewers_ready_on_its_reviewed_pr_is_review_done_not_an_escalation() {
    use hgl_ai_config::ReviewPool;
    use hgl_ai_proto::{
        Family, HostRecord, Note, Role, Runtime, SeatRecord, TaskKey, TreeRecord, utc_now_stamp,
    };

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let (r1, w1) = (Seat::new("r1").unwrap(), Seat::new("w1").unwrap());
    s.review_pools.insert(
        "alpha".into(),
        ReviewPool {
            seats: vec![r1.clone()],
            // These cases test the review sent at Ready: no review set window.
            review_window_minutes: 0,
            ..Default::default()
        },
    );
    b.host_put(&HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "test".into(),
        seats: vec![SeatRecord {
            profile: None,
            seat: r1.clone(),
            role: Role::Reviewer,
            runtime: Runtime::Agy,
            family: Family::Gemini,
            model: "gemini".into(),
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
    b.tree_put(&TreeRecord {
        host: "test".into(),
        seat: w1.clone(),
        task: TaskKey {
            repo: "alpha".into(),
            issue: 980,
        },
        review: false,
        path: "tree".into(),
        branch: Some("codex/q980-fix".into()),
        created_at: utc_now_stamp(),
        size_bytes: 0,
        families: vec![Family::Kimi],
        class: None,
        class_seq: None,
        class_stream: None,
        created_stream: None,
        seq: Some(1),
        notes_stream: None,
        handoff_seq: Some(1),
        assign_seq: None,
        assign_done_stream: None,
        assign_done_seq: None,
        sequence_start: None,
    })
    .await
    .unwrap();
    let infos = {
        let response = serde_json::json!({"data": {
            "rateLimit": {"cost": 1, "remaining": 1000, "resetAt": "2100-01-01T00:00:00Z"},
            "r0": {"pullRequests": {"nodes": [
                {"number": 7, "headRefOid": HEAD, "headRefName": "codex/q980-fix", "baseRefName": "main"}
            ]}}
        }});
        crate::table::parse_batch(
            &response,
            &s.repos,
            &s.review_bot,
            &s.note_authors,
            &s.owner,
            &utc_now_stamp(),
        )
        .unwrap()
        .0
    };
    let ready = |from: &Seat, body: &str| {
        let mut n = Note::new(from.clone(), s.coord_seat.clone(), Kind::Ready, body);
        n.repo = Some("alpha".into());
        n.issue = if *from == w1 { 980 } else { 7 };
        n.head = Some(HEAD.into());
        n
    };
    let gh = FakeGh::default();

    let first = b.send(&ready(&w1, "Ready to review")).await.unwrap().seq;
    crate::routing::round(&gh, &s, &b, &infos).await.unwrap();
    let review = b
        .read_notes(std::slice::from_ref(&r1), first, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(review.len(), 1);
    assert_eq!(review[0].note.kind, Kind::Review);

    // The reviewer closes with a Ready, as r5 did on #640 and #637.
    let done = b
        .send(&ready(&r1, "Reviewer checks complete; receipt sent"))
        .await
        .unwrap()
        .seq;
    crate::routing::round(&gh, &s, &b, &infos).await.unwrap();
    let to_controller = b
        .read_notes(
            std::slice::from_ref(&s.controller),
            done,
            10,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert!(to_controller.is_empty(), "{to_controller:?}");
    let to_seats = b
        .read_notes(&[r1, w1], done, 10, Duration::ZERO)
        .await
        .unwrap();
    assert!(to_seats.is_empty(), "{to_seats:?}");
    assert!(b.routing_last(done).await.unwrap().is_none());
}
