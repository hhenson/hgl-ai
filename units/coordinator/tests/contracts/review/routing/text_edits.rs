//! An edit of a pull request's title or text, at any time before its landing
//! (hgl-ai#3738). The adaptor states it without the paths, and a read after it.
use super::{
    landing::{asked, give, lands},
    *,
};

const LOST: &str = "missing complete head comparison";

fn edited(seq: u64, kind: &str) -> Message {
    let mut m = pr(seq, "read", HEAD, None);
    m.body = json!({"kind":"pull-request-edited","revision":{
        "updated_at":"2026-12-20T09:00:00Z","fingerprint":"a".repeat(64)}});
    match kind {
        "text" => m.body["base_changed"] = json!(false),
        "base" => m.body["base_changed"] = json!(true),
        "unsaid" => (),
        _ => unreachable!(),
    }
    m
}

fn read(seq: u64) -> Message {
    pr(seq, "read", HEAD, Some(12))
}

/// A change whose review is asked for, and the clean receipt that answers it.
async fn in_review() -> (Player, Ctx, Answering, Message) {
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let clean = receipt(&asks(&p)[0], 43, NEON, "clean");
    (p, ctx, answering, clean)
}

#[tokio::test]
async fn an_edit_of_the_text_alone_still_asks_for_the_landing_with_no_new_ready() {
    // The receipt comes after the edit's read, or between the two.
    for late in [41, 44] {
        let (p, ctx, _a, clean) = in_review().await;
        give(&ctx, &edited(40, "text")).await;
        // A title can make a draft, so nothing is asked before the read.
        assert_eq!(
            one(&ctx).await.choice.unwrap_err(),
            "unknown draft at current head"
        );
        let mut rest = [read(late), clean];
        rest.sort_by_key(|m| m.place.seq);
        for m in &rest {
            assert!(asked(&p).is_empty());
            give(&ctx, m).await;
        }
        assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 7);
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
        // One more, once the landing is asked for.
        for m in [edited(45, "text"), read(46)] {
            give(&ctx, &m).await;
        }
        assert!(one(&ctx).await.choice.is_ok());
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    }
}

#[tokio::test]
async fn what_was_asked_before_an_edit_of_the_text_is_not_asked_again() {
    for draft in [false, true] {
        let (p, unit, ctx, m) = setup_route(14, true, true).await;
        let _a = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        let sent = || (asks(&p).len(), all(&p, "note.signoff").len());
        assert_eq!(sent(), (1, 1));
        let mut now = read(41);
        now.body["draft"] = json!(draft);
        for m in [edited(40, "text"), now] {
            give(&ctx, &m).await;
            assert_eq!(sent(), (1, 1));
        }
        // A draft withdraws both, so the change that is none again asks anew.
        give(&ctx, &read(42)).await;
        let times = 1 + usize::from(draft);
        assert_eq!(sent(), (times, times));
    }
}

#[tokio::test]
async fn an_edit_that_can_have_moved_the_base_drops_the_comparison() {
    for kind in ["base", "unsaid"] {
        let (p, ctx, _a, clean) = in_review().await;
        // An edit of the text after it brings nothing back.
        for m in [edited(40, kind), edited(41, "text"), read(42), clean] {
            give(&ctx, &m).await;
        }
        assert_eq!(one(&ctx).await.choice.unwrap_err(), LOST, "{kind}");
        assert!(asked(&p).is_empty(), "{kind}");
    }
}

#[tokio::test]
async fn an_edit_that_states_no_boolean_is_refused() {
    let (_p, ctx, _a, _) = in_review().await;
    let mut bad = edited(40, "text");
    bad.body["base_changed"] = json!("main");
    let outcome = lands().handle(&ctx, &bad).await;
    assert!(matches!(outcome, Handled::Refused(_)), "{outcome:?}");
}
