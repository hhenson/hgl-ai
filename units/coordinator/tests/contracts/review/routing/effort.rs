//! An effort that a stage needs, from the mix offer to the reviewer's receipt
//! (#6188).
use super::*;

const SEAT: &str = "doc.bridge.seat.worker.review.demo.12";

/// The shape of the rules that `examples/v3-core` has for Core.
fn high_only() -> Value {
    let path = |id: &str, model: &str| {
        json!({"id":id,"stage":[{"id":"review",
            "reviewer":{"model":[model],"effort":["high","xhigh"]},
            "proof":["bridge"],"main":"current","seat_not_in":["contributors"],
            "family_not_in":["authors","signers"],"after_findings":true}]})
    };
    json!({"rule":[{"id":"core","when":{"repo":["demo"]},"path":[
        path("astra-high", "gpt-*-astra"), path("carbon-high", "gemini-*-carbon*")]}]})
}

/// A change that is due for its one review, with these offers for it.
async fn due(offers: &[(&str, Option<&str>)]) -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    let offers: Vec<_> = offers
        .iter()
        .map(|(model, effort)| {
            let mut offer = json!({"model":model,"accounts":["codex-b"]});
            if let Some(effort) = effort {
                offer["effort"] = json!(effort);
            }
            offer
        })
        .collect();
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["review"] = high_only();
        r["mix"][0]["models"] = json!(offers);
    })
    .await;
    // The hub knows that a bridge answers. Each test answers for it.
    drop(p.answer_requests(&unit).await);
    (p, unit, ctx, m)
}

/// Handle the event while the bridge says that its bind is done. What it has
/// on record is the request as `wrote` leaves it, or nothing.
async fn bound_as(
    p: &Player,
    ctx: &Ctx,
    m: &Message,
    wrote: impl Fn(&mut Value) -> bool,
) -> Handled {
    bound_by(&service(), p, ctx, m, wrote).await
}

async fn bound_by(
    d: &Dispatch,
    p: &Player,
    ctx: &Ctx,
    m: &Message,
    wrote: impl Fn(&mut Value) -> bool,
) -> Handled {
    let handled = d.handle(ctx, m);
    tokio::pin!(handled);
    // One that asks for no bind ends here, and leaves no wait for it.
    tokio::select! {
        done = &mut handled => return done,
        () = p.hub.until(|_| !all(p, "req.bridge.bind").is_empty()) => (),
    }
    let request = all(p, "req.bridge.bind").pop().unwrap();
    let mut written = request.clone();
    if wrote(&mut written.body) {
        bridge_wrote(p, &written).await;
    }
    let reply = Reply::done().body(&request.env.id);
    let bridge = p.connect("bridge.host-b");
    bridge.answer(&request, reply).await.unwrap();
    handled.await
}

fn seat_says(seq: u64, effort: Option<&str>) -> Message {
    let mut m = super::effort(seq, effort.unwrap_or_default());
    m.body["seat"]["role"] = json!("review");
    if effort.is_none() {
        m.body.as_object_mut().unwrap().remove("effort");
    }
    m
}

#[tokio::test]
async fn a_fresh_reviewer_at_the_needed_effort_completes_the_review() {
    for (offers, model) in [
        (
            vec![
                (ASTRA, Some("medium")),
                (ASTRA, Some("high")),
                (CARBON, Some("high")),
            ],
            ASTRA,
        ),
        // Astra is not offered at that effort, so the other path is taken.
        (vec![(ASTRA, None), (CARBON, Some("high"))], CARBON),
    ] {
        let (mut p, unit, ctx, m) = due(&offers).await;
        assert_eq!(bound_as(&p, &ctx, &m, |_| true).await, Handled::Done);
        let binds = all(&p, "req.bridge.bind");
        assert_eq!(binds.len(), 1, "{model} {:?}", decisions(&p, "escalate"));
        assert_eq!(binds[0].body["model"], model);
        assert_eq!(binds[0].body["effort"], "high");
        let reviews = decisions(&p, "review");
        assert_eq!(reviews.len(), 1, "{model}");
        assert_eq!(reviews[0].body["binding"]["effort"], "high");
        assert_eq!(asks(&p).len(), 1, "{model}");

        // The clean review is followed by a request to the lander.
        let answering = p.answer_requests(&unit).await;
        let mut bound = seat_says(40, Some("high"));
        bound.body["model"] = json!(model);
        bound.body["binding"]["model"] = json!(model);
        play(&ctx, &bound).await;
        play(&ctx, &receipt(&asks(&p)[0], 41, model, "clean")).await;
        play(&ctx, &changed(42)).await;
        assert_eq!(asks(&p).len(), 1, "{model}");
        assert!(decisions(&p, "escalate").is_empty(), "{model}");
        assert_eq!(all(&p, "req.bridge.bind").len(), 1, "{model}");
        assert_eq!(all(&p, "req.lander.land").len(), 1, "{model}");
        assert!(answering.findings().is_empty());
        drop(answering);
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn offers_without_the_needed_effort_bind_nobody() {
    let (p, _, ctx, m) = due(&[(ASTRA, Some("medium")), (CARBON, None)]).await;
    play(&ctx, &m).await;
    assert!(all(&p, "req.bridge.bind").is_empty());
    assert!(asks(&p).is_empty());
    assert_eq!(decisions(&p, "escalate").len(), 1);
}

#[tokio::test]
async fn no_review_goes_out_before_the_bridge_has_the_effort_on_record() {
    for case in ["other", "missing", "unwritten"] {
        let (p, _, ctx, m) = due(&[(ASTRA, Some("high"))]).await;
        let done = bound_as(&p, &ctx, &m, |body| {
            match case {
                "other" => body["effort"] = json!("medium"),
                "missing" => drop(body.as_object_mut().unwrap().remove("effort")),
                _ => return false,
            }
            true
        })
        .await;
        assert!(matches!(done, Handled::Stuck(_)), "{case} {done:?}");
        assert!(asks(&p).is_empty(), "{case}");
        assert!(decisions(&p, "review").is_empty(), "{case}");
        if case == "unwritten" {
            // The write shows later. The same bind serves, and none is added.
            bridge_wrote(&p, &all(&p, "req.bridge.bind")[0]).await;
            play(&ctx, &m).await;
            assert_eq!(asks(&p).len(), 1);
            assert_eq!(all(&p, "req.bridge.bind").len(), 1);
        }
    }
}

#[tokio::test]
async fn the_seat_event_can_confirm_or_contradict_the_bound_effort() {
    for (said, stands) in [
        // The bridge's document alone holds until the event is here.
        (None, true),
        (Some(Some("high")), true),
        (Some(Some("medium")), false),
        (Some(None), false),
    ] {
        let (p, _, ctx, m) = due(&[(ASTRA, Some("high"))]).await;
        assert_eq!(bound_as(&p, &ctx, &m, |_| true).await, Handled::Done);
        if let Some(effort) = said {
            play(&ctx, &seat_says(40, effort)).await;
        }
        play(&ctx, &changed(41)).await;
        assert_eq!(asks(&p).len(), 1, "{said:?}");
        let escalated = decisions(&p, "escalate").len();
        assert_eq!(escalated, usize::from(!stands), "{said:?}");
        assert_eq!(all(&p, "req.bridge.bind").len(), 1, "{said:?}");
    }
}

#[tokio::test]
async fn a_reviewer_bound_without_the_effort_gets_a_new_binding() {
    // An event that states the effort does not put it in the document, by which
    // a turn is started.
    for said in [false, true] {
        let (p, unit, ctx, m) = due(&[(ASTRA, Some("high"))]).await;
        let bound = seat_says(6, Some("high"));
        let seat = &bound.body["seat"];
        p.connect("bridge.host-b")
            .doc_create(
                SEAT,
                json!({"seat":seat,"repo":"demo","issue":12,
                    "bindings":[bound.body["binding"]]}),
            )
            .await
            .unwrap();
        if said {
            play(&ctx, &bound).await;
        }
        let _answering = p.answer_requests(&unit).await;
        // This bridge writes nothing, so no review goes out.
        let done = service().handle(&ctx, &m).await;
        assert!(matches!(done, Handled::Stuck(_)), "{done:?}");
        let binds = all(&p, "req.bridge.bind");
        assert_eq!(binds[0].body["number"], 2, "{said}");
        assert_eq!(binds[0].body["account"], "codex-b");
        assert_eq!(binds[0].body["effort"], "high");
        assert!(asks(&p).is_empty());
    }
}

#[tokio::test]
async fn a_receipt_counts_only_at_the_effort_that_its_binding_had() {
    for (needed, said, receipt_says, counts) in [
        (true, Some("high"), "high", true),
        // Also where the stage takes either.
        (true, Some("high"), "xhigh", false),
        (true, Some("medium"), "high", false),
        (true, None, "high", false),
        // A stage that needs no effort works without one.
        (false, Some("medium"), "high", true),
    ] {
        let case = format!("{needed} {said:?} {receipt_says}");
        let (p, unit, ctx, m) = due(&[(ASTRA, Some("high"))]).await;
        if !needed {
            revise(&p, "rules", "doc.rules.rules", |r| {
                for path in r["review"]["rule"][0]["path"].as_array_mut().unwrap() {
                    let reviewer = path["stage"][0]["reviewer"].as_object_mut().unwrap();
                    reviewer.remove("effort");
                }
            })
            .await;
        }
        assert_eq!(bound_as(&p, &ctx, &m, |_| true).await, Handled::Done);
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &seat_says(40, said)).await;
        let mut reply = receipt(&asks(&p)[0], 41, ASTRA, "clean");
        reply.body["receipt_effort"] = json!(receipt_says);
        play(&ctx, &reply).await;
        let landings = all(&p, "req.lander.land").len();
        assert_eq!(landings, usize::from(counts), "{case}");
        assert!(answering.findings().is_empty(), "{case}");
    }
}

#[tokio::test]
async fn what_was_said_of_an_earlier_binding_still_bars_its_receipt() {
    for contradicted in [false, true] {
        let (p, unit, ctx, m) = due(&[(ASTRA, Some("high"))]).await;
        assert_eq!(bound_as(&p, &ctx, &m, |_| true).await, Handled::Done);
        let answering = p.answer_requests(&unit).await;
        // The reviewer is bound anew before the event of its first binding.
        let mut next = seat_says(39, Some("high"));
        next.body["binding"]["number"] = json!(2);
        revise(&p, "bridge.host-b", SEAT, |d| {
            d["bindings"].as_array_mut().unwrap().push(stored(&next));
        })
        .await;
        play(&ctx, &next).await;
        if contradicted {
            play(&ctx, &seat_says(40, Some("medium"))).await;
        }
        let first = receipt(&asks(&p)[0], 41, ASTRA, "clean");
        play(&ctx, &first).await;
        let landings = all(&p, "req.lander.land").len();
        assert_eq!(landings, usize::from(!contradicted), "{contradicted}");
        assert!(answering.findings().is_empty());
    }
}

/// Another binding follows the one that was asked for, before its note is out:
/// at once, or after a cut that left the decision alone.
#[tokio::test]
async fn a_superseded_binding_gets_no_note_and_the_next_pick_does() {
    for cut in [false, true] {
        let (p, _, ctx, m) = due(&[(ASTRA, Some("high"))]).await;
        let mut medium = seat_says(39, Some("medium"));
        medium.body["binding"]["number"] = json!(2);
        let rebind = || {
            revise(&p, "bridge.host-b", SEAT, |d| {
                d["bindings"].as_array_mut().unwrap().push(stored(&medium));
            })
        };
        if cut {
            let inner = Dispatch {
                notes: Arc::new(CutDelivery),
                ..service()
            };
            let done = bound_by(&inner, &p, &ctx, &m, |_| true).await;
            assert!(matches!(done, Handled::Stuck(_)), "{done:?}");
            assert_eq!(decisions(&p, "review").len(), 1);
            rebind().await;
        }
        let bridge = async {
            for n in 1 + usize::from(cut)..=2 {
                p.hub.until(|_| all(&p, "req.bridge.bind").len() >= n).await;
                let request = all(&p, "req.bridge.bind").remove(n - 1);
                if n == 1 {
                    bridge_wrote(&p, &request).await;
                    rebind().await;
                } else {
                    let mut binding = request.body.clone();
                    binding.as_object_mut().unwrap().remove("worker");
                    revise(&p, "bridge.host-b", SEAT, |d| {
                        d["bindings"].as_array_mut().unwrap().push(binding);
                    })
                    .await;
                }
                let reply = Reply::done().body(&request.env.id);
                let bridge = p.connect("bridge.host-b");
                bridge.answer(&request, reply).await.unwrap();
            }
            std::future::pending::<()>().await;
        };
        let d = service();
        let done = tokio::select! {
            done = d.handle(&ctx, &m) => done,
            () = bridge => unreachable!(),
        };
        assert_eq!(done, Handled::Done, "{cut}");
        let binds = all(&p, "req.bridge.bind");
        assert_eq!(binds.len(), 2, "{cut}");
        assert_eq!(binds[1].body["number"], 3, "{cut}");
        assert_eq!(binds[1].body["effort"], "high", "{cut}");
        let reviews = decisions(&p, "review");
        assert_eq!(reviews.len(), 2, "{cut}");
        assert_eq!(reviews[1].body["supersedes"], reviews[0].env.id, "{cut}");
        let notes = asks(&p);
        assert_eq!(notes.len(), 1, "{cut}");
        let step = notes[0].env.about.as_ref().unwrap().step.as_ref();
        assert_eq!(step, Some(&reviews[1].env.id), "{cut}");
    }
}
