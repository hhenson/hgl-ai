//! `evt.bridge.turn.v3` beside v2, and its ending kind `refused` (#4656).
use super::*;

fn v3(m: &Message) -> Message {
    let mut m = m.clone();
    m.env.v = 3;
    m
}

/// A writer's turn, then one that failed with its round end owed, then that
/// round end. The last two take the change to the head.
fn turns() -> [Message; 3] {
    let failed = evt!(
        "bridge/evt.bridge.turn.v3.examples/ok/failed-round-end-owed",
        2
    );
    let done = evt!("bridge/evt.bridge.turn.v3.examples/ok/round-end-done", 3);
    [v3(&writer()), failed, done]
}

fn chain(events: &[Message]) -> Result<Writers, String> {
    let head = turns()[2].body["end_head"].as_str().unwrap().to_owned();
    let t = Target {
        head: &head,
        ..target()
    };
    Writers::chain(&t, events, |s| s == BASE)
}

#[test]
fn the_writers_are_the_same_by_v2_v3_or_both() {
    let new = turns();
    let mut old = new.clone();
    for m in &mut old {
        m.env.v = 2;
    }
    let writers = chain(&old).unwrap();
    assert_eq!(
        writers.families,
        BTreeSet::from(["claude".into(), "gpt".into()])
    );
    assert_eq!(chain(&new).unwrap(), writers);
    for i in 0..3 {
        let mut mixed = old.clone();
        mixed[i] = new[i].clone();
        assert_eq!(chain(&mixed).unwrap(), writers, "{i}");
        // A missing or broken turn is no less missed.
        let mut without = new.to_vec();
        without.remove(i);
        assert!(chain(&without).is_err(), "{i}");
        let mut broken = new.clone();
        broken[i].body.as_object_mut().unwrap().remove("host");
        assert!(chain(&broken).is_err(), "{i}");
    }
}

#[test]
fn a_refused_end_is_read_as_any_other_failed_end() {
    let crashed = turns();
    let mut refused = crashed.clone();
    refused[1].body["ending"] = json!({"kind":"refused","why":"This content was flagged."});
    assert_eq!(chain(&refused).unwrap(), chain(&crashed).unwrap());
    // The contract asks for the provider's message, and v2 has no such kind.
    let mut silent = refused.clone();
    silent[1].body["ending"] = json!({"kind":"refused"});
    assert!(chain(&silent).is_err());
    let mut old = refused.clone();
    old[1].env.v = 2;
    assert!(chain(&old).is_err());
    // Nor is a v2 copy of it a replay, whichever came first.
    for (first, second) in [(3, 2), (2, 3)] {
        let mut events = refused.to_vec();
        events[1].env.v = first;
        let mut copy = events[1].clone();
        copy.place.seq = 4;
        copy.env.v = second;
        events.push(copy);
        assert_eq!(
            chain(&events).unwrap_err(),
            "conflicting EVT identity",
            "{first}"
        );
    }
}

#[test]
fn a_reviewers_refused_turn_changes_no_evidence() {
    let evidence = [writer(), review(41, false, BASE), review(53, true, BASE)];
    let refused = evt!(
        "bridge/evt.bridge.turn.v3.examples/ok/failed-refused-review",
        42
    );
    assert!(turn(&refused));
    let without = check(&evidence, true);
    let with = check(&[&evidence[..], &[refused]].concat(), true);
    assert_eq!(with.change, without.change);
    assert_eq!(with.receipts, without.receipts);
}

/// A bridge that publishes v3 can publish again what an older one published as v2.
#[test]
fn a_turn_published_again_as_v3_is_the_same_turn() {
    let start = evt!("bridge/evt.bridge.turn.v2.examples/ok/started", 1);
    for m in [start, writer()] {
        let mut again = v3(&m);
        again.place.seq = 9;
        let events = [m.clone(), again.clone()];
        assert_eq!(originals(&events).unwrap(), vec![&m]);
        again.body["family"] = json!("changed");
        assert!(originals(&[m, again]).is_err());
    }
    // Only a turn: a receipt has the one version.
    let receipt = review(4, false, MAIN);
    let mut again = v3(&receipt);
    again.place.seq = 9;
    assert!(originals(&[receipt, again]).is_err());
}
