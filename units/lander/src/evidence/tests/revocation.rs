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
        events,
        |s| s == BASE,
        |_| unreachable!(),
        |sender, seq| sender == "bridge.host-a" && cutoff.is_none_or(|last| seq <= last),
    )
    .unwrap()
}

fn judge_review(facts: &Checked<'_>) -> anyhow::Result<Judgement> {
    facts.require_review(judge(Ok(&policy(7, DEC14)), &facts.change, &facts.receipts))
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
fn only_a_distinct_signoff_can_replace_a_revoked_original() {
    let original = signoff(LIMIT);
    let mut copy = original.clone();
    copy.place.seq = LIMIT + 1;
    copy.env.time += chrono::Duration::seconds(1);
    for id in [original.env.id.as_str(), "different-id"] {
        copy.env.id = id.into();
        let mut events = [writer(), original.clone(), copy.clone()];
        for _ in 0..2 {
            let facts = assess(&events, Some(LIMIT));
            assert_eq!(facts.change.signers, Fact::Known(vec![]));
            let reason = facts.missing_signoff_reason().unwrap();
            assert!(reason.contains(&LIMIT.to_string()), "{reason}");
            assert!(
                reason.contains("revoked bridge identity bridge.host-a"),
                "{reason}"
            );
            let allowed = assess(&events, Some(LIMIT - 1));
            assert_eq!(allowed.change.signers, Fact::Known(vec!["claude".into()]));
            events.reverse();
        }
    }
    copy.body["evidence"] = json!("Fresh review of the same head");
    let mut events = [writer(), original, copy];
    let facts = assess(&events, Some(LIMIT));
    assert_eq!(facts.change.signers, Fact::Known(vec!["claude".into()]));
    assert!(facts.missing_signoff_reason().is_none());
    assert_eq!(assess(&events, None).change.signers, Fact::Known(vec![]));
    events[2].env.sender = "bridge.host-ab".into();
    assert_eq!(
        assess(&events, None).change.signers,
        Fact::Known(vec!["claude".into()])
    );
}
