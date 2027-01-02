//! #6010 reports standalone checks on published main. Only the lander sees
//! the merge onto the preceding member and judges the train there.
use super::*;
use hgl_ai_kit::Clock;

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
    saved(ctx).await["known"]["main"].clone()
}

async fn parked(p: &Player, ctx: &Ctx) {
    for event in [waiting(43), waiting(43), waiting(44)] {
        give(ctx, &re(p, event)).await;
        assert_eq!(published(ctx).await, MAIN);
        let land = &row::saved(ctx).await["routing"]["land"];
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
    assert_eq!(row::saved(&ctx).await["routing"]["land"]["denied_at"], 45);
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

async fn prefix(p: &Player, ctx: &Ctx, seq: u64) -> Message {
    prefix_for(p, ctx, seq, &asked(p)[0].env.id).await
}

async fn prefix_for(p: &Player, ctx: &Ctx, seq: u64, request: &str) -> Message {
    upgrade(p, seq);
    let evt = ctx.hub.stream_state("evt.forge.pr").await.unwrap();
    let mut m = first(seq, LATER);
    m.body["train_remaining"] = json!({
        "created":evt.created, "after":42,
        "members":[{"pr":40,"issue":12,"head":HEAD,"merge_commit":LATER,
                    "request":request}]
    });
    m
}

fn second(seq: u64) -> Message {
    let mut m = landed(seq);
    m.body["merge"] = json!({"previous_main":PREFIX,"merge_commit":LATER,"resulting_main":LATER});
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

        let a = prefix(&p, &ctx, 43).await;
        // Lander restarts after A. An unrelated rules change reaches a
        // fresh Coordinator before B's event.
        for m in [a.clone(), changed(44), second(45), a] {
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
async fn a_parked_nonmember_is_reassessed_on_the_first_event() {
    let (mut p, unit, ctx, _a) = queued(|_| ()).await;
    parked(&p, &ctx).await;
    let mut a = prefix(&p, &ctx, 45).await;
    a.body["train_remaining"]["members"][0] =
        json!({"pr":42,"issue":14,"head":"d".repeat(40),"merge_commit":LATER});
    give(&ctx, &a).await;
    give(&ctx, &a).await;
    assert_eq!(published(&ctx).await, LATER);
    assert_eq!(decisions(&p, "landed").len(), 1);
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));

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
    let evt = ctx.hub.stream_state("evt.forge.pr").await.unwrap();
    member.body["train_remaining"] = json!({"created":evt.created,"after":42,
        "members":[{"pr":42,"head":HEAD,"merge_commit":LATER}]});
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
    assert_eq!(issues(), [12, 14]);
    give(&ctx, &changed(51)).await;
    assert_eq!(issues(), [12, 14]);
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
        assert_eq!(asks(&p).len(), 2, "{mark}");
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
    ordinary_at(pr(6, "opened-with-files", HEAD, Some(12))).await
}

async fn ordinary_at(open: Message) -> (Player, UnitToml, Ctx, Answering) {
    let (p, unit, ctx, answering, clean) = before_land(open).await;
    give(&ctx, &clean).await;
    assert_eq!(asked(&p).len(), 1);
    queue(&p, asked(&p).first()).await;
    (p, unit, ctx, answering)
}

async fn before_land(mut open: Message) -> (Player, UnitToml, Ctx, Answering, Message) {
    let mut w = writer(3);
    w.body["family"] = json!("gpt");
    let (p, unit, ctx) = setup_unopened(14, true, Some(MAIN), Some(w)).await;
    revise(&p, "rules", "doc.rules.rules", by_risk).await;
    labels(&p, &ctx, 5, "demo", 12, "ordinary").await;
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
    let clean = receipt(&asks(&p)[0], 41, model, "clean");
    (p, unit, ctx, answering, clean)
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
    assert_eq!(row::saved(&ctx).await["routing"]["land"]["state"], "Queued");
    keeps_contracts(&mut p, &unit);
}

async fn saved(ctx: &Ctx) -> Value {
    ctx.hub
        .doc_get("doc.coordinator.main.demo")
        .await
        .unwrap()
        .unwrap()
        .value
}

#[tokio::test]
async fn status_refusal_and_replay_preserve_the_original_entry_and_progress() {
    for recovered in [false, true] {
        let (mut p, unit, ctx, _a) = ordinary().await;
        let mut entry = asked(&p)[0].clone();
        entry.env.id = "console".into();
        queue(&p, Some(&entry)).await;
        give(&ctx, &changed(42)).await;
        let mut a = prefix(&p, &ctx, 43).await;
        let b = a.body["train_remaining"]["members"][0]
            .as_object_mut()
            .unwrap();
        if recovered {
            b.remove("request");
        } else {
            b.insert("request".into(), json!("console"));
        }
        queue(&p, None).await;
        give(&ctx, &a).await;
        let pending = saved(&ctx).await["train"].clone();
        assert!(!pending.is_null());
        let mut other = names(refusal(45, "unresolved", "BLOCKED", false), "other");
        other.body["main"] = json!(PREFIX);
        for m in [
            names(status(44, LATER), "console"),
            other,
            changed(46),
            a.clone(),
        ] {
            give(&ctx, &m).await;
            assert_eq!(saved(&ctx).await["train"], pending);
            assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
        }
        assert_eq!(published(&ctx).await, PREFIX);
        give(&ctx, &second(47)).await;
        give(&ctx, &names(status(48, MAIN), "other")).await;
        give(&ctx, &a).await;
        assert_eq!(published(&ctx).await, MAIN);
        assert!(saved(&ctx).await.get("train").is_none());
        assert_eq!(decisions(&p, "landed").len(), 2);
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_replacement_entry_is_free_to_route_before_or_after_the_first_member() {
    for before in [false, true] {
        let (mut p, unit, ctx, _a) = ordinary().await;
        let a = prefix(&p, &ctx, 43).await;
        let mut other = asked(&p)[0].clone();
        other.env.id = "replacement".into();
        if !before {
            give(&ctx, &a).await;
            assert_eq!(asks(&p).len(), 1);
        }
        queue(&p, Some(&other)).await;
        give(&ctx, &a).await;
        give(&ctx, &changed(44)).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn neither_a_new_head_nor_a_return_is_part_of_the_saved_push() {
    for delayed in [false, true] {
        for returns in [false, true] {
            let (mut p, unit, ctx, _a) = ordinary().await;
            labels(&p, &ctx, 42, "demo", 12, "sensitive").await;
            let a = prefix(&p, &ctx, if delayed { 51 } else { 43 }).await;
            if !delayed {
                give(&ctx, &a).await;
                assert_eq!(asks(&p).len(), 1);
            }
            let head = if returns {
                give(&ctx, &regressions::sync(44, NEXT, 77)).await;
                give(&ctx, &regressions::sync(45, HEAD, 78)).await;
                give(&ctx, &a).await;
                for m in [
                    pr(52, "read", HEAD, None),
                    pr(53, "unlabelled", HEAD, None),
                    ready(54, HEAD, Some(40)),
                ] {
                    give(&ctx, &m).await;
                }
                HEAD
            } else {
                push(&ctx, 44).await;
                give(&ctx, &a).await;
                NEXT
            };
            assert_eq!(asks(&p).len(), 2, "delayed={delayed} returns={returns}");
            assert_eq!(on(&asks(&p)[1]).2.as_deref(), Some(head));
            keeps_contracts(&mut p, &unit);
        }
    }
}

#[tokio::test]
async fn a_pr_closed_at_the_bound_is_not_the_same_visit_after_reopening() {
    for after in [42, 43] {
        reopened_before_prefix(42, after).await;
    }
}

#[tokio::test]
async fn reopening_after_the_bound_ends_the_visit_before_a_delayed_prefix() {
    reopened_before_prefix(44, 42).await;
}

async fn reopened_before_prefix(close: u64, after: u64) {
    let (mut p, unit, ctx, _a) = ordinary().await;
    let mut visit = reopened::visit(44);
    visit[0] = reopened::closed(close);
    visit[1].body["files"] = json!(["sensitive/lib.rs"]);
    for m in visit {
        give(&ctx, &m).await;
    }
    assert_eq!(asks(&p).len(), 1);
    let mut a = prefix(&p, &ctx, 51).await;
    a.body["train_remaining"]["after"] = json!(after);
    give(&ctx, &a).await;
    assert_eq!(
        saved(&ctx).await["train"][LATER]["outstanding"]["40"],
        Value::Null
    );
    assert_eq!(asks(&p).len(), 2);
    assert_eq!(on(&asks(&p)[1]).2.as_deref(), Some(HEAD));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_unfolded_close_breaks_the_wait_but_a_merge_does_not() {
    for merged in [true, false] {
        let (mut p, unit, ctx, _a) = ordinary().await;
        let a = prefix(&p, &ctx, 43).await;
        give(&ctx, &a).await;
        let mut event = if merged {
            pr(46, "merged", HEAD, Some(12))
        } else {
            reopened::closed(46)
        };
        inject(&p, &mut event);
        give(&ctx, &changed(48)).await;
        assert_eq!(asks(&p).len(), if merged { 1 } else { 2 });
        give(&ctx, &event).await;
        give(&ctx, &second(49)).await;
        assert_eq!(decisions(&p, "landed").len(), 2);
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn the_suffix_needs_the_same_stream_and_continuous_coverage() {
    for gap in [true, false] {
        let (mut p, unit, ctx, _a) = ordinary().await;
        let mut a = prefix(&p, &ctx, 45).await;
        if gap {
            p.hub.remove(&Place::new("EVT", 43));
        } else {
            a.body["train_remaining"]["created"] = json!("2001-01-01T00:00:00Z");
        }
        give(&ctx, &a).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_contradictory_train_is_refused_before_saving_main_or_ending_a_task() {
    let (mut p, unit, ctx, _a) = ordinary().await;
    let a = prefix(&p, &ctx, 43).await;
    let prior = saved(&ctx).await;
    for (field, value) in [
        ("pr", json!(41)),
        ("issue", json!(99)),
        ("head", json!("0".repeat(40))),
        ("merge_commit", json!(MAIN)),
    ] {
        let mut bad = a.clone();
        bad.body["train_remaining"]["members"][0][field] = value;
        assert!(
            matches!(lands().handle(&ctx, &bad).await, Handled::Refused(_)),
            "{field}"
        );
    }
    for fault in ["empty", "after", "owner", "repeated", "merge"] {
        let mut bad = a.clone();
        let suffix = &mut bad.body["train_remaining"];
        match fault {
            "empty" => suffix["members"] = json!([]),
            "after" => suffix["after"] = json!(43),
            "owner" => bad.body["mark"] = json!("owner"),
            _ => {
                let mut duplicate = suffix["members"][0].clone();
                if fault == "merge" {
                    duplicate["pr"] = json!(42)
                } else {
                    duplicate["merge_commit"] = json!(MAIN)
                }
                suffix["members"]
                    .as_array_mut()
                    .unwrap()
                    .insert(0, duplicate);
            }
        }
        assert!(
            matches!(lands().handle(&ctx, &bad).await, Handled::Refused(_)),
            "{fault}"
        );
    }
    assert_eq!(saved(&ctx).await, prior);
    assert!(decisions(&p, "landed").is_empty());
    give(&ctx, &a).await;
    let pending = saved(&ctx).await;
    let mut wrong = second(44);
    wrong.body["merge"]["previous_main"] = json!(MAIN);
    assert!(matches!(
        lands().handle(&ctx, &wrong).await,
        Handled::Refused(_)
    ));
    assert_eq!(saved(&ctx).await, pending);
    assert_eq!(decisions(&p, "landed").len(), 1);
    give(&ctx, &second(45)).await;
    assert_eq!(decisions(&p, "landed").len(), 2);
    keeps_contracts(&mut p, &unit);
}

async fn three(p: &Player, ctx: &Ctx) -> [Message; 3] {
    let mut a = prefix(p, ctx, 43).await;
    let mid = "e".repeat(40);
    let mut b = second(45);
    b.env.about.as_mut().unwrap().pr = Some(42);
    b.env.about.as_mut().unwrap().issue = Some(14);
    b.body["merge"]["merge_commit"] = json!(mid);
    b.body["train_remaining"] = a.body["train_remaining"].clone();
    a.body["train_remaining"]["members"]
        .as_array_mut()
        .unwrap()
        .insert(
            0,
            json!({"pr":42,"issue":14,"head":HEAD,"merge_commit":mid}),
        );
    let mut c = second(47);
    c.body["merge"]["previous_main"] = json!(mid);
    [a, b, c]
}

#[tokio::test]
async fn each_suffix_agrees_with_the_first_even_after_a_cut_before_closure() {
    let (mut p, unit, ctx, _a) = ordinary().await;
    let [a, b, c] = three(&p, &ctx).await;
    p.hub.cut(POOL, 0);
    assert!(matches!(lands().handle(&ctx, &a).await, Handled::Stuck(_)));
    assert_eq!(published(&ctx).await, LATER);
    assert!(saved(&ctx).await["train"].is_object());
    give(&ctx, &a).await;
    let mut conflict = b.clone();
    conflict.body["train_remaining"]["members"][0]["request"] = json!("other");
    assert!(matches!(
        lands().handle(&ctx, &conflict).await,
        Handled::Refused(_)
    ));
    for event in [changed(44), b.clone(), a.clone(), changed(46), c, b, a] {
        give(&ctx, &event).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    }
    assert!(saved(&ctx).await.get("train").is_none());
    let ended: Vec<_> = decisions(&p, "landed").iter().map(|m| on(m).0).collect();
    assert_eq!(ended, [Some(13), Some(14), Some(12)]);
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn recovery_cannot_bind_a_replacement_seen_after_the_mark() {
    replacement_at(44).await;
}

#[tokio::test]
async fn a_redelivered_trigger_cannot_backdate_an_adoption() {
    replacement_at(42).await;
}

async fn replacement_at(trigger: u64) {
    let (mut p, unit, ctx, _a) = ordinary().await;
    give(&ctx, &changed(42)).await;
    let mut a = prefix(&p, &ctx, 45).await;
    a.body["train_remaining"]["members"][0]
        .as_object_mut()
        .unwrap()
        .remove("request");
    let mut other = asked(&p)[0].clone();
    other.env.id = "after-mark".into();
    queue(&p, Some(&other)).await;
    give(&ctx, &changed(trigger)).await;
    queue(&p, None).await;
    give(&ctx, &a).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_brought_pr_can_share_the_merge_without_consuming_the_member() {
    let (mut p, unit, ctx, _a) = ordinary().await;
    let a = prefix(&p, &ctx, 43).await;
    give(&ctx, &a).await;
    let mut brought = second(44);
    let about = brought.env.about.as_mut().unwrap();
    about.pr = Some(42);
    about.issue = Some(14);
    about.head = Some("d".repeat(40));
    let pending = saved(&ctx).await["train"].clone();
    give(&ctx, &brought).await;
    give(&ctx, &changed(45)).await;
    assert_eq!(saved(&ctx).await["train"], pending);
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    give(&ctx, &second(46)).await;
    let ended: Vec<_> = decisions(&p, "landed").iter().map(|m| on(m).0).collect();
    assert_eq!(ended, [Some(13), Some(14), Some(12)]);
    assert!(saved(&ctx).await.get("train").is_none());
    keeps_contracts(&mut p, &unit);
}

async fn next_train(p: &Player, ctx: &Ctx) {
    upgrade(p, 52);
    let mut a = first(52, HEAD);
    let about = a.env.about.as_mut().unwrap();
    about.pr = Some(50);
    about.issue = Some(20);
    a.body["merge"] = json!({"previous_main":LATER,"merge_commit":NEXT,"resulting_main":HEAD});
    let evt = ctx.hub.stream_state("evt.forge.pr").await.unwrap();
    a.body["train_remaining"] = json!({"created":evt.created,"after":51,
        "members":[{"pr":51,"issue":21,"head":MAIN,"merge_commit":HEAD}]});
    give(ctx, &a).await;
    assert_eq!(published(ctx).await, HEAD);
    assert!(saved(ctx).await["train"].is_object());
}

#[tokio::test]
async fn a_skipped_middle_member_can_finish_after_the_tip() {
    let (mut p, unit, ctx, _a) = ordinary().await;
    let [a, b, c] = three(&p, &ctx).await;
    give(&ctx, &a).await;
    p.hub.cut("doc.coordinator.main.demo", 0);
    assert!(matches!(lands().handle(&ctx, &b).await, Handled::Stuck(_)));
    for event in [&c, &c, &a, &b, &b, &c] {
        give(&ctx, event).await;
    }
    let ended: Vec<_> = decisions(&p, "landed").iter().map(|m| on(m).0).collect();
    assert_eq!(ended, [Some(13), Some(12), Some(14)]);
    assert_eq!(saved(&ctx).await["known"]["at"], 47);
    assert!(saved(&ctx).await.get("train").is_none());
    next_train(&p, &ctx).await;
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_member_waits_through_a_cut_before_its_pool_write() {
    let (mut p, unit, ctx, _a) = ordinary().await;
    let [a, b, c] = three(&p, &ctx).await;
    give(&ctx, &a).await;
    p.hub.cut("doc.coordinator.main.demo", 0);
    assert!(matches!(lands().handle(&ctx, &b).await, Handled::Stuck(_)));
    p.hub.cut(POOL, 0);
    assert!(matches!(lands().handle(&ctx, &c).await, Handled::Stuck(_)));
    assert_eq!(saved(&ctx).await["known"]["at"], 47);
    for event in [&b, &changed(48), &c, &c] {
        give(&ctx, event).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    }
    let ended: Vec<_> = decisions(&p, "landed").iter().map(|m| on(m).0).collect();
    assert_eq!(ended, [Some(13), Some(14), Some(12)]);
    assert!(saved(&ctx).await.get("train").is_none());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_cut_retiring_a_member_retries_against_the_newest_train() {
    let (mut p, unit, ctx, _a) = ordinary().await;
    give(&ctx, &prefix(&p, &ctx, 43).await).await;
    let b = second(45);
    p.hub.cut("doc.coordinator.main.demo", 1);
    assert!(matches!(lands().handle(&ctx, &b).await, Handled::Stuck(_)));
    assert_eq!(decisions(&p, "landed").len(), 2);
    assert!(saved(&ctx).await["train"][LATER].is_object());
    next_train(&p, &ctx).await;
    for _ in 0..2 {
        give(&ctx, &b).await;
        let doc = saved(&ctx).await;
        assert_eq!(doc["known"]["at"], 52);
        assert!(doc["train"][HEAD].is_object());
        assert!(doc["train"].get(LATER).is_none());
    }
    let ended: Vec<_> = decisions(&p, "landed").iter().map(|m| on(m).0).collect();
    assert_eq!(ended, [Some(13), Some(12), Some(20)]);
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    keeps_contracts(&mut p, &unit);
}

fn unrelated(seq: u64) -> Message {
    let mut old = first(seq, PREFIX);
    let about = old.env.about.as_mut().unwrap();
    about.pr = Some(43);
    about.issue = Some(15);
    old
}

async fn set_aside(p: &Player, ctx: &Ctx, mut old: Message) -> Message {
    let seq = old.place.seq;
    upgrade(p, seq - 2);
    inject(p, &mut old);
    assert_eq!(old.place.seq, seq);
    // A set-aside retains its original place and acceptance time in KV.
    old.place = old.place.with_accepted_at(p.clock.now());
    p.hub.cut("doc.coordinator.main.demo", 0);
    assert!(matches!(lands().handle(ctx, &old).await, Handled::Stuck(_)));
    old
}

// An older kit saved the place without the acceptance timestamp.
pub(super) async fn legacy_aside(ctx: &Ctx, m: &Message) -> Message {
    let body = json!({"message":m.to_json(),"place":m.place});
    ctx.hub
        .doc_create(&format!("doc.coordinator.aside.{}", m.env.id), body.clone())
        .await
        .unwrap();
    let aside: hgl_ai_kit::Aside = serde_json::from_value(body).unwrap();
    let restored = aside.message().unwrap();
    assert_eq!(restored.accepted_at(), None);
    restored
}

#[tokio::test]
async fn a_restored_task_alone_cannot_close_a_fresh_member() {
    restored_conflict(None, MAIN, false).await;
}

#[tokio::test]
async fn a_restored_member_still_needs_the_right_predecessor() {
    restored_conflict(Some(40), MAIN, false).await;
}

#[tokio::test]
async fn a_landing_before_the_fresh_push_cannot_be_its_member() {
    restored_conflict(Some(40), PREFIX, false).await;
}

#[tokio::test]
async fn an_undated_aside_cannot_close_a_fresh_member() {
    restored_conflict(Some(40), PREFIX, true).await;
}

async fn restored_conflict(pr: Option<u64>, previous: &str, legacy: bool) {
    let (mut p, unit, ctx, _a) = ordinary().await;
    let mut wrong = second(90);
    wrong.env.about.as_mut().unwrap().pr = pr;
    wrong.body["merge"]["previous_main"] = json!(previous);
    let wrong = set_aside(&p, &ctx, wrong).await;
    let other = set_aside(&p, &ctx, unrelated(91)).await;
    p.clock.advance(chrono::Duration::seconds(1));
    p.hub.remake_stream("EVT");
    give(&ctx, &prefix(&p, &ctx, 43).await).await;
    let fresh = saved(&ctx).await;
    assert!(fresh["train"][LATER].is_object());
    let (wrong, other) = if legacy {
        (
            legacy_aside(&ctx, &wrong).await,
            legacy_aside(&ctx, &other).await,
        )
    } else {
        (wrong, other)
    };
    let result = lands().handle(&ctx, &wrong).await;
    assert_eq!(decisions(&p, "landed").len(), 1, "{result:?}");
    assert!(matches!(result, Handled::Refused(_)));
    assert_eq!(saved(&ctx).await, fresh);
    give(&ctx, &other).await;
    assert_eq!(saved(&ctx).await, fresh);
    give(&ctx, &second(45)).await;
    let ended: Vec<_> = decisions(&p, "landed").iter().map(|m| on(m).0).collect();
    assert_eq!(ended, [Some(13), Some(15), Some(12)]);
    assert!(saved(&ctx).await.get("train").is_none());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_remade_evt_starts_a_new_landing_history() {
    let (mut p, unit, ctx, _a) = ordinary().await;
    let a = prefix(&p, &ctx, 43).await;
    give(&ctx, &a).await;
    let old = set_aside(&p, &ctx, unrelated(90)).await;
    p.clock.advance(chrono::Duration::seconds(1));
    p.hub.remake_stream("EVT");
    let mut b = second(1);
    inject(&p, &mut b);
    assert_eq!(b.place.seq, 1);
    give(&ctx, &b).await;
    assert!(saved(&ctx).await.get("train").is_none());
    assert_eq!(saved(&ctx).await["known"]["at"], 1);
    let current = saved(&ctx).await;
    give(&ctx, &old).await;
    assert_eq!(saved(&ctx).await, current);
    assert_eq!(on(decisions(&p, "landed").last().unwrap()).0, Some(15));
    next_train(&p, &ctx).await;
    let fresh = saved(&ctx).await;
    let legacy = legacy_aside(&ctx, &re(&p, status(91, MAIN))).await;
    give(&ctx, &legacy).await;
    give(&ctx, &old).await;
    assert_eq!(saved(&ctx).await, fresh);
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_task_alone_cannot_close_a_pending_member() {
    let (mut p, unit, ctx, _a) = ordinary().await;
    let a = prefix(&p, &ctx, 43).await;
    give(&ctx, &a).await;
    let before = saved(&ctx).await;
    for base in [MAIN, PREFIX] {
        let mut missing = second(45);
        missing.env.about.as_mut().unwrap().pr = None;
        missing.body["merge"]["previous_main"] = json!(base);
        assert!(matches!(
            lands().handle(&ctx, &missing).await,
            Handled::Refused(_)
        ));
        assert_eq!(saved(&ctx).await, before);
        assert_eq!(decisions(&p, "landed").len(), 1);
    }
    give(&ctx, &second(46)).await;
    assert_eq!(decisions(&p, "landed").len(), 2);
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn the_proved_entry_can_first_be_seen_while_routing_the_prefix() {
    proved_console(false, false).await;
}

#[tokio::test]
async fn a_proved_console_entry_outlives_a_settled_queue() {
    proved_console(false, true).await;
}

#[tokio::test]
async fn a_proved_console_entry_can_follow_a_dropped_step() {
    for settled in [false, true] {
        proved_console(true, settled).await;
    }
}

async fn proved_console(dropped_step: bool, settled: bool) {
    let (mut p, unit, ctx, _a) = ordinary().await;
    if dropped_step {
        queue(&p, None).await;
        give(&ctx, &re(&p, dropped(42))).await;
        assert_eq!(
            row::saved(&ctx).await["routing"]["land"]["state"],
            "Dropped"
        );
    }
    entries::lists(&p, "console").await;
    if settled {
        queue(&p, None).await;
    }
    let a = prefix_for(&p, &ctx, 43, "console").await;
    give(&ctx, &a).await;
    assert_eq!(asks(&p).len(), 1);
    assert_eq!(
        saved(&ctx).await["train"][LATER]["outstanding"]["40"],
        "console"
    );
    queue(&p, None).await;
    give(&ctx, &changed(44)).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    give(&ctx, &second(45)).await;
    keeps_contracts(&mut p, &unit);
}

async fn before_step() -> (Player, UnitToml, Ctx, Answering) {
    let open = pr(6, "opened-with-files", HEAD, Some(12));
    let (p, unit, ctx, answering, clean) = before_land(open).await;
    // Save the receipt, then stop before committing a land step.
    p.hub.cut(POOL, 1);
    assert!(matches!(
        lands().handle(&ctx, &clean).await,
        Handled::Stuck(_)
    ));
    assert!(row::saved(&ctx).await["routing"]["land"].is_null());
    (p, unit, ctx, answering)
}

async fn console_prefix(p: &Player, ctx: &Ctx, seq: u64, proved: bool) -> Message {
    let mut a = prefix_for(p, ctx, seq, "console").await;
    if !proved {
        a.body["train_remaining"]["members"][0]
            .as_object_mut()
            .unwrap()
            .remove("request");
    }
    a
}

#[tokio::test]
async fn a_proved_console_entry_can_precede_a_land_step() {
    for (proved, listed, reviews) in [
        (true, None, 1),
        (true, Some("console"), 1),
        (true, Some("replacement"), 2),
        (false, Some("console"), 2),
    ] {
        let (mut p, unit, ctx, _a) = before_step().await;
        if let Some(id) = listed {
            entries::lists(&p, id).await;
        } else {
            queue(&p, None).await;
        }
        let a = console_prefix(&p, &ctx, 43, proved).await;
        give(&ctx, &a).await;
        give(&ctx, &changed(44)).await;
        assert!(asked(&p).is_empty());
        assert_eq!(asks(&p).len(), reviews, "proved={proved} listed={listed:?}");
        give(&ctx, &second(45)).await;
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_first_step_can_adopt_the_proved_entry_before_a_delayed_prefix() {
    step_before_prefix(false).await;
}

#[tokio::test]
async fn a_renewal_can_adopt_the_proved_entry_before_a_delayed_prefix() {
    step_before_prefix(true).await;
}

async fn step_before_prefix(renew: bool) {
    for (proved, entry, reviews) in [
        (true, Some("replacement"), 2),
        (false, Some("console"), 2),
        (false, None, 2),
        (true, Some("console"), 1),
        (true, None, 1),
    ] {
        let (mut p, unit, ctx, answering) = if renew {
            ordinary().await
        } else {
            before_step().await
        };
        upgrade(&p, 42);
        let _answering = if renew {
            // The queue has settled. The renewal reply may identify
            // the earlier request that the new ask joined.
            queue(&p, None).await;
            give(&ctx, &re(&p, no_gate(42))).await;
            drop(answering);
            let mut reply = Reply::accepted();
            reply.value = entry.map(|id| json!({"request":id}));
            p.fixtures = p.fixtures.reply("req.lander.land.v1", reply);
            let answering = p.answer_requests(&unit).await;
            due(&p, &ctx, 43).await;
            answering
        } else {
            if let Some(id) = entry {
                entries::lists(&p, id).await;
            } else {
                queue(&p, None).await;
            }
            give(&ctx, &changed(43)).await;
            answering
        };
        let land = &row::saved(&ctx).await["routing"]["land"];
        assert_eq!(land["trigger"], 43);
        assert_eq!(land["state"], "Queued");
        assert_eq!(land["entry"], json!(entry));
        let requests = if renew {
            2
        } else {
            usize::from(entry.is_none())
        };
        assert_eq!((asked(&p).len(), asks(&p).len()), (requests, 1));
        let a = console_prefix(&p, &ctx, 45, proved).await;
        give(&ctx, &a).await;
        queue(&p, None).await;
        give(&ctx, &changed(46)).await;
        assert_eq!(
            (asked(&p).len(), asks(&p).len()),
            (requests, reviews),
            "proved={proved} entry={entry:?}"
        );
        give(&ctx, &second(47)).await;
        assert_eq!(decisions(&p, "landed").len(), 2);
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_supplement_to_the_same_push_keeps_the_deferral() {
    let (mut p, unit, ctx, _a) = ordinary_at(reconciliation::bound_push(6, HEAD, 71)).await;
    let a = prefix(&p, &ctx, 43).await;
    give(&ctx, &a).await;
    let mut supplement = reconciliation::bound_push(46, HEAD, 71);
    supplement.body["files"] = json!(["sensitive/lib.rs"]);
    inject(&p, &mut supplement);
    give(&ctx, &changed(47)).await;
    give(&ctx, &supplement).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    let mut moved = reconciliation::bound_push(48, NEXT, 72);
    let mut back = reconciliation::bound_push(49, HEAD, 73);
    inject(&p, &mut moved);
    inject(&p, &mut back);
    give(&ctx, &changed(50)).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_later_train_does_not_discard_an_outstanding_delivery() {
    let (mut p, unit, ctx, _a) = ordinary().await;
    let [a, b, c] = three(&p, &ctx).await;
    give(&ctx, &a).await;
    give(&ctx, &c).await;
    next_train(&p, &ctx).await;
    for event in [b, c, a] {
        give(&ctx, &event).await;
        assert_eq!(published(&ctx).await, HEAD);
    }
    let mut tip = second(53);
    let about = tip.env.about.as_mut().unwrap();
    about.pr = Some(51);
    about.issue = Some(21);
    about.head = Some(MAIN.into());
    tip.body["merge"] = json!({"previous_main":NEXT,"merge_commit":HEAD,"resulting_main":HEAD});
    give(&ctx, &tip).await;
    assert_eq!(decisions(&p, "landed").len(), 5);
    assert!(saved(&ctx).await.get("train").is_none());
    keeps_contracts(&mut p, &unit);
}

fn member_ask() -> Message {
    let mut m = first(42, PREFIX);
    m.env.id = "member".into();
    m
}

fn conflict(seq: u64, request: &Message) -> Message {
    let mut m = names(refusal(seq, "blocked", "CONFLICT", false), &request.env.id);
    m.env.about = request.env.about.clone();
    m.body["blocking_member"] = json!({"pr":41,"head":NEXT,"request":"member"});
    m.body["line"] = json!("unrelated display text");
    m
}

async fn waits_for_member() -> (Player, UnitToml, Ctx, Answering) {
    let (p, unit, ctx, a) = queued(carries).await;
    queue(&p, Some(&member_ask())).await;
    let refused = conflict(43, &asked(&p)[0]);
    give(&ctx, &refused).await;
    give(&ctx, &refused).await;
    assert_eq!(asked(&p).len(), 1);
    assert!(all(&p, "note.sendback").is_empty());
    let waits: Vec<_> = decisions(&p, "park")
        .into_iter()
        .filter(|m| m.body["rule"] == "group-conflict")
        .collect();
    assert_eq!(waits.len(), 1);
    assert_eq!(
        waits[0].body["reason"],
        "waits for demo#41, which is in the landing group"
    );
    (p, unit, ctx, a)
}

#[tokio::test]
async fn a_landed_member_gets_one_fresh_judgement_before_any_turn() {
    for real in [true, false] {
        let (mut p, unit, ctx, _a) = waits_for_member().await;
        let event = first(44, PREFIX);
        give(&ctx, &event).await;
        give(&ctx, &event).await;
        assert_eq!(asked(&p).len(), 2);
        assert!(all(&p, "note.sendback").is_empty());
        if real {
            queue(&p, None).await;
            let mut main = re(&p, refusal(45, "blocked", "CONFLICT", false));
            main.body["main"] = json!(PREFIX);
            give(&ctx, &main).await;
            give(&ctx, &main).await;
            assert_eq!(all(&p, "note.sendback").len(), 1);
        } else {
            queue(&p, asked(&p).last()).await;
            give(&ctx, &re(&p, status(45, PREFIX))).await;
            assert!(all(&p, "note.sendback").is_empty());
        }
        assert_eq!(asked(&p).len(), 2);
        keeps_contracts(&mut p, &unit);
    }
}

/// The change waits for the second member of a train. Gives the landings of the two.
async fn waits_for_second(p: &Player, ctx: &Ctx) -> [Message; 2] {
    let head = "d".repeat(40);
    let mut member = member_ask();
    let about = member.env.about.as_mut().unwrap();
    (about.issue, about.pr, about.head) = (Some(14), Some(42), Some(head.clone()));
    queue(p, Some(&member)).await;
    let mut refused = conflict(43, &asked(p)[0]);
    refused.body["blocking_member"] = json!({"pr":42,"head":head,"request":"member"});
    give(ctx, &refused).await;
    let mut a = prefix(p, ctx, 45).await;
    a.body["train_remaining"]["members"][0] =
        json!({"pr":42,"issue":14,"head":head,"merge_commit":LATER});
    let mut b = second(46);
    b.env.about = member.env.about;
    [a, b]
}

/// The change waits for the second member. The first one's landing finds it still waiting.
#[tokio::test]
async fn a_later_member_releases_what_waits_for_it_alone() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    let [a, b] = waits_for_second(&p, &ctx).await;
    give(&ctx, &a).await;
    assert_eq!(published(&ctx).await, LATER);
    assert_eq!(asked(&p).len(), 1);
    for _ in 0..2 {
        give(&ctx, &b).await;
        assert_eq!(asked(&p).len(), 2);
    }
    assert!(all(&p, "note.sendback").is_empty());
    keeps_contracts(&mut p, &unit);
}

/// The first member moves main, so the change that waits for the second needs its review
/// again, and the reviewer's bridge is silent. The second member leaves that bind its wait.
#[tokio::test]
async fn a_later_member_leaves_a_bind_with_no_answer_its_wait() {
    let (p, _, ctx, answering) = queued(|_| ()).await;
    let [a, b] = waits_for_second(&p, &ctx).await;
    // The reviewer's model is gone from the mix, so another is bound.
    revise(&p, "rules", "doc.rules.rules", |r| {
        let offers = r["mix"][0]["models"].as_array_mut().unwrap();
        offers.retain(|offer| offer["model"] != NEON);
    })
    .await;
    drop(answering);
    let (binds, reviews) = (bind_requests(&p).len(), asks(&p).len());
    for m in [&a, &b, &b] {
        let done = with_silence(lands(), &p, &ctx, m, "host-b").await;
        assert_eq!(done, Handled::Done);
        assert_eq!(bind_requests(&p).len(), binds + 1, "{}", m.place.seq);
    }
    assert_eq!(asks(&p).len(), reviews);

    // Its own next try is still to come.
    p.clock.advance(RETRY);
    assert_eq!(binds_due(&p, &ctx, 1).await.len(), 1);
}

#[tokio::test]
async fn a_closed_unmerged_member_or_a_sendback_releases_the_wait() {
    for close in [true, false] {
        let (mut p, unit, ctx, _a) = waits_for_member().await;
        let mut m = if close {
            let mut m = pr(44, "merged", NEXT, None);
            m.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-20T09:00:00Z"});
            m
        } else {
            names(refusal(44, "build_failed", "BLOCKED", false), "member")
        };
        m.env.about = member_ask().env.about;
        m.env.about.as_mut().unwrap().issue = None;
        give(&ctx, &m).await;
        give(&ctx, &m).await;
        assert_eq!(asked(&p).len(), 2);
        assert!(all(&p, "note.sendback").is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_replaced_admission_alarms_until_the_next_look() {
    let (mut p, unit, ctx, _a) = waits_for_member().await;
    let mut replacement = member_ask();
    replacement.env.id = "replacement".into();
    queue(&p, Some(&replacement)).await;
    assert!(
        lands()
            .checks(&ctx)
            .await
            .iter()
            .any(|c| c.name == "group-conflict")
    );
    p.clock.advance(RETRY);
    let wakes = silence::watched(&p, &ctx, 1).await;
    give(&ctx, &wakes[0]).await;
    assert_eq!(asked(&p).len(), 2);
    assert!(all(&p, "note.sendback").is_empty());
    assert!(
        !lands()
            .checks(&ctx)
            .await
            .iter()
            .any(|c| c.name == "group-conflict")
    );
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_live_rule_can_send_the_waiting_head_back() {
    let (mut p, unit, ctx, _a) = waits_for_member().await;
    for repo in ["other", "demo"] {
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["lander"]["group_conflict"][repo] = json!("turn");
        })
        .await;
        let mut event = changed(if repo == "demo" { 45 } else { 44 });
        event.body["keys"] = json!([format!("lander.group_conflict.{repo}")]);
        give(&ctx, &event).await;
        assert_eq!(all(&p, "note.sendback").len(), usize::from(repo == "demo"));
    }
    let note = &all(&p, "note.sendback")[0].body;
    assert!(
        note["text"]
            .as_str()
            .unwrap()
            .contains("demo#41 in the landing group")
    );
    assert!(note.get("conflict").is_none());
    assert!(!note["text"].as_str().unwrap().contains(MAIN));
    assert_eq!(asked(&p).len(), 1);
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn two_waiters_resume_on_the_same_removal() {
    let (mut p, unit, ctx, _a) = eligible(None).await;
    give(&ctx, &changed(50)).await;
    let sent = asked(&p);
    let mut member = member_ask();
    member.env.about.as_mut().unwrap().pr = Some(55);
    member.env.about.as_mut().unwrap().issue = None;
    queue(&p, Some(&member)).await;
    for (i, request) in sent.iter().take(2).enumerate() {
        let mut m = conflict(51 + i as u64, request);
        m.body["blocking_member"]["pr"] = json!(55);
        give(&ctx, &m).await;
    }
    assert_eq!(asked(&p).len(), 3);
    let mut m = names(waiting(54), "member");
    m.env.about = member.env.about;
    m.body["pr"] = json!(55);
    m.body["head"] = json!(NEXT);
    give(&ctx, &names(m.clone(), "other-entry")).await;
    assert_eq!(asked(&p).len(), 3);
    m.place.seq = 55;
    m.env.id = "missing-batch".into();
    give(&ctx, &m).await;
    give(&ctx, &m).await;
    let mut resumed: Vec<_> = asked(&p).iter().skip(3).map(|m| on(m).1.unwrap()).collect();
    resumed.sort();
    assert_eq!(resumed, [40, 41]);
    assert!(all(&p, "note.sendback").is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn staged_member_refusals_wait_only_for_the_latest_admission() {
    for release in ["older", "other", "missing", "closed"] {
        let (mut p, unit, ctx) = prepared().await;
        let _answering = p.answer_requests(&unit).await;
        queue(&p, Some(&member_ask())).await;
        for (seq, request) in [(8, "first"), (9, "second")] {
            let mut ask = status(seq, MAIN);
            ask.env.id = request.into();
            give(&ctx, &conflict(seq, &ask)).await;
        }
        // The blocker still has the exact queue entry. Its departure
        // reaches the coordinator before the waiting PR has an owner.
        let seq = if release == "older" { 7 } else { 10 };
        let mut event = if release == "closed" {
            let mut m = pr(seq, "merged", NEXT, None);
            m.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-20T09:00:00Z"});
            m
        } else {
            let mut m = names(
                waiting(seq),
                if release == "other" {
                    "previous"
                } else {
                    "member"
                },
            );
            m.body["pr"] = json!(41);
            m.body["head"] = json!(NEXT);
            m
        };
        event.env.about = member_ask().env.about;
        event.env.about.as_mut().unwrap().issue = None;
        give(&ctx, &event).await;
        for m in [
            pr(5, "opened-with-files", HEAD, Some(12)),
            pr(6, "read", HEAD, None),
            ready(11, HEAD, Some(40)),
            changed(12),
        ] {
            give(&ctx, &m).await;
        }
        assert!(all(&p, "note.sendback").is_empty(), "{release}");
        let released = matches!(release, "closed" | "missing");
        assert_eq!(asked(&p).len(), usize::from(released), "{release}");
        assert_eq!(
            decisions(&p, "park")
                .iter()
                .filter(|m| m.body["rule"] == "group-conflict")
                .count(),
            usize::from(!released),
            "{release}"
        );
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn operator_assign_never_treats_a_member_as_main() {
    use crate::step::{assign, request, set_aside, take};
    for renewed in [false, true] {
        let (mut p, unit, ctx, _a) = waits_for_member().await;
        if renewed {
            queue(&p, None).await;
            give(&ctx, &changed(44)).await;
            assert_eq!(asked(&p).len(), 2);
            queue(&p, asked(&p).last()).await;
            give(&ctx, &re(&p, status(45, MAIN))).await;
        }
        let mut ask = request("ov-member", 12, assign());
        ask.body["item"]["repo"] = json!("demo");
        set_aside(take(&ctx, &ask).await);
        assert_eq!(all(&p, "note.assign").len(), 1);
        assert!(all(&p, "note.sendback").is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

/// The forge's word sent the head back while its land ask was out. The lander's
/// later answer shows that it merges with `main`.
#[tokio::test]
async fn a_member_conflict_withdraws_the_send_back_of_the_forges_word() {
    for again in [false, true] {
        let (mut p, unit, ctx, _a) = queued(|r| {
            carries(r);
            r["coordinator"] = json!({"forge_conflicts": 1});
        })
        .await;
        queue(&p, Some(&member_ask())).await;
        let stated = |seq| {
            let mut m = pr(seq, "opened", HEAD, None);
            m.body = json!({"kind":"pull-request-opened","mergeable":false});
            m
        };
        give(&ctx, &stated(42)).await;
        let notes = all(&p, "note.sendback");
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].body["conflict"], json!({"base": MAIN}));
        give(&ctx, &conflict(43, &asked(&p)[0])).await;
        assert_eq!(asked(&p).len(), 1);
        if again {
            // The forge's newer word counts again, and sends it back anew.
            give(&ctx, &stated(44)).await;
        }
        give(&ctx, &first(45, PREFIX)).await;
        let sent = (asked(&p).len(), all(&p, "note.sendback").len());
        assert_eq!(sent, if again { (1, 2) } else { (2, 1) });
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn an_operators_land_names_the_member_that_the_head_waits_for() {
    use super::unrun::{take, wants};
    let (mut p, unit, ctx, _a) = waits_for_member().await;
    let why = take(&ctx, &wants("ov-wait", 40, HEAD)).await.unwrap_err();
    assert_eq!(why, "waits for demo#41, which is in the landing group");
    assert_eq!(asked(&p).len(), 1);
    // Once the member has left, the same step goes out.
    queue(&p, None).await;
    take(&ctx, &wants("ov-gone", 40, HEAD)).await.unwrap();
    assert_eq!(asked(&p).len(), 2);
    keeps_contracts(&mut p, &unit);
}
