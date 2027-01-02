//! State reads the same events as the coordinator and can be behind. The task
//! waits for its document then, and nothing waits for the task (#3559).
use super::room::{assigned, end, label, roomy};
use super::step::{RETRY, assign, refusal, request, take, watched};
use super::*;
use hgl_ai_kit::Level;

const TASK: &str = "doc.state.task.hgl-ai.2385";

/// Take the task's document away. Gives what state writes later.
pub(super) async fn unwritten(p: &Player, m: &Message) -> Value {
    let state = p.connect("state");
    let ready = state.doc_get("doc.state.task.ready").await.unwrap();
    let mut doc = ready.unwrap().value;
    doc["folded"] = json!({"place":m.place.seq,"id":m.env.id});
    revise(p, "state", "doc.state.task.ready", |r| {
        r["issue"] = json!(1);
    })
    .await;
    doc
}

pub(super) async fn written(p: &Player, doc: Value) {
    p.connect("state").doc_create(TASK, doc).await.unwrap();
}

fn wakes(p: &Player) -> Vec<Message> {
    let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    sent.filter(|m| m.body["rule"] == "task-caught-up")
        .collect()
}

fn wait_wakes(p: &Player) -> Vec<Message> {
    let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    sent.filter(|m| m.body["rule"] == "wait-again").collect()
}

/// Advance past `wait_look_seconds` and publish the due `wait-again` wake.
async fn wait_due(p: &Player, ctx: &Ctx) -> Message {
    let before = wait_wakes(p).len();
    p.clock.advance(RETRY);
    hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    let mut found = wait_wakes(p);
    assert_eq!(found.len(), before + 1);
    found.pop().unwrap()
}

/// The one wake that is due for the wait, and only that one.
pub(super) async fn woken(p: &Player, ctx: &Ctx) -> Message {
    hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    let mut found = wakes(p);
    assert_eq!(found.len(), 1);
    found.remove(0)
}

async fn waits(ctx: &Ctx) -> Value {
    let doc = ctx.hub.doc_get("doc.coordinator.waits").await.unwrap();
    doc.map_or(json!([]), |d| d.value["waits"].clone())
}

async fn shown(ctx: &Ctx) -> (Level, String) {
    let mut checks = dispatch().checks(ctx).await;
    checks.retain(|c| c.name == "task-documents");
    let check = checks.pop().unwrap();
    (check.level, check.detail)
}

/// A label that is delivered before state has any document of its task.
async fn early() -> (Player, UnitToml, Ctx, Message, Value) {
    let (p, unit, ctx, mut m) = setup().await;
    roomy(&p, 2).await;
    inject(&p, &mut m);
    let doc = unwritten(&p, &m).await;
    (p, unit, ctx, m, doc)
}

#[tokio::test]
async fn a_label_before_its_document_stops_no_other_task_and_starts_when_it_comes() {
    let (mut p, unit, ctx, m, doc) = early().await;
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    assert_eq!(assigned(&p), Vec::<u64>::new());
    let place = m.place.seq;
    assert_eq!(
        waits(&ctx).await,
        json!([{"repo":"hgl-ai","issue":2385,"through":place,"on":"task"}])
    );
    let waiting = format!("waiting for state: hgl-ai#2385 to EVT {place} for 0s");
    assert_eq!(shown(&ctx).await, (Level::Warn, waiting));
    p.clock.advance(chrono::Duration::seconds(45));
    let aged = format!("waiting for state: hgl-ai#2385 to EVT {place} for 45s");
    assert_eq!(shown(&ctx).await, (Level::Warn, aged));
    // Nothing is due yet, and the label again changes nothing.
    hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    assert!(wakes(&p).is_empty());
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);

    let other = label(&p, &m, 50, ("hgl-ai", 77)).await;
    assert_eq!(d.handle(&ctx, &other).await, Handled::Done);
    assert_eq!(assigned(&p), [77]);

    // The watcher of a coordinator that has started again since.
    let watcher = tokio::spawn(hgl_ai_coordinator::watch(
        ctx.hub.clone(),
        Default::default(),
        Default::default(),
    ));
    written(&p, doc).await;
    p.hub.until(|_| !wakes(&p).is_empty()).await;
    watcher.abort();
    let wake = woken(&p, &ctx).await;
    assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    assert_eq!(assigned(&p), [77, 2385]);
    assert_eq!(waits(&ctx).await, json!([]));
    let none = "no task waits for state".to_owned();
    assert_eq!(shown(&ctx).await, (Level::Ok, none));
    for again in [&m, &wake] {
        assert_eq!(dispatch().handle(&ctx, again).await, Handled::Done);
    }
    assert_eq!(assigned(&p), [77, 2385]);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// The held copy of state's tasks is of before the document came, and what brings the
/// rest is held back (#4861).
#[tokio::test]
async fn a_wake_waits_for_the_held_tasks_and_then_starts_its_task() {
    let (p, unit, ctx, m, doc) = early().await;
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    written(&p, doc).await;
    let wake = woken(&p, &ctx).await;
    let gate = p.hub.gate("newest:doc.state.task.");
    let (outcome, ()) = tokio::join!(d.handle(&ctx, &wake), async {
        gate.reached().await;
        assert_eq!(assigned(&p), Vec::<u64>::new());
        gate.open();
    });
    assert_eq!(outcome, Handled::Done);
    assert_eq!(assigned(&p), [2385]);
    assert_eq!(waits(&ctx).await, json!([]));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_task_that_is_not_in_the_queue_when_its_document_comes_does_not_start() {
    let (p, unit, ctx, m, mut doc) = early().await;
    let answering = p.answer_requests(&unit).await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    doc.as_object_mut().unwrap().remove("queue");
    written(&p, doc).await;
    let wake = woken(&p, &ctx).await;
    assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    assert_eq!(assigned(&p), Vec::<u64>::new());
    assert_eq!(waits(&ctx).await, json!([]));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_offer_of_room_passes_over_a_task_that_waits_for_its_document() {
    let (p, unit, ctx, m, doc) = early().await;
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    let mut other = end(&m, 50, false);
    other.body["number"] = json!(66);
    assert_eq!(d.handle(&ctx, &other).await, Handled::Done);
    assert_eq!(assigned(&p), Vec::<u64>::new());
    assert_eq!(waits(&ctx).await[0]["issue"], 2385);
    written(&p, doc).await;
    let wake = woken(&p, &ctx).await;
    assert_eq!(d.handle(&ctx, &wake).await, Handled::Done);
    assert_eq!(assigned(&p), [2385]);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_wake_whose_bind_is_refused_leaves_no_wait_and_the_task_to_the_next_room() {
    for cut in [false, true] {
        let (mut p, unit, ctx, m, doc) = early().await;
        let refused = Reply::refused("tree in use");
        p.fixtures = p.fixtures.reply("req.bridge.bind.v1", refused);
        let answering = p.answer_requests(&unit).await;
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        written(&p, doc).await;
        let wake = woken(&p, &ctx).await;
        if cut {
            p.hub.cut("doc.coordinator.waits", 0);
            let first = dispatch().handle(&ctx, &wake).await;
            assert!(matches!(first, Handled::Stuck(_)), "{first:?}");
            assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
        } else {
            let first = dispatch().handle(&ctx, &wake).await;
            assert_eq!(first, Handled::Refused("tree in use".into()));
        }
        assert_eq!(waits(&ctx).await, json!([]), "{cut}");
        assert_eq!(assigned(&p), Vec::<u64>::new());
        drop(answering);

        p.fixtures = p.fixtures.reply("req.bridge.bind.v1", Reply::done());
        let _answering = p.answer_requests(&unit).await;
        let mut other = end(&m, 50, false);
        other.body["number"] = json!(66);
        assert_eq!(dispatch().handle(&ctx, &other).await, Handled::Done);
        assert_eq!(assigned(&p), [2385], "{cut}");
    }
}

#[derive(Clone, Copy, Debug)]
enum Cut {
    None,
    OperatorSave,
    OperatorWake,
    Successive,
    TimerSave,
    TimerWake,
    TwoTimers,
}

/// The wake comes once, and does nothing while the operator's step is open.
#[tokio::test]
async fn a_wake_during_an_operators_step_comes_again_when_the_step_is_refused() {
    for cut in [Cut::None, Cut::OperatorSave, Cut::TimerSave, Cut::TimerWake] {
        refused_step(cut).await;
    }
}

#[tokio::test]
async fn a_failed_wake_does_not_reopen_the_same_refused_request() {
    refused_step(Cut::OperatorWake).await;
}

#[tokio::test]
async fn a_second_refusal_does_not_reopen_the_first_unanswered_request() {
    refused_step(Cut::Successive).await;
}

#[tokio::test]
async fn both_timer_refusals_are_parked_after_a_failed_wake() {
    refused_step(Cut::TwoTimers).await;
}

#[tokio::test]
async fn a_refused_cross_host_takeover_renews_the_consumed_wake() {
    for cut in [false, true] {
        let (p, unit, ctx, folded) = behind().await;
        let ask = request("ov-1", 2385, assign());
        let bind = unanswered(&p, &ctx, &ask).await;
        catch_up(&p, &ctx, folded).await;

        let count = bind_requests(&p).len();
        let takeover = request(
            "ov-2",
            2385,
            json!({"step":"assign","account":"codex-b","model":"other","over":true}),
        );
        if cut {
            p.hub.cut("doc.coordinator.wait.task.hgl-ai.2385", 0);
        }
        let (result, ()) = tokio::join!(
            take(&ctx, &takeover),
            super::step::makes_void(&p, &bind, count),
        );
        let why = refusal(result);
        assert!(why.contains("the mix gives no other on codex-b"), "{why}");
        assert_eq!(refusal(take(&ctx, &takeover).await), why);
        assert!(assigned(&p).is_empty());
        assert_eq!(wakes(&p).len(), 1, "{cut}");

        let answering = p.answer_requests(&unit).await;
        let due = wait_due(&p, &ctx).await;
        for _ in 0..2 {
            assert_eq!(dispatch().handle(&ctx, &due).await, Handled::Done);
            assert_eq!(assigned(&p), [2385]);
        }
        assert_eq!(wakes(&p).len(), 1);
        assert_eq!(waits(&ctx).await, json!([]));
        assert!(answering.findings().is_empty());
    }
}

async fn behind() -> (Player, UnitToml, Ctx, Value) {
    let (p, unit, ctx, m, mut doc) = early().await;
    let folded = std::mem::replace(&mut doc["folded"], json!({"place":0,"id":"opened"}));
    written(&p, doc).await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    (p, unit, ctx, folded)
}

async fn miss(p: &Player, indices: std::ops::Range<usize>) {
    for i in indices {
        p.hub.until(|_| bind_requests(p).len() > i).await;
        p.clock.set(bind_requests(p)[i].env.until.unwrap());
    }
}

async fn unanswered(p: &Player, ctx: &Ctx, ask: &Message) -> Value {
    let start = bind_requests(p).len();
    let (outcome, ()) = tokio::join!(take(ctx, ask), miss(p, start..start + 3));
    let why = refusal(outcome);
    assert!(why.contains("no outcome after 3 tries"), "{why}");
    bind_requests(p).pop().unwrap().body
}

async fn catch_up(p: &Player, ctx: &Ctx, folded: Value) {
    revise(p, "state", TASK, |r| r["folded"] = folded).await;
    let wake = woken(p, ctx).await;
    assert_eq!(dispatch().handle(ctx, &wake).await, Handled::Done);
    assert_eq!(assigned(p), Vec::<u64>::new());
}

async fn voided(p: &Player, bind: &Value) {
    let worker = &bind["worker"];
    let seat = json!({"seat":worker,"repo":worker["repo"],"issue":worker["issue"],
        "bindings":[],"voided":[bind["number"]]});
    let bridge = p.connect("bridge.host-a");
    bridge.doc_create(IMPL_DOC, seat).await.unwrap();
}

async fn refused_step(cut: Cut) {
    let (mut p, unit, ctx, folded) = behind().await;
    let ask = request("ov-1", 2385, assign());
    let bind = unanswered(&p, &ctx, &ask).await;
    catch_up(&p, &ctx, folded).await;

    // The bridge voided the open bind and refuses the retry.
    voided(&p, &bind).await;
    let refused = Reply::refused("tree in use");
    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", refused);
    let answering = p.answer_requests(&unit).await;
    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", Reply::done());
    let binds = || bind_requests(&p);
    match cut {
        Cut::None => (),
        Cut::OperatorSave => p.hub.cut(POOL, 0),
        Cut::OperatorWake => p.hub.cut("doc.coordinator.wait.task.hgl-ai.2385", 0),
        Cut::Successive => {
            // Stop with ov-1 saved, before its wake or the kit's record.
            let saved = p.hub.gate(row::SAVED);
            tokio::select! {
                _ = saved.reached() => (),
                _ = take(&ctx, &ask) => panic!("the first request finished"),
            }
            assert_eq!(wakes(&p).len(), 1);
        }
        Cut::TimerSave | Cut::TimerWake | Cut::TwoTimers => {
            p.clock.advance(RETRY);
            let timer = watched(&p, &ctx, 1).await.remove(0);
            let point = if matches!(cut, Cut::TimerSave) {
                POOL
            } else {
                "doc.coordinator.steps"
            };
            p.hub.cut(point, 0);
            assert_eq!(dispatch().handle(&ctx, &timer).await, Handled::Done);
            // Nothing can consume the renewal before the refusal is durable.
            assert_eq!(wakes(&p).len(), 1, "{cut:?}");
            if matches!(cut, Cut::TwoTimers) {
                drop(answering);
                return second_timer(&p, &unit, &ctx, timer).await;
            }
        }
    }
    let ready = if matches!(cut, Cut::OperatorWake) {
        // Resume ov-1 itself. From the moment its refusal is saved, the
        // bridge would accept a fresh bind, including on the internal retry.
        let saved = p.hub.gate(row::SAVED);
        let (result, ready) = tokio::join!(take(&ctx, &ask), async {
            saved.reached().await;
            drop(answering);
            let ready = p.answer_requests(&unit).await;
            saved.open();
            ready
        });
        assert_eq!(refusal(result), "tree in use");
        assert_eq!(binds().len(), 4);
        assert!(binds().iter().all(|m| m.body["number"] == bind["number"]));
        ready
    } else {
        // A distinct request recovers ov-1 or its missing wake, then tries
        // its own bind before the next timer.
        let next = request("ov-2", 2385, assign());
        assert_eq!(refusal(take(&ctx, &next).await), "tree in use");
        assert_ne!(binds().last().unwrap().body["step"], bind["step"]);
        drop(answering);
        p.answer_requests(&unit).await
    };
    // Even after a later refusal, replay while the bridge would accept
    // must give the original answer without asking for another binding.
    let before = binds().len();
    assert_eq!(refusal(take(&ctx, &ask).await), "tree in use");
    assert_eq!(binds().len(), before, "{cut:?}");
    let original = binds()
        .into_iter()
        .filter(|m| m.body["step"] == bind["step"]);
    let retried = matches!(cut, Cut::OperatorSave | Cut::TimerSave);
    assert_eq!(original.count(), 4 + usize::from(retried), "{cut:?}");
    assert_eq!(assigned(&p), Vec::<u64>::new());
    assert_eq!(wakes(&p).len(), 1, "{cut:?}");
    let due = wait_due(&p, &ctx).await;
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &due).await, Handled::Done);
        assert_eq!(assigned(&p), [2385], "{cut:?}");
    }
    assert_eq!(wakes(&p).len(), 1);
    assert_ne!(binds().last().unwrap().body["step"], bind["step"]);
    assert!(ready.findings().is_empty());
    assert_eq!(waits(&ctx).await, json!([]));
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

async fn refuse(p: &Player, bind: &Message) {
    let reply = Reply::refused("tree in use").body(&bind.env.id);
    p.connect("bridge.host-a")
        .answer(bind, reply)
        .await
        .unwrap();
}

async fn listed_steps(ctx: &Ctx) -> Value {
    let doc = ctx
        .hub
        .doc_get("doc.coordinator.steps")
        .await
        .unwrap()
        .unwrap();
    doc.value["asks"].clone()
}

#[tokio::test]
async fn a_timer_left_before_the_step_was_saved_can_still_be_retired() {
    let (p, _, ctx, _) = behind().await;
    let first = request("ov-1", 2385, assign());
    let saving = p.hub.gate(row::SAVING);
    tokio::select! {
        _ = saving.reached() => (),
        _ = take(&ctx, &first) => panic!("step completed before the save"),
    }
    assert_eq!(listed_steps(&ctx).await[0]["issue"], 2385);
    p.clock.advance(RETRY);
    let timer = watched(&p, &ctx, 1).await.remove(0);
    assert_eq!(dispatch().handle(&ctx, &timer).await, Handled::Done);
    assert_eq!(listed_steps(&ctx).await, json!([]));
    assert!(bind_requests(&p).is_empty());
}

#[tokio::test]
async fn a_stale_refusal_cannot_cancel_the_next_steps_only_retry() {
    // Hold ov-1 on replay, just after saving completion, or during the
    // list write itself so that cleanup has to retry a conflicting write.
    for (point, replay) in [
        ("get:doc.coordinator.override.ov-1", true),
        (row::SAVED, false),
        ("put:doc.coordinator.steps", false),
    ] {
        let (p, unit, ctx, folded) = behind().await;
        let first = request("ov-1", 2385, assign());
        let bind = unanswered(&p, &ctx, &first).await;
        catch_up(&p, &ctx, folded).await;
        voided(&p, &bind).await;
        let complete = async || {
            let (outcome, ()) = tokio::join!(take(&ctx, &first), async {
                p.hub.until(|_| bind_requests(&p).len() == 4).await;
                refuse(&p, &bind_requests(&p)[3]).await;
            });
            outcome
        };
        if replay {
            assert_eq!(refusal(complete().await), "tree in use");
        }
        let gate = p.hub.gate(point);
        let slow = async {
            if replay {
                take(&ctx, &first).await
            } else {
                complete().await
            }
        };
        let (outcome, next) = tokio::join!(slow, async {
            gate.reached().await;
            let next = unanswered(&p, &ctx, &request("ov-2", 2385, assign())).await;
            gate.open();
            next
        });
        assert_eq!(refusal(outcome), "tree in use", "{point}");
        assert_eq!(next["number"], 2);
        let listed = listed_steps(&ctx).await;
        assert_eq!(listed.as_array().unwrap().len(), 1, "{point}");
        assert_eq!(listed[0]["issue"], 2385);
        assert_eq!(listed[0]["unanswered"], true);
        assert!(assigned(&p).is_empty());
        assert_eq!(bind_requests(&p).len(), 7);

        // No other event comes to the task. Its timer alone retries ov-2.
        let ready = p.answer_requests(&unit).await;
        p.clock.advance(RETRY);
        let timer = watched(&p, &ctx, 1).await.remove(0);
        assert_eq!(dispatch().handle(&ctx, &timer).await, Handled::Done);
        let binds = bind_requests(&p);
        assert_eq!(binds.len(), 8, "{point}");
        assert_eq!(binds[7].body["step"], next["step"]);
        assert_eq!(binds[7].body["number"], next["number"]);
        assert_eq!(assigned(&p), [2385]);
        assert_eq!(listed_steps(&ctx).await, json!([]));
        assert!(ready.findings().is_empty());
    }
}

async fn second_timer(p: &Player, unit: &UnitToml, ctx: &Ctx, first: Message) {
    let next = unanswered(p, ctx, &request("ov-2", 2385, assign())).await;
    assert_eq!(next["number"], 2);
    assert!(assigned(p).is_empty());
    revise(p, "bridge.host-a", IMPL_DOC, |seat| {
        seat["voided"] = json!([1, 2]);
    })
    .await;
    p.clock.advance(RETRY);
    let second = watched(p, ctx, 2).await.remove(1);
    let before = bind_requests(p).len();
    let d = dispatch();
    let (result, ready) = tokio::join!(d.handle(ctx, &second), async {
        p.hub.until(|_| bind_requests(p).len() > before).await;
        let retry = bind_requests(p).remove(before);
        assert_eq!(retry.body["step"], next["step"]);
        // The fixture also sees manually answered requests. Only let it
        // accept binds once the timer's refusal has been saved.
        let saved = p.hub.gate(row::SAVED);
        refuse(p, &retry).await;
        saved.reached().await;
        let ready = p.answer_requests(unit).await;
        saved.open();
        ready
    });
    assert_eq!(result, Handled::Done);
    assert_eq!(wakes(p).len(), 1);
    assert_eq!(assigned(p), [2385]);
    let events = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    let parks: Vec<_> = events
        .filter(|m| m.body["reason"] == "bind refused: tree in use")
        .map(|m| m.body["trigger"].as_u64().unwrap())
        .collect();
    assert_eq!(parks, [first.place.seq, second.place.seq]);
    assert!(ready.findings().is_empty());
}

struct CheckedRunning {
    running: hgl_ai_kit::Running,
    kept: Kept,
}

impl std::ops::Deref for CheckedRunning {
    type Target = hgl_ai_kit::Running;
    fn deref(&self) -> &Self::Target {
        &self.running
    }
}

impl std::ops::DerefMut for CheckedRunning {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.running
    }
}

impl CheckedRunning {
    async fn stop(self) -> Result<(), hgl_ai_kit::HubError> {
        let out = self.running.stop().await;
        assert_touch_clean(&self.kept);
        out
    }
}

/// Serve overrides through the kit. Deliver the wakes separately.
async fn overrides(ctx: &Ctx) -> CheckedRunning {
    let now = ctx.hub.clock().now();
    let d = dispatch();
    let kept = d.kept.clone();
    let running = Service::new("coordinator", "v1", ctx.hub.clone())
        .boot(now, None)
        .started(now)
        .ways(&["step"])
        .override_versions(&[2])
        .start(d)
        .await
        .unwrap();
    CheckedRunning { running, kept }
}

async fn ask_first(p: &Player, ctx: &Ctx) -> Reply {
    let operator = p.connect("operator");
    let body = request("ov-1", 2385, assign()).body;
    let draft = Draft::new("req.coordinator.override", body).v(2).id("ov-1");
    let until = ctx.hub.clock().now() + RETRY;
    let reply = operator.request(draft, until).await.unwrap();
    let hgl_ai_kit::Answer::Reply(m) = reply else {
        panic!("no answer")
    };
    Reply::of(&m.body).unwrap().1
}

#[tokio::test]
async fn an_overlapping_delivery_cannot_bind_after_a_recorded_refusal_was_pruned() {
    let (mut p, unit, ctx, folded) = behind().await;
    let first = request("ov-1", 2385, assign());
    let claim = json!({"request":"ov-1", "by":"operator", "way":"step",
        "env":first.env.fixed(), "body":first.body, "event":"ov-1-event"});
    ctx.hub
        .doc_create("doc.coordinator.override-claim.ov-1", claim)
        .await
        .unwrap();
    let bind = unanswered(&p, &ctx, &first).await;
    catch_up(&p, &ctx, folded).await;
    voided(&p, &bind).await;
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("tree in use"));
    let refusing = p.answer_requests(&unit).await;
    let why = refusal(take(&ctx, &first).await);
    assert_eq!(why, "tree in use");
    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", Reply::done());

    // The other delivery read the claim and no record. The first kit
    // writes its answer, then ov-2 retires it from the row.
    let running = overrides(&ctx).await;
    let read = p.hub.gate("get:doc.coordinator.override.ov-1");
    let (reply, ready) = tokio::join!(ask_first(&p, &ctx), async {
        read.reached().await;
        let record = json!({"request":"ov-1", "by":"operator", "way":"step",
            "item":first.body["item"], "reason":first.body["reason"],
            "outcome":"refused", "refusal":why});
        ctx.hub
            .doc_create("doc.coordinator.override.ov-1", record)
            .await
            .unwrap();
        let next = request("ov-2", 2385, assign());
        assert_eq!(refusal(take(&ctx, &next).await), "tree in use");
        let row = row::saved(&ctx).await;
        let saved = &row["refused_binds"];
        assert!(saved.get("ov-1").is_none());
        assert_eq!(saved["ov-2"], "tree in use");
        assert_eq!(bind_requests(&p).len(), 5);
        drop(refusing);
        let ready = p.answer_requests(&unit).await;
        read.open();
        ready
    });
    running.stop().await.unwrap();
    assert_eq!(reply, Reply::refused(why).repeated());
    assert_eq!(bind_requests(&p).len(), 5);
    assert!(assigned(&p).is_empty());
    assert!(ready.findings().is_empty());
}

#[tokio::test]
async fn the_kit_records_a_last_try_refusal_even_when_the_wake_fails() {
    let (p, unit, ctx, folded) = behind().await;
    let mut running = overrides(&ctx).await;
    let (answer, ()) = tokio::join!(ask_first(&p, &ctx), async {
        p.hub.until(|_| !bind_requests(&p).is_empty()).await;
        catch_up(&p, &ctx, folded).await;
        miss(&p, 0..2).await;
        p.hub.until(|_| bind_requests(&p).len() == 3).await;
        let third = bind_requests(&p).remove(2);
        voided(&p, &third.body).await;
        p.hub.cut("doc.coordinator.steps", 0);
        refuse(&p, &third).await;
    });
    let record = ctx
        .hub
        .doc_get("doc.coordinator.override.ov-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.value["outcome"], "refused");
    assert_eq!(record.value["refusal"], "tree in use");
    assert_eq!(answer, Reply::refused("tree in use"));
    running.wait(|s| !s.settled.is_empty()).await;
    assert_eq!(ask_first(&p, &ctx).await, answer.repeated());
    running.stop().await.unwrap();
    assert_eq!(bind_requests(&p).len(), 3);
    assert!(assigned(&p).is_empty());
    assert_eq!(wakes(&p).len(), 1);

    let ready = p.answer_requests(&unit).await;
    p.clock.advance(RETRY);
    let timer = watched(&p, &ctx, 1).await.remove(0);
    assert_eq!(dispatch().handle(&ctx, &timer).await, Handled::Done);
    assert_eq!(assigned(&p), [2385]);
    assert_eq!(wakes(&p).len(), 1);
    assert!(ready.findings().is_empty());
}

#[tokio::test]
async fn a_cut_at_the_label_or_at_the_wake_loses_no_wait_and_assigns_once() {
    let mut cuts = [0, 0];
    for (i, points) in [
        &[POOL, "doc.coordinator.waits"][..],
        &[
            POOL,
            "doc.coordinator.waits",
            "evt.coordinator.decision",
            IMPL_INBOX,
        ],
    ]
    .into_iter()
    .enumerate()
    {
        for point in points {
            for after in 0.. {
                let (p, unit, ctx, m, doc) = early().await;
                let answering = p.answer_requests(&unit).await;
                // The delivery that is cut, and then given again.
                let cut = async |m: &Message| {
                    let mut d = dispatch();
                    // The hub in memory cuts no note, so its sender fails.
                    if *point != IMPL_INBOX {
                        p.hub.cut(point, after);
                    } else if after == 0 {
                        d.notes = Arc::new(CutDelivery);
                    }
                    let first = d.handle(&ctx, m).await;
                    let whole = first == Handled::Done;
                    assert!(whole || matches!(first, Handled::Stuck(_)), "{first:?}");
                    whole
                };
                let mut whole = i == 0 && cut(&m).await;
                if whole {
                    break;
                }
                assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
                written(&p, doc).await;
                let wake = woken(&p, &ctx).await;
                if i == 1 {
                    whole = cut(&wake).await;
                }
                if whole {
                    break;
                }
                cuts[i] += 1;
                assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
                assert_eq!(assigned(&p), [2385], "{point} {after}");
                assert_eq!(waits(&ctx).await, json!([]), "{point} {after}");
                assert!(answering.findings().is_empty());
            }
        }
    }
    // The label: the row and its wait. The wake: the row before and after the
    // bind, the decision, the note and the wait.
    assert!(cuts[0] >= 2 && cuts[1] >= 5, "{cuts:?}");
}

#[tokio::test]
async fn restart_leaves_an_existing_state_wake_its_single_offer() {
    let (p, unit, ctx, m, doc) = early().await;
    let answering = p.answer_requests(&unit).await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    written(&p, doc).await;
    let wake = woken(&p, &ctx).await;
    p.clock.advance(chrono::Duration::seconds(600));
    hgl_ai_coordinator::expected::Monitor::default()
        .check(ctx.hub.as_ref(), &Default::default(), Default::default())
        .await
        .unwrap();
    assert!(
        !p.hub
            .stored()
            .iter()
            .any(|s| s.decode().unwrap().body["rule"] == "recheck-queue")
    );
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    }
    assert_eq!(assigned(&p), [2385]);
    assert_eq!(bind_requests(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_bad_retry_list_leaves_folds_running_and_reopens_on_the_repaired_list() {
    use futures::FutureExt;
    let (p, _, ctx, m, doc) = early().await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    let key = "doc.coordinator.asks";
    let now = ctx.hub.clock().now();
    let bad =
        json!({"asks":[{"repo":"demo","issue":7,"trigger":1,"since":now,"unanswered":false}]});
    ctx.hub.doc_create(key, bad.clone()).await.unwrap();
    let tuning = Live::default();
    let delay = chrono::Duration::seconds(tuning.get().accounts_look_seconds as i64);
    let mut watch = Box::pin(hgl_ai_coordinator::watch(
        ctx.hub.clone(),
        tuning,
        Default::default(),
    ));
    assert!(watch.as_mut().now_or_never().is_none());
    assert_eq!(ctx.hub.doc_get(key).await.unwrap().unwrap().value, bad);
    assert!(
        dispatch()
            .checks(&ctx)
            .await
            .iter()
            .any(|c| c.name == "land-asks" && c.level == Level::Warn)
    );
    revise(&p, "coordinator", key, |list| {
        list["asks"][0]["at"] = json!(now)
    })
    .await;
    written(&p, doc).await;
    assert!(watch.as_mut().now_or_never().is_none());
    assert_eq!(wakes(&p).len(), 1);
    let land = || {
        p.hub
            .stored()
            .iter()
            .filter(|s| s.decode().unwrap().body["rule"] == "land-again")
            .count()
    };
    assert_eq!(land(), 0);
    p.clock.advance(delay);
    assert!(watch.as_mut().now_or_never().is_none());
    assert_eq!(land(), 1);
}

#[tokio::test]
async fn a_failed_wake_reopens_and_reads_the_unchanged_wait() {
    use futures::FutureExt;
    let (p, _, ctx, m, doc) = early().await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    written(&p, doc).await;
    p.hub.cut("evt.coordinator.decision", 0);
    let tuning = Live::default();
    let delay = chrono::Duration::seconds(tuning.get().accounts_look_seconds as i64);
    let mut watch = Box::pin(hgl_ai_coordinator::watch(
        ctx.hub.clone(),
        tuning,
        Default::default(),
    ));
    assert!(watch.as_mut().now_or_never().is_none());
    assert!(wakes(&p).is_empty());
    p.clock.advance(delay);
    assert!(watch.as_mut().now_or_never().is_none());
    assert_eq!(wakes(&p).len(), 1);
}
