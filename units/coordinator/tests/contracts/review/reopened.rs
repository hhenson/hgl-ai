//! A pull request that closes and opens again needs fresh evidence (#2970).
use super::{regressions::joined, *};

pub(super) fn closed(seq: u64) -> Message {
    let mut m = pr(seq, "opened", HEAD, None);
    m.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-20T09:00:00Z"});
    m
}

/// The close, the opening and all that the new visit needs.
pub(super) fn visit(from: u64) -> [Message; 5] {
    [
        closed(from),
        pr(from + 1, "opened-with-files", HEAD, Some(12)),
        pr(from + 2, "read", HEAD, None),
        pr(from + 3, "unlabelled", HEAD, None),
        ready(from + 4, HEAD, None),
    ]
}

/// In EVT order, in reverse, and with each event delivered last.
fn orders(events: &[Message]) -> Vec<Vec<Message>> {
    let mut all = vec![events.to_vec(), events.iter().rev().cloned().collect()];
    for late in 0..events.len() {
        let mut order = events.to_vec();
        let m = order.remove(late);
        order.push(m);
        all.push(order);
    }
    all
}

async fn waits(ctx: &Ctx, why: &str) {
    let found = one(ctx).await.choice.unwrap_err();
    assert!(found.contains(why), "{found}, not {why}");
}

#[tokio::test]
async fn each_part_of_the_evidence_must_come_from_after_the_opening() {
    let (_p, ctx, _a) = joined().await;
    play(&ctx, &closed(7)).await;
    waits(&ctx, "PR closed").await;
    for m in [
        ready(8, HEAD, Some(40)),
        pr(9, "read", HEAD, Some(12)),
        pr(10, "unlabelled", HEAD, None),
    ] {
        play(&ctx, &m).await;
        waits(&ctx, "PR closed").await;
    }
    play(&ctx, &pr(11, "opened", HEAD, Some(12))).await;
    waits(&ctx, "waiting for Ready").await;
    play(&ctx, &ready(12, HEAD, Some(40))).await;
    waits(&ctx, "comparison").await;
    play(&ctx, &pr(13, "opened-with-files", HEAD, Some(12))).await;
    waits(&ctx, "draft").await;
    play(&ctx, &pr(14, "read", HEAD, None)).await;
    waits(&ctx, "missing PR labels").await;
    play(&ctx, &pr(15, "unlabelled", HEAD, None)).await;
    assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 12);
    // It can close and open once more.
    play(&ctx, &closed(16)).await;
    waits(&ctx, "PR closed").await;
    play(&ctx, &pr(17, "opened-with-files", HEAD, Some(12))).await;
    waits(&ctx, "waiting for Ready").await;
}

#[tokio::test]
async fn a_pr_opened_again_after_binding_is_a_candidate_in_any_order() {
    for order in orders(&visit(7)) {
        let places: Vec<_> = order.iter().map(|m| m.place.seq).collect();
        let (p, ctx, _a) = joined().await;
        for m in &order {
            play(&ctx, m).await;
        }
        let row = one(&ctx).await;
        assert_eq!(row.pr, Some(40), "{places:?}");
        let ready_at = row.choice.as_ref().map(|c| c.ready_at);
        assert_eq!(ready_at, Ok(11), "{places:?}");
        // The row goes to its own document and comes back.
        labels(&p, &ctx, 12, "other", 15, "ordinary").await;
        for old in [
            closed(7),
            ready(4, HEAD, None),
            pr(5, "opened-with-files", HEAD, Some(12)),
            pr(6, "read", HEAD, None),
        ] {
            play(&ctx, &old).await;
            assert_eq!(one(&ctx).await.choice, row.choice, "{places:?}");
        }
    }
}

#[tokio::test]
async fn a_pr_opened_again_before_its_binding_is_a_candidate_in_any_order() {
    for order in orders(&visit(6)) {
        let places: Vec<_> = order.iter().map(|m| m.place.seq).collect();
        let (_p, _, ctx, _a) = answered().await;
        play(&ctx, &ready(4, HEAD, None)).await;
        play(&ctx, &pr(5, "opened-with-files", HEAD, None)).await;
        for m in &order {
            play(&ctx, m).await;
        }
        let row = one(&ctx).await;
        assert_eq!((row.task.issue, row.pr), (12, Some(40)), "{places:?}");
        assert_eq!(row.choice.map(|c| c.ready_at), Ok(10), "{places:?}");
    }
}

#[tokio::test]
async fn old_evidence_that_comes_late_restores_nothing() {
    // The Ready, comparison and read of the first visit come after the
    // close and the opening.
    let (_p, _, ctx, _a) = answered().await;
    play(&ctx, &closed(7)).await;
    play(&ctx, &pr(8, "opened", HEAD, Some(12))).await;
    for m in [
        ready(4, HEAD, None),
        pr(5, "opened-with-files", HEAD, Some(12)),
        pr(6, "read", HEAD, None),
    ] {
        play(&ctx, &m).await;
        waits(&ctx, "waiting for Ready").await;
    }
    play(&ctx, &ready(9, HEAD, None)).await;
    waits(&ctx, "comparison").await;
}

#[tokio::test]
async fn a_merge_stays_final() {
    let mut events = visit(8).to_vec();
    events[0] = pr(8, "merged", HEAD, None);
    for order in orders(&events) {
        let (_p, ctx, _a) = joined().await;
        play(&ctx, &closed(7)).await;
        for m in &order {
            play(&ctx, m).await;
        }
        waits(&ctx, "PR merged").await;
    }
}
