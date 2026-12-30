//! A change goes no further while a question to the owner is open (#4503).
use super::ask_again::{step, take};
use super::landing::{asked, give, keeps_contracts, lands, queue};
use super::*;
use crate::question::{answer, ask, holds, over};
use crate::room::assigned;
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

const IMPL: &str = "doc.bridge.seat.worker.impl.demo.12";

/// The question holds demo#12, and the coordinator takes the watcher's word.
/// It names the pull request, which state does not link to the task yet.
async fn held(p: &Player, ctx: &Ctx) {
    ask(p, "q-0123abcd", Some("demo#40")).await;
    hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    give(ctx, &holds(p)[0]).await;
}

/// The Ready is in, and its review waits: no account took it then.
async fn unreviewed(p: &Player, ctx: &Ctx, m: &Message) {
    let limit = async |n: Value| {
        revise(p, "rules", "doc.rules.rules", |r| {
            r["accounts"]["codex-b"]["workers"] = n;
        })
        .await;
    };
    limit(json!(0)).await;
    give(ctx, m).await;
    assert!(asks(p).is_empty());
    limit(json!(9)).await;
}

/// N is 1, and the task is idle after its Ready (#4570).
#[tokio::test]
async fn a_held_task_lends_its_place_and_goes_on_over_a_full_count() {
    let (mut p, unit, ctx, m) = setup_route(14, true, false).await;
    let answering = p.answer_requests(&unit).await;
    upgrade(&p, 20);
    counts(&p, 1).await;
    give(&ctx, &queued(&p, 22, 77).await).await;
    unreviewed(&p, &ctx, &m).await;
    assert!(assigned(&p).is_empty());
    held(&p, &ctx).await;
    assert_eq!(assigned(&p), [77]);
    give(&ctx, &queued(&p, 23, 66).await).await;
    assert!(asks(&p).is_empty());

    answer(&p, "q-0123abcd", "answered").await;
    give(&ctx, &over(&p, &ctx, 1).await).await;
    assert_eq!((asks(&p).len(), assigned(&p)), (1, vec![77]));
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_hold_that_another_event_found_first_offers_the_place_too() {
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    let answering = p.answer_requests(&unit).await;
    upgrade(&p, 20);
    counts(&p, 1).await;
    give(&ctx, &queued(&p, 22, 77).await).await;
    ask(&p, "q-0123abcd", Some("demo#12")).await;
    give(&ctx, &m).await;
    assert!(asks(&p).is_empty() && assigned(&p).is_empty());
    for _ in 0..2 {
        hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
        assert_eq!(holds(&p).len(), 1);
        give(&ctx, &holds(&p)[0]).await;
        assert_eq!(assigned(&p), [77]);
    }
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_held_task_with_a_build_running_keeps_its_place() {
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    let answering = p.answer_requests(&unit).await;
    upgrade(&p, 20);
    counts(&p, 1).await;
    revise(&p, "bridge.host-a", IMPL, |d| {
        d["asks"] = json!([{"id":"ask-1","kind":"build","ref":"b-1"}]);
    })
    .await;
    give(&ctx, &queued(&p, 22, 77).await).await;
    unreviewed(&p, &ctx, &m).await;
    held(&p, &ctx).await;
    assert!(assigned(&p).is_empty());
    answer(&p, "q-0123abcd", "answered").await;
    give(&ctx, &over(&p, &ctx, 1).await).await;
    assert_eq!((asks(&p).len(), assigned(&p).len()), (1, 0));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_step_under_the_question_counts_while_its_worker_is_about_to_work() {
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    let answering = p.answer_requests(&unit).await;
    upgrade(&p, 20);
    counts(&p, 1).await;
    held(&p, &ctx).await;
    give(&ctx, &m).await;
    set_aside(take(&lands(), &ctx, &step("ov-1", |_| ())).await);
    assert_eq!(asks(&p).len(), 1);
    give(&ctx, &queued(&p, 22, 77).await).await;
    assert!(assigned(&p).is_empty());
    // Its reviewer is bound and idle, so nothing of the task goes on again.
    bridge_wrote(&p, &bind_requests(&p)[0]).await;
    give(&ctx, &queued(&p, 23, 66).await).await;
    assert_eq!(assigned(&p), [66]);
    assert!(answering.findings().is_empty());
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

/// The step's first bind gets no answer, and then its number is void. The pick
/// that takes its place is still the step's, however often that happens.
#[tokio::test]
async fn a_step_past_the_question_keeps_its_mark_when_its_reviewer_is_picked_anew() {
    const Q: &str = "q-0123abcd";
    let (mut p, unit, ctx, m) = setup_route(14, true, false).await;
    upgrade(&p, 20);
    ask(&p, Q, Some("demo#12")).await;
    give(&ctx, &m).await;
    let review = step("ov-1", |_| ());
    let silence = async {
        p.hub.until(|_| !bind_requests(&p).is_empty()).await;
        p.clock.set(bind_requests(&p)[0].env.until.unwrap());
        std::future::pending::<()>().await
    };
    let d = lands();
    let outcome = tokio::select! {
        outcome = take(&d, &ctx, &review) => outcome,
        () = silence => unreachable!(),
    };
    let aside = set_aside(outcome);
    assert!(aside[0].contains(Q), "{aside:?}");
    assert!(aside[1].contains("no answer yet"), "{aside:?}");
    assert!(asks(&p).is_empty());

    // Each number that was asked for is void, so each new pick has the next one.
    let first = bind_requests(&p).remove(0);
    let seat = first.body["worker"].clone();
    let worker: Seat = serde_json::from_value(seat.clone()).unwrap();
    let key = format!("doc.bridge.seat.{}", worker.key().unwrap());
    let doc = json!({"seat":seat,"repo":"demo","issue":12,"bindings":[],"voided":[1]});
    p.connect("bridge.host-b")
        .doc_create(&key, doc)
        .await
        .unwrap();
    for (n, silent) in [(1, "host-b"), (2, "none")] {
        p.clock.advance(chrono::Duration::seconds(300));
        let due = binds_due(&p, &ctx, n).await.pop().unwrap();
        let outcome = with_silence(lands(), &p, &ctx, &due, silent).await;
        assert_eq!(outcome, Handled::Done);
        let binds = bind_requests(&p);
        assert_eq!(binds.len(), n + 1);
        assert_eq!(binds[n].body["number"], n + 1);
        revise(&p, "bridge.host-b", &key, |d| d["voided"] = json!([1, 2])).await;
    }
    assert_eq!(asks(&p).len(), 1);
    let sent = decisions(&p, "review");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].body["rule"], "override");
    assert_eq!(sent[0].body["override"], json!({"request":"ov-1"}));
    assert!(sent[0].body["reason"].as_str().unwrap().contains(Q));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_join_without_no_hold_leaves_the_review_held() {
    for waived in [false, true] {
        let (mut p, unit, ctx, m) = setup_route(14, true, false).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            let needs = if waived {
                json!(["no-hold"])
            } else {
                json!([])
            };
            r["flow"] = json!([{"id":"quick","steps":{"join":{"needs":needs}}}]);
            if waived {
                r["waivers"] = json!({"hold":{"repo":"demo","issue":12,"head":HEAD,
                    "proof":"no-hold","until":"20991230T120000Z",
                    "set":{"rev":1,"at":"20261220T090000Z","by":"operator","reason":"urgent"}}});
            }
        })
        .await;
        let _a = p.answer_requests(&unit).await;
        upgrade(&p, 20);
        ask(&p, "q-0123abcd", Some("demo#12")).await;
        give(&ctx, &m).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 0));
        assert!(all(&p, "req.bridge.bind").is_empty());
        keeps_contracts(&mut p, &unit);
    }
}
