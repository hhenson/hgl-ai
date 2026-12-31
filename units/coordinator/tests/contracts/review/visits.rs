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
        let (p, ctx, _a) = joined().await;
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

fn unbound(mut event: Message) -> Message {
    event.env.about.as_mut().unwrap().issue = None;
    event
}

#[tokio::test]
async fn visit_history_survives_supplements_and_expired_reads() {
    let mut metadata = pr(11, "synchronized", HEAD, None);
    metadata.body["push"] = json!(73);
    let a73 = bound_push(10, HEAD, 73);
    let supplement = bound_push(13, HEAD, 73);
    let b = unbound(read_b(12));
    let read_then = |update| {
        [
            sync(10, HEAD, 73),
            unbound(read_a(11)),
            update,
            unbound(read_b(13)),
        ]
    };
    let mut failures = Vec::new();
    for (name, middle, interrupted) in [
        (
            "metadata",
            [a73.clone(), metadata.clone(), b.clone(), supplement.clone()],
            true,
        ),
        (
            "whole",
            [
                a73.clone(),
                sync(11, HEAD, 73),
                b.clone(),
                supplement.clone(),
            ],
            true,
        ),
        (
            "another read",
            [a73.clone(), metadata.clone(), b.clone(), read_a(13)],
            true,
        ),
        (
            "bound supplement",
            [
                sync(10, HEAD, 73),
                bound_push(11, HEAD, 73),
                b.clone(),
                supplement.clone(),
            ],
            true,
        ),
        (
            "bound interruption",
            [
                sync(10, HEAD, 73),
                metadata.clone(),
                read_b(12),
                supplement.clone(),
            ],
            true,
        ),
        ("expired read", read_then(sync(12, HEAD, 71)), true),
        ("current supplement", read_then(sync(12, HEAD, 73)), true),
        ("new same-head push", read_then(sync(12, HEAD, 74)), true),
        (
            "expired before return",
            [
                unbound(read_a(10)),
                sync(11, HEAD, 71),
                sync(12, HEAD, 73),
                unbound(read_b(13)),
            ],
            true,
        ),
        (
            "read before return",
            [
                unbound(read_a(10)),
                sync(11, HEAD, 73),
                sync(12, HEAD, 71),
                unbound(read_b(13)),
            ],
            true,
        ),
        (
            "replayed B72",
            [
                a73.clone(),
                metadata.clone(),
                bound_push(9, NEXT, 72),
                supplement.clone(),
            ],
            false,
        ),
        (
            "new A74",
            [a73, metadata.clone(), b.clone(), bound_push(13, HEAD, 74)],
            false,
        ),
        (
            "never bound or read",
            [sync(10, HEAD, 73), metadata, b, supplement],
            false,
        ),
    ] {
        for order in [
            [9, 10, 11, 12, 13, 14, 15, 16],
            [16, 15, 14, 13, 12, 11, 10, 9],
            [9, 10, 12, 13, 14, 15, 16, 11],
            [9, 10, 11, 13, 14, 15, 16, 12],
        ] {
            let (p, ctx, _a) = joined().await;
            let mut events = vec![bound_push(7, HEAD, 71), read_a(8), bound_push(9, NEXT, 72)];
            events.extend(middle.clone());
            events.extend([read_a(14), tier_two(15, HEAD), ready(16, HEAD, None)]);
            index(&p, &mut events);
            for seq in [7, 8].into_iter().chain(order) {
                play(&ctx, &events[seq - 7]).await;
            }
            let step = one(&ctx).await;
            if step.choice.as_ref().err().map(String::as_str) != interrupted.then_some(PUSH) {
                failures.push((name, order));
            }
            if let Ok(c) = &step.choice {
                assert_eq!(
                    (c.ready_at, c.assessment.tier, c.assessment.review_receipt),
                    (16, 2, false)
                );
            }
            labels(&p, &ctx, 17, "other", 13, "ordinary").await;
            for m in &events {
                play(&ctx, m).await;
            }
            assert_eq!(one(&ctx).await, step);
            for m in [
                bound_push(18, HEAD, 75),
                read_a(19),
                tier_two(20, HEAD),
                ready(21, HEAD, None),
            ] {
                play(&ctx, &m).await;
            }
            assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 21);
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

/// The steps of routing leave room on the 2 MiB stack of a test's thread (#7207).
/// An overflow aborts the whole program, and names only the thread.
#[test]
fn routing_fits_in_three_quarters_of_a_test_stack() {
    let steps = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(Box::pin(async {
            let (p, ctx, _a) = joined().await;
            let mut events = vec![
                bound_push(7, HEAD, 71),
                read_a(8),
                bound_push(9, NEXT, 72),
                bound_push(10, HEAD, 73),
                read_a(11),
                tier_two(12, HEAD),
                ready(13, HEAD, None),
            ];
            index(&p, &mut events);
            for m in &events {
                play(&ctx, m).await;
            }
            assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 13);
            labels(&p, &ctx, 14, "other", 13, "ordinary").await;
            play(&ctx, &events[6]).await;
        }));
    };
    let thread = std::thread::Builder::new()
        .name("routing in 1536 KiB of stack".into())
        .stack_size(1536 * 1024);
    thread.spawn(steps).unwrap().join().unwrap();
}

// Round 8. Read 15 belongs to the next visit, even though a supplement
// to the suspended visit precedes it.
#[tokio::test]
async fn read_after_a_contradiction_needs_the_next_distinct_push() {
    for a_draft in [false, true] {
        for b_draft in [false, true] {
            let mut a = unbound(read_a(11));
            a.body["draft"] = json!(a_draft);
            let mut b = unbound(read_b(13));
            b.body["draft"] = json!(b_draft);
            for (update, other) in [
                (bound_push(12, HEAD, 71), b.clone()),
                (bound_push(7, HEAD, 71), b.clone()),
                (tier_two(12, HEAD), b.clone()),
                (bound_push(12, HEAD, 71), read_b(13)),
            ] {
                let mut events = [
                    bound_push(7, HEAD, 71),
                    read_a(8),
                    bound_push(9, NEXT, 72),
                    sync(10, HEAD, 73),
                    a.clone(),
                    update,
                    other,
                    bound_push(14, HEAD, 73),
                    read_a(15),
                    tier_two(16, HEAD),
                    ready(17, HEAD, None),
                ];
                for order in [
                    [10, 11, 12, 13, 14, 15, 16, 17],
                    [17, 16, 15, 14, 13, 12, 11, 10],
                    [10, 11, 13, 14, 15, 16, 17, 12],
                    [10, 11, 12, 14, 15, 16, 17, 13],
                ] {
                    let (p, ctx, _a) = joined().await;
                    index(&p, &mut events);
                    for seq in (7..=9).chain(order) {
                        play(&ctx, &events[seq - 7]).await;
                    }
                    let step = one(&ctx).await;
                    assert_eq!(step.choice.as_ref().unwrap_err(), PUSH);
                    labels(&p, &ctx, 18, "other", 13, "ordinary").await;
                    for event in &events {
                        play(&ctx, event).await;
                    }
                    assert_eq!(one(&ctx).await, step);
                    for m in [
                        bound_push(19, HEAD, 74),
                        tier_two(20, HEAD),
                        ready(21, HEAD, None),
                    ] {
                        play(&ctx, &m).await;
                    }
                    assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 21);
                }
            }
        }
    }
}
