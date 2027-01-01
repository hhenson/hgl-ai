//! A Ready at a head that was sent back for findings disputes them, once for
//! each head and stage (#3107).
use super::super::landing::{
    asked, give,
    restored::{kept, remake, unmark},
};
use super::tested::{RUN, stated, verdict};
use super::*;

pub(super) const WORDS: &str =
    "[claude] Ready again.\nThe finding on `src/a.rs:3` is wrong: see main.";

/// A Ready that EVT holds, after everything that was played so far.
pub(super) fn said(p: &Player, id: &str, head: &str, text: &str) -> Message {
    let mut m = ready(0, head, Some(40));
    m.env.id = id.into();
    m.body["text"] = json!(text);
    inject(p, &mut m);
    m
}

/// The reviewer's answer, at EVT's next place.
pub(super) fn answer(p: &Player, note: &Message, id: &str, model: &str, verdict: &str) -> Message {
    let mut m = receipt(note, 0, model, verdict);
    m.env.id = id.into();
    m.body["evidence"] = json!(format!("{id}: `src/a.rs:3`"));
    inject(p, &mut m);
    m
}

pub(super) fn waits(p: &Player) -> usize {
    let mut said = decisions(p, "park");
    said.retain(|m| m.body["reason"].to_string().contains("sent back by"));
    said.len()
}

/// Sent back for the first reviewer's findings. The places of the setup's
/// events are behind EVT's.
async fn found(day: u8) -> (Player, UnitToml, Ctx, Message, Answering) {
    let (p, unit, ctx, _) = setup_route(day, true, false).await;
    upgrade(&p, 20);
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
    let finding = answer(&p, &asks(&p)[0], "finding-1", NEON, "findings");
    give(&ctx, &finding).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert_eq!(asks(&p).len(), 1);
    (p, unit, ctx, finding, answering)
}

/// The second note asks the reviewer of the first for a delta at HEAD.
fn asks_again(p: &Player, finding: &Message) -> Message {
    let notes = asks(p);
    assert_eq!(notes.len(), 2);
    let note = notes[1].clone();
    assert_eq!(note.env.recipient(), notes[0].env.recipient());
    assert_eq!(note.env.about.as_ref().unwrap().head.as_deref(), Some(HEAD));
    let stamp = &note.body["review"];
    assert_eq!(
        (&stamp["round"], &stamp["earlier"]),
        (&json!(2), &json!(HEAD))
    );
    assert_eq!(stamp["earlier_scope"], json!([MAIN, null]));
    assert_eq!(stamp["findings"].as_array().unwrap().len(), 1);
    assert_eq!(stamp["findings"][0]["seq"], finding.place.seq);
    note
}

#[tokio::test]
async fn a_dispute_answered_clean_goes_on_to_the_lander() {
    let (mut p, unit, ctx, finding, _a) = found(14).await;
    let again = said(&p, "ready-2", HEAD, WORDS);
    give(&ctx, &again).await;
    give(&ctx, &again).await;
    let note = asks_again(&p, &finding);
    let text = text(&note);
    assert!(text.contains(&format!("the Ready at EVT {}", again.place.seq)));
    assert!(text.contains("\n> [claude] Ready again.\n> The finding on `src/a.rs:3` is wrong"));
    // The decision for this head says what was asked, and binds nobody new.
    let reviews = decisions(&p, "review");
    assert_eq!(reviews.len(), 2);
    assert!(reviews[1].body["reason"].to_string().contains("disputes"));
    assert_eq!(
        reviews[1].env.about.as_ref().unwrap().head.as_deref(),
        Some(HEAD)
    );
    assert_eq!(all(&p, "req.bridge.bind").len(), 1);
    assert_eq!(waits(&p), 0);
    // Another Ready while the reviewer reads asks for nothing.
    give(&ctx, &said(&p, "ready-3", HEAD, "And again")).await;
    assert_eq!((asks(&p).len(), waits(&p)), (2, 0));
    assert!(asked(&p).is_empty());
    give(&ctx, &answer(&p, &note, "answer", NEON, "clean")).await;
    assert_eq!(asked(&p).len(), 1);
    assert_eq!(asks(&p).len(), 2);
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert!(decisions(&p, "escalate").is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_dispute_answered_with_findings_goes_back_once_and_then_waits_for_a_new_head() {
    let (mut p, unit, ctx, finding, _a) = found(14).await;
    give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    let note = asks_again(&p, &finding);
    let stands = answer(&p, &note, "answer", NEON, "findings");
    give(&ctx, &stands).await;
    give(&ctx, &stands).await;
    let backs = all(&p, "note.sendback");
    assert_eq!((backs.len(), decisions(&p, "sendback").len()), (2, 2));
    let only = "only a new head enters review again";
    assert!(!text(&backs[0]).contains(only));
    assert!(text(&backs[1]).contains(only));
    // It has what the reviewer answered, and not what it answered to.
    assert!(text(&backs[1]).contains("answer: `src/a.rs:3`"));
    assert!(!text(&backs[1]).contains("finding-1"));
    for (n, id) in ["ready-3", "ready-4"].into_iter().enumerate() {
        give(&ctx, &said(&p, id, HEAD, WORDS)).await;
        assert_eq!((asks(&p).len(), waits(&p)), (2, n + 1), "{id}");
    }
    assert_eq!(all(&p, "note.sendback").len(), 2);
    assert!(asked(&p).is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_ready_after_a_conflict_or_beside_findings_asks_nothing() {
    for (kind, failure) in [("BLOCKED", "checks_failed"), ("CONFLICT", "blocked")] {
        // The fault alone, and beside findings that were sent back before it.
        for findings in [false, true] {
            let (p, unit, ctx, _) = setup_route(19, true, false).await;
            upgrade(&p, 20);
            let _a = p.answer_requests(&unit).await;
            play(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
            if findings {
                let finding = answer(&p, &asks(&p)[0], "finding-1", NEON, "findings");
                play(&ctx, &finding).await;
            }
            let mut failed = refused(0, kind, failure);
            failed.env.id = "failed".into();
            inject(&p, &mut failed);
            play(&ctx, &failed).await;
            assert_eq!(all(&p, "note.sendback").len(), 1);
            play(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
            // It can say of a failed gate alone that the fault was elsewhere (#6624).
            // Its review was still open, so that is asked for again.
            let goes_on = kind == "BLOCKED" && !findings;
            let expected = if goes_on { (2, 0) } else { (1, 1) };
            assert_eq!((asks(&p).len(), waits(&p)), expected, "{kind} {findings}");
            assert_eq!(all(&p, "note.sendback").len(), 1);
        }
    }
}

#[tokio::test]
async fn a_restart_at_any_write_of_a_dispute_asks_once() {
    for (point, after) in [
        ("doc.coordinator.pool", 0),
        ("doc.coordinator.pool", 1),
        ("doc.coordinator.pool", 2),
        ("doc.coordinator.pool", 3),
        ("evt.coordinator.decision", 1),
        ("review-inbox", 0),
        ("review-inbox-ack", 0),
    ] {
        let (p, _, ctx, finding, _a) = found(19).await;
        let again = said(&p, "ready-2", HEAD, WORDS);
        stopped(&p, &ctx, &again, point, after).await;
        play(&ctx, &again).await;
        play(&ctx, &again).await;
        let mut other = changed(0);
        other.env.id = "rules-again".into();
        inject(&p, &mut other);
        play(&ctx, &other).await;
        let note = asks_again(&p, &finding);
        assert!(text(&note).contains("> [claude] Ready again."), "{point}");
        assert_eq!(decisions(&p, "review").len(), 2, "{point} {after}");
        assert_eq!(all(&p, "note.sendback").len(), 1, "{point} {after}");
        assert_eq!(waits(&p), 0, "{point} {after}");
    }
}

#[tokio::test]
async fn a_dispute_of_the_final_rounds_findings_goes_to_the_final_reviewer() {
    let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    play(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
    play(&ctx, &answer(&p, &asks(&p)[0], "first", NEON, "clean")).await;
    let last = asks(&p)[1].clone();
    let finding = answer(&p, &last, "finding-1", CARBON, "findings");
    play(&ctx, &finding).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
    play(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    let notes = asks(&p);
    assert_eq!(notes.len(), 3);
    assert_ne!(last.env.recipient(), notes[0].env.recipient());
    assert_eq!(notes[2].env.recipient(), last.env.recipient());
    let stamp = &notes[2].body["review"];
    assert_eq!(stamp["earlier"], HEAD);
    assert_eq!(stamp["findings"].as_array().unwrap().len(), 1);
    assert_eq!(stamp["findings"][0]["seq"], finding.place.seq);
    // Its second word goes back, and the head has no third.
    play(&ctx, &answer(&p, &notes[2], "answer", CARBON, "findings")).await;
    play(&ctx, &said(&p, "ready-3", HEAD, WORDS)).await;
    assert_eq!((asks(&p).len(), waits(&p)), (3, 1));
    assert_eq!(all(&p, "note.sendback").len(), 2);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_round_at_a_new_head_has_the_authors_words_or_says_that_they_are_gone() {
    for kept in [true, false] {
        let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
        let _a = p.answer_requests(&unit).await;
        upgrade(&p, 20);
        let file = HostFile::new(&format!("first-ready-{kept}"));
        file.set("sendback_evidence_bytes = 64");
        let reason = "Deleted src/old.rs intentionally because it was unused.";
        let body = format!("{reason} {}", "x".repeat(500));
        let first = said(&p, "ready-1", HEAD, &body);
        let d = file.start(service());
        assert_eq!(d.handle(&ctx, &first).await, Handled::Done);
        let notes = asks(&p);
        let shown = text(&notes[0]);
        assert!(shown.contains(&format!("the Ready at EVT {}", first.place.seq)));
        let quote = shown.lines().find(|l| l.starts_with("> Deleted")).unwrap();
        assert!(quote.contains(reason));
        assert_eq!(quote.len() + 2, 64); // The encoded newline takes two bytes.
        assert!(shown.contains("> … (cut here; the EVT place has the rest)"));
        let at = first.place.seq + 1;
        play(&ctx, &receipt(&notes[0], at, NEON, "findings")).await;
        push(&ctx, at + 1, NEXT).await;
        let mut w = writer(at + 4);
        w.body["id"] = json!("20261220T090000Z-next");
        w.body["start_head"] = json!(HEAD);
        w.body["end_head"] = json!(NEXT);
        w.body["family"] = json!("gpt");
        play(&ctx, &w).await;
        upgrade(&p, at + 5);
        let next = if kept {
            said(&p, "ready-2", NEXT, WORDS)
        } else {
            ready(1000, NEXT, Some(40))
        };
        play(&ctx, &next).await;
        let notes = asks(&p);
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[1].body["review"]["round"], 2);
        let shown = text(&notes[1]);
        assert!(!shown.contains(reason));
        assert_eq!(shown.contains("> [claude] Ready again."), kept);
        assert_eq!(
            shown.contains("EVT no longer has the Ready at EVT 1000"),
            !kept
        );
        // Another Ready has other words, and asks for no other review.
        let mut more = ready(0, NEXT, Some(40));
        more.env.id = "ready-3".into();
        more.body["text"] = json!("Other words");
        inject(&p, &mut more);
        play(&ctx, &more).await;
        assert_eq!(asks(&p).len(), 2, "kept {kept}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// The policy wants the first review after every finding, also after one that
/// the final reviewer took back, and the final one after that.
#[tokio::test]
async fn a_final_reviewers_clean_answer_goes_through_both_reviews_to_the_lander() {
    let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
    give(&ctx, &answer(&p, &asks(&p)[0], "first", NEON, "clean")).await;
    give(
        &ctx,
        &answer(&p, &asks(&p)[1], "finding", CARBON, "findings"),
    )
    .await;
    give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    let models = [CARBON, NEON, CARBON];
    for (n, model) in models.into_iter().enumerate() {
        let notes = asks(&p);
        assert_eq!(notes.len(), n + 3);
        // The first note went to the first reviewer, the second to the final.
        let to = usize::from(model == CARBON);
        assert_eq!(notes[n + 2].env.recipient(), notes[to].env.recipient());
        assert!(asked(&p).is_empty(), "{n}");
        let clean = answer(&p, &notes[n + 2], &format!("clean-{n}"), model, "clean");
        give(&ctx, &clean).await;
    }
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 5));
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert!(decisions(&p, "escalate").is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn another_finding_at_the_place_of_a_disputed_one_goes_back() {
    for marked in [true, false] {
        let (mut p, unit, ctx, finding, _a) = found(14).await;
        give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
        let note = asks_again(&p, &finding);
        if !marked {
            unmark(&ctx).await;
        }
        remake(&p);
        upgrade(&p, finding.place.seq - 2);
        let other = answer(&p, &note, "other", NEON, "findings");
        assert_eq!(other.place.seq, finding.place.seq);
        give(&ctx, &other).await;
        give(&ctx, &other).await;
        let backs = all(&p, "note.sendback");
        assert_eq!((backs.len(), asks(&p).len()), (2, 2), "{marked}");
        assert!(text(&backs[1]).contains("other: `src/a.rs:3`"), "{marked}");
        assert!(!text(&backs[1]).contains("finding-1"), "{marked}");
        // The head has had its one dispute.
        give(&ctx, &said(&p, "ready-3", HEAD, WORDS)).await;
        assert_eq!((asks(&p).len(), waits(&p)), (2, 1), "{marked}");
        assert_eq!(all(&p, "note.sendback").len(), 2, "{marked}");
        assert!(asked(&p).is_empty(), "{marked}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_ready_of_an_earlier_evt_disputes_no_finding_of_todays() {
    let (mut p, unit, ctx, _) = setup_route(14, true, false).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
    upgrade(&p, 90);
    let old = kept(&p, said(&p, "ready-old", HEAD, WORDS));
    remake(&p);
    upgrade(&p, 51);
    let finding = answer(&p, &asks(&p)[0], "finding-1", NEON, "findings");
    assert!(finding.place.seq < old.place.seq);
    give(&ctx, &finding).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
    give(&ctx, &old).await;
    assert_eq!((asks(&p).len(), waits(&p)), (1, 1));
    // A Ready of today's EVT does.
    give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    asks_again(&p, &finding);
    assert_eq!(waits(&p), 1);
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// An earlier version can have folded a second reviewer's finding while the note of
/// the first stood, at the same place of another EVT. Both EVTs have gone since.
#[tokio::test]
async fn a_note_of_one_finding_tells_no_other_at_its_place() {
    // A still older version saved no digest of a receipt. Then both say the same.
    for digest in [true, false] {
        let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
        upgrade(&p, 20);
        let _a = p.answer_requests(&unit).await;
        give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
        give(&ctx, &answer(&p, &asks(&p)[0], "first", NEON, "clean")).await;
        let last = answer(&p, &asks(&p)[1], "last", CARBON, "findings");
        give(&ctx, &last).await;
        assert_eq!(all(&p, "note.sendback").len(), 1);
        revise(&p, "coordinator", "doc.coordinator.pool", |v| {
            let seen = &mut v["row"]["proofs"]["seen"];
            assert_eq!(seen["first"]["verdict"], "clean");
            seen["first"]["verdict"] = json!("findings");
            seen["first"]["seq"] = json!(last.place.seq);
            if !digest {
                for id in ["first", "last"] {
                    seen[id].as_object_mut().unwrap().remove("original");
                    seen[id]["evidence"] = json!("P2 `src/a.rs:3`");
                }
            }
        })
        .await;
        unmark(&ctx).await;
        remake(&p);
        give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
        let backs = all(&p, "note.sendback");
        assert_eq!((backs.len(), asks(&p).len()), (2, 2), "{digest}");
        let heading = format!(", receipt at EVT {}:", last.place.seq);
        let named = |note| text(note).matches(&heading).count();
        assert_eq!((named(&backs[0]), named(&backs[1])), (1, 2), "{digest}");
        // The author has both now, so a reviewer is asked for its answer.
        give(&ctx, &said(&p, "ready-3", HEAD, WORDS)).await;
        let sent = (all(&p, "note.sendback").len(), asks(&p).len());
        assert_eq!((sent, waits(&p)), ((2, 3), 0), "{digest}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// Roles sends a Ready at a passed head with new words and the same pass, and asks
/// for no build (#8135). The reviewer's round goes on, and its answer counts.
#[tokio::test]
async fn a_ready_with_other_words_and_the_same_pass_keeps_the_review_round() {
    let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &verdict(&p, RUN, HEAD, |_| ())).await;
    give(&ctx, &stated(&p, "ready-1", "Ready")).await;
    // The first review and then the final one, each with new words while it reads.
    for (n, model) in [NEON, CARBON].into_iter().enumerate() {
        let notes = asks(&p);
        assert_eq!(notes.len(), n + 1);
        give(&ctx, &stated(&p, &format!("words-{n}"), "Other words")).await;
        assert_eq!(asks(&p).len(), n + 1, "{n}");
        assert_eq!(decisions(&p, "review").len(), n + 1, "{n}");
        assert!(asked(&p).is_empty(), "{n}");
        let clean = answer(&p, &notes[n], &format!("clean-{n}"), model, "clean");
        give(&ctx, &clean).await;
    }
    assert_eq!((asks(&p).len(), asked(&p).len()), (2, 1));
    assert!(all(&p, "note.sendback").is_empty());
    assert_eq!(waits(&p), 0);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// After a send-back for findings the same Ready is the head's one dispute.
#[tokio::test]
async fn a_ready_with_the_same_pass_after_findings_is_one_dispute() {
    let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &verdict(&p, RUN, HEAD, |_| ())).await;
    give(&ctx, &stated(&p, "ready-1", "Ready")).await;
    let finding = answer(&p, &asks(&p)[0], "finding-1", NEON, "findings");
    give(&ctx, &finding).await;
    give(&ctx, &stated(&p, "ready-2", WORDS)).await;
    let note = asks_again(&p, &finding);
    // New words while the reviewer answers are no second dispute.
    give(&ctx, &stated(&p, "ready-3", "Other words")).await;
    assert_eq!((asks(&p).len(), waits(&p)), (2, 0));
    give(&ctx, &answer(&p, &note, "answer", NEON, "findings")).await;
    assert_eq!(all(&p, "note.sendback").len(), 2);
    give(&ctx, &stated(&p, "ready-4", WORDS)).await;
    assert_eq!((asks(&p).len(), waits(&p)), (2, 1));
    assert!(asked(&p).is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}
