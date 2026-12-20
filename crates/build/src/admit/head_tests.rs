//! A pull request head shared by author and gate jobs (hgl-ai#2354), through the public
//! admission entry points on a scripted hub and paused Tokio time: no wall clock, no
//! sleep. A test that needs a leader to end waits for the follower's attachment event.

use std::collections::BTreeMap;

use hgl_ai_proto::build::{
    BuildStatus, ReuseKind, StepSelection, StepStatus, StepSummary, TriggerSkip, VerdictValue,
    VerdictWord,
};

use super::tests::{Fake, job, summary};
use super::*;

const HEAD: &str = "1111111111111111111111111111111111111111";
const BASE: &str = "2222222222222222222222222222222222222222";
const TREE: &str = "3333333333333333333333333333333333333333";
const PLAN: [&str; 4] = ["fmt", "test", "integration", "package"];

const POLICY: Policy = Policy {
    dedupe: true,
    reuse_pass: Some(Duration::from_secs(4 * 3600)),
};

fn lane(label: &str, platform: &str) -> LaneFacts {
    LaneFacts {
        label: label.into(),
        sdks: BTreeMap::new(),
        sdk_commits: BTreeMap::new(),
        platform: platform.into(),
        arch: "x86_64".into(),
        executor: "local".into(),
        image_digest: None,
        toolchains: [("rustc".to_string(), "1.92.0".to_string())].into(),
    }
}

/// An author job of the head (`build run --issue`), as a seat sends it.
fn author(id: &str) -> BuildJob {
    job(id)
}

/// The gate job of pull request 70 on `BASE`, as the gate sends it.
fn gate(id: &str) -> BuildJob {
    BuildJob {
        verdict: Some("linux".into()),
        base: Some(BASE.into()),
        issue: 70,
        requester: "hub, ahead".into(),
        ..job(id)
    }
}

fn author_identity(j: &BuildJob) -> Identity {
    Identity::of(j, 5, &PLAN, &lane("lab1", "linux")).unwrap()
}

fn gate_identity(j: &BuildJob) -> Identity {
    Identity::gate(j, 5, &PLAN, &lane("lab1", "linux")).unwrap()
}

/// B1 -> B2 -> H. A pass for H against B1 cannot answer the gate after B2
/// lowers the allowed counts, even though both merges fast-forward to H.
#[test]
fn stacked_layer_gates_never_join_a_base_free_head_record() {
    use hgl_ai_proto::build::Platform;
    let recipe = crate::Recipe::parse(
        r#"
        repo = "demo"
        [[step]]
        name = "fmt"
        run = "true"
        [[step]]
        name = "guard"
        run = "true"
        env = { HGL_AI_REQUIRES_BASE = "1" }
        "#,
    )
    .unwrap();
    let first = gate("first");
    let mut stacked = gate("stacked");
    stacked.base = Some("4".repeat(40));
    assert_eq!(gate_identity(&first), gate_identity(&stacked));
    for platform in [Platform::Windows, Platform::Linux, Platform::Macos] {
        for job in [&first, &stacked, &author("author")] {
            assert!(admission_plan(job, &recipe, platform).is_none());
        }
        let mut pinned = author("pinned");
        pinned.base = first.base.clone();
        assert!(admission_plan(&pinned, &recipe, platform).is_some());
        let mut lint = author("lint");
        lint.steps = Some(vec!["fmt".into()]);
        assert!(admission_plan(&lint, &recipe, platform).is_some());
    }
}

fn me(id: &str, gate: bool) -> Me {
    Me {
        handover: None,
        has_slot: true,
        gate,
        delivery: None,
        fresh: false,
        bound: None,
        id: id.into(),
        label: "lab1".into(),
        budget: Duration::from_secs(3600),
    }
}

fn step(name: &str, status: StepStatus, selection: Option<StepSelection>) -> StepSummary {
    StepSummary {
        selection,
        ..StepSummary::new(name, status)
    }
}

/// The trigger leaves `package` out of every pull request build.
fn package() -> StepSummary {
    StepSummary {
        trigger_skip: Some(TriggerSkip::MainReleaseOnly),
        ..StepSummary::new("package", StepStatus::Skipped)
    }
}

/// An author pass: no base, so every path-filtered step ran in full (`unavailable`).
fn author_pass(id: &str, at: DateTime<Utc>) -> Summary {
    let mut s = summary(id, "lab1", BuildStatus::Pass, at);
    s.tree = Some(TREE.into());
    s.total_steps = Some(4);
    s.steps = vec![
        step("fmt", StepStatus::Pass, None),
        step("test", StepStatus::Pass, Some(StepSelection::Unavailable)),
        step(
            "integration",
            StepStatus::Pass,
            Some(StepSelection::Unavailable),
        ),
        package(),
    ];
    s
}

/// A gate result on `BASE`: the checkout is the head itself, its steps chosen by path.
fn gate_result(id: &str, at: DateTime<Utc>, integration: StepSelection) -> Summary {
    let mut s = author_pass(id, at);
    s.base = Some(BASE.into());
    s.base_sha = Some(BASE.into());
    s.issue = Some(70);
    s.steps[1].selection = Some(StepSelection::Matched);
    s.steps[2] = if integration == StepSelection::Unrelated {
        step("integration", StepStatus::Skipped, Some(integration))
    } else {
        step("integration", StepStatus::Pass, Some(integration))
    };
    s
}

/// What a gate's prepared checkout shows: `HEAD` and its tree, whether `BASE` is its
/// ancestor, the status and the index's tree.
struct Checkout {
    head: &'static str,
    ancestor: bool,
    status: &'static str,
    index: &'static str,
    /// `git submodule status --recursive`.
    modules: &'static str,
}

impl Checkout {
    fn fast_forward() -> Checkout {
        Checkout {
            head: HEAD,
            ancestor: true,
            status: "",
            index: TREE,
            modules: " 4444444444444444444444444444444444444444 vendor/lib (heads/main)\n",
        }
    }

    fn tree(&self, prepared_base: Option<&str>) -> Option<String> {
        fast_forward_tree(HEAD, BASE, prepared_base, |args| {
            Some(match args {
                [.., "show", _, _, _, "HEAD", "--"] => (true, format!("{} {TREE}\n", self.head)),
                [.., "merge-base", "--is-ancestor", b, h] => {
                    assert_eq!((*b, *h), (BASE, HEAD));
                    (self.ancestor, String::new())
                }
                [.., "submodule", "status", "--recursive"] => (true, self.modules.to_string()),
                [.., "status", _, _, _] => (true, self.status.to_string()),
                [.., "write-tree"] => (true, format!("{}\n", self.index)),
                other => panic!("unexpected git {other:?}"),
            })
        })
    }
}

/// The gate's running summary, as the builder has it after its checkout.
fn gate_own(j: &BuildJob, at: DateTime<Utc>) -> Summary {
    let mut s = summary(&j.id, "lab1", BuildStatus::Running, at);
    s.base = j.base.clone();
    s.issue = Some(j.issue);
    s.requester = Some(j.requester.clone());
    s.ended_at = None;
    s.steps.clear();
    s
}

/// Run `job` to its end. Once a job follows a leader, `ends` ends that leader and `job`
/// then finishes. A job that never follows ends without `ends`: the test's assertions
/// fail rather than wait for an event that never comes.
async fn race<T, E>(
    job: impl std::future::Future<Output = T>,
    ends: impl std::future::Future<Output = E>,
) -> (T, Option<E>) {
    tokio::pin!(job);
    tokio::select! {
        biased;
        r = &mut job => (r, None),
        e = ends => (job.await, Some(e)),
    }
}

#[test]
fn an_author_job_and_a_fast_forward_gate_share_the_heads_identity() {
    let facts = lane("lab1", "linux");
    let head = author_identity(&author("a"));
    // Neither the pull request, the base, the requester nor the verdict name is in it.
    assert_eq!(head, gate_identity(&gate("g")));
    let mut other_pr = gate("g2");
    other_pr.issue = 71;
    other_pr.base = Some("4".repeat(40));
    other_pr.verdict = Some("linux-x".into());
    assert_eq!(head, gate_identity(&other_pr));

    // Mismatches: recipe revision, step plan, platform, lane, head, cold.
    let g = gate("g");
    let differ = [
        Identity::gate(&g, 6, &PLAN, &facts),
        Identity::gate(&g, 5, &PLAN[..2], &facts),
        Identity::gate(&g, 5, &PLAN, &lane("lab1", "macos")),
        Identity::gate(&g, 5, &PLAN, &lane("lab2", "linux")),
        Identity::gate(
            &BuildJob {
                head: "5".repeat(40),
                ..gate("g")
            },
            5,
            &PLAN,
            &facts,
        ),
        Identity::gate(
            &BuildJob {
                cold: true,
                ..gate("g")
            },
            5,
            &PLAN,
            &facts,
        ),
    ];
    for other in differ {
        assert_ne!(other.unwrap().key(), head.key());
    }

    // Gates that never take the head's identity.
    let refused = [
        BuildJob {
            full: true,
            ..gate("g")
        },
        BuildJob {
            train_base: vec!["6".repeat(40)],
            ..gate("g")
        },
        BuildJob {
            steps: Some(vec!["test".into()]),
            ..gate("g")
        },
        BuildJob {
            recipe_rev: Some(5),
            ..gate("g")
        },
        BuildJob {
            base: None,
            ..gate("g")
        },
        BuildJob {
            base: Some("main".into()),
            ..gate("g")
        },
        BuildJob {
            measurement: true,
            ..gate("g")
        },
        author("a"),
    ];
    for j in refused {
        assert_eq!(Identity::gate(&j, 5, &PLAN, &facts), None, "{j:?}");
    }

    // Author jobs that are not a plain run of the head keep an identity of their own.
    let own = [
        BuildJob {
            base: Some(BASE.into()),
            ..author("a")
        },
        BuildJob {
            keep_going: true,
            ..author("a")
        },
        BuildJob {
            steps: Some(PLAN.map(String::from).to_vec()),
            ..author("a")
        },
        BuildJob {
            issue: 0,
            ..author("a")
        },
    ];
    for j in own {
        let id = Identity::of(&j, 5, &PLAN, &facts).unwrap();
        assert_ne!(id.key(), head.key(), "{j:?}");
    }
}

#[test]
fn only_a_fast_forward_checkout_of_the_head_proves_the_gates_tree() {
    assert_eq!(
        Checkout::fast_forward().tree(Some(BASE)).as_deref(),
        Some(TREE)
    );
    // A merge commit: the base is not in the head, so the tree that lands differs.
    let merged = Checkout {
        head: "7777777777777777777777777777777777777777",
        ..Checkout::fast_forward()
    };
    assert_eq!(merged.tree(Some(BASE)), None);
    let unrelated = Checkout {
        ancestor: false,
        ..Checkout::fast_forward()
    };
    assert_eq!(unrelated.tree(Some(BASE)), None);
    let dirty = Checkout {
        status: " M src/lib.rs\n",
        ..Checkout::fast_forward()
    };
    assert_eq!(dirty.tree(Some(BASE)), None);
    let index = Checkout {
        index: "8888888888888888888888888888888888888888",
        ..Checkout::fast_forward()
    };
    assert_eq!(index.tree(Some(BASE)), None);
    // A submodule the checkout skipped (update=none) or left at another commit.
    for modules in [
        "-4444444444444444444444444444444444444444 vendor/lib\n",
        "+5555555555555555555555555555555555555555 vendor/lib (heads/main)\n",
    ] {
        let skipped = Checkout {
            modules,
            ..Checkout::fast_forward()
        };
        assert_eq!(skipped.tree(Some(BASE)), None, "{modules}");
    }
    // Prepared on another base, or on none.
    let f = Checkout::fast_forward();
    assert_eq!(f.tree(Some(&"9".repeat(40))), None);
    assert_eq!(f.tree(None), None);
    // Git that cannot answer shows nothing.
    assert_eq!(fast_forward_tree(HEAD, BASE, Some(BASE), |_| None), None);
}

/// Author first, then the gate admitted while the author build runs (a Ready race): the
/// gate attaches and answers from the author's pass with its own base and tree. One
/// execution, one durable leader id, and a verdict that judges the gate's own pair.
#[tokio::test(start_paused = true)]
async fn a_gate_attaches_to_the_running_author_build_of_its_head() {
    let hub = Fake::new();
    let (a, g) = (author("a"), gate("g"));
    let key = author_identity(&a).key();
    let led = admit(
        &mut hub.clone(),
        &me("a", false),
        &author_identity(&a),
        &POLICY,
        None,
        || false,
    )
    .await
    .unwrap();
    assert_eq!(led, Some(Outcome::Run(Some(key.clone()))));
    let follower = {
        let mut hub = hub.clone();
        let id = gate_identity(&g);
        async move { admit(&mut hub, &me("g", true), &id, &POLICY, None, || false).await }
    };
    let ends = {
        let mut hub = hub.clone();
        let key = key.clone();
        async move {
            hub.a_job_follows().await;
            let s = author_pass("a", hub.now());
            conclude(&mut hub, &key, &s).await.unwrap();
        }
    };
    let (answered, _) = race(follower, ends).await;
    let Some(Outcome::Answer(leader, ReuseKind::Attached)) = answered.unwrap() else {
        panic!("the gate attaches");
    };
    assert_eq!(hub.record(&key).unwrap().leader, "a");

    let tree = Checkout::fast_forward().tree(Some(BASE)).unwrap();
    let own = gate_own(&g, hub.now());
    let s = gate_answer(
        own,
        &leader,
        ReuseKind::Attached,
        hub.now(),
        Some(BASE.into()),
        &tree,
    )
    .unwrap();
    assert_eq!(s.id, "g");
    assert_eq!(s.reused.as_ref().unwrap().from, "a");
    let v = VerdictValue::of(&s).unwrap();
    assert_eq!(v.word, VerdictWord::Pass);
    assert_eq!((v.head.as_str(), v.main.as_str()), (HEAD, BASE));
    assert_eq!(v.tree.as_deref(), Some(TREE));
    assert_eq!(v.id.as_deref(), Some("g"));
    // An answer is no execution: it never ends a record (BUILD-26).
    assert!(s.reused.is_some());
}

/// Gate first, then the author: the author attaches, and takes the gate's pass only when
/// the gate ran every step. A pass chosen by path leaves the author to run its own.
#[tokio::test(start_paused = true)]
async fn an_author_takes_a_running_gates_pass_only_when_it_ran_every_step() {
    for (integration, covers) in [
        (StepSelection::Matched, true),
        (StepSelection::Unnamed, true),
        (StepSelection::Unrelated, false),
    ] {
        let hub = Fake::new();
        let (a, g) = (author("a"), gate("g"));
        let key = gate_identity(&g).key();
        let led = admit(
            &mut hub.clone(),
            &me("g", true),
            &gate_identity(&g),
            &POLICY,
            None,
            || false,
        )
        .await
        .unwrap();
        assert_eq!(led, Some(Outcome::Run(Some(key.clone()))));
        let follower = {
            let mut hub = hub.clone();
            let id = author_identity(&a);
            async move { admit(&mut hub, &me("a", false), &id, &POLICY, None, || false).await }
        };
        let ends = {
            let mut hub = hub.clone();
            let key = key.clone();
            async move {
                hub.a_job_follows().await;
                let s = gate_result("g", hub.now(), integration);
                conclude(&mut hub, &key, &s).await.unwrap();
            }
        };
        let (answered, _) = race(follower, ends).await;
        match answered.unwrap().unwrap() {
            Outcome::Answer(s, ReuseKind::Attached) => {
                assert!(covers, "{integration:?}");
                assert_eq!(s.id, "g");
            }
            Outcome::Run(Some(k)) => {
                assert!(!covers, "{integration:?}");
                assert_eq!((k, hub.record(&key).unwrap().leader), (key, "a".into()));
            }
            other => panic!("{other:?}"),
        }
    }
}

/// A pass that ended just before the other kind was admitted answers it within the
/// window, in either order; a gate's pass chosen by path answers only gates of its own
/// verdict key, never another kind.
#[tokio::test(start_paused = true)]
async fn a_just_completed_pass_answers_the_other_kind() {
    // Author ended, then the gate's Ready ask.
    let mut hub = Fake::new();
    let key = author_identity(&author("a")).key();
    admit(
        &mut hub,
        &me("a", false),
        &author_identity(&author("a")),
        &POLICY,
        None,
        || false,
    )
    .await
    .unwrap();
    let s = author_pass("a", hub.now());
    conclude(&mut hub, &key, &s).await.unwrap();
    let g = gate_identity(&gate("g"));
    assert!(matches!(
        admit(&mut hub, &me("g", true), &g, &POLICY, None, || false).await,
        Ok(Some(Outcome::Answer(s, ReuseKind::Pass))) if s.id == "a"
    ));

    // Gate ended with every step, then the author's run.
    let mut hub = Fake::new();
    admit(&mut hub, &me("g", true), &g, &POLICY, None, || false)
        .await
        .unwrap();
    let full = gate_result("g", hub.now(), StepSelection::Matched);
    conclude(&mut hub, &key, &full).await.unwrap();
    let a = author_identity(&author("a"));
    assert!(matches!(
        admit(&mut hub, &me("a", false), &a, &POLICY, None, || false).await,
        Ok(Some(Outcome::Answer(s, ReuseKind::Pass))) if s.id == "g"
    ));

    // Gate ended choosing by path: the author leads, and a second gate of the head then
    // takes nothing from the first one's partial plan either.
    let mut hub = Fake::new();
    admit(&mut hub, &me("g", true), &g, &POLICY, None, || false)
        .await
        .unwrap();
    let partial = gate_result("g", hub.now(), StepSelection::Unrelated);
    conclude(&mut hub, &key, &partial).await.unwrap();
    assert_eq!(
        matching(&mut hub, &me("g2", true), &g, &POLICY)
            .await
            .unwrap(),
        Match::Miss(Some("g".into()))
    );
    assert_eq!(
        admit(&mut hub, &me("a", false), &a, &POLICY, None, || false)
            .await
            .unwrap(),
        Some(Outcome::Run(Some(key)))
    );
}

/// Both kinds admitted at the same instant: one leads, the other follows, one execution.
#[tokio::test(start_paused = true)]
async fn two_kinds_admitted_at_one_instant_run_once() {
    let hub = Fake::new();
    let key = author_identity(&author("a")).key();
    let author_side = {
        let mut hub = hub.clone();
        let id = author_identity(&author("a"));
        async move { admit(&mut hub, &me("a", false), &id, &POLICY, None, || false).await }
    };
    let gate_side = {
        let mut hub = hub.clone();
        let id = gate_identity(&gate("g"));
        async move { admit(&mut hub, &me("g", true), &id, &POLICY, None, || false).await }
    };
    let ends = {
        let mut hub = hub.clone();
        let key = key.clone();
        async move {
            hub.a_job_follows().await;
            let leader = hub.record(&key).unwrap().leader;
            let s = if leader == "a" {
                author_pass("a", hub.now())
            } else {
                gate_result("g", hub.now(), StepSelection::Matched)
            };
            conclude(&mut hub, &key, &s).await.unwrap();
            leader
        }
    };
    let ((x, y), leader) = race(async { tokio::join!(author_side, gate_side) }, ends).await;
    let leader = leader.expect("one job follows the other");
    let outcomes = [x.unwrap().unwrap(), y.unwrap().unwrap()];
    let ran: Vec<_> = outcomes
        .iter()
        .filter(|o| matches!(o, Outcome::Run(Some(_))))
        .collect();
    assert_eq!(ran.len(), 1);
    assert!(
        outcomes
            .iter()
            .any(|o| matches!(o, Outcome::Answer(s, ReuseKind::Attached) if s.id == leader))
    );
    assert_eq!(hub.follows(), 1);
}

/// A failed, stopped or not-run leader answers no job of the other kind, attached or
/// not, and a replaced leader's failure never reaches a gate.
#[tokio::test(start_paused = true)]
async fn a_failed_or_cancelled_leader_never_satisfies_the_other_kind() {
    for status in [BuildStatus::Fail, BuildStatus::Stopped, BuildStatus::NotRun] {
        // Author leads and ends so; the attached gate runs.
        let hub = Fake::new();
        let key = author_identity(&author("a")).key();
        admit(
            &mut hub.clone(),
            &me("a", false),
            &author_identity(&author("a")),
            &POLICY,
            None,
            || false,
        )
        .await
        .unwrap();
        let follower = {
            let mut hub = hub.clone();
            let id = gate_identity(&gate("g"));
            async move { admit(&mut hub, &me("g", true), &id, &POLICY, None, || false).await }
        };
        let ends = {
            let mut hub = hub.clone();
            let key = key.clone();
            async move {
                hub.a_job_follows().await;
                let mut s = author_pass("a", hub.now());
                s.status = status;
                if status == BuildStatus::Fail {
                    s.steps[2].status = StepStatus::Fail;
                }
                conclude(&mut hub, &key, &s).await.unwrap();
            }
        };
        let (gate_side, _) = race(follower, ends).await;
        assert_eq!(gate_side.unwrap(), Some(Outcome::Run(Some(key.clone()))));
        assert_eq!(hub.record(&key).unwrap().leader, "g");

        // The gate (now leader) ends so; a new author job runs.
        let mut hub2 = hub.clone();
        let mut s = gate_result("g", hub2.now(), StepSelection::Matched);
        s.status = status;
        conclude(&mut hub2, &key, &s).await.unwrap();
        assert_eq!(
            admit(
                &mut hub2,
                &me("b", false),
                &author_identity(&author("b")),
                &POLICY,
                None,
                || false
            )
            .await
            .unwrap(),
            Some(Outcome::Run(Some(key.clone())))
        );
    }

    // A gate attached to an author that failed, after the record moved on.
    let mut hub = Fake::new();
    let key = author_identity(&author("a")).key();
    admit(
        &mut hub,
        &me("a", false),
        &author_identity(&author("a")),
        &POLICY,
        None,
        || false,
    )
    .await
    .unwrap();
    let mut failed = author_pass("a", hub.now());
    failed.status = BuildStatus::Fail;
    conclude(&mut hub, &key, &failed).await.unwrap();
    admit(
        &mut hub,
        &me("b", false),
        &author_identity(&author("b")),
        &POLICY,
        None,
        || false,
    )
    .await
    .unwrap();
    // b runs: the gate follows it, never a's failure, and leads once b's bound ends.
    assert_eq!(
        admit(
            &mut hub,
            &me("g", true),
            &gate_identity(&gate("g")),
            &POLICY,
            Some("a".into()),
            || false
        )
        .await
        .unwrap(),
        Some(Outcome::Run(Some(key.clone())))
    );
    assert_eq!(hub.record(&key).unwrap().leader, "g");
}

/// The leader's completion replayed (a redelivery, a lost reply) ends its record once,
/// and an answered job, which ran nothing, never ends one.
#[tokio::test(start_paused = true)]
async fn a_replayed_completion_ends_the_record_once() {
    let mut hub = Fake::new();
    let key = author_identity(&author("a")).key();
    admit(
        &mut hub,
        &me("a", false),
        &author_identity(&author("a")),
        &POLICY,
        None,
        || false,
    )
    .await
    .unwrap();
    let s = author_pass("a", hub.now());
    conclude(&mut hub, &key, &s).await.unwrap();
    let ended = hub.record(&key).unwrap();
    // The same completion again, then a stale one with another result.
    conclude(&mut hub, &key, &s).await.unwrap();
    let mut stale = s.clone();
    stale.status = BuildStatus::Fail;
    conclude(&mut hub, &key, &stale).await.unwrap();
    assert_eq!(hub.record(&key).unwrap(), ended);

    // The gate answered from it binds no lead of its own.
    let dir = tempfile::tempdir().unwrap();
    let own = gate_own(&gate("g"), hub.now());
    let answered =
        gate_answer(own, &s, ReuseKind::Pass, hub.now(), Some(BASE.into()), TREE).unwrap();
    save_lead(dir.path(), &key, 5).unwrap();
    assert_eq!(bound_lead(dir.path(), &answered), None);
}

/// A leader's pass answers a gate only for the gate's own proved tree, base and head.
#[test]
fn a_gate_answer_needs_its_own_tree_and_base() {
    let at = DateTime::parse_from_rfc3339("2026-12-18T05:48:10Z")
        .unwrap()
        .with_timezone(&Utc);
    let g = gate("g");
    let pass = author_pass("a", at);
    let answer = |leader: &Summary, base: Option<&str>, tree: &str| {
        gate_answer(
            gate_own(&g, at),
            leader,
            ReuseKind::Attached,
            at,
            base.map(String::from),
            tree,
        )
    };
    assert!(answer(&pass, Some(BASE), TREE).is_some());
    assert_eq!(answer(&pass, Some(BASE), &"4".repeat(40)), None);
    assert_eq!(answer(&pass, Some(&"4".repeat(40)), TREE), None);
    assert_eq!(answer(&pass, None, TREE), None);
    let mut narrowed = pass.clone();
    narrowed.steps[1].changed_paths = Some(3);
    assert_eq!(answer(&narrowed, Some(BASE), TREE), None);
    let mut partial = pass.clone();
    partial.steps.pop();
    assert_eq!(answer(&partial, Some(BASE), TREE), None);
    let mut merged = pass.clone();
    merged.checkout_sha = Some("7".repeat(40));
    assert_eq!(answer(&merged, Some(BASE), TREE), None);
    let mut other = pass;
    other.head = Some("5".repeat(40));
    other.checkout_sha = other.head.clone();
    assert_eq!(answer(&other, Some(BASE), TREE), None);
}

/// hgl-ai#2351 at 24ff4038 (2026-12-18): author builds 20261218-054113-91363c (Linux)
/// and 20261218-054112-6cacfb (macOS) ran beside the ahead gates 20261218-054810-2d91cd
/// and 20261218-054810-dfa528, each pair on one lane, same head, tree and recipe 474958.
/// Now each gate attaches to its lane's author build. The Linux author build failed in
/// `credential-isolation-integration`, a step the gate's path selection leaves out, so
/// that gate runs its own plan; the macOS pass answers its gate.
#[tokio::test(start_paused = true)]
async fn the_observed_ready_race_pairs_share_one_execution() {
    const HEAD: &str = "24ff4038d60bfc7d8c092791e32b5acea11585d6";
    const MAIN: &str = "8e74b92d23d9b17abcbaae035c02c9cce6da0155";
    const TREE: &str = "ed1d84aadb9bdcd6fd54555bce1fdf866d80bbc7";
    const RECIPE: u64 = 474958;
    let plan = [
        "test",
        "clippy",
        "credential-isolation-integration",
        "package",
    ];
    for (author_id, gate_id, label, platform, author_ends) in [
        (
            "20261218-054113-91363c",
            "20261218-054810-2d91cd",
            "lane-linux",
            "linux",
            BuildStatus::Fail,
        ),
        (
            "20261218-054112-6cacfb",
            "20261218-054810-dfa528",
            "lane-macos",
            "macos",
            BuildStatus::Pass,
        ),
    ] {
        let facts = lane(label, platform);
        let a = BuildJob {
            id: author_id.into(),
            repo: "demo".into(),
            head: HEAD.into(),
            issue: 1017,
            ..author(author_id)
        };
        let g = BuildJob {
            id: gate_id.into(),
            repo: "demo".into(),
            head: HEAD.into(),
            base: Some(MAIN.into()),
            issue: 2351,
            verdict: Some(platform.into()),
            at_ready: true,
            requester: "hub, ahead".into(),
            ..author(gate_id)
        };
        let ai = Identity::of(&a, RECIPE, &plan, &facts).unwrap();
        let gi = Identity::gate(&g, RECIPE, &plan, &facts).unwrap();
        assert_eq!(ai, gi);
        let key = ai.key();
        let me = |id: &str, gate: bool| Me {
            label: label.into(),
            ..me(id, gate)
        };
        let hub = Fake::new();
        assert_eq!(
            admit(
                &mut hub.clone(),
                &me(author_id, false),
                &ai,
                &POLICY,
                None,
                || false
            )
            .await
            .unwrap(),
            Some(Outcome::Run(Some(key.clone())))
        );
        let follower = {
            let (mut hub, gi, me) = (hub.clone(), gi.clone(), me(gate_id, true));
            async move { admit(&mut hub, &me, &gi, &POLICY, None, || false).await }
        };
        let ends = {
            let (mut hub, key) = (hub.clone(), key.clone());
            async move {
                hub.a_job_follows().await;
                let mut s = summary(author_id, label, author_ends, hub.now());
                s.repo = "demo".into();
                s.head = Some(HEAD.into());
                s.checkout_sha = Some(HEAD.into());
                s.tree = Some(TREE.into());
                s.recipe_rev = Some(RECIPE);
                s.issue = Some(1017);
                s.total_steps = Some(4);
                let integration = if author_ends == BuildStatus::Fail {
                    StepStatus::Fail
                } else {
                    StepStatus::Pass
                };
                s.steps = vec![
                    step("test", StepStatus::Pass, Some(StepSelection::Unavailable)),
                    step("clippy", StepStatus::Pass, Some(StepSelection::Unavailable)),
                    step(
                        "credential-isolation-integration",
                        integration,
                        Some(StepSelection::Unavailable),
                    ),
                    package(),
                ];
                conclude(&mut hub, &key, &s).await.unwrap();
                s
            }
        };
        let (answered, leader) = race(follower, ends).await;
        match (author_ends, answered.unwrap().unwrap()) {
            (BuildStatus::Fail, Outcome::Run(Some(k))) => {
                // The gate leads now; the author build stays the one execution so far.
                assert_eq!(k, key);
                assert_eq!(hub.record(&key).unwrap().leader, gate_id);
            }
            (BuildStatus::Pass, Outcome::Answer(s, ReuseKind::Attached)) => {
                assert_eq!(
                    Some(*s.clone()),
                    leader.as_ref().map(crate::summary::bounded)
                );
                let mut own = gate_own(&g, hub.now());
                own.repo = "demo".into();
                own.head = Some(HEAD.into());
                own.issue = Some(2351);
                let v = gate_answer(
                    own,
                    &s,
                    ReuseKind::Attached,
                    hub.now(),
                    Some(MAIN.into()),
                    TREE,
                )
                .and_then(|s| VerdictValue::of(&s))
                .unwrap();
                assert_eq!(
                    (
                        v.word,
                        v.head.as_str(),
                        v.main.as_str(),
                        v.tree.as_deref(),
                        v.id.as_deref()
                    ),
                    (VerdictWord::Pass, HEAD, MAIN, Some(TREE), Some(gate_id))
                );
                assert_eq!(hub.record(&key).unwrap().leader, author_id);
            }
            (_, other) => panic!("{label}: {other:?}"),
        }
        assert_eq!(hub.follows(), 1);
    }
}

/// PC-11: a handoff fences the leader's delivery. Its late result ends no record, and a
/// pass it recorded before the fence answers no job of either kind; the leader's new
/// delivery leads the record again and only it may end it.
#[tokio::test(start_paused = true)]
async fn a_fenced_leaders_late_pass_answers_nothing() {
    let leader = |delivery| Me {
        delivery: Some(delivery),
        ..me("a", false)
    };
    let a = author_identity(&author("a"));
    let key = a.key();

    // The pass arrives after the handoff: the record stays the moved build's.
    let mut hub = Fake::new();
    admit(&mut hub, &leader(7), &a, &POLICY, None, || false)
        .await
        .unwrap();
    hub.move_build("a", "lab2", 7);
    let late = author_pass("a", hub.now());
    conclude_as(&mut hub, &key, &late, Some(7)).await.unwrap();
    assert!(hub.record(&key).unwrap().ended.is_none());
    // Its new delivery on the incoming lane leads; the old writer still ends nothing.
    let moved = Me {
        label: "lab2".into(),
        ..leader(9)
    };
    assert_eq!(
        admit(&mut hub, &moved, &a, &POLICY, None, || false)
            .await
            .unwrap(),
        Some(Outcome::Run(Some(key.clone())))
    );
    conclude_as(&mut hub, &key, &late, Some(7)).await.unwrap();
    assert!(hub.record(&key).unwrap().ended.is_none());
    let mut own = late.clone();
    own.host = "lab2".into();
    conclude_as(&mut hub, &key, &own, Some(9)).await.unwrap();
    assert!(hub.record(&key).unwrap().ended.is_some());

    // A pass recorded just before the fence: neither a gate nor an author takes it.
    let mut hub = Fake::new();
    admit(&mut hub, &leader(7), &a, &POLICY, None, || false)
        .await
        .unwrap();
    conclude_as(&mut hub, &key, &late, Some(7)).await.unwrap();
    hub.move_build("a", "lab2", 7);
    let g = gate_identity(&gate("g"));
    assert_eq!(
        matching(&mut hub, &me("g", true), &g, &POLICY)
            .await
            .unwrap(),
        Match::Miss(Some("a".into()))
    );
    assert_eq!(
        admit(&mut hub, &me("g", true), &g, &POLICY, None, || false)
            .await
            .unwrap(),
        Some(Outcome::Run(Some(key.clone())))
    );
    assert_eq!(hub.record(&key).unwrap().leader, "g");

    // An author attached to a moved leader takes nothing from its kept result either:
    // it follows the record's next leader and runs once that one's bound ends.
    let mut hub = Fake::new();
    admit(&mut hub, &leader(7), &a, &POLICY, None, || false)
        .await
        .unwrap();
    let mut failed = author_pass("a", hub.now());
    failed.status = BuildStatus::Fail;
    conclude_as(&mut hub, &key, &failed, Some(7)).await.unwrap();
    hub.move_build("a", "lab2", 7);
    admit(&mut hub, &me("b", false), &a, &POLICY, None, || false)
        .await
        .unwrap();
    assert_eq!(
        admit(
            &mut hub,
            &me("c", false),
            &a,
            &POLICY,
            Some("a".into()),
            || false
        )
        .await
        .unwrap(),
        Some(Outcome::Run(Some(key.clone())))
    );
    assert_eq!(hub.record(&key).unwrap().leader, "c");
}

/// An author job answered by a gate keeps its own base metadata: it asked for no base,
/// and `reused.from` names the gate that supplied the pass.
#[test]
fn an_author_answered_by_a_gate_keeps_no_base() {
    let at = DateTime::parse_from_rfc3339("2026-12-18T05:48:10Z")
        .unwrap()
        .with_timezone(&Utc);
    let full = gate_result("g", at, StepSelection::Matched);
    let own = summary("a", "lab1", BuildStatus::Running, at);
    let s = answer(own, &full, ReuseKind::Pass, at);
    assert_eq!((s.base.as_deref(), s.base_sha.as_deref()), (None, None));
    assert_eq!(s.reused.as_ref().unwrap().from, "g");
    assert_eq!(s.status, BuildStatus::Pass);
}

/// r23 round 2: a gate whose retry checkout no longer proves its head releases the
/// record it leads. Clearing the local binding or ending the record unjudged is
/// enough; when neither can be done the execution must not judge (`false`).
#[tokio::test(start_paused = true)]
async fn an_unproved_retry_judges_only_once_its_lead_is_released() {
    let a = author_identity(&author("a"));
    let key = a.key();
    let at = DateTime::parse_from_rfc3339("2026-12-18T05:48:10Z")
        .unwrap()
        .with_timezone(&Utc);
    let ended = || {
        let mut s = author_pass("a", at);
        s.status = BuildStatus::NotRun;
        s.steps.clear();
        s
    };
    let leader = Me {
        delivery: Some(7),
        ..me("a", false)
    };
    // A directory where the binding file cannot be removed.
    let stuck = || {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(ADMISSION_FILE)).unwrap();
        std::fs::write(dir.path().join(ADMISSION_FILE).join("x"), b"").unwrap();
        dir
    };
    let bound = || {
        let dir = tempfile::tempdir().unwrap();
        save_lead(dir.path(), &key, 5).unwrap();
        dir
    };

    // Neither: the binding stays and the hub does not answer.
    let mut hub = Fake::new();
    admit(&mut hub, &leader, &a, &POLICY, None, || false)
        .await
        .unwrap();
    let dir = stuck();
    hub.fail_next_reads(1);
    assert!(!release_lead(&mut hub, dir.path(), &key, &ended(), Some(7)).await);
    assert!(hub.record(&key).unwrap().ended.is_none());

    // The binding cleared, the hub down: the later pass binds no record.
    let dir = bound();
    hub.fail_next_reads(1);
    assert!(release_lead(&mut hub, dir.path(), &key, &ended(), Some(7)).await);
    assert_eq!(bound_lead(dir.path(), &author_pass("a", hub.now())), None);

    // The binding stuck, the record ended unjudged: its followers run, and a later
    // pass of this execution ends nothing.
    let dir = stuck();
    assert!(release_lead(&mut hub, dir.path(), &key, &ended(), Some(7)).await);
    let a_end = hub.record(&key).unwrap().ended.unwrap();
    assert_eq!(a_end.status, BuildStatus::NotRun);
    let late = author_pass("a", hub.now());
    conclude_as(&mut hub, &key, &late, Some(7)).await.unwrap();
    assert_eq!(
        hub.record(&key).unwrap().ended.unwrap().status,
        BuildStatus::NotRun
    );
    assert_eq!(
        admit(
            &mut hub,
            &me("g", true),
            &gate_identity(&gate("g")),
            &POLICY,
            None,
            || false
        )
        .await
        .unwrap(),
        Some(Outcome::Run(Some(key)))
    );
}

/// r23 round 2: the bound a following gate publishes outlasts its attachment. The
/// leader never ends here; the gate leaves it at the first read past the leader's own
/// bound, a poll at most, well inside the bound it published when it attached at the
/// same instant as the leader's admission.
#[tokio::test(start_paused = true)]
async fn an_attached_gates_running_bound_outlasts_its_follow() {
    let hub = Fake::new();
    let a = author_identity(&author("a"));
    let budget = Duration::from_secs(3600);
    admit(&mut hub.clone(), &me("a", false), &a, &POLICY, None, || {
        false
    })
    .await
    .unwrap();
    let follower = {
        let mut hub = hub.clone();
        let g = gate_identity(&gate("g"));
        async move {
            let out = admit(&mut hub, &me("g", true), &g, &POLICY, None, || false).await;
            (out, hub.now())
        }
    };
    let attached = {
        let hub = hub.clone();
        async move {
            hub.a_job_follows().await;
            hub.now()
        }
    };
    let ((out, left), at) = race(follower, attached).await;
    let at = at.expect("the gate follows");
    assert_eq!(out.unwrap(), Some(Outcome::Run(Some(a.key()))));
    let published = attached_until(budget, at);
    assert!(left + chrono::Duration::from_std(FOLLOW_POLL).unwrap() < published);
    // The margin leaves time to observe the end, then publish anew.
    assert!(
        published - left
            >= chrono::Duration::from_std(ATTACHED_MARGIN).unwrap()
                - chrono::Duration::from_std(FOLLOW_POLL).unwrap()
    );
}

/// r5 round 1: a delivery a handoff fenced is no leader while it still runs either. A
/// gate does not follow it: it takes the record over by its revision, and the intake
/// check counts no hit.
#[tokio::test(start_paused = true)]
async fn a_gate_never_follows_a_moved_running_leader() {
    let mut hub = Fake::new();
    let a = author_identity(&author("a"));
    let key = a.key();
    let leader = Me {
        delivery: Some(7),
        ..me("a", false)
    };
    admit(&mut hub, &leader, &a, &POLICY, None, || false)
        .await
        .unwrap();
    hub.move_build("a", "lab2", 7);
    let g = gate_identity(&gate("g"));
    assert_eq!(
        matching(&mut hub, &me("g", true), &g, &POLICY)
            .await
            .unwrap(),
        Match::Miss(Some("a".into()))
    );
    assert_eq!(
        admit(&mut hub, &me("g", true), &g, &POLICY, None, || false)
            .await
            .unwrap(),
        Some(Outcome::Run(Some(key.clone())))
    );
    assert_eq!(hub.record(&key).unwrap().leader, "g");
    assert_eq!(hub.follows(), 0);
}

/// A gate following the author build `a`; `ends` runs once it has attached.
fn following_gate(hub: &Fake) -> impl std::future::Future<Output = Option<Outcome>> + use<> {
    let mut hub = hub.clone();
    let g = gate_identity(&gate("g"));
    async move {
        admit(&mut hub, &me("g", true), &g, &POLICY, None, || false)
            .await
            .unwrap()
    }
}

/// r5 round 1: a renewal of the gate's `running` bound that failed is shown again
/// until it is confirmed, and a leader re-led under the same ID (a redelivery renews
/// its record) is shown again too.
#[tokio::test(start_paused = true)]
async fn a_failed_or_outdated_renewal_is_published_again() {
    let far = Fake::new().now() + chrono::Duration::days(1);
    let a = author_identity(&author("a"));
    let key = a.key();

    // The first publication fails; the next poll publishes again.
    let hub = Fake::new();
    admit(&mut hub.clone(), &me("a", false), &a, &POLICY, None, || {
        false
    })
    .await
    .unwrap();
    hub.renew([Renewal::Failed, Renewal::Until(far)]);
    let ends = {
        let mut hub = hub.clone();
        let key = key.clone();
        async move {
            hub.a_job_follows().await;
            hub.a_job_follows().await;
            let s = author_pass("a", hub.now());
            conclude(&mut hub, &key, &s).await.unwrap();
        }
    };
    let (out, ended) = race(following_gate(&hub), ends).await;
    assert!(ended.is_some(), "the failed publication is retried");
    assert!(matches!(out, Some(Outcome::Answer(_, ReuseKind::Attached))));
    assert_eq!(hub.attachments(), ["a", "a"]);

    // The same leader re-leads its record with a new bound: published again. Were it
    // not, the follower would lead once the short bound expired.
    let hub = Fake::new();
    let short = Me {
        budget: Duration::from_secs(120),
        ..me("a", false)
    };
    admit(&mut hub.clone(), &short, &a, &POLICY, None, || false)
        .await
        .unwrap();
    hub.renew([Renewal::Until(far), Renewal::Until(far)]);
    let ends = {
        let mut hub = hub.clone();
        let key = key.clone();
        async move {
            hub.a_job_follows().await;
            let mut renewed = hub.record(&key).unwrap();
            renewed.until = hgl_ai_proto::utc_stamp(hub.now() + chrono::Duration::hours(1));
            hub.put_record(&key, renewed);
            hub.a_job_follows().await;
            let s = author_pass("a", hub.now());
            conclude(&mut hub, &key, &s).await.unwrap();
        }
    };
    let (out, ended) = race(following_gate(&hub), ends).await;
    assert!(ended.is_some(), "the renewed record is shown again");
    assert!(matches!(out, Some(Outcome::Answer(_, ReuseKind::Attached))));
    assert_eq!(hub.attachments(), ["a", "a"]);
}

/// r5 round 1: a gate whose last confirmed `running` bound is about to lapse leaves
/// the admission before it does, and runs itself; its verdict never shows a lapsed bound
/// while it waits. Were it to stay, it would lead only once the leader's bound expired.
#[tokio::test(start_paused = true)]
async fn a_gate_leaves_before_its_confirmed_bound_lapses() {
    let hub = Fake::new();
    let a = author_identity(&author("a"));
    let short = Me {
        budget: Duration::from_secs(120),
        ..me("a", false)
    };
    admit(&mut hub.clone(), &short, &a, &POLICY, None, || false)
        .await
        .unwrap();
    let bound = hub.now() + chrono::Duration::seconds(30);
    hub.renew([Renewal::Until(bound)]);
    let follower = {
        let hub = hub.clone();
        async move { (following_gate(&hub).await, hub.now()) }
    };
    let ((out, left), _) = race(follower, std::future::pending::<()>()).await;
    assert_eq!(out, Some(Outcome::Run(None)));
    assert!(left < bound);
    assert_eq!(hub.record(&a.key()).unwrap().leader, "a");
    assert_eq!(hub.attachments(), ["a"]);
}

/// r5 round 1: with no pass window (`reuse_pass_hours = 0`), a gate queued behind the
/// running author build on a one-slot lane keeps the leader it saw at intake. At its
/// claim, after its checkout, that leader's pass answers it as an attachment; without
/// the observation it would lead and run the recipe a second time.
#[tokio::test(start_paused = true)]
async fn a_gate_queued_behind_its_author_with_no_window_is_answered() {
    let no_window = Policy {
        dedupe: true,
        reuse_pass: None,
    };
    let mut hub = Fake::new();
    let a = author_identity(&author("a"));
    let key = a.key();
    admit(&mut hub, &me("a", false), &a, &no_window, None, || false)
        .await
        .unwrap();
    // Intake: the gate waits for the lane's one slot.
    let g = gate_identity(&gate("g"));
    let queued = Me {
        has_slot: false,
        ..me("g", true)
    };
    assert_eq!(
        matching(&mut hub, &queued, &g, &no_window).await.unwrap(),
        Match::Hit("a".into(), ReuseKind::Attached)
    );
    // The author passes and frees the slot; the gate claims it.
    let s = author_pass("a", hub.now());
    conclude(&mut hub, &key, &s).await.unwrap();
    tokio::time::advance(FOLLOW_POLL).await;
    let Some(Outcome::Answer(from, ReuseKind::Attached)) = admit(
        &mut hub.clone(),
        &me("g", true),
        &g,
        &no_window,
        Some("a".into()),
        || false,
    )
    .await
    .unwrap() else {
        panic!("the observed leader answers");
    };
    assert_eq!(from.id, "a");
    assert_eq!(
        admit(&mut hub, &me("g", true), &g, &no_window, None, || false)
            .await
            .unwrap(),
        Some(Outcome::Run(Some(key)))
    );
}

/// r5 round 1: `build run --base` that is no pull request head keeps one kind's rules:
/// a merge leader's failure answers its attached follower, and its pass chosen by path
/// answers within the window. Only the shared head identity crosses kinds.
#[tokio::test(start_paused = true)]
async fn a_base_build_that_is_no_head_keeps_its_own_kind() {
    const MERGE: &str = "5555555555555555555555555555555555555555";
    let base_job = |id: &str| BuildJob {
        base: Some(BASE.into()),
        ..job(id)
    };
    let a = Identity::of(&base_job("a"), 5, &PLAN, &lane("lab1", "linux")).unwrap();
    assert!(!a.is_head());
    let key = a.key();
    let merged = |status, at| {
        let mut s = gate_result("a", at, StepSelection::Unrelated);
        s.status = status;
        s.issue = Some(7);
        s.checkout_sha = Some(MERGE.into());
        s
    };

    let hub = Fake::new();
    admit(&mut hub.clone(), &me("a", false), &a, &POLICY, None, || {
        false
    })
    .await
    .unwrap();
    let follower = {
        let mut hub = hub.clone();
        let a = a.clone();
        async move {
            admit(&mut hub, &me("b", false), &a, &POLICY, None, || false)
                .await
                .unwrap()
        }
    };
    let ends = {
        let mut hub = hub.clone();
        let key = key.clone();
        async move {
            hub.a_job_follows().await;
            let s = merged(BuildStatus::Fail, hub.now());
            conclude(&mut hub, &key, &s).await.unwrap();
        }
    };
    let (out, _) = race(follower, ends).await;
    let Some(Outcome::Answer(s, ReuseKind::Attached)) = out else {
        panic!("the merge's failure answers its follower: {out:?}");
    };
    assert_eq!(s.status, BuildStatus::Fail);

    let mut hub = Fake::new();
    admit(&mut hub, &me("a", false), &a, &POLICY, None, || false)
        .await
        .unwrap();
    let s = merged(BuildStatus::Pass, hub.now());
    conclude(&mut hub, &key, &s).await.unwrap();
    let out = admit(&mut hub, &me("b", false), &a, &POLICY, None, || false)
        .await
        .unwrap();
    assert!(
        matches!(&out, Some(Outcome::Answer(s, _)) if s.status == BuildStatus::Pass),
        "{out:?}"
    );
}

/// r5 round 2: the bound the gate confirmed before admission holds while every renewal
/// fails, across a change of leader too: it leaves before that bound lapses. Were the
/// bound dropped, it would follow until the leader's own bound expired, then lead.
#[tokio::test(start_paused = true)]
async fn a_gate_keeps_its_first_confirmed_bound_while_renewals_fail() {
    let hub = Fake::new();
    let a = author_identity(&author("a"));
    let short = Me {
        budget: Duration::from_secs(120),
        ..me("a", false)
    };
    admit(&mut hub.clone(), &short, &a, &POLICY, None, || false)
        .await
        .unwrap();
    let bound = hub.now() + chrono::Duration::seconds(40);
    hub.renew(std::iter::repeat_n(Renewal::Failed, 64));
    let gm = Me {
        bound: Some(bound),
        ..me("g", true)
    };
    let follower = {
        let mut hub = hub.clone();
        let g = gate_identity(&gate("g"));
        async move {
            let out = admit(&mut hub, &gm, &g, &POLICY, None, || false).await;
            (out.unwrap(), hub.now())
        }
    };
    // Another job re-leads the record under a new leader while the gate follows.
    let releads = {
        let hub = hub.clone();
        let key = a.key();
        async move {
            hub.a_job_follows().await;
            let mut b = hub.record(&key).unwrap();
            b.leader = "b".into();
            hub.put_record(&key, b);
            std::future::pending::<()>().await
        }
    };
    let ((out, left), _) = race(follower, releads).await;
    assert_eq!(out, Some(Outcome::Run(None)));
    assert!(left < bound);
    assert!(hub.attachments().contains(&"b".to_string()));
}

/// r5 round 2: the bound is checked against the time after the renewal returns, not
/// before it: a slow publication that fails cannot carry the gate past its bound.
#[tokio::test(start_paused = true)]
async fn a_slow_failed_renewal_is_judged_at_its_end() {
    let hub = Fake::new();
    let a = author_identity(&author("a"));
    let short = Me {
        budget: Duration::from_secs(600),
        ..me("a", false)
    };
    admit(&mut hub.clone(), &short, &a, &POLICY, None, || false)
        .await
        .unwrap();
    let bound = hub.now() + chrono::Duration::seconds(30);
    hub.renew(std::iter::repeat_n(Renewal::Failed, 64));
    hub.renewals_take(Duration::from_secs(25));
    let gm = Me {
        bound: Some(bound),
        ..me("g", true)
    };
    let mut h = hub.clone();
    let g = gate_identity(&gate("g"));
    let out = admit(&mut h, &gm, &g, &POLICY, None, || false)
        .await
        .unwrap();
    assert_eq!(out, Some(Outcome::Run(None)));
    assert!(hub.now() < bound);
}

/// r5 round 2: a gate BUILD-15 vetoed neither takes the record's pass nor follows its
/// running leader: it leads the record by its revision, so its own failure replaces the
/// pass, and no other job of the head is answered by that pass afterwards. r5 round 4:
/// it does so even with 10 s left on its confirmed bound (a veto read after the
/// preflight), when a following gate would leave at once; and a takeover that keeps
/// conflicting retries the gate rather than running it beside the pass.
#[tokio::test(start_paused = true)]
async fn a_vetoed_gate_supersedes_the_records_pass() {
    let a = author_identity(&author("a"));
    let key = a.key();
    let g = gate_identity(&gate("g"));
    let vetoed = Me {
        fresh: true,
        bound: Some(Fake::new().now() + chrono::Duration::seconds(10)),
        ..me("g", true)
    };

    // An ended pass: taken over, and the gate's failure ends the record.
    let mut hub = Fake::new();
    admit(&mut hub, &me("a", false), &a, &POLICY, None, || false)
        .await
        .unwrap();
    let pass = author_pass("a", hub.now());
    conclude(&mut hub, &key, &pass).await.unwrap();
    assert!(matches!(
        admit(&mut hub, &me("g", true), &g, &POLICY, None, || false)
            .await
            .unwrap(),
        Some(Outcome::Answer(..))
    ));
    assert_eq!(
        admit(&mut hub, &vetoed, &g, &POLICY, None, || false)
            .await
            .unwrap(),
        Some(Outcome::Run(Some(key.clone())))
    );
    assert_eq!(hub.record(&key).unwrap().leader, "g");
    let mut failed = gate_result("g", hub.now(), StepSelection::Matched);
    failed.status = BuildStatus::Fail;
    conclude(&mut hub, &key, &failed).await.unwrap();
    assert_eq!(
        admit(&mut hub, &me("c", false), &a, &POLICY, None, || false)
            .await
            .unwrap(),
        Some(Outcome::Run(Some(key.clone())))
    );

    // A running leader: not followed; taken over.
    let mut hub = Fake::new();
    admit(&mut hub, &me("a", false), &a, &POLICY, None, || false)
        .await
        .unwrap();
    assert_eq!(
        admit(&mut hub, &vetoed, &g, &POLICY, None, || false)
            .await
            .unwrap(),
        Some(Outcome::Run(Some(key.clone())))
    );
    assert_eq!(hub.follows(), 0);
    assert_eq!(hub.record(&key).unwrap().leader, "g");

    // The record keeps changing under the takeover: retried, the pass not left beside
    // an unrecorded run; the next attempt takes the record over.
    let mut hub = Fake::new();
    admit(&mut hub, &me("a", false), &a, &POLICY, None, || false)
        .await
        .unwrap();
    let pass = author_pass("a", hub.now());
    conclude(&mut hub, &key, &pass).await.unwrap();
    hub.conflict_next_writes(CONFLICTS);
    assert_eq!(
        admit(&mut hub, &vetoed, &g, &POLICY, None, || false)
            .await
            .unwrap(),
        None
    );
    assert_eq!(hub.record(&key).unwrap().leader, "a");
    assert_eq!(
        admit(&mut hub, &vetoed, &g, &POLICY, None, || false)
            .await
            .unwrap(),
        Some(Outcome::Run(Some(key.clone())))
    );
}

/// r5 round 3: consecutive slow renewals that fail never carry a following gate past
/// its confirmed bound. Each wait on the hub, the next renewal included, ends where the
/// gate must leave (two polls before the bound). With a 15 s renewal the first returns
/// clear of the bound, the gate polls and starts another, which would return 5 s after
/// the bound were it not cut short.
#[tokio::test(start_paused = true)]
async fn consecutive_slow_failed_renewals_never_pass_the_bound() {
    for takes in [5, 10, 15, 20, 25, 40] {
        let hub = Fake::new();
        let a = author_identity(&author("a"));
        let long = Me {
            budget: Duration::from_secs(3600),
            ..me("a", false)
        };
        admit(&mut hub.clone(), &long, &a, &POLICY, None, || false)
            .await
            .unwrap();
        let bound = hub.now() + chrono::Duration::seconds(30);
        hub.renew(std::iter::repeat_n(Renewal::Failed, 64));
        hub.renewals_take(Duration::from_secs(takes));
        let gm = Me {
            bound: Some(bound),
            ..me("g", true)
        };
        let mut h = hub.clone();
        let g = gate_identity(&gate("g"));
        let out = admit(&mut h, &gm, &g, &POLICY, None, || false)
            .await
            .unwrap();
        assert_eq!(out, Some(Outcome::Run(None)), "renewals take {takes} s");
        assert!(
            hub.now() < bound,
            "renewals take {takes} s: left at {}",
            hub.now()
        );
        assert_eq!(hub.record(&a.key()).unwrap().leader, "a");
    }
}
