//! The train selects a target with the agent's reads. A second bus connection
//! represents the owner helper, and all GitHub replies are scripted.
use super::*;
use crate::gate::Kind as GateKind;
use crate::train::{self, Car};
use serde_json::{Value, json};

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
    gh.approved_landing("hhenson/alpha", head, main, open)
        .on("git/ref/heads/main", &main_json)
        .on(
            "pullRequest(number:",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[]}}}}}"#,
        )
        .on(
            "api graphql",
            r#"{"data":{"rateLimit":{"remaining":4900},"r0":{"pullRequests":{"nodes":[]}}}}"#,
        )
        .on("pulls/7/files", &fixture("pr-files.json"))
        .on("application/vnd.github.v3.diff", &fixture("pr.diff"))
        .on("pulls/7/reviews", "[]")
        .on("pulls/7", pr)
        .on("pulls/8", &open.replace("\"number\": 7", "\"number\": 8"))
        .on("/comments?", comments)
        .on("compare/", r#"{"ahead_by":0,"files":[]}"#)
        .on("check-runs", r#"{"check_runs":[]}"#)
        .on("/status?per_page", r#"{"statuses":[]}"#)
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
    let head = git(path, &["rev-parse", "HEAD"]);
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

    // The receiving process checks queue identity under its own lease.
    let lock = LandLock::acquire(&b, "alpha", "competing turn", Duration::ZERO)
        .await
        .unwrap();
    assert!(matches!(
        train::land_front(&plan, &s, &owner, &target, None).await,
        Err(Error::Locked(_))
    ));
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    lock.release().await;
    let untouched = FakeGh::default();
    assert_eq!(
        train::land_front(&untouched, &s, &owner, &target, None)
            .await
            .unwrap(),
        GateKind::Wait
    );
    assert!(untouched.calls().is_empty());
    let target = pass(&plan, false).await.front.unwrap();

    for gh in [
        github(FakeGh::default(), &open.replace(&head, HEAD)),
        github(FakeGh::default().on("check-runs", r#"{"check_runs":[{"id":1,"name":"secret-marker","status":"completed","conclusion":"failure"}]}"#), &open),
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
            train::land_front(&gh, &s, &owner, &target, None).await.unwrap(),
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
            train::land_front(&moved, &s, &owner, &outside_target, None)
                .await
                .unwrap(),
            GateKind::Blocked
        );
        assert_eq!(posts(&moved, "merge-async"), 0);
    }

    // The owner sent one PUT but lost the response. Keep both the car and its intent.
    let sent = github(
        FakeGh::default().fail("pulls/7/merge-async --input", "EOF"),
        &open,
    );
    assert_eq!(
        train::land_front(&sent, &s, &owner, &target, None)
            .await
            .unwrap(),
        GateKind::Wait
    );
    assert_eq!(posts(&sent, "merge-async"), 1);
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
        train::land_front(&resumed, &s, &owner, &retry, None)
            .await
            .unwrap(),
        GateKind::Partial
    );
    assert_eq!(train::read(&b, "alpha").await.unwrap().train.cars.len(), 2);
    b.state_del("test.fault.step").await.unwrap();
    store::put_latest(&b, "test.fault.train-advance", "1")
        .await
        .unwrap();
    let error = train::land_front(&resumed, &s, &owner, &retry, None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("injected train-advance failure"));
    b.state_del("test.fault.train-advance").await.unwrap();
    assert!(!crate::intent::record_exists(&b, "alpha", 7).await.unwrap());
    let logged = pass(&resumed, false).await.front.unwrap();
    assert_eq!(
        train::land_front(&resumed, &s, &owner, &logged, None)
            .await
            .unwrap(),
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
    let poll = "pulls/7/merge-async/u-1";
    let queued = r#"{"status":"queued","details":{"uuid":"u-1"}}"#;
    for (reply, expected) in [
        (r#"{"status":"failed"}"#, GateKind::Blocked),
        (MERGED_ASYNC, GateKind::Merged),
    ] {
        let mut gh = FakeGh::default()
            .on("merge-async --input", queued)
            .on(poll, reply)
            .on("-X POST", "{}");
        let readback = if expected == GateKind::Merged {
            // Two open entry reads before the PUT. The next PR read confirms the merge.
            gh = gh
                .once("api repos/hhenson/alpha/pulls/7", &open)
                .once("api repos/hhenson/alpha/pulls/7", &open);
            &merged
        } else {
            &open
        };
        let gh = github(gh, readback);
        let result = crate::merge::POLL_TICKS
            .scope((0..1).into(), train::land_front(&gh, &s, &b, &target, None))
            .await
            .unwrap();
        assert_eq!(gh.calls().iter().filter(|c| c.ends_with(poll)).count(), 1);
        assert_eq!(posts(&gh, "merge-async"), 1);
        assert_eq!(result, expected);
        assert!(!crate::intent::record_exists(&b, "alpha", 7).await.unwrap());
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
    let err = train::land_front(&gh, &s, &b, &target, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unreadable train state"));
    assert!(b.lock_get("lock.land.alpha").await.unwrap().is_none());
    assert!(gh.calls().is_empty());
}
