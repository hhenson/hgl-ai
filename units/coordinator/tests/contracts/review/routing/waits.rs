//! A task that names what it waits for sleeps, and starts once when that is over
//! (#7240).
use super::*;
use crate::question::{answer, ask};
use crate::review::routing::closing;
use crate::step::CutNote;

const DOC: &str = "doc.coordinator.waiting.demo.12";
const COMMIT: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
const Q: &str = "q-0123abcd";

fn on(issue: u64) -> Value {
    json!({"issue":{"repo":"demo","issue":issue}})
}

/// The implementor of this task says that it waits for these.
fn waits_of(p: &Player, issue: u64, id: &str, list: Value) -> Message {
    let mut seat = worker().unwrap();
    seat["issue"] = json!(issue);
    blocked_with(p, id, Some(seat), |m| {
        m.env.about.as_mut().unwrap().issue = Some(issue);
        m.body["waits_for"] = list;
    })
}

fn waits(p: &Player, id: &str, list: Value) -> Message {
    waits_of(p, 12, id, list)
}

fn named(p: &Player, id: &str, mut m: Message) -> Message {
    m.env.id = id.into();
    inject(p, &mut m);
    m
}

fn landed(p: &Player, id: &str, issue: Option<u64>, pr: Option<u64>) -> Message {
    named(p, id, closing::landed(0, issue, pr))
}

fn issue(p: &Player, id: &str, number: u64, kind: &str) -> Message {
    named(p, id, closing::issue_of(0, number, kind))
}

fn pull(p: &Player, id: &str, kind: &str) -> Message {
    named(p, id, closing::pull(0, 70, kind))
}

/// The bridge has an implementor of this other task too.
async fn bound_too(p: &Player, ctx: &Ctx, issue: u64) {
    let mut doc = ctx.hub.doc_get(IMPL).await.unwrap().unwrap().value;
    doc["issue"] = json!(issue);
    if doc["seat"].is_object() {
        doc["seat"]["issue"] = json!(issue);
    }
    let key = format!("doc.bridge.seat.worker.impl.demo.{issue}");
    let bridge = p.connect("bridge.host-a");
    bridge.doc_create(&key, doc).await.unwrap();
}

async fn waiting(ctx: &Ctx) -> Option<Value> {
    ctx.hub.doc_get(DOC).await.unwrap().map(|d| d.value)
}

/// The notes that start the implementor, each with its one decision.
fn starts(p: &Player) -> Vec<Message> {
    let notes = all(p, "note.assign");
    let steps = decisions(p, "assign");
    assert_eq!(notes.len(), steps.len());
    for (note, step) in notes.iter().zip(&steps) {
        assert_eq!(step.body["rule"], "wait-over");
        assert_eq!(step.body["worker"], worker().unwrap());
        assert_eq!(step.body["note"]["id"], note.env.id);
        assert!(step.body.get("override").is_none());
    }
    notes
}

fn text(note: &Message) -> &str {
    note.body["text"].as_str().unwrap()
}

async fn runs(p: &Player, turn: Option<&str>) {
    revise(p, "bridge.host-a", IMPL, |d| match turn {
        Some(id) => {
            d["turn"] = json!({"id":id,"started_at":"20261218T160000Z","notes":["n"],
                "end_id":"e","binding":1});
        }
        None => {
            d.as_object_mut().unwrap().remove("turn");
        }
    })
    .await;
}

#[tokio::test]
async fn a_task_that_waits_tells_nobody_and_starts_once_when_its_issue_lands() {
    let (mut p, unit, ctx) = coding().await;
    let said = waits(&p, "waits-1", json!([on(41), on(42)]));
    for _ in 0..2 {
        play(&ctx, &said).await;
    }
    let doc = waiting(&ctx).await.unwrap();
    assert_eq!(doc["task"], json!({"repo":"demo","issue":12}));
    assert_eq!(doc["waits_for"], said.body["waits_for"]);
    assert_eq!(doc["said"]["event"], "waits-1");
    assert_eq!(doc["said"]["seat_parts"], worker().unwrap());
    // The end of its turn is no stall.
    play(&ctx, &idle(&p, "idle-1", |_| ())).await;
    play(&ctx, &follow_up_tick(&p, "asleep")).await;
    assert!(told(&p).is_empty() && starts(&p).is_empty());

    // The same list again is the same wait.
    p.clock.advance(chrono::Duration::hours(1));
    play(&ctx, &waits(&p, "waits-2", json!([on(41), on(42)]))).await;
    let again = waiting(&ctx).await.unwrap();
    assert_eq!(again["since"], doc["since"]);
    assert_eq!(again["said"]["event"], "waits-2");

    play(&ctx, &landed(&p, "landed-41", Some(41), None)).await;
    assert!(starts(&p).is_empty());
    let first = landed(&p, "landed-42", Some(42), None);
    let second = landed(&p, "landed-42-again", Some(42), None);
    for m in [&first, &first, &second, &said] {
        play(&ctx, m).await;
        assert_eq!(starts(&p).len(), 1, "{}", m.env.id);
        assert!(waiting(&ctx).await.is_none());
    }
    play(&ctx, &follow_up_tick(&p, "awake")).await;
    let note = starts(&p).remove(0);
    for landed in ["demo#41 has landed as", "demo#42 has landed as"] {
        assert!(
            text(&note).contains(&format!("{landed} {COMMIT}")),
            "{note:?}"
        );
    }
    assert!(told(&p).is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_landing_before_the_wait_starts_the_task_at_once_and_only_once() {
    let (p, _, ctx) = coding().await;
    play(&ctx, &landed(&p, "landed-41", Some(41), None)).await;
    play(&ctx, &waits(&p, "waits-1", json!([on(41)]))).await;
    let note = starts(&p).remove(0);
    assert!(text(&note).contains("demo#41 has landed as"));
    assert!(waiting(&ctx).await.is_none());

    // It got that answer, so the same list again is for the controller.
    crate::step::over(&p, &note).await;
    play(&ctx, &turn(&p, "started", "turn-2", |_| ())).await;
    play(&ctx, &waits(&p, "waits-2", json!([on(41)]))).await;
    assert_eq!(starts(&p).len(), 1);
    assert_eq!(told(&p).len(), 1);
    assert!(waiting(&ctx).await.is_none());
}

#[tokio::test]
async fn a_stop_at_any_write_loses_no_wait_and_starts_the_task_once() {
    let mut stopped = 0;
    let points = (0..8).map(|n| ("doc.coordinator.pool", n)).chain([
        ("evt.coordinator.decision", 0),
        ("evt.coordinator.decision", 1),
        ("note.worker.impl.demo.12", 0),
        ("doc.coordinator.steps", 0),
        (DOC, 0),
    ]);
    for (point, after) in points {
        for early in [true, false] {
            let (p, _, ctx) = coding().await;
            let said = waits(&p, "waits-1", json!([on(41)]));
            let landing = landed(&p, "landed-41", Some(41), None);
            let cut = if early { &said } else { &landing };
            if !early {
                play(&ctx, &said).await;
            }
            p.hub.cut(point, after);
            stopped += usize::from(service().handle(&ctx, cut).await != Handled::Done);
            for m in [cut, &landing, &landing] {
                // A cut that no write came to is met by a later one.
                if service().handle(&ctx, m).await != Handled::Done {
                    play(&ctx, m).await;
                }
            }
            assert_eq!(starts(&p).len(), 1, "{point} {after} {early}");
            assert!(waiting(&ctx).await.is_none(), "{point} {after} {early}");
            assert!(told(&p).is_empty());
        }
    }
    assert!(stopped > 10, "{stopped}");
}

/// The note can be out with its decision lost, or not be out at all.
#[tokio::test]
async fn a_start_that_was_cut_at_its_note_is_finished_by_the_next_event() {
    for out in [true, false] {
        let (p, _, ctx) = coding().await;
        play(&ctx, &waits(&p, "waits-1", json!([on(41)]))).await;
        let mut d = service();
        d.notes = Arc::new(CutNote(out));
        let landing = landed(&p, "landed-41", Some(41), None);
        let cut = d.handle(&ctx, &landing).await;
        assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
        assert!(decisions(&p, "assign").is_empty());
        play(&ctx, &changed(900)).await;
        play(&ctx, &landing).await;
        assert_eq!(starts(&p).len(), 1, "{out}");
    }
}

#[tokio::test]
async fn a_task_starts_only_after_the_turn_that_said_it_has_ended() {
    let (p, _, ctx) = coding().await;
    runs(&p, Some("20261220T100000Z-host-a-end-1")).await;
    play(&ctx, &waits(&p, "waits-1", json!([on(41)]))).await;
    play(&ctx, &landed(&p, "landed-41", Some(41), None)).await;
    assert!(starts(&p).is_empty());
    runs(&p, None).await;
    play(&ctx, &idle(&p, "end-1", |_| ())).await;
    assert_eq!(starts(&p).len(), 1);
    assert!(told(&p).is_empty());
}

#[tokio::test]
async fn another_turn_or_the_end_of_the_task_ends_its_wait() {
    for closed in [false, true] {
        let (p, _, ctx) = coding().await;
        play(&ctx, &waits(&p, "waits-1", json!([on(41)]))).await;
        assert!(waiting(&ctx).await.is_some());
        if closed {
            close(&p, &ctx).await;
        } else {
            play(&ctx, &turn(&p, "started", "turn-2", |_| ())).await;
        }
        assert!(waiting(&ctx).await.is_none());
        play(&ctx, &landed(&p, "landed-41", Some(41), None)).await;
        assert!(starts(&p).is_empty());
    }
}

#[tokio::test]
async fn an_issue_closed_with_no_landing_is_told_once_and_still_wakes_by_a_landing() {
    let (mut p, unit, ctx) = coding().await;
    play(&ctx, &waits(&p, "waits-1", json!([on(41)]))).await;
    let closed = issue(&p, "closed-41", 41, "issue-closed");
    for _ in 0..2 {
        play(&ctx, &closed).await;
    }
    play(&ctx, &follow_up_tick(&p, "closed")).await;
    let said = told(&p);
    assert_eq!(said.len(), 1);
    assert!(reason(&said[0]).contains("demo#41, closed with no landing"));
    assert_eq!(said[0].body["to"], "controller");
    assert_eq!(all(&p, "note.escalate").len(), 1);
    assert!(waiting(&ctx).await.is_some() && starts(&p).is_empty());

    play(&ctx, &issue(&p, "opened-41", 41, "issue-opened")).await;
    assert!(starts(&p).is_empty());
    play(&ctx, &landed(&p, "landed-41", Some(41), None)).await;
    assert_eq!(starts(&p).len(), 1);
    assert_eq!(told(&p).len(), 1);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_pull_request_is_over_when_it_merges() {
    for (kind, started) in [("pull-request-merged", 1), ("pull-request-closed", 0)] {
        let (p, _, ctx) = coding().await;
        play(&ctx, &pull(&p, "opened-70", "pull-request-opened")).await;
        play(&ctx, &waits(&p, "waits-1", json!([on(70)]))).await;
        assert!(starts(&p).is_empty() && told(&p).is_empty());
        play(&ctx, &pull(&p, "ended-70", kind)).await;
        assert_eq!(starts(&p).len(), started, "{kind}");
        assert_eq!(told(&p).len(), 1 - started, "{kind}");
        // The record of the lander corrects a close.
        play(&ctx, &landed(&p, "landed-70", None, Some(70))).await;
        assert_eq!(starts(&p).len(), 1, "{kind}");
    }
}

#[tokio::test]
async fn a_thread_with_the_owner_that_is_over_starts_the_task() {
    for state in ["answered", "withdrawn", "closed"] {
        let (mut p, unit, ctx) = coding().await;
        // Of another task, so nothing else of it concerns this one.
        ask(&p, Q, Some("demo#99")).await;
        play(&ctx, &waits(&p, "waits-1", json!([{"thread":Q}]))).await;
        hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
        let over = || {
            let mut all = decisions(&p, "again");
            all.retain(|m| m.body["rule"] == "wait-thread-over");
            all
        };
        assert!(over().is_empty());
        answer(&p, Q, state).await;
        for _ in 0..2 {
            hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
            assert_eq!(over().len(), 1);
            play(&ctx, &over()[0]).await;
            let notes = starts(&p);
            assert_eq!(notes.len(), 1, "{state}");
            assert!(text(&notes[0]).contains(&format!("{Q} is {state}")));
        }
        assert!(told(&p).is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// The bridge starts a turn for the answer to the worker's own question.
#[tokio::test]
async fn the_answer_to_its_own_question_gives_no_second_start() {
    let (p, _, ctx) = coding().await;
    ask(&p, Q, Some("demo#99")).await;
    play(&ctx, &waits(&p, "waits-1", json!([{"thread":Q}]))).await;
    let now = hgl_ai_kit::clock::utc_stamp(p.clock.now());
    revise(&p, "owner", &format!("doc.owner.thread.{Q}"), |t| {
        t["seat"] = json!("impl-demo#12");
        t["state"] = json!("answered");
        t["updated_at"] = json!(now);
        t["answer"] = json!({"text":"yes","at":now});
    })
    .await;
    revise(&p, "bridge.host-a", IMPL, |d| {
        d["asks"] = json!([{"id":Q,"kind":"question"}]);
    })
    .await;
    play(&ctx, &follow_up_tick(&p, "answered")).await;
    assert!(starts(&p).is_empty());
    revise(&p, "bridge.host-a", IMPL, |d| d["asks"] = json!([])).await;
    play(&ctx, &turn(&p, "started", "answer", |_| ())).await;
    assert!(waiting(&ctx).await.is_none());
    play(&ctx, &follow_up_tick(&p, "taken")).await;
    assert!(starts(&p).is_empty() && told(&p).is_empty());
}

/// The written name of a seat can name two. Only the one that asked gets the answer.
#[tokio::test]
async fn the_answer_to_a_seat_of_the_same_name_does_not_delay_the_start() {
    let (p, _, ctx) = coding().await;
    ask(&p, Q, Some("demo#99")).await;
    play(&ctx, &waits(&p, "waits-1", json!([{"thread":Q}]))).await;
    let now = hgl_ai_kit::clock::utc_stamp(p.clock.now());
    revise(&p, "owner", &format!("doc.owner.thread.{Q}"), |t| {
        t["seat"] = json!("impl-demo#12");
        t["state"] = json!("answered");
        t["updated_at"] = json!(now);
        t["answer"] = json!({"text":"yes","at":now});
    })
    .await;
    // The bridge's document of this worker has no such question.
    play(&ctx, &follow_up_tick(&p, "answered")).await;
    assert_eq!(starts(&p).len(), 1);
}

/// The document is read back as its contract says: only a worker waits.
#[tokio::test]
async fn a_saved_wait_of_a_control_seat_wakes_nothing() {
    for (seat, woken) in [
        (worker().unwrap(), 1),
        (json!({"kind":"control","name":"triage"}), 0),
    ] {
        let (p, _, ctx) = coding().await;
        ask(&p, Q, Some("demo#99")).await;
        let doc = json!({"task":{"repo":"demo","issue":12},"waits_for":[{"thread":Q}],
            "since":"20261220T100000Z",
            "said":{"event":"waits-1","sender":"bridge.host-a","seat_parts":seat}});
        ctx.hub.doc_create(DOC, doc).await.unwrap();
        answer(&p, Q, "answered").await;
        hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
        let mut over = decisions(&p, "again");
        over.retain(|m| m.body["rule"] == "wait-thread-over");
        assert_eq!(over.len(), woken, "{seat}");
        let shown = hgl_ai_coordinator::blocked::show(ctx.hub.as_ref(), &Default::default())
            .await
            .unwrap();
        let count = |key: &str| shown.value[key].as_array().unwrap().len();
        assert_eq!((count("waiting"), count("errors")), (woken, 1 - woken));
    }
}

#[tokio::test]
async fn two_tasks_that_wait_for_each_other_are_told_once() {
    let (p, _, ctx) = coding().await;
    bound_too(&p, &ctx, 41).await;

    let first = waits(&p, "waits-12", json!([on(41)]));
    let second = waits_of(&p, 41, "waits-41", json!([on(12)]));
    play(&ctx, &first).await;
    assert!(told(&p).is_empty());
    for m in [&second, &second, &first] {
        play(&ctx, m).await;
        let said = told(&p);
        assert_eq!(said.len(), 1, "{}", m.env.id);
        assert_eq!(said[0].env.about.as_ref().unwrap().issue, Some(41));
        let ring = "demo#41 -> demo#12 -> demo#41";
        assert!(reason(&said[0]).contains(ring), "{}", reason(&said[0]));
    }
    assert_eq!(all(&p, "note.escalate").len(), 1);
    assert!(starts(&p).is_empty());
}

#[tokio::test]
async fn a_block_that_names_nothing_sound_goes_to_the_controller_as_before() {
    for list in [
        None,
        Some(json!([])),
        Some(json!([{"operator":"a","thread":Q}])),
    ] {
        let (p, _, ctx) = coding().await;
        let m = blocked_with(&p, "blocked-1", worker(), |m| {
            if let Some(list) = list {
                m.body["waits_for"] = list;
            }
        });
        play(&ctx, &m).await;
        assert_eq!(told(&p).len(), 1);
        assert!(waiting(&ctx).await.is_none());
    }
}

#[tokio::test]
async fn what_only_a_person_can_end_never_starts_the_task() {
    let (p, _, ctx) = coding().await;
    let list = json!([on(41), {"operator":"Sign in."}, {"release":{"unit":"kit"}}]);
    play(&ctx, &waits(&p, "waits-1", list)).await;
    play(&ctx, &landed(&p, "landed-41", Some(41), None)).await;
    play(&ctx, &follow_up_tick(&p, "person")).await;
    assert!(starts(&p).is_empty() && told(&p).is_empty());
    let shown = hgl_ai_coordinator::blocked::show(ctx.hub.as_ref(), &Default::default())
        .await
        .unwrap();
    let want = "for demo#41; the operator: Sign in.; other (release) (said by";
    assert!(shown.text.contains(want), "{}", shown.text);
    assert_eq!(shown.value["waiting"][0]["task"]["issue"], 12);
}

/// The worker is started in between by somebody else, and says the same.
#[tokio::test]
async fn the_same_words_at_the_same_head_are_told_once_until_the_reminder() {
    let (p, _, ctx) = coding().await;
    let say = async |id: &str| {
        play(&ctx, &turn(&p, "started", &format!("turn-{id}"), |_| ())).await;
        play(&ctx, &blocked(&p, &format!("blocked-{id}"), worker())).await;
    };
    say("1").await;
    let first = told(&p).remove(0);
    p.clock.advance(chrono::Duration::hours(1));
    say("2").await;
    assert_eq!((told(&p).len(), all(&p, "note.escalate").len()), (1, 1));

    // The reminder of the first still comes, a day after it.
    p.clock.advance(chrono::Duration::hours(22));
    play(&ctx, &follow_up_tick(&p, "before")).await;
    assert!(reminders(&p).is_empty());
    p.clock.advance(chrono::Duration::hours(1));
    play(&ctx, &follow_up_tick(&p, "due")).await;
    assert_eq!(reminders(&p).len(), 1);
    assert_eq!(all(&p, "note.escalate").len(), 1);

    // By then the same words are news again.
    say("3").await;
    assert_eq!(all(&p, "note.escalate").len(), 2);
    // And so is another head.
    play(
        &ctx,
        &turn(&p, "ended", "moved", |m| m.body["end_head"] = json!(NEXT)),
    )
    .await;
    play(&ctx, &blocked(&p, "blocked-4", worker())).await;
    assert_eq!(all(&p, "note.escalate").len(), 3);
    assert_ne!(told(&p).pop().unwrap().env.id, first.env.id);
}

/// The controller can still answer the one escalation that it has.
#[tokio::test]
async fn the_first_escalation_is_answered_after_the_words_were_said_again() {
    let (p, _, ctx) = coding().await;
    play(&ctx, &blocked(&p, "blocked-1", worker())).await;
    play(&ctx, &turn(&p, "started", "turn-2", |_| ())).await;
    play(&ctx, &blocked(&p, "blocked-2", worker())).await;
    let escalation = told(&p).pop().unwrap().env.id;
    assert_eq!(told(&p).len(), 1);
    let request = one_more::again("ask-1", &escalation);
    let reply = service().request(&ctx, &request).await;
    assert_eq!(reply.state, hgl_ai_kit::State::Accepted, "{reply:?}");
    assert_eq!(all(&p, "note.assign").len(), 1);
}

/// The bound reviewer of a request says that it waits for these.
fn reviewer_waits(p: &Player, id: &str, ask: &Message, list: Value) -> Message {
    let seat = Some(json!(ask.env.recipient().unwrap()));
    blocked_with(p, id, seat, |m| {
        m.env.role = Some("reviewer".into());
        m.body["waits_for"] = list;
    })
}

#[tokio::test]
async fn a_reviewer_that_waits_gets_its_request_again_when_that_is_over() {
    let (mut p, unit, ctx, first) = under_review().await;
    crate::step::over(&p, &first).await;
    play(
        &ctx,
        &reviewer_waits(&p, "waits-1", &first, json!([on(41)])),
    )
    .await;
    play(&ctx, &reviewer_idle(&p, "idle-1", &first)).await;
    let doc = waiting(&ctx).await.unwrap();
    assert_eq!(doc["said"]["seat_parts"], json!(first.env.recipient()));
    assert!(told(&p).is_empty());
    let landing = landed(&p, "landed-41", Some(41), None);
    for _ in 0..2 {
        play(&ctx, &landing).await;
        assert_eq!(asks(&p).len(), 2);
    }
    let second = asks(&p).pop().unwrap();
    assert_eq!(second.env.recipient(), first.env.recipient());
    assert_eq!(second.body["review"], first.body["review"]);
    let want = format!("What it waited for is over: demo#41 has landed as {COMMIT}");
    assert!(text(&second).contains(&want), "{}", text(&second));
    let step = decisions(&p, "review").pop().unwrap();
    assert_eq!(step.body["rule"], "wait-over");
    assert!(waiting(&ctx).await.is_none() && told(&p).is_empty());
    assert!(all(&p, "note.assign").is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_new_head_ends_the_wait_of_the_reviewer_of_the_old_one() {
    let (p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    crate::step::over(&p, &first).await;
    play(
        &ctx,
        &reviewer_waits(&p, "waits-1", &first, json!([on(41)])),
    )
    .await;
    assert!(waiting(&ctx).await.is_some());
    let mut next = ready(0, NEXT, Some(40));
    next.env.id = "ready-2".into();
    inject(&p, &mut next);
    play(&ctx, &next).await;
    assert!(waiting(&ctx).await.is_none());
    assert!(answering.findings().is_empty());
}

/// Nothing proves whose the pull request is, before or after its landing.
#[tokio::test]
async fn the_landing_of_a_pull_request_of_no_known_task_is_found() {
    for (opened, early) in [(false, false), (false, true), (true, false), (true, true)] {
        let (p, _, ctx) = coding().await;
        if opened {
            play(&ctx, &pull(&p, "opened-70", "pull-request-opened")).await;
        }
        let said = waits(&p, "waits-1", json!([on(70)]));
        let landing = landed(&p, "landed-70", None, Some(70));
        let order = if early {
            [&landing, &said]
        } else {
            [&said, &landing]
        };
        for m in order {
            play(&ctx, m).await;
        }
        let notes = starts(&p);
        assert_eq!(notes.len(), 1, "{opened} {early}");
        assert!(text(&notes[0]).contains(&format!("demo#70 has landed as {COMMIT}")));
    }
}

async fn steps(ctx: &Ctx, id: &str) {
    let mut ask = crate::step::request(id, 12, crate::step::assign());
    ask.body["item"]["repo"] = json!("demo");
    let ov = serde_json::from_value(ask.body.clone()).unwrap();
    crate::step::set_aside(service().way(ctx, &ask, &ov).await);
}

/// No other event of the task comes by, as under a hold.
#[tokio::test]
async fn work_that_a_person_gives_ends_the_wait_at_once() {
    for by in ["operator", "controller"] {
        let (p, _, ctx) = coding().await;
        play(&ctx, &waits(&p, "waits-1", json!([on(41)]))).await;
        if by == "operator" {
            steps(&ctx, "ov-1").await;
        } else {
            play(&ctx, &issue(&p, "closed-41", 41, "issue-closed")).await;
            let request = one_more::again("ask-1", &told(&p)[0].env.id);
            let reply = service().request(&ctx, &request).await;
            assert_eq!(reply.state, hgl_ai_kit::State::Accepted, "{reply:?}");
        }
        assert_eq!(all(&p, "note.assign").len(), 1, "{by}");
        assert!(waiting(&ctx).await.is_none(), "{by}");
        // So it is no link of a ring.
        bound_too(&p, &ctx, 41).await;
        let before = told(&p).len();
        play(&ctx, &waits_of(&p, 41, "waits-41", json!([on(12)]))).await;
        assert_eq!(told(&p).len(), before, "{by}");
    }
}

#[tokio::test]
async fn an_issue_that_closes_again_after_it_was_opened_is_told_again() {
    let (p, _, ctx) = coding().await;
    play(&ctx, &waits(&p, "waits-1", json!([on(41)]))).await;
    for (n, kind) in [
        (1, "issue-closed"),
        (1, "issue-opened"),
        (2, "issue-closed"),
        (2, "issue-opened"),
    ] {
        play(&ctx, &issue(&p, &format!("{kind}-{n}"), 41, kind)).await;
        assert_eq!(told(&p).len(), n, "{kind}");
    }
}

/// Only later does the forge prove whose the pull request is.
#[tokio::test]
async fn a_ring_that_a_later_proof_closes_is_told_once() {
    let (p, _, ctx) = coding().await;
    bound_too(&p, &ctx, 41).await;
    play(&ctx, &waits(&p, "waits-12", json!([on(70)]))).await;
    play(&ctx, &waits_of(&p, 41, "waits-41", json!([on(12)]))).await;
    assert!(told(&p).is_empty());
    let mut proof = pr(0, "opened-with-files", HEAD, Some(41));
    proof.env.about.as_mut().unwrap().pr = Some(70);
    let proof = named(&p, "proof-70", proof);
    for m in [&proof, &proof, &follow_up_tick(&p, "ring")] {
        play(&ctx, m).await;
        let said = told(&p);
        assert_eq!(said.len(), 1, "{}", m.env.id);
        assert!(reason(&said[0]).contains("demo#41 -> demo#12 -> demo#41"));
    }
}

/// The reminder that was saved holds, whatever the setting is by now.
#[tokio::test]
async fn words_are_news_again_by_the_reminder_that_was_saved() {
    for (first, then, after, notes) in [(86_400, 3_600, 2, 1), (3_600, 86_400, 2, 2)] {
        let file = HostFile::new(&format!("reminder-{first}"));
        let (p, _, ctx) = coding().await;
        let d = file.start(service());
        let say = async |id: &str| {
            for m in [
                turn(&p, "started", &format!("turn-{id}"), |_| ()),
                blocked(&p, &format!("blocked-{id}"), worker()),
            ] {
                assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
            }
        };
        file.set(&format!("worker_stop_reminder_seconds = {first}"));
        say("1").await;
        file.set(&format!("worker_stop_reminder_seconds = {then}"));
        p.clock.advance(chrono::Duration::hours(after));
        say("2").await;
        assert_eq!(all(&p, "note.escalate").len(), notes, "{first}");
    }
}

/// After one more turn at a head, a block is judged only at the end of its turn.
#[tokio::test]
async fn the_same_words_at_a_later_head_are_told_once_too() {
    let (p, _, ctx) = coding().await;
    play(&ctx, &idle(&p, "stop-1", |_| ())).await;
    let request = one_more::again("ask-1", &told(&p)[0].env.id);
    service().request(&ctx, &request).await;
    let note = all(&p, "note.assign").pop().unwrap();
    crate::step::over(&p, &note).await;
    for (n, head) in [(1, HEAD), (2, NEXT)] {
        let id = format!("turn-{n}");
        let started = turn(&p, "started", &id, |m| m.body["start_head"] = json!(head));
        play(&ctx, &started).await;
        runs(&p, Some(started.body["id"].as_str().unwrap())).await;
        play(&ctx, &blocked(&p, &format!("blocked-{n}"), worker())).await;
        runs(&p, None).await;
        let ended = turn(&p, "ended", &format!("{id}-end"), |m| {
            m.body["id"] = started.body["id"].clone();
            m.body["end_head"] = json!(NEXT);
        });
        play(&ctx, &ended).await;
        // The idle stop, and the first block at the new head.
        assert_eq!(all(&p, "note.escalate").len(), 2, "{n}");
    }
}

/// The lander names the task too, which nothing has proved to be the pull request's.
#[tokio::test]
async fn a_landing_goes_before_a_close_also_where_it_names_the_task() {
    let (p, _, ctx) = coding().await;
    play(&ctx, &pull(&p, "opened-70", "pull-request-opened")).await;
    play(&ctx, &waits(&p, "waits-1", json!([on(70)]))).await;
    play(&ctx, &pull(&p, "closed-70", "pull-request-closed")).await;
    assert_eq!((starts(&p).len(), told(&p).len()), (0, 1));
    play(&ctx, &landed(&p, "landed-70", Some(41), Some(70))).await;
    let doc = json!({"repo":"demo","number":70,"head":HEAD,"closed":true,
        "landed":{"merge":COMMIT,"main":COMMIT,"at":"2026-12-20T09:00:00Z"}});
    let state = p.connect("state");
    state.doc_create("doc.state.pr.demo.70", doc).await.unwrap();
    play(&ctx, &follow_up_tick(&p, "folded")).await;
    let notes = starts(&p);
    assert_eq!(notes.len(), 1);
    assert!(text(&notes[0]).contains(&format!("demo#70 has landed as {COMMIT}")));
}

#[tokio::test]
async fn rings_that_share_their_tasks_are_told_as_one() {
    let (p, _, ctx) = coding().await;
    let tasks = [12, 41, 42, 43];
    for issue in &tasks[1..] {
        bound_too(&p, &ctx, *issue).await;
    }
    for issue in tasks {
        let others: Vec<_> = tasks.into_iter().filter(|n| *n != issue).map(on).collect();
        let said = waits_of(&p, issue, &format!("waits-{issue}"), json!(others));
        play(&ctx, &said).await;
    }
    // Each task that joined made it another ring.
    let before = told(&p);
    assert_eq!(before.len(), 3);
    let last = reason(&before[2]);
    assert!(
        last.contains("(in all demo#12, demo#41, demo#42, demo#43)"),
        "{last}"
    );
    for n in 0..4 {
        play(&ctx, &follow_up_tick(&p, &format!("rings-{n}"))).await;
        assert_eq!(told(&p).len(), 3, "{n}");
    }
}

/// The clock stands still, so `since` does not tell the two waits apart.
#[tokio::test]
async fn another_wait_in_the_same_second_makes_another_ring() {
    let (p, _, ctx) = coding().await;
    bound_too(&p, &ctx, 41).await;
    play(&ctx, &waits(&p, "waits-12", json!([on(41)]))).await;
    play(&ctx, &waits_of(&p, 41, "waits-41", json!([on(12)]))).await;
    play(&ctx, &follow_up_tick(&p, "known")).await;
    assert_eq!(told(&p).len(), 1);
    // The same entries again are the same wait.
    play(&ctx, &waits_of(&p, 41, "waits-41-again", json!([on(12)]))).await;
    play(&ctx, &follow_up_tick(&p, "same")).await;
    assert_eq!(told(&p).len(), 1);

    let list = json!([on(12), on(43)]);
    play(&ctx, &waits_of(&p, 41, "waits-41-other", list)).await;
    assert_eq!(told(&p).len(), 2);
    play(&ctx, &follow_up_tick(&p, "other")).await;
    assert_eq!(told(&p).len(), 2);
}

#[tokio::test]
async fn a_task_that_waits_for_itself_is_told_once() {
    let (p, _, ctx) = coding().await;
    play(&ctx, &waits(&p, "waits-1", json!([on(12)]))).await;
    play(&ctx, &follow_up_tick(&p, "itself")).await;
    assert_eq!(told(&p).len(), 1);
    assert!(reason(&told(&p)[0]).contains("demo#12 -> demo#12"));
}

/// The bridge binds this reviewer again, so that its request names an old binding.
async fn bound_anew(p: &Player, ask: &Message) {
    let key = ask.env.recipient().unwrap().key().unwrap();
    revise(p, "bridge.host-b", &format!("doc.bridge.seat.{key}"), |d| {
        let mut next = d["bindings"][0].clone();
        next["number"] = json!(2);
        d["bindings"].as_array_mut().unwrap().push(next);
    })
    .await;
}

/// The route asks a reviewer anew by itself, so there is nothing to tell.
#[tokio::test]
async fn a_reviewer_that_the_route_asks_anew_is_not_told_of() {
    let (p, unit, ctx, first) = under_review().await;
    let said = reviewer_waits(&p, "waits-1", &first, json!([on(41)]));
    play(&ctx, &said).await;
    crate::step::over(&p, &first).await;
    bound_anew(&p, &first).await;
    let answering = p.answer_requests(&unit).await;
    for m in [
        landed(&p, "landed-41", Some(41), None),
        follow_up_tick(&p, "anew"),
    ] {
        play(&ctx, &m).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0), "{}", m.env.id);
        assert!(waiting(&ctx).await.is_none());
    }
    assert!(answering.findings().is_empty());
}

/// Nothing asks anew for the review of a change that has landed.
#[tokio::test]
async fn a_reviewer_that_cannot_be_asked_again_is_told_once() {
    let (p, unit, ctx) = landed::setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    landed::accepted(&ctx, "rel-1").await;
    bridge_wrote(&p, &all(&p, "req.bridge.bind")[0]).await;
    let first = asks(&p).remove(0);
    let mut said = reviewer_waits(&p, "waits-1", &first, json!([on(41)]));
    said.env.id = "waits-73".into();
    said.env.about.as_mut().unwrap().issue = Some(landed::U);
    inject(&p, &mut said);
    play(&ctx, &said).await;
    // Its note is not over yet, which ends by itself.
    play(&ctx, &landed(&p, "landed-41", Some(41), None)).await;
    assert!(told(&p).is_empty());
    crate::step::over(&p, &first).await;
    bound_anew(&p, &first).await;
    for n in 0..3 {
        play(&ctx, &follow_up_tick(&p, &format!("refused-{n}"))).await;
        assert_eq!(told(&p).len(), 1, "{n}");
    }
    let said = told(&p).remove(0);
    let why = "it was not started: the bridge does not show";
    assert!(reason(&said).contains(why), "{}", reason(&said));
    assert_eq!(said.env.about.unwrap().issue, Some(landed::U));
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn what_is_known_of_a_list_holds_for_another_worker_that_names_it() {
    let (p, _, ctx, first) = under_review().await;
    crate::step::over(&p, &first).await;
    play(&ctx, &waits(&p, "waits-1", json!([on(41), on(42)]))).await;
    play(&ctx, &issue(&p, "closed-41", 41, "issue-closed")).await;
    assert_eq!(told(&p).len(), 1);
    let before = waiting(&ctx).await.unwrap();
    p.clock.advance(chrono::Duration::hours(1));
    let list = json!([on(42), on(41)]);
    play(&ctx, &reviewer_waits(&p, "waits-2", &first, list)).await;
    assert_eq!(told(&p).len(), 1);
    let now = waiting(&ctx).await.unwrap();
    assert_eq!(now["since"], before["since"]);
    assert_eq!(now["said"]["seat_parts"], json!(first.env.recipient()));
}

/// Both blocks are told at one time, so both reminders are due at one time.
#[tokio::test]
async fn the_reminder_of_another_worker_does_not_stand_for_this_one() {
    let (p, _, ctx, first) = under_review().await;
    let reviewer = Some(json!(first.env.recipient().unwrap()));
    play(&ctx, &blocked(&p, "blocked-impl", worker())).await;
    play(&ctx, &blocked(&p, "blocked-1", reviewer.clone())).await;
    assert_eq!(told(&p).len(), 2);
    play(
        &ctx,
        &reviewer_turn(&p, "started", "turn-2", &first, |_| ()),
    )
    .await;
    play(&ctx, &blocked(&p, "blocked-2", reviewer)).await;
    assert_eq!(told(&p).len(), 2);
    p.clock.advance(chrono::Duration::days(1));
    play(&ctx, &follow_up_tick(&p, "both")).await;
    assert_eq!(reminders(&p).len(), 2);
}
