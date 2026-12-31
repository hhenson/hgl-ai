//! A turn that ended where it started, off the line of the change (hgl-ai#7309).
use super::*;

const OLD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const LOST: &str = "cccccccccccccccccccccccccccccccccccccccc";

/// `main` has the change's root and one later commit.
fn chain(events: &[Message]) -> Result<Writers, String> {
    Writers::chain(&target(), events, |h| [BASE, MAIN].contains(&h))
}

fn turn(n: u64, family: &str, start: &str, end: &str) -> Message {
    let mut m = writer();
    m.place.seq = n;
    m.env.id = format!("turn-{n}");
    m.body["id"] = json!(format!("20261219T090000Z-host-a-impl-demo-12-{n}-1"));
    m.body["binding"] = json!(n);
    m.body["family"] = json!(family);
    m.body["start_head"] = json!(start);
    m.body["end_head"] = json!(end);
    m
}

fn idle(n: u64, family: &str, at: &str) -> Message {
    turn(n, family, at, at)
}

fn aside(tip: &str) -> Message {
    let mut m = writer();
    m.place.seq = 9;
    m.env.id = "aside".into();
    m.env.kind = "evt.coordinator.decision".into();
    m.env.sender = "coordinator".into();
    let about = m.env.about.as_mut().unwrap();
    about.pr = Some(target().pr);
    about.head = Some(HEAD.into());
    m.body = json!({"trigger":0,"rule":"override","action":"superseded",
        "state":"applied","to":null,"candidates":[],"reason":"obsolete branch",
        "override":{"request":"operator-1"},"detached_writer_head":tip});
    m
}

fn families<const N: usize>(names: [&str; N]) -> BTreeSet<String> {
    names.map(String::from).into()
}

#[test]
fn turns_that_wrote_nothing_on_main_break_no_chain_and_still_count() {
    let mut topic = idle(2, "claude", MAIN);
    topic.body["seat"] = json!({"kind":"topic","name":"architect","repo":"demo","issue":12});
    topic.body["role"] = json!("architect");
    let mut events = vec![topic, writer()];
    let writers = chain(&events).unwrap();
    assert_eq!(writers.families, families(["claude", "gpt"]));
    assert!(writers.seats.contains("control.architect"));
    // Another one, at another commit of main.
    events.push(idle(3, "gemini", OLD));
    let on = |mains: &[&str]| Writers::chain(&target(), &events, |h| mains.contains(&h));
    let writers = on(&[BASE, MAIN, OLD]).unwrap();
    assert_eq!(writers.families, families(["claude", "gemini", "gpt"]));
    // Each head is proved, and so is the root of the change.
    assert_eq!(on(&[BASE, MAIN]).unwrap_err(), OLD);
    assert_eq!(on(&[BASE, OLD]).unwrap_err(), MAIN);
    assert_eq!(on(&[MAIN, OLD]).unwrap_err(), BASE);
}

#[test]
fn a_turn_that_wrote_nothing_off_main_is_refused_and_no_decision_waives_it() {
    let events = [writer(), idle(2, "claude", LOST), aside(LOST)];
    assert_eq!(chain(&events[..2]).unwrap_err(), LOST);
    assert_eq!(chain(&events).unwrap_err(), LOST);
}

#[test]
fn one_line_can_be_set_aside_beside_a_turn_that_wrote_nothing() {
    let line = turn(2, "claude", BASE, OLD);
    let mut events = vec![writer(), line, idle(3, "gemini", MAIN), aside(OLD)];
    assert_eq!(chain(&events[..3]).unwrap_err(), OLD);
    let all = families(["claude", "gemini", "gpt"]);
    assert_eq!(chain(&events).unwrap().families, all);
    // One at the tip that was set aside goes with that line.
    events.push(idle(4, "claude", OLD));
    assert_eq!(chain(&events).unwrap().families, all);
    // A second line is not waived, with or without a turn that stayed at its tip.
    events.push(idle(5, "claude", LOST));
    assert_eq!(chain(&events).unwrap_err(), LOST);
    events.push(turn(6, "claude", MAIN, LOST));
    assert_eq!(chain(&events).unwrap_err(), LOST);
}

/// The end that `from_turn` names must be at the head where the turn started, on main too.
#[test]
fn a_predecessor_still_has_to_end_where_the_next_turn_starts() {
    let named = |from: &Message, mut to: Message| {
        to.body["from_turn"] = json!(from.env.id);
        to
    };
    let (first, second) = (idle(2, "claude", MAIN), idle(3, "claude", MAIN));
    let next = named(&first, second);
    assert!(chain(&[writer(), first.clone(), next.clone()]).is_ok());
    assert_eq!(chain(&[writer(), next]).unwrap_err(), MAIN);
    // It names the writer, which ended elsewhere, or the writer names it.
    let after = named(&writer(), first.clone());
    assert_eq!(chain(&[writer(), after]).unwrap_err(), MAIN);
    let before = named(&first, writer());
    assert_eq!(chain(&[before, first]).unwrap_err(), BASE);
}

#[test]
fn a_carried_task_whose_first_turn_wrote_nothing_keeps_the_carried_authors() {
    let mut first = evt!("bridge/evt.bridge.turn.v2.examples/ok/started", 1);
    let mut end = writer();
    end.place.seq = 2;
    for m in [&mut first, &mut end] {
        m.body["family"] = json!("claude");
        m.body["start_head"] = json!(MAIN);
    }
    first.body["carried"] = json!(MAIN);
    first.body["wrote"] = json!(["earlier"]);
    end.body["end_head"] = json!(MAIN);
    let events = [first, end, turn(3, "gpt", BASE, HEAD)];
    let on = |mains: &[&str]| Writers::chain(&target(), &events, |h| mains.contains(&h));
    let all = families(["claude", "earlier", "gpt"]);
    assert_eq!(on(&[BASE, MAIN]).unwrap().families, all);
    assert_eq!(on(&[BASE]).unwrap_err(), MAIN);
    assert_eq!(on(&[MAIN]).unwrap_err(), BASE);
}

#[test]
fn a_review_by_the_family_of_a_turn_that_wrote_nothing_does_not_count() {
    let doc = policy(1, DEC14);
    for (family, holds) in [("claude", true), ("gemini", false)] {
        let events = [writer(), idle(2, family, OLD), review(3, false, MAIN)];
        let facts = Checked::check(
            target(),
            &[],
            &events,
            |h| [BASE, OLD].contains(&h),
            |_| MainFact::NotCarried("global path".into()),
            |_, _| false,
        )
        .unwrap();
        let result = judge(Ok(&doc), &facts.change, &facts.receipts);
        assert_eq!(result.holds(), holds, "{result}");
    }
}
