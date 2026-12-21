use super::*;
use crate::review_judge::{Outcome, judge};
use crate::review_policy::{DEC14, DEC19, PolicyDoc};
use hgl_ai_kit::Place;

const HEAD: &str = "0e9d8c7b6a5f4e3d2c1b0a99887766554433221f";
const BASE: &str = "4f1c0b9a7e2d5c3b8a6f0e1d2c3b4a5968778695";
const MAIN: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9011223344";
fn target() -> Target<'static> {
    Target {
        repo: "demo",
        pr: 40,
        issue: 12,
        head: HEAD,
        main: MAIN,
    }
}

macro_rules! evt {
    ($path:literal,$seq:expr) => {
        Message::decode(
            include_bytes!(concat!("../../../../contracts/", $path, ".json")),
            Place::new("EVT", $seq),
        )
        .unwrap()
    };
}

fn writer() -> Message {
    let mut m = evt!("bridge/evt.bridge.turn.v2.examples/ok/ended", 1);
    m.body["family"] = json!("gpt");
    m
}

fn review(seq: u64, final_stage: bool, main: &str) -> Message {
    let mut m = evt!("roles/evt.roles.receipt.v2.examples/ok/findings", seq);
    let seat = json!({"kind":"worker","repo":"demo","issue":12,"role":if final_stage{"review-final"}else{"review"}});
    m.env.seat = None;
    m.env.seat_parts = Some(serde_json::from_value(seat.clone()).unwrap());
    m.env.id = format!("receipt-{seq}");
    m.body["reviewer"] = seat;
    m.body["model"] = json!(if final_stage {
        "gemini-4-carbon"
    } else {
        "gemini-4-neon"
    });
    m.body["family"] = json!("gemini");
    m.body["verdict"] = json!("clean");
    m.body["main"] = json!(main);
    m.body["receipt_checkout"]["main"] = json!(main);
    m.body["receipt_checkout"]["request"] = json!(seq);
    m.body.as_object_mut().unwrap().remove("findings");
    m
}

fn check(events: &[Message], disjoint: bool) -> Checked<'static> {
    Checked::check(
        target(),
        events,
        |s| s == BASE,
        |_| {
            if disjoint {
                MainFact::Disjoint
            } else {
                MainFact::NotCarried("global path".into())
            }
        },
        |_, _| false,
    )
    .unwrap()
}

fn policy(revision: u64, text: &str) -> PolicyDoc {
    PolicyDoc::fixture(text, revision)
}

#[test]
fn hgl_ai_2513_and_hgraph_2215_before_and_across_a_main_move() {
    for final_main in [BASE, MAIN] {
        for disjoint in [true, false] {
            let originals = [
                writer(),
                review(41, false, BASE),
                review(53, true, final_main),
            ];
            let facts = check(&originals, disjoint);
            for (revision, fixture) in [(1, DEC19), (2, DEC14)] {
                let doc = policy(revision, fixture);
                let result = judge(Ok(&doc), &facts.change, &facts.receipts);
                assert_eq!(result.holds(), revision == 1 && disjoint, "{result}");
                if let Outcome::Holds { stages, .. } = result.outcome {
                    assert_eq!(stages.iter().map(|s| s.seq).collect::<Vec<_>>(), [41, 53]);
                }
            }
        }
    }
}

#[test]
fn bound_issue_and_each_original_survive_replay() {
    let mut issue = evt!("forge/evt.forge.issue.v1.examples/ok/labelled", 20);
    issue.env.about.as_mut().unwrap().repo = Some("demo".into());
    issue.body["number"] = json!(12);
    let mut unrelated = issue.clone();
    unrelated.place.seq += 1;
    unrelated.body["number"] = json!(40);
    unrelated.body["names"] = json!(["complexity:simple"]);
    let mut a = review(41, false, MAIN);
    a.body["receipt_effort"] = json!("high");
    let b = review(53, true, MAIN);
    let checked = check(&[writer(), issue, unrelated, b, a.clone(), a], true);
    assert_eq!(checked.receipts.len(), 2);
    assert_eq!(checked.receipts[0].effort, Fact::Known("high".into()));
    assert_eq!(checked.change.class, Fact::Known("complex".into()));
    assert_eq!(checked.change.risk, Fact::Known("ordinary".into()));
}

#[test]
fn stamp_and_revocation_are_not_replaced_by_body_claims() {
    let r = review(41, false, MAIN);
    let revoked = Checked::check(
        target(),
        &[writer(), r.clone()],
        |s| s == BASE,
        |_| unreachable!(),
        |sender, seq| sender == r.env.sender && seq <= 41,
    )
    .unwrap();
    assert!(revoked.receipts.is_empty());
    for change in [
        |m: &mut Message| m.env.role = Some("designer".into()),
        |m: &mut Message| m.env.seat_parts = None,
        |m: &mut Message| m.body["reviewer"]["role"] = json!("review-final"),
        |m: &mut Message| m.body["receipt_checkout"]["main"] = json!(BASE),
        |m: &mut Message| m.body["receipt_identity"] = json!(["reviewer", "other", "model"]),
    ] {
        let mut bad = r.clone();
        change(&mut bad);
        let facts = check(&[writer(), bad], true);
        assert!(matches!(facts.receipts[0].proof, ProofFact::Refused(_)));
    }
    let mut foreign = r;
    foreign.env.sender = "coordinator".into();
    assert!(check(&[writer(), foreign], true).receipts.is_empty());
}

#[test]
fn missing_or_changed_round_end_breaks_at_the_exact_head() {
    let failed = evt!(
        "bridge/evt.bridge.turn.v2.examples/ok/failed-round-end-owed",
        2
    );
    let done = evt!("bridge/evt.bridge.turn.v2.examples/ok/round-end-done", 3);
    let t = Target {
        head: done.body["end_head"].as_str().unwrap(),
        ..target()
    };
    let chain = |events: &[Message]| Writers::chain(&t, events, |s| s == BASE);
    assert_eq!(chain(&[writer(), failed.clone()]).unwrap_err(), t.head);
    assert_eq!(chain(&[writer(), done.clone()]).unwrap_err(), t.head);
    assert_eq!(chain(&[failed.clone(), done.clone()]).unwrap_err(), HEAD);
    let w = chain(&[done.clone(), writer(), failed.clone()]).unwrap();
    assert_eq!(w.families, BTreeSet::from(["claude".into(), "gpt".into()]));
    for key in ["task", "binding", "start_head", "family"] {
        let mut bad = writer();
        bad.body.as_object_mut().unwrap().remove(key);
        assert_eq!(
            chain(&[bad, failed.clone(), done.clone()]).unwrap_err(),
            HEAD
        );
    }
    let mut altered = done.clone();
    altered.body["binding"] = json!(3);
    assert_eq!(chain(&[writer(), failed, altered]).unwrap_err(), t.head);
}

#[test]
fn only_the_first_worker_stamp_can_start_a_carried_chain() {
    let mut first = evt!("bridge/evt.bridge.turn.v2.examples/ok/started", 1);
    let mut later = first.clone();
    later.place.seq = 2;
    later.body["carried"] = json!(BASE);
    later.body["wrote"] = json!(["other"]);
    let chain = |events: &[Message]| Writers::chain(&target(), events, |_| false);
    assert_eq!(
        chain(&[first.clone(), later.clone(), writer()]).unwrap_err(),
        BASE
    );
    first.body["carried"] = json!(BASE);
    first.body["wrote"] = json!(["earlier"]);
    assert_eq!(
        chain(&[first, later, writer()]).unwrap().families,
        BTreeSet::from(["earlier".into(), "gpt".into()])
    );
}

#[test]
fn a_pin_worker_wrote_without_a_model() {
    let mut pin = writer();
    pin.body["family"] = json!(null);
    pin.body["seat"]["role"] = json!("pin");
    pin.body["role"] = json!("pin-updater");
    let facts = check(&[pin, review(41, false, MAIN)], true);
    assert_eq!(facts.change.authors, Fact::Known(vec![]));
    for text in [DEC14, DEC19] {
        let j = judge(Ok(&policy(1, text)), &facts.change, &facts.receipts);
        assert!(
            matches!(j.outcome, Outcome::Holds{ref rule,..} if rule=="other-family"),
            "{j}"
        );
    }
    assert!(Writers::chain(&target(), &[], |s| s == BASE).is_err());
}
