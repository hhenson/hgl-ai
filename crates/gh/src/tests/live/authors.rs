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
async fn legacy_author_cannot_waive_after_handoff_or_ledger_replay() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.gates.entry("alpha".into()).or_default().gpt_review_waiver = true;
    register_pr_author(&b, "alpha").await;
    let mut tree = b.trees().await.unwrap().pop().unwrap();
    let branch = tree.branch.as_deref().unwrap();
    // w1 worked before the ledger tracked seats. Only w2's tree remains.
    crate::authors::record(&b, "alpha", 980, [980], [Family::Gpt])
        .await
        .unwrap();
    crate::authors::record(&b, "alpha", 7, [980], [])
        .await
        .unwrap();
    b.tree_del(&tree.key()).await.unwrap();
    tree.seat = Seat::new("w2").unwrap();
    b.tree_put(&tree).await.unwrap();
    let check = async |bus: &Bus| {
        for authors in [
            crate::authors::gate_authors(bus, "alpha", 7, branch, None, true)
                .await
                .unwrap(),
            crate::authors::authors_or_branch_tasks(bus, "alpha", 7, branch)
                .await
                .unwrap(),
        ] {
            assert_eq!(authors.families, [Family::Gpt]);
            assert!(
                !crate::gate::waiver::Policy::new(true, &authors.gpt_seats, false).permits("w1")
            );
        }
    };
    check(&b).await;
    let mut ready = stamped_ready(HEAD);
    ready.sender = tree.seat.clone();
    crate::authors::record_ready(&b, &s, &ready).await.unwrap();
    crate::authors::record_round(&b, &s, &[], std::slice::from_ref(&tree))
        .await
        .unwrap();
    b.tree_del(&tree.key()).await.unwrap();
    let restarted = bus(&h).await;
    check(&restarted).await;
    let key = crate::authors::key("alpha", 980);
    assert_eq!(
        restarted.state_get(&key).await.unwrap().unwrap().value,
        "family gpt\nfamily gpt w2 -\ntask 980\n"
    );
}

#[tokio::test]
async fn waiver_requires_seats_for_every_ready_on_the_pr() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.gates.entry("alpha".into()).or_default().gpt_review_waiver = true;
    register_pr_author(&b, "alpha").await;
    let trees = b.trees().await.unwrap();
    let branch = trees[0].branch.as_deref().unwrap();
    let signed = comment(
        1,
        "[codex] (w2) Ready: alpha#7 at 1f461fa7 (family gpt, model gpt-sol)",
    );
    let unsigned = comment(
        2,
        "[codex] Ready: alpha#7 at 1f461fa7 (family gpt, model gpt-sol)",
    );
    for (comments, known) in [
        (vec![signed.clone()], true),
        (vec![signed.clone(), unsigned], false),
        (vec![signed], false),
    ] {
        let pr = info(7, HEAD, branch, &comments);
        crate::authors::record_round(&b, &s, &[pr], &trees)
            .await
            .unwrap();
        let authors = crate::authors::authors_or_branch_tasks(&b, "alpha", 7, branch)
            .await
            .unwrap();
        let policy = crate::gate::waiver::Policy::new(true, &authors.gpt_seats, false);
        assert!(!policy.permits("w1") && !policy.permits("w2"));
        assert_eq!(policy.permits("r3"), known);
    }
}

#[tokio::test]
async fn incomplete_ready_history_blocks_waiver_after_handoff() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.gates.entry("alpha".into()).or_default().gpt_review_waiver = true;
    register_pr_author(&b, "alpha").await;
    let trees = b.trees().await.unwrap();
    let branch = trees[0].branch.as_deref().unwrap();
    for (pr, prior) in [
        (7, Some("[codex] Ready: alpha#7 at 11111111")),
        (8, Some("[codex] (w2) Ready: alpha#8 at 11111111")),
        (
            9,
            Some("[codex] (w2) Ready: alpha#9 at 11111111 (family ???, model gpt-sol)"),
        ),
        (10, None),
    ] {
        let comments = prior.map(|body| comment(1, body));
        let mut old = info(pr, HEAD, branch, comments.as_slice());
        old.comment_gap = prior.is_none();
        crate::authors::record_round(&b, &s, &[old], &[])
            .await
            .unwrap();
        let signed = comment(
            2,
            &format!("[codex] (w1) Ready: alpha#{pr} at 1f461fa7 (family gpt, model gpt-sol)"),
        );
        let current = info(pr, HEAD, branch, &[signed]);
        crate::authors::record_round(&b, &s, &[current], &trees)
            .await
            .unwrap();
        for authors in [
            crate::authors::gate_authors(&b, "alpha", pr, branch, None, true)
                .await
                .unwrap(),
            crate::authors::authors_or_branch_tasks(&b, "alpha", pr, branch)
                .await
                .unwrap(),
        ] {
            assert_eq!(authors.families, [Family::Gpt]);
            assert!(authors.gpt_seats.is_empty(), "PR {pr}");
        }
    }
}

#[tokio::test]
async fn unreadable_tree_disables_waiver_without_breaking_family_check() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.gates.entry("alpha".into()).or_default().gpt_review_waiver = true;
    register_pr_author(&b, "alpha").await;
    let trees = b.trees().await.unwrap();
    let branch = trees[0].branch.as_deref().unwrap();
    let pr = info(7, HEAD, branch, &[]);
    crate::authors::record_round(&b, &s, &[pr], &trees)
        .await
        .unwrap();
    let authors = || crate::authors::gate_authors(&b, "alpha", 7, branch, None, true);
    assert!(authors().await.unwrap().gpt_seats.contains("w1"));
    let raw = async_nats::connect(&h.url).await.unwrap();
    async_nats::jetstream::new(raw)
        .get_key_value(hgl_ai_proto::KV_TREES)
        .await
        .unwrap()
        .put("unrelated", "malformed".into())
        .await
        .unwrap();
    let ordinary = authors().await.unwrap();
    assert_eq!(ordinary.families, [Family::Gpt]);
    assert!(ordinary.gpt_seats.is_empty());
}

#[tokio::test]
async fn coordinator_preserves_authorship_through_moves_removal_and_new_heads() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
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
    assert_eq!(first.value, "family claude\nfamily gpt\ntask 980\n");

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
    authored_and_reviewed(&b).await;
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
    reviewed(&b, false).await;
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
        "family claude\nfamily gpt\ntask 980\n"
    );
    assert_claude_blocked(&gate(&b).await);
}

#[tokio::test]
async fn controller_addressed_ready_survives_a_routing_mode_change() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    reviewed(&b, false).await;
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
        "family claude\nfamily gpt\ntask 980\n"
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
    reviewed(&b, false).await;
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
    reviewed(&b, false).await;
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
        "family claude\nfamily gpt\ntask 980\n"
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
    reviewed(&b, false).await;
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
        "family gpt\ntask 980\n"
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
        "family claude\nfamily gpt\ntask 980\n"
    );
    assert_claude_blocked(&gate(&b).await);
}
