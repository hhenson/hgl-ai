//! `land check` on recorded pull requests (hgl-ai#1761): each as its notes, receipts and
//! verdicts stood when the controller sent its Land ask (eligible), and the same with one
//! prerequisite removed in turn (not eligible, and the line names it). No real time.

use super::*;
use crate::forge::ChangedPath;
use hgl_ai_proto::Kind;
use serde::Deserialize;

mod facts;
mod neon;

const FIXTURE: &str = include_str!("fixtures/recorded.json");
const OTHER: &str = "0123456789abcdef0123456789abcdef01234567";

#[derive(Deserialize)]
struct Recorded {
    owner: String,
    controller: String,
    cases: Vec<Case>,
}

#[derive(Deserialize, Clone)]
struct Case {
    repo: String,
    pr: u64,
    head: String,
    main: String,
    #[serde(default)]
    parents: Vec<String>,
    branch: String,
    author: String,
    labels: Vec<String>,
    authors: Vec<String>,
    seats: BTreeMap<String, (String, String)>,
    verdicts: Vec<String>,
    files: Vec<File>,
    notes: Vec<Recorded1>,
}

#[derive(Deserialize, Clone)]
struct File {
    path: String,
    previous_path: Option<String>,
    status: String,
}

#[derive(Deserialize, Clone)]
struct Recorded1 {
    seq: u64,
    note: Note,
}

fn recorded() -> Recorded {
    serde_json::from_str(FIXTURE).expect("the fixture parses")
}

fn family(name: &str) -> Family {
    name.parse().expect("a family")
}

fn role(name: &str) -> Role {
    serde_json::from_value(serde_json::json!(name)).expect("a role")
}

fn seats(case: &Case) -> Seats {
    let mut seats = Seats::default();
    for (seat, (r, f)) in &case.seats {
        seats.insert(seat, role(r), family(f));
    }
    seats
}

fn shared(repo: &str) -> Shared {
    let core = repo == "hgl_core";
    Shared {
        owner: "hhenson".into(),
        controller: Seat::new("controller").unwrap(),
        batch_landing: false,
        owner_bar: core || repo == "hgl_spec",
        signoff_paths: if core {
            vec!["spec/".into(), "hgl/".into()]
        } else {
            Vec::new()
        },
        owner_question_labels: vec!["needs-owner".into()],
        receipt: true,
        hosted: Hosted::default(),
        holds: Ok(Holds::default()),
        controller_hosts: Ok(vec!["hub".into()]),
        mode: Ok(Some("normal\n".into())),
        asks: Ok(Vec::new()),
    }
}

fn pass(case: &Case) -> VerdictState {
    VerdictState::Pass(format!(
        "{} {} pass 20261211-000000-abcdef lab r1",
        case.head, case.main
    ))
}

fn facts(r: &Recorded, case: &Case) -> Facts {
    let controller = Seat::new(&r.controller).unwrap();
    let mut live = seats(case);
    for n in &case.notes {
        // The historical fixture predates model advertisements.
        if let Some(r) = crate::state::parse_receipt(&n.note.body) {
            live.models.insert(n.note.sender.to_string(), vec![r.model]);
        }
    }
    let notes = case
        .notes
        .iter()
        .map(|n| StreamNote::new(n.seq, n.note.clone()));
    let evidence = evidence(notes, &r.owner, &controller, &live)
        .remove(&(repo_key(&case.repo), case.pr))
        .unwrap_or_default();
    Facts {
        repo: case.repo.clone(),
        pr: case.pr,
        asked: Some(case.head.clone()),
        pull: Ok(LandPull {
            number: case.pr,
            state: "open".into(),
            merged: false,
            draft: false,
            base: "main".into(),
            head: case.head.clone(),
            branch: case.branch.clone(),
            head_repo: None,
            author: Some(case.author.clone()),
            labels: case.labels.clone(),
        }),
        main: Ok(case.main.clone()),
        comparison: Ok(Vec::new()),
        changes: Ok(case
            .files
            .iter()
            .map(|f| ChangedPath {
                path: f.path.clone(),
                previous_path: f.previous_path.clone(),
                status: f.status.clone(),
            })
            .collect()),
        merges: Ok(Merge::Clean),
        simple: false,
        verified: None,
        receipts: Vec::new(),
        carried: Vec::new(),
        contributors: BTreeSet::new(),
        copies: Vec::new(),
        authors: Ok(case.authors.iter().map(|a| family(a)).collect()),
        evidence,
        carry: Ok(None),
        review_chain: Ok(None),
        same_patch: Ok(None),
        bases_on_main: BTreeSet::new(),
        bases_unread: BTreeMap::new(),
        verdicts: Ok(if case.verdicts.is_empty() {
            Verdicts::NoneRequired
        } else {
            Verdicts::States(
                case.verdicts
                    .iter()
                    .map(|v| (v.clone(), pass(case)))
                    .collect(),
            )
        }),
        threads: Ok(Threads::default()),
        owner_question: Ok(None),
        rest: Rest::default(),
    }
}

fn alone(f: &Facts) -> Report {
    report(f, &Ok(Vec::new()), &shared(&f.repo))
}

fn line(report: &Report, item: u8) -> &Line {
    &report.lines[usize::from(item) - 1]
}

/// Not eligible, and the line for `item` says so with `status`.
#[track_caller]
fn refused(f: &Facts, item: u8, status: Status, why: &str) -> Report {
    let report = alone(f);
    assert_ne!(report.outcome, Outcome::Ready, "{why}:\n{}", report.text());
    assert_eq!(
        line(&report, item).status,
        status,
        "{why}:\n{}",
        report.text()
    );
    assert!(
        report.summary.contains(NAMES[usize::from(item) - 1]),
        "{why}: the first line names it:\n{}",
        report.text()
    );
    report
}

fn case<'a>(r: &'a Recorded, repo: &str, pr: u64) -> &'a Case {
    r.cases
        .iter()
        .find(|c| c.repo == repo && c.pr == pr)
        .unwrap_or_else(|| panic!("{repo}#{pr} is in the fixture"))
}

#[test]
fn the_fixture_has_twelve_recorded_pull_requests_and_no_host_details() {
    let r = recorded();
    assert!(r.cases.len() >= 12, "{}", r.cases.len());
    for word in ["ts.net", "/home/", "hg-linux"] {
        assert!(!FIXTURE.contains(word), "{word}");
    }
}

/// Every recorded Land ask's pull request is eligible on its own.
#[test]
fn every_recorded_land_ask_is_eligible() {
    let r = recorded();
    for c in &r.cases {
        let report = alone(&facts(&r, c));
        assert_eq!(report.outcome, Outcome::Ready, "\n{}", report.text());
        assert!(report.summary.ends_with("all hold; the only one ready"));
        assert_eq!(report.outcome.exit_code(), 0);
        assert_eq!(report.lines.len(), 9);
    }
}

#[test]
fn a_gpt_waiver_is_reported_only_when_item_two_is_missing_and_never_counts() {
    let r = recorded();
    let mut c = case(&r, "hgl_core", 406).clone();
    let mut receipt = crate::gate::bound_receipt(&r.owner, &c.notes[0].note, true).unwrap();
    let mut same_family = |evidence: &str| {
        receipt.evidence = evidence.into();
        c.notes[0].note.body = serde_json::to_string(&receipt).unwrap();
        let mut f = facts(&r, &c);
        // Even a malformed recommendation leaves this independent review valid.
        let independent = alone(&f);
        assert_eq!(independent.outcome.exit_code(), 0, "{evidence}");
        assert!(!line(&independent, 2).record.contains("not counted"));
        f.authors = Ok(vec![Family::Gpt]);
        f
    };
    let baseline = alone(&same_family("checked the pin"));
    assert_eq!(baseline.outcome.exit_code(), 3);
    for evidence in [
        "second family: needed",
        "second family: not needed ( )",
        "second family: needed\nsecond family: not needed (pin only)",
        "second family: not needed (pin only)\nextra",
    ] {
        assert_eq!(line(&alone(&same_family(evidence)), 2), line(&baseline, 2));
    }
    let mut f = same_family("checked the pin\nsecond family: not needed (pin only)\n");
    let report = refused(&f, 2, Status::Missing, "waiver is advisory");
    assert_eq!(report.outcome, baseline.outcome);
    assert!(
        line(&report, 2)
            .record
            .contains("GPT waiver from r23 not counted (pin only)")
    );
    assert_eq!(ahead_sequence(&f, &shared(&c.repo)), None);
    let mut newer = f.evidence.reviews[0].clone();
    newer.seq += 1;
    newer.waiver_reason = None;
    newer.head = OTHER.into();
    f.evidence.reviews.insert(0, newer);
    assert_eq!(line(&alone(&f), 2), line(&report, 2));
    f.evidence.reviews[0].head.clone_from(&c.head);
    assert_eq!(line(&alone(&f), 2), line(&baseline, 2));
    f.evidence.reviews[0].clean = false;
    assert_eq!(
        line(&alone(&f), 2).record,
        "need a verified independent review at this head"
    );
}

#[test]
fn ahead_matches_the_land_report_except_for_the_gate_and_asks() {
    let r = recorded();
    let mut cases = 0;
    for c in &r.cases {
        let base = facts(&r, c);
        let shared = shared(&c.repo);
        for item in 0..=7 {
            let mut f = base.clone();
            match item {
                0 => {}
                1 => f.pull.as_mut().unwrap().draft = true,
                2 => f.evidence.reviews.clear(),
                3 => f.evidence.signoffs.clear(),
                4 => f.threads = Err("unknown".into()),
                5 => f.verdicts = Err("not built".into()),
                6 => f.merges = Ok(Merge::Conflict(vec!["changed".into()])),
                7 => f.pull.as_mut().unwrap().labels.push("hold".into()),
                _ => unreachable!(),
            }
            let report = alone(&f);
            let expected = report
                .lines
                .iter()
                .filter(|l| matches!(l.item, 1..=4 | 6..=7))
                .all(|l| l.status == Status::Holds);
            assert_eq!(
                ahead_sequence(&f, &shared).is_some(),
                expected,
                "{}",
                report.text()
            );
            cases += 1;
        }
    }
    assert_eq!(cases, 120);
}

/// Each prerequisite removed in turn: not eligible, and the line names it.
#[test]
fn each_removed_prerequisite_is_named() {
    let r = recorded();
    for c in &r.cases {
        let base = facts(&r, c);
        let at = format!("{}#{}", c.repo, c.pr);

        let mut f = base.clone();
        f.asked = Some(OTHER.into());
        let report = refused(&f, 1, Status::Fails, &format!("{at} stale head"));
        assert_eq!(report.outcome.exit_code(), 1);

        let mut f = base.clone();
        f.pull.as_mut().unwrap().draft = true;
        refused(&f, 1, Status::Fails, &format!("{at} draft"));

        let mut f = base.clone();
        f.pull.as_mut().unwrap().base = "release".into();
        refused(&f, 1, Status::Fails, &format!("{at} base"));

        let mut f = base.clone();
        f.evidence.reviews.clear();
        let report = refused(&f, 2, Status::Missing, &format!("{at} no receipt"));
        assert_eq!(report.outcome.exit_code(), 3);

        // A receipt from the author's family: every reviewer family is an author's.
        let mut f = base.clone();
        let mut reviewers: Vec<Family> = f.evidence.reviews.iter().map(|r| r.family).collect();
        reviewers.push(Family::Claude);
        f.authors = Ok(reviewers);
        let report = refused(&f, 2, Status::Missing, &format!("{at} author's family"));
        assert!(line(&report, 2).record.contains("excluded families"));

        if shared(&c.repo).owner_bar && sign_off_need(&base, &shared(&c.repo)).required() {
            let mut f = base.clone();
            f.evidence.signoffs.clear();
            refused(&f, 3, Status::Missing, &format!("{at} no sign-off"));
        }

        let mut f = base.clone();
        let head = f.head().unwrap().to_owned();
        f.evidence.reviews.push(Review {
            seq: u64::MAX,
            reviewer: "r99".into(),
            family: Family::Gpt,
            head,
            clean: false,
            model: String::new(),
            waiver_reason: None,
            review_base: None,
        });
        refused(&f, 4, Status::Fails, &format!("{at} newer findings"));

        let mut f = base.clone();
        f.threads = Ok(Threads {
            other: 0,
            bot_at_head: 1,
            bot_at_parent: 0,
            bot_on_chain: 0,
        });
        refused(
            &f,
            4,
            Status::Fails,
            &format!("{at} bot P1 thread at the head"),
        );

        let mut f = base.clone();
        f.rest.predecessor = Ok(Some(1));
        refused(&f, 5, Status::Missing, &format!("{at} stacked"));

        let mut f = base.clone();
        f.rest.checks = Ok(vec![check("ci", "completed", Some("failure"))]);
        refused(&f, 5, Status::Fails, &format!("{at} hosted check failed"));

        if !c.verdicts.is_empty() {
            let mut f = base.clone();
            f.verdicts = Ok(Verdicts::States(vec![(
                c.verdicts[0].clone(),
                VerdictState::Fail("fail".into()),
            )]));
            refused(&f, 5, Status::Fails, &format!("{at} gate failed"));
            let mut f = base.clone();
            f.verdicts = Ok(Verdicts::States(vec![
                (c.verdicts[0].clone(), pass(c)),
                (
                    c.verdicts[1].clone(),
                    VerdictState::Building("asked".into()),
                ),
            ]));
            refused(&f, 5, Status::Missing, &format!("{at} gate running"));
        }

        let mut f = base.clone();
        f.merges = Ok(Merge::Conflict(vec!["\"src/a.rs\"".into()]));
        refused(&f, 6, Status::Fails, &format!("{at} conflict"));

        for label in ["hold", "needs-owner", "Freeze"] {
            let mut f = base.clone();
            f.pull.as_mut().unwrap().labels.push(label.into());
            refused(&f, 7, Status::Fails, &format!("{at} label {label}"));
        }
        let mut f = base.clone();
        f.pull.as_mut().unwrap().author = Some("HHenson".into());
        refused(&f, 7, Status::Fails, &format!("{at} the owner's"));
        let authorized = |facts: &Facts| {
            report_with_owner(facts, &Ok(Vec::new()), &shared(&c.repo), Some(Ok(())))
        };
        assert_eq!(line(&authorized(&f), 7).status, Status::Holds);
        f.owner_question = Ok(Some("an owner question is open".into()));
        assert_eq!(line(&authorized(&f), 7).status, Status::Fails);

        let mut f = base.clone();
        f.owner_question = Ok(Some("an owner question is open".into()));
        refused(&f, 7, Status::Fails, &format!("{at} owner question"));

        let ask = |head: &str| LandAsk {
            owner: None,
            stream: "1".into(),
            repo: repo_key(&c.repo),
            pr: c.pr,
            head: head.into(),
            seq: 7,
            asked_at: "20261211T000000Z".into(),
            body: String::new(),
        };
        let mut s = shared(&c.repo);
        s.asks = Ok(vec![ask(&c.head)]);
        let report = super::report(&base, &Ok(Vec::new()), &s);
        assert_eq!(line(&report, 8).status, Status::Missing, "{at} open ask");
        assert_eq!(report.outcome, Outcome::NotReady);
        s.asks = Ok(vec![ask(OTHER)]);
        let report = super::report(&base, &Ok(Vec::new()), &s);
        assert_eq!(report.outcome, Outcome::Ready, "{at} an older ask is named");
        assert!(line(&report, 8).record.contains(OTHER));
    }
}

/// The hub's mode and dispatch holds: a fleet or controller hold, or a mode other than
/// normal, is missing; a hold of other seats is not.
#[test]
fn mode_and_dispatch_holds() {
    let r = recorded();
    let f = facts(&r, &r.cases[0]);
    let with = |mode: Read<Option<String>>, holds: &str| {
        let mut s = shared(&f.repo);
        s.mode = mode;
        s.holds = Holds::parse(Some(holds));
        super::report(&f, &Ok(Vec::new()), &s)
    };
    let none = r#"{"next":1,"holds":[]}"#;
    assert_eq!(with(Ok(None), none).outcome, Outcome::Ready);
    let report = with(Ok(Some("drain".into())), none);
    assert_eq!(line(&report, 7).status, Status::Missing);
    assert!(line(&report, 7).record.contains("mode is drain"));
    assert_eq!(
        line(&with(Err("unreadable".into()), none), 7).status,
        Status::Missing
    );
    // A hold of every seat exempts the controller (`Hold::covers`).
    let every = r#"{"next":2,"holds":[{"id":1,"reason":"maintenance","by":"operator","at":"x"}]}"#;
    assert_eq!(with(Ok(None), every).outcome, Outcome::Ready);
    let controller =
        r#"{"next":2,"holds":[{"id":1,"seats":["controller"],"reason":"r","by":"o","at":"x"}]}"#;
    assert_eq!(line(&with(Ok(None), controller), 7).status, Status::Missing);
    // A seat hold whose reason cites a repository is no repository hold.
    let other = r#"{"next":2,"holds":[{"id":4,"seats":["w32"],"reason":"back-tests only (hgl-ai#1212)","by":"o","at":"x"}]}"#;
    assert_eq!(with(Ok(None), other).outcome, Outcome::Ready);
    assert_eq!(line(&with(Ok(None), "not json"), 7).status, Status::Missing);
}

/// Owner ruling 2026-12-11 (hgl-ai#1751): in hgl_core the sign-off keys on the diff's paths.
#[test]
fn hgl_core_sign_off_keys_on_rule_text_paths() {
    let r = recorded();
    // A pull request that changes `hgl/`, with its sign-off: eligible; without: not.
    let rule = case(&r, "hgl_core", 425);
    assert!(rule.files.iter().any(|f| f.path.starts_with("hgl/")));
    let f = facts(&r, rule);
    let report = alone(&f);
    assert_eq!(report.outcome, Outcome::Ready, "\n{}", report.text());
    assert!(line(&report, 3).record.contains("is under"));
    let mut unsigned = f.clone();
    unsigned.evidence.signoffs.clear();
    refused(&unsigned, 3, Status::Missing, "hgl/ without a sign-off");

    // Tests only, no sign-off: eligible, and the line says it is not needed.
    let tests = case(&r, "hgl_core", 422);
    assert!(tests.files.iter().all(|f| f.path.starts_with("tests/")));
    let mut f = facts(&r, tests);
    f.evidence.signoffs.clear();
    let report = alone(&f);
    assert_eq!(report.outcome, Outcome::Ready, "\n{}", report.text());
    assert_eq!(
        line(&report, 3).record,
        "not needed: no file under spec/, hgl/"
    );

    // A rename out of `spec/` needs it, by its old name.
    let mut moved = f.clone();
    moved.changes = Ok(vec![ChangedPath {
        path: "tests/rules.md".into(),
        previous_path: Some("spec/rules.md".into()),
        status: "renamed".into(),
    }]);
    let report = refused(&moved, 3, Status::Missing, "renamed out of spec/");
    assert!(
        line(&report, 3)
            .record
            .contains("spec/rules.md is under spec/")
    );

    // A file list that was not read (or was cut short) is never "not needed".
    let mut unread = f.clone();
    unread.changes = Err("the comparison is incomplete".into());
    let report = refused(&unread, 3, Status::Missing, "unread file list");
    assert!(line(&report, 3).record.contains("not read"));

    // hgl_spec has no `signoff_paths`: every pull request needs it.
    let mut spec = facts(&r, case(&r, "hgl_spec", 440));
    spec.evidence.signoffs.clear();
    refused(&spec, 3, Status::Missing, "hgl_spec without a sign-off");
}

/// A pull request that needs the sign-off is reviewed by neither an author's family nor the
/// signing architect's.
#[test]
fn the_signing_architects_family_cannot_review() {
    let r = recorded();
    let mut f = facts(&r, case(&r, "hgl_core", 425));
    f.authors = Ok(vec![Family::Kimi]);
    for s in &mut f.evidence.signoffs {
        s.family = Family::Gpt;
    }
    let report = refused(&f, 2, Status::Missing, "the signer's family reviewed");
    assert!(line(&report, 2).record.contains("gpt"));
    // A pull request that needs no sign-off is not held to its signer's family.
    let mut f = facts(&r, case(&r, "hgl_core", 422));
    f.authors = Ok(vec![Family::Kimi]);
    for s in &mut f.evidence.signoffs {
        s.family = Family::Gpt;
    }
    assert_eq!(alone(&f).outcome, Outcome::Ready);
}

#[test]
fn paired_asks_at_the_same_main_name_each_other() {
    let r = recorded();
    let mut checked = Vec::new();
    for c in &r.cases {
        let others: Vec<_> = r
            .cases
            .iter()
            .filter(|o| o.repo == c.repo && o.main == c.main && o.pr != c.pr)
            .map(|o| facts(&r, o))
            .collect();
        if let [other] = others.as_slice() {
            let pr = other.pr;
            let report = report(&facts(&r, c), &Ok(others), &shared(&c.repo));
            assert_eq!(report.outcome.exit_code(), 0, "{}", report.text());
            assert_eq!(report.ready_too, [pr]);
            checked.push(c.pr);
        }
    }
    checked.sort_unstable();
    assert_eq!(checked, [419, 422, 439, 440]);
}

/// The batch rule: two ready in one repository are both named, and neither is alone.
#[test]
fn two_ready_in_one_repository() {
    let r = recorded();
    let a = facts(&r, case(&r, "hgl-ai", 1749));
    let mut b = facts(&r, case(&r, "hgl-ai", 1733));
    b.asked = None;
    for (target, other) in [(&a, &b), (&b, &a)] {
        for batch_landing in [false, true] {
            let mut policy = shared("hgl-ai");
            policy.batch_landing = batch_landing;
            let report = report(target, &Ok(vec![other.clone()]), &policy);
            assert_eq!(
                report.outcome.exit_code(),
                if batch_landing { 3 } else { 0 },
                "{}",
                report.text()
            );
            assert_eq!(report.ready_too, [other.pr]);
            assert!(
                line(&report, 9)
                    .record
                    .contains(&format!("also ready: #{}", other.pr))
            );
            if batch_landing {
                assert_eq!(line(&report, 9).status, Status::Missing);
                assert!(report.summary.contains("another is ready too"));
            } else {
                assert_eq!(line(&report, 9).status, Status::Holds);
                assert!(line(&report, 9).record.contains("each lands singly"));
                assert!(!report.summary.contains("only one ready"));
            }
            let unread = super::report(target, &Err("cut short".into()), &policy);
            assert_eq!(line(&unread, 9).status, Status::Missing);
            assert_eq!(unread.outcome.exit_code(), 3);
            assert!(unread.summary.ends_with("missing: batch"));
        }
    }
    // Another one with findings is not ready, so this one is alone.
    let head = b.head().unwrap().to_owned();
    b.evidence.reviews.push(Review {
        seq: u64::MAX,
        reviewer: "r5".into(),
        family: Family::Gpt,
        head,
        clean: false,
        model: String::new(),
        waiver_reason: None,
        review_base: None,
    });
    let report = super::report(&a, &Ok(vec![b]), &shared("hgl-ai"));
    assert_eq!(report.outcome, Outcome::Ready, "\n{}", report.text());
    assert!(line(&report, 9).record.contains("#1733"));
}

fn merge_cases() -> Recorded {
    serde_json::from_str(include_str!("fixtures/merges.json")).unwrap()
}

/// Substitute a proven merge of just the reviewed commit and present main.
/// Keep the recorded reviews. For a signed merge use a typed architect receipt
/// at the parent, leaving the plain notes in the historical records untouched.
fn merge_only(r: &Recorded, c: &Case) -> Facts {
    let mut variant = c.clone();
    variant.head = OTHER.into();
    for Recorded1 { note, .. } in &mut variant.notes {
        if note.sender.as_str() == "architect" {
            note.kind = Kind::Receipt;
            note.body = serde_json::json!({
                "kind": "signoff", "repo": c.repo, "pr": c.pr, "head": note.head,
                "main": c.main, "reviewer": note.sender, "family": "claude",
                "model": "fixture", "verdict": "clean", "evidence": "reviewed parent",
            })
            .to_string();
            let bound = crate::gate::bound_receipt(&r.owner, note, true).unwrap();
            assert_eq!(bound.kind, ReceiptKind::Signoff);
        }
    }
    let mut f = facts(r, &variant);
    let parent = f
        .evidence
        .reviews
        .iter()
        .find(|n| n.clean)
        .unwrap()
        .head
        .clone();
    f.carry = Ok(Some(carry::MainMerge {
        head: variant.head,
        main: variant.main,
        parent,
        signoff: true,
    }));
    f
}

#[test]
fn exact_owner_reviews_preserve_typed_signoff_and_require_proof_to_carry_it() {
    let r = merge_cases();
    let c = case(&r, "hgl_core", 430);
    let mut f = merge_only(&r, c);
    let parent = f.main_merge().unwrap().parent.clone();
    let target = crate::land::owner::Target {
        repo: c.repo.clone(),
        pr: c.pr,
        head: OTHER.into(),
        main: c.main.clone(),
        tree: "a".repeat(40),
        task: 421,
        author: Seat::owner(),
        family: Family::Claude,
    };
    for review in &mut f.evidence.reviews {
        review.head = target.head.clone();
    }
    let controller = Seat::new(&r.controller).unwrap();
    for at in [&target.head, &parent] {
        let mut signed = note("architect", "", Some(at));
        signed.note.kind = Kind::Receipt;
        signed.note.body = serde_json::json!({
            "kind": "signoff", "repo": c.repo, "pr": c.pr, "head": at,
            "main": "b".repeat(40), "reviewer": "architect", "family": "claude",
            "model": "fixture", "verdict": "clean", "evidence": "reviewed before main advanced",
        })
        .to_string();
        let mut candidate = f.clone();
        candidate.evidence.signoffs =
            scoped_evidence([signed], &r.owner, &controller, &seats(c), Some(&target))
                .remove(&(c.repo.clone(), c.pr))
                .unwrap_or_default()
                .signoffs;
        assert_eq!(line(&alone(&candidate), 3).status, Status::Holds);
        candidate.carry = Ok(None);
        assert_eq!(
            line(&alone(&candidate), 3).status,
            if at == &parent {
                Status::Missing
            } else {
                Status::Holds
            }
        );
    }
}

#[test]
fn recorded_asks_and_their_merge_only_variants() {
    let r = merge_cases();
    assert_eq!(r.cases.len(), 3);
    for c in &r.cases {
        // The actual asks merged other branches (#430 and #424) or ended in
        // an edit (#1551, whose exact-head JSON was a plain, misbound note).
        assert_ne!(c.parents.get(1), Some(&c.main));
        refused(&facts(&r, c), 2, Status::Missing, "no main-only proof");
        let f = merge_only(&r, c);
        let parent = &f.main_merge().unwrap().parent;
        let report = alone(&f);
        assert_eq!(report.outcome.exit_code(), 0, "{}", report.text());
        let source = format!("carried from {parent}: merge of main, no shared file");
        assert!(line(&report, 2).record.starts_with(&source));
        assert_eq!(line(&report, 3).record.starts_with(&source), c.pr == 430);
        let mut stale = f.clone();
        stale.asked = Some(c.head.clone());
        refused(&stale, 2, Status::Missing, "proof for another head");
        let mut stale = f.clone();
        stale.main = Ok(c.head.clone());
        refused(&stale, 2, Status::Missing, "proof for another main");
        let mut delta = f.clone();
        delta.evidence.reviews[0].review_base = Some(c.head.clone());
        refused(&delta, 2, Status::Missing, "unlanded delta base");
        delta.bases_on_main.insert(c.head.clone());
        assert_eq!(alone(&delta).outcome, Outcome::Ready);
        let mut blocked = f.clone();
        blocked.threads.as_mut().unwrap().bot_at_parent = 1;
        refused(&blocked, 4, Status::Fails, "P1 at the carried parent");
        let mut findings = f.evidence.reviews[0].clone();
        findings.clean = false;
        findings.seq += 1;
        let mut blocked = f.clone();
        blocked.evidence.reviews.push(findings.clone());
        refused(&blocked, 2, Status::Missing, "newer findings on the parent");
        findings.head = OTHER.into();
        findings.seq = 1;
        let mut blocked = f.clone();
        blocked.evidence.reviews.push(findings);
        refused(
            &blocked,
            4,
            Status::Fails,
            "parent cannot clear head findings",
        );
    }
}

#[test]
fn same_patch_is_review_only_and_needs_a_pass_on_the_tree_that_lands() {
    let r = merge_cases();
    let c = case(&r, "hgl_core", 430);
    let mut f = merge_only(&r, c);
    let m = f.carry.as_mut().unwrap().take().unwrap();
    let tree = "a".repeat(40);
    f.same_patch = Ok(Some(carry::SamePatch {
        head: m.head.clone(),
        main: m.main.clone(),
        ancestors: vec![m.parent],
        tree: tree.clone(),
        shared: "rule".into(),
    }));
    refused(&f, 2, Status::Missing, "no proof of the landing tree");
    f.verdicts = Ok(Verdicts::States(vec![(
        "linux".into(),
        VerdictState::Pass(format!(
            "{} {} pass build host r1 tree={tree}",
            m.head, m.main
        )),
    )]));
    let report = refused(&f, 3, Status::Missing, "sign-off must be renewed");
    assert_eq!(line(&report, 2).status, Status::Holds);
    assert!(
        line(&report, 2)
            .record
            .contains("same patch (hgl-ai#1794 E)")
    );
    f.threads.as_mut().unwrap().bot_on_chain = 1;
    refused(&f, 4, Status::Fails, "bot thread along the chain");
    f.main = Ok(c.head.clone());
    refused(&f, 2, Status::Missing, "main moved");
}

#[test]
fn carried_signatures_exclude_the_signer_and_need_identical_objects() {
    let r = merge_cases();
    let c = case(&r, "hgl_core", 430);
    let base = merge_only(&r, c);
    let mut plain = base.clone();
    plain.evidence = facts(&r, c).evidence;
    assert!(!plain.evidence.signoffs[0].typed);
    refused(
        &plain,
        3,
        Status::Missing,
        "a plain sign-off only covers its own head",
    );
    let mut f = base.clone();
    f.carry.as_mut().unwrap().as_mut().unwrap().signoff = false;
    let report = refused(&f, 3, Status::Missing, "rule file changed");
    assert_eq!(line(&report, 2).status, Status::Holds);
    let mut f = base.clone();
    f.evidence.signoffs[0].family = f.evidence.reviews[0].family;
    refused(&f, 2, Status::Missing, "signing family cannot review");
    let mut f = base.clone();
    f.evidence.objections.push(Objection {
        head: OTHER.into(),
        seq: 1,
        seat: "architect".into(),
    });
    refused(&f, 3, Status::Missing, "withheld at new head");
    let mut f = base;
    f.carry = Err("unreadable Git history".into());
    let report = refused(&f, 2, Status::Missing, "proof failed");
    assert!(line(&report, 3).record.contains("unreadable Git history"));
}

type Unread = fn(&mut Facts);

/// It never prints "all hold" when a record could not be read.
#[test]
fn an_unread_record_is_missing_never_holds() {
    let r = recorded();
    for c in &r.cases {
        let base = facts(&r, c);
        let unread: [(u8, Unread); 7] = [
            (1, |f| f.pull = Err("HTTP 502".into())),
            (2, |f| f.authors = Err("task unknown".into())),
            (5, |f| f.main = Err("ls-remote failed".into())),
            (5, |f| f.verdicts = Err("hub".into())),
            (6, |f| f.merges = Err("git fetch failed".into())),
            (2, |f| f.authors = Ok(Vec::new())),
            (5, |f| {
                f.verdicts = Ok(Verdicts::States(vec![(
                    "linux".into(),
                    VerdictState::Missing(None),
                )]))
            }),
        ];
        for (item, unread) in unread {
            let mut f = base.clone();
            unread(&mut f);
            let report = alone(&f);
            assert_ne!(report.outcome, Outcome::Ready, "\n{}", report.text());
            assert_eq!(
                line(&report, item).status,
                Status::Missing,
                "\n{}",
                report.text()
            );
            assert!(!report.summary.contains("all hold"));
        }
        let mut s = shared(&c.repo);
        s.asks = Err("hub".into());
        let report = super::report(&base, &Ok(Vec::new()), &s);
        assert_eq!(line(&report, 8).status, Status::Missing);
        // No head at all: every item after the first is missing.
        let mut f = base.clone();
        f.asked = None;
        f.pull = Err("HTTP 404".into());
        let report = alone(&f);
        assert!(
            report.lines[1..8]
                .iter()
                .all(|l| l.status == Status::Missing)
        );
        assert_eq!(report.head, None);
    }
}

/// Findings at the head: newer than the clean receipt fail; older ones, and an architect's
/// objection its own later sign-off withdraws, do not.
#[test]
fn findings_are_judged_by_their_order() {
    let r = recorded();
    let mut f = facts(&r, case(&r, "hgl_core", 425));
    let head = f.head().unwrap().to_owned();
    let clean = f
        .evidence
        .reviews
        .iter()
        .filter(|r| r.clean && r.head == head)
        .map(|r| r.seq)
        .max()
        .unwrap();
    f.evidence.reviews.push(Review {
        seq: clean - 1,
        reviewer: "r5".into(),
        family: Family::Gpt,
        head: head.clone(),
        clean: false,
        model: String::new(),
        waiver_reason: None,
        review_base: None,
    });
    assert_eq!(alone(&f).outcome, Outcome::Ready);
    let signed = f.evidence.signoffs.iter().map(|s| s.seq).max().unwrap();
    f.evidence.objections.push(Objection {
        seq: signed.max(clean) + 1,
        seat: "architect".into(),
        head: head.clone(),
    });
    let report = alone(&f);
    assert_eq!(
        line(&report, 4).status,
        Status::Fails,
        "\n{}",
        report.text()
    );
    assert_eq!(
        line(&report, 3).status,
        Status::Missing,
        "a later objection voids the sign-off"
    );
    f.evidence.signoffs.push(Signed {
        typed: false,
        seq: signed.max(clean) + 2,
        seat: "architect".into(),
        family: Family::Claude,
        head,
    });
    assert_eq!(alone(&f).outcome, Outcome::Ready);
}

/// A delta receipt counts only when its review base is on `main`.
#[test]
fn a_delta_receipt_needs_its_base_on_main() {
    let r = recorded();
    let mut f = facts(&r, case(&r, "hgl-ai", 1714));
    for review in &mut f.evidence.reviews {
        review.review_base = Some(OTHER.into());
    }
    let report = refused(&f, 2, Status::Missing, "delta base not on main");
    assert!(line(&report, 2).record.contains("review base"));
    f.bases_on_main.insert(OTHER.into());
    assert_eq!(alone(&f).outcome, Outcome::Ready);
}

fn note(sender: &str, body: &str, head: Option<&str>) -> StreamNote {
    let mut n = Note::new(
        Seat::new(sender).unwrap(),
        Seat::new("controller").unwrap(),
        Kind::Note,
        body,
    );
    n.repo = Some("hgl_core".into());
    n.issue = 430;
    n.head = head.map(str::to_owned);
    StreamNote::new(1, n)
}

fn folded(notes: Vec<StreamNote>) -> Evidence {
    let mut seats = Seats::default();
    seats.insert("architect", Role::Architect, Family::Claude);
    seats.insert("r5", Role::Reviewer, Family::Gpt);
    evidence(notes, "hhenson", &Seat::new("controller").unwrap(), &seats)
        .remove(&("hgl_core".to_string(), 430))
        .unwrap_or_default()
}

/// A plain sign-off is read from its first line, and only from an architect seat.
#[test]
fn plain_sign_offs_and_objections() {
    let a = "a".repeat(40);
    let b = "b".repeat(40);
    let ev = folded(vec![note(
        "architect",
        &format!("[claude] Signoff: hgl_core#430 at {a} on main {b} (review 1).\nmore"),
        None,
    )]);
    assert_eq!(ev.signoffs.len(), 1);
    assert_eq!(
        ev.signoffs[0].head, a,
        "the first full head after the reference"
    );
    assert_eq!(ev.signoffs[0].family, Family::Claude);

    let ev = folded(vec![note(
        "architect",
        "Signoff: hgl_core#430 (task #9).",
        Some(&a),
    )]);
    assert_eq!(ev.signoffs[0].head, a, "the head field");

    for (sender, body, head) in [
        // The head field and the line disagree.
        (
            "architect",
            format!("Signoff: hgl_core#430 at {b}"),
            Some(a.as_str()),
        ),
        // Not an architect seat.
        ("r5", format!("Signoff: hgl_core#430 at {a}"), None),
        (
            "controller",
            format!("Signoff request: hgl_core#430 head {a}"),
            None,
        ),
        // Not on the first line.
        (
            "architect",
            format!("Note.\nSignoff: hgl_core#430 at {a}"),
            None,
        ),
        // No full head.
        (
            "architect",
            "Signoff: hgl_core#430 at aaaaaaaa".to_string(),
            None,
        ),
        // Another repository than the note's.
        ("architect", format!("Signoff: hgl_spec#430 at {a}"), None),
    ] {
        let ev = folded(vec![note(sender, &body, head)]);
        assert!(ev.signoffs.is_empty(), "{body}");
    }

    for body in [
        format!("Findings: hgl_core#430 at {a} on main {b}. No sign-off at this head."),
        format!("[claude] Signoff withheld: hgl_core#430 head {a}, main {b}"),
        format!("[claude] Sign-off withheld: hgl_core#430 head {a} (task #421)."),
        format!("Findings: [claude] (architect, claude-fable-5-2) hgl_core#430 at {a}, on main"),
    ] {
        let ev = folded(vec![note("architect", &body, None)]);
        assert!(ev.signoffs.is_empty(), "{body}");
        assert_eq!(ev.objections.len(), 1, "{body}");
        assert_eq!(ev.objections[0].head, a, "{body}");
    }
}

/// The forge read: Forgejo's pull request object has no `mergeable_state`; labels must be
/// present and the head a full one.
#[test]
fn the_pull_request_read_needs_no_github_merge_state() {
    let forgejo = serde_json::json!({
        "number": 1759, "state": "open", "draft": false, "merged": false, "mergeable": true,
        "user": {"login": "hgl-bot"},
        "labels": [{"name": "ready"}],
        "base": {"ref": "main"},
        "head": {
            "ref": "topic",
            "sha": "8914ee7624e3f702e54848a56990f5420405d3cd",
            "repo": {"full_name": "hhenson/hgl-ai"},
        },
    });
    let pull = crate::forge::parse_land_pull(&forgejo).unwrap();
    assert_eq!(pull.head, "8914ee7624e3f702e54848a56990f5420405d3cd");
    assert_eq!(pull.head_repo.as_deref(), Some("hhenson/hgl-ai"));
    assert_eq!(pull.labels, ["ready"]);
    assert_eq!(pull.author.as_deref(), Some("hgl-bot"));
    for (pointer, value) in [
        ("/labels", serde_json::Value::Null),
        ("/draft", serde_json::Value::Null),
        ("/head/sha", serde_json::json!("8914ee76")),
        ("/base/ref", serde_json::json!("")),
    ] {
        let mut v = forgejo.clone();
        *v.pointer_mut(pointer).unwrap() = value;
        assert!(crate::forge::parse_land_pull(&v).is_err(), "{pointer}");
    }
}

/// Untrusted text is bounded and redacted; the JSON form carries the same lines.
#[test]
fn records_are_bounded_and_redacted_and_json_matches() {
    let r = recorded();
    let mut f = facts(&r, &r.cases[0]);
    f.pull.as_mut().unwrap().labels.push(format!(
        "hold\nghp_abcdefghijklmnopqrstuvwxyz1234567890{}",
        "x".repeat(900)
    ));
    f.pull.as_mut().unwrap().labels.push("hold".into());
    let report = alone(&f);
    let text = report.text();
    assert!(!text.contains("ghp_"));
    assert!(
        report
            .lines
            .iter()
            .all(|l| l.record.len() <= 512 && !l.record.contains('\n'))
    );
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["outcome"], "fails");
    assert_eq!(json["lines"][6]["status"], "fails");
    assert_eq!(json["lines"].as_array().unwrap().len(), 9);
}

fn check(name: &str, status: &str, conclusion: Option<&str>) -> CheckRun {
    CheckRun {
        id: 1,
        name: name.into(),
        status: status.into(),
        conclusion: conclusion.map(String::from),
        commit_status: false,
    }
}

/// Item 4 reads the forge's review threads as the gate counts them; an unread list is
/// missing (PR #1829 review, finding 2).
#[test]
fn review_threads_hold_the_head() {
    let r = recorded();
    for c in &r.cases {
        let base = facts(&r, c);
        let mut f = base.clone();
        f.threads = Ok(Threads {
            other: 1,
            bot_at_head: 0,
            bot_at_parent: 0,
            bot_on_chain: 0,
        });
        let report = refused(&f, 4, Status::Fails, "another's unresolved thread");
        assert!(line(&report, 4).record.contains("1 from others"));
        let mut f = base.clone();
        f.threads = Err("HTTP 502".into());
        let report = refused(&f, 4, Status::Missing, "threads not read");
        assert!(line(&report, 4).record.contains("not read"));
    }
}

/// Item 7 holds on the gate's owner-question scope, not only the pull request's labels
/// (finding 3).
#[test]
fn owner_questions_in_scope_hold_it() {
    let r = recorded();
    let base = facts(&r, case(&r, "hgl_core", 425));
    let mut f = base.clone();
    f.owner_question = Ok(Some(
        "an owner-question label is present on the PR or an associated issue".into(),
    ));
    let report = refused(&f, 7, Status::Fails, "a label on a closing issue");
    assert!(line(&report, 7).record.contains("associated issue"));
    let mut f = base;
    f.owner_question = Err("reading owner-question labels".into());
    refused(&f, 7, Status::Missing, "scope not read");
}

/// Item 5 is the rest of the landing gate too: the tier label, the stack and the hosted
/// checks; each unread record is missing (finding 4).
#[test]
fn the_rest_of_the_gate() {
    let r = recorded();
    let base = facts(&r, case(&r, "hgl-ai", 1749));
    let with = |edit: &dyn Fn(&mut Facts), hosted: Hosted| {
        let mut f = base.clone();
        edit(&mut f);
        let mut s = shared(&f.repo);
        s.hosted = hosted;
        super::report(&f, &Ok(Vec::new()), &s)
    };
    let status = |edit: &dyn Fn(&mut Facts), hosted: Hosted| line(&with(edit, hosted), 5).status;
    let none = Hosted::default;

    // The tier label.
    assert_eq!(
        with(&|f| f.rest.tier = Some(Ok(LandingTier::Labeled(2))), none()).outcome,
        Outcome::Ready
    );
    let report = with(&|f| f.rest.tier = Some(Ok(LandingTier::Missing(2))), none());
    assert_eq!(line(&report, 5).status, Status::Fails);
    assert!(line(&report, 5).record.contains("missing tier label"));
    let low = LandingTier::TooLow {
        label: 1,
        minimum: 3,
    };
    assert_eq!(
        status(&|f| f.rest.tier = Some(Ok(low)), none()),
        Status::Fails
    );
    assert_eq!(
        status(&|f| f.rest.tier = Some(Ok(LandingTier::Moved)), none()),
        Status::Missing
    );
    assert_eq!(
        status(&|f| f.rest.tier = Some(Err("HTTP 502".into())), none()),
        Status::Missing
    );

    // The stack.
    let report = with(&|f| f.rest.predecessor = Ok(Some(1700)), none());
    assert_eq!(line(&report, 5).status, Status::Missing);
    assert!(line(&report, 5).record.contains("stacked on #1700"));
    assert_eq!(
        status(&|f| f.rest.predecessor = Err("HTTP 502".into()), none()),
        Status::Missing
    );

    // Hosted checks: failed, a required one absent, one not done, not read.
    let required = || Hosted {
        required: vec!["ci".into()],
        ..Hosted::default()
    };
    let green = |f: &mut Facts| f.rest.checks = Ok(vec![check("ci", "completed", Some("success"))]);
    assert_eq!(with(&green, required()).outcome, Outcome::Ready);
    let report = with(&|_| {}, required());
    assert_eq!(line(&report, 5).status, Status::Missing);
    assert!(
        line(&report, 5)
            .record
            .contains("required checks missing: ci")
    );
    let pending = |f: &mut Facts| f.rest.checks = Ok(vec![check("ci", "in_progress", None)]);
    assert_eq!(status(&pending, required()), Status::Missing);
    let failed = |f: &mut Facts| {
        f.rest.checks = Ok(vec![check("ci", "completed", Some("failure"))]);
    };
    assert_eq!(status(&failed, required()), Status::Fails);
    assert_eq!(
        status(&|f| f.rest.checks = Err("HTTP 502".into()), none()),
        Status::Missing
    );

    // Advisory after the local verdicts: hosted checks hold nothing, unless the local
    // verdicts are skipped.
    let advisory = || Hosted {
        advisory: true,
        ..required()
    };
    assert_eq!(with(&failed, advisory()).outcome, Outcome::Ready);
    let skipped = |f: &mut Facts| {
        failed(f);
        f.verdicts = Ok(Verdicts::Skipped);
    };
    assert_eq!(status(&skipped, advisory()), Status::Fails);

    // Relaxed paths: the optional checks are not waited for once the required ones pass,
    // and not when the file list was not read.
    let relaxed = || Hosted {
        relax_paths: vec![Regex::new("^crates/").unwrap()],
        relax_required: vec!["ci".into()],
        relax_optional: vec![Regex::new("^slow$").unwrap()],
        ..required()
    };
    let slow = |f: &mut Facts| {
        f.rest.checks = Ok(vec![
            check("ci", "completed", Some("success")),
            check("slow", "queued", None),
        ]);
    };
    let crates_only = |f: &mut Facts| {
        slow(f);
        f.comparison = Ok(vec![ChangedPath {
            path: "crates/gh/src/lib.rs".into(),
            previous_path: None,
            status: "modified".into(),
        }]);
    };
    assert_eq!(with(&crates_only, relaxed()).outcome, Outcome::Ready);
    let docs_too = |f: &mut Facts| {
        crates_only(f);
        f.comparison.as_mut().unwrap().push(ChangedPath {
            path: "docs/roles.md".into(),
            previous_path: None,
            status: "modified".into(),
        });
    };
    assert_eq!(status(&docs_too, relaxed()), Status::Missing);
    let unread = |f: &mut Facts| {
        slow(f);
        f.comparison = Err("unread".into());
    };
    assert_eq!(status(&unread, relaxed()), Status::Missing);
}

/// An unread file list is missing for item 3 even with a sign-off at the head (finding 5).
#[test]
fn an_unread_file_list_is_missing_even_when_signed() {
    let r = recorded();
    let mut f = facts(&r, case(&r, "hgl_core", 425));
    assert!(!f.evidence.signoffs.is_empty());
    f.changes = Err("git diff failed".into());
    let report = refused(&f, 3, Status::Missing, "unread with a sign-off");
    assert!(line(&report, 3).record.contains("unknown"));
}

/// A hold stops it only where `Hold::covers` holds the controller on one of its live hosts:
/// a host-only hold exempts the controller, and a hold naming it on another host does not
/// cover it. An unresolved controller host fails closed only for a hold that names it.
#[test]
fn a_hold_on_the_controllers_host() {
    let r = recorded();
    let f = facts(&r, &r.cases[0]);
    let with = |hold: &str, hosts: Read<Vec<String>>| {
        let mut s = shared(&f.repo);
        s.holds = Holds::parse(Some(&format!(
            r#"{{"next":2,"holds":[{{"id":1,{hold}"reason":"r","by":"o","at":"x"}}]}}"#
        )));
        s.controller_hosts = hosts;
        super::report(&f, &Ok(Vec::new()), &s)
    };
    let hub = || Ok(vec!["hub".to_string()]);
    let builder = || Ok(vec!["builder".to_string()]);

    // Host only: the controller is not held, wherever it runs or whether that is known.
    let host_only = r#""host":"hub","#;
    assert_eq!(with(host_only, hub()).outcome, Outcome::Ready);
    assert_eq!(with(host_only, Ok(Vec::new())).outcome, Outcome::Ready);
    assert_eq!(with(host_only, Err("hub".into())).outcome, Outcome::Ready);

    // The controller named on its own host: held; on another host: not.
    let named = r#""host":"hub","seats":["controller"],"#;
    let report = with(named, hub());
    assert_eq!(line(&report, 7).status, Status::Missing);
    assert!(
        line(&report, 7)
            .record
            .contains("on the controller at its host hub")
    );
    assert_eq!(with(named, builder()).outcome, Outcome::Ready);
    // Its host unknown or unread: missing.
    assert_eq!(
        line(&with(named, Ok(Vec::new())), 7).status,
        Status::Missing
    );
    assert_eq!(
        line(&with(named, Err("hub".into())), 7).status,
        Status::Missing
    );

    // Another seat on the controller's host: not held.
    let other = r#""host":"hub","seats":["w32"],"#;
    assert_eq!(with(other, hub()).outcome, Outcome::Ready);
}

/// The controller's hosts are the live hosts that serve its seat.
#[test]
fn controller_hosts_from_live_records() {
    let host = |name: &str, seat: &str| -> HostRecord {
        serde_json::from_value(serde_json::json!({
            "host": name,
            "seats": [{
                "seat": seat,
                "role": "controller",
                "runtime": "claude",
                "family": "claude",
                "model": "m",
            }],
            "updated_at": "20261212T000000Z",
            "memcap_gb": 1,
            "work_root_free_gb": 1,
        }))
        .expect("a host record")
    };
    let controller = Seat::new("controller").unwrap();
    let hosts = [host("hub", "controller"), host("builder", "w1")];
    assert_eq!(controller_hosts(&hosts, &controller), ["hub"]);
}

#[test]
fn capacity_reports_clean_current_heads_even_while_builds_wait() {
    let r = recorded();
    let mut base = facts(&r, case(&r, "hgl-ai", 1714));
    let shared = shared(&base.repo);
    let attention = |f: &Facts| crate::cap::needs_attention(f, &shared).0;
    base.verdicts = Ok(Verdicts::States(vec![(
        "test".into(),
        VerdictState::Missing(None),
    )]));
    assert!(!attention(&base));
    assert!(
        crate::cap::needs_attention(&base, &shared)
            .1
            .contains("waits for: gate")
    );
    let mut f = base.clone();
    f.verdicts = Ok(Verdicts::States(vec![(
        "test".into(),
        VerdictState::Fail("failed".into()),
    )]));
    assert!(attention(&f));
    let mut f = base.clone();
    f.pull.as_mut().unwrap().draft = true;
    assert!(attention(&f));
    let mut f = base.clone();
    f.merges = Ok(Merge::Conflict(vec![]));
    assert!(attention(&f));
    let mut f = base.clone();
    f.asked = Some(OTHER.into());
    f.pull.as_mut().unwrap().head = OTHER.into();
    assert!(attention(&f));
    let mut f = base.clone();
    f.evidence.unread.push(base.asked.clone());
    assert!(attention(&f));
    let mut f = base.clone();
    f.evidence.reviews.clear();
    assert!(attention(&f));
    let mut f = base.clone();
    f.evidence.reviews.push(Review {
        seq: u64::MAX,
        reviewer: "reviewer".into(),
        family: Family::Gpt,
        head: f.head().unwrap().into(),
        clean: false,
        model: String::new(),
        waiver_reason: None,
        review_base: None,
    });
    assert!(attention(&f));
    let mut f = base.clone();
    f.threads = Err("unreadable".into());
    assert!(attention(&f));
    // Each invalidates the earlier release without a push or note.
    let mut f = base.clone();
    f.pull.as_mut().unwrap().base = "other".into();
    assert!(attention(&f));
    let mut f = base.clone();
    f.threads = Ok(Threads {
        other: 1,
        bot_at_head: 0,
        bot_at_parent: 0,
        bot_on_chain: 0,
    });
    assert!(attention(&f));
    let mut f = base.clone();
    f.rest.checks = Ok(vec![CheckRun {
        id: 1,
        name: "CI".into(),
        status: "completed".into(),
        conclusion: Some("failure".into()),
        commit_status: false,
    }]);
    let mut required = shared.clone();
    required.hosted.advisory = false;
    assert!(crate::cap::needs_attention(&f, &required).0);
    let mut f = base.clone();
    f.comparison = Err("unreadable".into());
    assert!(attention(&f));
    base.verdicts = Err("unreadable".into());
    assert!(attention(&base));
}

#[test]
fn capacity_does_not_mark_carried_or_ineligible_receipts_clean() {
    let r = merge_cases();
    for c in &r.cases {
        let f = merge_only(&r, c);
        let shared = shared(&f.repo);
        let carried = alone(&f);
        assert_eq!(line(&carried, 2).status, Status::Holds);
        assert!(line(&carried, 2).record.contains("carried from"));

        let (attention, reason) = crate::cap::needs_attention(&f, &shared);
        assert!(attention, "carried receipt alone needs attention: {reason}");
        assert!(reason.contains("no eligible clean review"), "{reason}");

        let parent_review = f.evidence.reviews.iter().find(|n| n.clean).unwrap().clone();

        // An ineligible clean delta receipt at H (base not on main) needs attention,
        // while land check still carries the eligible parent receipt.
        let mut ineligible_delta = f.clone();
        ineligible_delta.evidence.reviews.push(Review {
            seq: u64::MAX,
            reviewer: parent_review.reviewer.clone(),
            family: parent_review.family,
            head: OTHER.into(),
            clean: true,
            model: String::new(),
            waiver_reason: None,
            review_base: Some(c.head.clone()),
        });
        let (attention, reason) = crate::cap::needs_attention(&ineligible_delta, &shared);
        assert!(attention, "ineligible delta at H needs attention: {reason}");
        assert!(reason.contains("no eligible clean review"), "{reason}");
        let carried_too = alone(&ineligible_delta);
        assert_eq!(line(&carried_too, 2).status, Status::Holds);
        assert!(line(&carried_too, 2).record.contains("carried from"));

        // An ineligible clean receipt from an author family at H also needs attention.
        let mut ineligible_family = f.clone();
        ineligible_family.evidence.reviews.push(Review {
            seq: u64::MAX,
            reviewer: "author-seat".into(),
            family: *f.authors.as_ref().unwrap().first().unwrap(),
            head: OTHER.into(),
            clean: true,
            model: String::new(),
            waiver_reason: None,
            review_base: None,
        });
        assert!(crate::cap::needs_attention(&ineligible_family, &shared).0);

        // Same-patch carry alone also needs attention while land check holds.
        let mut patch_only = f.clone();
        let m = patch_only.carry.as_mut().unwrap().take().unwrap();
        let tree = "a".repeat(40);
        patch_only.same_patch = Ok(Some(carry::SamePatch {
            head: m.head.clone(),
            main: m.main.clone(),
            ancestors: vec![m.parent],
            tree: tree.clone(),
            shared: "rule".into(),
        }));
        patch_only.verdicts = Ok(Verdicts::States(vec![(
            "test".into(),
            VerdictState::Pass(format!(
                "{} {} pass build host r1 tree={tree}",
                m.head, m.main
            )),
        )]));
        assert_eq!(line(&alone(&patch_only), 2).status, Status::Holds);
        assert!(crate::cap::needs_attention(&patch_only, &shared).0);

        // An eligible clean receipt at H changes the diagnostic only.
        let mut eligible = f.clone();
        eligible.evidence.reviews.push(Review {
            seq: u64::MAX,
            reviewer: parent_review.reviewer,
            family: parent_review.family,
            head: OTHER.into(),
            clean: true,
            model: String::new(),
            waiver_reason: None,
            review_base: None,
        });
        let (attention, reason) = crate::cap::needs_attention(&eligible, &shared);
        assert!(!attention, "eligible receipt at H is clean: {reason}");
        assert!(reason.contains(&format!("clean at {OTHER}")), "{reason}");
    }
}

#[test]
fn exempt_receipt_can_answer_an_older_architect_objection() {
    let recording = recorded();
    let c = case(&recording, "hgl-ai", 1749);
    for bump in [false, true] {
        let mut f = facts(&recording, c);
        let mut context = shared(&c.repo);
        context.receipt = bump;
        context.owner_bar = false;
        if bump {
            f.rest.tier = Some(Ok(crate::tier::LandingTier::RecordedBump));
        }
        f.evidence.reviews.retain(|r| r.head == c.head);
        f.evidence.reviews[0].seq = 11;
        f.evidence.objections.push(Objection {
            head: c.head.clone(),
            seq: 10,
            seat: "architect".into(),
        });
        let check = |f: &Facts, expected| {
            let items = judge(f, &context);
            assert_eq!(items[1].status, Status::Holds);
            assert_eq!(items[3].status, expected, "{items:?}");
        };
        check(&f, Status::Holds);
        f.evidence.objections.last_mut().unwrap().seq = 12;
        check(&f, Status::Fails);
        f.evidence.objections.last_mut().unwrap().seq = 10;
        f.authors = Ok(vec![f.evidence.reviews[0].family]);
        check(&f, Status::Fails);
        f.authors = Err("unread".into());
        check(&f, Status::Fails);
    }
}

/// Exercise both public decisions, including the gate's on-demand read
/// boundary. Only Land's common prerequisites are under comparison.
#[test]
fn gate_and_land_agree_on_the_same_evidence() {
    use crate::gate::{self, Opts, SeenReceipt, Step};
    use hgl_ai_config::github::HostedChecks;
    let recording = recorded();
    let c = case(&recording, "hgl-ai", 1749);
    let original = c
        .notes
        .iter()
        .find_map(|n| {
            let r = gate::bound_receipt(&recording.owner, &n.note, true)?;
            (r.head == c.head).then_some(r)
        })
        .unwrap();
    let docs = Regex::new("^docs/").unwrap();
    let optional = Regex::new("^slow$").unwrap();
    let ci = Regex::new("^ci$").unwrap();
    for (scenario, ready) in [
        ("complete", true),
        ("receipt disabled", true),
        ("recorded bump", true),
        ("disabled with earlier finding", true),
        ("bump with earlier finding", true),
        ("disabled with open thread", false),
        ("advisory with relaxed paths", true),
        ("intermediate objection", true),
        ("generated pending with P1", false),
        ("generated unread with P1", false),
        ("required status pending after run", false),
        ("required slow", false),
        ("optional slow", true),
        ("rename out of source", false),
        ("299 docs", true),
        ("300 docs", false),
        ("300 complete docs", false),
        ("298 docs and rename", false),
        ("297 docs and rename", true),
        ("missing receipt", false),
        ("missing authors", false),
        ("author review", false),
        ("newer finding", false),
        ("excluded clean after finding", false),
        ("later independent clean", true),
        ("absent platform", false),
        ("missing build", false),
        ("failed build", false),
        ("not run", false),
        ("unread checks", false),
        ("advisory failure", true),
        ("skip without check", false),
        ("skip with failure", false),
        ("skip with pass", true),
        ("same patch", true),
        ("moved main", false),
    ] {
        let mut land = facts(&recording, c);
        land.evidence.reviews.retain(|r| r.head == c.head);
        let mut rules = crate::testutil::settings().gate_rules(&c.repo);
        rules.verdicts.clone_from(&c.verdicts);
        rules.owner_bar = false;
        rules.receipt = true;
        rules.carry_same_patch = true;
        rules.hosted = HostedChecks::Advisory;
        rules.required_checks.clear();
        rules.relax_required = vec!["ci".into()];
        let mut context = shared(&c.repo);

        let mut gate = gate::Facts {
            pr: gate::Pr {
                mergeable: Some(true),
                ..gate_pr(land.pull.as_ref().unwrap())
            },
            tier: Some(LandingTier::Labeled(3)),
            behind: Some(0),
            predecessor: Some(None),
            parents: Some(Vec::new()),
            threads: Some(Default::default()),
            comparison: Some(Vec::new()),
            pr_files: Some(Vec::new()),
            diff: Some(Ok(String::new())),
            closing_block: Some(None),
            ..Default::default()
        };
        land.rest.tier = gate.tier.map(Ok);
        match scenario {
            "receipt disabled"
            | "recorded bump"
            | "disabled with earlier finding"
            | "bump with earlier finding"
            | "disabled with open thread" => {
                rules.receipt = scenario.contains("bump");
                if rules.receipt {
                    gate.tier = Some(LandingTier::RecordedBump);
                    land.rest.tier = gate.tier.map(Ok);
                }
                land.authors = Ok(Vec::new());
                if scenario.ends_with("earlier finding") {
                    let mut finding = land.evidence.reviews[0].clone();
                    finding.clean = false;
                    finding.seq -= 1;
                    land.evidence.reviews.insert(0, finding);
                } else {
                    land.evidence.reviews.clear();
                }
                if scenario == "disabled with open thread" {
                    gate.threads.as_mut().unwrap().other = 1;
                    land.threads.as_mut().unwrap().other = 1;
                }
            }
            "advisory with relaxed paths" => {
                rules.verdicts_skip_paths.clear();
                rules.relax_paths = vec![docs.clone()];
                rules.relax_optional = vec![optional.clone()];
                land.rest.checks = Ok(vec![
                    check("ci", "completed", Some("success")),
                    check("slow", "queued", None),
                ]);
                gate.comparison = None;
                assert!(!policy::needs_comparison(
                    &rules,
                    land.rest.checks.as_deref().ok()
                ));
            }
            "intermediate objection" | "generated pending with P1" | "generated unread with P1" => {
                let middle = "c".repeat(40);
                let ancestors = vec![middle.clone(), OTHER.into()];
                land.evidence.reviews[0].head = OTHER.into();
                let generated = if scenario == "intermediate objection" {
                    land.evidence.objections.push(Objection {
                        head: middle.clone(),
                        seq: 99,
                        seat: "architect".into(),
                    });
                    gate.parents = Some(vec![middle, c.main.clone()]);
                    gate.receipt_carry = Some(Ok(Some(ancestors.clone())));
                    None
                } else {
                    let files = vec!["gen.txt".to_owned()];
                    gate.declared = vec![hgl_ai_build::recipe::Generated {
                        step: "check".into(),
                        paths: files.clone(),
                    }];
                    gate.generated_carry = Some(Ok(Some(generated::GeneratedCarry {
                        ancestors: ancestors.clone(),
                        files: files.clone(),
                        steps: vec!["check".into()],
                    })));
                    let proof = if scenario == "generated unread with P1" {
                        land.verdicts = Err("unread".into());
                        Err("unread".into())
                    } else {
                        let waiting = generated::Proof::Waiting("queued".into());
                        gate.generated_proof = Some(waiting.clone());
                        let Ok(Verdicts::States(states)) = &mut land.verdicts else {
                            unreachable!()
                        };
                        states[0].1 = VerdictState::Building("queued".into());
                        Ok(waiting)
                    };
                    let thread = crate::forge::ReviewThread {
                        id: "1".into(),
                        resolved: false,
                        seen: None,
                        first_comment: Some(crate::forge::ReviewThreadComment {
                            author: Some("review-bot".into()),
                            author_is_bot: true,
                            body: "![P1 Badge](badge) finding".into(),
                            commit: Some(OTHER.into()),
                            discussion_url: None,
                        }),
                    };
                    let threads = gate::unresolved_threads(&[thread], "review-bot");
                    land.threads.as_mut().unwrap().bot_on_chain = threads.bot_at(OTHER);
                    gate.threads = Some(threads);
                    Some((files, proof))
                };
                land.review_chain = Ok(Some(ReviewChain {
                    head: c.head.clone(),
                    main: c.main.clone(),
                    ancestors,
                    generated,
                }));
            }
            "required status pending after run" => {
                rules.relax_paths = vec![docs.clone()];
                rules.relax_optional = vec![ci.clone()];
                rules.verdicts_skip_paths = vec![docs.clone()];
                rules.verdicts_skipped = true;
                rules.verdicts.clear();
                let paths = vec![ChangedPath {
                    path: "docs/guide.md".into(),
                    previous_path: None,
                    status: "added".into(),
                }];
                gate.comparison = Some(paths.clone());
                land.comparison = Ok(paths);
                land.verdicts = Ok(Verdicts::Skipped);
                let mut pending = check("ci", "queued", None);
                pending.commit_status = true;
                land.rest.checks = Ok(vec![check("ci", "completed", Some("success")), pending]);
            }
            "required slow"
            | "optional slow"
            | "rename out of source"
            | "299 docs"
            | "300 docs"
            | "300 complete docs"
            | "298 docs and rename"
            | "297 docs and rename" => {
                let count = match scenario {
                    "299 docs" => 299,
                    "300 docs" | "300 complete docs" => 300,
                    "298 docs and rename" => 299,
                    "297 docs and rename" => 298,
                    _ => 1,
                };
                let mut files = (0..count)
                    .map(|i| ChangedPath {
                        path: format!("docs/{i}.md"),
                        status: "added".into(),
                        previous_path: None,
                    })
                    .collect::<Vec<_>>();
                if scenario.ends_with("and rename") {
                    files[0].status = "renamed".into();
                    files[0].previous_path = Some("docs/before.md".into());
                }
                if scenario == "rename out of source" {
                    files[0] = ChangedPath {
                        path: "docs/logic.md".into(),
                        previous_path: Some("src/logic.rs".into()),
                        status: "renamed".into(),
                    };
                }
                // Land can see all the files in Git even when the provider
                // returns IncompleteComparison (covered by the GitHub adapter test).
                land.changes = Ok(files.clone());
                let compared = if scenario == "300 docs" {
                    Err(Error::IncompleteComparison("file limit".into()))
                } else {
                    Ok(files)
                };
                let paths = policy::comparison_paths(compared).unwrap();
                gate.comparison = Some(paths.clone());
                land.comparison = Ok(paths);
                rules.hosted = HostedChecks::Required;
                land.rest.checks = Ok(vec![check("ci", "completed", Some("success"))]);
                if count > 1 {
                    rules.verdicts_skip_paths = vec![docs.clone()];
                    rules.verdicts_skipped = gate::every_path_matches(
                        gate.comparison.as_ref().unwrap(),
                        &rules.verdicts_skip_paths,
                    );
                    if rules.verdicts_skipped {
                        rules.verdicts.clear();
                    }
                    land.verdicts = if gate::every_path_matches(
                        land.comparison.as_ref().unwrap(),
                        &rules.verdicts_skip_paths,
                    ) {
                        Ok(Verdicts::Skipped)
                    } else {
                        Ok(Verdicts::States(Vec::new()))
                    };
                } else {
                    rules.relax_paths = vec![docs.clone()];
                    rules.relax_optional = vec![optional.clone()];
                    if scenario == "required slow" {
                        rules.required_checks.push("slow".into());
                    }
                    land.rest
                        .checks
                        .as_mut()
                        .unwrap()
                        .push(check("slow", "queued", None));
                }
            }
            "missing receipt" => land.evidence.reviews.clear(),
            "missing authors" => land.authors = Err("unread".into()),
            "author review" => land.authors = Ok(vec![original.family]),
            "unread checks" => land.rest.checks = Err("not read".into()),
            "newer finding" | "later independent clean" | "excluded clean after finding" => {
                let mut review = land.evidence.reviews[0].clone();
                review.clean = false;
                review.seq += 1;
                land.evidence.reviews.push(review.clone());
                if scenario != "newer finding" {
                    review.seq += 1;
                    review.clean = true;
                    if scenario == "excluded clean after finding" {
                        review.family = land.authors.as_ref().unwrap()[0];
                    }
                    land.evidence.reviews.push(review);
                }
            }
            "absent platform" | "missing build" | "failed build" | "not run" => {
                let Ok(Verdicts::States(states)) = &mut land.verdicts else {
                    unreachable!()
                };
                match scenario {
                    "absent platform" => {
                        states.pop();
                    }
                    "missing build" => states[0].1 = VerdictState::Missing(None),
                    "not run" => states[0].1 = VerdictState::NotRun("refused".into()),
                    _ => states[0].1 = VerdictState::Fail("failed".into()),
                }
            }
            "skip without check" | "skip with failure" | "skip with pass" | "advisory failure" => {
                if scenario.starts_with("skip") {
                    land.verdicts = Ok(Verdicts::Skipped);
                    rules.verdicts_skipped = true;
                    rules.verdicts.clear();
                }
                if scenario != "skip without check" {
                    let result = if scenario == "skip with pass" {
                        "success"
                    } else {
                        "failure"
                    };
                    land.rest.checks = Ok(vec![check("ci", "completed", Some(result))]);
                }
            }
            "same patch" | "moved main" => {
                let tree = "a".repeat(40);
                land.evidence.reviews[0].head = OTHER.into();
                gate.parents = Some(vec![OTHER.into(), c.main.clone()]);
                gate.receipt_carry = Some(Ok(None));
                land.same_patch = Ok(Some(carry::SamePatch {
                    head: c.head.clone(),
                    main: c.main.clone(),
                    ancestors: vec![OTHER.into()],
                    shared: "rule".into(),
                    tree: tree.clone(),
                }));
                let Ok(Verdicts::States(states)) = &mut land.verdicts else {
                    unreachable!()
                };
                for (_, state) in states {
                    *state = VerdictState::Pass(format!(
                        "{} {} pass build host r1 tree={tree}",
                        c.head, c.main
                    ));
                }
                if scenario == "moved main" {
                    land.main = Ok("b".repeat(40));
                }
            }
            _ => {}
        }
        context.receipt = rules.receipt;
        context.hosted = Hosted::of(&rules);
        gate.main = land.main.clone().ok();
        gate.authors = Some(land.authors.clone());
        gate.same_patch = Some(land.same_patch.clone());
        gate.checks = land.rest.checks.clone().ok();
        gate.verdicts = land.verdicts.as_ref().ok().map(|v| match v {
            Verdicts::States(states) => states.clone(),
            _ => Vec::new(),
        });
        gate.receipts = Some(Ok(land
            .evidence
            .reviews
            .iter()
            .map(|review| {
                let mut receipt = original.clone();
                receipt.family = review.family;
                receipt.head.clone_from(&review.head);
                receipt.verdict = if review.clean {
                    Verdict::Clean
                } else {
                    Verdict::Findings
                };
                SeenReceipt {
                    source_seq: review.seq,
                    sender: review.reviewer.clone(),
                    receipt,
                }
            })
            .collect()));
        let step = gate::decide(&gate, &c.repo, &c.head, &rules, &Opts::default());
        let items = judge(&land, &context);
        let holds = items[..7].iter().all(|line| line.status == Status::Holds);
        assert_eq!(holds, ready, "{scenario}: {items:?}");
        if scenario == "required status pending after run" {
            assert_ne!(items[4].status, Status::Holds);
        }
        if scenario.ends_with("with P1") {
            assert_eq!(items[3].status, Status::Fails);
            assert!(items[3].record.contains("P0/P1"));
            assert!(matches!(&step, Step::Done(o) if o.failure == gate::GateFailure::Unresolved));
        }
        if scenario == "advisory with relaxed paths" {
            assert!(!crate::cap::needs_attention(&land, &context).0);
        }
        if scenario.ends_with("earlier finding") {
            assert!(crate::cap::needs_attention(&land, &context).0);
            let mut current = land.clone();
            current.authors = Ok(c.authors.iter().map(|a| family(a)).collect());
            assert!(!crate::cap::needs_attention(&current, &context).0);
            let finding = &mut current.evidence.reviews[0];
            finding.seq += 2;
            assert!(crate::cap::needs_attention(&current, &context).0);
            assert!(super::ready(&current, &context));
        }
        if scenario == "not run" {
            assert!(matches!(&step, Step::Done(o) if !o.retry && o.kind() == gate::Kind::Blocked));
            assert_eq!(items[4].status, Status::Fails);
            let (attention, why) = crate::cap::needs_attention(&land, &context);
            assert!(attention && why.contains("gate failed"), "{why}");
        }
        if matches!(scenario, "receipt disabled" | "recorded bump") {
            assert!(crate::cap::needs_attention(&land, &context).0);
        }
        if scenario == "unread checks" {
            assert_eq!(step, Step::NeedApproved(gate::Need::Checks));
            assert!(crate::cap::needs_attention(&land, &context).0);
        } else {
            assert!(
                matches!(step, Step::Done(_) | Step::Merge(_)),
                "{scenario}: {step:?}"
            );
        }
        assert_eq!(
            matches!(step, Step::Merge(_)),
            holds,
            "{scenario}: {step:?}"
        );
    }
}

#[test]
fn compiler_accepts_each_verified_review_without_a_model_specific_final() {
    let r = recorded();
    let mut f = facts(&r, case(&r, "hgl-compiler", 1560));
    f.authors = Ok(vec![Family::Gpt]);
    let reviews = f.evidence.reviews.clone();
    let fixture = case(&r, "hgl-compiler", 1560);
    f.verified = Some(policy::VerifiedReviews::fixture(
        fixture.notes.iter().filter_map(|n| {
            crate::state::parse_receipt(&n.note.body).map(|review| (n.seq, review))
        }),
    ));
    assert_eq!(alone(&f).outcome, Outcome::Ready);
    f.evidence.reviews.retain(|r| r.model.ends_with("-sol"));
    assert_eq!(alone(&f).outcome, Outcome::Ready);
    let report = alone(&f);
    assert_eq!(report.outcome, Outcome::Ready);
    assert_eq!(report.sol.unwrap().head, f.head().unwrap());
    for r in &mut f.evidence.reviews {
        r.review_base = Some(OTHER.into());
    }
    assert!(
        alone(&f).sol.is_none(),
        "off-main deltas do not enter a wide review"
    );
    f.evidence.reviews = reviews;
    assert!(alone(&f).sol.is_none(), "Astra already reviewed this head");
    f.evidence.reviews.retain(|r| r.model.ends_with("-astra"));
    assert_eq!(alone(&f).outcome, Outcome::Ready);
}

#[test]
fn an_absent_reviewer_needs_a_matching_send_time_identity() {
    let mut note = Note::new(
        Seat::new("r5").unwrap(),
        Seat::new("controller").unwrap(),
        hgl_ai_proto::Kind::Receipt,
        "",
    );
    let mut r = crate::state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
    r.reviewer = note.sender.clone();
    r.family = Family::Gpt;
    r.model = "gpt-6.3-astra".into();
    let seats = Seats::default();
    // A legacy receipt with no stamp gets the check every model gets: only a
    // conflicting live record refuses it (hgl-ai#2588; it was refused by
    // model name on main).
    assert!(seats.review_identity(&note, &r, true));
    r.model = "gemini-4-neon".into();
    assert!(seats.review_identity(&note, &r, true));
    r.model = "gpt-6.3-astra".into();
    note.receipt_identity = Some((Role::Implementor, "gpt".into(), r.model.clone()));
    assert!(!seats.review_identity(&note, &r, true));
    note.receipt_identity = Some((Role::Reviewer, "gpt".into(), r.model.clone()));
    assert!(!seats.accepts_review(&StreamNote::new(1, note.clone()), &r));
    assert!(seats.review_identity(&note, &r, true));
    r.model = "gpt-6.2-sol".into();
    assert!(!seats.review_identity(&note, &r, true));
}

#[test]
fn stamped_findings_survive_reassignment_and_block_earlier_approvals() {
    let mut seats = Seats::default();
    seats.insert("r1", Role::Implementor, Family::Claude);
    seats.insert("r2", Role::Reviewer, Family::Kimi);
    for (sender, model) in [("r2", "gpt-6.3-astra"), ("r1", "gpt-6.2-sol")] {
        let mut rounds = policy::Reviews::for_pull(policy::Rule::Independent, None);
        rounds.record_receipt(
            OTHER,
            1,
            0,
            Verdict::Clean,
            true,
            (Family::Gpt, "gpt-6.2-sol", "r1", None),
        );
        let mut r = crate::state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
        r.verdict = Verdict::Findings;
        r.family = Family::Gpt;
        r.model = model.into();
        r.reviewer = Seat::new(sender).unwrap();
        let mut note = Note::new(
            r.reviewer.clone(),
            Seat::new("controller").unwrap(),
            hgl_ai_proto::Kind::Receipt,
            "",
        );
        note.receipt_identity = Some((Role::Reviewer, "gpt".into(), model.into()));
        let ordinary = StreamNote::new(3, note.clone());
        assert!(seats.accepts_review(&ordinary, &r));
        let mut legacy = note.clone();
        legacy.receipt_identity = None;
        assert!(seats.review_identity(&legacy, &r, false));
        assert!(seats.review_identity(&note, &r, true));
        rounds.record_receipt(
            OTHER,
            3,
            2,
            r.verdict,
            false,
            (r.family, &r.model, sender, None),
        );
        assert_eq!(rounds.at(OTHER).verdict(), Some(Verdict::Findings));
        r.verdict = Verdict::Clean;
        assert!(!seats.accepts_review(&ordinary, &r));
        assert!(!seats.review_identity(&legacy, &r, false));
        r.verdict = Verdict::Findings;
        r.model = "wrong".into();
        assert!(!seats.review_identity(&note, &r, true));
    }
}
