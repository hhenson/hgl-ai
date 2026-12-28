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
            "github":{"gate":{"demo":{"review_receipt":true,"tier3_paths":[],
                "units":{"repository":{"verdicts":["linux-x86_64"]}}}}},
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
        let (p, unit, ctx, _) = setup().await;
        let _a = p.answer_requests(&unit).await;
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

pub(super) fn revoke(sender: &str, through: u64) -> Dispatch {
    let mut d = service();
    d.landing = serde_json::from_value(json!({
        "github":{"gate":{"demo":{"review_receipt":true,"tier3_paths":[],
            "owner_bar":true,"signoff_paths":["design/"],
            "units":{"repository":{"verdicts":["linux-x86_64"]}}}}},
        "landing":{"overriders":[],"revoked":[{"identity":sender,"through_seq":through}]}
    }))
    .unwrap();
    d
}

pub(super) fn unproved(p: &Player) -> Vec<Message> {
    let mut found = all(p, "evt.coordinator.decision");
    found.retain(|m| m.body["rule"] == "proof-history");
    found
}

// Ready at a real place, after every place the setup chose.
async fn requested(day: u8) -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, mut m) = setup_route(day, false, false).await;
    upgrade(&p, 20);
    inject(&p, &mut m);
    (p, unit, ctx, m)
}

#[tokio::test]
async fn a_new_id_cannot_move_sol_past_a_sequence_limited_revocation() {
    for reverse in [false, true] {
        let (p, unit, ctx, m) = requested(19).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        let mut first = receipt(&asks(&p)[0], 41, SOL, "clean");
        inject(&p, &mut first);
        let mut copy = first.clone();
        copy.env.id = "new-id-for-revoked-sol".into();
        inject(&p, &mut copy);
        let mut order = [&first, &copy];
        if reverse {
            // The original is stored but outstanding. The copy earns
            // nothing even for a moment.
            order.reverse();
        }
        for e in order {
            let d = revoke("bridge.host-b", first.place.seq);
            assert_eq!(d.handle(&ctx, e).await, Handled::Done);
            assert_eq!(asks(&p).len(), 1, "{reverse}");
        }
        assert!(unproved(&p).is_empty());
        assert!(decisions(&p, "escalate").is_empty());
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_post_cutoff_answer_needs_the_history_between_its_request_and_the_cutoff() {
    // (case, credit). The coordinator is only ever given the last answer,
    // as after a filter upgrade, a set-aside or a long stop.
    for (case, credit) in [
        ("fresh", true),
        ("whole", true),
        ("before-request", true),
        ("copy", false),
        ("copy-expired", false),
        ("other-expired", false),
    ] {
        let (p, unit, ctx, m) = requested(19).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        let mut answer = receipt(&asks(&p)[0], 41, SOL, "clean");
        let mut original = if case.starts_with("copy") {
            answer.clone()
        } else {
            changed(0)
        };
        original.env.id = "stored-and-never-given".into();
        inject(&p, &mut original);
        inject(&p, &mut answer);
        let cutoff = if case == "fresh" {
            m.place.seq
        } else {
            original.place.seq
        };
        let lost: Vec<u64> = match case {
            "fresh" | "before-request" => (1..=m.place.seq).collect(),
            "copy-expired" | "other-expired" => vec![cutoff],
            _ => Vec::new(),
        };
        let ctx = expire(&ctx, lost);
        let d = || revoke("bridge.host-b", cutoff);
        assert_eq!(d().handle(&ctx, &answer).await, Handled::Done);
        assert_eq!(asks(&p).len(), 1 + usize::from(credit), "{case}");
        // A restarted service on a later event changes nothing.
        assert_eq!(d().handle(&ctx, &changed(70)).await, Handled::Done);
        assert_eq!(asks(&p).len(), 1 + usize::from(credit), "{case}");
        let told = unproved(&p);
        assert_eq!(told.len(), usize::from(case.ends_with("expired")), "{case}");
        if let [told] = &told[..] {
            assert_eq!(told.body["state"], "not-acted");
            assert_eq!(told.body["trigger"], answer.place.seq);
            let why = format!("EVT place {cutoff} is unavailable");
            assert!(told.body["reason"].as_str().unwrap().contains(&why));
        }
        assert!(decisions(&p, "escalate").is_empty());
        assert!(answering.findings().is_empty());
    }
}

/// The text of the task's issue was edited.
fn edited(seq: u64) -> Message {
    let mut m = event("forge/evt.forge.issue.v1.examples/ok/edited", seq);
    m.env.about.as_mut().unwrap().repo = Some("demo".into());
    m.body["number"] = json!(12);
    m
}

/// The reviewer answers in today's EVT, whose places through the cutoff at 30 hold
/// no copy. How often a review was asked for, how often history was missing, and how
/// many EVTs the row knows of.
async fn answered_now(p: &Player, ctx: &Ctx) -> (usize, usize, usize) {
    // The hub takes the answer after this EVT was made, so that it is of this one.
    p.clock.advance(chrono::Duration::seconds(1));
    upgrade(p, 38);
    let mut answer = receipt(&asks(p)[0], 41, SOL, "clean");
    inject(p, &mut answer);
    let d = revoke("bridge.host-b", 30);
    assert_eq!(d.handle(ctx, &answer).await, Handled::Done);
    let today = ctx.hub.stream_state("evt.forge.pr").await.unwrap().created;
    let pool = ctx.hub.doc_get("doc.coordinator.pool").await.unwrap();
    let proofs = pool.unwrap().value["row"]["proofs"].clone();
    let seen = &proofs["seen"][answer.env.id.as_str()];
    assert_eq!(seen["origin"]["created"], json!(today));
    let evts = proofs["evts"].as_array().unwrap().len();
    (asks(p).len(), unproved(p).len(), evts)
}

/// What `answered_now` gives if the task had an event in the EVT between, and if not.
fn known(between: bool) -> (usize, usize, usize) {
    if between { (1, 1, 3) } else { (2, 0, 2) }
}

/// The one event of the task in the EVT between is a question's. While it is handled
/// the next EVT is made.
#[tokio::test]
async fn an_evt_that_goes_while_its_event_is_handled_is_known() {
    for between in [false, true] {
        let (p, unit, ctx, mut m) = setup_route(19, false, false).await;
        let answering = p.answer_requests(&unit).await;
        upgrade(&p, 60);
        inject(&p, &mut m);
        play(&ctx, &m).await;
        let mut asked = decisions(&p, "review").remove(0);
        asked.env.id = "question-asked".into();
        asked.place = hgl_ai_kit::Place::new("EVT", 40);
        asked.body = json!({"trigger":0,"rule":"owner-question-asked","action":"again",
            "state":"not-acted","to":null,"candidates":[],"reason":"a question holds the task"});
        p.hub.remake_stream("EVT");
        if between {
            let hub = p.hub.clone();
            let remade = Box::pin(async move { hub.remake_stream("EVT") });
            let pool: altered::Call = |name, read| name == "doc.coordinator.pool" && read.is_null();
            play(&during(&ctx, pool, remade), &asked).await;
        } else {
            p.hub.remake_stream("EVT");
        }
        assert_eq!(answered_now(&p, &ctx).await, known(between));
        assert!(answering.findings().is_empty());
    }
}

/// Both are made within one tick of the clock, and one process sees the only event
/// of the task in each.
#[tokio::test]
async fn two_evts_of_one_moment_are_told_apart() {
    for between in [false, true] {
        let (p, unit, ctx, mut m) = setup_route(19, false, false).await;
        let answering = p.answer_requests(&unit).await;
        upgrade(&p, 60);
        inject(&p, &mut m);
        play(&ctx, &m).await;
        let d = service();
        let idle = event("bridge/evt.bridge.seat.v1.examples/ok/idle", 40);
        for given in [true, between] {
            if given {
                assert_eq!(d.handle(&ctx, &idle).await, Handled::Done);
            }
            p.hub.remake_stream("EVT");
        }
        assert_eq!(answered_now(&p, &ctx).await, known(between));
        assert!(answering.findings().is_empty());
    }
}

/// The request went out in an EVT that has gone since, at this place. An answer
/// of today's needs the history of each that the cutoff at 30 reaches into, also of
/// one between the two that the task had an event in.
#[tokio::test]
async fn an_answer_of_a_later_evt_needs_the_history_of_its_own() {
    use super::landing::restored::remake;
    for (through, between, copied, credit) in [
        (60, None, false, true),
        (60, None, true, false),
        (60, Some("reviewer"), false, false),
        (60, Some("implementor"), false, false),
        (60, Some("migrated"), false, false),
        (60, Some("repeated"), false, false),
        (60, Some("aside"), false, false),
        (60, Some("edited"), false, false),
        (20, None, false, false),
    ] {
        let (p, unit, ctx, mut m) = setup_route(19, false, false).await;
        let answering = p.answer_requests(&unit).await;
        upgrade(&p, through);
        inject(&p, &mut m);
        play(&ctx, &m).await;
        assert_eq!(m.place.seq > 30, through == 60);
        if between == Some("repeated") {
            play(&ctx, &super::seats::now(70, "idle")).await;
        }
        remake(&p);
        if let Some(what) = between {
            let mut seat = match what {
                "repeated" => super::seats::now(40, "idle"),
                // What an implementor does now is not taken up.
                "aside" => event("bridge/evt.bridge.seat.v1.examples/ok/idle", 40),
                "edited" => edited(40),
                _ => effort(40, "high"),
            };
            seat.env.id = "between".into();
            if what == "implementor" {
                seat.body["seat"]["role"] = json!("impl");
                seat.body["role"] = json!(what);
            }
            if what == "migrated" {
                // The row keeps what is said of a seat only if that is bound.
                bound_astra(&p).await;
            }
            play(&ctx, &seat).await;
            if what == "migrated" {
                // Only what the row keeps of the seat tells of that EVT.
                revise(&p, "coordinator", "doc.coordinator.pool", |pool| {
                    let proofs = &mut pool["row"]["proofs"];
                    let seen = &proofs["observed"]["review-final"]["origin"];
                    assert!(seen["created"].is_string());
                    let proofs = proofs.as_object_mut().unwrap();
                    assert!(proofs.remove("evts").is_some());
                })
                .await;
            }
            remake(&p);
        }
        upgrade(&p, 18);
        let mut answer = receipt(&asks(&p)[0], 41, SOL, "clean");
        if copied {
            let mut original = answer.clone();
            original.env.id = "stored-and-never-given".into();
            inject(&p, &mut original);
            assert!(original.place.seq < 30);
        }
        upgrade(&p, 38);
        inject(&p, &mut answer);
        let d = || revoke("bridge.host-b", 30);
        for event in [&answer, &changed(70)] {
            assert_eq!(d().handle(&ctx, event).await, Handled::Done);
            assert_eq!(
                asks(&p).len(),
                1 + usize::from(credit),
                "{through} {between:?} {copied}"
            );
        }
        // What cannot be read any more is said once.
        let missing = between.is_some() || through == 20;
        assert_eq!(unproved(&p).len(), usize::from(missing));
        assert!(answering.findings().is_empty());
    }
}

/// The request and its answer were saved by an earlier version, each in an EVT that
/// has gone since. Nothing tells that it was one.
#[tokio::test]
async fn two_places_of_which_no_evt_is_known_are_not_of_one() {
    use super::landing::restored::{remake, unmark};
    let (p, unit, ctx, mut m) = setup_route(19, false, false).await;
    let answering = p.answer_requests(&unit).await;
    upgrade(&p, 60);
    inject(&p, &mut m);
    play(&ctx, &m).await;
    remake(&p);
    upgrade(&p, 38);
    let mut answer = receipt(&asks(&p)[0], 41, SOL, "clean");
    inject(&p, &mut answer);
    play(&ctx, &answer).await;
    assert_eq!(asks(&p).len(), 2);
    unmark(&ctx).await;
    remake(&p);
    let d = || revoke("bridge.host-b", 30);
    for _ in 0..2 {
        assert_eq!(d().handle(&ctx, &changed(70)).await, Handled::Done);
        assert_eq!(unproved(&p).len(), 1);
    }
    assert!(answering.findings().is_empty());
}

/// The request is at 22 of an EVT that has gone, and an earlier version saved the row
/// again since. Neither its place nor its note tells which EVT that is.
#[tokio::test]
async fn a_request_of_which_no_evt_is_known_leaves_a_gap() {
    use super::landing::restored::{remake, unmark};
    let (p, unit, ctx, m) = requested(19).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    assert!(m.place.seq < 30);
    remake(&p);
    upgrade(&p, 38);
    unmark(&ctx).await;
    let mut answer = receipt(&asks(&p)[0], 41, SOL, "clean");
    inject(&p, &mut answer);
    let mut ctx = ctx.clone();
    ctx.hub = Arc::new(Altered {
        notes_expired: true,
        ..Altered::new(&ctx)
    });
    let d = || revoke("bridge.host-b", 30);
    for event in [&answer, &changed(70)] {
        assert_eq!(d().handle(&ctx, event).await, Handled::Done);
        assert_eq!((asks(&p).len(), unproved(&p).len()), (1, 1));
    }
    assert!(answering.findings().is_empty());
}

/// Each place that is read then holds an event of the new EVT.
#[tokio::test]
async fn history_that_is_read_while_evt_is_remade_proves_nothing() {
    let (p, unit, ctx, m) = requested(19).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    upgrade(&p, 38);
    let mut answer = receipt(&asks(&p)[0], 41, SOL, "clean");
    inject(&p, &mut answer);
    let hub = p.hub.clone();
    let remade = Box::pin(async move {
        hub.remake_stream("EVT");
        for n in 0..60 {
            let mut other = changed(0);
            other.env.id = format!("other-{n}");
            hub.inject(&other.env.kind, other.encode());
        }
    });
    let ctx = during(&ctx, |name, _| name == "read_at", remade);
    let d = revoke("bridge.host-b", 30);
    assert_eq!(d.handle(&ctx, &answer).await, Handled::Done);
    assert_eq!((asks(&p).len(), unproved(&p).len()), (1, 1));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_raised_cutoff_needs_the_history_up_to_it() {
    let (p, unit, ctx, m) = requested(19).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    let mut original = receipt(&asks(&p)[0], 41, SOL, "clean");
    let mut copy = original.clone();
    copy.env.id = "copy-of-an-answer-never-given".into();
    inject(&p, &mut original);
    inject(&p, &mut copy);
    let d = revoke("bridge.host-b", original.place.seq - 1);
    assert_eq!(d.handle(&ctx, &copy).await, Handled::Done);
    assert_eq!(asks(&p).len(), 2);
    let d = revoke("bridge.host-b", original.place.seq);
    assert_eq!(d.handle(&ctx, &changed(70)).await, Handled::Done);
    let reviews = decisions(&p, "review");
    assert_eq!(reviews.last().unwrap().body["binding"]["model"], SOL);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_post_cutoff_finding_with_a_bad_stamp_still_ends_earlier_credit() {
    for expired in [false, true] {
        let (p, unit, ctx, m) = requested(14).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        bound_astra(&p).await;
        play(&ctx, &effort(40, "high")).await;
        // Its request followed the cutoff, so this answer counts.
        let d = || revoke("bridge.host-b", m.place.seq);
        let ctx = expire(&ctx, expired.then_some(1));
        let mut clean = receipt(&asks(&p)[0], 41, SOL, "clean");
        inject(&p, &mut clean);
        assert_eq!(d().handle(&ctx, &clean).await, Handled::Done);
        assert_eq!(asks(&p).len(), 2, "{expired}");
        let mut finding = receipt(&asks(&p)[1], 53, ASTRA, "findings");
        finding.body["reviewer"]["role"] = json!("review");
        inject(&p, &mut finding);
        assert_eq!(d().handle(&ctx, &finding).await, Handled::Done);
        assert_eq!(asks(&p).len(), 3, "{expired}");
        assert_eq!(decisions(&p, "review")[2].body["binding"]["model"], SOL);
        assert_eq!(unproved(&p).len(), usize::from(expired));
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
async fn a_post_cutoff_signoff_counts_only_when_history_shows_it_is_new() {
    // (case, handles the original first, requests for a signoff)
    for (case, given, asked) in [
        ("copy", true, 1),
        ("copy-first", false, 1),
        ("excluded", false, 1),
        ("copy-expired", false, 1),
        ("independent", true, 0),
        ("independent-first", false, 0),
        ("independent-expired", false, 1),
    ] {
        let (p, unit, ctx, m) = setup_route(19, true, true).await;
        let answering = p.answer_requests(&unit).await;
        let mut original = arch(8, HEAD);
        inject(&p, &mut original);
        // Published again under a fresh ID and time, after the cutoff.
        let mut later = original.clone();
        later.env.id = "later-signoff".into();
        later.env.time += chrono::TimeDelta::seconds(5);
        if case.starts_with("independent") {
            later.body["evidence"] = json!("A separate review after the cutoff");
        }
        inject(&p, &mut later);
        if case == "excluded" {
            // A state timeline can omit the original after a set-aside.
            let rows = [json!({"place":later.place.seq,"id":later.env.id,"kind":later.env.kind})];
            let doc = json!({"repo":"demo","issue":12,"rows":rows,
                "folded":{"id":later.env.id,"place":later.place.seq}});
            p.connect("state")
                .doc_create("doc.state.timeline.demo.12", doc)
                .await
                .unwrap();
        }
        let expired = case.ends_with("expired");
        let ctx = expire(&ctx, expired.then_some(original.place.seq));
        let d = || revoke("bridge.host-a", original.place.seq);
        if given {
            assert_eq!(d().handle(&ctx, &original).await, Handled::Done, "{case}");
        }
        assert_eq!(d().handle(&ctx, &later).await, Handled::Done, "{case}");
        assert_eq!(d().handle(&ctx, &m).await, Handled::Done);
        assert_eq!(all(&p, "note.signoff").len(), asked, "{case}");
        assert_eq!(unproved(&p).len(), usize::from(expired), "{case}");
        if !given && !expired {
            // The original arriving late agrees with what was read.
            assert_eq!(d().handle(&ctx, &original).await, Handled::Done);
            assert_eq!(all(&p, "note.signoff").len(), asked, "{case}");
        }
        assert!(answering.findings().is_empty());
    }
}

// The Ready asks for a signoff, at a real place after every place of the setup.
async fn signoff_requested() -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, mut m) = setup_route(19, true, true).await;
    upgrade(&p, 20);
    inject(&p, &mut m);
    (p, unit, ctx, m)
}

fn signs(p: &Player, id: &str, request: Option<u64>) -> Message {
    let mut m = arch(0, HEAD);
    m.env.id = id.into();
    m.body["evidence"] = json!(format!("Read for {id}"));
    if let Some(request) = request {
        m.body["request"] = json!(request);
    }
    inject(p, &mut m);
    m
}

fn signoff_notes(p: &Player) -> Vec<u64> {
    let notes = all(p, "note.signoff");
    notes.iter().map(|m| m.place.seq).collect()
}

/// Whether a signoff is still asked for.
async fn signoff_due(ctx: &Ctx) -> bool {
    let pool = ctx.hub.doc_get("doc.coordinator.pool").await.unwrap();
    !pool.unwrap().value["row"]["routing"]["signoff"].is_null()
}

#[tokio::test]
async fn a_signoff_that_states_its_request_needs_no_history_from_before_it() {
    for stated in [true, false] {
        let (p, unit, ctx, m) = signoff_requested().await;
        let answering = p.answer_requests(&unit).await;
        let d = || revoke("bridge.host-a", m.place.seq);
        assert_eq!(d().handle(&ctx, &m).await, Handled::Done);
        let ctx = expire(&ctx, [1]);
        let first = signoff_notes(&p);
        assert_eq!(first.len(), 1);
        let mut last = signs(&p, "first-signoff", stated.then_some(first[0]));
        assert_eq!(d().handle(&ctx, &last).await, Handled::Done);
        assert_eq!(signoff_due(&ctx).await, !stated);
        assert_eq!(unproved(&p).len(), usize::from(!stated));
        if !stated {
            // It is asked for once more, however many answers state nothing.
            assert_eq!(signoff_notes(&p).len(), 2);
            let again = signs(&p, "second-signoff", None);
            assert_eq!(d().handle(&ctx, &again).await, Handled::Done);
            let notes = signoff_notes(&p);
            assert_eq!(notes.len(), 2);
            assert!(signoff_due(&ctx).await);
            last = signs(&p, "third-signoff", Some(notes[1]));
            assert_eq!(d().handle(&ctx, &last).await, Handled::Done);
            assert!(!signoff_due(&ctx).await);
        }
        // A row from before the field was read takes it from a redelivery.
        revise(&p, "coordinator", "doc.coordinator.pool", |v| {
            let seen = &mut v["row"]["proofs"]["seen"][last.env.id.as_str()];
            let seen = seen.as_object_mut().unwrap();
            assert!(seen.remove("signoff_request").is_some());
        })
        .await;
        assert_eq!(d().handle(&ctx, &last).await, Handled::Done);
        assert!(!signoff_due(&ctx).await);
        assert_eq!(signoff_notes(&p).len(), 1 + usize::from(!stated));
        assert!(decisions(&p, "escalate").is_empty());
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_copy_of_a_revoked_signoff_never_counts_by_its_request() {
    // (case, handles the original first or never, requests for a signoff)
    for (case, given, asked) in [
        ("original-first", Some(true), 1),
        ("copy-first", Some(false), 1),
        ("original-expired", None, 2),
    ] {
        let (p, unit, ctx, m) = signoff_requested().await;
        let answering = p.answer_requests(&unit).await;
        let d = revoke("bridge.host-a", 1);
        assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
        let original = signs(&p, "original-signoff", Some(signoff_notes(&p)[0]));
        let mut copy = original.clone();
        copy.env.id = "copied-signoff".into();
        inject(&p, &mut copy);
        let cutoff = original.place.seq;
        let ctx = expire(&ctx, [if given.is_some() { 1 } else { cutoff }]);
        let order = match given {
            Some(true) => vec![&original, &copy],
            Some(false) => vec![&copy, &original],
            None => vec![&copy],
        };
        for e in order {
            let d = revoke("bridge.host-a", cutoff);
            assert_eq!(d.handle(&ctx, e).await, Handled::Done, "{case}");
            assert!(signoff_due(&ctx).await, "{case}");
        }
        assert_eq!(signoff_notes(&p).len(), asked, "{case}");
        assert_eq!(unproved(&p).len(), usize::from(given.is_none()), "{case}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_signoff_request_is_recovered_before_its_answer_is_judged() {
    /// The note goes out, but this unit never hears of it.
    struct Unheard;
    #[async_trait::async_trait]
    impl Notes for Unheard {
        async fn send(&self, hub: &dyn Hub, seat: &Seat, note: Draft) -> anyhow::Result<u64> {
            Inbox.send(hub, seat, note).await?;
            anyhow::bail!("the reply was lost")
        }
    }
    let (p, unit, ctx, m) = signoff_requested().await;
    let answering = p.answer_requests(&unit).await;
    let mut d = revoke("bridge.host-a", m.place.seq);
    d.notes = Arc::new(Unheard);
    assert!(matches!(d.handle(&ctx, &m).await, Handled::Stuck(_)));
    let ctx = expire(&ctx, [1]);
    let notes = signoff_notes(&p);
    assert_eq!(notes.len(), 1);
    let answer = signs(&p, "answer-to-the-unheard", Some(notes[0]));
    let d = revoke("bridge.host-a", m.place.seq);
    assert_eq!(d.handle(&ctx, &answer).await, Handled::Done);
    assert!(!signoff_due(&ctx).await);
    assert_eq!(signoff_notes(&p), notes);
    assert!(unproved(&p).is_empty());
    assert!(answering.findings().is_empty());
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
