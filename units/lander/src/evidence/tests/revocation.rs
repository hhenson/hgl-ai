//! Original EVT places with a simulated gate decision (#2645, comment 105542).
use super::*;

const LIMIT: u64 = i64::MAX as u64;

fn signoff(seq: u64) -> Message {
    let mut m = evt!("roles/evt.roles.signoff.v2.examples/ok/v3-architect", seq);
    m.env.seat = Some("architect".into());
    m.env.about.as_mut().unwrap().head = Some(HEAD.into());
    m.body["head"] = json!(HEAD);
    m.body["main"] = json!(MAIN);
    m
}

fn assess(events: &[Message], cutoff: Option<u64>) -> Checked<'static> {
    Checked::check(
        target(),
        &[],
        events,
        |s| s == BASE,
        |_| unreachable!(),
        |sender, seq| sender == "bridge.host-a" && cutoff.is_none_or(|last| seq <= last),
    )
    .unwrap()
}

fn judge_review(facts: &Checked<'_>) -> anyhow::Result<Judgement> {
    let doc = policy(7, DEC14);
    let judged = judge(Ok(&doc), &facts.change, &facts.receipts);
    facts.require_review(Ok(&doc), judged, &Limits::default())
}

#[test]
fn receipt_replay_does_not_cross_the_last_finite_cutoff() {
    let mut original = review(41, false, MAIN);
    original.place.seq = LIMIT;
    let mut copy = original.clone();
    copy.place.seq = LIMIT + 1;
    for id in ["receipt-41", "different-id"] {
        copy.env.id = id.into();
        let mut events = [writer(), original.clone(), copy.clone()];
        for _ in 0..2 {
            let facts = assess(&events, Some(LIMIT));
            assert!(facts.receipts.is_empty());
            let reason = judge_review(&facts).unwrap_err().to_string();
            for expected in [
                "policy r7",
                "revoked bridge identity bridge.host-a",
                &LIMIT.to_string(),
            ] {
                assert!(reason.contains(expected), "{reason}");
            }
            let allowed = assess(&events, Some(LIMIT - 1));
            assert_eq!(allowed.receipts.len(), 1);
            assert_eq!(allowed.receipts[0].seq, LIMIT);
            assert!(judge_review(&allowed).is_ok());
            events.reverse();
        }
    }
    let mut fresh = review(42, false, MAIN);
    fresh.place.seq = LIMIT + 1;
    let mut events = [writer(), original, fresh];
    let facts = assess(&events, Some(LIMIT));
    assert_eq!(facts.receipts[0].seq, LIMIT + 1);
    assert!(judge_review(&facts).is_ok());
    assert!(assess(&events, None).receipts.is_empty());
    events[2].env.sender = "bridge.host-ab".into();
    assert!(judge_review(&assess(&events, None)).is_ok());
}

#[test]
fn evidence_from_before_the_visit_is_named_and_earns_nothing() {
    let events = [writer(), review(41, false, MAIN), signoff(42)];
    let originals = originals(&events).unwrap();
    let judged = |after: u64, revoked: bool| {
        let writers = Writers::from_originals(&target(), &originals, |s| s == BASE).unwrap();
        let reviews = reviews(
            target(),
            &originals,
            &writers,
            VisitCutoff::ForgePush(after),
            |_, _| revoked,
        )
        .unwrap();
        Checked::from_originals(
            target(),
            &[],
            writers,
            reviews,
            |s| s == BASE,
            |_| unreachable!(),
        )
    };
    let counts = judged(40, false);
    assert!(judge_review(&counts).is_ok() && counts.require_signoff().is_ok());
    let past = judged(42, false);
    assert!(past.receipts.is_empty());
    let receipt = judge_review(&past).unwrap_err().to_string();
    let signoff = past.require_signoff().unwrap_err().to_string();
    for (why, at) in [(&receipt, "seq 41"), (&signoff, "EVT 42")] {
        assert!(why.contains(at), "{why}");
        assert!(why.contains("present visit"), "{why}");
        assert!(why.contains("after EVT 42"), "{why}");
    }
    // A revoked one does not count at any visit.
    let revoked = judged(42, true).require_signoff().unwrap_err().to_string();
    assert!(revoked.contains("revoked bridge identity"), "{revoked}");
}

#[test]
fn only_a_distinct_signoff_can_replace_a_revoked_original() {
    let original = signoff(LIMIT);
    let mut copy = original.clone();
    copy.place.seq = LIMIT + 1;
    copy.env.time += chrono::Duration::seconds(1);
    let same_id = copy.clone();
    copy.env.id = "different-id".into();
    let mut changed = copy.clone();
    changed.body["evidence"] = json!("Fresh review of the same head");
    let mut stamped = copy.clone();
    stamped.env.account = Some("arch-a".into());
    stamped.env.model = Some(stamped.body["model"].as_str().unwrap().into());
    let mut mismatch = stamped.clone();
    mismatch.env.model = Some("different-model".into());

    // Shared #2658 controls. Without a trusted checkout, both the full
    // body and the bridge's fixed stamps distinguish an independent answer.
    for (case, mut events, credit) in [
        ("cutoff", vec![original.clone()], false),
        ("next", vec![copy.clone()], true),
        ("same ID", vec![original.clone(), same_id], false),
        ("new ID", vec![original.clone(), copy], false),
        ("evidence", vec![original.clone(), changed.clone()], true),
        ("stamps", vec![original.clone(), stamped], true),
        ("bad model", vec![original.clone(), mismatch], false),
    ] {
        events.push(writer());
        for _ in 0..2 {
            let facts = assess(&events, Some(LIMIT));
            if credit {
                assert_eq!(
                    facts.change.signers,
                    Fact::Known(vec!["claude".into()]),
                    "{case}"
                );
                assert!(facts.missing_signoff_reason().is_none(), "{case}");
            } else {
                assert_eq!(facts.change.signers, Fact::Known(vec![]), "{case}");
                let reason = facts.missing_signoff_reason().unwrap();
                assert!(reason.contains(&LIMIT.to_string()), "{case}: {reason}");
                assert!(
                    reason.contains("revoked bridge identity bridge.host-a"),
                    "{case}: {reason}"
                );
            }
            let allowed = assess(&events, Some(LIMIT - 1));
            assert_eq!(
                allowed.change.signers,
                Fact::Known(vec!["claude".into()]),
                "{case}"
            );
            assert_eq!(
                assess(&events, None).change.signers,
                Fact::Known(vec![]),
                "{case}"
            );
            events.reverse();
        }
    }
    let mut events = [writer(), original, changed];
    events[2].env.sender = "bridge.host-ab".into();
    assert_eq!(
        assess(&events, None).change.signers,
        Fact::Known(vec!["claude".into()])
    );
}
