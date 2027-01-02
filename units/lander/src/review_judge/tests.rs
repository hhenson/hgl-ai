//! Table tests over revision 1 (2026-12-19) and the second fixture (2026-12-14) with the
//! cases of hgl-ai#2526 comment 90777, then one test per condition (comment 90732 §5).

use super::*;
use crate::review_facts::Worst;
use crate::review_policy::{DEC14, DEC19};

/// `text` with the writer's family counted at every stage, as v2 read these documents:
/// the cases below are about the other conditions.
fn doc(text: &str, revision: u64) -> PolicyDoc {
    let stage = "[[rule.path.stage]]\n";
    let counted = format!("{stage}writer_family_counts = true\n");
    PolicyDoc::fixture(&text.replace(stage, &counted), revision)
}

fn known(v: &[&str]) -> Fact<Vec<String>> {
    Fact::Known(v.iter().map(|s| s.to_string()).collect())
}

/// GPT-only work by w33, class standard, no finding, no sign-off.
fn gpt_change() -> Change {
    Change {
        repo: Fact::Known("hgl-ai".into()),
        authors: known(&["gpt"]),
        contributors: known(&["w33"]),
        signers: known(&[]),
        class: Fact::Known("standard".into()),
        risk: Fact::Known("low".into()),
        labels: vec![],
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
        worst: Default::default(),
        mended: None,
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

fn searches(search: usize) -> Limits {
    Limits {
        search,
        ..Limits::default()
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
    assert_eq!(
        line(text, 1, &gpt_change(), &[disjoint]),
        "missing (policy r1, rule r, path p: s missing; r7 seq 5: main: reviewed an earlier main, needs current)"
    );
    assert!(judge(Ok(&doc(text, 1)), &gpt_change(), &[neon(5, "r7")]).holds());
}

#[test]
fn stacked_needs_the_exact_head_on_published_main_only_above_a_prefix() {
    let stage = |risk: &str, need: &str| {
        format!(
            r#"
[[rule]]
id = "{risk}"
when = {{ risk = ["{risk}"] }}
[[rule.path]]
id = "p"
[[rule.path.stage]]
id = "s"
proof = ["bridge"]
carry = ["delta"]
main = "current"
train_main = "{need}"
"#
        )
    };
    let policy = doc(
        &[
            stage("ordinary", "stacked"),
            stage("sensitive", "disjoint"),
            stage("strict", "current"),
            stage("open", "any"),
        ]
        .concat(),
        1,
    );
    let first = Change {
        risk: Fact::Known("ordinary".into()),
        ..gpt_change()
    };
    assert!(judge(Ok(&policy), &first, &[neon(5, "r7")]).holds());
    assert!(
        !judge(
            Ok(&policy),
            &first,
            &[Receipt {
                main: MainFact::Disjoint.published(),
                ..neon(5, "r7")
            }]
        )
        .holds()
    );
    let policy = policy.above_predecessor();
    let overlap = MainFact::NotCarried("shared path".into());
    // Each column is a separate rule in the same policy.
    for (main, carry, expected) in [
        (MainFact::Current, Carry::Exact, [false, true, true, true]),
        (
            overlap.clone().published(),
            Carry::Exact,
            [true, false, false, true],
        ),
        (
            MainFact::Disjoint.published(),
            Carry::Exact,
            [true, true, false, true],
        ),
        (
            MainFact::Disjoint.published(),
            Carry::Delta,
            [false, true, false, true],
        ),
        (
            overlap.clone().published(),
            Carry::Delta,
            [false, false, false, true],
        ),
        (MainFact::Disjoint, Carry::Exact, [false, true, false, true]),
        (overlap, Carry::Exact, [false, false, false, true]),
    ] {
        let receipt = Receipt {
            main,
            carry,
            ..neon(5, "r7")
        };
        let actual = ["ordinary", "sensitive", "strict", "open"].map(|risk| {
            let change = Change {
                risk: Fact::Known(risk.into()),
                ..gpt_change()
            };
            judge(Ok(&policy), &change, std::slice::from_ref(&receipt)).holds()
        });
        assert_eq!(actual, expected, "{receipt:?}");
    }
}

#[test]
fn stacked_does_not_relax_other_stages_in_the_same_path() {
    let text = r#"
[[rule]]
id = "r"
[[rule.path]]
id = "p"
[[rule.path.stage]]
id = "first"
proof = ["bridge"]
main = "current"
train_main = "stacked"
[[rule.path.stage]]
id = "final"
after = ["first"]
proof = ["bridge"]
main = "current"
"#;
    let overlap = MainFact::NotCarried("shared path".into()).published();
    for (other, expected) in [
        ("", [false, false, true]),
        ("train_main = \"disjoint\"", [false, true, true]),
    ] {
        let policy = doc(&format!("{text}{other}"), 1).above_predecessor();
        let actual = [
            overlap.clone(),
            MainFact::Disjoint.published(),
            MainFact::Current,
        ]
        .map(|main| {
            let first = Receipt {
                main: overlap.clone(),
                ..neon(1, "r7")
            };
            let last = Receipt {
                main,
                ..carbon(2, "r9")
            };
            judge(Ok(&policy), &gpt_change(), &[first, last]).holds()
        });
        assert_eq!(actual, expected, "{other}");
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
               [[rule.path.stage]]\nid = \"a\"\nproof = [\"bridge\", \"sender\"]\nmain = \"any\"\n\
               [[rule.path.stage]]\nid = \"b\"\nproof = [\"bridge\", \"sender\"]\nmain = \"any\"\nseat_not_in = [\"stage:a\"]\nfamily_not_in = [\"stage:a\"]\n";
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
    let j = judge_with(Ok(&doc(&text, 1)), &gpt_change(), &receipts, &searches(15));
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
    let cut = judge_with(Ok(&doc(DEC19, 1)), &gpt_change(), &order, &searches(1));
    assert_eq!(
        cut.to_string(),
        "missing (policy r1, rule gpt-only, path first-then-carbon: search limit of 1 \
         assignments reached before every choice was tried)"
    );
}

/// hgl-ai#2693, as the coordinator judges it: a review from before the designer's
/// read can fill an earlier stage and never the last.
#[test]
fn an_early_receipt_takes_no_last_stage() {
    let text = "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n\
                [[rule.path.stage]]\nid = \"one\"\nproof = [\"bridge\"]\nmain = \"any\"\n\
                [[rule.path.stage]]\nid = \"two\"\nproof = [\"bridge\"]\nmain = \"any\"\n";
    let receipts = [neon(10, "r1"), neon(20, "r2")];
    let judged_in = |limit: usize, early: &[u64]| {
        let early = early.iter().copied().collect();
        let limits = searches(limit);
        judge_early(Ok(&doc(text, 1)), &gpt_change(), &receipts, &limits, &early)
    };
    let judged = |early: &[u64]| judged_in(100, early);
    for (early, last) in [(&[][..], 10), (&[10], 20), (&[20], 10)] {
        let j = judged(early);
        let Outcome::Holds { stages, .. } = &j.outcome else {
            panic!("{early:?}: {j}");
        };
        assert_eq!(stages[1].seq, last, "{early:?}");
    }
    let j = judged(&[10, 20]).to_string();
    assert!(j.contains("path p: two missing"), "{j}");
    assert!(j.contains("not asked for after the designer's read"), "{j}");
    // The limits in force hold here too.
    let j = judged_in(1, &[]);
    assert!(matches!(j.outcome, Outcome::SearchLimit { .. }), "{j}");
}

#[test]
fn the_designer_read_can_make_a_carried_first_review_necessary() {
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
        carry = ["merge"]
        reviewer = { model = ["gemini-4-neon", "claude-4"] }
        [[rule.path.stage]]
        id = "final"
        proof = ["bridge"]
        main = "any"
        after = ["first"]
        family_not_in = ["stage:first"]
    "#,
        1,
    );
    let mut carried = rc(5, "old", "claude", "claude-4", Proof::Bridge);
    carried.carry = Carry::Merge;
    let receipts = [
        carried,
        neon(10, "one"),
        astra(20, "two", "high"),
        neon(30, "three"),
    ];
    let judge = |receipts: &[Receipt], early: &[u64]| {
        judge_early(
            Ok(&policy),
            &gpt_change(),
            receipts,
            &searches(100),
            &early.iter().copied().collect(),
        )
    };
    assert!(judge(&receipts[1..], &[]).holds());
    assert!(!judge(&receipts[1..], &[10, 20]).holds());
    let j = judge(&receipts, &[5, 10, 20]);
    let Outcome::Holds { stages, .. } = &j.outcome else {
        panic!("{j}");
    };
    assert_eq!((stages[0].seq, stages[1].seq), (5, 30));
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
                proof = [\"bridge\"]\nmain = \"any\"\n";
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
    assert!(alternatives(&vec!["a".repeat(100); 32], &Limits::default()).len() <= 128);
    let mut exact = neon(1, "r7");
    exact.model = glob.into();
    assert!(line(&text, 1, &gpt_change(), &[exact, carbon(2, "r8")]).starts_with("holds"));
}

/// #3470: the document says per stage whether a family that wrote the change counts.
#[test]
fn a_stage_counts_the_writers_family_only_where_it_says_so() {
    let text = |a: &str, b: &str| {
        format!(
            "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n\
             [[rule.path.stage]]\nid = \"a\"\nproof = [\"sender\"]\nmain = \"any\"\n{a}\n\
             [[rule.path.stage]]\nid = \"b\"\nproof = [\"sender\"]\nmain = \"any\"\nafter = [\"a\"]\n{b}\n"
        )
    };
    let (yes, no) = (
        "writer_family_counts = true",
        "writer_family_counts = false",
    );
    let receipts = [sol(1, "r3"), sol(2, "r5")];
    let judged = |a: &str, b: &str, change: &Change| {
        let doc = PolicyDoc::fixture(&text(a, b), 1);
        let j = judge(Ok(&doc), change, &receipts);
        let lacks = j.lacks_another_family(Ok(&doc));
        (j, lacks)
    };
    for (a, b, missing) in [
        ("", "", "a missing"),
        (no, no, "a missing"),
        (yes, "", "b missing"),
        ("", yes, "a missing"),
    ] {
        let (j, lacks) = judged(a, b, &gpt_change());
        let l = j.to_string();
        assert!(l.contains(missing), "{l}");
        assert!(
            l.contains("reviewer family gpt is among writer families [gpt]"),
            "{l}"
        );
        assert!(lacks, "{l}");
        assert!(judged(a, b, &claude_change()).0.holds());
    }
    let (j, lacks) = judged(yes, yes, &gpt_change());
    assert!(!lacks);
    let Outcome::Holds { stages, .. } = &j.outcome else {
        panic!("{j}");
    };
    // The record states the true family.
    assert!(stages.iter().all(|t| t.family == "gpt"), "{j}");

    // What the document excludes besides stays excluded, and the miss is not for
    // the writer's family alone.
    let named = format!("{yes}\nfamily_not_in = [\"authors\"]");
    let (j, lacks) = judged(&named, yes, &gpt_change());
    assert!(j.to_string().contains("family gpt is among authors"), "{j}");
    assert!(!lacks);

    // Without known authors no receipt is proved to be of another family.
    let unread = Change {
        authors: Fact::Unknown("ledger unread".into()),
        ..gpt_change()
    };
    let (j, _) = judged(no, no, &unread);
    assert!(
        j.to_string().contains("authors not known (ledger unread)"),
        "{j}"
    );
    assert!(judged(yes, yes, &unread).0.holds());
}

/// #3508: one stage that counts a writer's family says nothing of another reviewer.
#[test]
fn a_writer_counts_only_in_a_role_that_the_rule_judged_opens_to_it() {
    let yes = "writer_family_counts = true\n";
    let with = |more: &str| format!("{yes}{more}\n");
    let (first, last) = ("worker.review.demo.12", "worker.review-b.demo.12");
    let authors = with("family_not_in = [\"authors\"]");
    let contributors = with("family_not_in = [\"contributors\"]");
    let signers = with("family_not_in = [\"signers\"]");
    let model = with("reviewer = { model = [\"gpt-6.2-*\"] }");
    let astra = with("reviewer = { model = [\"*-astra\"] }");
    let family = with("reviewer = { family = [\"gemini\"] }");
    let effort = with("reviewer = { effort = [\"high\"] }");
    for (a, b, seat, counts) in [
        ("", "", first, false),
        (yes, "", first, true),
        (yes, "", last, false),
        ("", yes, first, false),
        ("", yes, last, true),
        (&authors, yes, first, false),
        (&authors, yes, last, true),
        (&contributors, yes, first, false),
        (&signers, "", first, true),
        (&model, "", first, true),
        (&astra, yes, first, false),
        (&family, yes, first, false),
        // The effort of this receipt is not known.
        (&effort, "", first, false),
        // No stage has these roles, and a stage's own id is not the first one's role.
        (yes, yes, "worker.review-a.demo.12", false),
        (yes, yes, "worker.review-alt.demo.12", false),
        (yes, yes, "r3", false),
        (yes, yes, "", false),
    ] {
        // The rule that does not match opens every stage.
        let text = format!(
            "[[rule]]\nid = \"other\"\nwhen = {{ repo = [\"other\"] }}\n[[rule.path]]\nid = \"p\"\n\
             [[rule.path.stage]]\nid = \"a\"\nproof = [\"sender\"]\nmain = \"any\"\n{yes}\
             [[rule.path.stage]]\nid = \"b\"\nproof = [\"sender\"]\nmain = \"any\"\n{yes}\
             [[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n\
             [[rule.path.stage]]\nid = \"a\"\nproof = [\"sender\"]\nmain = \"any\"\n{a}\
             [[rule.path.stage]]\nid = \"b\"\nproof = [\"sender\"]\nmain = \"any\"\n{b}"
        );
        let doc = PolicyDoc::fixture(&text, 1);
        let r = sol(3, seat);
        let j = judge(Ok(&doc), &gpt_change(), &[]);
        let change = gpt_change();
        assert_eq!(j.takes(Ok(&doc), &change, &r), counts, "{seat}: {a} / {b}");
        assert!(!j.takes(Err("unread"), &change, &r));
    }
}

/// #3526: every condition of a stage but those on another stage, whoever wrote.
#[test]
fn a_stage_of_the_rule_judged_takes_a_receipt_by_its_whole_selector() {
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
    for (stage, r, takes) in [
        ("", low(), true),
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
        let doc = PolicyDoc::fixture(&text, 1);
        for change in [gpt_change(), claude_change()] {
            let j = judge(Ok(&doc), &change, &[]);
            assert_eq!(j.takes(Ok(&doc), &change, &r), takes, "{stage} {r:?}");
        }
    }
}

/// The text bounds change what is shown and nothing else.
#[test]
fn the_text_limits_bound_values_and_reasons_and_not_the_judgement() {
    let short = Limits {
        value_bytes: 16,
        reason_bytes: 20,
        ..Limits::default()
    };
    let long = Limits {
        value_bytes: 1000,
        reason_bytes: 2000,
        ..Limits::default()
    };
    let policy = doc(DEC19, 1);
    let say = |r: &Receipt, limits: &Limits| {
        let j = judge_with(Ok(&policy), &gpt_change(), std::slice::from_ref(r), limits);
        assert!(matches!(j.outcome, Outcome::Stage { .. }), "{j}");
        j.shown(limits).to_string()
    };

    let mut verdict = neon(1, "r7");
    verdict.verdict = "v".repeat(300);
    let v = |n: usize| format!("verdict {}…, needs clean", "v".repeat(n));
    assert!(say(&verdict, &short).contains(&v(13)));
    assert!(say(&verdict, &Limits::default()).contains(&v(125)));
    assert!(say(&verdict, &long).contains(&"v".repeat(300)));

    let mut proof = neon(1, "r7");
    proof.proof = ProofFact::Refused("w".repeat(600));
    let w = |n: usize| format!("proof refused ({}…)", "w".repeat(n));
    assert!(say(&proof, &short).contains(&w(17)));
    assert!(say(&proof, &Limits::default()).contains(&w(253)));
    assert!(say(&proof, &long).contains(&"w".repeat(600)));

    // What is cut only when it is shown stays whole in the judgement.
    let taken = neon(1, &"s".repeat(200));
    let policy = doc(crate::review_policy::DEC14, 1);
    let change = gpt_change();
    let judged = |limits| judge_with(Ok(&policy), &change, std::slice::from_ref(&taken), limits);
    let (a, b) = (judged(&short), judged(&long));
    assert!(a.holds(), "{a}");
    assert_eq!(a, b);
    assert!(
        a.shown(&short)
            .to_string()
            .contains(&format!("{}… seq 1", "s".repeat(13)))
    );
    assert!(a.shown(&long).to_string().contains(&"s".repeat(200)));

    let unread = judge_with(Err(&"u".repeat(600)), &change, &[], &short);
    assert!(
        unread
            .shown(&short)
            .to_string()
            .contains(&format!("({}…)", "u".repeat(17)))
    );
    assert!(unread.shown(&long).to_string().contains(&"u".repeat(600)));
}

#[test]
fn review_labels_match_one_whole_issue_label() {
    let policy = doc(
        r#"
[[rule]]
id="urgent"
when={repo=["hgl-*"],labels=["urgent","unit:land?r"]}
[[rule.path]]
id="p"
[[rule.path.stage]]
id="s"
proof=["stamp"]
main="any"
"#,
        4,
    );
    let mut change = gpt_change();
    change.labels = vec!["not-urgent".into(), "unit:lander-extra".into()];
    assert!(matches!(
        judge(Ok(&policy), &change, &[]).outcome,
        Outcome::NoRule(_)
    ));
    change.labels.push("unit:lander".into());
    assert_eq!(judge(Ok(&policy), &change, &[]).rule(), Some("urgent"));
}

mod flow_tests {
    use super::*;
    use crate::{
        evidence::Target,
        flow::Flow,
        standing::{Standing, fails, on},
    };
    use hgl_ai_kit::{
        Time,
        clock::{Clock, ScriptedClock, utc_stamp},
    };
    use serde_json::{Value, json};

    fn urgent() -> Change {
        let mut change = gpt_change();
        change.labels = vec!["urgent".into()];
        change
    }

    fn read(doc: &Value, head: &str, now: Time) -> Flow {
        evaluate(doc, 5, head, now, &urgent(), false)
    }

    fn push(doc: &Value, issue: u64, head: &str, now: Time) -> Flow {
        evaluate(doc, issue, head, now, &urgent(), true)
    }

    fn evaluate(
        doc: &Value,
        issue: u64,
        head: &str,
        now: Time,
        change: &Change,
        writer: bool,
    ) -> Flow {
        Flow::for_push(
            doc,
            Target {
                repo: "hgl-ai",
                issue,
                pr: 8,
                head,
                main: "",
            },
            change,
            &Limits::default(),
            now,
            writer,
        )
    }

    #[test]
    fn only_land_repositories_switch_and_empty_needs_take_no_gate_or_holds() {
        let mut doc = json!({"flow":[{"id":"quick","when":{"repo":["hgl-*"]},"steps":{"land":{"needs":[]}}}]});
        let now = Time::UNIX_EPOCH;
        let old = read(&doc, "head", now);
        assert!(old.mark.is_none() && old.land(5));
        let f = push(&doc, 5, "head", now);
        assert!((1..=7).all(|n| !f.land(n)));
        assert_eq!(f.mark.unwrap()["omitted"].as_array().unwrap().len(), 7);
        doc["flow"][0]["when"]["repo"] = json!(["demo"]);
        for legacy in [
            doc,
            json!({}),
            json!({"flow":[{"id":"old","steps":{"join":{"needs":[]}}}]}),
        ] {
            assert_eq!(push(&legacy, 5, "head", now), read(&legacy, "head", now));
        }
    }

    #[test]
    fn waivers_follow_the_member_and_the_last_instant_of_the_push() {
        let clock = ScriptedClock::at_epoch();
        let head = "b".repeat(40);
        let minute = crate::settings::seconds(60);
        let until = utc_stamp(clock.now() + minute);
        let doc = json!({"flow":[{"id":"quick","steps":{"land":{"needs":["tested","signed"]}}}],
 "waivers":{"w":{"repo":"hgl-ai","issue":5,"head":head,"proof":"tested","until":until,
 "set":{"by":"owner","reason":"incident","rev":9,"at":utc_stamp(clock.now())}}}});
        let one = push(&doc, 5, &head, clock.now());
        let two = push(&doc, 6, &head, clock.now());
        assert!(!one.land(5) && one.land(3) && two.land(5));
        assert!(Flow::gate([&one, &two]));
        assert!(!Flow::gate([&one]));
        assert!(push(&doc, 5, &"c".repeat(40), clock.now()).land(5));
        let mut omitted = doc.clone();
        omitted["flow"][0]["steps"]["land"]["needs"] = json!([]);
        let absent = push(&omitted, 6, &head, clock.now());
        assert!(Flow::gate([&one, &absent]));
        omitted["waivers"]["w"]["issue"] = json!(6);
        let mut support = push(&omitted, 6, &head, clock.now());
        assert!(!Flow::gate([&one, &support]));
        support.describe_testing(false, true);
        let why = support.exception(5).unwrap();
        assert_eq!(
            why,
            format!("omitted tested. waived tested by owner until {until} - incident")
        );
        omitted["flow"][0]["set"] = json!({
            "by":"operator","reason":"restoration","rev":10,"at":utc_stamp(clock.now())
        });
        let mut attributed = push(&omitted, 6, &head, clock.now());
        attributed.describe_testing(false, true);
        assert_eq!(
            attributed.exception(5).unwrap(),
            format!(
                "omitted tested by operator - restoration. waived tested by owner until {until} - incident"
            )
        );
        assert!(one.live(clock.now()));
        clock.advance(minute);
        assert!(!one.live(clock.now()));
        assert!(push(&doc, 5, &head, clock.now()).land(5));
    }

    fn pending(flow: Flow) -> Standing {
        let mut s = Standing::default();
        s.apply(flow);
        for item in [1, 3, 4, 6, 7] {
            s.proof(item, Ok(()));
        }
        s.proof::<()>(2, Err(on(2, "missing receipt")));
        s.take::<()>(5, Err(on(5, "gate pending")));
        s
    }

    #[test]
    fn no_row_or_waiver_preserves_every_prerequisite() {
        let flow = read(&json!({}), "head", Time::UNIX_EPOCH);
        assert_eq!(flow.minutes, 20);
        assert!(flow.judged.is_none());
        for item in 1..=7 {
            assert_eq!(flow.join(item), item != 5);
            assert!(flow.land(item));
        }
        let s = pending(flow);
        assert!(!s.join_gate());
        assert!(!s.only_gate_open());
    }

    #[test]
    fn joining_alone_still_warns_about_a_stale_review_or_signoff() {
        let doc = json!({"flow":[{"id":"join","steps":{
            "join":{"needs":["reviewed","signed","tested"]},
            "land":{"needs":[]}}}]});
        for item in [2, 3, 5] {
            let mut s = Standing::default();
            s.apply(push(&doc, 5, "head", Time::UNIX_EPOCH));
            for other in (1..=7).filter(|&n| n != item) {
                s.proof(other, Ok(()));
            }
            let why = crate::evidence::earlier(17);
            s.proof::<()>(item, Err(on(item, &why)));
            assert!(s.holds());
            assert!(!s.can_join());
            assert!(!s.needs(item));
            let expected = format!("cannot join: {why}");
            assert_eq!(s.stale_evidence(), (item != 5).then_some(expected.as_str()));
        }
    }

    /// The missing review is judged before the tier and keeps line 9.
    #[test]
    fn a_low_tier_warns_where_another_reason_has_the_line() {
        let low = || crate::tier::Shortfall {
            minimum: 2,
            actual: Some(1),
            causes: Vec::new(),
        };
        let ask = crate::queue::LandAsk {
            repo: "demo".into(),
            pr: 8,
            issue: Some(5),
            head: "a".repeat(40),
            asked_at: Time::UNIX_EPOCH,
            request: "ask-8".into(),
            revision: 1,
            under_way: false,
        };
        for (step, line, said) in [
            (
                "join",
                9,
                "cannot join: PR tier 1 below minimum 2: add tier-2 to the PR. No change needs less",
            ),
            (
                "land",
                2,
                "PR tier 1 below minimum 2: add tier-2 to the PR. No change needs less",
            ),
        ] {
            let mut steps = json!({"join":{"needs":[]},"land":{"needs":[]}});
            steps[step]["needs"] = json!(["reviewed"]);
            let doc = json!({"flow":[{"id":"row","steps":steps}]});
            let mut s = Standing::default();
            s.apply(push(&doc, 5, "head", Time::UNIX_EPOCH));
            s.proof::<()>(2, Err(on(2, "missing receipt")));
            assert_eq!(s.stale_evidence(), None);
            crate::journal::unmet_tier(&mut s, &low().into());
            let shown = s.status(&ask, None, &[], (1, 1));
            let shown = shown["lines"][line - 1]["record"].as_str().unwrap();
            assert!(shown.contains("missing receipt"), "{shown}");
            assert_eq!(s.stale_evidence(), Some(said));
        }
        // A tier that no step needs is no reason to warn.
        let doc = json!({"flow":[{"id":"row","steps":{
            "join":{"needs":[]},"land":{"needs":["tested"]}}}]});
        let mut s = Standing::default();
        s.apply(push(&doc, 5, "head", Time::UNIX_EPOCH));
        crate::journal::unmet_tier(&mut s, &low().into());
        assert_eq!(s.stale_evidence(), None);
    }

    #[test]
    fn first_row_is_whole_and_join_does_not_supply_a_review() {
        let doc = json!({"flow":[
            {"id":"fast","when":{"labels":["urg*"]},"steps":{"join":{"needs":["pull-request","merges","no-hold"]}}},
            {"id":"later","steps":{"land":{"needs":[]}}}
        ],"lander":{"review_wait":{"hgl-ai":3}}});
        let flow = read(&doc, "head", Time::UNIX_EPOCH);
        assert_eq!(flow.minutes, 3);
        assert_eq!(flow.judged.as_ref().unwrap()["rule"]["id"], "fast");
        let mut s = pending(flow);
        assert!(s.join_gate());
        assert!(!s.only_gate_open());
        s.proof::<()>(4, Err(fails(4, "open finding")));
        assert!(!s.join_gate());
        let mut held = pending(read(&doc, "head", Time::UNIX_EPOCH));
        held.proof::<()>(7, Err(fails(7, "held")));
        assert!(!held.join_gate());
        let mut moved = pending(read(&doc, "head", Time::UNIX_EPOCH));
        moved.take::<()>(6, Err(on(6, "head moved")));
        assert!(!moved.join_gate());
    }

    #[test]
    fn stale_main_does_not_clear_an_open_finding_or_end_the_ask() {
        let doc = json!({"flow":[{"id":"parallel","steps":{
            "join":{"needs":[]},"land":{"needs":["no-finding","tested"]}}}]});
        let mut s = pending(read(&doc, "head", Time::UNIX_EPOCH));
        assert!(s.join_gate() && s.only_gate_open());
        s.open_finding(anyhow::anyhow!("review findings at EVT 17"));
        assert!(!s.can_join());
        assert!(s.end().is_none());
        assert!(s.review_wait().is_none());
        assert!(!s.only_gate_open());
    }

    #[test]
    fn a_required_draft_waits_before_threads_can_end_its_ask() {
        let mut s = Standing::default();
        s.apply(read(&json!({}), "head", Time::UNIX_EPOCH));
        use crate::standing::{Status, ends};
        let blocking = || {
            Err(ends(
                Status::Fails,
                "unresolved",
                "BLOCKED",
                "one blocking thread",
            ))
        };
        assert!(s.wait_for_draft(true, blocking));
        assert!(s.end().is_none() && !s.can_join());
        let mut ready = Standing::default();
        assert!(!ready.wait_for_draft(false, blocking));
        assert!(ready.end().is_some());
        for step in ["join", "land"] {
            let doc = json!({"flow":[{"id":"fast","steps":{(step):{"needs":[]}}}]});
            let mut s = Standing::default();
            s.apply(read(&doc, "head", Time::UNIX_EPOCH));
            assert!(!s.wait_for_draft(true, || Ok(())));
        }
    }

    #[test]
    fn draft_and_question_waivers_do_not_skip_signoff_or_receiver_coverage() {
        let clock = ScriptedClock::at_epoch();
        let head = "a".repeat(40);
        let mut doc = json!({"flow":[{"id":"fast","steps":{
            "join":{"needs":["pull-request","no-hold"]},
            "land":{"needs":["pull-request","no-hold","signed","tested"]}}}],
            "waivers":{}});
        let check = |doc: &Value| {
            let mut s = pending(read(doc, &head, clock.now()));
            s.wait_for_draft(true, || Ok(()));
            s.proof::<()>(7, Err(on(7, "owner-question label")));
            s
        };
        let s = check(&doc);
        assert!(!s.can_join() && !s.only_gate_open());
        for proof in ["pull-request", "no-hold"] {
            doc["waivers"][proof] = json!({"repo":"hgl-ai","issue":5,"head":head,"proof":proof,
                "until":utc_stamp(clock.now()+crate::settings::seconds(60)),
                "set":{"by":"owner","reason":"urgent","rev":2,"at":utc_stamp(clock.now())}});
        }
        let mut s = check(&doc);
        assert!(s.join_gate() && s.only_gate_open());
        s.proof::<()>(3, Err(on(3, "missing sign-off")));
        assert!(s.join_gate() && !s.only_gate_open());
        let mut s = check(&doc);
        let risk = crate::risk::At::with_closing_issue();
        s.receiver_coverage(&risk, &[12, 41]);
        assert!(s.join_gate() && s.only_gate_open());
        s.receiver_coverage(&risk, &[12]);
        assert!(!s.can_join() && !s.only_gate_open());
    }

    #[test]
    fn exact_head_waivers_expire_and_the_gate_is_always_required() {
        let clock = ScriptedClock::at_epoch();
        let head = "a".repeat(40);
        let minute = crate::settings::seconds(60);
        let end = clock.now() + minute;
        let mut doc = json!({"waivers":{}});
        for proof in [
            "pull-request",
            "reviewed",
            "signed",
            "no-finding",
            "tested",
            "merges",
            "no-hold",
        ] {
            doc["waivers"][proof] = json!({"repo":"hgl-ai","issue":5,"head":head,"proof":proof,
                "until":utc_stamp(end),"set":{"by":"operator","reason":"incident","rev":9,"at":utc_stamp(clock.now())}});
        }
        let flow = read(&doc, &head, clock.now());
        assert_eq!(flow.until, Some(end));
        let audit = flow.judged.as_ref().unwrap();
        assert!(audit.get("rule").is_none());
        let exceptions = audit["exceptions"].as_array().unwrap();
        assert_eq!(exceptions.len(), 6);
        assert!(
            exceptions.iter().all(|e| e["by"] == "operator"
                && e["reason"] == "incident"
                && e["kind"] == "waived")
        );
        for n in 1..=7 {
            assert!(!flow.join(n));
            assert_eq!(flow.land(n), n == 5);
        }
        assert!(pending(flow).only_gate_open());
        assert!(read(&doc, &"b".repeat(40), clock.now()).judged.is_none());
        clock.advance(minute);
        assert!(read(&doc, &head, clock.now()).judged.is_none());
    }

    #[test]
    fn a_land_waiver_and_an_omission_keep_their_own_attribution() {
        let clock = ScriptedClock::at_epoch();
        let head = "b".repeat(40);
        let expected =
            fixture!("lander/evt.lander.landed.v1.examples/ok/judged")["body"]["judged"].clone();
        let exceptions = expected["exceptions"].as_array().unwrap();
        let set = |proof: &str| {
            let entry = exceptions.iter().find(|e| e["proof"] == proof).unwrap();
            json!({"by":entry["by"],"reason":entry["reason"],"rev":39,"at":utc_stamp(clock.now())})
        };
        let mut doc = json!({"flow":[{"id":"urgent","steps":{"join":{"needs":[]},"land":{"needs":expected["rule"]["needs"]}},"set":set("signed")}],
            "waivers":{"incident":{"repo":"hgl-ai","issue":5,"head":head,"proof":"reviewed",
            "until":utc_stamp(clock.now()+crate::settings::seconds(60)),"set":set("reviewed")}}});
        let flow = read(&doc, &head, clock.now());
        let judged = flow.judged.as_ref().unwrap();
        assert_eq!(judged["rule"], expected["rule"]);
        // The contract requires one entry per proof in any order.
        let actual = judged["exceptions"].as_array().unwrap();
        assert_eq!(actual.len(), exceptions.len());
        for entry in exceptions {
            assert!(actual.contains(entry), "missing {entry} in {judged}");
        }
        let s = pending(flow);
        assert!(s.join_gate() && s.only_gate_open());
        doc["waivers"]["incident"]["issue"] = json!(8);
        let s = pending(read(&doc, &head, clock.now()));
        assert!(s.join_gate() && !s.only_gate_open());
        doc["flow"][0]["when"] = json!({"future-condition":["*"]});
        assert!(read(&doc, &head, clock.now()).judged.is_none());
    }

    #[test]
    fn copy_the_land_row_before_waivers_and_keep_unknown_proofs_unmet() {
        let doc = json!({"flow":[{"id":"fast","steps":{"land":{"needs":["future"]}},
            "set":{"rev":7,"by":"owner","reason":"urgent","at":"20261229T121000Z"}}]});
        let f = read(&doc, "head", Time::UNIX_EPOCH);
        assert!(f.land(5));
        assert_eq!(f.unknown(false), Some("future"));
        let j = f.judged.unwrap();
        assert_eq!(j["rule"], json!({"id":"fast","rev":7,"needs":["future"]}));
        assert!(
            j["exceptions"].as_array().unwrap().contains(
                &json!({"proof":"tested","kind":"omitted","by":"owner","reason":"urgent"})
            )
        );
        assert_eq!(
            j["exceptions"][0],
            json!({"proof":"pull-request","kind":"omitted","by":"owner","reason":"urgent"})
        );
    }
}

#[test]
fn small_findings_that_the_author_mended_count_as_clean() {
    let head = "b".repeat(40);
    let at = |r: Receipt, verdict: &str, worst| Receipt {
        verdict: verdict.into(),
        worst,
        mended: Some(head.clone()),
        ..r
    };
    let judged = |list: &str, risk: Fact<String>, receipts: &[Receipt]| {
        let doc = doc(&format!("{list}\n{DEC19}"), 2);
        judge(
            Ok(&doc),
            &Change {
                risk,
                ..gpt_change()
            },
            receipts,
        )
    };
    let low = || Fact::Known("low".to_owned());
    // The clean final review of that head counts beside them, in either order.
    let small = |worst| {
        [
            at(neon(10, "r7"), "findings", worst),
            at(carbon(20, "r17"), "clean", Worst::P1),
        ]
    };
    for (list, worst, holds) in [
        ("", Worst::P1, false),
        ("", Worst::P2, true),
        ("", Worst::P3, true),
        ("repeat_after = [\"P1\", \"P2\"]", Worst::P2, false),
        ("repeat_after = []", Worst::P1, true),
    ] {
        let j = judged(list, low(), &small(worst));
        assert_eq!(j.holds(), holds, "{list} {worst:?}: {j}");
        assert_eq!(j.mended(), holds.then_some(&*head));
        let said = "reviewed at bbbbbbbbbbbb, small points mended since";
        assert_eq!(j.to_string().contains(said), holds, "{j}");
    }
    for risk in [
        Fact::Known("sensitive".into()),
        Fact::Unknown("no label".into()),
    ] {
        let j = judged("repeat_after = []", risk, &small(Worst::P3));
        // None of that head counts, and its findings bar no review of this one.
        assert!(
            j.to_string().contains("first missing; no receipt left"),
            "{j}"
        );
    }
    // One at this head has no later commit.
    let mut here = small(Worst::P2);
    here[0].mended = None;
    assert!(!judged("", low(), &here).holds());
}
