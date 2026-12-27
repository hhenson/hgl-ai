//! #3470: the review policy says at each stage whether a reviewer of a family
//! that wrote the change counts. Here every model is of the writer's family.
use super::landing::{asked, give, lands};
use super::*;

/// Every stage of the policy states this.
fn counts(r: &mut Value, on: bool) {
    for rule in r["review"]["rule"].as_array_mut().unwrap() {
        for path in rule["path"].as_array_mut().unwrap() {
            for stage in path["stage"].as_array_mut().unwrap() {
                stage["writer_family_counts"] = json!(on);
            }
        }
    }
}
async fn set(p: &Player, on: bool) {
    revise(p, "rules", "doc.rules.rules", |r| counts(r, on)).await;
}
/// No lander event has named `main` yet.
async fn one_family() -> (Player, UnitToml, Ctx, Message) {
    let all = setup_with_main(14, true, false, None).await;
    revise(&all.0, "rules", "doc.rules.rules", |r| {
        for model in r["models"].as_object_mut().unwrap().values_mut() {
            model["family"] = json!("gpt");
        }
    })
    .await;
    all
}
/// The receipt states the reviewer's true family.
fn by_writer(note: &Message, seq: u64, verdict: &str) -> Message {
    let mut m = receipt(note, seq, NEON, verdict);
    m.body["family"] = json!("gpt");
    m
}
async fn health(ctx: &Ctx) -> String {
    let mut checks = lands().checks(ctx).await;
    checks.retain(|c| c.name == "writer-family");
    checks.pop().unwrap().detail
}

#[tokio::test]
async fn a_review_that_needs_another_family_does_not_park_the_next_task() {
    let (mut p, unit, ctx, _) = setup_candidate(14, true, false, None, None).await;
    implementor(&p, 12).await;
    let mut began = event("bridge/evt.bridge.turn.v2.examples/ok/started", 7);
    let mut wrote = writer(8);
    wrote.body["family"] = json!("gpt");
    for field in ["model", "family"] {
        began.body[field] = wrote.body[field].clone();
    }
    began.body["carried"] = began.body["start_head"].clone();
    began.body["wrote"] = json!(["gemini"]);
    play(&ctx, &began).await;
    play(&ctx, &wrote).await;
    super::counts(&p, 3).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["models"]["claude-opus-5-5"]["family"] = json!("gpt");
        r["models"][NEON]["family"] = json!("gemini");
        r["models"][SOL]["family"] = json!("gpt");
        r["accounts"]["codex-b"]["workers"] = json!(9);
        r["accounts"]["codex-b"]
            .as_object_mut()
            .unwrap()
            .remove("models");
        r["mix"]
            .as_array_mut()
            .unwrap()
            .retain(|row| row["role"] != "review-final");
        r["mix"][0]["models"] = json!([
            {"model":NEON,"accounts":["codex-b"]},
            {"model":SOL,"accounts":["codex-b"]}
        ]);
        r["review"] = json!({"rule":[{"id":"review","path":[{"id":"one","stage":[{
            "id":"first","proof":["bridge"],"main":"any","writer_family_counts":false
        }]}]}]});
    })
    .await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &ready(9, HEAD, Some(40))).await;
    let other = queued(&p, 22, 77).await;
    give(&ctx, &other).await;

    assert_eq!(crate::room::assigned(&p), [77]);
    assert!(asks(&p).is_empty());
    let parks = decisions(&p, "park");
    let waits: Vec<_> = parks.iter().filter(|m| m.body["for"] == "family").collect();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].env.about.as_ref().unwrap().issue, Some(12));
    let reason = waits[0].body["reason"].as_str().unwrap();
    assert!(
        reason.contains("gemini") && reason.contains("gpt"),
        "{reason}"
    );
    assert!(
        reason.contains("Configure an independent review account"),
        "{reason}"
    );
    assert_eq!(all(&p, "note.escalate").len(), 1);

    set(&p, false).await;
    give(&ctx, &changed(40)).await;
    assert_eq!(all(&p, "note.escalate").len(), 1);
    assert!(asks(&p).is_empty());

    set(&p, true).await;
    give(&ctx, &changed(41)).await;
    let reviews = asks(&p);
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].env.about.as_ref().unwrap().issue, Some(12));
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn the_setting_takes_effect_with_the_next_rules_and_health_shows_it() {
    let (p, unit, ctx, m) = one_family().await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    assert!(asks(&p).is_empty());
    let said = decisions(&p, "escalate").pop().unwrap();
    let why = said.body["reason"].as_str().unwrap();
    assert!(why.contains("family gpt wrote the change"), "{why}");
    assert!(health(&ctx).await.starts_with("off: "));

    set(&p, true).await;
    give(&ctx, &changed(40)).await;
    let shown = health(&ctx).await;
    assert!(shown.starts_with("on: "), "{shown}");
    assert!(shown.contains("gpt-only-complex/neon/first"), "{shown}");
    let review = decisions(&p, "review").pop().unwrap();
    assert_eq!(review.body["binding"]["model"], NEON);
    let why = review.body["reason"].as_str().unwrap();
    assert!(why.contains("gpt also wrote the change"), "{why}");
    give(&ctx, &by_writer(&asks(&p)[0], 41, "clean")).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_receipt_counts_by_the_setting_in_force_when_it_is_judged() {
    for on in [false, true] {
        let (p, unit, ctx, m) = one_family().await;
        set(&p, true).await;
        let _a = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        set(&p, on).await;
        give(&ctx, &by_writer(&asks(&p)[0], 41, "clean")).await;
        assert_eq!(asked(&p).len(), usize::from(on));
        let told = decisions(&p, "escalate");
        assert_eq!(told.is_empty(), on, "{told:?}");
    }
}

/// A finding of a reviewer that was not asked needs a later clean review that counts.
#[tokio::test]
async fn a_clean_review_by_the_writers_family_answers_a_finding_where_it_counts() {
    for on in [false, true] {
        let (p, unit, ctx, m) = one_family().await;
        set(&p, true).await;
        let _a = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        let mut finding = by_writer(&asks(&p)[0], 41, "findings");
        finding.body["reviewer"]["role"] = json!("review-final");
        let body = finding.body.as_object_mut().unwrap();
        body.remove("receipt_checkout");
        give(&ctx, &finding).await;
        assert!(asked(&p).is_empty());
        set(&p, on).await;
        give(&ctx, &by_writer(&asks(&p)[0], 42, "clean")).await;
        assert_eq!(asked(&p).len(), usize::from(on));
    }
}
