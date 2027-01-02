//! A head that only mends the small findings of its review needs no second one
//! (#9086). What the reviewer says of its worst finding decides, by the rules.
use super::*;

const THIRD: &str = "5d4c3b2a19087f6e5d4c3b2a19087f6e5d4c3b2a";

/// Each change needs a review here, whatever its tier.
async fn give(ctx: &Ctx, m: &Message) {
    let d = lands_with(json!({"review_receipt":true}));
    let done = d.handle(ctx, m).await;
    assert_eq!(done, Handled::Done, "{} {}", m.env.kind, m.place.seq);
}

/// A candidate at HEAD with this risk, whose one review was asked for. Nothing in
/// `repeat_after` leaves the setting out.
async fn reviewing(
    day: u8,
    risk: &str,
    repeat_after: Option<Value>,
) -> (Player, UnitToml, Ctx, Answering) {
    let (p, unit, ctx, m) = setup_route(day, true, false).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        // A review counts also on a later `main`, and no stage takes a carried one.
        for stage in r["review"]["rule"][0]["path"][0]["stage"]
            .as_array_mut()
            .unwrap()
        {
            stage["main"] = json!("disjoint");
        }
        if let Some(list) = repeat_after {
            r["review"]["repeat_after"] = list;
        }
    })
    .await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let mut label = event("forge/evt.forge.issue.v1.examples/ok/labelled", 8);
    label.env.about.as_mut().unwrap().repo = Some("demo".into());
    label.body["number"] = json!(12);
    label.body["names"][2] = json!(format!("risk:{risk}"));
    fold(&p, &label).await;
    give(&ctx, &label).await;
    assert_eq!((asks(&p).len(), asked(&p).len()), (1, 0));
    (p, unit, ctx, answering)
}

/// The findings of the newest request, with the worst of them. EVT holds them at this
/// place, so that the send-back quotes them whole.
fn found(p: &Player, seq: u64, model: &str, worst: Option<&str>) -> Message {
    let mut m = receipt(asks(p).last().unwrap(), seq, model, "findings");
    if let Some(worst) = worst {
        m.body["worst"] = json!(worst);
    }
    upgrade(p, seq - 2);
    inject(p, &mut m);
    assert_eq!(m.place.seq, seq);
    m
}

/// The author's next head after `from`, and its Ready.
async fn hands_in(ctx: &Ctx, seq: u64, from: &str, head: &str) {
    give(ctx, &pr(seq, "synchronized", head, Some(12))).await;
    let mut turn = writer(seq + 1);
    turn.body["id"] = json!(format!("20261220T090000Z-{seq}"));
    turn.body["start_head"] = json!(from);
    turn.body["end_head"] = json!(head);
    turn.body["family"] = json!("gpt");
    give(ctx, &turn).await;
    for m in [
        pr(seq + 2, "opened-with-files", head, Some(12)),
        pr(seq + 3, "read", head, Some(12)),
        pr(seq + 4, "unlabelled", head, None),
        ready(seq + 5, head, Some(40)),
    ] {
        give(ctx, &m).await;
    }
    assert!(one(ctx).await.choice.is_ok(), "{:?}", one(ctx).await.choice);
}

fn head_of(m: &Message) -> Option<String> {
    on(m).2
}

#[tokio::test]
async fn a_head_that_mends_small_findings_lands_with_no_second_review() {
    for worst in ["P2", "P3"] {
        let (mut p, unit, ctx, answering) = reviewing(14, "ordinary", None).await;
        give(&ctx, &found(&p, 41, NEON, Some(worst))).await;
        // The author is told as ever, and the head itself does not land.
        assert_eq!(all(&p, "note.sendback").len(), 1);
        assert!(asked(&p).is_empty());
        hands_in(&ctx, 50, HEAD, NEXT).await;
        assert_eq!((asks(&p).len(), asked(&p).len()), (1, 1), "{worst}");
        assert_eq!(head_of(&asked(&p)[0]).as_deref(), Some(NEXT));
        let says = format!("reviewed at {HEAD}, small points mended since");
        let step = &decisions(&p, "land")[0];
        assert!(step.body["reason"].as_str().unwrap().contains(&says));
        let wait = crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap();
        assert!(wait.says.contains(&says), "{}", wait.says);
        // Another look, also on a later `main`, asks for nothing more.
        queue(&p, asked(&p).first()).await;
        give(&ctx, &changed(60)).await;
        let mut moved = re(&p, status(61, LATER));
        moved.env.about.as_mut().unwrap().head = Some(NEXT.into());
        moved.body["head"] = json!(NEXT);
        give(&ctx, &moved).await;
        assert_eq!((asks(&p).len(), asked(&p).len()), (1, 1), "{worst}");
        assert!(decisions(&p, "escalate").is_empty());
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn what_the_rules_list_and_a_sensitive_task_are_read_again() {
    let none = || Some(json!([]));
    for (risk, list, worst, again) in [
        ("ordinary", None, Some("P1"), true),
        // A reviewer that does not say counts as P1.
        ("ordinary", None, None, true),
        ("sensitive", None, Some("P2"), true),
        ("ordinary", Some(json!(["P1", "P2"])), Some("P2"), true),
        ("ordinary", none(), Some("P1"), false),
        ("ordinary", none(), None, false),
        ("sensitive", none(), Some("P3"), true),
    ] {
        let case = format!("{risk} {list:?} {worst:?}");
        let (mut p, unit, ctx, answering) = reviewing(14, risk, list).await;
        give(&ctx, &found(&p, 41, NEON, worst)).await;
        assert_eq!(all(&p, "note.sendback").len(), 1, "{case}");
        hands_in(&ctx, 50, HEAD, NEXT).await;
        let want = if again { (2, 0) } else { (1, 1) };
        assert_eq!((asks(&p).len(), asked(&p).len()), want, "{case}");
        if again {
            assert_eq!(head_of(&asks(&p)[1]).as_deref(), Some(NEXT), "{case}");
            // The second review is the one that lands it.
            give(&ctx, &receipt(&asks(&p)[1], 60, NEON, "clean")).await;
            assert_eq!(asked(&p).len(), 1, "{case}");
            let step = &decisions(&p, "land")[0];
            assert!(!step.body["reason"].as_str().unwrap().contains("mended"));
        }
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_head_that_changed_for_another_reason_is_read_again() {
    for case in ["conflict", "gate", "push"] {
        let (mut p, unit, ctx, answering) = reviewing(14, "ordinary", None).await;
        give(&ctx, &found(&p, 41, NEON, Some("P2"))).await;
        hands_in(&ctx, 50, HEAD, NEXT).await;
        assert_eq!((asks(&p).len(), asked(&p).len()), (1, 1), "{case}");
        let back = match case {
            "conflict" => Some(refusal(60, "blocked", "CONFLICT", false)),
            "gate" => Some(refusal(60, "checks_failed", "BLOCKED", false)),
            _ => None,
        };
        if let Some(back) = back {
            let mut back = re(&p, back);
            back.env.about.as_mut().unwrap().head = Some(NEXT.into());
            give(&ctx, &back).await;
            assert_eq!(all(&p, "note.sendback").len(), 2, "{case}");
        }
        hands_in(&ctx, 70, NEXT, THIRD).await;
        assert_eq!((asks(&p).len(), asked(&p).len()), (2, 1), "{case}");
        assert_eq!(head_of(&asks(&p)[1]).as_deref(), Some(THIRD), "{case}");
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_note_of_the_operator_before_the_next_head_has_it_read_again() {
    let (p, _unit, ctx, _a) = reviewing(14, "ordinary", None).await;
    give(&ctx, &found(&p, 41, NEON, Some("P2"))).await;
    let note = all(&p, "note.sendback").remove(0);
    crate::step::over(&p, &note).await;
    let mut word = crate::step::request("ov-1", 12, crate::step::assign());
    word.body["item"]["repo"] = json!("demo");
    crate::step::set_aside(crate::step::take(&ctx, &word).await);
    assert_eq!(all(&p, "note.assign").len(), 1);
    hands_in(&ctx, 50, HEAD, NEXT).await;
    assert_eq!((asks(&p).len(), asked(&p).len()), (2, 0));
}

/// The author was not told of it, so nobody can say that it is mended.
#[tokio::test]
async fn a_small_finding_that_came_after_the_send_back_is_read_again() {
    let (p, _unit, ctx, _a) = reviewing(14, "ordinary", None).await;
    give(&ctx, &found(&p, 41, NEON, Some("P2"))).await;
    let mut late = found(&p, 45, NEON, Some("P3"));
    late.body["reviewer"]["role"] = json!("review-final");
    late.body["evidence"] = json!("another");
    give(&ctx, &late).await;
    hands_in(&ctx, 50, HEAD, NEXT).await;
    assert_eq!((asks(&p).len(), asked(&p).len()), (2, 0));
}

/// Nor can the author mend what the note leaves out.
#[tokio::test]
async fn small_findings_that_the_note_has_not_whole_are_read_again() {
    for (case, tuning, lands) in [
        ("whole", "", 1),
        ("evidence", "sendback_evidence_bytes = 64", 0),
        ("note", "sendback_note_bytes = 4096", 0),
        ("gone", "", 0),
    ] {
        let (mut p, unit, ctx, _a) = reviewing(14, "ordinary", None).await;
        let file = HostFile::new(&format!("mended-{case}"));
        file.set(tuning);
        let mut finding = receipt(&asks(&p)[0], 41, NEON, "findings");
        finding.body["worst"] = json!("P2");
        finding.body["evidence"] = json!(format!("P2 one\n{}\nP2 two", "x".repeat(5000)));
        if case != "gone" {
            upgrade(&p, 39);
            inject(&p, &mut finding);
        }
        let d = file.start(lands_with(json!({"review_receipt":true})));
        assert_eq!(d.handle(&ctx, &finding).await, Handled::Done);
        let notes = all(&p, "note.sendback");
        let text = notes[0].body["text"].as_str().unwrap();
        assert_eq!(text.contains("P2 two"), case == "whole", "{case}");
        hands_in(&ctx, 50, HEAD, NEXT).await;
        assert_eq!(
            (asks(&p).len(), asked(&p).len()),
            (2 - lands, lands),
            "{case}"
        );
        keeps_contracts(&mut p, &unit);
    }
}

/// A lander that wants a clean review of the head itself gets one.
#[tokio::test]
async fn a_mended_head_that_the_lander_does_not_count_is_read_again() {
    let (p, _unit, ctx, _a) = reviewing(14, "ordinary", None).await;
    give(&ctx, &found(&p, 41, NEON, Some("P2"))).await;
    hands_in(&ctx, 50, HEAD, NEXT).await;
    queue(&p, asked(&p).first()).await;
    let mut no = re(&p, stands(60, MAIN, "missing"));
    no.env.about.as_mut().unwrap().head = Some(NEXT.into());
    no.body["head"] = json!(NEXT);
    give(&ctx, &no).await;
    assert_eq!((asks(&p).len(), asked(&p).len()), (2, 1));
    assert_eq!(head_of(&asks(&p)[1]).as_deref(), Some(NEXT));
    let wait = crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap();
    assert!(!wait.says.contains("mended"), "{}", wait.says);
}

/// Each reviewer of a path reads the change once, whatever small points it finds.
#[tokio::test]
async fn small_findings_of_either_stage_repeat_no_review() {
    let (mut p, unit, ctx, answering) = reviewing(19, "ordinary", None).await;
    give(&ctx, &found(&p, 41, NEON, Some("P2"))).await;
    hands_in(&ctx, 50, HEAD, NEXT).await;
    // The final review is still due, and the first one is not.
    assert_eq!((asks(&p).len(), asked(&p).len()), (2, 0));
    let last = asks(&p)[1].env.recipient().unwrap();
    assert!(last.key().unwrap().contains("review-final"), "{last:?}");
    give(&ctx, &found(&p, 60, CARBON, Some("P3"))).await;
    assert_eq!(all(&p, "note.sendback").len(), 2);
    hands_in(&ctx, 70, NEXT, THIRD).await;
    assert_eq!((asks(&p).len(), asked(&p).len()), (2, 1));
    assert_eq!(head_of(&asked(&p)[0]).as_deref(), Some(THIRD));
    assert!(decisions(&p, "escalate").is_empty());
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}
