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

fn state_of(open: &[u64], blocked: &[u64]) -> impl Fn(&TaskKey) -> TaskState {
    let open = open.to_vec();
    let blocked = blocked.to_vec();
    move |t| {
        if blocked.contains(&t.issue) {
            TaskState::Blocked
        } else if open.contains(&t.issue) {
            TaskState::Open
        } else {
            TaskState::Closed
        }
    }
}

#[test]
fn a_tree_holds_only_while_its_issue_is_open_and_not_blocked() {
    let trees = vec![
        tree("linux1", "w1", "hgl-ai", 10, false),
        tree("linux1", "w2", "hgl-ai", 11, false),
        tree("linux1", "w3", "hgl-ai", 12, false),
        // A reviewer's tree is not work.
        tree("linux1", "w4", "hgl-ai", 10, true),
    ];
    let held = held_tasks(&trees, &[], state_of(&[10], &[11]));
    assert_eq!(held.keys().map(Seat::as_str).collect::<Vec<_>>(), ["w1"]);
    assert_eq!(held[&seat("w1")], ["hgl-ai#10"]);
}

#[test]
fn a_tree_on_a_retired_hub_host_never_holds() {
    let trees = vec![
        tree("hub.old", "w1", "hgl_core", 276, false),
        tree("linux1", "w2", "hgl-ai", 10, false),
    ];
    let held = held_tasks(&trees, &[], |_| TaskState::Open);
    assert_eq!(held.keys().map(Seat::as_str).collect::<Vec<_>>(), ["w2"]);
}

#[test]
fn an_unread_task_stays_held_and_says_so() {
    let trees = vec![tree("linux1", "w1", "hgl-ai", 10, false)];
    let held = held_tasks(&trees, &[], |_| TaskState::Unread);
    assert_eq!(held[&seat("w1")], ["hgl-ai#10 (unreadable)"]);
}

#[test]
fn an_assignment_without_a_tree_holds_once() {
    let pending: Vec<Assignment> = serde_json::from_value(json!([
        {"task": {"repo": "hgl-ai", "issue": 20}, "seat": "w1", "seq": 5, "class": null},
        {"task": {"repo": "hgl-ai", "issue": 20}, "seat": "w1", "seq": 6, "class": null},
        // The tree already holds this one.
        {"task": {"repo": "hgl-ai", "issue": 10}, "seat": "w2", "seq": 7, "class": null},
    ]))
    .unwrap();
    let trees = vec![tree("linux1", "w2", "hgl-ai", 10, false)];
    let held = held_tasks(&trees, &pending, state_of(&[10], &[]));
    assert_eq!(held[&seat("w1")], ["hgl-ai#20 (assigned)"]);
    assert_eq!(held[&seat("w2")], ["hgl-ai#10"]);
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
    let held = BTreeMap::from([(seat("w3"), vec!["hgl-ai#9".to_owned()])]);
    let r = assemble(
        &s,
        &f,
        &held,
        vec![slots("hgl-ai", 8, Some(&row(8, 6)), false)],
        false,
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
    let r = assemble(&s, &f, &BTreeMap::new(), Vec::new(), false);
    assert_eq!(names(&r), ["w1"]);
    assert_eq!(why(&r, "w9"), "outside the enabled implementor pool");
}

#[test]
fn max_active_allows_a_second_task() {
    let mut s = settings(&["w1"], &[]);
    s.implementor_pool.max_active = 2;
    let f = fleet(&["w1"], &[], Vec::new(), Holds::default());
    let held = BTreeMap::from([(seat("w1"), vec!["hgl-ai#9".to_owned()])]);
    assert_eq!(names(&assemble(&s, &f, &held, Vec::new(), false)), ["w1"]);
    let two = BTreeMap::from([(seat("w1"), vec!["hgl-ai#9".into(), "hgl-ai#8".into()])]);
    assert!(assemble(&s, &f, &two, Vec::new(), false).idle.is_empty());
    s.implementor_pool.max_active = 0;
    let r = assemble(&s, &f, &BTreeMap::new(), Vec::new(), false);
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
    let r = assemble(&s, &f, &BTreeMap::new(), repos, false);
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
    let r = assemble(&s, &f, &BTreeMap::new(), repos(), false);
    assert_eq!(names(&r), ["w1", "w2"]);
    assert_eq!(
        r.pairs,
        [Pair {
            seat: seat("w2"),
            repo: "hgl-ai".into()
        }]
    );
    let drain = assemble(&s, &f, &BTreeMap::new(), repos(), true);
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
    let held = BTreeMap::from([(seat("w2"), vec!["hgl-ai#9".to_owned()])]);
    let repos = vec![
        slots("compiler", 6, Some(&row(6, 6)), false),
        slots("hgl-ai", 8, Some(&row(8, 6)), false),
    ];
    let r = assemble(&s, &f, &held, repos, false);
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
    let empty = assemble(&s, &f, &BTreeMap::new(), Vec::new(), true);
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
fn the_forge_answer_decides_whether_a_task_holds() {
    let labels = hgl_ai_config::WorkLabels::defaults();
    let blocked = labels.name(WorkLabel::Blocked).to_owned();
    let found = |r| classify(r, labels);
    assert_eq!(found(Ok(Some(issue("open", &[])))), TaskState::Open);
    assert_eq!(
        found(Ok(Some(issue("open", &["priority"])))),
        TaskState::Open
    );
    assert_eq!(
        found(Ok(Some(issue("open", &[blocked.as_str()])))),
        TaskState::Blocked
    );
    assert_eq!(found(Ok(Some(issue("closed", &[])))), TaskState::Closed);
    assert_eq!(found(Ok(None)), TaskState::Closed);
    assert_eq!(found(Err(crate::invalid("down"))), TaskState::Unread);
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
    );
    // Observing `b` reconciled that assignment away, and ended `w2`'s tree in `other`.
    seen.absorb(&s, "b", &[], &[]);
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
fn paused_intake_offers_no_pair_and_says_so() {
    let s = settings(&["w1"], &[("hgl-ai", 8), ("plugin", 4)]);
    let f = fleet(&["w1"], &[], Vec::new(), Holds::default());
    let repos = vec![
        slots("hgl-ai", 8, Some(&row(8, 6)), true),
        slots("plugin", 4, Some(&row(4, 1)), false),
    ];
    let r = assemble(&s, &f, &BTreeMap::new(), repos, false);
    assert_eq!(
        r.pairs,
        [Pair {
            seat: seat("w1"),
            repo: "plugin".into()
        }]
    );
    let text = r.to_string();
    assert!(text.contains("hgl-ai 6/8 (2 free, intake paused), plugin 1/4 (3 free)"));
    assert!(text.ends_with("dispatchable now: plugin <- w1\n"));
    let all = assemble(
        &s,
        &f,
        &BTreeMap::new(),
        vec![slots("hgl-ai", 8, Some(&row(8, 6)), true)],
        false,
    );
    assert!(all.pairs.is_empty());
    assert!(
        all.to_string()
            .ends_with("dispatchable now: none (feature intake paused)\n")
    );
    assert_eq!(
        serde_json::to_value(&all.repos[0]).unwrap(),
        json!({"repo": "hgl-ai", "cap": 8, "open": 6, "free": 2, "paused": true})
    );
}
