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

/// Take the effort out of what those rules ask of a reviewer.
fn any_effort(rules: &mut Value) {
    for path in rules["review"]["rule"][0]["path"].as_array_mut().unwrap() {
        let reviewer = path["stage"][0]["reviewer"].as_object_mut().unwrap();
        reviewer.remove("effort").unwrap();
    }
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
        assert_eq!(done, Handled::Done, "{case}");
        assert_eq!(
            crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap().on,
            "fault",
            "{case}"
        );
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
        // This bridge writes nothing, so no review goes out and the task holds as a fault.
        let done = service().handle(&ctx, &m).await;
        assert_eq!(done, Handled::Done);
        assert_eq!(
            crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap().on,
            "fault"
        );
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
            revise(&p, "rules", "doc.rules.rules", any_effort).await;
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

/// Do this while the bridge takes and writes every bind that it asks for.
async fn served<T>(p: &Player, work: impl Future<Output = T>) -> T {
    // Counted before the work begins, which can ask at once.
    let mut n = all(p, "req.bridge.bind").len();
    let bridge = async {
        loop {
            p.hub.until(|_| all(p, "req.bridge.bind").len() > n).await;
            let request = all(p, "req.bridge.bind").remove(n);
            let seat: Seat = serde_json::from_value(request.body["worker"].clone()).unwrap();
            let key = format!("doc.bridge.seat.{}", seat.key().unwrap());
            let bridge = p.connect("bridge.host-b");
            if bridge.doc_get(&key).await.unwrap().is_some() {
                let mut binding = request.body.clone();
                binding.as_object_mut().unwrap().remove("worker");
                rebind(p, &key, binding).await;
            } else {
                bridge_wrote(p, &request).await;
            }
            let reply = Reply::done().body(&request.env.id);
            bridge.answer(&request, reply).await.unwrap();
            n += 1;
        }
    };
    tokio::select! {
        done = work => done,
        () = bridge => unreachable!(),
    }
}

async fn rebind(p: &Player, key: &str, binding: Value) {
    revise(p, "bridge.host-b", key, |d| {
        d["bindings"].as_array_mut().unwrap().push(binding);
    })
    .await;
}

/// The second binding of a reviewer, at another effort.
fn medium() -> Value {
    let mut event = seat_says(39, Some("medium"));
    event.body["binding"]["number"] = json!(2);
    stored(&event)
}

/// Make the coordinator's record what a version before `needs_effort` saved.
async fn as_saved_before(p: &Player) {
    fn strip(value: &mut Value) -> usize {
        match value {
            Value::Object(o) => {
                let own = usize::from(o.remove("needs_effort").is_some());
                own + o.values_mut().map(strip).sum::<usize>()
            }
            Value::Array(a) => a.iter_mut().map(strip).sum(),
            _ => 0,
        }
    }
    let mut found = 0;
    row::edit_pool(p, |d| found = strip(d)).await;
    assert!(found > 0);
}

/// What a cut order is taken up with.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Saved {
    Now,
    /// By a version before `needs_effort`.
    Before,
    /// And the rules ask for no effort since.
    BeforeOtherRules,
    /// And the hub no longer has the rules that it was picked by.
    BeforeRulesGone,
}

impl Saved {
    const ALL: [Self; 4] = [
        Self::Now,
        Self::Before,
        Self::BeforeOtherRules,
        Self::BeforeRulesGone,
    ];

    fn same_rules(self) -> bool {
        matches!(self, Self::Now | Self::Before)
    }

    async fn set(self, p: &Player) {
        const RULES: &str = "doc.rules.rules";
        if self != Self::Now {
            as_saved_before(p).await;
        }
        let rules = p.connect("rules");
        let old = rules.doc_get(RULES).await.unwrap().unwrap();
        match self {
            Self::Now | Self::Before => return,
            Self::BeforeOtherRules => revise(p, "rules", RULES, any_effort).await,
            Self::BeforeRulesGone => {
                let mut value = old.value;
                any_effort(&mut value);
                rules.doc_delete(RULES, old.revision).await.unwrap();
                rules.doc_create(RULES, value).await.unwrap();
            }
        }
        let kept = rules.doc_get_at(RULES, old.revision).await.unwrap();
        assert_eq!(kept.is_some(), self == Self::BeforeOtherRules);
    }
}

/// The review of a landed change is cut between its decision and its note, and
/// its reviewer is bound at another effort before it is taken up.
#[tokio::test]
async fn a_cut_review_of_a_landed_change_is_picked_again_once_superseded() {
    for saved in Saved::ALL {
        let (p, unit, ctx) = report::landed::setup_landed().await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["review"] = high_only();
            r["mix"][0]["models"] = json!([{"model":ASTRA,"accounts":["codex-b"],"effort":"high"}]);
        })
        .await;
        drop(p.answer_requests(&unit).await);
        let cut = Dispatch {
            notes: Arc::new(crate::step::CutNote(false)),
            ..service()
        };
        let ask = report::landed::wanted("rel-1", |_| ());
        let _ = served(&p, cut.request(&ctx, &ask)).await;
        assert_eq!(decisions(&p, "review").len(), 1, "{saved:?}");
        assert!(asks(&p).is_empty(), "{saved:?}");
        saved.set(&p).await;
        let key = format!("doc.bridge.seat.worker.review.demo.{}", report::landed::U);
        rebind(&p, &key, medium()).await;

        let mut last = String::new();
        for id in ["rel-1", "rel-2"] {
            let ask = report::landed::wanted(id, |_| ());
            let reply = served(&p, service().request(&ctx, &ask)).await;
            if reply.state == hgl_ai_kit::State::Accepted {
                last = reply.value.unwrap()["id"].as_str().unwrap().into();
            }
        }
        let notes = asks(&p);
        assert_eq!(notes.len(), 1, "{saved:?}");
        let step = notes[0].env.about.as_ref().unwrap().step.as_ref();
        assert_eq!(step, Some(&last), "{saved:?}");
        let binding = &decisions(&p, "review").pop().unwrap().body["binding"];
        // Rules that ask for no effort take the reviewer as it is bound now.
        let (number, effort) = if saved.same_rules() {
            (3, "high")
        } else {
            (2, "medium")
        };
        assert_eq!(binding["number"], number, "{saved:?}");
        assert_eq!(binding["effort"], effort, "{saved:?}");
    }
}

/// The operator's repeat is cut before its note, and its reviewer is bound at
/// another effort before it is taken up.
#[tokio::test]
async fn a_cut_repeat_sends_nothing_to_a_superseded_binding() {
    let once = HostFile::new("effort-again");
    once.set("step_tries = 1");
    for saved in Saved::ALL {
        let (p, unit, ctx, _) = due(&[(ASTRA, Some("high"))]).await;
        upgrade(&p, 20);
        let mut m = ready(0, HEAD, Some(40));
        m.env.id = "ready-1".into();
        inject(&p, &mut m);
        served(&p, landing::give(&ctx, &m)).await;
        let first = asks(&p).remove(0);
        crate::step::over(&p, &first).await;
        let _answering = p.answer_requests(&unit).await;
        let cut = Dispatch {
            notes: Arc::new(crate::step::CutNote(false)),
            ..once.start(landing::lands())
        };
        let ask = ask_again::step("ov-1", |_| ());
        let why = crate::step::refusal(ask_again::take(&cut, &ctx, &ask).await);
        assert!(why.contains("no outcome after 1 tries"), "{why}");
        saved.set(&p).await;
        rebind(&p, SEAT, medium()).await;
        let why = crate::step::refusal(ask_again::take(&landing::lands(), &ctx, &ask).await);
        assert!(why.contains("no longer bound at the effort"), "{why}");
        assert_eq!(asks(&p).len(), 1, "{saved:?}");
    }
}

/// The start of a reviewer whose wait is over is cut before its note, and it is bound
/// at another effort before that is taken up. Nothing else starts it, so each stop
/// after the refusal leaves the controller to be told.
#[tokio::test]
async fn a_refused_start_of_a_reviewer_is_told_once_after_any_stop() {
    let mut stopped = 0;
    for after in 0..8 {
        let (p, unit, ctx) = report::landed::setup_landed().await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["review"] = high_only();
            r["mix"][0]["models"] = json!([{"model":ASTRA,"accounts":["codex-b"],"effort":"high"}]);
        })
        .await;
        drop(p.answer_requests(&unit).await);
        let ask = report::landed::wanted("rel-1", |_| ());
        served(&p, service().request(&ctx, &ask)).await;
        let first = asks(&p).remove(0);
        crate::step::over(&p, &first).await;
        let _answering = p.answer_requests(&unit).await;
        let mut said = event("roles/evt.roles.blocked.v1.examples/ok/waits-for", 0);
        said.env.id = "waits-1".into();
        said.env.about = first.env.about.clone();
        said.env.seat_parts = Some(first.env.recipient().unwrap().into());
        said.body["waits_for"] = json!([{"issue":{"repo":"demo","issue":41}}]);
        inject(&p, &mut said);
        play(&ctx, &said).await;
        let mut landed = closing::landed(0, Some(41), None);
        landed.env.id = "landed-41".into();
        inject(&p, &mut landed);
        let cut = Dispatch {
            notes: Arc::new(crate::step::CutNote(false)),
            ..service()
        };
        let outcome = cut.handle(&ctx, &landed).await;
        assert!(matches!(outcome, Handled::Stuck(_)), "{outcome:?}");
        let key = format!("doc.bridge.seat.worker.review.demo.{}", report::landed::U);
        rebind(&p, &key, medium()).await;
        p.hub.cut(POOL, after);
        let outcome = service().handle(&ctx, &landed).await;
        stopped += usize::from(outcome != Handled::Done);
        for _ in 0..2 {
            // A cut that no write came to is met by a later one.
            if service().handle(&ctx, &landed).await != Handled::Done {
                play(&ctx, &landed).await;
            }
        }
        let mut told = decisions(&p, "escalate");
        told.retain(|m| m.body["rule"] == "worker-blocked");
        assert_eq!(told.len(), 1, "{after}");
        let why = told[0].body["reason"].as_str().unwrap();
        assert!(why.contains("no longer bound at the effort"), "{why}");
        assert_eq!(asks(&p).len(), 1, "{after}");
        assert_eq!(all(&p, "note.escalate").len(), 1, "{after}");
    }
    assert!(stopped > 2, "{stopped}");
}

/// The key and the seat name this task, and the document's own issue another.
#[tokio::test]
async fn a_document_that_names_another_task_is_waited_for() {
    let (p, unit, ctx, m) = due(&[(ASTRA, Some("high"))]).await;
    let bound = seat_says(6, Some("high"));
    let doc = json!({"seat":bound.body["seat"],"repo":"demo","issue":13,
        "bindings":[stored(&bound)]});
    let bridge = p.connect("bridge.host-b");
    bridge.doc_create(SEAT, doc).await.unwrap();
    let _answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    assert!(asks(&p).is_empty());
    assert!(decisions(&p, "review").is_empty());
    revise(&p, "bridge.host-b", SEAT, |d| d["issue"] = json!(12)).await;
    p.clock.advance(chrono::Duration::seconds(300));
    let due = crate::binds_due(&p, &ctx, 1).await.remove(0);
    play(&ctx, &due).await;
    assert_eq!(asks(&p).len(), 1);
    assert_eq!(decisions(&p, "review").len(), 1);
    assert!(all(&p, "req.bridge.bind").is_empty());
}
