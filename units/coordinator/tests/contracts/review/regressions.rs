//! Review 12100, in finding order.
use super::*;
use hgl_ai_kit::hub::nats::{MAX_DOC_BYTES, MAX_MESSAGE_BYTES};

pub(super) async fn joined() -> (Player, Ctx, Answering) {
    let (p, _, ctx, answering) = answered().await;
    play(&ctx, &pr(5, "opened-with-files", HEAD, Some(12))).await;
    play(&ctx, &pr(6, "read", HEAD, None)).await;
    play(&ctx, &ready(4, HEAD, None)).await;
    assert!(one(&ctx).await.choice.is_ok());
    (p, ctx, answering)
}

// joined() has already published three decisions, the land step last. Put the joining facts
// and subsequent inputs on EVT so fetch can find each original by ID.
pub(super) fn index(p: &Player, events: &mut [Message]) {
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

fn replay(m: &Message, seq: u64) -> Message {
    let mut m = m.clone();
    m.place.seq = seq;
    m
}

pub(super) fn next_writer(seq: u64) -> Message {
    let mut end = writer(seq);
    end.body["id"] = json!("20261220T090000Z-next");
    end.body["start_head"] = json!(HEAD);
    end.body["end_head"] = json!(NEXT);
    end
}

#[tokio::test]
async fn newer_push_back_to_a_retires_b_and_requires_fresh_a_proof() {
    let (_p, ctx, _a) = joined().await;
    let mut b = pr(7, "synchronized-with-files", NEXT, None);
    b.body["whole"] = json!(true);
    play(&ctx, &b).await;
    play(&ctx, &pr(8, "read", NEXT, None)).await;
    play(&ctx, &pr(9, "unlabelled", NEXT, None)).await;
    play(&ctx, &next_writer(10)).await;
    play(&ctx, &ready(11, NEXT, None)).await;
    assert_eq!(one(&ctx).await.choice.unwrap().head, NEXT);
    let mut a = pr(13, "synchronized", HEAD, None);
    a.body["push"] = json!(78);
    // A label without a head cannot hide the skipped push.
    let mut label = pr(14, "unlabelled", HEAD, None);
    label.env.about.as_mut().unwrap().head = None;
    play(&ctx, &label).await;
    play(&ctx, &a).await;
    for m in [
        replay(&b, 15),
        pr(16, "synchronized", NEXT, None),
        replay(&ready(4, HEAD, None), 17),
    ] {
        play(&ctx, &m).await;
        let step = one(&ctx).await;
        assert_eq!(step.head, HEAD);
        assert!(step.choice.unwrap_err().contains("Ready"));
    }
    play(&ctx, &ready(18, HEAD, None)).await;
    let skipped = pr(12, "opened-with-files", HEAD, Some(12));
    play(&ctx, &skipped).await;
    // Unlike the replay at 15, the distinct B update at 16 requires
    // a new push before A can be considered again.
    assert!(one(&ctx).await.choice.unwrap_err().contains("new push"));
    let mut confirm = pr(19, "synchronized", HEAD, None);
    confirm.body["push"] = json!(79);
    play(&ctx, &confirm).await;
    play(&ctx, &ready(20, HEAD, None)).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("comparison"));
    play(&ctx, &pr(21, "opened-with-files", HEAD, Some(12))).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("draft"));
}

#[tokio::test]
async fn absent_comparison_preserves_files_but_explicit_partial_parks() {
    let (_p, ctx, _a) = joined().await;
    let expected = one(&ctx).await;
    // The push retains the whole comparison, but needs a fresh read.
    play(&ctx, &pr(7, "synchronized", HEAD, None)).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("draft"));
    play(&ctx, &pr(8, "read", HEAD, None)).await;
    let restored = one(&ctx).await;
    assert_eq!(restored.choice, expected.choice);
    for m in [
        pr(9, "synchronized", HEAD, None),
        pr(10, "opened", HEAD, None),
    ] {
        play(&ctx, &m).await;
        assert_eq!(one(&ctx).await, restored);
    }
    play(&ctx, &pr(11, "synchronized-with-files", HEAD, None)).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("comparison"));
}

#[tokio::test]
async fn conflicting_label_head_and_base_edit_need_fresh_evidence() {
    let (_p, ctx, _a) = joined().await;
    let mut labels = pr(7, "labelled", NEXT, None);
    labels.body["names"] = json!(["tier-3"]);
    play(&ctx, &labels).await;
    assert!(one(&ctx).await.choice.is_err());
    let (_p, ctx, _a) = joined().await;
    let mut edit = pr(8, "opened", HEAD, None);
    edit.body = json!({"kind":"pull-request-edited","revision":{"updated_at":"2026-12-20T09:00:00Z","fingerprint":"a".repeat(64)}});
    play(&ctx, &edit).await;
    assert!(one(&ctx).await.choice.is_err());
    play(&ctx, &pr(7, "opened-with-files", HEAD, Some(12))).await;
    assert!(one(&ctx).await.choice.is_err());
    play(&ctx, &pr(9, "read", HEAD, None)).await;
    assert!(one(&ctx).await.choice.is_err());
    play(&ctx, &pr(10, "opened-with-files", HEAD, Some(12))).await;
    assert!(one(&ctx).await.choice.is_ok());
}

#[tokio::test]
async fn only_a_current_read_proves_non_draft() {
    let (_p, _, ctx, _a) = answered().await;
    play(&ctx, &ready(4, HEAD, None)).await;
    play(&ctx, &pr(5, "opened-with-files", HEAD, Some(12))).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("draft"));
    play(&ctx, &pr(6, "read", HEAD, None)).await;
    assert!(one(&ctx).await.choice.is_ok());
    play(&ctx, &pr(7, "opened-with-files", NEXT, Some(12))).await;
    play(&ctx, &pr(8, "unlabelled", NEXT, None)).await;
    play(&ctx, &next_writer(9)).await;
    play(&ctx, &ready(10, NEXT, None)).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("draft"));
    play(&ctx, &pr(11, "read", NEXT, None)).await;
    assert!(one(&ctx).await.choice.is_ok());
}

#[tokio::test]
async fn latest_matching_claim_survives_a_conflicting_claim_before_binding() {
    for valid in [None, Some(40)] {
        let (_p, _, ctx, _a) = answered().await;
        play(&ctx, &ready(4, HEAD, None)).await;
        play(&ctx, &ready(5, HEAD, valid)).await;
        play(&ctx, &ready(6, HEAD, Some(41))).await;
        play(&ctx, &pr(7, "opened-with-files", HEAD, Some(12))).await;
        play(&ctx, &pr(8, "read", HEAD, None)).await;
        assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 5);
    }
}

#[tokio::test]
async fn replayed_ids_preserve_ready_and_both_label_orders_after_rotation() {
    let (p, ctx, _a) = joined().await;
    play(&ctx, &ready(7, HEAD, None)).await;
    let mut raised = pr(8, "labelled", HEAD, None);
    raised.body["names"] = json!(["tier-3"]);
    play(&ctx, &raised).await;
    labels(&p, &ctx, 9, "demo", 12, "sensitive").await;
    let before = one(&ctx).await;
    labels(&p, &ctx, 10, "other", 15, "ordinary").await;
    play(&ctx, &replay(&ready(4, HEAD, None), 11)).await;
    assert_eq!(one(&ctx).await, before);
    let mut old = event("forge/evt.forge.issue.v1.examples/ok/labelled", 1);
    old.env.about.as_mut().unwrap().repo = Some("demo".into());
    old.body["number"] = json!(12);
    play(&ctx, &replay(&old, 12)).await;
    assert_eq!(one(&ctx).await, before);
    labels(&p, &ctx, 13, "demo", 12, "ordinary").await;
    play(&ctx, &replay(&pr(2, "unlabelled", HEAD, None), 14)).await;
    assert_eq!(one(&ctx).await.choice.unwrap().assessment.tier, 3);
}

#[tokio::test]
async fn skipped_publication_precedes_its_replacement() {
    let (p, _, ctx, _a) = answered().await;
    play(&ctx, &ready(4, HEAD, None)).await;
    play(&ctx, &pr(5, "opened-with-files", HEAD, Some(12))).await;
    let mut read = pr(6, "read", HEAD, None);
    read.body["draft"] = json!(true);
    p.hub.cut("evt.coordinator.decision", 0);
    assert!(matches!(
        service().handle(&ctx, &read).await,
        Handled::Stuck(_)
    ));
    play(&ctx, &pr(7, "synchronized", NEXT, None)).await;
    play(&ctx, &read).await;
    let messages: Vec<_> = p.hub.stored().iter().map(|s| s.decode().unwrap()).collect();
    let ids = messages.iter().map(|m| m.env.id.as_str());
    for (id, trigger) in ids.zip(4..) {
        assert!(id.starts_with(&format!("inputs-{trigger}-")), "{id}");
    }
    assert_eq!(messages.len(), 4);
    for pair in messages.windows(2) {
        assert_eq!(pair[1].body["supersedes"], pair[0].env.id);
    }
}

#[tokio::test]
async fn a_start_and_end_must_agree_and_prove_any_prior_link() {
    for (key, value) in [
        ("from_turn", "missing"),
        ("host", "elsewhere"),
        ("model", "other-model"),
    ] {
        let (_p, ctx, _a) = joined().await;
        let mut start = event("bridge/evt.bridge.turn.v2.examples/ok/started", 7);
        start.body["family"] = json!("one");
        start.body["model"] = json!("model-a");
        start.body[key] = json!(value);
        play(&ctx, &start).await;
        assert!(one(&ctx).await.choice.is_err(), "{key}");
    }
    for prior in [None, Some("event-3"), Some("other")] {
        let (_p, ctx, _a) = joined().await;
        let mut start = event("bridge/evt.bridge.turn.v2.examples/ok/started", 7);
        let mut end = writer(8);
        for m in [&mut start, &mut end] {
            m.body["id"] = json!("20261220T090000Z-followup");
            m.body["model"] = json!("model-a");
            m.body["family"] = json!("one");
            m.body["start_head"] = json!(HEAD);
        }
        start.body["from_turn"] = json!("event-3");
        if let Some(id) = prior {
            end.body["from_turn"] = json!(id);
        }
        play(&ctx, &start).await;
        play(&ctx, &end).await;
        assert_eq!(one(&ctx).await.choice.is_ok(), prior != Some("other"));
    }
}

/// #4161: the role of a turn is one of the contract's, or absent.
#[tokio::test]
async fn a_turn_with_a_role_that_the_contract_lacks_is_refused() {
    let (p, ctx, _a) = joined().await;
    let saved = async || {
        let doc = row::pool(&ctx).await;
        (doc.value, p.hub.sent_calls().len())
    };
    let before = saved().await;
    let turn = |example: &str, v: u32, can_write: bool| {
        let mut m = event(
            &format!("bridge/evt.bridge.turn.v{v}.examples/ok/{example}"),
            7,
        );
        if example != "round-end-done" {
            m.body["can_write"] = json!(can_write);
        }
        m
    };
    for v in [2, 3] {
        for name in ["started", "ended", "failed", "round-end-done"] {
            for can_write in [true, false] {
                for role in [json!("operator"), json!(""), json!(null), json!(7)] {
                    let mut m = turn(name, v, can_write);
                    m.body["role"] = role.clone();
                    assert_eq!(
                        service().handle(&ctx, &m).await,
                        Handled::Refused("unknown turn role".into()),
                        "v{v} {name} {role}"
                    );
                }
            }
        }
    }
    assert_eq!(saved().await, before);
    for v in [2, 3] {
        let schema = example(&format!("bridge/evt.bridge.turn.v{v}.schema.json"));
        for role in schema["properties"]["role"]["enum"].as_array().unwrap() {
            let mut m = turn("started", v, false);
            m.body["role"] = role.clone();
            play(&ctx, &m).await;
        }
        play(&ctx, &turn("round-end-done", v, true)).await;
    }
}

pub(super) fn topic(seq: u64, role: &str) -> Message {
    let mut r = ready(seq, HEAD, None);
    r.env.seat = None;
    r.env.role = Some(role.into());
    r.env.seat_parts = Some(
        hgl_ai_kit::Seat::Topic {
            name: "designer".into(),
            repo: "demo".into(),
            issue: 12,
        }
        .into(),
    );
    r
}

#[tokio::test]
async fn a_topic_ready_requires_the_control_author_on_this_task() {
    let (_p, ctx, _a) = joined().await;
    assert!(matches!(
        service().handle(&ctx, &topic(7, "reviewer")).await,
        Handled::Refused(_)
    ));
    play(&ctx, &topic(8, "designer")).await;
    assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 4);
    let mut end = writer(9);
    end.body["id"] = json!("20261220T090000Z-topic");
    end.body["seat"] = json!({"kind":"topic","name":"designer","repo":"demo","issue":12});
    end.body["role"] = json!("designer");
    end.body["start_head"] = json!(HEAD);
    play(&ctx, &end).await;
    assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 8);
    play(&ctx, &topic(10, "architect")).await;
    assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 8);
}

#[tokio::test]
async fn missing_tier_three_defaults_are_not_empty_prefixes() {
    let (_p, ctx, _a) = joined().await;
    let mut d = service();
    // The owner supplies the effective prefixes. Use the relevant entry
    // from default_tier3_paths on a neutral repository, in either path order.
    let sensitive = "crates/gh/src/gate.rs";
    let mut low = pr(7, "labelled", HEAD, None);
    low.body["names"] = json!(["tier-1"]);
    play(&ctx, &low).await;
    for (seq, paths, resolved_tier) in [
        (8, vec!["src/lib.rs"], 2),
        (9, vec![sensitive, "docs/guide.md"], 3),
        (10, vec!["docs/guide.md", sensitive], 3),
    ] {
        let mut open = pr(seq, "opened-with-files", HEAD, Some(12));
        open.body["files"] = json!(paths);
        play(&ctx, &open).await;
        // Reload settings against the same saved comparison before routing.
        for (prefixes, expected) in [
            (None, None),
            (Some(vec![]), Some(2)),
            (Some(vec!["other/"]), Some(2)),
            (Some(vec![sensitive]), Some(resolved_tier)),
        ] {
            let mut gate = json!({"review_receipt":false,"tiers":{"3":{"review_receipt":true}}});
            if let Some(prefixes) = prefixes {
                gate["tier3_paths"] = json!(prefixes);
            }
            d.landing = serde_json::from_value(
                json!({"github":{"gate":{"demo":gate}},"landing":{"overriders":[]}}),
            )
            .unwrap();
            let step = d
                .review_inputs(ctx.hub.as_ref())
                .await
                .unwrap()
                .pop()
                .unwrap();
            if let Some(tier) = expected {
                let assessment = step.choice.unwrap().assessment;
                assert_eq!(
                    (assessment.tier, assessment.review_receipt),
                    (tier, tier == 3)
                );
            } else {
                assert!(step.choice.unwrap_err().contains("tier3_paths"));
            }
        }
    }
}

#[tokio::test]
async fn risk_high_survives_removal_without_owner_evidence() {
    for issue in [false, true] {
        let (p, ctx, _a) = joined().await;
        let baseline = one(&ctx).await.choice.unwrap().assessment;
        assert_eq!((baseline.tier, baseline.review_receipt), (2, false));
        let cleared = if issue {
            let mut m = event("forge/evt.forge.issue.v1.examples/ok/labelled", 7);
            m.env.about.as_mut().unwrap().repo = Some("demo".into());
            m.body["number"] = json!(12);
            m.body["names"][3] = json!("risk-high");
            fold(&p, &m).await;
            play(&ctx, &m).await;
            let mut ordinary = event("forge/evt.forge.issue.v1.examples/ok/labelled", 8);
            ordinary.env.about = m.env.about;
            ordinary.body["number"] = json!(12);
            fold(&p, &ordinary).await;
            ordinary
        } else {
            let mut m = pr(7, "labelled", HEAD, None);
            m.body["names"] = json!(["risk-high"]);
            play(&ctx, &m).await;
            pr(8, "unlabelled", HEAD, None)
        };
        play(&ctx, &cleared).await;
        let raised = one(&ctx).await.choice.unwrap().assessment;
        assert_eq!((raised.tier, raised.review_receipt), (3, true));
        labels(&p, &ctx, 9, "other", 13, "ordinary").await;
        let mut push = pr(10, "synchronized-with-files", NEXT, None);
        push.body["whole"] = json!(true);
        for m in [
            push,
            pr(11, "unlabelled", NEXT, None),
            pr(12, "read", NEXT, None),
            next_writer(13),
            ready(14, NEXT, None),
        ] {
            play(&ctx, &m).await;
        }
        let current = one(&ctx).await.choice.unwrap();
        assert_eq!(current.head, NEXT);
        assert_eq!(current.assessment, raised);
        play(&ctx, &replay(&cleared, 15)).await;
        assert_eq!(one(&ctx).await.choice.unwrap(), current);
    }
}

#[tokio::test]
async fn large_comparison_and_writer_history_fit_each_document() {
    let (p, _, ctx, _a) = answered().await;
    for n in 4..=204 {
        let mut end = writer(n);
        end.body["id"] = json!(format!("20261220T090000Z-writer-{n}"));
        end.body["start_head"] = json!(HEAD);
        play(&ctx, &end).await;
    }
    play(&ctx, &ready(205, HEAD, None)).await;
    play(&ctx, &pr(206, "read", HEAD, None)).await;
    let mut open = pr(207, "opened-with-files", HEAD, Some(12));
    open.body["files"] = json!([""]);
    let size = 1_048_268 - open.encode().len();
    let fill = size - "sensitive/".len();
    open.body["files"] =
        json!(["sensitive/".to_owned() + &"界".repeat(fill / 3) + &"x".repeat(fill % 3)]);
    assert_eq!(open.encode().len(), 1_048_268);
    assert!(open.encode().len() <= MAX_MESSAGE_BYTES);
    p.hub.cut(POOL, 0);
    assert!(matches!(
        service().handle(&ctx, &open).await,
        Handled::Stuck(_)
    ));
    play(&ctx, &open).await;
    let pool = row::pool(&ctx).await;
    assert!(serde_json::to_vec(&pool.value).unwrap().len() <= MAX_DOC_BYTES);
    assert_eq!(one(&ctx).await.choice.unwrap().assessment.tier, 3);
    labels(&p, &ctx, 208, "other", 13, "ordinary").await;
    assert_eq!(one(&ctx).await.choice.unwrap().assessment.tier, 3);
    play(&ctx, &ready(209, HEAD, None)).await;
    assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 209);
    for name in ctx.hub.doc_keys("doc.coordinator.").await.unwrap() {
        let doc = ctx.hub.doc_get(&name).await.unwrap().unwrap();
        let size = serde_json::to_vec(&doc.value).unwrap().len();
        assert!(size <= MAX_DOC_BYTES, "{name}: {size}");
    }
}

pub(super) fn sync(seq: u64, head: &str, push: u64) -> Message {
    let mut m = pr(seq, "synchronized-with-files", head, None);
    m.body["push"] = json!(push);
    m.body["whole"] = json!(true);
    m
}

// Review 12112 and comment 103482. Place, not delivery order, determines
// which occurrence of A a Ready and its independent proofs belong to.
#[tokio::test]
async fn recovery_of_intervening_push_invalidates_the_first_ready() {
    let (_p, ctx, _a) = joined().await;
    play(&ctx, &sync(8, HEAD, 78)).await;
    play(&ctx, &sync(7, NEXT, 77)).await;
    let step = one(&ctx).await;
    assert_eq!(step.head, HEAD);
    assert!(step.choice.unwrap_err().contains("Ready"));
    play(&ctx, &ready(9, HEAD, None)).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("draft"));
}

#[tokio::test]
async fn recovery_of_returning_push_joins_pending_proofs_by_place() {
    let mut events = [
        sync(7, NEXT, 77),
        pr(8, "synchronized", HEAD, None),
        ready(9, HEAD, None),
        pr(10, "read", HEAD, None),
        pr(11, "unlabelled", HEAD, None),
        pr(12, "opened-with-files", HEAD, Some(12)),
    ];
    events[1].body["push"] = json!(78);
    for order in [
        [7, 8, 9, 10, 11, 12],
        [7, 9, 10, 11, 12, 8],
        [7, 10, 8, 9, 11, 12],
        [7, 9, 8, 10, 11, 12],
        [8, 12, 10, 11, 9, 7],
    ] {
        let (p, ctx, _a) = joined().await;
        index(&p, &mut events);
        for seq in order {
            play(&ctx, &events[seq - 7]).await;
        }
        let c = one(&ctx).await.choice.unwrap();
        assert_eq!((c.head.as_str(), c.ready_at), (HEAD, 9));
    }
}

#[tokio::test]
async fn recovery_keeps_the_latest_draft_read_in_both_directions() {
    for draft in [true, false] {
        for order in [
            [7, 10, 8, 9, 11, 12],
            [7, 8, 9, 10, 11, 12],
            [10, 9, 7, 11, 12, 8],
        ] {
            let (p, ctx, _a) = joined().await;
            let mut events = [
                sync(7, NEXT, 77),
                sync(8, HEAD, 78),
                pr(9, "read", HEAD, None),
                pr(10, "read", HEAD, None),
                pr(11, "unlabelled", HEAD, None),
                ready(12, HEAD, None),
            ];
            events[2].body["draft"] = json!(!draft);
            events[3].body["draft"] = json!(draft);
            for seq in order {
                play(&ctx, &events[seq - 7]).await;
            }
            let before = one(&ctx).await;
            if draft {
                assert_eq!(before.choice.as_ref().unwrap_err(), "draft PR");
            } else {
                assert_eq!(before.choice.as_ref().unwrap().ready_at, 12);
            }
            labels(&p, &ctx, 13, "other", 13, "ordinary").await;
            for m in [&events[3], &replay(&events[2], 14)] {
                play(&ctx, m).await;
                assert_eq!(one(&ctx).await, before);
            }
        }
    }
}

#[tokio::test]
async fn recovery_checks_both_carried_stamps_and_requires_a_writer() {
    for (start_names, end_names, complete, valid) in [
        (json!(["previous"]), json!(["two"]), false, false),
        (json!([]), json!([]), true, false),
        (json!(["previous"]), json!(["two"]), true, false),
        (json!(["previous"]), json!(["previous"]), true, true),
    ] {
        let (p, unit, ctx, _) = setup().await;
        let _a = p.answer_requests(&unit).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["models"]["model-a"] = json!({"family":"one"});
        })
        .await;
        labels(&p, &ctx, 1, "demo", 12, "ordinary").await;
        let mut start = event("bridge/evt.bridge.turn.v2.examples/ok/started", 2);
        start.body["model"] = json!("model-a");
        start.body["family"] = json!("one");
        start.body["carried"] = start.body["start_head"].clone();
        start.body["wrote"] = start_names;
        let mut end = writer(3);
        if complete {
            end.body["carried"] = end.body["start_head"].clone();
        }
        end.body["wrote"] = end_names;
        for m in [
            start,
            end,
            ready(4, HEAD, None),
            pr(5, "unlabelled", HEAD, None),
            pr(6, "opened-with-files", HEAD, Some(12)),
            pr(7, "read", HEAD, None),
        ] {
            play(&ctx, &m).await;
        }
        let choice = one(&ctx).await.choice;
        if valid {
            assert!(choice.unwrap().writers.contains("previous"));
        } else {
            assert!(choice.is_err());
        }
    }
}

#[tokio::test]
async fn recovery_rejects_cycles_between_no_change_turns() {
    let (_p, ctx, _a) = joined().await;
    for (seq, prior) in [(7, "event-8"), (8, "event-7")] {
        let mut end = writer(seq);
        end.body["id"] = json!(format!("20261220T090000Z-no-change-{seq}"));
        end.body["start_head"] = json!(HEAD);
        end.body["from_turn"] = json!(prior);
        play(&ctx, &end).await;
    }
    assert!(one(&ctx).await.choice.unwrap_err().contains("cyclic"));
}

#[tokio::test]
async fn recovery_bounds_storage_as_writers_follow_a_large_comparison() {
    let (p, ctx, _a) = joined().await;
    let mut open = pr(7, "opened-with-files", HEAD, Some(12));
    open.body["files"] = json!([""]);
    open.body["files"] = json!(["x".repeat(1_047_279 - open.encode().len())]);
    assert_eq!(open.encode().len(), 1_047_279);
    play(&ctx, &open).await;
    let parts = || ctx.hub.doc_keys("doc.coordinator.evidence.");
    let original = parts().await.unwrap();
    assert!(!original.is_empty());
    for seq in 8..=208 {
        let mut end = writer(seq);
        end.body["id"] = json!(format!("20261220T090000Z-no-change-{seq}"));
        end.body["start_head"] = json!(HEAD);
        play(&ctx, &end).await;
    }
    let mut bytes = 0;
    for name in ctx.hub.doc_keys("doc.coordinator.").await.unwrap() {
        let doc = ctx.hub.doc_get(&name).await.unwrap().unwrap();
        bytes += serde_json::to_vec(&doc.value).unwrap().len();
    }
    assert_eq!(parts().await.unwrap(), original);
    assert!(bytes < MAX_DOC_BYTES + 128 * 1024, "{bytes} bytes");
    labels(&p, &ctx, 209, "other", 13, "ordinary").await;
    assert!(one(&ctx).await.choice.is_ok());
}

#[tokio::test]
async fn recovery_collects_abandoned_parts_without_deleting_a_newer_revision() {
    let (p, ctx, _a) = joined().await;
    let large = |seq, prefix: &str| {
        let mut m = pr(seq, "opened-with-files", HEAD, Some(12));
        m.body["files"] = json!([prefix.to_owned() + &"x".repeat(600_000)]);
        m
    };
    let parts = || ctx.hub.doc_keys("doc.coordinator.evidence.");
    play(&ctx, &large(7, "ordinary/")).await;
    let first = parts().await.unwrap();
    p.hub.cut(POOL, 0);
    let lost = large(8, "sensitive/");
    assert!(matches!(
        service().handle(&ctx, &lost).await,
        Handled::Stuck(_)
    ));
    assert!(parts().await.unwrap().len() > first.len());
    assert_eq!(one(&ctx).await.choice.unwrap().assessment.tier, 2);

    // The old collector resumes after the next writer has committed.
    let gate = p.hub.gate(row::SAVED);
    let small = pr(9, "opened-with-files", HEAD, Some(12));
    tokio::join!(play(&ctx, &small), async {
        gate.reached().await;
        play(&ctx, &large(10, "sensitive/")).await;
        gate.open();
    });
    let live = parts().await.unwrap();
    assert_eq!(live.len(), first.len());
    assert!(live.iter().all(|key| !first.contains(key)));
    play(&ctx, &lost).await;
    assert_eq!(one(&ctx).await.choice.unwrap().assessment.tier, 3);
    play(&ctx, &pr(11, "opened-with-files", HEAD, Some(12))).await;
    assert!(parts().await.unwrap().is_empty());
}

fn candidates(p: &Player) -> Vec<Message> {
    let all = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    all.filter(|m| m.body["action"] == "candidate").collect()
}

// hgl-ai#3382. The land step is kept for the whole visit, so only a new
// candidate can tell the forge adaptor of the higher tier.
#[tokio::test]
async fn a_risk_high_after_the_landing_ask_publishes_the_candidate_at_tier_three() {
    let (p, ctx, _a) = joined().await;
    let asked = |p: &Player| {
        let all = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
        all.filter(|m| m.body["action"] == "land").count()
    };
    assert_eq!(asked(&p), 1);
    let mut raised = pr(7, "labelled", HEAD, None);
    raised.body["names"] = json!(["risk-high"]);
    play(&ctx, &raised).await;
    play(&ctx, &raised).await;
    let told = candidates(&p);
    assert_eq!(told.len(), 2);
    for (m, tier) in told.iter().zip([2, 3]) {
        assert_eq!(
            (&m.body["state"], &m.body["tier"]),
            (&json!("applied"), &json!(tier))
        );
        let about = m.env.about.as_ref().unwrap();
        assert_eq!((about.pr, about.head.as_deref()), (Some(40), Some(HEAD)));
    }
    assert_eq!(told[1].body["supersedes"], told[0].env.id);
}

// hgl-ai#7249. The lander reads its file at each check. A coordinator that kept the
// list of its start named tier 2, and the change waited for a label set by hand.
#[tokio::test]
async fn a_path_listed_while_the_service_runs_raises_the_tier_of_a_ready_change() {
    let dir = OwnedDir::new("coordinator-tier").unwrap();
    let landing = dir.path().join("landing.toml");
    let list = |paths: &str| {
        let text = format!(
            "[landing]\noverriders = []\n[github.gate.demo]\ntier3_paths = [{paths}]\n\
             review_receipt = false\n\
             [github.gate.demo.units.repository]\nverdicts = [\"linux-x86_64\"]\n"
        );
        std::fs::write(&landing, text).unwrap();
    };
    list("\"elsewhere/\"");
    let host = HostFile(dir.path().join("host.toml"));
    host.write(&format!(
        "[coordinator]\nlanding = {landing:?}\nbind_seconds = 30\n\
         hub = {{ url = \"nats://hub:4222\", credential = \"hub.nk\" }}\n"
    ));
    let (p, ctx, _a) = joined().await;
    // One service, which is not started again.
    let d = host.start(service());
    let open = |seq| {
        let mut m = pr(seq, "opened-with-files", HEAD, Some(12));
        m.body["files"] = json!(["listed/a.json"]);
        m
    };
    let rules = |seq| event("rules/evt.rules.changed.v1.examples/ok/set", seq);
    let tiers = |p: &Player| -> Vec<Value> {
        let told = candidates(p).into_iter();
        told.map(|m| m.body["tier"].clone()).collect()
    };
    for m in [open(7), rules(8)] {
        assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    }
    // A path that is not of the list keeps the level.
    assert_eq!(tiers(&p), [2]);

    list("\"listed/\"");
    p.hub.cut("evt.coordinator.decision", 0);
    let m = rules(9);
    assert!(matches!(d.handle(&ctx, &m).await, Handled::Stuck(_)));
    // The next route has another trigger, and sends what this one left.
    assert_eq!(tiers(&p), [2]);
    assert_eq!(d.handle(&ctx, &rules(10)).await, Handled::Done);
    assert_eq!(tiers(&p), [2, 3]);
    let told = candidates(&p).pop().unwrap();
    assert_eq!(told.body["state"], "applied");
    let about = told.env.about.unwrap();
    assert_eq!((about.pr, about.head.as_deref()), (Some(40), Some(HEAD)));

    // One that is still untold when the list changes again goes out first, and the
    // list of now is judged all the same: at another event, and at the same one again.
    for (cut, next) in [(11, 12), (13, 13)] {
        let before = tiers(&p).len();
        list("\"elsewhere/\"");
        p.hub.cut("evt.coordinator.decision", 0);
        let m = rules(cut);
        assert!(matches!(d.handle(&ctx, &m).await, Handled::Stuck(_)));
        assert_eq!(tiers(&p).len(), before);
        list("\"listed/\"");
        assert_eq!(d.handle(&ctx, &rules(next)).await, Handled::Done);
        assert_eq!(tiers(&p)[before..], [2, 3]);
    }
    // A raise that is untold when the path leaves the list never goes out, since the
    // forge would keep its label: at another event, at the same one again, and at an
    // event of the task, whose fold sends what is owed.
    for (at, next) in [(20, rules(22)), (30, rules(31)), (40, open(42))] {
        let before = tiers(&p).len();
        list("\"elsewhere/\"");
        assert_eq!(d.handle(&ctx, &rules(at)).await, Handled::Done);
        list("\"listed/\"");
        p.hub.cut("evt.coordinator.decision", 0);
        assert!(matches!(
            d.handle(&ctx, &rules(at + 1)).await,
            Handled::Stuck(_)
        ));
        list("\"elsewhere/\"");
        assert_eq!(d.handle(&ctx, &next).await, Handled::Done);
        assert_eq!(tiers(&p)[before..], [2, 2]);
        list("\"listed/\"");
        assert_eq!(d.handle(&ctx, &rules(at + 3)).await, Handled::Done);
        assert_eq!(tiers(&p)[before..], [2, 2, 3]);
    }
    // An older handler still holds the raise as the path leaves the list. The hub
    // keeps one decision of that ID: the lower tier, or the raise and then the lower.
    for (at, raise_first) in [(50, false), (60, true)] {
        let before = tiers(&p).len();
        list("\"elsewhere/\"");
        assert_eq!(d.handle(&ctx, &rules(at)).await, Handled::Done);
        list("\"listed/\"");
        let raise = p.hub.gate("publish:evt.coordinator.decision");
        let (older, newer) = (rules(at + 1), rules(at + 2));
        let (held, ()) = tokio::join!(d.handle(&ctx, &older), async {
            raise.reached().await;
            list("\"elsewhere/\"");
            if raise_first {
                let lower = p.hub.gate("publish:evt.coordinator.decision");
                let _ = tokio::join!(d.handle(&ctx, &newer), async {
                    lower.reached().await;
                    raise.open();
                    p.hub.until(|_| tiers(&p).len() == before + 2).await;
                    lower.open();
                });
            } else {
                assert_eq!(d.handle(&ctx, &newer).await, Handled::Done);
                raise.open();
            }
        });
        if !raise_first {
            assert_eq!(held, Handled::Done);
            assert_eq!(
                crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap().on,
                "fault"
            );
            p.clock.advance(chrono::Duration::seconds(300));
        }
        // Either can have lost a write to the other, and then comes again.
        for m in [&older, &newer] {
            assert_eq!(d.handle(&ctx, m).await, Handled::Done);
        }
        let told: &[u64] = if raise_first { &[2, 3, 2] } else { &[2, 2] };
        assert_eq!(json!(tiers(&p)[before..]), json!(told));
        list("\"listed/\"");
        assert_eq!(d.handle(&ctx, &rules(at + 3)).await, Handled::Done);
        assert_eq!(tiers(&p).last(), Some(&json!(3)));
    }
    for pair in candidates(&p).windows(2) {
        assert_eq!(pair[1].body["supersedes"], pair[0].env.id);
    }

    // It is said once, and a file that does not parse changes nothing.
    std::fs::write(&landing, "[github.gate.demo").unwrap();
    let before = tiers(&p);
    assert_eq!(d.handle(&ctx, &rules(300)).await, Handled::Done);
    assert_eq!(tiers(&p), before);
    let checks = d.checks(&ctx).await;
    let check = checks.iter().find(|c| c.name == "followed").unwrap();
    assert_eq!(check.level, hgl_ai_kit::way::Level::Warn);
    assert!(check.detail.contains("demo: served"), "{}", check.detail);
}

// The label that the adaptor sets comes back as an event. It decides nothing new.
#[tokio::test]
async fn the_adaptors_own_label_publishes_no_second_candidate() {
    let (p, ctx, _a) = joined().await;
    let mut labelled = pr(7, "labelled", HEAD, None);
    labelled.body["names"] = json!(["tier-2"]);
    play(&ctx, &labelled).await;
    assert_eq!(candidates(&p).len(), 1);
}

#[tokio::test]
async fn a_candidate_that_was_published_without_a_tier_is_published_with_it() {
    let (p, _, ctx, _a) = answered().await;
    // As the coordinator wrote it before #3382.
    let old = hgl_ai_kit::Draft::new(
        "evt.coordinator.decision",
        json!({"trigger":6,"rule":"ready-review","action":"candidate","state":"not-acted",
            "to":null,"candidates":[],"reason":"Ready at 4 and verified PR, tier 2"}),
    );
    ctx.hub.publish(old.v(2).id("inputs-6")).await.unwrap();
    for m in [
        ready(4, HEAD, None),
        pr(5, "opened-with-files", HEAD, Some(12)),
        pr(6, "read", HEAD, None),
    ] {
        play(&ctx, &m).await;
    }
    let told = candidates(&p);
    assert_eq!(told.len(), 2);
    assert_eq!(told[1].body["tier"], 2);
}
