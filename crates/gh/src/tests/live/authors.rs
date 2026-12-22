use super::*;
use crate::table::PrInfo;
use hgl_ai_proto::{Family, ReadyAuthors, TaskKey};

fn comment(id: u64, body: &str) -> serde_json::Value {
    serde_json::json!({
        "databaseId": id,
        "author": {"login": "octo"},
        "body": body,
        "createdAt": format!("2026-01-05T09:{id:02}:00Z"),
        "updatedAt": format!("2026-01-05T09:{id:02}:00Z"),
    })
}

fn info(number: u64, head: &str, branch: &str, comments: &[serde_json::Value]) -> PrInfo {
    let s = settings();
    let pr = serde_json::json!({
        "number": number,
        "headRefOid": head,
        "headRefName": branch,
        "baseRefName": "main",
        "isDraft": false,
        "labels": {"nodes": [], "pageInfo": {"hasNextPage": false}},
        "reviewThreads": {"nodes": []},
        "early": {"totalCount": comments.len(), "nodes": comments},
        "late": {"nodes": comments},
        "reviews": {"nodes": []},
        "commits": {"nodes": []},
    });
    let batch = serde_json::json!({"data": {
        "rateLimit": {"cost": 1, "remaining": 1000, "resetAt": "2100-01-01T00:00:00Z"},
        "r0": {"pullRequests": {"nodes": [pr]}},
    }});
    crate::table::parse_batch(
        &batch,
        &["alpha".into()],
        &s.review_bot,
        &s.note_authors,
        &s.owner,
        "20260105T120000Z",
    )
    .unwrap()
    .0
    .remove(0)
}

fn stamped_ready(head: &str) -> Note {
    let mut note = Note::new(
        Seat::new("w1").unwrap(),
        Seat::new("coord").unwrap(),
        Kind::Ready,
        "[codex] Ready",
    );
    note.repo = Some("alpha".into());
    note.issue = 7;
    note.head = Some(head.into());
    note.ready_authors = Some(ReadyAuthors {
        task: TaskKey {
            repo: "alpha".into(),
            issue: 980,
        },
        families: vec![Family::Gpt],
    });
    note
}

async fn route(s: &crate::Settings, b: &Bus, infos: &[PrInfo]) -> crate::Result<()> {
    let fx = forgejo::gate(s, "alpha");
    fx.run(Box::pin(crate::routing::round(&fx.gh, &fx.s, b, infos)))
        .await
}

async fn gate(b: &Bus) -> crate::gate::Outcome {
    let fx = forgejo::entry_reads(1);
    fx.run(async {
        let (gh, s) = (&fx.gh, &fx.s);
        let pr = crate::gate::fetch_pr(gh, s, "alpha", 7).await.unwrap();
        crate::gate::evaluate(
            gh,
            s,
            Some(b),
            "alpha",
            7,
            HEAD,
            pr,
            &Default::default(),
            false,
            None,
            None,
        )
        .await
        .unwrap()
    })
    .await
}

fn assert_claude_blocked(outcome: &crate::gate::Outcome) {
    assert_eq!(
        outcome.kind(),
        crate::gate::Kind::Blocked,
        "{}",
        outcome.line
    );
    assert!(
        outcome.line.contains("another family must review"),
        "{}",
        outcome.line
    );
}

#[tokio::test]
async fn coordinator_preserves_authorship_through_moves_removal_and_new_heads() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    reviewed(&b, true, Family::Gpt).await;
    let mut tree = b.trees().await.unwrap().pop().unwrap();
    tree.families = vec![Family::Gpt, Family::Claude];
    b.tree_put(&tree).await.unwrap();
    let gpt = "[codex] Ready: alpha#7 at 1f461fa7\nAuthor w1, family gpt, model gpt-6.2-astra.";
    let original = info(7, HEAD, "codex/980-format-patterns", &[comment(1, gpt)]);
    route(&settings(), &b, std::slice::from_ref(&original))
        .await
        .unwrap();
    let key = crate::authors::key("alpha", 7);
    let first = b.state_get(&key).await.unwrap().unwrap();
    assert_eq!(
        first.value,
        "family claude w1 -\nfamily gpt w1 -\ntask 980\n"
    );

    b.send(&stamped_ready(HEAD)).await.unwrap();
    tree.branch = Some("codex/980-sibling".into());
    b.tree_put(&tree).await.unwrap();
    let sibling = info(8, &"8".repeat(40), "codex/980-sibling", &[]);
    route(&settings(), &b, &[original.clone(), sibling])
        .await
        .unwrap();
    assert_claude_blocked(&gate(&b).await);
    assert_eq!(
        b.state_get(&crate::authors::key("alpha", 8))
            .await
            .unwrap()
            .unwrap()
            .value,
        first.value
    );

    b.tree_del(&tree.key()).await.unwrap();
    assert_claude_blocked(&gate(&b).await);
    let moved = b.state_get(&key).await.unwrap().unwrap();
    assert_eq!(moved.value, first.value);

    let new_head = "3".repeat(40);
    let new_info = info(7, &new_head, "codex/980-format-patterns", &[]);
    b.send(&stamped_ready(&new_head)).await.unwrap();
    route(&settings(), &b, &[new_info]).await.unwrap();
    let after = b.state_get(&key).await.unwrap().unwrap();
    assert_eq!((after.value, after.revision), (first.value, first.revision));
}

#[tokio::test]
async fn record_retries_racing_writers_and_never_rewrites_an_unchanged_ledger() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let (one, two) = tokio::join!(
        crate::authors::record(&b, "alpha", 7, [980], [Family::Gpt]),
        crate::authors::record(&b, "alpha", 7, [981], [Family::Claude]),
    );
    one.unwrap();
    two.unwrap();
    let key = crate::authors::key("alpha", 7);
    let before = b.state_get(&key).await.unwrap().unwrap();
    assert_eq!(
        before.value,
        "family claude\nfamily gpt\ntask 980\ntask 981\n"
    );
    crate::authors::record(&b, "alpha", 7, [980, 981], [Family::Gpt, Family::Claude])
        .await
        .unwrap();
    let after = b.state_get(&key).await.unwrap().unwrap();
    assert_eq!(after.revision, before.revision);
}

#[tokio::test]
async fn restart_after_record_replays_ready_without_growing_the_ledger() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    reviewed(&b, true, Family::Gpt).await;
    let mut tree = b.trees().await.unwrap().pop().unwrap();
    tree.families = vec![Family::Gpt, Family::Claude];
    b.tree_put(&tree).await.unwrap();
    let original = info(7, HEAD, "codex/980-format-patterns", &[]);
    b.send(&stamped_ready(HEAD)).await.unwrap();
    b.state_put("test.fault.ready-authors", "stop")
        .await
        .unwrap();
    assert!(
        route(&settings(), &b, std::slice::from_ref(&original))
            .await
            .is_err()
    );
    let key = crate::authors::key("alpha", 7);
    let before = b.state_get(&key).await.unwrap().unwrap();
    b.state_del("test.fault.ready-authors").await.unwrap();

    let restarted = bus(&h).await;
    route(&settings(), &restarted, &[original]).await.unwrap();
    let after = restarted.state_get(&key).await.unwrap().unwrap();
    assert_eq!(
        (after.value, after.revision),
        (before.value, before.revision)
    );
}

#[tokio::test]
async fn malformed_ledgers_block_reads_and_writes() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let key = crate::authors::key("alpha", 7);
    b.state_put(&key, "not a ledger\n").await.unwrap();
    assert!(crate::authors::read(&b, "alpha", 7).await.is_err());
    assert!(
        crate::authors::record(&b, "alpha", 7, [980], [Family::Gpt])
            .await
            .is_err()
    );
    assert!(
        crate::authors::authors(&b, "alpha", 7, "branch", None)
            .await
            .is_err()
    );
    assert_eq!(
        b.state_get(&key).await.unwrap().unwrap().value,
        "not a ledger\n"
    );
}

#[tokio::test]
async fn ready_566_comment_alone_records_family_but_leaves_task_unknown() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let body = fixture("ready-566.txt");
    let original = info(7, HEAD, "unregistered", &[comment(1, &body)]);
    route(&settings(), &b, &[original]).await.unwrap();
    assert_eq!(
        b.state_get(&crate::authors::key("alpha", 7))
            .await
            .unwrap()
            .unwrap()
            .value,
        "family claude\n"
    );

    let s = settings();
    let mut receipt = crate::state::parse_receipt(&fixture("receipt.json")).unwrap();
    receipt.family = Family::Gemini;
    let mut note = Note::new(
        receipt.reviewer.clone(),
        s.controller.clone(),
        Kind::Receipt,
        serde_json::to_string(&receipt).unwrap(),
    );
    note.repo = Some("alpha".into());
    note.issue = 7;
    note.head = Some(HEAD.into());
    b.send(&note).await.unwrap();
    let outcome = gate(&b).await;
    assert_eq!(
        outcome.kind(),
        crate::gate::Kind::Blocked,
        "{}",
        outcome.line
    );
    assert!(
        outcome.line.contains(crate::authors::TASK_UNKNOWN),
        "{}",
        outcome.line
    );
}

#[tokio::test]
async fn stale_stamp_does_not_hold_a_later_ready() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    reviewed(&b, false, Family::Gpt).await;
    let mut tree = b.trees().await.unwrap().pop().unwrap();
    tree.families = vec![Family::Gpt, Family::Claude];
    b.tree_put(&tree).await.unwrap();
    let mut stale = stamped_ready(&"8".repeat(40));
    stale.issue = 8;
    b.send(&stale).await.unwrap();
    let mut current_ready = stamped_ready(HEAD);
    current_ready.ready_authors.as_mut().unwrap().families = vec![Family::Gpt, Family::Claude];
    b.send(&current_ready).await.unwrap();
    b.tree_del(&tree.key()).await.unwrap();
    let gpt = "[codex] Ready: alpha#7 at 1f461fa7\nAuthor w1, family gpt, model gpt-6.2-astra.";
    let current = info(7, HEAD, "codex/980-format-patterns", &[comment(1, gpt)]);
    route(&settings(), &b, &[current]).await.unwrap();
    assert!(
        b.state_get(&crate::authors::key("alpha", 8))
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        b.state_get(&crate::authors::key("alpha", 7))
            .await
            .unwrap()
            .unwrap()
            .value,
        "family claude w1 -\nfamily gpt w1 -\ntask 980\n"
    );
    assert_claude_blocked(&gate(&b).await);
}

#[tokio::test]
async fn controller_addressed_ready_survives_a_routing_mode_change() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    reviewed(&b, false, Family::Gpt).await;
    let mut tree = b.trees().await.unwrap().pop().unwrap();
    tree.families = vec![Family::Gpt, Family::Claude];
    tree.branch = Some("codex/980-sibling".into());
    b.tree_put(&tree).await.unwrap();
    let mut ready = stamped_ready(HEAD);
    ready.recipient = settings().controller.clone();
    ready.ready_authors.as_mut().unwrap().families = vec![Family::Gpt, Family::Claude];
    b.send(&ready).await.unwrap();
    b.tree_del(&tree.key()).await.unwrap();
    let gpt = "[codex] Ready: alpha#7 at 1f461fa7\nAuthor w1, family gpt, model gpt-6.2-astra.";
    let current = info(7, HEAD, "codex/980-format-patterns", &[comment(1, gpt)]);
    let mut routed = settings();
    routed.review_pools.insert(
        "alpha".into(),
        hgl_ai_config::ReviewPool {
            seats: vec![Seat::new("r1").unwrap()],
            ..Default::default()
        },
    );
    route(&routed, &b, &[current]).await.unwrap();
    assert_eq!(
        b.state_get(&crate::authors::key("alpha", 7))
            .await
            .unwrap()
            .unwrap()
            .value,
        "family claude w1 -\nfamily gpt w1 -\ntask 980\n"
    );
    assert_claude_blocked(&gate(&b).await);
    let (notes, _) = b
        .read_page(std::slice::from_ref(&settings().controller), 1, 100)
        .await
        .unwrap();
    assert!(
        notes.iter().any(|item| item.note == ready),
        "controller delivery is untouched"
    );
}

#[tokio::test]
async fn ready_pr_number_disambiguates_prs_at_the_same_head() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    reviewed(&b, false, Family::Gpt).await;
    let tree = b.trees().await.unwrap().pop().unwrap();
    b.tree_del(&tree.key()).await.unwrap();
    let seven = info(7, HEAD, "seven", &[]);
    let eight = info(8, HEAD, "eight", &[]);
    let mut task_ready = stamped_ready(HEAD);
    task_ready.issue = 980;
    task_ready.ready_authors.as_mut().unwrap().families = vec![Family::Gpt, Family::Claude];
    b.send(&task_ready).await.unwrap();
    route(&settings(), &b, &[seven.clone(), eight.clone()])
        .await
        .unwrap();
    for pr in [7, 8] {
        assert!(
            crate::authors::authors(&b, "alpha", pr, "branch", None)
                .await
                .is_err()
        );
    }

    let mut pr_ready = stamped_ready(HEAD);
    pr_ready.ready_authors.as_mut().unwrap().families = vec![Family::Gpt, Family::Claude];
    b.send(&pr_ready).await.unwrap();
    route(&settings(), &b, &[seven, eight]).await.unwrap();
    assert_claude_blocked(&gate(&b).await);
    assert!(
        crate::authors::authors(&b, "alpha", 8, "branch", None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn task_ready_preserves_families_but_only_pr_ready_binds_the_pull_request() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    reviewed(&b, false, Family::Gpt).await;
    let mut tree = b.trees().await.unwrap().pop().unwrap();
    tree.families = vec![Family::Gpt, Family::Claude];
    b.tree_put(&tree).await.unwrap();
    let mut task_ready = stamped_ready(HEAD);
    task_ready.issue = 980;
    b.send(&task_ready).await.unwrap();
    route(&settings(), &b, &[]).await.unwrap();
    b.tree_del(&tree.key()).await.unwrap();
    assert_eq!(
        b.state_get(&crate::authors::key("alpha", 980))
            .await
            .unwrap()
            .unwrap()
            .value,
        "family claude w1 -\nfamily gpt w1 -\ntask 980\n"
    );

    let gpt = "[codex] Ready: alpha#7 at 1f461fa7\nAuthor w1, family gpt, model gpt-6.2-astra.";
    let current = info(7, HEAD, "codex/980-format-patterns", &[comment(1, gpt)]);
    route(&settings(), &b, std::slice::from_ref(&current))
        .await
        .unwrap();
    let unbound = gate(&b).await;
    assert_eq!(
        unbound.kind(),
        crate::gate::Kind::Blocked,
        "{}",
        unbound.line
    );
    assert!(
        unbound.line.contains(crate::authors::TASK_UNKNOWN),
        "{}",
        unbound.line
    );

    b.send(&stamped_ready(HEAD)).await.unwrap();
    route(&settings(), &b, &[current]).await.unwrap();
    assert_claude_blocked(&gate(&b).await);
}

#[tokio::test]
async fn shared_controller_coordinator_seat_still_records_ready_stamps() {
    manual_routing_still_records_ready_stamps(None).await;
}

/// r5 at 4c0d7a51: with no automatic pool, a reserved coordinator address is accepted too.
#[tokio::test]
async fn reserved_coordinator_address_still_records_ready_stamps() {
    manual_routing_still_records_ready_stamps(Some(Seat::new("all").unwrap())).await;
}

/// Manual routing (the controller's seat, or a reserved address, as the coordinator) routes
/// nothing but still records a controller-addressed stamp and each round's facts.
async fn manual_routing_still_records_ready_stamps(coord: Option<Seat>) {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    reviewed(&b, false, Family::Gpt).await;
    let tree = b.trees().await.unwrap().pop().unwrap();
    let gpt = "[codex] Ready: alpha#7 at 1f461fa7\nAuthor w1, family gpt, model gpt-6.2-astra.";
    let current = info(7, HEAD, "codex/980-format-patterns", &[comment(1, gpt)]);
    route(&settings(), &b, std::slice::from_ref(&current))
        .await
        .unwrap();
    b.tree_del(&tree.key()).await.unwrap();
    assert_eq!(
        b.state_get(&crate::authors::key("alpha", 7))
            .await
            .unwrap()
            .unwrap()
            .value,
        "family gpt w1 -\ntask 980\n"
    );

    let mut shared = settings();
    shared.coord_seat = coord.unwrap_or_else(|| shared.controller.clone());
    let mut ready = stamped_ready(HEAD);
    ready.recipient = shared.controller.clone();
    ready.ready_authors.as_mut().unwrap().families = vec![Family::Gpt, Family::Claude];
    b.send(&ready).await.unwrap();
    route(&shared, &b, &[current]).await.unwrap();
    assert_eq!(
        b.state_get(&crate::authors::key("alpha", 7))
            .await
            .unwrap()
            .unwrap()
            .value,
        "family claude w1 -\nfamily gpt w1 -\ntask 980\n"
    );
    assert_claude_blocked(&gate(&b).await);
}

#[tokio::test]
async fn both_gates_refuse_an_unreadable_contributor_tree() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    crate::authors::record(&b, "alpha", 7, [980], [Family::Gpt])
        .await
        .unwrap();
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    let kv = js.get_key_value(hgl_ai_proto::KV_TREES).await.unwrap();
    kv.put("contributor", "{".into()).await.unwrap();
    for result in [
        crate::authors::bound(&b, "alpha", 7, "branch", None).await,
        crate::authors::authors_or_branch_tasks(&b, "alpha", 7, "branch").await,
    ] {
        assert!(
            matches!(result, Err(crate::Error::Invalid(why)) if why.contains("tree records not read whole"))
        );
    }
}

async fn verification(
    b: &Bus,
    s: &crate::Settings,
    head: &str,
    main: &str,
) -> Option<crate::gate::policy::VerifiedReviews> {
    let receipts = crate::gate::receipts(b, s, "alpha", 7).await.unwrap();
    crate::gate::policy::VerifiedReviews::read(
        b,
        s,
        "alpha",
        7,
        (head, main),
        crate::gate::clean_at_head(&receipts, head),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn dispatch_rechecks_the_simple_label_and_fresh_receipts() {
    let (hub, b) = review_hub().await;
    review_host(
        &b,
        &[
            ("r1", "reviewer", "gpt", "gpt-6.2-sol"),
            ("r2", "reviewer", "gpt", "gpt-6.3-astra"),
        ],
    )
    .await;
    let mut fx = crate::testutil::forgejo::Fixture::new(&["alpha"]);
    authorize_review_hub(&hub, &b, &mut fx.s);
    let main = "c".repeat(40);
    fx.api.set(|r| {
        r.main = main.clone();
        r.pull(7, HEAD);
        r.change_file(7, "code", "", &"added\n".repeat(41));
        r.labels.insert(1, "complexity:simple".into());
        r.issue(980).labels.push(1);
    });
    crate::authors::record(&b, "alpha", 7, [980], [Family::Gpt])
        .await
        .unwrap();
    let mut body = crate::testutil::json("receipt.json");
    body["main"] = main.clone().into();
    body["family"] = "gpt".into();
    body["model"] = "gpt-6.2-sol".into();
    let mut n = Note::new(
        Seat::new("r1").unwrap(),
        fx.s.controller.clone(),
        Kind::Receipt,
        body.to_string(),
    );
    n.repo = Some("alpha".into());
    n.issue = 7;
    n.head = Some(HEAD.into());
    n.receipt_identity = Some((
        hgl_ai_proto::Role::Reviewer,
        "gpt".into(),
        "gpt-6.2-sol".into(),
    ));
    assign_review(&b, &fx.s, &mut n).await;
    b.send(&n).await.unwrap();
    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
        let f = crate::gate::Facts {
            pr: crate::gate::fetch_pr(&fx.gh, &fx.s, "alpha", 7)
                .await
                .unwrap(),
            verified: verification(&b, &fx.s, HEAD, &main).await,
            receipts: Some(Ok(crate::gate::receipts(&b, &fx.s, "alpha", 7)
                .await
                .unwrap())),
            authors: Some(Ok(vec![Family::Gpt])),
            ..Default::default()
        };
        let dispatch = crate::gate::DispatchReview {
            settings: &fx.s,
            facts: &f,
            closes: None,
        };
        dispatch.confirm(&forge, &b, "alpha", &main).await.unwrap();
        register_author(&b, "alpha", Family::Gpt).await;
        let mut tree = b.trees().await.unwrap().pop().unwrap();
        tree.seat = n.sender.clone();
        b.tree_put(&tree).await.unwrap();
        assert!(dispatch.confirm(&forge, &b, "alpha", &main).await.is_err());
        b.tree_del(&tree.key()).await.unwrap();
        fx.api.set(|r| r.issue(980).labels.clear());
        assert!(dispatch.confirm(&forge, &b, "alpha", &main).await.is_err());
        let mut astra = n.clone();
        astra.sender = Seat::new("r2").unwrap();
        astra.body = n
            .body
            .replace("r1", "r2")
            .replace("gpt-6.2-sol", "gpt-6.3-astra");
        astra.receipt_identity.as_mut().unwrap().2 = "gpt-6.3-astra".into();
        b.send(&astra).await.unwrap();
        let seq = b.send_with_id(&n, "sol-reissue").await.unwrap().seq;
        let mut copy = n.clone();
        copy.recipient = fx.s.coord_seat.clone();
        b.send_with_id(&copy, &format!("coord-routing-{seq}"))
            .await
            .unwrap();
        assert_eq!(
            crate::gate::receipts(&b, &fx.s, "alpha", 7)
                .await
                .unwrap()
                .len(),
            3
        );
        // The selected original and task class are pinned through dispatch.
        assert!(dispatch.confirm(&forge, &b, "alpha", &main).await.is_err());
        tree.seat = astra.sender;
        b.tree_put(&tree).await.unwrap();
        assert!(dispatch.confirm(&forge, &b, "alpha", &main).await.is_err());
        b.tree_del(&tree.key()).await.unwrap();
        fx.api.set(|r| r.issue(980).labels.push(1));
        body["verdict"] = "findings".into();
        n.body = body.to_string();
        b.send(&n).await.unwrap();
        assert!(dispatch.confirm(&forge, &b, "alpha", &main).await.is_err());
    })
    .await;
}

#[tokio::test]
async fn both_gates_keep_later_findings_after_the_reviewers_role_or_family_changes() {
    use crate::land::check;
    use crate::testutil::forgejo::{Fixture, git::Repos};
    let (hub, b) = review_hub().await;
    let git = Repos::new();
    let head = git.head(7);
    let remote = super::git_http::GitHttp::start(git.forge.clone()).await;
    let mut fx = Fixture::with_clone_url("alpha", &remote.url);
    authorize_review_hub(&hub, &b, &mut fx.s);
    fx.api.set(|r| {
        r.main = git.base.clone();
        r.pull(7, &head);
        r.change_file(7, "src/lib.rs", "", &"added\n".repeat(41));
        r.labels.insert(1, "complexity:standard".into());
        r.issue(980).labels.push(1);
    });
    crate::authors::record(&b, "alpha", 7, [980], [Family::Gpt])
        .await
        .unwrap();
    let sol = ("r1", "reviewer", "gpt", "gpt-6.2-sol");
    let astra = ("r2", "reviewer", "gpt", "gpt-6.3-astra");
    let third = ("r3", "reviewer", "gpt", astra.3);
    review_host(&b, &[sol, astra, third]).await;
    let receipt = |sender: &str, model: &str, verdict: &str| {
        let mut body = crate::testutil::json("receipt.json");
        body["head"] = head.clone().into();
        body["main"] = git.base.clone().into();
        body["family"] = "gpt".into();
        body["model"] = model.into();
        body["reviewer"] = sender.into();
        body["verdict"] = verdict.into();
        let mut note = Note::new(
            Seat::new(sender).unwrap(),
            fx.s.controller.clone(),
            Kind::Receipt,
            body.to_string(),
        );
        note.repo = Some("alpha".into());
        note.issue = 7;
        note.head = Some(head.clone());
        note.receipt_identity = Some((hgl_ai_proto::Role::Reviewer, "gpt".into(), model.into()));
        note
    };
    let mut first = receipt(sol.0, sol.3, "clean");
    assign_review(&b, &fx.s, &mut first).await;
    b.send(&first).await.unwrap();
    let final_review = receipt(astra.0, astra.3, "clean");
    b.send(&final_review).await.unwrap();
    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
        let mut facts = crate::gate::Facts {
            verified: verification(&b, &fx.s, &head, &git.base).await,
            pr: crate::gate::fetch_pr(&fx.gh, &fx.s, "alpha", 7)
                .await
                .unwrap(),
            authors: Some(Ok(vec![Family::Gpt])),
            ..Default::default()
        };
        let dispatch = crate::gate::DispatchReview {
            settings: &fx.s,
            facts: &facts,
            closes: None,
        };
        dispatch
            .confirm(&forge, &b, "alpha", &git.base)
            .await
            .unwrap();
        b.send(&receipt(third.0, third.3, "findings"))
            .await
            .unwrap();
        for changed in [
            ("r3", "implementor", "gpt", astra.3),
            ("r3", "reviewer", "claude", "claude-opus-5-5"),
        ] {
            review_host(&b, &[sol, astra, changed]).await;
            let report = Box::pin(check::check(&forge, &fx.s, &b, "alpha", 7, Some(&head)))
                .await
                .unwrap();
            assert_eq!(
                report.lines[3].status,
                check::Status::Fails,
                "{}",
                report.text()
            );
            assert!(
                dispatch
                    .confirm(&forge, &b, "alpha", &git.base)
                    .await
                    .is_err()
            );
        }
        let mut fresh = first.clone();
        fresh.body.push(' ');
        b.send(&fresh).await.unwrap();
        facts.verified = verification(&b, &fx.s, &head, &git.base).await;
        let dispatch = crate::gate::DispatchReview {
            settings: &fx.s,
            facts: &facts,
            closes: None,
        };
        dispatch
            .confirm(&forge, &b, "alpha", &git.base)
            .await
            .unwrap();
        let report = Box::pin(check::check(&forge, &fx.s, &b, "alpha", 7, Some(&head)))
            .await
            .unwrap();
        assert_eq!(
            report.lines[3].status,
            check::Status::Holds,
            "{}",
            report.text()
        );
    })
    .await;
}

#[tokio::test]
async fn a_superseded_dispatch_cannot_overwrite_the_landing_review() {
    use crate::{gate::policy::SolApproval, lock::LandLock};
    use std::time::Duration;
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let first = LandLock::acquire(&b, "alpha", "first", Duration::ZERO)
        .await
        .unwrap();
    let sol = Some(SolApproval {
        main: "a".repeat(40),
        head: HEAD.into(),
        reviewer: "r1".into(),
        model: "gpt-6.2-sol".into(),
    });
    SolApproval::dispatch(&b, &first, "alpha", 7, &sol)
        .await
        .unwrap();
    assert!(
        b.lock_snapshot(first.name())
            .await
            .unwrap()
            .unwrap()
            .release_unchanged()
            .await
            .unwrap()
    );
    let second = LandLock::acquire(&b, "alpha", "second", Duration::ZERO)
        .await
        .unwrap();
    // The winning dispatch required Astra. A paused Sol writer resumes afterwards.
    SolApproval::dispatch(&b, &second, "alpha", 7, &None)
        .await
        .unwrap();
    let late = SolApproval::dispatch(&b, &first, "alpha", 7, &sol).await;
    assert!(matches!(late, Err(crate::Error::LeaseLost(_))), "{late:?}");
    let key = SolApproval::key("alpha", 7);
    assert_eq!(b.state_get(&key).await.unwrap().unwrap().value, "null");
    first.release().await;
    second.release().await;
}

#[tokio::test]
async fn neither_gate_accepts_a_contributor_after_handoff_and_tree_retirement() {
    use crate::land::check;
    use crate::testutil::forgejo::{Fixture, git::Repos};
    let (hub, b) = review_hub().await;
    let git = Repos::new();
    let head = git.head(7);
    let remote = super::git_http::GitHttp::start(git.forge.clone()).await;
    let mut fx = Fixture::with_clone_url("alpha", &remote.url);
    authorize_review_hub(&hub, &b, &mut fx.s);
    fx.api.set(|r| {
        r.main = git.base.clone();
        r.pull(7, &head);
        r.change_file(7, "src/lib.rs", "", "new line");
        r.labels.insert(1, "complexity:standard".into());
        r.issue(980).labels.push(1);
    });

    // w1's task tree, w2's Ready after handoff and w3's signed comment
    // contribute the same family. None of the trees remain at gate time.
    register_author(&b, "alpha", Family::Gpt).await;
    let trees = b.trees().await.unwrap();
    crate::authors::record_round(&b, &[], &trees).await.unwrap();
    b.tree_del(&trees[0].key()).await.unwrap();
    let mut ready = stamped_ready(&head);
    ready.sender = Seat::new("w2").unwrap();
    crate::authors::record_ready(&b, &[], &ready).await.unwrap();
    let signed = format!("[codex] (w3) Ready: alpha#7 at {head} (family gpt, model gpt-6.2-sol)");
    let legacy = format!("[codex] (w4) Ready: alpha#7 at {head}");
    let pr = info(
        7,
        &head,
        "branch",
        &[comment(1, &signed), comment(2, &legacy)],
    );
    crate::authors::record_round(&b, &[pr], &[]).await.unwrap();
    assert!(b.trees().await.unwrap().is_empty());
    let authors = crate::authors::bound(&b, "alpha", 7, "branch", None)
        .await
        .unwrap();
    assert_eq!(authors.families, [Family::Gpt]);
    assert!(authors.seats.contains("w4"));
    // The same role stamp cannot override a missing seat (r5),
    // implementor (r6), different family (r7), or different model (r8).
    let mut records = ["w1", "w2", "w3", "w4", "r4"]
        .map(|seat| (seat, "reviewer", "gpt", "gpt-6.2-sol"))
        .to_vec();
    records.extend([
        ("r6", "implementor", "gpt", "gpt-6.2-sol"),
        ("r7", "reviewer", "claude", "claude-opus-5-5"),
        ("r8", "reviewer", "gpt", "gpt-6.3-astra"),
    ]);
    review_host(&b, &records).await;

    fx.run(async {
        let forge = crate::forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
        let mut facts = crate::gate::Facts {
            pr: crate::gate::fetch_pr(&fx.gh, &fx.s, "alpha", 7)
                .await
                .unwrap(),
            authors: Some(Ok(vec![Family::Gpt])),
            ..Default::default()
        };
        for sender in ["w1", "w2", "w3", "w4", "r5", "r6", "r7", "r8", "r4"] {
            let mut body = crate::testutil::json("receipt.json");
            body["head"] = head.clone().into();
            body["main"] = git.base.clone().into();
            body["family"] = "gpt".into();
            body["model"] = "gpt-6.2-sol".into();
            body["reviewer"] = sender.into();
            let mut clean = Note::new(
                Seat::new(sender).unwrap(),
                fx.s.controller.clone(),
                Kind::Receipt,
                body.to_string(),
            );
            clean.repo = Some("alpha".into());
            clean.issue = 7;
            clean.head = Some(head.clone());
            clean.receipt_identity = Some((
                hgl_ai_proto::Role::Reviewer,
                "gpt".into(),
                "gpt-6.2-sol".into(),
            ));
            assign_review(&b, &fx.s, &mut clean).await;
            b.send(&clean).await.unwrap();
            facts.verified = verification(&b, &fx.s, &head, &git.base).await;
            let dispatch = crate::gate::DispatchReview {
                settings: &fx.s,
                facts: &facts,
                closes: None,
            };
            let independent = sender == "r4";
            assert_eq!(
                dispatch
                    .confirm(&forge, &b, "alpha", &git.base)
                    .await
                    .is_ok(),
                independent,
                "{sender}"
            );
            let report = Box::pin(check::check(&forge, &fx.s, &b, "alpha", 7, Some(&head)))
                .await
                .unwrap();
            assert_eq!(
                report.lines[1].status == check::Status::Holds,
                independent,
                "{sender}: {}",
                report.text()
            );
        }
    })
    .await;
}

/// hgl-ai#3047: every pass replayed the controller's whole inbox, 2,600 stamped Readys with a
/// tree listing each.
#[tokio::test]
async fn a_controller_ready_is_recorded_once_and_a_new_stream_seat_or_intake_starts_again() {
    use crate::authors::record_controller_readys;
    use crate::lock::LandLock;
    use std::time::Duration;
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let lease = LandLock::acquire_named(&b, "lock.coord.routing", "coord", Duration::ZERO)
        .await
        .unwrap();
    let controller = settings().controller;
    let send = |sender: &'static str, issue: u64| {
        let mut ready = stamped_ready(HEAD);
        ready.recipient = controller.clone();
        ready.sender = Seat::new(sender).unwrap();
        ready.issue = issue;
        let b = &b;
        async move { b.send(&ready).await.unwrap().seq }
    };
    let record = |to: &Seat, through: u64| {
        let (b, lease, to) = (&b, &lease, to.clone());
        async move {
            record_controller_readys(b, &to, &[], lease, through)
                .await
                .unwrap()
        }
    };
    let seats = |issue: u64| {
        let b = &b;
        async move {
            let ledger = b.state_get(&crate::authors::key("alpha", issue)).await;
            ledger.unwrap().map(|e| e.value).unwrap_or_default()
        }
    };

    send("w1", 7).await;
    let second = send("w2", 7).await;
    let later = send("w3", 8).await;
    // A round decides nothing on a note sent after its forge read began.
    assert_eq!(record(&controller, second).await, 2);
    assert!(seats(7).await.contains("w2"));
    assert!(seats(8).await.is_empty());
    assert_eq!(record(&controller, later).await, 1);
    assert!(seats(8).await.contains("w3"));
    assert_eq!(record(&controller, u64::MAX).await, 0);
    send("w4", 8).await;
    assert_eq!(record(&controller, u64::MAX).await, 1);
    assert!(seats(8).await.contains("w4"));

    // A Ready that cannot be recorded stays due.
    let ledger = crate::authors::key("alpha", 9);
    b.state_put(&ledger, "unreadable").await.unwrap();
    send("w5", 9).await;
    let failed = record_controller_readys(&b, &controller, &[], &lease, u64::MAX).await;
    assert!(failed.is_err());
    b.state_del(&ledger).await.unwrap();
    assert_eq!(record(&controller, u64::MAX).await, 1);
    assert!(seats(9).await.contains("w5"));

    // The cursor names its inbox and stream.
    assert_eq!(record(&Seat::new("other").unwrap(), u64::MAX).await, 0);
    assert_eq!(record(&controller, u64::MAX).await, 5);
    // And the intake that chose its notes: a Ready refused before can count now.
    let router = bus(&h).await.with_coord_seat(Seat::new("router").unwrap());
    let again = record_controller_readys(&router, &controller, &[], &lease, u64::MAX).await;
    assert_eq!(again.unwrap(), 5);
    assert_eq!(record(&controller, u64::MAX).await, 5);
    let reply = js_api(&h.url, "$JS.API.STREAM.DELETE.HGL_NOTES", "");
    assert!(reply.contains("\"success\":true"), "{reply}");
    b.provision().await.unwrap();
    send("w6", 8).await;
    assert_eq!(record(&controller, u64::MAX).await, 1);
    assert!(seats(8).await.contains("w6"));
    lease.release().await;
}
