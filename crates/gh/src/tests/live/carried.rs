use super::*;

const REPO: &str = "hgl-ai";

/// hgl-ai#606: a receipt arriving after a train merge moved the head is not dropped as
/// superseded when the merge carries; a conflicting merge or a changed diff still drops it.
#[tokio::test]
async fn coordinator_keeps_receipts_that_carry_across_a_train_merge() {
    // The scenarios make a large future: keep it off the 2 MiB test thread's stack.
    Box::pin(scenarios()).await;
}

async fn scenarios() {
    use hgl_ai_config::ReviewPool;
    use hgl_ai_proto::{
        Family, HostRecord, ReceiptKind, ReviewReceipt, Role, Runtime, SeatRecord, TaskKey,
        TreeRecord, Verdict, utc_now_stamp,
    };

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let seat = |name| Seat::new(name).unwrap();
    let (r1, w1, a1) = (seat("r1"), seat("w1"), seat("a1"));

    let source = tempfile::tempdir().unwrap();
    let path = source.path();
    git(path, &["init", "--quiet", "--template=", "-b", "main"]);
    let write = |file: &str, text: &str| {
        std::fs::write(path.join(file), text).unwrap();
        git(path, &["add", file]);
        git(path, &["commit", "--quiet", "-m", text]);
        git(path, &["rev-parse", "HEAD"])
    };
    // Seven lines: a change on the first and a change on the last merge without a conflict.
    let lines = |first: &str, last: &str| format!("{first}\nb\nc\nd\ne\nf\n{last}\n");
    write("code.rs", "base");
    write("delay.rs", &lines("delay = 0ms", "unit = ms"));
    let base = git(path, &["rev-parse", "HEAD"]);
    // A pull request's reviewed commit, on its own branch off the first `main`.
    let reviewed = |name: &str| {
        git(path, &["switch", "--quiet", "-c", name, &base]);
        write("code.rs", name)
    };
    let merge = |branch: &str, other: &str, args: &[&str]| {
        git(path, &["switch", "--quiet", branch]);
        let mut all = vec!["merge", "--no-ff", "--no-edit"];
        all.extend_from_slice(args);
        all.push(other);
        git(path, &all);
        git(path, &["rev-parse", "HEAD"])
    };
    let names = [
        "clean",
        "findings",
        "authored",
        "unasked",
        "late",
        "parked",
        "delta",
        "signer",
        "intervening",
        "landed",
        "changed",
        "followed",
        "ahead-car",
        "stacked",
        "between",
        "replayed",
        "unread",
        "pushed",
        "conflict",
    ];
    let mut olds: std::collections::BTreeMap<&str, String> =
        names.iter().map(|&name| (name, reviewed(name))).collect();
    // A pull request that changes the delay's first line.
    git(path, &["switch", "--quiet", "-c", "semantic", &base]);
    let delay = write("delay.rs", &lines("delay = 2ms", "unit = ms"));
    olds.insert("semantic", delay);
    git(path, &["switch", "--quiet", "main"]);
    // Only the semantic case shares this file with main.
    write("delay.rs", &lines("delay = 0ms", "unit = s"));

    let mut heads: std::collections::BTreeMap<&str, String> = names
        .iter()
        .filter(|&&name| {
            !matches!(
                name,
                "conflict" | "ahead-car" | "changed" | "followed" | "between" | "delta"
            )
        })
        .map(|&name| (name, merge(name, "main", &[])))
        .collect();
    // Git merges that unit change into the reviewed file without a conflict.
    heads.insert("semantic", merge("semantic", "main", &[]));
    assert_eq!(
        git(path, &["show", "HEAD:delay.rs"]),
        lines("delay = 2ms", "unit = s").trim_end()
    );
    // A merge carrying an edit of its own.
    merge("changed", "main", &[]);
    std::fs::write(path.join("code.rs"), "edited in the merge").unwrap();
    git(path, &["commit", "--quiet", "-a", "--amend", "--no-edit"]);
    heads.insert("changed", git(path, &["rev-parse", "HEAD"]));
    // An ordinary commit pushed after a clean merge.
    merge("followed", "main", &[]);
    heads.insert("followed", write("code.rs", "pushed after the merge"));
    // The car ahead, not landed.
    git(path, &["switch", "--quiet", "-c", "front", "main"]);
    let front = write("front.rs", "car ahead");
    heads.insert("ahead-car", merge("ahead-car", "front", &[]));
    // Two merges, with another reviewer's findings at the first.
    let middle = merge("between", "main", &[]);
    git(path, &["switch", "--quiet", "main"]);
    write("later.rs", "later");
    heads.insert("between", merge("between", "main", &[]));
    // The same two merges, for findings that a delta review of an unlanded base must not clear.
    let delta_middle = merge("delta", "main", &[]);
    git(path, &["switch", "--quiet", "main"]);
    write("later-still.rs", "later still");
    heads.insert("delta", merge("delta", "main", &[]));
    // `main` changes the line the pull request changed: the merge needs a resolution.
    git(path, &["switch", "--quiet", "main"]);
    write("code.rs", "main's version");
    heads.insert("conflict", merge("conflict", "main", &["-Xours"]));
    // A manifest bump alone blocks carry even across a clean, disjoint merge.
    git(path, &["switch", "--quiet", "-c", "global", "main"]);
    olds.insert("global", write("code.rs", "global"));
    git(path, &["switch", "--quiet", "main"]);
    let main = write("Cargo.toml", "bump");
    heads.insert("global", merge("global", "main", &[]));

    let mut s = settings();
    s.repos = vec![REPO.into()];
    s.receipt_carry_url = path.to_str().unwrap().into();
    s.review_pools.insert(
        REPO.into(),
        ReviewPool {
            seats: vec![r1.clone()],
            ..Default::default()
        },
    );
    s.gates.entry(REPO.into()).or_default().train = true;
    let refresh_host = async || {
        b.host_put(&HostRecord {
            host: "test".into(),
            policy: Default::default(),
            power: Default::default(),
            min_free_gb: None,
            free_measured: false,
            seats: [(&r1, Role::Reviewer), (&a1, Role::Architect)]
                .into_iter()
                .map(|(seat, role)| SeatRecord {
                    profile: None,
                    seat: seat.clone(),
                    role,
                    runtime: Runtime::Agy,
                    family: Family::Claude,
                    model: "claude-test".into(),
                    effort: None,
                    turn: None,
                    held: None,
                    activity: None,
                })
                .collect(),
            memcap_gb: 64,
            work_root_free_gb: 200,
            bridge: None,
            accounts_capable: false,
            updated_at: utc_now_stamp(),
            seat_builds: None,
        })
        .await
        .unwrap();
    };
    refresh_host().await;
    let tree = |families: Vec<Family>| TreeRecord {
        host: "test".into(),
        seat: w1.clone(),
        task: TaskKey {
            repo: REPO.into(),
            issue: 980,
        },
        review: false,
        path: "tree".into(),
        branch: Some("codex/q980-fix".into()),
        created_at: utc_now_stamp(),
        size_bytes: 0,
        families,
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
    };
    b.tree_put(&tree(vec![Family::Kimi])).await.unwrap();

    let batch_with = |head: &str, draft: bool| {
        let pulls = serde_json::json!({"pullRequests": {"nodes": [
            {"number": 7, "headRefOid": head, "headRefName": "codex/q980-fix", "baseRefName": "main", "isDraft": draft}
        ]}});
        let response = serde_json::json!({"data": {
            "rateLimit": {"cost": 1, "remaining": 1000, "resetAt": "2100-01-01T00:00:00Z"},
            "r0": pulls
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
    let batch = |head: &str| batch_with(head, false);
    let github_reviews = |head: &str, draft: bool, compare: &str, reviews: &str| {
        FakeGh::default()
            .on("pulls/7/reviews?", reviews)
            .on(
                "pulls/7",
                &fixture("pr-open.json")
                    .replace(HEAD, head)
                    .replace("\"draft\": false", &format!("\"draft\": {draft}"))
                    .replace("codex/980-format-patterns", "codex/q980-fix"),
            )
            .on(
                "git/ref/heads/main",
                &serde_json::json!({"object": {"sha": main}}).to_string(),
            )
            // A delta review's base is off `main` unless a scenario says it landed.
            .on(
                "compare/",
                &serde_json::json!({"status": compare}).to_string(),
            )
    };
    let github_on =
        |head: &str, draft: bool, compare: &str| github_reviews(head, draft, compare, "[]");
    let github_with = |head: &str, draft: bool| github_on(head, draft, "diverged");
    let github = |head: &str| github_with(head, false);
    let receipt_based = |head: &str, verdict, review_base: Option<String>| {
        let body = serde_json::to_string(&ReviewReceipt {
            kind: ReceiptKind::Review,
            review_base,
            repo: REPO.into(),
            pr: 7,
            head: head.into(),
            main: base.clone(),
            reviewer: r1.clone(),
            family: Family::Claude,
            model: "claude-test".into(),
            verdict,
            evidence: "Scripted tests ran.".into(),
            limitations: "Linux".into(),
            findings: Vec::new(),
            disputes: Default::default(),
        })
        .unwrap();
        let mut n = Note::new(r1.clone(), s.coord_seat.clone(), Kind::Receipt, body);
        n.repo = Some(REPO.into());
        n.issue = 7;
        n.head = Some(head.into());
        n
    };
    let receipt = |head: &str, verdict| receipt_based(head, verdict, None);
    let everyone = [r1.clone(), w1.clone(), s.controller.clone()];
    let after = async |from| {
        b.read_notes(&everyone, from, 20, Duration::ZERO)
            .await
            .unwrap()
    };
    // The coordinator's review request at `name`'s reviewed head, which a receipt answers.
    let ask = async |name: &str| {
        let mut request = Note::new(
            s.controller.clone(),
            r1.clone(),
            Kind::Review,
            "Review before the train merge",
        );
        request.repo = Some(REPO.into());
        request.issue = 7;
        request.head = Some(olds[name].clone());
        b.send(&request).await.unwrap();
    };
    // Send the receipt for `name`'s reviewed head and route it once GitHub has its new one.
    let route = async |name: &str, verdict| {
        ask(name).await;
        let seq = b.send(&receipt(&olds[name], verdict)).await.unwrap().seq;
        crate::routing::round(&github(&heads[name]), &s, &b, &batch(&heads[name]))
            .await
            .unwrap();
        (seq, after(seq).await)
    };
    let candidate = |name: &str| {
        format!(
            "{REPO}#7 at {} → landing candidate (clean receipt by r1 carries to {}",
            olds[name],
            &heads[name][..8]
        )
    };
    let dropped = |name: &str| {
        format!(
            "{REPO}#7 at {} → dropped receipt from r1: superseded by {}",
            olds[name],
            &heads[name][..8]
        )
    };
    let only_digest = |notes: &[hgl_ai_bus::StreamNote], line: String| {
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(notes[0].note.kind, Kind::Note);
        assert!(
            notes[0].note.body.contains(&line),
            "expected {line:?} in {}",
            notes[0].note.body
        );
    };
    let forwarded = |notes: &[hgl_ai_bus::StreamNote], name: &str| {
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert_eq!(
            (notes[0].note.kind, &notes[0].note.recipient),
            (Kind::Receipt, &s.controller)
        );
        assert_eq!(notes[0].note.head.as_deref(), Some(olds[name].as_str()));
    };

    // Each stretch is its own boxed future, so no frame grows past the 2 MiB test stack.
    Box::pin(async {
        let (seq, notes) = route("clean", Verdict::Clean).await;
        only_digest(&notes, candidate("clean"));
        let event = b.routing_last(seq).await.unwrap().unwrap();
        assert_eq!(
            (event.rule.as_str(), event.action.as_str()),
            ("receipt-carried", "candidate")
        );

        // Even a clean merge cannot carry across a shared file or a global path.
        for name in ["conflict", "changed", "followed", "semantic", "global"] {
            let (_, notes) = route(name, Verdict::Clean).await;
            only_digest(&notes, dropped(name));
        }

        // The gate counts the same receipt only at the disjoint, non-global merge.
        for (name, counts) in [
            ("clean", true),
            ("conflict", false),
            ("changed", false),
            ("followed", false),
            ("semantic", false),
            ("global", false),
        ] {
            let gh = github(&heads[name]);
            let carried =
                crate::gate::has_carried_receipt(&gh, &s, &b, REPO, 7, &heads[name], &main).await;
            assert_eq!(carried.unwrap(), counts, "{name}");
        }
    })
    .await;
    Box::pin(async {
        // Keep the host record fresh across long runs so KV_HOSTS's HOSTS_TTL cannot
        // expire `r1`/`a1` mid-test under contention (hgl-ai#1972).
        refresh_host().await;
        // Findings still apply to the unchanged diff: the controller gets them.
        let (_, notes) = route("findings", Verdict::Findings).await;
        forwarded(&notes, "findings");
        assert!(notes[1].note.body.contains("forwarded receipt from r1"));

        // Another review's findings on the way to the new head stop the carry.
        let mut found = receipt(&middle, Verdict::Findings);
        found.recipient = s.controller.clone();
        b.send(&found).await.unwrap();
        let (_, notes) = route("between", Verdict::Clean).await;
        // `after` also returns nothing sent before `seq`.
        only_digest(&notes, dropped("between"));

        // A failed read leaves the receipt in the outbox; the replay routes it once.
        // The first matching entry answers, so the failure goes ahead of `main`'s answer.
        let failing = FakeGh::default()
            .push_fail_once("git/ref/heads/main", "HTTP 502: Bad Gateway")
            .on(
                "pulls/7",
                &fixture("pr-open.json")
                    .replace(HEAD, &heads["replayed"])
                    .replace("codex/980-format-patterns", "codex/q980-fix"),
            );
        ask("replayed").await;
        let seq = b
            .send(&receipt(&olds["replayed"], Verdict::Clean))
            .await
            .unwrap()
            .seq;
        assert!(
            crate::routing::round(&failing, &s, &b, &batch(&heads["replayed"]))
                .await
                .is_err()
        );
        assert!(after(seq).await.is_empty());
        for _ in 0..2 {
            crate::routing::round(
                &github(&heads["replayed"]),
                &s,
                &b,
                &batch(&heads["replayed"]),
            )
            .await
            .unwrap();
        }
        only_digest(&after(seq).await, candidate("replayed"));

        // A proof that cannot run drops nothing.
        let mut unreadable = s.clone();
        unreadable.receipt_carry_url = path.join("missing").to_str().unwrap().into();
        let seq = b
            .send(&receipt(&olds["unread"], Verdict::Clean))
            .await
            .unwrap()
            .seq;
        crate::routing::round(
            &github(&heads["unread"]),
            &unreadable,
            &b,
            &batch(&heads["unread"]),
        )
        .await
        .unwrap();
        let notes = after(seq).await;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(
            (notes[0].note.kind, &notes[0].note.recipient),
            (Kind::Receipt, &s.controller)
        );
        assert_eq!(notes[0].note.head.as_deref(), Some(olds["unread"].as_str()));
        assert_eq!(
            b.routing_last(seq).await.unwrap().unwrap().rule,
            "superseded-forward"
        );
    })
    .await;
    Box::pin(async {
        refresh_host().await;
        // A merge of the car ahead counts for the car behind it, and only for it.
        let (_, notes) = route("ahead-car", Verdict::Clean).await;
        only_digest(&notes, dropped("ahead-car"));
        let car = |pr, head: &str| crate::train::Car {
            pr,
            own: head.into(),
            ready_at: utc_now_stamp(),
            head: head.into(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: Vec::new(),
        };
        let lock = crate::lock::LandLock::acquire(&b, REPO, "test", Duration::ZERO)
            .await
            .unwrap();
        let mut snapshot = crate::train::read(&b, REPO).await.unwrap();
        snapshot.train.cars = vec![car(6, &front), car(7, &heads["ahead-car"])];
        crate::train::write(&b, REPO, &lock, &mut snapshot)
            .await
            .unwrap();
        lock.release().await;
        // A later receipt: a resend of the dropped note would be a duplicate.
        let mut again = receipt(&olds["ahead-car"], Verdict::Clean);
        again.created_at = "20260101T000000Z".into();
        again.body.push('\n');
        let seq = b.send(&again).await.unwrap().seq;
        crate::routing::round(
            &github(&heads["ahead-car"]),
            &s,
            &b,
            &batch(&heads["ahead-car"]),
        )
        .await
        .unwrap();
        only_digest(&after(seq).await, candidate("ahead-car"));

        // The train merges between planning a sendback and posting it.
        let old = &olds["pushed"];
        let mut request = Note::new(
            s.controller.clone(),
            r1.clone(),
            Kind::Review,
            "Review before the train merge",
        );
        request.repo = Some(REPO.into());
        request.issue = 7;
        request.head = Some(old.clone());
        b.send(&request).await.unwrap();
        let gh = github(&heads["pushed"]).on("comments?per_page", "[]");
        let seq = b.send(&receipt(old, Verdict::Findings)).await.unwrap().seq;
        crate::routing::round(&gh, &s, &b, &batch(old))
            .await
            .unwrap();
        forwarded(&after(seq).await, "pushed");
        assert_eq!(posts(&gh, "comments"), 0);

        // A stack delta review counts only once its base is on `main`: the controller decides.
        let delta = receipt_based(&olds["stacked"], Verdict::Clean, Some(front.clone()));
        let seq = b.send(&delta).await.unwrap().seq;
        // With a delta receipt on the pull request the proof reads `main`'s ancestry from GitHub.
        let gh = github(&heads["stacked"]);
        crate::routing::round(&gh, &s, &b, &batch(&heads["stacked"]))
            .await
            .unwrap();
        forwarded(&after(seq).await, "stacked");
    })
    .await;
    Box::pin(async {
        refresh_host().await;
        // A receipt nobody asked for goes to the controller, as at the exact head.
        let seq = b
            .send(&receipt(&olds["unasked"], Verdict::Clean))
            .await
            .unwrap()
            .seq;
        crate::routing::round(
            &github(&heads["unasked"]),
            &s,
            &b,
            &batch(&heads["unasked"]),
        )
        .await
        .unwrap();
        forwarded(&after(seq).await, "unasked");
        assert_eq!(
            b.routing_last(seq).await.unwrap().unwrap().rule,
            "receipt-carried-forward"
        );

        // A request that comes after the receipt, before the next round, answers nothing: the
        // controller gets the original.
        let seq = b
            .send(&receipt(&olds["late"], Verdict::Clean))
            .await
            .unwrap()
            .seq;
        ask("late").await;
        crate::routing::round(&github(&heads["late"]), &s, &b, &batch(&heads["late"]))
            .await
            .unwrap();
        // The request itself reaches the reviewer's inbox between the two.
        let notes: Vec<_> = after(seq)
            .await
            .into_iter()
            .filter(|n| n.note.kind != Kind::Review)
            .collect();
        forwarded(&notes, "late");
        assert_eq!(
            b.routing_last(seq).await.unwrap().unwrap().rule,
            "receipt-carried-forward"
        );

        // A parked (draft) pull request is no landing candidate: the controller keeps the receipt.
        ask("parked").await;
        let seq = b
            .send(&receipt(&olds["parked"], Verdict::Clean))
            .await
            .unwrap()
            .seq;
        crate::routing::round(
            &github_with(&heads["parked"], true),
            &s,
            &b,
            &batch_with(&heads["parked"], true),
        )
        .await
        .unwrap();
        forwarded(&after(seq).await, "parked");
        assert_eq!(
            b.routing_last(seq).await.unwrap().unwrap().rule,
            "receipt-carried-forward"
        );
    })
    .await;
    Box::pin(async {
        refresh_host().await;
        // A clean delta review whose base is off `main` clears no findings, as for the gate:
        // the coordinator and the gate agree the receipt does not reach the new head.
        ask("delta").await;
        for mut note in [
            receipt(&delta_middle, Verdict::Findings),
            receipt_based(&delta_middle, Verdict::Clean, Some(front.clone())),
        ] {
            note.recipient = s.controller.clone();
            b.send(&note).await.unwrap();
        }
        let gh = github(&heads["delta"]);
        let seq = b
            .send(&receipt(&olds["delta"], Verdict::Clean))
            .await
            .unwrap()
            .seq;
        crate::routing::round(&gh, &s, &b, &batch(&heads["delta"]))
            .await
            .unwrap();
        only_digest(&after(seq).await, dropped("delta"));
        let carried =
            crate::gate::has_carried_receipt(&gh, &s, &b, REPO, 7, &heads["delta"], &main).await;
        assert!(!carried.unwrap());

        // A stack delta review whose base has landed counts like any other (r6, P3).
        ask("landed").await;
        let landed = receipt_based(&olds["landed"], Verdict::Clean, Some(base.clone()));
        let seq = b.send(&landed).await.unwrap().seq;
        crate::routing::round(
            &github_on(&heads["landed"], false, "ahead"),
            &s,
            &b,
            &batch(&heads["landed"]),
        )
        .await
        .unwrap();
        only_digest(&after(seq).await, candidate("landed"));

        let mut barred = s.clone();
        barred.gates.entry(REPO.into()).or_default().owner_bar = true;

        // The owner approved a later head than the one a receipt is classified at: that
        // approval says nothing about this merge, so the controller gets the receipt (r6).
        ask("intervening").await;
        let at = |head: &str| {
            fixture("pr-open.json")
                .replace(HEAD, head)
                .replace("codex/980-format-patterns", "codex/q980-fix")
        };
        let later = heads["pushed"].clone();
        let approval = serde_json::json!([{
            "user": {"login": s.owner}, "state": "APPROVED", "commit_id": later
        }]);
        let gh = FakeGh::default()
            .on("pulls/7/reviews?", &approval.to_string())
            .once("pulls/7", &at(&heads["intervening"]))
            .on("pulls/7", &at(&later))
            .on(
                "git/ref/heads/main",
                &serde_json::json!({"object": {"sha": main}}).to_string(),
            )
            .on("compare/", r#"{"status": "diverged"}"#);
        let seq = b
            .send(&receipt(&olds["intervening"], Verdict::Clean))
            .await
            .unwrap()
            .seq;
        crate::routing::round(&gh, &barred, &b, &batch(&heads["intervening"]))
            .await
            .unwrap();
        forwarded(&after(seq).await, "intervening");

        // Under an owner bar the architect who signed off is an author, as for the train: a
        // reviewer of that family is the controller's, not a candidate (r6, P2).
        let signoff = ReviewReceipt {
            kind: ReceiptKind::Signoff,
            review_base: None,
            repo: REPO.into(),
            pr: 7,
            head: heads["signer"].clone(),
            main: base.clone(),
            reviewer: a1.clone(),
            family: Family::Claude,
            model: "claude-test".into(),
            verdict: Verdict::Clean,
            evidence: "Design signed off.".into(),
            limitations: String::new(),
            findings: Vec::new(),
            disputes: Default::default(),
        };
        let mut note = Note::new(
            a1.clone(),
            s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&signoff).unwrap(),
        );
        note.repo = Some(REPO.into());
        note.issue = 7;
        note.head = Some(heads["signer"].clone());
        b.send(&note).await.unwrap();
        ask("signer").await;
        let seq = b
            .send(&receipt(&olds["signer"], Verdict::Clean))
            .await
            .unwrap()
            .seq;
        // Refresh the host heartbeat right before verifying architect signoff so `a1`
        // cannot age out of KV_HOSTS before either the router or the gate reads it.
        refresh_host().await;
        let gh = github(&heads["signer"]);
        crate::routing::round(&gh, &barred, &b, &batch(&heads["signer"]))
            .await
            .unwrap();
        forwarded(&after(seq).await, "signer");
        assert_eq!(
            b.routing_last(seq).await.unwrap().unwrap().rule,
            "receipt-carried-forward"
        );
        let (head, owner) = (&heads["signer"], &barred);
        let barred_carries =
            crate::gate::has_carried_receipt(&gh, owner, &b, REPO, 7, head, &main).await;
        let open_carries =
            crate::gate::has_carried_receipt(&gh, &s, &b, REPO, 7, head, &main).await;
        assert!(!barred_carries.unwrap());
        assert!(open_carries.unwrap());

        // Without a matching architect signoff, unreadable approval reviews fail closed
        // instead of silently carrying or rejecting (hgl-ai#1972).
        let bad_reviews = github_reviews(&heads["clean"], false, "diverged", "{}");
        let err = crate::gate::has_carried_receipt(
            &bad_reviews,
            &barred,
            &b,
            REPO,
            7,
            &heads["clean"],
            &main,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, crate::Error::Invalid(ref msg) if msg == "unreadable approval reviews"),
            "unexpected error for unreadable approval reviews: {err:?}"
        );

        // The reviewer's family worked on the task: not a candidate. The ledger only grows,
        // so this goes last.
        refresh_host().await;
        b.tree_put(&tree(vec![Family::Kimi, Family::Claude]))
            .await
            .unwrap();
        let (_, notes) = route("authored", Verdict::Clean).await;
        forwarded(&notes, "authored");
    })
    .await;
}
