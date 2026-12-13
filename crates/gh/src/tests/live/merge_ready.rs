use super::*;
use crate::forge::http::{Method, Reply};
use crate::testutil::forgejo::{Fixture, Hook};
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

async fn setup(bus: &Bus) -> (crate::Settings, Seat, String, String) {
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
    history(bus, &settings, &reviewer, &previous).await;

    (settings, reviewer, previous, main)
}

fn ready(settings: &crate::Settings, sender: &str, head: &str) -> Note {
    on_pr(
        Note::new(
            Seat::new(sender).unwrap(),
            settings.coord_seat.clone(),
            Kind::Ready,
            format!("[codex] Ready: alpha#7 at {head}\n\nMerge-only update."),
        ),
        head,
    )
}

fn infos(settings: &crate::Settings, head: &str) -> Vec<crate::table::PrInfo> {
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
}

async fn route(fx: &Fixture, bus: &Bus, infos: &[crate::table::PrInfo]) -> crate::Result<()> {
    fx.run(Box::pin(crate::routing::round(&fx.gh, &fx.s, bus, infos)))
        .await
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
    let (settings, reviewer, previous, main) = setup(&bus).await;
    let ready = |sender, head: &str| ready(&settings, sender, head);
    let infos = |head: &str| infos(&settings, head);
    let make = |head: &str, first_parent: &str| {
        let fx = forgejo::gate(&settings, "alpha");
        fx.api.set(|r| {
            r.main = main.clone();
            r.parents.clear();
            r.parents
                .insert(head.into(), vec![first_parent.into(), main.clone()]);
            r.pulls.get_mut(&7).unwrap().head = head.into();
            r.issue(7).comments.clear();
        });
        fx
    };
    let mirror = |fx: &Fixture, head: &str, author: &str, path: &str, labels: &[&str]| {
        fx.api.set(|r| {
            r.issue(7).comments.push(json!({"id":7,"body":ready("w1",head).body,"user":{"login":author},"created_at":"2026-11-30T18:00:00Z"}));
            r.change_file(7,path,"","after");
            r.set_labels(980,labels);
        });
    };

    let foreign = "c".repeat(40);
    let no_gh = make(&foreign, &previous);
    bus.send(&ready("w2", &foreign)).await.unwrap();
    route(&no_gh, &bus, &infos(&foreign)).await.unwrap();
    assert!(no_gh.api.calls().is_empty());

    let extra_commit = "d".repeat(40);
    let rejected = bus.send(&ready("w1", &extra_commit)).await.unwrap().seq;
    route(&make(&extra_commit, &foreign), &bus, &infos(&extra_commit))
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
    let moved = make(&stale, &previous);
    moved.api.state().pulls.get_mut(&7).unwrap().head = "f".repeat(40);
    route(&moved, &bus, &infos(&stale)).await.unwrap();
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
    let waiting = route(&make(&stale_main, &previous), &bus, &infos(&stale_main)).await;
    assert!(matches!(waiting, Err(Error::Locked(_))));
    let pending = bus.state_get("coord.routing").await.unwrap().unwrap().value;
    lock.release().await;
    let moved_main = make(&stale_main, &previous);
    moved_main.api.state().main = stale_main.clone();
    route(&moved_main, &bus, &infos(&stale_main)).await.unwrap();
    assert_eq!(
        bus.routing_last(stale_seq).await.unwrap().unwrap().rule,
        "ready-merge-only-forward"
    );
    bus.state_put("coord.routing", &pending).await.unwrap();
    route(&no_gh, &bus, &infos(&stale_main)).await.unwrap();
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
    let fx = make(&short, &previous);
    mirror(
        &fx,
        &short,
        &settings.note_authors[0],
        "src/changed.rs",
        &[],
    );
    fx.api.state().issue(7).comments[0]["body"] =
        json!(ready("w1", &short).body.replace(&short, &short[..7]));
    route(&fx, &bus, &infos(&short)).await.unwrap();
    assert_eq!(
        bus.routing_last(short_seq).await.unwrap().unwrap().rule,
        "ready-merge-only-forward"
    );

    let untrusted = "5".repeat(40);
    let untrusted_seq = bus.send(&ready("w1", &untrusted)).await.unwrap().seq;
    let fx = make(&untrusted, &previous);
    mirror(&fx, &untrusted, "stranger", "src/changed.rs", &[]);
    route(&fx, &bus, &infos(&untrusted)).await.unwrap();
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
        let fx = make(&head, &previous);
        mirror(&fx, &head, &settings.note_authors[0], path, labels);
        route(&fx, &bus, &infos(&head)).await.unwrap();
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
    let ended = make(&head, &previous);
    ended.api.on(
        Method::Get,
        "pulls/7",
        1,
        Hook::Fail(Reply::new(502, "read interrupted")),
    );
    let current_infos = infos(&head);
    assert!(route(&ended, &bus, &current_infos).await.is_err());
    let planned = bus.state_get("coord.routing").await.unwrap().unwrap().value;
    assert!(planned.contains("MergeReview"));
    assert!(bus.routing_last(seq).await.unwrap().is_none());

    let midway = make(&head, &previous);
    midway.api.on(
        Method::Get,
        "issues/7/comments",
        1,
        Hook::Fail(Reply::new(502, "read interrupted")),
    );
    assert!(route(&midway, &bus, &current_infos).await.is_err());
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
    let fx = make(&head, &previous);
    mirror(&fx, &head, &settings.note_authors[0], "src/changed.rs", &[]);
    let (first, second) = tokio::join!(
        Box::pin(route(&fx, &bus, &current_infos)),
        Box::pin(route(&fx, &restarted, &current_infos))
    );
    first.unwrap();
    second.unwrap();
    let queued_event = restarted.routing_last(seq).await.unwrap().unwrap();
    // Lose the cursor once more, after the effect was acknowledged.
    restarted
        .state_put("coord.routing", &planned)
        .await
        .unwrap();
    route(&fx, &restarted, &current_infos).await.unwrap();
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
    let fx = make(&author_merge, &previous);
    fx.api.set(|r| {
        r.pull(8, &predecessor).merged = Some(main.clone());
        r.parents.remove(&predecessor);
        r.commit(&main, &predecessor);
        r.parents.get_mut(&author_merge).unwrap()[1] = predecessor.clone();
        r.commit(&previous, &predecessor);
    });
    mirror(
        &fx,
        &author_merge,
        &settings.note_authors[0],
        "src/changed.rs",
        &[],
    );
    let seq = bus.send(&ready("w1", &author_merge)).await.unwrap().seq;
    route(&fx, &bus, &infos(&author_merge)).await.unwrap();
    let (reviews, _) = bus.read_page(prior_reviewer, seq, 20).await.unwrap();
    assert_eq!(reviews.len(), 1);
    assert!(
        reviews[0]
            .note
            .body
            .contains(&format!("Review only the merge of {predecessor}"))
    );
}

// Only GitHub authenticates the Bot author and supplies a discussion_r link (#1782).
#[tokio::test]
async fn github_merge_review_replay_keeps_the_bot_thread_link() {
    let Some(hub) = hub() else { return };
    let bus = self::bus(&hub).await;
    let (settings, reviewer, previous, main) = setup(&bus).await;
    let prior_reviewer = std::slice::from_ref(&reviewer);
    let ready = |sender, head: &str| ready(&settings, sender, head);
    let main_ref = json!({"object":{"sha":main}}).to_string();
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

    let head = "1".repeat(40);
    let seq = bus.send(&ready("w1", &head)).await.unwrap().seq;
    let live_pr = pr_at(&settings, &head, &main);
    let ended = gh(&head, &previous).fail("pulls/7", "gh: read interrupted (HTTP 502)");
    let current_infos = infos(&settings, &head);
    assert!(
        crate::routing::round(&ended, &settings, &bus, &current_infos)
            .await
            .is_err()
    );
    let planned = bus.state_get("coord.routing").await.unwrap().unwrap().value;
    assert!(planned.contains("MergeReview"));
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
}

/// hgl-ai#1937: where `carry::same_patch` holds on `main`, a merge-only review is not
/// asked while landing-tree builds are pending, and not at all once they pass. A failed
/// build (or `carry_same_patch = false`) asks it once.
#[tokio::test]
async fn trial_e_defers_and_skips_merge_only_review_until_proof_or_build_fails() {
    use crate::testutil::forgejo::git::Repos;

    let repos = std::sync::Arc::new(Repos::new());
    let original: String = (1..=40).map(|i| format!("line {i}\n")).collect();
    git(&repos.work, &["switch", "main"]);
    std::fs::write(repos.work.join("code"), &original).unwrap();
    git(&repos.work, &["add", "code"]);
    git(&repos.work, &["commit", "-qm", "code"]);
    let base = git(&repos.work, &["rev-parse", "HEAD"]);

    git(&repos.work, &["checkout", "-qb", "pr-e", &base]);
    std::fs::write(repos.work.join("code"), original.replace("line 10", "pr")).unwrap();
    git(&repos.work, &["commit", "-qam", "pr"]);
    let reviewed = git(&repos.work, &["rev-parse", "HEAD"]);

    git(&repos.work, &["switch", "main"]);
    std::fs::write(repos.work.join("code"), original.replace("line 30", "main")).unwrap();
    git(&repos.work, &["commit", "-qam", "main"]);
    let main = git(&repos.work, &["rev-parse", "HEAD"]);

    git(&repos.work, &["switch", "pr-e"]);
    git(&repos.work, &["merge", "--no-edit", "main"]);
    let head = git(&repos.work, &["rev-parse", "HEAD"]);
    let tree = git(&repos.work, &["rev-parse", &format!("{head}^{{tree}}")]);
    git(
        &repos.work,
        &[
            "push",
            "-q",
            "-f",
            repos.forge.to_str().unwrap(),
            "main:refs/heads/main",
            &format!("{head}:refs/pull/7/head"),
        ],
    );
    let http = super::git_http::GitHttp::start(repos.forge.clone()).await;

    let setup_case = async |hub: &Hub, carry_same_patch: bool| {
        let repos = repos.clone();
        let reviewed = reviewed.clone();
        let main = main.clone();
        let head = head.clone();
        let http_url = http.url.clone();
        let bus = self::bus(hub).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        let reviewer = Seat::new("r1").unwrap();
        s.review_pools.insert(
            "alpha".into(),
            hgl_ai_config::ReviewPool {
                seats: vec![reviewer.clone()],
                tier3: Some(vec![Seat::new("r2").unwrap()]),
                ..Default::default()
            },
        );
        {
            let gate = s.gates.entry("alpha".into()).or_default();
            gate.train = false;
            gate.tier3_paths = Some(vec!["sensitive/".into()]);
            gate.verdicts = vec!["linux".into()];
            gate.carry_same_patch = carry_same_patch;
        }
        register_pr_author(&bus, "alpha").await;
        crate::authors::record(&bus, "alpha", 7, [980], [Family::Gpt])
            .await
            .unwrap();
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
        // Send independent clean receipt on `reviewed` (round 1).
        let review = Note::new(
            s.controller.clone(),
            reviewer.clone(),
            Kind::Review,
            "Review",
        );
        bus.send(&on_pr(review, &reviewed)).await.unwrap();
        let receipt = Note::new(
            reviewer.clone(),
            s.controller.clone(),
            Kind::Receipt,
            fixture("receipt.json").replace(HEAD, &reviewed),
        );
        bus.send(&on_pr(receipt, &reviewed)).await.unwrap();

        let (_, rev) =
            hgl_ai_build::store::recipe_put(&bus, &GATE_RECIPE.replace("demo", "alpha"), None)
                .await
                .unwrap();
        let vkey = hgl_ai_proto::build::verdict_key("alpha", 7, "linux", &head, &main, rev);

        let mut fx = super::forgejo::gate(&s, "alpha");
        fx.s.resolved_repos.get_mut("alpha").unwrap().clone_url = http_url;
        let s = fx.s.clone();
        fx.api.set(|r| {
            r.local = Some(repos);
            r.main = main.clone();
            let pr = r.pull(7, &head);
            pr.branch = Some("codex/980-format-patterns".into());
            pr.base = Some(main.clone());
            pr.files = vec![
                json!({"filename": "code", "status": "changed", "additions": 1, "deletions": 1}),
            ];
            r.issue(7).comments.clear();
            r.issue(7).comments.push(json!({
                "id": 7,
                "body": ready(&s, "w1", &head).body,
                "user": {"login": s.note_authors[0]},
                "created_at": "2026-11-30T18:00:00Z"
            }));
            r.set_labels(980, &[]);
        });
        let seq = bus.send(&ready(&s, "w1", &head)).await.unwrap().seq;
        (bus, fx, s, reviewer, rev, vkey, seq)
    };

    // 1. Proof holds & builds pending -> no request; builds pass -> still none.
    {
        let Some(hub) = hub() else { return };
        let (bus, fx, s, reviewer, rev, vkey, seq) = setup_case(&hub, true).await;
        assert!(
            fx.run(crate::gate::has_carried_receipt(
                &fx.gh, &s, &bus, "alpha", 7, &head, &main
            ))
            .await
            .unwrap()
        );
        route(&fx, &bus, &infos(&s, &head)).await.unwrap();
        assert!(
            bus.read_page(std::slice::from_ref(&reviewer), seq, 20)
                .await
                .unwrap()
                .0
                .is_empty(),
            "no merge-only review while landing builds are pending"
        );

        // Builds pass on the landing tree -> unparks without asking a review.
        bus.state_put(
            &vkey,
            &format!("{head} {main} pass b-1 linux-1 r{rev} tree={tree}"),
        )
        .await
        .unwrap();
        assert!(
            fx.run(crate::gate::has_carried_receipt(
                &fx.gh, &s, &bus, "alpha", 7, &head, &main
            ))
            .await
            .unwrap()
        );
        route(&fx, &bus, &infos(&s, &head)).await.unwrap();
        assert!(
            bus.read_page(std::slice::from_ref(&reviewer), seq, 20)
                .await
                .unwrap()
                .0
                .is_empty(),
            "no merge-only review after landing builds pass"
        );
        assert_eq!(
            bus.routing_last(seq).await.unwrap().unwrap().rule,
            "ready-merge-only-carried"
        );
    }

    // 2. Proof holds & builds pending -> a build fails -> asked once (including PC-10 restart).
    {
        let Some(hub) = hub() else { return };
        let (bus, fx, s, reviewer, rev, vkey, seq) = setup_case(&hub, true).await;
        route(&fx, &bus, &infos(&s, &head)).await.unwrap();
        assert!(
            bus.read_page(std::slice::from_ref(&reviewer), seq, 20)
                .await
                .unwrap()
                .0
                .is_empty()
        );
        bus.state_put(
            &vkey,
            &format!("{head} {main} fail b-1 linux-1 r{rev} tree={tree}"),
        )
        .await
        .unwrap();
        assert!(
            !fx.run(crate::gate::has_carried_receipt(
                &fx.gh, &s, &bus, "alpha", 7, &head, &main
            ))
            .await
            .unwrap()
        );

        // Simulate a failure between planning and delivery (PC-10), then restart.
        fx.api.on(
            Method::Get,
            "issues/7/comments",
            1,
            Hook::Fail(Reply::new(502, "interrupted")),
        );
        assert!(route(&fx, &bus, &infos(&s, &head)).await.is_err());
        let saved = bus.state_get("coord.routing").await.unwrap().unwrap().value;
        assert!(saved.contains("MergeReview"));

        let restarted = self::bus(&hub).await;
        route(&fx, &restarted, &infos(&s, &head)).await.unwrap();
        // Replay once more with the saved outbox to verify at-most-once delivery.
        restarted.state_put("coord.routing", &saved).await.unwrap();
        route(&fx, &restarted, &infos(&s, &head)).await.unwrap();
        let reviews = restarted
            .read_page(std::slice::from_ref(&reviewer), seq, 20)
            .await
            .unwrap()
            .0;
        let last_ev = restarted.routing_last(seq).await.unwrap();
        let ctrl_notes = restarted
            .read_page(std::slice::from_ref(&s.controller), seq, 20)
            .await
            .unwrap()
            .0;
        assert_eq!(
            reviews.len(),
            1,
            "must ask once across restart: {reviews:?}, event={last_ev:?}, ctrl={ctrl_notes:?}"
        );
        assert_eq!(
            restarted.routing_last(seq).await.unwrap().unwrap().rule,
            "ready-merge-only-review"
        );
    }

    // 3. `carry_same_patch = false` -> asked immediately at Ready even with pending builds.
    {
        let Some(hub) = hub() else { return };
        let (bus, fx, s, reviewer, _, _, seq) = setup_case(&hub, false).await;
        assert!(
            !fx.run(crate::gate::has_carried_receipt(
                &fx.gh, &s, &bus, "alpha", 7, &head, &main
            ))
            .await
            .unwrap()
        );
        route(&fx, &bus, &infos(&s, &head)).await.unwrap();
        let reviews = bus
            .read_page(std::slice::from_ref(&reviewer), seq, 20)
            .await
            .unwrap()
            .0;
        assert_eq!(reviews.len(), 1, "must ask immediately when setting is off");
        assert_eq!(
            bus.routing_last(seq).await.unwrap().unwrap().rule,
            "ready-merge-only-review"
        );
    }

    // 4. Proof holds & builds pending -> main advances breaking proof -> review asked once.
    {
        let Some(hub) = hub() else { return };
        let (bus, fx, s, reviewer, _, _, seq) = setup_case(&hub, true).await;
        route(&fx, &bus, &infos(&s, &head)).await.unwrap();
        assert!(
            bus.read_page(std::slice::from_ref(&reviewer), seq, 20)
                .await
                .unwrap()
                .0
                .is_empty()
        );
        git(&repos.work, &["switch", "main"]);
        std::fs::write(
            repos.work.join("code"),
            original
                .replace("line 30", "main")
                .replace("line 12", "context-change"),
        )
        .unwrap();
        git(&repos.work, &["commit", "-qam", "break-same-patch"]);
        let newer_main = git(&repos.work, &["rev-parse", "HEAD"]);
        git(
            &repos.work,
            &[
                "push",
                "-q",
                "-f",
                repos.forge.to_str().unwrap(),
                "main:refs/heads/main",
            ],
        );
        fx.api.set(|r| {
            r.main = newer_main.clone();
        });
        assert!(
            !fx.run(crate::gate::has_carried_receipt(
                &fx.gh,
                &s,
                &bus,
                "alpha",
                7,
                &head,
                &newer_main
            ))
            .await
            .unwrap()
        );
        route(&fx, &bus, &infos(&s, &head)).await.unwrap();
        let reviews = bus
            .read_page(std::slice::from_ref(&reviewer), seq, 20)
            .await
            .unwrap()
            .0;
        assert_eq!(
            reviews.len(),
            1,
            "broken proof on newer main must ask review once: {reviews:?}"
        );
    }
}
