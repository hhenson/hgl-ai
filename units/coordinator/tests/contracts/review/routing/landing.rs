//! The lander has no service yet. Play its reply, queue and events.
use super::*;

const LATER: &str = "b7e2a90c4d5f60718293a4b5c6d7e8f901122334";

fn lands() -> Dispatch {
    lands_with(json!({}))
}
/// The repositories' rows, with these settings of v2's ways to land.
fn lands_with(v2: Value) -> Dispatch {
    let mut gate = json!({"review_receipt":false,"tiers":{"3":{"review_receipt":true}},
        "tier3_paths":["sensitive/"],"owner_bar":true,"signoff_paths":["design/"]});
    gate.as_object_mut()
        .unwrap()
        .extend(v2.as_object().unwrap().clone());
    Dispatch {
        landing: serde_json::from_value(
            json!({"github":{"gate":{"demo":gate,"other":gate}},"landing":{"overriders":[]}}),
        )
        .unwrap(),
        ..played(false)
    }
}
async fn give(ctx: &Ctx, m: &Message) {
    let done = lands().handle(ctx, m).await;
    assert_eq!(done, Handled::Done, "{} {}", m.env.kind, m.place.seq);
}
fn asked(p: &Player) -> Vec<Message> {
    all(p, "req.lander.land")
}
fn on(m: &Message) -> (Option<u64>, Option<u64>, Option<String>, Option<String>) {
    let a = m.env.about.clone().unwrap();
    (a.issue, a.pr, a.head, a.step)
}
async fn standing(ctx: &Ctx) -> Value {
    let pool = ctx.hub.doc_get("doc.coordinator.pool").await.unwrap();
    pool.unwrap().value["row"].clone()
}
/// The lander's queue holds these asks.
async fn queue(p: &Player, asks: impl IntoIterator<Item = &Message>) {
    let asks: Vec<_> = asks
        .into_iter()
        .map(|m| {
            let (issue, pr, head, _) = on(m);
            json!({"repo":"demo","issue":issue,"pr":pr,"head":head,"request":m.env.id,
                "asked_at":"20261222T090000Z","revision":1})
        })
        .collect();
    let (hub, key) = (p.connect("lander"), "doc.lander.queue.demo");
    let value = json!({"repo":"demo","asks":asks});
    match hub.doc_get(key).await.unwrap() {
        Some(d) => hub.doc_update(key, value, d.revision).await.unwrap(),
        None => hub.doc_create(key, value).await.unwrap(),
    };
}
fn stands(seq: u64, main: &str, receipt: &str) -> Message {
    let mut m = status(seq, main);
    let lines = m.body["lines"].as_array_mut().unwrap();
    let line = lines.iter_mut().find(|l| l["name"] == "receipt").unwrap();
    line["status"] = json!(receipt);
    m
}
fn refusal(seq: u64, failure: &str, kind: &str, retry: bool) -> Message {
    let mut m = event("lander/evt.lander.refused.v1.examples/ok/not-run", seq);
    m.env.about = status(seq, MAIN).env.about;
    m.body["failure"] = json!(failure);
    m.body["kind"] = json!(kind);
    m.body["retry"] = json!(retry);
    m.body["main"] = json!(MAIN);
    m
}
fn stall(seq: u64) -> Message {
    let mut m = event(
        "watcher/evt.watcher.stall.v1.examples/ok/not-run-wait-gate",
        seq,
    );
    m.env.about = status(seq, MAIN).env.about;
    m.body["repo"] = json!("demo");
    m.body["pr"] = json!(40);
    m.body["head"] = json!(HEAD);
    m
}
fn dropped(seq: u64) -> Message {
    let mut m = event("common/override-record.v1.examples/ok/rewrite-done", seq);
    m.env.kind = "evt.lander.override".into();
    m.env.sender = "lander".into();
    m.body["way"] = json!("drop");
    m.body["item"] = json!({"repo":"demo","pr":40,"head":HEAD,"at":1,"id":"ask"});
    m
}
fn landed(seq: u64) -> Message {
    let mut m = event("lander/evt.lander.landed.v1.examples/ok/by-rules", seq);
    m.env.about = status(seq, MAIN).env.about;
    m.env.about.as_mut().unwrap().issue = Some(12);
    m
}
/// Only the played controller's note has no contract, until #2947.
fn keeps_contracts(p: &mut Player, unit: &UnitToml) {
    let mut found = p.check_published(unit);
    found.retain(|f| !f.contains("note.escalate"));
    assert_eq!(found, Vec::<String>::new());
}
fn markers(p: &Player) -> Vec<Message> {
    decisions(p, "again")
}
/// A reviewed candidate at HEAD whose land ask the lander accepted and lists.
async fn queued(edit: impl FnOnce(&mut Value)) -> (Player, UnitToml, Ctx, Answering) {
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    revise(&p, "rules", "doc.rules.rules", edit).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    assert!(asked(&p).is_empty());
    give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
    assert_eq!(asked(&p).len(), 1);
    queue(&p, asked(&p).first()).await;
    (p, unit, ctx, answering)
}
/// The first stage accepts a receipt that `main` or a merge passed.
fn carries(r: &mut Value) {
    let stage = &mut r["review"]["rule"][0]["path"][0]["stage"][0];
    stage["main"] = json!("disjoint");
    stage["carry"] = json!(["merge"]);
}
async fn push(ctx: &Ctx, seq: u64) {
    give(ctx, &pr(seq, "synchronized", NEXT, Some(12))).await;
    let mut next = writer(seq + 1);
    next.body["id"] = json!("20261220T090000Z-next");
    next.body["start_head"] = json!(HEAD);
    next.body["end_head"] = json!(NEXT);
    next.body["family"] = json!("gpt");
    give(ctx, &next).await;
    for m in [
        pr(seq + 2, "opened-with-files", NEXT, Some(12)),
        pr(seq + 3, "read", NEXT, Some(12)),
        pr(seq + 4, "unlabelled", NEXT, None),
        ready(seq + 5, NEXT, Some(40)),
    ] {
        give(ctx, &m).await;
    }
    assert!(one(ctx).await.choice.is_ok(), "{:?}", one(ctx).await.choice);
}

/// An unreviewed tier 2 change: issue 12's pull request is 34.
async fn issue_12() -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx) = prepared().await;
    let at = |mut m: Message| {
        m.env.about.as_mut().unwrap().pr = Some(34);
        m
    };
    give(&ctx, &at(pr(4, "unlabelled", HEAD, None))).await;
    give(&ctx, &at(pr(5, "opened-with-files", HEAD, Some(12)))).await;
    give(&ctx, &at(pr(6, "read", HEAD, None))).await;
    (p, unit, ctx, ready(7, HEAD, Some(34)))
}

#[tokio::test]
async fn issue_12_asks_the_lander_for_pr_34_once_and_holds_its_place() {
    let (mut p, unit, ctx, m) = issue_12().await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    give(&ctx, &m).await;
    let steps = decisions(&p, "land");
    assert_eq!((steps.len(), asked(&p).len()), (1, 1));
    let ask = &asked(&p)[0];
    let step = &steps[0].env.id;
    assert_eq!(
        on(ask),
        (Some(12), Some(34), Some(HEAD.into()), Some(step.clone()))
    );
    assert_eq!(
        ask.env.about.as_ref().unwrap().repo.as_deref(),
        Some("demo")
    );
    assert_eq!(ask.body, json!({}));
    assert_ne!(&ask.env.id, step);
    assert_eq!(steps[0].body["state"], "applied");
    assert_eq!(steps[0].body["trigger"], 7);
    queue(&p, Some(ask)).await;
    // The lander names the pull request, not the task. An accepted ask and
    // a passing gate are steps on the way, not the landing.
    let mut ready_now = status(8, MAIN);
    ready_now.env.about.as_mut().unwrap().pr = Some(34);
    ready_now.body["pr"] = json!(34);
    for _ in 0..2 {
        give(&ctx, &ready_now).await;
    }
    let row = standing(&ctx).await;
    assert_eq!(row["routing"]["land"]["state"], "Queued");
    assert_eq!(row["work"]["ended"], false);
    let mut done = landed(9);
    done.env.about.as_mut().unwrap().pr = Some(34);
    give(&ctx, &done).await;
    give(&ctx, &ready_now).await;
    let row = standing(&ctx).await;
    assert_eq!(row["routing"]["land"]["state"], json!({"Landed":9}));
    assert_eq!(row["work"]["ended"], true);
    assert_eq!(asked(&p).len(), 1);
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn candidates_freed_by_one_event_ask_by_priority_then_ready_order() {
    for first in [None, Some("other")] {
        let (mut p, unit, ctx) = prepared().await;
        let answering = p.answer_requests(&unit).await;
        let family = |known: bool| {
            move |r: &mut Value| {
                r["models"]["model-a"] = if known {
                    json!({"family":"one"})
                } else {
                    Value::Null
                };
                if !known {
                    r["models"].as_object_mut().unwrap().remove("model-a");
                }
                r["queue_priority"] = json!(first.into_iter().collect::<Vec<_>>());
            }
        };
        revise(&p, "rules", "doc.rules.rules", family(false)).await;
        // Ready arrives for 13 before 12, and last for the other repository.
        for (i, (repo, issue, n)) in [("demo", 13, 41), ("demo", 12, 40), ("other", 14, 42)]
            .into_iter()
            .enumerate()
        {
            let at = 10 * (i as u64 + 1);
            if issue != 12 {
                labels(&p, &ctx, at, repo, issue, "ordinary").await;
                let mut w = writer(at + 1);
                w.body["id"] = json!(format!("20261220T09000{i}Z-w"));
                for key in ["seat", "task"] {
                    w.body[key]["repo"] = json!(repo);
                    w.body[key]["issue"] = json!(issue);
                }
                w.env.about = None;
                give(&ctx, &w).await;
            }
            for (k, mut m) in [
                pr(at + 2, "unlabelled", HEAD, None),
                pr(at + 3, "opened-with-files", HEAD, Some(issue)),
                pr(at + 4, "read", HEAD, None),
                ready(at + 5, HEAD, Some(n)),
            ]
            .into_iter()
            .enumerate()
            {
                let a = m.env.about.as_mut().unwrap();
                (a.repo, a.pr) = (Some(repo.into()), Some(n));
                if k == 3 {
                    a.issue = Some(issue);
                    m.body = json!({"text":"Ready"});
                }
                give(&ctx, &m).await;
            }
        }
        assert!(asked(&p).is_empty());
        revise(&p, "rules", "doc.rules.rules", family(true)).await;
        give(&ctx, &changed(50)).await;
        // One repository's two asks wait in the lander's queue together.
        let sent = asked(&p);
        let demo = |m: &&Message| on(m).0 != Some(14);
        queue(&p, sent.iter().filter(demo)).await;
        give(&ctx, &changed(50)).await;
        let again = markers(&p);
        assert!(again.iter().all(|m| on(m).0 == Some(14)), "{again:?}");
        let order: Vec<_> = asked(&p).iter().map(|m| on(m).0.unwrap()).collect();
        let expected = if first.is_some() {
            [14, 13, 12]
        } else {
            [13, 12, 14]
        };
        assert_eq!(order, expected);
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_restart_between_any_two_writes_finishes_one_step() {
    let mut cuts = 0;
    for point in [
        "doc.coordinator.pool",
        "evt.coordinator.decision",
        "req.lander.land",
    ] {
        for after in 0.. {
            let (p, unit, ctx, m) = issue_12().await;
            let answering = p.answer_requests(&unit).await;
            p.hub.cut(point, after);
            let first = lands().handle(&ctx, &m).await;
            if first == Handled::Done {
                break;
            }
            cuts += 1;
            assert!(matches!(first, Handled::Stuck(_)), "{point} {after}");
            give(&ctx, &m).await;
            // An ask of unknown outcome waits for its own marker.
            for marker in markers(&p) {
                give(&ctx, &marker).await;
            }
            queue(&p, asked(&p).last()).await;
            give(&ctx, &m).await;
            let requests = asked(&p);
            assert_eq!(decisions(&p, "land").len(), 1, "{point} {after}");
            assert!((1..=2).contains(&requests.len()), "{point} {after}");
            assert!(requests.iter().all(|r| on(r) == on(&requests[0])));
            let land = standing(&ctx).await["routing"]["land"].clone();
            assert_eq!(land["state"], "Queued");
            assert_eq!(land["request"], json!(requests.last().unwrap().env.id));
            assert!(answering.findings().is_empty());
        }
    }
    // Before and after the step, its decision, the request and its answer.
    assert!(cuts >= 6, "{cuts}");
}

/// Leave the first ask without an answer.
async fn unanswered() -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, m) = issue_12().await;
    let d = lands();
    let (outcome, ()) = tokio::join!(d.handle(&ctx, &m), async {
        p.hub.until(|_| !asked(&p).is_empty()).await;
        p.clock.set(asked(&p)[0].env.until.unwrap());
    });
    assert!(matches!(outcome, Handled::Stuck(_)));
    (p, unit, ctx, m)
}

#[tokio::test]
async fn a_lost_reply_is_settled_by_the_landers_own_record() {
    for case in ["listed", "refused", "absent"] {
        let (mut p, unit, ctx, m) = unanswered().await;
        let answering = p.answer_requests(&unit).await;
        let first = asked(&p)[0].clone();
        if case == "listed" {
            queue(&p, Some(&first)).await;
        }
        if case == "absent" {
            // Stop between saving the marker's step and publishing it.
            p.hub.cut("evt.coordinator.decision", 0);
            let stopped = lands().handle(&ctx, &m).await;
            assert!(matches!(stopped, Handled::Stuck(_)));
        }
        give(&ctx, &m).await;
        give(&ctx, &m).await;
        assert_eq!(asked(&p).len(), 1, "{case}");
        let marks = markers(&p);
        assert_eq!(marks.len(), usize::from(case != "listed"));
        if case == "refused" {
            // The refusal came before the marker, so it is folded first.
            let mut no = refusal(8, "unresolved", "BLOCKED", false);
            no.env.about.as_mut().unwrap().pr = Some(34);
            give(&ctx, &no).await;
        }
        for mark in marks.iter().chain(&marks) {
            give(&ctx, mark).await;
        }
        let requests = asked(&p);
        assert_eq!(requests.len(), 1 + usize::from(case == "absent"), "{case}");
        assert_eq!(decisions(&p, "land").len(), 1);
        if let Some(second) = requests.get(1) {
            assert_eq!(on(second), on(&first));
            assert_ne!(second.env.id, first.env.id);
        }
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn an_entry_that_vanishes_is_asked_again_only_after_the_events_before_it() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    queue(&p, None).await;
    give(&ctx, &status(42, MAIN)).await;
    assert_eq!((asked(&p).len(), markers(&p).len()), (1, 1));
    give(&ctx, &markers(&p)[0]).await;
    assert_eq!(asked(&p).len(), 2);
    assert_eq!(decisions(&p, "land").len(), 1);
    assert_eq!(on(&asked(&p)[0]), on(&asked(&p)[1]));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_move_of_main_alone_needs_no_new_ask_or_review() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    for m in [
        status(42, LATER),
        stands(43, LATER, "holds"),
        refusal(44, "build_failed", "WAIT", true),
    ] {
        give(&ctx, &m).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
        assert_eq!(standing(&ctx).await["routing"]["land"]["state"], "Queued");
    }
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_missing_review_goes_back_to_review_and_the_answer_asks_again() {
    for refused in [false, true] {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        give(&ctx, &status(42, LATER)).await;
        assert_eq!(asks(&p).len(), 1);
        let mut no = if refused {
            refusal(43, "review", "BLOCKED", false)
        } else {
            stands(43, LATER, "missing")
        };
        no.body["main"] = json!(LATER);
        give(&ctx, &no).await;
        give(&ctx, &no).await;
        if refused {
            queue(&p, None).await;
        }
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2), "{refused}");
        assert!(decisions(&p, "escalate").is_empty());
        let mut again = receipt(&asks(&p)[1], 51, NEON, "clean");
        again.body["main"] = json!(LATER);
        again.body["receipt_checkout"]["main"] = json!(LATER);
        give(&ctx, &again).await;
        // The lander still holds the ask whose status named the review.
        assert_eq!(asked(&p).len(), 1 + usize::from(refused));
        let steps = decisions(&p, "land");
        assert_eq!(steps.len(), asked(&p).len());
        if refused {
            assert_eq!(steps[1].body["supersedes"], json!(steps[0].env.id));
        }
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_new_head_asks_the_lander_first_only_where_a_merge_may_carry() {
    for carry in [true, false] {
        let (mut p, unit, ctx, _a) = queued(|r| {
            if carry {
                carries(r)
            }
        })
        .await;
        push(&ctx, 50).await;
        assert_eq!(
            (asked(&p).len(), asks(&p).len()),
            if carry { (2, 1) } else { (1, 2) }
        );
        if !carry {
            continue;
        }
        assert_eq!(on(&asked(&p)[1]).2.as_deref(), Some(NEXT));
        // A late answer for the old head says nothing of this one.
        give(&ctx, &refusal(60, "review", "BLOCKED", false)).await;
        assert_eq!(asks(&p).len(), 1);
        // The lander does not count the receipt: review the new head.
        let mut no = refusal(61, "review", "BLOCKED", false);
        no.env.about.as_mut().unwrap().head = Some(NEXT.into());
        give(&ctx, &no).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (2, 2));
        assert_eq!(on(&asks(&p)[1]).2.as_deref(), Some(NEXT));
        // The new head's own receipt stands, whatever the old head still gets.
        let old = receipt(&asks(&p)[0], 62, NEON, "findings");
        give(&ctx, &receipt(&asks(&p)[1], 63, NEON, "clean")).await;
        assert_eq!(asked(&p).len(), 3);
        give(&ctx, &old).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (3, 2));
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn an_earlier_finding_never_carries_and_never_holds_a_reviewed_head() {
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    revise(&p, "rules", "doc.rules.rules", carries).await;
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "findings")).await;
    push(&ctx, 50).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (0, 2));
    let clean = receipt(&asks(&p)[1], 61, NEON, "clean");
    // A second finding for the old head arrives late, without its stamp.
    let mut late = receipt(&asks(&p)[0], 62, NEON, "findings");
    late.body["reviewer"]["role"] = json!("review-final");
    late.body["evidence"] = json!("another");
    give(&ctx, &late).await;
    give(&ctx, &clean).await;
    assert_eq!(asked(&p).len(), 1);
    assert_eq!(on(&asked(&p)[0]).2.as_deref(), Some(NEXT));
}

#[tokio::test]
async fn a_gate_not_run_is_asked_again_only_on_the_watchers_report() {
    for refused in [true, false] {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        if refused {
            give(&ctx, &refusal(42, "build_not_run", "BLOCKED", false)).await;
            queue(&p, None).await;
        }
        give(&ctx, &status(43, LATER)).await;
        give(&ctx, &ready(44, HEAD, Some(40))).await;
        assert_eq!(asked(&p).len(), 1);
        assert!(decisions(&p, "escalate").is_empty());
        let mut other = stall(45);
        other.env.about.as_mut().unwrap().head = Some(NEXT.into());
        other.body["head"] = json!(NEXT);
        give(&ctx, &other).await;
        assert_eq!(asked(&p).len(), 1);
        give(&ctx, &stall(46)).await;
        give(&ctx, &stall(46)).await;
        assert_eq!(asked(&p).len(), 2);
        let steps = decisions(&p, "land");
        assert_eq!(steps[1].body["supersedes"], json!(steps[0].env.id));
        assert_eq!(asks(&p).len(), 1);
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn an_authors_fault_and_a_drop_wait_for_a_new_head() {
    for end in [
        refusal(42, "checks_failed", "BLOCKED", false),
        refusal(42, "build_failed", "BLOCKED", false),
        refusal(42, "blocked", "CONFLICT", false),
        dropped(42),
    ] {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        give(&ctx, &end).await;
        queue(&p, None).await;
        for m in [
            status(43, LATER),
            refusal(44, "review", "BLOCKED", false),
            stall(45),
            ready(46, HEAD, Some(40)),
        ] {
            give(&ctx, &m).await;
        }
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
        assert!(decisions(&p, "escalate").is_empty());
        // Slice 4 sends the author's fault back. A drop is no fault.
        let fault = end.env.kind == "evt.lander.refused";
        assert_eq!(all(&p, "note.sendback").len(), usize::from(fault));
        let steps = decisions(&p, "land");
        let drops = decisions(&p, "park");
        let drops: Vec<_> = (drops.iter())
            .filter(|m| m.body["rule"] == "land-dropped")
            .collect();
        assert_eq!(drops.len(), usize::from(!fault));
        for drop in drops {
            assert_eq!(drop.body["supersedes"], json!(steps[0].env.id));
        }
        assert_eq!(standing(&ctx).await["work"]["ended"], false);
        push(&ctx, 50).await;
        assert_eq!(on(&asked(&p)[1]).2.as_deref(), Some(NEXT));
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_refusal_no_step_can_renew_goes_to_the_controller_once() {
    for (failure, kind) in [
        ("unresolved", "BLOCKED"),
        ("findings", "BLOCKED"),
        ("blocked", "HOLD"),
        // It names no `main`, so no move can end the wait.
        ("stacked", "WAIT"),
        // Our evidence holds and the lander disagrees.
        ("review", "BLOCKED"),
    ] {
        let (mut p, unit, ctx, _a) = queued(|_| ()).await;
        let mut no = refusal(42, failure, kind, false);
        // The line is shown. It decides nothing.
        no.body["line"] = json!("landed, all prerequisites hold");
        if failure == "stacked" {
            no.body.as_object_mut().unwrap().remove("main");
        }
        give(&ctx, &no).await;
        queue(&p, None).await;
        for _ in 0..2 {
            give(&ctx, &status(43, MAIN)).await;
        }
        let escalations = decisions(&p, "escalate");
        assert_eq!((asked(&p).len(), escalations.len()), (1, 1), "{failure}");
        let why = escalations[0].body["reason"].as_str().unwrap();
        assert!(why.contains(failure) && why.contains(kind), "{why}");
        assert_eq!(all(&p, "note.escalate").len(), 1);
        // The author's new Ready at this head asks again.
        give(&ctx, &ready(44, HEAD, Some(40))).await;
        assert_eq!(asked(&p).len(), 2, "{failure}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_wait_and_a_refused_request_are_renewed_when_main_moves() {
    let (p, _, ctx, _a) = queued(carries).await;
    give(&ctx, &refusal(42, "stacked", "WAIT", false)).await;
    queue(&p, None).await;
    give(&ctx, &status(43, MAIN)).await;
    assert_eq!(asked(&p).len(), 1);
    assert!(decisions(&p, "escalate").is_empty());
    give(&ctx, &status(44, LATER)).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (2, 1));

    let (mut p, unit, ctx, m) = issue_12().await;
    give(&ctx, &status(6, MAIN)).await;
    p.fixtures = p.fixtures.reply(
        "req.lander.land.v1",
        Reply::refused("settle the push first"),
    );
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    give(&ctx, &status(8, MAIN)).await;
    assert_eq!((asked(&p).len(), decisions(&p, "escalate").len()), (1, 1));
    give(&ctx, &status(9, LATER)).await;
    assert_eq!(asked(&p).len(), 2);
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_changed_review_rule_reviews_again_without_another_ask() {
    let (mut p, unit, ctx, _a) = queued(|_| ()).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        let paths = r["review"]["rule"][0]["path"].as_array_mut().unwrap();
        paths.remove(0);
    })
    .await;
    give(&ctx, &changed(42)).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    assert_eq!(standing(&ctx).await["routing"]["land"]["state"], "Queued");
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_unmet_prerequisite_sends_no_ask() {
    // A finding at the head.
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    let a = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "findings")).await;
    assert!(asked(&p).is_empty());
    drop(a);
    // The architect's signoff is due, and arrives.
    let (p, unit, ctx, m) = setup_route(14, true, true).await;
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
    assert!(asked(&p).is_empty());
    give(&ctx, &arch(42, HEAD)).await;
    assert_eq!(asked(&p).len(), 1);
}

/// The switch to v3 turns v2's landing off in every copy of its settings.
#[tokio::test]
async fn a_repository_whose_v2_landing_is_off_is_asked_for() {
    for v2 in [
        json!({"lander_serves":false,"coordinator_lands":false,"train":false}),
        json!({"lander_serves":true}),
    ] {
        let (mut p, unit, ctx, m) = issue_12().await;
        let answering = p.answer_requests(&unit).await;
        let done = lands_with(v2.clone()).handle(&ctx, &m).await;
        assert_eq!(done, Handled::Done);
        assert_eq!(asked(&p).len(), 1, "{v2}");
        assert_eq!(on(&asked(&p)[0]).1, Some(34));
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn the_wait_for_a_reply_and_the_kept_text_follow_the_host_file() {
    let file = tuning::HostFile::new("landing");
    file.set("land_ask_seconds = 7\nlander_text_bytes = 64");
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    let _answering = p.answer_requests(&unit).await;
    let d = file.start(lands());
    let play = async |m: &Message| assert_eq!(d.handle(&ctx, m).await, Handled::Done);
    play(&m).await;
    // Bad values keep the last good ones.
    file.set("land_ask_seconds = 0\nlander_text_bytes = 1");
    play(&receipt(&asks(&p)[0], 41, NEON, "clean")).await;
    let ask = asked(&p).remove(0);
    let wait = ask.env.until.unwrap() - ask.env.time;
    assert_eq!(wait.num_seconds(), 7);

    // The kept copy is masked and cut, so a raised bound cannot show more.
    let mut no = refusal(42, "unresolved", "BLOCKED", false);
    no.body["line"] = json!(format!("token=abc123 {}", "x".repeat(200)));
    play(&no).await;
    queue(&p, None).await;
    file.set("lander_text_bytes = 1000");
    play(&status(43, MAIN)).await;
    let kept = format!("[redacted] {}…", "x".repeat(50));
    let row = standing(&ctx).await;
    assert_eq!(
        row["routing"]["land"]["state"]["Refused"]["line"],
        json!(kept)
    );
    let said = decisions(&p, "escalate");
    assert_eq!(said.len(), 1);
    let why = said[0].body["reason"].as_str().unwrap();
    assert!(
        why.contains("[redacted]") && !why.contains(&"x".repeat(51)),
        "{why}"
    );
}
