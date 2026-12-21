//! The bridge authenticates the target separately from the reviewer stamp.
use super::*;

#[tokio::test]
async fn finding_53_invalidates_sol_41_even_with_a_bad_stamp_and_a_replay_at_60() {
    for defect in ["reviewer", "identity", "model", "checkout"] {
        let (p, unit, ctx, m) = setup_route(14, false, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        bound_astra(&p).await;
        play(&ctx, &effort(40, "high")).await;
        let mut first = receipt(&asks(&p)[0], 41, SOL, "clean");
        play(&ctx, &first).await;
        let mut finding = receipt(&asks(&p)[1], 53, ASTRA, "findings");
        match defect {
            "reviewer" => finding.body["reviewer"]["role"] = json!("review"),
            "identity" => finding.body["receipt_identity"] = json!(["reviewer", "wrong", ASTRA]),
            "model" => finding.env.model = Some(SOL.into()),
            _ => {
                finding.body["receipt_checkout"]["main"] = json!(NEXT);
                finding.body["evidence"] = json!(format!("{} A", "x".repeat(1200)));
            }
        }
        play(&ctx, &finding).await;
        assert_eq!(asks(&p).len(), 3, "{defect}");
        assert_eq!(decisions(&p, "review")[2].body["binding"]["model"], SOL);
        first.place.seq = 60;
        play(&ctx, &first).await;
        first.env.id = "copy-of-first".into();
        first.place.seq = 61;
        play(&ctx, &first).await;
        assert_eq!(asks(&p).len(), 3);
        assert!(decisions(&p, "escalate").is_empty());

        // A new checkout can take the first stage. A copy of the original
        // finding cannot invalidate that checkout or claim its final round.
        play(&ctx, &receipt(&asks(&p)[2], 62, SOL, "clean")).await;
        assert_eq!(asks(&p).len(), 4);
        assert_eq!(asks(&p)[3].body["review"], json!({"round":1}));
        play(&ctx, &receipt(&asks(&p)[3], 63, ASTRA, "clean")).await;
        finding.place.seq = 64;
        finding.env.id = "copy-of-the-finding".into();
        play(&ctx, &finding).await;
        play(&ctx, &changed(65)).await;
        assert_eq!(asks(&p).len(), 4, "{defect}");
        finding.place.seq = 66;
        play(&ctx, &finding).await;
        assert_eq!(asks(&p).len(), 4, "{defect}");

        // A genuinely different finding still sets a cutoff, even when
        // the untrusted checkout request and rendered text are unchanged.
        finding.env.id = "another-finding".into();
        finding.place.seq = 67;
        match defect {
            "model" => finding.env.model = Some(NEON.into()),
            "checkout" => finding.body["evidence"] = json!(format!("{} B", "x".repeat(1200))),
            _ => finding.body["evidence"] = json!("Another issue"),
        }
        play(&ctx, &finding).await;
        assert_eq!(asks(&p).len(), 5, "{defect}");
        assert_eq!(decisions(&p, "review")[4].body["binding"]["model"], SOL);
        assert!(decisions(&p, "escalate").is_empty());
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn foreign_revoked_and_other_target_findings_leave_the_first_review_intact() {
    for case in [
        "foreign",
        "revoked",
        "revoked-bad-stamp",
        "repo",
        "task",
        "pr",
        "head",
    ] {
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        play(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
        let mut f = receipt(&asks(&p)[1], 53, CARBON, "findings");
        let a = f.env.about.as_mut().unwrap();
        match case {
            "foreign" => f.env.sender = "forge".into(),
            "revoked" | "revoked-bad-stamp" => {
                f.env.sender = "bridge.host-a".into();
                if case == "revoked-bad-stamp" {
                    f.env.model = Some(SOL.into());
                }
            }
            "repo" => {
                a.repo = Some("other".into());
                f.body["repo"] = json!("other");
            }
            "task" => a.issue = Some(13),
            "pr" => {
                a.pr = Some(42);
                f.body["pr"] = json!(42);
            }
            _ => {
                a.head = Some(NEXT.into());
                f.body["head"] = json!(NEXT);
            }
        }
        let mut d = service();
        d.landing = serde_json::from_value(json!({
            "github":{"gate":{"demo":{"review_receipt":true,"tier3_paths":[]}}},
            "landing":{"overriders":[],"revoked":[{"identity":"bridge.host-a","through_seq":53}]}
        }))
        .unwrap();
        let result = d.handle(&ctx, &f).await;
        if case == "foreign" {
            assert!(matches!(result, Handled::Refused(_)));
        } else {
            assert_eq!(result, Handled::Done, "{case}");
            if case.starts_with("revoked") {
                f.env.id = "copy-of-revoked-answer".into();
            }
            f.place.seq = 60;
            assert_eq!(d.handle(&ctx, &f).await, Handled::Done);
        }
        assert_eq!(
            d.handle(&ctx, &receipt(&asks(&p)[1], 61, CARBON, "clean"))
                .await,
            Handled::Done
        );
        assert_eq!(asks(&p).len(), 2, "{case}");
        assert!(decisions(&p, "escalate").is_empty());
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn carried_families_belong_to_the_first_worker_binding_even_when_main_reaches_the_root() {
    for (binding, earlier) in [(1, false), (2, false), (1, true)] {
        let (p, _, ctx, _) = setup().await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["models"]["model-a"] = json!({"family":"one"});
            r["models"]["model-b"] = json!({"family":"two"});
        })
        .await;
        labels(&p, &ctx, 1, "demo", 12, "ordinary").await;
        let mut first = event("bridge/evt.bridge.turn.v2.examples/ok/started", 4);
        first.body["family"] = json!("one");
        first.body["model"] = json!("model-a");
        first.body["binding"] = json!(binding);
        let root = first.body["start_head"].as_str().unwrap().to_owned();
        first.body["carried"] = json!(root);
        first.body["wrote"] = json!(["previous"]);
        let mut end = writer(5);
        end.body["binding"] = json!(binding);
        play(&ctx, &first).await;
        play(&ctx, &end).await;
        if earlier {
            // Recover an earlier stationary turn after seeing the stamp.
            let mut old = event("bridge/evt.bridge.turn.v2.examples/ok/started", 2);
            old.body["family"] = json!("one");
            old.body["model"] = json!("model-a");
            old.body["id"] = json!("20261219T080000Z-prior");
            let mut old_end = writer(3);
            old_end.body["id"] = old.body["id"].clone();
            old_end.body["end_head"] = json!(root);
            play(&ctx, &old).await;
            play(&ctx, &old_end).await;
        }
        let mut later = writer(6);
        later.body["id"] = json!("20261219T100000Z-next");
        later.body["family"] = json!("two");
        later.body["model"] = json!("model-b");
        later.body["binding"] = json!(2);
        later.body["start_head"] = json!(HEAD);
        later.body["end_head"] = json!(NEXT);
        play(&ctx, &later).await;
        play(&ctx, &pr(7, "unlabelled", NEXT, None)).await;
        play(&ctx, &pr(8, "opened-with-files", NEXT, Some(12))).await;
        play(&ctx, &pr(9, "read", NEXT, Some(12))).await;
        play(&ctx, &ready(10, NEXT, Some(40))).await;
        for main in [root.as_str(), HEAD] {
            play(&ctx, &status(if main == HEAD { 12 } else { 11 }, main)).await;
            let choice = one(&ctx).await.choice;
            if binding == 1 && !earlier {
                assert_eq!(
                    choice.unwrap().writers,
                    ["one".into(), "two".into(), "previous".into()].into()
                );
            } else {
                assert!(choice.unwrap_err().contains("carried"));
            }
        }
    }
}

#[tokio::test]
async fn a_new_id_cannot_move_sol_past_a_sequence_limited_revocation() {
    let (p, unit, ctx, m) = setup_route(19, false, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    let mut d = service();
    d.landing = serde_json::from_value(json!({
        "github":{"gate":{"demo":{"review_receipt":true,"tier3_paths":[]}}},
        "landing":{"overriders":[],"revoked":[{"identity":"bridge.host-b","through_seq":41}]}
    }))
    .unwrap();
    let mut first = receipt(&asks(&p)[0], 41, SOL, "clean");
    assert_eq!(d.handle(&ctx, &first).await, Handled::Done);
    first.place.seq = 60;
    first.env.id = "new-id-for-revoked-sol".into();
    assert_eq!(d.handle(&ctx, &first).await, Handled::Done);
    assert_eq!(asks(&p).len(), 1);
    assert!(decisions(&p, "escalate").is_empty());
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn the_original_finding_cutoff_survives_the_switch_to_december_19() {
    for model in [true, false] {
        let (p, unit, ctx, m) = setup_route(14, false, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        bound_astra(&p).await;
        play(&ctx, &effort(40, "high")).await;
        let mut first = receipt(&asks(&p)[0], 41, SOL, "clean");
        play(&ctx, &first).await;
        let mut finding = receipt(&asks(&p)[1], 53, ASTRA, "findings");
        if model {
            finding.env.model = Some("other".into());
        } else {
            finding.body["reviewer"]["role"] = json!("review-other");
        }
        play(&ctx, &finding).await;
        first.place.seq = 60;
        play(&ctx, &first).await;
        revise(&p, "rules", "doc.rules.rules", |r| r["review"] = policy(19)).await;
        play(&ctx, &changed(61)).await;
        let reviews = decisions(&p, "review");
        assert!(reviews.len() >= 3);
        assert_eq!(reviews.last().unwrap().body["binding"]["model"], SOL);
        assert!(decisions(&p, "escalate").is_empty());
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_checkout_has_one_full_answer_even_if_the_round_display_is_identical() {
    for change in ["none", "limitations", "envelope", "evidence"] {
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        let mut first = receipt(&asks(&p)[0], 41, NEON, "clean");
        first.body["evidence"] = json!(format!("{} A", "x".repeat(1200)));
        play(&ctx, &first).await;
        let final_note = asks(&p)[1].clone();
        first.place.seq = 42;
        first.env.id = "another-answer".into();
        match change {
            "limitations" => first.body["limitations"] = json!("limited coverage"),
            "envelope" => first.env.about.as_mut().unwrap().step = Some("different".into()),
            "evidence" => first.body["evidence"] = json!(format!("{} B", "x".repeat(1200))),
            _ => (),
        }
        play(&ctx, &first).await;
        play(&ctx, &receipt(&final_note, 43, CARBON, "clean")).await;
        play(&ctx, &changed(44)).await;
        assert_eq!(
            decisions(&p, "escalate").len(),
            usize::from(change != "none"),
            "{change}"
        );
        assert_eq!(asks(&p).len(), 2);
        assert!(answering.findings().is_empty());
    }
}
