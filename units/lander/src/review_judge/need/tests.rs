//! The old refusal and [`fits`] over one table, then what [`needs`] says.

use super::*;
use crate::review_policy::{DEC14, DEC19, PolicyDoc};

mod old;
use old::Old;

/// Asserts that the old refusal agrees with what [`fits`] `said` of `r`, in the answer and
/// in its text.
pub(super) fn same(
    at: &At<'_>,
    accepts: &Accepts,
    r: &Receipt,
    said: &Result<(), Cause>,
    limits: &Limits,
) {
    let old = Old {
        policy: at.policy,
        path: at.path,
        change: at.change,
        receipts: at.receipts,
        limits,
    };
    let stage = &at.path.stage[at.index];
    let text = said.as_ref().err().map(|c| c.shown(accepts, limits));
    assert_eq!(
        text,
        old.refuses(stage, r, at.taken),
        "path {}, stage {}, taken {:?}: {r:?}",
        at.path.id,
        stage.id,
        at.taken
    );
}

/// [`same`] for each of `receipts` at each stage of the path. The causes go into `seen`.
fn agree(old: &Old<'_>, receipts: &[Receipt], seen: &mut BTreeSet<String>) {
    // Without the earlier stages, with them open, and with an early or a late receipt.
    let late = old.receipts.len() - 1;
    let takens = [None, Some(&[][..]), Some(&[0]), Some(&[late])];
    for index in 0..old.path.stage.len() {
        // The first stage has none before it.
        for &taken in takens
            .iter()
            .take(if index == 0 { 2 } else { takens.len() })
        {
            let at = At {
                policy: old.policy,
                path: old.path,
                index,
                change: old.change,
                receipts: old.receipts,
                taken,
            };
            let now = accepts(&at);
            for r in receipts {
                let said = fits(&now, r);
                same(&at, &now, r, &said, old.limits);
                let name = match said {
                    Ok(()) => "fits".into(),
                    Err(Cause::Who { key, .. }) => format!("Who {}", key.as_str()),
                    Err(Cause::Unknown { fact, .. }) => format!("Unknown {fact}"),
                    Err(other) => {
                        let text = format!("{other:?}");
                        text.split(['(', ' ']).next().unwrap().to_owned()
                    }
                };
                seen.insert(name);
            }
        }
    }
}

fn known(v: &[&str]) -> Fact<Vec<String>> {
    Fact::Known(v.iter().map(|s| s.to_string()).collect())
}

fn change() -> Change {
    Change {
        repo: Fact::Known("demo".into()),
        labels: vec![],
        authors: known(&["gpt"]),
        contributors: known(&["w33"]),
        signers: known(&[]),
        class: Fact::Known("complex".into()),
        risk: Fact::Known("low".into()),
        last_finding: Fact::Known(None),
    }
}

fn receipt(seq: u64, seat: &str, family: &str, model: &str) -> Receipt {
    Receipt {
        seq,
        seat: seat.into(),
        family: family.into(),
        model: model.into(),
        effort: Fact::Known("high".into()),
        runtime: Fact::Known("codex".into()),
        verdict: "clean".into(),
        proof: ProofFact::Proven {
            kind: Proof::Bridge,
            note: None,
        },
        main: MainFact::Current,
        carry: Carry::Exact,
        worst: Default::default(),
        mended: None,
    }
}

fn sol(seq: u64, seat: &str) -> Receipt {
    receipt(seq, seat, "gpt", "gpt-6.2-sol")
}

fn astra(seq: u64, seat: &str) -> Receipt {
    receipt(seq, seat, "gpt", "gpt-6.3-astra")
}

/// The kinds of policy, change and receipt that `review_judge/tests.rs` judges, combined.
/// Its own cases are compared where they are matched, in [`At::fits`].
#[test]
fn the_old_refusal_and_fits_agree_on_the_table() {
    let two = |a: &str, b: &str| {
        format!(
            "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n\
             [[rule.path.stage]]\nid = \"a\"\nproof = [\"bridge\", \"sender\"]\n{a}\n\
             [[rule.path.stage]]\nid = \"b\"\nproof = [\"bridge\"]\n{b}\n"
        )
    };
    let any = "main = \"any\"";
    let counts = "main = \"any\"\nwriter_family_counts = true";
    let mut texts = vec![DEC14.to_owned(), DEC19.to_owned()];
    for text in [DEC14, DEC19] {
        let stage = "[[rule.path.stage]]\n";
        texts.push(text.replace(stage, &format!("{stage}writer_family_counts = true\n")));
    }
    for more in [
        "after = [\"a\"]",
        "seat_not_in = [\"stage:a\"]\nfamily_not_in = [\"stage:a\"]",
        "family_not_in = [\"stage:a\"]\nafter = [\"a\"]",
        "family_not_in = [\"authors\"]",
        "family_not_in = [\"contributors\"]",
        "family_not_in = [\"signers\"]",
        "seat_not_in = [\"contributors\"]",
        "after_findings = true",
        "carry = [\"delta\"]",
        "carry = [\"merge\", \"delta\"]",
        "reviewer = { seat = [\"r1?\"], runtime = [\"agy\"] }",
        "reviewer = { seat = [\"worker.review-*\"] }",
        "reviewer = { family = [\"gemini\"] }",
        "reviewer = { model = [\"*-astra\"], effort = [\"high\", \"xhigh\"] }",
        "reviewer = { runtime = [\"codex\"] }",
        "reviewer = { family = [\"g*\"], model = [\"first\\u2028second\", \"token=example\"] }",
    ] {
        texts.push(two(any, &format!("{any}\n{more}")));
        texts.push(two(counts, &format!("{counts}\n{more}")));
    }
    for need in ["any", "stacked", "disjoint", "current"] {
        let stage = format!("main = \"current\"\ntrain_main = \"{need}\"");
        texts.push(two(&format!("{counts}\ncarry = [\"delta\"]"), &stage));
        texts.push(two(&stage, &format!("{stage}\ncarry = [\"delta\"]")));
    }
    let policies: Vec<Policy> = texts
        .iter()
        .flat_map(|text| {
            let doc = || PolicyDoc::fixture(text, 1);
            // Only a train selector reads what is below it.
            let above = text
                .contains("train_main")
                .then(|| doc().above_predecessor());
            std::iter::once(doc()).chain(above)
        })
        .map(|doc| doc.rows().unwrap().clone())
        .collect();

    let unread = |why: &str| Fact::Unknown(why.into());
    let changes = [
        change(),
        Change {
            authors: known(&["claude"]),
            signers: known(&["gpt"]),
            ..change()
        },
        Change {
            authors: known(&["gpt", "claude"]),
            contributors: known(&["r3", "w1"]),
            last_finding: Fact::Known(Some(2)),
            ..change()
        },
        Change {
            authors: unread("ledger unread"),
            last_finding: Fact::Unknown("threads unread".into()),
            ..change()
        },
        Change {
            authors: known(&[]),
            contributors: unread("no bound ledger seats"),
            signers: unread("sign-off read failed"),
            ..change()
        },
        // A proved pin chain has writers and no family.
        Change {
            authors: known(&[]),
            contributors: known(&["worker.pin.demo.1"]),
            ..change()
        },
    ];

    fn proof(kind: Proof, note: Option<&str>) -> ProofFact {
        ProofFact::Proven {
            kind,
            note: note.map(str::to_owned),
        }
    }
    fn overlap() -> MainFact {
        MainFact::NotCarried("shared path".into())
    }
    let edits: &[fn(&mut Receipt)] = &[
        |_| {},
        |r| r.verdict = "findings".into(),
        |r| r.verdict = "v".repeat(300),
        |r| r.proof = ProofFact::Refused("w".repeat(600)),
        |r| r.proof = proof(Proof::Sender, None),
        |r| r.proof = proof(Proof::Stamp, None),
        |r| r.proof = proof(Proof::Stamp, Some("no review registry configured")),
        |r| r.main = MainFact::Disjoint,
        |r| r.main = MainFact::Disjoint.published(),
        |r| r.main = overlap(),
        |r| r.main = overlap().published(),
        |r| {
            r.main = overlap().published();
            r.carry = Carry::Delta;
        },
        |r| {
            r.main = MainFact::Disjoint.published();
            r.carry = Carry::Delta;
        },
        |r| r.carry = Carry::Delta,
        |r| r.carry = Carry::Merge,
        |r| r.carry = Carry::SamePatch,
        |r| r.effort = Fact::Unknown("not recorded".into()),
        |r| r.effort = Fact::Known("medium".into()),
        |r| r.runtime = Fact::Unknown("no live record".into()),
        |r| r.runtime = Fact::Known("agy".into()),
        |r| r.model = "first\u{2028}second".into(),
        |r| r.model = format!("evil\n{}", "m".repeat(400)),
        |r| r.seat = String::new(),
        |r| r.seat = "worker.review-b.demo.12".into(),
    ];
    let base = [
        sol(1, "r3"),
        astra(2, "r5"),
        receipt(3, "r7", "gemini", "gemini-4-neon"),
        receipt(4, "r17", "gemini", "gemini-4-carbon"),
        receipt(5, "w33", "claude", "claude-opus-5-5"),
    ];
    let receipts: Vec<Receipt> = base
        .iter()
        .flat_map(|r| {
            edits.iter().map(|edit| {
                let mut r = r.clone();
                edit(&mut r);
                r
            })
        })
        .collect();

    let early = BTreeSet::from([3, 4]);
    let usual = Limits::default();
    let short = Limits {
        value_bytes: 16,
        reason_bytes: 20,
        ..Limits::default()
    };
    let mut seen = BTreeSet::new();
    // Early receipts and short texts over the dated documents alone.
    let all = policies.iter().map(|p| (p, &NONE, &usual));
    let dated = policies.iter().take(4).map(|p| (p, &early, &short));
    for (policy, early, limits) in all.chain(dated) {
        for change in &changes {
            let change = Normal {
                early,
                ..Normal::of(change, &base)
            };
            for path in policy.rule.iter().flat_map(|rule| &rule.path) {
                let old = Old {
                    policy,
                    path,
                    change: &change,
                    receipts: &base,
                    limits,
                };
                agree(&old, &receipts, &mut seen);
            }
        }
    }
    // The table reaches every cause, and a receipt that fits.
    let all = [
        "Carry",
        "Early",
        "Family",
        "Finding",
        "Main",
        "Order",
        "Proof",
        "Seat",
        "Unknown authors",
        "Unknown contributors",
        "Unknown findings",
        "Unknown signers",
        "Verdict",
        "Who effort",
        "Who family",
        "Who model",
        "Who runtime",
        "Who seat",
        "Writer",
        "fits",
    ];
    assert_eq!(seen.iter().map(String::as_str).collect::<Vec<_>>(), all);
}

fn needed(
    text: &str,
    change: &Change,
    receipts: &[Receipt],
    early: &[u64],
) -> Vec<Vec<ReviewNeed>> {
    let doc = PolicyDoc::fixture(text, 1);
    let early = early.iter().copied().collect();
    let limits = Limits::default();
    needs(doc.rows().unwrap(), change, receipts, &limits, &early)
}

/// The second fixture, its writers' family counted.
fn dec14() -> String {
    let stage = "[[rule.path.stage]]\n";
    DEC14.replace(stage, &format!("{stage}writer_family_counts = true\n"))
}

#[test]
fn a_need_is_each_path_from_its_first_missing_stage() {
    let open = needed(&dec14(), &change(), &[], &[]);
    let stages = |open: &[Vec<ReviewNeed>]| -> Vec<(String, String, String, bool)> {
        let needs = open.iter().flatten();
        needs
            .map(|n| (n.path.clone(), n.stage.clone(), n.role.clone(), n.last))
            .collect()
    };
    let at = |path: &str, stage: &str, role: &str, last| {
        (path.to_owned(), stage.to_owned(), role.to_owned(), last)
    };
    assert_eq!(
        stages(&open),
        [
            at("neon", "first", "review", true),
            at("sol-then-astra", "first", "review", false),
            at("sol-then-astra", "final", "review-final", true),
        ]
    );
    assert!(open.iter().flatten().all(|n| n.rule == "gpt-only-complex"));
    let first_open = After {
        stage: "first".into(),
        seq: None,
    };
    assert_eq!(open[1][1].accepts.after, std::slice::from_ref(&first_open));
    // While the first is open no receipt can be the final one.
    let r = astra(9, "r5");
    let cause = Cause::Order {
        seq: 9,
        after: first_open,
    };
    assert_eq!(fits(&open[1][1].accepts, &r), Err(cause));

    // The first review is in: the final one is needed, later and of another seat.
    let receipts = [sol(1, "r3"), astra(2, "r3")];
    let open = needed(&dec14(), &change(), &receipts, &[]);
    assert_eq!(
        stages(&open),
        [
            at("neon", "first", "review", true),
            at("sol-then-astra", "final", "review-final", true),
        ]
    );
    let last = &open[1][0];
    assert_eq!(last.accepts.who[&Key::Effort], ["high", "xhigh"]);
    assert_eq!(last.accepts.after[0].seq, Some(1));
    let same_seat = Refused {
        seq: 2,
        seat: "r3".into(),
        cause: Cause::Seat {
            seat: "r3".into(),
            by: Exclusion::Stage("first".into()),
        },
    };
    assert_eq!(last.refused, [same_seat]);
    assert_eq!(fits(&last.accepts, &astra(3, "r5")), Ok(()));
    assert!(fits(&last.accepts, &astra(3, "r3")).is_err());

    let json = serde_json::to_value(&open).unwrap();
    assert_eq!(json[1][0]["accepts"]["who"]["model"][0], "gpt-*-astra");
    let back: Vec<Vec<ReviewNeed>> = serde_json::from_value(json).unwrap();
    assert_eq!(back, open);
}

#[test]
fn a_review_that_holds_needs_nothing_and_an_early_one_is_refused() {
    let receipts = [sol(1, "r3"), astra(2, "r5")];
    let open = needed(&dec14(), &change(), &receipts, &[]);
    assert_eq!(open, [vec![]]);
    let open = needed(&dec14(), &change(), &receipts, &[2]);
    assert_eq!(open[1][0].refused[0].cause, Cause::Early);
}

/// No path at all: nothing may be asked for.
#[test]
fn nothing_is_needed_of_a_rule_or_a_miss_that_is_not_proven() {
    let unread = Change {
        authors: Fact::Unknown("no bound ledger".into()),
        ..change()
    };
    assert!(needed(&dec14(), &unread, &[], &[]).is_empty());
    let text = "[[rule]]\nid = \"r\"\nwhen = { repo = [\"other\"] }\n[[rule.path]]\nid = \"p\"\n\
                [[rule.path.stage]]\nid = \"a\"\nproof = [\"bridge\"]\nmain = \"any\"\n";
    assert!(needed(text, &change(), &[], &[]).is_empty());

    let doc = PolicyDoc::fixture(&dec14(), 1);
    let mut policy = doc.rows().unwrap().clone();
    let receipts = [sol(1, "r3"), sol(2, "r9")];
    let within = |search: usize, policy: &Policy| {
        let limits = Limits {
            search,
            ..Limits::default()
        };
        needs(policy, &change(), &receipts, &limits, &NONE)
    };
    assert_eq!(within(100, &policy).len(), 2);
    assert!(within(0, &policy).is_empty());
    // A path without a stage is not valid, and does not hold.
    policy.rule[0].path[0].stage.clear();
    assert!(within(100, &policy).is_empty());
}
