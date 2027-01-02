//! These tests play the lander's part of its contracts: its reply, queue and
//! events. The service itself is `units/lander` and is not run here.
use super::*;

const LATER: &str = "b7e2a90c4d5f60718293a4b5c6d7e8f901122334";

pub(super) fn lands() -> Dispatch {
    lands_with(json!({}))
}
/// The repositories' rows, with these settings of v2's ways to land.
fn lands_with(v2: Value) -> Dispatch {
    let mut gate = json!({"review_receipt":false,"tiers":{"3":{"review_receipt":true}},
        "tier3_paths":["sensitive/"],"owner_bar":true,"signoff_paths":["design/"],
        "units":{"repository":{"verdicts":["linux-x86_64"]}}});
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
pub(super) async fn give(ctx: &Ctx, m: &Message) {
    let done = lands().handle(ctx, m).await;
    assert_eq!(done, Handled::Done, "{} {}", m.env.kind, m.place.seq);
}
pub(super) fn asked(p: &Player) -> Vec<Message> {
    all(p, "req.lander.land")
}
/// This answer names the newest ask.
fn re(p: &Player, m: Message) -> Message {
    names(m, &asked(p).last().unwrap().env.id)
}
fn names(mut m: Message, request: &str) -> Message {
    if m.env.kind == "evt.lander.override" {
        m.body["item"]["id"] = json!(request);
    } else {
        m.body["request"] = json!(request);
    }
    m
}
fn on(m: &Message) -> (Option<u64>, Option<u64>, Option<String>, Option<String>) {
    let a = m.env.about.clone().unwrap();
    (a.issue, a.pr, a.head, a.step)
}
/// The lander's queue holds these asks.
pub(super) async fn queue(p: &Player, asks: impl IntoIterator<Item = &Message>) {
    let asks: Vec<_> = asks
        .into_iter()
        .map(|m| {
            let (issue, pr, head, _) = on(m);
            let mut ask = json!({"repo":"demo","pr":pr,"head":head,"request":m.env.id,
                "asked_at":"20261222T090000Z","revision":1});
            if let Some(n) = issue {
                ask["issue"] = json!(n);
            }
            ask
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
/// The gate's one build was not run.
fn no_gate(seq: u64) -> Message {
    let mut m = refusal(seq, "build_not_run", "BLOCKED", false);
    m.body["ids"] = json!([build(seq)]);
    m
}
fn build(seq: u64) -> String {
    format!("20261218-{seq:06}-0c1d2e")
}
/// The first wait of a gate that was not run is over, and an event comes.
async fn due(p: &Player, ctx: &Ctx, seq: u64) {
    p.clock.advance(chrono::Duration::seconds(60));
    give(ctx, &changed(seq)).await;
}
fn dropped(seq: u64) -> Message {
    let mut m = event("common/override-record.v1.examples/ok/rewrite-done", seq);
    m.env.kind = "evt.lander.override".into();
    m.env.sender = "lander".into();
    m.body["way"] = json!("drop");
    m.body["item"] = json!({"repo":"demo","pr":40,"head":HEAD,"at":1,"id":"ask"});
    m
}
pub(super) fn landed(seq: u64) -> Message {
    let mut m = event("lander/evt.lander.landed.v1.examples/ok/by-rules", seq);
    m.env.about = status(seq, MAIN).env.about;
    m.env.about.as_mut().unwrap().issue = Some(12);
    m
}
pub(super) fn keeps_contracts(p: &mut Player, unit: &UnitToml) {
    assert_eq!(p.check_published(unit), Vec::<String>::new());
}
/// A reviewed candidate at HEAD whose land ask the lander accepted and lists.
async fn queued(edit: impl FnOnce(&mut Value)) -> (Player, UnitToml, Ctx, Answering) {
    queued_at(edit, 41).await
}
/// The same, with its clean receipt at this place.
async fn queued_at(edit: impl FnOnce(&mut Value), seq: u64) -> (Player, UnitToml, Ctx, Answering) {
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    revise(&p, "rules", "doc.rules.rules", edit).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    assert!(asked(&p).is_empty());
    give(&ctx, &receipt(&asks(&p)[0], seq, NEON, "clean")).await;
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
pub(super) async fn push(ctx: &Ctx, seq: u64) {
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
    let mut ready_now = re(&p, status(8, MAIN));
    ready_now.env.about.as_mut().unwrap().pr = Some(34);
    ready_now.body["pr"] = json!(34);
    for _ in 0..2 {
        give(&ctx, &ready_now).await;
    }
    let row = row::saved(&ctx).await;
    assert_eq!(row["routing"]["land"]["state"], "Queued");
    assert_eq!(row["work"]["ended"], false);
    let mut done = landed(9);
    done.env.about.as_mut().unwrap().pr = Some(34);
    give(&ctx, &done).await;
    give(&ctx, &ready_now).await;
    let row = row::saved(&ctx).await;
    assert_eq!(row["routing"]["land"]["state"], json!({"Landed":9}));
    assert_eq!(row["work"]["ended"], true);
    assert_eq!(asked(&p).len(), 1);
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn late_history_that_shows_a_return_asks_for_no_second_landing() {
    let (p, unit, ctx, _) = issue_12().await;
    let answering = p.answer_requests(&unit).await;
    let at = |mut m: Message| {
        m.env.about.as_mut().unwrap().pr = Some(34);
        m
    };
    let mut push = pr(13, "synchronized-with-files", HEAD, Some(12));
    push.body["whole"] = json!(true);
    push.body["push"] = json!(13);
    for m in [
        push,
        pr(14, "read", HEAD, Some(12)),
        pr(15, "unlabelled", HEAD, None),
        ready(16, HEAD, Some(34)),
    ] {
        give(&ctx, &at(m)).await;
    }
    assert_eq!(asked(&p).len(), 1);
    // The push at 13 returned from NEXT, which nobody knew yet.
    give(&ctx, &at(pr(10, "read", NEXT, Some(12)))).await;
    give(&ctx, &changed(17)).await;
    assert_eq!((asked(&p).len(), decisions(&p, "land").len()), (1, 1));
    assert!(answering.findings().is_empty());
}

/// Three changes that the next rules event makes eligible: 13 before 12, and
/// 14 of the other repository, which can go first.
async fn eligible(first: Option<&'static str>) -> (Player, UnitToml, Ctx, Answering) {
    let (p, unit, ctx) = prepared().await;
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
    (p, unit, ctx, answering)
}

#[tokio::test]
async fn candidates_freed_by_one_event_ask_by_priority_then_ready_order() {
    for first in [None, Some("other")] {
        let (mut p, unit, ctx, answering) = eligible(first).await;
        give(&ctx, &changed(50)).await;
        // One repository's two asks wait in the lander's queue together.
        let sent = asked(&p);
        let demo = |m: &&Message| on(m).0 != Some(14);
        queue(&p, sent.iter().filter(demo)).await;
        give(&ctx, &changed(50)).await;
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
    for point in [POOL, "evt.coordinator.decision", "req.lander.land"] {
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
            queue(&p, asked(&p).last()).await;
            give(&ctx, &m).await;
            let requests = asked(&p);
            assert_eq!(decisions(&p, "land").len(), 1, "{point} {after}");
            // An ask of unknown outcome goes out again under its own id.
            assert!((1..=2).contains(&requests.len()), "{point} {after}");
            assert!(requests.iter().all(|r| r.env.id == requests[0].env.id));
            assert!(requests.iter().all(|r| on(r) == on(&requests[0])));
            let land = row::saved(&ctx).await["routing"]["land"].clone();
            assert_eq!(land["state"], "Queued");
            assert_eq!(land["request"], json!(requests.last().unwrap().env.id));
            assert!(answering.findings().is_empty());
        }
    }
    // The step, its decision, the request and its answer.
    assert!(cuts >= 5, "{cuts}");
}

/// The default `land_retry_seconds`.
const RETRY: chrono::Duration = chrono::Duration::seconds(300);

/// Leave the first ask without an answer, until it is due again.
async fn unanswered() -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, m) = issue_12().await;
    let d = lands();
    let (outcome, ()) = tokio::join!(d.handle(&ctx, &m), async {
        p.hub.until(|_| !asked(&p).is_empty()).await;
        p.clock.set(asked(&p)[0].env.until.unwrap());
    });
    assert_eq!(outcome, Handled::Done);
    p.clock.advance(RETRY);
    (p, unit, ctx, m)
}

#[tokio::test]
async fn a_lost_reply_is_settled_by_the_landers_own_record() {
    for case in ["listed", "refused", "dropped", "absent"] {
        let (mut p, unit, ctx, m) = unanswered().await;
        let answering = p.answer_requests(&unit).await;
        let first = asked(&p)[0].clone();
        if case == "listed" {
            queue(&p, Some(&first)).await;
        }
        give(&ctx, &m).await;
        give(&ctx, &m).await;
        // The same request, so the lander takes it once whatever it did.
        let requests = asked(&p);
        assert!(requests.iter().all(|r| r.env.id == first.env.id), "{case}");
        assert_eq!(decisions(&p, "land").len(), 1);
        let ended = match case {
            "refused" => Some(refusal(8, "unresolved", "BLOCKED", false)),
            "dropped" => Some(dropped(8)),
            _ => None,
        };
        if let Some(mut no) = ended {
            // It left the queue before its event came.
            give(&ctx, &changed(9)).await;
            let a = no.env.about.get_or_insert_default();
            a.pr = Some(34);
            if case == "dropped" {
                no.body["item"]["pr"] = json!(34);
            }
            give(&ctx, &re(&p, no)).await;
        }
        give(&ctx, &changed(10)).await;
        assert!(asked(&p).iter().all(|r| r.env.id == first.env.id), "{case}");
        let state = row::saved(&ctx).await["routing"]["land"]["state"].clone();
        match case {
            "refused" => assert!(state["Refused"].is_object()),
            "dropped" => {
                assert_eq!(state, "Dropped");
                let wait = crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap();
                assert_eq!(wait.on, "new-head");
                let way = format!("hgl-ai land override merge demo#34 {HEAD} --reason TEXT");
                assert_eq!(wait.way, Some(way));
            }
            _ => assert_eq!(state, "Queued"),
        }
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn an_entry_that_vanishes_waits_for_the_event_that_says_why() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    // The lander empties its queue before the drop's event is out.
    queue(&p, None).await;
    for m in [changed(42), status(43, MAIN), changed(45)] {
        give(&ctx, &m).await;
        assert_eq!(asked(&p).len(), 1, "{}", m.env.kind);
    }
    give(&ctx, &re(&p, dropped(46))).await;
    p.clock.advance(RETRY);
    for m in [ready(48, HEAD, Some(40)), changed(49)] {
        give(&ctx, &m).await;
    }
    assert_eq!(asked(&p).len(), 1);
    let drops = decisions(&p, "park");
    let drops = drops.iter().filter(|m| m.body["rule"] == "land-dropped");
    assert_eq!(drops.count(), 1);
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_drop_ends_a_renewal_that_waits_for_its_review() {
    let (p, _, ctx, _a) = queued(|_| ()).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        let paths = r["review"]["rule"][0]["path"].as_array_mut().unwrap();
        paths.remove(0);
        for path in paths {
            path["stage"].as_array_mut().unwrap().truncate(1);
        }
    })
    .await;
    give(&ctx, &changed(42)).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    let drop = re(&p, dropped(44));
    queue(&p, None).await;
    give(&ctx, &drop).await;
    // Every review that the changed rule asks for comes in clean.
    let mut seq = 50;
    while let Some(note) = asks(&p).get(seq as usize - 49) {
        let binds = decisions(&p, "review");
        let model = binds.last().unwrap().body["binding"]["model"].clone();
        let clean = receipt(note, seq, model.as_str().unwrap(), "clean");
        give(&ctx, &clean).await;
        seq += 1;
    }
    let row = row::saved(&ctx).await;
    assert!(row["routing"]["review"].is_null(), "{}", row["routing"]);
    assert_eq!(asked(&p).len(), 1);
    assert_eq!(
        row::saved(&ctx).await["routing"]["land"]["state"],
        json!("Dropped")
    );
}

#[tokio::test]
async fn an_answer_about_another_ask_changes_nothing_here() {
    for (m, about) in [
        (
            refusal(43, "unresolved", "BLOCKED", false),
            "the ended step",
        ),
        (refusal(43, "review", "BLOCKED", false), "a console's ask"),
        (stands(43, MAIN, "missing"), "a merge override"),
        (dropped(43), "a console's ask"),
    ] {
        let (p, _, ctx, _a) = queued(carries).await;
        let first = asked(&p)[0].env.id.clone();
        if about == "the ended step" {
            let ended = no_gate(41);
            give(&ctx, &re(&p, ended)).await;
            queue(&p, None).await;
            due(&p, &ctx, 42).await;
            assert_eq!(asked(&p).len(), 2);
            queue(&p, asked(&p).last()).await;
            give(&ctx, &names(m, &first)).await;
        } else {
            give(&ctx, &names(m, "another-ask")).await;
        }
        let land = row::saved(&ctx).await["routing"]["land"].clone();
        assert_eq!(land["state"], "Queued", "{about}");
        assert_eq!(land["denied_at"], 0, "{about}");
        assert_eq!(asks(&p).len(), 1);
    }
}

#[tokio::test]
async fn an_ask_known_before_the_first_read_of_its_head_can_still_fail() {
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    let _a = p.answer_requests(&unit).await;
    // The status at 4 named this request before the head was read at 6.
    let known = status(4, MAIN).body["request"].clone();
    let failed = refusal(10, "checks_failed", "BLOCKED", false);
    give(&ctx, &names(failed, known.as_str().unwrap())).await;
    give(&ctx, &m).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
}

#[tokio::test]
async fn a_renewal_with_a_lost_reply_asks_for_one_request() {
    let (p, _, ctx, a) = queued(carries).await;
    let first = asked(&p)[0].clone();
    drop(a);
    give(&ctx, &re(&p, no_gate(42))).await;
    p.clock.advance(chrono::Duration::seconds(60));
    // The ended ask has yet to leave the queue: do not stand in it again.
    let again = changed(46);
    give(&ctx, &again).await;
    assert_eq!(asked(&p).len(), 1);
    queue(&p, None).await;
    let d = lands();
    let (outcome, ()) = tokio::join!(d.handle(&ctx, &again), async {
        p.hub.until(|_| asked(&p).len() == 2).await;
        p.clock.set(asked(&p)[1].env.until.unwrap());
    });
    assert_eq!(outcome, Handled::Done);
    let second = asked(&p)[1].clone();
    assert_ne!(second.env.id, first.env.id);
    queue(&p, Some(&second)).await;
    p.connect("lander")
        .answer(&second, Reply::done().body(&second.env.id))
        .await
        .unwrap();
    give(&ctx, &again).await;
    give(&ctx, &changed(47)).await;
    assert!(asked(&p)[1..].iter().all(|r| r.env.id == second.env.id));
    assert_eq!(decisions(&p, "land").len(), 2);
    give(&ctx, &names(dropped(48), &second.env.id)).await;
    assert_eq!(
        row::saved(&ctx).await["routing"]["land"]["state"],
        json!("Dropped")
    );
}

#[tokio::test]
async fn a_drop_while_a_gate_waits_to_run_is_never_undone() {
    let (p, _, ctx, _a) = queued(carries).await;
    // No time renews an ask that the lander has not ended.
    p.clock.advance(RETRY);
    give(&ctx, &changed(43)).await;
    assert_eq!(asked(&p).len(), 1);
    // The drop leaves the queue first. Its event comes later.
    queue(&p, None).await;
    give(&ctx, &changed(44)).await;
    p.clock.advance(RETRY);
    give(&ctx, &re(&p, dropped(46))).await;
    give(&ctx, &changed(47)).await;
    assert_eq!((asked(&p).len(), decisions(&p, "land").len()), (1, 1));
    let land = row::saved(&ctx).await["routing"]["land"].clone();
    assert_eq!(land["state"], "Dropped");
}

#[tokio::test]
async fn a_late_refusal_by_the_lander_itself_goes_to_the_controller() {
    let (mut p, unit, ctx, m) = unanswered().await;
    let first = asked(&p)[0].clone();
    // It can follow an ask that the lander took, so no new id is asked.
    p.connect("lander")
        .answer(
            &first,
            Reply::refused("settle the push first").body(&first.env.id),
        )
        .await
        .unwrap();
    give(&ctx, &m).await;
    give(&ctx, &m).await;
    let said = decisions(&p, "escalate");
    assert_eq!(said.len(), 1);
    let why = said[0].body["reason"].as_str().unwrap();
    assert!(why.contains("settle the push first"), "{why}");
    assert!(asked(&p).iter().all(|r| r.env.id == first.env.id));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_entry_that_replaced_ours_is_not_ended_by_the_old_ones_refusal() {
    let (p, _, ctx, _a) = queued(carries).await;
    let first = asked(&p)[0].clone();
    // A console asks again before the first one's refusal is out.
    let mut theirs = first.clone();
    theirs.env.id = "console-ask".into();
    queue(&p, Some(&theirs)).await;
    give(&ctx, &changed(42)).await;
    for late in [
        refusal(43, "unresolved", "BLOCKED", false),
        stands(44, LATER, "missing"),
        dropped(45),
    ] {
        give(&ctx, &names(late, &first.env.id)).await;
    }
    let land = row::saved(&ctx).await["routing"]["land"].clone();
    assert_eq!(
        (&land["state"], &land["denied_at"]),
        (&json!("Queued"), &json!(0))
    );
    assert!(decisions(&p, "escalate").is_empty());
    give(&ctx, &names(stands(46, LATER, "missing"), "console-ask")).await;
    assert_eq!(row::saved(&ctx).await["routing"]["land"]["denied_at"], 46);
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
}

#[tokio::test]
async fn a_status_older_than_the_entrys_adoption_counts_at_once() {
    for other in [false, true] {
        let (mut p, unit, ctx, _a) = console_asked().await;
        // The lander says that the reviewer's family wrote it.
        let mut no = names(stands(42, MAIN, "missing"), "console-ask");
        no.body["review"] = json!({"wrote":["independent"]});
        give(&ctx, &no).await;
        if other {
            // It has something to say of an override and an old head, too.
            give(&ctx, &names(status(43, MAIN), "override-ask")).await;
            let mut old = names(status(44, MAIN), "old-ask");
            old.env.about.as_mut().unwrap().head = Some(NEXT.into());
            old.body["head"] = json!(NEXT);
            give(&ctx, &old).await;
        }
        assert_eq!((asked(&p).len(), asks(&p).len()), (0, 1));
        // The signoff lets the step stand in that entry. Nothing follows it.
        give(&ctx, &arch(45, HEAD)).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (0, 2), "{other}");
        let next = decisions(&p, "review").pop().unwrap();
        assert_ne!(next.body["binding"]["model"], NEON, "{}", next.body);
        keeps_contracts(&mut p, &unit);
    }
}

/// A reviewed change that waits for its signoff. A console asked for it.
async fn console_asked() -> (Player, UnitToml, Ctx, Answering) {
    let (p, unit, ctx, m) = setup_route(14, true, true).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        for model in [SOL, CARBON, ASTRA] {
            r["models"][model]["family"] = json!("other");
        }
    })
    .await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
    let mut theirs = m;
    theirs.env.id = "console-ask".into();
    theirs.env.about = status(42, MAIN).env.about;
    theirs.env.about.as_mut().unwrap().issue = Some(12);
    queue(&p, Some(&theirs)).await;
    (p, unit, ctx, answering)
}

#[tokio::test]
async fn a_drop_of_the_entry_that_a_cut_step_saw_is_never_undone() {
    let mut seen = 0;
    for (point, own) in [
        (POOL, true),
        (POOL, false),
        ("evt.coordinator.decision", true),
    ] {
        for after in 0.. {
            let (mut p, unit, ctx, _a) = console_asked().await;
            if !own {
                // The console asked for another task's landing of this head.
                let key = "doc.lander.queue.demo";
                revise(&p, "lander", key, |q| q["asks"][0]["issue"] = json!(13)).await;
            }
            let signed = arch(45, HEAD);
            p.hub.cut(point, after);
            if lands().handle(&ctx, &signed).await == Handled::Done {
                break;
            }
            let saw = !row::saved(&ctx).await["routing"]["land"].is_null();
            // The drop leaves the queue before its event is out.
            queue(&p, None).await;
            give(&ctx, &signed).await;
            if !saw {
                continue;
            }
            seen += 1;
            assert_eq!(asked(&p).len(), 0, "{point} {after} {own}");
            if own {
                let drop = names(dropped(46), "console-ask");
                give(&ctx, &drop).await;
                give(&ctx, &drop).await;
                let parked = decisions(&p, "park");
                let parked = parked
                    .iter()
                    .filter(|d| d.body["rule"] == "land-dropped")
                    .count();
                assert_eq!((asked(&p).len(), parked), (0, 1), "{point} {after}");
            }
            keeps_contracts(&mut p, &unit);
        }
    }
    assert!(seen >= 3, "{seen}");
}

#[tokio::test]
async fn an_entry_for_another_task_is_a_conflict_not_our_place() {
    for (issue, other) in [(None, 34), (Some(13), 13)] {
        let (mut p, unit, ctx, m) = issue_12().await;
        let answering = p.answer_requests(&unit).await;
        let mut theirs = m.clone();
        theirs.env.id = "their-ask".into();
        theirs.env.about.as_mut().unwrap().issue = issue;
        queue(&p, Some(&theirs)).await;
        give(&ctx, &m).await;
        give(&ctx, &m).await;
        assert!(asked(&p).is_empty());
        assert!(decisions(&p, "land").is_empty());
        let said = decisions(&p, "escalate");
        assert_eq!(said.len(), 1);
        let why = said[0].body["reason"].as_str().unwrap();
        assert!(why.contains(&format!("demo#{other}")), "{why}");
        // The entry goes, and the author says Ready again.
        queue(&p, None).await;
        give(&ctx, &ready(9, HEAD, Some(34))).await;
        assert_eq!(asked(&p).len(), 1);
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

async fn legacy_alert(p: &Player) {
    row::edit(p, |row| {
        let routing = &mut row["routing"];
        let order = routing.as_object_mut().unwrap().remove("alert").unwrap();
        routing["review"] = order;
    })
    .await;
}

#[tokio::test]
async fn a_request_the_lander_refuses_at_once_goes_to_the_controller() {
    let (mut p, unit, ctx, m) = issue_12().await;
    p.fixtures = p.fixtures.reply(
        "req.lander.land.v1",
        Reply::refused("settle the push first"),
    );
    let answering = p.answer_requests(&unit).await;
    // No later event reports it.
    give(&ctx, &m).await;
    let said = decisions(&p, "escalate");
    assert_eq!((asked(&p).len(), said.len()), (1, 1));
    let why = said[0].body["reason"].as_str().unwrap();
    assert!(why.contains("settle the push first"), "{why}");
    legacy_alert(&p).await;
    give(&ctx, &m).await;
    assert_eq!((asked(&p).len(), decisions(&p, "escalate").len()), (1, 1));
    assert_eq!(
        row::saved(&ctx).await["routing"]["alert"]["id"],
        said[0].env.id
    );
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn the_landers_account_of_who_wrote_the_change_picks_the_next_reviewer() {
    let (mut p, unit, ctx, _a) = queued(|r| {
        for model in [SOL, CARBON, ASTRA] {
            r["models"][model]["family"] = json!("other");
        }
    })
    .await;
    let mut no = re(&p, stands(42, MAIN, "missing"));
    no.body["review"] = json!({"wrote":["independent"]});
    give(&ctx, &no).await;
    give(&ctx, &no).await;
    let notes = asks(&p);
    assert_eq!(notes.len(), 2);
    let next = decisions(&p, "review").pop().unwrap();
    assert_ne!(next.body["binding"]["model"], NEON, "{}", next.body);
    assert!(decisions(&p, "escalate").is_empty());
    assert_eq!(asked(&p).len(), 1);
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_broken_chain_of_turns_goes_to_the_controller_not_to_a_reviewer() {
    // The receipt is of an earlier `main`, which the policy does not take.
    let (p, _, ctx, _a) = queued(|_| ()).await;
    let mut no = re(&p, stands(42, LATER, "missing"));
    no.body["review"] = json!({"breaks_at":NEXT});
    give(&ctx, &no).await;
    let said = decisions(&p, "escalate");
    assert_eq!((asks(&p).len(), said.len()), (1, 1));
    assert!(said[0].body["reason"].as_str().unwrap().contains(NEXT));

    let (mut p, unit, ctx, _a) = queued(carries).await;
    let mut no = re(&p, stands(42, MAIN, "missing"));
    no.body["review"] = json!({"breaks_at":NEXT});
    give(&ctx, &no).await;
    let first = decisions(&p, "escalate").pop().unwrap();
    for event in [&changed(43), &no] {
        give(&ctx, event).await;
        let row = row::saved(&ctx).await;
        assert_eq!(row["routing"]["review"]["id"], first.env.id);
        assert!(row["routing"]["alert"].is_null());
    }
    let said = decisions(&p, "escalate");
    assert_eq!((asks(&p).len(), said.len()), (1, 1));
    assert!(said[0].body["reason"].as_str().unwrap().contains(NEXT));
    // The missing turn arrives, and the ask goes on.
    give(&ctx, &re(&p, stands(44, MAIN, "holds"))).await;
    let land = row::saved(&ctx).await["routing"]["land"].clone();
    assert_eq!(land["status"], json!([44, null]));
    assert_eq!((asked(&p).len(), decisions(&p, "escalate").len()), (1, 1));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_broken_chain_is_told_while_a_signoff_is_due() {
    let (mut p, unit, ctx, _a) = console_asked().await;
    give(&ctx, &arch(45, HEAD)).await;
    // Another architect: the signoff counts no more.
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["seat"][1]["name"] = json!("arch-2");
    })
    .await;
    let mut no = names(stands(46, MAIN, "missing"), "console-ask");
    no.body["review"] = json!({"breaks_at":NEXT});
    give(&ctx, &no).await;
    let said = decisions(&p, "escalate");
    assert_eq!((asks(&p).len(), said.len()), (1, 1));
    assert!(said[0].body["reason"].as_str().unwrap().contains(NEXT));
    assert_eq!(decisions(&p, "signoff").len(), 2);
    keeps_contracts(&mut p, &unit);
}

/// A receipt whose checkout had this `main`.
fn seen_at(mut m: Message, main: &str) -> Message {
    m.body["main"] = json!(main);
    m.body["receipt_checkout"]["main"] = json!(main);
    m
}

#[tokio::test]
async fn the_first_ask_needs_no_word_of_main_from_the_lander() {
    // `main` can move between the two reviews of the second policy.
    for (day, last) in [(14, None), (19, Some(MAIN)), (19, Some(NEXT))] {
        let (mut p, unit, ctx, m) = setup_with_main(day, true, false, None).await;
        let _a = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
        if let Some(main) = last {
            assert!(asked(&p).is_empty());
            let clean = receipt(&asks(&p)[1], 42, CARBON, "clean");
            give(&ctx, &seen_at(clean, main)).await;
        }
        assert_eq!(asked(&p).len(), 1, "{day} {last:?}");
        assert_eq!(asks(&p).len(), 1 + usize::from(last.is_some()));
        assert!(decisions(&p, "escalate").is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn the_landers_word_of_main_replaces_that_of_a_checkout() {
    for unread in [false, true] {
        let (p, unit, ctx, m) = setup_with_main(14, true, false, None).await;
        let _a = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
        queue(&p, asked(&p).first()).await;
        if unread {
            // The checkout counts no more, and nothing else tells `main`.
            let mut no = re(&p, stands(42, MAIN, "missing"));
            no.body["main"] = Value::Null;
            give(&ctx, &no).await;
            assert_eq!(asks(&p).len(), 1);
            let said = decisions(&p, "escalate");
            assert_eq!(said.len(), 1);
            let why = said[0].body["reason"].as_str().unwrap();
            assert!(why.contains("current main unknown"), "{why}");
        }
        // `main` has moved past the review, so another one is due.
        give(&ctx, &re(&p, stands(43, NEXT, "missing"))).await;
        assert_eq!(asks(&p).len(), 2);
        let again = receipt(&asks(&p)[1], 44, NEON, "clean");
        give(&ctx, &seen_at(again, NEXT)).await;
        give(&ctx, &re(&p, stands(45, NEXT, "holds"))).await;
        assert_eq!((asks(&p).len(), asked(&p).len()), (2, 1));
        assert_eq!(decisions(&p, "escalate").len(), usize::from(unread));
    }
}

#[tokio::test]
async fn contradictory_answers_at_the_earlier_head_carry_nothing() {
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    revise(&p, "rules", "doc.rules.rules", carries).await;
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let first = asks(&p)[0].clone();
    give(&ctx, &receipt(&first, 41, NEON, "clean")).await;
    assert_eq!(asked(&p).len(), 1);
    give(&ctx, &receipt(&first, 42, NEON, "findings")).await;
    push(&ctx, 50).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    assert_eq!(on(&asks(&p)[1]).2.as_deref(), Some(NEXT));
}

/// One host runs the two reads in turn, in either order (hgl-ai#3440).
#[tokio::test]
async fn the_sign_off_and_the_review_in_either_order_give_one_ask() {
    for signoff_last in [false, true] {
        let (mut p, unit, ctx, m) = setup_route(14, true, true).await;
        let _a = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        assert_eq!((asks(&p).len(), all(&p, "note.signoff").len()), (1, 1));
        let review = receipt(&asks(&p)[0], 41, NEON, "clean");
        let (first, second) = if signoff_last {
            (review, arch(42, HEAD))
        } else {
            (arch(41, HEAD), receipt(&asks(&p)[0], 42, NEON, "clean"))
        };
        give(&ctx, &first).await;
        assert!(asked(&p).is_empty(), "{signoff_last}");
        // The second proof alone brings the ask, and a repeat brings no other.
        for _ in 0..2 {
            give(&ctx, &second).await;
            assert_eq!(asked(&p).len(), 1, "{signoff_last}");
        }
        assert_eq!((asks(&p).len(), all(&p, "note.signoff").len()), (1, 1));
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_finding_nobody_asked_for_holds_the_ask_and_is_told() {
    for signoff_last in [false, true] {
        let (p, unit, ctx, m) = setup_route(14, true, signoff_last).await;
        // An earlier clean receipt satisfies these stages after a finding.
        revise(&p, "rules", "doc.rules.rules", |r| {
            for path in r["review"]["rule"][0]["path"].as_array_mut().unwrap() {
                for stage in path["stage"].as_array_mut().unwrap() {
                    stage.as_object_mut().unwrap().remove("after_findings");
                }
            }
        })
        .await;
        let _a = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        let clean = receipt(&asks(&p)[0], 41, NEON, "clean");
        if signoff_last {
            give(&ctx, &clean).await;
        }
        let mut finding = receipt(&asks(&p)[0], 42, NEON, "findings");
        finding.body["reviewer"]["role"] = json!("review-final");
        finding
            .body
            .as_object_mut()
            .unwrap()
            .remove("receipt_checkout");
        give(&ctx, &finding).await;
        if signoff_last {
            give(&ctx, &arch(43, HEAD)).await;
        } else {
            give(&ctx, &clean).await;
        }
        assert!(asked(&p).is_empty(), "{signoff_last}");
        assert!(all(&p, "note.sendback").is_empty());
        let said = decisions(&p, "escalate");
        assert_eq!(said.len(), 1, "{signoff_last}");
        assert!(said[0].body["reason"].to_string().contains("EVT 42"));
    }
}

/// #3537: an earlier clean fills the only stage. The later one answers the finding
/// only where that stage takes it too, as the lander has it.
#[tokio::test]
async fn a_clean_review_that_the_stage_refuses_answers_no_finding() {
    let both = json!(["gemini-*-neon*", "gemini-*-carbon*"]);
    for (reviewer, effort, answers) in [
        (json!({"model":["gemini-*-neon*"]}), "high", false),
        (json!({"model":both}), "high", true),
        (json!({"model":both,"effort":["high"]}), "low", false),
        (json!({"model":both,"effort":["high"]}), "high", true),
    ] {
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            for stage in r["review"]["rule"][0]["path"][0]["stage"]
                .as_array_mut()
                .unwrap()
            {
                stage.as_object_mut().unwrap().remove("after_findings");
            }
        })
        .await;
        let _a = p.answer_requests(&unit).await;
        // Each reviewer is bound at the effort of its receipt.
        for (role, model, effort) in [("review", NEON, "high"), ("review-final", CARBON, effort)] {
            let mut bound = super::effort(20, effort);
            bound.body["seat"]["role"] = json!(role);
            bound.body["binding"]["model"] = json!(model);
            let seat = &bound.body["seat"];
            let doc = json!({"seat":seat,"repo":"demo","issue":12,"bindings":[stored(&bound)]});
            let key = format!("doc.bridge.seat.worker.{role}.demo.12");
            let bridge = p.connect("bridge.host-b");
            bridge.doc_create(&key, doc).await.unwrap();
        }
        give(&ctx, &m).await;
        give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
        assert_eq!(asks(&p).len(), 2);
        // Nobody asked for this finding.
        let mut finding = receipt(&asks(&p)[0], 42, NEON, "findings");
        finding.body["reviewer"]["role"] = json!("review-final");
        let body = finding.body.as_object_mut().unwrap();
        body.remove("receipt_checkout");
        give(&ctx, &finding).await;
        assert!(asked(&p).is_empty(), "{reviewer} {effort}");
        // The second review is out when the policy comes to need only the first.
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["review"] = policy(14);
            let path = &mut r["review"]["rule"][0]["path"][0];
            let stage = path["stage"][0].as_object_mut().unwrap();
            stage.remove("after_findings");
            stage.insert("reviewer".into(), reviewer.clone());
        })
        .await;
        let mut later = receipt(&asks(&p)[1], 43, CARBON, "clean");
        later.body["receipt_effort"] = json!(effort);
        give(&ctx, &later).await;
        assert_eq!(asked(&p).len(), usize::from(answers), "{reviewer} {effort}");
        // An open finding is told once, and no review is asked for again.
        let said = decisions(&p, "escalate");
        assert_eq!(said.len(), usize::from(!answers), "{reviewer} {effort}");
        for m in said {
            assert!(m.body["reason"].to_string().contains("EVT 42"));
        }
        assert_eq!(asks(&p).len(), 2);
    }
}

#[tokio::test]
async fn moving_the_architect_after_saving_asking_invalidates_the_signoff() {
    for runtime in [false, true] {
        let (p, unit, ctx, ready) = setup_route(14, true, true).await;
        let mut signoff = arch(42, HEAD);
        let key = "doc.rules.rules";
        if runtime {
            revise(&p, "rules", key, |r| {
                r["seat"][1] = json!({"name":"arch","role":"architect","runtime":"claude",
                    "profile":"architect-profile","family":"claude","tier":"frontier"});
                r["fleet"]["bridge_hosts"] = json!({"host-a":["arch"]});
            })
            .await;
            signoff.env.account = Some("architect-profile".into());
            signoff.env.model = Some("claude-opus-5-5".into());
        }
        let answering = p.answer_requests(&unit).await;
        give(&ctx, &ready).await;
        give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
        let original = altered::change_rules_during(
            &p,
            &ctx,
            &lands(),
            &signoff,
            |_, value| row::within(value)["routing"]["land"]["state"] == "Asking",
            |r| {
                if runtime {
                    r["fleet"]["bridge_hosts"] = json!({"host-b":["arch"]});
                } else {
                    r["accounts"]["claude-a"]["host"] = json!("host-b");
                }
            },
        )
        .await;
        assert!(decisions(&p, "land").is_empty());
        assert!(asked(&p).is_empty());

        // The saved ask can go out once the original signoff counts again.
        revise(&p, "rules", key, |r| *r = original).await;
        give(&ctx, &changed(43)).await;
        assert_eq!(decisions(&p, "land").len(), 1);
        assert_eq!(asked(&p).len(), 1);
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn landing_rechecks_its_join_requirements_and_ignores_the_task_cap() {
    // The rules were judged before the queue is read and the step saved.
    let queue_read = |name: &str, _: &Value| name == "doc.lander.queue.demo";
    let step_saved = |_: &str, v: &Value| row::within(v)["routing"]["land"]["state"] == "Asking";
    for (point, call) in [
        ("read", queue_read as fn(&str, &Value) -> bool),
        ("save", step_saved),
    ] {
        for (decided, blocks) in [(false, false), (true, false), (false, true), (true, true)] {
            if decided && point == "save" {
                // A saved step is not saved again before its request.
                continue;
            }
            // The decision is out, and its request has had no answer yet.
            let (p, unit, ctx, m) = if decided {
                unanswered().await
            } else {
                issue_12().await
            };
            let answering = p.answer_requests(&unit).await;
            assert_eq!(decisions(&p, "land").len(), usize::from(decided));
            let before = asked(&p).len();
            altered::change_rules_during(&p, &ctx, &lands(), &m, call, |value| {
                if blocks {
                    value["flow"] =
                        json!([{"id":"test-first","steps":{"join":{"needs":["tested"]}}}]);
                } else {
                    value["tasks_in_hand"] = json!(9);
                }
            })
            .await;
            if blocks {
                assert_eq!(asked(&p).len(), before, "{point} {decided}");
                assert_eq!(decisions(&p, "land").len(), usize::from(decided));
            } else {
                assert_eq!(decisions(&p, "land").len(), 1);
                assert_eq!(row::saved(&ctx).await["routing"]["land"]["state"], "Queued");
            }
            assert!(answering.findings().is_empty());
        }
    }
}

#[tokio::test]
async fn a_move_of_main_alone_needs_no_new_ask_or_review() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    for m in [
        status(42, LATER),
        stands(43, LATER, "holds"),
        refusal(44, "build_failed", "WAIT", true),
    ] {
        give(&ctx, &re(&p, m)).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
        assert_eq!(row::saved(&ctx).await["routing"]["land"]["state"], "Queued");
    }
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_operator_can_repeat_a_cleared_review_after_the_lander_disagrees() {
    use super::{ask_again, report::seated};
    use crate::step::{over, refusal, set_aside};

    let (mut p, unit, ctx, answering) = queued(|_| ()).await;
    let first = asks(&p).pop().unwrap();
    seated(&p, &first).await;
    assert!(row::saved(&ctx).await["routing"]["review"].is_null());

    let take = async |m: &Message| ask_again::take(&lands(), &ctx, m).await;
    let unrelated = ask_again::step("unrelated-missing-order", |_| ());
    assert!(refusal(take(&unrelated).await).contains("no review request stands"));

    let failed = legacy_rejection(&p, &ctx, "fails").await;
    assert!(decisions(&p, "escalate").iter().any(|m| {
        m.body["reason"]
            .as_str()
            .is_some_and(|why| why.contains("but the review holds here"))
    }));
    let busy = ask_again::step("reviewer-still-busy", |_| ());
    assert!(refusal(take(&busy).await).contains(&first.env.id));
    over(&p, &first).await;
    let mut unjudged = re(&p, stands(failed.place.seq + 1, MAIN, "missing"));
    unjudged.body["lines"][0]["status"] = json!("missing");
    give(&ctx, &unjudged).await;

    let wrong = ask_again::step("wrong-head", |b| b["item"]["head"] = json!(NEXT));
    assert!(refusal(take(&wrong).await).contains(HEAD));
    let first_decision = decisions(&p, "review").pop().unwrap();
    p.hub.remove(&first.place);
    p.hub.remove(&first_decision.place);
    let ask = ask_again::step("fresh-review", |_| ());
    for _ in 0..2 {
        assert!(set_aside(take(&ask).await).is_empty());
    }
    let notes = asks(&p);
    assert_eq!(notes.len(), 1);
    assert_eq!(on(&notes[0]).1, Some(40));
    assert_eq!(on(&notes[0]).2.as_deref(), Some(HEAD));
    assert_eq!(notes[0].env.recipient(), first.env.recipient());
    assert_eq!(notes[0].body["review"], first.body["review"]);
    let recorded = decisions(&p, "review").pop().unwrap();
    assert_eq!(recorded.body["override"], json!({"request":"fresh-review"}));
    assert_eq!(recorded.body["note"]["id"], notes[0].env.id);
    assert_eq!(recorded.body["supersedes"], first_decision.env.id);
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_legacy_row_with_a_cleared_review_backfills_the_order() {
    use super::{ask_again, report::seated};
    use crate::step::{over, set_aside};

    let (p, _unit, ctx, answering) = queued(|_| ()).await;
    let first = asks(&p).pop().unwrap();
    seated(&p, &first).await;
    over(&p, &first).await;
    row::edit(&p, |row| {
        let routing = row["routing"].as_object_mut().unwrap();
        assert!(routing["review"].is_null());
        assert!(routing.remove("last_review").is_some());
    })
    .await;
    give(&ctx, &re(&p, stands(43, MAIN, "fails"))).await;

    let ask = ask_again::step("fresh-review", |_| ());
    assert!(set_aside(ask_again::take(&lands(), &ctx, &ask).await).is_empty());
    let notes = asks(&p);
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[1].body["review"], first.body["review"]);
    assert_eq!(
        row::saved(&ctx).await["routing"]["last_review"]["id"],
        first.env.about.unwrap().step.unwrap()
    );
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_late_receipt_stops_recovery_of_a_legacy_controller_repeat() {
    use super::{
        ask_again,
        report::{one_more, quota, reviewer_idle},
    };
    use crate::step::{CutNote, over, refusal};

    let (p, unit, ctx, first) = quota::reviewing(false).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &reviewer_idle(&p, "stop-1", &first)).await;
    over(&p, &first).await;
    let stall = decisions(&p, "escalate").pop().unwrap();
    let repeat = one_more::again("controller-repeat", &stall.env.id);
    assert_eq!(
        lands().request(&ctx, &repeat).await.state,
        hgl_ai_kit::State::Accepted
    );
    let second = asks(&p).pop().unwrap();
    assert_ne!(second.env.id, first.env.id);
    over(&p, &second).await;
    give(&ctx, &receipt(&second, 41, NEON, "clean")).await;
    queue(&p, asked(&p).first()).await;

    row::edit(&p, |row| {
        assert!(row["routing"]["review"].is_null());
        row["routing"]
            .as_object_mut()
            .unwrap()
            .remove("last_review");
        // The controller's stall can be retired before an operator needs it.
        row["one_more"]["stalls"] = json!([]);
    })
    .await;
    give(&ctx, &re(&p, stands(43, MAIN, "fails"))).await;

    let once = HostFile::new("legacy-controller-repeat");
    once.set("step_tries = 1");
    let d = Dispatch {
        notes: Arc::new(CutNote(false)),
        ..once.start(lands())
    };
    let ask = ask_again::step("fresh-review", |_| ());
    let why = refusal(ask_again::take(&d, &ctx, &ask).await);
    assert!(why.contains("no outcome after 1 tries"), "{why}");
    let mut late = receipt(&first, 45, NEON, "clean");
    late.env.id = "late-original-review".into();
    give(&ctx, &late).await;

    assert_eq!(asks(&p).len(), 2);
    assert!(decisions(&p, "park").iter().any(|m| {
        m.body["reason"]
            .as_str()
            .is_some_and(|why| why.contains("has answered the request that it repeats"))
    }));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_cut_recovery_refuses_a_reviewer_rebound_before_publication() {
    use super::{ask_again, report::seated};
    use crate::step::{CutNote, over, refusal};

    let (p, _unit, ctx, answering) = queued(|_| ()).await;
    let first = asks(&p).pop().unwrap();
    seated(&p, &first).await;
    over(&p, &first).await;
    give(&ctx, &re(&p, stands(43, MAIN, "fails"))).await;

    let once = HostFile::new("recovered-review");
    once.set("step_tries = 1");
    let d = Dispatch {
        notes: Arc::new(CutNote(false)),
        ..once.start(lands())
    };
    let ask = ask_again::step("fresh-review", |_| ());
    let why = refusal(ask_again::take(&d, &ctx, &ask).await);
    assert!(why.contains("no outcome after 1 tries"), "{why}");

    let seat = first.env.recipient().unwrap().key().unwrap();
    revise(
        &p,
        "bridge.host-b",
        &format!("doc.bridge.seat.{seat}"),
        |d| {
            let mut binding = d["bindings"][0].clone();
            binding["number"] = json!(2);
            d["bindings"].as_array_mut().unwrap().push(binding);
        },
    )
    .await;
    let why = refusal(ask_again::take(&lands(), &ctx, &ask).await);
    assert!(why.contains("in the binding that was asked"), "{why}");
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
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
        no = re(&p, no);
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
        let mut no = re(&p, refusal(61, "review", "BLOCKED", false));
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
async fn an_authors_fault_and_a_drop_wait_for_a_new_head() {
    for end in [
        refusal(42, "checks_failed", "BLOCKED", false),
        refusal(42, "build_failed", "BLOCKED", false),
        refusal(42, "blocked", "CONFLICT", false),
        dropped(42),
    ] {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        give(&ctx, &re(&p, end.clone())).await;
        queue(&p, None).await;
        p.clock.advance(RETRY);
        for m in [
            status(43, LATER),
            re(&p, refusal(44, "review", "BLOCKED", false)),
            changed(45),
        ] {
            give(&ctx, &m).await;
        }
        // Of a failed gate it can say that the fault was elsewhere (landing_unrun.rs).
        if end.body["kind"] != "BLOCKED" {
            give(&ctx, &ready(46, HEAD, Some(40))).await;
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
        assert_eq!(row::saved(&ctx).await["work"]["ended"], false);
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
        let mut no = re(&p, refusal(42, failure, kind, false));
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
        // The author's new Ready at this head asks again, but ends no wait.
        give(&ctx, &ready(44, HEAD, Some(40))).await;
        let again = usize::from(failure != "stacked");
        assert_eq!(asked(&p).len(), 1 + again, "{failure}");
        assert_eq!(decisions(&p, "escalate").len(), 1);
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_wait_and_a_refused_request_are_renewed_when_main_moves() {
    let (p, _, ctx, _a) = queued(carries).await;
    let no = refusal(42, "stacked", "WAIT", false);
    give(&ctx, &re(&p, no)).await;
    queue(&p, None).await;
    give(&ctx, &status(43, MAIN)).await;
    // Only a move of `main` ends this wait, not another Ready.
    give(&ctx, &ready(43, HEAD, Some(40))).await;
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
    assert_eq!(row::saved(&ctx).await["routing"]["land"]["state"], "Queued");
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
    let file = HostFile::new("landing");
    file.set("land_ask_seconds = 7\nlander_text_bytes = 64");
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    let _answering = p.answer_requests(&unit).await;
    let d = file.start(lands());
    let play = async |m: &Message| assert_eq!(d.handle(&ctx, m).await, Handled::Done);
    play(&m).await;
    // Bad values keep the last good ones.
    file.set("land_ask_seconds = 0\nlander_text_bytes = 1");
    play(&receipt(&asks(&p)[0], 41, NEON, "clean")).await;
    assert_eq!(asked(&p).len(), 1);

    // The kept copy is masked and cut, so a raised bound cannot show more.
    let mut no = re(&p, refusal(42, "unresolved", "BLOCKED", false));
    no.body["line"] = json!(format!("token=abc123 {}", "x".repeat(200)));
    play(&no).await;
    queue(&p, None).await;
    file.set("lander_text_bytes = 1000");
    play(&status(43, MAIN)).await;
    let kept = format!("[redacted] {}…", "x".repeat(50));
    let row = row::saved(&ctx).await;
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

#[tokio::test]
async fn the_wait_for_a_reply_is_short_and_the_ask_outlasts_it() {
    let file = HostFile::new("landing-wait");
    file.set("land_ask_seconds = 7");
    let (p, _, ctx, m) = issue_12().await;
    let d = file.start(lands());
    let mut turn = std::pin::pin!(d.handle(&ctx, &m));
    tokio::select! {
        biased;
        end = &mut turn => panic!("{end:?}"),
        _ = p.hub.until(|_| !asked(&p).is_empty()) => (),
    }
    p.clock.advance(chrono::Duration::seconds(6));
    assert!(futures::poll!(&mut turn).is_pending());
    p.clock.advance(chrono::Duration::seconds(1));
    assert_eq!(turn.await, Handled::Done);
    let ask = asked(&p).remove(0).env;
    assert_eq!((ask.until.unwrap() - ask.time).num_days(), 14);
}

/// #3389: how long an ask is good is a live figure. It outlasts the day in
/// which the hub takes an id sent again for a repeat.
#[tokio::test]
async fn the_life_of_an_ask_follows_the_host_file() {
    let file = HostFile::new("landing-valid");
    for (text, seconds) in [
        ("land_valid_seconds = 172800", 172_800),
        // A bad value keeps the last good one.
        ("land_valid_seconds = 86400", 172_800),
        ("", 1_209_600),
    ] {
        file.set("land_valid_seconds = 172800");
        let (p, unit, ctx, m) = issue_12().await;
        let _a = p.answer_requests(&unit).await;
        let d = file.start(lands());
        file.set(text);
        assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
        let ask = asked(&p).remove(0).env;
        let life = ask.until.unwrap() - ask.time;
        assert_eq!(life.num_seconds(), seconds, "{text}");
    }
}

#[path = "landing_drops.rs"]
mod drops;
#[path = "landing_entries.rs"]
mod entries;
#[path = "landing_mended.rs"]
mod mended;
#[path = "landing_reconcile.rs"]
mod reconcile;
#[path = "landing_restored.rs"]
pub(super) mod restored;
#[path = "landing_silence.rs"]
pub(super) mod silence;
#[path = "landing_train.rs"]
mod train;
#[path = "landing_unrun.rs"]
mod unrun;

#[tokio::test]
async fn join_at_ready_keeps_the_review_and_sends_late_findings_back_once() {
    let (mut p, unit, ctx, m) = setup_route(14, true, false).await;
    revise(&p, "state", "doc.state.task.ready", |s| {
        s["labels"] = json!(["urgent"])
    })
    .await;
    let needs = json!(["pull-request", "merges", "no-hold"]);
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["review"]["rule"][0]["when"]["labels"] = json!(["urg?nt"]);
        r["flow"] = json!([{"id":"quick","when":{"labels":["urg*"]},
            "set":{"rev":12,"at":"20261220T090000Z","by":"operator","reason":"urgent"},
            "steps":{"join":{"needs":needs}}}]);
    })
    .await;
    let answering = p.answer_requests(&unit).await;
    upgrade(&p, 20);
    give(&ctx, &m).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    assert_eq!(
        asked(&p)[0].body["rule"],
        json!({"id":"quick","rev":12,"needs":needs})
    );
    queue(&p, asked(&p).first()).await;
    give(&ctx, &re(&p, stands(41, MAIN, "missing"))).await;
    let row = row::saved(&ctx).await;
    assert_eq!(row["routing"]["land"]["denied_at"], 0);
    assert!(row["routing"]["land"]["confirmed_rejection"].is_null());
    assert!(decisions(&p, "escalate").is_empty());
    upgrade(&p, 45);
    let mut finding = receipt(&asks(&p)[0], 46, NEON, "findings");
    finding.body["evidence"] = json!("P1 wrong result");
    inject(&p, &mut finding);
    give(&ctx, &finding).await;
    give(&ctx, &finding).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert_eq!(
        decisions(&p, "sendback")[0].body["rule"],
        "receipt-findings"
    );
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn without_flow_or_waivers_join_waits_for_clean_review_and_omits_rule() {
    let (p, _, _, _answering) = queued(|r| {
        r.as_object_mut().unwrap().remove("flow");
        r.as_object_mut().unwrap().remove("waivers");
    })
    .await;
    assert_eq!(asked(&p)[0].body, json!({}));
}

#[tokio::test]
async fn a_staffed_task_waits_for_state_to_fold_the_removal_of_urgent() {
    let (mut p, unit, ctx, ready) = setup_route(14, true, false).await;
    let state = p.connect("state");
    let key = "doc.state.task.demo.12";
    let mut old = state
        .doc_get("doc.state.task.ready")
        .await
        .unwrap()
        .unwrap()
        .value;
    old["labels"] = json!(["urgent"]);
    revise(&p, "state", "doc.state.task.ready", |d| {
        d["issue"] = json!(1)
    })
    .await;
    state.doc_create(key, old).await.unwrap();
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["flow"] =
            json!([{"id":"urgent","when":{"labels":["urgent"]},"steps":{"join":{"needs":[]}}}]);
    })
    .await;
    let _a = p.answer_requests(&unit).await;
    upgrade(&p, 30);
    let mut removed = event("forge/evt.forge.issue.v1.examples/ok/labelled", 8);
    removed.env.id = "urgent-removed".into();
    removed.env.about.as_mut().unwrap().repo = Some("demo".into());
    removed.body["number"] = json!(12);
    removed.body["names"][2] = json!("risk:sensitive");
    give(&ctx, &removed).await;
    give(&ctx, &ready).await;
    assert!(asks(&p).is_empty() && asked(&p).is_empty());
    revise(&p, "state", key, |s| {
        s["folded"] = json!({"place":8,"id":removed.env.id});
        s["labels"] = json!([]);
    })
    .await;
    let wake = crate::late_state::woken(&p, &ctx).await;
    give(&ctx, &wake).await;
    assert_eq!((asks(&p).len(), asked(&p).len()), (1, 0));
    keeps_contracts(&mut p, &unit);
}

// Retain the actual receipt in EVT, but save both forms as Missing as the
// older reader did when the lander gave no writer details.
async fn legacy_rejection(p: &Player, ctx: &Ctx, receipt: &str) -> Message {
    upgrade(p, 41);
    let mut status = re(p, stands(0, MAIN, receipt));
    status.env.id = format!("legacy-{receipt}");
    inject(p, &mut status);
    let seq = status.place.seq;
    give(ctx, &status).await;
    let request = status.body["request"].as_str().unwrap();
    row::edit(p, |row| {
        let land = &mut row["routing"]["land"];
        assert_eq!(land["missing"], seq);
        assert_eq!(land["denied_at"], seq);
        assert_eq!(land["confirmed_rejection"].is_null(), receipt == "missing");
        land.as_object_mut().unwrap().remove("confirmed_rejection");
        land["review_rejection"] = json!({"seq":seq,"origin":land["origins"]["missing"]});
        let heard = &mut row["refusals"]["heard"][request];
        assert_eq!(heard["seq"], seq);
        heard["what"]["Status"][0] = json!("Missing");
    })
    .await;
    status
}

#[tokio::test]
async fn a_plain_missing_receipt_cannot_authorize_an_operator_repeat() {
    let (p, _, ctx, _a) = queued(|_| ()).await;
    let missing = legacy_rejection(&p, &ctx, "missing").await;
    give(&ctx, &missing).await;
    let step = super::ask_again::step("missing-only", |_| ());
    let why = crate::step::refusal(super::ask_again::take(&lands(), &ctx, &step).await);
    assert!(why.contains("no review request stands"), "{why}");
}

#[tokio::test]
async fn a_waiver_after_a_console_refusal_starts_one_first_ask() {
    for (failure, kind, need) in [
        ("review", "BLOCKED", "reviewed"),
        ("blocked", "CONFLICT", "merges"),
    ] {
        let (mut p, unit, ctx, m) = setup_route(14, true, false).await;
        let _a = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        let no = names(refusal(42, failure, kind, false), "console-ask");
        give(&ctx, &no).await;
        assert!(row::saved(&ctx).await["routing"]["land"].is_null());
        assert!(asked(&p).is_empty());
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["flow"] = json!([{"id":"quick","steps":{"join":{"needs":[need]}}}]);
            waive_join(r, need);
        })
        .await;
        let edit = changed(43);
        for event in [&edit, &no, &edit] {
            give(&ctx, event).await;
            assert_eq!(asked(&p).len(), 1, "{need}");
            let row = row::saved(&ctx).await;
            assert_eq!(row["routing"]["land"]["prior"], "console-ask");
        }
        keeps_contracts(&mut p, &unit);
    }
}

pub(super) fn waive_join(r: &mut Value, need: &str) {
    r["waivers"] = json!({"once":{"repo":"demo","issue":12,"head":HEAD,
        "proof":need,"until":"20991230T120000Z",
        "set":{"rev":42,"at":"20261220T090000Z","by":"operator","reason":"urgent"}}});
}

#[tokio::test]
async fn removing_the_blocking_proof_renews_a_refused_ask_only_once() {
    for (failure, kind, need) in [
        ("review", "BLOCKED", "reviewed"),
        ("blocked", "CONFLICT", "merges"),
    ] {
        let (mut p, unit, ctx, _a) = queued(|_| ()).await;
        queue(&p, None).await;
        give(&ctx, &re(&p, refusal(42, failure, kind, false))).await;
        assert_eq!(asked(&p).len(), 1);
        revise(&p, "rules", "doc.rules.rules", |r| waive_join(r, need)).await;
        give(&ctx, &changed(43)).await;
        assert_eq!(asked(&p).len(), 2, "{need}");
        give(&ctx, &re(&p, refusal(44, failure, kind, false))).await;
        give(&ctx, &changed(45)).await;
        assert_eq!(asked(&p).len(), 2, "{need}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn an_unpublished_ask_reselects_its_row_at_the_same_rules_revision() {
    let (mut p, unit, ctx, m) = issue_12().await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["flow"] = json!([
            {"id":"first","when":{"labels":["urgent"]},"steps":{"join":{"needs":[]}}},
            {"id":"second","steps":{}}
        ]);
    })
    .await;
    revise(&p, "state", "doc.state.task.ready", |d| {
        d["labels"] = json!(["urgent"])
    })
    .await;
    let _a = p.answer_requests(&unit).await;
    // Let the candidate decision through, then stop before the land decision.
    p.hub.cut("evt.coordinator.decision", 1);
    assert!(matches!(lands().handle(&ctx, &m).await, Handled::Stuck(_)));
    assert_eq!(
        row::saved(&ctx).await["routing"]["land"]["rule"]["id"],
        "first"
    );
    revise(&p, "state", "doc.state.task.ready", |d| {
        d["labels"] = json!([])
    })
    .await;
    give(&ctx, &m).await;
    assert_eq!(asked(&p)[0].body["rule"]["id"], "second");
    keeps_contracts(&mut p, &unit);
}

/// On a route that sends nothing, ids already seen on record are not fetched
/// again, so total hub calls fall (#8563).
#[tokio::test]
async fn a_route_that_sends_nothing_reuses_ids_seen_on_record() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    queue(&p, None).await;
    give(&ctx, &re(&p, dropped(46))).await;

    let d = lands();
    let route = async |seq: u64| {
        let (counting, calls) = altered::counted(&ctx);
        assert_eq!(d.handle(&counting, &changed(seq)).await, Handled::Done);
        std::mem::take(&mut *calls.lock().unwrap())
    };
    let first = route(47).await;
    let second = route(48).await;

    let decision_fetches = |calls: &[String], event_id: &str| {
        let own = format!("fetch {event_id}");
        calls
            .iter()
            .filter(|call| call.starts_with("fetch ") && **call != own)
            .count()
    };
    let rule_reads = |calls: &[String]| {
        calls
            .iter()
            .filter(|call| *call == "doc_get doc.rules.rules")
            .count()
    };
    assert!(decision_fetches(&first, "event-47") >= 2, "{first:?}");
    assert_eq!(decision_fetches(&second, "event-48"), 0, "{second:?}");
    assert!(
        second.len() < first.len(),
        "first={}, second={}",
        first.len(),
        second.len()
    );
    // One for live tuning, one for the reading, and one for the inputs check.
    assert_eq!(rule_reads(&first), 3, "{first:?}");
    assert_eq!(rule_reads(&second), 3, "{second:?}");
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn stale_open_land_does_not_mask_new_head_wait() {
    let (mut p, unit, ctx, _a) = queued(|_| ()).await;
    let before = crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap();
    assert_eq!(before.on, "landing");
    assert_eq!(
        before.owed_by,
        hgl_ai_kit::wait::Debtor::Unit {
            name: "lander".into(),
            host: None,
        }
    );

    push(&ctx, 50).await;
    assert_tasks_covered(&ctx).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    let after = crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap();
    assert_eq!(after.on, "review");
    assert_eq!(
        after.owed_by,
        hgl_ai_kit::wait::Debtor::Seat(asks(&p)[1].env.recipient().unwrap())
    );
    keeps_contracts(&mut p, &unit);
}

/// Set up a tier-2 candidate for `demo#issue` (PR `pr_num`) ready to ask the lander.
async fn tier2_candidate(p: &Player, ctx: &Ctx, base_seq: u64, issue: u64, pr_num: u64) -> Message {
    labels(p, ctx, base_seq, "demo", issue, "ordinary").await;
    let mut w = writer(base_seq + 1);
    w.body["id"] = json!(format!("20261220T0900{issue:02}Z-w"));
    for key in ["seat", "task"] {
        w.body[key]["repo"] = json!("demo");
        w.body[key]["issue"] = json!(issue);
    }
    w.env.about = None;
    give(ctx, &w).await;
    let at = |mut m: Message| {
        let a = m.env.about.as_mut().unwrap();
        a.repo = Some("demo".into());
        a.pr = Some(pr_num);
        m
    };
    give(ctx, &at(pr(base_seq + 2, "unlabelled", HEAD, None))).await;
    give(
        ctx,
        &at(pr(base_seq + 3, "opened-with-files", HEAD, Some(issue))),
    )
    .await;
    give(ctx, &at(pr(base_seq + 4, "read", HEAD, None))).await;
    let mut r = ready(base_seq + 5, HEAD, Some(pr_num));
    r.env.about.as_mut().unwrap().issue = Some(issue);
    r.body = json!({"text": "Ready"});
    r
}

/// A non-hub error out of `route` (here a land reply with a wrong id) holds only its
/// own task (`demo#7`), writes `on: "fault"` owed by the operator (`Retry`, then `Alarm`
/// after `step_tries` tries), and lets an event of `demo#8` proceed.
#[tokio::test]
async fn a_land_reply_with_a_wrong_id_holds_demo_7_and_handles_demo_8() {
    use hgl_ai_kit::{
        Clock, Level,
        wait::{Debtor, Then},
    };
    let (mut p, unit, ctx) = prepared().await;
    let ready_7 = tier2_candidate(&p, &ctx, 10, 7, 47).await;
    let ready_8 = tier2_candidate(&p, &ctx, 20, 8, 48).await;

    let wrong_reply = || {
        let mut msg = event("lander/evt.lander.status.v1.examples/ok/ready", 1);
        msg.env.kind = "reply.lander.land".into();
        msg.env.sender = "lander".into();
        msg.body = Reply::done().body("wrong-id");
        let hub = altered::Altered::new(&ctx);
        *hub.kept.lock().unwrap() = Some(msg);
        let mut broken = ctx.clone();
        broken.hub = Arc::new(hub);
        broken
    };

    // 1. Lander replies with a wrong id for demo#7 -> holds demo#7 as `fault` (`Retry`).
    let done_7 = lands().handle(&wrong_reply(), &ready_7).await;
    assert_eq!(done_7, Handled::Done);
    assert_tasks_covered(&ctx).await;

    let w7 = crate::waiting::wait_of(&ctx, "demo", 7).await.unwrap();
    assert_eq!(w7.on, "fault");
    assert_eq!(w7.owed_by, Debtor::Operator);
    assert_eq!(w7.then, Then::Retry);
    assert_eq!(w7.tries, 0);
    assert!(w7.says.contains("land reply id mismatch"), "{}", w7.says);
    assert!(!w7.says.contains('\n'), "{}", w7.says);
    assert!(w7.until > p.clock.now());
    let (level, detail) = crate::open_binds(&ctx).await;
    assert_eq!(level, Level::Warn);
    assert!(detail.contains("demo#7"), "{detail}");
    assert!(detail.contains("land reply id mismatch"), "{detail}");

    // 2. An event of demo#8 is handled normally while demo#7 stays held.
    let answering = p.answer_requests(&unit).await;
    assert_eq!(lands().handle(&ctx, &ready_8).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    let w8 = crate::waiting::wait_of(&ctx, "demo", 8).await.unwrap();
    assert_eq!(w8.on, "landing");
    assert_eq!(
        w8.owed_by,
        Debtor::Unit {
            name: "lander".into(),
            host: None,
        }
    );
    let w7_still = crate::waiting::wait_of(&ctx, "demo", 7).await.unwrap();
    assert_eq!(w7_still.on, "fault");
    assert_eq!(w7_still.then, Then::Retry);
    assert!(answering.findings().is_empty());
    drop(answering);

    // 3. Second try still `Retry`; third try (`step_tries = 3`) switches to `Alarm`.
    //    `demo#7` is in `again::BIND`, so `waiting::due` emits no `wait-again` for it,
    //    and even a stale `wait-again` for `demo#7` leaves its `fault` record intact.
    let wait_agains_for = |p: &Player, issue: u64| -> Vec<Message> {
        all(p, "evt.coordinator.decision")
            .into_iter()
            .filter(|m| {
                m.body["rule"] == "wait-again"
                    && m.env.about.as_ref().and_then(|a| a.issue) == Some(issue)
            })
            .collect()
    };
    let deliver_demo_8_wait = async |p: &Player| {
        if let Some(wake) = wait_agains_for(p, 8).last() {
            assert_eq!(lands().handle(&ctx, wake).await, Handled::Done);
        }
    };
    for (wake_n, want_then, want_tries) in [(1, Then::Retry, 1), (2, Then::Alarm, 2)] {
        p.clock.advance(RETRY);
        let due = crate::binds_due(&p, &ctx, wake_n).await.remove(wake_n - 1);
        assert!(wait_agains_for(&p, 7).is_empty());
        deliver_demo_8_wait(&p).await;
        // A stale wait-again arriving while demo#7 is listed in again::BIND does not
        // clobber `fault` or reset `tries`.
        let mut stale = due.clone();
        stale.env.id = format!("stale-wait-{wake_n}");
        stale.body["rule"] = json!("wait-again");
        assert_eq!(lands().handle(&wrong_reply(), &stale).await, Handled::Done);
        assert_eq!(lands().handle(&wrong_reply(), &due).await, Handled::Done);
        assert_tasks_covered(&ctx).await;
        let w = crate::waiting::wait_of(&ctx, "demo", 7).await.unwrap();
        assert_eq!(w.on, "fault");
        assert_eq!(w.owed_by, Debtor::Operator);
        assert_eq!(w.then, want_then);
        assert_eq!(w.tries, want_tries);
        assert_eq!(w.since, w7.since);
        assert!(w.until > p.clock.now());
    }

    // 4. Once the lander replies with the right id, demo#7 recovers and clears its fault.
    p.clock.advance(RETRY);
    let due = crate::binds_due(&p, &ctx, 3).await.remove(2);
    deliver_demo_8_wait(&p).await;
    let answering = p.answer_requests(&unit).await;
    assert_eq!(lands().handle(&ctx, &due).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    let w7_done = crate::waiting::wait_of(&ctx, "demo", 7).await.unwrap();
    assert_eq!(w7_done.on, "landing");
    assert_eq!(crate::open_binds(&ctx).await.0, Level::Ok);
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

/// A non-hub error on the retry list write at the end of `route` holds its own task as
/// `fault`, while a `HubError` out of `route` stays `Stuck`.
#[tokio::test]
async fn a_malformed_land_list_holds_its_task_while_a_hub_error_stays_stuck() {
    use hgl_ai_kit::{
        Clock,
        wait::{Debtor, Then},
    };

    // 1. Malformed `doc.coordinator.asks` written after `req.lander.land` goes out makes
    //    `again::set(&LAND, ...)` fail with `serde_json::Error` (no `HubError`) -> held
    //    as `fault`, returns `Done`.
    let (p, _unit, ctx, m) = issue_12().await;
    let d = lands();
    let (done, ()) = tokio::join!(d.handle(&ctx, &m), async {
        p.hub
            .until(|h| h.stored().iter().any(|s| s.subject == "req.lander.land"))
            .await;
        p.connect("coordinator")
            .doc_create("doc.coordinator.asks", json!({"asks": [{}]}))
            .await
            .unwrap();
        p.clock.advance(chrono::Duration::seconds(31));
    });
    assert_eq!(done, Handled::Done);
    let w = crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap();
    assert_eq!(w.on, "fault");
    assert_eq!(w.owed_by, Debtor::Operator);
    assert_eq!(w.then, Then::Retry);
    assert!(w.until > p.clock.now());

    // 2. A `HubError` out of `route` stays `Stuck`.
    let (p, _unit, ctx, m) = issue_12().await;
    p.hub.cut("req.lander.land", 0);
    assert!(matches!(lands().handle(&ctx, &m).await, Handled::Stuck(_)));
}

#[tokio::test]
async fn open_land_and_main_wait_are_retry_and_routed_again_with_equal_decisions() {
    use futures::FutureExt;
    use hgl_ai_kit::wait::{Debtor, Then};

    let (mut p, unit, ctx, _a) = queued(carries).await;
    let look =
        chrono::Duration::seconds(hgl_ai_coordinator::Tuning::default().wait_look_seconds as i64);
    let wait_agains = |p: &Player| -> Vec<Message> {
        all(p, "evt.coordinator.decision")
            .into_iter()
            .filter(|m| m.body["rule"] == "wait-again")
            .collect()
    };
    let other_decisions = |p: &Player| -> Vec<(String, Value)> {
        all(p, "evt.coordinator.decision")
            .into_iter()
            .filter(|m| m.body["rule"] != "wait-again")
            .map(|m| (m.env.id, m.body))
            .collect()
    };

    // 1. Open land step is Retry with until = now + wait_look_seconds.
    let w_land = crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap();
    assert_eq!(w_land.on, "landing");
    assert_eq!(w_land.then, Then::Retry);
    assert_eq!(
        w_land.owed_by,
        Debtor::Unit {
            name: "lander".into(),
            host: None,
        }
    );
    let before_land = other_decisions(&p);
    p.clock.set(w_land.until);
    hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    let wakes = wait_agains(&p);
    assert_eq!(wakes.len(), 1);
    give(&ctx, &wakes[0]).await;
    assert_tasks_covered(&ctx).await;
    assert_eq!(other_decisions(&p), before_land);
    assert_eq!(asked(&p).len(), 1);
    let w_land_after = crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap();
    assert_eq!(w_land_after.on, "landing");
    assert_eq!(w_land_after.since, w_land.since);
    assert_eq!(w_land_after.tries, 1);
    assert_eq!(w_land_after.until, w_land.until + look);

    // 2. Refusal waiting for `main` to move writes `on: "main"`, `Then::Retry`.
    let no = refusal(42, "stacked", "WAIT", false);
    give(&ctx, &re(&p, no)).await;
    queue(&p, None).await;
    assert_tasks_covered(&ctx).await;
    let w0 = crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap();
    assert_eq!(w0.on, "main");
    assert_eq!(w0.then, Then::Retry);
    assert_eq!(
        w0.owed_by,
        Debtor::Unit {
            name: "lander".into(),
            host: None,
        }
    );
    assert_eq!(w0.tries, 0);

    // 3. Parked twice at one place: watcher wakes at each `until`, routes the
    //    task again, bumps `tries`, keeps `since`, and leaves other decisions equal.
    let before_main = other_decisions(&p);
    let d = lands();
    let mut watch = Box::pin(hgl_ai_coordinator::watch(
        ctx.hub.clone(),
        Live::default(),
        Default::default(),
    ));
    assert!(watch.as_mut().now_or_never().is_none());
    let mut prev_until = w0.until;
    for tries in [1u32, 2u32] {
        p.clock.set(prev_until);
        assert!(watch.as_mut().now_or_never().is_none());
        let wakes = wait_agains(&p);
        assert_eq!(wakes.len(), 1 + tries as usize);
        let wake = wakes.last().unwrap().clone();
        let _ = d.kept.take_judged();
        assert_eq!(d.handle(&ctx, &wake).await, Handled::Done);
        assert!(d.kept.take_judged().routed >= 1);
        assert_tasks_covered(&ctx).await;
        assert_eq!(other_decisions(&p), before_main);
        assert_eq!(asked(&p).len(), 1);
        let w = crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap();
        assert_eq!(w.on, "main");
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

    // 4. Once `main` moves, a fresh land ask goes out and wait returns to `landing`.
    give(&ctx, &status(44, LATER)).await;
    assert_eq!(asked(&p).len(), 2);
    let w_done = crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap();
    assert_eq!(w_done.on, "landing");
    assert_eq!(w_done.then, Then::Retry);
    keeps_contracts(&mut p, &unit);
}
