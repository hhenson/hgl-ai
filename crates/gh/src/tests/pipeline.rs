use super::*;
use crate::train::Car;

const HEAD: &str = "1111111111111111111111111111111111111111";
const OTHER: &str = "2222222222222222222222222222222222222222";
const BASE: &str = "3333333333333333333333333333333333333333";

fn car() -> Car {
    Car {
        pr: 7,
        own: HEAD.into(),
        ready_at: "20261201T000000Z".into(),
        head: HEAD.into(),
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
        tool_merges: Vec::new(),
    }
}

fn seen(kind: Kind, line: &str, retry: bool, approved: bool) -> Seen {
    let mut outcome = Outcome::new(kind, line.into(), retry, HEAD);
    if approved {
        outcome = outcome.approve();
    }
    Seen::of(7, BASE, &outcome, "codex/q7-x")
}

fn facts<'a>(car: Option<(usize, &'a Car)>, seen: Option<&'a Seen>) -> Facts<'a> {
    Facts {
        car,
        ahead_rebuilding: false,
        head: HEAD,
        pending: None,
        landing: false,
        held: None,
        draft: false,
        ready: true,
        left: None,
        left_gate: None,
        seen,
        receipts: true,
        reviewed: true,
        author: "w1",
        builds: &[],
    }
}

fn state_of(f: &Facts) -> (&'static str, String) {
    let (state, why) = judge(f);
    (state, why.unwrap_or_default())
}

#[test]
fn a_blocked_car_says_the_gates_reason_in_one_line() {
    let car = car();
    let blocked = seen(
        Kind::Blocked,
        &format!(
            "alpha #7 codex/q7-x CLEAN head 11111111 unresolved 0 behind 0 reviewed head receipt \
             r1/gpt local build failed: {HEAD} {BASE} fail b-1 linux-1 r2 BLOCKED"
        ),
        false,
        true,
    );
    let (state, why) = state_of(&facts(Some((0, &car)), Some(&blocked)));
    assert_eq!(state, "blocked");
    assert!(why.starts_with("local build failed: "), "{why}");
    assert!(!why.ends_with("BLOCKED"), "{why}");
}

#[test]
fn the_reason_is_one_redacted_bounded_line_without_the_branch() {
    let token = format!("ghp_{}", "a1".repeat(18));
    // Joined here: the source holds no literal home path (the landing hygiene check).
    let home = format!("/{}/someone/x", "Users");
    let s = seen(
        Kind::Blocked,
        &format!(
            "alpha #7 codex/q7-x checks failed: token={token}\n\u{1b}[31m{home} {} BLOCKED",
            "é".repeat(600)
        ),
        false,
        false,
    );
    for text in [&s.reason, &s.line] {
        assert!(!text.contains(&token), "{text}");
        assert!(!text.contains("someone"), "{text}");
        assert!(!text.contains("codex/q7-x"), "{text}");
        assert!(!text.chars().any(char::is_control), "{text}");
    }
    assert!(s.reason.len() <= REASON_BYTES && s.reason.ends_with('…'));
    assert!(s.line.len() <= GATE_BYTES);
}

#[test]
fn each_state_of_a_car() {
    let car = car();
    let at = Some((0, &car));
    let review = seen(
        Kind::Blocked,
        "alpha #7 no clean review BLOCKED",
        true,
        false,
    );
    assert_eq!(state_of(&facts(at, Some(&review))).0, "waiting for review");

    let hosted = seen(
        Kind::Wait,
        "alpha #7 checks-not-done: lint WAIT",
        true,
        true,
    );
    assert_eq!(
        state_of(&facts(at, Some(&hosted))).0,
        "waiting for hosted checks"
    );

    let mut building = seen(Kind::Wait, "alpha #7 no verdict WAIT", true, true);
    building.building = true;
    let builds = [
        Build {
            platform: "linux".into(),
            state: "pass".into(),
            builder: None,
            job: None,
        },
        Build {
            platform: "macos".into(),
            state: "queued".into(),
            builder: Some("mac-1".into()),
            job: Some("b-9".into()),
        },
    ];
    let mut f = facts(at, Some(&building));
    f.builds = &builds;
    assert_eq!(
        state_of(&f),
        ("waiting for build", "macos queued on mac-1 (b-9)".into())
    );

    let merge = seen(Kind::WouldMerge, "alpha #7 ok WOULD-MERGE", false, true);
    assert_eq!(state_of(&facts(at, Some(&merge))).0, "would merge");
    assert_eq!(
        state_of(&facts(Some((1, &car)), Some(&merge))),
        ("would merge", "after the cars ahead".into())
    );

    let mut f = facts(at, Some(&merge));
    f.held = Some("hold");
    assert_eq!(state_of(&f), ("held", "label hold".into()));
    f.landing = true;
    assert_eq!(state_of(&f).0, "merging");

    let mut f = facts(at, Some(&merge));
    let pending_merge = Pending {
        op: Operation::Merge,
        pr: 7,
        from: HEAD.into(),
        to: BASE.into(),
        notes: vec![],
        result: None,
        tree: None,
        at: None,
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    };
    f.pending = Some(&pending_merge);
    assert_eq!(state_of(&f).0, "merging");

    let pending_reset = Pending {
        op: Operation::Reset,
        last_error: Some("reset of #7 refused: workflow scope required".into()),
        failures: 2,
        ..pending_merge.clone()
    };
    f.pending = Some(&pending_reset);
    assert_eq!(
        state_of(&f),
        (
            "rebuilding",
            "resetting the branch (reset of #7 refused: workflow scope required)".into()
        )
    );
    let pending_reset_asked = Pending {
        reset_asked_of: Some(hgl_ai_proto::Seat::new("w1").unwrap()),
        ..pending_reset.clone()
    };
    f.pending = Some(&pending_reset_asked);
    assert_eq!(
        state_of(&f),
        (
            "waiting for author",
            "from w1: reset branch to 33333333 with lease".into()
        )
    );

    let mut asked = car.clone();
    asked.asked = Some(BASE.into());
    assert_eq!(
        state_of(&facts(Some((0, &asked)), None)),
        ("waiting for author", "from w1: merge 33333333 only".into())
    );

    assert_eq!(state_of(&facts(at, None)).0, "entered");
}

#[test]
fn a_push_the_train_has_not_read_is_not_would_merge() {
    let car = car();
    let merge = seen(Kind::WouldMerge, "alpha #7 ok WOULD-MERGE", false, true);
    let mut f = facts(Some((0, &car)), Some(&merge));
    f.head = OTHER;
    assert_eq!(state_of(&f).0, "entered");
}

#[test]
fn a_merge_only_review_is_pending_only_where_one_was_asked_and_the_gate_waits_for_it() {
    let mut merged = car();
    merged.merge = Some(MergeKind::Author);
    merged.review_asked = Some(HEAD.into());
    let waiting = seen(
        Kind::Blocked,
        "alpha #7 no clean review BLOCKED",
        true,
        false,
    );
    let mut building = seen(Kind::Wait, "alpha #7 no verdict WAIT", true, true);
    building.building = true;
    let passes = seen(Kind::WouldMerge, "alpha #7 ok WOULD-MERGE", false, true);
    let failed = seen(
        Kind::Blocked,
        "alpha #7 local build failed BLOCKED",
        false,
        false,
    );
    let state = |seen: Option<&Seen>, receipts: bool| {
        let mut f = facts(Some((0, &merged)), seen);
        f.receipts = receipts;
        f.reviewed = false;
        state_of(&f)
    };
    let asked = (
        "waiting for review",
        "a merge-only review is asked".to_string(),
    );
    assert_eq!(state(None, true), asked);
    assert_eq!(state(Some(&waiting), true), asked);
    // The gate's own result, once past the review or blocked for good.
    assert_eq!(state(Some(&building), true).0, "waiting for build");
    assert_eq!(state(Some(&passes), true).0, "would merge");
    assert_eq!(state(Some(&failed), true).0, "blocked");
    // No receipt needed: the train asked nobody.
    assert_eq!(state(None, false).0, "entered");
    assert_eq!(state(Some(&building), false).0, "waiting for build");
    assert_eq!(state(Some(&passes), false).0, "would merge");
}

#[test]
fn only_a_gate_waiting_for_a_reviewer_is_waiting_for_review() {
    let car = car();
    for line in [
        "alpha #7 changed before build request WAIT",
        "alpha #7 pull request or main moved while checking the tier WAIT",
    ] {
        let moved = seen(Kind::Wait, line, true, false);
        let state = state_of(&facts(Some((0, &car)), Some(&moved))).0;
        assert_eq!(state, "waiting", "{line}");
    }
}

/// The lines come from the gate itself, so a change of their shape fails here.
#[test]
fn the_gates_own_lines_read_as_states_and_reasons() {
    use crate::gate::{Facts as GateFacts, Opts, Pr, Step, decide};
    use hgl_ai_proto::Family;

    let s = crate::testutil::settings();
    let rules = s.gate_rules("alpha");
    let receipt = |verdict: &str| SeenReceipt {
        waiver_superseded: false,
        sender: "r1".into(),
        receipt: serde_json::from_value(serde_json::json!({
            "repo": "alpha", "pr": 7, "head": HEAD, "main": BASE, "reviewer": "r1",
            "family": "gpt", "model": "g", "verdict": verdict,
            "evidence": "e", "limitations": "none"
        }))
        .unwrap(),
    };
    let read = |change: &dyn Fn(&mut GateFacts)| {
        let mut f = GateFacts {
            pr: Pr {
                number: 7,
                state: "open".into(),
                mergeable_state: "CLEAN".into(),
                head: HEAD.into(),
                branch: "codex/q7-x".into(),
                base: "main".into(),
                ..Pr::default()
            },
            main: Some(BASE.into()),
            threads: Some(Default::default()),
            behind: Some(0),
            predecessor: Some(None),
            parents: Some(vec![BASE.into()]),
            checks: Some(Vec::new()),
            authors: Some(Ok(vec![Family::Claude])),
            receipts: Some(Ok(vec![receipt("clean")])),
            ..GateFacts::default()
        };
        change(&mut f);
        let opts = Opts {
            train: true,
            ..Opts::default()
        };
        let Step::Done(outcome) = decide(&f, "alpha", HEAD, &rules, &opts) else {
            panic!("the gate asks for more");
        };
        let seen = Seen::of(7, BASE, &outcome, "codex/q7-x");
        let car = car();
        let (state, why) = state_of(&facts(Some((0, &car)), Some(&seen)));
        (state, why)
    };

    let (state, why) = read(&|f| f.receipts = Some(Ok(Vec::new())));
    assert_eq!(state, "waiting for review");
    assert!(why.starts_with("ROLE-11: no clean review receipt"), "{why}");
    assert_eq!(
        read(&|f| f.receipts = Some(Ok(vec![receipt("findings")]))),
        (
            "blocked",
            "ROLE-11: the receipts at the head have findings".into()
        )
    );
    assert_eq!(
        read(&|f| f.pr.base = "release".into()),
        ("blocked", "base release".into())
    );
    // Past the receipt: the review read-out is no part of the reason.
    assert_eq!(
        read(&|f| f.pr.mergeable = None),
        ("waiting", "mergeable not computed yet".into())
    );
    assert_eq!(
        read(&|f| f.pr.mergeable_state = "DIRTY".into()),
        ("entered", "conflicts with its base".into())
    );
}

#[test]
fn a_branch_the_gate_cut_short_is_still_taken_out_of_the_line() {
    let branch = format!("codex/q7-{}", "long-".repeat(60));
    let line = format!(
        "alpha #7 {} checks failed BLOCKED",
        single_line(&branch, 160)
    );
    let outcome = Outcome::new(Kind::Blocked, line, false, HEAD);
    let s = Seen::of(7, BASE, &outcome, &branch);
    assert_eq!(s.line, "alpha #7 checks failed BLOCKED");
    assert_eq!(s.reason, "checks failed");
    // A line without the branch in its prefix loses no word of its reason.
    let outcome = Outcome::new(
        Kind::Blocked,
        "alpha #7 local build failed BLOCKED".into(),
        false,
        HEAD,
    );
    assert_eq!(
        Seen::of(7, BASE, &outcome, "build").reason,
        "local build failed"
    );
}

#[test]
fn why_a_listed_pull_request_has_not_entered() {
    let mut f = facts(None, None);
    f.ready = false;
    assert_eq!(
        state_of(&f),
        ("not entered", "not Ready at this head".into())
    );
    f.ready = true;
    f.draft = true;
    assert_eq!(state_of(&f), ("not entered", "draft".into()));
    f.draft = false;
    f.left = Some("gate blocked");
    f.left_gate = Some("checks failed");
    assert_eq!(
        state_of(&f).1,
        "left the train (gate blocked); needs a newer Ready; the gate then: checks failed"
    );

    let conflict = seen(Kind::Conflict, "alpha #7 conflicts CONFLICT", false, true);
    assert_eq!(
        state_of(&facts(None, Some(&conflict))),
        ("blocked", "conflicts with its base".into())
    );
}

#[test]
fn a_receipt_counts_at_its_head_from_the_seat_it_names() {
    let receipt = |sender: &str, head: &str, verdict: &str| SeenReceipt {
        waiver_superseded: false,
        sender: sender.into(),
        receipt: serde_json::from_value(serde_json::json!({
            "repo": "alpha", "pr": 7, "head": head, "main": BASE, "reviewer": "r1",
            "family": "gpt", "model": "g", "verdict": verdict,
            "evidence": "e", "limitations": "none"
        }))
        .unwrap(),
    };
    assert_eq!(
        receipt_of(&[receipt("r1", HEAD, "clean")], "alpha", 7, HEAD).as_deref(),
        Some("r1 (gpt): clean")
    );
    // An older head, and a sender that is not the reviewer named.
    assert_eq!(
        receipt_of(&[receipt("r1", OTHER, "clean")], "alpha", 7, HEAD),
        None
    );
    assert_eq!(
        receipt_of(&[receipt("w9", HEAD, "clean")], "alpha", 7, HEAD),
        None
    );
}

#[test]
fn a_rewrite_of_the_table_keeps_the_pipeline_of_train_repositories() {
    let mut s = crate::testutil::settings();
    s.repos = vec!["alpha".into()];
    let line = |repo: &str| {
        format!(
            "{CAR_LINE}{{\"repo\":\"{repo}\",\"pr\":7,\"position\":1,\"car\":true,\"head\":\"{HEAD}\",\
             \"state\":\"entered\",\"since\":\"20261201T000000Z\"}}\n"
        )
    };
    let table = format!(
        "# read x\n{READ_LINE}20261201T000000Z\n{}{}",
        line("alpha"),
        line("gone")
    );
    assert_eq!(carried(&table, &s), "");
    s.gates.entry("alpha".into()).or_default().train = true;
    assert_eq!(
        carried(&table, &s),
        format!("{READ_LINE}20261201T000000Z\n{}", line("alpha"))
    );
    assert_eq!(previous(&table).len(), 2);
}
