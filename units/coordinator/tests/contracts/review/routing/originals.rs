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
    for reverse in [false, true] {
        let (p, unit, ctx, m) = setup_route(19, false, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        let mut d = service();
        d.landing = serde_json::from_value(json!({
            "github":{"gate":{"demo":{"review_receipt":true,"tier3_paths":[]}}},
            "landing":{"overriders":[],"revoked":[{"identity":"bridge.host-b","through_seq":41}]}
        }))
        .unwrap();
        let first = receipt(&asks(&p)[0], 41, SOL, "clean");
        let mut copy = first.clone();
        copy.place.seq = 60;
        copy.env.id = "new-id-for-revoked-sol".into();
        let order = if reverse {
            // 41 is still outstanding here when the identical answer comes
            // under its new ID. Route sees no credit for it before 41.
            d.consumed = Arc::new(Behind(41));
            [&copy, &first]
        } else {
            [&first, &copy]
        };
        for e in order {
            assert_eq!(d.handle(&ctx, e).await, Handled::Done);
            assert_eq!(asks(&p).len(), 1, "{reverse}");
        }
        assert!(decisions(&p, "escalate").is_empty());
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_post_cutoff_answer_counts_once_the_floor_passes_its_cutoff() {
    for case in ["recheck", "fresh", "upgraded"] {
        let (p, unit, ctx, m) = setup_route(19, false, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        // A request after its sender's cutoff cannot have an earlier copy,
        // even with nothing acknowledged.
        let (cutoff, acked) = if case == "fresh" {
            (m.place.seq, 0)
        } else {
            (41, 40)
        };
        let floor = Arc::new(std::sync::atomic::AtomicU64::new(acked));
        let service = || {
            let mut d = service();
            d.landing = serde_json::from_value(json!({
                "github":{"gate":{"demo":{"review_receipt":true,"tier3_paths":[]}}},
                "landing":{"overriders":[],
                    "revoked":[{"identity":"bridge.host-b","through_seq":cutoff}]}
            }))
            .unwrap();
            d.consumed = Arc::new(Acked(floor.clone()));
            d
        };
        if case == "upgraded" {
            // This durable started delivering proofs after the request.
            revise(&p, "coordinator", "doc.coordinator.coverage", |c| {
                c["since"] = json!(m.place.seq + 1)
            })
            .await;
        }
        // Routing runs before this answer's own ack moves the floor.
        let answer = receipt(&asks(&p)[0], 60, SOL, "clean");
        assert_eq!(service().handle(&ctx, &answer).await, Handled::Done);
        let rechecks = all(&p, "evt.coordinator.decision")
            .into_iter()
            .filter(|d| d.env.id.starts_with("recheck-60-"))
            .collect::<Vec<_>>();
        assert_eq!(
            asks(&p).len(),
            if case == "fresh" { 2 } else { 1 },
            "{case}"
        );
        assert_eq!(rechecks.len(), usize::from(case != "fresh"), "{case}");
        if case != "fresh" {
            // The ack moves the floor past the cutoff with no later event.
            // A restarted service consumes the recheck after it.
            floor.store(60, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(service().handle(&ctx, &rechecks[0]).await, Handled::Done);
            assert_eq!(
                asks(&p).len(),
                if case == "recheck" { 2 } else { 1 },
                "{case}"
            );
        }
        assert!(decisions(&p, "escalate").is_empty());
        assert!(answering.findings().is_empty());
    }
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

#[tokio::test]
async fn zero_main_cannot_erase_a_targeted_finding_or_claim_a_checkout() {
    for defect in ["both", "main", "checkout", "clean", "foreign", "pr"] {
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        play(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
        let final_note = asks(&p)[1].clone();
        let mut bad = receipt(&final_note, 53, CARBON, "findings");
        if defect != "checkout" {
            bad.body["main"] = json!("0".repeat(40));
        }
        if defect != "main" {
            bad.body["receipt_checkout"]["main"] = json!("0".repeat(40));
        }
        match defect {
            "clean" => bad.body["verdict"] = json!("clean"),
            "foreign" => bad.env.sender = "forge".into(),
            "pr" => {
                bad.env.about.as_mut().unwrap().pr = Some(42);
                bad.body["pr"] = json!(42);
            }
            _ => (),
        }
        for seq in [53, 54] {
            bad.place.seq = seq;
            bad.env.id = format!("carbon-{seq}");
            let outcome = service().handle(&ctx, &bad).await;
            if matches!(defect, "clean" | "foreign") {
                assert!(matches!(outcome, Handled::Refused(_)));
            } else {
                assert_eq!(outcome, Handled::Done, "{defect}");
            }
        }
        play(&ctx, &receipt(&final_note, 55, CARBON, "clean")).await;
        play(&ctx, &changed(56)).await;
        if matches!(defect, "both" | "main" | "checkout") {
            assert_eq!(asks(&p).len(), 3, "{defect}");
            assert_eq!(decisions(&p, "review")[2].body["binding"]["model"], NEON);
        } else {
            assert_eq!(asks(&p).len(), 2, "{defect}");
        }
        assert!(decisions(&p, "escalate").is_empty());
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_zero_main_signoff_cannot_supply_the_architect() {
    let (p, unit, ctx, m) = setup_route(19, true, true).await;
    let answering = p.answer_requests(&unit).await;
    let mut bad = arch(8, HEAD);
    bad.body["main"] = json!("0".repeat(40));
    assert!(matches!(
        service().handle(&ctx, &bad).await,
        Handled::Refused(_)
    ));
    play(&ctx, &m).await;
    assert_eq!(all(&p, "note.signoff").len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn conflicting_verified_answers_are_checked_before_the_local_binding() {
    for change in ["account", "host", "family", "unrecorded"] {
        for reverse in [false, true] {
            let (p, unit, ctx, m) = setup_route(19, true, false).await;
            let answering = p.answer_requests(&unit).await;
            play(&ctx, &m).await;
            let mut first = receipt(&asks(&p)[0], 41, NEON, "clean");
            if change == "unrecorded" {
                first.body["receipt_checkout"]["request"] = json!(999);
            }
            let mut other = first.clone();
            other.place.seq = 42;
            other.env.id = "other-answer".into();
            match change {
                "account" => other.env.account = Some("codex-a".into()),
                "host" => other.env.sender = "bridge.host-a".into(),
                "family" => other.body["family"] = json!("gpt"),
                _ => other.body["limitations"] = json!("different"),
            }
            if reverse {
                std::mem::swap(&mut first, &mut other);
            }
            play(&ctx, &first).await;
            assert!(decisions(&p, "escalate").is_empty());
            play(&ctx, &other).await;
            play(&ctx, &changed(43)).await;
            assert_eq!(decisions(&p, "escalate").len(), 1, "{change} {reverse}");
            assert_eq!(
                asks(&p).len(),
                1 + usize::from(!reverse && change != "unrecorded")
            );
            assert!(answering.findings().is_empty());
        }
    }
}

#[tokio::test]
async fn checkout_conflicts_follow_the_target_sha_but_credit_requires_a_fresh_visit() {
    for conflict in [false, true] {
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        let mut first = receipt(&asks(&p)[0], 41, NEON, "clean");
        play(&ctx, &first).await;
        first.env.id = "second-answer".into();
        first.place.seq = 42;
        if conflict {
            first.body["limitations"] = json!("new limitations");
        }
        play(&ctx, &first).await;
        assert_eq!(decisions(&p, "escalate").len(), usize::from(conflict));
        for event in [
            regressions::sync(43, NEXT, 77),
            regressions::sync(44, HEAD, 78),
            pr(45, "read", HEAD, None),
            pr(46, "unlabelled", HEAD, None),
            ready(47, HEAD, Some(40)),
            changed(48),
        ] {
            play(&ctx, &event).await;
        }
        assert_eq!(one(&ctx).await.choice.unwrap().head, HEAD);
        assert_eq!(asks(&p).len(), if conflict { 2 } else { 3 });
        if conflict {
            assert!(
                decisions(&p, "escalate").last().unwrap().body["reason"]
                    .as_str()
                    .unwrap()
                    .contains("conflicting")
            );
        } else {
            assert_eq!(decisions(&p, "review")[2].body["binding"]["model"], NEON);
        }
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn an_indexed_answer_id_keeps_one_answer_in_either_delivery_order() {
    for (case, conflict) in [
        ("changed", true),
        ("early", true),
        ("exact", false),
        ("time", false),
        ("time-early", false),
    ] {
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        let mut first = receipt(&asks(&p)[0], 41, NEON, "clean");
        inject(&p, &mut first);
        let mut copy = first.clone();
        copy.place.seq = first.place.seq + 1;
        match case {
            "changed" | "early" => copy.body["limitations"] = json!("new limitations"),
            // Published again later: only the envelope clock differs.
            "time" | "time-early" => copy.env.time += chrono::TimeDelta::seconds(5),
            _ => (),
        }
        // The copy can arrive before the indexed original.
        if case.ends_with("early") {
            play(&ctx, &copy).await;
            play(&ctx, &first).await;
        } else {
            play(&ctx, &first).await;
            play(&ctx, &copy).await;
        }
        play(&ctx, &changed(copy.place.seq + 1)).await;
        assert_eq!(
            decisions(&p, "escalate").len(),
            usize::from(conflict),
            "{case}"
        );
        // Only an answer folded before its contradiction requests the next stage.
        assert_eq!(
            asks(&p).len(),
            if case == "early" { 1 } else { 2 },
            "{case}"
        );
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_same_id_answer_contradiction_keeps_an_accepted_signoff() {
    for indexed in [true, false] {
        let (p, unit, ctx, m) = setup_route(19, true, true).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        play(&ctx, &arch(8, HEAD)).await;
        assert_eq!(all(&p, "note.signoff").len(), 1);
        let mut first = receipt(&asks(&p)[0], 41, NEON, "clean");
        if indexed {
            inject(&p, &mut first);
        }
        play(&ctx, &first).await;
        let mut copy = first.clone();
        copy.place.seq = first.place.seq + 1;
        copy.body["limitations"] = json!("new limitations");
        play(&ctx, &copy).await;
        play(&ctx, &changed(50)).await;
        assert_eq!(decisions(&p, "escalate").len(), 1, "{indexed}");
        assert_eq!(all(&p, "note.signoff").len(), 1, "{indexed}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_new_id_copy_cannot_restore_a_revoked_signoff() {
    for (case, signed) in [
        ("copy", false),
        ("copy-first", false),
        ("excluded", false),
        // A signoff names no request, so nothing bounds where an earlier
        // copy could be. Even a separate review after a finite cutoff,
        // with every event consumed, earns no credit and Ready asks.
        ("independent", false),
    ] {
        let (p, unit, ctx, m) = setup_route(19, true, true).await;
        let answering = p.answer_requests(&unit).await;
        let mut d = service();
        let mut original = arch(8, HEAD);
        inject(&p, &mut original);
        // Published again under a fresh ID and time, after the cutoff.
        let mut copy = original.clone();
        copy.env.id = "copy-of-revoked-signoff".into();
        copy.env.time += chrono::TimeDelta::seconds(5);
        if case == "independent" {
            copy.body["evidence"] = json!("A separate review after the cutoff");
        }
        inject(&p, &mut copy);
        d.landing = serde_json::from_value(json!({
            "github":{"gate":{"demo":{"review_receipt":false,"tiers":{"3":{"review_receipt":true}},
                "tier3_paths":["sensitive/"],"owner_bar":true,"signoff_paths":["design/"]}}},
            "landing":{"overriders":[],"revoked":[
                {"identity":original.env.sender,"through_seq":original.place.seq}]}
        }))
        .unwrap();
        if case == "copy" || case == "independent" {
            for e in [&original, &copy] {
                assert_eq!(d.handle(&ctx, e).await, Handled::Done, "{case}");
            }
            assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
        } else {
            // The original is retained but this consumer has not settled
            // it. A state timeline that omits it, as after a set-aside,
            // proves nothing: the copy earns no credit and Ready asks.
            d.consumed = Arc::new(Behind(original.place.seq));
            if case == "excluded" {
                let rows = [json!({"place":copy.place.seq,"id":copy.env.id,"kind":copy.env.kind})];
                let doc = json!({"repo":"demo","issue":12,"rows":rows,
                    "folded":{"id":copy.env.id,"place":copy.place.seq}});
                p.connect("state")
                    .doc_create("doc.state.timeline.demo.12", doc)
                    .await
                    .unwrap();
            }
            assert_eq!(d.handle(&ctx, &copy).await, Handled::Done);
            assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
            assert_eq!(all(&p, "note.signoff").len(), 1, "{case}");
            assert_eq!(d.handle(&ctx, &original).await, Handled::Done);
        }
        assert_eq!(
            all(&p, "note.signoff").len(),
            usize::from(!signed),
            "{case}"
        );
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_same_id_answer_conflict_stays_with_its_pr_and_head() {
    for case in ["next", "return"] {
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        let mut first = receipt(&asks(&p)[0], 41, NEON, "clean");
        inject(&p, &mut first);
        let mut copy = first.clone();
        copy.place.seq = first.place.seq + 1;
        copy.body["limitations"] = json!("new limitations");
        play(&ctx, &first).await;
        play(&ctx, &copy).await;
        play(&ctx, &changed(50)).await;
        assert_eq!(decisions(&p, "escalate").len(), 1);
        let before = asks(&p).len();
        let events = if case == "next" {
            // A writer link to NEXT, then its read and Ready.
            let mut push = pr(51, "synchronized-with-files", NEXT, Some(12));
            push.body["whole"] = json!(true);
            let mut w = writer(53);
            w.body["id"] = json!("20261220T090000Z-next");
            w.body["start_head"] = json!(HEAD);
            w.body["end_head"] = json!(NEXT);
            w.body["family"] = json!("gpt");
            vec![
                push,
                pr(52, "read", NEXT, Some(12)),
                w,
                pr(54, "unlabelled", NEXT, None),
                ready(55, NEXT, Some(40)),
            ]
        } else {
            // Push away and back, then a fresh read and Ready on HEAD.
            vec![
                regressions::sync(51, NEXT, 77),
                regressions::sync(52, HEAD, 78),
                pr(53, "read", HEAD, None),
                pr(54, "unlabelled", HEAD, None),
                ready(55, HEAD, Some(40)),
            ]
        };
        for e in &events {
            play(&ctx, e).await;
        }
        play(&ctx, &changed(56)).await;
        let choice = one(&ctx).await.choice.unwrap();
        if case == "next" {
            assert_eq!(choice.head, NEXT);
            assert_eq!(asks(&p).len(), before + 1, "NEXT is reviewed");
            assert_eq!(decisions(&p, "escalate").len(), 1);
        } else {
            assert_eq!(choice.head, HEAD);
            assert_eq!(asks(&p).len(), before, "HEAD stays blocked");
            let last = decisions(&p, "escalate");
            assert!(last.len() >= 2);
            assert!(
                last.last().unwrap().body["reason"]
                    .as_str()
                    .unwrap()
                    .contains("conflicting")
            );
        }
        assert!(answering.findings().is_empty());
    }
}
