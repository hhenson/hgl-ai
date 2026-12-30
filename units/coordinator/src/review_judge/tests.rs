//! Table tests over revision 1 (2026-12-19) and the second fixture (2026-12-14) with the
//! cases of hgl-ai#2526 comment 90777, then one test per condition (comment 90732 §5).

use super::*;
use crate::review_policy::{DEC14, DEC19};

fn judge(policy: Result<&PolicyDoc, &str>, change: &Change, receipts: &[Receipt]) -> Judgement {
    super::judge(policy, change, receipts, &Tuning::default())
}

fn within(limit: usize) -> Tuning {
    Tuning {
        review_search_limit: limit,
        ..Tuning::default()
    }
}

fn doc(text: &str, revision: u64) -> PolicyDoc {
    PolicyDoc::fixture(text, revision)
}

fn known(v: &[&str]) -> Fact<Vec<String>> {
    Fact::Known(v.iter().map(|s| s.to_string()).collect())
}

/// GPT-only work by w33, class standard, no finding, no sign-off.
fn gpt_change() -> Change {
    Change {
        labels: None,
        repo: Fact::Known("hgl-ai".into()),
        authors: known(&["gpt"]),
        contributors: known(&["w33"]),
        signers: known(&[]),
        class: Fact::Known("standard".into()),
        risk: Fact::Known("low".into()),
        last_finding: Fact::Known(None),
    }
}

fn claude_change() -> Change {
    Change {
        authors: known(&["claude"]),
        ..gpt_change()
    }
}

fn rc(seq: u64, seat: &str, family: &str, model: &str, proof: Proof) -> Receipt {
    Receipt {
        seq,
        seat: seat.into(),
        family: family.into(),
        model: model.into(),
        effort: Fact::Unknown("not recorded".into()),
        runtime: Fact::Known("agy".into()),
        verdict: "clean".into(),
        proof: ProofFact::Proven {
            kind: proof,
            note: None,
        },
        main: MainFact::Current,
        carry: Carry::Exact,
    }
}

fn neon(seq: u64, seat: &str) -> Receipt {
    rc(seq, seat, "gemini", "gemini-4-neon", Proof::Bridge)
}

fn carbon(seq: u64, seat: &str) -> Receipt {
    rc(seq, seat, "gemini", "gemini-4-carbon", Proof::Bridge)
}

fn sol(seq: u64, seat: &str) -> Receipt {
    rc(seq, seat, "gpt", "gpt-6.2-sol", Proof::Sender)
}

fn astra(seq: u64, seat: &str, effort: &str) -> Receipt {
    Receipt {
        effort: Fact::Known(effort.into()),
        runtime: Fact::Known("codex".into()),
        ..rc(seq, seat, "gpt", "gpt-6.3-astra", Proof::Bridge)
    }
}

fn line(text: &str, revision: u64, change: &Change, receipts: &[Receipt]) -> String {
    judge(Ok(&doc(text, revision)), change, receipts).to_string()
}

/// Every row of comment 90777's table, under revision 1 (r1) and the second fixture (r2).
#[test]
fn the_table_under_revision_1_and_the_second_fixture() {
    let (n, c) = (neon(122265, "r7"), carbon(122362, "r17"));
    let both = |f: fn(Receipt) -> Receipt| vec![f(n.clone()), f(c.clone())];
    let stamp = |r: Receipt| Receipt {
        proof: ProofFact::Proven {
            kind: Proof::Stamp,
            note: Some("no review registry configured".into()),
        },
        ..r
    };
    let disjoint = |r: Receipt| Receipt {
        main: MainFact::Disjoint,
        ..r
    };
    let moved = |r: Receipt| Receipt {
        main: MainFact::NotCarried("main changed crates/gh/src/merge.rs".into()),
        ..r
    };
    let class = |c: Fact<String>| Change {
        class: c,
        ..gpt_change()
    };
    let finding = Change {
        last_finding: Fact::Known(Some(122300)),
        ..gpt_change()
    };
    let sol_astra = vec![sol(100, "r3"), astra(200, "r5", "high")];
    let elsewhere = Receipt {
        runtime: Fact::Known("claude".into()),
        ..c.clone()
    };
    let gemini_stamp = stamp(neon(122265, "r7"));
    let claude_review = rc(122400, "r9", "claude", "claude-opus-5-5", Proof::Sender);
    let no_ledger = Change {
        authors: Fact::Unknown("no bound ledger".into()),
        ..gpt_change()
    };
    let carbon_first = vec![carbon(100, "r17"), neon(200, "r7")];

    let r1_holds = "holds (policy r1, rule gpt-only, path first-then-carbon: \
                    first = r7 seq 122265 (gemini-4-neon, bridge), \
                    final = r17 seq 122362 (gemini-4-carbon, bridge))";
    let r2_neon = "holds (policy r2, rule gpt-only, path one: \
                   first = r7 seq 122265 (gemini-4-neon, bridge))";
    let carbon_model =
        "r17 seq 122362: model gemini-4-carbon is not one of gemini-*-neon*|gpt-*-sol";
    let stamped = "r7 seq 122265: proof stamp (no review registry configured), needs sender|key|bridge; \
                   r17 seq 122362: proof stamp (no review registry configured), needs sender|key|bridge";
    let r1_first = |why: &str| {
        format!("missing (policy r1, rule gpt-only, path first-then-carbon: first missing; {why})")
    };
    let r2_first =
        |why: &str| format!("missing (policy r2, rule gpt-only, path one: first missing; {why})");
    let astra_final = "missing (policy r1, rule gpt-only, path first-then-carbon: final missing; \
                       r5 seq 200: model gpt-6.3-astra is not one of gemini-*-carbon*)";
    let r2_sol_astra = "holds (policy r2, rule gpt-only-complex, path sol-then-astra: \
                        first = r3 seq 100 (gpt-6.2-sol, sender), \
                        final = r5 seq 200 (gpt-6.3-astra, bridge))";

    let rows: Vec<(&str, Change, Vec<Receipt>, String, String)> = vec![
        ("Neon then Carbon, bridge", gpt_change(), vec![n.clone(), c.clone()], r1_holds.into(), r2_neon.into()),
        ("registry unset", gpt_change(), both(stamp), r1_first(stamped), r2_first(stamped)),
        (
            "an earlier main, disjoint",
            gpt_change(),
            both(disjoint),
            r1_holds.into(),
            r2_first(&format!(
                "r7 seq 122265: main: reviewed an earlier main, needs current; {carbon_model}"
            )),
        ),
        (
            "main changed a file of the head",
            gpt_change(),
            both(moved),
            r1_first(&format!(
                "r7 seq 122265: main: not carried (main changed crates/gh/src/merge.rs), needs disjoint; {carbon_model}"
            )),
            r2_first(&format!(
                "r7 seq 122265: main: not carried (main changed crates/gh/src/merge.rs), needs current; {carbon_model}"
            )),
        ),
        ("lone Carbon", gpt_change(), vec![c.clone()], r1_first(carbon_model), r2_first(carbon_model)),
        (
            "Carbon before Neon",
            gpt_change(),
            carbon_first,
            "missing (policy r1, rule gpt-only, path first-then-carbon: final missing; \
             r17 seq 100: seq 100 is not after first (seq 200))"
                .into(),
            "holds (policy r2, rule gpt-only, path one: first = r7 seq 200 (gemini-4-neon, bridge))".into(),
        ),
        (
            "a finding between Neon and Carbon",
            finding,
            vec![n.clone(), c.clone()],
            r1_first(&format!("r7 seq 122265: seq 122265 is not after finding seq 122300; {carbon_model}")),
            r2_first(&format!("r7 seq 122265: seq 122265 is not after finding seq 122300; {carbon_model}")),
        ),
        (
            "Sol then Astra, standard",
            gpt_change(),
            sol_astra.clone(),
            astra_final.into(),
            "holds (policy r2, rule gpt-only, path one: first = r3 seq 100 (gpt-6.2-sol, sender))".into(),
        ),
        (
            "Sol then Astra, complex",
            class(Fact::Known("complex".into())),
            sol_astra.clone(),
            astra_final.into(),
            r2_sol_astra.into(),
        ),
        (
            "Sol then Astra, class unknown",
            class(Fact::Unknown("no complexity label".into())),
            sol_astra.clone(),
            astra_final.into(),
            r2_sol_astra.into(),
        ),
        ("Carbon on another runtime", gpt_change(), vec![n.clone(), elsewhere], r1_holds.into(), r2_neon.into()),
        (
            "Claude author, Gemini review, stamp",
            claude_change(),
            vec![gemini_stamp],
            "holds (policy r1, rule other-family, path one: review = r7 seq 122265 (gemini-4-neon, stamp))".into(),
            "holds (policy r2, rule other-family, path one: review = r7 seq 122265 (gemini-4-neon, stamp))".into(),
        ),
        (
            "Claude author, Claude review",
            claude_change(),
            vec![claude_review],
            "missing (policy r1, rule other-family, path one: review missing; \
             r9 seq 122400: family claude is among authors)"
                .into(),
            "missing (policy r2, rule other-family, path one: review missing; \
             r9 seq 122400: family claude is among authors)"
                .into(),
        ),
        (
            "authors unknown",
            no_ledger,
            vec![n.clone(), c.clone()],
            "missing: authors not known (no bound ledger) (policy r1, rule gpt-only)".into(),
            "missing: authors not known (no bound ledger) (policy r2, rule gpt-only)".into(),
        ),
    ];
    assert_eq!(rows.len(), 14);
    for (case, change, receipts, r1, r2) in rows {
        assert_eq!(line(DEC19, 1, &change, &receipts), r1, "revision 1: {case}");
        assert_eq!(
            line(DEC14, 2, &change, &receipts),
            r2,
            "second fixture: {case}"
        );
    }
}

/// Section 5's `holds` line comes out the same whatever order the receipts arrive in.
#[test]
fn receipt_order_does_not_change_the_line() {
    let a = line(
        DEC19,
        1,
        &gpt_change(),
        &[neon(122265, "r7"), carbon(122362, "r17")],
    );
    let b = line(
        DEC19,
        1,
        &gpt_change(),
        &[carbon(122362, "r17"), neon(122265, "r7")],
    );
    assert_eq!(a, b);
    assert!(
        judge(
            Ok(&doc(DEC19, 1)),
            &gpt_change(),
            &[neon(1, "r7"), carbon(2, "r17")]
        )
        .holds()
    );
}

/// Comment 90777 point 1: a false condition skips the rule; with none false, an unknown
/// one stops judging, unless the document lists `unknown`.
#[test]
fn an_unknown_fact_in_when_stops_judging_unless_listed() {
    // Class standard is false for the complex rule, so it is skipped before authors.
    let no_ledger = Change {
        authors: Fact::Unknown("no bound ledger".into()),
        ..gpt_change()
    };
    let j = judge(Ok(&doc(DEC14, 2)), &no_ledger, &[]);
    assert!(
        matches!(&j.outcome, Outcome::Unknown { rule, fact, .. } if rule == "gpt-only" && fact == "authors")
    );
    // With class unknown and listed, the complex rule's only unknown is authors.
    let both = Change {
        class: Fact::Unknown("no label".into()),
        ..no_ledger.clone()
    };
    assert_eq!(
        line(DEC14, 2, &both, &[]),
        "missing: authors not known (no bound ledger) (policy r2, rule gpt-only-complex)"
    );
    // An empty ledger is no ledger.
    let empty = Change {
        authors: known(&[]),
        ..gpt_change()
    };
    assert_eq!(
        line(DEC19, 1, &empty, &[]),
        "missing: authors not known (no authors recorded) (policy r1, rule gpt-only)"
    );
    // A false condition after an unknown one still skips the rule.
    let text = "[[rule]]\nid = \"hgl\"\nwhen = { risk = [\"low\"], repo = [\"hgl-ai\"] }\n\
                [[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"s\"\nproof = [\"key\"]\nmain = \"any\"\n\
                [[rule]]\nid = \"rest\"\n[[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"s\"\nproof = [\"stamp\"]\nmain = \"any\"\n";
    let unread_elsewhere = Change {
        risk: Fact::Unknown("label read failed".into()),
        repo: Fact::Known("hgraph".into()),
        ..claude_change()
    };
    let j = line(
        text,
        3,
        &unread_elsewhere,
        &[rc(1, "r3", "gpt", "gpt-6.2-sol", Proof::Stamp)],
    );
    assert!(j.starts_with("holds (policy r3, rule rest,"), "{j}");
}

/// Comment 90777 point 2: an exclusion that names an unknown fact refuses the receipt.
#[test]
fn an_exclusion_on_an_unknown_fact_refuses_the_receipt() {
    let no_seats = Change {
        contributors: known(&[]),
        ..gpt_change()
    };
    assert!(
        line(DEC19, 1, &no_seats, &[neon(1, "r7"), carbon(2, "r17")])
            .contains("r7 seq 1: contributors not known (no contributors recorded)")
    );
    let signers = Change {
        signers: Fact::Unknown("sign-off read failed".into()),
        ..claude_change()
    };
    assert!(
        line(DEC19, 1, &signers, &[sol(1, "r3")])
            .contains("r3 seq 1: signers not known (sign-off read failed)")
    );
    let findings = Change {
        last_finding: Fact::Unknown("threads unread".into()),
        ..gpt_change()
    };
    assert!(
        line(DEC19, 1, &findings, &[neon(1, "r7")])
            .contains("r7 seq 1: findings not known (threads unread)")
    );
    // An Astra final without a recorded effort, under the second fixture.
    let complex = Change {
        class: Fact::Known("complex".into()),
        ..gpt_change()
    };
    let unrecorded = Receipt {
        effort: Fact::Unknown("not recorded".into()),
        ..astra(200, "r5", "high")
    };
    assert_eq!(
        line(DEC14, 2, &complex, &[sol(100, "r3"), unrecorded]),
        "missing (policy r2, rule gpt-only-complex, path sol-then-astra: final missing; \
         r5 seq 200: effort not known (not recorded), needs high|xhigh)"
    );
    assert!(
        line(
            DEC14,
            2,
            &complex,
            &[sol(100, "r3"), astra(200, "r5", "medium")]
        )
        .ends_with("r5 seq 200: effort medium is not one of high|xhigh)")
    );
}

#[test]
fn no_policy_in_force_is_missing() {
    let j = judge(Err("no review policy"), &gpt_change(), &[neon(1, "r7")]);
    assert!(!j.holds());
    assert_eq!(j.revision, None);
    assert_eq!(
        j.to_string(),
        "missing: review policy not readable (no review policy)"
    );
    // A document whose text no longer parses (the struct built by hand) is unreadable too.
    let broken = doc("rule = [", 4);
    let j = judge(Ok(&broken), &gpt_change(), &[]);
    assert!(matches!(j.outcome, Outcome::Unreadable(_)));
    assert_eq!(j.revision, Some(4));
}

#[test]
fn the_first_matching_rule_applies_and_no_match_is_missing() {
    let text = "[[rule]]\nid = \"only-hgl\"\nwhen = { repo = [\"hgl-ai\"], risk = [\"low\"] }\n\
                [[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"s\"\nproof = [\"stamp\"]\nmain = \"any\"\n";
    let elsewhere = Change {
        repo: Fact::Known("hgraph".into()),
        ..claude_change()
    };
    assert_eq!(
        line(text, 3, &elsewhere, &[]),
        "missing (policy r3: no rule matches; only-hgl: repo hgraph is not one of hgl-ai)"
    );
    let unread = Change {
        risk: Fact::Unknown("label read failed".into()),
        ..claude_change()
    };
    assert_eq!(
        line(text, 3, &unread, &[]),
        "missing: risk not known (label read failed) (policy r3, rule only-hgl)"
    );
    // Claude-authored work skips the GPT rule for the other-family rule.
    let gpt = rc(10, "r3", "gpt", "gpt-6.2-sol", Proof::Stamp);
    assert_eq!(
        line(DEC19, 2, &claude_change(), &[gpt]),
        "holds (policy r2, rule other-family, path one: review = r3 seq 10 (gpt-6.2-sol, stamp))"
    );
    // Mixed authors are not within gpt.
    let mixed = Change {
        authors: known(&["gpt", "claude"]),
        contributors: known(&["w33", "w1"]),
        ..gpt_change()
    };
    let j = judge(Ok(&doc(DEC19, 2)), &mixed, &[neon(1, "r7")]);
    assert!(matches!(&j.outcome, Outcome::Holds { rule, .. } if rule == "other-family"));
}

#[test]
fn each_stage_condition_names_the_fact_it_failed_on() {
    let first = |r: Receipt| line(DEC19, 2, &gpt_change(), &[r]);
    let missing = |why: &str| {
        format!("missing (policy r2, rule gpt-only, path first-then-carbon: first missing; {why})")
    };
    let cases = [
        (
            Receipt {
                verdict: "findings".into(),
                ..neon(5, "r7")
            },
            "r7 seq 5: verdict findings, needs clean",
        ),
        (
            Receipt {
                proof: ProofFact::Refused("signature does not verify".into()),
                ..neon(5, "r7")
            },
            "r7 seq 5: proof refused (signature does not verify), needs sender|key|bridge",
        ),
        (
            Receipt {
                main: MainFact::NotCarried("main moved under the head".into()),
                ..neon(5, "r7")
            },
            "r7 seq 5: main: not carried (main moved under the head), needs disjoint",
        ),
        (
            Receipt {
                carry: Carry::Merge,
                ..neon(5, "r7")
            },
            "r7 seq 5: carry merge, needs exact",
        ),
        (neon(5, "w33"), "w33 seq 5: seat w33 is among contributors"),
    ];
    for (r, why) in cases {
        assert_eq!(first(r), missing(why));
    }
    // An earlier but disjoint main counts for `disjoint`.
    let j = judge(
        Ok(&doc(DEC19, 2)),
        &gpt_change(),
        &[
            Receipt {
                main: MainFact::Disjoint,
                ..neon(5, "r7")
            },
            Receipt {
                main: MainFact::Disjoint,
                ..carbon(6, "r17")
            },
        ],
    );
    assert!(j.holds(), "{j}");
    // The other-family stage takes a carried receipt on any main, and says so.
    let carried = Receipt {
        carry: Carry::SamePatch,
        main: MainFact::NotCarried("main moved".into()),
        ..sol(9, "r3")
    };
    assert_eq!(
        line(DEC19, 2, &claude_change(), &[carried]),
        "holds (policy r2, rule other-family, path one: review = r3 seq 9 (gpt-6.2-sol, sender, same-patch))"
    );
    // A same-family reviewer and a signer's family are refused there.
    let signed = Change {
        signers: known(&["gpt"]),
        ..claude_change()
    };
    assert_eq!(
        line(
            DEC19,
            2,
            &signed,
            &[
                sol(9, "r3"),
                rc(10, "w1", "claude", "claude-opus-5-5", Proof::Sender)
            ]
        ),
        "missing (policy r2, rule other-family, path one: review missing; \
         r3 seq 9: family gpt is among signers; w1 seq 10: family claude is among authors)"
    );
}

#[test]
fn a_stage_needs_the_current_main_when_the_document_says_so() {
    let text = "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"s\"\nproof = [\"bridge\"]\nmain = \"current\"\n";
    let disjoint = Receipt {
        main: MainFact::Disjoint,
        ..neon(5, "r7")
    };
    // Even a possible carry cannot use the train's base comparison here.
    for extra in ["", "train_main = \"stacked\"", "train_main = \"any\""] {
        let text = format!("{text}{extra}");
        assert_eq!(
            line(&text, 1, &gpt_change(), std::slice::from_ref(&disjoint)),
            "missing (policy r1, rule r, path p: s missing; r7 seq 5: main: reviewed an earlier main, needs current)"
        );
        assert!(judge(Ok(&doc(&text, 1)), &gpt_change(), &[neon(5, "r7")]).holds());
    }
}

#[test]
fn findings_at_the_head_need_a_later_receipt() {
    let after = Change {
        last_finding: Fact::Known(Some(150)),
        ..gpt_change()
    };
    assert_eq!(
        line(DEC19, 2, &after, &[neon(100, "r7"), carbon(200, "r17")]),
        "missing (policy r2, rule gpt-only, path first-then-carbon: first missing; \
         r7 seq 100: seq 100 is not after finding seq 150; \
         r17 seq 200: model gemini-4-carbon is not one of gemini-*-neon*|gpt-*-sol)"
    );
    assert!(
        judge(
            Ok(&doc(DEC19, 2)),
            &after,
            &[neon(160, "r7"), carbon(200, "r17")]
        )
        .holds()
    );
    // A receipt with findings is a finding: an earlier clean first review no longer counts.
    let found = Receipt {
        verdict: "findings".into(),
        ..carbon(170, "r17")
    };
    assert_eq!(
        line(
            DEC19,
            2,
            &after,
            &[neon(160, "r7"), found.clone(), carbon(200, "r18")]
        ),
        "missing (policy r2, rule gpt-only, path first-then-carbon: first missing; \
         r7 seq 160: seq 160 is not after finding seq 170; \
         r17 seq 170: verdict findings, needs clean; \
         r18 seq 200: model gemini-4-carbon is not one of gemini-*-neon*|gpt-*-sol)"
    );
    assert!(
        judge(
            Ok(&doc(DEC19, 2)),
            &after,
            &[neon(160, "r7"), found, neon(180, "r8"), carbon(200, "r18")]
        )
        .holds()
    );
}

/// Section 5 step 3: among several choices the latest; a receipt takes one stage; a
/// choice that leaves a later stage unsatisfiable gives way to an earlier receipt.
#[test]
fn stages_take_the_latest_receipt_that_leaves_the_path_satisfiable() {
    let j = line(
        DEC19,
        2,
        &gpt_change(),
        &[neon(10, "r1"), neon(30, "r2"), carbon(40, "r9")],
    );
    assert!(j.contains("first = r2 seq 30"), "{j}");
    // Carbon at 20 is after only the Neon at 10.
    let j = line(
        DEC19,
        2,
        &gpt_change(),
        &[neon(10, "r1"), neon(30, "r2"), carbon(20, "r9")],
    );
    assert_eq!(
        j,
        "holds (policy r2, rule gpt-only, path first-then-carbon: \
         first = r1 seq 10 (gemini-4-neon, bridge), final = r9 seq 20 (gemini-4-carbon, bridge))"
    );
    // Carbon before every first review is refused by the order.
    assert_eq!(
        line(DEC19, 2, &gpt_change(), &[carbon(5, "r9"), neon(10, "r1")]),
        "missing (policy r2, rule gpt-only, path first-then-carbon: final missing; \
         r9 seq 5: seq 5 is not after first (seq 10))"
    );
    // The final seat differs from the first's.
    let any = "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"two\"\n\
               [[rule.path.stage]]\nid = \"a\"\nproof = [\"bridge\", \"sender\"]\nmain = \"any\"\nwriter_family_counts = true\n\
               [[rule.path.stage]]\nid = \"b\"\nproof = [\"bridge\", \"sender\"]\nmain = \"any\"\nwriter_family_counts = true\nseat_not_in = [\"stage:a\"]\nfamily_not_in = [\"stage:a\"]\n";
    assert_eq!(
        line(any, 1, &gpt_change(), &[neon(1, "r7")]),
        "missing (policy r1, rule r, path two: b missing; no receipt left)"
    );
    assert_eq!(
        line(any, 1, &gpt_change(), &[neon(1, "r7"), sol(2, "r7")]),
        "missing (policy r1, rule r, path two: b missing; r7 seq 1: seat r7 is among stage:a)"
    );
    assert_eq!(
        line(any, 1, &gpt_change(), &[neon(1, "r7"), carbon(2, "r8")]),
        "missing (policy r1, rule r, path two: b missing; r7 seq 1: family gemini is among stage:a)"
    );
    assert!(line(any, 1, &gpt_change(), &[neon(1, "r7"), sol(2, "r8")]).starts_with("holds"));
}

#[test]
fn inline_reviewers_and_globs_select_seats_and_runtimes() {
    let text = "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"s\"\n\
                reviewer = { seat = [\"r1?\"], runtime = [\"agy\"] }\nproof = [\"bridge\"]\nmain = \"any\"\n";
    assert!(line(text, 1, &gpt_change(), &[neon(1, "r17")]).starts_with("holds"));
    assert!(line(text, 1, &gpt_change(), &[neon(1, "r7")]).contains("seat r7 is not one of r1?"));
    let other = Receipt {
        runtime: Fact::Unknown("no live record".into()),
        ..neon(1, "r17")
    };
    assert!(
        line(text, 1, &gpt_change(), &[other])
            .contains("runtime not known (no live record), needs agy")
    );
}

#[test]
fn a_judgement_serializes_for_the_decision_record() {
    let j = judge(
        Ok(&doc(DEC19, 2)),
        &gpt_change(),
        &[neon(122265, "r7"), carbon(122362, "r17")],
    );
    let v = serde_json::to_value(&j).unwrap();
    assert_eq!(v["revision"], 2);
    assert_eq!(v["outcome"]["holds"]["stages"][1]["seat"], "r17");
    assert_eq!(v["outcome"]["holds"]["stages"][1]["proof"], "bridge");
    let back: Judgement = serde_json::from_value(v).unwrap();
    assert_eq!(back, j);
}

#[test]
fn recorded_text_is_bounded_and_escaped_in_the_line() {
    let r = Receipt {
        model: format!("evil\n{}", "m".repeat(400)),
        ..neon(1, "r7")
    };
    let l = line(DEC19, 2, &gpt_change(), &[r]);
    assert!(!l.contains('\n'), "{l}");
    assert!(l.len() < 400, "{l}");
}

/// The judge names no family, model or runtime: the document does.
#[test]
fn the_judge_source_names_no_family_model_or_runtime() {
    let src = include_str!("../review_judge.rs");
    let code = src
        .split("#[cfg(test)]")
        .next()
        .unwrap()
        .to_ascii_lowercase();
    for word in code.split(|c: char| !c.is_ascii_alphanumeric()) {
        assert!(
            ![
                "gpt", "gemini", "claude", "kimi", "codex", "agy", "neon", "sol", "astra", "carbon"
            ]
            .contains(&word),
            "{word}"
        );
    }
}

/// r18 P1-1: `family_not_in = ["contributors"]` needs the contributors fact itself.
#[test]
fn a_family_exclusion_on_contributors_needs_the_contributors_fact() {
    let text = "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"s\"\n\
                proof = [\"bridge\"]\nmain = \"any\"\nfamily_not_in = [\"contributors\"]\n";
    let unseated = Change {
        contributors: Fact::Unknown("no bound ledger seats".into()),
        ..gpt_change()
    };
    assert_eq!(
        line(text, 1, &unseated, &[neon(5, "r7")]),
        "missing (policy r1, rule r, path p: s missing; \
         r7 seq 5: contributors not known (no bound ledger seats))"
    );
    let unauthored = Change {
        authors: Fact::Unknown("ledger unread".into()),
        ..gpt_change()
    };
    assert_eq!(
        line(text, 1, &unauthored, &[neon(5, "r7")]),
        "missing (policy r1, rule r, path p: s missing; r7 seq 5: authors not known (ledger unread))"
    );
    assert!(judge(Ok(&doc(text, 1)), &gpt_change(), &[neon(5, "r7")]).holds());
    let gpt = rc(5, "r3", "gpt", "gpt-6.2-sol", Proof::Bridge);
    assert!(line(text, 1, &gpt_change(), &[gpt]).contains("family gpt is among contributors"));
}

/// r18 P2-2: copies of one original take one stage.
#[test]
fn copies_of_one_original_take_one_stage() {
    let text = "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"two\"\n\
                [[rule.path.stage]]\nid = \"a\"\nproof = [\"bridge\"]\nmain = \"any\"\n\
                [[rule.path.stage]]\nid = \"b\"\nproof = [\"bridge\"]\nmain = \"any\"\n";
    let copy = neon(5, "r7");
    assert_eq!(
        line(text, 1, &gpt_change(), &[copy.clone(), copy.clone()]),
        "missing (policy r1, rule r, path two: b missing; no receipt left)"
    );
    let j = judge(
        Ok(&doc(text, 1)),
        &gpt_change(),
        &[copy.clone(), copy, neon(6, "r8"), neon(7, "r9")],
    );
    let Outcome::Holds { stages, .. } = &j.outcome else {
        panic!("{j}");
    };
    assert_eq!(stages.iter().map(|t| t.seq).collect::<Vec<_>>(), [7, 6]);
}

/// r18 P2-8: a stage that only one receipt can take is not starved by earlier stages
/// (pruned, not 151,200 dead ends), and a search cut short is not a proven miss.
#[test]
fn search_prunes_starved_stages_and_names_a_cut_search() {
    let mut text = String::from("[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"eight\"\n");
    for i in 1..=7 {
        text.push_str(&format!(
            "[[rule.path.stage]]\nid = \"s{i}\"\nproof = [\"bridge\"]\nmain = \"any\"\n"
        ));
    }
    text.push_str(
        "[[rule.path.stage]]\nid = \"s8\"\nreviewer = { seat = [\"newest\"] }\nproof = [\"bridge\"]\nmain = \"any\"\n",
    );
    let mut receipts: Vec<Receipt> = (1..=10).map(|n| neon(n, &format!("r{n}"))).collect();
    receipts.push(neon(11, "newest"));
    // Seven unrestricted stages and the newest receipt kept for the eighth: each stage
    // tries the newest, is pruned at once, and takes the next (15 tries, not 151,200).
    let j = super::judge(Ok(&doc(&text, 1)), &gpt_change(), &receipts, &within(15));
    let Outcome::Holds { stages, .. } = &j.outcome else {
        panic!("{j}");
    };
    assert_eq!(stages[7].seat, "newest");
    assert_eq!(stages[0].seq, 10);
    // Without the newest receipt the eighth stage is a proven miss, named.
    let j = line(&text, 1, &gpt_change(), &receipts[..10]);
    assert!(
        j.starts_with("missing (policy r1, rule r, path eight: s8 missing;"),
        "{j}"
    );
    // A satisfiable path whose search is cut short is not reported as a missing stage.
    let order = [neon(10, "r1"), neon(30, "r2"), carbon(20, "r9")];
    let full = judge(Ok(&doc(DEC19, 1)), &gpt_change(), &order);
    assert!(full.holds(), "{full}");
    let cut = super::judge(Ok(&doc(DEC19, 1)), &gpt_change(), &order, &within(1));
    assert_eq!(
        cut.to_string(),
        "missing (policy r1, rule gpt-only, path first-then-carbon: search limit of 1 \
         assignments reached before every choice was tried)"
    );
}

/// A miss names the stage after the longest prefix some assignment fills: here the
/// first stage takes the neon receipt so the carbon one fills the second, and the third
/// is the missing stage (not the second, which would ask for another carbon review).
#[test]
fn a_miss_names_the_stage_after_the_longest_filled_prefix() {
    let text = "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n\
                [[rule.path.stage]]\nid = \"one\"\nproof = [\"bridge\"]\nmain = \"any\"\n\
                [[rule.path.stage]]\nid = \"two\"\nreviewer = { model = [\"gemini-4-carbon\"] }\n\
                proof = [\"bridge\"]\nmain = \"any\"\n\
                [[rule.path.stage]]\nid = \"three\"\nreviewer = { model = [\"gpt-6.3-astra\"] }\n\
                proof = [\"bridge\"]\nmain = \"any\"\nwriter_family_counts = true\n";
    let receipts = [neon(1, "r1"), carbon(2, "r2")];
    let j = judge(Ok(&doc(text, 1)), &gpt_change(), &receipts);
    let Outcome::Stage { stage, refused, .. } = &j.outcome else {
        panic!("{j}");
    };
    assert_eq!(stage, "three", "{j}");
    let seqs: Vec<u64> = refused.iter().map(|r| r.seq).collect();
    assert!(seqs.is_empty(), "{j}");
    assert!(
        j.to_string()
            .starts_with("missing (policy r1, rule r, path p: three missing"),
        "{j}"
    );
    // With the astra receipt the same receipts fill all three.
    let mut all = receipts.to_vec();
    all.push(astra(3, "r3", "high"));
    assert!(judge(Ok(&doc(text, 1)), &gpt_change(), &all).holds());
}

#[test]
fn glob_diagnostics_are_bounded_redacted_and_one_line() {
    let glob = "first\u{2028}second";
    let text = DEC19
        .replace("gemini-*-neon*", glob)
        .replace("gpt-*-sol", "token=example");
    let refusal = line(&text, 1, &gpt_change(), &[neon(1, "r7")]);
    assert!(
        !refusal.contains('\u{2028}') && !refusal.contains("token=example"),
        "{refusal}"
    );
    assert!(
        refusal.contains(r"first\u{2028}second") && refusal.contains("[redacted]"),
        "{refusal}"
    );
    let globs = vec!["a".repeat(100); 32];
    for bytes in [16, 128, 1000] {
        let t = Tuning {
            review_value_bytes: bytes,
            ..Tuning::default()
        };
        assert_eq!(alternatives(&globs, &t).len(), bytes);
    }
    let mut exact = neon(1, "r7");
    exact.model = glob.into();
    assert!(line(&text, 1, &gpt_change(), &[exact, carbon(2, "r8")]).starts_with("holds"));
}

#[test]
fn prospective_final_can_use_an_older_first_from_another_family() {
    let policy = doc(
        r#"
[[rule]]
id = "r"
[[rule.path]]
id = "p"
[[rule.path.stage]]
id = "first"
proof = ["bridge"]
main = "any"
[[rule.path.stage]]
id = "final"
reviewer = {model = ["*-carbon"]}
proof = ["bridge"]
main = "any"
family_not_in = ["stage:first"]
"#,
        1,
    );
    let c = gpt_change();
    let receipts = [
        rc(1, "older", "other", "model-a", Proof::Bridge),
        neon(2, "newer"),
    ];
    let j = judge(Ok(&policy), &c, &receipts);
    let final_review = carbon(3, "final");
    let selected = alternatives_for(&policy, &c, &receipts, &j, &FREE, |_, stage, refuses| {
        assert_eq!(stage, 1);
        assert!(refuses(&carbon(3, "older")).is_some());
        refuses(&final_review).map_or(Ok(()), |why| Err(why.into()))
    });
    assert_eq!(selected, Ok(()));
    let mut all = receipts.to_vec();
    all.push(final_review);
    let Outcome::Holds { stages, .. } = judge(Ok(&policy), &c, &all).outcome else {
        panic!("should hold")
    };
    assert_eq!(stages[0].seq, 1);
}

/// Each text of a diagnostic keeps to the bounds it was judged under, wherever it is
/// written: values in the search and the line, reasons in both.
#[test]
fn diagnostics_keep_to_the_value_and_reason_bounds_in_force() {
    let long = "w".repeat(3000);
    let mut refused = neon(1, "r7");
    refused.proof = ProofFact::Refused(long.clone());
    let mut unread = gpt_change();
    unread.repo = Fact::Known(long.clone());
    let text = "[[rule]]
id = \"r\"
when = { repo = [\"other\"] }
[[rule.path]]
id = \"p\"
\
                [[rule.path.stage]]
id = \"a\"
proof = [\"bridge\"]
main = \"any\"
";
    for (value, reason) in [(16, 40), (128, 256), (900, 2000)] {
        let t = Tuning {
            review_value_bytes: value,
            review_reason_bytes: reason,
            ..Tuning::default()
        };
        let cut = |n: usize| format!("{}…", "w".repeat(n - "…".len()));
        let line = super::judge(Err(&long), &gpt_change(), &[], &t).to_string();
        assert!(line.contains(&format!("({})", cut(reason))), "{line}");
        let line = super::judge(Ok(&doc(DEC19, 1)), &gpt_change(), &[refused.clone()], &t);
        let line = line.to_string();
        assert!(
            line.contains(&format!("proof refused ({})", cut(reason))),
            "{line}"
        );
        let doc = doc(text, 1);
        let line = super::judge(Ok(&doc), &unread, &[], &t).to_string();
        assert!(
            line.contains(&format!("repo {} is not one of", cut(value))),
            "{line}"
        );
    }
}

/// #3470: the stage says whether the writer's family counts, and nothing else does.
#[test]
fn a_stage_says_whether_a_family_that_wrote_the_change_counts() {
    let policy = |more: &str| {
        format!(
            "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\n\
             id = \"s\"\nproof = [\"sender\"]\nmain = \"any\"\n{more}"
        )
    };
    let (by, no) = (sol(7, "r1"), "s missing; r1 seq 7: family gpt");
    let on = "writer_family_counts = true\n";
    for off in ["", "writer_family_counts = false\n"] {
        let said = line(&policy(off), 1, &gpt_change(), std::slice::from_ref(&by));
        assert!(said.contains(&format!("{no} wrote the change")), "{said}");
        assert!(
            line(&policy(off), 1, &claude_change(), std::slice::from_ref(&by)).starts_with("holds")
        );
    }
    let j = judge(
        Ok(&doc(&policy(on), 1)),
        &gpt_change(),
        std::slice::from_ref(&by),
    );
    let Outcome::Holds { stages, .. } = &j.outcome else {
        panic!("{j}")
    };
    assert_eq!(stages[0].family, "gpt");
    // What the document excludes by name stays out.
    let named = policy(&format!("{on}family_not_in = [\"authors\"]\n"));
    let said = line(&named, 1, &gpt_change(), std::slice::from_ref(&by));
    assert!(said.contains(&format!("{no} is among authors")), "{said}");
    // An unknown author never passes the default.
    let nobody = Change {
        authors: Fact::Unknown("no turns".into()),
        ..gpt_change()
    };
    let said = line(&policy(""), 1, &nobody, std::slice::from_ref(&by));
    assert!(said.contains("authors not known (no turns)"), "{said}");
}

/// #3537: the lander's table for `Judgement::takes`: every condition of a stage but
/// those on another stage, whoever wrote.
#[test]
fn a_stage_of_the_matched_rule_takes_a_receipt_by_its_whole_selector() {
    let seat = "worker.review.demo.12";
    let high = || astra(3, seat, "high");
    let low = || astra(3, seat, "low");
    let delta = || Receipt {
        carry: Carry::Delta,
        ..high()
    };
    let stale = || Receipt {
        main: MainFact::NotCarried("main changed a.rs".into()),
        ..high()
    };
    let found = || Receipt {
        verdict: "findings".into(),
        ..high()
    };
    for (stage, r, want) in [
        ("", low(), true),
        ("", found(), false),
        ("reviewer = { effort = [\"high\"] }", high(), true),
        ("reviewer = { effort = [\"high\"] }", low(), false),
        ("reviewer = { model = [\"*-astra\"] }", high(), true),
        ("reviewer = { model = [\"*-sol\"] }", high(), false),
        ("reviewer = { family = [\"gemini\"] }", high(), false),
        ("reviewer = { seat = [\"worker.review-*\"] }", high(), false),
        ("reviewer = { runtime = [\"codex\"] }", high(), true),
        ("reviewer = { runtime = [\"agy\"] }", high(), false),
        ("", delta(), false),
        ("carry = [\"delta\"]", delta(), true),
        ("", stale(), false),
        // The proof of this one is the sender's.
        ("", sol(3, seat), false),
    ] {
        let text = format!(
            "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"a\"\n\
             proof = [\"bridge\"]\nmain = \"current\"\nwriter_family_counts = true\n{stage}"
        );
        let doc = doc(&text, 1);
        for change in [gpt_change(), claude_change()] {
            let took = takes(doc.rows().ok(), &change, &r, &Tuning::default());
            assert_eq!(took, want, "{stage} {r:?}");
        }
    }
}

/// #3537: a writer's family counts only in the role that the matched rule opens to it,
/// and without a rule it never does.
#[test]
fn a_writers_receipt_is_taken_only_in_a_role_that_the_matched_rule_opens() {
    let yes = "writer_family_counts = true\n";
    let policy = |when: &str, a: &str, b: &str| {
        let stage = |id: &str, more: &str| {
            format!(
                "[[rule.path.stage]]\nid = \"{id}\"\nproof = [\"sender\"]\nmain = \"any\"\n{more}"
            )
        };
        doc(
            &format!(
                "[[rule]]\nid = \"r\"\nwhen = {{ {when} }}\n[[rule.path]]\nid = \"p\"\n{}{}",
                stage("a", a),
                stage("b", b)
            ),
            1,
        )
    };
    let (first, last) = ("worker.review.demo.12", "worker.review-b.demo.12");
    let ours = "repo = [\"hgl-ai\"]";
    for (when, a, b, seat, writer, other) in [
        (ours, "", "", first, false, true),
        (ours, yes, "", first, true, true),
        (ours, yes, "", last, false, true),
        (ours, "", yes, last, true, true),
        // No stage has this role.
        (ours, yes, yes, "worker.review-a.demo.12", false, true),
        // No rule matches.
        ("repo = [\"other\"]", yes, yes, first, false, true),
    ] {
        let doc = policy(when, a, b);
        for (change, want) in [(gpt_change(), writer), (claude_change(), other)] {
            let took = takes(doc.rows().ok(), &change, &sol(3, seat), &Tuning::default());
            assert_eq!(took, want, "{when} {seat}: {a} / {b}");
        }
    }
    for (change, want) in [(gpt_change(), false), (claude_change(), true)] {
        assert_eq!(
            takes(None, &change, &sol(3, first), &Tuning::default()),
            want
        );
    }
}
