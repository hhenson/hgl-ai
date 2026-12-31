//! Reviews 12123, 12127 and comment 103643. Exercise skipped originals, PR visits
//! before binding, and the two orders of a returning push and its read.
use super::{
    regressions::{index, joined, sync},
    *,
};

#[tokio::test]
async fn duplicate_before_skipped_read_uses_the_original_place() {
    for draft in [true, false] {
        let (p, ctx, _a) = joined().await;
        let mut earlier = pr(9, "read", HEAD, None);
        earlier.body["draft"] = json!(!draft);
        let mut later = pr(10, "read", HEAD, None);
        later.body["draft"] = json!(draft);
        let mut inputs = [
            sync(7, NEXT, 77),
            sync(8, HEAD, 78),
            earlier.clone(),
            later,
            pr(11, "unlabelled", HEAD, None),
            ready(12, HEAD, None),
            earlier,
        ];
        index(&p, &mut inputs);
        for m in &inputs[..2] {
            play(&ctx, m).await;
        }
        p.hub.cut("doc.coordinator.pool", 0);
        assert!(matches!(
            service().handle(&ctx, &inputs[2]).await,
            Handled::Stuck(_)
        ));
        for m in &inputs[3..6] {
            play(&ctx, m).await;
        }
        let expected = one(&ctx).await;
        assert_eq!(expected.choice.is_err(), draft);
        play(&ctx, &inputs[6]).await;
        assert_eq!(one(&ctx).await, expected);
        labels(&p, &ctx, 14, "other", 13, "ordinary").await;
        for m in &inputs[2..4] {
            play(&ctx, m).await;
        }
        assert_eq!(one(&ctx).await, expected);
    }
}

#[tokio::test]
async fn replay_of_skipped_ready_cannot_cross_a_return_push() {
    let (p, ctx, _a) = joined().await;
    let mut inputs = [
        ready(7, HEAD, None),
        sync(8, NEXT, 77),
        sync(9, HEAD, 78),
        pr(10, "read", HEAD, None),
        pr(11, "unlabelled", HEAD, None),
        ready(7, HEAD, None),
    ];
    index(&p, &mut inputs);
    for m in &inputs[1..] {
        play(&ctx, m).await;
    }
    assert!(one(&ctx).await.choice.unwrap_err().contains("Ready"));
    play(&ctx, &inputs[0]).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("Ready"));
    play(&ctx, &ready(13, HEAD, None)).await;
    assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 13);
}

#[tokio::test]
async fn a_reused_id_with_different_content_is_refused() {
    let (p, ctx, _a) = joined().await;
    let mut events = [read_a(7), read_a(7)];
    events[0].body["draft"] = json!(true);
    index(&p, &mut events);
    assert!(matches!(
        service().handle(&ctx, &events[1]).await,
        Handled::Refused(_)
    ));
    play(&ctx, &events[0]).await;
    assert_eq!(one(&ctx).await.choice.unwrap_err(), "draft PR");
}

#[tokio::test]
async fn first_ready_is_valid_only_without_an_intervening_other_head() {
    for crossed in [true, false] {
        let (p, unit, ctx, _) = setup().await;
        let _a = p.answer_requests(&unit).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["models"]["model-a"] = json!({"family":"one"})
        })
        .await;
        labels(&p, &ctx, 1, "demo", 12, "ordinary").await;
        play(&ctx, &writer(3)).await;
        play(&ctx, &ready(4, HEAD, None)).await;
        if crossed {
            play(&ctx, &sync(5, NEXT, 77)).await;
        }
        for m in [
            sync(6, HEAD, 78),
            pr(7, "read", HEAD, Some(12)),
            pr(8, "unlabelled", HEAD, None),
        ] {
            play(&ctx, &m).await;
        }
        let step = one(&ctx).await;
        if crossed {
            assert!(step.choice.as_ref().unwrap_err().contains("Ready"));
        } else {
            assert_eq!(step.choice.as_ref().unwrap().ready_at, 4);
        }
        play(&ctx, &pr(2, "unlabelled", HEAD, None)).await;
        assert_eq!(one(&ctx).await, step);
    }
}

#[tokio::test]
async fn a_provisional_move_recovers_the_return_comparison_from_evt() {
    for indexed in [true, false] {
        for order in [[8, 9, 7, 10, 11, 12], [7, 8, 9, 10, 11, 12]] {
            let (p, ctx, _a) = joined().await;
            let mut events = [
                sync(7, NEXT, 77),
                sync(8, HEAD, 78),
                pr(9, "read", NEXT, None),
                pr(10, "read", HEAD, None),
                pr(11, "unlabelled", HEAD, None),
                ready(12, HEAD, None),
            ];
            if indexed {
                index(&p, &mut events);
            }
            for seq in order {
                play(&ctx, &events[seq - 7]).await;
            }
            let step = one(&ctx).await;
            if !indexed && order[0] == 8 {
                assert_eq!(
                    step.choice.as_ref().unwrap_err(),
                    "missing complete head comparison"
                );
            } else {
                assert_eq!(step.choice.as_ref().unwrap().ready_at, 12);
            }
            labels(&p, &ctx, 13, "other", 13, "ordinary").await;
            play(&ctx, &events[1]).await;
            assert_eq!(one(&ctx).await, step);
        }
    }
}

#[tokio::test]
async fn interrupted_part_deletion_resumes_on_a_frozen_stage() {
    let (p, _, ctx, _a) = answered().await;
    let mut big = pr(4, "opened-with-files", HEAD, None);
    big.body["files"] = json!([""]);
    big.body["files"] = json!(["x".repeat(1_047_279 - big.encode().len())]);
    play(&ctx, &big).await;
    let parts = || ctx.hub.doc_keys("doc.coordinator.evidence.");
    let old = parts().await.unwrap();
    assert_eq!(old.len(), 2);
    let bind = pr(5, "opened-with-files", HEAD, Some(12));
    p.hub.cut(&old[0], 0);
    assert!(matches!(
        service().handle(&ctx, &bind).await,
        Handled::Stuck(_)
    ));
    play(&ctx, &bind).await;
    assert!(parts().await.unwrap().is_empty());
    play(&ctx, &pr(6, "read", HEAD, None)).await;
    play(&ctx, &ready(7, HEAD, None)).await;
    assert!(one(&ctx).await.choice.is_ok());
}

pub(super) fn bound_push(seq: u64, head: &str, push: u64) -> Message {
    let mut m = sync(seq, head, push);
    m.env.about.as_mut().unwrap().issue = Some(12);
    m
}

pub(super) fn read_a(seq: u64) -> Message {
    let mut m = pr(seq, "read", HEAD, Some(12));
    m.body["unresolved"] = json!(0);
    m
}

#[tokio::test]
async fn distinct_push_at_same_sha_needs_a_new_read_but_supplement_does_not() {
    for reverse in [false, true] {
        let (p, ctx, _a) = joined().await;
        let old = read_a(8);
        let new_push = bound_push(9, HEAD, 73);
        play(&ctx, &bound_push(7, HEAD, 71)).await;
        if reverse {
            play(&ctx, &new_push).await;
            play(&ctx, &old).await;
        } else {
            play(&ctx, &old).await;
            play(&ctx, &new_push).await;
        }
        assert!(one(&ctx).await.choice.unwrap_err().contains("draft"));
        play(&ctx, &pr(10, "unlabelled", HEAD, None)).await;
        play(&ctx, &ready(11, HEAD, None)).await;
        labels(&p, &ctx, 12, "other", 13, "ordinary").await;
        for m in [&old, &new_push] {
            play(&ctx, m).await;
        }
        assert!(one(&ctx).await.choice.unwrap_err().contains("draft"));
        let mut draft = read_a(13);
        draft.body["draft"] = json!(true);
        play(&ctx, &draft).await;
        assert_eq!(one(&ctx).await.choice.unwrap_err(), "draft PR");
        play(&ctx, &read_a(14)).await;
        play(&ctx, &bound_push(15, HEAD, 73)).await;
        assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 11);
    }
}

#[tokio::test]
async fn returning_read_and_distinct_push_can_arrive_in_either_order() {
    for draft in [true, false] {
        for read_first in [true, false] {
            for order in [[9, 10, 11], [11, 10, 9], [9, 11, 10]] {
                let (p, ctx, _a) = joined().await;
                play(&ctx, &bound_push(7, HEAD, 71)).await;
                play(&ctx, &read_a(8)).await;
                let (read_at, push_at) = if read_first { (10, 11) } else { (11, 10) };
                let mut read = read_a(read_at);
                read.body["draft"] = json!(draft);
                let push = bound_push(push_at, HEAD, 73);
                let away = bound_push(9, NEXT, 72);
                for seq in order {
                    let event = match seq {
                        9 => &away,
                        n if n == read_at => &read,
                        _ => &push,
                    };
                    play(&ctx, event).await;
                }
                play(&ctx, &pr(12, "unlabelled", HEAD, None)).await;
                play(&ctx, &ready(13, HEAD, None)).await;
                let step = one(&ctx).await;
                if draft {
                    assert_eq!(step.choice.as_ref().unwrap_err(), "draft PR");
                } else {
                    assert_eq!(step.choice.as_ref().unwrap().ready_at, 13);
                }
                labels(&p, &ctx, 14, "other", 13, "ordinary").await;
                for event in [&read, &push, &away] {
                    play(&ctx, event).await;
                    assert_eq!(one(&ctx).await, step);
                }
            }
        }
    }
}

#[tokio::test]
async fn an_old_push_cannot_confirm_a_pending_read_and_an_edit_expires_it() {
    let (_p, ctx, _a) = joined().await;
    for m in [
        bound_push(7, HEAD, 71),
        read_a(8),
        bound_push(9, NEXT, 72),
        read_a(10),
        bound_push(11, HEAD, 71),
    ] {
        play(&ctx, &m).await;
    }
    assert_eq!(one(&ctx).await.head, NEXT);
    let mut edit = pr(12, "opened", HEAD, None);
    edit.body = json!({"kind":"pull-request-edited","revision":{"updated_at":"2026-12-20T09:00:00Z","fingerprint":"a".repeat(64)}});
    for m in [
        edit,
        bound_push(13, HEAD, 73),
        pr(14, "unlabelled", HEAD, None),
        ready(15, HEAD, None),
    ] {
        play(&ctx, &m).await;
    }
    assert!(one(&ctx).await.choice.unwrap_err().contains("draft"));
    play(&ctx, &read_a(16)).await;
    assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 15);
}

// Review 12140. A staged sync cannot prove a binding, and must not
// supply a comparison to a different owner once a read proves the return.
#[tokio::test]
async fn returning_push_and_pending_read_must_agree_on_the_task() {
    for owner in [Some(13), None, Some(12)] {
        for order in [[6, 7], [7, 6]] {
            let (p, _, ctx, _a) = answered().await;
            play(&ctx, &ready(4, HEAD, None)).await;
            play(&ctx, &sync(5, NEXT, 72)).await;
            let mut push = sync(7, HEAD, 73);
            push.env.about.as_mut().unwrap().issue = owner;
            let pair = [read_a(6), push];
            for seq in order {
                play(&ctx, &pair[seq - 6]).await;
            }
            play(&ctx, &pr(8, "unlabelled", HEAD, None)).await;
            play(&ctx, &ready(9, HEAD, None)).await;
            let step = one(&ctx).await;
            if owner == Some(13) {
                assert_eq!(step.pr, None);
                assert!(step.choice.is_err());
            } else {
                assert_eq!(step.choice.as_ref().unwrap().ready_at, 9);
            }
            labels(&p, &ctx, 10, "other", 13, "ordinary").await;
            for m in &pair {
                play(&ctx, m).await;
                assert_eq!(one(&ctx).await, step);
            }
            if owner == Some(13) {
                play(&ctx, &read_a(11)).await;
                assert_eq!(one(&ctx).await.pr, None);
                play(&ctx, &sync(12, HEAD, 73)).await;
                assert_eq!(one(&ctx).await.pr, None);
                play(&ctx, &bound_push(13, HEAD, 73)).await;
                assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 9);
            }
        }
    }
}

pub(super) fn tier_two(seq: u64, head: &str) -> Message {
    let mut m = pr(seq, "labelled", head, Some(12));
    m.body["names"] = json!(["tier-2"]);
    m
}

#[tokio::test]
async fn every_intervening_head_is_checked_against_the_pending_read() {
    let mut headless = tier_two(11, NEXT);
    headless.env.about.as_mut().unwrap().head = None;
    for (middle, keeps_read) in [
        (tier_two(11, NEXT), false),
        (pr(11, "opened", NEXT, Some(12)), false),
        (pr(11, "opened-with-files", NEXT, Some(12)), false),
        (bound_push(11, NEXT, 72), false),
        (pr(11, "read", NEXT, Some(12)), false),
        (tier_two(11, HEAD), true),
        (headless, true),
    ] {
        for order in [
            [9, 10, 11, 12, 13, 14],
            [14, 13, 12, 11, 10, 9],
            [9, 10, 12, 13, 14, 11],
        ] {
            let (p, ctx, _a) = joined().await;
            play(&ctx, &bound_push(7, HEAD, 71)).await;
            play(&ctx, &read_a(8)).await;
            let away = if middle.body["push"] == 72 {
                sync(9, NEXT, 72)
            } else {
                bound_push(9, NEXT, 72)
            };
            let events = [
                away,
                read_a(10),
                middle.clone(),
                bound_push(12, HEAD, 73),
                tier_two(13, HEAD),
                ready(14, HEAD, None),
            ];
            for seq in order {
                play(&ctx, &events[seq - 9]).await;
            }
            let step = one(&ctx).await;
            if keeps_read {
                let candidate = step.choice.as_ref().unwrap();
                assert_eq!(candidate.ready_at, 14);
                assert_eq!(candidate.assessment.tier, 2);
                assert!(!candidate.assessment.review_receipt);
            } else {
                assert_eq!(
                    step.choice.as_ref().unwrap_err(),
                    "unknown draft at current head"
                );
            }
            labels(&p, &ctx, 15, "other", 13, "ordinary").await;
            for m in &events {
                play(&ctx, m).await;
            }
            assert_eq!(one(&ctx).await, step);
            let mut draft = read_a(16);
            draft.body["draft"] = json!(true);
            play(&ctx, &draft).await;
            assert_eq!(one(&ctx).await.choice.unwrap_err(), "draft PR");
            play(&ctx, &read_a(17)).await;
            assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 14);
        }
    }
}

#[tokio::test]
async fn skipped_metadata_push_can_make_a_later_comparison_stale() {
    for order in [
        [7, 8, 9],
        [7, 9, 8],
        [8, 7, 9],
        [8, 9, 7],
        [9, 7, 8],
        [9, 8, 7],
    ] {
        for supplement in ["sensitive/a", "ordinary"] {
            let (p, ctx, _a) = joined().await;
            let mut first = sync(7, HEAD, 71);
            first.body["files"] = json!(["sensitive/a"]);
            let mut newer = pr(8, "synchronized", HEAD, Some(12));
            newer.body["push"] = json!(73);
            let mut stale = bound_push(9, HEAD, 71);
            stale.body["files"] = json!([supplement]);
            let mut events = [first, newer, stale];
            index(&p, &mut events);
            for seq in order {
                play(&ctx, &events[seq - 7]).await;
            }
            play(&ctx, &read_a(10)).await;
            play(&ctx, &tier_two(11, HEAD)).await;
            play(&ctx, &ready(12, HEAD, None)).await;
            let step = one(&ctx).await;
            let candidate = step.choice.as_ref().unwrap();
            assert_eq!(candidate.ready_at, 12);
            assert_eq!(candidate.assessment.tier, 3);
            assert!(candidate.assessment.review_receipt);
            labels(&p, &ctx, 13, "other", 13, "ordinary").await;
            for event in &events {
                play(&ctx, event).await;
                assert_eq!(one(&ctx).await, step);
            }
        }
    }
}

#[tokio::test]
async fn late_push_refetches_reclaimed_paths_by_original_event_id() {
    let (p, ctx, _a) = joined().await;
    let mut events = [
        sync(7, HEAD, 71),
        pr(8, "synchronized", HEAD, Some(12)),
        bound_push(9, HEAD, 71),
        read_a(10),
        tier_two(11, HEAD),
        ready(12, HEAD, None),
    ];
    events[0].body["files"] = json!(["sensitive/a", "x".repeat(600_000)]);
    events[1].body["push"] = json!(73);
    events[2].body["files"] = json!(["ordinary"]);
    index(&p, &mut events);
    let parts = || ctx.hub.doc_keys("doc.coordinator.evidence.");
    play(&ctx, &events[0]).await;
    assert!(!parts().await.unwrap().is_empty());
    for event in &events[2..] {
        play(&ctx, event).await;
    }
    assert!(parts().await.unwrap().is_empty());
    assert_eq!(one(&ctx).await.choice.unwrap().assessment.tier, 2);
    labels(&p, &ctx, 13, "other", 13, "ordinary").await;
    play(&ctx, &events[1]).await;
    let step = one(&ctx).await;
    let assessment = &step.choice.as_ref().unwrap().assessment;
    assert_eq!((assessment.tier, assessment.review_receipt), (3, true));
    assert!(!parts().await.unwrap().is_empty());
    for event in &events {
        play(&ctx, event).await;
    }
    assert_eq!(one(&ctx).await, step);
}

// A new observation of B after the proved return to A interrupts the
// visit even though the observation cannot establish B on its own.
#[tokio::test]
async fn contradictory_snapshot_after_return_requires_another_push() {
    let mut b = pr(12, "read", NEXT, Some(12));
    b.body["unresolved"] = json!(0);
    let mut draft = b.clone();
    draft.body["draft"] = json!(true);
    let mut replay = bound_push(9, NEXT, 72);
    replay.place.seq = 12;
    for (snapshot, interrupted) in [
        (b, true),
        (draft, true),
        (pr(12, "opened", NEXT, Some(12)), true),
        (pr(12, "opened-with-files", NEXT, Some(12)), true),
        (tier_two(12, NEXT), true),
        (bound_push(12, NEXT, 72), true),
        (pr(12, "read", &"c".repeat(40), Some(12)), true),
        (pr(12, "read", NEXT, None), true),
        (read_a(12), false),
        (replay, false),
    ] {
        for (first, second) in [
            (read_a(10), bound_push(11, HEAD, 73)),
            (bound_push(10, HEAD, 73), read_a(11)),
        ] {
            for order in [
                [9, 10, 11, 12, 13, 14],
                [14, 13, 12, 11, 10, 9],
                [9, 10, 11, 13, 14, 12],
            ] {
                let (p, ctx, _a) = joined().await;
                let mut events = [
                    bound_push(7, HEAD, 71),
                    read_a(8),
                    bound_push(9, NEXT, 72),
                    first.clone(),
                    second.clone(),
                    snapshot.clone(),
                    tier_two(13, HEAD),
                    ready(14, HEAD, None),
                ];
                index(&p, &mut events);
                for seq in [7, 8].into_iter().chain(order) {
                    play(&ctx, &events[seq - 7]).await;
                }
                let step = one(&ctx).await;
                assert_eq!(
                    step.choice.is_err(),
                    interrupted,
                    "{order:?} {:?}",
                    snapshot.body
                );
                if !interrupted {
                    let c = step.choice.as_ref().unwrap();
                    assert_eq!(
                        (c.ready_at, c.assessment.tier, c.assessment.review_receipt),
                        (14, 2, false)
                    );
                } else if snapshot.env.about.as_ref().unwrap().head.as_deref() == Some(NEXT) {
                    assert!(step.choice.as_ref().unwrap_err().contains("new push"));
                }
                labels(&p, &ctx, 15, "other", 13, "ordinary").await;
                for m in &events {
                    play(&ctx, m).await;
                }
                assert_eq!(one(&ctx).await, step);
                play(&ctx, &read_a(16)).await;
                assert_eq!(one(&ctx).await.choice.is_err(), interrupted);
                for event in [
                    bound_push(17, HEAD, 74),
                    read_a(18),
                    tier_two(19, HEAD),
                    ready(20, HEAD, None),
                ] {
                    play(&ctx, &event).await;
                }
                assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 20);
                for stored in p.hub.stored() {
                    let m = stored.decode().unwrap();
                    if on_inputs(&m) {
                        let candidate = m.body["action"] == "candidate";
                        let state = if candidate { "applied" } else { "not-acted" };
                        assert_eq!(m.body["state"], state);
                        assert_eq!(m.body.get("tier").is_some(), candidate);
                    }
                }
            }
        }
    }
}

/// The head goes to `NEXT` and comes back, and is Ready again at 13.
pub(super) fn returned() -> [Message; 7] {
    [
        bound_push(7, HEAD, 71),
        read_a(8),
        bound_push(9, NEXT, 72),
        bound_push(10, HEAD, 73),
        read_a(11),
        tier_two(12, HEAD),
        ready(13, HEAD, None),
    ]
}

/// Play the events of [`returned`], up to the candidate that they make.
pub(super) async fn play_returned(ctx: &Ctx, events: &[Message; 7]) {
    for event in events {
        play(ctx, event).await;
    }
    assert_eq!(one(ctx).await.choice.unwrap().ready_at, 13);
}

#[tokio::test]
async fn an_open_and_old_supplement_cannot_reestablish_an_interrupted_visit() {
    let (_p, ctx, _a) = joined().await;
    play_returned(&ctx, &returned()).await;
    for event in [
        pr(14, "read", NEXT, Some(12)),
        pr(15, "opened-with-files", HEAD, Some(12)),
        bound_push(16, HEAD, 73),
        read_a(17),
        tier_two(18, HEAD),
        ready(19, HEAD, None),
    ] {
        play(&ctx, &event).await;
        assert!(one(&ctx).await.choice.is_err());
    }
    // The uninterrupted read at 17 may precede the distinct return.
    play(&ctx, &bound_push(20, HEAD, 74)).await;
    assert!(one(&ctx).await.choice.is_err());
    play(&ctx, &tier_two(21, HEAD)).await;
    play(&ctx, &ready(22, HEAD, None)).await;
    assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 22);
}

#[tokio::test]
async fn expired_original_waits_for_a_fresh_comparison_without_stalling_delivery() {
    let (p, ctx, _a) = joined().await;
    let mut events = [
        sync(7, HEAD, 71),
        pr(8, "synchronized", HEAD, Some(12)),
        bound_push(9, HEAD, 71),
        read_a(10),
        tier_two(11, HEAD),
        ready(12, HEAD, None),
    ];
    events[0].body["files"] = json!(["sensitive/a"]);
    events[1].body["push"] = json!(73);
    events[2].body["files"] = json!(["ordinary"]);
    index(&p, &mut events);
    play(&ctx, &events[0]).await;
    for m in &events[2..] {
        play(&ctx, m).await;
    }
    let before = one(&ctx).await;
    assert_eq!(before.choice.as_ref().unwrap().assessment.tier, 2);

    // Restore the journal on the same fixture with only the later EVT
    // inputs retained. Keep their places by filling slot 7 with another ID.
    let journal = ctx
        .hub
        .doc_get("doc.coordinator.pool")
        .await
        .unwrap()
        .unwrap();
    let (restart, recovered, _b) = joined().await;
    revise(&restart, "coordinator", "doc.coordinator.pool", |v| {
        *v = journal.value
    })
    .await;
    let mut original = events[0].clone();
    events[0] = ready(7, HEAD, None);
    events[0].env.id = "unrelated".into();
    index(&restart, &mut events);
    assert!(
        recovered
            .hub
            .fetch(&original.env.id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(one(&recovered).await, before);
    play(&recovered, &events[1]).await;
    let wait = one(&recovered).await;
    assert_eq!(
        wait.choice.as_ref().unwrap_err(),
        "missing complete head comparison"
    );
    labels(&restart, &recovered, 13, "other", 13, "ordinary").await;
    for event in &events[1..] {
        play(&recovered, event).await;
        assert_eq!(one(&recovered).await, wait);
    }
    // The ID can reappear after expiry. Another observation must not
    // pick up that later place as the original comparison.
    inject(&restart, &mut original);
    play(&recovered, &original).await;
    play(&recovered, &read_a(18)).await;
    assert_eq!(one(&recovered).await, wait);
    let mut replacement = bound_push(19, HEAD, 73);
    replacement.body["files"] = json!(["sensitive/a"]);
    play(&recovered, &replacement).await;
    let candidate = one(&recovered).await.choice.unwrap();
    assert_eq!(
        (
            candidate.ready_at,
            candidate.assessment.tier,
            candidate.assessment.review_receipt
        ),
        (12, 3, true)
    );
}

#[tokio::test]
async fn only_the_selected_payload_survives_successive_large_pushes() {
    for indexed in [false, true] {
        let (p, ctx, _a) = joined().await;
        let mut events: Vec<_> = (7..=12)
            .map(|seq| {
                let mut m = sync(seq, if seq % 2 == 0 { HEAD } else { NEXT }, 70 + seq);
                m.body["files"] = json!([format!("sensitive/{seq}/{}", "x".repeat(300_000))]);
                m
            })
            .collect();
        if indexed {
            index(&p, &mut events);
        }
        for event in &events {
            play(&ctx, event).await;
        }
        let parts = ctx.hub.doc_keys("doc.coordinator.evidence.").await.unwrap();
        assert!(parts.is_empty(), "indexed={indexed}, parts={}", parts.len());
        play(&ctx, &read_a(13)).await;
        play(&ctx, &tier_two(14, HEAD)).await;
        play(&ctx, &ready(15, HEAD, None)).await;
        assert_eq!(one(&ctx).await.choice.unwrap().assessment.tier, 3);
    }
}
