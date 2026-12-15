use super::*;
use crate::forge::http::Method;
use crate::testutil::forgejo::{Hook, Repo};
use serde_json::json;

const FIRST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SECOND: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const MAIN: &str = "cccccccccccccccccccccccccccccccccccccccc";
const BRANCH: &str = "codex/q980-fix";

fn seats(names: &[&str]) -> Vec<Seat> {
    names.iter().map(|name| Seat::new(*name).unwrap()).collect()
}

fn settings(fx: &Fixture) -> Settings {
    let mut s = fx.s.clone();
    s.gates.entry("alpha".into()).or_default().tier3_paths = Some(vec!["sensitive/".into()]);
    s.review_pools.insert(
        "alpha".into(),
        ReviewPool {
            tier1: Some(seats(&["r1"])),
            tier2: Some(seats(&["r1"])),
            tier3: Some(seats(&["r2"])),
            ..Default::default()
        },
    );
    s
}

/// The IDs of the repository labels `names`, each created when missing.
fn label_ids(r: &mut Repo, names: &[&str]) -> Vec<u64> {
    names
        .iter()
        .map(|name| {
            let found = r.labels.iter().find(|(_, l)| l == name).map(|(id, _)| *id);
            found.unwrap_or_else(|| {
                let id = r.labels.len() as u64 + 1;
                r.labels.insert(id, name.to_string());
                id
            })
        })
        .collect()
}

fn script(fx: &Fixture, head: &str, path: &str, labels: &[&str]) {
    script_with_issue_labels(fx, head, path, labels, &[])
}

/// Pull request 7 at `head` on `main`, changing `path`, with `labels`; task 980 with
/// `issue_labels`.
fn script_with_issue_labels(
    fx: &Fixture,
    head: &str,
    path: &str,
    labels: &[&str],
    issue_labels: &[&str],
) {
    fx.api.set(|r| {
        r.main = MAIN.into();
        let pull = r.pull(7, head);
        pull.branch = Some(BRANCH.into());
        pull.files = vec![json!({
            "filename": path, "status": "modified", "additions": 1, "deletions": 0, "changes": 1
        })];
        // One line added to `path`: the trees and blobs Forgejo counts the lines from.
        for (sha, blob, text) in [(MAIN, "d", "a\n"), (head, "e", "a\nb\n")] {
            let blob = blob.repeat(40);
            r.trees.insert(
                sha.into(),
                vec![json!({"path": path, "mode": "100644", "type": "blob", "sha": blob})],
            );
            r.blobs.insert(blob, text.into());
        }
        let (pr, task) = (label_ids(r, labels), label_ids(r, issue_labels));
        r.issue(7).labels = pr;
        r.issue(980).labels = task;
    });
}

#[tokio::test]
async fn selects_the_computed_tier_and_honors_higher_labels() {
    for (path, labels, expected) in [
        ("docs/readme.md", vec![], "r1"),
        ("src/lib.rs", vec![], "r1"),
        ("sensitive/gate.rs", vec!["tier-1"], "r2"),
        ("docs/readme.md", vec!["tier-3"], "r2"),
    ] {
        let fx = Fixture::new(&["alpha"]);
        let (mut s, mut infos) = (settings(&fx), Vec::new());
        script(&fx, FIRST, path, &labels);
        let f = facts(&mut s, &mut infos, &[(7, FIRST, BRANCH)], &[(980, BRANCH)]);
        let action = fx.run(f.plan(&fx.gh, &ready(980, FIRST))).await.unwrap();
        assert!(
            matches!(&action, Action::Review { to, .. } if to.as_str() == expected),
            "{action:?}"
        );
    }
}

#[tokio::test]
async fn staged_pool_replays_reviewer_choices() {
    use hgl_ai_config::{Config, pool_migration::PoolMigration};
    use hgl_ai_proto::Role;

    // Holds the credential every case's settings name; each run has a fixture of its own.
    let base = Fixture::new(&["alpha"]);
    let mut legacy = settings(&base);
    let pool = legacy.review_pools.get_mut("alpha").unwrap();
    pool.tier1 = Some(seats(&["r2", "r1"]));
    pool.tier2 = Some(seats(&["offline", "r2"]));
    pool.tier3 = Some(seats(&["r1"]));
    let mut controller = Config::new("test");
    controller.github.review_pools = legacy.review_pools.clone();
    controller.github.gate = legacy.gates.clone();
    controller.github.review_pools.insert(
        "other".into(),
        ReviewPool {
            seats: seats(&["r1"]),
            ..Default::default()
        },
    );
    let mut lander = controller.clone();
    let lander_pool = lander.github.review_pools.get_mut("alpha").unwrap();
    lander_pool.seats = seats(&["r2"]);
    lander_pool.tier1 = None;
    lander_pool.tier2 = Some(Vec::new());
    lander_pool.tier3 = Some(seats(&["r2"]));
    lander.github.review_pools.get_mut("other").unwrap().manual = true;
    let migration = PoolMigration::new(&controller, &lander);
    let migration: PoolMigration =
        serde_json::from_slice(&serde_json::to_vec(&migration).unwrap()).unwrap();
    migration.check().unwrap();
    assert!(migration.controller.automatic_review.contains("other"));
    assert!(!migration.lander.automatic_review.contains("other"));

    let mut untiered = controller.clone();
    untiered.github.review_pools.insert(
        "alpha".into(),
        ReviewPool {
            seats: seats(&["r2", "r1"]),
            ..Default::default()
        },
    );
    let mut manual = untiered.clone();
    manual.github.review_pools.get_mut("alpha").unwrap().manual = true;
    let fallback = PoolMigration::new(&untiered, &manual);

    for (source, policy, cases) in [
        (
            &controller,
            &migration.controller,
            &[
                ("docs/readme.md", &[][..], Family::Claude, [0, 0], "r1"),
                ("docs/readme.md", &[][..], Family::Claude, [1, 0], "r2"),
                ("docs/readme.md", &[][..], Family::Kimi, [0, 0], "r2"),
                (
                    "docs/readme.md",
                    &[][..],
                    Family::Claude,
                    [2, 2],
                    "reviewer pool full",
                ),
                ("src/lib.rs", &[][..], Family::Claude, [0, 0], "r2"),
                ("sensitive/gate.rs", &[][..], Family::Claude, [0, 0], "r1"),
                (
                    "docs/readme.md",
                    &["tier-3"][..],
                    Family::Kimi,
                    [0, 0],
                    "no eligible reviewer",
                ),
            ][..],
        ),
        (
            &lander,
            &migration.lander,
            &[
                ("docs/readme.md", &[][..], Family::Claude, [0, 0], "r2"),
                (
                    "src/lib.rs",
                    &[][..],
                    Family::Claude,
                    [0, 0],
                    "no eligible reviewer",
                ),
                ("sensitive/gate.rs", &[][..], Family::Claude, [0, 0], "r2"),
            ][..],
        ),
        (
            &untiered,
            &fallback.controller,
            &[("src/lib.rs", &["tier-3"][..], Family::Claude, [0, 0], "r1")][..],
        ),
        (
            &manual,
            &fallback.lander,
            &[(
                "src/lib.rs",
                &[][..],
                Family::Claude,
                [0, 0],
                "manual routing",
            )][..],
        ),
    ] {
        let mut original = legacy.clone();
        original.review_pools = source.github.review_pools.clone();
        let mut staged = legacy.clone();
        staged.gates = policy.gate.clone();
        staged.spec_repos = policy.spec_repos.clone();
        staged.review_pools = policy.review_pools.clone();
        for pool in staged.review_pools.values_mut() {
            for list in std::iter::once(&mut pool.seats).chain(
                [&mut pool.tier1, &mut pool.tier2, &mut pool.tier3]
                    .into_iter()
                    .flatten(),
            ) {
                list.retain(|seat| {
                    policy
                        .cells
                        .iter()
                        .any(|cell| cell.role == Role::Reviewer && &cell.seat == seat)
                });
            }
        }
        for &(path, labels, family, loads, expected) in cases {
            let mut actions = Vec::new();
            for mut settings in [original.clone(), staged.clone()] {
                let fx = Fixture::new(&["alpha"]);
                script(&fx, FIRST, path, labels);
                let mut infos = Vec::new();
                let mut f = facts(
                    &mut settings,
                    &mut infos,
                    &[(7, FIRST, BRANCH)],
                    &[(980, BRANCH)],
                );
                f.hosts[0].seats[0].family = family;
                for (index, load) in loads.into_iter().enumerate() {
                    let seat = f.hosts[0].seats[index].seat.clone();
                    for slot in 0..load {
                        f.history
                            .pulls
                            .entry(TaskKey {
                                repo: "alpha".into(),
                                issue: 10 + (2 * index + slot) as u64,
                            })
                            .or_default()
                            .older_pending
                            .insert(seat.clone());
                    }
                }
                let action = fx.run(f.plan(&fx.gh, &ready(980, FIRST))).await.unwrap();
                let result = match &action {
                    Action::Review { to, .. } => to.as_str(),
                    Action::Forward { to, ready } => {
                        assert_eq!(*to, f.settings.controller);
                        ready
                            .as_ref()
                            .map_or("manual routing", |handoff| handoff.reason.text())
                    }
                    other => panic!("{other:?}"),
                };
                assert_eq!(result, expected, "{path} {labels:?}, load {loads:?}");
                actions.push(serde_json::to_value(action).unwrap());
            }
            assert_eq!(actions[0], actions[1]);
        }
    }
}

#[tokio::test]
async fn sensitive_task_risk_raises_the_review_tier() {
    use hgl_ai_proto::{CAP_VERSION, Capability, Complexity, Risk};

    for (risk, expected) in [(Risk::Ordinary, "r1"), (Risk::Sensitive, "r2")] {
        let fx = Fixture::new(&["alpha"]);
        let (mut s, mut infos) = (settings(&fx), Vec::new());
        script_with_issue_labels(
            &fx,
            FIRST,
            "docs/readme.md",
            &[],
            &["complexity:standard", &format!("risk:{}", risk.as_str())],
        );
        let mut f = facts(&mut s, &mut infos, &[(7, FIRST, BRANCH)], &[(980, BRANCH)]);
        let capability = |seat: &str, risk| Capability {
            v: CAP_VERSION,
            seat: Seat::new(seat).unwrap(),
            role: Role::Reviewer,
            complexity: Some(Complexity::Standard),
            risk: Some(risk),
            family: None,
        };
        f.capabilities = vec![
            capability("r1", Risk::Ordinary),
            capability("r2", Risk::Sensitive),
        ];
        let action = fx.run(f.plan(&fx.gh, &ready(980, FIRST))).await.unwrap();
        assert!(
            matches!(&action, Action::Review { to, .. } if to.as_str() == expected),
            "risk {risk}: {action:?}"
        );
    }
}

#[tokio::test]
async fn a_raised_tier_retargets_the_review_at_the_new_head() {
    // r2 reviewed the first head. Keep it on the second head only if tier 3 includes it.
    for (frontier, answered, expected) in [
        (vec!["r1"], false, "r1"),
        (vec!["r1"], true, "r1"),
        (vec!["r1", "r2"], false, "r2"),
        (vec!["r1", "r2"], true, "r2"),
    ] {
        let fx = Fixture::new(&["alpha"]);
        let (mut s, mut infos) = (settings(&fx), Vec::new());
        let pool = s.review_pools.get_mut("alpha").unwrap();
        pool.tier2 = Some(seats(&["r2"]));
        pool.tier3 = Some(seats(&frontier));
        script(&fx, FIRST, "src/lib.rs", &[]);
        let mut f = facts(&mut s, &mut infos, &[(7, FIRST, BRANCH)], &[(980, BRANCH)]);
        let n = ready(980, FIRST);
        let action = fx.run(f.plan(&fx.gh, &n)).await.unwrap();
        let request = review_note(&f.settings.coord_seat, &action, &n, "");
        assert_eq!(request.recipient.as_str(), "r2");
        f.history.record(
            StreamNote::new(1, request),
            None,
            &f.pulls,
            f.settings,
            &f.hosts,
        );
        let prior_seat = Seat::new("r2").unwrap();
        if answered {
            f.history
                .pulls
                .get_mut(&TaskKey {
                    repo: "alpha".into(),
                    issue: 7,
                })
                .unwrap()
                .receipts
                .insert((FIRST.into(), prior_seat.clone()), (2, Verdict::Clean));
        }
        // The push: the forge has the second head, with a sensitive path and tier 2.
        script(&fx, SECOND, "sensitive/gate.rs", &["tier-2"]);
        let mut pushed = f.pulls[0].pr.clone();
        pushed.row.head = SECOND.into();
        f.pulls[0].pr = &pushed;
        f.history.keep_current(&f.pulls);
        let n = ready(980, SECOND);
        let action = fx.run(f.plan(&fx.gh, &n)).await.unwrap();
        let Action::Review { retargets, .. } = &action else {
            panic!("expected a review, got {action:?}");
        };
        assert_eq!(*retargets, (!answered).then(|| (prior_seat, FIRST.into())));
        let request = review_note(&f.settings.coord_seat, &action, &n, "");
        assert_eq!(request.head.as_deref(), Some(SECOND));
        assert_eq!(request.recipient.as_str(), expected);
    }
}

#[tokio::test]
async fn only_an_omitted_tier_can_use_the_fallback() {
    for (tier, family, expected) in [
        (None, Family::Claude, Some("r2")),
        (Some(seats(&[])), Family::Claude, None),
        (Some(seats(&["offline"])), Family::Claude, None),
        (Some(seats(&["r1"])), Family::Kimi, None),
    ] {
        let fx = Fixture::new(&["alpha"]);
        let (mut s, mut infos) = (settings(&fx), Vec::new());
        let pool = s.review_pools.get_mut("alpha").unwrap();
        pool.tier1 = tier;
        pool.seats = seats(&["r2"]);
        script(&fx, FIRST, "docs/readme.md", &[]);
        let mut f = facts(&mut s, &mut infos, &[(7, FIRST, BRANCH)], &[(980, BRANCH)]);
        f.hosts[0].seats[0].family = family;
        let action = fx.run(f.plan(&fx.gh, &ready(980, FIRST))).await.unwrap();
        match action {
            Action::Review { to, .. } => assert_eq!(Some(to.as_str()), expected),
            Action::Forward { to, .. } => {
                assert_eq!(to, f.settings.controller);
                assert!(expected.is_none());
            }
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn tiered_review_refuses_an_intervening_push_main_move_or_risk_raise() {
    // Holds the credential the settings name; each case has a fixture of its own.
    let base = Fixture::new(&["alpha"]);
    let (mut s, mut infos) = (settings(&base), Vec::new());
    let f = facts(&mut s, &mut infos, &[(7, FIRST, BRANCH)], &[(980, BRANCH)]);
    // The pull request or main moves just before the `n`th read of `path`.
    let moves_before = |fx: &Fixture, path: &'static str, n, moved: fn(&mut Repo)| {
        let api = fx.api.clone();
        fx.api.on(
            Method::Get,
            path,
            n,
            Hook::Before(Box::new(move || api.set(moved))),
        );
    };
    for case in ["push", "main", "risk"] {
        let fx = Fixture::new(&["alpha"]);
        let risk_raised = case == "risk";
        script(
            &fx,
            FIRST,
            "sensitive/gate.rs",
            if risk_raised { &["risk-high"] } else { &[] },
        );
        // As on GitHub: the push is seen by the tier's second look at the pull request
        // (its sixth read here, after the files and the task's labels), the main move by
        // the second read of main.
        let (path, n) = match case {
            "push" => (format!("repos/{}/pulls/7", f.settings.full("alpha")), 6),
            "main" => (
                format!("repos/{}/branches/main", f.settings.full("alpha")),
                2,
            ),
            _ => (String::new(), 0),
        };
        match case {
            "push" => moves_before(&fx, "pulls/7", n, |r| {
                r.commit(SECOND, MAIN);
                r.pulls.get_mut(&7).unwrap().head = SECOND.into();
            }),
            "main" => moves_before(&fx, "branches/main", n, |r| r.main = SECOND.into()),
            _ => {}
        }
        let action = fx.run(f.plan(&fx.gh, &ready(980, FIRST))).await.unwrap();
        let Action::Forward { to, ready } = action else {
            panic!("expected a controller handoff, got {action:?}");
        };
        assert_eq!(to, f.settings.controller);
        if risk_raised {
            assert!(matches!(
                ready,
                Some(ReadyHandoff {
                    pr: 7,
                    reason: ReadyReason::RiskHigh,
                    ..
                })
            ));
        } else {
            assert!(ready.is_none());
            // The read that saw the move was the last: routing stopped there.
            let calls = fx.api.calls();
            assert_eq!(calls.last().unwrap().path, path, "{case}");
            assert_eq!(calls.iter().filter(|c| c.path == path).count(), n, "{case}");
        }
    }
}

#[tokio::test]
async fn sol_cannot_bypass_an_empty_tier_or_risk_escalation() {
    for labels in [vec!["tier-3"], vec!["risk-high"]] {
        let fx = Fixture::new(&["alpha"]);
        let (mut s, mut infos) = (settings(&fx), Vec::new());
        s.review_pools.get_mut("alpha").unwrap().tier3 = Some(Vec::new());
        script(&fx, FIRST, "docs/readme.md", &labels);
        let mut f = facts(&mut s, &mut infos, &[(7, FIRST, BRANCH)], &[(980, BRANCH)]);
        f.trees[0].families = vec![Family::Gpt];
        let seat = &mut f.hosts[0].seats[0];
        seat.family = Family::Gpt;
        seat.model = "gpt-6.2-sol".into();
        let action = fx.run(f.plan(&fx.gh, &ready(980, FIRST))).await.unwrap();
        assert!(matches!(action, Action::Forward { .. }), "{action:?}");
    }
}
