//! A change goes no further while a question to the owner is open (#4503).
use super::ask_again::{step, take};
use super::landing::{asked, give, keeps_contracts, lands, queue};
use super::*;
use crate::question::{answer, ask, over};
use crate::step::{refusal, set_aside};

fn told(p: &Player) -> Vec<Message> {
    let mut said = decisions(p, "park");
    said.retain(|m| m.body["rule"] == "owner-question");
    said
}

#[tokio::test]
async fn a_ready_gets_its_review_and_its_landing_after_the_answers() {
    let (mut p, unit, ctx, m) = setup_route(14, true, false).await;
    let answering = p.answer_requests(&unit).await;
    upgrade(&p, 20);
    // The pull request's number is the task's too.
    ask(&p, "q-0123abcd", Some("demo#40")).await;
    for _ in 0..2 {
        give(&ctx, &m).await;
    }
    assert!(asks(&p).is_empty() && all(&p, "req.bridge.bind").is_empty());
    let said = told(&p);
    assert_eq!(said.len(), 1);
    // State goes on to show where the change stands.
    assert_eq!(said[0].body["state"], "not-acted");
    assert!(
        said[0].body["reason"]
            .as_str()
            .unwrap()
            .contains("q-0123abcd")
    );

    answer(&p, "q-0123abcd", "answered").await;
    give(&ctx, &over(&p, &ctx, 1).await).await;
    assert_eq!(asks(&p).len(), 1);

    // The review that runs finishes, and its receipt counts after the answer.
    ask(&p, "q-89abcdef", Some("demo#12")).await;
    give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
    assert!(asked(&p).is_empty());
    upgrade(&p, 50);
    answer(&p, "q-89abcdef", "closed").await;
    give(&ctx, &over(&p, &ctx, 2).await).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

/// Neither was ever asked for: the question came before the Ready.
#[tokio::test]
async fn a_step_takes_the_first_review_and_the_first_landing_past_the_question() {
    const Q: &str = "q-0123abcd";
    let (mut p, unit, ctx, m) = setup_route(14, true, false).await;
    let answering = p.answer_requests(&unit).await;
    upgrade(&p, 20);
    ask(&p, Q, Some("demo#12")).await;
    give(&ctx, &m).await;
    assert!(asks(&p).is_empty());
    let land = |id: &str| step(id, |b| b["value"]["step"] = json!("land"));
    // The landing needs its review all the same.
    refusal(take(&lands(), &ctx, &land("ov-1")).await);
    assert!(asks(&p).is_empty() && asked(&p).is_empty());

    let review = step("ov-2", |_| ());
    let named = |aside: Vec<String>| assert!(aside[0].contains(Q), "{aside:?}");
    for _ in 0..2 {
        named(set_aside(take(&lands(), &ctx, &review).await));
        assert_eq!(asks(&p).len(), 1);
    }
    let by = |action: &str, request: &str| {
        let decision = decisions(&p, action).pop().unwrap();
        assert_eq!(decision.body["rule"], "override");
        assert_eq!(decision.body["override"], json!({ "request": request }));
        assert!(decision.body["reason"].as_str().unwrap().contains(Q));
        decision
    };
    assert!(by("review", "ov-2").body["binding"].is_object());

    // The hold stays for the rest, also once the review is there.
    give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
    give(&ctx, &changed(42)).await;
    assert!(asked(&p).is_empty());
    upgrade(&p, 50);
    named(set_aside(take(&lands(), &ctx, &land("ov-3")).await));
    assert_eq!(asked(&p).len(), 1);
    by("land", "ov-3");
    queue(&p, asked(&p).last()).await;
    give(&ctx, &changed(60)).await;
    answer(&p, Q, "answered").await;
    give(&ctx, &over(&p, &ctx, 1).await).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}
