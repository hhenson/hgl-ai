//! A failed turn is run again, up to a number of tries (#3645).
use super::*;

fn notes(p: &Player) -> Vec<Message> {
    all(p, "note.assign")
}

/// The implementor's turn on its newest note crashed.
fn crashed(p: &Player, id: &str) -> Message {
    let last = notes(p).pop();
    failed(p, id, |m| {
        if let Some(note) = last {
            m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
        }
    })
}

#[tokio::test]
async fn a_crash_gives_one_new_note_and_the_try_after_the_last_one_escalation() {
    let (mut p, unit, ctx) = coding().await;
    let mut ends = Vec::new();
    for n in 1..=3 {
        let end = crashed(&p, &format!("crash-{n}"));
        for _ in 0..2 {
            play(&ctx, &end).await;
            assert_eq!((notes(&p).len(), told(&p).len()), (n, 0));
        }
        ends.push(end);
    }
    let sent = notes(&p);
    let ids: std::collections::BTreeSet<_> = sent.iter().map(|m| &m.env.id).collect();
    assert_eq!(ids.len(), 3);
    let steps = decisions(&p, "assign");
    assert_eq!(steps.len(), 3);
    for ((note, step), end) in sent.iter().zip(&steps).zip(&ends) {
        assert_eq!(json!(note.env.recipient()), worker().unwrap());
        assert_eq!(note.body, sent[0].body);
        assert_eq!(step.body["rule"], "failed-turn-again");
        assert_eq!(step.body["trigger"], end.place.seq);
        assert_eq!(step.body["worker"], worker().unwrap());
        assert_eq!(step.body["note"]["id"], note.env.id);
        let about = note.env.about.as_ref().unwrap();
        assert_eq!(about.step.as_ref(), Some(&step.env.id));
    }

    // A round end alone has no note, and does not set the count back.
    let alone = turn(&p, "ended", "alone", |m| m.body["notes"] = json!([]));
    play(&ctx, &alone).await;
    let last = crashed(&p, "crash-4");
    for m in [&last, &last, &ends[0], &ends[2]] {
        play(&ctx, m).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (3, 1));
    }
    let said = told(&p).remove(0);
    assert_eq!(said.body["rule"], "turn-failed");
    assert_eq!(said.body["to"], "controller");
    assert!(reason(&said).contains("crash-4"));
    assert!(reason(&said).contains("after 3 new tries"));

    // A clean turn does.
    let clean = turn(&p, "ended", "clean-1", |_| ());
    play(&ctx, &clean).await;
    let next = crashed(&p, "crash-5");
    for m in [&next, &next, &last] {
        play(&ctx, m).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (4, 1));
    }
    assert!(all(&p, "req.bridge.bind").is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_reviewers_crash_repeats_its_request_until_the_last_try() {
    let (mut p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    let mut ask = first.clone();
    for n in 1..=3 {
        let end = reviewer_failed(&p, &format!("crash-{n}"), &ask);
        for _ in 0..2 {
            play(&ctx, &end).await;
            assert_eq!((asks(&p).len(), told(&p).len()), (n + 1, 0));
        }
        let next = asks(&p).pop().unwrap();
        assert_ne!(next.env.id, ask.env.id);
        assert_eq!(next.env.recipient(), first.env.recipient());
        assert_eq!(next.body["review"], first.body["review"]);
        ask = next;
    }
    // The same binding all along.
    assert_eq!(all(&p, "req.bridge.bind").len(), 1);
    let last = reviewer_failed(&p, "crash-4", &ask);
    for _ in 0..2 {
        play(&ctx, &last).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (4, 1));
    }
    assert_eq!(told(&p)[0].body["rule"], "turn-failed");
    assert!(notes(&p).is_empty());
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

const REFUSED: &str = "This content was flagged for possible risk.";

/// The provider refused the turn, which only v3 can say.
fn refused(m: &mut Message) {
    m.env.v = 3;
    m.body["ending"] = json!({"kind":"refused","why":REFUSED});
}

#[tokio::test]
async fn a_refused_turn_is_run_again_and_told_as_a_crashed_one_is() {
    let (mut p, unit, ctx) = coding().await;
    for n in 1..=4 {
        let last = notes(&p).pop();
        let end = failed(&p, &format!("refused-{n}"), |m| {
            if let Some(note) = last {
                m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
            }
            refused(m);
        });
        for _ in 0..2 {
            play(&ctx, &end).await;
            let out = (notes(&p).len(), told(&p).len());
            assert_eq!(out, (n.min(3), n / 4));
        }
    }
    let said = told(&p).remove(0);
    assert_eq!(said.body["rule"], "turn-failed");
    assert_eq!(said.body["to"], "controller");
    let why = reason(&said);
    assert!(why.contains("ending refused"), "{why}");
    assert!(why.contains(REFUSED), "{why}");
    // No account is held back for it.
    assert_eq!(quota::waiting(&ctx).await, 0);
    assert!(all(&p, "req.bridge.bind").is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_reviewers_refused_turn_repeats_its_request_on_the_same_binding() {
    let (p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    let end = reviewer_turn(&p, "failed", "refused-1", &first, refused);
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
    }
    let next = asks(&p).pop().unwrap();
    assert_eq!(next.env.recipient(), first.env.recipient());
    assert_eq!(next.body["review"], first.body["review"]);
    assert_eq!(all(&p, "req.bridge.bind").len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_idle_end_is_told_from_v3_as_from_v2() {
    for v in [2, 3] {
        let (p, _, ctx) = coding().await;
        play(&ctx, &idle(&p, "idle-1", |m| m.env.v = v)).await;
        let said = told(&p);
        assert_eq!(said.len(), 1, "v{v}");
        assert_eq!(said[0].body["rule"], "worker-stalled", "v{v}");
    }
}

#[tokio::test]
async fn the_number_of_tries_is_a_setting() {
    let file = HostFile::new("failed-turns");
    for tries in [0, 1] {
        file.set(&format!("failed_turn_tries = {tries}"));
        let (p, _, ctx) = coding().await;
        let d = file.start(service());
        for n in 1..=2 {
            let end = crashed(&p, &format!("crash-{n}"));
            assert_eq!(d.handle(&ctx, &end).await, Handled::Done);
        }
        assert_eq!((notes(&p).len(), told(&p).len()), (tries, 2 - tries));
    }
}

#[tokio::test]
async fn a_cut_at_any_write_gives_one_note_and_one_decision() {
    for (point, after) in [
        ("doc.coordinator.pool", 0),
        ("doc.coordinator.pool", 1),
        ("assign-inbox", 0),
        ("assign-inbox-ack", 0),
        ("evt.coordinator.decision", 0),
    ] {
        let (p, _, ctx) = coding().await;
        let end = crashed(&p, "crash-1");
        stopped(&p, &ctx, &end, point, after).await;
        for _ in 0..2 {
            play(&ctx, &end).await;
        }
        let out = (notes(&p).len(), decisions(&p, "assign").len());
        assert_eq!(out, (1, 1), "{point} {after}");
        assert!(told(&p).is_empty(), "{point} {after}");
    }
}

/// Its work is done, or another binding has it.
#[tokio::test]
async fn a_turn_with_nothing_to_repeat_is_told_at_once() {
    for how in ["ready", "rebound", "no-note"] {
        let (p, unit, ctx) = coding().await;
        let answering = p.answer_requests(&unit).await;
        match how {
            "ready" => {
                let mut m = ready(0, HEAD, None);
                m.env.id = "ready-1".into();
                inject(&p, &mut m);
                play(&ctx, &m).await;
            }
            "rebound" => {
                revise(&p, "bridge.host-a", IMPL, |d| {
                    let next = json!({"number":2,"host":"host-a","account":"claude-b",
                        "model":"model-a"});
                    d["bindings"].as_array_mut().unwrap().push(next);
                })
                .await;
            }
            _ => (),
        }
        let end = failed(&p, "crash-1", |m| {
            if how == "no-note" {
                m.body["notes"] = json!([]);
            }
        });
        for _ in 0..2 {
            play(&ctx, &end).await;
            assert_eq!((notes(&p).len(), told(&p).len()), (0, 1), "{how}");
        }
        assert!(answering.findings().is_empty());
    }
}

fn on_purpose(m: &mut Message) {
    m.body["ending"] = json!({"kind":"controller-ended","reason":"the build is stuck"});
}

/// What `why` prints of the task, with its timeline folded through this decision.
async fn why(p: &Player, ctx: &Ctx, said: &Message) -> String {
    let (at, id) = (said.place.seq, &said.env.id);
    let doc = json!({"repo":"demo","issue":12,"folded":{"place":at,"id":id},
        "rows":[{"place":at,"id":id,"kind":said.env.kind,"sender":said.env.sender,
            "at":"20261219T090000Z","state":"QUEUED"}]});
    let state = p.connect("state");
    let key = "doc.state.timeline.demo.12";
    state.doc_create(key, doc).await.unwrap();
    let task = serde_json::from_value(json!({"repo":"demo","issue":12})).unwrap();
    let (done, _) = hgl_ai_coordinator::why::why(ctx.hub.as_ref(), &task)
        .await
        .unwrap();
    done.text
}

#[tokio::test]
async fn a_turn_ended_on_purpose_is_not_run_again_until_an_assign() {
    use crate::step::{assign, request, set_aside, take};
    let (mut p, unit, ctx) = coding().await;
    let end = failed(&p, "ended-1", on_purpose);
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (0, 1));
    }

    let mut ask = request("ov-1", 12, assign());
    ask.body["item"]["repo"] = json!("demo");
    set_aside(take(&ctx, &ask).await);
    let sent = notes(&p);
    assert_eq!(sent.len(), 1);
    assert_eq!(json!(sent[0].env.recipient()), worker().unwrap());
    assert_eq!(decisions(&p, "assign")[0].body["rule"], "override");
    // The end that comes again takes nothing back and adds nothing.
    play(&ctx, &end).await;
    assert_eq!((notes(&p).len(), told(&p).len()), (1, 1));

    let text = why(&p, &ctx, &told(&p)[0]).await;
    for part in [
        "a person or the controller ended turn",
        "waits for an assign or a note",
        "the build is stuck",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_review_ended_on_purpose_is_not_asked_again() {
    let (p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    let end = reviewer_turn(&p, "failed", "ended-1", &first, on_purpose);
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (1, 1));
    }
    let said = told(&p).remove(0);
    let step = format!("override step demo#12 review --pr 40 --head {HEAD}");
    for part in ["a person or the controller ended turn", step.as_str()] {
        assert!(reason(&said).contains(part), "{part}: {}", reason(&said));
    }
    assert!(!reason(&said).contains("assign"), "{}", reason(&said));
    assert!(answering.findings().is_empty());
}

/// Its Ready goes on through review, so the task waits for nobody.
#[tokio::test]
async fn a_turn_ended_on_purpose_with_its_ready_in_hand_asks_for_no_assign() {
    let (p, unit, ctx) = coding().await;
    let answering = p.answer_requests(&unit).await;
    let mut m = ready(0, HEAD, None);
    m.env.id = "ready-1".into();
    inject(&p, &mut m);
    play(&ctx, &m).await;
    let end = failed(&p, "ended-1", on_purpose);
    play(&ctx, &end).await;
    assert_eq!((notes(&p).len(), told(&p).len()), (0, 1));
    let said = told(&p).remove(0);
    assert!(reason(&said).contains("it is not run again"));
    assert!(!reason(&said).contains("waits for"), "{}", reason(&said));
    assert!(answering.findings().is_empty());
}

const NO_CHECKOUT: &str = "no checkout for demo#12";

/// Roles could not prepare the turn, so it states no head and no `idle`.
fn not_prepared(m: &mut Message) {
    let b = m.body.as_object_mut().unwrap();
    for field in ["start_head", "end_head", "forge_has"] {
        b.remove(field);
    }
    b.insert("outcome".into(), json!("prep-failed"));
    b.insert("error".into(), json!(NO_CHECKOUT));
}

/// The implementor's turn on its newest note was not prepared.
fn unprepared(p: &Player, id: &str) -> Message {
    let last = notes(p).pop();
    turn(p, "ended", id, |m| {
        if let Some(note) = last {
            m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
        }
        not_prepared(m);
    })
}

/// #4419: nothing else runs it again or tells anyone.
#[tokio::test]
async fn a_second_unprepared_turn_in_a_row_is_told_and_an_assign_starts_the_worker() {
    use crate::step::{assign, over, request, set_aside, take};
    let (mut p, unit, ctx) = coding().await;
    let first = unprepared(&p, "prep-1");
    for _ in 0..2 {
        play(&ctx, &first).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (1, 0));
    }
    assert_eq!(decisions(&p, "assign")[0].body["rule"], "failed-turn-again");
    let second = unprepared(&p, "prep-2");
    for m in [&second, &second, &first] {
        play(&ctx, m).await;
        assert_eq!((notes(&p).len(), told(&p).len()), (1, 1));
    }
    let said = told(&p).remove(0);
    assert_eq!(said.body["rule"], "turn-failed");
    assert_eq!(said.body["to"], "controller");
    assert_eq!(said.body["trigger"], second.place.seq);
    for part in [
        "prep-2",
        "ended prep-failed, 2 in a row",
        "hgl-ai coordinator override step demo#12 assign --reason TEXT",
        NO_CHECKOUT,
    ] {
        assert!(reason(&said).contains(part), "{part}: {}", reason(&said));
    }

    over(&p, &notes(&p)[0]).await;
    let mut ask = request("ov-1", 12, assign());
    ask.body["item"]["repo"] = json!("demo");
    set_aside(take(&ctx, &ask).await);
    let sent = notes(&p);
    assert_eq!(sent.len(), 2);
    assert_eq!(json!(sent[1].env.recipient()), worker().unwrap());
    play(&ctx, &second).await;
    assert_eq!((notes(&p).len(), told(&p).len()), (2, 1));
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_turn_that_ran_sets_the_count_of_unprepared_ones_back() {
    for (between, sent) in [("clean", 2), ("crash", 3)] {
        let (p, _, ctx) = coding().await;
        play(&ctx, &unprepared(&p, "prep-1")).await;
        let ran = match between {
            "clean" => turn(&p, "ended", "ran-1", |_| ()),
            _ => crashed(&p, "ran-1"),
        };
        play(&ctx, &ran).await;
        play(&ctx, &unprepared(&p, "prep-2")).await;
        let out = (notes(&p).len(), told(&p).len());
        assert_eq!(out, (sent, 0), "{between}");
        play(&ctx, &unprepared(&p, "prep-3")).await;
        let out = (notes(&p).len(), told(&p).len());
        assert_eq!(out, (sent, 1), "{between}");
    }
}

#[tokio::test]
async fn a_reviewers_second_unprepared_turn_names_the_review_step() {
    let (p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    let end = reviewer_turn(&p, "ended", "prep-1", &first, not_prepared);
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
    }
    let next = asks(&p).pop().unwrap();
    let end = reviewer_turn(&p, "ended", "prep-2", &next, not_prepared);
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 1));
    }
    let said = told(&p).remove(0);
    let step = format!("override step demo#12 review --pr 40 --head {HEAD}");
    for part in [step.as_str(), NO_CHECKOUT] {
        assert!(reason(&said).contains(part), "{part}: {}", reason(&said));
    }
    assert!(answering.findings().is_empty());
}

/// It states no head, so the head is where the turn before it ended.
#[tokio::test]
async fn an_unprepared_turn_with_its_ready_in_hand_asks_for_no_assign() {
    let (p, unit, ctx) = coding().await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &turn(&p, "ended", "clean-1", |_| ())).await;
    let mut m = ready(0, HEAD, None);
    m.env.id = "ready-1".into();
    inject(&p, &mut m);
    play(&ctx, &m).await;
    play(&ctx, &unprepared(&p, "prep-1")).await;
    assert_eq!((notes(&p).len(), told(&p).len()), (0, 1));
    let said = told(&p).remove(0);
    assert!(reason(&said).contains("it is not run again"));
    assert!(!reason(&said).contains("waits for"), "{}", reason(&said));
    assert!(answering.findings().is_empty());
}
