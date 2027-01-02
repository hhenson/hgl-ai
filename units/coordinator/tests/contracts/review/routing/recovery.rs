//! A fresh service handles each replay over the same hub.
use super::*;

#[tokio::test]
async fn a_new_binding_for_the_same_worker_is_not_waiting_on_the_old_host() {
    let (p, unit, ctx, _, req) = refused_handoff().await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["mix"][0]["models"] = json!([{"model":NEON,"accounts":["claude-a"]}]);
    })
    .await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &changed(8)).await;
    let binds = all(&p, "req.bridge.bind");
    assert_eq!(binds.len(), 2);
    assert_eq!(req.body["worker"], binds[1].body["worker"]);
    assert_ne!(req.body["host"], binds[1].body["host"]);
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_retained_pick_publishes_under_the_revision_that_authorized_it() {
    for published in [false, true] {
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        let version = async || {
            ctx.hub
                .doc_get("doc.rules.rules")
                .await
                .unwrap()
                .unwrap()
                .revision
                .0
        };
        let old = version().await;
        if published {
            let d = Dispatch {
                notes: Arc::new(CutDelivery),
                ..service()
            };
            assert!(matches!(d.handle(&ctx, &m).await, Handled::Stuck(_)));
        } else {
            p.hub.cut("evt.coordinator.decision", 1);
            assert!(matches!(
                service().handle(&ctx, &m).await,
                Handled::Stuck(_)
            ));
        }
        let calls = all(&p, "req.bridge.bind");
        assert_eq!(calls.len(), 1);
        bridge_wrote(&p, &calls[0]).await;
        assert_eq!(decisions(&p, "review").len(), usize::from(published));
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["review"]["reviewers"]["first"]["model"] = json!([NEON])
        })
        .await;
        let new = version().await;
        assert_ne!(old, new);
        play(&ctx, &changed(10)).await;
        play(&ctx, &m).await;
        let reviews = decisions(&p, "review");
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].env.id, calls[0].body["step"]);
        assert_eq!(asks(&p).len(), 1);
        let expected = if published { old } else { new };
        assert!(
            reviews[0].body["reason"]
                .as_str()
                .unwrap()
                .starts_with(&format!("rules r{expected}:"))
        );
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn unavailable_runtime_and_unaddressable_roles_have_reasons_before_binding() {
    for (runtime, why) in [(true, "runtime not known"), (false, "invalid worker role")] {
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            if runtime {
                r["review"]["reviewers"]["first"]["runtime"] = json!(["codex"]);
            } else {
                r["review"]["rule"][0]["path"][0]["stage"][1]["id"] = json!("Final.2");
            }
        })
        .await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        if !runtime {
            play(&ctx, &receipt(&asks(&p)[0], 8, NEON, "clean")).await;
        }
        assert_eq!(all(&p, "req.bridge.bind").len(), usize::from(!runtime));
        let reason = &decisions(&p, "escalate")[0].body["reason"];
        assert!(reason.as_str().unwrap().contains(why), "{reason}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn architect_placement_and_resolved_tier_must_match_the_bridge() {
    for (tier, wrong) in [(true, false), (false, false), (true, true), (false, true)] {
        let (p, unit, ctx, m) = setup_route(19, true, true).await;
        revise(&p,"rules","doc.rules.rules",|r|{
            r["seat"][1]=json!({"name":"arch","role":"architect","runtime":"claude","profile":"architect-profile","family":"claude"});
            if tier {r["seat"][1]["tier"]=json!("frontier")}else{r["seat"][1]["model"]=json!("claude-opus-5-5")}
            r["fleet"]["bridge_hosts"]=json!({"host-a":["arch"]});
        }).await;
        let answering = p.answer_requests(&unit).await;
        let mut proof = arch(8, HEAD);
        proof.env.account = Some("architect-profile".into());
        proof.env.model = Some("claude-opus-5-5".into());
        if wrong {
            if tier {
                proof.env.sender = "bridge.host-b".into()
            } else {
                proof.env.account = Some("wrong".into())
            }
        }
        play(&ctx, &proof).await;
        play(&ctx, &m).await;
        assert_eq!(all(&p, "note.signoff").len(), usize::from(wrong));
        assert_eq!(asks(&p).len(), 1, "{:?}", decisions(&p, "escalate"));
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn landing_frees_the_reviewer_account_before_rerouting_other_prs() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["accounts"]["codex-b"]["workers"] = json!(1)
    })
    .await;
    let worker = Seat::Worker {
        role: "review".into(),
        repo: "demo".into(),
        issue: 77,
    };
    p.connect("bridge.host-b").doc_create(&format!("doc.bridge.seat.{}",worker.key().unwrap()),
        json!({"seat":worker,"repo":"demo","issue":77,"bindings":[{"number":1,"model":NEON,"account":"codex-b","host":"host-b"}]})).await.unwrap();
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    assert!(asks(&p).is_empty());
    assert!(decisions(&p, "escalate").is_empty());
    let mut landed = event("lander/evt.lander.landed.v1.examples/ok/by-rules", 10);
    let about = landed.env.about.as_mut().unwrap();
    about.repo = Some("demo".into());
    about.issue = Some(77);
    play(&ctx, &landed).await;
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_different_missing_stage_on_the_same_head_can_escalate() {
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    // Nobody can take the first stage again once `main` has moved.
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["mix"][0]["models"] = json!([{"model":CARBON,"accounts":["codex-b"]}]);
    })
    .await;
    let first = receipt(&asks(&p)[0], 41, SOL, "clean");
    for event in [first, status(42, NEXT)] {
        for _ in 0..2 {
            assert_eq!(played(false).handle(&ctx, &event).await, Handled::Done);
        }
    }
    let passes = decisions(&p, "escalate");
    assert_eq!(passes.len(), 2);
    assert!(
        passes[0].body["reason"]
            .as_str()
            .unwrap()
            .contains("stage final")
    );
    assert!(
        passes[1].body["reason"]
            .as_str()
            .unwrap()
            .contains("stage first")
    );
    assert_eq!(passes[1].body["supersedes"], passes[0].env.id);
    assert_eq!(all(&p, "note.escalate").len(), 2);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_later_writer_keeps_their_findings_but_cannot_review_the_next_round() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["models"][SOL]["family"] = json!("other")
    })
    .await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    bridge_wrote(&p, &all(&p, "req.bridge.bind")[0]).await;
    play(&ctx, &receipt(&asks(&p)[0], 8, NEON, "findings")).await;
    let mut extra = writer(9);
    extra.body["id"] = json!("20261221T010000Z-extra");
    extra.body["start_head"] = json!(HEAD);
    extra.body["family"] = json!("independent");
    extra.body["model"] = json!(NEON);
    play(&ctx, &extra).await;
    assert_eq!(asks(&p).len(), 1);
    let mut push = pr(10, "synchronized-with-files", NEXT, Some(12));
    push.body["whole"] = json!(true);
    play(&ctx, &push).await;
    play(&ctx, &pr(11, "read", NEXT, Some(12))).await;
    play(&ctx, &pr(12, "unlabelled", NEXT, None)).await;
    let mut next = writer(13);
    next.body["id"] = json!("20261221T020000Z-next");
    next.body["start_head"] = json!(HEAD);
    next.body["end_head"] = json!(NEXT);
    next.body["family"] = json!("gpt");
    play(&ctx, &next).await;
    play(&ctx, &ready(14, NEXT, Some(40))).await;
    let notes = asks(&p);
    assert_eq!(notes.len(), 2, "{:?}", decisions(&p, "escalate"));
    assert_eq!(decisions(&p, "review")[1].body["binding"]["model"], SOL);
    assert_eq!(notes[1].body["review"]["round"], 2);
    assert_eq!(notes[1].body["review"]["findings"][0]["seq"], 8);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn only_a_change_to_the_current_binding_invalidates_corroborated_effort() {
    for (change, available) in [
        ("idle", true),
        ("prior", true),
        ("proposed", true),
        ("released", false),
        ("missing", false),
    ] {
        let (p, unit, ctx, m) = setup_route(14, false, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        let mut current = effort(39, "high");
        current.body["binding"]["number"] = json!(2);
        let prior =
            json!({"host":"host-a","number":1,"model":ASTRA,"account":"claude-a","released":true});
        final_history(&p, json!([prior, stored(&current)])).await;
        play(&ctx, &current).await;
        let mut event = effort(40, "high");
        event.body["binding"]["number"] = json!(2);
        event.body.as_object_mut().unwrap().remove("effort");
        match change {
            "idle" => event.body["state"] = json!("idle"),
            "proposed" => event.body["binding"]["number"] = json!(3),
            "prior" => {
                event.env.sender = "bridge.host-a".into();
                event.body["host"] = json!("host-a");
                event.body["account"] = json!("claude-a");
                event.body["state"] = json!("released");
                event.body["binding"] = json!({"host":"host-a","number":1});
            }
            "released" => {
                event.body["state"] = json!("released");
                event.body["binding"] = json!({"host":"host-b","number":2});
            }
            _ => (),
        }
        play(&ctx, &event).await;
        play(&ctx, &receipt(&asks(&p)[0], 41, SOL, "clean")).await;
        assert_eq!(asks(&p).len(), 1 + usize::from(available), "{change}");
        assert!(answering.findings().is_empty());
    }
}

// The review NOTE is stored, but its acknowledgement never comes back.
pub(super) struct LostReviewAck;
#[async_trait::async_trait]
impl Notes for LostReviewAck {
    async fn send(&self, hub: &dyn Hub, seat: &Seat, note: Draft) -> anyhow::Result<u64> {
        assert_eq!(note.kind, "note.review");
        Inbox.send(hub, seat, note).await?;
        Err(hgl_ai_kit::HubError::Unreachable {
            url: "memory".into(),
            reason: "lost review acknowledgement".into(),
        }
        .into())
    }
}

#[tokio::test]
async fn a_delivered_review_survives_supersession_before_the_pool_save() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    let d = Dispatch {
        notes: Arc::new(LostReviewAck),
        ..service()
    };
    assert!(matches!(d.handle(&ctx, &m).await, Handled::Stuck(_)));
    let first = asks(&p)[0].clone();
    bridge_wrote(&p, &all(&p, "req.bridge.bind")[0]).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["review"]["reviewers"]["first"]["runtime"] = json!(["codex"]);
    })
    .await;
    play(&ctx, &changed(9)).await;
    assert_eq!(decisions(&p, "escalate").len(), 1);
    play(&ctx, &receipt(&first, 10, NEON, "clean")).await;
    revise(&p, "rules", "doc.rules.rules", |r| r["review"] = policy(19)).await;
    play(&ctx, &changed(11)).await;
    play(&ctx, &m).await;
    assert_eq!(asks(&p).len(), 2);
    assert_eq!(decisions(&p, "review")[1].body["binding"]["model"], CARBON);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_lost_review_ack_still_bounds_the_history_its_answer_needs() {
    let (p, unit, ctx, mut m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    upgrade(&p, 20);
    inject(&p, &mut m);
    let d = Dispatch {
        notes: Arc::new(LostReviewAck),
        ..service()
    };
    assert!(matches!(d.handle(&ctx, &m).await, Handled::Stuck(_)));
    let row = row::saved(&ctx).await;
    let order = &row["routing"]["review"];
    assert_eq!(order["sent"], false);
    // The cutoff falls between the request and its answer. EVT still holds
    // that window, and has lost everything before the request.
    let mut cutoff = changed(0);
    cutoff.env.id = "cutoff".into();
    inject(&p, &mut cutoff);
    let mut answer = receipt(&asks(&p)[0], 41, NEON, "clean");
    inject(&p, &mut answer);
    let ctx = expire(&ctx, 1..m.place.seq);
    let d = originals::revoke("bridge.host-b", cutoff.place.seq);
    // The answer is the first event to reach the saved order.
    assert_eq!(d.handle(&ctx, &answer).await, Handled::Done);
    assert!(originals::unproved(&p).is_empty());
    assert_eq!(asks(&p).len(), 2);
    assert_eq!(decisions(&p, "review")[1].body["binding"]["model"], CARBON);
    assert!(answering.findings().is_empty());
}
