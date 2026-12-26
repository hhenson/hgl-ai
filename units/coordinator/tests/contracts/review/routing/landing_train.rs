//! #6010 reports standalone checks on published main. Only the lander sees
//! the merge onto the preceding member and judges the train there.
use super::*;

const PREFIX: &str = "c7e2a90c4d5f60718293a4b5c6d7e8f901122334";

fn waiting(seq: u64) -> Message {
    let mut m = stands(seq, MAIN, "holds");
    m.body["outcome"] = json!("not_ready");
    m.body["summary"] = json!("waiting to join the train");
    let batch = &mut m.body["lines"][8];
    assert_eq!(batch["name"], "batch");
    batch["status"] = json!("missing");
    batch["record"] = json!(format!(
        "waiting to join the train on {PREFIX}: missing receipt"
    ));
    m
}

async fn published(ctx: &Ctx) -> Value {
    let main = ctx
        .hub
        .doc_get("doc.coordinator.main.demo")
        .await
        .unwrap()
        .unwrap();
    main.value["known"]["main"].clone()
}

async fn parked(p: &Player, ctx: &Ctx) {
    for event in [waiting(43), waiting(43), waiting(44)] {
        give(ctx, &re(p, event)).await;
        assert_eq!(published(ctx).await, MAIN);
        let land = &standing(ctx).await["routing"]["land"];
        assert_eq!(land["state"], "Queued");
        assert_eq!(land["entry"], asked(p)[0].env.id);
        assert_eq!(land["denied_at"], 0);
        assert!(land["missing"].is_null());
        assert_eq!((asked(p).len(), asks(p).len()), (1, 1));
        assert!(decisions(p, "escalate").is_empty());
    }
}

#[tokio::test]
async fn a_prefix_wait_leaves_the_ask_until_a_real_review_is_missing() {
    let (mut p, unit, ctx, _a) = queued(|r| {
        carries(r);
        r["review"]["rule"][0]["path"][0]["stage"][0]["train_main"] = json!("current");
    })
    .await;
    parked(&p, &ctx).await;
    // Carry to the new published main is possible until line 2 denies it.
    let missing = re(&p, stands(45, LATER, "missing"));
    give(&ctx, &missing).await;
    give(&ctx, &missing).await;
    assert_eq!(published(&ctx).await, LATER);
    assert_eq!(standing(&ctx).await["routing"]["land"]["denied_at"], 45);
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    let clean = seen_at(receipt(&asks(&p)[1], 46, NEON, "clean"), LATER);
    give(&ctx, &clean).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    keeps_contracts(&mut p, &unit);
}

fn first(seq: u64, tip: &str) -> Message {
    let mut m = landed(seq);
    let a = m.env.about.as_mut().unwrap();
    a.issue = Some(13);
    a.pr = Some(41);
    a.head = Some(NEXT.into());
    m.body["merge"] = json!({"previous_main":MAIN,"merge_commit":PREFIX,"resulting_main":tip});
    m
}

#[tokio::test]
async fn each_landed_member_names_the_final_main_and_ends_its_own_task() {
    for settled in [false, true] {
        let (mut p, unit, ctx, _a) = ordinary().await;
        let mut member = status(42, MAIN);
        member.body["lines"][8]["record"] =
            json!(format!("train member 2 of 2 on {PREFIX}, tip {LATER}"));
        give(&ctx, &re(&p, member)).await;
        assert_eq!(published(&ctx).await, MAIN);
        if settled {
            queue(&p, None).await;
        }

        let mut second = landed(44);
        second.body["merge"] =
            json!({"previous_main":PREFIX,"merge_commit":LATER,"resulting_main":LATER});
        for m in [first(43, LATER), second] {
            give(&ctx, &m).await;
            give(&ctx, &m).await;
            assert_eq!(published(&ctx).await, LATER);
        }
        let ended: Vec<_> = decisions(&p, "landed").iter().map(|m| on(m).0).collect();
        assert_eq!(ended, [Some(13), Some(12)]);
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
        keeps_contracts(&mut p, &unit);
    }
}

// A and C have left the queue. B waits beside their train.
#[tokio::test]
async fn a_parked_ask_is_reassessed_once_at_the_tip_without_queue_evidence() {
    let (mut p, unit, ctx, _a) = queued(|_| ()).await;
    parked(&p, &ctx).await;
    let a = first(45, LATER);
    give(&ctx, &a).await;
    give(&ctx, &a).await;
    assert_eq!(published(&ctx).await, LATER);
    assert_eq!(decisions(&p, "landed").len(), 1);
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));

    let mut c = landed(46);
    let about = c.env.about.as_mut().unwrap();
    about.issue = Some(14);
    about.pr = Some(42);
    about.head = Some("d".repeat(40));
    c.body["merge"] = json!({"previous_main":PREFIX,"merge_commit":LATER,"resulting_main":LATER});
    give(&ctx, &c).await;
    give(&ctx, &c).await;
    assert_eq!(decisions(&p, "landed").len(), 2);
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    assert_eq!(on(&asks(&p)[1]).2.as_deref(), Some(HEAD));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn the_first_member_still_offers_room_to_other_repositories() {
    let (mut p, unit, ctx, _a) = eligible(None).await;
    let mut member = first(50, LATER);
    member.env.about.as_mut().unwrap().head = Some(HEAD.into());
    // An absent mark also means rules.
    member.body.as_object_mut().unwrap().remove("mark");
    give(&ctx, &member).await;
    let issues = || {
        asked(&p)
            .iter()
            .map(|m| on(m).0.unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(issues(), [14]);
    give(&ctx, &changed(51)).await;
    assert_eq!(issues(), [14, 12]);
    keeps_contracts(&mut p, &unit);
}

// A late report can name a newer published main even with no tip event
// to follow. It must never install a lasting wait for that event.
#[tokio::test]
async fn a_late_landing_allows_reconciliation_without_a_tip_event() {
    for mark in ["owner", "followed", "rules"] {
        let (mut p, unit, ctx, _a) = queued(|_| ()).await;
        let mut late = first(42, LATER);
        late.body["mark"] = json!(mark);
        give(&ctx, &late).await;
        assert_eq!(published(&ctx).await, LATER);
        if mark != "rules" {
            assert_eq!(asks(&p).len(), 2, "{mark}");
        }
        give(&ctx, &changed(43)).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2), "{mark}");
        keeps_contracts(&mut p, &unit);
    }
}

fn by_risk(r: &mut Value) {
    r["review"] =
        example("rules/doc.rules.v2.examples/ok/review-train-by-risk.json")["review"].take();
}

// Require a review at either risk, so changing the label only changes the rule.
async fn ordinary() -> (Player, UnitToml, Ctx, Answering) {
    let mut w = writer(3);
    w.body["family"] = json!("gpt");
    let (p, unit, ctx) = setup_unopened(14, true, Some(MAIN), Some(w)).await;
    revise(&p, "rules", "doc.rules.rules", by_risk).await;
    labels(&p, &ctx, 5, "demo", 12, "ordinary").await;
    let mut open = pr(6, "opened-with-files", HEAD, Some(12));
    open.body["files"] = json!(["sensitive/lib.rs"]);
    let answering = p.answer_requests(&unit).await;
    for m in [
        open,
        pr(7, "read", HEAD, Some(12)),
        ready(8, HEAD, Some(40)),
    ] {
        give(&ctx, &m).await;
    }
    let reviews = decisions(&p, "review");
    assert_eq!(reviews.len(), 1, "{:?}", decisions(&p, "escalate"));
    assert!(
        reviews[0].body["reason"]
            .as_str()
            .unwrap()
            .contains("rule ordinary")
    );
    assert!(asked(&p).is_empty());
    let model = reviews[0].body["binding"]["model"].as_str().unwrap();
    give(&ctx, &receipt(&asks(&p)[0], 41, model, "clean")).await;
    assert_eq!(asked(&p).len(), 1);
    queue(&p, asked(&p).first()).await;
    (p, unit, ctx, answering)
}

async fn sensitive() -> (Player, UnitToml, Ctx, Answering) {
    let (p, unit, ctx, answering) = ordinary().await;
    labels(&p, &ctx, 42, "demo", 12, "sensitive").await;
    parked(&p, &ctx).await;
    (p, unit, ctx, answering)
}

#[tokio::test]
async fn a_sensitive_wait_is_reassessed_on_publication() {
    let (mut p, unit, ctx, _a) = sensitive().await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    // Only A landed. P is now published and B needs a new current receipt.
    give(&ctx, &first(45, PREFIX)).await;
    assert_eq!(published(&ctx).await, PREFIX);
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    assert!(
        decisions(&p, "review")[1].body["reason"]
            .as_str()
            .unwrap()
            .contains("rule sensitive")
    );
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_wait_cannot_hide_a_new_requirement_on_published_main() {
    let (mut p, unit, ctx, _a) = sensitive().await;
    let old = decisions(&p, "review")[0].body["binding"]["model"].clone();
    revise(&p, "rules", "doc.rules.rules", |r| {
        let other = if old == CARBON { NEON } else { CARBON };
        r["review"]["rule"][1]["path"][0]["stage"][0]["reviewer"] = json!({"model":[other]});
    })
    .await;
    give(&ctx, &changed(45)).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    assert_ne!(decisions(&p, "review")[1].body["binding"]["model"], old);
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_wait_does_not_extend_credit_to_another_visit_or_head() {
    for returns in [false, true] {
        let (mut p, unit, ctx, _a) = sensitive().await;
        if returns {
            for m in [
                regressions::sync(45, NEXT, 77),
                regressions::sync(46, HEAD, 78),
                pr(47, "read", HEAD, None),
                pr(48, "unlabelled", HEAD, None),
                ready(49, HEAD, Some(40)),
            ] {
                give(&ctx, &m).await;
            }
        } else {
            push(&ctx, 45).await;
        }
        give(&ctx, &re(&p, waiting(43))).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
        assert_eq!(
            on(&asks(&p)[1]).2.as_deref(),
            Some(if returns { HEAD } else { NEXT })
        );
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_later_finding_outlives_a_train_wait() {
    let (mut p, unit, ctx, _a) = sensitive().await;
    let mut finding = receipt(&asks(&p)[0], 45, NEON, "findings");
    finding.body["reviewer"]["role"] = json!("review-final");
    finding
        .body
        .as_object_mut()
        .unwrap()
        .remove("receipt_checkout");
    give(&ctx, &finding).await;
    give(&ctx, &re(&p, waiting(43))).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_unreadable_policy_cannot_fall_back_to_the_previous_review() {
    let (mut p, unit, ctx, _a) = sensitive().await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["review"] =
            example("rules/doc.rules.v2.examples/bad/review-unknown-train-main.json")["review"]
                .take();
    })
    .await;
    give(&ctx, &changed(45)).await;
    give(&ctx, &changed(45)).await;
    assert_eq!(decisions(&p, "escalate").len(), 1);
    assert!(
        decisions(&p, "escalate")[0].body["reason"]
            .as_str()
            .unwrap()
            .contains("review policy not readable")
    );
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    assert_eq!(standing(&ctx).await["routing"]["land"]["state"], "Queued");
    keeps_contracts(&mut p, &unit);
}
