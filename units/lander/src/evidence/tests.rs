use super::*;
use crate::review_judge::{Limits, Outcome, judge};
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
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../contracts/",
                $path,
                ".json"
            )),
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

/// The operator's applied decision that sets aside the writer line with this tip.
fn aside(seq: u64, id: &str, tip: &str) -> Message {
    let mut m = writer();
    m.place.seq = seq;
    m.env.id = id.into();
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

mod deputy;
mod detached;
mod mended;
mod objection;
mod refused;
mod replay;
mod revocation;
mod stationary;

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
    m.env.account = Some("review-a".into());
    m.env.model = Some(m.body["model"].as_str().unwrap().into());
    m.body["verdict"] = json!("clean");
    m.body["main"] = json!(main);
    m.body["receipt_checkout"]["main"] = json!(main);
    m.body["receipt_checkout"]["request"] = json!(seq);
    m.body.as_object_mut().unwrap().remove("findings");
    m
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|&n| n.into()).collect()
}

fn check(events: &[Message], disjoint: bool) -> Checked<'static> {
    check_as(&[], events, disjoint)
}

fn check_as(labels: &[&str], events: &[Message], disjoint: bool) -> Checked<'static> {
    Checked::check(
        target(),
        &names(labels),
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
fn a_receiver_move_excludes_its_whole_second_and_keeps_other_bounds() {
    use hgl_ai_kit::Time;

    let moved = Time::from_timestamp(5, 0).unwrap();
    let mut same = review(3, false, MAIN);
    same.place = same
        .place
        .with_accepted_at(Time::from_timestamp(5, 999_999_999).unwrap());
    let mut later = review(4, false, MAIN);
    later.place = later
        .place
        .with_accepted_at(Time::from_timestamp(6, 0).unwrap());
    let mut build = later.clone();
    build.env.kind = "evt.builder.built".into();
    build.env.id = "legacy-build".into();
    build.place = Place::new("EVT", 5);
    let accepts = |m, push, bound| {
        let cutoff = VisitCutoff::for_visit(push, 5, false, bound);
        in_visit(m, cutoff.after(), cutoff.moved())
    };
    assert!(!accepts(&same, 0, Some((moved, 0))));
    assert!(!accepts(&build, 0, Some((moved, 0))));
    assert!(!accepts(&later, 4, Some((moved, 0))));
    assert!(!accepts(&later, 0, Some((moved, 4))));
    assert!(!accepts(&later, 0, None));

    let events = [writer(), same, later, build];
    let originals = originals(&events).unwrap();
    let cutoff = VisitCutoff::for_visit(0, 5, false, Some((moved, 0)));
    assert!(!crate::journal::current_visit(
        &events[3],
        &originals,
        cutoff.after(),
        cutoff.moved(),
    ));
    let found = reviews(target(), &originals, &Writers::default(), cutoff, |_, _| {
        false
    })
    .unwrap();
    let accepted: Vec<_> = found.eligible.iter().map(Review::seq).collect();
    assert_eq!(accepted, [4]);
}

#[test]
fn status_identifies_the_clean_review_before_the_visit_cutoff() {
    let doc = policy(
        23025,
        r#"
[[rule]]
id = "first-landing"
[[rule.path]]
id = "one"
[[rule.path.stage]]
id = "review"
proof = ["bridge"]
main = "any"
reviewer = { model = ["gpt-6.3-astra", "gpt-6.2-sol", "gemini-4-neon"] }
seat_not_in = ["contributors"]
writer_family_counts = true
after_findings = true
"#,
    );
    let events = [writer(), review(744_694, false, BASE)];
    let originals = originals(&events).unwrap();
    let on_main = |s: &str| s == BASE;
    let check = |t, after| {
        let writers = Writers::from_originals(&t, &originals, on_main).unwrap();
        let reviews = reviews(t, &originals, &writers, after, |_, _| false).unwrap();
        Checked::from_originals(t, &[], writers, reviews, on_main, |_| {
            MainFact::NotCarried("main changed a reviewed path".into())
        })
    };
    // The receipt counts when the landing is requested. Main advances
    // afterward, and the same receipt still counts until the cutoff is applied.
    let before = check(
        Target {
            main: BASE,
            ..target()
        },
        VisitCutoff::ForgePush(0),
    );
    assert!(judge(Ok(&doc), &before.change, &before.receipts).holds());
    let moved = check(target(), VisitCutoff::ForgePush(0));
    assert!(judge(Ok(&doc), &moved.change, &moved.receipts).holds());

    let after = check(
        target(),
        VisitCutoff::Receiver {
            after: 745_129,
            first: true,
        },
    );
    let judged = judge(Ok(&doc), &after.change, &after.receipts);
    let mut standing = crate::standing::Standing::default();
    standing.take(1, Ok(()));
    standing.take(
        2,
        after.require_review(Ok(&doc), judged, &Limits::default()),
    );
    let ask = crate::queue::LandAsk {
        repo: "demo".into(),
        pr: 40,
        issue: Some(12),
        head: HEAD.into(),
        asked_at: hgl_ai_kit::Time::UNIX_EPOCH,
        request: "land-review".into(),
        revision: 1,
        under_way: false,
    };
    let status = standing.status(&ask, Some(MAIN), &[], (1, 1));
    let reason = "worker.review.demo.12 seq 744694: from before the branch's present visit, \
                  which counts after EVT 745129 (first receiver observation, \
                  no push bound to this visit)";
    for line in [&status["summary"], &status["lines"][1]["record"]] {
        assert!(line.as_str().unwrap().contains(reason), "{line}");
    }
    assert!(crate::schema::accepts("evt.lander.status.v1", &status));
}

#[test]
fn each_original_survives_replay() {
    let mut a = review(41, false, MAIN);
    a.body["receipt_effort"] = json!("high");
    let b = review(53, true, MAIN);
    let checked = check(&[writer(), b, a.clone(), a], true);
    assert_eq!(checked.receipts.len(), 2);
    assert_eq!(checked.receipts[0].effort, Fact::Known("high".into()));
}

#[test]
fn stamp_and_revocation_are_not_replaced_by_body_claims() {
    let r = review(41, false, MAIN);
    let revoked = Checked::check(
        target(),
        &[],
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
fn unchanged_writer_still_excludes_its_family_across_bindings_and_replay() {
    let mut gemini = writer();
    gemini.body["family"] = json!("gemini");
    gemini.body["model"] = json!("gemini-4-neon");
    gemini.body["runtime"] = json!("agy");
    gemini.body["account"] = json!("gemini-a");
    gemini.body["end_head"] = json!(BASE);
    let mut claude = evt!("bridge/evt.bridge.turn.v2.examples/ok/ended", 2);
    claude.env.id = "next-writer".into();
    claude.body["id"] = json!("20261219T090000Z-host-a-impl-demo-12-2-1");
    claude.body["binding"] = json!(2);
    let mut receipt = review(3, false, MAIN);
    let doc = policy(1, DEC14);
    for independent in [false, true] {
        if independent {
            receipt.body["family"] = json!("gpt");
            receipt.body["model"] = json!("gpt-5-sol");
            receipt.env.model = Some("gpt-5-sol".into());
        }
        let mut events = vec![gemini.clone(), claude.clone(), receipt.clone()];
        let direct = check(&events, false);
        let mut replay = gemini.clone();
        replay.place.seq = 4;
        replay.env.sender = "bridge.host-b".into();
        events.push(replay);
        events.reverse();
        let replayed = check(&events, false);
        assert_eq!(direct.change, replayed.change);
        for facts in [direct, replayed] {
            let result = judge(Ok(&doc), &facts.change, &facts.receipts);
            assert_eq!(result.holds(), independent, "{result}");
            if !independent {
                assert!(
                    result
                        .to_string()
                        .contains("writer families [claude, gemini]"),
                    "{result}"
                );
            }
            assert_eq!(
                facts.change.authors,
                Fact::Known(vec!["claude".into(), "gemini".into()])
            );
        }
    }
    assert!(Writers::chain(&target(), &[gemini.clone()], |s| s == BASE).is_err());
    for field in [
        "task",
        "start_head",
        "end_head",
        "family",
        "binding",
        "forge_has",
    ] {
        let mut broken = gemini.clone();
        broken.body.as_object_mut().unwrap().remove(field);
        assert!(
            Writers::chain(&target(), &[broken, claude.clone()], |s| s == BASE).is_err(),
            "{field}"
        );
    }
    let mut detached = gemini.clone();
    detached.body["start_head"] = json!(MAIN);
    detached.body["end_head"] = json!(MAIN);
    assert_eq!(
        Writers::chain(&target(), &[detached, claude.clone()], |s| s == BASE).unwrap_err(),
        MAIN
    );
    gemini.body["can_write"] = json!(false);
    assert_eq!(
        check(&[gemini, claude], false).change.authors,
        Fact::Known(vec!["claude".into()])
    );
}

#[test]
fn stationary_owed_turn_needs_both_originals_and_keeps_its_author() {
    let mut failed = evt!(
        "bridge/evt.bridge.turn.v2.examples/ok/failed-round-end-owed",
        2
    );
    let mut done = evt!("bridge/evt.bridge.turn.v2.examples/ok/round-end-done", 3);
    failed.body["end_head"] = json!(HEAD);
    done.body["end_head"] = json!(HEAD);
    let chain = |events: &[Message]| Writers::chain(&target(), events, |s| s == BASE);
    assert!(chain(&[writer(), failed.clone()]).is_err());
    assert!(chain(&[writer(), done.clone()]).is_err());
    let mut replay = done.clone();
    replay.place.seq = 4;
    replay.env.sender = "bridge.host-b".into();
    assert_eq!(
        chain(&[replay, done.clone(), failed.clone(), writer()])
            .unwrap()
            .families,
        BTreeSet::from(["claude".into(), "gpt".into()])
    );
    done.body["host"] = json!("host-b");
    assert!(chain(&[writer(), failed, done]).is_err());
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
    let mut first = evt!("bridge/evt.bridge.turn.v2.examples/ok/started", 3);
    first.body["family"] = json!("gpt");
    let mut later = first.clone();
    later.place.seq = 4;
    later.env.id = "later".into();
    later.body["carried"] = json!(BASE);
    later.body["wrote"] = json!(["other"]);
    let chain = |events: &[Message]| Writers::chain(&target(), events, |_| false);
    assert_eq!(
        chain(&[first.clone(), later.clone(), writer()]).unwrap_err(),
        BASE
    );
    first.body["carried"] = json!(BASE);
    first.body["wrote"] = json!(["earlier"]);
    assert!(chain(&[first.clone(), later, writer()]).is_err());
    assert_eq!(
        chain(&[first, writer()]).unwrap().families,
        BTreeSet::from(["earlier".into(), "gpt".into()])
    );
}

fn pin_writer() -> Message {
    let mut pin = writer();
    pin.body["family"] = json!(null);
    pin.body["seat"]["role"] = json!("pin");
    pin.body["role"] = json!("pin-updater");
    for key in ["model", "account", "runtime"] {
        pin.body.as_object_mut().unwrap().remove(key);
    }
    pin
}

#[test]
fn zero_checkout_main_denies_credit_but_keeps_a_finding() {
    let zero = "0".repeat(40);
    for main in [BASE, &zero] {
        let facts = check(&[pin_writer(), review(41, false, main)], false);
        for text in [DEC14, DEC19] {
            let j = judge(Ok(&policy(1, text)), &facts.change, &facts.receipts);
            assert_eq!(j.holds(), main == BASE, "{j}");
        }
    }
    let mut finding = review(53, false, &zero);
    finding.body["verdict"] = json!("findings");
    finding.body["findings"] = json!([{"rule":"PC-10"}]);
    let facts = check(&[pin_writer(), review(41, false, MAIN), finding], false);
    assert_eq!(facts.change.last_finding, Fact::Known(Some(53)));
    assert!(matches!(facts.receipts[1].proof, ProofFact::Refused(_)));
}

#[test]
fn a_pin_worker_wrote_without_a_model() {
    let mut pin = pin_writer();
    let facts = check(&[pin.clone(), review(41, false, MAIN)], true);
    assert_eq!(facts.change.authors, Fact::Known(vec![]));
    for text in [DEC14, DEC19] {
        let j = judge(Ok(&policy(1, text)), &facts.change, &facts.receipts);
        assert!(
            matches!(j.outcome, Outcome::Holds{ref rule,..} if rule=="other-family"),
            "{j}"
        );
    }
    for contradict in [
        |m: &mut Message| m.body["model"] = json!("gemini-4-neon"),
        |m: &mut Message| m.body["account"] = json!("gemini-a"),
        |m: &mut Message| m.body["family"] = json!("gemini"),
        |m: &mut Message| {
            m.env.model = Some("gemini-4-neon".into());
            m.env.account = Some("gemini-a".into());
        },
    ] {
        let mut bad = pin.clone();
        contradict(&mut bad);
        assert_eq!(
            Writers::chain(&target(), &[bad], |s| s == BASE).unwrap_err(),
            HEAD
        );
    }
    let mut done = evt!("bridge/evt.bridge.turn.v2.examples/ok/round-end-done", 2);
    pin.body["forge_has"] = json!(false);
    for key in ["id", "seat", "family", "end_head"] {
        done.body[key] = pin.body[key].clone();
    }
    done.body["from_turn"] = json!(pin.env.id);
    let chain = |done| Writers::chain(&target(), &[pin.clone(), done], |s| s == BASE);
    assert!(chain(done.clone()).unwrap().families.is_empty());
    done.body["account"] = json!("gemini-a");
    assert_eq!(chain(done).unwrap_err(), HEAD);
    assert!(Writers::chain(&target(), &[], |s| s == BASE).is_err());
}

#[test]
fn replay_retains_original_before_findings_and_revocation() {
    let w = writer();
    let mut duplicate = w.clone();
    duplicate.place.seq = 2;
    let first = review(4, false, MAIN);
    let mut finding = review(5, false, MAIN);
    finding.body["verdict"] = json!("findings");
    let mut replay = first.clone();
    replay.place.seq = 6;
    let mut events = vec![replay, duplicate, finding, first, w, review(7, true, MAIN)];
    let checked = check(&events, true);
    assert_eq!(
        checked.receipts.iter().map(|r| r.seq).collect::<Vec<_>>(),
        [4, 5, 7]
    );
    assert!(!judge(Ok(&policy(1, DEC19)), &checked.change, &checked.receipts).holds());
    let revoked = Checked::check(
        target(),
        &[],
        &events,
        |s| s == BASE,
        |_| unreachable!(),
        |_, seq| seq <= 4,
    )
    .unwrap();
    assert_eq!(revoked.receipts[0].seq, 5);
    assert_eq!(revoked.receipts.len(), 2);
    events[0].body["evidence"] = json!("changed");
    assert!(
        Checked::check(
            target(),
            &[],
            &events,
            |s| s == BASE,
            |_| unreachable!(),
            |_, _| false
        )
        .is_err()
    );
    events.remove(0);
    events[0].body["family"] = json!("changed");
    assert!(Writers::chain(&target(), &events, |s| s == BASE).is_err());
}

#[test]
fn only_eligible_originals_supply_review_and_signoff_bases() {
    let mut first = review(1, false, MAIN);
    first.body["review_base"] = json!(BASE);
    let mut replay = first.clone();
    replay.place.seq = 5;
    let mut signoff = evt!("roles/evt.roles.signoff.v2.examples/ok/v3-architect", 2);
    signoff.env.about.as_mut().unwrap().head = Some(HEAD.into());
    signoff.env.seat = Some("architect".into());
    signoff.body["head"] = json!(HEAD);
    signoff.body["review_base"] = json!(BASE);
    let mut wrong_target = review(3, false, MAIN);
    wrong_target.body["pr"] = json!(41);
    wrong_target.body["review_base"] = json!(HEAD);
    let mut unstamped = review(4, false, MAIN);
    unstamped.env.seat_parts = None;
    unstamped.body["review_base"] = json!(HEAD);
    let mut zero = review(6, false, MAIN);
    zero.body["review_base"] = json!("0".repeat(40));
    let events = [replay, wrong_target, unstamped, signoff, first, zero];
    let originals = complete_originals(&events, &[]).unwrap();
    for (cutoff, expected) in [(0, vec![1, 2]), (1, vec![2]), (2, vec![])] {
        let eligible = reviews(
            target(),
            &originals,
            &Writers::default(),
            VisitCutoff::ForgePush(0),
            |_, seq| seq <= cutoff,
        )
        .unwrap();
        let bases: Vec<_> = eligible
            .eligible
            .iter()
            .filter_map(|r| r.base().map(|_| r.event.place.seq))
            .collect();
        assert_eq!(bases, expected);
    }
}

/// The forge's document alone names the class and the risk (#3274).
#[test]
fn a_label_event_gives_no_class_and_no_risk() {
    let mut event = evt!("forge/evt.forge.issue.v1.examples/ok/labelled", 20);
    event.env.about.as_mut().unwrap().repo = Some("demo".into());
    event.body["number"] = json!(12);
    let events = [writer(), event];
    let c = check(&events, true).change;
    assert!(matches!(c.class, Fact::Unknown(_)));
    assert!(matches!(c.risk, Fact::Unknown(_)));
    let c = check_as(&["complexity:simple", "tooling", "risk:low"], &events, true).change;
    assert_eq!(c.class, Fact::Known("simple".into()));
    assert_eq!(c.risk, Fact::Known("low".into()));
}

#[test]
fn a_topic_writes_as_its_control_seat_only_on_its_binding_and_task() {
    let mut topic = writer();
    topic.body["seat"] = json!({"kind":"topic","name":"architect","repo":"demo","issue":12});
    topic.body["role"] = json!("architect");
    let mut signoff = evt!("roles/evt.roles.signoff.v2.examples/ok/v3-architect", 5);
    signoff.env.about.as_mut().unwrap().head = Some(HEAD.into());
    signoff.body["head"] = json!(HEAD);
    signoff.env.seat = Some("architect".into());
    assert_eq!(
        check(&[writer(), signoff.clone()], true).change.signers,
        Fact::Known(vec!["claude".into()])
    );
    assert_eq!(
        check(&[topic.clone(), signoff.clone()], true)
            .change
            .signers,
        Fact::Known(vec![])
    );
    let mut unchanged = topic.clone();
    unchanged.env.id = "unchanged-topic".into();
    unchanged.place.seq = 2;
    unchanged.body["id"] = json!("20261219T090000Z-host-a-architect-1-1");
    unchanged.body["start_head"] = json!(HEAD);
    signoff.body["review_base"] = json!(MAIN);
    let mut replay = signoff.clone();
    replay.place.seq = 6;
    let checked = Checked::check(
        target(),
        &[],
        &[replay, unchanged, signoff, writer()],
        |s| {
            assert_ne!(s, MAIN, "self-signoff requested ancestry");
            s == BASE
        },
        |_| unreachable!(),
        |_, _| false,
    )
    .unwrap();
    assert_eq!(checked.change.signers, Fact::Known(vec![]));
    assert_eq!(checked.change.contributors.known().unwrap().len(), 2);
    topic.body["role"] = json!("designer");
    topic.body["seat"]["name"] = json!("designer");
    assert!(Writers::chain(&target(), &[topic.clone()], |s| s == BASE).is_ok());
    for key in ["repo", "issue"] {
        let mut wrong = topic.clone();
        wrong.body["seat"][key] = json!(33);
        assert!(Writers::chain(&target(), &[wrong], |s| s == BASE).is_err());
    }
    topic.body.as_object_mut().unwrap().remove("binding");
    assert!(Writers::chain(&target(), &[topic.clone()], |s| s == BASE).is_err());
    topic.body["seat"] = json!({"kind":"control","name":"designer"});
    assert!(Writers::chain(&target(), &[topic], |s| s == BASE).is_err());
}

#[test]
fn neon_requires_binding_and_checkout() {
    for change in [
        |m: &mut Message| {
            m.env.account = None;
            m.env.model = None;
        },
        |m: &mut Message| m.env.model = Some("different".into()),
        |m: &mut Message| {
            m.body.as_object_mut().unwrap().remove("receipt_checkout");
        },
        |m: &mut Message| m.body["receipt_checkout"]["request"] = json!(0),
    ] {
        let mut m = review(4, false, MAIN);
        change(&mut m);
        let facts = check(&[writer(), m], true);
        assert!(!judge(Ok(&policy(1, DEC14)), &facts.change, &facts.receipts).holds());
    }
}

#[test]
fn carried_head_needs_known_writers_even_after_another_family_writes() {
    let mut start = evt!("bridge/evt.bridge.turn.v2.examples/ok/started", 1);
    start.body["carried"] = json!(BASE);
    let end = evt!("bridge/evt.bridge.turn.v2.examples/ok/ended", 2);
    let facts = |start, base_on_main| {
        Checked::check(
            target(),
            &[],
            &[start, end.clone(), review(4, false, MAIN)],
            |h| base_on_main && h == BASE,
            |_| unreachable!(),
            |_, _| false,
        )
    };
    for base_on_main in [true, false] {
        start.body["wrote"] = json!([]);
        assert_eq!(
            facts(start.clone(), base_on_main).err().as_deref(),
            Some(BASE)
        );
        start.body["wrote"] = json!(["gemini"]);
        let c = facts(start.clone(), base_on_main).unwrap();
        assert_eq!(
            c.change.authors,
            Fact::Known(vec!["claude".into(), "gemini".into()])
        );
        for fixture in [DEC14, DEC19] {
            assert!(!judge(Ok(&policy(1, fixture)), &c.change, &c.receipts).holds());
        }
    }
}

#[test]
fn only_identical_decided_turns_can_change_publishing_bridge() {
    let w = writer();
    let mut other = w.clone();
    other.place.seq = 9;
    other.env.sender = "bridge.host-b".into();
    let events = [other.clone(), w.clone()];
    assert_eq!(originals(&events).unwrap(), vec![&w]);
    assert_eq!(
        check(&events, true).change.authors,
        Fact::Known(vec!["gpt".into()])
    );
    for change in [
        |m: &mut Message| m.body["family"] = json!("changed"),
        |m: &mut Message| m.env.about.as_mut().unwrap().issue = Some(42),
        |m: &mut Message| m.env.sender = "coordinator".into(),
    ] {
        let mut bad = other.clone();
        change(&mut bad);
        assert!(originals(&[w.clone(), bad]).is_err());
    }
    for m in [
        review(4, false, MAIN),
        evt!("bridge/evt.bridge.turn.v2.examples/ok/started", 1),
    ] {
        let mut copy = m.clone();
        copy.place.seq = 10;
        copy.env.sender = "bridge.host-b".into();
        assert!(originals(&[m, copy]).is_err());
    }
}

#[test]
fn malformed_turn_evidence_reports_the_head_it_would_have_proved() {
    let mut start = evt!("bridge/evt.bridge.turn.v2.examples/ok/started", 1);
    start.body["carried"] = json!(BASE);
    start.body["wrote"] = json!(["gpt"]);
    let end = evt!("bridge/evt.bridge.turn.v2.examples/ok/ended", 2);
    let failed = evt!(
        "bridge/evt.bridge.turn.v2.examples/ok/failed-round-end-owed",
        3
    );
    let done = evt!("bridge/evt.bridge.turn.v2.examples/ok/round-end-done", 4);
    let tip = done.body["end_head"].as_str().unwrap().to_owned();
    let t = Target {
        head: &tip,
        ..target()
    };
    let events = [start, end, failed, done];
    let chain = |events: &[Message]| Writers::chain(&t, events, |_| false);
    chain(&events).unwrap();
    for (i, head) in [BASE, HEAD, &tip, &tip].into_iter().enumerate() {
        for key in ["host", "id"] {
            let mut broken = events.clone();
            if key == "host" {
                broken[i].body.as_object_mut().unwrap().remove(key);
            } else {
                broken[i].body[key] = json!("oops");
            }
            assert_eq!(chain(&broken).unwrap_err(), head, "{i} {key}");
        }
    }
}

fn sol_or_astra(seq: u64, final_stage: bool, family: &str) -> Message {
    let mut m = review(seq, final_stage, MAIN);
    let model = if final_stage {
        "gpt-6.3-astra"
    } else {
        "gpt-6.2-sol"
    };
    m.env.model = Some(model.into());
    m.env.account = Some(if final_stage { "review-b" } else { "review-a" }.into());
    m.body["model"] = json!(model);
    m.body["family"] = json!(family);
    m.body["receipt_identity"] = json!(["reviewer", family, model]);
    m
}

#[test]
fn writer_family_cannot_fill_either_december_stage_on_replay() {
    let doc = policy(1, DEC14);
    let labels = ["complexity:complex", "risk:ordinary"];
    // The positive cases use independent fixture families for these model selectors.
    for (first, last, missing) in [
        ("gpt", "gpt", Some("first")),
        ("gpt", "test-final", Some("first")),
        ("test-first", "gpt", Some("final")),
        ("test-first", "test-final", None),
    ] {
        let sol = sol_or_astra(41, false, first);
        let astra = sol_or_astra(53, true, last);
        let mut replay = sol.clone();
        replay.place.seq = 60;
        let facts = check_as(&labels, &[replay, astra, sol, writer()], false);
        assert_eq!(facts.change.class, Fact::Known("complex".into()));
        assert_eq!(facts.change.risk, Fact::Known("ordinary".into()));
        assert_eq!(facts.receipts.len(), 2);
        for (r, seq, seat) in [
            (&facts.receipts[0], 41, "worker.review.demo.12"),
            (&facts.receipts[1], 53, "worker.review-final.demo.12"),
        ] {
            assert_eq!((r.seq, r.seat.as_str()), (seq, seat));
            assert_eq!(r.effort, Fact::Known("high".into()));
            assert!(matches!(r.runtime, Fact::Unknown(_)));
            // The facts state the true family and refuse none.
            assert!(matches!(r.proof, ProofFact::Proven { .. }));
        }
        let j = judge(Ok(&doc), &facts.change, &facts.receipts);
        if let Some(expected) = missing {
            assert!(
                matches!(&j.outcome, Outcome::Stage { stage, .. } if stage == expected),
                "{j}"
            );
            assert!(j.to_string().contains("writer families [gpt]"), "{j}");
        } else {
            assert!(
                matches!(&j.outcome, Outcome::Holds { path, .. } if path == "sol-then-astra"),
                "{j}"
            );
        }
    }
}

#[test]
fn writer_conflict_projects_the_full_family_list_only_for_a_missing_review() {
    let mut status: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../contracts/lander/evt.lander.status.v1.examples/ok/review-missing-families-wrote.json"
    )).unwrap();
    let mut start = evt!("bridge/evt.bridge.turn.v2.examples/ok/started", 1);
    start.body["carried"] = json!(BASE);
    start.body["wrote"] = json!(["claude"]);
    start.body["family"] = json!("gpt");
    let mut end = writer();
    end.place.seq = 2;
    let mut events = vec![start, end, sol_or_astra(41, false, "gpt")];
    let assess = |events: &[Message]| {
        let facts = Checked::check(
            target(),
            &[],
            events,
            |_| false,
            |_| unreachable!(),
            |_, _| false,
        )
        .unwrap();
        let doc = policy(1, DEC14);
        let judged = judge(Ok(&doc), &facts.change, &facts.receipts);
        facts.require_review(Ok(&doc), judged, &Limits::default())
    };
    let error = assess(&events).unwrap_err();
    let conflict = error.downcast_ref::<WriterConflict>().unwrap();
    assert_eq!(json!(conflict), status["body"]["review"]);
    status["body"]["review"] = json!(conflict);
    status["body"]["lines"][1]["record"] = json!(conflict.to_string());
    assert!(crate::schema::accepts(
        "evt.lander.status.v1",
        &status["body"]
    ));

    events.push(review(53, false, MAIN));
    assert!(assess(&events).unwrap().holds());
    events.pop();
    events[2].env.account = None;
    assert!(
        assess(&events)
            .unwrap_err()
            .downcast_ref::<WriterConflict>()
            .is_none()
    );
}

#[test]
fn only_the_authenticated_original_proves_its_effort() {
    let sol = sol_or_astra(41, false, "test-first");
    let mut astra = sol_or_astra(53, true, "test-final");
    astra.body.as_object_mut().unwrap().remove("receipt_effort");
    let mut wrong = sol_or_astra(54, true, "test-final");
    wrong.env.model = Some("another-model".into());
    let facts = check(&[wrong, astra, sol, writer()], false);
    assert_eq!(facts.receipts[0].effort, Fact::Known("high".into()));
    assert!(matches!(facts.receipts[1].effort, Fact::Unknown(_)));
    assert!(matches!(facts.receipts[2].effort, Fact::Unknown(_)));
    let j = judge(Ok(&policy(1, DEC14)), &facts.change, &facts.receipts);
    assert!(
        matches!(&j.outcome, Outcome::Stage { stage, .. } if stage == "final"),
        "{j}"
    );
}

#[test]
fn a_writer_family_delta_does_not_count_as_a_standard_review() {
    let labels = names(&["complexity:standard", "risk:ordinary"]);
    let mut sol = sol_or_astra(41, false, "gpt");
    for base in [None, Some(BASE), Some(MAIN)] {
        if let Some(base) = base {
            sol.body["review_base"] = json!(base);
        }
        let facts = Checked::check(
            target(),
            &labels,
            &[writer(), sol.clone()],
            |s| s == BASE,
            |_| unreachable!(),
            |_, _| false,
        )
        .unwrap();
        let j = judge(Ok(&policy(1, DEC14)), &facts.change, &facts.receipts);
        assert!(
            matches!(&j.outcome, Outcome::Stage { rule, stage, .. } if rule == "gpt-only" && stage == "first"),
            "{j}"
        );
        assert!(j.to_string().contains("writer families [gpt]"), "{j}");
    }
}

/// #3476: the policy alone decides what a review by a family that wrote is worth.
#[test]
fn the_policy_says_whether_a_writer_family_review_counts_and_answers_a_finding() {
    let text = |counts: &str| {
        format!(
            "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"s\"\n\
             proof = [\"bridge\"]\nmain = \"current\"\n{counts}"
        )
    };
    let mut finding = sol_or_astra(41, false, "test-first");
    finding.body["verdict"] = json!("findings");
    finding.body["findings"] = json!([{"rule":"PC-10"}]);
    let events = [writer(), finding, sol_or_astra(53, false, "gpt")];
    let facts = check(&events, false);
    assert_eq!(facts.receipts[1].family, "gpt");
    for (counts, holds) in [
        ("", false),
        ("writer_family_counts = false", false),
        ("writer_family_counts = true", true),
    ] {
        let doc = policy(1, &text(counts));
        let judged = judge(Ok(&doc), &facts.change, &facts.receipts);
        let open = facts.unanswered_finding(Ok(&doc), Some(&judged));
        assert_eq!(open.map(|o| o.at), (!holds).then_some(41), "{judged}");
        match facts.require_review(Ok(&doc), judged, &Limits::default()) {
            Ok(j) => {
                assert!(holds, "{j}");
                let Outcome::Holds { stages, .. } = &j.outcome else {
                    panic!("{j}");
                };
                assert_eq!((stages[0].seq, stages[0].family.as_str()), (53, "gpt"));
            }
            Err(e) => {
                assert!(!holds, "{e}");
                let conflict = e.downcast_ref::<WriterConflict>().unwrap();
                assert_eq!(json!(conflict), json!({"wrote":["gpt"]}));
            }
        }
    }

    // A miss for another reason asks for no other family where this one counts.
    let mut stale = sol_or_astra(53, true, "gpt");
    stale.body["main"] = json!(BASE);
    stale.body["receipt_checkout"]["main"] = json!(BASE);
    let facts = check(&[writer(), stale], false);
    let doc = policy(1, &text("writer_family_counts = true"));
    let judged = judge(Ok(&doc), &facts.change, &facts.receipts);
    let error = facts
        .require_review(Ok(&doc), judged, &Limits::default())
        .unwrap_err();
    assert!(error.to_string().contains("needs current"), "{error}");
    assert!(error.downcast_ref::<WriterConflict>().is_none());
}

/// #3508: an answer to a finding must itself be eligible under the rule.
#[test]
fn only_a_receipt_that_the_rule_lets_count_answers_a_finding() {
    let text = |more: &str| {
        format!(
            "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"s\"\n\
             proof = [\"bridge\"]\nmain = \"current\"\nwriter_family_counts = true\n{more}"
        )
    };
    let named = text("family_not_in = [\"authors\"]");
    let open = text("");
    let mut finding = sol_or_astra(41, false, "test-first");
    finding.body["verdict"] = json!("findings");
    finding.body["findings"] = json!([{"rule":"PC-10"}]);
    for (text, later, answers) in [
        (&named, sol_or_astra(53, false, "gpt"), false),
        (&named, sol_or_astra(53, false, "test-first"), true),
        (&open, sol_or_astra(53, false, "gpt"), true),
        // No stage of the rule has the role `review-final`.
        (&open, sol_or_astra(53, true, "gpt"), false),
        (&open, sol_or_astra(53, true, "test-final"), true),
    ] {
        // The earlier independent clean fills the only stage all the same.
        let events = [
            writer(),
            sol_or_astra(31, false, "test-first"),
            finding.clone(),
            later,
        ];
        let mut facts = check(&events, false);
        let doc = policy(1, text);
        let judged = judge(Ok(&doc), &facts.change, &facts.receipts);
        assert!(judged.holds(), "{judged}");
        let at = facts.unanswered_finding(Ok(&doc), Some(&judged));
        assert_eq!(at.map(|o| o.at), (!answers).then_some(41), "{text}");
        // A review that was not judged gives a writer's family no credit.
        let independent = facts.receipts[2].family != "gpt";
        let at = facts.unanswered_finding(Ok(&doc), None);
        assert_eq!(at.map(|o| o.at), (!independent).then_some(41), "{text}");
        // A seat that wrote the change answers nothing, whatever its family.
        let seat = facts.receipts[2].seat.clone();
        let Fact::Known(seats) = &mut facts.change.contributors else {
            panic!("contributors");
        };
        seats.push(seat);
        let at = facts.unanswered_finding(Ok(&doc), Some(&judged));
        assert_eq!(at.map(|o| o.at), Some(41), "{text}");
    }
}

#[test]
fn a_finding_on_the_current_head_needs_an_exact_answer() {
    let mut finding = sol_or_astra(41, false, "test-first");
    finding.body["verdict"] = json!("findings");
    finding.body["findings"] = json!([{"rule":"PC-10"}]);
    let mut facts = check(
        &[writer(), finding, sol_or_astra(53, false, "test-first")],
        false,
    );
    let doc = policy(
        1,
        r#"
        [[rule]]
        id = "r"
        [[rule.path]]
        id = "p"
        [[rule.path.stage]]
        id = "s"
        proof = ["bridge"]
        main = "current"
        carry = ["merge", "delta"]
    "#,
    );
    for carry in [Carry::Merge, Carry::Delta, Carry::Exact] {
        facts.receipts[1].carry = carry;
        let judged = judge(Ok(&doc), &facts.change, &facts.receipts);
        assert!(judged.holds(), "{judged}");
        let open = facts.unanswered_finding(Ok(&doc), Some(&judged));
        assert_eq!(open.map(|o| o.at), (carry != Carry::Exact).then_some(41));
    }
}

/// #3526: the rule's whole selector says which later clean receipt answers a finding,
/// though an earlier one fills the only stage.
#[test]
fn a_receipt_that_the_stage_refuses_answers_no_finding() {
    let text = |more: &str| {
        format!(
            "[[rule]]\nid = \"r\"\n[[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"s\"\n\
             proof = [\"bridge\"]\nmain = \"current\"\nwriter_family_counts = true\n{more}"
        )
    };
    let model = text("reviewer = { model = [\"gpt-*-sol\"] }");
    let effort = text("reviewer = { effort = [\"high\"] }");
    let mut finding = sol_or_astra(41, false, "test-first");
    finding.body["verdict"] = json!("findings");
    finding.body["findings"] = json!([{"rule":"PC-10"}]);
    let low = |mut m: Message| {
        m.body["receipt_effort"] = json!("low");
        m
    };
    let stale = |mut m: Message| {
        m.body["main"] = json!(BASE);
        m.body["receipt_checkout"]["main"] = json!(BASE);
        m
    };
    let open = |old_main| Some(Open { at: 41, old_main });
    let (own, other) = ("gpt", "test-first");
    for (text, later, want) in [
        (&model, sol_or_astra(53, true, "test-final"), open(false)),
        (&model, sol_or_astra(53, false, other), None),
        (&effort, low(sol_or_astra(53, false, own)), open(false)),
        (&effort, low(sol_or_astra(53, false, other)), open(false)),
        (&effort, sol_or_astra(53, false, own), None),
        (&effort, sol_or_astra(53, false, other), None),
        // Only the `main` it saw is wrong, or that and more.
        (&effort, stale(sol_or_astra(53, false, other)), open(true)),
        (
            &effort,
            stale(low(sol_or_astra(53, false, other))),
            open(false),
        ),
    ] {
        let first = sol_or_astra(31, false, other);
        let facts = check(&[writer(), first, finding.clone(), later], false);
        let doc = policy(1, text);
        let judged = judge(Ok(&doc), &facts.change, &facts.receipts);
        assert!(judged.holds(), "{judged}");
        let at = facts.unanswered_finding(Ok(&doc), Some(&judged));
        assert_eq!(at, want, "{text} {:?}", facts.receipts[2]);
    }
}

/// #3512: only a receipt that a stage of the matched rule could use is worth a Git read.
#[test]
fn a_writer_family_receipt_is_usable_only_by_a_stage_of_the_matched_rule() {
    let counts = "writer_family_counts = true\n";
    let text = |main: &str, more: &str| {
        let stage = "[[rule.path]]\nid = \"p\"\n[[rule.path.stage]]\nid = \"s\"\n\
                     proof = [\"bridge\"]\n";
        format!(
            "[[rule]]\nid = \"other\"\nwhen = {{ repo = [\"other\"] }}\n{stage}main = \"any\"\n\
             carry = [\"delta\"]\n{counts}[[rule]]\nid = \"r\"\n{stage}main = \"{main}\"\n{more}"
        )
    };
    let delta = format!("{counts}carry = [\"delta\"]\n");
    let model = format!("{delta}reviewer = {{ model = [\"another\"] }}\n");
    let authors = format!("{delta}family_not_in = [\"authors\"]\n");
    // Its base and its main are not proved. The role `review-final` is no stage's.
    let of_role = |last: bool| {
        let mut own = sol_or_astra(53, last, "gpt");
        own.body["main"] = json!(BASE);
        own.body["receipt_checkout"]["main"] = json!(BASE);
        own.body["review_base"] = json!(HEAD);
        check(
            &[writer(), sol_or_astra(41, false, "test-first"), own],
            false,
        )
    };
    let (fits, other_role, mut wrote) = (of_role(false), of_role(true), of_role(false));
    let seat = wrote.receipts[1].seat.clone();
    let Fact::Known(seats) = &mut wrote.change.contributors else {
        panic!("contributors");
    };
    seats.push(seat);
    for (main, more, usable, but_for_main) in [
        ("disjoint", "", false, false),
        ("disjoint", counts, false, false),
        ("disjoint", &delta, true, true),
        ("any", &delta, true, true),
        ("current", &delta, false, true),
        ("disjoint", &model, false, false),
        ("disjoint", &authors, false, false),
    ] {
        let doc = policy(1, &text(main, more));
        // Only an answer to a finding needs the stage's role and another seat.
        for (facts, old_main, want) in [
            (&fits, false, usable),
            (&other_role, false, usable),
            (&wrote, false, usable),
            (&fits, true, but_for_main),
            (&other_role, true, false),
            (&wrote, true, false),
        ] {
            let rule = judge(Ok(&doc), &facts.change, &[]);
            assert_eq!(rule.rule(), Some("r"), "{rule}");
            let got = facts.usable_by_writer_family(Ok(&doc), &rule, old_main);
            let want: BTreeSet<u64> = want.then_some(53).into_iter().collect();
            assert_eq!(got, want, "{main} {more} {old_main}");
        }
    }
}

#[test]
fn a_writer_family_review_on_published_main_reaches_the_stacked_stage() {
    let mut own = sol_or_astra(53, false, "gpt");
    own.body["main"] = json!(BASE);
    own.body["receipt_checkout"]["main"] = json!(BASE);
    let facts = Checked::check(
        target(),
        &[],
        &[writer(), own],
        |s| s == BASE,
        |main| {
            assert_eq!(main, BASE);
            MainFact::NotCarried("shared path".into()).published()
        },
        |_, _| false,
    )
    .unwrap();
    let text = r#"
[[rule]]
id = "r"
[[rule.path]]
id = "p"
[[rule.path.stage]]
id = "s"
proof = ["bridge"]
main = "current"
train_main = "stacked"
writer_family_counts = true
"#;
    let doc = policy(1, text).above_predecessor();
    let rule = judge(Ok(&doc), &facts.change, &[]);
    assert_eq!(
        facts.usable_by_writer_family(Ok(&doc), &rule, false),
        BTreeSet::from([53])
    );
    let judged = judge(Ok(&doc), &facts.change, &facts.receipts);
    assert!(judged.holds(), "{judged}");
}

/// #3267: a waiver can let a change land for which no rule is judged.
#[test]
fn without_a_rule_only_a_review_of_a_carried_main_answers_a_finding() {
    let text = |when: &str| {
        format!(
            "[[rule]]\nid = \"r\"\nwhen = {{ {when} }}\n[[rule.path]]\nid = \"p\"\n\
             [[rule.path.stage]]\nid = \"s\"\nproof = [\"bridge\"]\nmain = \"any\"\n"
        )
    };
    let mut finding = sol_or_astra(41, false, "test-first");
    finding.body["verdict"] = json!("findings");
    finding.body["findings"] = json!([{"rule":"PC-10"}]);
    let stale = |mut m: Message| {
        m.body["main"] = json!(BASE);
        m.body["receipt_checkout"]["main"] = json!(BASE);
        m
    };
    let open = |old_main| Some(Open { at: 41, old_main });
    let (own, other) = ("gpt", "test-first");
    for when in ["authors_within = [\"nobody\"]", "class = [\"complex\"]"] {
        let doc = policy(1, &text(when));
        for (later, disjoint, want) in [
            (sol_or_astra(53, false, other), false, None),
            (stale(sol_or_astra(53, false, other)), true, None),
            (stale(sol_or_astra(53, false, other)), false, open(true)),
            (sol_or_astra(53, false, own), false, open(false)),
            (stale(sol_or_astra(53, false, own)), false, open(false)),
        ] {
            let facts = check(&[writer(), finding.clone(), later], disjoint);
            let judged = judge(Ok(&doc), &facts.change, &facts.receipts);
            assert!(
                matches!(judged.outcome, Outcome::NoRule(_) | Outcome::Unknown { .. }),
                "{judged}"
            );
            let at = facts.unanswered_finding(Ok(&doc), Some(&judged));
            assert_eq!(at, want, "{when} {:?}", facts.receipts[1]);
        }
    }
}

#[tokio::test]
async fn retained_complex_policy_never_accepts_sol_alone_on_ambiguous_or_mixed_case_labels() {
    use hgl_ai_kit::{Hub, hub::memory::MemoryHub};
    let (hub, _) = MemoryHub::scripted();
    let rev = hub
        .connect("rules")
        .doc_create(
            "doc.rules.rules",
            serde_json::from_str(include_str!(
                "../../../../contracts/rules/doc.rules.v2.examples/ok/review-2026-12-14.json"
            ))
            .unwrap(),
        )
        .await
        .unwrap();
    let policy = PolicyDoc::read(&hub.connect("lander"), &Limits::default())
        .await
        .unwrap();
    let sol = sol_or_astra(41, false, "test-first");
    for (labels, class, risk) in [
        (
            &["complexity:Complex", "risk:ordinary"][..],
            Some("complex"),
            Some("ordinary"),
        ),
        (
            &[
                "COMPLEXITY:complex",
                "Complexity:COMPLEX",
                "Risk:OrDiNaRy",
                "risk:ordinary",
            ][..],
            Some("complex"),
            Some("ordinary"),
        ),
        (
            &[
                "complexity:simple",
                "Complexity:complex",
                "risk:low",
                "RISK:SENSITIVE",
            ][..],
            None,
            None,
        ),
        (&["Complexity:any", "RISK:any"][..], None, None),
        (&["complexity:other", "risk:unknown"][..], None, None),
        (
            &["complexity:simple", "COMPLEXITY:bad", "risk:SENSITIVE"][..],
            None,
            Some("sensitive"),
        ),
        (
            &["COMPLEXITY:Standard", "Risk:LOW"][..],
            Some("standard"),
            Some("low"),
        ),
    ] {
        let facts = check_as(labels, &[writer(), sol.clone()], false);
        assert_eq!(
            facts.change.class.known().ok().map(String::as_str),
            class,
            "{labels:?}"
        );
        assert_eq!(
            facts.change.risk.known().ok().map(String::as_str),
            risk,
            "{labels:?}"
        );
        let result = judge(Ok(&policy), &facts.change, &facts.receipts);
        assert_eq!(result.revision, Some(rev.0));
        if class == Some("standard") {
            assert!(result.holds(), "{result}");
        } else {
            assert!(
                matches!(&result.outcome,Outcome::Stage{rule,stage,..} if rule=="gpt-only-complex" && stage=="final"),
                "{labels:?} {result}"
            );
        }
    }
}
