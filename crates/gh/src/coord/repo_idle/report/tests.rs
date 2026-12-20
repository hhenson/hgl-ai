//! Fixed fixtures for seats, trees, holds and caps; no hub, forge, clock or sleep.
use super::*;
use hgl_ai_config::Config;
use hgl_ai_proto::HostRecord;
use hgl_ai_proto::dispatch_hold::{Hold, Holds};
use serde_json::json;

fn seat(name: &str) -> Seat {
    Seat::new(name).unwrap()
}

fn tree(host: &str, seat: &str, repo: &str, issue: u64, review: bool) -> TreeRecord {
    serde_json::from_value(json!({
        "host": host, "seat": seat, "task": {"repo": repo, "issue": issue},
        "review": review, "path": "p", "branch": format!("b{issue}"),
        "created_at": "20261219T120000Z",
    }))
    .unwrap()
}

fn settings(seats: &[&str], caps: &[(&str, u32)]) -> Settings {
    let mut cfg = Config::new("test");
    cfg.github.implementor_pool.seats = seats.iter().map(|s| seat(s)).collect();
    let mut s = Settings::from_config(&cfg).unwrap();
    s.open_pr_caps = caps.iter().map(|(r, c)| ((*r).to_owned(), *c)).collect();
    s
}

/// One host serving implementors `names`; `turn` names the ones in a turn.
fn fleet(names: &[&str], turn: &[&str], trees: Vec<TreeRecord>, holds: Holds) -> Fleet {
    let seats: Vec<_> = names
        .iter()
        .map(|n| {
            let mut s = json!({"seat": n, "role": "implementor", "runtime": "codex",
                "family": "gpt", "model": "m"});
            if turn.contains(n) {
                s["turn"] = json!({"started_at": "now"});
            }
            s
        })
        .collect();
    let host: HostRecord = serde_json::from_value(json!({
        "host": "linux1", "memcap_gb": 1, "work_root_free_gb": 1, "updated_at": "now",
        "seats": seats,
    }))
    .unwrap();
    Fleet {
        hosts: vec![host],
        trees,
        caps: Vec::new(),
        holds,
        rotation: BTreeMap::new(),
    }
}

fn row(cap: u32, count: usize) -> capacity::Row {
    capacity::Row {
        cap: Some(cap),
        count,
        ..Default::default()
    }
}

fn names(report: &Report) -> Vec<&str> {
    report.idle.iter().map(|i| i.seat.as_str()).collect()
}

fn why<'a>(report: &'a Report, name: &str) -> &'a str {
    &report
        .busy
        .iter()
        .find(|b| b.seat.as_str() == name)
        .unwrap_or_else(|| panic!("{name} is not busy"))
        .why
}

fn held_by(entries: &[(&str, &[(&str, u64)])]) -> BTreeMap<Seat, Vec<Held>> {
    entries
        .iter()
        .map(|(name, tasks)| {
            (
                seat(name),
                tasks
                    .iter()
                    .map(|(repo, issue)| Held {
                        task: TaskKey {
                            repo: (*repo).into(),
                            issue: *issue,
                        },
                        assigned_only: false,
                        pr: None,
                    })
                    .collect(),
            )
        })
        .collect()
}

fn key(repo: &str, issue: u64) -> TaskKey {
    TaskKey {
        repo: repo.into(),
        issue,
    }
}

fn run(
    s: &Settings,
    f: &Fleet,
    held: &BTreeMap<Seat, Vec<Held>>,
    blocked: &[TaskKey],
    repos: Vec<RepoSlots>,
) -> Report {
    assemble(
        s,
        f,
        held,
        &blocked.iter().cloned().collect(),
        &BTreeMap::new(),
        repos,
        false,
    )
}

#[test]
fn held_tasks_are_the_trees_round_limit_counts_plus_assignments() {
    let trees = vec![
        tree("linux1", "w1", "hgl-ai", 10, false),
        // A reviewer's tree is not work.
        tree("linux1", "w4", "hgl-ai", 10, true),
        // No host is special: a tree on any host holds, as `round_limit` counts it.
        tree("retired", "w5", "hgl-ai", 12, false),
    ];
    let pending: Vec<Assignment> = serde_json::from_value(json!([
        {"task": {"repo": "hgl-ai", "issue": 20}, "seat": "w2", "seq": 5, "class": null},
        {"task": {"repo": "hgl-ai", "issue": 20}, "seat": "w2", "seq": 6, "class": null},
        // The tree already holds this one.
        {"task": {"repo": "hgl-ai", "issue": 10}, "seat": "w1", "seq": 7, "class": null},
    ]))
    .unwrap();
    let held = held_tasks(&trees, &pending);
    let names = |seat_name: &str| {
        held[&seat(seat_name)]
            .iter()
            .map(Held::name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names("w1"), ["hgl-ai#10"]);
    assert_eq!(names("w2"), ["hgl-ai#20 (assigned)"]);
    assert_eq!(names("w5"), ["hgl-ai#12"]);
    assert!(!held.contains_key(&seat("w4")));
}

#[test]
fn a_tree_whose_task_closed_with_its_pull_request_open_still_holds() {
    // `held_tasks` reads no issue state: `cap::observe` already reconciled the trees and
    // keeps a closed issue's task while its pull request is open.
    let held = held_tasks(&[tree("linux1", "w1", "hgl-ai", 10, false)], &[]);
    let s = settings(&["w1"], &[("hgl-ai", 8)]);
    let f = fleet(&["w1"], &[], Vec::new(), Holds::default());
    let r = run(
        &s,
        &f,
        &held,
        &[],
        vec![slots("hgl-ai", 8, Some(&row(8, 6)), false)],
    );
    assert!(r.idle.is_empty() && r.pairs.is_empty());
    assert_eq!(why(&r, "w1"), "holds hgl-ai#10");
}

#[test]
fn a_seat_holding_only_blocked_tasks_is_parked_and_never_paired() {
    let s = settings(&["w1", "w2", "w3"], &[("hgl-ai", 8)]);
    let f = fleet(&["w1", "w2", "w3"], &[], Vec::new(), Holds::default());
    let held = held_by(&[
        ("w1", &[("hgl-ai", 9)]),
        ("w2", &[("hgl-ai", 8), ("hgl-ai", 7)]),
    ]);
    // w1 holds only a blocked task; w2 holds a blocked and an unblocked one.
    let blocked = [key("hgl-ai", 9), key("hgl-ai", 8)];
    let mut s2 = s;
    s2.implementor_pool.max_active = 1;
    let r = run(
        &s2,
        &f,
        &held,
        &blocked,
        vec![slots("hgl-ai", 8, Some(&row(8, 6)), false)],
    );
    assert_eq!(names(&r), ["w3"]);
    assert_eq!(
        r.parked,
        [ParkedSeat {
            seat: seat("w1"),
            family: Family::Gpt,
            holds: vec!["blocked hgl-ai#9".into()],
        }]
    );
    assert_eq!(why(&r, "w2"), "holds hgl-ai#8, hgl-ai#7");
    assert_eq!(
        r.pairs,
        [Pair {
            seat: seat("w3"),
            repo: "hgl-ai".into()
        }]
    );
    let text = r.to_string();
    assert!(text.contains("parked seats (needs --second-task): w1 (gpt) holds blocked hgl-ai#9\n"));
}

#[test]
fn an_assigned_task_or_a_held_hold_never_parks() {
    let s = settings(&["w1", "w2"], &[("hgl-ai", 8)]);
    let holds = Holds {
        next: 2,
        holds: vec![Hold {
            id: 1,
            host: None,
            seats: vec![seat("w2")],
            reason: "maintenance".into(),
            by: "operator".into(),
            at: "20261219T120000Z".into(),
        }],
    };
    let f = fleet(&["w1", "w2"], &[], Vec::new(), holds);
    let mut held = held_by(&[("w2", &[("hgl-ai", 9)])]);
    held.insert(
        seat("w1"),
        vec![Held {
            task: key("hgl-ai", 5),
            assigned_only: true,
            pr: None,
        }],
    );
    let blocked = [key("hgl-ai", 9), key("hgl-ai", 5)];
    let r = run(&s, &f, &held, &blocked, Vec::new());
    assert!(r.parked.is_empty() && r.idle.is_empty());
    assert_eq!(why(&r, "w1"), "holds hgl-ai#5 (assigned)");
    assert_eq!(why(&r, "w2"), "dispatch hold #1");
}

#[test]
fn only_seats_without_turn_hold_or_task_are_idle() {
    let s = settings(&["w1", "w2", "w3", "w4", "w5"], &[("hgl-ai", 8)]);
    let holds = Holds {
        next: 4,
        holds: vec![Hold {
            id: 3,
            host: None,
            seats: vec![seat("w4")],
            reason: "maintenance".into(),
            by: "operator".into(),
            at: "20261219T120000Z".into(),
        }],
    };
    let f = fleet(&["w1", "w2", "w3", "w4", "w5"], &["w2"], Vec::new(), holds);
    let held = held_by(&[("w3", &[("hgl-ai", 9)])]);
    let r = run(
        &s,
        &f,
        &held,
        &[],
        vec![slots("hgl-ai", 8, Some(&row(8, 6)), false)],
    );
    assert_eq!(names(&r), ["w1", "w5"]);
    assert_eq!(why(&r, "w2"), "live turn");
    assert_eq!(why(&r, "w3"), "holds hgl-ai#9");
    assert_eq!(why(&r, "w4"), "dispatch hold #3");
}

#[test]
fn a_seat_outside_the_pool_is_not_idle() {
    let s = settings(&["w1"], &[("hgl-ai", 8)]);
    let f = fleet(&["w1", "w9"], &[], Vec::new(), Holds::default());
    let r = run(&s, &f, &BTreeMap::new(), &[], Vec::new());
    assert_eq!(names(&r), ["w1"]);
    assert_eq!(why(&r, "w9"), "outside the enabled implementor pool");
}

#[test]
fn max_active_allows_a_second_task() {
    let mut s = settings(&["w1"], &[]);
    s.implementor_pool.max_active = 2;
    let f = fleet(&["w1"], &[], Vec::new(), Holds::default());
    let held = held_by(&[("w1", &[("hgl-ai", 9)])]);
    assert_eq!(names(&run(&s, &f, &held, &[], Vec::new())), ["w1"]);
    let two = held_by(&[("w1", &[("hgl-ai", 9), ("hgl-ai", 8)])]);
    assert!(run(&s, &f, &two, &[], Vec::new()).idle.is_empty());
    s.implementor_pool.max_active = 0;
    let r = run(&s, &f, &BTreeMap::new(), &[], Vec::new());
    assert_eq!(why(&r, "w1"), "disabled by max_active");
}

#[test]
fn pairs_cross_idle_seats_with_repos_that_have_a_free_slot() {
    let s = settings(
        &["w1", "w2"],
        &[("compiler", 6), ("hgl-ai", 8), ("plugin", 2)],
    );
    let f = fleet(&["w1", "w2"], &[], Vec::new(), Holds::default());
    let repos = vec![
        slots("compiler", 6, Some(&row(6, 5)), false),
        slots("hgl-ai", 8, Some(&row(8, 6)), false),
        slots("plugin", 2, Some(&row(2, 2)), false),
    ];
    let r = run(&s, &f, &BTreeMap::new(), &[], repos);
    let pairs: Vec<_> = r
        .pairs
        .iter()
        .map(|p| format!("{}:{}", p.repo, p.seat))
        .collect();
    assert_eq!(
        pairs,
        ["compiler:w1", "compiler:w2", "hgl-ai:w1", "hgl-ai:w2"]
    );
    assert_eq!(r.repos[2].free, 0);
}

#[test]
fn intake_seats_narrow_a_repository_and_drain_empties_the_pairs() {
    let mut s = settings(&["w1", "w2"], &[("hgl-ai", 8)]);
    s.intake_seats = BTreeMap::from([("hgl-ai".into(), [seat("w2")].into())]);
    let f = fleet(&["w1", "w2"], &[], Vec::new(), Holds::default());
    let repos = || vec![slots("hgl-ai", 8, Some(&row(8, 6)), false)];
    let r = run(&s, &f, &BTreeMap::new(), &[], repos());
    assert_eq!(names(&r), ["w1", "w2"]);
    assert_eq!(
        r.pairs,
        [Pair {
            seat: seat("w2"),
            repo: "hgl-ai".into()
        }]
    );
    let drain = assemble(
        &s,
        &f,
        &BTreeMap::new(),
        &BTreeSet::new(),
        &BTreeMap::new(),
        repos(),
        true,
    );
    assert!(drain.pairs.is_empty() && drain.draining);
}

#[test]
fn an_unread_count_offers_no_slot() {
    let none = slots("hgl-ai", 8, None, false);
    assert_eq!((none.open, none.free), (None, 0));
    assert!(none.unread.as_deref().unwrap().starts_with("cap not read"));
    let mismatch = slots("hgl-ai", 8, Some(&row(4, 1)), false);
    assert_eq!((mismatch.open, mismatch.free), (None, 0));
    assert!(mismatch.unread.is_some());
}

#[test]
fn the_tick_note_text_and_json_are_fixed() {
    let s = settings(&["w1", "w2", "w3"], &[("compiler", 6), ("hgl-ai", 8)]);
    let f = fleet(&["w1", "w2", "w3"], &["w3"], Vec::new(), Holds::default());
    let held = held_by(&[("w2", &[("hgl-ai", 9)])]);
    let repos = vec![
        slots("compiler", 6, Some(&row(6, 6)), false),
        slots("hgl-ai", 8, Some(&row(8, 6)), false),
    ];
    let r = run(&s, &f, &held, &[], repos);
    assert_eq!(
        r.to_string(),
        "idle seats: w1 (gpt)\n\
         busy seats: w2 holds hgl-ai#9, w3 live turn\n\
         open PRs: compiler 6/6 (0 free), hgl-ai 6/8 (2 free)\n\
         dispatchable now: hgl-ai <- w1\n"
    );
    assert_eq!(
        serde_json::to_value(&r).unwrap(),
        json!({
            "draining": false,
            "idle": [{"seat": "w1", "family": "gpt"}],
            "busy": [{"seat": "w2", "why": "holds hgl-ai#9"}, {"seat": "w3", "why": "live turn"}],
            "repos": [
                {"repo": "compiler", "cap": 6, "open": 6, "free": 0},
                {"repo": "hgl-ai", "cap": 8, "open": 6, "free": 2},
            ],
            "pairs": [{"seat": "w1", "repo": "hgl-ai"}],
        })
    );
    let empty = assemble(
        &s,
        &f,
        &BTreeMap::new(),
        &BTreeSet::new(),
        &BTreeMap::new(),
        Vec::new(),
        true,
    );
    assert!(
        empty
            .to_string()
            .ends_with("dispatchable now: none (mode drain)\n")
    );
}

fn issue(state: &str, labels: &[&str]) -> IssueSummary {
    IssueSummary {
        number: 1,
        title: None,
        state: state.into(),
        is_pull_request: false,
        labels: labels.iter().map(|l| (*l).to_owned()).collect(),
        body: None,
        author: None,
        created_at: None,
    }
}

#[test]
fn only_an_open_issue_with_the_blocked_label_is_blocked() {
    let labels = hgl_ai_config::WorkLabels::defaults();
    let blocked = labels.name(WorkLabel::Blocked).to_owned();
    let found = |r| is_blocked(r, labels);
    assert!(found(Ok(Some(issue("open", &[blocked.as_str()])))));
    assert!(!found(Ok(Some(issue("open", &["priority"])))));
    assert!(!found(Ok(Some(issue("closed", &[blocked.as_str()])))));
    assert!(!found(Ok(None)));
    assert!(!found(Err(crate::invalid("down"))));
}

#[test]
fn only_a_closed_issue_is_closed() {
    let found = |r, n| is_closed(r, n);
    assert!(found(Ok(Some(issue("closed", &[]))), 1));
    assert!(!found(Ok(Some(issue("closed", &[]))), 2));
    assert!(!found(Ok(Some(issue("open", &[]))), 1));
    assert!(!found(Ok(None), 1));
    assert!(!found(Err(crate::invalid("down")), 1));
}

#[test]
fn closed_assignments_of_unreconciled_repos_leave_the_seat_idle_but_unpaired() {
    let s = settings(&["w1", "w2"], &[("a", 4), ("b", 4)]);
    let assigned = |seat: &str, issue: u64| -> Assignment {
        serde_json::from_value(json!({
            "task": {"repo": "a", "issue": issue}, "seat": seat, "seq": issue, "class": null,
        }))
        .unwrap()
    };
    // w1 holds a stale assignment of closed a#7; w2 has a tree of closed a#8 and an
    // assignment of closed a#9.
    let held = held_tasks(
        &[tree("linux1", "w2", "a", 8, false)],
        &[assigned("w1", 7), assigned("w2", 9)],
    );
    let closed = BTreeSet::from([key("a", 7), key("a", 8), key("a", 9)]);
    let (held, unsettled) = settle(&s, held, &closed);
    assert!(!held.contains_key(&seat("w1")));
    let w2: Vec<_> = held[&seat("w2")].iter().map(Held::name).collect();
    assert_eq!(w2, ["a#8"]);
    // Dispatch still counts both closed assignments while the repository is unreconciled.
    assert_eq!(
        unsettled,
        BTreeMap::from([(seat("w1"), vec!["a#7".to_owned()])])
    );

    let f = fleet(&["w1", "w2"], &[], Vec::new(), Holds::default());
    let repos = vec![slots("b", 4, Some(&row(4, 0)), false)];
    let r = assemble(&s, &f, &held, &BTreeSet::new(), &unsettled, repos, false);
    assert_eq!(names(&r), ["w1"]);
    assert!(r.pairs.is_empty());
    assert_eq!(r.unsettled.len(), 1);
    let text = r.to_string();
    assert!(!text.contains("(assigned)"));
    assert!(text.contains("idle but unpaired (closed, not yet reconciled): w1 a#7"));
    assert!(text.contains("dispatchable now: none"));
}

fn assigned_on(seat: &str, repo: &str, issue: u64, branch: Option<&str>) -> Assignment {
    serde_json::from_value(json!({
        "task": {"repo": repo, "issue": issue}, "seat": seat, "seq": issue, "class": null,
        "branch": branch,
    }))
    .unwrap()
}

/// A queued assignment of generation `seq`, optionally still in flight to its bridge.
fn queued(issue: u64, seq: u64, branch: &str, in_flight: bool) -> Assignment {
    serde_json::from_value(json!({
        "task": {"repo": "a", "issue": issue}, "seat": "w1", "seq": seq, "class": null,
        "branch": branch, "in_flight": in_flight,
    }))
    .unwrap()
}

/// What `held_tasks` and `bind_pulls` name for the seat's holds in `a`.
fn bound(pending: &[Assignment], pulls: &[(u64, &str, bool)]) -> Vec<String> {
    let s = settings(&["w1"], &[("a", 4)]);
    let rows = BTreeMap::from([("a".to_owned(), row_of_pulls(Some(4), pulls))]);
    let mut seen = Observed::default();
    seen.absorb(&s, "a", &[], pending, &rows);
    let mut held = held_tasks(&seen.trees, &seen.pending);
    bind_pulls(&mut held, &seen.trees, &seen.pending, &seen.rows);
    held[&seat("w1")].iter().map(Held::name).collect()
}

/// A snapshot row with open pull requests `(number, branch, owner)`.
fn row_of_pulls(cap: Option<u32>, pulls: &[(u64, &str, bool)]) -> capacity::Row {
    let pulls: Vec<_> = pulls
        .iter()
        .map(|(number, branch, owner)| {
            json!({"number": number, "head": "h", "branch": branch, "ready": false,
                "clean": false, "owner": owner, "reason": ""})
        })
        .collect();
    serde_json::from_value(json!({"cap": cap, "main": null, "count": pulls.len(),
        "pulls": pulls, "tasks": []}))
    .unwrap()
}

#[test]
fn only_assignments_of_unreconciled_repos_are_looked_up() {
    let s = settings(&["w1", "w2"], &[("a", 4), ("b", 4)]);
    let pending = [
        assigned_on("w1", "a", 7, Some("topic")),
        assigned_on("w1", "b", 4, None),
        assigned_on("w2", "x", 5, None),
    ];
    let trees = [tree("linux1", "w1", "a", 8, false)];
    // The observation of `a` read its row, where the closed a#7 is paired with open PR #22
    // (branch match); `b` has no row; a#8 has a tree.
    let rows = BTreeMap::from([(
        "a".to_owned(),
        row_of_pulls(Some(4), &[(22, "topic", false)]),
    )]);
    let mut seen = Observed::default();
    seen.absorb(&s, "a", &trees, &pending, &rows);
    seen.absorb(&s, "b", &trees, &pending, &rows);
    let held = held_tasks(&seen.trees, &seen.pending);
    let found = unreconciled(&held, &seen.rows);
    assert_eq!(found, BTreeSet::from([key("b", 4), key("x", 5)]));
    // Nothing closed to settle: the paired a#7 still limits w1.
    let (held, unsettled) = settle(&s, held, &BTreeSet::new());
    assert!(unsettled.is_empty());
    assert_eq!(held[&seat("w1")].len(), 3);
}

#[test]
fn a_cap_mismatch_leaves_a_row_unreconciled() {
    let s = settings(&["w1"], &[("a", 4)]);
    let rows = BTreeMap::from([("a".to_owned(), row_of_pulls(Some(9), &[]))]);
    let mut seen = Observed::default();
    seen.absorb(&s, "a", &[], &[assigned_on("w1", "a", 7, None)], &rows);
    assert!(seen.rows.is_empty());
}

#[test]
fn an_uncapped_row_with_a_matching_pull_still_holds_and_names_it() {
    // `a` has no cap; `b` is capped with room. w1 (max_active 1) holds the closed a#7
    // only through open PR #22, which the first observation's row for `a` pairs by branch.
    let s = settings(&["w1"], &[("b", 4)]);
    let pending = [assigned_on("w1", "a", 7, Some("topic"))];
    let rows = BTreeMap::from([
        ("a".to_owned(), row_of_pulls(None, &[(22, "topic", false)])),
        ("b".to_owned(), row_of_pulls(Some(4), &[])),
    ]);
    let mut seen = Observed::default();
    seen.absorb(&s, "b", &[], &pending, &rows);
    let mut held = held_tasks(&seen.trees, &seen.pending);
    bind_pulls(&mut held, &seen.trees, &seen.pending, &seen.rows);
    assert!(unreconciled(&held, &seen.rows).is_empty());
    let (held, unsettled) = settle(&s, held, &BTreeSet::new());
    assert!(unsettled.is_empty());
    let f = fleet(&["w1"], &[], Vec::new(), Holds::default());
    let repos = vec![slots("b", 4, rows.get("b"), false)];
    let r = assemble(&s, &f, &held, &BTreeSet::new(), &unsettled, repos, false);
    assert!(r.idle.is_empty() && r.pairs.is_empty());
    assert_eq!(why(&r, "w1"), "holds a#7 (PR #22)");
    assert!(!r.to_string().contains("(assigned)"));
}

#[test]
fn an_assignment_is_bound_to_its_pull_by_number_or_one_branch() {
    let s = settings(&["w1"], &[("a", 4)]);
    let pending = [
        assigned_on("w1", "a", 7, Some("topic")),
        assigned_on("w1", "a", 8, Some("twice")),
        assigned_on("w1", "a", 9, Some("none")),
        assigned_on("w1", "a", 10, Some("mine")),
        assigned_on("w1", "a", 11, None),
    ];
    let rows = BTreeMap::from([(
        "a".to_owned(),
        row_of_pulls(
            Some(4),
            &[
                (22, "topic", false),
                (23, "twice", false),
                (24, "twice", false),
                (25, "mine", true),
                (11, "other", false),
            ],
        ),
    )]);
    let mut seen = Observed::default();
    seen.absorb(&s, "a", &[], &pending, &rows);
    let mut held = held_tasks(&seen.trees, &seen.pending);
    bind_pulls(&mut held, &seen.trees, &seen.pending, &seen.rows);
    let names: Vec<_> = held[&seat("w1")].iter().map(Held::name).collect();
    // A branch two pulls share, an owner's pull and an unmatched branch bind nothing.
    assert_eq!(
        names,
        [
            "a#10 (assigned)",
            "a#11 (PR #11)",
            "a#7 (PR #22)",
            "a#8 (assigned)",
            "a#9 (assigned)",
        ]
    );
}

#[test]
fn competing_generations_and_shared_pulls_bind_nothing_as_recount_pairs_none() {
    let topic = [(22, "topic", false)];
    // A queued sendback naming another branch leaves the task with two names.
    assert_eq!(
        bound(
            &[queued(7, 1, "topic", false), queued(7, 2, "other", false)],
            &topic
        ),
        ["a#7 (assigned)"]
    );
    // An in-flight generation is ignored while the task is admitted by a queued one.
    assert_eq!(
        bound(
            &[queued(7, 1, "topic", false), queued(7, 2, "other", true)],
            &topic
        ),
        ["a#7 (PR #22)"]
    );
    // Two tasks naming one branch cannot both take its pull request.
    assert_eq!(
        bound(
            &[queued(7, 1, "topic", false), queued(8, 2, "topic", false)],
            &topic
        ),
        ["a#7 (assigned)", "a#8 (assigned)"]
    );
}

#[test]
fn a_closed_assignment_that_still_has_room_in_max_active_pairs() {
    let mut s = settings(&["w1"], &[("a", 4), ("b", 4)]);
    s.implementor_pool.max_active = 2;
    let assigned: Assignment = serde_json::from_value(json!({
        "task": {"repo": "a", "issue": 7}, "seat": "w1", "seq": 7, "class": null,
    }))
    .unwrap();
    let held = held_tasks(&[], &[assigned]);
    let (held, unsettled) = settle(&s, held, &BTreeSet::from([key("a", 7)]));
    // One of two slots was taken, so dispatch would not refuse the seat.
    assert!(held.is_empty() && unsettled.is_empty());
}

#[test]
fn a_repository_keeps_the_tasks_its_own_observation_reconciled() {
    let s = settings(&["w1", "w2"], &[("a", 4), ("b", 4)]);
    let assigned = |seat: &str, repo: &str, issue: u64| -> Assignment {
        serde_json::from_value(json!({
            "task": {"repo": repo, "issue": issue}, "seat": seat, "seq": issue, "class": null,
        }))
        .unwrap()
    };
    let mut seen = Observed::default();
    // Observing `a` still lists a stale assignment in `b` and a task of an uncapped repo.
    seen.absorb(
        &s,
        "a",
        &[
            tree("linux1", "w1", "a", 1, false),
            tree("linux1", "w2", "other", 2, false),
        ],
        &[assigned("w1", "a", 3), assigned("w2", "b", 4)],
        &BTreeMap::new(),
    );
    // Observing `b` reconciled that assignment away, and ended `w2`'s tree in `other`.
    seen.absorb(&s, "b", &[], &[], &BTreeMap::new());
    let trees: Vec<_> = seen.trees.iter().map(|t| t.task.to_string()).collect();
    assert_eq!(trees, ["a-1", "other-2"]);
    let pending: Vec<_> = seen.pending.iter().map(|a| a.task.to_string()).collect();
    assert_eq!(pending, ["a-3"]);
}

#[test]
fn the_snapshot_row_is_found_by_the_lower_case_key() {
    let rows = BTreeMap::from([("hgl-ai".to_owned(), row(8, 6))]);
    assert_eq!(row_of(&rows, "hgl-ai").map(|r| r.count), Some(6));
    assert_eq!(row_of(&rows, "Hgl-AI").map(|r| r.count), Some(6));
    assert!(row_of(&rows, "other").is_none());
}

#[test]
fn paused_intake_withholds_pairs_and_says_so_only_when_unpausing_would_help() {
    let s = settings(&["w1"], &[("hgl-ai", 8), ("plugin", 4)]);
    let f = fleet(&["w1"], &[], Vec::new(), Holds::default());
    let repos = vec![
        slots("hgl-ai", 8, Some(&row(8, 6)), true),
        slots("plugin", 4, Some(&row(4, 1)), false),
    ];
    let r = run(&s, &f, &BTreeMap::new(), &[], repos);
    assert_eq!(
        r.pairs,
        [Pair {
            seat: seat("w1"),
            repo: "plugin".into()
        }]
    );
    assert_eq!(
        r.withheld,
        [Pair {
            seat: seat("w1"),
            repo: "hgl-ai".into()
        }]
    );
    let text = r.to_string();
    assert!(text.contains("hgl-ai 6/8 (2 free, intake paused), plugin 1/4 (3 free)"));
    assert!(text.ends_with("dispatchable now: plugin <- w1\n"));
    let paused = || vec![slots("hgl-ai", 8, Some(&row(8, 6)), true)];
    let all = run(&s, &f, &BTreeMap::new(), &[], paused());
    assert!(all.pairs.is_empty());
    assert!(
        all.to_string()
            .ends_with("dispatchable now: none (feature intake paused)\n")
    );
    assert_eq!(
        serde_json::to_value(&all.repos[0]).unwrap(),
        json!({"repo": "hgl-ai", "cap": 8, "open": 6, "free": 2, "paused": true})
    );
    // No idle seat: pausing is not the reason nothing is dispatchable.
    let busy = fleet(&["w1"], &["w1"], Vec::new(), Holds::default());
    let r = run(&s, &busy, &BTreeMap::new(), &[], paused());
    assert!(r.withheld.is_empty());
    assert!(r.to_string().ends_with("dispatchable now: none\n"));
    // No free slot: likewise.
    let full = vec![slots("hgl-ai", 8, Some(&row(8, 8)), true)];
    let r = run(&s, &f, &BTreeMap::new(), &[], full);
    assert!(r.withheld.is_empty());
    assert!(r.to_string().ends_with("dispatchable now: none\n"));
}

#[test]
fn an_unread_row_is_not_marked_paused() {
    assert!(!slots("hgl-ai", 8, None, true).paused);
    assert!(!slots("hgl-ai", 8, Some(&row(4, 1)), true).paused);
    assert!(slots("hgl-ai", 8, Some(&row(8, 1)), true).paused);
}
