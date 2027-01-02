//! A failed turn is run again, up to a number of tries (#3645).
use super::*;

fn notes(p: &Player) -> Vec<Message> {
    all(p, "note.assign")
}

/// The implementor's turn on its newest note crashed.
fn crashed(p: &Player, id: &str) -> Message {
    let last = notes(p).pop();
    failed(p, id, |m| {
        if let Some(note) = last {
            m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
        }
    })
}

#[tokio::test]
async fn a_new_evt_continues_the_count_until_a_clean_turn() {
    use super::super::landing::restored::{remake, unmark};
    for (seq, legacy) in [(20, false), (60, false), (20, true)] {
        let (p, _, ctx) = coding().await;
        upgrade(&p, 58);
        let first = crashed(&p, "first");
        assert_eq!(first.place.seq, 60);
        play(&ctx, &first).await;
        let original = decisions(&p, "assign").remove(0);
        if legacy {
            unmark(&ctx).await;
        }
        remake(&p);
        upgrade(&p, seq - 3);
        let stale = crashed(&p, "stale");
        let second = crashed(&p, "second");
        assert_eq!(second.place.seq, seq);
        stopped(&p, &ctx, &second, "evt.coordinator.decision", 0).await;
        for event in [&second, &second, &stale] {
            play(&ctx, event).await;
        }
        let steps = decisions(&p, "assign");
        assert_eq!(steps.len(), 1);
        assert_ne!(steps[0].env.id, original.env.id);
        assert!(reason(&steps[0]).contains("try 2"));
        assert_eq!(notes(&p).len(), 2);
        play(&ctx, &turn(&p, "ended", "clean", |_| ())).await;
        play(&ctx, &crashed(&p, "next")).await;
        assert!(reason(&decisions(&p, "assign")[1]).contains("try 1"));
    }
}

#[tokio::test]
async fn a_crash_gives_one_new_note_and_the_try_after_the_last_one_escalation() {
    let (mut p, unit, ctx) = coding().await;
    let mut ends = Vec::new();
    for n in 1..=3 {
        let end = crashed(&p, &format!("crash-{n}"));
        for _ in 0..2 {
            play(&ctx, &end).await;
            assert_eq!((notes(&p).len(), told(&p).len()), (n, 0));
        }
        ends.push(end);
    }
    let sent = notes(&p);
    let ids: std::collections::BTreeSet<_> = sent.iter().map(|m| &m.env.id).collect();
    assert_eq!(ids.len(), 3);
    let steps = decisions(&p, "assign");
    assert_eq!(steps.len(), 3);
    for ((note, step), end) in sent.iter().zip(&steps).zip(&ends) {
        assert_eq!(json!(note.env.recipient()), worker().unwrap());
        assert_eq!(note.body, sent[0].body);
        assert_eq!(step.body["rule"], "failed-turn-again");
        assert_eq!(step.body["trigger"], end.place.seq);
        assert_eq!(step.body["worker"], worker().unwrap());
        assert_eq!(step.body["note"]["id"], note.env.id);
        let about = note.env.about.as_ref().unwrap();
        assert_eq!(about.step.as_ref(), Some(&step.env.id));
    }

    // A round end alone has no note, and does not set the count back.
    let alone = turn(&p, "ended", "alone", |m| m.body["notes"] = json!([]));
    play(&ctx, &alone).await;
    let last = crashed(&p, "crash-4");
    for m in [&last, &last, &ends[0], &ends[2]] {
        play(&ctx, m).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (3, 1));
    }
    let said = told(&p).remove(0);
    assert_eq!(said.body["rule"], "turn-failed");
    assert_eq!(said.body["to"], "controller");
    assert!(reason(&said).contains("crash-4"));
    assert!(reason(&said).contains("after 3 new tries"));

    // A clean turn does.
    let clean = turn(&p, "ended", "clean-1", |_| ());
    play(&ctx, &clean).await;
    let next = crashed(&p, "crash-5");
    for m in [&next, &next, &last] {
        play(&ctx, m).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (4, 1));
    }
    assert!(all(&p, "req.bridge.bind").is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_reviewers_crash_repeats_its_request_until_the_last_try() {
    let (mut p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    let mut ask = first.clone();
    for n in 1..=3 {
        let end = reviewer_failed(&p, &format!("crash-{n}"), &ask);
        for _ in 0..2 {
            play(&ctx, &end).await;
            assert_eq!((asks(&p).len(), told(&p).len()), (n + 1, 0));
        }
        let next = asks(&p).pop().unwrap();
        assert_ne!(next.env.id, ask.env.id);
        assert_eq!(next.env.recipient(), first.env.recipient());
        assert_eq!(next.body["review"], first.body["review"]);
        ask = next;
    }
    // The same binding all along.
    assert_eq!(all(&p, "req.bridge.bind").len(), 1);
    let last = reviewer_failed(&p, "crash-4", &ask);
    for _ in 0..2 {
        play(&ctx, &last).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (4, 1));
    }
    assert_eq!(told(&p)[0].body["rule"], "turn-failed");
    assert!(notes(&p).is_empty());
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

const REFUSED: &str = "This content was flagged for possible risk.";

/// The provider refused the turn, which only v3 can say.
fn refused(m: &mut Message) {
    m.env.v = 3;
    m.body["ending"] = json!({"kind":"refused","why":REFUSED});
}

#[tokio::test]
async fn a_refused_turn_is_run_again_and_the_second_one_is_told() {
    let (mut p, unit, ctx) = coding().await;
    for n in 1..=2 {
        let last = notes(&p).pop();
        let end = failed(&p, &format!("refused-{n}"), |m| {
            if let Some(note) = last {
                m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
            }
            refused(m);
        });
        for _ in 0..2 {
            play(&ctx, &end).await;
            let out = (notes(&p).len(), told(&p).len());
            assert_eq!(out, (1, n / 2));
        }
    }
    let said = told(&p).remove(0);
    assert_eq!(said.body["rule"], "turn-failed");
    assert_eq!(said.body["to"], "controller");
    let why = reason(&said);
    assert!(why.contains("ending refused"), "{why}");
    assert!(why.contains(REFUSED), "{why}");
    // No account is held back for it.
    assert_eq!(quota::waiting(&ctx).await, 0);
    assert!(all(&p, "req.bridge.bind").is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_reviewers_refused_turn_repeats_its_request_on_the_same_binding() {
    let (p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    let end = reviewer_turn(&p, "failed", "refused-1", &first, refused);
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
    }
    let next = asks(&p).pop().unwrap();
    assert_eq!(next.env.recipient(), first.env.recipient());
    assert_eq!(next.body["review"], first.body["review"]);
    assert_eq!(all(&p, "req.bridge.bind").len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn recovering_a_sent_retry_clears_only_the_superseded_order() {
    let mut uninterrupted = None;
    for (cut, busy_retry) in [(false, false), (true, false), (true, true)] {
        let (p, unit, ctx, first) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        let end = reviewer_turn(&p, "failed", "refused-1", &first, refused);
        if cut {
            stopped(&p, &ctx, &end, "review-inbox-ack", 0).await;
        } else {
            play(&ctx, &end).await;
        }
        assert_eq!(asks(&p).len(), 2);
        let next = asks(&p).pop().unwrap();
        if busy_retry {
            let busy = reviewer_turn(&p, "ended", "busy-2", &next, in_use);
            play(&ctx, &busy).await;
        }
        play(&ctx, &end).await;
        let row = row::saved(&ctx).await;
        let routing = &row["routing"];
        assert_eq!(routing["review"]["sent"], true);
        if busy_retry {
            assert_eq!(routing["quota"]["order"], routing["review"]["id"]);
            assert!(routing["quota"]["pause"].is_object());
        } else {
            assert!(routing["quota"].is_null());
        }
        let (counting, calls) = altered::counted(&ctx);
        play(&counting, &changed(900)).await;
        if !busy_retry {
            let calls = calls.lock().unwrap();
            let routed = calls
                .iter()
                .filter(|call| *call == "doc_get_at doc.rules.rules")
                .count();
            // Policy can read a retained revision more than once. Recovery
            // must add no work compared with uninterrupted delivery.
            assert!(routed > 0);
            if cut {
                assert_eq!(Some(routed), uninterrupted);
            } else {
                uninterrupted = Some(routed);
            }
        }
        assert_eq!(asks(&p).len(), 2);
        assert_eq!(decisions(&p, "review").len(), 2);
        assert!(answering.findings().is_empty());
    }
}

/// The turn that moved the head from HEAD to NEXT.
fn next_writer() -> Message {
    let mut w = writer(0);
    w.body["id"] = json!("20261220T090000Z-next");
    w.body["start_head"] = json!(HEAD);
    w.body["end_head"] = json!(NEXT);
    w.body["family"] = json!("gpt");
    w
}

/// The forge states NEXT, then its `writer` ends if it has not yet, then its
/// Ready comes.
async fn next_head(p: &Player, ctx: &Ctx, writer: Option<Message>) {
    let mut push = pr(0, "synchronized-with-files", NEXT, Some(12));
    push.body["files"] = pr(0, "opened-with-files", HEAD, Some(12)).body["files"].clone();
    push.body["whole"] = json!(true);
    let mut events = vec![
        push,
        pr(0, "read", NEXT, Some(12)),
        pr(0, "unlabelled", NEXT, None),
    ];
    events.extend(writer);
    events.push(ready(0, NEXT, Some(40)));
    for (i, mut m) in events.into_iter().enumerate() {
        m.env.id = format!("next-head-{i}");
        inject(p, &mut m);
        play(ctx, &m).await;
    }
}

/// The reviewer's turn for this request found no such head.
fn head_gone(m: &mut Message) {
    not_prepared(m);
    m.body["error"] = json!("pushed head not found");
}

/// #8162: the newest Ready is at another head, so the failure is not counted.
#[tokio::test]
async fn a_superseded_checkout_failure_does_not_offer_again_for_the_queued_review() {
    let (mut p, unit, ctx, first) = quota::reviewing(false).await;
    let answering = p.answer_requests(&unit).await;
    next_head(&p, &ctx, Some(next_writer())).await;
    let notes = asks(&p);
    assert_eq!(notes.len(), 2, "{:?}", one(&ctx).await.choice);
    let replacement = &notes[1];
    assert_eq!(
        replacement.env.about.as_ref().unwrap().head.as_deref(),
        Some(NEXT)
    );
    assert_eq!(replacement.env.recipient(), first.env.recipient());

    let gone = reviewer_turn(&p, "ended", "checkout", &first, head_gone);
    for _ in 0..2 {
        play(&ctx, &gone).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
    }
    assert!(all(&p, "note.escalate").is_empty());

    // The same failure at the standing head is the first one that counts.
    let standing = reviewer_turn(&p, "ended", "standing-1", replacement, head_gone);
    for m in [&standing, &standing, &gone] {
        play(&ctx, m).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (3, 0));
    }
    let again = asks(&p).pop().unwrap();
    let about = again.env.about.as_ref().unwrap();
    assert_eq!(about.head.as_deref(), Some(NEXT));
    let second = reviewer_turn(&p, "ended", "standing-2", &again, head_gone);
    for m in [&second, &second, &gone] {
        play(&ctx, m).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (3, 1));
    }
    let said = told(&p).remove(0);
    assert!(reason(&said).contains("2 in a row"), "{}", reason(&said));
    // The seat's own series has these two as well, one fewer than it reports.
    let mut series = decisions(&p, "escalate");
    series.retain(|m| m.body["rule"] == "seat-failures");
    assert!(series.is_empty(), "{series:?}");
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// #8162: the author pushed, and its Ready is still to come.
#[tokio::test]
async fn a_checkout_failure_after_a_push_is_superseded_before_the_next_ready() {
    let (p, unit, ctx, first) = quota::reviewing(false).await;
    let answering = p.answer_requests(&unit).await;
    let mut push = pr(0, "synchronized-with-files", NEXT, Some(12));
    push.body["whole"] = json!(true);
    push.env.id = "pushed".into();
    inject(&p, &mut push);
    play(&ctx, &push).await;

    let gone = reviewer_turn(&p, "ended", "checkout", &first, head_gone);
    for _ in 0..2 {
        play(&ctx, &gone).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (1, 0));
    }
    next_head(&p, &ctx, Some(next_writer())).await;
    let notes = asks(&p);
    assert_eq!(notes.len(), 2, "{:?}", one(&ctx).await.choice);
    let about = notes[1].env.about.as_ref().unwrap();
    assert_eq!(about.head.as_deref(), Some(NEXT));
    play(&ctx, &gone).await;
    assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
    assert!(all(&p, "note.escalate").is_empty());
    assert!(answering.findings().is_empty());
}

/// #8162: without proof that the head is superseded the failure stays.
#[tokio::test]
async fn a_checkout_failure_with_an_unread_note_or_a_merged_change_is_told() {
    for merged in [false, true] {
        let (p, unit, ctx, first) = quota::reviewing(false).await;
        let answering = p.answer_requests(&unit).await;
        next_head(&p, &ctx, Some(next_writer())).await;
        if merged {
            let mut merge = pr(0, "merged", NEXT, None);
            merge.env.id = "merged".into();
            inject(&p, &mut merge);
            play(&ctx, &merge).await;
        }
        let gone = reviewer_turn(&p, "ended", "checkout", &first, |m| {
            head_gone(m);
            if !merged {
                let lost = json!({"id":"note-lost","kind":"review"});
                m.body["notes"].as_array_mut().unwrap().push(lost);
            }
        });
        play(&ctx, &gone).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 1), "{merged}");
        let said = told(&p).remove(0);
        assert!(reason(&said).contains("pushed head not found"));
        assert!(answering.findings().is_empty());
    }
}

const PTY: &str = "failed to create PTY: open /dev/ptmx: permission denied";

fn reviewer_error(p: &Player, id: &str, ask: &Message, error: &str) -> Message {
    reviewer_turn(p, "failed", id, ask, |m| {
        m.body["error"] = json!(error);
        m.body["ending"] = json!({"kind":"crashed","exit":1,"why":error});
    })
}

/// #5302: a review that fails for the same reason twice stops and is shown.
#[tokio::test]
async fn a_review_that_fails_for_the_same_reason_twice_stops_and_is_told() {
    let (mut p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    let one = reviewer_error(&p, "pty-1", &first, PTY);
    for _ in 0..2 {
        play(&ctx, &one).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
    }
    let next = asks(&p).pop().unwrap();
    let two = reviewer_error(&p, "pty-2", &next, PTY);
    for m in [&two, &two, &one] {
        play(&ctx, m).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 1));
    }
    let said = told(&p).remove(0);
    assert_eq!(said.body["rule"], "turn-failed");
    assert_eq!(said.body["to"], "controller");
    assert_eq!(said.body["trigger"], two.place.seq);
    let step = format!("override step demo#12 review --pr 40 --head {HEAD}");
    for part in [
        "pty-2",
        "failed for the same reason (2 times)",
        "it is not run again",
        step.as_str(),
        PTY,
    ] {
        assert!(reason(&said).contains(part), "{part}: {}", reason(&said));
    }
    // A further failure with the same reason stays stopped until a clean turn.
    let three = reviewer_error(&p, "pty-3", &next, PTY);
    play(&ctx, &three).await;
    assert_eq!((asks(&p).len(), told(&p).len()), (2, 2));
    assert!(
        reason(&told(&p)[1]).contains("failed for the same reason (3 times)"),
        "{}",
        reason(&told(&p)[1])
    );
    let text = why(&p, &ctx, &said).await;
    for part in ["failed for the same reason (2 times)", PTY, step.as_str()] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert_eq!(all(&p, "req.bridge.bind").len(), 1);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_review_that_fails_for_different_reasons_retries_until_one_repeats_or_tries_run_out() {
    // A reason that repeats after a different failure stops on its second turn.
    {
        let (p, unit, ctx, first) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &reviewer_error(&p, "err-1", &first, "first failure")).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
        let second = asks(&p).pop().unwrap();
        play(
            &ctx,
            &reviewer_error(&p, "err-2", &second, "second failure"),
        )
        .await;
        assert_eq!((asks(&p).len(), told(&p).len()), (3, 0));
        let third = asks(&p).pop().unwrap();
        play(&ctx, &reviewer_error(&p, "err-3", &third, "first failure")).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (3, 1));
        let said = told(&p).remove(0);
        assert!(
            reason(&said).contains("failed for the same reason (2 times)"),
            "{}",
            reason(&said)
        );
        assert!(reason(&said).contains("first failure"), "{}", reason(&said));
        assert!(answering.findings().is_empty());
    }

    // Distinct reasons still retry up to `failed_turn_tries`.
    {
        let (p, unit, ctx, first) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        let mut ask = first;
        for n in 1..=3 {
            let err = format!("distinct failure {n}");
            play(&ctx, &reviewer_error(&p, &format!("d-{n}"), &ask, &err)).await;
            assert_eq!((asks(&p).len(), told(&p).len()), (n + 1, 0));
            ask = asks(&p).pop().unwrap();
        }
        play(&ctx, &reviewer_error(&p, "d-4", &ask, "distinct failure 4")).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (4, 1));
        let said = told(&p).remove(0);
        assert!(
            reason(&said).contains("after 3 new tries in a row"),
            "{}",
            reason(&said)
        );
        assert!(!reason(&said).contains("same reason"), "{}", reason(&said));
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_review_that_is_refused_or_hits_the_same_limit_twice_stops() {
    // Provider refusal (`ending.why` with no `error` field), despite differing progress.
    {
        let (p, unit, ctx, first) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        let one = reviewer_turn(&p, "failed", "refused-1", &first, |m| {
            refused(m);
            m.body["progress"] = json!("reading diff");
        });
        play(&ctx, &one).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
        let next = asks(&p).pop().unwrap();
        let two = reviewer_turn(&p, "failed", "refused-2", &next, |m| {
            refused(m);
            m.body["progress"] = json!("checking tests");
        });
        play(&ctx, &two).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 1));
        let said = told(&p).remove(0);
        assert!(
            reason(&said).contains("failed for the same reason (2 times)"),
            "{}",
            reason(&said)
        );
        assert!(reason(&said).contains(REFUSED), "{}", reason(&said));
        assert!(answering.findings().is_empty());
    }

    // A different limit retries. The second occurrence of either limit stops.
    for last in ["time", "memory"] {
        let (p, unit, ctx, first) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        let limit = |id: &str, ask: &Message, kind: &str| {
            reviewer_turn(&p, "failed", id, ask, |m| {
                m.body["ending"] = json!({"kind":"limit","limit":kind});
            })
        };
        play(&ctx, &limit("lim-1", &first, "time")).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
        let second = asks(&p).pop().unwrap();
        play(&ctx, &limit("lim-2", &second, "memory")).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (3, 0));
        let third = asks(&p).pop().unwrap();
        play(&ctx, &limit("lim-3", &third, last)).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (3, 1));
        let said = told(&p).remove(0);
        assert!(
            reason(&said).contains("failed for the same reason (2 times)"),
            "{}",
            reason(&said)
        );
        assert!(answering.findings().is_empty());
        check_follow_up(&p, &ctx, "it is not run again").await;
    }

    // A structured limit ending and a free-text error `"limit:time"` do not collide.
    {
        let (p, unit, ctx, first) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        let time_limit = reviewer_turn(&p, "failed", "lim-time", &first, |m| {
            m.body["ending"] = json!({"kind":"limit","limit":"time"});
        });
        play(&ctx, &time_limit).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
        let second = asks(&p).pop().unwrap();
        play(&ctx, &reviewer_error(&p, "txt-1", &second, "limit:time")).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (3, 0));
        let third = asks(&p).pop().unwrap();
        play(&ctx, &reviewer_error(&p, "txt-2", &third, "limit:time")).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (3, 1));
        assert!(
            reason(&told(&p)[0]).contains("failed for the same reason (2 times)"),
            "{}",
            reason(&told(&p)[0])
        );
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_review_prep_failure_across_an_intervening_busy_turn_stops_on_same_reason() {
    // Same `prep-failed` error across an intervening `busy` turn stops on the second one.
    {
        let (mut p, unit, ctx, first) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        play(
            &ctx,
            &reviewer_turn(&p, "ended", "prep-1", &first, not_prepared),
        )
        .await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
        let second = asks(&p).pop().unwrap();
        play(&ctx, &reviewer_turn(&p, "ended", "busy-1", &second, in_use)).await;
        rerun::after(&p, &ctx, 60, true).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (3, 0));
        let third = asks(&p).pop().unwrap();
        play(
            &ctx,
            &reviewer_turn(&p, "ended", "prep-2", &third, not_prepared),
        )
        .await;
        assert_eq!((asks(&p).len(), told(&p).len()), (3, 1));
        let said = told(&p).remove(0);
        assert_eq!(said.body["rule"], "turn-failed");
        let step = format!("override step demo#12 review --pr 40 --head {HEAD}");
        for part in [
            "prep-2",
            "failed for the same reason (2 times), outcome prep-failed: it is not run again",
            step.as_str(),
            NO_CHECKOUT,
        ] {
            assert!(reason(&said).contains(part), "{part}: {}", reason(&said));
        }
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }

    // Distinct `prep-failed` errors separated by `busy` still retry.
    {
        let (p, unit, ctx, first) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        play(
            &ctx,
            &reviewer_turn(&p, "ended", "prep-1", &first, |m| {
                not_prepared(m);
                m.body["error"] = json!("prep error one");
            }),
        )
        .await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
        let second = asks(&p).pop().unwrap();
        play(&ctx, &reviewer_turn(&p, "ended", "busy-1", &second, in_use)).await;
        rerun::after(&p, &ctx, 60, true).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (3, 0));
        let third = asks(&p).pop().unwrap();
        play(
            &ctx,
            &reviewer_turn(&p, "ended", "prep-2", &third, |m| {
                not_prepared(m);
                m.body["error"] = json!("prep error two");
            }),
        )
        .await;
        assert_eq!((asks(&p).len(), told(&p).len()), (4, 0));
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_clean_review_turn_resets_same_reason_counts_and_busy_does_not() {
    // A `busy` turn in between does not reset the recorded failure reason.
    {
        let (p, unit, ctx, first) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &reviewer_error(&p, "pty-1", &first, PTY)).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
        let second = asks(&p).pop().unwrap();
        play(&ctx, &reviewer_turn(&p, "ended", "busy-1", &second, in_use)).await;
        rerun::after(&p, &ctx, 60, true).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (3, 0));
        let third = asks(&p).pop().unwrap();
        play(&ctx, &reviewer_error(&p, "pty-2", &third, PTY)).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (3, 1));
        assert!(
            reason(&told(&p)[0]).contains("failed for the same reason (2 times)"),
            "{}",
            reason(&told(&p)[0])
        );
        assert!(answering.findings().is_empty());
    }

    // A clean turn resets the failure reason counts.
    {
        let (p, unit, ctx, first) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &reviewer_error(&p, "pty-1", &first, PTY)).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
        let second = asks(&p).pop().unwrap();
        play(
            &ctx,
            &reviewer_turn(&p, "ended", "clean-1", &second, |_| ()),
        )
        .await;
        play(&ctx, &reviewer_error(&p, "pty-2", &second, PTY)).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (3, 0));
        let third = asks(&p).pop().unwrap();
        play(&ctx, &reviewer_error(&p, "pty-3", &third, PTY)).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (3, 1));
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn an_idle_end_is_told_from_v3_as_from_v2() {
    for v in [2, 3] {
        let (p, _, ctx) = coding().await;
        play(&ctx, &idle(&p, "idle-1", |m| m.env.v = v)).await;
        let said = told(&p);
        assert_eq!(said.len(), 1, "v{v}");
        assert_eq!(said[0].body["rule"], "worker-stalled", "v{v}");
    }
}

#[tokio::test]
async fn the_number_of_tries_is_a_setting() {
    let file = HostFile::new("failed-turns");
    for tries in [0, 1] {
        file.set(&format!("failed_turn_tries = {tries}"));
        let (p, _, ctx) = coding().await;
        let d = file.start(service());
        for n in 1..=2 {
            let end = crashed(&p, &format!("crash-{n}"));
            assert_eq!(d.handle(&ctx, &end).await, Handled::Done);
        }
        assert_eq!((notes(&p).len(), told(&p).len()), (tries, 2 - tries));
    }
}

#[tokio::test]
async fn a_cut_at_any_write_gives_one_note_and_one_decision() {
    for (point, after) in [
        (POOL, 0),
        (POOL, 1),
        ("assign-inbox", 0),
        ("assign-inbox-ack", 0),
        ("evt.coordinator.decision", 0),
    ] {
        let (p, _, ctx) = coding().await;
        let end = crashed(&p, "crash-1");
        stopped(&p, &ctx, &end, point, after).await;
        for _ in 0..2 {
            play(&ctx, &end).await;
        }
        let out = (notes(&p).len(), decisions(&p, "assign").len());
        assert_eq!(out, (1, 1), "{point} {after}");
        assert!(told(&p).is_empty(), "{point} {after}");
    }
}

/// Its work is done, or another binding has it.
#[tokio::test]
async fn a_turn_with_nothing_to_repeat_is_told_at_once() {
    for how in ["ready", "rebound", "no-note"] {
        let (p, unit, ctx) = coding().await;
        let answering = p.answer_requests(&unit).await;
        match how {
            "ready" => {
                let mut m = ready(0, HEAD, None);
                m.env.id = "ready-1".into();
                inject(&p, &mut m);
                play(&ctx, &m).await;
            }
            "rebound" => {
                revise(&p, "bridge.host-a", IMPL, |d| {
                    let next = json!({"number":2,"host":"host-a","account":"claude-b",
                        "model":"model-a"});
                    d["bindings"].as_array_mut().unwrap().push(next);
                })
                .await;
            }
            _ => (),
        }
        let end = failed(&p, "crash-1", |m| {
            if how == "no-note" {
                m.body["notes"] = json!([]);
            }
        });
        for _ in 0..2 {
            play(&ctx, &end).await;
            assert_eq!((notes(&p).len(), told(&p).len()), (0, 1), "{how}");
        }
        assert!(answering.findings().is_empty());
    }
}

fn on_purpose(m: &mut Message) {
    m.body["ending"] = json!({"kind":"controller-ended","reason":"the build is stuck"});
}

/// What `why` prints of the task, with its timeline folded through this decision.
async fn why(p: &Player, ctx: &Ctx, said: &Message) -> String {
    let (at, id) = (said.place.seq, &said.env.id);
    let doc = json!({"repo":"demo","issue":12,"folded":{"place":at,"id":id},
        "rows":[{"place":at,"id":id,"kind":said.env.kind,"sender":said.env.sender,
            "at":"20261219T090000Z","state":"QUEUED"}]});
    let state = p.connect("state");
    let key = "doc.state.timeline.demo.12";
    state.doc_create(key, doc).await.unwrap();
    let task = serde_json::from_value(json!({"repo":"demo","issue":12})).unwrap();
    let (done, _) = hgl_ai_coordinator::why::why(ctx.hub.as_ref(), &task, &Default::default())
        .await
        .unwrap();
    done.text
}

#[tokio::test]
async fn a_turn_ended_on_purpose_is_not_run_again_until_an_assign() {
    use crate::step::{assign, request, set_aside, take};
    let (mut p, unit, ctx) = coding().await;
    let end = failed(&p, "ended-1", on_purpose);
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (0, 1));
    }

    let mut ask = request("ov-1", 12, assign());
    ask.body["item"]["repo"] = json!("demo");
    set_aside(take(&ctx, &ask).await);
    let sent = notes(&p);
    assert_eq!(sent.len(), 1);
    assert_eq!(json!(sent[0].env.recipient()), worker().unwrap());
    assert_eq!(decisions(&p, "assign")[0].body["rule"], "override");
    // The end that comes again takes nothing back and adds nothing.
    play(&ctx, &end).await;
    assert_eq!((notes(&p).len(), told(&p).len()), (1, 1));

    let text = why(&p, &ctx, &told(&p)[0]).await;
    for part in [
        "a person or the controller ended turn",
        "waits for an assign or a note",
        "the build is stuck",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_review_ended_on_purpose_is_not_asked_again() {
    let (p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    let end = reviewer_turn(&p, "failed", "ended-1", &first, on_purpose);
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (1, 1));
    }
    let said = told(&p).remove(0);
    let step = format!("override step demo#12 review --pr 40 --head {HEAD}");
    for part in ["a person or the controller ended turn", step.as_str()] {
        assert!(reason(&said).contains(part), "{part}: {}", reason(&said));
    }
    assert!(!reason(&said).contains("assign"), "{}", reason(&said));
    assert!(answering.findings().is_empty());
}

/// Its Ready goes on through review, so the task waits for nobody.
#[tokio::test]
async fn a_turn_ended_on_purpose_with_its_ready_in_hand_asks_for_no_assign() {
    let (p, unit, ctx) = coding().await;
    let answering = p.answer_requests(&unit).await;
    let mut m = ready(0, HEAD, None);
    m.env.id = "ready-1".into();
    inject(&p, &mut m);
    play(&ctx, &m).await;
    let end = failed(&p, "ended-1", on_purpose);
    play(&ctx, &end).await;
    assert_eq!((notes(&p).len(), told(&p).len()), (0, 1));
    let said = told(&p).remove(0);
    assert!(reason(&said).contains("it is not run again"));
    assert!(!reason(&said).contains("waits for"), "{}", reason(&said));
    assert!(answering.findings().is_empty());
}

const NO_CHECKOUT: &str = "no checkout for demo#12";

/// Roles could not prepare the turn, so it states no head and no `idle`.
fn not_prepared(m: &mut Message) {
    let b = m.body.as_object_mut().unwrap();
    for field in ["start_head", "end_head", "forge_has"] {
        b.remove(field);
    }
    b.insert("outcome".into(), json!("prep-failed"));
    b.insert("error".into(), json!(NO_CHECKOUT));
}

/// The implementor's turn on its newest note was not prepared.
fn unprepared(p: &Player, id: &str) -> Message {
    let last = notes(p).pop();
    turn(p, "ended", id, |m| {
        if let Some(note) = last {
            m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
        }
        not_prepared(m);
    })
}

/// #4419: nothing else runs it again or tells anyone.
#[tokio::test]
async fn a_second_unprepared_turn_in_a_row_is_told_and_an_assign_starts_the_worker() {
    use crate::step::{assign, over, request, set_aside, take};
    let (mut p, unit, ctx) = coding().await;
    let first = unprepared(&p, "prep-1");
    for _ in 0..2 {
        play(&ctx, &first).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (1, 0));
    }
    assert_eq!(decisions(&p, "assign")[0].body["rule"], "failed-turn-again");
    let second = unprepared(&p, "prep-2");
    for m in [&second, &second, &first] {
        play(&ctx, m).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (1, 1));
    }
    let said = told(&p).remove(0);
    assert_eq!(said.body["rule"], "turn-failed");
    assert_eq!(said.body["to"], "controller");
    assert_eq!(said.body["trigger"], second.place.seq);
    for part in [
        "prep-2",
        "ended prep-failed, 2 in a row",
        "hgl-ai coordinator override step demo#12 assign --reason TEXT",
        NO_CHECKOUT,
    ] {
        assert!(reason(&said).contains(part), "{part}: {}", reason(&said));
    }

    over(&p, &notes(&p)[0]).await;
    let mut ask = request("ov-1", 12, assign());
    ask.body["item"]["repo"] = json!("demo");
    set_aside(take(&ctx, &ask).await);
    let sent = notes(&p);
    assert_eq!(sent.len(), 2);
    assert_eq!(json!(sent[1].env.recipient()), worker().unwrap());
    play(&ctx, &second).await;
    assert_eq!((notes(&p).len(), told(&p).len()), (2, 1));
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_turn_that_ran_sets_the_count_of_unprepared_ones_back() {
    for (between, sent) in [("clean", 2), ("crash", 3)] {
        let (p, _, ctx) = coding().await;
        play(&ctx, &unprepared(&p, "prep-1")).await;
        let ran = match between {
            "clean" => turn(&p, "ended", "ran-1", |_| ()),
            _ => crashed(&p, "ran-1"),
        };
        play(&ctx, &ran).await;
        play(&ctx, &unprepared(&p, "prep-2")).await;
        let out = (notes(&p).len(), told(&p).len());
        assert_eq!(out, (sent, 0), "{between}");
        play(&ctx, &unprepared(&p, "prep-3")).await;
        let out = (notes(&p).len(), told(&p).len());
        assert_eq!(out, (sent, 1), "{between}");
    }
}

#[tokio::test]
async fn a_reviewers_second_unprepared_turn_names_the_review_step() {
    let (p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    let end = reviewer_turn(&p, "ended", "prep-1", &first, not_prepared);
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
    }
    let next = asks(&p).pop().unwrap();
    let end = reviewer_turn(&p, "ended", "prep-2", &next, not_prepared);
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 1));
    }
    let said = told(&p).remove(0);
    let step = format!("override step demo#12 review --pr 40 --head {HEAD}");
    for part in [step.as_str(), NO_CHECKOUT] {
        assert!(reason(&said).contains(part), "{part}: {}", reason(&said));
    }
    assert!(answering.findings().is_empty());
}

/// It states no head, so the head is where the turn before it ended.
#[tokio::test]
async fn an_unprepared_turn_with_its_ready_in_hand_asks_for_no_assign() {
    let (p, unit, ctx) = coding().await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &turn(&p, "ended", "clean-1", |_| ())).await;
    let mut m = ready(0, HEAD, None);
    m.env.id = "ready-1".into();
    inject(&p, &mut m);
    play(&ctx, &m).await;
    play(&ctx, &unprepared(&p, "prep-1")).await;
    assert_eq!((notes(&p).len(), told(&p).len()), (0, 1));
    let said = told(&p).remove(0);
    assert!(reason(&said).contains("it is not run again"));
    assert!(!reason(&said).contains("waits for"), "{}", reason(&said));
    assert!(answering.findings().is_empty());
}

/// Another turn had the task's tree, so nothing of this one ran.
fn in_use(m: &mut Message) {
    not_prepared(m);
    m.body["outcome"] = json!("busy");
    m.body["error"] = json!("in-use");
    m.body["can_write"] = json!(false);
    m.body["family"] = Value::Null;
    m.body.as_object_mut().unwrap().remove("model");
}

/// The implementor's turn on its newest note ended `busy`.
fn busy(p: &Player, id: &str) -> Message {
    let last = notes(p).pop();
    turn(p, "ended", id, |m| {
        if let Some(note) = last {
            m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
        }
        in_use(m);
    })
}

/// What `why` shows of the last wait.
fn waits(p: &Player) -> String {
    let mut parks = decisions(p, "park");
    parks.retain(|m| m.body["rule"] == "not-run");
    reason(parks.last().unwrap()).to_owned()
}

#[tokio::test]
async fn a_busy_sendback_is_retired_when_the_pr_merges() {
    let (p, unit, ctx, first) = quota::reviewing(false).await;
    let answering = p.answer_requests(&unit).await;
    let mut finding = receipt(&first, 0, NEON, "findings");
    finding.env.id = "finding-1".into();
    inject(&p, &mut finding);
    play(&ctx, &finding).await;
    let back = all(&p, "note.sendback").pop().unwrap();
    let end = turn(&p, "ended", "busy-back", |m| {
        in_use(m);
        m.body["notes"] = json!([{"id":back.env.id,"kind":"sendback"}]);
    });
    play(&ctx, &end).await;
    assert!(waits(&p).contains("ended busy"));

    let mut merged = pr(0, "merged", HEAD, None);
    inject(&p, &mut merged);
    play(&ctx, &merged).await;
    let mut closed = event("forge/evt.forge.issue.v1.examples/ok/closed", 0);
    closed.env.id = "busy-back-issue-closed".into();
    closed.env.about.as_mut().unwrap().repo = Some("demo".into());
    closed.body["number"] = json!(12);
    inject(&p, &mut closed);
    play(&ctx, &closed).await;
    p.clock.advance(chrono::Duration::seconds(60));
    let mut wake = decisions(&p, "park")
        .into_iter()
        .find(|m| m.body["rule"] == "not-run")
        .unwrap();
    wake.env.id = "busy-back-due".into();
    wake.body["rule"] = json!("run-again");
    wake.body["action"] = json!("again");
    inject(&p, &mut wake);
    for _ in 0..2 {
        play(&ctx, &wake).await;
    }
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert!(
        decisions(&p, "assign")
            .iter()
            .all(|m| m.body["rule"] != "failed-turn-again")
    );
    assert!(answering.findings().is_empty());
}

/// #5040: nothing else runs it again or tells anyone.
#[tokio::test]
async fn a_busy_turn_is_tried_again_after_a_wait_and_the_last_one_is_told() {
    let (mut p, unit, ctx) = coding().await;
    for (n, wait) in [60, 120, 240].into_iter().enumerate() {
        let end = busy(&p, &format!("busy-{n}"));
        play(&ctx, &end).await;
        p.clock.advance(chrono::Duration::seconds(wait - 1));
        play(&ctx, &end).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (n, 0));
        let why = waits(&p);
        let of = format!("try {} of 3", n + 1);
        for part in ["ended busy (in-use)", of.as_str()] {
            assert!(why.contains(part), "{part}: {why}");
        }
        rerun::after(&p, &ctx, 1, true).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (n + 1, 0));
        let wake = decisions(&p, "again")
            .into_iter()
            .rfind(|m| m.body["rule"] == "run-again")
            .unwrap();
        assert!(reason(&wake).contains("turn"), "{}", reason(&wake));
        let step = decisions(&p, "assign").pop().unwrap();
        assert_eq!(step.body["rule"], "failed-turn-again");
        assert_eq!(step.body["trigger"], end.place.seq);
        assert!(reason(&step).contains("ended busy"), "{}", reason(&step));
    }
    let last = busy(&p, "busy-last");
    for _ in 0..2 {
        play(&ctx, &last).await;
        p.clock.advance(chrono::Duration::days(1));
        assert_eq!((notes(&p).len(), told(&p).len()), (3, 1));
    }
    let said = told(&p).remove(0);
    assert_eq!(said.body["rule"], "turn-failed");
    assert_eq!(said.body["to"], "controller");
    for part in [
        "ended busy, 4 times",
        "in-use",
        "hgl-ai coordinator override step demo#12 assign --reason TEXT",
    ] {
        assert!(reason(&said).contains(part), "{part}: {}", reason(&said));
    }
    assert!(all(&p, "req.bridge.bind").is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_reviewers_busy_turn_repeats_its_request_after_each_wait() {
    let (mut p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    let mut ask = first.clone();
    for (n, wait) in [60, 120, 240].into_iter().enumerate() {
        let end = reviewer_turn(&p, "ended", &format!("busy-{n}"), &ask, in_use);
        play(&ctx, &end).await;
        p.clock.advance(chrono::Duration::seconds(wait - 1));
        play(&ctx, &end).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (n + 1, 0));
        rerun::after(&p, &ctx, 1, true).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (n + 2, 0));
        ask = asks(&p).pop().unwrap();
        assert_eq!(ask.env.recipient(), first.env.recipient());
    }
    let last = reviewer_turn(&p, "ended", "busy-last", &ask, in_use);
    for _ in 0..2 {
        play(&ctx, &last).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (4, 1));
    }
    let step = format!("override step demo#12 review --pr 40 --head {HEAD}");
    let said = told(&p).remove(0);
    assert!(reason(&said).contains(&step), "{}", reason(&said));
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// It took in no note, so there is no request to repeat.
#[tokio::test]
async fn a_busy_round_end_alone_is_told_only_if_no_turn_is_to_come() {
    for waiting in [true, false] {
        let (p, _, ctx) = coding().await;
        if waiting {
            play(&ctx, &busy(&p, "busy-1")).await;
        }
        let alone = turn(&p, "ended", "alone", |m| {
            in_use(m);
            m.body["notes"] = json!([]);
        });
        for _ in 0..2 {
            play(&ctx, &alone).await;
            let out = (notes(&p).len(), told(&p).len());
            assert_eq!(out, (0, usize::from(!waiting)), "{waiting}");
        }
        if waiting {
            rerun::after(&p, &ctx, 60, true).await;
            assert_eq!((notes(&p).len(), told(&p).len()), (1, 0));
        }
    }
}

#[tokio::test]
async fn an_assign_during_the_wait_takes_the_place_of_the_next_try() {
    use crate::step::{assign, request, set_aside, take};
    let (p, _, ctx) = coding().await;
    let end = busy(&p, "busy-1");
    play(&ctx, &end).await;
    let mut ask = request("ov-1", 12, assign());
    ask.body["item"]["repo"] = json!("demo");
    set_aside(take(&ctx, &ask).await);
    assert_eq!(notes(&p).len(), 1);
    p.clock.advance(chrono::Duration::seconds(60));
    play(&ctx, &end).await;
    assert_eq!((notes(&p).len(), told(&p).len()), (1, 0));
}

/// The tries are those of work that was not run, not those of a failed turn.
#[tokio::test]
async fn the_tries_of_a_busy_turn_are_those_of_work_that_was_not_run() {
    let file = HostFile::new("busy-turns");
    for (tries, escalated) in [(0, 1), (1, 0)] {
        file.set(&format!("failed_turn_tries = 0\nnot_run_tries = {tries}"));
        let (p, _, ctx) = coding().await;
        let d = file.start(service());
        let end = busy(&p, "busy-1");
        assert_eq!(d.handle(&ctx, &end).await, Handled::Done);
        assert_eq!((notes(&p).len(), told(&p).len()), (0, escalated));
    }
}

/// It ran and said that it is blocked, and then another git held up its commit.
#[tokio::test]
async fn a_busy_turn_that_ran_and_spoke_is_not_repeated() {
    let (p, _, ctx) = coding().await;
    play(&ctx, &blocked(&p, "blocked-1", worker())).await;
    let end = turn(&p, "ended", "busy-1", |m| {
        m.body["outcome"] = json!("busy");
        m.body["error"] = json!("no commit: a git is running in the checkout");
        m.body["forge_has"] = json!(false);
        m.body["owed_host"] = json!("host-a");
        m.body.as_object_mut().unwrap().remove("end_head");
    });
    for _ in 0..2 {
        play(&ctx, &end).await;
        p.clock.advance(chrono::Duration::days(1));
    }
    assert_eq!((notes(&p).len(), told(&p).len()), (0, 1));
    assert_eq!(told(&p)[0].body["rule"], "worker-blocked");
    let mut parks = decisions(&p, "park");
    parks.retain(|m| m.body["rule"] == "not-run");
    assert!(parks.is_empty());
}

#[tokio::test]
async fn a_busy_turns_try_that_the_rules_take_back_is_told_and_not_sent() {
    for review in [false, true] {
        let (p, ctx, end, step) = if review {
            let (p, _, ctx, ask) = under_review().await;
            let end = reviewer_turn(&p, "ended", "busy-1", &ask, in_use);
            let step = format!("review --pr 40 --head {HEAD}");
            (p, ctx, end, step)
        } else {
            let (p, _, ctx) = coding().await;
            let end = busy(&p, "busy-1");
            (p, ctx, end, "demo#12 assign --reason TEXT".to_owned())
        };
        let before = (notes(&p).len(), asks(&p).len());
        rerun::allow(&p, 1).await;
        play(&ctx, &end).await;
        rerun::allow(&p, 0).await;
        p.clock.advance(chrono::Duration::seconds(59));
        play(&ctx, &end).await;
        assert!(told(&p).is_empty(), "{review}");
        rerun::after(&p, &ctx, 1, true).await;
        // The controller has it now, also if the rules allow more again.
        rerun::allow(&p, 3).await;
        for _ in 0..2 {
            p.clock.advance(chrono::Duration::seconds(300));
            play(&ctx, &end).await;
        }
        assert_eq!((notes(&p).len(), asks(&p).len()), before, "{review}");
        let said = told(&p);
        assert_eq!(said.len(), 1, "{review}");
        assert_eq!(said[0].body["rule"], "turn-failed");
        assert_eq!(said[0].body["to"], "controller");
        for part in ["no try is left", "in-use", step.as_str()] {
            assert!(
                reason(&said[0]).contains(part),
                "{part}: {}",
                reason(&said[0])
            );
        }
        p.clock.advance(chrono::Duration::days(1));
        play(&ctx, &follow_up_tick(&p, "busy-no-tries")).await;
        let reminders = reminders(&p);
        assert_eq!(reminders.len(), 1, "{review}");
        assert!(reason(&reminders[0]).contains("no try is left"));
    }
}

/// The bridge shows this turn of the implementor under way.
async fn under_way(p: &Player, id: &str, notes: Value, ready: Option<&str>) {
    revise(p, "bridge.host-a", IMPL, |d| {
        d["turn"] = json!({"id":format!("20261220T100000Z-host-a-{id}"),
            "started_at":"20261220T100000Z","notes":notes,"end_id":format!("{id}-end"),
            "binding":1});
        if let Some(by) = ready {
            d["turn"]["override"] = json!(by);
        }
    })
    .await;
}

async fn none_under_way(p: &Player) {
    revise(p, "bridge.host-a", IMPL, |d| {
        d.as_object_mut().unwrap().remove("turn");
    })
    .await;
}

/// #5096: the bridge starts the owed round end alone at once after the turn
/// that another git held up, so often before that turn's end is judged.
#[tokio::test]
async fn a_round_end_that_runs_alone_only_delays_the_one_repeat() {
    for ran_out in [false, true] {
        let (mut p, unit, ctx) = quota::writing(&["claude-b"]).await;
        let answering = p.answer_requests(&unit).await;
        let end = if ran_out {
            quota::author_ran_out(&p)
        } else {
            crashed(&p, "crash-1")
        };
        under_way(&p, "alone", json!([]), None).await;
        let started = turn(&p, "started", "alone", |m| m.body["notes"] = json!([]));
        for m in [&end, &started, &end] {
            play(&ctx, m).await;
            assert_eq!((notes(&p).len(), told(&p).len()), (0, 0), "{ran_out}");
        }

        none_under_way(&p).await;
        let alone = turn(&p, "no-model-round-end-alone", "alone-end", |m| {
            m.body["id"] = json!("20261220T100000Z-host-a-alone");
        });
        for m in [&alone, &alone, &end, &started] {
            play(&ctx, m).await;
            assert_eq!((notes(&p).len(), told(&p).len()), (1, 0), "{ran_out}");
        }
        let steps = decisions(&p, "assign");
        assert_eq!(steps.len(), 1, "{ran_out}");
        // A bind to another account names the event that made it.
        let (rule, by) = if ran_out {
            ("allowance-spent", &alone)
        } else {
            ("failed-turn-again", &end)
        };
        assert_eq!(steps[0].body["rule"], rule);
        assert_eq!(steps[0].body["trigger"], by.place.seq, "{ran_out}");
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// The worker went on: nothing is repeated, whether that turn is seen under way
/// at the failed end or starts while the repeat is kept.
#[tokio::test]
async fn a_later_turn_for_a_note_or_a_ready_takes_the_place_of_the_repeat() {
    for ready in [None, Some("ov-ready-1")] {
        for kept in [false, true] {
            let at = format!("{ready:?} {kept}");
            let (p, _, ctx) = coding().await;
            let end = crashed(&p, "crash-1");
            if kept {
                under_way(&p, "alone", json!([]), None).await;
                play(&ctx, &end).await;
            }
            let taken = match ready {
                None => json!(["note-later"]),
                Some(_) => json!([]),
            };
            under_way(&p, "later", taken, ready).await;
            if !kept {
                play(&ctx, &end).await;
            }
            let started = turn(&p, "started", "later", |m| match ready {
                None => m.body["notes"] = json!([{"id":"note-later","kind":"assign"}]),
                Some(by) => {
                    m.body["notes"] = json!([]);
                    m.body["override"] = json!(by);
                }
            });
            play(&ctx, &started).await;
            none_under_way(&p).await;
            for _ in 0..2 {
                play(&ctx, &end).await;
                assert!(notes(&p).is_empty(), "{at}");
            }
            assert!(decisions(&p, "assign").is_empty(), "{at}");
        }
    }
}

/// The completed turn can be in the bridge history before its events arrive.
#[tokio::test]
async fn a_completed_ready_override_supersedes_an_old_quota_end() {
    for ready in [false, true] {
        let (p, unit, ctx) = quota::writing(&["claude-b"]).await;
        let answering = p.answer_requests(&unit).await;
        let end = quota::author_ran_out(&p);
        let mut later = turn(&p, "ended", "later", |m| m.body["notes"] = json!([]));
        if ready {
            later.body["override"] = json!("ov-ready-1");
        }
        revise(&p, "bridge.host-a", IMPL, |d| {
            d["turns"] = json!([{"body":end.body},{"body":later.body}]);
        })
        .await;
        for _ in 0..2 {
            play(&ctx, &end).await;
            assert_eq!(notes(&p).len(), usize::from(!ready));
            assert_eq!(quota::binds(&p).len(), usize::from(!ready));
        }
        assert_eq!(quota::waiting(&ctx).await, 0);
        assert!(answering.findings().is_empty());
    }
}

/// The head that the author mended the findings with.
const MENDED: &str = "1111111111111111111111111111111111111111";
const UNSENT: &str = "the merge lost lines of main in src/a.rs";

/// The release pass at this head is with the author, in this turn. The bridge's
/// notice of it names the ask that it answers, unless it was `matched` to none.
async fn passed(p: &Player, id: &str, head: &str, matched: bool) -> Value {
    let seat = serde_json::from_value::<Seat>(worker().unwrap()).unwrap();
    let pass = event("roles/note.test.v1.examples/ok/ready-pass", 0);
    let (mut about, mut body) = (pass.env.about.unwrap(), pass.body);
    about.head = Some(head.into());
    body["head"] = json!(head);
    let ask = about.ask.clone().filter(|_| matched);
    let note = format!("pass-{id}");
    let draft = Draft::new("note.test", body).id(note.clone()).about(about);
    let tester = p.connect("tester.tester-a");
    let sent = tester.send_note_to(&seat, draft).await.unwrap();

    let example = "bridge/evt.bridge.note.v1.examples/ok/ended-turn-custom-test-with-ask";
    let mut notice = event(example, 0);
    let turn = format!("20261220T100000Z-host-a-{id}");
    notice.env.id = format!("note-{turn}");
    let about = notice.env.about.as_mut().unwrap();
    (about.repo, about.issue, about.ask) = (Some("demo".into()), Some(12), ask);
    notice.body["note"] = json!(note);
    notice.body["seat"] = worker().unwrap();
    notice.body["task"] = json!({"repo":"demo","issue":12});
    notice.body["turn"] = json!(turn);
    inject(p, &mut notice);
    if matched {
        revise(p, "bridge.host-a", IMPL, |d| d["asks"] = json!([])).await;
    }
    json!({"id":note,"seq":sent.place.seq,"kind":"test","from":"tester"})
}

/// A turn with this release pass, which can write nothing.
fn with_pass(m: &mut Message, row: Value, head: &str) {
    m.body["note"] = json!({"seq":row["seq"],"kind":"test","from":"tester"});
    m.body["notes"] = json!([row]);
    m.body["start_head"] = json!(head);
    m.body["end_head"] = json!(head);
    m.body["can_write"] = json!(false);
}

/// The turn that took in the release pass at this head, and sent no Ready.
async fn unsent_ready(p: &Player, id: &str, head: &str, matched: bool) -> Message {
    let row = passed(p, id, head, matched).await;
    failed(p, id, |m| {
        with_pass(m, row, head);
        m.body["error"] = json!(UNSENT);
    })
}

/// The author's turn on this send-back moved the head and asked for a Ready
/// build, whose ask the bridge has. The note of the send-back is not over yet.
async fn moved(p: &Player, ctx: &Ctx, id: &str, back: &Message, heads: [&str; 2]) {
    revise(p, "bridge.host-a", IMPL, |d| {
        d["asks"] = json!([{"id":"req-0104-7c1e","kind":"build","purpose":"ready",
            "ref":"20261219-085000-4c2a19"}]);
    })
    .await;
    let end = turn(p, "ended", id, |m| {
        m.body["notes"] = json!([{"id":back.env.id,"kind":"sendback"}]);
        m.body["start_head"] = json!(heads[0]);
        m.body["end_head"] = json!(heads[1]);
    });
    play(ctx, &end).await;
}

/// The author has mended the findings, and asked for a Ready build.
async fn mended() -> (Player, UnitToml, Ctx, Message, Answering) {
    let (p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    let mut finding = receipt(&first, 0, NEON, "findings");
    finding.env.id = "finding-1".into();
    inject(&p, &mut finding);
    play(&ctx, &finding).await;
    let back = all(&p, "note.sendback").pop().unwrap();
    moved(&p, &ctx, "mend", &back, [HEAD, MENDED]).await;
    crate::step::over(&p, &back).await;
    (p, unit, ctx, back, answering)
}

/// The one report of a turn that sent no Ready.
fn no_ready_told(p: &Player, end: &Message, head: &str, parts: &[&str]) {
    let said = told(p).pop().unwrap();
    let rule = if parts.contains(&"gets its last request again") {
        "turn-failed-retrying"
    } else {
        "turn-failed"
    };
    assert_eq!(said.body["rule"], rule);
    assert_eq!(said.body["to"], "controller");
    assert_eq!(said.body["trigger"], end.place.seq);
    let about = said.env.about.as_ref().unwrap();
    assert_eq!(about.head.as_deref(), Some(head));
    for part in [head, UNSENT].iter().chain(parts) {
        assert!(reason(&said).contains(part), "{part}: {}", reason(&said));
    }
}

/// #6593: findings, mend, passing build, failed turn, repeated request, new
/// head, Ready. The first turn that sends no Ready is told at once, and its
/// request goes out again. The Ready that the worker's next pass makes starts
/// the review of the new head, also while the repeat is not over.
#[tokio::test]
async fn a_ready_after_a_failed_ready_turn_starts_the_review_of_its_head() {
    for in_force in [true, false] {
        let (mut p, unit, ctx, back, answering) = mended().await;
        let end = unsent_ready(&p, "unsent-1", MENDED, true).await;
        for _ in 0..2 {
            play(&ctx, &end).await;
            let out = (all(&p, "note.sendback").len(), told(&p).len());
            assert_eq!(out, (2, 1));
        }
        no_ready_told(&p, &end, MENDED, &["gets its last request again"]);
        let again = all(&p, "note.sendback").pop().unwrap();
        // It keeps the send-back that it repeats.
        let about = again.env.about.as_ref().unwrap();
        assert_eq!(about.head.as_deref(), Some(HEAD));
        let shown = again.body["text"].as_str().unwrap();
        assert!(shown.starts_with(FAILED));
        assert!(shown.ends_with(back.body["text"].as_str().unwrap()));
        for part in [MENDED, UNSENT, "no Ready of that head went out"] {
            assert!(shown.contains(part), "{part}: {shown}");
        }
        let step = decisions(&p, "assign").pop().unwrap();
        assert_eq!(step.body["rule"], "failed-turn-again");

        moved(&p, &ctx, "next", &again, [MENDED, NEXT]).await;
        if !in_force {
            crate::step::over(&p, &again).await;
        }
        assert_eq!(asks(&p).len(), 1);
        // The pass of that request starts the turn that makes the Ready.
        let row = passed(&p, "sent", NEXT, true).await;
        next_head(&p, &ctx, None).await;
        let notes = asks(&p);
        assert_eq!(notes.len(), 2, "{:?}", one(&ctx).await.choice);
        let about = notes[1].env.about.as_ref().unwrap();
        assert_eq!(about.head.as_deref(), Some(NEXT));
        let sent = turn(&p, "ended", "sent", |m| with_pass(m, row, NEXT));
        play(&ctx, &sent).await;
        let out = (all(&p, "note.sendback").len(), told(&p).len());
        assert_eq!((asks(&p).len(), out), (2, (2, 1)), "{in_force}");
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// #6593: the clean turn between them asked for the Ready, and does not set the
/// count back.
#[tokio::test]
async fn a_second_ready_that_does_not_go_out_is_told_and_not_run_again() {
    let (mut p, unit, ctx, _, answering) = mended().await;
    play(&ctx, &unsent_ready(&p, "unsent-1", MENDED, true).await).await;
    assert_eq!(told(&p).len(), 1);
    let again = all(&p, "note.sendback").pop().unwrap();
    moved(&p, &ctx, "next", &again, [MENDED, NEXT]).await;
    crate::step::over(&p, &again).await;

    let end = unsent_ready(&p, "unsent-2", NEXT, true).await;
    for _ in 0..2 {
        play(&ctx, &end).await;
        let out = (all(&p, "note.sendback").len(), told(&p).len());
        assert_eq!(out, (2, 2));
    }
    let parts = [
        "2 times since its last Ready",
        "override step demo#12 assign",
    ];
    no_ready_told(&p, &end, NEXT, &parts);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// #6593: a pass that the bridge matched to no ask is news. Its turn owed no
/// Ready, so it is repeated and told as any failed turn.
#[tokio::test]
async fn a_failed_turn_with_an_unmatched_pass_owed_no_ready() {
    let (p, _, ctx, back, answering) = mended().await;
    for n in 1..=2 {
        let end = unsent_ready(&p, &format!("news-{n}"), MENDED, false).await;
        play(&ctx, &end).await;
        let sent = all(&p, "note.sendback");
        assert_eq!((sent.len(), told(&p).len()), (2, n - 1));
        let shown = sent[1].body["text"].as_str().unwrap();
        assert!(shown.starts_with(FAILED) && shown.contains(UNSENT));
        assert!(shown.ends_with(back.body["text"].as_str().unwrap()));
        assert!(!shown.contains("no Ready of that head"), "{shown}");
        if n == 1 {
            crate::step::over(&p, &sent[1]).await;
        }
    }
    let said = told(&p).pop().unwrap();
    assert!(reason(&said).contains("for the same reason (2 times)"));
    assert!(answering.findings().is_empty());
}

const FAILED: &str = "[coord] A turn of yours failed.";
/// As Roles states it: with its quotes escaped.
const LOSS: &str = "Ready refused: \\\"src/a.rs\\\" lost 97 lines from main in merge 97d4ed09 \
                    (limit 20, first lost main line 1871). If intended, include `Intentional merge \
                    deletion 97d4ed09 \\\"src/a.rs\\\": REASON` in the Ready body.";

/// The implementor's turn on its newest note ended with this error, at this head
/// if it states one.
fn failed_at<'a>(p: &Player, id: &str, head: impl Into<Option<&'a str>>, error: &str) -> Message {
    let last = notes(p).pop();
    failed(p, id, |m| {
        if let Some(note) = last {
            m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
        }
        match head.into() {
            Some(head) => m.body["end_head"] = json!(head),
            None => drop(m.body.as_object_mut().unwrap().remove("end_head")),
        }
        m.body["error"] = json!(error);
        m.body["ending"] = json!({"kind":"crashed","why":error});
    })
}

/// #6593: Roles refused the Ready once the turn was over, so only the next
/// request can tell the worker. The same refusal at the same head is told.
#[tokio::test]
async fn a_refused_ready_begins_the_next_request_and_the_second_one_is_told() {
    use crate::step::{assign, over, request, set_aside, take};
    let (mut p, unit, ctx) = coding().await;
    let text = |m: &Message| m.body["text"].as_str().unwrap().to_owned();
    let first = failed_at(&p, "loss-1", MENDED, LOSS);
    for _ in 0..2 {
        play(&ctx, &first).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (1, 0));
    }
    let shown = text(&notes(&p)[0]);
    assert!(shown.starts_with(FAILED), "{shown}");
    assert_eq!(shown.matches(&format!("\n> {LOSS}\n")).count(), 1);
    assert!(shown.ends_with("\n\n[coord] Assign demo#12"), "{shown}");

    let second = failed_at(&p, "loss-2", MENDED, LOSS);
    for _ in 0..2 {
        play(&ctx, &second).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (1, 1));
    }
    let said = told(&p).remove(0);
    assert_eq!(said.body["rule"], "turn-failed");
    assert_eq!(said.body["to"], "controller");
    for part in [
        "for the same reason (2 times)",
        "lost 97 lines from main in merge 97d4ed09",
        "override step demo#12 assign",
    ] {
        assert!(reason(&said).contains(part), "{part}: {}", reason(&said));
    }

    // An assign by the operator says it as well.
    over(&p, &notes(&p)[0]).await;
    let mut ask = request("ov-1", 12, assign());
    ask.body["item"]["repo"] = json!("demo");
    set_aside(take(&ctx, &ask).await);
    let sent = notes(&p);
    assert_eq!(sent.len(), 2);
    let shown = text(&sent[1]);
    assert!(shown.starts_with(FAILED) && shown.contains(LOSS));
    assert!(shown.contains("by the operator's word"), "{shown}");
    over(&p, &sent[1]).await;
    play(&ctx, &failed_at(&p, "loss-3", MENDED, LOSS)).await;
    assert_eq!((notes(&p).len(), told(&p).len()), (2, 2));

    // After a clean turn it is no longer said.
    play(&ctx, &turn(&p, "ended", "clean-1", |_| ())).await;
    play(&ctx, &crashed(&p, "bare")).await;
    let sent = notes(&p);
    assert_eq!(sent.len(), 3);
    assert!(text(&sent[2]).starts_with("[coord] Assign demo#12, by"));
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn the_same_error_at_another_head_is_run_again() {
    let (p, _, ctx) = coding().await;
    for (n, head) in [(1, HEAD), (2, MENDED)] {
        play(&ctx, &failed_at(&p, &format!("loss-{n}"), head, LOSS)).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (n, 0));
    }
    // The second one's error took the place of the first.
    let shown = notes(&p).pop().unwrap();
    let shown = shown.body["text"].as_str().unwrap();
    assert_eq!(shown.matches(FAILED).count(), 1, "{shown}");
}

/// Nothing says that two turns with no stated head ended at the same one.
#[tokio::test]
async fn the_same_error_at_no_stated_head_is_run_again() {
    let (p, _, ctx) = coding().await;
    for n in 1..=3 {
        play(&ctx, &failed_at(&p, &format!("loss-{n}"), None, LOSS)).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (n, 0));
    }
}

/// A failed build of this run is with the author.
async fn failed_build(p: &Player, run: &str) -> Value {
    let seat = serde_json::from_value::<Seat>(worker().unwrap()).unwrap();
    let mut result = event("roles/note.build.v1.examples/ok/fail-with-excerpts", 0);
    result.body["id"] = json!(run);
    let note = format!("build-{run}");
    let about = result.env.about.unwrap();
    let draft = Draft::new("note.build", result.body);
    let draft = draft.id(note.clone()).about(about);
    let builder = p.connect("builder.lab1");
    let sent = builder.send_note_to(&seat, draft).await.unwrap();
    json!({"id":note,"seq":sent.place.seq,"kind":"build","from":"builder"})
}

/// Roles sends the Ready that it kept only for the same request, unchanged
/// (#4258): also where the request has a log, or the turn took in a new one.
#[tokio::test]
async fn a_held_up_commit_repeats_the_request_unchanged() {
    let error = "no commit: a git (pid 7) is running in the checkout, and the wait for it \
                 is over: [roles] checkout_git is 5s";
    for logged in [false, true] {
        let (p, _, ctx) = coding().await;
        let first = if logged {
            let row = failed_build(&p, "20261127-083000-3fa9c1").await;
            failed(&p, "bare", |m| m.body["notes"] = json!([row]))
        } else {
            crashed(&p, "bare")
        };
        play(&ctx, &first).await;
        let before = notes(&p).pop().unwrap();
        let text = before.body["text"].as_str().unwrap();
        assert_eq!(text.contains("untrusted log excerpt"), logged, "{text}");

        let row = failed_build(&p, "20261127-093000-3fa9c2").await;
        let end = failed(&p, "held-1", |m| {
            m.body["notes"] = json!([{"id":before.env.id,"kind":"assign"}, row]);
            m.body["error"] = json!(error);
        });
        play(&ctx, &end).await;
        let sent = notes(&p);
        assert_eq!((sent.len(), told(&p).len()), (2, 0), "{logged}");
        assert_eq!(sent[1].body, before.body, "{logged}");
    }
}

/// The author ran out of allowance on this send-back, and the mix has another
/// account for it.
async fn spent_on_findings() -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, first) = quota::reviewing(false).await;
    quota::offered(&p, &["claude-a", "claude-b"]).await;
    let mut finding = receipt(&first, 0, NEON, "findings");
    finding.env.id = "finding-1".into();
    inject(&p, &mut finding);
    {
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &finding).await;
        assert!(answering.findings().is_empty());
    }
    let back = all(&p, "note.sendback").pop().unwrap();
    let end = failed(&p, "quota-1", |m| {
        quota::on_quota(m, "claude-a");
        m.body["notes"] = json!([{"id":back.env.id,"kind":"sendback"}]);
    });
    (p, unit, ctx, end)
}

/// The review of NEXT is asked for, and this many send-backs are out.
fn next_is_reviewed(p: &Player, backs: usize) {
    let sent = asks(p);
    assert_eq!((sent.len(), all(p, "note.sendback").len()), (2, backs));
    let about = sent[1].env.about.as_ref().unwrap();
    assert_eq!(about.head.as_deref(), Some(NEXT));
    // The bind stands, and is on record once.
    let mut steps = decisions(p, "assign");
    steps.retain(|m| m.body["rule"] == "allowance-spent");
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].body["binding"]["account"], "claude-b");
}

/// #6593: a newer head became Ready while the bind of the repeat had no answer.
#[tokio::test]
async fn a_ready_of_a_new_head_takes_the_place_of_a_repeat_whose_bind_is_open() {
    let (p, unit, ctx, end) = spent_on_findings().await;
    let silent = with_silence(service(), &p, &ctx, &end, "host-a").await;
    assert_eq!(silent, Handled::Done);
    let open = quota::binds(&p).pop().unwrap();
    assert_eq!(open.body["account"], "claude-b");
    // Each event of the task asks for the bind again.
    in_silence(&p, "host-a", next_head(&p, &ctx, Some(next_writer()))).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);

    p.clock.advance(chrono::Duration::seconds(300));
    let due = binds_due(&p, &ctx, 1).await.remove(0);
    let answering = p.answer_requests(&unit).await;
    for _ in 0..2 {
        play(&ctx, &due).await;
        next_is_reviewed(&p, 1);
    }
    assert!(answering.findings().is_empty());
}

/// #6593: the repeat was out already, and only the word of it was lost.
#[tokio::test]
async fn a_repeat_that_is_out_is_finished_and_the_new_head_is_reviewed() {
    let (p, unit, ctx, end) = spent_on_findings().await;
    let answering = p.answer_requests(&unit).await;
    stopped(&p, &ctx, &end, "inbox-ack", 0).await;
    assert_eq!(all(&p, "note.sendback").len(), 2);
    next_head(&p, &ctx, Some(next_writer())).await;
    next_is_reviewed(&p, 2);
    assert!(answering.findings().is_empty());
}

/// #6593: a repeat that waits is not sent once a newer head is Ready.
#[tokio::test]
async fn a_ready_of_a_new_head_takes_the_place_of_a_waiting_repeat() {
    let (p, unit, ctx, first) = quota::reviewing(false).await;
    let answering = p.answer_requests(&unit).await;
    let mut finding = receipt(&first, 0, NEON, "findings");
    finding.env.id = "finding-1".into();
    inject(&p, &mut finding);
    play(&ctx, &finding).await;
    let back = all(&p, "note.sendback").pop().unwrap();
    let end = turn(&p, "ended", "busy-back", |m| {
        in_use(m);
        m.body["notes"] = json!([{"id":back.env.id,"kind":"sendback"}]);
    });
    play(&ctx, &end).await;
    let mut wake = decisions(&p, "park")
        .into_iter()
        .find(|m| m.body["rule"] == "not-run")
        .unwrap();
    next_head(&p, &ctx, Some(next_writer())).await;
    assert_eq!(asks(&p).len(), 2, "{:?}", one(&ctx).await.choice);

    p.clock.advance(chrono::Duration::seconds(60));
    wake.env.id = "busy-back-due".into();
    wake.body["rule"] = json!("run-again");
    wake.body["action"] = json!("again");
    inject(&p, &mut wake);
    for _ in 0..2 {
        play(&ctx, &wake).await;
    }
    assert_eq!((all(&p, "note.sendback").len(), asks(&p).len()), (1, 2));
    assert!(answering.findings().is_empty());
}

/// Longer than `error` can be. Its end is in `ready_refused` alone.
fn whole_reason() -> String {
    format!("{LOSS} {}The last word.", "More of it. ".repeat(60))
}

/// Roles refused the Ready of this pushed head at the end of this turn.
fn ready_refused(p: &Player, id: &str, head: &str, why: &str, v: u32) -> Message {
    let last = notes(p).pop();
    failed(p, id, |m| {
        m.env.v = v;
        if let Some(note) = last {
            m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
        }
        let cut: String = why.chars().take(400).collect();
        m.body["end_head"] = json!(head);
        m.body["error"] = json!(cut);
        m.body["ending"] = json!({"kind":"crashed","why":cut});
        m.body["ready_refused"] = json!({"head":head,"reason":why});
    })
}

/// The controller is told of this refused Ready.
fn refusal_told(p: &Player, end: &Message, head: &str, parts: &[&str]) {
    let said = told(p).pop().unwrap();
    assert_eq!(said.body["rule"], "turn-failed");
    assert_eq!(said.body["to"], "controller");
    assert_eq!(said.body["trigger"], end.place.seq);
    let about = said.env.about.as_ref().unwrap();
    assert_eq!(about.head.as_deref(), Some(head));
    let all = [head, "lost 97 lines", "no Ready build of that head"];
    for part in all.iter().chain(parts) {
        assert!(reason(&said).contains(part), "{part}: {}", reason(&said));
    }
    assert!(!reason(&said).contains("release tests"));
}

/// #6701: another git holds up the commit, so the Ready is deferred. The same
/// order brings it again, and it is refused before a build is asked for.
#[tokio::test]
async fn a_deferred_ready_that_is_refused_is_told_once_and_begins_the_next_request() {
    let (mut p, unit, ctx) = coding().await;
    let held = "no commit: a git (pid 7) is running in the checkout, and the wait for it is \
                over: [roles] checkout_git is 5s";
    play(&ctx, &failed_at(&p, "held-1", MENDED, held)).await;
    assert_eq!((notes(&p).len(), told(&p).len()), (1, 0));
    let order = notes(&p).remove(0);
    let asked = order.body["text"].as_str().unwrap();
    assert!(!asked.contains(FAILED), "{asked}");

    // The turn that brings it ran no model and could not write.
    let why = whole_reason();
    let end = failed(&p, "kept-1", |m| {
        m.env.v = 3;
        m.body["notes"] = json!([{"id":order.env.id,"kind":"assign"}]);
        m.body["family"] = Value::Null;
        m.body.as_object_mut().unwrap().remove("model");
        m.body.as_object_mut().unwrap().remove("end_head");
        m.body["can_write"] = json!(false);
        m.body["start_head"] = json!(MENDED);
        m.body["error"] = json!("Ready refused");
        m.body["ending"] = json!({"kind":"crashed","why":"Ready refused"});
        m.body["ready_refused"] = json!({"head":MENDED,"reason":why});
    });
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (2, 1));
    }
    let again = ["gets its last request again"];
    refusal_told(&p, &end, MENDED, &again);
    let next = notes(&p).pop().unwrap();
    let shown = next.body["text"].as_str().unwrap();
    assert!(shown.starts_with(FAILED), "{shown}");
    assert_eq!(shown.matches(&why).count(), 1, "{shown}");
    assert!(shown.ends_with(asked), "{shown}");
    let none = format!("The Ready of {MENDED} was refused");
    for part in [&none, "no Ready build of that head was asked for"] {
        assert!(shown.contains(part), "{part}: {shown}");
    }
    assert!(!shown.contains("release tests passed"), "{shown}");

    // The same refusal of that head again stops there.
    let end = ready_refused(&p, "loss-2", MENDED, &why, 3);
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (2, 2));
    }
    let parts = [
        "for the same reason (2 times)",
        "override step demo#12 assign",
    ];
    refusal_told(&p, &end, MENDED, &parts);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// #6701: another reason or another head is run again, up to the usual tries.
/// Reasons that differ only past the cut of `error` are not the same.
#[tokio::test]
async fn refused_readies_have_the_usual_tries_and_each_is_told() {
    let (p, _, ctx) = coding().await;
    let why = whole_reason();
    let other = format!("{why} Another.");
    let ends = [(HEAD, &why), (HEAD, &other), (MENDED, &why), (NEXT, &why)];
    for (n, (head, why)) in ends.into_iter().enumerate() {
        let end = ready_refused(&p, &format!("loss-{n}"), head, why, 3);
        play(&ctx, &end).await;
        let (sent, next) = if n == 3 {
            (3, "it is not run again")
        } else {
            (n + 1, "gets its last request again")
        };
        assert_eq!((notes(&p).len(), told(&p).len()), (sent, n + 1));
        refusal_told(&p, &end, head, &[next]);
    }
}

/// #6701: Roles keeps no Ready that it refused, so the reason is told also where
/// it has the words of a commit that was held up. A v2 turn states no refusal.
#[tokio::test]
async fn a_refusal_that_names_the_wait_for_git_is_not_a_held_up_commit() {
    let why = format!("{LOSS} [roles] checkout_git is 5s");
    for v in [3, 2] {
        let (p, _, ctx) = coding().await;
        play(&ctx, &ready_refused(&p, "loss-1", MENDED, &why, v)).await;
        let refused = usize::from(v == 3);
        assert_eq!((notes(&p).len(), told(&p).len()), (1, refused), "{v}");
        let note = notes(&p).remove(0);
        let shown = note.body["text"].as_str().unwrap();
        assert_eq!(shown.contains(&why), v == 3, "{shown}");
        // The request that went out again answers the escalation.
        p.clock.advance(chrono::Duration::days(2));
        play_aged(&ctx, &follow_up_tick(&p, "refused")).await;
        assert!(reminders(&p).is_empty(), "{v}");
    }
}

/// #6701: Roles can refuse the Ready of a turn with a release pass too. Such turns
/// have the usual tries, and leave those of a turn that sent no Ready alone.
#[tokio::test]
async fn a_refusal_after_a_release_pass_is_not_counted_as_an_unsent_ready() {
    let (p, _, ctx, _, answering) = mended().await;
    for (n, head) in [(1, MENDED), (2, NEXT)] {
        let id = format!("refused-{n}");
        let row = passed(&p, &id, head, true).await;
        let end = failed(&p, &id, |m| {
            m.env.v = 3;
            with_pass(m, row, head);
            m.body["error"] = json!(LOSS);
            m.body["ready_refused"] = json!({"head":head,"reason":LOSS});
        });
        for _ in 0..2 {
            play(&ctx, &end).await;
            let out = (all(&p, "note.sendback").len(), told(&p).len());
            assert_eq!(out, (n + 1, n));
        }
        refusal_told(&p, &end, head, &["gets its last request again"]);
        let again = all(&p, "note.sendback").pop().unwrap();
        let shown = again.body["text"].as_str().unwrap();
        assert!(!shown.contains("release tests passed"), "{shown}");
        if n == 1 {
            moved(&p, &ctx, "next", &again, [MENDED, NEXT]).await;
        }
        crate::step::over(&p, &again).await;
    }
    // The first one that sent no Ready without a refusal still goes out again.
    let end = unsent_ready(&p, "unsent-1", NEXT, true).await;
    play(&ctx, &end).await;
    assert_eq!((all(&p, "note.sendback").len(), told(&p).len()), (4, 3));
    no_ready_told(&p, &end, NEXT, &["gets its last request again"]);
    assert!(answering.findings().is_empty());
}

/// Build a wrong-branch Ready mend turn event for `refusal` on `demo#12`.
fn mend_turn(p: &Player, id: &str, refusal: &str, edit: impl FnOnce(&mut Message)) -> Message {
    let mut m = event("bridge/evt.bridge.turn.v3.examples/ok/failed-mend", 0);
    m.env.id = id.into();
    m.body["id"] = json!(format!("20261219T091000Z-host-a-{id}"));
    m.body["mend"] = json!(refusal);
    m.body["start_head"] = json!(HEAD);
    m.body["end_head"] = json!(HEAD);
    if let Some(refused) = m.body.get_mut("ready_refused") {
        refused["head"] = json!(HEAD);
    }
    edit(&mut m);
    inject(p, &mut m);
    m
}

/// #8868: when a mend fails because the work does not contain the claimed branch,
/// the coordinator tells the controller once with both heads and starts no further
/// AI turn (no retry loop).
#[tokio::test]
async fn a_failed_mend_tells_the_controller_once_with_both_heads_and_starts_no_turn() {
    let (mut p, unit, ctx) = coding().await;
    let mut first = ready(0, HEAD, None);
    first.env.id = "ready-wrong-branch".into();
    inject(&p, &mut first);
    play(&ctx, &first).await;

    let mut refusal = event(
        "forge/evt.forge.refused.v1.examples/ok/wrong-branch-for-the-service-to-mend",
        0,
    );
    refusal.env.about = first.env.about.clone();
    refusal.body["ready"] = json!(first.env.id);
    inject(&p, &mut refusal);
    play(&ctx, &refusal).await;
    assert!(told(&p).is_empty());
    assert!(notes(&p).is_empty());
    assert!(all(&p, "note.sendback").is_empty());

    let claimed_head = "c0ea2788a5dae72f06120952a7891a478fe0bcc5";
    let why = format!(
        "Ready mend refused: work head {HEAD} does not contain claimed branch \
         v3/q12-task at head {claimed_head}."
    );
    let end = mend_turn(&p, "mend-diverged", &refusal.env.id, |m| {
        m.body["error"] = json!(why);
        m.body["ending"] = json!({"kind": "crashed", "why": why});
        m.body["ready_refused"] = json!({"head": HEAD, "reason": why});
    });
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!(told(&p).len(), 1);
        assert_eq!(all(&p, "note.escalate").len(), 1);
        assert!(notes(&p).is_empty());
        assert!(all(&p, "note.sendback").is_empty());
    }
    let said = told(&p).pop().unwrap();
    assert_eq!(said.body["rule"], "turn-failed");
    assert_eq!(said.body["to"], "controller");
    assert_eq!(said.body["trigger"], end.place.seq);
    assert_eq!(said.env.about.as_ref().unwrap().head.as_deref(), Some(HEAD));
    let text = reason(&said);
    for part in [
        HEAD,
        claimed_head,
        refusal.env.id.as_str(),
        "it is not run again",
        "override step demo#12 assign",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    let note = all(&p, "note.escalate").pop().unwrap();
    let note_text = note.body["text"].as_str().unwrap();
    assert!(note_text.contains(HEAD), "{note_text}");
    assert!(note_text.contains(claimed_head), "{note_text}");
    assert!(
        !note_text.contains("hgl-ai coordinator again"),
        "{note_text}"
    );
    let ask = super::one_more::again("ask-mend", &said.env.id);
    let reply = service().request(&ctx, &ask).await;
    assert_eq!(reply.state, hgl_ai_kit::State::Refused, "{reply:?}");
    assert!(notes(&p).is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// #8868: a failed mend still tells the controller once even when the implementor
/// already used its one-more turn at the same head, and refuses `again`.
#[tokio::test]
async fn a_failed_mend_still_tells_the_controller_after_one_more_at_the_same_head() {
    let (mut p, unit, ctx) = coding().await;
    play(&ctx, &idle(&p, "stop-1", |_| ())).await;
    let first_esc = told(&p).pop().unwrap();
    let ask = super::one_more::again("ask-1", &first_esc.env.id);
    let reply = service().request(&ctx, &ask).await;
    assert_eq!(reply.state, hgl_ai_kit::State::Accepted, "{reply:?}");
    assert_eq!(notes(&p).len(), 1);
    let assigned = notes(&p).pop().unwrap();
    crate::step::over(&p, &assigned).await;

    let mut first = ready(0, HEAD, None);
    first.env.id = "ready-after-again".into();
    inject(&p, &mut first);
    play(&ctx, &first).await;

    let mut refusal = event(
        "forge/evt.forge.refused.v1.examples/ok/wrong-branch-for-the-service-to-mend",
        0,
    );
    refusal.env.about = first.env.about.clone();
    refusal.body["ready"] = json!(first.env.id);
    inject(&p, &mut refusal);
    play(&ctx, &refusal).await;
    assert_eq!(told(&p).len(), 1);
    assert_eq!(all(&p, "note.escalate").len(), 1);

    let claimed_head = "c0ea2788a5dae72f06120952a7891a478fe0bcc5";
    let why = format!(
        "Ready mend refused: work head {HEAD} does not contain claimed branch \
         v3/q12-task at head {claimed_head}."
    );
    let end = mend_turn(&p, "mend-after-again", &refusal.env.id, |m| {
        m.body["error"] = json!(why);
        m.body["ending"] = json!({"kind": "crashed", "why": why});
        m.body["ready_refused"] = json!({"head": HEAD, "reason": why});
    });
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!(told(&p).len(), 2);
        assert_eq!(all(&p, "note.escalate").len(), 2);
        assert_eq!(notes(&p).len(), 1);
    }
    let said = told(&p).pop().unwrap();
    assert_eq!(said.body["rule"], "turn-failed");
    assert_eq!(said.body["to"], "controller");
    assert!(
        !reason(&said).contains("one more turn"),
        "{}",
        reason(&said)
    );
    let note = all(&p, "note.escalate").pop().unwrap();
    let note_text = note.body["text"].as_str().unwrap();
    assert!(note_text.contains(HEAD), "{note_text}");
    assert!(note_text.contains(claimed_head), "{note_text}");
    assert!(
        !note_text.contains("hgl-ai coordinator again"),
        "{note_text}"
    );

    let second_ask = super::one_more::again("ask-2", &said.env.id);
    let reply = service().request(&ctx, &second_ask).await;
    assert_eq!(reply.state, hgl_ai_kit::State::Refused, "{reply:?}");
    assert_eq!(notes(&p).len(), 1);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// #8868: every non-clean mend outcome (uncertain push, restart, prep-failed,
/// busy with or without start_head, stopped, quota) tells the controller once
/// and never retries automatically.
#[tokio::test]
async fn every_non_clean_mend_outcome_tells_the_controller_once_without_retrying() {
    type Case = (&'static str, fn(&mut Message));
    let cases: [Case; 7] = [
        ("uncertain-push", |m| {
            m.body.as_object_mut().unwrap().remove("forge_has");
            let why = format!("Ready mend refused: push of {HEAD} to v3/q12-task is uncertain.");
            m.body["error"] = json!(why);
            m.body["ending"] = json!({"kind": "crashed", "why": why});
            m.body["ready_refused"] = json!({"head": HEAD, "reason": why});
        }),
        ("restart", |m| {
            for key in ["end_head", "forge_has", "error", "ready_refused"] {
                m.body.as_object_mut().unwrap().remove(key);
            }
            m.body["ending"] = json!({"kind": "restart"});
        }),
        ("prep-failed", |m| {
            for key in [
                "ending",
                "start_head",
                "end_head",
                "forge_has",
                "ready_refused",
            ] {
                m.body.as_object_mut().unwrap().remove(key);
            }
            m.body["phase"] = json!("ended");
            m.body["duration_ms"] = json!(100);
            m.body["outcome"] = json!("prep-failed");
            m.body["error"] = json!("tree make failed");
        }),
        ("busy-unprepared", |m| {
            for key in [
                "ending",
                "start_head",
                "end_head",
                "forge_has",
                "ready_refused",
            ] {
                m.body.as_object_mut().unwrap().remove(key);
            }
            m.body["phase"] = json!("ended");
            m.body["duration_ms"] = json!(100);
            m.body["outcome"] = json!("busy");
            m.body["error"] = json!("tree is in use");
        }),
        ("busy-after-start", |m| {
            for key in ["ending", "end_head", "forge_has", "ready_refused"] {
                m.body.as_object_mut().unwrap().remove(key);
            }
            m.body["phase"] = json!("ended");
            m.body["duration_ms"] = json!(100);
            m.body["outcome"] = json!("busy");
            m.body["error"] = json!("git lock held");
        }),
        ("stopped", |m| {
            for key in ["ending", "end_head", "forge_has", "ready_refused"] {
                m.body.as_object_mut().unwrap().remove(key);
            }
            m.body["phase"] = json!("ended");
            m.body["duration_ms"] = json!(100);
            m.body["outcome"] = json!("stopped");
            m.body["error"] = json!("host stopped");
        }),
        ("failed-quota", |m| {
            for key in ["end_head", "forge_has", "ready_refused"] {
                m.body.as_object_mut().unwrap().remove(key);
            }
            m.body["outcome"] = json!("quota");
            m.body["ending"] = json!({"kind": "allowance-spent"});
            m.body["error"] = json!("unexpected quota");
        }),
    ];

    for (name, edit) in cases {
        let (mut p, unit, ctx) = coding().await;
        let mut first = ready(0, HEAD, None);
        first.env.id = format!("ready-{name}");
        inject(&p, &mut first);
        play(&ctx, &first).await;

        let mut refusal = event(
            "forge/evt.forge.refused.v1.examples/ok/wrong-branch-for-the-service-to-mend",
            0,
        );
        refusal.env.id = format!("refused-{name}");
        refusal.env.about = first.env.about.clone();
        refusal.body["ready"] = json!(first.env.id);
        inject(&p, &mut refusal);
        play(&ctx, &refusal).await;

        let end = mend_turn(&p, &format!("mend-{name}"), &refusal.env.id, edit);
        for _ in 0..2 {
            play(&ctx, &end).await;
            assert_eq!(told(&p).len(), 1, "{name}");
            assert_eq!(all(&p, "note.escalate").len(), 1, "{name}");
            assert!(notes(&p).is_empty(), "{name}");
            assert!(all(&p, "note.sendback").is_empty(), "{name}");
        }
        let said = told(&p).pop().unwrap();
        assert_eq!(said.body["rule"], "turn-failed", "{name}");
        assert_eq!(said.body["to"], "controller", "{name}");
        assert!(
            reason(&said).contains("it is not run again"),
            "{name}: {}",
            reason(&said)
        );
        assert!(
            reason(&said).contains("override step demo#12 assign"),
            "{name}: {}",
            reason(&said)
        );
        // No busy pause or rerun was scheduled.
        assert!(
            p.connect("coordinator")
                .doc_get("doc.coordinator.reruns")
                .await
                .unwrap()
                .is_none(),
            "{name}"
        );
        assert_eq!(p.check_published(&unit), Vec::<String>::new(), "{name}");
    }
}
