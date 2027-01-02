//! A gate that was not run is asked for again by the coordinator itself, by
//! the operator's word, or by a new Ready of the same head (#3908).
use super::*;
use hgl_ai_kit::{
    Level,
    way::{Override, WayOutcome},
};
use std::collections::BTreeSet;

fn told(p: &Player) -> Vec<String> {
    let said = decisions(p, "escalate").into_iter();
    said.map(|m| m.body["reason"].as_str().unwrap().to_owned())
        .collect()
}
/// What `why` shows of each wait.
fn waits(p: &Player) -> Vec<String> {
    let mut said = decisions(p, "park");
    said.retain(|m| m.body["rule"] == "not-run");
    said.iter()
        .map(|m| m.body["reason"].as_str().unwrap().to_owned())
        .collect()
}
async fn health(ctx: &Ctx, d: &Dispatch) -> (Level, String) {
    let mut checks = d.checks(ctx).await;
    checks.retain(|c| c.name == "not-run");
    let check = checks.pop().unwrap();
    (check.level, check.detail)
}
fn seconds(n: i64) -> chrono::Duration {
    chrono::Duration::seconds(n)
}
/// The lander ends the newest ask, since its gate was not run.
async fn ends(p: &Player, ctx: &Ctx, seq: u64) {
    let no = re(p, no_gate(seq));
    queue(p, None).await;
    // The second is the same event again, or one after a restart.
    give(ctx, &no).await;
    give(ctx, &no).await;
}
/// Run the watch until it wakes the change, and hand the wake over.
async fn woken(p: &Player, ctx: &Ctx, n: usize) {
    let all = || {
        let mut found = decisions(p, "again");
        found.retain(|m| m.body["rule"] == "land-again");
        found
    };
    let watch = tokio::spawn(hgl_ai_coordinator::watch(
        ctx.hub.clone(),
        Default::default(),
        Default::default(),
    ));
    p.hub.until(|_| all().len() >= n).await;
    watch.abort();
    give(ctx, all().last().unwrap()).await;
}
/// Reach the last try, which is still in the lander's queue.
async fn last_try(p: &Player, ctx: &Ctx) {
    for (n, wait) in [60, 120, 240].into_iter().enumerate() {
        ends(p, ctx, 42 + 2 * n as u64).await;
        p.clock.advance(seconds(wait));
        give(ctx, &changed(43 + 2 * n as u64)).await;
        assert_eq!(asked(p).len(), n + 2);
        assert!(told(p).is_empty());
    }
}

/// Every try fails until none is left.
async fn used_up(p: &Player, ctx: &Ctx) {
    last_try(p, ctx).await;
    ends(p, ctx, 48).await;
}

async fn longer_wait(p: &Player, seq: u64) -> Message {
    revise(p, "rules", "doc.rules.rules", |r| {
        r["stall_limits"]["not_run_wait"] = json!("5m");
    })
    .await;
    let rules = p.connect("rules");
    let doc = rules.doc_get("doc.rules.rules").await.unwrap().unwrap();
    let mut event = changed(seq);
    event.env.id = format!("rules-rev-{}", doc.revision.0);
    event.body["revision"] = json!(doc.revision.0);
    event.body["keys"] = json!(["stall_limits.not_run_wait"]);
    event
}

/// No try is left: the record names the author and the operator's command.
async fn dead_end(ctx: &Ctx, author: Value) {
    let wait = crate::waiting::wait_of(ctx, "demo", 12).await.unwrap();
    assert_eq!(wait.on, "new-head", "{}", wait.says);
    let author = serde_json::from_value(author).unwrap();
    assert_eq!(wait.owed_by, hgl_ai_kit::wait::Debtor::Seat(author));
    let way = "hgl-ai coordinator override step demo#12 land --reason TEXT";
    assert_eq!(wait.way.as_deref(), Some(way));
}

fn implementor_seat() -> Value {
    json!({"kind":"worker","role":"impl","repo":"demo","issue":12})
}

fn controller_note(p: &Player) -> Message {
    let notes = all(p, "note.escalate");
    assert_eq!(notes.len(), 1);
    let note = notes.into_iter().next().unwrap();
    assert_eq!(note.env.to.as_deref(), Some("controller"));
    note
}

#[tokio::test]
async fn each_try_waits_twice_as_long_and_then_the_controller_is_told_once() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    for (n, wait) in [60, 120, 240].into_iter().enumerate() {
        ends(&p, &ctx, 42 + 2 * n as u64).await;
        assert_eq!(waits(&p).len(), n + 1);
        let said = waits(&p).pop().unwrap();
        assert!(
            said.starts_with("nothing runs: the gate was not run"),
            "{said}"
        );
        assert!(said.ends_with(&format!("try {} of 3", n + 1)), "{said}");
        let (level, detail) = health(&ctx, &lands()).await;
        assert_eq!(level, Level::Ok);
        assert!(
            detail.contains("nothing runs for demo#12 until"),
            "{detail}"
        );
        // No event asks before the time.
        p.clock.advance(seconds(wait - 1));
        give(&ctx, &changed(43 + 2 * n as u64)).await;
        assert_eq!(asked(&p).len(), n + 1);
        p.clock.advance(seconds(1));
        woken(&p, &ctx, n + 1).await;
        assert_eq!(asked(&p).len(), n + 2);
        assert!(!health(&ctx, &lands()).await.1.contains("nothing runs"));
    }
    ends(&p, &ctx, 48).await;
    assert_eq!((told(&p).len(), asked(&p).len()), (1, 4));
    let note = controller_note(&p);
    dead_end(&ctx, implementor_seat()).await;
    let revised = longer_wait(&p, 49).await;
    p.clock.advance(seconds(86_400));
    // Each delivery opens a fresh dispatch over the saved pool.
    for event in [&revised, &revised, &changed(50)] {
        give(&ctx, event).await;
        assert_eq!((told(&p).len(), asked(&p).len()), (1, 4));
        assert_eq!(controller_note(&p).env.id, note.env.id);
    }
    let said = told(&p);
    let hand = "hgl-ai coordinator override step demo#12 land --reason TEXT";
    for part in [&build(48), "no builder", "again 3 times", hand] {
        assert!(said[0].contains(part), "{part}: {}", said[0]);
    }
    // No review was asked for again, and each step took the last one's place.
    assert_eq!(asks(&p).len(), 1);
    let steps = decisions(&p, "land");
    for pair in steps.windows(2) {
        assert_eq!(pair[1].body["supersedes"], json!(pair[0].env.id));
    }

    // A moved `main` still asks at once, but nobody is told a second time.
    give(&ctx, &status(51, LATER)).await;
    assert_eq!(asked(&p).len(), 5);
    ends(&p, &ctx, 52).await;
    p.clock.advance(seconds(86_400));
    give(&ctx, &changed(53)).await;
    assert_eq!((told(&p).len(), asked(&p).len()), (1, 5));
    dead_end(&ctx, implementor_seat()).await;
    keeps_contracts(&mut p, &unit);
}

/// A control seat's own task has no implementor, so its topic owes the new head. Once
/// an implementor is bound, the change is that one's.
#[tokio::test]
async fn a_dead_end_is_owed_by_the_seat_that_wrote_the_change() {
    let topic = json!({"kind":"topic","name":"designer","repo":"demo","issue":12});
    for bound in [false, true] {
        let (p, _unit, ctx, _) = setup_candidate(14, true, false, Some(MAIN), None).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            carries(r);
            let seats = r["seat"].as_array_mut().unwrap();
            seats.push(json!({"name":"designer","role":"designer",
                "account":"codex-b","model":"gpt-6.2-sol"}));
        })
        .await;
        let _answering = p.answer_requests(&UNIT).await;
        let mut w = writer(7);
        w.body["family"] = json!("gpt");
        w.body["seat"] = topic.clone();
        w.body["role"] = json!("designer");
        give(&ctx, &w).await;
        give(&ctx, &ready(8, HEAD, Some(40))).await;
        give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
        queue(&p, asked(&p).first()).await;
        if bound {
            implementor(&p, 12).await;
        }
        used_up(&p, &ctx).await;
        let author = if bound {
            implementor_seat()
        } else {
            topic.clone()
        };
        dead_end(&ctx, author).await;
    }
}

/// With no controller the operator owes a seat first. With one, the dead end shows.
#[tokio::test]
async fn a_dead_end_that_nobody_was_told_of_waits_for_a_controller_seat() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    last_try(&p, &ctx).await;
    let mut seats = json!(null);
    revise(&p, "rules", "doc.rules.rules", |r| {
        seats = r["seat"].clone();
        let all = r["seat"].as_array_mut().unwrap();
        all.retain(|s| s["role"] != "controller");
    })
    .await;
    ends(&p, &ctx, 48).await;
    let wait = crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap();
    assert_eq!(wait.on, "controller-seat");
    assert_eq!(wait.owed_by, hgl_ai_kit::wait::Debtor::Operator);
    revise(&p, "rules", "doc.rules.rules", |r| r["seat"] = seats).await;
    give(&ctx, &changed(49)).await;
    dead_end(&ctx, implementor_seat()).await;
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_unsent_controller_note_is_recovered_after_a_rules_edit() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    last_try(&p, &ctx).await;
    let no = re(&p, no_gate(48));
    queue(&p, None).await;
    let dispatch = Dispatch {
        notes: pre_upgrade().notes,
        ..lands()
    };
    assert_eq!(dispatch.handle(&ctx, &no).await, Handled::Done);
    let decision = decisions(&p, "escalate").pop().unwrap();
    assert!(all(&p, "note.escalate").is_empty());
    legacy_alert(&p).await;

    let revised = longer_wait(&p, 49).await;
    for _ in 0..2 {
        give(&ctx, &revised).await;
        assert_eq!((told(&p).len(), asked(&p).len()), (1, 4));
        assert_eq!(
            controller_note(&p).env.id,
            format!("note-{}", decision.env.id)
        );
    }
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_unpublished_alert_goes_to_the_new_controller() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    last_try(&p, &ctx).await;
    let no = re(&p, no_gate(48));
    queue(&p, None).await;
    p.hub.cut("evt.coordinator.decision", 0);
    assert!(matches!(lands().handle(&ctx, &no).await, Handled::Stuck(_)));
    assert!(told(&p).is_empty());
    assert!(all(&p, "note.escalate").is_empty());
    legacy_alert(&p).await;

    revise(&p, "rules", "doc.rules.rules", |r| {
        change_controllers(r, "renamed");
    })
    .await;
    let restarted = Dispatch {
        notes: Arc::new(Inbox),
        ..lands()
    };
    let revised = changed(49);
    for event in [&revised, &no, &revised] {
        assert_eq!(restarted.handle(&ctx, event).await, Handled::Done);
        assert_eq!(asked(&p).len(), 4);
        let said = decisions(&p, "escalate");
        let notes = all(&p, "note.escalate");
        assert_eq!((said.len(), notes.len()), (1, 1));
        assert_eq!(said[0].body["to"], "controller-2");
        assert_eq!(notes[0].env.to.as_deref(), Some("controller-2"));
        assert_eq!(notes[0].env.id, format!("note-{}", said[0].env.id));
    }
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_moved_main_asks_at_once_and_counts_as_a_try() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    ends(&p, &ctx, 42).await;
    give(&ctx, &changed(43)).await;
    assert_eq!(asked(&p).len(), 1);
    give(&ctx, &status(44, LATER)).await;
    assert_eq!(asked(&p).len(), 2);
    let mut no = re(&p, no_gate(45));
    no.body["main"] = json!(LATER);
    queue(&p, None).await;
    give(&ctx, &no).await;
    assert!(waits(&p).pop().unwrap().ends_with("try 2 of 3"));
    keeps_contracts(&mut p, &unit);
}

/// The operator's second case in #3908: the review of this head is there from
/// the round before.
#[tokio::test]
async fn a_new_ready_of_the_same_head_goes_straight_to_the_landing() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    used_up(&p, &ctx).await;
    assert_eq!(told(&p).len(), 1);
    let again = ready(50, HEAD, Some(40));
    for _ in 0..2 {
        give(&ctx, &again).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (5, 1));
        queue(&p, asked(&p).last()).await;
    }
    // It begins the count anew.
    ends(&p, &ctx, 51).await;
    assert!(waits(&p).pop().unwrap().ends_with("try 1 of 3"));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_gate_whose_request_the_builder_refused_is_asked_again_the_same_way() {
    let file = HostFile::new("not-run-tries");
    file.set("not_run_tries = 1");
    let (mut p, unit, ctx, _a) = queued(|r| {
        carries(r);
        r["stall_limits"]["not_run_wait"] = json!("5m");
    })
    .await;
    let d = file.start(lands());
    let done = async |m: &Message| assert_eq!(d.handle(&ctx, m).await, Handled::Done);
    let ends = async |seq| {
        let mut no = re(&p, no_gate(seq));
        no.body.as_object_mut().unwrap().remove("ids");
        queue(&p, None).await;
        done(&no).await;
    };
    ends(42).await;
    p.clock.advance(seconds(299));
    done(&changed(43)).await;
    assert_eq!(asked(&p).len(), 1);
    let shown = health(&ctx, &d).await.1;
    assert!(shown.starts_with("asked again after 300 s"), "{shown}");
    assert!(shown.contains("1 tries"), "{shown}");
    p.clock.advance(seconds(1));
    done(&changed(44)).await;
    assert_eq!((asked(&p).len(), told(&p).len()), (2, 0));
    ends(45).await;
    let said = told(&p);
    assert_eq!(said.len(), 1);
    assert!(
        said[0].contains("the builder refused its request"),
        "{}",
        said[0]
    );
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn the_tries_of_the_rules_count_and_a_change_needs_no_restart() {
    let file = HostFile::new("not-run-tries-rules");
    file.set("not_run_tries = 1");
    let (mut p, unit, ctx, _a) = queued(|r| {
        carries(r);
        r["stall_limits"]["not_run_tries"] = json!(3);
    })
    .await;
    let d = file.start(lands());
    let done = async |m: &Message| assert_eq!(d.handle(&ctx, m).await, Handled::Done);
    let ends = async |seq| {
        let no = re(&p, no_gate(seq));
        queue(&p, None).await;
        done(&no).await;
    };
    let shows = async |tries: &str| {
        let shown = health(&ctx, &d).await.1;
        assert!(shown.contains(tries), "{shown}");
    };
    ends(42).await;
    assert!(waits(&p).pop().unwrap().ends_with("try 1 of 3"));
    shows(" 3 tries").await;
    p.clock.advance(seconds(60));
    done(&changed(43)).await;
    assert_eq!((asked(&p).len(), told(&p).len()), (2, 0));

    revise(&p, "rules", "doc.rules.rules", |r| {
        r["stall_limits"]["not_run_tries"] = json!(2);
    })
    .await;
    shows(" 2 tries").await;
    ends(44).await;
    assert!(waits(&p).pop().unwrap().ends_with("try 2 of 2"));
    p.clock.advance(seconds(120));
    done(&changed(45)).await;
    assert_eq!((asked(&p).len(), told(&p).len()), (3, 0));
    ends(46).await;
    let said = told(&p);
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("again 2 times"), "{}", said[0]);

    revise(&p, "rules", "doc.rules.rules", |r| {
        let stall = r["stall_limits"].as_object_mut().unwrap();
        stall.remove("not_run_tries");
    })
    .await;
    shows(" 1 tries").await;
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_cut_at_each_write_of_a_wait_and_its_end_gives_one_ask() {
    let mut cuts = 0;
    for point in [
        POOL,
        "doc.coordinator.asks",
        "evt.coordinator.decision",
        "req.lander.land",
    ] {
        for due in [false, true] {
            for after in 0.. {
                let (mut p, unit, ctx, _a) = queued(carries).await;
                let no = re(&p, no_gate(42));
                queue(&p, None).await;
                let mut m = no;
                if due {
                    give(&ctx, &m).await;
                    p.clock.advance(seconds(60));
                    m = changed(43);
                }
                p.hub.cut(point, after);
                if lands().handle(&ctx, &m).await == Handled::Done {
                    break;
                }
                cuts += 1;
                give(&ctx, &m).await;
                let last = usize::from(due) + 1;
                let ids: BTreeSet<_> = asked(&p).into_iter().map(|m| m.env.id).collect();
                assert_eq!(ids.len(), last, "{point} {after}");
                assert_eq!(decisions(&p, "land").len(), last, "{point} {after}");
                assert_eq!((waits(&p).len(), told(&p).len()), (1, 0));
                keeps_contracts(&mut p, &unit);
            }
        }
    }
    assert!(cuts >= 6, "{cuts}");
}

pub(super) fn wants(id: &str, pr: u64, head: &str) -> Message {
    let e = json!({
        "env":{"id":id,"kind":"req.coordinator.override","v":2,"time":"20261218T170000Z",
            "sender":"operator","until":"20261218T170500Z"},
        "body":{"way":"step","item":{"repo":"demo","issue":12,"pr":pr,"head":head},
            "value":{"step":"land"},"reason":"the disk is free again"}
    });
    Message::decode(&serde_json::to_vec(&e).unwrap(), Place::new("REQ", 1)).unwrap()
}
async fn aside(ctx: &Ctx, m: &Message) -> Result<Vec<String>, String> {
    let ov: Override = serde_json::from_value(m.body.clone()).unwrap();
    match lands().way(ctx, m, &ov).await {
        WayOutcome::Done(done) => Ok(done.set_aside),
        WayOutcome::Refused(why) => Err(why),
    }
}
pub(super) async fn take(ctx: &Ctx, m: &Message) -> Result<(), String> {
    let aside = aside(ctx, m).await?;
    assert!(aside.is_empty(), "{aside:?}");
    Ok(())
}

#[tokio::test]
async fn the_operator_asks_for_the_landing_again_without_a_new_review() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    let why = take(&ctx, &wants("ov-1", 40, HEAD)).await.unwrap_err();
    assert!(why.contains("in the queue of the lander"), "{why}");
    used_up(&p, &ctx).await;
    for (pr, head) in [(40, NEXT), (41, HEAD)] {
        let why = take(&ctx, &wants("ov-2", pr, head)).await.unwrap_err();
        assert!(why.contains(&format!("it is #40 at {HEAD}")), "{why}");
    }
    assert_eq!(asked(&p).len(), 4);

    let ask = wants("ov-3", 40, HEAD);
    take(&ctx, &ask).await.unwrap();
    queue(&p, asked(&p).last()).await;
    // The same request is the same step.
    take(&ctx, &ask).await.unwrap();
    assert_eq!((asked(&p).len(), asks(&p).len()), (5, 1));
    let step = decisions(&p, "land").pop().unwrap();
    assert_eq!(step.body["rule"], "override");
    assert_eq!(step.body["override"], json!({"request":"ov-3"}));
    let reason = step.body["reason"].as_str().unwrap();
    assert!(
        reason.ends_with("the operator: the disk is free again"),
        "{reason}"
    );
    // Its tries are counted anew.
    ends(&p, &ctx, 60).await;
    assert!(waits(&p).pop().unwrap().ends_with("try 1 of 3"));
    keeps_contracts(&mut p, &unit);
}

/// An open question holds back each try but the operator's own (#4503).
#[tokio::test]
async fn a_step_lands_a_change_that_a_question_to_the_owner_holds() {
    use crate::question::{answer, ask};
    let (mut p, unit, ctx, _a) = queued(carries).await;
    ends(&p, &ctx, 42).await;
    ask(&p, "q-0123abcd", Some("demo#12")).await;
    p.clock.advance(seconds(60));
    give(&ctx, &changed(43)).await;
    assert_eq!(asked(&p).len(), 1);

    let named = aside(&ctx, &wants("ov-1", 40, HEAD)).await.unwrap();
    assert!(named[0].contains("q-0123abcd"), "{named:?}");
    assert_eq!((asked(&p).len(), asks(&p).len()), (2, 1));
    // It was that one step. The next try waits for the answer again.
    queue(&p, asked(&p).last()).await;
    ends(&p, &ctx, 44).await;
    p.clock.advance(seconds(60));
    give(&ctx, &changed(45)).await;
    assert_eq!(asked(&p).len(), 2);
    answer(&p, "q-0123abcd", "answered").await;
    // The wait of a gate that was not run begins once nothing holds it.
    give(&ctx, &changed(46)).await;
    assert_eq!(asked(&p).len(), 2);
    p.clock.advance(seconds(60));
    give(&ctx, &changed(47)).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (3, 1));
    keeps_contracts(&mut p, &unit);
}

/// The gate of the change failed, or a red train sent it back (#6624). Its author holds that
/// the fault was elsewhere and says Ready again.
#[tokio::test]
async fn after_a_failed_gate_a_new_ready_asks_once_more() {
    for failure in ["build_failed", "checks_failed"] {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        for (n, seq) in [42, 52].into_iter().enumerate() {
            let failed = re(&p, refusal(seq, failure, "BLOCKED", false));
            queue(&p, None).await;
            for m in [&failed, &failed, &changed(seq + 1)] {
                give(&ctx, m).await;
            }
            // The author is told, and nothing asks by itself.
            assert_eq!(all(&p, "note.sendback").len(), n + 1, "{failure}");
            assert_eq!(asked(&p).len(), n + 1, "{failure}");

            for _ in 0..2 {
                give(&ctx, &again(seq + 2)).await;
                assert_eq!((asked(&p).len(), asks(&p).len()), (n + 2, 1));
                queue(&p, asked(&p).last()).await;
            }
            give(&ctx, &changed(seq + 3)).await;
            assert_eq!(asked(&p).len(), n + 2, "{failure}");
        }
        assert_eq!(on(asked(&p).last().unwrap()).2.as_deref(), Some(HEAD));
        // The author is not told to wait for a new head.
        let mut parked = decisions(&p, "park").into_iter();
        assert!(!parked.any(|m| m.body["reason"].to_string().contains("sent back by")));
        assert!(told(&p).is_empty(), "{:?}", told(&p));
        keeps_contracts(&mut p, &unit);
    }
}

/// One more Ready of the same head.
fn again(seq: u64) -> Message {
    let mut m = ready(seq, HEAD, Some(40));
    m.env.id = format!("ready-{seq}");
    m
}

/// The gate of the change has failed at EVT 42, and its author has the note.
async fn gate_failed() -> (Player, UnitToml, Ctx, Answering) {
    let (p, unit, ctx, a) = queued(carries).await;
    let failed = re(&p, refusal(42, "build_failed", "BLOCKED", false));
    queue(&p, None).await;
    give(&ctx, &failed).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
    (p, unit, ctx, a)
}

/// Another change landed, so `main` has moved.
async fn other_landed(ctx: &Ctx, seq: u64) {
    let mut other = landed(seq);
    other.env.about.as_mut().unwrap().pr = Some(41);
    other.env.about.as_mut().unwrap().issue = Some(13);
    other.env.about.as_mut().unwrap().head = Some(NEXT.into());
    for key in ["merge_commit", "resulting_main"] {
        other.body["merge"][key] = json!(LATER);
    }
    give(ctx, &other).await;
}

/// Cut at each write of it, a new Ready asks once. An ordinary event can come before the
/// next try.
#[tokio::test]
async fn a_cut_at_each_write_of_one_more_ask_is_finished_once() {
    for (point, least) in [(POOL, 3), ("evt.coordinator.decision", 1)] {
        let mut cuts = 0;
        for after in 0.. {
            let (mut p, unit, ctx, _a) = gate_failed().await;
            p.hub.cut(point, after);
            if lands().handle(&ctx, &again(50)).await == Handled::Done {
                break;
            }
            cuts += 1;
            let at = format!("{point} {after}");
            for m in [changed(51), again(50), changed(52)] {
                give(&ctx, &m).await;
            }
            let ids: BTreeSet<_> = asked(&p).into_iter().map(|m| m.env.id).collect();
            assert_eq!(ids.len(), 2, "{at}");
            assert_eq!(decisions(&p, "land").len(), 2, "{at}");
            assert_eq!(all(&p, "note.sendback").len(), 1, "{at}");
            keeps_contracts(&mut p, &unit);
        }
        assert!(cuts >= least, "{point}: {cuts}");
    }
}

/// The author's Ready can come here before the failure that it answers, and answers no other.
#[tokio::test]
async fn a_ready_that_overtakes_the_failed_gate_asks_once_more() {
    for early in [false, true] {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        let failed = re(&p, refusal(42, "build_failed", "BLOCKED", false));
        queue(&p, None).await;
        let mut events = [failed, again(50)];
        if early {
            events.reverse();
        }
        for m in events.iter().chain(&events) {
            give(&ctx, m).await;
        }
        assert_eq!(asked(&p).len(), 2, "{early}");
        let told = usize::from(!early);
        assert_eq!(all(&p, "note.sendback").len(), told, "{early}");
        // The next failure is newer than it.
        let failed = re(&p, refusal(52, "build_failed", "BLOCKED", false));
        for m in [&failed, &changed(53), &events[0], &events[1]] {
            give(&ctx, m).await;
        }
        assert_eq!(asked(&p).len(), 2, "{early}");
        assert_eq!(all(&p, "note.sendback").len(), told + 1, "{early}");
        keeps_contracts(&mut p, &unit);
    }
}

/// What is said of one pull request of a task says nothing of the next one's gate.
#[tokio::test]
async fn a_ready_says_nothing_of_the_gate_of_another_pull_request() {
    let (p, _, ctx, _a) = gate_failed().await;
    let on_41 = |mut m: Message| {
        m.env.id = format!("other-{}", m.place.seq);
        m.env.about.as_mut().unwrap().pr = Some(41);
        if m.body["pr"].is_u64() {
            m.body["pr"] = json!(41);
        }
        m
    };
    let failed = refusal(48, "build_failed", "BLOCKED", false);
    for m in [
        pr(44, "opened-with-files", HEAD, Some(12)),
        pr(45, "read", HEAD, Some(12)),
        pr(46, "unlabelled", HEAD, None),
        ready(47, HEAD, Some(41)),
        names(failed, "console-ask"),
    ] {
        lands().handle(&ctx, &on_41(m)).await;
    }
    give(&ctx, &again(50)).await;
    assert_eq!(asked(&p).len(), 2);
    let mut shut = pr(60, "merged", HEAD, None);
    shut.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-20T09:00:00Z"});
    give(&ctx, &shut).await;
    give(&ctx, &changed(61)).await;
    assert_eq!(asked(&p).len(), 2);
    let notes = all(&p, "note.sendback");
    assert_eq!(notes.len(), 2);
    assert_eq!(on(&notes[1]).1, Some(41));
}

/// A question to the owner held the send-back, so nobody was told.
#[tokio::test]
async fn a_failed_gate_that_was_never_sent_back_is_asked_for_again() {
    use crate::question::{answer, ask};
    let (mut p, unit, ctx, _a) = queued(carries).await;
    ask(&p, "q-0123abcd", Some("demo#12")).await;
    let failed = re(&p, refusal(42, "build_failed", "BLOCKED", false));
    queue(&p, None).await;
    for m in [failed, again(50)] {
        give(&ctx, &m).await;
    }
    assert_eq!(asked(&p).len(), 1);
    answer(&p, "q-0123abcd", "answered").await;
    give(&ctx, &changed(51)).await;
    assert_eq!(asked(&p).len(), 2);
    assert!(all(&p, "note.sendback").is_empty());
    keeps_contracts(&mut p, &unit);
}

/// An operator's gate can fail before the first Land step. Only a second Ready
/// answers it, even when neither event could cause an order at the time.
#[tokio::test]
async fn a_second_ready_answers_an_external_gate_before_the_first_land_step() {
    held_gate(Some(again(10)), Some(40)).await;
    held_gate(Some(ready(10, HEAD, None)), Some(40)).await;
    held_gate(Some(again(10)), None).await;
    held_gate(Some(ready(10, HEAD, None)), None).await;
    held_gate(None, Some(40)).await;
    held_gate(None, None).await;
}

async fn held_gate(first: Option<Message>, pr_at_50: Option<u64>) {
    use crate::question::{answer, ask};
    let second = first.is_some();
    for early in [false, true] {
        let (mut p, unit, ctx, _) = setup_route(14, true, false).await;
        let _a = p.answer_requests(&unit).await;
        if let Some(m) = &first {
            give(&ctx, m).await;
        }
        ask(&p, "q-0123abcd", Some("demo#12")).await;
        if second {
            give(&ctx, &receipt(&asks(&p)[0], 15, NEON, "clean")).await;
        }
        let failed = refusal(20, "build_failed", "BLOCKED", false);
        let mut events = [names(failed, "console-ask"), ready(50, HEAD, pr_at_50)];
        if early {
            events.reverse();
        }
        for m in &events {
            give(&ctx, m).await;
        }
        let row = row::saved(&ctx).await;
        assert!(row["routing"]["land"].is_null());
        assert!(row["routing"]["sendback"].is_null());
        assert!(asked(&p).is_empty() && all(&p, "note.sendback").is_empty());

        answer(&p, "q-0123abcd", "answered").await;
        for seq in [60, 61] {
            give(&ctx, &changed(seq)).await;
        }
        assert_eq!(asked(&p).len(), usize::from(second), "{second} {early}");
        assert_eq!(all(&p, "note.sendback").len(), usize::from(!second));
        if !second {
            assert_eq!(decisions(&p, "sendback")[0].body["rule"], "gate-failed");
        }
        keeps_contracts(&mut p, &unit);
    }
}

/// The operator's step does not speak of a failed gate (#6651). It is refused, and the
/// send-back stands as it was until the author's Ready.
#[tokio::test]
async fn a_step_after_a_failed_gate_is_refused_and_changes_nothing() {
    let (mut p, unit, ctx, _a) = gate_failed().await;
    let before = row::saved(&ctx).await["routing"].clone();
    assert_eq!(before["sendback"]["sent"], true);
    let why = take(&ctx, &wants("ov-1", 40, HEAD)).await.unwrap_err();
    assert!(why.contains("one more Ready"), "{why}");
    assert_eq!(row::saved(&ctx).await["routing"], before);
    give(&ctx, &changed(45)).await;
    assert_eq!(asked(&p).len(), 1);
    give(&ctx, &again(50)).await;
    assert_eq!(asked(&p).len(), 2);
    keeps_contracts(&mut p, &unit);
}

/// No Ready says of findings that the fault was elsewhere. The author gets them with the
/// failure.
#[tokio::test]
async fn findings_beside_a_failed_gate_still_go_back() {
    let (mut p, unit, ctx, m) = setup_route(14, true, false).await;
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    // An operator's ask fails before the review is over.
    let failed = refusal(20, "build_failed", "BLOCKED", false);
    give(&ctx, &names(failed, "console-ask")).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
    give(&ctx, &receipt(&asks(&p)[0], 43, NEON, "findings")).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
    let again = again(50);
    for m in [&again, &again, &changed(51)] {
        give(&ctx, m).await;
    }
    assert!(asked(&p).is_empty());
    let notes = all(&p, "note.sendback");
    assert_eq!(notes.len(), 2);
    let text = notes[1].body["text"].as_str().unwrap();
    assert!(text.contains("Findings from"), "{text}");
    assert!(text.contains("The gate failed"), "{text}");
    keeps_contracts(&mut p, &unit);
}

/// The rest of the train landed since, so `main` has moved. The send-back stands until the
/// author's Ready, and that asks once.
#[tokio::test]
async fn a_new_ready_after_a_failed_gate_counts_on_a_later_main() {
    let (mut p, unit, ctx, _a) = gate_failed().await;
    other_landed(&ctx, 43).await;
    give(&ctx, &changed(44)).await;
    assert_eq!(asked(&p).len(), 1);
    let again = ready(50, HEAD, Some(40));
    for _ in 0..2 {
        give(&ctx, &again).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (2, 1));
        queue(&p, asked(&p).last()).await;
    }
    assert_eq!(all(&p, "note.sendback").len(), 1);
    keeps_contracts(&mut p, &unit);
}

/// Neither mends a conflict, and a Ready from before the failure says nothing of it.
#[tokio::test]
async fn a_ready_mends_no_conflict_and_an_earlier_one_no_failed_gate() {
    for (kind, failure, at) in [("CONFLICT", "blocked", 50), ("BLOCKED", "build_failed", 45)] {
        let (p, _, ctx, _a) = queued(carries).await;
        let failed = re(&p, refusal(46, failure, kind, false));
        queue(&p, None).await;
        let mut again = ready(at, HEAD, Some(40));
        again.env.id = "ready-again".into();
        let mut events = [failed, again];
        events.sort_by_key(|m| m.place.seq);
        for m in &events {
            give(&ctx, m).await;
        }
        give(&ctx, &changed(51)).await;
        assert_eq!(asked(&p).len(), 1, "{kind}");
        assert_eq!(all(&p, "note.sendback").len(), 1, "{kind}");
    }
}

#[tokio::test]
async fn a_landing_is_not_asked_for_against_an_answer_that_stands() {
    for (end, part) in [
        (
            refusal(42, "checks_failed", "BLOCKED", false),
            "its gate failed",
        ),
        (dropped(42), "dropped this head"),
        (landed(42), "the task is over"),
    ] {
        let (p, _, ctx, _a) = queued(carries).await;
        let end = if end.env.kind == "evt.lander.landed" {
            end
        } else {
            re(&p, end)
        };
        queue(&p, None).await;
        give(&ctx, &end).await;
        let why = take(&ctx, &wants("ov-1", 40, HEAD)).await.unwrap_err();
        assert!(why.contains(part), "{part}: {why}");
        assert_eq!(asked(&p).len(), 1);
    }
    // No review holds, so no landing was ever asked for.
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let why = take(&ctx, &wants("ov-1", 40, HEAD)).await.unwrap_err();
    assert!(why.contains("no landing was asked for"), "{why}");

    // The rules ask for another review meanwhile, and the request ends there.
    let (p, _, ctx, _a) = queued(|_| ()).await;
    ends(&p, &ctx, 42).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        let paths = r["review"]["rule"][0]["path"].as_array_mut().unwrap();
        paths.remove(0);
        for path in paths {
            path["stage"].as_array_mut().unwrap().truncate(1);
        }
    })
    .await;
    let why = take(&ctx, &wants("ov-1", 40, HEAD)).await.unwrap_err();
    assert!(why.contains("no longer holds"), "{why}");
    assert_eq!(asked(&p).len(), 1);
    assert!(
        row::saved(&ctx).await["routing"]["land"]
            .get("wanted")
            .is_none()
    );
}

/// A failed pin update starts an implementor. Its bind is made void before the send-back
/// ends, and one that won is finished first.
#[tokio::test]
async fn an_open_takeover_of_a_failed_pin_is_settled_before_the_next_ask() {
    use super::sendbacks::pin_ready;
    for won in [false, true] {
        let at = format!("won {won}");
        let (mut p, unit, ctx, m) = pin_ready(1).await;
        let _a = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        give(&ctx, &receipt(&asks(&p)[0], 20, CARBON, "clean")).await;
        assert_eq!(asked(&p).len(), 1, "{at}");
        let failed = re(&p, refusal(42, "build_failed", "BLOCKED", false));
        queue(&p, None).await;
        let binds = |p: &Player| {
            let mut all = all(p, "req.bridge.bind");
            all.retain(|m| m.body["worker"]["role"] == "impl");
            all
        };
        // The bridge is asked, and its answer is not on record.
        p.hub.cut("evt.coordinator.decision", 0);
        let stopped = lands().handle(&ctx, &failed).await;
        assert!(matches!(stopped, Handled::Stuck(_)), "{at}: {stopped:?}");
        let order = row::saved(&ctx).await["routing"]["sendback"].clone();
        assert_eq!(
            (&order["sent"], &order["bind"]),
            (&json!(false), &json!(true))
        );
        assert_eq!(binds(&p).len(), 1, "{at}");

        let mut again = pin_updater_ready(50, HEAD, Some(40));
        again.env.id = "ready-again".into();
        if won {
            bridge_wrote(&p, &binds(&p)[0]).await;
        } else {
            // Until the number is known to be void, this task holds as a fault.
            let waits = lands().handle(&ctx, &again).await;
            assert_eq!(waits, Handled::Done, "{at}");
            assert_eq!(
                crate::waiting::wait_of(&ctx, "demo", 12).await.unwrap().on,
                "fault",
                "{at}"
            );
            assert_eq!(asked(&p).len(), 1, "{at}");
            assert_eq!(row::saved(&ctx).await["routing"]["sendback"], order, "{at}");
            let bind = binds(&p).pop().unwrap();
            assert_eq!(bind.body["void"], true, "{at}");
            let voided = json!({"seat":bind.body["worker"],"repo":"demo","issue":12,
                "bindings":[],"voided":[bind.body["number"]]});
            let bridge = p.connect("bridge.host-a");
            let key = "doc.bridge.seat.worker.impl.demo.12";
            bridge.doc_create(key, voided).await.unwrap();
        }
        give(&ctx, &again).await;
        assert_eq!(asked(&p).len(), 2, "{at}");
        give(&ctx, &changed(51)).await;
        assert_eq!(asked(&p).len(), 2, "{at}");
        assert_eq!(decisions(&p, "sendback").len(), usize::from(won), "{at}");
        assert_eq!(all(&p, "note.sendback").len(), usize::from(won), "{at}");
        let pool = row::pool(&ctx).await.value;
        assert!(row::within(&pool)["routing"]["sendback"].is_null(), "{at}");
        let mut kept = pool["reservations"].as_array().into_iter().flatten();
        let kept = kept.any(|r| r[0]["role"] == "impl");
        assert!(!kept, "{at} {}", pool["reservations"]);
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn operator_landing_uses_live_join_proofs_and_records_the_unwaived_list() {
    let (mut p, unit, ctx, m) = setup_route(14, true, false).await;
    let _answering = p.answer_requests(&unit).await;
    upgrade(&p, 20);
    crate::question::ask(&p, "q-0123abcd", Some("demo#12")).await;
    give(&ctx, &m).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["flow"] = json!([{"id":"one","steps":{"join":{"needs":["reviewed"]}}}]);
    })
    .await;
    let set = ctx.hub.clock().now();
    let waive = |duration| {
        let at = hgl_ai_kit::clock::utc_stamp(set);
        let until = hgl_ai_kit::clock::utc_stamp(set + seconds(duration));
        json!({"one":{"repo":"demo","issue":12,"head":HEAD,
            "proof":"reviewed","until":until,
            "set":{"rev":42,"at":at,"by":"operator","reason":"urgent"}}})
    };
    revise(&p, "rules", "doc.rules.rules", |r| r["waivers"] = waive(10)).await;
    p.clock.advance(seconds(10));
    assert!(aside(&ctx, &wants("ov-1", 40, HEAD)).await.is_err());
    assert!(asked(&p).is_empty());
    revise(&p, "rules", "doc.rules.rules", |r| r["waivers"] = waive(60)).await;
    let named = aside(&ctx, &wants("ov-2", 40, HEAD)).await.unwrap();
    assert!(named[0].contains("q-0123abcd"));
    assert_eq!(asked(&p).len(), 1);
    assert_eq!(
        asked(&p)[0].body["rule"],
        json!({"id":"one","rev":0,"needs":["reviewed"]})
    );
    keeps_contracts(&mut p, &unit);
}
