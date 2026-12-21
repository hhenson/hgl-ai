//! Reviews 12123, 12127 and comment 103643. Exercise skipped originals, PR visits
//! before binding, and the two orders of a returning push and its read.
use super::{
    regressions::{joined, sync},
    *,
};

// joined() has already published three decisions. Put the joining facts
// and subsequent inputs on EVT so fetch can find each original by ID.
fn index(p: &Player, events: &mut [Message]) {
    for mut m in [
        ready(4, HEAD, None),
        pr(5, "opened-with-files", HEAD, Some(12)),
        pr(6, "read", HEAD, None),
    ] {
        inject(p, &mut m);
    }
    for (seq, m) in (7..).zip(events) {
        inject(p, m);
        assert_eq!(m.place.seq, seq);
    }
}

#[tokio::test]
async fn duplicate_before_skipped_read_uses_the_original_place() {
    for draft in [true, false] {
        let (p, ctx) = joined().await;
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
    let (p, ctx) = joined().await;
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
    let (p, ctx) = joined().await;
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
        let (p, _, ctx, _) = setup().await;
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
async fn a_provisional_move_cannot_discard_the_return_comparison() {
    for order in [[8, 9, 7, 10, 11, 12], [7, 8, 9, 10, 11, 12]] {
        let (p, ctx) = joined().await;
        let events = [
            sync(7, NEXT, 77),
            sync(8, HEAD, 78),
            pr(9, "read", NEXT, None),
            pr(10, "read", HEAD, None),
            pr(11, "unlabelled", HEAD, None),
            ready(12, HEAD, None),
        ];
        for seq in order {
            play(&ctx, &events[seq - 7]).await;
        }
        assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 12);
        labels(&p, &ctx, 13, "other", 13, "ordinary").await;
        play(&ctx, &events[1]).await;
        assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 12);
    }
}

#[tokio::test]
async fn interrupted_part_deletion_resumes_on_a_frozen_stage() {
    let (p, _, ctx) = prepared().await;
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

fn bound_push(seq: u64, head: &str, push: u64) -> Message {
    let mut m = sync(seq, head, push);
    m.env.about.as_mut().unwrap().issue = Some(12);
    m
}

fn read_a(seq: u64) -> Message {
    let mut m = pr(seq, "read", HEAD, Some(12));
    m.body["unresolved"] = json!(0);
    m
}

#[tokio::test]
async fn distinct_push_at_same_sha_needs_a_new_read_but_supplement_does_not() {
    for reverse in [false, true] {
        let (p, ctx) = joined().await;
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
                let (p, ctx) = joined().await;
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
    let (_p, ctx) = joined().await;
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
