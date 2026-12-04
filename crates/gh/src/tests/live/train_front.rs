//! The train selects a target with the agent's reads. A second bus connection
//! represents the owner helper, and all GitHub replies are scripted.
use super::*;
use crate::gate::Kind as GateKind;
use crate::train::{self, Car};
use serde_json::{Value, json};

// Each invocation represents a fresh landing helper, with its own build requester.
fn land_front(
    gh: &FakeGh,
    s: &crate::Settings,
    bus: &Bus,
    front: &train::Front,
) -> impl Future<Output = crate::Result<GateKind>> {
    train::land_front(gh, s, bus, front, controller_builds().into(), None)
}

fn front_settings(url: &str) -> crate::Settings {
    let mut s = without_receipts(settings(), &["alpha"]);
    s.repos = vec!["alpha".into()];
    s.pins.clear();
    s.clone_url = url.into();
    s.gates.get_mut("alpha").unwrap().train = true;
    s
}

fn front_car(head: &str) -> Car {
    Car {
        pr: 7,
        own: head.into(),
        head: head.into(),
        ready_at: "20261129T000000Z".into(),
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
        tool_merges: vec![],
    }
}

fn front_github(
    gh: FakeGh,
    head: &str,
    main: &str,
    open: &str,
    pr: &str,
    comments: &str,
) -> FakeGh {
    let main_json = json!({"object":{"sha":main}}).to_string();
    auto_land_fixture(
        gh.approved_landing("hhenson/alpha", head, main, open)
            .on("git/ref/heads/main", &main_json)
            .on(
                "pullRequest(number:",
                r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
            )
            .on(
                "api graphql",
                r#"{"data":{"rateLimit":{"remaining":4900},"r0":{"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}"#,
            )
            .on("pulls/7/files", &fixture("pr-files.json"))
            .on("pulls/8/files", "[]")
            .on("application/vnd.github.v3.diff", &fixture("pr.diff"))
            .on("pulls/7/reviews", "[]")
            .on("pulls/7", pr)
            .on("pulls/8", &open.replace("\"number\": 7", "\"number\": 8"))
            .on(
                &format!("git/commits/{TEST_MERGE}"),
                &json!({"parents":[{"sha":main},{"sha":head}]}).to_string(),
            )
            .on("/comments?", comments)
            .on("compare/", r#"{"ahead_by":0,"files":[]}"#)
            .on("check-runs", r#"{"total_count":0,"check_runs":[]}"#)
            .on("/status?per_page", r#"{"total_count":0,"statuses":[]}"#),
        "hhenson/alpha",
        main,
    )
}

fn merged_front_github(head: &str, main: &str, open: &str, comments: &str) -> FakeGh {
    let mut gh = FakeGh::default()
        .on("merge-async --input", MERGED_ASYNC)
        .on("-X POST", "{}");
    // The gate and approval checks read the open PR before the merge read-back.
    for _ in 0..7 {
        gh = gh.once("api repos/hhenson/alpha/pulls/7", open);
    }
    front_github(
        gh,
        head,
        main,
        open,
        &fixture("pr-merged.json").replace(HEAD, head),
        comments,
    )
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_built_front_lands_before_a_preferred_waiting_car() {
    use hgl_ai_proto::build::verdict_key;

    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let url = r.seed.to_str().unwrap();
    let mut s = front_settings(url);
    s.gates.get_mut("alpha").unwrap().verdicts = vec![r.name.into()];
    let (_, rev) =
        hgl_ai_build::store::recipe_put(&r.b, &GATE_RECIPE.replace("demo", "alpha"), None)
            .await
            .unwrap();
    register_pr_author(&r.b, "alpha").await;
    let open = fixture("pr-open.json").replace(HEAD, &r.head);
    let comments = fixture("comments-clean.json").replace(HEAD, &r.head);
    let gh = front_github(FakeGh::default(), &r.head, &r.m1, &open, &open, &comments);
    let front = front_car(&r.head);
    let tail = Car {
        pr: 8,
        ..front_car(&r.m1)
    };
    let train = train::Train {
        cars: vec![front.clone(), tail],
        ..Default::default()
    };
    let state = serde_json::to_string(&train).unwrap();
    let exact = verdict_key("alpha", 7, r.name, &r.head, &r.m1, rev);
    // A preference already on the hub must let the ordinary departure path
    // consume a negative result at the base that produced it.
    r.b.state_put("train.order.alpha", "8 7").await.unwrap();
    let train_key = train::key("alpha").unwrap();
    for (word, reason) in [
        ("fail", "local build failed"),
        ("not-run", "local build did not run"),
    ] {
        let revision = r.b.state_put(&train_key, &state).await.unwrap();
        r.b.verdict_put(
            &exact,
            &format!(
                "{} {} {word} 20261201-081500-aaaaaa builder r{rev}",
                r.head, r.m1
            ),
        )
        .await
        .unwrap();
        let mut posted: Vec<Value> = serde_json::from_str(&comments).unwrap();
        posted.push(json!({"user":{"login":"octo"}, "body":format!("[{}] Train: alpha#7 at {} gate blocked (train revision {revision})", s.controller_runtime, r.head)}));
        let gh = front_github(
            FakeGh::default(),
            &r.head,
            &r.m1,
            &open,
            &open,
            &json!(posted).to_string(),
        );
        let pass = train::step(&gh, &s, &r.b, "alpha", url, false, None)
            .await
            .unwrap();
        assert_eq!(pass.lines, ["#7: left after gate failure"]);
        let after = train::read(&r.b, "alpha").await.unwrap().train;
        assert_eq!(after.left[0].why, reason);
        assert_eq!(after.cars[0].pr, 8);
    }
    r.b.state_put(&train_key, &state).await.unwrap();
    let tree = git(&r.seed, &["rev-parse", "feature^{tree}"]);
    // The exact build, then a pass on a different base with the same landing tree.
    for base in [&r.m1, &r.head] {
        let key = verdict_key("alpha", 7, r.name, &r.head, base, rev);
        r.b.verdict_put(
            &key,
            &format!(
                "{} {base} pass 20261201-081500-aaaaaa builder r{rev} tree={tree}",
                r.head
            ),
        )
        .await
        .unwrap();
        train::edit_order(&gh, &s, &r.b, "alpha", train::OrderEdit::Set(vec![8, 7]))
            .await
            .unwrap();
        assert_eq!(
            train::read(&r.b, "alpha").await.unwrap().train.cars,
            train.cars
        );
        let pass = train::step(&gh, &s, &r.b, "alpha", url, false, None)
            .await
            .unwrap();
        let target = pass.front.unwrap();
        assert_eq!(target.pr, front.pr);
        if base == &r.head {
            let merged = merged_front_github(&r.head, &r.m1, &open, &comments);
            assert_eq!(
                Box::pin(land_front(&merged, &s, &r.b, &target))
                    .await
                    .unwrap(),
                GateKind::Merged
            );
            assert_eq!(
                train::read(&r.b, "alpha").await.unwrap().train.cars,
                train.cars[1..]
            );
        }
        r.b.verdict_del(&key).await.unwrap();
    }
}

#[tokio::test]
async fn front_handoff_fences_the_merge_and_resumes_once() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let owner = bus(&h).await;
    let source = tempfile::tempdir().unwrap();
    let path = source.path();
    git(path, &["init", "-q", "--template=", "-b", "main"]);
    git(path, &["commit", "-qm", "base", "--allow-empty"]);
    git(path, &["switch", "-qc", "earlier"]);
    git(path, &["commit", "-qm", "earlier car", "--allow-empty"]);
    git(path, &["switch", "-qc", "predecessor"]);
    std::fs::write(path.join("predecessor"), "landed").unwrap();
    git(path, &["add", "predecessor"]);
    git(path, &["commit", "-qm", "first car"]);
    git(path, &["switch", "-qc", "front"]);
    git(path, &["commit", "-qm", "front", "--allow-empty"]);
    git(path, &["switch", "-q", "main"]);
    git(
        path,
        &["merge", "--no-ff", "-qm", "land earlier car", "earlier"],
    );
    git(
        path,
        &["merge", "--no-ff", "-qm", "land predecessor", "predecessor"],
    );
    let main = git(path, &["rev-parse", "HEAD"]);
    git(path, &["switch", "-q", "front"]);
    git(path, &["merge", "--no-ff", "-qm", "refresh front", "main"]);
    let head = git(path, &["rev-parse", "HEAD"]);
    git(path, &["switch", "-q", "main"]);
    // A different PR merge with the same tree and ordinary commits. Its
    // second parent (the PR head) is missing from this car.
    let missing_predecessor = git(
        path,
        &[
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            "main^1",
            "-p",
            "main",
            "-m",
            "outside PR",
        ],
    );
    // Bury the missing PR parent beneath a landing whose PR head is contained.
    let buried = git(
        path,
        &[
            "commit-tree",
            "main^{tree}",
            "-p",
            &missing_predecessor,
            "-p",
            "predecessor",
            "-m",
            "later landing",
        ],
    );
    let octopus = git(
        path,
        &[
            "commit-tree",
            "main^{tree}",
            "-p",
            "main^1",
            "-p",
            "predecessor",
            "-p",
            &main,
            "-m",
            "octopus",
        ],
    );
    // Main advances once more with identical content but an ordinary commit.
    // This base must be refused even though its predicted merge tree is unchanged.
    git(path, &["commit", "-qm", "outside train", "--allow-empty"]);
    let outside = git(path, &["rev-parse", "HEAD"]);
    let s = front_settings(path.to_str().unwrap());
    register_pr_author(&b, "alpha").await;
    let lock = LandLock::acquire(&b, "alpha", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    let car = front_car(&head);
    let tail = Car {
        pr: 8,
        asked: Some(head.clone()),
        ..car.clone()
    };
    snap.train.cars = vec![car, tail.clone()];
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    lock.release().await;

    let open = fixture("pr-open.json").replace(HEAD, &head);
    let merged = fixture("pr-merged.json")
        .replace(HEAD, &head)
        .replace("Format patterns through helpers", "secret-marker");

    let mut comments: Vec<Value> =
        serde_json::from_str(&fixture("comments-clean.json").replace(HEAD, &head)).unwrap();
    comments.push(json!({"user":{"login":"stranger"}, "created_at":"2026-11-29T12:00:00Z", "body":"[codex] Blocked: secret-marker"}));
    let comments = json!(comments).to_string();
    let github = |gh, pr: &str| front_github(gh, &head, &main, &open, pr, &comments);
    let plan = github(FakeGh::default(), &open);
    let pass = async |gh: &FakeGh, dry| {
        train::step(gh, &s, &b, "alpha", &s.clone_url, dry, None)
            .await
            .unwrap()
    };
    let preview = pass(&plan, true).await;
    assert!(preview.front.is_none());
    assert!(
        preview.lines.contains(&"#7: would land front".into()),
        "{preview:?}"
    );
    let target = pass(&plan, false).await.front.unwrap();
    assert_eq!((target.pr, &target.head, &target.main), (7, &head, &main));

    // A label added after admission must be checked again before the merge request.
    for label in ["risk-high", "hold", "needs-native-check"] {
        let changed = github(
            FakeGh::default().on(
                "issues/7/labels?per_page=100",
                &json!([{"name":label}]).to_string(),
            ),
            &open,
        );
        assert_eq!(
            land_front(&changed, &s, &owner, &target).await.unwrap(),
            GateKind::Wait
        );
        assert_eq!(posts(&changed, "merge-async"), 0);
        assert!(!crate::intent::record_exists(&b, "alpha", 7).await.unwrap());
    }
    // The label can also change after the first check, while approval is prepared.
    let changed_late = github(
        FakeGh::default()
            .once("issues/7/labels?per_page=100", "[]")
            .on("issues/7/labels?per_page=100", r#"[{"name":"hold"}]"#),
        &open,
    );
    let _ = land_front(&changed_late, &s, &owner, &target)
        .await
        .unwrap();
    assert_eq!(posts(&changed_late, "merge-async"), 0);
    assert!(!crate::intent::record_exists(&b, "alpha", 7).await.unwrap());

    // The receiving process checks queue identity under its own lease.
    let lock = LandLock::acquire(&b, "alpha", "competing turn", Duration::ZERO)
        .await
        .unwrap();
    assert!(matches!(
        land_front(&plan, &s, &owner, &target).await,
        Err(Error::Locked(_))
    ));
    // Fresh, as a competing pass would read it: the pass above published the console
    // view with the state, advancing the revision its handoff was fenced at.
    let mut competing = train::read(&b, "alpha").await.unwrap();
    train::write(&b, "alpha", &lock, &mut competing)
        .await
        .unwrap();
    lock.release().await;
    let untouched = FakeGh::default();
    assert_eq!(
        land_front(&untouched, &s, &owner, &target).await.unwrap(),
        GateKind::Wait
    );
    assert!(untouched.calls().is_empty());
    let target = pass(&plan, false).await.front.unwrap();

    // After the predecessor lands, the open PR can still advertise its previous
    // successful test merge. Recheck without posting an approval or merge intent.
    let old_test_merge = "7".repeat(40);
    let stale = github(
        FakeGh::default()
            .on(
                &format!("git/commits/{old_test_merge}"),
                &json!({"parents":[{"sha":git(path, &["rev-parse", "main^^"])},{"sha":head}]})
                    .to_string(),
            )
            .on("pulls/7/reviews", "[]"),
        &open.replace(TEST_MERGE, &old_test_merge),
    );
    assert_eq!(
        land_front(&stale, &s, &owner, &target).await.unwrap(),
        GateKind::Wait
    );
    assert_eq!(posts(&stale, "reviews"), 0);
    assert_eq!(posts(&stale, "merge-async"), 0);
    assert!(!crate::intent::record_exists(&b, "alpha", 7).await.unwrap());

    for gh in [
        github(FakeGh::default(), &open.replace(&head, HEAD)),
        github(FakeGh::default().on("check-runs", &serde_json::json!({"total_count":1,"check_runs":[{"id":1,"head_sha":&head,"name":"secret-marker","status":"completed","conclusion":"failure"}]}).to_string()), &open),
        github(
            FakeGh::default().on(
                "git/ref/heads/main",
                &json!({"object":{"sha": HEAD}}).to_string(),
            ),
            &open,
        ),
        github(
            FakeGh::default().on("/comments?", &comments.replace("stranger", "octo")),
            &open,
        ),
    ] {
        assert_eq!(
            land_front(&gh, &s, &owner, &target).await.unwrap(),
            GateKind::Blocked
        );
        assert_eq!(posts(&gh, "merge-async"), 0);
        assert!(!crate::intent::record_exists(&b, "alpha", 7).await.unwrap());
    }

    for outside in [outside, missing_predecessor, buried, octopus] {
        let moved = github(
            FakeGh::default().on(
                "git/ref/heads/main",
                &json!({"object":{"sha":outside}}).to_string(),
            ),
            &open,
        );
        assert!(
            pass(&moved, true)
                .await
                .lines
                .contains(&"#7: would make clean merge".into())
        );
        let mut outside_target = target.clone();
        outside_target.main = outside;
        assert_eq!(
            land_front(&moved, &s, &owner, &outside_target)
                .await
                .unwrap(),
            GateKind::Blocked
        );
        assert_eq!(posts(&moved, "merge-async"), 0);
    }

    // The owner sent one PUT but lost the response. Keep both the car and its intent.
    let sent = github(
        FakeGh::default()
            .on("--include -- repos/hhenson/alpha/pulls/7/reviews", "[]")
            .on(
                "pulls/7/reviews --input",
                &json!({"id":9,"user":{"login":"hhenson"},"state":"APPROVED","commit_id":head})
                    .to_string(),
            )
            .fail("pulls/7/merge-async --input", "EOF"),
        &open,
    );
    assert_eq!(
        land_front(&sent, &s, &owner, &target).await.unwrap(),
        GateKind::Wait
    );
    assert_eq!(posts(&sent, "merge-async"), 1);
    assert_eq!(posts(&sent, "reviews"), 1);
    let intent = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .unwrap();
    assert!(intent.sent);
    assert_eq!(intent.by, crate::intent::Lander::Coordinator);
    assert_eq!(train::read(&b, "alpha").await.unwrap().train.cars.len(), 2);

    // Restart after the log write and again after the record has been retired.
    // The same confirmed head advances the queue, with each landing effect once.
    let resumed = github(FakeGh::default().on("-X POST", "{}"), &merged);
    let retry = pass(&resumed, false).await.front.unwrap();
    store::put_latest(&b, "test.fault.step", "1").await.unwrap();
    assert_eq!(
        land_front(&resumed, &s, &owner, &retry).await.unwrap(),
        GateKind::Partial
    );
    assert_eq!(train::read(&b, "alpha").await.unwrap().train.cars.len(), 2);
    b.state_del("test.fault.step").await.unwrap();
    store::put_latest(&b, "test.fault.train-advance", "1")
        .await
        .unwrap();
    let error = land_front(&resumed, &s, &owner, &retry).await.unwrap_err();
    assert!(error.to_string().contains("injected train-advance failure"));
    b.state_del("test.fault.train-advance").await.unwrap();
    assert!(!crate::intent::record_exists(&b, "alpha", 7).await.unwrap());
    let logged = pass(&resumed, false).await.front.unwrap();
    assert_eq!(
        land_front(&resumed, &s, &owner, &logged).await.unwrap(),
        GateKind::AlreadyMerged
    );
    assert_eq!(
        train::read(&b, "alpha").await.unwrap().train.cars,
        vec![tail]
    );
    assert_eq!(posts(&resumed, "merge-async"), 0);
    assert_eq!(posts(&resumed, "comments"), 1);
    assert!(
        resumed
            .inputs
            .lock()
            .unwrap()
            .iter()
            .all(|(_, body)| !body.contains("secret-marker"))
    );
    assert_eq!(
        landed_notes(&b).await,
        [("w1".into(), 980), ("all".into(), 980), ("all".into(), 7)]
    );
    assert_eq!(
        b.state_get(state::KEY_LANDED)
            .await
            .unwrap()
            .unwrap()
            .value
            .lines()
            .count(),
        1
    );
}

async fn assert_stale_pair_is_not_approved(s: &crate::Settings, b: &Bus, head: &str, main: &str) {
    let revision = train::read(b, "alpha").await.unwrap().revision();
    let target: train::Front = serde_json::from_value(json!({
        "repo":"alpha","pr":7,"head":head,"main":main,"revision":revision
    }))
    .unwrap();
    let open = fixture("pr-open.json").replace(HEAD, head);
    let comments = fixture("comments-clean.json").replace(HEAD, head);
    for _ in 0..2 {
        let gh = front_github(
            FakeGh::default()
                .on("--include -- repos/hhenson/alpha/pulls/7/reviews", "[]")
                .on(
                    "pulls/7/reviews --input",
                    &json!({"id":9,"user":{"login":"hhenson"},"state":"APPROVED","commit_id":head})
                        .to_string(),
                )
                .on(
                    "merge-async --input",
                    r#"{"status":"failed","details":{"uuid":"u-stale","reason_code":"REVIEW_REQUIRED","message":"Review required"}}"#,
                ),
            head,
            main,
            &open,
            &open,
            &comments,
        );
        assert_eq!(
            crate::merge::POLL_TICKS
                .scope((0..0).into(), land_front(&gh, s, b, &target))
                .await
                .unwrap(),
            GateKind::Blocked
        );
        assert_eq!(posts(&gh, "reviews"), 0, "{:?}", gh.calls());
        assert_eq!(posts(&gh, "merge-async"), 0, "{:?}", gh.calls());
        assert!(!crate::intent::record_exists(b, "alpha", 7).await.unwrap());
    }
}

#[tokio::test]
async fn advanced_main_refreshes_a_clean_front_before_helper_approval() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let source = tempfile::tempdir().unwrap();
    let path = source.path();
    git(path, &["init", "-q", "--template=", "-b", "main"]);
    git(path, &["commit", "-qm", "base", "--allow-empty"]);
    git(path, &["switch", "-qc", "predecessor"]);
    git(path, &["commit", "-qm", "predecessor", "--allow-empty"]);
    git(path, &["switch", "-qc", "codex/980-format-patterns"]);
    git(path, &["commit", "-qm", "front", "--allow-empty"]);
    let head = git(path, &["rev-parse", "HEAD"]);
    git(path, &["switch", "-q", "main"]);
    git(
        path,
        &["merge", "--no-ff", "-qm", "land predecessor", "predecessor"],
    );
    let main = git(path, &["rev-parse", "HEAD"]);
    git(path, &["switch", "-q", "codex/980-format-patterns"]);
    git(path, &["merge", "--no-ff", "-qm", "refresh front", "main"]);
    let refreshed = git(path, &["rev-parse", "HEAD"]);
    let tree = git(path, &["rev-parse", "HEAD^{tree}"]);
    git(path, &["switch", "-q", "main"]);
    git(
        path,
        &["update-ref", "refs/heads/codex/980-format-patterns", &head],
    );

    let s = front_settings(path.to_str().unwrap());
    register_pr_author(&b, "alpha").await;
    let lock = LandLock::acquire(&b, "alpha", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(front_car(&head));
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    lock.release().await;
    assert_stale_pair_is_not_approved(&s, &b, &head, &main).await;

    let open = fixture("pr-open.json").replace(HEAD, &head);
    let comments = fixture("comments-clean.json").replace(HEAD, &head);
    let gh = front_github(
        FakeGh::default()
            .on(
                "-X POST",
                &json!({"sha":refreshed,"parents":[{"sha":head},{"sha":main}]}).to_string(),
            )
            .on("git-push-if", "")
            .on(
                "git/ref/heads/codex/980-format-patterns",
                &json!({"object":{"sha":head}}).to_string(),
            ),
        &head,
        &main,
        &open,
        &open,
        &comments,
    );
    let pass = train::step(&gh, &s, &b, "alpha", &s.clone_url, false, None)
        .await
        .unwrap();
    assert_eq!(pass.lines, ["#7: made or awaiting merge"]);
    assert!(pass.front.is_none());
    assert_eq!(posts(&gh, "reviews"), 0);
    git(
        path,
        &[
            "update-ref",
            "refs/heads/codex/980-format-patterns",
            &refreshed,
        ],
    );

    let open = fixture("pr-open.json").replace(HEAD, &refreshed);
    let comments = fixture("comments-clean.json").replace(HEAD, &refreshed);
    let gh = front_github(
        FakeGh::default().on(
            &format!("git/commits/{refreshed}"),
            &json!({"tree":{"sha":tree},"parents":[{"sha":head},{"sha":main}]}).to_string(),
        ),
        &refreshed,
        &main,
        &open,
        &open,
        &comments,
    );
    train::step(&gh, &s, &b, "alpha", &s.clone_url, false, None)
        .await
        .unwrap();
    let pass = train::step(&gh, &s, &b, "alpha", &s.clone_url, false, None)
        .await
        .unwrap();
    let target = pass.front.unwrap();
    assert_eq!(
        (target.head.as_str(), target.main.as_str()),
        (refreshed.as_str(), main.as_str())
    );
    assert_eq!(posts(&gh, "reviews"), 0);
}

#[tokio::test]
async fn advanced_conflicting_main_routes_the_front_without_helper_approval() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let source = tempfile::tempdir().unwrap();
    let path = source.path();
    git(path, &["init", "-q", "--template=", "-b", "main"]);
    std::fs::write(path.join("shared"), "base\n").unwrap();
    git(path, &["add", "shared"]);
    git(path, &["commit", "-qm", "base"]);
    git(path, &["switch", "-qc", "codex/980-format-patterns"]);
    std::fs::write(path.join("shared"), "front\n").unwrap();
    git(path, &["commit", "-qam", "front"]);
    let head = git(path, &["rev-parse", "HEAD"]);
    git(path, &["switch", "-q", "main"]);
    std::fs::write(path.join("shared"), "main\n").unwrap();
    git(path, &["commit", "-qam", "advance main"]);
    let main = git(path, &["rev-parse", "HEAD"]);

    let s = front_settings(path.to_str().unwrap());
    register_pr_author(&b, "alpha").await;
    let lock = LandLock::acquire(&b, "alpha", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(front_car(&head));
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    lock.release().await;
    assert_stale_pair_is_not_approved(&s, &b, &head, &main).await;

    let open = fixture("pr-open.json").replace(HEAD, &head);
    let comments = fixture("comments-clean.json").replace(HEAD, &head);
    let heading = format!(
        "[{}] Sent back: alpha#7 at {head} merge {main}",
        s.controller_runtime
    );
    let posted = json!([{"user":{"login":s.note_authors[0]},"body":heading}]).to_string();
    let gh = front_github(
        FakeGh::default()
            .once("issues/7/comments?", "[]")
            .once("issues/7/comments?", "[]")
            .on("issues/7/comments?", &posted)
            .on("-X POST", "{}"),
        &head,
        &main,
        &open,
        &open,
        &comments,
    );
    for (tick, expected) in ["sent merge-only sendback", "waiting for w1 for "]
        .into_iter()
        .enumerate()
    {
        let pass = train::step(&gh, &s, &b, "alpha", &s.clone_url, false, None)
            .await
            .unwrap();
        assert_eq!(pass.lines.len(), 1, "tick {tick}");
        assert!(
            pass.lines[0].starts_with(&format!("#7: {expected}")),
            "tick {tick}: {:?}",
            pass.lines
        );
        assert!(pass.front.is_none());
        assert_eq!(posts(&gh, "reviews"), 0);
        assert_eq!(posts(&gh, "issues/7/comments"), 1, "tick {tick}");
    }
    let car = train::read(&b, "alpha").await.unwrap().train.cars.remove(0);
    assert_eq!(car.head, head);
    assert_eq!(car.asked.as_deref(), Some(main.as_str()));
}

#[tokio::test]
async fn front_polls_queued_merges_and_retires_the_intent() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let source = tempfile::tempdir().unwrap();
    let path = source.path();
    git(path, &["init", "-q", "--template=", "-b", "main"]);
    git(path, &["commit", "-qm", "base", "--allow-empty"]);
    let main = git(path, &["rev-parse", "HEAD"]);
    git(path, &["commit", "-qm", "car", "--allow-empty"]);
    let head = git(path, &["rev-parse", "HEAD"]);
    let s = front_settings(path.to_str().unwrap());
    register_pr_author(&b, "alpha").await;
    let car = front_car(&head);
    let lock = LandLock::acquire(&b, "alpha", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(car.clone());
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    lock.release().await;

    let open = fixture("pr-open.json").replace(HEAD, &head);
    let merged = fixture("pr-merged.json").replace(HEAD, &head);
    let comments = fixture("comments-clean.json").replace(HEAD, &head);
    let github = |gh, pr: &str| front_github(gh, &head, &main, &open, pr, &comments);
    let plan = github(FakeGh::default(), &open);
    let target = train::step(&plan, &s, &b, "alpha", &s.clone_url, false, None)
        .await
        .unwrap()
        .front
        .unwrap();
    // The helper has its own config. Correcting an omitted opt-in must let
    // the next helper land the very same car, without another admission.
    let mut disabled = s.clone();
    disabled.gates.get_mut("alpha").unwrap().train = false;
    let untouched = FakeGh::default();
    let error = land_front(&untouched, &disabled, &b, &target)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("train disabled"));
    assert!(untouched.calls().is_empty());
    assert_eq!(
        train::read(&b, "alpha").await.unwrap().train.cars,
        snap.train.cars
    );
    let poll = "pulls/7/merge-async/u-1";
    let queued = r#"{"status":"queued","details":{"uuid":"u-1"}}"#;
    let failed_poll = r#"{"status":"failed","details":{"message":"Merge conflict"}}"#;
    let failed_put = r#"{"status":"failed","details":{"uuid":"u-1","reason_code":"REVIEW_REQUIRED","message":"Review required"}}"#;
    let put_reason = "asynchronous merge failed [REVIEW_REQUIRED]: Review required";
    for (put, reply, ticks, expected, reason) in [
        (
            queued,
            failed_poll,
            1,
            GateKind::Blocked,
            Some("asynchronous merge failed: Merge conflict"),
        ),
        // The initial response carries the reason. A fresh helper receives only a bare failure.
        (failed_put, "", 0, GateKind::Wait, Some(put_reason)),
        (
            queued,
            r#"{"status":"failed"}"#,
            1,
            GateKind::Blocked,
            Some(put_reason),
        ),
        (queued, MERGED_ASYNC, 1, GateKind::Merged, None),
    ] {
        let mut gh = FakeGh::default()
            .on("merge-async --input", put)
            .on(poll, reply)
            .on("-X POST", "{}");
        let readback = if expected == GateKind::Merged {
            // Two entry reads and two label-guard reads precede the PUT.
            gh = gh
                .once("api repos/hhenson/alpha/pulls/7", &open)
                .once("api repos/hhenson/alpha/pulls/7", &open)
                .once("api repos/hhenson/alpha/pulls/7", &open)
                .once("api repos/hhenson/alpha/pulls/7", &open)
                .once("api repos/hhenson/alpha/pulls/7", &open)
                .once("api repos/hhenson/alpha/pulls/7", &open)
                .once("api repos/hhenson/alpha/pulls/7", &open);
            &merged
        } else {
            &open
        };
        let gh = github(gh, readback);
        let result = crate::merge::POLL_TICKS
            .scope((0..ticks).into(), land_front(&gh, &s, &b, &target))
            .await
            .unwrap();
        assert_eq!(
            gh.calls().iter().filter(|c| c.ends_with(poll)).count(),
            ticks,
            "{:?}",
            gh.calls()
        );
        assert_eq!(posts(&gh, "merge-async"), 1, "{:?}", gh.calls());
        assert_eq!(result, expected);
        assert_eq!(
            crate::intent::record_exists(&b, "alpha", 7).await.unwrap(),
            expected == GateKind::Wait
        );
        if let Some(reason) = reason {
            let raw = b.state_get("landing.alpha.7").await.unwrap().unwrap().value;
            let intent: crate::progress::Progress = serde_json::from_str(&raw).unwrap();
            assert_eq!(intent.by, crate::intent::Lander::Coordinator);
            assert_eq!(intent.head, head);
            assert_eq!(intent.retired, expected == GateKind::Blocked);
            let failure = intent.last_failure.unwrap();
            assert_eq!(failure.uuid.as_deref(), Some("u-1"));
            assert_eq!(failure.why, reason);
        }
        let cars = train::read(&b, "alpha").await.unwrap().train.cars;
        if expected == GateKind::Merged {
            assert!(cars.is_empty());
        } else {
            assert_eq!(cars.as_slice(), std::slice::from_ref(&car));
        }
    }
}

#[tokio::test]
async fn unreadable_train_releases_the_landing_lock() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = front_settings("unused");
    let target =
        serde_json::from_value(json!({"repo":"alpha","pr":7,"head":HEAD,"main":HEAD,"revision":1}))
            .unwrap();
    store::put_latest(&b, "train.alpha", "{").await.unwrap();
    let gh = FakeGh::default();
    let err = land_front(&gh, &s, &b, &target).await.unwrap_err();
    assert!(err.to_string().contains("unreadable train state"));
    assert!(b.lock_get("lock.land.alpha").await.unwrap().is_none());
    assert!(gh.calls().is_empty());
}

#[tokio::test]
async fn interrupted_front_requests_the_new_recipe_once_and_lands() {
    use hgl_ai_build::store::recipe_put;
    use hgl_ai_proto::build::verdict_key;

    let Some(r) = Box::pin(GateRig::start(false)).await else {
        return;
    };
    let builder = super::train::parked_builder(&r).await;
    let (head, main) = (&r.head, &r.m1);
    let mut s = front_settings(r.seed.to_str().unwrap());
    s.gates.get_mut("alpha").unwrap().verdicts = vec![r.name.into()];
    register_pr_author(&r.b, "alpha").await;
    let car = front_car(head);
    let lock = LandLock::acquire(&r.b, "alpha", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&r.b, "alpha").await.unwrap();
    snap.train.cars.push(car.clone());
    train::write(&r.b, "alpha", &lock, &mut snap).await.unwrap();
    lock.release().await;

    let recipe = GATE_RECIPE.replace("demo", "alpha");
    let (_, old) = recipe_put(&r.b, &recipe, None).await.unwrap();
    let pass = async |rev, id: &str| {
        let key = verdict_key("alpha", 7, r.name, head, main, rev);
        r.b.verdict_put(&key, &format!("{head} {main} pass {id} parked r{rev}"))
            .await
            .unwrap();
    };
    pass(old, "20261129-120000-aaaaaa").await;
    let open = fixture("pr-open.json").replace(HEAD, head);
    let comments = fixture("comments-clean.json").replace(HEAD, head);
    let github = |gh, pr: &str| front_github(gh, head, main, &open, pr, &comments);
    let plan = github(FakeGh::default(), &open);
    let step = async || {
        Box::pin(train::step(
            &plan,
            &s,
            &r.b,
            "alpha",
            &s.clone_url,
            false,
            Some(&controller_builds()),
        ))
        .await
        .unwrap()
    };
    let target = step().await.front.unwrap();
    let eof = github(FakeGh::default().fail("merge-async --input", "EOF"), &open);
    let land = async |gh: &FakeGh, front: &train::Front| {
        let owner = Bus::connect_url(&r.h.url, None).await.unwrap();
        Box::pin(land_front(gh, &s, &owner, front)).await.unwrap()
    };
    assert_eq!(land(&eof, &target).await, GateKind::Wait);
    assert_eq!(posts(&eof, "merge-async"), 1);
    assert!(
        crate::progress::read(&r.b, "alpha", 7)
            .await
            .unwrap()
            .unwrap()
            .sent
    );

    let (_, new) = recipe_put(&r.b, &format!("{recipe}# changed recipe\n"), None)
        .await
        .unwrap();
    assert_ne!(old, new);
    let jobs = async || {
        r.b.read_notes(std::slice::from_ref(&builder.inbox), 1, 10, Duration::ZERO)
            .await
            .unwrap()
    };
    assert!(jobs().await.is_empty());
    for _ in 0..2 {
        let resume = step().await;
        assert_eq!(resume.lines, ["#7: resume front landing"]);
        assert_eq!(land(&plan, &resume.front.unwrap()).await, GateKind::Wait);
        assert_eq!(posts(&plan, "merge-async"), 0);
        assert_eq!(
            jobs().await.len(),
            1,
            "one build for the new recipe across restarts"
        );
        assert_eq!(
            train::read(&r.b, "alpha").await.unwrap().train.cars,
            std::slice::from_ref(&car)
        );
    }
    let job: BuildJob = serde_json::from_str(&jobs().await[0].note.body).unwrap();
    assert_eq!(
        (
            &job.head,
            job.base.as_ref(),
            job.issue,
            job.verdict.as_deref()
        ),
        (head, Some(main), 7, Some(r.name))
    );
    pass(new, &job.id).await;
    let gh = merged_front_github(head, main, &open, &comments);
    assert_eq!(
        land(&gh, &step().await.front.unwrap()).await,
        GateKind::Merged,
        "{:?}",
        gh.calls()
    );
    assert_eq!(posts(&gh, "merge-async"), 1);
    assert!(
        train::read(&r.b, "alpha")
            .await
            .unwrap()
            .train
            .cars
            .is_empty()
    );
    assert!(
        !crate::intent::record_exists(&r.b, "alpha", 7)
            .await
            .unwrap()
    );
    assert_eq!(jobs().await.len(), 1);
}
