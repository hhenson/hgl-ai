//! A head that the forge says does not merge with `main` goes back before any
//! lander is asked (hgl-ai#4428).
use super::*;
use crate::step::{assign, over, request, set_aside, take};

const LOST: &str = "missing complete head comparison";

/// The forge's snapshot of the pull request, with no comparison.
fn stated(seq: u64, mergeable: Value) -> Message {
    let mut m = pr(seq, "opened", HEAD, None);
    m.body = json!({"kind":"pull-request-opened","mergeable":mergeable});
    m
}

/// A push whose Ready the forge puts off: it never states the comparison.
async fn put_off() -> (Player, UnitToml, Ctx) {
    let mut w = writer(3);
    w.body["family"] = json!("gpt");
    let (p, unit, ctx) = setup_unopened(19, true, Some(MAIN), Some(w)).await;
    let mut push = pr(5, "synchronized", HEAD, Some(12));
    push.body["push"] = json!(5);
    // The forge has not checked the new head yet, so this counts for nothing.
    push.body["mergeable"] = json!(false);
    play(&ctx, &push).await;
    play(&ctx, &pr(6, "read", HEAD, Some(12))).await;
    (p, unit, ctx)
}

fn bases(p: &Player) -> Vec<Value> {
    let notes = all(p, "note.sendback");
    notes
        .iter()
        .map(|n| n.body["conflict"]["base"].clone())
        .collect()
}

#[tokio::test]
async fn a_ready_that_the_forge_cannot_confirm_goes_back_with_the_main_to_merge() {
    for ready_first in [true, false] {
        let (mut p, unit, ctx) = put_off().await;
        let answering = p.answer_requests(&unit).await;
        let (first, last) = if ready_first {
            (ready(7, HEAD, Some(40)), stated(8, json!(false)))
        } else {
            (stated(7, json!(false)), ready(8, HEAD, Some(40)))
        };
        play(&ctx, &first).await;
        assert!(all(&p, "note.sendback").is_empty());
        play(&ctx, &last).await;
        assert_eq!(one(&ctx).await.choice.unwrap_err(), LOST);
        for m in [&first, &last, &changed(9)] {
            play(&ctx, m).await;
        }
        let (decision, note) = sent_back(&p, ["note", "decision"]);
        assert_eq!(decision.body["rule"], "merge-conflict");
        assert_eq!(note.env.recipient(), Some(author()));
        assert_eq!(note.body["conflict"], json!({"base":MAIN}));
        assert!(text(&note).contains("the forge at EVT"), "{}", text(&note));
        assert!(asks(&p).is_empty());
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_change_in_review_goes_back_and_asks_for_no_further_review() {
    let (mut p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    play(&ctx, &stated(8, json!(false))).await;
    play(&ctx, &receipt(&asks(&p)[0], 10, NEON, "clean")).await;
    let (decision, note) = sent_back(&p, ["note", "decision"]);
    assert_eq!(decision.body["rule"], "merge-conflict");
    assert_eq!(note.body["conflict"], json!({"base":MAIN}));
    assert_eq!(asks(&p).len(), 1);
    // The lander's own refusal of the same head adds no second note.
    play(&ctx, &refused(11, "CONFLICT", "blocked")).await;
    assert_eq!(bases(&p), [MAIN]);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_head_that_merges_a_draft_and_an_unknown_main_send_nothing_back() {
    for case in ["merges", "unknown", "merges again", "draft", "no main"] {
        let main = (case != "no main").then_some(MAIN);
        let (p, unit, ctx, m) = setup_with_main(19, true, false, main).await;
        let answering = p.answer_requests(&unit).await;
        let mut events = match case {
            "merges" => vec![stated(8, json!(true))],
            "unknown" => vec![stated(8, Value::Null)],
            "merges again" => vec![stated(8, json!(false)), stated(9, json!(true))],
            "draft" => {
                let mut read = pr(8, "read", HEAD, Some(12));
                read.body["draft"] = json!(true);
                vec![read, stated(9, json!(false))]
            }
            _ => vec![stated(8, json!(false))],
        };
        // The Ready comes last, so that only what stands then is judged.
        let mut m = m;
        m.place.seq = 10;
        m.env.id = "event-10".into();
        events.push(m);
        for m in &events {
            play(&ctx, m).await;
        }
        assert!(all(&p, "note.sendback").is_empty(), "{case}");
        assert!(decisions(&p, "sendback").is_empty(), "{case}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_head_that_stays_goes_back_once_for_each_newer_main_it_conflicts_with() {
    let (mut p, unit, ctx) = put_off().await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &ready(7, HEAD, Some(40))).await;
    play(&ctx, &stated(8, json!(false))).await;
    let (first, note) = sent_back(&p, ["note", "decision"]);
    // The forge has not said yet that it conflicts with the newer one too.
    play(&ctx, &status(9, NEXT)).await;
    play(&ctx, &changed(10)).await;
    assert_eq!(bases(&p), [MAIN]);
    // Its author still has the first note.
    play(&ctx, &stated(11, json!(false))).await;
    assert_eq!(bases(&p), [MAIN]);
    over(&p, &note).await;
    for m in [changed(12), stated(13, json!(false)), changed(14)] {
        play(&ctx, &m).await;
        assert_eq!(bases(&p), [MAIN, NEXT]);
    }
    let said = decisions(&p, "sendback");
    assert_eq!(said.len(), 2);
    assert_eq!(said[1].body["supersedes"], json!(first.env.id));
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_restart_after_each_write_sends_the_unconfirmed_ready_back_once() {
    for (point, after) in [
        ("doc.coordinator.pool", 0),
        ("doc.coordinator.pool", 1),
        ("inbox", 0),
        ("inbox-ack", 0),
        ("evt.coordinator.decision", 0),
    ] {
        let (p, unit, ctx) = put_off().await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &ready(7, HEAD, Some(40))).await;
        let conflict = stated(8, json!(false));
        stopped(&p, &ctx, &conflict, point, after).await;
        play(&ctx, &conflict).await;
        play(&ctx, &changed(9)).await;
        sent_back(&p, ["note", "decision"]);
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn the_operators_assign_takes_the_merge_that_the_forge_alone_knows_of() {
    // `gated`: a gate that ran later shows that the head merges.
    for gated in [false, true] {
        let (mut p, unit, ctx) = put_off().await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &stated(7, json!(false))).await;
        play(&ctx, &status(8, NEXT)).await;
        if gated {
            play(&ctx, &refused(9, "BLOCKED", "checks_failed")).await;
        }
        // With no Ready nothing goes back by itself.
        assert!(all(&p, "note.sendback").is_empty());
        let mut ask = request("ov-1", 12, assign());
        ask.body["item"]["repo"] = json!("demo");
        set_aside(take(&ctx, &ask).await);
        set_aside(take(&ctx, &ask).await);
        let plain = all(&p, "note.assign");
        if gated {
            assert_eq!((plain.len(), bases(&p).len()), (1, 0));
        } else {
            assert!(plain.is_empty());
            assert_eq!(bases(&p), [NEXT]);
            let note = &all(&p, "note.sendback")[0];
            assert_eq!(note.env.recipient(), Some(author()));
            let about = note.env.about.as_ref().unwrap();
            assert_eq!((about.pr, about.head.as_deref()), (Some(40), Some(HEAD)));
        }
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}
