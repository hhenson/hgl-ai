//! The author's next head after small findings (hgl-ai#9094), up to what Git proves of it.
use super::*;
use crate::evidence::mended::{Steps, answered, candidates};
use crate::journal::Asked;
use crate::review_judge::judge_with;

const NEXT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const RULE: &str = "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"s\"\n\
    proof = [\"bridge\"]\nmain = \"any\"\nafter_findings = true\n";

fn at(mut m: Message, seq: u64, head: &str) -> Message {
    m.place.seq = seq;
    m.env.id = format!("{}-{seq}", m.env.id);
    let about = m.env.about.as_mut().unwrap();
    about.repo = Some("demo".into());
    about.issue = Some(12);
    about.pr = Some(40);
    about.head = Some(head.into());
    m
}

fn finding(seq: u64, worst: Option<&str>) -> Message {
    let mut m = review(seq, false, MAIN);
    m.body["verdict"] = json!("findings");
    if let Some(worst) = worst {
        m.body["worst"] = json!(worst);
    }
    m
}

/// A review at 6 of the first head, and the author's push of the next at 8.
fn events(found: Message) -> Vec<Message> {
    let opened = |seq, head, push| {
        let mut m = at(
            evt!("forge/evt.forge.pr.v1.examples/ok/opened-with-files", 3),
            seq,
            head,
        );
        m.body["kind"] = json!("pull-request-synchronized");
        m.body["push"] = json!(push);
        m
    };
    let read = |seq, head| at(evt!("forge/evt.forge.pr.v1.examples/ok/read", 4), seq, head);
    let mut mend = writer();
    mend.place.seq = 7;
    mend.env.id = "mend".into();
    mend.body["id"] = json!("20261219T090000Z-host-a-impl-demo-12-2-1");
    mend.body["start_head"] = json!(HEAD);
    mend.body["end_head"] = json!(NEXT);
    let mut first = writer();
    first.place.seq = 5;
    vec![
        opened(3, HEAD, 71),
        read(4, HEAD),
        first,
        found,
        mend,
        opened(8, NEXT, 72),
        read(9, NEXT),
    ]
}

fn asked() -> Asked {
    Asked {
        receiver: "e".repeat(32),
        visit: "d".repeat(64),
        facts: "f".repeat(64),
        issues: vec![12],
        after: 7,
        began: 8,
        moved: None,
        trail: vec![(HEAD.into(), 4), (NEXT.into(), 7)],
    }
}

/// The review line at the next head, where Git proves the steps.
fn judged(list: &str, risk: &str, events: &[Message], asked: &Asked) -> Judgement {
    let t = Target {
        head: NEXT,
        ..target()
    };
    let doc = policy(1, &format!("{list}\n{RULE}"));
    let mut facts = Checked::check(
        t,
        &names(&["complexity:simple", risk]),
        events,
        |s| s == BASE,
        |_| MainFact::Disjoint,
        |_, _| false,
    )
    .unwrap();
    let events: Vec<_> = events.iter().collect();
    let none = BTreeMap::new();
    let chain = Writers::trace(&t, &events, &none).unwrap();
    let steps = Steps {
        author: chain.author(),
        merges: &none,
    };
    let writers = Writers::from_originals(&t, &events, |s| s == BASE).unwrap();
    let limits = Limits::default();
    let rule = judge_with(Ok(&doc), &facts.change, &[], &limits);
    if let Some(path) = steps.to_review(t, &events)
        && let Some(found) = answered(t, &path, &events, &writers, |_, _| false, asked)
    {
        let all = candidates(&path, found, &writers, Ok(&doc), &rule, None, &facts);
        facts.receipts.extend(all.into_iter().map(|(r, _)| r));
    }
    judge_with(Ok(&doc), &facts.change, &facts.receipts, &limits)
}

#[test]
fn only_small_findings_need_no_second_review_once_mended() {
    let ordinary = "risk:ordinary";
    for (list, risk, worst, holds) in [
        ("", ordinary, Some("P2"), true),
        ("", ordinary, Some("P3"), true),
        ("", ordinary, Some("P1"), false),
        ("", ordinary, None, false),
        ("repeat_after = [\"P2\"]", ordinary, Some("P2"), false),
        ("repeat_after = []", ordinary, Some("P1"), true),
        ("repeat_after = []", ordinary, None, true),
        ("repeat_after = []", "risk:sensitive", Some("P3"), false),
        ("repeat_after = []", "ready", Some("P3"), false),
    ] {
        let j = judged(list, risk, &events(finding(6, worst)), &asked());
        assert_eq!(j.holds(), holds, "{list} {risk} {worst:?}: {j}");
        assert_eq!(j.mended(), holds.then_some(HEAD));
        assert!(holds || j.to_string().contains("s missing"), "{j}");
    }
}

#[test]
fn a_head_that_changed_for_another_reason_is_read_again() {
    let judged = |events: &[Message], asked: &Asked| judged("", "risk:ordinary", events, asked);
    let small = || events(finding(6, Some("P2")));
    assert!(judged(&small(), &asked()).holds());
    // A clean review asked for no change.
    assert!(!judged(&events(review(6, false, MAIN)), &asked()).holds());
    // Another seat of the task wrote the commit.
    let mut other = small();
    other[4].body["seat"] = json!({"kind":"topic","name":"operations","repo":"demo","issue":12});
    other[4].body["role"] = json!("controller");
    assert!(!judged(&other, &asked()).holds());
    // The finding came after the push.
    let mut late = small();
    let mut found = late.remove(3);
    found.place.seq = 10;
    late.push(found);
    assert!(!judged(&late, &asked()).holds());
    // The receiver saw another head between the two, or never the first.
    for trail in [
        vec![(HEAD.into(), 4), ("c".repeat(40), 6), (NEXT.into(), 7)],
        vec![(NEXT.into(), 7)],
    ] {
        assert!(!judged(&small(), &Asked { trail, ..asked() }).holds());
    }
    // A finding at the new head waits for its own answer.
    let mut again = small();
    let mut found = at(finding(10, Some("P3")), 10, NEXT);
    found.body["head"] = json!(NEXT);
    again.push(found);
    assert!(!judged(&again, &asked()).holds());
}

/// A receipt that the bridge does not confirm cannot call its findings small.
#[test]
fn an_unconfirmed_receipt_counts_as_p1() {
    let mut found = finding(6, Some("P3"));
    found.env.model = Some("other".into());
    let facts = check(&[writer(), found], true);
    assert_eq!(facts.receipts[0].worst, Worst::P1);
    let facts = check(&[writer(), finding(6, Some("P3"))], true);
    assert_eq!(facts.receipts[0].worst, Worst::P3);
}

/// Another change can have a review at a head that this one passed through.
#[test]
fn the_walk_stops_only_at_a_review_of_this_change() {
    let last = "c".repeat(40);
    let t = Target {
        head: &last,
        ..target()
    };
    let author = BTreeMap::from([(&*last, NEXT), (NEXT, HEAD)]);
    let none = BTreeMap::new();
    let steps = Steps {
        author: &author,
        merges: &none,
    };
    let mut between = at(finding(7, Some("P2")), 7, NEXT);
    between.body["head"] = json!(NEXT);
    let first = finding(6, Some("P2"));
    let path = |between: &Message| steps.to_review(t, &[&first, between]);
    assert_eq!(path(&between), Some(vec![&*last, NEXT]));
    between.body["pr"] = json!(41);
    between.env.about.as_mut().unwrap().pr = Some(41);
    assert_eq!(path(&between), Some(vec![&*last, NEXT, HEAD]));
}
