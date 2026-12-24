//! A change goes no further while a question to the owner is open (#4503).
use super::landing::{asked, give, keeps_contracts};
use super::*;
use crate::question::{answer, ask, over};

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
