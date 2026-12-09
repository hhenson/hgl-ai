use super::*;
use crate::exec::fake::FakeGh;
use serde_json::{Value, json};

const FIRST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SECOND: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const MAIN: &str = "cccccccccccccccccccccccccccccccccccccccc";
const BRANCH: &str = "codex/q980-fix";

fn seats(names: &[&str]) -> Vec<Seat> {
    names.iter().map(|name| Seat::new(*name).unwrap()).collect()
}

fn settings() -> Settings {
    let mut s = crate::testutil::settings();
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

fn pr(s: &Settings, head: &str, labels: &[&str]) -> Value {
    let mut pr = crate::testutil::tiered_pr(s, head, MAIN, labels);
    pr["head"]["ref"] = BRANCH.into();
    for side in ["base", "head"] {
        pr[side]["repo"]["full_name"] = s.full("alpha").into();
    }
    pr
}

fn script(gh: FakeGh, s: &Settings, head: &str, path: &str, labels: &[&str]) -> FakeGh {
    script_with_issue_labels(gh, s, head, path, labels, &[])
}

fn script_with_issue_labels(
    gh: FakeGh,
    s: &Settings,
    head: &str,
    path: &str,
    labels: &[&str],
    issue_labels: &[&str],
) -> FakeGh {
    let files = json!({"files": [{
        "filename": path, "status": "modified", "additions": 1, "deletions": 0
    }]});
    let issue = json!({
        "number": 980,
        "state": "open",
        "labels": issue_labels.iter().map(|name| json!({"name": name})).collect::<Vec<_>>(),
        "repository_url": format!("https://api.github.com/repos/{}", s.full("alpha"))
    });
    let links = json!({"data": {"repository": {"pullRequest": {"closingIssuesReferences": {"pageInfo": {"hasNextPage": false}, "nodes": []}}}}});
    gh.on(
        "git/ref/heads/main",
        &json!({"object": {"sha": MAIN}}).to_string(),
    )
    .on("pulls/7", &pr(s, head, labels).to_string())
    .on(
        &format!("compare/{MAIN}...{head}?per_page=1"),
        &files.to_string(),
    )
    .on("closingIssuesReferences", &links.to_string())
    .on("/events?per_page=100", "[]")
    .on("issues/980", &issue.to_string())
    .on("git/commits/", "{}")
}

#[tokio::test]
async fn selects_the_computed_tier_and_honors_higher_labels() {
    for (path, labels, expected) in [
        ("docs/readme.md", vec![], "r1"),
        ("src/lib.rs", vec![], "r1"),
        ("sensitive/gate.rs", vec!["tier-1"], "r2"),
        ("docs/readme.md", vec!["tier-3"], "r2"),
    ] {
        let (mut s, mut infos) = (settings(), Vec::new());
        let gh = script(FakeGh::default(), &s, FIRST, path, &labels);
        let f = facts(&mut s, &mut infos, &[(7, FIRST, BRANCH)], &[(980, BRANCH)]);
        let action = f.plan(&gh, &ready(980, FIRST)).await.unwrap();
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

    let mut legacy = settings();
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
                ("docs/readme.md", &[][..], Family::Gpt, [0, 0], "r2"),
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
                    Family::Gpt,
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
                let gh = script(FakeGh::default(), &settings, FIRST, path, labels);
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
                let action = f.plan(&gh, &ready(980, FIRST)).await.unwrap();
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
        let (mut s, mut infos) = (settings(), Vec::new());
        let gh = script_with_issue_labels(
            FakeGh::default(),
            &s,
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
        let action = f.plan(&gh, &ready(980, FIRST)).await.unwrap();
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
        let (mut s, mut infos) = (settings(), Vec::new());
        let pool = s.review_pools.get_mut("alpha").unwrap();
        pool.tier2 = Some(seats(&["r2"]));
        pool.tier3 = Some(seats(&frontier));
        let first = script(FakeGh::default(), &s, FIRST, "src/lib.rs", &[]);
        let next = script(
            FakeGh::default(),
            &s,
            SECOND,
            "sensitive/gate.rs",
            &["tier-2"],
        );
        let mut f = facts(&mut s, &mut infos, &[(7, FIRST, BRANCH)], &[(980, BRANCH)]);
        let n = ready(980, FIRST);
        let action = f.plan(&first, &n).await.unwrap();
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
        let mut pushed = f.pulls[0].pr.clone();
        pushed.row.head = SECOND.into();
        f.pulls[0].pr = &pushed;
        f.history.keep_current(&f.pulls);
        let n = ready(980, SECOND);
        let action = f.plan(&next, &n).await.unwrap();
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
        (Some(seats(&["r1"])), Family::Gpt, None),
    ] {
        let (mut s, mut infos) = (settings(), Vec::new());
        let pool = s.review_pools.get_mut("alpha").unwrap();
        pool.tier1 = tier;
        pool.seats = seats(&["r2"]);
        let gh = script(FakeGh::default(), &s, FIRST, "docs/readme.md", &[]);
        let mut f = facts(&mut s, &mut infos, &[(7, FIRST, BRANCH)], &[(980, BRANCH)]);
        f.hosts[0].seats[0].family = family;
        let action = f.plan(&gh, &ready(980, FIRST)).await.unwrap();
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
    let (mut s, mut infos) = (settings(), Vec::new());
    let first = pr(&s, FIRST, &[]).to_string();
    let stale = [
        FakeGh::default()
            .once("pulls/7", &first)
            .on("pulls/7", &pr(&s, SECOND, &[]).to_string()),
        FakeGh::default()
            .once(
                "git/ref/heads/main",
                &json!({"object":{"sha":MAIN}}).to_string(),
            )
            .on(
                "git/ref/heads/main",
                &json!({"object":{"sha":SECOND}}).to_string(),
            ),
    ];
    let risk = FakeGh::default().on("pulls/7", &pr(&s, FIRST, &["risk-high"]).to_string());
    let f = facts(&mut s, &mut infos, &[(7, FIRST, BRANCH)], &[(980, BRANCH)]);
    for (gh, risk_raised) in stale
        .into_iter()
        .map(|gh| (gh, false))
        .chain([(risk, true)])
    {
        let gh = script(gh, f.settings, FIRST, "sensitive/gate.rs", &[]);
        let action = f.plan(&gh, &ready(980, FIRST)).await.unwrap();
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
        }
    }
}
