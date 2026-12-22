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
