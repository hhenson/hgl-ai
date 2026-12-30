use super::*;

const OLD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn chain(events: &[Message]) -> Result<Writers, String> {
    Writers::chain(&target(), events, |h| h == BASE)
}

fn split() -> [Message; 3] {
    let mut old = writer();
    old.place.seq = 2;
    old.env.id = "old".into();
    old.body["id"] = json!("20261219T090000Z-host-a-architect-1-1");
    old.body["seat"] = json!({"kind":"topic","name":"architect","repo":"demo","issue":12});
    old.body["role"] = json!("architect");
    old.body["family"] = json!("claude");
    old.body["start_head"] = json!(MAIN);
    old.body["end_head"] = json!(OLD);
    let mut decision = writer();
    decision.place.seq = 4;
    decision.env.id = "writers-override-example".into();
    decision.env.kind = "evt.coordinator.decision".into();
    decision.env.sender = "coordinator".into();
    let about = decision.env.about.as_mut().unwrap();
    about.pr = Some(target().pr);
    about.head = Some(HEAD.into());
    decision.body = json!({"trigger":0,"rule":"override","action":"superseded",
        "state":"applied","to":null,"candidates":[],"reason":"obsolete branch",
        "override":{"request":"operator-1"},"detached_writer_head":OLD});
    [old, writer(), decision]
}

#[test]
fn setting_aside_one_line_preserves_independence_and_main_proof() {
    let mut events = split();
    assert!(crate::history::is_news(&events[2]));
    assert!(chain(&events[..2]).is_err());
    events.reverse();
    let writers = chain(&events).unwrap();
    assert_eq!(
        writers.families,
        BTreeSet::from(["claude".into(), "gpt".into()])
    );
    assert_eq!(
        writers.seats,
        BTreeSet::from(["control.architect".into(), "worker.impl.demo.12".into()])
    );
    assert_eq!(
        Writers::chain(&target(), &events, |h| h == MAIN).unwrap_err(),
        BASE
    );
    assert_eq!(
        Writers::chain(&target(), &events, |_| true).unwrap_err(),
        HEAD
    );
}

#[test]
fn a_carried_detached_root_cannot_replace_the_reviewed_root_proof() {
    let [mut reviewed, mut detached, decision] = split();
    let mut start = evt!("bridge/evt.bridge.turn.v2.examples/ok/started", 1);
    start.body["family"] = detached.body["family"].clone();
    start.body["carried"] = json!(BASE);
    start.body["wrote"] = json!(["earlier"]);
    reviewed.body["end_head"] = json!(HEAD);
    detached.place.seq = 3;
    detached.body["end_head"] = json!(OLD);
    let events = [start, detached, reviewed, decision];
    assert_eq!(chain(&events).unwrap_err(), MAIN);
    let writers = Writers::chain(&target(), &events, |h| h == MAIN).unwrap();
    assert!(writers.families.contains("earlier"));
}

#[test]
fn only_an_applied_operator_decision_for_this_change_and_tip_counts() {
    let [old, current, decision] = split();
    let refused = |m| assert!(chain(&[old.clone(), current.clone(), m]).is_err());
    for change in 0..6 {
        let mut m = decision.clone();
        let about = m.env.about.as_mut().unwrap();
        match change {
            0 => about.repo = Some("other".into()),
            1 => about.issue = Some(13),
            2 => about.pr = Some(41),
            3 => about.head = Some(BASE.into()),
            4 => m.env.sender = "bridge.host-a".into(),
            _ => m.env.v = 1,
        }
        refused(m);
    }
    for (key, value) in [
        ("detached_writer_head", json!(HEAD)),
        ("rule", json!("asked")),
        ("action", json!("land")),
        ("state", json!("not-acted")),
        ("override", json!({})),
    ] {
        let mut m = decision.clone();
        m.body[key] = value;
        refused(m);
    }
}

#[test]
fn all_turns_must_be_proved_and_only_one_detached_line_can_be_set_aside() {
    for i in [0, 1] {
        let mut events = split();
        events[i].body["forge_has"] = json!(false);
        assert!(chain(&events).is_err());
    }
    let [old, current, decision] = split();
    let mut extra = writer();
    extra.place.seq = 3;
    extra.env.id = "extra".into();
    extra.body["id"] = json!("20261219T090000Z-host-a-impl-demo-12-3-1");
    extra.body["end_head"] = json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let mut events = [old, current, decision, extra];
    assert!(chain(&events).is_err());
    // Join the extra turn to the old line. Only its outer tip may be named.
    events[0].body["start_head"] = events[3].body["end_head"].clone();
    assert!(chain(&events).is_ok());
    events[2].body["detached_writer_head"] = events[3].body["end_head"].clone();
    assert!(chain(&events).is_err());
}
