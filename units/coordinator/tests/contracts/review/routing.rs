//! Replay over the real service handler and kit seat addresses.
use super::*;
use hgl_ai_kit::Seat;

const MAIN: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9011223344";
const NEON: &str = "gemini-4-neon";
const SOL: &str = "gpt-6.2-sol";
const CARBON: &str = "gemini-4-carbon";
const ASTRA: &str = "gpt-6.3-astra";

fn policy(day: u8) -> Value {
    example(&format!(
        "rules/doc.rules.v2.examples/ok/review-2026-12-{day}.json"
    ))["review"]
        .clone()
}
fn status(seq: u64, main: &str) -> Message {
    let mut m = event("lander/evt.lander.status.v1.examples/ok/ready", seq);
    let a = m.env.about.as_mut().unwrap();
    a.repo = Some("demo".into());
    a.pr = Some(40);
    a.head = Some(HEAD.into());
    m.body["repo"] = json!("demo");
    m.body["pr"] = json!(40);
    m.body["head"] = json!(HEAD);
    m.body["main"] = json!(main);
    m
}
#[tokio::test]
async fn a_lander_minimum_raises_the_candidate_after_the_landing_ask() {
    let mut wrote = writer(3);
    wrote.body["family"] = json!("gpt");
    let (p, unit, ctx) = setup_unopened(14, true, Some(MAIN), Some(wrote)).await;
    labels(&p, &ctx, 5, "demo", 12, "ordinary").await;
    let _answering = p.answer_requests(&unit).await;
    play(&ctx, &pr(6, "opened-with-files", HEAD, Some(12))).await;
    play(&ctx, &pr(7, "read", HEAD, Some(12))).await;
    play(&ctx, &ready(8, HEAD, Some(40))).await;
    assert_eq!(one(&ctx).await.choice.unwrap().assessment.tier, 2);
    assert_eq!(decisions(&p, "land").len(), 1);
    assert!(asks(&p).is_empty());
    let waits = hgl_ai_kit::wait::list(ctx.hub.as_ref(), "coordinator", 32)
        .await
        .unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].on, "landing");
    assert_eq!(
        waits[0].owed_by,
        hgl_ai_kit::wait::Debtor::Unit {
            name: "lander".into(),
            host: None,
        }
    );
    assert_eq!(waits[0].then, hgl_ai_kit::wait::Then::Retry);

    let mut raised = status(9, MAIN);
    raised.body["minimum_tier"] = json!(3);
    raised.body["outcome"] = json!("not_ready");
    play(&ctx, &raised).await;
    let reviews = asks(&p);
    assert_eq!(reviews.len(), 1, "{:?}", decisions(&p, "escalate"));
    let target = reviews[0].env.about.as_ref().unwrap();
    assert_eq!(target.pr, Some(40));
    assert_eq!(target.head.as_deref(), Some(HEAD));
    play(&ctx, &raised).await;
    assert_eq!(asks(&p).len(), 1);

    let told: Vec<_> = all(&p, "evt.coordinator.decision")
        .into_iter()
        .filter(|m| m.body["action"] == "candidate")
        .map(|m| m.body["tier"].clone())
        .collect();
    assert_eq!(told, [2, 3]);
    let assessment = one(&ctx).await.choice.unwrap().assessment;
    assert_eq!(assessment.tier, 3);
    assert!(assessment.review_receipt);
}

#[tokio::test]
async fn wait_record_names_the_reviewer_seat_while_review_is_unanswered() {
    let (p, unit, ctx, ready) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &ready).await;
    assert_eq!(asks(&p).len(), 1);
    let waits = hgl_ai_kit::wait::list(ctx.hub.as_ref(), "coordinator", 32)
        .await
        .unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].on, "review");
    assert_eq!(waits[0].then, hgl_ai_kit::wait::Then::Alarm);
    assert_eq!(
        waits[0].owed_by,
        hgl_ai_kit::wait::Debtor::Seat(asks(&p)[0].env.recipient().unwrap())
    );
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn staffed_task_state_wait_keeps_since_and_increments_tries_across_wait_again() {
    use futures::FutureExt;
    use hgl_ai_kit::wait::Then;

    let (mut p, unit, ctx, ready) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["review"]["rule"][0]["when"]["labels"] = json!(["ready"]);
    })
    .await;
    // A newer label event arrives while state's task document is still folded at place 1.
    let mut labelled = event("forge/evt.forge.issue.v1.examples/ok/labelled", 8);
    labelled.env.about.as_mut().unwrap().repo = Some("demo".into());
    labelled.body["number"] = json!(12);
    labelled.body["names"][2] = json!("risk:sensitive");
    play(&ctx, &labelled).await;
    play(&ctx, &ready).await;
    assert!(asks(&p).is_empty());
    let w0 = crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap();
    assert_eq!(w0.on, "state-document");
    assert_eq!(w0.then, Then::Retry);
    assert_eq!(w0.tries, 0);

    let look =
        chrono::Duration::seconds(hgl_ai_coordinator::Tuning::default().wait_look_seconds as i64);
    let wait_agains = |p: &Player| -> Vec<Message> {
        all(p, "evt.coordinator.decision")
            .into_iter()
            .filter(|m| m.body["rule"] == "wait-again")
            .collect()
    };
    let mut watch = Box::pin(hgl_ai_coordinator::watch(
        ctx.hub.clone(),
        Live::default(),
        Default::default(),
    ));
    assert!(watch.as_mut().now_or_never().is_none());

    let mut prev_until = w0.until;
    for tries in [1u32, 2u32] {
        p.clock.set(prev_until);
        tokio::select! {
            never = &mut watch => match never {},
            () = p.hub.until(|_| wait_agains(&p).len() >= tries as usize) => (),
        }
        let wakes = wait_agains(&p);
        assert_eq!(wakes.len(), tries as usize);
        play(&ctx, wakes.last().unwrap()).await;
        assert!(asks(&p).is_empty());
        let w = crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap();
        assert_eq!(w.on, "state-document");
        assert_eq!(w.then, Then::Retry);
        assert_eq!(w.since, w0.since);
        assert_eq!(w.tries, tries);
        assert_eq!(w.until, prev_until + look);
        prev_until = w.until;
        p.clock.advance(chrono::Duration::seconds(
            hgl_ai_coordinator::Tuning::default().accounts_look_seconds as i64,
        ));
        assert!(watch.as_mut().now_or_never().is_none());
    }

    // Once state catches up, the next wait-again clears `awaits` and routes the review.
    revise(&p, "state", "doc.state.task.ready", |r| {
        r["labels"] = json!(["complexity:complex", "ready", "risk:sensitive", "tooling"]);
        r["folded"] = json!({"place": labelled.place.seq, "id": labelled.env.id});
    })
    .await;
    p.clock.set(prev_until);
    tokio::select! {
        never = &mut watch => match never {},
        () = p.hub.until(|_| wait_agains(&p).len() >= 3) => (),
    }
    let wakes = wait_agains(&p);
    assert_eq!(wakes.len(), 3);
    play(&ctx, wakes.last().unwrap()).await;
    assert_eq!(asks(&p).len(), 1);
    let w = crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap();
    assert_eq!(w.on, "review");
    assert_eq!(w.then, Then::Alarm);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

fn changed(seq: u64) -> Message {
    event("rules/evt.rules.changed.v1.examples/ok/set", seq)
}
fn all(p: &Player, kind: &str) -> Vec<Message> {
    p.hub
        .stored()
        .into_iter()
        .map(|s| s.decode().unwrap())
        .filter(|m| m.env.kind == kind)
        .collect()
}
fn asks(p: &Player) -> Vec<Message> {
    all(p, "note.review")
}
// The upgrade follows every event slice 2 saw: move the hub's own EVT
// places past the test's chosen places, so the migration decision the
// next load publishes lands after them.
pub(crate) fn upgrade(p: &Player, through: u64) {
    let last = || {
        p.hub
            .stored()
            .iter()
            .filter(|s| s.place.stream == hgl_ai_kit::hub::EVENTS)
            .map(|s| s.place.seq)
            .max()
            .unwrap_or(0)
    };
    while last() <= through {
        let mut history = changed(0);
        history.env.id = format!("history-{}", last());
        inject(p, &mut history);
    }
}
// State folds every EVT stored so far, and at least `through`, into the
// task timeline. That includes the task's migration decision.
async fn caught_up(p: &Player, through: u64) {
    let last = p
        .hub
        .stored()
        .iter()
        .filter(|s| s.place.stream == hgl_ai_kit::hub::EVENTS)
        .map(|s| s.place.seq)
        .max()
        .unwrap_or(0)
        .max(through);
    let folded = json!({"id":format!("event-{last}"),"place":last});
    let key = "doc.state.timeline.demo.12";
    if p.connect("state").doc_get(key).await.unwrap().is_some() {
        revise(p, "state", key, |doc| doc["folded"] = folded).await;
    } else {
        let doc = json!({"repo":"demo","issue":12,"rows":[],"folded":folded});
        p.connect("state").doc_create(key, doc).await.unwrap();
    }
}
fn wakes(p: &Player) -> Vec<Message> {
    all(p, "evt.coordinator.decision")
        .into_iter()
        .filter(|m| m.body["rule"] == "timeline-caught-up")
        .collect()
}
// The watcher's publication for each covered wait, then its delivery.
async fn wake(p: &Player, ctx: &Ctx) {
    hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    for m in wakes(p) {
        play(ctx, &m).await;
    }
}
fn decisions(p: &Player, action: &str) -> Vec<Message> {
    all(p, "evt.coordinator.decision")
        .into_iter()
        .filter(|m| m.body["action"] == action)
        .collect()
}
async fn setup_route(day: u8, neon: bool, architect: bool) -> (Player, UnitToml, Ctx, Message) {
    setup_with_main(day, neon, architect, Some(MAIN)).await
}

async fn setup_with_main(
    day: u8,
    neon: bool,
    architect: bool,
    main: Option<&str>,
) -> (Player, UnitToml, Ctx, Message) {
    let mut w = writer(3);
    w.body["family"] = json!("gpt");
    setup_candidate(day, neon, architect, main, Some(w)).await
}

async fn setup_candidate(
    day: u8,
    neon: bool,
    architect: bool,
    main: Option<&str>,
    initial: Option<Message>,
) -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx) = setup_unopened(day, neon, main, initial).await;
    let mut opened = pr(5, "opened-with-files", HEAD, Some(12));
    if architect {
        opened.body["files"] = json!(["design/card"])
    }
    play(&ctx, &opened).await;
    play(&ctx, &pr(6, "read", HEAD, Some(12))).await;
    (p, unit, ctx, ready(7, HEAD, Some(40)))
}

/// The same candidate before anything proves which task owns its PR.
async fn setup_unopened(
    day: u8,
    neon: bool,
    main: Option<&str>,
    initial: Option<Message>,
) -> (Player, UnitToml, Ctx) {
    let (p, unit, ctx, _) = setup().await;
    revise(&p,"rules","doc.rules.rules",|r|{
        r["tasks_in_hand"]=json!(0);
        r["review"]=policy(day);
        r["models"]["model-a"]=json!({"family":"gpt"});
        // Family is independent of the model spelling. The mix may never
        // bind a family that actually wrote, even if the stage would allow it.
        for model in [SOL,NEON,CARBON,ASTRA] {
            r["models"][model]=json!({"family":"independent"});
        }
        r["models"]["gemini-writer-neon"]=json!({"family":"gpt"});
        r["seat"]=json!([
            {"name":"controller","role":"controller","account":"claude-a","model":"claude-opus-5-5"},
            {"name":"arch","role":"architect","account":"claude-a","model":"claude-opus-5-5"}]);
        let mut first=vec!["gemini-writer-neon",CARBON,SOL];
        if neon {first.push(NEON);}
        let offers=|models:Vec<&str>|models.iter().map(|m|json!({"model":m,"accounts":["codex-b"]})).collect::<Vec<_>>();
        r["mix"]=json!([
            {"role":"review","class":"complex","models":offers(first)},
            {"role":"review-final","class":"complex","models":offers(vec![ASTRA,CARBON])}
        ]);
        r["fleet"]["prefer"]=json!([{"work":"review: demo","class":"complex","models":[CARBON,NEON]}]);
    }).await;
    labels(&p, &ctx, 1, "demo", 12, "sensitive").await;
    play(&ctx, &pr(2, "unlabelled", HEAD, None)).await;
    if let Some(w) = initial {
        implementor(&p, 12).await;
        play(&ctx, &w).await;
    }
    if let Some(main) = main {
        play(&ctx, &status(4, main)).await;
    }
    (p, unit, ctx)
}

/// A task whose worker is bound and has no pull request yet. The hub's own
/// EVT places lie after those of the setup.
async fn coding() -> (Player, UnitToml, Ctx) {
    let (p, unit, ctx) = setup_unopened(19, true, None, Some(writer(3))).await;
    upgrade(&p, 20);
    (p, unit, ctx)
}

fn controller_seat(name: &str) -> Value {
    json!({"name":name,"role":"controller","account":"claude-a","model":"claude-opus-5-5"})
}

fn set_controllers(rules: &mut Value, seats: usize) {
    let list = rules["seat"].as_array_mut().unwrap();
    list.retain(|s| s["role"] != "controller");
    for n in 0..seats {
        list.push(controller_seat(&format!("controller-{n}")));
    }
}

fn change_controllers(rules: &mut Value, change: &str) {
    let list = rules["seat"].as_array_mut().unwrap();
    if change != "two" {
        list.retain(|s| s["role"] != "controller");
    }
    if change != "removed" {
        list.push(controller_seat("controller-2"));
    }
}

/// Rules under which N alone limits the tasks in hand, and a mix that offers
/// an implementor.
async fn counts(p: &Player, n: u64) {
    revise(p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(n);
        r["dispatch_hold"]["holds"] = json!([]);
        let account = r["accounts"]["claude-a"].as_object_mut().unwrap();
        account.insert("workers".into(), json!(9));
        account.remove("models");
        let offer = json!({"model":"claude-opus-5-5","accounts":["claude-a"]});
        let row = json!({"role":"impl","class":"complex","models":[offer]});
        r["mix"].as_array_mut().unwrap().push(row);
    })
    .await;
}

/// Label another issue of demo ready, in the queue.
async fn queued(p: &Player, seq: u64, issue: u64) -> Message {
    let m = event("forge/evt.forge.issue.v1.examples/ok/labelled", seq);
    let m = crate::room::label(p, &m, seq, ("demo", issue)).await;
    let ready = example("state/doc.state.task.v1.examples/ok/ready.json");
    let key = format!("doc.state.task.demo.{issue}");
    revise(p, "state", &key, |r| r["queue"] = ready["queue"].clone()).await;
    m
}

// The bridge's document for the worker that wrote the change.
async fn implementor(p: &Player, issue: u64) {
    let worker = json!({"kind":"worker","role":"impl","repo":"demo","issue":issue});
    p.connect("bridge.host-a")
        .doc_create(
            &format!("doc.bridge.seat.worker.impl.demo.{issue}"),
            json!({"seat":worker,"repo":"demo","issue":issue,"bindings":[
                {"number":1,"host":"host-a","account":"claude-a","model":"model-a"}]}),
        )
        .await
        .unwrap();
}

fn receipt(note: &Message, seq: u64, model: &str, verdict: &str) -> Message {
    let mut m = ready(seq, HEAD, Some(40));
    let seat = note.env.recipient().unwrap();
    m.env.kind = "evt.roles.receipt".into();
    m.env.v = 2;
    m.env.seat = None;
    m.env.seat_parts = Some(seat.clone().into());
    m.env.sender = "bridge.host-b".into();
    m.env.role = Some("reviewer".into());
    m.env.model = Some(model.into());
    m.env.account = Some("codex-b".into());
    m.env.about = note.env.about.clone();
    m.body = json!({"repo":"demo","pr":40,"head":m.env.about.as_ref().unwrap().head,"main":MAIN,
        "reviewer":seat,"model":model,"family":"independent","receipt_effort":"high","verdict":verdict,
        "evidence":"Check this\nline","receipt_checkout":{"request":note.place.seq,"main":MAIN,"base":"main"}});
    m
}
fn effort(seq: u64, value: &str) -> Message {
    let mut m = event("bridge/evt.bridge.seat.v1.examples/ok/bound", seq);
    m.body["seat"]["role"] = json!("review-final");
    m.body["role"] = json!("reviewer");
    m.body["runtime"] = json!("codex");
    m.body["family"] = json!("independent");
    m.body["effort"] = json!(value);
    m.body["model"] = json!(ASTRA);
    m.body["account"] = json!("codex-b");
    m.body["binding"] =
        json!({"host":"host-b","number":1,"model":ASTRA,"account":"codex-b","level":"full"});
    m
}

async fn final_history(p: &Player, bindings: Value) {
    let seat = effort(42, "high").body["seat"].clone();
    let worker: Seat = serde_json::from_value(seat.clone()).unwrap();
    let key = format!("doc.bridge.seat.{}", worker.key().unwrap());
    p.connect("bridge.host-b")
        .doc_create(
            &key,
            json!({"seat":seat,"repo":seat["repo"],"issue":seat["issue"],"bindings":bindings}),
        )
        .await
        .unwrap();
}

/// The binding of this event as the bridge's document has it. The event has the
/// effort beside it.
fn stored(event: &Message) -> Value {
    let mut binding = event.body["binding"].clone();
    binding["effort"] = event.body["effort"].clone();
    binding
}

async fn bound_astra(p: &Player) {
    final_history(p, json!([stored(&effort(42, "high"))])).await
}

// Independently assemble the #2410 inputs at the receipt boundary. Compare
// the route with the shared judge before and after the final stage.
fn agreed(
    doc: &hgl_ai_coordinator::review_policy::PolicyDoc,
    replies: &[Message],
) -> hgl_ai_coordinator::review_judge::Outcome {
    use hgl_ai_coordinator::{
        review_facts::{Carry, Change, Fact::*, MainFact, Proof, ProofFact, Receipt},
        review_judge::judge,
    };
    let author: Seat = serde_json::from_value(writer(3).body["seat"].clone()).unwrap();
    let change = Change {
        labels: None,
        repo: Known("demo".into()),
        authors: Known(vec!["gpt".into()]),
        contributors: Known(vec![author.key().unwrap()]),
        signers: Known(vec![]),
        class: Known("complex".into()),
        risk: Known("sensitive".into()),
        last_finding: Known(None),
    };
    let facts: Vec<_> = replies
        .iter()
        .map(|r| Receipt {
            seq: r.place.seq,
            seat: r.env.from_seat().unwrap().key().unwrap(),
            family: "independent".into(),
            model: r.env.model.clone().unwrap(),
            effort: Known("high".into()),
            runtime: Unknown("not recorded by receipt".into()),
            verdict: "clean".into(),
            proof: ProofFact::Proven {
                kind: Proof::Bridge,
                note: None,
            },
            main: MainFact::Current,
            carry: Carry::Exact,
        })
        .collect();
    let tuning = hgl_ai_coordinator::Tuning::default();
    judge(Ok(doc), &change, &facts, &tuning).outcome
}

#[tokio::test]
async fn dated_fixtures_route_the_judges_missing_stage_with_n_full() {
    for (day, available, first, last) in [
        (19, true, NEON, Some(CARBON)),
        (14, false, SOL, Some(ASTRA)),
        (14, true, NEON, None),
    ] {
        let (mut p, unit, ctx, m) = setup_route(day, available, true).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        play(&ctx, &m).await;
        assert_eq!(all(&p, "note.signoff").len(), 1);
        let reviews = decisions(&p, "review");
        assert_eq!(reviews.len(), 1, "{:?}", decisions(&p, "escalate"));
        assert_eq!(reviews[0].body["binding"]["model"], first);
        let note = &asks(&p)[0];
        assert_eq!(note.body["review"], json!({"round":1}));
        assert_eq!(
            note.env.about.as_ref().unwrap().step.as_ref(),
            Some(&reviews[0].env.id)
        );
        use hgl_ai_coordinator::{review_judge::Outcome, review_policy::PolicyDoc};
        let doc = PolicyDoc::read(ctx.hub.as_ref()).await.unwrap();
        let response = receipt(note, 41, first, "clean");
        play(&ctx, &response).await;
        play(&ctx, &response).await;
        if last == Some(ASTRA) {
            assert_eq!(asks(&p).len(), 1);
            bound_astra(&p).await;
            play(&ctx, &effort(43, "high")).await;
            assert_eq!(all(&p, "req.bridge.bind").len(), 1);
        }
        let mut replies = vec![response];
        if let Some(last) = last {
            let Outcome::Stage {
                rule, path, stage, ..
            } = agreed(&doc, &replies)
            else {
                panic!("missing final")
            };
            assert_eq!(stage, "final");
            let reviews = decisions(&p, "review");
            assert_eq!(reviews.len(), 2, "{:?}", decisions(&p, "escalate"));
            assert_eq!(reviews[1].body["binding"]["model"], last);
            assert!(
                reviews[1].body["reason"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("rule {rule} path {path} stage {stage}"))
            );
            let notes = asks(&p);
            assert_ne!(notes[1].env.recipient(), notes[0].env.recipient());
            assert_eq!(notes[1].body["review"], json!({"round":1}));
            replies.push(receipt(&notes[1], 53, last, "clean"));
            play(&ctx, &replies[1]).await;
        }
        let Outcome::Holds { stages, .. } = agreed(&doc, &replies) else {
            panic!("proof incomplete")
        };
        assert!(
            stages
                .iter()
                .map(|s| s.seq)
                .eq(replies.iter().map(|r| r.place.seq))
        );
        assert_eq!(asks(&p).len(), 1 + usize::from(last.is_some()));
        assert_eq!(all(&p, "note.signoff").len(), 1);
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn empty_history_takes_a_change_through_both_reviews() {
    let (p, unit, ctx, m) = setup_with_main(19, true, false, None).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    play(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
    assert_eq!(decisions(&p, "review")[1].body["binding"]["model"], CARBON);
    play(&ctx, &receipt(&asks(&p)[1], 42, CARBON, "clean")).await;
    assert_eq!(asks(&p).len(), 2);
    assert!(decisions(&p, "escalate").is_empty());
    assert!(all(&p, "evt.lander.status").is_empty());
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn receipts_from_before_a_close_count_once_the_pr_opens_again() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    play(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
    play(&ctx, &receipt(&asks(&p)[1], 42, CARBON, "clean")).await;
    let mut close = pr(50, "opened", HEAD, None);
    close.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-20T09:00:00Z"});
    for m in [
        close,
        pr(51, "opened-with-files", HEAD, Some(12)),
        pr(52, "read", HEAD, Some(12)),
        pr(53, "unlabelled", HEAD, None),
        ready(54, HEAD, Some(40)),
    ] {
        play(&ctx, &m).await;
    }
    assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 54);
    assert_eq!(asks(&p).len(), 2);
    assert!(decisions(&p, "escalate").is_empty());
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_writer_cannot_take_sol_even_if_the_model_matches_the_dated_selector() {
    for (day, issued) in [(14, false), (14, true), (19, false), (19, true)] {
        let (p, unit, ctx, m) = setup_route(day, false, false).await;
        let answering = p.answer_requests(&unit).await;
        if issued {
            play(&ctx, &m).await;
            if day == 14 {
                bound_astra(&p).await;
                play(&ctx, &effort(40, "high")).await;
            }
        }
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["models"][SOL]["family"] = json!("gpt")
        })
        .await;
        if issued {
            let mut proof = receipt(&asks(&p)[0], 41, SOL, "clean");
            proof.body["family"] = json!("gpt");
            play(&ctx, &proof).await;
        } else {
            play(&ctx, &m).await;
        }
        assert_eq!(asks(&p).len(), usize::from(issued));
        let escalation = &decisions(&p, "escalate")[0];
        assert!(
            escalation.body["reason"]
                .as_str()
                .unwrap()
                .contains("stage first")
        );
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn constrained_final_requires_consistent_effort_on_the_current_binding() {
    for case in [
        "cold", "proposed", "stale", "released", "void", "host", "account", "family", "model",
        "missing", "low", "conflict", "delayed", "rebound",
    ] {
        let (p, unit, ctx, m) = setup_route(14, false, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        let mut event = effort(40, "high");
        let mut b = stored(&event);
        match case {
            "cold" | "proposed" => (),
            "stale" => {
                let mut latest = b.clone();
                latest["number"] = json!(2);
                final_history(&p, json!([b, latest])).await;
            }
            "released" | "void" => {
                b[case] = json!(true);
                final_history(&p, json!([b])).await;
            }
            _ => bound_astra(&p).await,
        }
        match case {
            "host" => {
                event.env.sender = "bridge.host-a".into();
                event.body["host"] = json!("host-a");
                event.body["binding"]["host"] = json!("host-a");
            }
            "account" => event.body["account"] = json!("codex-a"),
            "family" => event.body["family"] = json!("gpt"),
            "model" => event.body["model"] = json!(CARBON),
            "missing" => {
                event.body.as_object_mut().unwrap().remove("effort");
            }
            "low" => event.body["effort"] = json!("low"),
            "conflict" => play(&ctx, &effort(39, "low")).await,
            _ => (),
        }
        play(&ctx, &event).await;
        if case == "delayed" {
            play(&ctx, &effort(39, "low")).await;
        }
        if case == "rebound" {
            let worker: Seat = serde_json::from_value(event.body["seat"].clone()).unwrap();
            revise(
                &p,
                "bridge.host-b",
                &format!("doc.bridge.seat.{}", worker.key().unwrap()),
                |doc| {
                    let mut next = doc["bindings"][0].clone();
                    next["number"] = json!(2);
                    doc["bindings"].as_array_mut().unwrap().push(next);
                },
            )
            .await;
        }
        if case == "proposed" {
            bound_astra(&p).await;
        }
        play(&ctx, &receipt(&asks(&p)[0], 41, SOL, "clean")).await;
        // The bridge's document alone serves, whatever is said of another binding.
        let served = matches!(case, "proposed" | "stale" | "host" | "rebound");
        assert_eq!(asks(&p).len(), 1 + usize::from(served), "{case}");
        assert_eq!(all(&p, "req.bridge.bind").len(), 1, "{case}");
        let escalated = decisions(&p, "escalate").len();
        assert_eq!(escalated, usize::from(!served), "{case}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn seat_effort_cannot_fill_in_a_missing_or_low_receipt_effort() {
    for recorded in [None, Some("low"), Some("xhigh")] {
        let (p, unit, ctx, m) = setup_route(14, false, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        final_history(&p, json!([stored(&effort(40, "xhigh"))])).await;
        play(&ctx, &effort(40, "xhigh")).await;
        play(&ctx, &receipt(&asks(&p)[0], 41, SOL, "clean")).await;
        let mut final_reply = receipt(&asks(&p)[1], 42, ASTRA, "clean");
        if let Some(value) = recorded {
            final_reply.body["receipt_effort"] = json!(value);
        } else {
            final_reply
                .body
                .as_object_mut()
                .unwrap()
                .remove("receipt_effort");
        }
        play(&ctx, &final_reply).await;
        assert_eq!(
            asks(&p).len(),
            if recorded == Some("xhigh") { 2 } else { 3 }
        );
        assert!(answering.findings().is_empty());
    }
}

// Check the controller's escalation note and optionally lose its
// acknowledgement after the NOTE write, then start afresh.
struct PlayedController {
    lose_ack: bool,
}
#[async_trait::async_trait]
impl Notes for PlayedController {
    async fn send(&self, hub: &dyn Hub, seat: &Seat, note: Draft) -> anyhow::Result<u64> {
        let escalate = note.kind == "note.escalate";
        if escalate {
            let decision = hub
                .fetch(note.about.as_ref().unwrap().step.as_ref().unwrap())
                .await?
                .unwrap();
            assert_eq!(decision.body["action"], "escalate");
            assert_eq!(decision.body["to"], "controller");
            assert_eq!(
                seat,
                &Seat::Control {
                    name: "controller".into()
                }
            );
        }
        let seq = Inbox.send(hub, seat, note).await?;
        if escalate && self.lose_ack {
            return Err(hgl_ai_kit::HubError::Unreachable {
                url: "memory".into(),
                reason: "lost controller acknowledgement".into(),
            }
            .into());
        }
        Ok(seq)
    }
}

fn played(lose_ack: bool) -> Dispatch {
    Dispatch {
        notes: Arc::new(PlayedController { lose_ack }),
        ..service()
    }
}

// A pre-#3677 coordinator, whose live service kept `note.escalate` pending.
struct HeldEscalations;
#[async_trait::async_trait]
impl Notes for HeldEscalations {
    fn escalation(&self, _body: Value) -> Option<Draft> {
        None
    }
    async fn send(&self, hub: &dyn Hub, seat: &Seat, note: Draft) -> anyhow::Result<u64> {
        Inbox.send(hub, seat, note).await
    }
}

fn pre_upgrade() -> Dispatch {
    Dispatch {
        notes: Arc::new(HeldEscalations),
        ..service()
    }
}

#[tokio::test]
async fn changing_effort_diagnostics_keep_one_escalation_until_the_stage_changes() {
    for pending in [false, true] {
        let (p, unit, ctx, m) = setup_route(14, false, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        // A binding from before the bridge kept the effort.
        final_history(&p, json!([effort(42, "high").body["binding"]])).await;
        let sol = receipt(&asks(&p)[0], 41, SOL, "clean");
        for event in [sol, effort(42, "low"), effort(43, "high")] {
            for _ in 0..2 {
                let d = if pending && event.place.seq < 43 {
                    pre_upgrade()
                } else {
                    service()
                };
                assert_eq!(d.handle(&ctx, &event).await, Handled::Done);
                assert_eq!(
                    decisions(&p, "escalate").len(),
                    1,
                    "event {}",
                    event.place.seq
                );
                assert_eq!(
                    all(&p, "note.escalate").len(),
                    usize::from(!pending || event.place.seq == 43)
                );
            }
        }
        let original = decisions(&p, "escalate")[0].clone();
        let note = &all(&p, "note.escalate")[0];
        assert_eq!(
            note.env.about.as_ref().unwrap().step.as_ref(),
            Some(&original.env.id)
        );
        assert!(note.body["text"].as_str().unwrap().contains("stage final"));
        assert!(all(&p, "note.assign").is_empty());
        assert_eq!(asks(&p).len(), 1);
        // A fresh binding with a consistent observation resolves the wait.
        let mut high = effort(44, "high");
        high.body["binding"]["number"] = json!(2);
        let worker: Seat = serde_json::from_value(high.body["seat"].clone()).unwrap();
        revise(
            &p,
            "bridge.host-b",
            &format!("doc.bridge.seat.{}", worker.key().unwrap()),
            |d| {
                d["bindings"].as_array_mut().unwrap().push(stored(&high));
            },
        )
        .await;
        play(&ctx, &high).await;
        assert_eq!(asks(&p).len(), 2);
        assert_eq!(
            decisions(&p, "review")[1].body["supersedes"],
            original.env.id
        );
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn unavailable_stage_alerts_once_then_reopens_on_rules_change() {
    let (mut p, unit, ctx, m) = setup_route(19, true, true).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["mix"][0]["models"].as_array_mut().unwrap().truncate(2)
    })
    .await;
    for event in [&m, &m, &changed(8)] {
        assert_eq!(pre_upgrade().handle(&ctx, event).await, Handled::Done);
    }
    assert!(asks(&p).is_empty());
    assert_eq!(all(&p, "note.signoff").len(), 1);
    assert_eq!(decisions(&p, "escalate").len(), 1);
    assert!(all(&p, "note.assign").is_empty());
    assert!(all(&p, "note.escalate").is_empty());
    assert!(matches!(
        played(true).handle(&ctx, &m).await,
        Handled::Stuck(_)
    ));
    play(&ctx, &m).await;
    play(&ctx, &changed(8)).await;
    let alerts = all(&p, "note.escalate");
    assert_eq!(decisions(&p, "escalate").len(), 1);
    let calls = p.hub.sent_calls();
    assert_eq!(
        calls
            .iter()
            .filter(|(_, id)| id == &alerts[0].env.id)
            .count(),
        1
    );
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].env.to.as_deref(), Some("controller"));
    let text = alerts[0].body["text"].as_str().unwrap();
    for word in ["gpt-only", "stage first", "model"] {
        assert!(text.contains(word), "{text}")
    }
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["review"]["rule"][0]["path"][0]["stage"][0]["reviewer"] = json!("carbon")
    })
    .await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &changed(9)).await;
    assert_eq!(decisions(&p, "review")[0].body["binding"]["model"], CARBON);
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["review"]["rule"][0]["path"][0]["stage"] = json!([])
    })
    .await;
    play(&ctx, &changed(10)).await;
    assert_eq!(all(&p, "note.escalate").len(), 2);
    assert!(all(&p, "note.assign").is_empty());
    assert_eq!(asks(&p).len(), 1);
    assert_eq!(all(&p, "note.signoff").len(), 1);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_pending_review_escalation_sends_once_unless_overtaken_or_ended() {
    for case in ["stands", "rules", "ended-before", "ended-after"] {
        let (mut p, unit, ctx, m) = setup_route(19, true, false).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["mix"][0]["models"].as_array_mut().unwrap().truncate(2)
        })
        .await;
        assert_eq!(pre_upgrade().handle(&ctx, &m).await, Handled::Done);
        assert_eq!(decisions(&p, "escalate").len(), 1, "{case}");
        assert!(all(&p, "note.escalate").is_empty(), "{case}");
        let answering = p.answer_requests(&unit).await;
        match case {
            "stands" => {
                // First visit after upgrade sends once; a second restart sends none.
                play(&ctx, &changed(8)).await;
                play(&ctx, &changed(8)).await;
                let said = decisions(&p, "escalate");
                let notes = all(&p, "note.escalate");
                assert_eq!((said.len(), notes.len()), (1, 1));
                assert_eq!(notes[0].env.id, format!("note-{}", said[0].env.id));
                assert_eq!(
                    notes[0].env.about.as_ref().unwrap().step.as_ref(),
                    Some(&said[0].env.id)
                );
                assert_eq!(notes[0].env.to.as_deref(), Some("controller"));
                let calls = p.hub.sent_calls();
                assert_eq!(
                    calls
                        .iter()
                        .filter(|(_, id)| id == &notes[0].env.id)
                        .count(),
                    1
                );
            }
            "rules" => {
                revise(&p, "rules", "doc.rules.rules", |r| {
                    r["review"]["rule"][0]["path"][0]["stage"][0]["reviewer"] = json!("carbon")
                })
                .await;
                play(&ctx, &changed(8)).await;
                assert_eq!(asks(&p).len(), 1);
                assert!(all(&p, "note.escalate").is_empty());
            }
            "ended-before" => {
                assert_eq!(
                    pre_upgrade().handle(&ctx, &landing::landed(8)).await,
                    Handled::Done
                );
                play(&ctx, &changed(9)).await;
                assert!(all(&p, "note.escalate").is_empty());
            }
            _ => {
                play(&ctx, &landing::landed(8)).await;
                play(&ctx, &changed(9)).await;
                assert!(all(&p, "note.escalate").is_empty());
            }
        }
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
    for seats in [0usize, 2] {
        let (mut p, unit, ctx, m) = setup_route(19, true, false).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["mix"][0]["models"].as_array_mut().unwrap().truncate(2);
            set_controllers(r, seats);
        })
        .await;
        play(&ctx, &m).await;
        let said = decisions(&p, "escalate");
        assert_eq!(said.len(), 1, "seats {seats}");
        assert_eq!(said[0].body["to"], Value::Null, "seats {seats}");
        assert_eq!(said[0].body["state"], "not-acted", "seats {seats}");
        assert!(all(&p, "note.escalate").is_empty(), "seats {seats}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// No new task waits, so only the sign-in itself can bring the review.
#[tokio::test]
async fn a_review_waits_for_a_login_that_is_signed_out_and_goes_out_at_the_sign_in() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &read_login(6, "host-b", "codex-b", false)).await;
    play(&ctx, &m).await;
    assert!(asks(&p).is_empty());
    assert!(all(&p, "req.bridge.bind").is_empty());
    let back = read_login(8, "host-b", "codex-b", true);
    play(&ctx, &back).await;
    play(&ctx, &back).await;
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

/// The coordinator has the sign-in before usage does. Usage then holds figures
/// that are too old for a guard, a limit that is over, or nothing yet.
#[tokio::test]
async fn a_review_goes_out_once_usage_has_the_reading_of_the_sign_in() {
    const KEY: &str = "doc.usage.account.codex.00000000abcd";
    for before in ["stale", "spent", "absent"] {
        let (mut p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        let usage = p.connect("usage");
        let now = ctx.hub.clock().now();
        let mut doc = Value::Null;
        for key in ctx.hub.doc_keys("doc.usage.account.").await.unwrap() {
            let d = usage.doc_get(&key).await.unwrap().unwrap();
            if d.value["login"] == "codex-b" {
                doc = d.value;
                usage.doc_delete(&key, d.revision).await.unwrap();
            }
        }
        doc["account"] = json!("00000000abcd");
        let record = |place: u64, read: hgl_ai_kit::Time| {
            let mut doc = doc.clone();
            doc["place"] = json!(place);
            for field in ["observed_at", "collected_at"] {
                doc[field] = json!(hgl_ai_kit::clock::utc_stamp(read));
            }
            doc
        };
        match before {
            "stale" => {
                let guard = |model: &str| {
                    json!({"runtime":"codex","profile":"codex-b","model":model,
                        "account":"00000000abcd","max_age_s":1800,
                        "limits":[{"scope":"all","window":"week"}]})
                };
                revise(&p, "rules", "doc.rules.rules", |r| {
                    r["usage_dispatch"] = json!({"guards":{"sol":guard(SOL),
                        "neon":guard(NEON),"carbon":guard(CARBON),"astra":guard(ASTRA)},
                        "reservations":[]});
                })
                .await;
                let old = record(5, now - chrono::Duration::hours(1));
                usage.doc_create(KEY, old).await.unwrap();
            }
            "spent" => {
                let mut old = record(5, now);
                old["limit_reached"] = json!("primary");
                usage.doc_create(KEY, old).await.unwrap();
            }
            _ => (),
        }
        let mut back = read_login(8, "host-b", "codex-b", true);
        back.body["runtime"] = json!("codex");
        back.body["account"] = json!("00000000abcd");
        play(&ctx, &read_login(6, "host-b", "codex-b", false)).await;
        play(&ctx, &m).await;
        // The login alone holds it back, and not the rules.
        let held = decisions(&p, "escalate").remove(0);
        let why = held.body["reason"].as_str().unwrap();
        assert!(why.contains("codex-b: signed-out"), "{before}: {why}");
        play(&ctx, &back).await;
        assert!(asks(&p).is_empty(), "{before}");
        let resets = |p: &Player| {
            let mut sent = decisions(p, "again");
            sent.retain(|m| m.body["rule"] == "allowance-reset");
            sent
        };
        // Usage is still behind, so there is nothing to wake for.
        hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
        assert!(resets(&p).is_empty(), "{before}");

        let watch = tokio::spawn(hgl_ai_coordinator::watch(
            ctx.hub.clone(),
            Default::default(),
            Default::default(),
        ));
        let new = record(8, now);
        match usage.doc_get(KEY).await.unwrap() {
            Some(d) => usage.doc_update(KEY, new, d.revision).await.unwrap(),
            None => usage.doc_create(KEY, new).await.unwrap(),
        };
        p.hub.until(|_| !resets(&p).is_empty()).await;
        watch.abort();
        let mut wake = resets(&p).remove(0);
        wake.place.seq = 9;
        play(&ctx, &wake).await;
        play(&ctx, &wake).await;
        assert_eq!(asks(&p).len(), 1, "{before}");
        // It wakes once.
        for _ in 0..2 {
            hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
        }
        assert_eq!(resets(&p).len(), 1, "{before}");
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_revision_retires_a_pending_final_and_uses_the_new_policy() {
    let (p, unit, ctx, m) = setup_route(19, false, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    play(&ctx, &receipt(&asks(&p)[0], 41, SOL, "clean")).await;
    let obsolete = asks(&p)[1].clone();
    let mut next = effort(42, "high");
    next.body["binding"]["number"] = json!(2);
    let mut carbon = next.body["binding"].clone();
    carbon["number"] = json!(1);
    carbon["model"] = json!(CARBON);
    final_history(&p, json!([carbon, stored(&next)])).await;
    revise(&p, "rules", "doc.rules.rules", |r| r["review"] = policy(14)).await;
    play(&ctx, &next).await;
    play(&ctx, &changed(43)).await;
    let decisions = decisions(&p, "review");
    assert_eq!(decisions.len(), 3);
    assert_eq!(decisions[2].body["binding"]["model"], ASTRA);
    assert_eq!(decisions[2].body["supersedes"], decisions[1].env.id);
    play(&ctx, &receipt(&obsolete, 44, CARBON, "clean")).await;
    play(&ctx, &changed(45)).await;
    assert_eq!(asks(&p).len(), 3);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn foreign_sender_and_unmatched_answers_cannot_advance() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    let note = asks(&p)[0].clone();
    let mut bad = receipt(&note, 8, NEON, "clean");
    bad.env.sender = "forge".into();
    assert!(matches!(
        service().handle(&ctx, &bad).await,
        Handled::Refused(_)
    ));
    bad.env.sender = "bridge.host-a".into();
    play(&ctx, &bad).await;
    let mut other = receipt(&note, 9, NEON, "clean");
    other.body["receipt_checkout"]["request"] = json!(90);
    play(&ctx, &other).await;
    let mut wrong = receipt(&note, 10, NEON, "clean");
    wrong.body["family"] = json!("gpt");
    play(&ctx, &wrong).await;
    assert_eq!(asks(&p).len(), 1);
    assert_eq!(decisions(&p, "escalate").len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn stale_proof_needs_a_fresh_request_and_a_conflicting_answer_escalates() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    let note = asks(&p)[0].clone();
    play(&ctx, &status(11, NEXT)).await;
    let stale = receipt(&note, 12, NEON, "clean");
    play(&ctx, &stale).await;
    play(&ctx, &stale).await;
    assert_eq!(asks(&p).len(), 2);
    assert_eq!(asks(&p)[1].env.recipient(), note.env.recipient());
    assert_eq!(asks(&p)[1].body["review"], note.body["review"]);
    play(&ctx, &receipt(&note, 13, NEON, "findings")).await;
    assert_eq!(asks(&p).len(), 2);
    assert_eq!(decisions(&p, "escalate").len(), 1);
    assert!(answering.findings().is_empty());
}

fn arch(seq: u64, head: &str) -> Message {
    let mut m = event("roles/evt.roles.signoff.v2.examples/ok/v3-architect", seq);
    m.env.seat = Some("arch".into());
    m.env.about.as_mut().unwrap().head = Some(head.into());
    m.body["reviewer"] = json!(Seat::Control {
        name: "arch".into()
    });
    m.body["head"] = json!(head);
    m.body["family"] = json!("claude");
    m
}
#[tokio::test]
async fn only_current_architect_signoff_counts_and_never_substitutes_for_review() {
    for current in [false, true] {
        let (p, unit, ctx, m) = setup_route(19, true, true).await;
        let answering = p.answer_requests(&unit).await;
        let mut designer = arch(8, HEAD);
        designer.env.role = Some("designer".into());
        assert!(matches!(
            service().handle(&ctx, &designer).await,
            Handled::Refused(_)
        ));
        play(&ctx, &arch(9, if current { HEAD } else { NEXT })).await;
        play(&ctx, &m).await;
        assert_eq!(asks(&p).len(), 1);
        assert_eq!(all(&p, "note.signoff").len(), usize::from(!current));
        play(&ctx, &arch(10, HEAD)).await;
        play(&ctx, &changed(11)).await;
        assert_eq!(asks(&p).len(), 1);
        assert_eq!(all(&p, "note.signoff").len(), usize::from(!current));
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn conflicting_review_proofs_do_not_reopen_an_accepted_signoff() {
    let (p, unit, ctx, m) = setup_route(19, true, true).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    play(&ctx, &arch(8, HEAD)).await;
    let note = &asks(&p)[0];
    play(&ctx, &receipt(note, 9, NEON, "findings")).await;
    play(&ctx, &receipt(note, 10, NEON, "clean")).await;
    assert_eq!(asks(&p).len(), 1);
    assert_eq!(decisions(&p, "escalate").len(), 1);
    assert_eq!(all(&p, "note.signoff").len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn service_routes_both_policies_through_the_subscriptions() {
    for (day, first, last) in [(14, SOL, ASTRA), (19, NEON, CARBON)] {
        let (p, unit, ctx, mut m) = setup_route(day, day == 19, true).await;
        let answering = p.answer_requests(&unit).await;
        let now = ctx.hub.clock().now();
        let d = service();
        let kept = d.kept.clone();
        let mut running = d
            .start(
                Service::new("coordinator", "v1", ctx.hub.clone())
                    .boot(now, None)
                    .started(now),
            )
            .await
            .unwrap();
        deliver_to_service(&p, &mut running, &mut m).await;
        let mut reply = receipt(&asks(&p)[0], 41, first, "clean");
        if day == 14 {
            bound_astra(&p).await;
            deliver_to_service(&p, &mut running, &mut effort(40, "high")).await;
        }
        deliver_to_service(&p, &mut running, &mut reply).await;
        assert_eq!(decisions(&p, "review")[1].body["binding"]["model"], last);
        let mut final_reply = receipt(&asks(&p)[1], 42, last, "clean");
        deliver_to_service(&p, &mut running, &mut final_reply).await;
        running.stop().await.unwrap();
        assert_touch_clean(&kept);
        assert_eq!(asks(&p).len(), 2);
        assert_eq!(all(&p, "note.signoff").len(), 1);
        assert!(answering.findings().is_empty());
    }
}

/// Exercise incremental `Rows::put` updates in `Waiters` on a single persistent
/// `Dispatch` across signed-out login recovery, `dispatch_hold` lifting with a
/// mixed full+held refusal (`For::Room`), and a PR-only landing.
#[tokio::test]
async fn persistent_dispatch_keeps_waiters_clean_across_logins_holds_and_landings() {
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        // `control.designer` holds 1 slot on `codex-b`, leaving 1 for task 12's review.
        // Fixture hold #1 already holds `claude-b`.
        r["accounts"]["codex-b"]["workers"] = json!(2);
        r["accounts"]["claude-b"]["workers"] = json!(2);
        r["mix"][0]["models"] = json!([
            {"model": CARBON, "accounts": ["codex-b", "claude-b"]},
            {"model": SOL, "accounts": ["codex-b", "claude-b"]}
        ]);
    })
    .await;
    let answering = p.answer_requests(&unit).await;
    let d = service();

    // 1. Sign out `codex-b` while `claude-b` is held, then deliver Ready: review is
    // refused with no `review_short`. Signing `codex-b` back in must select it via `Key::Login`.
    assert_eq!(
        d.handle(&ctx, &read_login(8, "host-b", "codex-b", false))
            .await,
        Handled::Done
    );
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    assert!(asks(&p).is_empty());
    assert_eq!(decisions(&p, "escalate").len(), 1);

    assert_eq!(
        d.handle(&ctx, &read_login(9, "host-b", "codex-b", true))
            .await,
        Handled::Done
    );
    assert_eq!(asks(&p).len(), 1);

    // 2. Open a second task: `codex-b` is full (`Cause::Full`) and `claude-b` is under
    // `dispatch_hold` (`Cause::Hold`), so it parks with `For::Room`. Lifting `dispatch_hold`
    // via narrow `evt.rules.changed` must select it via `Key::Hand`.
    labels(&p, &ctx, 10, "demo", 13, "sensitive").await;
    implementor(&p, 13).await;
    let mut ready2 = prepare_pr(&p, &ctx, 13, 41).await;
    inject(&p, &mut ready2);
    assert_eq!(d.handle(&ctx, &ready2).await, Handled::Done);
    assert_eq!(asks(&p).len(), 1);
    assert_eq!(decisions(&p, "park").last().unwrap().body["for"], "room");

    revise(&p, "rules", "doc.rules.rules", |r| {
        r["dispatch_hold"]["holds"] = json!([]);
    })
    .await;
    let mut lift = changed(0);
    lift.env.id = "lift-hold".into();
    lift.body["keys"] = json!(["dispatch_hold"]);
    inject(&p, &mut lift);
    assert_eq!(d.handle(&ctx, &lift).await, Handled::Done);
    assert_eq!(asks(&p).len(), 2);

    // 3. A PR-only landing (`issue` omitted) resolves its task via `locate()` and updates
    // `Waiters` incrementally on the same persistent `Dispatch`.
    let mut land = event("lander/evt.lander.landed.v1.examples/ok/by-owner", 0);
    land.env.id = "land-40".into();
    let about = land.env.about.as_mut().unwrap();
    about.repo = Some("demo".into());
    about.issue = None;
    about.pr = Some(40);
    about.head = Some(HEAD.into());
    land.body["merge"]["previous_main"] = json!(MAIN);
    inject(&p, &mut land);
    assert_eq!(d.handle(&ctx, &land).await, Handled::Done);
    assert!(answering.findings().is_empty());
}
async fn bridge_wrote(p: &Player, request: &Message) {
    let mut binding = request.body.clone();
    let worker = binding.as_object_mut().unwrap().remove("worker").unwrap();
    let seat: Seat = serde_json::from_value(worker.clone()).unwrap();
    let key = format!("doc.bridge.seat.{}", seat.key().unwrap());
    p.connect("bridge.host-b")
        .doc_create(&key, json!({"seat":worker,"repo":worker["repo"],"issue":worker["issue"],"bindings":[binding]}))
        .await
        .unwrap();
}

/// Deliver the writer turn and pull-request events for a task, returning its
/// Ready event separately so callers can advance time before delivery.
async fn prepare_pr(p: &Player, ctx: &Ctx, issue: u64, pull: u64) -> Message {
    prepare_pr_in(p, ctx, "demo", issue, pull).await
}

async fn prepare_pr_in(p: &Player, ctx: &Ctx, repo: &str, issue: u64, pull: u64) -> Message {
    let mut wrote = writer(0);
    wrote.body["family"] = json!("gpt");
    wrote.body["id"] = json!(format!("20261220T090000Z-w{issue}"));
    for key in ["seat", "task"] {
        wrote.body[key]["repo"] = json!(repo);
        wrote.body[key]["issue"] = json!(issue);
    }
    wrote.env.about = None;
    let mut unlabelled = pr(0, "unlabelled", HEAD, None);
    let mut opened = pr(0, "opened-with-files", HEAD, Some(issue));
    let mut main = pr(0, "read", HEAD, Some(issue));
    for m in [&mut unlabelled, &mut opened, &mut main] {
        m.env.about.as_mut().unwrap().repo = Some(repo.into());
        m.env.about.as_mut().unwrap().pr = Some(pull);
    }
    for (n, m) in [&mut wrote, &mut unlabelled, &mut opened, &mut main]
        .into_iter()
        .enumerate()
    {
        m.env.id = format!("{issue}-{n}");
        inject(p, m);
        landing::give(ctx, m).await;
    }
    let mut asks = ready(0, HEAD, Some(pull));
    asks.env.about.as_mut().unwrap().repo = Some(repo.into());
    asks.env.about.as_mut().unwrap().issue = Some(issue);
    asks.body = json!({"text": "Ready"});
    asks.env.id = format!("{issue}-4");
    asks
}

#[tokio::test]
async fn findings_wait_for_a_new_head_then_stamp_scope_and_reuse_the_worker() {
    next_round(true).await;
}

#[tokio::test]
async fn mismatched_finding_cannot_claim_a_round_on_the_next_head() {
    next_round(false).await;
}

async fn next_round(verified: bool) {
    let (p, unit, ctx, m) = setup_route(19, true, true).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    bridge_wrote(&p, &all(&p, "req.bridge.bind")[0]).await;
    let first = asks(&p)[0].clone();
    let mut finding = receipt(&first, 10, NEON, "findings");
    if !verified {
        finding.env.model = Some(SOL.into());
    }
    play(&ctx, &finding).await;
    play(&ctx, &finding).await;
    play(&ctx, &arch(11, HEAD)).await;
    assert_eq!(asks(&p).len(), 1);
    // Only a proven finding goes back to the author.
    assert_eq!(all(&p, "note.sendback").len(), usize::from(verified));
    let mut push = pr(12, "synchronized-with-files", NEXT, Some(12));
    push.body["files"] = json!(["design/card"]);
    push.body["whole"] = json!(true);
    play(&ctx, &push).await;
    play(&ctx, &pr(13, "read", NEXT, Some(12))).await;
    play(&ctx, &pr(16, "unlabelled", NEXT, None)).await;
    let mut w = writer(14);
    w.body["id"] = json!("20261220T090000Z-next");
    w.body["start_head"] = json!(HEAD);
    w.body["end_head"] = json!(NEXT);
    w.body["family"] = json!("gpt");
    play(&ctx, &w).await;
    play(&ctx, &ready(15, NEXT, Some(40))).await;
    assert_eq!(all(&p, "note.signoff").len(), 2);
    assert_eq!(all(&p, "req.bridge.bind").len(), 1);
    let notes = asks(&p);
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[1].env.recipient(), first.env.recipient());
    let stamp = &notes[1].body["review"];
    assert!(answering.findings().is_empty());
    if !verified {
        assert_eq!(*stamp, json!({"round":1}));
        return;
    }
    assert_eq!(stamp["round"], 2);
    assert_eq!(stamp["earlier"], HEAD);
    assert_eq!(stamp["earlier_scope"], json!([MAIN, null]));
    assert_eq!(stamp["findings"][0]["seq"], 10);
    assert_eq!(stamp["findings"][0]["reviewer"], finding.body["reviewer"]);
    assert_eq!(stamp["findings"][0]["text"], r"Check this\nline");
}

#[tokio::test]
async fn restart_after_each_write_recovers_one_review_and_signoff() {
    for (point, after) in [
        (POOL, 0),
        (POOL, 1),
        (POOL, 2),
        (POOL, 3),
        (POOL, 4),
        ("evt.coordinator.decision", 0),
        ("evt.coordinator.decision", 1),
        ("evt.coordinator.decision", 2),
        ("note.signoff", 0),
        ("note.review", 0),
    ] {
        let (p, unit, ctx, m) = setup_route(19, true, true).await;
        let answering = p.answer_requests(&unit).await;
        let mut dispatch = service();
        if point.starts_with("note.") {
            struct Cut(&'static str);
            #[async_trait::async_trait]
            impl Notes for Cut {
                async fn send(
                    &self,
                    hub: &dyn Hub,
                    seat: &Seat,
                    note: Draft,
                ) -> anyhow::Result<u64> {
                    if note.kind == self.0 {
                        CutDelivery.send(hub, seat, note).await
                    } else {
                        Inbox.send(hub, seat, note).await
                    }
                }
            }
            dispatch.notes = Arc::new(Cut(point));
        } else {
            p.hub.cut(point, after)
        }
        let outcome = dispatch.handle(&ctx, &m).await;
        assert!(
            matches!(outcome, Handled::Stuck(_)),
            "{point} {after}: {outcome:?}"
        );
        play(&ctx, &m).await;
        play(&ctx, &m).await;
        for action in ["review", "signoff"] {
            let decisions = decisions(&p, action);
            assert_eq!(decisions.len(), 1);
            let notes = all(&p, &format!("note.{action}"));
            assert_eq!(notes.len(), 1);
            assert_eq!(
                notes[0].env.about.as_ref().unwrap().step.as_ref(),
                Some(&decisions[0].env.id)
            );
            let calls = p.hub.sent_calls();
            for id in [&decisions[0].env.id, &notes[0].env.id] {
                assert_eq!(calls.iter().filter(|(_, sent)| sent == id).count(), 1);
            }
        }
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn lost_bind_answer_recovers_from_the_worker_history_before_delivery() {
    let (p, _, ctx, m) = setup_route(19, true, false).await;
    let d = service();
    let (result, req) = tokio::join!(d.handle(&ctx, &m), async {
        p.hub
            .until(|h| {
                h.stored()
                    .iter()
                    .any(|s| s.decode().unwrap().env.kind == "req.bridge.bind")
            })
            .await;
        let req = all(&p, "req.bridge.bind").pop().unwrap();
        assert!(asks(&p).is_empty());
        assert!(decisions(&p, "review").is_empty());
        p.clock.set(req.env.until.unwrap());
        req
    });
    assert_eq!(result, Handled::Done);
    bridge_wrote(&p, &req).await;
    play(&ctx, &m).await;
    play(&ctx, &m).await;
    assert_eq!(all(&p, "req.bridge.bind").len(), 1);
    assert_eq!(decisions(&p, "review")[0].env.id, req.body["step"]);
    assert_eq!(asks(&p).len(), 1);
}

#[tokio::test]
async fn first_bind_wins_while_a_refused_retry_is_being_voided() {
    let (p, _, ctx, m) = setup_route(19, true, false).await;
    let next = async |n: usize| {
        p.hub
            .until(|h| {
                h.stored()
                    .iter()
                    .filter(|s| s.decode().unwrap().env.kind == "req.bridge.bind")
                    .count()
                    == n
            })
            .await;
        all(&p, "req.bridge.bind").pop().unwrap()
    };
    let d = service();
    let (result, first) = tokio::join!(d.handle(&ctx, &m), async {
        let req = next(1).await;
        p.clock.set(req.env.until.unwrap());
        req
    });
    assert_eq!(result, Handled::Done);
    tokio::join!(play(&ctx, &m), async {
        let bridge = p.connect("bridge.host-b");
        let retry = next(2).await;
        bridge
            .answer(&retry, Reply::refused("turn running").body(&retry.env.id))
            .await
            .unwrap();
        let void = next(3).await;
        assert_eq!(void.body["void"], true);
        bridge_wrote(&p, &first).await;
        bridge
            .answer(&void, Reply::done().body(&void.env.id))
            .await
            .unwrap();
    });
    play(&ctx, &m).await;
    assert_eq!(decisions(&p, "review")[0].env.id, first.body["step"]);
    assert_eq!(asks(&p).len(), 1);
}

async fn refused_handoff() -> (Player, UnitToml, Ctx, Message, Message) {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let d = service();
    let (result, req) = tokio::join!(d.handle(&ctx, &m), async {
        p.hub
            .until(|h| {
                h.stored()
                    .iter()
                    .any(|s| s.decode().unwrap().env.kind == "req.bridge.bind")
            })
            .await;
        let req = all(&p, "req.bridge.bind").pop().unwrap();
        p.connect("bridge.host-b")
            .answer(&req, Reply::refused("turn running").body(&req.env.id))
            .await
            .unwrap();
        req
    });
    assert_eq!(result, Handled::Done);
    (p, unit, ctx, m, req)
}

#[tokio::test]
async fn delayed_handoff_waits_for_the_right_turn_then_binds_once() {
    let (p, unit, ctx, m, req) = refused_handoff().await;
    play(&ctx, &m).await;
    let mut end = writer(8);
    end.body["can_write"] = json!(false);
    end.body["seat"] = req.body["worker"].clone();
    end.body["seat"]["role"] = json!("review-final");
    play(&ctx, &end).await;
    assert!(asks(&p).is_empty());
    assert_eq!(all(&p, "req.bridge.bind").len(), 1);
    end.body["seat"] = req.body["worker"].clone();
    end.env.id = "review-end".into();
    end.place.seq = 9;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &end).await;
    play(&ctx, &end).await;
    assert_eq!(all(&p, "req.bridge.bind").len(), 2);
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_new_writer_invalidates_an_outstanding_stage() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    let first = asks(&p)[0].clone();
    let mut turn = writer(8);
    turn.body["id"] = json!("20261221T010000Z-extra");
    turn.body["start_head"] = json!(HEAD);
    turn.body["family"] = json!("independent");
    turn.body["model"] = json!(NEON);
    play(&ctx, &turn).await;
    play(&ctx, &receipt(&first, 9, NEON, "clean")).await;
    assert_eq!(asks(&p).len(), 1);
    assert_eq!(decisions(&p, "escalate").len(), 1);
    assert!(
        decisions(&p, "escalate")[0].body["reason"]
            .as_str()
            .unwrap()
            .contains("wrote")
    );
    assert!(answering.findings().is_empty());
}

#[path = "routing/altered.rs"]
pub(crate) mod altered;
use altered::{Altered, counted, during, expire, keeping};

#[path = "routing/recovery.rs"]
mod recovery;

#[path = "routing/refill.rs"]
mod refill;

#[path = "routing/seats.rs"]
mod seats;

#[path = "routing/originals.rs"]
mod originals;

#[path = "routing/writers.rs"]
mod writers;

#[path = "routing/writer_family.rs"]
mod writer_family;

#[path = "routing/tuning.rs"]
mod tuning;

#[path = "routing/sendbacks.rs"]
mod sendbacks;

#[path = "routing/followed.rs"]
mod followed;

#[path = "routing/landing.rs"]
mod landing;

#[path = "routing/unserved.rs"]
mod unserved;

#[path = "routing/question.rs"]
mod question;

#[path = "routing/report.rs"]
mod report;

#[path = "routing/ask_again.rs"]
mod ask_again;

#[path = "routing/closed_group.rs"]
pub(super) mod closed_group;
#[path = "routing/closing.rs"]
mod closing;

#[path = "routing/text_edits.rs"]
mod text_edits;

#[path = "routing/contract_read.rs"]
mod contract_read;

#[path = "routing/effort.rs"]
mod effort_offers;

#[path = "routing/watch_faults.rs"]
mod watch_faults;

async fn sixty_waiting(p: &Player, ctx: &Ctx, d: &Dispatch, risk: &str) {
    for n in 0..60 {
        let issue = 100 + n;
        let base = 10 + 6 * n;
        labels(p, ctx, base, "demo", issue, risk).await;
        let mut end = writer(base + 1);
        for key in ["seat", "task"] {
            end.body[key]["issue"] = json!(issue);
        }
        let mut r = ready(base + 2, HEAD, None);
        r.body = json!({"text":"Ready"});
        for mut m in [
            end,
            r,
            pr(base + 3, "unlabelled", HEAD, None),
            pr(base + 4, "read", HEAD, None),
            pr(base + 5, "opened-with-files", HEAD, Some(issue)),
        ] {
            let a = m.env.about.as_mut().unwrap();
            if a.issue.is_some() {
                a.issue = Some(issue);
            }
            if a.pr.is_some() {
                a.pr = Some(200 + n);
            }
            assert_eq!(d.handle(ctx, &m).await, Handled::Done);
        }
    }
    assert_eq!(inputs(ctx).await.len(), 60);
}

#[tokio::test]
async fn five_moves_for_sixty_waiting_changes() {
    let (p, _, ctx, _answering) = answered().await;
    let d = service();
    sixty_waiting(&p, &ctx, &d, "ordinary").await;
    // Task 101 (PR 201) waits for a moved main; the other 59 queued changes do not.
    let mut waiter = sendbacks::refused(900, "WAIT", "blocked");
    waiter.env.about.as_mut().unwrap().pr = Some(201);
    waiter.body["main"] = json!("a".repeat(40));
    inject(&p, &mut waiter);
    assert_eq!(d.handle(&ctx, &waiter).await, Handled::Done);
    let mut backlog = Vec::new();
    for tip in 1..=5 {
        for n in 0..60 {
            let mut m = status(1000 + tip * 60 + n, &format!("{tip:040x}"));
            m.env.about.as_mut().unwrap().pr = Some(200 + n);
            m.body["pr"] = json!(200 + n);
            m.body["request"] = json!(format!("land-{n}"));
            inject(&p, &mut m);
            backlog.push(m);
        }
    }
    let (counting, calls) = altered::counted(&ctx);
    // One read prepares the main write. Each routed task reads main again.
    let main_reads = |calls: &[String]| {
        calls
            .iter()
            .filter(|c| *c == "doc_get doc.coordinator.main.demo")
            .count()
    };
    let mut total = 0;
    for (index, m) in backlog.iter().enumerate() {
        assert_eq!(d.handle(&counting, m).await, Handled::Done);
        let calls = std::mem::take(&mut *calls.lock().unwrap());
        assert!(
            !calls
                .iter()
                .any(|c| *c == format!("doc_keys {}", row::ARCHIVES))
        );
        match index {
            0..240 => assert_eq!(main_reads(&calls), 1),
            // 1 prepare + 1 own PR 200 + 2 for PR 201 (refused waiter renewing on the new main).
            240 => assert_eq!(main_reads(&calls), 4),
            _ => assert_eq!(main_reads(&calls), 2),
        }
        total += calls.len();
    }
    // Includes writes, lookahead and one repository pass. The first two
    // events alone used to cost 1,517 reads each, without an archive scan.
    assert!(total < 12_000, "{total}");
    let main = ctx
        .hub
        .doc_get("doc.coordinator.main.demo")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(main.value["at"], backlog.last().unwrap().place.seq);
    assert_eq!(main.value["main"], format!("{:040x}", 5));
    assert!(main.value.get("reviews_due").is_none());
    let pool = row::pool(&ctx).await;
    for (n, m) in backlog[240..].iter().enumerate() {
        let issue = 100 + n as u64;
        let row = row::of_at(&ctx, &pool, "demo", issue).await;
        let heard = &row["refusals"]["heard"];
        assert_eq!(heard[format!("land-{n}")]["seq"], m.place.seq);
    }

    // A fresh statement in the same words routes just its own PR.
    let mut again = backlog.last().unwrap().clone();
    again.env.id = "another-status".into();
    inject(&p, &mut again);
    assert_eq!(d.handle(&counting, &again).await, Handled::Done);
    assert_eq!(main_reads(&std::mem::take(&mut *calls.lock().unwrap())), 2);

    // Even after restart the record alone settles an old delivery.
    assert_eq!(
        service().handle(&counting, &backlog[0]).await,
        Handled::Done
    );
    let reads = calls.lock().unwrap();
    assert_eq!(main_reads(&reads), 1);
    assert_eq!(status_reads(&reads), (0, 0));
}

/// The batches that looked ahead for a status, and the single places.
fn status_reads(calls: &[String]) -> (usize, usize) {
    let count = |what| calls.iter().filter(|c| *c == what).count();
    (
        count("event_batch evt.lander.status"),
        count("event_next evt.lander.status"),
    )
}

/// Two statuses of one pull request with 1,000 other events between them.
async fn far_apart(p: &Player) -> [Message; 2] {
    let mut first = status(1000, MAIN);
    inject(p, &mut first);
    for n in 0..1000 {
        let mut other = ready(2000 + n, HEAD, Some(41));
        other.env.id = format!("between-{n}");
        inject(p, &mut other);
    }
    let mut last = status(4000, NEXT);
    last.env.id = "later-status".into();
    inject(p, &mut last);
    assert_eq!(last.place.seq, first.place.seq + 1001);
    [first, last]
}

#[tokio::test]
async fn the_look_for_a_later_status_does_not_ask_for_each_event_between() {
    let (p, _, ctx, _answering) = answered().await;
    let d = service();
    let [first, last] = far_apart(&p).await;
    let (counting, calls) = altered::counted(&ctx);
    assert_eq!(d.handle(&counting, &first).await, Handled::Done);
    let seen = std::mem::take(&mut *calls.lock().unwrap());
    // The single one tells where EVT begins, and so that it has no hole.
    assert_eq!(status_reads(&seen), (1, 1));
    // The later one was found: it was looked up by its ID.
    assert!(seen.iter().any(|c| c == "fetch later-status"), "{seen:?}");

    // Nothing is after that one, so nothing is asked for.
    assert_eq!(d.handle(&counting, &last).await, Handled::Done);
    assert_eq!(status_reads(&calls.lock().unwrap()), (0, 0));
}

#[tokio::test]
async fn the_look_for_a_later_status_reads_places_at_once_where_evt_has_a_hole() {
    let (p, _, ctx, _answering) = answered().await;
    // The one before it stays, so this is no end that has aged out.
    let [mut kept, mut lost] = [899, 900].map(|seq| ready(seq, HEAD, Some(41)));
    inject(&p, &mut kept);
    inject(&p, &mut lost);
    let [first, _] = far_apart(&p).await;
    p.hub.remove(&lost.place);

    let altered = altered::Altered::new(&ctx);
    let (calls, steps) = (altered.calls.clone(), altered.steps.clone());
    let mut holed = ctx.clone();
    holed.hub = Arc::new(altered);
    assert_eq!(service().handle(&holed, &first).await, Handled::Done);
    let seen = calls.lock().unwrap();
    assert_eq!(status_reads(&seen), (0, 1 + 1001));
    assert!(seen.iter().any(|c| c == "fetch later-status"), "{seen:?}");
    assert_eq!(
        steps.lock().unwrap().1,
        hgl_ai_coordinator::Tuning::default().history_reads
    );
}

#[tokio::test]
async fn a_main_change_still_needs_its_pass_after_a_cut() {
    let (p, _, ctx, _a) = answered().await;
    let mut first = status(10, MAIN);
    inject(&p, &mut first);
    let mut invalid = status(11, NEXT);
    invalid.body["main"] = json!("bad");
    inject(&p, &mut invalid);
    p.hub.cut("doc.coordinator.main.demo", 1);
    assert!(matches!(
        service().handle(&ctx, &first).await,
        Handled::Stuck(_)
    ));
    let saved = async || {
        ctx.hub
            .doc_get("doc.coordinator.main.demo")
            .await
            .unwrap()
            .unwrap()
            .value
    };
    assert_eq!(saved().await["reviews_due"], true);
    play(&ctx, &first).await;
    assert!(saved().await.get("reviews_due").is_none());
    assert_eq!(saved().await["main"], MAIN);
}

#[tokio::test]
async fn live_rules_during_sixty_reviews() {
    for edit in ["builder", "stall", "review"] {
        let review = edit == "review";
        let (p, _, ctx, _answering) = answered().await;
        let d = service();
        sixty_waiting(&p, &ctx, &d, "sensitive").await;
        // A miss names both the policy revision and its rule in the decision.
        let key = "doc.rules.rules";
        revise(&p, "rules", key, |r| {
            let mut rows = policy(19);
            rows["rule"].as_array_mut().unwrap().truncate(1);
            rows["rule"][0]["id"] = json!("before");
            rows["rule"][0]["when"] = json!({"risk":["ordinary"]});
            r["review"] = rows;
        })
        .await;
        let old = ctx.hub.doc_get(key).await.unwrap().unwrap().revision.0;
        let prior = decisions(&p, "escalate").len();
        let (counting, calls) = altered::counted(&ctx);
        let mut m = changed(1000);
        m.body["keys"] = json!(["review"]);
        inject(&p, &mut m);
        // Task 31 has its rules in hand when its main read starts.
        let gates: Vec<_> = (0..31)
            .map(|_| p.hub.gate("get:doc.coordinator.main.demo"))
            .collect();
        let edit = async {
            for (i, gate) in gates.into_iter().enumerate() {
                gate.reached().await;
                if i == 30 {
                    revise(&p, "rules", key, |r| {
                        if review {
                            r["review"]["rule"][0]["id"] = json!("after");
                        } else if edit == "stall" {
                            r["stall_limits"]["turn_timeout"] = json!("3h");
                            r["stall_limits"]["min_free_gb"] = json!(12);
                        } else {
                            r["builder"]["slots"]["host-a"] = json!(7);
                        }
                    })
                    .await;
                }
                gate.open();
            }
        };
        let pass = d.handle(&counting, &m);
        tokio::pin!(pass);
        tokio::select! {
            result = &mut pass => panic!("pass ended before the edit: {result:?}"),
            () = edit => {}
        }
        assert_eq!(pass.await, Handled::Done);
        let new = ctx.hub.doc_get(key).await.unwrap().unwrap().revision.0;
        let attempts = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| *c == "doc_get doc.coordinator.main.demo")
            .count();
        assert_eq!(attempts, 60 + usize::from(review));
        let all = decisions(&p, "escalate");
        let pass = &all[prior..];
        assert_eq!(pass.len(), 60);
        let mut issues = std::collections::BTreeSet::new();
        for (i, decision) in pass.iter().enumerate() {
            assert!(issues.insert(decision.env.about.as_ref().unwrap().issue.unwrap()));
            let revision = if i < 30 || (!review && i == 30) {
                old
            } else {
                new
            };
            let rule = if review && i >= 30 { "after" } else { "before" };
            let reason = decision.body["reason"].as_str().unwrap();
            assert!(
                reason.starts_with(&format!("rules r{revision}:")),
                "{reason}"
            );
            assert!(
                reason.contains(&format!("policy r{revision}: no rule matches; {rule}:")),
                "{reason}"
            );
        }
    }
}
