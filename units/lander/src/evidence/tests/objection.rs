//! An architect's last word at a head counts (hgl-ai#6080).
use super::*;
use serde_json::Value;

fn architect() -> Value {
    json!({"kind":"topic","name":"architect","repo":"demo","issue":12})
}

fn signoff(seq: u64, evidence: &str, family: &str) -> Message {
    let mut m = evt!("roles/evt.roles.signoff.v2.examples/ok/v3-architect", seq);
    m.env.id = format!("signoff-{seq}");
    m.env.seat = Some("architect".into());
    m.env.about.as_mut().unwrap().head = Some(HEAD.into());
    m.body["head"] = json!(HEAD);
    m.body["main"] = json!(MAIN);
    m.body["evidence"] = json!(evidence);
    m.body["family"] = json!(family);
    m
}

fn objection(seq: u64) -> Message {
    let mut m = evt!("roles/evt.roles.blocked.v1.examples/ok/blocked", seq);
    m.env.id = format!("objection-{seq}");
    m.env.role = Some("architect".into());
    m.env.seat = None;
    m.env.seat_parts = Some(serde_json::from_value(architect()).unwrap());
    let about = m.env.about.as_mut().unwrap();
    about.pr = Some(40);
    about.head = Some(HEAD.into());
    m
}

fn refusal(events: &[Message]) -> Option<String> {
    let checked = check(events, true).require_signoff();
    checked.err().map(|e| e.to_string())
}

#[test]
fn an_objection_withdraws_each_earlier_signoff_until_a_new_one() {
    let mut events = vec![writer(), signoff(10, "Read.", "claude")];
    assert_eq!(refusal(&events), None);
    events.push(objection(11));
    let why = refusal(&events).unwrap();
    assert!(why.contains("architect objection at EVT 11"), "{why}");

    // The bridge publishes the old one again: that is no new word.
    let mut copy = events[1].clone();
    copy.env.id = "copy".into();
    copy.place.seq = 12;
    events.push(copy);
    assert!(refusal(&events).unwrap().contains("EVT 11"));

    events.push(signoff(13, "Read again.", "claude"));
    assert_eq!(refusal(&events), None);
    events.push(objection(14));
    assert!(refusal(&events).unwrap().contains("EVT 14"));
    events.reverse();
    assert!(refusal(&events).unwrap().contains("EVT 14"));
}

#[test]
fn an_objection_counts_for_every_seat_of_the_role() {
    let mut other = objection(11);
    let mut seat = architect();
    seat["name"] = json!("architect-2");
    other.env.seat_parts = Some(serde_json::from_value(seat).unwrap());
    other.env.sender = "bridge.host-b".into();
    let mut events = vec![writer(), signoff(10, "Read.", "claude"), other];
    assert!(refusal(&events).unwrap().contains("EVT 11"));
    // A fallback of another family answers it. Both families stay signers.
    events.push(signoff(12, "Read by the fallback.", "gemini"));
    assert_eq!(refusal(&events), None);
    assert_eq!(
        check(&events, true).change.signers,
        Fact::Known(vec!["claude".into(), "gemini".into()])
    );
}

#[test]
fn a_revoked_bridge_can_object_and_cannot_answer() {
    let events = [
        writer(),
        signoff(10, "Read.", "claude"),
        objection(11),
        signoff(12, "Read again.", "claude"),
    ];
    let judged = |from: u64| {
        let revoked = |_: &str, seq| seq >= from;
        let on_main = |s: &str| s == BASE;
        let main = |_: &str| MainFact::Disjoint;
        let checked = Checked::check(target(), &[], &events, on_main, main, revoked);
        checked.unwrap().require_signoff()
    };
    assert!(judged(13).is_ok());
    let why = judged(11).unwrap_err().to_string();
    for part in ["objection at EVT 11", "EVT 12", "revoked bridge identity"] {
        assert!(why.contains(part), "{why}");
    }
}

#[test]
fn only_an_architects_own_word_at_this_head_is_an_objection() {
    let signed = [writer(), signoff(10, "Read.", "claude")];
    let with = |change: &dyn Fn(&mut Message)| {
        let mut m = objection(11);
        change(&mut m);
        refusal(&[&signed[..], &[m]].concat())
    };
    assert!(with(&|_| ()).is_some());
    // The head alone names the change.
    assert!(with(&|m| m.env.about.as_mut().unwrap().pr = None).is_some());
    let others: [&dyn Fn(&mut Message); 7] = [
        &|m| m.env.role = Some("designer".into()),
        &|m| m.env.sender = "coordinator".into(),
        &|m| m.env.about.as_mut().unwrap().head = Some(BASE.into()),
        &|m| m.env.about.as_mut().unwrap().head = None,
        &|m| m.env.about.as_mut().unwrap().pr = Some(41),
        &|m| m.env.about.as_mut().unwrap().repo = Some("other".into()),
        &|m| {
            let refused = json!({"turn":"turn-1","at":[{"rule":"home-path","path":"a.rs"}]});
            m.body["commit_refused"] = refused;
        },
    ];
    for (n, change) in others.into_iter().enumerate() {
        assert_eq!(with(change), None, "case {n}");
    }
}
