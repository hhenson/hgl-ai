use super::*;
use hgl_ai_proto::build::VerdictValue;

/// hgl-ai#6: the gate asks a builder for the local build verdict of the head merged onto
/// the `main` it saw, and reads the key of exactly that pair; a `main` that has moved is
/// another key, asked again; a build that fails or does not merge says so.
#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gate_builds_write_verdicts_and_a_moved_main_is_built_again() {
    use crate::builds::VerdictState;
    let Some(r) = GateRig::start(true).await else {
        return;
    };
    let (b, head, m1, name) = (&r.b, r.head.clone(), r.m1.clone(), r.name);
    // Nothing there and nothing asked (a dry run): missing.
    assert_eq!(r.state(None, &head, &m1).await, VerdictState::Missing(None));
    let builds = controller_builds();
    let first = judged(b, &builds, name, &head, &m1).await;
    let VerdictState::Pass(v) = &first else {
        panic!("{first:?}")
    };
    assert!(v.starts_with(&format!("{head} {m1} pass ")), "{v}");
    let verdict = VerdictValue::parse(v).unwrap();
    assert_eq!(verdict.builder.as_deref(), Some("lab1"));
    assert_eq!(verdict.recipe, Some(r.rev().await));
    assert!(verdict.delivery.is_some());
    let tree = git(&r.seed, &["rev-parse", &format!("{head}^{{tree}}")]);
    assert_eq!(verdict.tree.as_ref(), Some(&tree));
    let k1 = r.key(&head, &m1).await;
    assert_eq!(&b.state_get(&k1).await.unwrap().unwrap().value, v);
    let id = verdict.id.unwrap();
    let run = hgl_ai_build::store::run_get(b, &id).await.unwrap().unwrap();
    assert_eq!(run.tree.as_ref(), Some(&tree));
    assert_eq!(
        run.base_sha.as_deref(),
        Some(m1.as_str()),
        "it built onto m1"
    );
    // Judged: not asked again.
    assert_eq!(r.state(Some(&builds), &head, &m1).await, first);
    // `build gate` by hand at the live head and main.
    let fx = crate::testutil::forgejo::Fixture::new(&["demo"]);
    fx.api.set(|r| {
        r.main = m1.clone();
        r.pull(7, &head);
    });
    let mut st = fx.s.clone();
    st.gates.entry("demo".into()).or_default().verdicts = vec![name.to_string()];
    let (h0, m0, by_hand) = fx
        .run(crate::builds::gate(
            &fx.gh, &st, b, &builds, "demo", 7, None,
        ))
        .await
        .unwrap();
    assert_eq!((h0.as_str(), m0.as_str()), (head.as_str(), m1.as_str()));
    assert_eq!(by_hand, vec![(name.to_string(), first.clone())]);
    st.gates.get_mut("demo").unwrap().verdicts.clear();
    assert!(
        fx.run(crate::builds::gate(
            &fx.gh, &st, b, &builds, "demo", 7, None
        ))
        .await
        .is_err()
    );
    // `main` moves: m2's key is empty, so the gate waits and asks; m1's pass stays its own.
    git(&r.seed, &["checkout", "--quiet", "main"]);
    std::fs::write(r.seed.join("h.txt"), "h\n").unwrap();
    git(&r.seed, &["add", "h.txt"]);
    git(&r.seed, &["commit", "--quiet", "-m", "c1"]);
    git(&r.seed, &["push", "--quiet", "origin", "main"]);
    let m2 = git(&r.seed, &["rev-parse", "HEAD"]);
    assert_eq!(r.state(None, &head, &m2).await, VerdictState::Missing(None));
    match r.state(Some(&builds), &head, &m2).await {
        VerdictState::Building(w) => assert!(w.starts_with("asked "), "{w}"),
        other => panic!("not asked again: {other:?}"),
    }
    let second = judged(b, &builds, name, &head, &m2).await;
    let VerdictState::Pass(v2) = &second else {
        panic!("{second:?}")
    };
    assert!(v2.starts_with(&format!("{head} {m2} pass ")), "{v2}");
    assert_eq!(&b.state_get(&k1).await.unwrap().unwrap().value, v);
    // A head whose build fails: fail, naming the step.
    let bad = commit_on(&r.seed, "feature", &m1, "bad.txt", "x\n");
    match judged(b, &builds, name, &bad, &m2).await {
        VerdictState::Fail(v) => {
            assert!(v.starts_with(&format!("{bad} {m2} fail ")), "{v}");
            assert!(v.ends_with("step check failed"), "{v}");
        }
        other => panic!("{other:?}"),
    }
    // A head that does not merge onto main: not run, and the gate is told why.
    let clash = commit_on(&r.seed, "feature", &m1, "h.txt", "clash\n");
    match judged(b, &builds, name, &clash, &m2).await {
        VerdictState::NotRun(why) => assert!(why.contains("does not merge"), "{why}"),
        other => panic!("{other:?}"),
    }
    r.stop().await;
}

/// hgl-ai#1750: the declaration comes from the hub's active recipe, and the proof of its
/// step comes from the summary of a real build: its tree must be the tree that lands.
#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_real_builds_step_proves_the_generated_check_only_on_its_own_tree() {
    use crate::builds::VerdictState;
    use crate::gate::generated::{Evidence, GeneratedCarry, Proof, declared, evidence, judge};
    let Some(r) = GateRig::start(true).await else {
        return;
    };
    let (b, head, m1, name) = (&r.b, r.head.clone(), r.m1.clone(), r.name);
    assert!(declared(Some(b), "demo").await.is_empty());
    let text = format!("{GATE_RECIPE}[[generated]]\nstep = \"check\"\npaths = [\"g.txt\"]\n");
    hgl_ai_build::store::recipe_put(b, &text, None)
        .await
        .unwrap();
    let decl = declared(Some(b), "demo").await;
    assert_eq!(decl.len(), 1);
    assert_eq!(decl[0].paths, ["g.txt"]);

    let first = judged(b, &controller_builds(), name, &head, &m1).await;
    let VerdictState::Pass(raw) = &first else {
        panic!("{first:?}")
    };
    let tree = git(&r.seed, &["rev-parse", &format!("{head}^{{tree}}")]);
    let seen = evidence(Some(b), "demo", &[(name.to_string(), first.clone())])
        .await
        .unwrap();
    let id = VerdictValue::parse(raw).unwrap().id.unwrap();
    assert!(matches!(
        &seen[..],
        [Evidence::Built { id: built, tree: Some(t), steps, .. }]
            if *built == id && *t == tree
                && steps.iter().any(|(n, s)| n == "check" && *s == hgl_ai_proto::build::StepStatus::Pass)
    ));
    let carry = GeneratedCarry::new(&decl, vec![m1.clone()], &["g.txt".to_string()].into());
    assert!(matches!(
        judge(&carry, Some(&tree), &seen),
        Proof::Passed(checks) if checks.len() == 1 && checks[0].build == id
    ));
    // The check ran on another tree than the one that lands.
    assert!(matches!(
        judge(&carry, Some(&m1), &seen),
        Proof::Refused(why) if why.contains("not the tree that lands")
    ));
    // A build that has no such step proves nothing about it.
    let other = GeneratedCarry {
        steps: vec!["lint".into()],
        ..carry
    };
    assert!(matches!(
        judge(&other, Some(&tree), &seen),
        Proof::Refused(_)
    ));
    r.stop().await;
}

/// hgl-ai#2441: a release cut is built as the nightly by a real builder, which writes
/// `scope=release` in its verdict only once the recipe's release steps passed; the gate
/// classifies the cut from the landing tree against the base and accepts that pass.
/// A change that touches no release path is built as before and carries no such scope.
#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_cuts_verdict_carries_the_release_scope_the_gate_reads() {
    use crate::builds::{LandingTrees, Requests, VerdictState, verdict_state_with};
    use crate::gate::release::{Cut, precedes_exemption};
    let Some(r) = GateRig::start(true).await else {
        return;
    };
    let (b, head, m1, name) = (&r.b, r.head.clone(), r.m1.clone(), r.name);
    let builds = controller_builds();
    let origin = git(&r.seed, &["remote", "get-url", "origin"]);
    let trees = LandingTrees::local(origin);
    let recipe = |path: &str| {
        format!(
            "{GATE_RECIPE}[[step]]\nname = \"full\"\non = [\"nightly\"]\nrun = \"true\"\nmemcap_gb = 1\ntime = \"2m\"\n\
             [release]\npaths = [\"{path}\"]\nsteps = [\"full\"]\n"
        )
    };
    let read = async || {
        verdict_state_with(
            Some(b),
            Requests::Landing(None),
            Some(&trees),
            "demo",
            7,
            name,
            &head,
            &m1,
        )
        .await
        .unwrap()
    };
    // The head adds g.txt: a cut. Built as the nightly, its pass says so, and the gate
    // that classifies it from the landing tree accepts that pass.
    hgl_ai_build::store::recipe_put(b, &recipe("g.txt"), None)
        .await
        .unwrap();
    let cut = judged(b, &builds, name, &head, &m1).await;
    let VerdictState::Pass(raw) = &cut else {
        panic!("{cut:?}")
    };
    assert!(VerdictValue::parse(raw).unwrap().release, "{raw}");
    assert_eq!(read().await, cut);
    assert!(precedes_exemption(Some(b), &trees, "demo", &head, &m1, None).await);
    let release = hgl_ai_build_client::store::recipe_get(b, "demo", None)
        .await
        .unwrap()
        .unwrap()
        .recipe
        .release
        .unwrap();
    assert_eq!(trees.release_cut(&release, &head, &m1).await, Cut::Yes);
    // Another recipe revision names a path the head does not touch: no cut, the reduced
    // gate, and no release scope in the pass.
    hgl_ai_build::store::recipe_put(b, &recipe("elsewhere.txt"), None)
        .await
        .unwrap();
    let plain = judged(b, &builds, name, &head, &m1).await;
    let VerdictState::Pass(raw) = &plain else {
        panic!("{plain:?}")
    };
    assert!(!VerdictValue::parse(raw).unwrap().release, "{raw}");
    assert_eq!(read().await, plain);
    assert!(!precedes_exemption(Some(b), &trees, "demo", &head, &m1, None).await);
    r.stop().await;
}

/// hgl-ai#2441: the release scope of a pass is read from the recipe the build ran, and a
/// read that fails is an error, not "no scope": the verdict cannot be replaced once final.
#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_recipe_read_is_no_answer_about_the_release_scope() {
    use hgl_ai_build::store::release_held;
    use hgl_ai_proto::build::{StepStatus, StepSummary, Summary};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let b = &r.b;
    let recipe = format!(
        "{GATE_RECIPE}[[step]]\nname = \"full\"\non = [\"nightly\"]\nrun = \"true\"\n\
         [release]\npaths = [\"g.txt\"]\nsteps = [\"full\"]\n"
    );
    let (_, held) = hgl_ai_build::store::recipe_put(b, &recipe, None)
        .await
        .unwrap();
    let summary = |names: &[&str]| -> Summary {
        let steps: Vec<_> = names
            .iter()
            .map(|n| StepSummary::new(*n, StepStatus::Pass))
            .collect();
        serde_json::from_value(serde_json::json!({
            "v": 1, "id": "test", "repo": "demo", "host": "lab1",
            "platform": "linux", "executor": "local", "status": "pass",
            "started_at": "", "log_dir": "", "steps": steps
        }))
        .unwrap()
    };
    assert!(
        release_held(b, "demo", held, &summary(&["check", "full"]))
            .await
            .unwrap()
    );
    assert!(
        !release_held(b, "demo", held, &summary(&["check"]))
            .await
            .unwrap()
    );
    // A revision the hub does not hold declares nothing.
    assert!(
        !release_held(b, "demo", held + 100, &summary(&["check", "full"]))
            .await
            .unwrap()
    );
    // A stored recipe that cannot be read stops the write: no verdict is made without it.
    let key = hgl_ai_proto::build::recipe_key("demo");
    let unreadable = b.build_put(&key, b"not a recipe = [").await.unwrap();
    assert!(
        release_held(b, "demo", unreadable, &summary(&["check", "full"]))
            .await
            .is_err()
    );
    r.stop().await;
}

/// hgl-ai#2441: a release cut is read from the delta of the landing tree against the base,
/// as the builder reads it, and not from the head's comparison with its merge base: where
/// `main` has already added the release note the pull request adds, the note is no change.
#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_note_the_base_already_holds_is_no_part_of_the_landing_delta() {
    use crate::builds::LandingTrees;
    use crate::gate::release::Cut;
    use hgl_ai_build_client::recipe::Release;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let main = commit_on(&r.seed, "main", &r.m1, "relnote.md", "note\n");
    git(&r.seed, &["push", "--quiet", "--force", "origin", "main"]);
    let head = {
        // The pull request, forked before main took the note, adds the same note and a file.
        git(&r.seed, &["checkout", "--quiet", "-B", "pr", &r.m1]);
        std::fs::write(r.seed.join("relnote.md"), "note\n").unwrap();
        std::fs::write(r.seed.join("other.txt"), "x\n").unwrap();
        git(&r.seed, &["add", "relnote.md", "other.txt"]);
        git(&r.seed, &["commit", "--quiet", "-m", "pr"]);
        git(&r.seed, &["push", "--quiet", "--force", "origin", "pr"]);
        git(&r.seed, &["rev-parse", "HEAD"])
    };
    let trees = LandingTrees::local(git(&r.seed, &["remote", "get-url", "origin"]));
    let release = |path: &str| Release {
        paths: vec![path.into()],
        steps: vec!["check".into()],
    };
    // Against its merge base the pull request adds relnote.md; against `main` it does not.
    assert_eq!(
        trees
            .release_cut(&release("relnote.md"), &head, &main)
            .await,
        Cut::No
    );
    assert_eq!(
        trees.release_cut(&release("other.txt"), &head, &main).await,
        Cut::Yes
    );
    // A head that does not exist cannot be classified.
    assert!(matches!(
        trees
            .release_cut(&release("other.txt"), &"b".repeat(40), &main)
            .await,
        Cut::Unknown(_)
    ));
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gate_path_skips_pass_but_missing_requirements_block() {
    use crate::builds::VerdictState;
    use hgl_ai_build::{store, summary};
    use hgl_ai_proto::build::{BuildStatus, StepSelection, StepStatus};
    let Some(r) = GateRig::start(true).await else {
        return;
    };
    let recipe = format!(
        "{GATE_RECIPE}\n{}",
        r#"[[step]]
name = "integration"
paths = ["integration-*.txt"]
run = "exit 1"
needs = ["tool:hgl-ai-q310-test-missing-tool"]
"#
    );
    store::recipe_put(&r.b, &recipe, None).await.unwrap();
    // Only main changes a matching path. The PR's prepared merge adds g.txt.
    let main = commit_on(&r.seed, "main", &r.m1, "integration-base.txt", "base");
    let builds = controller_builds();
    let run_for = async |head: &str| {
        let key = r.key(head, &main).await;
        let verdict = r.b.verdict_get(&key).await.unwrap().unwrap();
        let id = VerdictValue::parse(&verdict.value).unwrap().id.unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(run) = store::run_get(&r.b, &id).await.unwrap()
                && run.status.is_final()
            {
                break run;
            }
            assert!(Instant::now() < deadline, "missing final summary");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let verdict = judged(&r.b, &builds, r.name, &r.head, &main).await;
    let VerdictState::Pass(value) = verdict else {
        panic!("{verdict:?}");
    };
    assert_eq!(
        VerdictValue::parse(&value).unwrap().reason.as_deref(),
        Some("skipped: integration")
    );
    let run = run_for(&r.head).await;
    assert_eq!(run.status, BuildStatus::Pass);
    assert_eq!(run.base_sha.as_deref(), Some(main.as_str()));
    assert_eq!(run.steps[1].status, StepStatus::Skipped);
    assert!(summary::render(&run).contains("(no changed paths matched)"));

    // An intervening push cannot reuse the earlier skip and passing verdict.
    let moved = commit_on(&r.seed, "feature", &r.head, "integration-pr.txt", "pr");
    assert_eq!(
        r.state(None, &moved, &main).await,
        VerdictState::Missing(None)
    );
    let missing = "needs tool:hgl-ai-q310-test-missing-tool: not on PATH";
    let verdict = judged(&r.b, &builds, r.name, &moved, &main).await;
    assert!(
        matches!(&verdict, VerdictState::NotRun(why) if why.ends_with(missing)),
        "{verdict:?}"
    );
    let key = r.key(&moved, &main).await;
    let stored = r.b.verdict_get(&key).await.unwrap().unwrap();
    assert_eq!(
        VerdictValue::parse(&stored.value)
            .unwrap()
            .reason
            .as_deref(),
        Some(missing)
    );
    let run = run_for(&moved).await;
    assert_eq!(run.status, BuildStatus::NotRun);
    let step = &run.steps[1];
    assert_eq!(step.status, StepStatus::NotRun);
    assert_eq!(step.selection, Some(StepSelection::Matched));
    assert_eq!(step.reason.as_deref(), Some(missing));

    // The final summary is also enough when neither verdict copy is available.
    r.b.verdict_del(&key).await.unwrap();
    r.b.state_del(&key).await.unwrap();
    let verdict = r.state(Some(&builds), &moved, &main).await;
    assert!(
        matches!(&verdict, VerdictState::NotRun(why) if why.ends_with(missing)),
        "{verdict:?}"
    );
    r.stop().await;
}

/// hgl-ai#600: a car built on the car ahead keeps its verdict once that car lands with a
/// merge commit, since the tree that would land is the tree it built; no build is asked.
/// An unrelated landing after that changes the tree, so the gate asks again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_tree_after_a_landing_ahead_reuses_the_verdict() {
    use crate::builds::{LandingTrees, Requests, VerdictState, verdict_state_with};
    let Some(r) = GateRig::start(true).await else {
        return;
    };
    let (b, name) = (&r.b, r.name);
    let ahead = commit_on(&r.seed, "ahead", &r.m1, "a.txt", "a\n");
    let car = commit_on(&r.seed, "car", &ahead, "g.txt", "g\n");
    let builds = controller_builds();
    let VerdictState::Pass(built) = judged(b, &builds, name, &car, &ahead).await else {
        panic!("no pass on the car ahead")
    };
    // The car ahead lands.
    git(&r.seed, &["checkout", "--quiet", "main"]);
    git(
        &r.seed,
        &["merge", "--quiet", "--no-ff", "-m", "land ahead", &ahead],
    );
    git(&r.seed, &["push", "--quiet", "origin", "main"]);
    let m2 = git(&r.seed, &["rev-parse", "HEAD"]);
    assert_eq!(r.state(None, &car, &m2).await, VerdictState::Missing(None));
    let url = r._tmp.path().join("origin.git").display().to_string();
    let state = async |builds: Option<&crate::builds::GateBuilds>, main: &str| {
        let trees = LandingTrees::local(url.clone());
        verdict_state_with(
            Some(b),
            Requests::Landing(builds),
            Some(&trees),
            "demo",
            7,
            name,
            &car,
            main,
        )
        .await
        .unwrap()
    };
    // r13 on #632: a pass whose build was handed to another builder is displaced; it
    // authorises no same-tree landing, as it decides no exact key.
    let id = VerdictValue::parse(&built).unwrap().id.unwrap();
    let moved = hgl_ai_build::request::BuildMove {
        through: u64::MAX - 1,
        job: BuildJob {
            measurement: false,
            worktree_trigger: None,
            at_ready: false,
            train_base: Vec::new(),
            v: hgl_ai_proto::build::BUILD_VERSION,
            id: id.clone(),
            repo: "demo".into(),
            head: car.clone(),
            base: Some(ahead.clone()),
            issue: 7,
            steps: None,
            recipe_rev: None,
            keep_going: false,
            cold: false,
            worktree: false,
            source: None,
            verdict: Some(name.into()),
            full: false,
            reply_to: hgl_ai_proto::build::reply_seat(&id).unwrap(),
            notify: None,
            requester: "controller".into(),
        },
        to: Some("elsewhere".into()),
        from: Some("lab1".into()),
    };
    let move_key = hgl_ai_build::request::move_key(&id);
    b.state_put(&move_key, &serde_json::to_string(&moved).unwrap())
        .await
        .unwrap();
    assert_eq!(state(None, &m2).await, VerdictState::Missing(None));
    b.state_del(&move_key).await.unwrap();
    let fresh = controller_builds();
    let asked = b.state_keys("gate.build.").await.unwrap();
    assert_eq!(
        state(Some(&fresh), &m2).await,
        VerdictState::Pass(built.clone())
    );
    assert_eq!(
        b.state_keys("gate.build.").await.unwrap(),
        asked,
        "no build asked"
    );
    assert!(
        b.verdict_get(&r.key(&car, &m2).await)
            .await
            .unwrap()
            .is_none()
    );
    // An unrelated landing: another tree, asked again.
    std::fs::write(r.seed.join("u.txt"), "u\n").unwrap();
    git(&r.seed, &["add", "u.txt"]);
    git(&r.seed, &["commit", "--quiet", "-m", "unrelated"]);
    git(&r.seed, &["push", "--quiet", "origin", "main"]);
    let m3 = git(&r.seed, &["rev-parse", "HEAD"]);
    assert_eq!(state(None, &m3).await, VerdictState::Missing(None));
    match state(Some(&fresh), &m3).await {
        VerdictState::Building(w) => assert!(w.starts_with("asked "), "{w}"),
        other => panic!("not asked again: {other:?}"),
    }
    let VerdictState::Pass(again) = judged(b, &fresh, name, &car, &m3).await else {
        panic!("no pass on the moved main")
    };
    assert!(again.starts_with(&format!("{car} {m3} pass ")), "{again}");
    r.stop().await;
}

/// The controller on #56: the gate needs the verdict of the current recipe. An update is
/// another key, asked again; the old revision's pass no longer counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recipe_update_asks_again() {
    use crate::builds::VerdictState;
    let Some(r) = GateRig::start(true).await else {
        return;
    };
    let builds = controller_builds();
    let VerdictState::Pass(old) = judged(&r.b, &builds, r.name, &r.head, &r.m1).await else {
        panic!("no first pass")
    };
    let r1 = r.rev().await;
    hgl_ai_build::store::recipe_put(&r.b, &format!("{GATE_RECIPE}# stricter\n"), None)
        .await
        .unwrap();
    let r2 = r.rev().await;
    assert!(r2 > r1);
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Missing(None)
    );
    let VerdictState::Pass(new) = judged(&r.b, &builds, r.name, &r.head, &r.m1).await else {
        panic!("no pass under the new recipe")
    };
    let old = VerdictValue::parse(&old).unwrap();
    let new = VerdictValue::parse(&new).unwrap();
    assert_eq!(old.recipe, Some(r1));
    assert_eq!(new.recipe, Some(r2));
    assert!(old.tree.is_some());
    assert_eq!(old.tree, new.tree);
    r.stop().await;
}

/// r3 and r1 on #56: a `running` value whose builder is gone, or that ran past its bound,
/// never holds the gate: it is asked again of a live builder, once. While that replacement
/// is queued the old value is not judged again and nothing more is asked; a live one's
/// `running` is waited for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_running_with_a_queued_replacement_is_asked_once() {
    use crate::builds::VerdictState;
    // No builder serves: the replacement stays queued with `parked`, a record only.
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let platform = hgl_ai_proto::build::Platform::current().unwrap();
    let parked = hgl_ai_proto::build::BuilderRecord {
        running_version: String::new(),
        running_commit: None,
        started_at: String::new(),
        pid: None,
        projected_bases: true,
        measurement_jobs: true,
        recipe_schema: None,
        power: Default::default(),
        label: "parked".into(),
        inbox: hgl_ai_proto::build::builder_inbox("parked").unwrap(),
        platform,
        arch: String::new(),
        image_digest: None,
        executor: "local".into(),
        proxy: None,
        reachable: true,
        reason: None,
        state: "active".into(),
        slots: 1,
        queue: None,
        change_slots: Vec::new(),
        busy: 1,
        free_gb: None,
        toolchains: Default::default(),
        missing_toolchains: Default::default(),
        sdks: None,
        hgraph_sdk_tags: None,
        provisions: Default::default(),
        updated_at: hgl_ai_proto::utc_now_stamp(),
        restarts: None,
        outgoing: None,
        waiting: None,
        takeover_pending: false,
        step_mode: None,
        remote_boot: None,
        restart_window: None,
    };
    r.b.builder_put(&parked).await.unwrap();
    for (label, until, why) in [
        (
            "ghost",
            "29991231T000000Z",
            "builder ghost of 20261127-120000-eeeeee is gone",
        ),
        (
            "parked",
            "20000101T000000Z",
            "20261127-120000-eeeeee on parked ran past its bound",
        ),
    ] {
        let main = if label == "ghost" { "a" } else { "b" }.repeat(40);
        let key = r.key(&r.head, &main).await;
        r.b.state_put(
            &key,
            &format!(
                "{} {} running 20261127-120000-eeeeee {label} r1 until={until}",
                r.head, main
            ),
        )
        .await
        .unwrap();
        let builds = controller_builds();
        let VerdictState::Building(w) = r.state(Some(&builds), &r.head, &main).await else {
            panic!("a lost build held the gate")
        };
        assert!(w.starts_with(why) && w.contains("; asked "), "{w}");
        let id = w
            .rsplit("; asked ")
            .next()
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .to_string();
        // Rounds later the old value is still there and the replacement still queued:
        // waited for, never asked again.
        for _ in 0..4 {
            let state = r.state(Some(&builds), &r.head, &main).await;
            assert!(
                matches!(&state, VerdictState::Building(s)
                    if s.starts_with(&format!("asked {id} of parked ("))),
                "{state:?}"
            );
        }
        let queued = hgl_ai_build::store::run_get(&r.b, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(queued.status, hgl_ai_proto::build::BuildStatus::Queued);
    }
    let key = r.key(&r.head, &r.m1).await;
    // A live builder's bounded `running`: waited for, nothing asked.
    r.b.state_put(
        &key,
        &format!(
            "{} {} running 20261127-120000-ffffff parked r1 until=29991231T000000Z",
            r.head, r.m1
        ),
    )
    .await
    .unwrap();
    let builds = controller_builds();
    assert_eq!(
        r.state(Some(&builds), &r.head, &r.m1).await,
        VerdictState::Building("building 20261127-120000-ffffff on parked".into())
    );
    // A drain retains even a stopped and requeued build. An unreachable active
    // builder still triggers the existing recovery path.
    let job = BuildJob {
        measurement: false,
        worktree_trigger: None,
        at_ready: false,
        train_base: Vec::new(),
        v: hgl_ai_proto::build::BUILD_VERSION,
        id: "20261127-120000-ffffff".into(),
        repo: "demo".into(),
        head: r.head.clone(),
        base: Some(r.m1.clone()),
        issue: 7,
        steps: None,
        recipe_rev: None,
        keep_going: false,
        cold: false,
        worktree: false,
        source: None,
        verdict: Some(r.name.into()),
        full: false,
        reply_to: hgl_ai_proto::build::reply_seat("20261127-120000-ffffff").unwrap(),
        notify: None,
        requester: "controller".into(),
    };
    let mut draining = parked.clone();
    draining.state = "draining".into();
    r.b.builder_put(&draining).await.unwrap();
    hgl_ai_build::store::run_put(&r.b, &hgl_ai_build::request::queued(&job, &draining))
        .await
        .unwrap();
    assert_eq!(
        r.state(Some(&controller_builds()), &r.head, &r.m1).await,
        VerdictState::Building("building 20261127-120000-ffffff on parked".into())
    );
    let mut down = parked;
    down.reachable = false;
    r.b.builder_put(&down).await.unwrap();
    match r.state(Some(&controller_builds()), &r.head, &r.m1).await {
        VerdictState::Missing(Some(w)) => assert!(
            w.starts_with(
                "20261127-120000-ffffff is queued again with builder parked, which takes no jobs; no live"
            ),
            "{w}"
        ),
        other => panic!("a build queued with an unreachable builder held the gate: {other:?}"),
    }
    r.stop().await;
}

/// The new bucket takes precedence, with a fallback for legacy builders.
#[tokio::test]
async fn verdict_bucket_precedes_legacy_state() {
    use crate::builds::VerdictState;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let key = r.key(&r.head, &r.m1).await;
    let pass = format!("{} {} pass 20261127-120000-aaaaaa lab1 r1", r.head, r.m1);
    let fail = format!(
        "{} {} fail 20261127-120000-bbbbbb lab1 r1 failed",
        r.head, r.m1
    );
    r.b.state_put(&key, &pass).await.unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Pass(pass.clone())
    );
    for nonfinal in [
        format!(
            "{} {} running 20261127-120000-cccccc lab1 r1 until=20990101-000000",
            r.head, r.m1
        ),
        format!(
            "{} {} not-run 20261127-120000-cccccc lab1 r1 unavailable",
            r.head, r.m1
        ),
        format!(
            "{} {} pass 20261127-120000-cccccc lab1 r1",
            "0".repeat(40),
            r.m1
        ),
    ] {
        r.b.verdict_put(&key, &nonfinal).await.unwrap();
        assert_eq!(
            r.state(None, &r.head, &r.m1).await,
            VerdictState::Pass(pass.clone())
        );
    }
    r.b.state_put(&key, &fail).await.unwrap();
    r.b.verdict_put(
        &key,
        &format!(
            "{} {} not-run 20261127-120000-cccccc lab1 r1 unavailable",
            r.head, r.m1
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Fail(fail.clone())
    );
    r.b.state_put(&key, &pass).await.unwrap();
    r.b.verdict_put(&key, &fail).await.unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Fail(fail)
    );
    r.stop().await;
}

/// Mixed-version builders can update the legacy copy after the new copy was written.
#[tokio::test]
async fn verdict_uses_newer_matching_nonfinal_copy() {
    use crate::builds::VerdictState;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let mut live = super::train::parked_builder(&r).await;
    live.label = "lab1".into();
    live.inbox = hgl_ai_proto::build::builder_inbox("lab1").unwrap();
    r.b.builder_put(&live).await.unwrap();
    let key = r.key(&r.head, &r.m1).await;
    let running = |id: &str| {
        format!(
            "{} {} running {id} lab1 r1 until=29991231T000000Z",
            r.head, r.m1
        )
    };
    let old = running("20261127-120000-aaaaaa");
    let newer = running("20261127-120000-bbbbbb");
    r.b.verdict_put(&key, &old).await.unwrap();
    r.b.state_put(&key, &newer).await.unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Building("building 20261127-120000-bbbbbb on lab1".into())
    );
    let not_run = format!(
        "{} {} not-run 20261127-120000-cccccc lab1 r1 unavailable",
        r.head, r.m1
    );
    r.b.state_put(&key, &not_run).await.unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Missing(Some("not run: unavailable".into()))
    );
    r.b.verdict_put(&key, &old).await.unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Building("building 20261127-120000-aaaaaa on lab1".into())
    );
    let wrong = format!(
        "{} {} running 20261127-120000-dddddd lab1 r1 until=29991231T000000Z",
        "0".repeat(40),
        r.m1
    );
    r.b.verdict_put(&key, &wrong).await.unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Missing(Some("not run: unavailable".into()))
    );
    r.b.state_put(&key, &wrong).await.unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Missing(None)
    );
    r.stop().await;
}

/// A parked builder with a free slot, on which the changes of pull requests `warm` are
/// warm.
#[cfg(feature = "integration-tests")]
async fn idle_holder(r: &GateRig, warm: &[u64]) -> hgl_ai_proto::build::BuilderRecord {
    let mut holder = super::train::parked_builder(r).await;
    holder.busy = 0;
    holder.change_slots = warm
        .iter()
        .map(|pr| hgl_ai_proto::build::ChangeSlot::of("demo", *pr, &r.head))
        .collect();
    r.b.builder_put(&holder).await.unwrap();
    holder
}

/// `holder` under another label, with nothing warm.
#[cfg(feature = "integration-tests")]
async fn idle_peer(
    r: &GateRig,
    holder: &hgl_ai_proto::build::BuilderRecord,
    label: &str,
) -> hgl_ai_proto::build::BuilderRecord {
    let mut peer = holder.clone();
    peer.label = label.into();
    peer.inbox = hgl_ai_proto::build::builder_inbox(label).unwrap();
    peer.change_slots.clear();
    r.b.builder_put(&peer).await.unwrap();
    peer
}

/// What the gate says of `pr`'s verdict, on another `main` for each so each is its own
/// request.
#[cfg(feature = "integration-tests")]
async fn building(r: &GateRig, pr: u64) -> String {
    use crate::builds::{VerdictState, verdict_state};
    let state = verdict_state(
        Some(&r.b),
        Some(&controller_builds()),
        "demo",
        pr,
        r.name,
        &r.head,
        &pr.to_string().repeat(40),
    )
    .await
    .unwrap();
    let VerdictState::Building(why) = state else {
        panic!("{state:?}")
    };
    why
}

/// hgl-ai#1928: `build run --platform` sends its job without a run record; until the
/// builder takes it, it fills a slot all the same. A job moved away, or one whose record
/// was trimmed after it ended, fills none.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_sent_job_without_a_run_record_fills_a_builders_slot() {
    use hgl_ai_build::{request, store};
    use hgl_ai_proto::build::{BuildStatus, new_build_id, reply_seat};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let holder = idle_holder(&r, &[7]).await;
    let submit = async |lane: &hgl_ai_proto::build::BuilderRecord| {
        let id = new_build_id();
        let job = BuildJob {
            at_ready: false,
            train_base: Vec::new(),
            measurement: false,
            worktree_trigger: None,
            v: hgl_ai_proto::build::BUILD_VERSION,
            id: id.clone(),
            repo: "demo".into(),
            head: r.head.clone(),
            base: None,
            issue: 7,
            steps: None,
            recipe_rev: None,
            keep_going: false,
            cold: false,
            worktree: false,
            source: None,
            verdict: None,
            full: false,
            reply_to: reply_seat(&id).unwrap(),
            notify: None,
            requester: "alpha".into(),
        };
        let sender = Seat::new("alpha").unwrap();
        request::send(&r.b, sender, lane, &job).await.unwrap();
        assert!(store::run_get(&r.b, &job.id).await.unwrap().is_none());
        job
    };
    let sent = submit(&holder).await;
    idle_peer(&r, &holder, "spare").await;
    let first = building(&r, 7).await;
    assert!(
        first.ends_with("of spare (free capacity, load 0/1; slot holder parked cannot start now)"),
        "{first}"
    );
    // Moved off `parked`: its delivery there is no load.
    let moved = request::BuildMove {
        through: u64::MAX,
        job: sent.clone(),
        from: Some("parked".into()),
        to: None,
    };
    r.b.state_put(
        &request::move_key(&sent.id),
        &serde_json::to_string(&moved).unwrap(),
    )
    .await
    .unwrap();
    let second = building(&r, 8).await;
    assert!(
        second.ends_with("of parked (free capacity, load 0/1)"),
        "{second}"
    );
    // Ended and trimmed with its delivery still unacknowledged: no load.
    let third = idle_peer(&r, &holder, "third").await;
    let ended = submit(&third).await;
    let mut run = request::queued(&ended, &third);
    run.status = BuildStatus::Pass;
    store::run_put(&r.b, &run).await.unwrap();
    store::trim(&r.b, 0).await.unwrap();
    assert!(store::run_get(&r.b, &ended.id).await.unwrap().is_none());
    let last = building(&r, 9).await;
    assert!(
        last.ends_with("of third (free capacity, load 0/1)"),
        "{last}"
    );
    r.stop().await;
}

/// hgl-ai#1928: a gate job sent and not yet started fills the holder's one slot, though
/// its heartbeat still says idle: the next job goes to the idle peer and says why. With
/// both full it queues on the holder.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_gate_job_passes_a_builder_whose_queue_fills_it() {
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    // Both changes this test asks for are warm there.
    let mut holder = idle_holder(&r, &[7, 8, 9]).await;
    let first = building(&r, 7).await;
    assert!(
        first.ends_with("of parked (free capacity, load 0/1; holds the change's build slot)"),
        "{first}"
    );
    let mut peer = idle_peer(&r, &holder, "spare").await;
    let second = building(&r, 8).await;
    assert!(
        second.ends_with("of spare (free capacity, load 0/1; slot holder parked cannot start now)"),
        "{second}"
    );
    // A later reader is told the same.
    assert_eq!(building(&r, 8).await, second);
    let third = building(&r, 9).await;
    assert!(
        third.ends_with(
            "of parked (queue fallback, no eligible builder can start now, load 1/1; \
             holds the change's build slot)"
        ),
        "{third}"
    );
    // Both drain: the queued jobs still count, so a change warm on neither goes to the
    // shorter queue.
    for lane in [&mut holder, &mut peer] {
        lane.state = "draining".into();
        r.b.builder_put(lane).await.unwrap();
    }
    let fourth = building(&r, 6).await;
    assert!(
        fourth.ends_with(
            "of spare (queue fallback, no active builder can serve it and this one is \
             draining, load 1/1)"
        ),
        "{fourth}"
    );
    r.stop().await;
}

/// Independent gate clients race on one parked builder, then observe scripted
/// queue transitions without a worker, real-time waits or expired leases.
#[tokio::test]
async fn gate_queue_attaches_cancels_and_recovers_without_a_heartbeat() {
    use crate::builds::{VerdictState, verdict_state};
    use hgl_ai_build::store;
    use hgl_ai_proto::build::BuildStatus;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let mut builder = super::train::parked_builder(&r).await;
    let gate = hgl_ai_build::service::gate_key(&builder.label);
    r.b.state_put(&gate, "drain").await.unwrap();
    let other = bus(&r.h).await;
    let request = async |client: &Bus, pr| {
        verdict_state(
            Some(client),
            Some(&controller_builds()),
            "demo",
            pr,
            r.name,
            &r.head,
            &r.m1,
        )
        .await
        .unwrap()
    };
    let (first, duplicate) = tokio::join!(request(&r.b, 7), request(&other, 8));
    assert_eq!(first, duplicate);
    assert!(matches!(first, VerdictState::Building(_)));
    let notes = || {
        r.b.read_notes(std::slice::from_ref(&builder.inbox), 1, 10, Duration::ZERO)
    };
    assert_eq!(notes().await.unwrap().len(), 1);
    let queued = store::runs(&r.b, None, false, 10).await.unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].recipe_rev, Some(r.rev().await));
    let seen = crate::builds::observe(&r.b, "demo", 7, r.name, &r.head, &r.m1, r.rev().await)
        .await
        .unwrap();
    assert_eq!(seen.state, "queued");
    assert_eq!(seen.job.as_ref(), Some(&queued[0].id));
    r.b.state_del(&gate).await.unwrap();
    assert_eq!(request(&other, 7).await, first);
    assert_eq!(notes().await.unwrap().len(), 1);
    let cancelled = store::cancel_queued(&other, &queued[0].id).await.unwrap();
    assert_eq!(cancelled.reason.as_deref(), Some(store::CANCELLED));
    assert_eq!(
        store::cancel_queued(&other, &queued[0].id).await.unwrap(),
        cancelled
    );
    let replacement = request(&other, 8).await;
    assert_ne!(replacement, first);
    assert_eq!(notes().await.unwrap().len(), 2);
    let mut run = store::runs(&r.b, None, false, 10)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.status == BuildStatus::Queued)
        .unwrap();
    run.status = BuildStatus::Running;
    store::run_put(&r.b, &run).await.unwrap();
    assert!(store::cancel_queued(&other, &run.id).await.is_err());
    assert!(matches!(request(&other, 7).await, VerdictState::Building(s) if s.contains(&run.id)));
    let mut spare = builder.clone();
    spare.label = "spare".into();
    spare.inbox = hgl_ai_proto::build::builder_inbox("spare").unwrap();
    r.b.builder_put(&spare).await.unwrap();
    builder.updated_at = "20000101T000000Z".into();
    r.b.builder_put(&builder).await.unwrap();
    assert!(
        matches!(request(&other, 7).await, VerdictState::Building(s) if s.contains("is gone") && s.contains(" of spare ("))
    );
    assert_eq!(store::runs(&r.b, None, false, 10).await.unwrap().len(), 3);

    // The spare's offline failure can be retried on the recovered first builder.
    let mut latest = store::runs(&r.b, None, false, 10)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.host == "spare")
        .unwrap();
    latest.status = BuildStatus::NotRun;
    latest.reason = Some(store::CARGO_CACHE_MISS.into());
    store::run_put(&r.b, &latest).await.unwrap();
    assert!(matches!(request(&other, 7).await, VerdictState::Missing(_)));
    builder.updated_at = hgl_ai_proto::utc_now_stamp();
    r.b.builder_put(&builder).await.unwrap();
    assert!(
        matches!(request(&other, 7).await, VerdictState::Building(s) if s.contains(" of parked ("))
    );
}

/// hgl-ai#1690: a gate build places only on builders whose advertised `[builder.sdk]`
/// keys cover the recipe's, and a missing-SDK result from a stale record is asked again
/// once, on another builder that advertises the key; a second one is the verdict.
#[tokio::test]
async fn a_missing_sdk_gate_build_is_retried_once_on_a_builder_that_has_it() {
    missing_sdk_retry(None, None).await;
}

#[tokio::test]
async fn a_missing_sdk_tag_gate_retry_skips_other_read_only_tags() {
    use crate::builds::{VerdictState, verdict_state};
    use hgl_ai_build::store;
    use hgl_ai_proto::build::{BuildStatus, builder_inbox};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let recipe = "repo = 'demo'\n[[step]]\nname = 'check'\nrun = 'true'\nneeds = ['sdk:hgraph-sdks', 'sdk:hgraph-deps']\n[[step]]\nname = 'runtime'\nrun = 'true'\npaths = ['src/**']\nneeds = ['sdk:runtime']";
    store::recipe_put(&r.b, recipe, None).await.unwrap();
    let mut lane = super::train::parked_builder(&r).await;
    lane.busy = 0;
    lane.sdks = Some(["hgraph-sdks".into(), "hgraph-deps".into()].into());
    lane.hgraph_sdk_tags = Some(["1.2.3".into()].into());
    r.b.builder_put(&lane).await.unwrap();
    let builds = controller_builds();
    let request = async || {
        verdict_state(Some(&r.b), Some(&builds), "demo", 7, r.name, &r.head, &r.m1)
            .await
            .unwrap()
    };
    assert!(matches!(request().await, VerdictState::Building(s) if s.contains(" of parked (")));
    let reason = "sdk:hgraph-sdks: read-only SDK cache lacks tag 1.2.4";
    let mut run = not_run_before_its_summary(&r, &builds, "parked", reason).await;
    run.status = BuildStatus::NotRun;
    run.reason = Some(reason.into());
    store::run_put(&r.b, &run).await.unwrap();
    lane.label = "other".into();
    lane.inbox = builder_inbox("other").unwrap();
    r.b.builder_put(&lane).await.unwrap();
    assert!(matches!(request().await, VerdictState::Missing(Some(s)) if s.contains("tag 1.2.4")));
    // The checkout failed before reporting its path selection. Even an idle
    // peer with the right tag must cover the possibly selected runtime step.
    lane.hgraph_sdk_tags = Some(["1.2.4".into()].into());
    r.b.builder_put(&lane).await.unwrap();
    assert!(matches!(request().await, VerdictState::Missing(Some(s)) if s.contains("tag 1.2.4")));
    lane.label = "writer".into();
    lane.inbox = builder_inbox("writer").unwrap();
    lane.busy = lane.slots;
    lane.hgraph_sdk_tags = None;
    lane.provisions = lane.sdks.clone().unwrap();
    lane.sdks.as_mut().unwrap().insert("runtime".into());
    r.b.builder_put(&lane).await.unwrap();
    assert!(matches!(request().await, VerdictState::Building(s) if s.contains(" of writer (")));
    let retry = store::runs(&r.b, None, false, 10)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.host == "writer")
        .unwrap();
    let id = format!("sdk-retry-{}", retry.id);
    assert!(
        r.b.retained_note(Some(&lane.inbox), 1, &id)
            .await
            .unwrap()
            .is_some()
    );
    assert!(!hgl_ai_build::request::automatic(&retry.id, Some(&id)));
}

/// r22: the same when each build's first not-run step lacks a tool and a later one the
/// SDK (a gate build keeps going): the masked SDK is still retried once, and the retry's
/// is still the verdict for a fresh coordinator.
#[tokio::test]
async fn a_missing_sdk_behind_a_missing_tool_is_retried_once() {
    missing_sdk_retry(Some(TOOL), None).await;
}

/// r6 (review 8379): the same when each build's first not-run step is a Cargo cache
/// miss and a later one lacks the SDK: the recorded missing SDK wins over cache recovery,
/// on the first build (an SDK retry) and on the retry (the verdict, for a fresh
/// coordinator too).
#[tokio::test]
async fn a_missing_sdk_behind_a_cache_miss_is_retried_once() {
    missing_sdk_retry(Some(hgl_ai_build::store::CARGO_CACHE_MISS), None).await;
}

/// r22 (review 8256): the retry's final summary never comes. Its builder went away after
/// the verdict (its `Running` record stale), or the record is gone: the verdict's first
/// reason is a missing tool, and no coordinator may ask for a third build.
#[tokio::test]
async fn a_spent_sdk_retry_without_its_summary_from_a_stale_builder_is_final() {
    missing_sdk_retry(Some(TOOL), Some((Gone::Stale, TOOL))).await;
}

#[tokio::test]
async fn a_spent_sdk_retry_without_its_run_record_is_final() {
    missing_sdk_retry(Some(TOOL), Some((Gone::Absent, TOOL))).await;
}

/// r22 (review on 3b971692): the same when the spent retry reports a Cargo cache miss.
/// Cache recovery may not ask for a third build that only soft SDK needs would place.
#[tokio::test]
async fn a_spent_sdk_retry_reporting_a_cache_miss_from_a_stale_builder_is_final() {
    missing_sdk_retry(
        Some(TOOL),
        Some((Gone::Stale, hgl_ai_build::store::CARGO_CACHE_MISS)),
    )
    .await;
}

#[tokio::test]
async fn a_spent_sdk_retry_reporting_a_cache_miss_without_its_run_record_is_final() {
    missing_sdk_retry(
        Some(TOOL),
        Some((Gone::Absent, hgl_ai_build::store::CARGO_CACHE_MISS)),
    )
    .await;
}

const TOOL: &str = "needs tool:cmake: not on PATH";

#[tokio::test]
async fn a_requested_stop_can_be_replaced_even_on_the_sdk_retry() {
    let reason = "cancelled by w1";
    missing_sdk_retry(Some(TOOL), Some((Gone::Absent, reason))).await;
    missing_sdk_retry(Some(TOOL), Some((Gone::Stopped, reason))).await;
}

/// How a build's final summary is unavailable to the gate (review 8256).
#[derive(Clone, Copy, PartialEq)]
enum Gone {
    /// Its builder went away after the verdict; its `Running` record stays.
    Stale,
    /// Its run record is gone.
    Absent,
    /// Only a stopped attempt remains, with a missing SDK in its steps.
    Stopped,
}

/// Make `run`'s final summary unavailable as `gone` says.
async fn lose_summary(r: &GateRig, run: &hgl_ai_proto::build::Summary, gone: Gone) {
    match gone {
        Gone::Stopped => {
            use hgl_ai_proto::build::{BuildStatus, StepStatus, StepSummary};
            let mut stopped = run.clone();
            stopped.status = BuildStatus::Stopped;
            stopped.reason = Some("cancelled by w1".into());
            let mut step = StepSummary::new("check", StepStatus::NotRun);
            step.reason = Some(hgl_ai_build::request::missing_sdk_reason("hgraph-sdks"));
            stopped.steps.push(step);
            hgl_ai_build::store::run_put(&r.b, &stopped).await.unwrap();
        }
        Gone::Stale => r.b.builder_del(&run.host).await.unwrap(),
        Gone::Absent => {
            r.b.build_del(&hgl_ai_proto::build::run_key(&run.id))
                .await
                .unwrap()
        }
    }
}

/// r22 (review 8213): the builder writes a not-run verdict before its final run record.
/// Stage that interval: the run `Running`, the verdict `not-run` with `reason`; a gate
/// call, from the same and from a fresh coordinator, waits and asks for no build.
async fn not_run_before_its_summary(
    r: &GateRig,
    builds: &crate::builds::GateBuilds,
    host: &str,
    reason: &str,
) -> hgl_ai_proto::build::Summary {
    use crate::builds::{VerdictState, verdict_state};
    use hgl_ai_build::store;
    use hgl_ai_proto::build::{BuildStatus, VerdictValue, VerdictWord};
    let mut run = store::runs(&r.b, None, false, 10)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.host == host && !s.status.is_final())
        .unwrap();
    run.status = BuildStatus::Running;
    store::run_put(&r.b, &run).await.unwrap();
    let rev = r.rev().await;
    let v = VerdictValue {
        head: r.head.clone(),
        main: r.m1.clone(),
        word: VerdictWord::NotRun,
        id: Some(run.id.clone()),
        builder: Some(host.into()),
        recipe: Some(rev),
        delivery: None,
        until: None,
        tree: None,
        full: false,
        release: false,
        base_tree: None,
        reason: Some(reason.into()),
    };
    let key = hgl_ai_proto::build::verdict_key("demo", 7, r.name, &r.head, &r.m1, rev);
    r.b.verdict_put(&key, &v.render()).await.unwrap();
    let runs = store::runs(&r.b, None, false, 10).await.unwrap().len();
    for client in [builds, &controller_builds()] {
        let state = verdict_state(Some(&r.b), Some(client), "demo", 7, r.name, &r.head, &r.m1)
            .await
            .unwrap();
        assert!(
            matches!(&state, VerdictState::Building(s) if s.contains("waiting for its summary")),
            "{state:?}"
        );
    }
    assert_eq!(
        store::runs(&r.b, None, false, 10).await.unwrap().len(),
        runs
    );
    run
}

async fn missing_sdk_retry(first: Option<&str>, gone: Option<(Gone, &str)>) {
    use crate::builds::{VerdictState, verdict_state};
    use hgl_ai_build::{request, store};
    use hgl_ai_proto::build::{BuildStatus, StepStatus, StepSummary};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let recipe = "repo = \"demo\"\n[[step]]\nname = \"tools\"\nrun = \"true\"\n[[step]]\nname = \"check\"\nrun = \"true\"\nneeds = [\"sdk:hgraph-sdks\"]\n";
    store::recipe_put(&r.b, recipe, None).await.unwrap();
    let keys = |k: &[&str]| Some(k.iter().map(|k| k.to_string()).collect());
    let mut parked = super::train::parked_builder(&r).await;
    parked.busy = 0;
    parked.sdks = keys(&[]);
    r.b.builder_put(&parked).await.unwrap();
    let builds = controller_builds();
    let request = async || {
        verdict_state(Some(&r.b), Some(&builds), "demo", 7, r.name, &r.head, &r.m1)
            .await
            .unwrap()
    };
    // The only builder advertises no hgraph-sdks: refused, naming the key.
    assert!(
        matches!(request().await, VerdictState::Missing(Some(s)) if s.contains("sdk:hgraph-sdks") && s.contains("parked lacks")),
    );
    // Its stale record now claims the key: the build goes there and does not run.
    parked.sdks = keys(&["hgraph-sdks"]);
    r.b.builder_put(&parked).await.unwrap();
    assert!(matches!(request().await, VerdictState::Building(s) if s.contains(" of parked (")));
    let not_run = async |host: &str| {
        let reason = match first {
            Some(first) => first.to_string(),
            None => request::missing_sdk_reason("hgraph-sdks"),
        };
        let mut run = not_run_before_its_summary(&r, &builds, host, &reason).await;
        run.status = BuildStatus::NotRun;
        let mut tools = StepSummary::new("tools", StepStatus::Pass);
        if let Some(first) = first {
            tools.status = StepStatus::NotRun;
            tools.reason = Some(first.into());
        }
        let mut st = StepSummary::new("check", StepStatus::NotRun);
        st.reason = Some(request::missing_sdk_reason("hgraph-sdks"));
        run.steps = vec![tools, st];
        store::run_put(&r.b, &run).await.unwrap();
    };
    let verdict = match (gone, first) {
        (Some((_, reason)), _) | (None, Some(reason)) => reason,
        (None, None) => "needs sdk:hgraph-sdks",
    };
    not_run("parked").await;
    // No other builder advertises it: nothing is asked.
    assert!(
        matches!(request().await, VerdictState::Missing(Some(s)) if s.contains("no other live") && s.contains("sdk:hgraph-sdks")),
    );
    let mut spare = parked.clone();
    spare.label = "spare".into();
    spare.inbox = hgl_ai_proto::build::builder_inbox("spare").unwrap();
    let mut unknown = spare.clone();
    unknown.label = "unknown".into();
    unknown.inbox = hgl_ai_proto::build::builder_inbox("unknown").unwrap();
    unknown.sdks = None;
    r.b.builder_put(&unknown).await.unwrap();
    r.b.builder_put(&spare).await.unwrap();
    assert!(matches!(request().await, VerdictState::Building(s) if s.contains(" of spare (")));
    // Only a requested stop permits replacing the spent retry here.
    let mut runs = 2;
    match gone {
        None => not_run("spare").await,
        Some((gone, reason)) => {
            let run = not_run_before_its_summary(&r, &builds, "spare", reason).await;
            lose_summary(&r, &run, gone).await;
            if gone == Gone::Absent {
                runs = 1;
            }
        }
    }
    let state = request().await;
    if store::requested_stop(verdict) {
        assert!(matches!(state, VerdictState::Building(_)), "{state:?}");
        return;
    }
    assert!(
        matches!(&state, VerdictState::NotRun(s) if s.contains(verdict)),
        "{state:?}"
    );
    // r25: a fresh coordinator, which remembers no ask, reads the spent retry from the
    // hub and asks no more either.
    for _ in 0..2 {
        let fresh = controller_builds();
        let state = verdict_state(Some(&r.b), Some(&fresh), "demo", 7, r.name, &r.head, &r.m1)
            .await
            .unwrap();
        assert!(
            matches!(&state, VerdictState::NotRun(s) if s.contains(verdict)),
            "{state:?}"
        );
    }
    assert_eq!(
        store::runs(&r.b, None, false, 10).await.unwrap().len(),
        runs
    );
}

/// r22: path-gated steps need A, B and C. The first build selected A and B and lacked B
/// (its builder has A and C). The retry needs A and B: not the less busy spare with B and
/// C, which would lack A, but the builder with A and B.
#[tokio::test]
async fn the_sdk_retry_needs_every_key_the_build_selected() {
    selected_keys_retry(None).await;
}

/// r22 (review 8256): the first build's final summary never comes (its builder went away,
/// or its record is gone), so which steps it selected is unknown. The retry then needs
/// every key the gate build may need: neither the B+C spare nor the A+B builder, but one
/// with A, B and C, or none.
#[tokio::test]
async fn an_sdk_retry_after_a_stale_builder_needs_every_key() {
    selected_keys_retry(Some(Gone::Stale)).await;
}

#[tokio::test]
async fn an_sdk_retry_without_a_run_record_needs_every_key() {
    selected_keys_retry(Some(Gone::Absent)).await;
}

async fn selected_keys_retry(gone: Option<Gone>) {
    use crate::builds::{VerdictState, verdict_state};
    use hgl_ai_build::{request, store};
    use hgl_ai_proto::build::{BuildStatus, StepSelection, StepStatus, StepSummary};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let step = |n: &str| {
        format!(
            "[[step]]\nname = \"{n}\"\nrun = \"true\"\npaths = [\"{n}/**\"]\nneeds = [\"sdk:{n}\"]\n"
        )
    };
    let recipe = format!("repo = \"demo\"\n{}{}{}", step("a"), step("b"), step("c"));
    store::recipe_put(&r.b, &recipe, None).await.unwrap();
    let parked = super::train::parked_builder(&r).await;
    let lane = |label: &str, busy: u32, keys: &[&str]| {
        let mut b = parked.clone();
        b.label = label.into();
        b.inbox = hgl_ai_proto::build::builder_inbox(label).unwrap();
        b.slots = 4;
        b.busy = busy;
        b.sdks = Some(keys.iter().map(|k| k.to_string()).collect());
        b
    };
    r.b.builder_put(&lane("parked", 0, &["a", "c"]))
        .await
        .unwrap();
    r.b.builder_put(&lane("spare", 1, &["b", "c"]))
        .await
        .unwrap();
    r.b.builder_put(&lane("third", 2, &["a", "b"]))
        .await
        .unwrap();
    let builds = controller_builds();
    let request = async || {
        verdict_state(Some(&r.b), Some(&builds), "demo", 7, r.name, &r.head, &r.m1)
            .await
            .unwrap()
    };
    // No builder covers every soft key: the least busy takes it.
    assert!(matches!(request().await, VerdictState::Building(s) if s.contains(" of parked (")));
    // The spare is now idle, the third busier.
    r.b.builder_put(&lane("spare", 0, &["b", "c"]))
        .await
        .unwrap();
    // Before the summary, only the verdict's missing B is known: the gate waits.
    let mut run =
        not_run_before_its_summary(&r, &builds, "parked", &request::missing_sdk_reason("b")).await;
    if let Some(gone) = gone {
        lose_summary(&r, &run, gone).await;
        let runs = store::runs(&r.b, None, false, 10).await.unwrap().len();
        for client in [&builds, &controller_builds()] {
            let state = verdict_state(Some(&r.b), Some(client), "demo", 7, r.name, &r.head, &r.m1)
                .await
                .unwrap();
            assert!(
                matches!(&state, VerdictState::Missing(Some(s)) if s.contains("sdk:a, sdk:b, sdk:c")),
                "{state:?}"
            );
        }
        assert_eq!(
            store::runs(&r.b, None, false, 10).await.unwrap().len(),
            runs
        );
        r.b.builder_put(&lane("full", 3, &["a", "b", "c"]))
            .await
            .unwrap();
        let state = request().await;
        assert!(
            matches!(&state, VerdictState::Building(s) if s.contains(" of full (")),
            "{state:?}"
        );
        return;
    }
    run.status = BuildStatus::NotRun;
    let mut a = StepSummary::new("a", StepStatus::Pass);
    a.selection = Some(StepSelection::Matched);
    let mut b = StepSummary::new("b", StepStatus::NotRun);
    b.selection = Some(StepSelection::Matched);
    b.reason = Some(request::missing_sdk_reason("b"));
    let mut c = StepSummary::new("c", StepStatus::Skipped);
    c.selection = Some(StepSelection::Unrelated);
    run.steps = vec![a, b, c];
    store::run_put(&r.b, &run).await.unwrap();
    let state = request().await;
    assert!(
        matches!(&state, VerdictState::Building(s) if s.contains(" of third (")),
        "{state:?}"
    );
}

/// hgl-ai#1690 r25: a gate build's SDK steps that its path filter or trigger may skip
/// never refuse placement: a docs-only change still gets its verdict built, preferably on
/// a builder that has the SDK.
#[tokio::test]
async fn path_filtered_and_main_only_sdk_steps_do_not_refuse_a_gate_build() {
    use crate::builds::{VerdictState, verdict_state};
    use hgl_ai_build::store;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let recipe = "repo = \"demo\"\n[[step]]\nname = \"docs\"\nrun = \"true\"\n[[step]]\nname = \"compiler\"\nrun = \"true\"\npaths = [\"src/**\"]\nneeds = [\"sdk:hgraph-sdks\"]\n[[step]]\nname = \"pack\"\nrun = \"true\"\non = [\"main\", \"release\"]\nneeds = [\"sdk:signing\"]\n";
    store::recipe_put(&r.b, recipe, None).await.unwrap();
    let mut parked = super::train::parked_builder(&r).await;
    parked.busy = 0;
    parked.sdks = Some(Default::default());
    r.b.builder_put(&parked).await.unwrap();
    let builds = controller_builds();
    let state = verdict_state(Some(&r.b), Some(&builds), "demo", 7, r.name, &r.head, &r.m1)
        .await
        .unwrap();
    assert!(
        matches!(&state, VerdictState::Building(s) if s.contains(" of parked (")),
        "{state:?}"
    );
}

#[tokio::test]
async fn a_preexisting_builder_delivery_can_supply_another_pr_on_the_same_pair() {
    use hgl_ai_build::{request, store};
    use hgl_ai_proto::build::{BUILD_VERSION, reply_seat};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let b = super::train::parked_builder(&r).await;
    let sender = Seat::new("controller").unwrap();
    for (id, verdict) in [
        ("20261127-150000-abcdef", None),
        ("20261127-150000-fedcba", Some(r.name.to_owned())),
    ] {
        let job = BuildJob {
            measurement: false,
            worktree_trigger: None,
            at_ready: false,
            train_base: Vec::new(),
            v: BUILD_VERSION,
            id: id.into(),
            repo: "demo".into(),
            issue: 8,
            head: r.head.clone(),
            base: Some(r.m1.clone()),
            verdict,
            full: false,
            steps: None,
            keep_going: false,
            cold: false,
            worktree: false,
            source: None,
            recipe_rev: None,
            reply_to: reply_seat(id).unwrap(),
            notify: None,
            requester: "controller".into(),
        };
        let mut old = request::queued(&job, &b);
        old.builder_job = false;
        store::run_put(&r.b, &old).await.unwrap();
        r.b.send(&request::note(sender.clone(), &b, &job).unwrap())
            .await
            .unwrap();
    }
    let builds = controller_builds();
    assert_eq!(
        r.state(Some(&builds), &r.head, &r.m1).await,
        crate::builds::VerdictState::Building("asked 20261127-150000-fedcba of parked".into())
    );
    assert_eq!(store::runs(&r.b, None, false, 3).await.unwrap().len(), 2);
    let key = hgl_ai_proto::build::verdict_key("demo", 8, r.name, &r.head, &r.m1, r.rev().await);
    let pass = format!("{} {} pass", r.head, r.m1);
    r.b.verdict_put(&key, &pass).await.unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        crate::builds::VerdictState::Pass(pass)
    );
}

/// hgl-ai#1066 review: a queued cold comparison cannot satisfy a missing warm gate
/// request. The gate dispatches its own warm job instead of adopting and waiting for it.
#[tokio::test]
async fn a_pending_cold_job_is_not_adopted_by_a_warm_gate_request() {
    use hgl_ai_build::{request, store};
    use hgl_ai_proto::build::{COLD_BUILD_VERSION, reply_seat};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let b = super::train::parked_builder(&r).await;
    let id = "20261127-150000-c01d00";
    let job = BuildJob {
        measurement: false,
        worktree_trigger: None,
        at_ready: false,
        train_base: Vec::new(),
        v: COLD_BUILD_VERSION,
        id: id.into(),
        repo: "demo".into(),
        issue: 7,
        head: r.head.clone(),
        base: Some(r.m1.clone()),
        verdict: Some(r.name.into()),
        full: false,
        steps: None,
        keep_going: true,
        cold: true,
        worktree: false,
        source: None,
        recipe_rev: None,
        reply_to: reply_seat(id).unwrap(),
        notify: None,
        requester: "controller".into(),
    };
    store::run_put(&r.b, &request::queued(&job, &b))
        .await
        .unwrap();
    r.b.send(&request::note(Seat::new("controller").unwrap(), &b, &job).unwrap())
        .await
        .unwrap();

    let state = r.state(Some(&controller_builds()), &r.head, &r.m1).await;
    let crate::builds::VerdictState::Building(asked) = state else {
        panic!("the warm request did not dispatch: {state:?}");
    };
    assert!(!asked.contains(id), "adopted the cold job: {asked}");
    let runs = store::runs(&r.b, None, false, 10).await.unwrap();
    assert_eq!(runs.len(), 2, "cold and warm jobs are distinct");
    let notes =
        r.b.read_notes(std::slice::from_ref(&b.inbox), 1, 10, Duration::ZERO)
            .await
            .unwrap();
    let jobs: Vec<BuildJob> = notes
        .iter()
        .map(|n| serde_json::from_str(&n.note.body).unwrap())
        .collect();
    assert_eq!(jobs.len(), 2);
    assert!(jobs.iter().any(|job| job.cold));
    assert!(jobs.iter().any(|job| !job.cold));
}

fn queued_gate_job(r: &GateRig) -> BuildJob {
    use hgl_ai_proto::build::{BUILD_VERSION, reply_seat};
    BuildJob {
        measurement: false,
        v: BUILD_VERSION,
        id: "20261201-120000-aaaaaa".into(),
        repo: "demo".into(),
        head: r.head.clone(),
        base: Some(r.m1.clone()),
        issue: 7,
        verdict: Some(r.name.into()),
        at_ready: true,
        reply_to: reply_seat("20261201-120000-aaaaaa").unwrap(),
        requester: "controller".into(),
        notify: None,
        train_base: vec![],
        worktree_trigger: None,
        worktree: false,
        source: None,
        steps: None,
        recipe_rev: None,
        keep_going: false,
        full: false,
        cold: false,
    }
}

/// Even a nominally idle lane can stall. Both a held gate and an
/// undelivered ordinary build are visible before and after the move.
#[tokio::test]
async fn queued_gate_reoffer_beats_routine_work_despite_a_free_source_slot() {
    use crate::power::reoffer;
    use hgl_ai_build::{request, store};
    use hgl_ai_build_client::fleet_health::{self, Finding};
    use hgl_ai_proto::build::reply_seat;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let b = &r.b;
    let sender = settings().coord_seat;
    let source = idle_holder(&r, &[]).await;
    let peer = idle_peer(&r, &source, "spare").await;
    let stamp = "20261201T120000Z";
    let offered = hgl_ai_proto::parse_stamp(stamp).unwrap();
    let gate = queued_gate_job(&r);
    let routine = BuildJob {
        id: "20261201-120000-bbbbbb".into(),
        reply_to: reply_seat("20261201-120000-bbbbbb").unwrap(),
        at_ready: false,
        verdict: None,
        ..gate.clone()
    };
    let send = async |job: &BuildJob, prefix: &str| {
        let mut note = request::note(sender.clone(), &source, job).unwrap();
        note.created_at = stamp.into();
        b.send_with_id(&note, &format!("{prefix}-build-{}", job.id))
            .await
            .unwrap();
    };
    let mut queued = request::queued(&gate, &source);
    queued.started_at = stamp.into();
    queued.queue_position = Some(1);
    queued.recipe_rev = Some(r.rev().await);
    store::run_put(b, &queued).await.unwrap();
    send(&gate, "train").await;
    reoffer::sweep_at(b, &sender, offered.timestamp())
        .await
        .unwrap();
    assert_eq!(store::run_get(b, &gate.id).await.unwrap().unwrap(), queued);

    send(&routine, "auto").await;
    let late = offered + chrono::TimeDelta::minutes(16);
    let waiting = async || {
        let snapshot = fleet_health::read(b, late).await.unwrap();
        fleet_health::evaluate(
            &Default::default(),
            Duration::from_secs(3600),
            &snapshot,
            late,
        )
        .into_iter()
        .filter_map(|f| match f {
            Finding::QueuedBuild {
                build_id, builder, ..
            } => Some((build_id, builder)),
            _ => None,
        })
        .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = waiting().await;
    assert_eq!(before[&gate.id], source.label);
    assert_eq!(before[&routine.id], source.label);
    reoffer::sweep_at(b, &sender, late.timestamp())
        .await
        .unwrap();
    let after = waiting().await;
    assert_eq!(after[&gate.id], peer.label);
    assert_eq!(after[&routine.id], source.label);
    // A new destination gets its own chance, even though the wait
    // shown by health spans both lanes.
    idle_peer(&r, &source, "third").await;
    let moved = b
        .state_get(&request::move_key(&gate.id))
        .await
        .unwrap()
        .unwrap();
    reoffer::sweep_at(b, &sender, moved.created).await.unwrap();
    assert_eq!(waiting().await, after);
    r.stop().await;
}

#[tokio::test]
async fn queued_gate_recovers_between_journal_and_replacement_publication() {
    use crate::power::reoffer;
    use hgl_ai_build::request;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let old = super::train::parked_builder(&r).await;
    let _ = building(&r, 7).await;
    let source = request::load(&r.b, old.clone()).await.unwrap();
    let q = &source.queued[0];
    let mut peer = idle_peer(&r, &old, "spare").await;
    peer.busy = 0;
    r.b.builder_put(&peer).await.unwrap();
    assert!(reoffer::commit(&r.b, &source, q, &peer, 0).await.unwrap());
    // Stop after the journal write, before the replacement is published.
    let key = request::move_key(&q.job.id);
    let movement = request::movement(&r.b, &q.job.id).await.unwrap().unwrap();
    r.b.state_put(&key, &serde_json::to_string(&movement).unwrap())
        .await
        .unwrap();
    assert!(
        r.b.builder_deliveries(&peer.inbox)
            .await
            .unwrap()
            .is_empty()
    );

    let now = chrono::DateTime::from_timestamp(q.offered_at.unwrap() + 960, 0).unwrap();
    let snapshot = hgl_ai_build::fleet_health::read(&r.b, now).await.unwrap();
    assert_eq!(snapshot.runs.len(), 1);
    assert_eq!(snapshot.runs[0].host, peer.label);
    assert_eq!(snapshot.runs[0].started_at, q.run.started_at);

    let restart = bus(&r.h).await;
    reoffer::recover(&restart, &settings().coord_seat)
        .await
        .unwrap();
    let moved = request::load(&restart, peer.clone()).await.unwrap();
    let replacement = &moved.queued[0];
    let js = async_nats::jetstream::new(async_nats::connect(&r.h.url).await.unwrap());
    let stream = js.get_stream(hgl_ai_proto::STREAM_NOTES).await.unwrap();
    let published = stream
        .get_raw_message(replacement.seq)
        .await
        .unwrap()
        .time
        .unix_timestamp();
    assert_eq!(replacement.offered_at, Some(published));
    idle_peer(&r, &peer, "third").await;
    reoffer::sweep_at(&restart, &settings().coord_seat, published)
        .await
        .unwrap();
    assert_eq!(
        request::movement(&restart, &q.job.id)
            .await
            .unwrap()
            .unwrap(),
        movement
    );
    r.stop().await;
}

#[tokio::test]
async fn queued_gate_can_use_spare_slots_during_normal_intake() {
    use crate::power::reoffer;
    use hgl_ai_build::request;
    use hgl_ai_proto::build::{WaitingJobs, reply_seat};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let old = super::train::parked_builder(&r).await;
    let _ = building(&r, 7).await;
    let source = request::load(&r.b, old.clone()).await.unwrap();
    let q = &source.queued[0];
    let mut peer = idle_peer(&r, &old, "spare").await;
    peer.slots = 4;
    peer.waiting = Some(WaitingJobs {
        jobs: 1,
        reason: "starting".into(),
    });
    let mut held = q.job.clone();
    held.id = "20261201-120000-cccccc".into();
    held.reply_to = reply_seat(&held.id).unwrap();
    request::send(&r.b, settings().coord_seat, &peer, &held)
        .await
        .unwrap();
    let mut fresh = peer.clone();
    fresh.waiting.as_mut().unwrap().reason = "cleaning up leftover job directories first".into();
    r.b.builder_put(&fresh).await.unwrap();
    assert!(!reoffer::commit(&r.b, &source, q, &peer, 0).await.unwrap());
    fresh = peer.clone();
    fresh.busy = 3;
    r.b.builder_put(&fresh).await.unwrap();
    assert!(!reoffer::commit(&r.b, &source, q, &peer, 0).await.unwrap());
    r.b.builder_put(&peer).await.unwrap();
    assert!(reoffer::commit(&r.b, &source, q, &peer, 0).await.unwrap());
    r.stop().await;
}

#[tokio::test]
async fn queued_shutdown_gate_ages_from_requeue_across_builder_versions() {
    use crate::power::reoffer;
    use hgl_ai_build::{fleet_health, request, store};
    use hgl_ai_proto::build::{BuildStatus, run_key};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let old = idle_holder(&r, &[]).await;
    let _ = building(&r, 7).await;
    let source = request::load(&r.b, old.clone()).await.unwrap();
    let q = &source.queued[0];
    let peer = idle_peer(&r, &old, "spare").await;
    let mut run = q.run.clone();
    run.status = BuildStatus::Running;
    run.started_at = "20200101T120000Z".into();
    store::run_put(&r.b, &run).await.unwrap();
    // A legacy shutdown leaves started_at unchanged, even across rank updates.
    run.status = BuildStatus::Queued;
    run.reason = Some(store::SHUTDOWN_REQUEUE.into());
    store::run_put(&r.b, &run).await.unwrap();
    let at =
        r.b.build_get(&run_key(&run.id))
            .await
            .unwrap()
            .unwrap()
            .created;
    run.queue_position = Some(1);
    store::run_put(&r.b, &run).await.unwrap();
    let now = chrono::DateTime::from_timestamp(at + 60, 0).unwrap();
    let snapshot = fleet_health::read(&r.b, now).await.unwrap();
    assert_eq!(
        snapshot.runs[0].started_at,
        hgl_ai_proto::utc_stamp(chrono::DateTime::from_timestamp(at, 0).unwrap())
    );
    assert!(
        fleet_health::evaluate(
            &Default::default(),
            Duration::from_secs(3600),
            &snapshot,
            now
        )
        .iter()
        .all(|f| !matches!(f, fleet_health::Finding::QueuedBuild { .. }))
    );
    reoffer::sweep_at(&r.b, &settings().coord_seat, at + 360)
        .await
        .unwrap();
    assert_eq!(
        store::run_get(&r.b, &run.id).await.unwrap().unwrap().host,
        peer.label
    );
    assert!(
        !request::owns_delivery(&r.b, &q.job, &old.label, q.seq)
            .await
            .unwrap()
    );
    r.stop().await;
}

async fn dispatch_aged_gate(
    r: &GateRig,
    lane: &hgl_ai_proto::build::BuilderRecord,
) -> (BuildJob, i64) {
    use hgl_ai_build::request;
    let gate = queued_gate_job(r);
    let at =
        r.b.build_get(&hgl_ai_proto::build::recipe_key("demo"))
            .await
            .unwrap()
            .unwrap()
            .created;
    let mut note = request::note(settings().coord_seat, lane, &gate).unwrap();
    note.created_at =
        hgl_ai_proto::utc_stamp(chrono::DateTime::from_timestamp(at - 1200, 0).unwrap());
    r.b.send_with_id(&note, &format!("train-build-{}", gate.id))
        .await
        .unwrap();
    (gate, at)
}

#[tokio::test]
async fn queued_fenced_gate_gets_a_fresh_offer_window() {
    use crate::power::reoffer;
    use hgl_ai_build::{request, store};
    use hgl_ai_proto::build::{BuildStatus, run_key};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let source = idle_holder(&r, &[]).await;
    let peer = idle_peer(&r, &source, "spare").await;
    let (job, _) = dispatch_aged_gate(&r, &source).await;
    let mut run = request::queued(&job, &source);
    run.status = BuildStatus::Running;
    store::run_put(&r.b, &run).await.unwrap();
    run.status = BuildStatus::Queued;
    run.reason = Some("builder step profile fenced: incomplete census".into());
    run.attempt = Some(3);
    run.steps.push(hgl_ai_proto::build::StepSummary::new(
        "test",
        hgl_ai_proto::build::StepStatus::Fail,
    ));
    run.queue_position = Some(1);
    store::run_put(&r.b, &run).await.unwrap();
    let at =
        r.b.build_get(&run_key(&job.id))
            .await
            .unwrap()
            .unwrap()
            .created;
    let sender = settings().coord_seat;
    reoffer::sweep_at(&r.b, &sender, at + 60).await.unwrap();
    assert_eq!(
        store::run_get(&r.b, &job.id).await.unwrap().unwrap().host,
        source.label
    );
    reoffer::sweep_at(&r.b, &sender, at + 360).await.unwrap();
    let moved = store::run_get(&r.b, &job.id).await.unwrap().unwrap();
    assert_eq!(moved.host, peer.label);
    assert_eq!(moved.attempt, Some(4));
    assert!(moved.steps.is_empty());
    assert_eq!(moved.previous_attempts[0].steps[0].name, "test");
    r.stop().await;
}

#[tokio::test]
async fn queued_health_preserves_one_incident_across_history_trimming() {
    use crate::coord::fleet_health::{BusHub, KEY_FLEET_HEALTH, check_now};
    use hgl_ai_build::{request, store};
    use hgl_ai_proto::build::run_key;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let lane = idle_holder(&r, &[]).await;
    let (job, now) = dispatch_aged_gate(&r, &lane).await;
    let s = settings();
    let mut fleet = hgl_ai_config::Fleet::default();
    fleet
        .bridge_hosts
        .insert("fixture".into(), Default::default());
    let hub = BusHub {
        bus: &r.b,
        settings: &s,
        fleet: &fleet,
        turn_timeout: Duration::from_secs(3600),
    };
    let incident = async || {
        let entry = r.b.state_get(KEY_FLEET_HEALTH).await.unwrap().unwrap();
        let ledger: serde_json::Value = serde_json::from_str(&entry.value).unwrap();
        ledger["active"][format!("queued-build:{}", job.id)].clone()
    };
    check_now(&hub, now).await.unwrap();
    let first = incident().await;
    assert!(!first.is_null());
    let mut run = request::queued(&job, &lane);
    for rank in 1..=hgl_ai_bus::BUILD_HISTORY + 1 {
        run.queue_position = Some(rank as u32);
        store::run_put(&r.b, &run).await.unwrap();
    }
    let history = r.b.build_history(&run_key(&job.id)).await.unwrap();
    assert_eq!(history.len(), hgl_ai_bus::BUILD_HISTORY as usize);
    let lower = history[0].created;
    check_now(&hub, lower + 240).await.unwrap();
    assert_eq!(incident().await, first);
    check_now(&hub, lower + 960).await.unwrap();
    assert_eq!(incident().await, first);
    r.stop().await;
}

#[tokio::test]
async fn queued_health_finds_first_intake_after_heartbeat_expiry() {
    use hgl_ai_build::fleet_health::{self, Finding};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let lane = idle_holder(&r, &[]).await;
    let (job, note) = unrecorded_iteration(&r, &lane).await;
    r.b.builder_del(&lane.label).await.unwrap();
    let now = hgl_ai_proto::parse_stamp(&note.created_at).unwrap() + chrono::TimeDelta::minutes(16);
    let snapshot = fleet_health::read(&r.b, now).await.unwrap();
    assert!(snapshot.builders.is_empty());
    assert!(
        matches!(fleet_health::evaluate(&Default::default(), Duration::from_secs(3600), &snapshot, now).as_slice(),
        [Finding::QueuedBuild { build_id, builder, .. }] if build_id == &job.id && builder == &lane.label)
    );
    r.stop().await;
}

#[tokio::test]
async fn queued_health_ignores_terminated_wrong_platform_gate_above_ack_floor() {
    use hgl_ai_build::{
        fleet_health::{self, Finding},
        request,
    };
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let lane = idle_holder(&r, &[]).await;
    let (job, note) = unrecorded_iteration(&r, &lane).await;
    let mut gate = queued_gate_job(&r);
    gate.verdict = Some(if r.name == "linux" { "mac" } else { "linux" }.into());
    let wrong = request::note(settings().coord_seat, &lane, &gate).unwrap();
    r.b.send_with_id(&wrong, &format!("train-build-{}", gate.id))
        .await
        .unwrap();
    let mut inbox = r.b.inbox(&lane.inbox).await.unwrap();
    let held = inbox.fetch(2, Duration::ZERO).await.unwrap();
    held[1].term().await.unwrap();
    assert_eq!(r.b.builder_deliveries(&lane.inbox).await.unwrap().len(), 2);
    let now = hgl_ai_proto::parse_stamp(&note.created_at).unwrap() + chrono::TimeDelta::minutes(16);
    let snapshot = fleet_health::read(&r.b, now).await.unwrap();
    assert!(
        matches!(fleet_health::evaluate(&Default::default(), Duration::from_secs(3600), &snapshot, now).as_slice(),
        [Finding::QueuedBuild { build_id, .. }] if build_id == &job.id)
    );
    r.stop().await;
}

#[tokio::test]
async fn queued_health_requires_a_live_delivery() {
    use hgl_ai_build::{fleet_health, request, store};
    use hgl_ai_proto::build::reply_seat;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let old = idle_holder(&r, &[]).await;
    let _ = building(&r, 7).await;
    let source = request::load(&r.b, old.clone()).await.unwrap();
    let q = &source.queued[0];
    let now = chrono::DateTime::from_timestamp(q.offered_at.unwrap() + 960, 0).unwrap();
    let mut unsent = q.job.clone();
    unsent.id = "20261201-120000-dddddd".into();
    unsent.reply_to = reply_seat(&unsent.id).unwrap();
    let mut queued = request::queued(&unsent, &old);
    queued.started_at.clone_from(&q.run.started_at);
    store::run_put(&r.b, &queued).await.unwrap();
    let mut late = q.run.clone();
    late.started_at = hgl_ai_proto::utc_stamp(now);
    store::run_put(&r.b, &late).await.unwrap();
    // A live inbox can outlast its heartbeat, and a summary can outlast both.
    r.b.builder_del(&old.label).await.unwrap();
    let snapshot = fleet_health::read(&r.b, now).await.unwrap();
    assert_eq!(snapshot.runs.len(), 1);
    assert_eq!(snapshot.runs[0].id, q.job.id);
    assert!(
        matches!(fleet_health::evaluate(&Default::default(), Duration::from_secs(3600), &snapshot, now).as_slice(),
        [fleet_health::Finding::QueuedBuild { build_id, .. }] if build_id == &q.job.id)
    );
    let js = async_nats::jetstream::new(async_nats::connect(&r.h.url).await.unwrap());
    let stream = js.get_stream(hgl_ai_proto::STREAM_NOTES).await.unwrap();
    assert!(stream.delete_message(q.seq).await.unwrap());
    assert!(fleet_health::read(&r.b, now).await.unwrap().runs.is_empty());
    r.stop().await;
}

// Halt a health scan on either side of its first run read. The writer
// commits while the reader is stopped, with no dependence on scheduler timing.
async fn health_during_move(cut: &str, publish: bool) {
    use crate::power::reoffer;
    use hgl_ai_build::{fleet_health, request, store};
    use hgl_ai_proto::build::run_key;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let old = super::train::parked_builder(&r).await;
    let _ = building(&r, 7).await;
    let first = request::load(&r.b, old.clone()).await.unwrap();
    store::run_put(&r.b, &first.queued[0].run).await.unwrap();
    let source = request::load(&r.b, old.clone()).await.unwrap();
    let q = &source.queued[0];
    let mut peer = idle_peer(&r, &old, "spare").await;
    peer.busy = 0;
    r.b.builder_put(&peer).await.unwrap();
    let now = chrono::DateTime::from_timestamp(q.offered_at.unwrap() + 960, 0).unwrap();
    let reader = bus(&r.h).await;
    let pause = reader.pause_write_fixture(&format!("{cut}:{}", run_key(&q.job.id)), 0);
    let (snapshot, ()) = tokio::join!(fleet_health::read(&reader, now), async {
        pause.wait().await;
        assert!(reoffer::commit(&r.b, &source, q, &peer, 0).await.unwrap());
        if publish {
            reoffer::recover(&r.b, &settings().coord_seat)
                .await
                .unwrap();
        }
        pause.wait().await;
    });
    let snapshot = snapshot.unwrap();
    assert_eq!(snapshot.runs.len(), 1);
    assert!(matches!(
        fleet_health::evaluate(&Default::default(), Duration::from_secs(3600), &snapshot, now).as_slice(),
        [fleet_health::Finding::QueuedBuild { builder, build_id, elapsed_secs: 960 }]
        if builder == &peer.label && build_id == &q.job.id
    ));
    r.stop().await;
}

#[tokio::test]
async fn queued_health_follows_a_move_committed_after_the_run_read() {
    health_during_move("after-read", true).await;
}

#[tokio::test]
async fn queued_health_finds_a_new_cursor_with_publication_pending() {
    health_during_move("before-read", false).await;
}

#[tokio::test]
async fn queued_health_does_not_pair_a_claimed_delivery_with_an_old_run() {
    use hgl_ai_build::{fleet_health, request, store};
    use hgl_ai_proto::build::{BuildStatus, run_key};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let old = idle_holder(&r, &[]).await;
    let _ = building(&r, 7).await;
    let source = request::load(&r.b, old).await.unwrap();
    let q = &source.queued[0];
    store::run_put(&r.b, &q.run).await.unwrap();
    let key = run_key(&q.job.id);
    let revision = r.b.build_revision(&key).await.unwrap();
    let now = chrono::DateTime::from_timestamp(q.offered_at.unwrap() + 960, 0).unwrap();
    let reader = bus(&r.h).await;
    let pause = reader.pause_write_fixture(&format!("after-read:{key}"), 0);
    let (snapshot, ()) = tokio::join!(fleet_health::read(&reader, now), async {
        pause.wait().await;
        let mut running = q.run.clone();
        running.status = BuildStatus::Running;
        running.started_at = hgl_ai_proto::utc_stamp(now);
        store::claim_running(&r.b, &running, revision, q.seq)
            .await
            .unwrap();
        pause.wait().await;
    });
    let snapshot = snapshot.unwrap();
    assert_eq!(snapshot.runs.len(), 1);
    assert_eq!(snapshot.runs[0].status, BuildStatus::Running);
    assert!(
        fleet_health::evaluate(
            &Default::default(),
            Duration::from_secs(3600),
            &snapshot,
            now
        )
        .is_empty()
    );
    r.stop().await;
}

#[tokio::test]
async fn queued_health_retry_sees_a_rollback_after_reading_running() {
    use hgl_ai_build::{fleet_health, request, store};
    use hgl_ai_proto::build::{BuildStatus, run_key};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let old = idle_holder(&r, &[]).await;
    let _ = building(&r, 7).await;
    let source = request::load(&r.b, old).await.unwrap();
    let q = &source.queued[0];
    store::run_put(&r.b, &q.run).await.unwrap();
    let key = run_key(&q.job.id);
    let revision = r.b.build_revision(&key).await.unwrap();
    let now = chrono::DateTime::from_timestamp(q.offered_at.unwrap() + 960, 0).unwrap();
    let reader = bus(&r.h).await;
    let target = format!("after-read:{key}");
    let first = reader.pause_write_fixture(&target, 0);
    let (snapshot, ()) = tokio::join!(fleet_health::read(&reader, now), async {
        first.wait().await;
        let mut running = q.run.clone();
        running.status = BuildStatus::Running;
        running.started_at = hgl_ai_proto::utc_stamp(now);
        let claimed = store::claim_running(&r.b, &running, revision, q.seq)
            .await
            .unwrap();
        // Skip the ownership lookup in the first inbox scan. Stop when
        // the retry has read the provisional Running revision.
        let retry = reader.pause_write_fixture(&target, 1);
        first.wait().await;
        retry.wait().await;
        store::rollback_claim(&r.b, &q.run, claimed, q.seq)
            .await
            .unwrap();
        let restored = r.b.build_get(&key).await.unwrap().unwrap();
        let row: serde_json::Value = serde_json::from_slice(&restored.value).unwrap();
        assert_eq!(row["stop_delivery"], q.seq);
        assert_eq!(row["rolled_back_claim"], claimed);
        retry.wait().await;
    });
    let snapshot = snapshot.unwrap();
    let findings = fleet_health::evaluate(
        &Default::default(),
        Duration::from_secs(3600),
        &snapshot,
        now,
    );
    assert!(
        matches!(findings.as_slice(),
        [fleet_health::Finding::QueuedBuild { build_id, elapsed_secs: 960, .. }]
        if build_id == &q.job.id),
        "{findings:?}"
    );
    r.stop().await;
}

#[tokio::test]
async fn queued_health_keeps_an_incident_if_a_claim_rolls_back_during_another_confirmation() {
    use crate::coord::fleet_health::{BusHub, check_now};
    use hgl_ai_build::{request, store};
    use hgl_ai_proto::build::{BuildStatus, run_key};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let lane = idle_holder(&r, &[]).await;
    unrecorded_iteration(&r, &lane).await;
    unrecorded_iteration(&r, &lane).await;
    let source = request::load(&r.b, lane).await.unwrap();
    let [a, b] = source.queued.as_slice() else {
        panic!("expected two jobs")
    };
    store::run_put(&r.b, &a.run).await.unwrap();
    store::run_put(&r.b, &b.run).await.unwrap();
    let now = a.offered_at.unwrap() + 960;
    let reader = bus(&r.h).await;
    let s = settings();
    let mut fleet = hgl_ai_config::Fleet::default();
    fleet
        .bridge_hosts
        .insert("fixture".into(), Default::default());
    let hub = BusHub {
        bus: &reader,
        settings: &s,
        fleet: &fleet,
        turn_timeout: Duration::from_secs(3600),
    };
    let pages = async || {
        r.b.read_page(std::slice::from_ref(&s.controller), 1, 50)
            .await
            .unwrap()
            .0
            .iter()
            .filter(|n| n.note.body.contains(&a.job.id))
            .count()
    };
    check_now(&hub, now).await.unwrap();
    assert_eq!(pages().await, 1);

    // Both queued summaries have been read when B's ownership is checked.
    // Claim both so the retry confirms them in build ID order, A then B.
    let key = run_key(&b.job.id);
    let first = reader.pause_write_fixture(&format!("after-read:{key}"), 1);
    let claim = async |q: &request::Queued| {
        let mut running = q.run.clone();
        running.status = BuildStatus::Running;
        let rev = r.b.build_revision(&run_key(&running.id)).await.unwrap();
        store::claim_running(&r.b, &running, rev, q.seq)
            .await
            .unwrap()
    };
    let (result, ()) = tokio::join!(check_now(&hub, now + 1), async {
        first.wait().await;
        let claimed = claim(a).await;
        claim(b).await;
        // Skip B's retry read. A has been confirmed by B's next read.
        let second = reader.pause_write_fixture(&format!("before-read:{key}"), 1);
        first.wait().await;
        second.wait().await;
        store::rollback_claim(&r.b, &a.run, claimed, a.seq)
            .await
            .unwrap();
        second.wait().await;
    });
    result.unwrap();
    check_now(&hub, now + 2).await.unwrap();
    assert_eq!(
        pages().await,
        1,
        "A never started, so its wait is continuous"
    );
    store::cancel_queued(&r.b, &a.job.id).await.unwrap();
    check_now(&hub, now + 3).await.unwrap();
    let ledger = reader
        .state_get(crate::coord::fleet_health::KEY_FLEET_HEALTH)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !ledger.value.contains(&a.job.id),
        "cancellation clears the incident"
    );
    r.stop().await;
}

#[tokio::test]
async fn queued_health_finds_a_first_record_move_after_source_ack() {
    use crate::power::reoffer;
    use hgl_ai_build::{fleet_health, request, store};
    use hgl_ai_proto::build::run_key;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let old = super::train::parked_builder(&r).await;
    let mut peer = idle_peer(&r, &old, "spare").await;
    peer.busy = 0;
    r.b.builder_put(&peer).await.unwrap();
    let (job, _) = unrecorded_iteration(&r, &old).await;
    let source = request::load(&r.b, old.clone()).await.unwrap();
    let q = &source.queued[0];
    assert_eq!(q.revision, 0);
    let mut inbox = r.b.inbox(&old.inbox).await.unwrap();
    let delivery = inbox.fetch(1, Duration::ZERO).await.unwrap().pop().unwrap();
    assert_eq!(delivery.seq, q.seq);
    let now = chrono::DateTime::from_timestamp(q.offered_at.unwrap() + 960, 0).unwrap();

    // Reading an unrelated record places the cut after key enumeration
    // and before the first inbox scan. Neither inbox will have the job.
    let mut other = q.run.clone();
    other.id = "20261201-120000-aabbcc".into();
    store::run_put(&r.b, &other).await.unwrap();
    let reader = bus(&r.h).await;
    let pause = reader.pause_write_fixture(&format!("after-read:{}", run_key(&other.id)), 0);
    let (snapshot, ()) = tokio::join!(fleet_health::read(&reader, now), async {
        pause.wait().await;
        assert!(reoffer::commit(&r.b, &source, q, &peer, 0).await.unwrap());
        delivery.ack().await.unwrap();
        assert!(r.b.builder_deliveries(&old.inbox).await.unwrap().is_empty());
        assert!(
            r.b.builder_deliveries(&peer.inbox)
                .await
                .unwrap()
                .is_empty()
        );
        pause.wait().await;
    });
    let snapshot = snapshot.unwrap();
    let findings = fleet_health::evaluate(
        &Default::default(),
        Duration::from_secs(3600),
        &snapshot,
        now,
    );
    assert!(
        matches!(findings.as_slice(),
        [fleet_health::Finding::QueuedBuild { builder, build_id, elapsed_secs: 960 }]
        if builder == &peer.label && build_id == &job.id),
        "{findings:?}"
    );
    r.stop().await;
}

/// A real destination lane and a full source. Restart with the source's
/// delivery still outstanding, after winning the run CAS and before dispatch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_gate_reoffer_resumes_and_produces_one_terminal_receipt() {
    use crate::{builds::VerdictState, power::reoffer};
    use hgl_ai_build::{request, store};
    let Some(r) = GateRig::start(true).await else {
        return;
    };
    let b = &r.b;
    let sender = settings().coord_seat;
    let key = hgl_ai_build::service::gate_key("lab1");
    b.state_put(&key, "drain").await.unwrap();
    let old = super::train::parked_builder(&r).await;
    let asks = controller_builds();
    assert!(matches!(r.state(Some(&asks), &r.head, &r.m1).await,
        VerdictState::Building(why) if why.contains("of parked")));
    let source = request::load(b, old.clone()).await.unwrap();
    let q = &source.queued[0];
    assert!(q.automatic);
    let job = &q.job;
    b.state_put(&key, "").await.unwrap();
    let peer = b
        .builders()
        .await
        .unwrap()
        .into_iter()
        .find(|l| l.label == "lab1")
        .unwrap();
    assert!(reoffer::commit(b, &source, q, &peer, 0).await.unwrap());
    assert!(
        b.state_get(&request::move_key(&job.id))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !request::owns_delivery(b, job, &old.label, q.seq)
            .await
            .unwrap()
    );
    let mut running = q.run.clone();
    running.status = hgl_ai_proto::build::BuildStatus::Running;
    assert!(matches!(
        store::run_update(b, &running, q.revision).await,
        Err(store::StoreError::Bus(
            hgl_ai_bus::BusError::Conflict { .. }
        ))
    ));
    let restart = bus(&r.h).await;
    reoffer::recover(&restart, &sender).await.unwrap();
    reoffer::sweep(&restart, &sender).await.unwrap();
    let (reply, msg) = b
        .next_build_reply(&job.reply_to, 0, Duration::from_secs(60))
        .await
        .unwrap()
        .expect("terminal receipt");
    assert!(matches!(
        store::resolve_receipt(b, &reply, msg.as_deref(), Some(&job.id))
            .await
            .unwrap(),
        store::ReceiptCheck::Valid(_)
    ));
    let run = store::run_get(b, &job.id).await.unwrap().unwrap();
    assert_eq!(run.host, peer.label);
    assert_eq!(
        run.placement().as_deref(),
        Some("re-offered from parked for free capacity")
    );
    assert_eq!(run.requester.as_deref(), Some(job.requester.as_str()));
    assert_eq!(
        run.status,
        hgl_ai_proto::build::BuildStatus::Pass,
        "{run:?}"
    );
    assert!(matches!(
        r.state(Some(&asks), &r.head, &r.m1).await,
        VerdictState::Pass(_)
    ));
    let sent = b
        .read_notes(&[peer.inbox], 1, 8, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        serde_json::from_str::<BuildJob>(&sent[0].note.body).unwrap(),
        *job
    );
    assert!(
        b.next_build_reply(&job.reply_to, reply.seq, Duration::ZERO)
            .await
            .unwrap()
            .is_none()
    );
    r.stop().await;
}

#[tokio::test]
async fn queued_reoffer_respects_drain_last_slot_pins_and_a_concurrent_claim() {
    use crate::power::reoffer;
    use hgl_ai_build::{request, store};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let b = &r.b;
    let old = super::train::parked_builder(&r).await;
    let _ = building(&r, 7).await;
    let source = request::load(b, old.clone()).await.unwrap();
    let q = &source.queued[0];
    let mut peer = idle_peer(&r, &old, "spare").await;
    peer.busy = 0;
    b.builder_put(&peer).await.unwrap();
    let key = hgl_ai_build::service::gate_key(&peer.label);
    b.state_put(&key, "drain").await.unwrap();
    assert!(!reoffer::commit(b, &source, q, &peer, 0).await.unwrap());
    b.state_put(&key, "").await.unwrap();
    let mut pinned = q.job.clone();
    pinned.id = hgl_ai_proto::build::new_build_id();
    pinned.reply_to = hgl_ai_proto::build::reply_seat(&pinned.id).unwrap();
    request::send(b, settings().coord_seat.clone(), &peer, &pinned)
        .await
        .unwrap();
    assert!(!reoffer::commit(b, &source, q, &peer, 0).await.unwrap());
    let lanes = b.builders().await.unwrap();
    assert_eq!(
        request::queue_depth(b, &lanes).await.unwrap()[&old.platform],
        2
    );
    // Visibility is independent of eligibility for placement. One job
    // has a recorded rank and the pinned one is still in the inbox.
    let mut hidden = [old.clone(), peer.clone()];
    hidden[0].state = "retired".into();
    hidden[1].state = "comparison".into();
    assert_eq!(
        request::queue_depth(b, &hidden).await.unwrap()[&old.platform],
        2
    );
    hidden[1].power = hgl_ai_proto::Power::Sleeping {
        since: 1,
        grace_until: 2,
    };
    assert_eq!(
        request::queue_depth(b, &hidden).await.unwrap()[&old.platform],
        2
    );
    store::run_put(b, &request::queued(&pinned, &peer))
        .await
        .unwrap();
    let mut running = q.run.clone();
    running.status = hgl_ai_proto::build::BuildStatus::Running;
    store::run_update(b, &running, q.revision).await.unwrap();
    let mut other = idle_peer(&r, &old, "other").await;
    other.busy = 0;
    b.builder_put(&other).await.unwrap();
    assert!(!reoffer::commit(b, &source, q, &other, 0).await.unwrap());
    reoffer::sweep(b, &settings().coord_seat).await.unwrap();
    assert_eq!(
        store::run_get(b, &q.job.id).await.unwrap().unwrap().host,
        old.label
    );
    assert_eq!(
        store::run_get(b, &pinned.id).await.unwrap().unwrap().host,
        peer.label
    );
    assert!(
        b.read_notes(&[other.inbox], 1, 8, Duration::ZERO)
            .await
            .unwrap()
            .is_empty()
    );
    r.stop().await;
}

async fn unrecorded_iteration(
    r: &GateRig,
    first: &hgl_ai_proto::build::BuilderRecord,
) -> (BuildJob, Note) {
    use hgl_ai_build::request;
    use hgl_ai_proto::build::{new_build_id, reply_seat};
    let id = new_build_id();
    let job = BuildJob {
        v: 1,
        id: id.clone(),
        repo: "demo".into(),
        issue: 7,
        requester: "w1".into(),
        notify: Some(Seat::new("w1").unwrap()),
        reply_to: reply_seat(&id).unwrap(),
        head: r.head.clone(),
        base: None,
        verdict: None,
        worktree: false,
        measurement: false,
        worktree_trigger: None,
        source: None,
        train_base: vec![],
        at_ready: false,
        full: false,
        cold: false,
        keep_going: true,
        recipe_rev: Some(r.rev().await),
        steps: Some(vec!["check".into()]),
    };
    let note = request::note(settings().coord_seat, first, &job).unwrap();
    r.b.send_with_id(&note, &format!("auto-build-{id}"))
        .await
        .unwrap();
    (job, note)
}

#[tokio::test]
async fn queued_reoffer_moves_an_unrecorded_iteration_and_recovers_a_late_drain() {
    use crate::power::reoffer;
    use hgl_ai_build::{request, store};
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let b = &r.b;
    let sender = settings().coord_seat;
    let mut first = super::train::parked_builder(&r).await;
    let mut peer = idle_peer(&r, &first, "spare").await;
    peer.busy = 0;
    b.builder_put(&peer).await.unwrap();
    let (job, note) = unrecorded_iteration(&r, &first).await;
    let id = job.id.clone();
    let source = request::load(b, first.clone()).await.unwrap();
    let q = &source.queued[0];
    assert_eq!(q.revision, 0);
    assert!(reoffer::commit(b, &source, q, &peer, 0).await.unwrap());
    // Simulate stream expiry between the CAS and restart without waiting
    // for retention. Neither inbox now has the job, but the run counts.
    let js = async_nats::jetstream::new(async_nats::connect(&r.h.url).await.unwrap());
    let stream = js.get_stream(hgl_ai_proto::STREAM_NOTES).await.unwrap();
    assert!(stream.delete_message(q.seq).await.unwrap());
    assert_eq!(
        request::queue_depth(b, &b.builders().await.unwrap())
            .await
            .unwrap()[&first.platform],
        1
    );
    b.state_put(&hgl_ai_build::service::gate_key(&peer.label), "drain")
        .await
        .unwrap();
    first.busy = 0;
    b.builder_put(&first).await.unwrap();
    let restart = bus(&r.h).await;
    reoffer::sweep(&restart, &sender).await.unwrap();
    assert!(b.state_get("reoffer.pending").await.unwrap().is_none());
    let delivery = b
        .retained_note(Some(&peer.inbox), q.seq, &format!("reoffer-{id}-{}", q.seq))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(delivery.note.created_at, note.created_at);
    let run = store::run_get(b, &id).await.unwrap().unwrap();
    assert_eq!(run.host, first.label);
    assert_eq!(run.reoffered_from.as_ref(), Some(&peer.label));
    assert_eq!(run.recipe_rev, job.recipe_rev);
    let returned = request::load(b, first.clone()).await.unwrap();
    assert_eq!(returned.queued.len(), 1);
    let latest = &returned.queued[0];
    assert!(latest.seq > q.seq);
    assert_eq!(latest.job, job);
    assert!(
        !request::owns_delivery(b, &job, &first.label, q.seq)
            .await
            .unwrap()
    );
    assert!(
        request::owns_delivery(b, &job, &first.label, latest.seq)
            .await
            .unwrap()
    );
    assert_eq!(
        request::queue_depth(b, &b.builders().await.unwrap())
            .await
            .unwrap()[&first.platform],
        1
    );
    // Cancellation after a subsequent move must preserve its fence until
    // the replacement receives the job and can answer the cancellation.
    b.state_put(&hgl_ai_build::service::gate_key(&first.label), "drain")
        .await
        .unwrap();
    b.state_put(&hgl_ai_build::service::gate_key(&peer.label), "")
        .await
        .unwrap();
    let mut draining = returned;
    draining.lane.state = "draining".into();
    let latest = &draining.queued[0];
    assert!(
        reoffer::commit(b, &draining, latest, &peer, 0)
            .await
            .unwrap()
    );
    store::cancel_queued(b, &id).await.unwrap();
    assert!(
        !request::owns_delivery(b, &job, &first.label, latest.seq)
            .await
            .unwrap()
    );
    reoffer::recover(&restart, &sender).await.unwrap();
    let cancelled = store::run_get(b, &id).await.unwrap().unwrap();
    assert_eq!(cancelled.reason.as_deref(), Some(store::CANCELLED));
    assert_eq!(cancelled.host, peer.label);
    assert_eq!(
        b.read_notes(&[peer.inbox], latest.seq + 1, 8, Duration::ZERO)
            .await
            .unwrap()
            .len(),
        1
    );
    r.stop().await;
}
