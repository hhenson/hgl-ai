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
        "doc.coordinator.pool",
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

fn wants(id: &str, pr: u64, head: &str) -> Message {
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
    match lands().way_or_later(ctx, m, &ov).await.unwrap() {
        WayOutcome::Done(done) => Ok(done.set_aside),
        WayOutcome::Refused(why) => Err(why),
    }
}
async fn take(ctx: &Ctx, m: &Message) -> Result<(), String> {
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
/// the fault was elsewhere and says Ready again, or the operator does by a step.
#[tokio::test]
async fn after_a_failed_gate_a_new_ready_or_the_operators_step_asks_once_more() {
    for failure in ["build_failed", "checks_failed"] {
        for step in [false, true] {
            let (mut p, unit, ctx, _a) = queued(carries).await;
            for (n, seq) in [42, 52].into_iter().enumerate() {
                let failed = re(&p, refusal(seq, failure, "BLOCKED", false));
                queue(&p, None).await;
                for m in [&failed, &failed, &changed(seq + 1)] {
                    give(&ctx, m).await;
                }
                // The author is told, and nothing asks by itself.
                assert_eq!(all(&p, "note.sendback").len(), n + 1, "{failure} {step}");
                assert_eq!(asked(&p).len(), n + 1, "{failure} {step}");

                let id = format!("ov-{seq}");
                for _ in 0..2 {
                    if step {
                        take(&ctx, &wants(&id, 40, HEAD)).await.unwrap();
                    } else {
                        let mut again = ready(seq + 2, HEAD, Some(40));
                        again.env.id = format!("ready-{seq}");
                        give(&ctx, &again).await;
                    }
                    assert_eq!((asked(&p).len(), asks(&p).len()), (n + 2, 1));
                    queue(&p, asked(&p).last()).await;
                }
                give(&ctx, &changed(seq + 3)).await;
                assert_eq!(asked(&p).len(), n + 2, "{failure} {step}");
            }
            let last = decisions(&p, "land").pop().unwrap();
            assert_eq!(last.body.get("override").is_some(), step);
            assert_eq!(on(asked(&p).last().unwrap()).2.as_deref(), Some(HEAD));
            // The author is not told to wait for a new head.
            let mut parked = decisions(&p, "park").into_iter();
            assert!(!parked.any(|m| m.body["reason"].to_string().contains("sent back by")));
            assert!(told(&p).is_empty(), "{:?}", told(&p));
            keeps_contracts(&mut p, &unit);
        }
    }
}

/// Who says that a failed gate was not the fault of the change.
#[derive(Clone, Copy, Debug, PartialEq)]
enum By {
    Ready,
    Step,
}

impl By {
    fn ready(m: Message) -> Message {
        let mut m = m;
        m.env.id = format!("ready-{}", m.place.seq);
        m
    }
    /// Whether an answer came of it, at the first try.
    async fn says(self, d: &Dispatch, ctx: &Ctx, again: &Message) -> bool {
        match self {
            Self::Ready => d.handle(ctx, again).await == Handled::Done,
            Self::Step => {
                let m = wants("ov-1", 40, HEAD);
                let ov: Override = serde_json::from_value(m.body.clone()).unwrap();
                let said = d.way_or_later(ctx, &m, &ov).await;
                assert!(!matches!(said, Some(WayOutcome::Refused(_))), "{said:?}");
                said.is_some()
            }
        }
    }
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

/// Cut at each write of it, a new Ready or the operator's step asks once. An ordinary event
/// can come before the next try.
#[tokio::test]
async fn a_cut_at_each_write_of_one_more_ask_is_finished_once() {
    let once = HostFile::new("gate-again");
    once.set("step_tries = 1");
    for (by, gate) in [(By::Ready, true), (By::Step, true), (By::Step, false)] {
        for (point, least) in [("doc.coordinator.pool", 3), ("evt.coordinator.decision", 1)] {
            let mut cuts = 0;
            for after in 0.. {
                let (mut p, unit, ctx, _a) = if gate {
                    gate_failed().await
                } else {
                    let set = queued(carries).await;
                    ends(&set.0, &set.2, 42).await;
                    set
                };
                let again = By::ready(ready(50, HEAD, Some(40)));
                let d = once.start(lands());
                p.hub.cut(point, after);
                if by.says(&d, &ctx, &again).await {
                    break;
                }
                cuts += 1;
                let at = format!("{by:?} {gate} {point} {after}");
                give(&ctx, &changed(51)).await;
                assert!(by.says(&d, &ctx, &again).await, "{at}");
                give(&ctx, &changed(52)).await;
                let ids: BTreeSet<_> = asked(&p).into_iter().map(|m| m.env.id).collect();
                assert_eq!(ids.len(), 2, "{at}");
                let steps = decisions(&p, "land");
                assert_eq!(steps.len(), 2, "{at}");
                let word = steps[1].body.get("override").is_some();
                assert_eq!(word, by == By::Step, "{at}");
                assert_eq!(all(&p, "note.sendback").len(), usize::from(gate), "{at}");
                keeps_contracts(&mut p, &unit);
            }
            assert!(cuts >= least, "{by:?} {gate} {point}: {cuts}");
        }
    }
}

/// The kit takes one answer for good. A step whose outcome is not known has none yet, since
/// the next event can still land the change by it.
#[tokio::test]
async fn a_step_to_land_with_no_outcome_yet_is_not_refused() {
    let once = HostFile::new("gate-pending");
    once.set("step_tries = 1");
    let (p, _, ctx, _a) = gate_failed().await;
    let now = ctx.hub.clock().now();
    let service = Service::new("coordinator", "v1", ctx.hub.clone());
    let running = once
        .start(lands())
        .start(service.boot(now, None).started(now));
    let mut running = running.await.unwrap();
    // The word is saved, and the step is not.
    p.hub.cut("doc.coordinator.pool", 1);
    let word = wants("ov-1", 40, HEAD);
    p.hub.inject(&word.env.kind, word.encode());
    let id = word.env.id;
    running
        .wait(|s| s.deferred.contains(&id) || s.answered.contains(&id))
        .await;
    assert!(!running.status().answered.contains(&id));
    assert!(all(&p, "evt.coordinator.override").is_empty());
    assert_eq!(asked(&p).len(), 1);
    assert_eq!(
        standing(&ctx).await["routing"]["land"]["wanted"]["request"],
        json!(id)
    );

    let mut next = changed(0);
    next.env.id = "changed-next".into();
    deliver_to_service(&p, &mut running, &mut next).await;
    assert_eq!(asked(&p).len(), 2);
    p.clock.advance(seconds(60));
    running.wait(|s| s.answered.contains(&id)).await;
    let records = all(&p, "evt.coordinator.override");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].body["outcome"], "done");
    let ids: BTreeSet<_> = asked(&p).into_iter().map(|m| m.env.id).collect();
    assert_eq!(ids.len(), 2);
    assert_eq!(all(&p, "note.sendback").len(), 1);
    running.stop().await.unwrap();
}

/// The author's Ready can come here before the failure that it answers, and answers no other.
#[tokio::test]
async fn a_ready_that_overtakes_the_failed_gate_asks_once_more() {
    for early in [false, true] {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        let failed = re(&p, refusal(42, "build_failed", "BLOCKED", false));
        queue(&p, None).await;
        let mut events = [failed, By::ready(ready(50, HEAD, Some(40)))];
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
    give(&ctx, &By::ready(ready(50, HEAD, Some(40)))).await;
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
    for by in [By::Ready, By::Step] {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        ask(&p, "q-0123abcd", Some("demo#12")).await;
        let failed = re(&p, refusal(42, "build_failed", "BLOCKED", false));
        queue(&p, None).await;
        give(&ctx, &failed).await;
        assert!(all(&p, "note.sendback").is_empty());
        let again = By::ready(ready(50, HEAD, Some(40)));
        assert!(by.says(&lands(), &ctx, &again).await);
        // Only the operator's word goes past the question.
        assert_eq!(asked(&p).len(), 1 + usize::from(by == By::Step), "{by:?}");
        answer(&p, "q-0123abcd", "answered").await;
        give(&ctx, &changed(51)).await;
        assert_eq!(asked(&p).len(), 2, "{by:?}");
        assert!(all(&p, "note.sendback").is_empty(), "{by:?}");
        keeps_contracts(&mut p, &unit);
    }
}

/// A refused step leaves the send-back as it was, also where `main` has moved.
#[tokio::test]
async fn a_refused_step_leaves_the_send_back_of_a_failed_gate() {
    for moved in [false, true] {
        let (mut p, unit, ctx, _a) = gate_failed().await;
        let order = standing(&ctx).await["routing"]["sendback"].clone();
        assert_eq!(order["sent"], true);
        if moved {
            other_landed(&ctx, 43).await;
        }
        let mut before = Value::Null;
        revise(&p, "rules", "doc.rules.rules", |r| {
            before = r.clone();
            let paths = r["review"]["rule"][0]["path"].as_array_mut().unwrap();
            paths.remove(0);
            for path in paths {
                path["stage"].as_array_mut().unwrap().truncate(1);
            }
        })
        .await;
        let why = take(&ctx, &wants("ov-1", 40, HEAD)).await.unwrap_err();
        assert!(why.contains("no longer holds"), "{why}");
        assert_eq!(standing(&ctx).await["routing"]["sendback"], order);
        // The review holds again, and nothing is asked or said by itself.
        revise(&p, "rules", "doc.rules.rules", |r| *r = before).await;
        give(&ctx, &changed(45)).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1), "{moved}");
        assert_eq!(all(&p, "note.sendback").len(), 1, "{moved}");
        take(&ctx, &wants("ov-2", 40, HEAD)).await.unwrap();
        assert_eq!(asked(&p).len(), 2, "{moved}");
        assert!(standing(&ctx).await["routing"]["sendback"].is_null());
        keeps_contracts(&mut p, &unit);
    }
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
    let again = By::ready(ready(50, HEAD, Some(40)));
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
            refusal(42, "blocked", "CONFLICT", false),
            "conflicts with main",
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
        standing(&ctx).await["routing"]["land"]
            .get("wanted")
            .is_none()
    );
}

/// A failed pin update starts an implementor. Its bind is made void before the send-back
/// ends, and one that won is finished first. A question to the owner holds neither back.
#[tokio::test]
async fn an_open_takeover_of_a_failed_pin_is_settled_before_the_next_ask() {
    use super::sendbacks::pin_ready;
    for (by, won, held) in [
        (By::Ready, false, false),
        (By::Ready, true, false),
        (By::Step, false, false),
        (By::Step, true, false),
        (By::Step, false, true),
    ] {
        let at = format!("{by:?} {won} {held}");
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
        let order = standing(&ctx).await["routing"]["sendback"].clone();
        assert_eq!(
            (&order["sent"], &order["bind"]),
            (&json!(false), &json!(true))
        );
        assert_eq!(binds(&p).len(), 1, "{at}");
        if held {
            crate::question::ask(&p, "q-0123abcd", Some("demo#12")).await;
        }

        let mut again = pin_updater_ready(50, HEAD, Some(40));
        again.env.id = "ready-again".into();
        if won {
            bridge_wrote(&p, &binds(&p)[0]).await;
        } else {
            // Until the number is known to be void, all waits.
            assert!(!by.says(&lands(), &ctx, &again).await, "{at}");
            assert_eq!(asked(&p).len(), 1, "{at}");
            assert_eq!(standing(&ctx).await["routing"]["sendback"], order, "{at}");
            let bind = binds(&p).pop().unwrap();
            assert_eq!(bind.body["void"], true, "{at}");
            let voided = json!({"seat":bind.body["worker"],"repo":"demo","issue":12,
                "bindings":[],"voided":[bind.body["number"]]});
            let bridge = p.connect("bridge.host-a");
            let key = "doc.bridge.seat.worker.impl.demo.12";
            bridge.doc_create(key, voided).await.unwrap();
        }
        assert!(by.says(&lands(), &ctx, &again).await, "{at}");
        assert_eq!(asked(&p).len(), 2, "{at}");
        give(&ctx, &changed(51)).await;
        assert_eq!(asked(&p).len(), 2, "{at}");
        assert_eq!(decisions(&p, "sendback").len(), usize::from(won), "{at}");
        assert_eq!(all(&p, "note.sendback").len(), usize::from(won), "{at}");
        let pool = ctx.hub.doc_get("doc.coordinator.pool").await.unwrap();
        let pool = pool.unwrap().value;
        assert!(pool["row"]["routing"]["sendback"].is_null(), "{at}");
        let mut kept = pool["reservations"].as_array().into_iter().flatten();
        let kept = kept.any(|r| r[0]["role"] == "impl");
        assert!(!kept, "{at} {}", pool["reservations"]);
        keeps_contracts(&mut p, &unit);
    }
}

/// The step of an operator's request whose save was cut, and the request itself.
async fn cut_word(once: &HostFile, p: &Player, ctx: &Ctx) -> Message {
    let word = wants("ov-1", 40, HEAD);
    p.hub.cut("doc.coordinator.pool", 1);
    assert_eq!(said(&once.start(lands()), ctx, &word).await, None);
    let land = standing(ctx).await["routing"]["land"].clone();
    assert_eq!(land["wanted"]["request"], json!("ov-1"));
    word
}
async fn said(d: &Dispatch, ctx: &Ctx, m: &Message) -> Option<WayOutcome> {
    let ov: Override = serde_json::from_value(m.body.clone()).unwrap();
    d.way_or_later(ctx, m, &ov).await
}

/// The coordinator starts again with the repository followed. The refusal is final, so the
/// saved word goes with it, or the refusal waits.
#[tokio::test]
async fn a_refused_word_lands_nothing_once_the_repository_is_served_again() {
    let once = HostFile::new("gate-followed");
    once.set("step_tries = 1");
    let (p, _, ctx, _a) = gate_failed().await;
    let word = cut_word(&once, &p, &ctx).await;
    let follows = || Dispatch {
        landing: serde_json::from_value(json!({"github":{"gate":{"demo":{"followed":true}}},
            "landing":{"overriders":[]}}))
        .unwrap(),
        ..once.start(lands())
    };
    // The word cannot be taken back, so there is no answer.
    p.hub.cut("doc.coordinator.pool", 0);
    assert_eq!(said(&follows(), &ctx, &word).await, None);

    // This time through the kit, which records the answer.
    let now = ctx.hub.clock().now();
    let service = Service::new("coordinator", "v1", ctx.hub.clone());
    let running = follows().start(service.boot(now, None).started(now));
    let mut running = running.await.unwrap();
    p.hub.inject(&word.env.kind, word.encode());
    running.wait(|s| s.answered.contains(&word.env.id)).await;
    running.stop().await.unwrap();
    let records = all(&p, "evt.coordinator.override");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].body["outcome"], "refused");

    for seq in [51, 52] {
        give(&ctx, &changed(seq)).await;
    }
    assert_eq!(asked(&p).len(), 1);
    assert_eq!(all(&p, "note.sendback").len(), 1);
}

/// The step that a word made has its answer, and a Ready has made the next one. The word is
/// done all the same, and makes no step again.
#[tokio::test]
async fn a_word_that_acted_is_done_though_another_step_has_replaced_its_own() {
    for fails_again in [false, true] {
        let once = HostFile::new(&format!("gate-applied-{fails_again}"));
        once.set("step_tries = 1");
        let (mut p, unit, ctx, _a) = gate_failed().await;
        let word = cut_word(&once, &p, &ctx).await;
        give(&ctx, &changed(43)).await;
        assert_eq!(asked(&p).len(), 2);
        let fail = async |seq| {
            let failed = re(&p, refusal(seq, "build_failed", "BLOCKED", false));
            queue(&p, None).await;
            give(&ctx, &failed).await;
        };
        fail(52).await;
        give(&ctx, &By::ready(ready(60, HEAD, Some(40)))).await;
        assert_eq!(asked(&p).len(), 3);
        if fails_again {
            fail(62).await;
        }
        for _ in 0..2 {
            let done = said(&lands(), &ctx, &word).await;
            assert!(matches!(done, Some(WayOutcome::Done(_))), "{done:?}");
        }
        give(&ctx, &changed(63)).await;
        assert_eq!(asked(&p).len(), 3, "{fails_again}");
        keeps_contracts(&mut p, &unit);
    }
}

/// The word was of the entry that had failed. Another one fails before it is taken up.
#[tokio::test]
async fn a_word_says_nothing_of_an_entry_that_failed_after_it() {
    let once = HostFile::new("gate-other-entry");
    once.set("step_tries = 1");
    let (mut p, unit, ctx, _a) = gate_failed().await;
    let word = cut_word(&once, &p, &ctx).await;
    let failed = refusal(52, "build_failed", "BLOCKED", false);
    for m in [names(failed, "console-ask"), changed(53)] {
        give(&ctx, &m).await;
    }
    assert_eq!(asked(&p).len(), 1);
    let why = take(&ctx, &word).await.unwrap_err();
    assert!(why.contains("stands in the way"), "{why}");
    give(&ctx, &changed(54)).await;
    assert_eq!(asked(&p).len(), 1);
    keeps_contracts(&mut p, &unit);
}

/// A question holds a step whose first ask has no answer. The operator's request lets that one
/// go on, and it is done though the pass is gone.
#[tokio::test]
async fn a_word_that_let_a_held_step_go_on_is_done() {
    let once = HostFile::new("gate-held-step");
    once.set("step_tries = 1");
    let (mut p, unit, ctx, _) = unanswered().await;
    crate::question::ask(&p, "q-0123abcd", Some("demo#12")).await;
    give(&ctx, &changed(43)).await;
    assert_eq!(asked(&p).len(), 1);
    let _a = p.answer_requests(&unit).await;
    let word = wants("ov-1", 34, HEAD);
    p.hub.cut("doc.coordinator.pool", 1);
    assert_eq!(said(&once.start(lands()), &ctx, &word).await, None);
    assert_eq!(asked(&p).len(), 1);

    // The ask keeps its id, so the hub stores no second one.
    for seq in [44, 45] {
        give(&ctx, &changed(seq)).await;
        let land = standing(&ctx).await["routing"]["land"].clone();
        assert_eq!(land["state"], "Queued");
    }
    assert!(standing(&ctx).await["routing"]["pass"].is_null());
    let done = said(&lands(), &ctx, &word).await;
    assert!(matches!(done, Some(WayOutcome::Done(_))), "{done:?}");
    assert_eq!(asked(&p).len(), 1);
    keeps_contracts(&mut p, &unit);
}
