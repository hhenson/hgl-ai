//! A task that names what it waits for sleeps, and starts once when that is over
//! (#7240).
use super::*;
use crate::question::{answer, ask};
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

fn landed(p: &Player, id: &str, issue: Option<u64>, pr: Option<u64>) -> Message {
    let mut m = event("lander/evt.lander.landed.v1.examples/ok/by-rules", 0);
    m.env.id = id.into();
    let about = m.env.about.as_mut().unwrap();
    about.repo = Some("demo".into());
    (about.issue, about.pr) = (issue, pr);
    about.head = Some(HEAD.into());
    inject(p, &mut m);
    m
}

fn issue(p: &Player, id: &str, issue: u64, kind: &str) -> Message {
    let mut m = event("forge/evt.forge.issue.v1.examples/ok/closed", 0);
    m.env.id = id.into();
    m.env.about.as_mut().unwrap().repo = Some("demo".into());
    m.body = json!({"kind":kind,"number":issue});
    if kind == "issue-closed" {
        m.body["closed_at"] = json!("2026-12-20T09:00:00Z");
    }
    inject(p, &mut m);
    m
}

fn pull(p: &Player, id: &str, kind: &str) -> Message {
    let mut m = pr(0, "merged", HEAD, None);
    m.env.id = id.into();
    m.env.about.as_mut().unwrap().pr = Some(70);
    match kind {
        "pull-request-merged" => (),
        "pull-request-opened" => m.body = json!({"kind":kind}),
        _ => m.body = json!({"kind":kind,"closed_at":"2026-12-20T09:00:00Z"}),
    }
    inject(p, &mut m);
    m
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
        play(&ctx, &landed(&p, "landed-70", None, Some(70))).await;
        assert_eq!(starts(&p).len(), started, "{kind}");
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
    play(&ctx, &follow_up_tick(&p, "answered")).await;
    assert!(starts(&p).is_empty());
    play(&ctx, &turn(&p, "started", "answer", |_| ())).await;
    assert!(waiting(&ctx).await.is_none());
    play(&ctx, &follow_up_tick(&p, "taken")).await;
    assert!(starts(&p).is_empty() && told(&p).is_empty());
}

#[tokio::test]
async fn two_tasks_that_wait_for_each_other_are_told_once() {
    let (p, _, ctx) = coding().await;
    let mut doc = ctx.hub.doc_get(IMPL).await.unwrap().unwrap().value;
    doc["issue"] = json!(41);
    if doc["seat"].is_object() {
        doc["seat"]["issue"] = json!(41);
    }
    let bridge = p.connect("bridge.host-a");
    let key = "doc.bridge.seat.worker.impl.demo.41";
    bridge.doc_create(key, doc).await.unwrap();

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
