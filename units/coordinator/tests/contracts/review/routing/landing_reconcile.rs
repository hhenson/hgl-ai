//! The land step against the lander's own account, in any order (#3314).
use super::*;

/// The lander's queue holds a console's entry for issue 12 at HEAD.
async fn theirs(p: &Player, request: &str) {
    let mut ask = arch(1, HEAD);
    ask.env.id = request.into();
    ask.env.about = status(1, MAIN).env.about;
    ask.env.about.as_mut().unwrap().issue = Some(12);
    queue(p, Some(&ask)).await;
}
async fn land(ctx: &Ctx) -> Value {
    standing(ctx).await["routing"]["land"].clone()
}
fn told(p: &Player) -> Vec<String> {
    let said = decisions(p, "escalate").into_iter();
    said.map(|m| m.body["reason"].as_str().unwrap().to_owned())
        .collect()
}
fn sent_back(p: &Player) -> usize {
    all(p, "note.sendback").len()
}
fn on_main(mut m: Message, main: &str) -> Message {
    m.body["main"] = json!(main);
    m
}

#[tokio::test]
async fn a_replaced_entrys_failed_gate_goes_back_to_nobody() {
    for adopted in [true, false] {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        let first = asked(&p)[0].env.id.clone();
        theirs(&p, "console-ask").await;
        if adopted {
            give(&ctx, &changed(42)).await;
        }
        let failed = |seq| refusal(seq, "build_failed", "BLOCKED", false);
        give(&ctx, &names(failed(43), &first)).await;
        give(&ctx, &changed(44)).await;
        assert_eq!(sent_back(&p), 0, "{adopted}");
        let step = land(&ctx).await;
        assert_eq!(
            (&step["state"], &step["entry"]),
            (&json!("Queued"), &json!("console-ask"))
        );
        // The entry in force finds the fault for itself.
        queue(&p, None).await;
        give(&ctx, &names(failed(45), "console-ask")).await;
        give(&ctx, &changed(46)).await;
        assert_eq!((sent_back(&p), asked(&p).len()), (1, 1), "{adopted}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_fault_on_an_overtaken_main_gets_a_fresh_gate() {
    for (failure, kind) in [("build_failed", "BLOCKED"), ("blocked", "CONFLICT")] {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        queue(&p, None).await;
        give(&ctx, &re(&p, status(43, LATER))).await;
        assert_eq!(asked(&p).len(), 1);
        let late = re(&p, refusal(42, failure, kind, false));
        give(&ctx, &late).await;
        give(&ctx, &late).await;
        assert_eq!((asked(&p).len(), sent_back(&p)), (2, 0), "{failure}");
        assert!(told(&p).is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn an_answer_before_the_signoff_counts_when_the_step_starts() {
    let gate_waits = |p: &Player, last: usize| assert_eq!(asked(p).len(), last);
    for reported_first in [false, true] {
        let (mut p, unit, ctx, _a) = console_asked().await;
        queue(&p, None).await;
        unrun(&p, 43, MAIN, Some(44)).await;
        give(&ctx, &names(no_gate(43, 44), "console-ask")).await;
        if reported_first {
            give(&ctx, &stall(44)).await;
        }
        gate_waits(&p, 0);
        for m in [arch(45, HEAD), changed(46)] {
            give(&ctx, &m).await;
            gate_waits(&p, usize::from(reported_first));
        }
        assert!(told(&p).is_empty());
        for _ in 0..2 {
            give(&ctx, &stall(44)).await;
            gate_waits(&p, 1);
        }
        assert_eq!(decisions(&p, "land").len(), 1);
        keeps_contracts(&mut p, &unit);
    }
    // Only a move of `main` ends a wait. The signoff is new evidence for the rest.
    for (failure, kind, at_once) in [("stacked", "WAIT", false), ("unresolved", "BLOCKED", true)] {
        let (mut p, unit, ctx, _a) = console_asked().await;
        queue(&p, None).await;
        let no = refusal(43, failure, kind, false);
        give(&ctx, &names(no, "console-ask")).await;
        give(&ctx, &arch(45, HEAD)).await;
        gate_waits(&p, usize::from(at_once));
        if !at_once {
            revise(&p, "rules", "doc.rules.rules", carries).await;
            give(&ctx, &status(46, LATER)).await;
            gate_waits(&p, 1);
        }
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn an_answer_kept_before_the_signoff_survives_a_cut_at_each_write() {
    let mut cuts = 0;
    for point in ["doc.coordinator.pool", "evt.coordinator.decision"] {
        for after in 0.. {
            let (mut p, unit, ctx, _a) = console_asked().await;
            queue(&p, None).await;
            unrun(&p, 43, MAIN, Some(46)).await;
            give(&ctx, &names(no_gate(43, 46), "console-ask")).await;
            let signed = arch(45, HEAD);
            p.hub.cut(point, after);
            if lands().handle(&ctx, &signed).await == Handled::Done {
                break;
            }
            cuts += 1;
            give(&ctx, &signed).await;
            assert!(asked(&p).is_empty(), "{point} {after}");
            give(&ctx, &stall(46)).await;
            assert_eq!((asked(&p).len(), decisions(&p, "land").len()), (1, 1));
            keeps_contracts(&mut p, &unit);
        }
    }
    assert!(cuts >= 2, "{cuts}");
}

/// Our ask joined a console's entry between two reads of the queue. This
/// lander says its place alone, as before #3389.
async fn joined() -> (Player, UnitToml, Ctx, Answering) {
    let (mut p, unit, ctx, m) = setup_route(14, true, false).await;
    revise(&p, "rules", "doc.rules.rules", carries).await;
    let mut reply = Reply::accepted();
    reply.value = Some(json!({"place":1,"of":1}));
    p.fixtures = p.fixtures.reply("req.lander.land.v1", reply);
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
    assert_eq!(
        (asked(&p).len(), &land(&ctx).await["entry"]),
        (1, &Value::Null)
    );
    (p, unit, ctx, answering)
}

#[tokio::test]
async fn the_answer_to_an_entry_that_our_ask_joined_ends_the_step() {
    let (mut p, unit, ctx, _a) = joined().await;
    unrun(&p, 42, MAIN, Some(43)).await;
    let no = names(no_gate(42, 43), "console-ask");
    give(&ctx, &no).await;
    give(&ctx, &no).await;
    let step = land(&ctx).await;
    assert_eq!(step["entry"], "console-ask");
    assert_eq!(step["state"]["Refused"]["request"], "console-ask");
    assert_eq!(asked(&p).len(), 1);
    give(&ctx, &stall(43)).await;
    give(&ctx, &stall(43)).await;
    assert_eq!((asked(&p).len(), decisions(&p, "land").len()), (2, 2));
    assert!(told(&p).is_empty());
    keeps_contracts(&mut p, &unit);

    let (mut p, unit, ctx, _a) = joined().await;
    let failed = refusal(42, "checks_failed", "BLOCKED", false);
    give(&ctx, &names(failed, "console-ask")).await;
    assert_eq!((asked(&p).len(), sent_back(&p)), (1, 1));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn the_queue_corrects_a_step_that_took_an_older_entrys_answer() {
    let (mut p, unit, ctx, _a) = joined().await;
    // That entry had ended before ours was made, whose view came late.
    unrun(&p, 42, MAIN, Some(50)).await;
    give(&ctx, &names(no_gate(42, 50), "console-ask")).await;
    queue(&p, asked(&p).first()).await;
    give(&ctx, &changed(43)).await;
    let step = land(&ctx).await;
    assert_eq!(
        (&step["state"], &step["entry"]),
        (&json!("Queued"), &json!(asked(&p)[0].env.id))
    );
    give(&ctx, &names(no_gate(42, 50), "console-ask")).await;
    assert_eq!(
        (land(&ctx).await["state"].clone(), asked(&p).len()),
        (json!("Queued"), 1)
    );
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_report_renews_only_the_attempt_that_it_names() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    unrun(&p, 42, MAIN, Some(43)).await;
    give(&ctx, &re(&p, no_gate(42, 43))).await;
    queue(&p, None).await;
    give(&ctx, &stall(43)).await;
    assert_eq!(asked(&p).len(), 2);
    queue(&p, asked(&p).last()).await;
    give(&ctx, &re(&p, status(44, LATER))).await;
    // More of the first attempt is reported during the second one.
    give(&ctx, &stall(45)).await;
    queue(&p, None).await;
    unrun(&p, 46, LATER, Some(48)).await;
    give(&ctx, &re(&p, on_main(no_gate(46, 48), LATER))).await;
    give(&ctx, &changed(47)).await;
    assert_eq!(asked(&p).len(), 2);
    give(&ctx, &on_main(stall(48), LATER)).await;
    assert_eq!(asked(&p).len(), 3);
    assert!(told(&p).is_empty());
    keeps_contracts(&mut p, &unit);

    // An entry that replaced the reported one needs its own report.
    let (mut p, unit, ctx, _a) = queued(carries).await;
    give(&ctx, &stall(42)).await;
    theirs(&p, "console-ask").await;
    give(&ctx, &changed(43)).await;
    queue(&p, None).await;
    unrun(&p, 44, MAIN, Some(45)).await;
    give(&ctx, &names(no_gate(44, 45), "console-ask")).await;
    assert_eq!(asked(&p).len(), 1);
    give(&ctx, &stall(45)).await;
    assert_eq!(asked(&p).len(), 2);
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_gate_that_leaves_nothing_to_report_goes_to_the_controller_once() {
    // The builder refused the gate's request, so the refusal names no build.
    // Or state shows only an earlier attempt's, and none of this one.
    for again in [false, true] {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        if again {
            unrun(&p, 38, MAIN, Some(39)).await;
            give(&ctx, &re(&p, no_gate(38, 39))).await;
            queue(&p, None).await;
            give(&ctx, &stall(39)).await;
            queue(&p, asked(&p).last()).await;
        }
        let before = asked(&p).len();
        let mut no = re(&p, no_gate(42, 45));
        queue(&p, None).await;
        unrun(&p, 41, MAIN, again.then_some(39)).await;
        if again {
            // State has not come to this refusal yet, so nothing is known.
            let early = lands().handle(&ctx, &no).await;
            assert!(matches!(early, Handled::Stuck(_)), "{early:?}");
            assert!(told(&p).is_empty());
        } else {
            no.body.as_object_mut().unwrap().remove("ids");
        }
        unrun(&p, 42, MAIN, again.then_some(39)).await;
        for m in [&no, &no, &changed(43), &ready(44, HEAD, Some(40))] {
            give(&ctx, m).await;
        }
        let said = told(&p);
        assert_eq!((said.len(), asked(&p).len()), (1, before), "{again}");
        assert!(said[0].contains("nothing for the watcher"), "{}", said[0]);
        // The controller asks, and the step stands in that entry.
        theirs(&p, "console-ask").await;
        give(&ctx, &changed(45)).await;
        assert_eq!(land(&ctx).await["entry"], "console-ask");
        assert_eq!((told(&p).len(), asked(&p).len()), (1, before));
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn only_the_newest_status_says_whether_a_review_counts() {
    let holds = |p: &Player| re(p, stands(43, LATER, "holds"));
    let missing = |p: &Player| re(p, stands(42, LATER, "missing"));
    let (mut p, unit, ctx, _a) = queued(carries).await;
    for m in [holds(&p), missing(&p), holds(&p)] {
        give(&ctx, &m).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
        assert_eq!(land(&ctx).await["denied_at"], 0);
    }
    keeps_contracts(&mut p, &unit);
    // In order, the later word takes the first one back.
    let (mut p, unit, ctx, _a) = queued(carries).await;
    give(&ctx, &missing(&p)).await;
    assert_eq!(
        (land(&ctx).await["denied_at"].clone(), asks(&p).len()),
        (json!(42), 2)
    );
    give(&ctx, &holds(&p)).await;
    let row = standing(&ctx).await;
    assert_eq!(row["routing"]["land"]["denied_at"], 0);
    assert!(row["routing"]["review"].is_null());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_review_that_only_the_lander_misses_goes_to_the_controller_once() {
    // A tier with a review, and one that waives it.
    for waived in [false, true] {
        let (mut p, unit, ctx, _a) = if waived {
            let (p, unit, ctx, m) = issue_12().await;
            let answering = p.answer_requests(&unit).await;
            give(&ctx, &m).await;
            (p, unit, ctx, answering)
        } else {
            queued(|_| ()).await
        };
        let at = |seq, receipt: &str| {
            let mut m = re(&p, stands(seq, MAIN, receipt));
            if waived {
                m.env.about.as_mut().unwrap().pr = Some(34);
                m.body["pr"] = json!(34);
            }
            m
        };
        // The lander did not come to judge it: that is no disagreement.
        let mut unread = at(42, "missing");
        unread.body["lines"][0]["status"] = json!("missing");
        give(&ctx, &unread).await;
        assert!(told(&p).is_empty());
        let events = [at(43, "missing"), at(44, "missing"), changed(45)];
        let last = at(46, "holds");
        for m in &events {
            give(&ctx, m).await;
        }
        let said = told(&p);
        assert_eq!((said.len(), asked(&p).len()), (1, 1), "{waived}");
        assert!(
            said[0].contains("the lander finds no review"),
            "{}",
            said[0]
        );
        assert_eq!(asks(&p).len(), usize::from(!waived));
        give(&ctx, &last).await;
        assert!(standing(&ctx).await["routing"]["review"].is_null());
        assert_eq!(told(&p).len(), 1);
        keeps_contracts(&mut p, &unit);
    }
}

/// A finding that nobody asked for, in the form of an answer to this note.
fn unasked(note: &Message, seq: u64) -> Message {
    let mut m = receipt(note, seq, NEON, "findings");
    m.body["reviewer"]["role"] = json!("review-final");
    m.body.as_object_mut().unwrap().remove("receipt_checkout");
    m
}

#[tokio::test]
async fn a_clean_review_of_the_earlier_head_answers_no_finding_here() {
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    revise(&p, "rules", "doc.rules.rules", carries).await;
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let earlier = asks(&p)[0].clone();
    push(&ctx, 50).await;
    let mut here = earlier.clone();
    here.env.about.as_mut().unwrap().head = Some(NEXT.into());
    give(&ctx, &unasked(&here, 60)).await;
    give(&ctx, &receipt(&earlier, 61, NEON, "clean")).await;
    assert!(asked(&p).is_empty());
    // The review of this head answers it.
    let own = asks(&p).pop().unwrap();
    assert_eq!(on(&own).2.as_deref(), Some(NEXT));
    let model = decisions(&p, "review").pop().unwrap().body["binding"]["model"].clone();
    give(&ctx, &receipt(&own, 62, model.as_str().unwrap(), "clean")).await;
    assert_eq!(asked(&p).len(), 1);
}

#[tokio::test]
async fn a_clean_review_by_a_writers_family_answers_no_finding() {
    for wrote in [true, false] {
        let (p, unit, ctx, m) = setup_route(14, true, false).await;
        let _a = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        let note = asks(&p)[0].clone();
        give(&ctx, &unasked(&note, 42)).await;
        if wrote {
            let mut turn = writer(43);
            turn.body["id"] = json!("20261220T090000Z-second");
            turn.body["family"] = json!("independent");
            turn.body["model"] = json!(NEON);
            turn.body["start_head"] = json!(HEAD);
            give(&ctx, &turn).await;
        }
        give(&ctx, &receipt(&note, 44, NEON, "clean")).await;
        // The tier now waives the review. The finding still counts.
        let waived = json!({"tiers":{"3":{"review_receipt":false}}});
        let done = lands_with(waived)
            .handle(&ctx, &ready(45, HEAD, Some(40)))
            .await;
        assert_eq!(done, Handled::Done);
        assert_eq!(asked(&p).is_empty(), wrote);
        assert_eq!(told(&p).iter().any(|w| w.contains("EVT 42")), wrote);
    }
}

#[tokio::test]
async fn a_finding_or_a_contradiction_at_a_waived_tier_goes_to_the_controller() {
    // Any review note gives the form of a receipt.
    let (q, unit, ctx, m) = setup_route(14, true, false).await;
    let _q = q.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let mut note = asks(&q)[0].clone();
    note.env.about.as_mut().unwrap().pr = Some(34);
    let at_34 = |mut m: Message| {
        m.body["pr"] = json!(34);
        m
    };
    let two = ["findings", "clean"].map(|v| at_34(receipt(&note, 8, NEON, v)));
    let [one, mut other] = two;
    (other.place.seq, other.env.id) = (9, "another-answer".into());
    for (events, why) in [
        (vec![at_34(unasked(&note, 8))], "EVT 8"),
        (vec![one, other], "conflicting evidence"),
    ] {
        let (mut p, unit, ctx, _) = issue_12().await;
        let answering = p.answer_requests(&unit).await;
        for m in &events {
            give(&ctx, m).await;
        }
        for m in [ready(10, HEAD, Some(34)), changed(11)] {
            give(&ctx, &m).await;
        }
        assert!(asked(&p).is_empty(), "{why}");
        let said = told(&p);
        assert_eq!(said.len(), 1, "{why}");
        assert!(said[0].contains(why), "{}", said[0]);
        assert_eq!((asks(&p).len(), sent_back(&p)), (0, 0));
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}
