//! Round 7. A new snapshot must be distinguished from an actual replay
//! before it can invalidate a read or require another push.
use super::{
    reconciliation::{bound_push, read_a, tier_two},
    regressions::{index, joined, sync},
    *,
};

fn read_b(seq: u64) -> Message {
    let mut m = read_a(seq);
    m.env.about.as_mut().unwrap().head = Some(NEXT.into());
    m
}

fn draft(seq: u64) -> Message {
    let mut m = read_a(seq);
    m.body["draft"] = json!(true);
    m
}

const PUSH: &str = "waiting for a new push after conflicting PR heads";
const READ: &str = "unknown draft at current head";

async fn check(mut events: Vec<Message>, delayed: usize, wait: Option<&str>) {
    let end = events.len() + 6;
    let ordered: Vec<_> = (10..=end).collect();
    let reversed = ordered.iter().rev().copied().collect();
    let last = (10..=end)
        .filter(|&n| n != delayed)
        .chain([delayed])
        .collect();
    for order in [ordered, reversed, last] {
        let (p, ctx) = joined().await;
        index(&p, &mut events);
        for seq in (7..=9).chain(order.iter().copied()) {
            play(&ctx, &events[seq - 7]).await;
        }
        let step = one(&ctx).await;
        assert_eq!(
            step.choice.as_ref().err().map(String::as_str),
            wait,
            "{order:?}"
        );
        if let Ok(c) = &step.choice {
            assert_eq!(
                (c.ready_at, c.assessment.tier, c.assessment.review_receipt),
                (end as u64, 2, false)
            );
        }
        labels(&p, &ctx, end as u64 + 1, "other", 13, "ordinary").await;
        for m in &events {
            play(&ctx, m).await;
        }
        assert_eq!(one(&ctx).await, step);
        if wait == Some(PUSH) {
            for m in [
                bound_push(17, HEAD, 74),
                read_a(18),
                tier_two(19, HEAD),
                ready(20, HEAD, None),
            ] {
                play(&ctx, &m).await;
            }
            assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 20);
        } else {
            let seq = end as u64 + 2;
            play(&ctx, &draft(seq)).await;
            assert_eq!(one(&ctx).await.choice.unwrap_err(), "draft PR");
            play(&ctx, &read_a(seq + 1)).await;
            assert_eq!(one(&ctx).await.choice.unwrap().ready_at, end as u64);
        }
    }
}

#[tokio::test]
async fn bound_snapshot_interrupts_even_a_provisional_return() {
    for snapshot in [
        read_b(11),
        tier_two(11, NEXT),
        pr(11, "opened", NEXT, Some(12)),
        pr(11, "opened-with-files", NEXT, Some(12)),
    ] {
        for push in [sync(10, HEAD, 73), bound_push(10, HEAD, 73)] {
            check(
                vec![
                    bound_push(7, HEAD, 71),
                    read_a(8),
                    bound_push(9, NEXT, 72),
                    push,
                    snapshot.clone(),
                    bound_push(12, HEAD, 73),
                    read_a(13),
                    tier_two(14, HEAD),
                    ready(15, HEAD, None),
                ],
                11,
                Some(PUSH),
            )
            .await;
        }
    }
}

#[tokio::test]
async fn stale_supplement_while_waiting_expires_the_pending_read() {
    for (update, wait) in [
        (bound_push(14, HEAD, 73), Some(READ)),
        (bound_push(14, HEAD, 71), Some(READ)),
        (bound_push(10, HEAD, 73), None), // replay of EVT 10 at 14
        (tier_two(14, HEAD), None),
    ] {
        check(
            vec![
                bound_push(7, HEAD, 71),
                read_a(8),
                bound_push(9, NEXT, 72),
                bound_push(10, HEAD, 73),
                read_a(11),
                read_b(12),
                read_a(13),
                update,
                bound_push(15, HEAD, 74),
                tier_two(16, HEAD),
                ready(17, HEAD, None),
            ],
            14,
            wait,
        )
        .await;
    }
}

#[tokio::test]
async fn stale_update_expires_a_read_before_the_return_push_without_an_edit() {
    let mut metadata = pr(11, "synchronized", HEAD, Some(12));
    metadata.body["push"] = json!(71);
    let first = bound_push(7, HEAD, 71);
    for (initial, update, wait) in [
        (first.clone(), bound_push(11, HEAD, 71), Some(READ)),
        (sync(7, HEAD, 71), bound_push(11, HEAD, 71), Some(READ)),
        (first.clone(), metadata, Some(READ)),
        (first.clone(), sync(11, HEAD, 71), Some(READ)),
        (first.clone(), first, None),
    ] {
        for read in [read_a(10), draft(10)] {
            let expected = wait.or_else(|| (read.body["draft"] == true).then_some("draft PR"));
            check(
                vec![
                    initial.clone(),
                    read_a(8),
                    bound_push(9, NEXT, 72),
                    read,
                    update.clone(),
                    bound_push(12, HEAD, 73),
                    tier_two(13, HEAD),
                    ready(14, HEAD, None),
                ],
                11,
                expected,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn stale_update_after_return_expires_only_the_earlier_read() {
    let mut metadata = pr(12, "synchronized", HEAD, Some(12));
    metadata.body["push"] = json!(71);
    for (at11, at12, wait) in [
        (read_a(11), bound_push(12, HEAD, 71), Some(READ)),
        (draft(11), bound_push(12, HEAD, 71), Some(READ)),
        (read_a(11), metadata, Some(READ)),
        (read_a(11), sync(12, HEAD, 71), Some(READ)),
        (read_a(11), bound_push(12, HEAD, 73), None),
        (read_a(11), bound_push(7, HEAD, 71), None),
        (bound_push(11, HEAD, 71), read_a(12), None),
    ] {
        check(
            vec![
                bound_push(7, HEAD, 71),
                read_a(8),
                bound_push(9, NEXT, 72),
                bound_push(10, HEAD, 73),
                at11,
                at12,
                tier_two(13, HEAD),
                ready(14, HEAD, None),
            ],
            12,
            wait,
        )
        .await;
    }
    // Replacing the comparison after a stale update cannot supply a read.
    check(
        vec![
            bound_push(7, HEAD, 71),
            read_a(8),
            bound_push(9, NEXT, 72),
            bound_push(10, HEAD, 73),
            read_a(11),
            bound_push(12, HEAD, 71),
            bound_push(13, HEAD, 73),
            tier_two(14, HEAD),
            ready(15, HEAD, None),
        ],
        12,
        Some(READ),
    )
    .await;
}
