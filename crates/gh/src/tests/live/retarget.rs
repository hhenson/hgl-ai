use super::*;

/// hgl-ai#183: a `ready` or `receipt` at a head the pull request has left is dropped with
/// a digest line; a `ready` at a new head retargets the review still out to the same
/// reviewer; a batch older than the note forwards it; other repositories stay with the
/// controller.
#[tokio::test]
async fn coordinator_drops_superseded_heads_and_retargets_reviews() {
    use hgl_ai_config::ReviewPool;
    use hgl_ai_proto::{
        Family, HostRecord, ReviewReceipt, Role, Runtime, SeatRecord, TaskKey, TreeRecord, Verdict,
        utc_now_stamp,
    };

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into(), "hgl_core".into(), "beta".into()];
    let seat = |name| Seat::new(name).unwrap();
    let (r1, r2, w1) = (seat("r1"), seat("r2"), seat("w1"));
    let pool = ReviewPool {
        seats: vec![r1.clone(), r2.clone()],
        // These cases test the review sent at Ready: no review set window.
        review_window_minutes: 0,
        ..Default::default()
    };
    s.review_pools.insert("alpha".into(), pool.clone());
    s.review_pools.insert("hgl_core".into(), pool);
    let reviewers = HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "test".into(),
        seats: [(&r1, Family::Claude), (&r2, Family::Gemini)]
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
        bridge: None,
        accounts_capable: false,
        updated_at: utc_now_stamp(),
        seat_builds: None,
    };
    b.host_put(&reviewers).await.unwrap();
    for repo in ["alpha", "hgl_core", "beta"] {
        b.tree_put(&TreeRecord {
            host: "test".into(),
            seat: w1.clone(),
            task: TaskKey {
                repo: repo.into(),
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
    }

    let (old, new, newer) = (HEAD.to_string(), "b".repeat(40), "c".repeat(40));
    // The other pull request has its own head: a `ready` at a present head is never old.
    let other = "9".repeat(40);
    let read_pr = |pr: u64, head: &str| {
        let pulls = serde_json::json!({"pullRequests": {"nodes": [
            {"number": pr, "headRefOid": head, "headRefName": "codex/q980-fix", "baseRefName": "main"},
            {"number": 8, "headRefOid": other, "headRefName": "codex/q981-other", "baseRefName": "main"}
        ]}});
        let response = serde_json::json!({"data": {
            "rateLimit": {"cost": 1, "remaining": 1000, "resetAt": "2100-01-01T00:00:00Z"},
            "r0": pulls, "r1": pulls, "r2": pulls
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
    let read = |head: &str| read_pr(7, head);
    let note = |kind, from: &Seat, repo: &str, issue, head: &str, body: &str| {
        let mut n = Note::new(from.clone(), s.coord_seat.clone(), kind, body);
        n.repo = Some(repo.into());
        n.issue = issue;
        n.head = Some(head.into());
        n
    };
    let ready = |repo, head| note(Kind::Ready, &w1, repo, 980, head, "Ready to review");
    let receipt = |head: &str| {
        let body = serde_json::to_string(&ReviewReceipt {
            kind: hgl_ai_proto::ReceiptKind::Review,
            repo: "alpha".into(),
            pr: 7,
            head: head.into(),
            main: "a".repeat(40),
            review_base: None,
            reviewer: r1.clone(),
            family: Family::Claude,
            model: "claude-test".into(),
            verdict: Verdict::Findings,
            evidence: "The retry loses a checkpoint.".into(),
            limitations: "Linux".into(),
            findings: Vec::new(),
            disputes: Default::default(),
        })
        .unwrap();
        note(Kind::Receipt, &r1, "alpha", 7, head, &body)
    };
    let at = |head: &str| {
        fixture("pr-open.json")
            .replace(HEAD, head)
            .replace("codex/980-format-patterns", "codex/q980-fix")
    };
    let everyone = [r1.clone(), r2.clone(), w1.clone(), s.controller.clone()];
    let after = |from| {
        let b = &b;
        let everyone = &everyone;
        async move {
            b.read_notes(everyone, from, 20, Duration::ZERO)
                .await
                .unwrap()
        }
    };
    let no_gh = FakeGh::default();
    let nonmerge = FakeGh::default().on("git/commits/", "{}");

    // The first review goes to r1 (both idle; the lower seat).
    let first = b.send(&ready("alpha", &old)).await.unwrap().seq;
    crate::routing::round(&no_gh, &s, &b, &read(&old))
        .await
        .unwrap();
    let notes = after(first).await;
    assert_eq!(notes.len(), 2);
    assert_eq!(
        (notes[0].note.kind, &notes[0].note.recipient),
        (Kind::Review, &r1)
    );

    // r1 now has more queued work than r2, but the review still out at the old head
    // follows the new head to r1.
    let queued = note(Kind::Review, &s.controller, "alpha", 8, &other, "Queued");
    let queued = Note {
        sender: s.controller.clone(),
        recipient: r1.clone(),
        ..queued
    };
    b.send(&queued).await.unwrap();
    let seq = b.send(&ready("alpha", &new)).await.unwrap().seq;
    crate::routing::round(&no_gh, &s, &b, &read(&new))
        .await
        .unwrap();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 2, "{notes:?}");
    let review = &notes[0].note;
    assert_eq!((review.kind, &review.recipient), (Kind::Review, &r1));
    assert_eq!(review.head.as_deref(), Some(new.as_str()));
    assert!(
        review
            .body
            .contains(&format!("Replaces the review by r1 at {}", &old[..8])),
        "{}",
        review.body
    );
    assert!(notes[1].note.body.contains(&format!(
        "alpha#7 at {new} → review by r1, retargeted from r1 at {}",
        &old[..8]
    )));
    assert!(
        no_gh
            .calls()
            .iter()
            .all(|call| call.contains("reviewThreads"))
    );

    // r1's receipt at the old head and a late ready there are dropped once GitHub
    // confirms the new head: only the digest reaches the controller, and no sendback.
    let gh = FakeGh::default().on("pulls/7", &at(&new));
    let seq = b.send(&receipt(&old)).await.unwrap().seq;
    let late = Note {
        body: "Ready again".into(),
        ..ready("alpha", &old)
    };
    assert!(!b.send(&late).await.unwrap().duplicate);
    crate::routing::round(&gh, &s, &b, &read(&new))
        .await
        .unwrap();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    let digest = &notes[0].note;
    assert_eq!(
        (digest.kind, &digest.recipient, digest.sender.as_str()),
        (Kind::Note, &s.controller, s.coord_seat.as_str())
    );
    for kind in ["receipt from r1", "ready from w1"] {
        assert!(
            digest.body.contains(&format!(
                "alpha#7 at {old} → dropped {kind}: superseded by {}",
                &new[..8]
            )),
            "{}",
            digest.body
        );
    }
    assert_eq!(gh.calls().len(), 2);

    // The dropped receipt does not answer the retargeted review: the next head still
    // retargets r1's review.
    let seq = b.send(&ready("alpha", &newer)).await.unwrap().seq;
    crate::routing::round(&no_gh, &s, &b, &read(&newer))
        .await
        .unwrap();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert_eq!(notes[0].note.recipient, r1);
    assert!(notes[1].note.body.contains(&format!(
        "alpha#7 at {newer} → review by r1, retargeted from r1 at {}",
        &new[..8]
    )));

    let assert_handoff = |notes: &[hgl_ai_bus::StreamNote], original: &Note| {
        assert_eq!(notes.len(), 2, "{notes:?}");
        let mut forwarded = notes[0].note.clone();
        let (header, body) = forwarded.body.split_once("\n\n").unwrap();
        assert!(header.starts_with("[coord] Escalated to controller:"));
        assert!(header.contains("no automatic review route"));
        forwarded.body = body.into();
        assert_eq!(&forwarded, original);
        assert!(notes[1].note.body.contains("forwarded to controller"));
    };

    // A batch read before the push: GitHub has the note's head, so the controller
    // takes the Ready.
    let latest = "d".repeat(40);
    let gh = FakeGh::default().on("pulls/7", &at(&latest));
    let mut stale = ready("alpha", &latest);
    let seq = b.send(&stale).await.unwrap().seq;
    crate::routing::round(&gh, &s, &b, &read(&newer))
        .await
        .unwrap();
    stale.recipient = s.controller.clone();
    let notes = after(seq).await;
    assert_handoff(&notes, &stale);
    assert_eq!(gh.calls().len(), 1);

    // hgl_core (a pool, but never automatic) and beta (no pool): superseded notes go
    // to the controller without reading GitHub.
    let calls = no_gh.calls().len();
    for repo in ["hgl_core", "beta"] {
        let mut late = Note {
            body: "Ready again".into(),
            ..ready(repo, &old)
        };
        let seq = b.send(&late).await.unwrap().seq;
        crate::routing::round(&no_gh, &s, &b, &read(&new))
            .await
            .unwrap();
        late.recipient = s.controller.clone();
        let notes = after(seq).await;
        assert_handoff(&notes, &late);
    }
    // A seat without the branch's tree may be naming another pull request.
    let mut other = Note {
        sender: seat("w2"),
        ..ready("alpha", &old)
    };
    let seq = b.send(&other).await.unwrap().seq;
    crate::routing::round(&no_gh, &s, &b, &read(&new))
        .await
        .unwrap();
    other.recipient = s.controller.clone();
    let notes = after(seq).await;
    assert_handoff(&notes, &other);
    assert_eq!(no_gh.calls().len(), calls);

    // r6: #7 closed and a replacement opened on its branch, which the batch still lacks.
    // GitHub has #7 closed at its old head: the replacement's ready goes to the
    // controller.
    let closed = at(&newer).replace("\"state\": \"open\"", "\"state\": \"closed\"");
    assert_ne!(closed, at(&newer));
    let gh = FakeGh::default().on("pulls/7", &closed);
    let replaced = "e".repeat(40);
    let mut replacement = ready("alpha", &replaced);
    let seq = b.send(&replacement).await.unwrap().seq;
    crate::routing::round(&gh, &s, &b, &read(&newer))
        .await
        .unwrap();
    replacement.recipient = s.controller.clone();
    let notes = after(seq).await;
    assert_handoff(&notes, &replacement);
    assert_eq!(gh.calls().len(), 1);

    // r6: findings at the batch's head, but the sendback check finds a push: the receipt
    // is dropped as superseded, with no comment and nothing for the implementor.
    b.send(&Note {
        recipient: r1.clone(),
        ..note(
            Kind::Review,
            &s.controller,
            "alpha",
            7,
            &latest,
            "Review D after the push",
        )
    })
    .await
    .unwrap();
    let gh = FakeGh::default()
        .on("comments?per_page", "[]")
        .on("pulls/7", &at(&latest));
    let seq = b.send(&receipt(&newer)).await.unwrap().seq;
    crate::routing::round(&gh, &s, &b, &read(&newer))
        .await
        .unwrap();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].note.kind, Kind::Note);
    assert!(
        notes[0].note.body.contains(&format!(
            "alpha#7 at {newer} → dropped receipt from r1: superseded by {}",
            &latest[..8]
        )),
        "{}",
        notes[0].note.body
    );
    assert_eq!(posts(&gh, "comments"), 0);
    assert_eq!(gh.calls().len(), 2);

    // r6: the confirming read fails and leaves the drop in the outbox; the pool is then
    // removed. The replay forwards the receipt as sent, without reading GitHub.
    let failing = FakeGh::default().push_fail_once("pulls/7", "HTTP 502: Bad Gateway");
    let mut late = receipt(&new);
    let seq = b.send(&late).await.unwrap().seq;
    assert!(
        crate::routing::round(&failing, &s, &b, &read(&newer))
            .await
            .is_err()
    );
    assert!(after(seq).await.is_empty());
    let mut manual = s.clone();
    manual.review_pools.remove("alpha");
    let gh = FakeGh::default().on("pulls/7", &at(&latest));
    crate::routing::round(&gh, &manual, &b, &read(&newer))
        .await
        .unwrap();
    late.recipient = s.controller.clone();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].note, late);
    assert!(gh.calls().is_empty());

    // r6, second round: r1 answered head D, then the controller asked r1 again (main
    // moved) and r2 for a second opinion; r2 answers. r1's renewed request is still out,
    // since its only receipt came before the request: the next head retargets it to r1.
    let request = |to: &Seat, body: &str| Note {
        sender: s.controller.clone(),
        recipient: to.clone(),
        ..note(Kind::Review, &s.controller, "alpha", 7, &latest, body)
    };
    let answer = |by: &Seat, family, body: &str| {
        let receipt = ReviewReceipt {
            kind: hgl_ai_proto::ReceiptKind::Review,
            repo: "alpha".into(),
            pr: 7,
            head: latest.clone(),
            main: "a".repeat(40),
            review_base: None,
            reviewer: by.clone(),
            family,
            model: family.to_string(),
            verdict: Verdict::Clean,
            evidence: body.into(),
            limitations: String::new(),
            findings: Vec::new(),
            disputes: Default::default(),
        };
        Note {
            recipient: s.controller.clone(),
            ..note(
                Kind::Receipt,
                by,
                "alpha",
                7,
                &latest,
                &serde_json::to_string(&receipt).unwrap(),
            )
        }
    };
    for n in [
        request(&r1, "Review D"),
        answer(&r1, Family::Claude, "First look at D."),
        request(&r1, "Review D again on the new main"),
        request(&r2, "Second opinion on D"),
        answer(&r2, Family::Gemini, "Second opinion on D."),
    ] {
        assert!(!b.send(&n).await.unwrap().duplicate);
    }
    let renewed = "f".repeat(40);
    let seq = b.send(&ready("alpha", &renewed)).await.unwrap().seq;
    crate::routing::round(&nonmerge, &s, &b, &read(&renewed))
        .await
        .unwrap();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert_eq!(
        (notes[0].note.kind, &notes[0].note.recipient),
        (Kind::Review, &r1)
    );
    assert!(notes[1].note.body.contains(&format!(
        "alpha#7 at {renewed} → review by r1, retargeted from r1 at {}",
        &latest[..8]
    )));

    // r6, second round: findings at the batch's head take the sendback path, whose head
    // check fails (HTTP 502) and leaves the sendback in the outbox. With the pool then
    // removed, the replay forwards the receipt as sent without reading GitHub, so a
    // second 502 cannot hold the cursor.
    let mut findings = receipt(&renewed);
    findings.body = findings.body.replace(
        "The retry loses a checkpoint.",
        "The replay loses a digest line.",
    );
    let failing = FakeGh::default()
        .on("comments?per_page", "[]")
        .push_fail_once("pulls/7", "HTTP 502: Bad Gateway");
    let seq = b.send(&findings).await.unwrap().seq;
    assert!(
        crate::routing::round(&failing, &s, &b, &read(&renewed))
            .await
            .is_err()
    );
    assert_eq!(failing.calls().len(), 2, "{:?}", failing.calls());
    assert!(after(seq).await.is_empty());
    let down = FakeGh::default()
        .fail("comments", "HTTP 502: Bad Gateway")
        .fail("pulls/7", "HTTP 502: Bad Gateway");
    crate::routing::round(&down, &manual, &b, &read(&latest))
        .await
        .unwrap();
    findings.recipient = s.controller.clone();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].note, findings);
    assert!(down.calls().is_empty());

    // r6: r1's findings at G reach the coordinator before the controller's
    // renewed request to r1, but are forwarded after it (empty evidence goes to the
    // controller). The forwarded copy keeps the original's sequence, so the renewed
    // request is still out after r2's second opinion and the next head goes to r1.
    // Repeat on another PR once the original has left HGL_NOTES (retention), taken
    // from the forward's Nats-Msg-Id. These cases start fresh to exercise retargeting
    // independently of the review round limit.
    let rounds: Vec<_> = [("9", "8", false), ("7", "6", true)]
        .map(|(g, next, expire)| (g.repeat(40), next.repeat(40), expire))
        .into();
    for (i, (g, next, expire)) in rounds.iter().enumerate() {
        let pr = 10 + i as u64;
        let (g, next, expire) = (g.clone(), next.as_str(), *expire);
        let at_g = |n: Note| Note {
            head: Some(g.clone()),
            issue: pr,
            ..n
        };
        let mut early = receipt(&g);
        let mut body = state::routed_receipt(&s.owner, &early).unwrap();
        body.pr = pr;
        body.evidence = String::new();
        early.body = serde_json::to_string(&body).unwrap();
        let mut early = at_g(early);
        let second = {
            let mut r = answer(&r2, Family::Gemini, "Second opinion on G.");
            let mut body = state::routed_receipt(&s.owner, &r).unwrap();
            body.pr = pr;
            body.head = g.clone();
            r.body = serde_json::to_string(&body).unwrap();
            at_g(r)
        };
        b.send(&at_g(request(&r1, "Review G"))).await.unwrap();
        let source = b.send(&early).await.unwrap().seq;
        b.send(&at_g(request(&r1, "Review G again on the new main")))
            .await
            .unwrap();
        crate::routing::round(&no_gh, &s, &b, &read_pr(pr, &g))
            .await
            .unwrap();
        early.recipient = s.controller.clone();
        let notes = after(source).await;
        assert!(
            notes.iter().any(|n| n.note == early),
            "the findings were forwarded after the renewed request: {notes:?}"
        );
        if expire {
            let deleted = js_api(
                &h.url,
                "$JS.API.STREAM.MSG.DELETE.HGL_NOTES",
                &serde_json::json!({"seq": source}).to_string(),
            );
            assert!(deleted.contains("\"success\":true"), "{deleted}");
            let left = b.read_note_history_page(source, 1).await.unwrap().0;
            assert!(left.iter().all(|n| n.seq != source), "{left:?}");
        }
        b.send(&at_g(request(&r2, "Second opinion on G")))
            .await
            .unwrap();
        b.send(&second).await.unwrap();
        let seq = b.send(&ready("alpha", next)).await.unwrap().seq;
        crate::routing::round(&nonmerge, &s, &b, &read_pr(pr, next))
            .await
            .unwrap();
        let notes = after(seq).await;
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert_eq!(
            (notes[0].note.kind, &notes[0].note.recipient),
            (Kind::Review, &r1),
            "expired source: {expire}"
        );
        assert!(notes[1].note.body.contains(&format!(
            "alpha#{pr} at {next} → review by r1, retargeted from r1 at {}",
            &g[..8]
        )));
    }
    assert!(
        no_gh
            .calls()
            .iter()
            .all(|call| call.contains("reviewThreads"))
    );
}
