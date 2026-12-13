use hgl_ai_proto::{Family, HostRecord, ReceiptKind, Role, Runtime, SeatRecord, utc_now_stamp};
use serde_json::json;

use super::*;
use crate::forge::http::Method;
use crate::gate::{self, Opts};
use crate::testutil::forgejo::Fixture;
use crate::verdict::{self, SignoffRequest, VerdictOutcome};

const MAIN: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
const STALE: &str = "9999999999999999999999999999999999999999";

fn owner_bar() -> crate::Settings {
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.gates.entry("alpha".into()).or_default().owner_bar = true;
    s
}

async fn register_seats(b: &Bus, s: &crate::Settings) {
    let record = |seat: &str, role: Role| SeatRecord {
        profile: None,
        seat: Seat::new(seat).unwrap(),
        role,
        runtime: Runtime::Claude,
        family: Family::Claude,
        model: "test-model".into(),
        effort: None,
        turn: None,
        held: None,
        activity: None,
    };
    b.host_put(&HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: s.host.clone(),
        seats: vec![
            record("architect", Role::Architect),
            record("r2", Role::Reviewer),
        ],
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
}

async fn bind_pr_task(b: &Bus, repo: &str) {
    crate::authors::record(b, repo, 7, [980], []).await.unwrap();
}

fn scenario(
    s: &crate::Settings,
    repo: &str,
    head: &str,
    main: &str,
    parents: &[&str],
    owner_approved: bool,
) -> Fixture {
    let fx = forgejo::gate(s, repo);
    fx.api.set(|r| {
        r.main = main.into();
        r.pulls.get_mut(&7).unwrap().head = head.into();
        r.parents.clear();
        r.parents.insert(head.into(),parents.iter().map(|p|p.to_string()).collect());
        if !parents.contains(&main) {
            // Synthetic single-parent heads are up to date. The conflict case
            // has a revert on main after the second parent.
            if parents.len()==1 {r.commit(parents[0],main);} else {r.commit(main,parents[1]);}
        }
        r.issue(7).comments.clear();
        if owner_approved {
            r.reviews.push((7,json!({"id":1,"comments_count":0,"user":{"login":s.owner},"state":"APPROVED","commit_id":head}),json!(null)));
        }
    });
    fx
}

async fn evaluate(fx: &Fixture, b: &Bus, head: &str) -> gate::Outcome {
    fx.run(async {
        let (gh, s) = (&fx.gh, &fx.s);
        let pr = gate::fetch_pr(gh, s, "alpha", 7).await.unwrap();
        gate::evaluate(
            gh,
            s,
            Some(b),
            "alpha",
            7,
            head,
            pr,
            &Opts {
                train: true,
                ..Opts::default()
            },
            false,
            None,
            None,
        )
        .await
        .unwrap()
    })
    .await
}

async fn send_receipt(
    s: &crate::Settings,
    b: &Bus,
    from: &str,
    reviewer: &str,
    head: &str,
    kind: ReceiptKind,
    family: Family,
) {
    let mut r = state::parse_receipt(&fixture("receipt.json")).unwrap();
    r.repo.clone_from(&s.repos[0]);
    r.kind = kind;
    r.reviewer = Seat::new(reviewer).unwrap();
    r.head = head.into();
    r.family = family;
    b.send(&receipt_note(s, from, &r)).await.unwrap();
}

fn receipt_note(s: &crate::Settings, from: &str, r: &hgl_ai_proto::ReviewReceipt) -> Note {
    let mut note = Note::new(
        Seat::new(from).unwrap(),
        s.controller.clone(),
        Kind::Receipt,
        serde_json::to_string(r).unwrap(),
    );
    note.repo = Some(r.repo.clone());
    note.issue = 7;
    note.head = Some(r.head.clone());
    note
}

#[tokio::test]
async fn command_accepts_a_handed_off_architect_author_and_refuses_non_architects_and_stale_heads()
{
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = owner_bar();
    register_seats(&b, &s).await;
    let fx = scenario(&s, "alpha", HEAD, MAIN, &[STALE], false);
    let sign = async |seat: &Seat, head: &str| {
        fx.run(verdict::signoff(
            &fx.gh,
            &fx.s,
            &b,
            SignoffRequest {
                repo: "alpha",
                pr: 7,
                head,
                seat,
                evidence: "Matches the approved design.",
                dry_run: false,
            },
        ))
        .await
    };
    let architect = Seat::new("architect").unwrap();
    register_pr_author(&b, "alpha").await;
    let mut author = b.trees().await.unwrap().pop().unwrap();
    author.seat = Seat::new("r2").unwrap();
    author.families = vec![Family::Claude];
    b.tree_put(&author).await.unwrap();
    author.seat = architect.clone();
    author.branch = Some("codex/old-branch".into());
    b.tree_put(&author).await.unwrap();

    assert!(sign(&Seat::new("r2").unwrap(), HEAD).await.is_err());
    assert!(matches!(
        sign(&architect, STALE).await.unwrap(),
        VerdictOutcome::Refused(_)
    ));
    assert!(
        fx.api
            .calls()
            .iter()
            .all(|call| !call.path.contains("issues/7/comments"))
    );

    assert!(matches!(
        sign(&architect, HEAD).await.unwrap(),
        VerdictOutcome::Sent(_)
    ));
    assert_eq!(
        fx.api
            .calls()
            .iter()
            .filter(|call| call.method == Method::Post && call.path.contains("issues/7/comments"))
            .count(),
        1
    );
    let notes = b
        .read_notes(&[s.controller], 1, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    let n = &notes[0].note;
    assert_eq!(n.sender, architect);
    let r = state::parse_receipt(&n.body).unwrap();
    assert_eq!(r.kind, ReceiptKind::Signoff);
    assert_eq!(r.head, HEAD);
    assert!(state::routed_receipt(&s.owner, n).is_none());
    let events = b
        .history(
            hgl_ai_proto::STREAM_EVENTS,
            &hgl_ai_proto::EventKind::Receipt.subject(),
            chrono::DateTime::UNIX_EPOCH,
            10,
        )
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    let event: hgl_ai_proto::Event = serde_json::from_slice(&events[0].payload).unwrap();
    assert_eq!(event.id, n.msg_id());
    assert_eq!(event.by, architect.as_str());
    assert_eq!(event.pr, Some(7));
    assert_eq!(event.commit.as_deref(), Some(HEAD));
}

#[tokio::test]
async fn owner_bar_accepts_an_architect_author_and_requires_review_outside_every_author_family() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = owner_bar();
    let fx = scenario(&s, "alpha", HEAD, MAIN, &[STALE], false);
    register_seats(&b, &s).await;
    let send = |seat, reviewer, head, kind| {
        send_receipt(&s, &b, seat, reviewer, head, kind, Family::Claude)
    };
    let run = || evaluate(&fx, &b, HEAD);
    send("r2", "architect", HEAD, ReceiptKind::Signoff).await;
    send("r2", "r2", HEAD, ReceiptKind::Signoff).await;
    send("architect", "architect", STALE, ReceiptKind::Signoff).await;
    send_receipt(
        &s,
        &b,
        "architect",
        "architect",
        HEAD,
        ReceiptKind::Signoff,
        Family::Gpt,
    )
    .await;
    assert!(run().await.line.contains("needs architect sign-off"));

    register_pr_author(&b, "alpha").await;
    let mut author = b.trees().await.unwrap().pop().unwrap();
    author.seat = Seat::new("architect").unwrap();
    author.branch = None;
    author.families = vec![Family::Claude];
    b.tree_put(&author).await.unwrap();
    bind_pr_task(&b, "alpha").await;

    send("architect", "architect", HEAD, ReceiptKind::Signoff).await;
    let result = run().await;
    assert_eq!(result.kind(), gate::Kind::Blocked, "{}", result.line);
    assert!(
        result.line.contains("no clean review receipt"),
        "{}",
        result.line
    );

    send("r2", "r2", HEAD, ReceiptKind::Review).await;
    send_receipt(&s, &b, "r3", "r3", HEAD, ReceiptKind::Review, Family::Gpt).await;
    let result = run().await;
    assert_eq!(result.kind(), gate::Kind::Blocked, "{}", result.line);
    assert!(
        result.line.contains("authors' family (claude,gpt)"),
        "{}",
        result.line
    );

    send_receipt(
        &s,
        &b,
        "r4",
        "r4",
        HEAD,
        ReceiptKind::Review,
        Family::Gemini,
    )
    .await;
    let result = run().await;
    assert_eq!(result.kind(), gate::Kind::WouldMerge, "{}", result.line);
    assert!(
        result.line.contains("architect sign-off"),
        "{}",
        result.line
    );
}

#[tokio::test]
async fn exact_signoff_and_review_need_an_implementation_family_on_the_bound_task() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = owner_bar();
    let fx = scenario(&s, "alpha", HEAD, MAIN, &[STALE], false);
    register_seats(&b, &s).await;
    bind_pr_task(&b, "alpha").await;
    send_receipt(
        &s,
        &b,
        "architect",
        "architect",
        HEAD,
        ReceiptKind::Signoff,
        Family::Claude,
    )
    .await;
    send_receipt(
        &s,
        &b,
        "r3",
        "r3",
        HEAD,
        ReceiptKind::Review,
        Family::Gemini,
    )
    .await;

    let result = evaluate(&fx, &b, HEAD).await;
    assert_eq!(result.kind(), gate::Kind::Blocked, "{}", result.line);
    assert!(
        result.line.contains("no author family known"),
        "{}",
        result.line
    );
    crate::authors::record(&b, "alpha", 980, [980], [Family::Gpt])
        .await
        .unwrap();
    assert_eq!(evaluate(&fx, &b, HEAD).await.kind(), gate::Kind::WouldMerge);
}

#[tokio::test]
async fn gpt_waiver_excludes_past_authors_after_handoff_and_tree_removal() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = owner_bar();
    s.gates.get_mut("alpha").unwrap().gpt_review_waiver = true;
    register_seats(&b, &s).await;
    register_pr_author(&b, "alpha").await;
    bind_pr_task(&b, "alpha").await;
    let mut tree = b.trees().await.unwrap().pop().unwrap();
    crate::authors::record_round(&b, &s, &[], std::slice::from_ref(&tree))
        .await
        .unwrap();
    b.tree_del(&tree.key()).await.unwrap();
    tree.seat = Seat::new("w2").unwrap();
    b.tree_put(&tree).await.unwrap();
    let fx = scenario(&s, "alpha", HEAD, MAIN, &[STALE], false);
    send_receipt(
        &s,
        &b,
        "architect",
        "architect",
        HEAD,
        ReceiptKind::Signoff,
        Family::Claude,
    )
    .await;
    let mut review = state::parse_receipt(&fixture("receipt.json")).unwrap();
    review.family = Family::Gpt;
    review.evidence = "second family: not needed (small diff)".into();
    for seat in ["w1", "w2", "r3"] {
        review.reviewer = Seat::new(seat).unwrap();
        b.send(&receipt_note(&s, seat, &review)).await.unwrap();
        let result = evaluate(&fx, &b, HEAD).await;
        let expected = if seat == "r3" {
            gate::Kind::WouldMerge
        } else {
            gate::Kind::Blocked
        };
        assert_eq!(result.kind(), expected, "{seat}: {}", result.line);
    }
    tree.families.push(Family::Gemini);
    b.tree_put(&tree).await.unwrap();
    assert_eq!(evaluate(&fx, &b, HEAD).await.kind(), gate::Kind::Blocked);
}

#[tokio::test]
async fn disjoint_train_merge_carries_signoff_and_preserves_reviewer_independence() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = owner_bar();
    register_seats(&b, &s).await;
    register_pr_author(&b, "alpha").await;
    bind_pr_task(&b, "alpha").await;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    git(path, &["init", "--quiet", "--template=", "-b", "main"]);
    git(path, &["commit", "--allow-empty", "-qm", "base"]);
    let commit = |file, contents| {
        std::fs::write(path.join(file), contents).unwrap();
        git(path, &["add", file]);
        git(path, &["commit", "-qm", contents]);
        git(path, &["rev-parse", "HEAD"])
    };
    git(path, &["switch", "-c", "pr"]);
    let signed = commit("spec.md", "signed specification");
    git(path, &["switch", "main"]);
    let main = commit("separate.md", "upstream change");
    git(path, &["switch", "pr"]);
    git(path, &["merge", "--no-ff", "--no-edit", "main"]);
    let head = git(path, &["rev-parse", "HEAD"]);
    let seed_tree = |fx: &Fixture| {
        let base = git(path, &["merge-base", &signed, &main]);
        fx.api.set(|r| {
            r.commit(&signed, &base);
            r.commit(&main, &base);
            r.file(&signed, "spec.md", "signed specification");
            r.file(&main, "separate.md", "upstream change");
            r.file(&head, "spec.md", "signed specification");
            r.file(&head, "separate.md", "upstream change");
        });
    };
    s.clone_url = path.to_str().unwrap().into();
    let fx = scenario(&s, "alpha", &head, &main, &[&signed, &main], false);
    seed_tree(&fx);

    let send = async |s: &crate::Settings, seat: &str, head: &str, kind, family| {
        send_receipt(s, &b, seat, seat, head, kind, family).await;
    };
    send(
        &s,
        "architect",
        &signed,
        ReceiptKind::Signoff,
        Family::Claude,
    )
    .await;
    send(&s, "r2", &head, ReceiptKind::Review, Family::Claude).await;
    let result = evaluate(&fx, &b, &head).await;
    assert_eq!(result.kind(), gate::Kind::Blocked, "{}", result.line);
    assert!(result.line.contains("architect sign-off"));
    assert!(
        result.line.contains("authors' family (claude,gpt)"),
        "{}",
        result.line
    );

    send(&s, "r3", &signed, ReceiptKind::Review, Family::Gemini).await;
    let result = evaluate(&fx, &b, &head).await;
    assert_eq!(result.kind(), gate::Kind::WouldMerge, "{}", result.line);
    assert!(result.line.contains("architect sign-off"));
    assert!(result.line.contains("reviewed parent"));

    let repo = "hgl-ai";
    s.repos = vec![repo.into()];
    let rules = s.gates.entry(repo.into()).or_default();
    rules.owner_bar = true;
    rules.review_receipt = true;
    s.receipt_carry_url.clone_from(&s.clone_url);
    bind_pr_task(&b, repo).await;
    send(
        &s,
        "architect",
        &signed,
        ReceiptKind::Signoff,
        Family::Claude,
    )
    .await;
    let fx = scenario(&s, repo, &head, &main, &[&signed, &main], false);
    seed_tree(&fx);
    send(&s, "r2", &signed, ReceiptKind::Review, Family::Claude).await;
    assert!(
        !fx.run(gate::has_carried_receipt(
            &fx.gh, &fx.s, &b, repo, 7, &head, &main
        ))
        .await
        .unwrap()
    );
    send(&s, "r3", &signed, ReceiptKind::Review, Family::Gemini).await;
    // Bound task, signed by Claude, independently reviewed by Gemini, no implementor yet.
    assert!(
        !fx.run(gate::has_carried_receipt(
            &fx.gh, &fx.s, &b, repo, 7, &head, &main
        ))
        .await
        .unwrap()
    );
    register_pr_author(&b, repo).await;
    assert!(
        fx.run(gate::has_carried_receipt(
            &fx.gh, &fx.s, &b, repo, 7, &head, &main
        ))
        .await
        .unwrap()
    );
}

#[tokio::test]
async fn same_patch_carries_a_review_across_two_merges_only_after_a_fresh_signoff_and_build() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = owner_bar();
    register_seats(&b, &s).await;
    bind_pr_task(&b, "alpha").await;
    let (mut fx, repos) = forgejo::mergeable();
    fx.s.gates.clone_from(&s.gates);
    let git = |args: &[&str]| git(&repos.work, args);
    let commit = |text: &str| {
        std::fs::write(repos.work.join("rule"), text).unwrap();
        git(&["add", "rule"]);
        git(&["commit", "-m", "rule"]);
        git(&["rev-parse", "HEAD"])
    };
    git(&["switch", "main"]);
    commit("one\na\nb\nc\nd\ne\nf\ng\nlast\n");
    git(&["switch", "-c", "pr"]);
    let reviewed = commit("pr\na\nb\nc\nd\ne\nf\ng\nlast\n");
    git(&["switch", "main"]);
    commit("one\na\nb\nc\nd\ne\nf\ng\nnew\n");
    git(&["switch", "pr"]);
    git(&["merge", "--no-edit", "main"]);
    git(&["switch", "main"]);
    let main = commit("one\na\nb\nc\nd\ne\nf\ng\nlater\n");
    git(&["switch", "pr"]);
    git(&["merge", "--no-edit", "main"]);
    let head = git(&["rev-parse", "HEAD"]);
    let tree = git(&["rev-parse", "HEAD^{tree}"]);
    git(&[
        "push",
        repos.forge.to_str().unwrap(),
        "main",
        "pr:refs/heads/pr",
    ]);
    git(&["push", repos.mirror.to_str().unwrap(), "main"]);
    super::git(&repos.forge, &["update-ref", "refs/pull/7/head", &head]);
    fx.api.set(|r| {
        let pr = r.pulls.get_mut(&7).unwrap();
        pr.head.clone_from(&head);
        pr.base = Some(main.clone());
        pr.files = vec![json!({"filename":"rule","status":"changed","additions":1,"deletions":1})];
        pr.diff = format!("{}\n", git(&["diff", &main, &head]));
    });
    // Trial E fetches history over smart HTTP. The fixture serves the same bare repo
    // directly for the final Git push once there is an exact review.
    let http = super::git_http::GitHttp::start(repos.forge.clone()).await;
    let remote = &mut fx.s.resolved_repos.get_mut("alpha").unwrap().clone_url;
    let local = std::mem::replace(remote, http.url.clone());
    let sign = |at| {
        send_receipt(
            &s,
            &b,
            "architect",
            "architect",
            at,
            ReceiptKind::Signoff,
            Family::Claude,
        )
    };
    sign(&reviewed).await;
    let mut review = state::parse_receipt(&fixture("receipt.json")).unwrap();
    review.repo = "alpha".into();
    review.reviewer = Seat::new("r3").unwrap();
    review.head.clone_from(&reviewed);
    review.family = Family::Gemini;
    let mut original = receipt_note(&s, "r3", &review);
    original.recipient = s.coord_seat.clone();
    let source = b.send(&original).await.unwrap().seq;
    assert!(
        evaluate(&fx, &b, &head)
            .await
            .line
            .contains("needs architect sign-off")
    );
    sign(&head).await;
    fx.s.gates.get_mut("alpha").unwrap().verdicts = vec!["linux".into()];
    let (_, rev) = hgl_ai_build::store::recipe_put(&b, &GATE_RECIPE.replace("demo", "alpha"), None)
        .await
        .unwrap();
    let key = hgl_ai_proto::build::verdict_key("alpha", 7, "linux", &head, &main, rev);
    let unknown = evaluate(&fx, &b, &head).await;
    assert_eq!(unknown.kind(), gate::Kind::Blocked, "{}", unknown.line);
    assert!(unknown.line.contains("no author family known"));
    register_pr_author(&b, "alpha").await;
    let pending = evaluate(&fx, &b, &head).await;
    assert_eq!(pending.kind(), gate::Kind::Wait, "{}", pending.line);
    assert!(!pending.approved());
    b.state_put(
        &key,
        &format!("{head} {main} pass b-1 linux-1 r{rev} tree={tree}"),
    )
    .await
    .unwrap();
    let allowed = evaluate(&fx, &b, &head).await;
    assert_eq!(allowed.kind(), gate::Kind::WouldMerge, "{}", allowed.line);
    assert!(allowed.line.contains(&format!(
        "receipt carried from {reviewed} over shared files rule: same patch"
    )));
    // Land check and the gate must agree even if the original review
    // reaches the controller only after a newer finding.
    let latest_clean = async || {
        use crate::land::check::{Seats, clean_at, read_evidence};
        let evidence = read_evidence(&b, &s, &Seats::from_hosts(&b.hosts().await.unwrap()))
            .await
            .unwrap();
        clean_at(
            &evidence[&("alpha".into(), 7)],
            &reviewed,
            &Default::default(),
            &Default::default(),
            Default::default(),
        )
        .unwrap()
        .seq
    };
    review.verdict = hgl_ai_proto::Verdict::Findings;
    let finding = b.send(&receipt_note(&s, "r3", &review)).await.unwrap().seq;
    original.recipient = s.controller.clone();
    let copy = b
        .send_with_id(&original, &crate::routing::routed_id(source))
        .await
        .unwrap()
        .seq;
    assert!(source < finding && finding < copy);
    assert_eq!(latest_clean().await, source);
    assert_eq!(evaluate(&fx, &b, &head).await.kind(), gate::Kind::Blocked);
    // A genuine reissue of the very same payload clears the finding.
    let reissued = b
        .send_with_id(&original, "new-clean-review")
        .await
        .unwrap()
        .seq;
    assert_eq!(latest_clean().await, reissued);
    assert_eq!(
        evaluate(&fx, &b, &head).await.kind(),
        gate::Kind::WouldMerge
    );
    // PC-10: resume a trial E intent left before its first submission.
    // The forge definitively refuses it and still shows the PR open.
    let mut prior = crate::progress::Progress::intent(&head);
    prior.same_patch = true;
    crate::progress::put_for_test(&b, "alpha", 7, &prior)
        .await
        .unwrap();
    // Add an undeclared close after the gate's entry read. The landing adapter
    // refuses it when confirming the target, before moving either main.
    let reads = fx
        .api
        .calls()
        .iter()
        .filter(|c| c.path.ends_with("/pulls/7"))
        .count();
    fx.api.change_on_read("pulls/7", reads + 2, |r| {
        r.pulls.get_mut(&7).unwrap().body = Some("Closes #999".into());
    });
    let opts = land::LandOpts {
        gate: Opts {
            train: true,
            ..Opts::default()
        },
        comment: false,
        notify: false,
        ..Default::default()
    };
    let attempt = fx
        .run(Box::pin(land::merge_once(
            &fx.gh, &fx.s, &b, "alpha", 7, &head, &opts,
        )))
        .await
        .unwrap();
    assert_eq!(
        attempt.outcome.kind(),
        gate::Kind::Blocked,
        "{}",
        attempt.outcome.line
    );
    assert!(
        attempt.outcome.line.contains("merge refused") && attempt.outcome.line.contains("#999"),
        "{}",
        attempt.outcome.line
    );
    assert_eq!(repos.main(), main);
    assert!(fx.api.merged(7).is_none());
    fx.api.set(|r| r.pulls.get_mut(&7).unwrap().body = None);
    assert!(
        crate::progress::read(&b, "alpha", 7)
            .await
            .unwrap()
            .is_none()
    );

    fx.s.gates.get_mut("alpha").unwrap().carry_same_patch = false;
    assert_eq!(evaluate(&fx, &b, &head).await.kind(), gate::Kind::Blocked);

    // The exact review arrives after the refusal. No trial marker may survive.
    fx.s.gates.get_mut("alpha").unwrap().carry_same_patch = true;
    send_receipt(
        &s,
        &b,
        "r3",
        "r3",
        &head,
        ReceiptKind::Review,
        Family::Gemini,
    )
    .await;
    fx.s.resolved_repos.get_mut("alpha").unwrap().clone_url = local;
    let landed = fx
        .run(Box::pin(land::merge_once(
            &fx.gh, &fx.s, &b, "alpha", 7, &head, &opts,
        )))
        .await
        .unwrap();
    assert!(landed.outcome.satisfied(), "{}", landed.outcome.line);
    assert_eq!(fx.api.merged(7), Some(repos.main()));
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1);
    assert!(!log.contains("same-patch"), "{log}");
}

#[tokio::test]
async fn a_markdown_conflict_resolution_requires_a_new_signoff() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = without_receipts(owner_bar(), &["alpha"]);
    register_seats(&b, &s).await;

    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| git(dir.path(), args);
    let write_spec = |text| std::fs::write(dir.path().join("spec.md"), text).unwrap();
    git(&["init", "--quiet", "-b", "main"]);
    write_spec("base");
    git(&["add", "spec.md"]);
    git(&["commit", "-m", "base"]);
    git(&["switch", "-c", "pr"]);
    write_spec("architect-reviewed rule");
    git(&["commit", "-am", "reviewed rule"]);
    let signed = git(&["rev-parse", "HEAD"]);
    git(&["switch", "main"]);
    write_spec("main's rule");
    git(&["commit", "-am", "main rule"]);
    let conflicting_main = git(&["rev-parse", "HEAD"]);
    git(&["revert", "--no-edit", &conflicting_main]);
    let main = git(&["rev-parse", "HEAD"]);
    git(&["switch", "pr"]);
    git(&["merge", "--no-edit", "-Xours", &conflicting_main]);
    write_spec("different resolution");
    git(&["commit", "-a", "--amend", "--no-edit"]);
    let head = git(&["rev-parse", "HEAD"]);
    s.clone_url = dir.path().to_str().unwrap().to_owned();

    send_receipt(
        &s,
        &b,
        "architect",
        "architect",
        &signed,
        ReceiptKind::Signoff,
        Family::Claude,
    )
    .await;
    let fx = scenario(
        &s,
        "alpha",
        &head,
        &main,
        &[&signed, &conflicting_main],
        false,
    );
    fx.api
        .state()
        .file(&head, "spec.md", "different resolution");
    let result = evaluate(&fx, &b, &head).await;
    assert_eq!(result.kind(), gate::Kind::Blocked, "{}", result.line);
    assert!(result.line.contains("needs architect sign-off"));
}

#[tokio::test]
async fn exact_owner_approval_works_with_a_stale_signoff_and_unavailable_git() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = without_receipts(owner_bar(), &["alpha"]);
    let dir = tempfile::tempdir().unwrap();
    s.clone_url = dir.path().join("unavailable").to_str().unwrap().to_owned();
    register_seats(&b, &s).await;
    send_receipt(
        &s,
        &b,
        "architect",
        "architect",
        STALE,
        ReceiptKind::Signoff,
        Family::Claude,
    )
    .await;

    let fx = scenario(&s, "alpha", HEAD, MAIN, &[STALE, MAIN], true);
    let result = evaluate(&fx, &b, HEAD).await;
    assert_eq!(result.kind(), gate::Kind::WouldMerge, "{}", result.line);
    assert!(result.line.contains("owner sign-off"));
    assert!(
        !fx.api
            .calls()
            .iter()
            .any(|call| call.path.contains("/git/commits/"))
    );

    let fx = scenario(&s, "alpha", HEAD, MAIN, &[STALE, MAIN], false);
    let result = evaluate(&fx, &b, HEAD).await;
    assert_eq!(result.kind(), gate::Kind::Blocked, "{}", result.line);
    assert!(
        result
            .line
            .contains("architect sign-off carry could not be checked")
    );
}
