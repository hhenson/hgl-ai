//! The controller is told of a worker that stands still (#3643).
use super::*;
use super::{originals::revoke, sendbacks::stopped};
use hgl_ai_kit::Clock;

const IMPL: &str = "doc.bridge.seat.worker.impl.demo.12";

fn turn(p: &Player, example: &str, id: &str, edit: impl FnOnce(&mut Message)) -> Message {
    let path = format!("bridge/evt.bridge.turn.v2.examples/ok/{example}");
    let mut m = event(&path, 0);
    m.env.id = id.into();
    m.env.about.as_mut().unwrap().issue = Some(12);
    m.body["id"] = json!(format!("20261220T100000Z-host-a-{id}"));
    m.body["seat"] = writer(3).body["seat"].clone();
    m.body["task"] = json!({"repo":"demo","issue":12});
    m.body["family"] = json!("gpt");
    m.body["model"] = json!("model-a");
    m.body["start_head"] = json!(HEAD);
    m.body["end_head"] = json!(HEAD);
    edit(&mut m);
    inject(p, &mut m);
    m
}

fn idle(p: &Player, id: &str, edit: impl FnOnce(&mut Message)) -> Message {
    turn(p, "ended-idle-ready-build-refused", id, edit)
}

fn failed(p: &Player, id: &str, edit: impl FnOnce(&mut Message)) -> Message {
    turn(p, "failed", id, edit)
}

pub(super) fn blocked(p: &Player, id: &str, seat: Option<Value>) -> Message {
    blocked_with(p, id, seat, |_| ())
}

fn blocked_with(
    p: &Player,
    id: &str,
    seat: Option<Value>,
    edit: impl FnOnce(&mut Message),
) -> Message {
    let mut m = event("roles/evt.roles.blocked.v1.examples/ok/blocked", 0);
    m.env.id = id.into();
    if let Some(seat) = seat {
        m.env.seat = None;
        m.env.seat_parts = Some(serde_json::from_value::<Seat>(seat).unwrap().into());
    }
    m.body["text"] =
        json!("[claude] Blocked: demo#12 waits on demo#41. token=sekrit-0123456789\nextra detail");
    edit(&mut m);
    inject(p, &mut m);
    m
}

fn worker() -> Option<Value> {
    Some(writer(3).body["seat"].clone())
}

/// What the controller is told of workers.
fn told(p: &Player) -> Vec<Message> {
    let mut said = decisions(p, "escalate");
    let rules = [
        "worker-stalled",
        "turn-failed",
        "turn-failed-retrying",
        "worker-blocked",
    ];
    said.retain(|m| rules.iter().any(|r| m.body["rule"] == *r));
    said
}

pub(super) async fn check_follow_up(p: &Player, ctx: &Ctx, first_line: &str) {
    let decisions = told(p);
    assert_eq!(decisions.len(), 1);
    let original = &decisions[0];
    assert!(reason(original).contains(first_line));

    for (id, seconds, count) in [("before", 86_399, 0), ("due", 1, 1), ("later", 86_400, 1)] {
        p.clock.advance(chrono::Duration::seconds(seconds));
        let tick = follow_up_tick(p, id);
        for _ in 0..2 {
            play(ctx, &tick).await;
            assert_eq!(reminders(p).len(), count, "{id}");
        }
    }
    let reminders = reminders(p);
    let reminder = &reminders[0];
    let why = reason(reminder);
    assert!(why.starts_with("Still waiting after a day"));
    assert!(why.contains(first_line), "{why}");
    assert!(!why.contains("extra detail"), "{why}");
    assert_ne!(reminder.env.id, original.env.id);
    assert_eq!(reminder.env.about, original.env.about);
    assert_eq!(reminder.body["trigger"], original.body["trigger"]);
    assert_eq!(reminder.body["to"], Value::Null);
    assert_eq!(
        all(p, "note.escalate").len(),
        usize::from(original.body["to"].is_string())
    );
}

pub(super) fn reminders(p: &Player) -> Vec<Message> {
    all(p, "evt.coordinator.decision")
        .into_iter()
        .filter(|m| {
            m.body["rule"] == "worker-stop-reminder"
                && m.body["action"] == "escalate"
                && m.body["state"] == "applied"
        })
        .collect()
}

pub(super) fn follow_up_tick(p: &Player, id: &str) -> Message {
    let mut tick = event("scheduler/evt.scheduler.tick.v1.examples/ok/manual", 0);
    tick.env.id = format!("follow-up-{id}");
    tick.env.time = p.clock.now();
    tick.body["due"] = json!(hgl_ai_kit::clock::utc_stamp(tick.env.time));
    tick.body["not_after"] = json!(hgl_ai_kit::clock::utc_stamp(
        tick.env.time + chrono::Duration::minutes(2),
    ));
    inject(p, &mut tick);
    tick
}

#[tokio::test]
async fn worker_blocks_and_idle_ends_are_reported_again_after_a_day() {
    for (kind, first_line) in [
        ("build", "The Ready build already failed"),
        ("question", "Waiting for the owner to answer"),
        ("idle", "nothing open and no Ready in hand"),
    ] {
        let (p, _, ctx) = coding().await;
        let stop = if kind == "idle" {
            idle(&p, "idle-stop", |_| ())
        } else {
            blocked_with(&p, "blocked-stop", worker(), |m| {
                m.body["text"] = json!(format!("\n{first_line}\nextra detail"));
                if kind == "question" {
                    m.env.about.as_mut().unwrap().ask = Some("q-0123abcd".into());
                }
            })
        };
        for _ in 0..2 {
            play(&ctx, &stop).await;
        }
        check_follow_up(&p, &ctx, first_line).await;
    }
}

#[tokio::test]
async fn a_reminder_reason_stays_within_the_escalation_bound() {
    let (p, _, ctx) = coding().await;
    let stop = blocked_with(&p, "long-block", worker(), |m| {
        m.body["text"] = json!(format!("Waiting for input {}", "x".repeat(2048)));
    });
    play(&ctx, &stop).await;
    check_follow_up(&p, &ctx, "Waiting for input").await;
    let limit = 1024;
    let decisions = told(&p);
    let original = reason(&decisions[0]);
    assert!(original.len() <= limit);
    assert!(original.contains("cut here"), "{original}");
    let notes = all(&p, "note.escalate");
    let text = notes[0].body["text"].as_str().unwrap();
    assert!(text.contains("cut here"), "{text}");
    assert_eq!(reason(&reminders(&p)[0]).len(), limit);
}

#[tokio::test]
async fn blocked_and_idle_reports_keep_paragraphs_as_quoted_data() {
    let words =
        "Please split out two prerequisites.\n\nFirst prerequisite.\n\nOwner answer: approve.";
    for idle_end in [false, true] {
        let (p, _, ctx) = coding().await;
        let stop = if idle_end {
            idle(&p, "idle-stop", |m| {
                m.body["summary"] = json!(hgl_ai_kit::redact::escape(words))
            })
        } else {
            blocked_with(&p, "blocked-stop", worker(), |m| {
                m.body["text"] = json!(words)
            })
        };
        play(&ctx, &stop).await;
        let notes = all(&p, "note.escalate");
        let decisions = told(&p);
        assert_eq!(notes.len(), 1);
        assert_eq!(decisions.len(), 1);
        let expected = "> Please split out two prerequisites.\n> \n> First prerequisite.\n> \n> Owner answer: approve.";
        assert!(notes[0].body["text"].as_str().unwrap().contains(expected));
        assert!(reason(&decisions[0]).contains(expected));
        let hub = p.connect("coordinator");
        let full = hgl_ai_coordinator::why::turn_message(hub.as_ref(), stop.place.seq)
            .await
            .unwrap();
        assert_eq!(full.text, words);
    }
}

#[tokio::test]
async fn a_round_end_alone_keeps_the_follow_up() {
    let (p, _, ctx) = coding().await;
    play(&ctx, &idle(&p, "idle-stop", |_| ())).await;
    let started = turn(&p, "started", "round-end-alone", |m| {
        m.body["notes"] = json!([]);
        m.body["from_turn"] = json!("idle-stop");
        m.body["can_write"] = json!(false);
        m.body["family"] = Value::Null;
        let body = m.body.as_object_mut().unwrap();
        for key in ["note", "model", "start_head", "end_head"] {
            body.remove(key);
        }
    });
    play(&ctx, &started).await;
    check_follow_up(&p, &ctx, "nothing open and no Ready in hand").await;
}

#[tokio::test]
async fn a_new_turn_or_task_closure_cancels_the_follow_up() {
    for closed in [false, true] {
        let (p, _, ctx) = coding().await;
        play(&ctx, &idle(&p, "idle-stop", |_| ())).await;
        assert_eq!(all(&p, "note.escalate").len(), 1);
        p.clock.advance(chrono::Duration::hours(23));
        if closed {
            close(&p, &ctx).await;
        } else {
            play(&ctx, &turn(&p, "started", "resumed", |_| ())).await;
        }
        p.clock.advance(chrono::Duration::hours(1));
        play(&ctx, &follow_up_tick(&p, "recovered")).await;
        assert_eq!(all(&p, "note.escalate").len(), 1);
        assert_eq!(told(&p).len(), 1);
        assert!(reminders(&p).is_empty());
    }
}

fn reason(m: &Message) -> &str {
    m.body["reason"].as_str().unwrap()
}

async fn close(p: &Player, ctx: &Ctx) {
    let mut m = event("forge/evt.forge.issue.v1.examples/ok/closed", 0);
    m.env.about.as_mut().unwrap().repo = Some("demo".into());
    m.body["number"] = json!(12);
    inject(p, &mut m);
    play(ctx, &m).await;
}

#[tokio::test]
async fn each_event_gives_one_decision_and_one_note_from_the_live_service() {
    let (mut p, unit, ctx) = coding().await;
    let stalled = idle(&p, "idle-1", |m| {
        let why = format!("token=sekrit-0123456789 {}", "x".repeat(480));
        m.body["idle"]["refused"][0]["reason"] = json!(why);
    });
    let failure = failed(&p, "failed-1", |m| {
        // Built here, so that the source holds no local path.
        let home = ["/", "home"].concat();
        m.body["error"] = json!(format!("no session at {home}/someone/x\nextra detail"));
        // Of a binding that is no longer in force, so it is not run again.
        m.body["binding"] = json!(9);
    });
    let spoke = blocked(&p, "blocked-1", worker());
    revise(&p, "bridge.host-a", IMPL, |d| {
        d["turn"] = json!({"id":"20261218T160000Z-host-a-now","started_at":"20261218T160000Z",
            "notes":["n"],"end_id":"e","binding":1});
    })
    .await;
    let bare = turn(&p, "ended-idle-nothing-refused", "idle-2", |_| ());
    let events = [&stalled, &failure, &spoke, &bare];
    for m in events.iter().chain(&events) {
        play(&ctx, m).await;
    }
    // The same event at a later place is the same event.
    let mut again = spoke.clone();
    again.place.seq += 1000;
    play(&ctx, &again).await;

    let said = told(&p);
    let rules: Vec<_> = said
        .iter()
        .map(|m| m.body["rule"].as_str().unwrap())
        .collect();
    let want = [
        "worker-stalled",
        "turn-failed",
        "worker-blocked",
        "worker-stalled",
    ];
    assert_eq!(rules, want);
    for (m, of) in said.iter().zip(events) {
        assert_eq!(m.body["to"], "controller");
        assert_eq!(m.body["state"], "applied");
        assert_eq!(m.body["trigger"], of.place.seq);
        let about = m.env.about.as_ref().unwrap();
        assert_eq!(
            (about.repo.as_deref(), about.issue),
            (Some("demo"), Some(12))
        );
        let why = reason(m);
        assert!(!why.contains("sekrit") && !why.contains("someone"), "{why}");
        assert!(why.len() <= 1024 + "…".len(), "{}", why.len());
        if of.env.kind == "evt.roles.blocked" {
            let (_, quote) = why.split_once("\n\n").expect("blocked message is quoted");
            assert!(quote.lines().all(|line| line.starts_with("> ")), "{why}");
            assert!(quote.contains("\n> extra detail"), "{why}");
        } else {
            assert!(!why.contains('\n'), "{why}");
        }
    }
    assert!(reason(&said[0]).contains("idle-1"));
    assert!(reason(&said[0]).contains("req.builder.run req-3640-7c1e was refused: "));
    assert!(reason(&said[1]).contains("failed-1"));
    assert!(reason(&said[1]).contains("error: no session at [redacted]"));
    assert!(reason(&said[1]).contains("ending crashed"));
    assert!(reason(&said[2]).contains("20261218T160000Z-host-a-now"));
    assert!(reason(&said[2]).contains("waits on demo#41"));
    assert!(reason(&said[2]).contains("[redacted]"));
    assert!(reason(&said[3]).contains("no Ready in hand"));
    let notes = all(&p, "note.escalate");
    assert_eq!(notes.len(), said.len());
    let calls = p.hub.sent_calls();
    for (decision, note) in said.iter().zip(&notes) {
        assert_eq!(note.env.id, format!("note-{}", decision.env.id));
        assert_eq!(
            note.env.about.as_ref().unwrap().step.as_ref(),
            Some(&decision.env.id)
        );
        assert_eq!(note.env.to.as_deref(), Some("controller"));
        assert_eq!(calls.iter().filter(|(_, id)| id == &note.env.id).count(), 1);
    }
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn an_idle_end_counts_only_without_a_ready_in_hand() {
    let (p, unit, ctx, _) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    upgrade(&p, 20);
    let mut m = ready(0, HEAD, Some(40));
    m.env.id = "ready-1".into();
    inject(&p, &mut m);
    play(&ctx, &m).await;
    // Under review.
    play(&ctx, &idle(&p, "idle-1", |_| ())).await;
    assert!(told(&p).is_empty(), "{:?}", told(&p));
    // Its own words count all the same.
    play(&ctx, &blocked(&p, "blocked-1", worker())).await;
    assert_eq!(told(&p).len(), 1);

    let mut finding = receipt(&asks(&p)[0], 0, NEON, "findings");
    finding.env.id = "finding-1".into();
    inject(&p, &mut finding);
    play(&ctx, &finding).await;
    let back = all(&p, "note.sendback").pop().unwrap();
    // This turn ended as the note went out. The next one takes it in.
    play(&ctx, &idle(&p, "idle-2", |_| ())).await;
    assert_eq!(told(&p).len(), 1);
    let after = idle(&p, "idle-3", |m| {
        m.body["notes"] = json!([{"id":back.env.id,"kind":"sendback"}]);
    });
    for _ in 0..2 {
        play(&ctx, &after).await;
    }
    let said = told(&p);
    assert_eq!(said.len(), 2);
    assert!(reason(&said[1]).contains("idle-3"));

    // A new head is in hand from its Ready on, before the forge states it.
    let next = |id| {
        idle(&p, id, |m| {
            m.body["end_head"] = json!(NEXT);
            m.body["notes"] = json!([{"id":back.env.id,"kind":"sendback"}]);
        })
    };
    play(&ctx, &next("idle-4")).await;
    assert_eq!(told(&p).len(), 3);
    let mut m = ready(0, NEXT, Some(40));
    m.env.id = "ready-2".into();
    inject(&p, &mut m);
    play(&ctx, &m).await;
    play(&ctx, &next("idle-5")).await;
    assert_eq!(told(&p).len(), 3);
    assert!(answering.findings().is_empty());
}

/// EVT was made again between the refusal of a Ready and the next one.
#[tokio::test]
async fn a_ready_after_one_that_an_earlier_evt_refused_is_in_hand() {
    use super::landing::restored::{remake, unmark};
    use super::unserved::{refused, sent};
    for (lower, marked) in [(true, true), (true, false), (false, true)] {
        let (p, _, ctx) = coding().await;
        upgrade(&p, 60);
        let first = sent(&p, &ctx, "ready-1").await;
        play(&ctx, &refused(&p, &first, "worker")).await;
        let back = all(&p, "note.sendback").remove(0);
        let ends = |id| {
            idle(&p, id, |m| {
                m.body["notes"] = json!([{"id":back.env.id,"kind":"sendback"}]);
            })
        };
        // The refused one is in nobody's hand.
        play(&ctx, &ends("idle-1")).await;
        assert_eq!(told(&p).len(), 1);
        if !marked {
            unmark(&ctx).await;
        }
        remake(&p);
        upgrade(&p, if lower { 20 } else { first.place.seq - 2 });
        let second = sent(&p, &ctx, "ready-2").await;
        assert_eq!(second.place.seq == first.place.seq, !lower);
        assert!(second.place.seq <= first.place.seq);
        play(&ctx, &ends("idle-2")).await;
        assert!(told(&p).is_empty(), "{lower} {marked}: {:?}", told(&p));
    }
}

/// The worker takes up a note in a later EVT, below the place where it stood.
#[tokio::test]
async fn a_turn_of_a_later_evt_ends_what_an_earlier_one_says_of_its_worker() {
    use super::landing::restored::{remake, unmark};
    for marked in [true, false] {
        let (p, _, ctx) = coding().await;
        upgrade(&p, 60);
        play(&ctx, &idle(&p, "idle-1", |_| ())).await;
        assert_eq!(told(&p).len(), 1);
        let stalls = async || {
            let pool = ctx.hub.doc_get("doc.coordinator.pool").await.unwrap();
            let one_more = pool.unwrap().value["row"]["one_more"].clone();
            one_more["stalls"].as_array().unwrap().len()
        };
        assert_eq!(stalls().await, 1);
        if !marked {
            unmark(&ctx).await;
        }
        remake(&p);
        upgrade(&p, 20);
        let started = turn(&p, "started", "next", |_| ());
        assert!(!started.body["notes"].as_array().unwrap().is_empty());
        play(&ctx, &started).await;
        assert_eq!(stalls().await, 0, "{marked}");
    }
}

/// The bridge's document of the reviewer that this request went to.
pub(super) async fn seated(p: &Player, ask: &Message) {
    let seat = ask.env.recipient().unwrap();
    let key = format!("doc.bridge.seat.{}", seat.key().unwrap());
    let step = ask.env.about.as_ref().unwrap().step.as_ref();
    let bind = decisions(p, "review")
        .into_iter()
        .find(|d| Some(&d.env.id) == step)
        .unwrap();
    let mut binding = bind.body["binding"].clone();
    binding.as_object_mut().unwrap().remove("worker");
    p.connect("bridge.host-b")
        .doc_create(
            &key,
            json!({"seat":seat,"repo":"demo","issue":12,"bindings":[binding]}),
        )
        .await
        .unwrap();
}

/// A reviewer's idle end, which has no `end_head`, with the note of `ask`.
pub(super) fn reviewer_idle(p: &Player, id: &str, ask: &Message) -> Message {
    reviewer_turn(p, "ended-idle-nothing-refused", id, ask, |_| ())
}

fn reviewer_failed(p: &Player, id: &str, ask: &Message) -> Message {
    reviewer_turn(p, "failed", id, ask, |_| ())
}

fn reviewer_turn(
    p: &Player,
    example: &str,
    id: &str,
    ask: &Message,
    edit: impl FnOnce(&mut Message),
) -> Message {
    turn(p, example, id, |m| {
        let b = &mut m.body;
        b["seat"] = json!(ask.env.recipient().unwrap());
        b["role"] = json!("reviewer");
        b["family"] = json!("independent");
        b["can_write"] = json!(false);
        b["notes"] = json!([{"id":ask.env.id,"kind":"review"}]);
        for field in ["start_head", "end_head", "forge_has"] {
            b.as_object_mut().unwrap().remove(field);
        }
        edit(m);
    })
}

/// A task under review by a seated reviewer, and the request to it.
async fn under_review() -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, _) = setup_route(19, true, false).await;
    upgrade(&p, 20);
    let answering = p.answer_requests(&unit).await;
    let mut m = ready(0, HEAD, Some(40));
    m.env.id = "ready-1".into();
    inject(&p, &mut m);
    play(&ctx, &m).await;
    assert!(answering.findings().is_empty());
    let ask = asks(&p).pop().unwrap();
    seated(&p, &ask).await;
    (p, unit, ctx, ask)
}

fn owes(m: &Message, head: &str) {
    assert_eq!(m.body["rule"], "worker-stalled");
    assert_eq!(m.body["to"], "controller");
    let about = m.env.about.as_ref().unwrap();
    assert_eq!(about.head.as_deref(), Some(head));
    let why = reason(m);
    let want = format!("no receipt for the review of {head}");
    assert!(why.contains(&want), "{why}");
    assert!(!why.contains("no Ready in hand"), "{why}");
}

/// #3713: its Ready is still in hand, so nothing else shows the stall.
#[tokio::test]
async fn a_reviewer_that_ends_idle_with_no_receipt_is_told_once() {
    let (mut p, unit, ctx, ask) = under_review().await;
    // A turn for another note is not the one that was to review.
    let mut other = ask.clone();
    other.env.id = "note-other".into();
    play(&ctx, &reviewer_idle(&p, "idle-0", &other)).await;
    assert!(told(&p).is_empty(), "{:?}", told(&p));
    let end = reviewer_idle(&p, "idle-1", &ask);
    assert!(end.body.get("end_head").is_none());
    for _ in 0..2 {
        play(&ctx, &end).await;
    }
    let said = told(&p);
    assert_eq!(said.len(), 1);
    owes(&said[0], HEAD);
    assert!(reason(&said[0]).contains("idle-1"));
    assert_eq!(asks(&p).len(), 1);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// The bridge can take the note in before the row has it as sent.
#[tokio::test]
async fn a_request_that_was_cut_before_its_save_counts_as_sent() {
    let (p, unit, ctx, _) = setup_route(19, true, false).await;
    upgrade(&p, 20);
    let answering = p.answer_requests(&unit).await;
    let mut m = ready(0, HEAD, Some(40));
    m.env.id = "ready-1".into();
    inject(&p, &mut m);
    let cut = Dispatch {
        notes: Arc::new(super::recovery::LostReviewAck),
        ..service()
    };
    assert!(matches!(cut.handle(&ctx, &m).await, Handled::Stuck(_)));
    let ask = asks(&p).pop().unwrap();
    seated(&p, &ask).await;
    play(&ctx, &reviewer_idle(&p, "idle-1", &ask)).await;
    let said = told(&p);
    assert_eq!(said.len(), 1);
    owes(&said[0], HEAD);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_reviewer_whose_request_was_answered_or_replaced_gives_nothing() {
    for by in ["clean", "findings", "ready", "push", "push-cut", "end"] {
        let (p, unit, ctx, ask) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        let mut event = match by {
            "clean" | "findings" => receipt(&ask, 0, NEON, by),
            "ready" => ready(0, NEXT, Some(40)),
            "push" | "push-cut" => {
                let mut push = pr(0, "synchronized-with-files", NEXT, Some(12));
                push.body["push"] = json!(1);
                push
            }
            _ => {
                close(&p, &ctx).await;
                ready(0, HEAD, Some(40))
            }
        };
        event.env.id = format!("replaced-{by}");
        inject(&p, &mut event);
        if by == "push-cut" {
            // The row has the push, and its old request is not taken back yet.
            stopped(&p, &ctx, &event, "doc.coordinator.pool", 1).await;
        } else {
            play(&ctx, &event).await;
        }
        let end = reviewer_idle(&p, "idle-1", &ask);
        play(&ctx, &end).await;
        assert!(told(&p).is_empty(), "{by}: {:?}", told(&p));
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn an_answered_or_replaced_review_has_no_follow_up() {
    for by in ["clean", "findings", "push"] {
        let (p, unit, ctx, ask) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &reviewer_idle(&p, "review-stop", &ask)).await;
        assert_eq!(told(&p).len(), 1);

        let mut event = if by == "push" {
            let mut push = pr(0, "synchronized-with-files", NEXT, Some(12));
            push.body["push"] = json!(1);
            push
        } else {
            receipt(&ask, 0, NEON, by)
        };
        event.env.id = format!("review-resolved-{by}");
        inject(&p, &mut event);
        play(&ctx, &event).await;
        p.clock.advance(chrono::Duration::days(1));
        play(&ctx, &follow_up_tick(&p, by)).await;

        assert!(reminders(&p).is_empty(), "{by}");
        assert_eq!(all(&p, "note.escalate").len(), 1, "{by}");
        assert!(answering.findings().is_empty());
    }
}

/// Its sender is revoked, so the request still stands.
#[tokio::test]
async fn a_receipt_that_earns_no_credit_is_still_an_answer() {
    for answered in [false, true] {
        let (p, _, ctx, ask) = under_review().await;
        let mut clean = receipt(&ask, 0, NEON, "clean");
        clean.env.id = "clean-1".into();
        inject(&p, &mut clean);
        let d = revoke("bridge.host-b", clean.place.seq);
        if answered {
            assert_eq!(d.handle(&ctx, &clean).await, Handled::Done);
        }
        assert_eq!(asks(&p).len(), 1);
        let end = reviewer_idle(&p, "idle-1", &ask);
        assert_eq!(d.handle(&ctx, &end).await, Handled::Done);
        assert_eq!(told(&p).len(), usize::from(!answered));
    }
}

#[tokio::test]
async fn a_reviewer_of_a_later_stage_is_told_of_its_own_request() {
    let (p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    let mut clean = receipt(&first, 0, NEON, "clean");
    clean.env.id = "clean-1".into();
    inject(&p, &mut clean);
    play(&ctx, &clean).await;
    let last = asks(&p).pop().unwrap();
    let seat = json!(last.env.recipient().unwrap());
    assert_eq!(seat["role"], "review-final");
    seated(&p, &last).await;
    play(&ctx, &reviewer_idle(&p, "idle-1", &first)).await;
    assert!(told(&p).is_empty(), "{:?}", told(&p));
    let end = reviewer_idle(&p, "idle-2", &last);
    for _ in 0..2 {
        play(&ctx, &end).await;
    }
    let said = told(&p);
    assert_eq!(said.len(), 1);
    owes(&said[0], HEAD);
    assert!(reason(&said[0]).contains("review-final"));
    assert!(answering.findings().is_empty());
}

/// The forge's refusal of the Ready is a send-back too.
#[tokio::test]
async fn a_refused_ready_is_not_in_hand() {
    let (p, _, ctx) = coding().await;
    let mut m = ready(0, HEAD, None);
    m.env.id = "ready-1".into();
    inject(&p, &mut m);
    play(&ctx, &m).await;
    // No pull request yet.
    play(&ctx, &idle(&p, "idle-1", |_| ())).await;
    assert!(told(&p).is_empty());
    let path = "forge/evt.forge.refused.v1.examples/ok/outside-to-the-worker";
    let mut no = event(path, 0);
    no.env.id = "refused-1".into();
    no.env.about = m.env.about.clone();
    no.body["ready"] = json!(m.env.id);
    inject(&p, &mut no);
    play(&ctx, &no).await;
    let back = all(&p, "note.sendback").pop().unwrap();
    let after = idle(&p, "idle-2", |m| {
        m.body["notes"] = json!([{"id":back.env.id,"kind":"sendback"}]);
    });
    play(&ctx, &after).await;
    assert_eq!(told(&p).len(), 1);
}

#[tokio::test]
async fn others_words_a_quota_and_a_worker_that_is_not_bound_give_nothing() {
    let (p, _, ctx) = coding().await;
    let quiet = [
        // By its written name, as a control seat's.
        blocked(&p, "by-name", None),
        blocked(
            &p,
            "by-topic",
            Some(json!({"kind":"topic","name":"arch","repo":"demo","issue":12})),
        ),
        failed(&p, "quota", |m| m.body["outcome"] = json!("quota")),
        failed(&p, "topic", |m| {
            m.body["seat"] = json!({"kind":"topic","name":"arch","repo":"demo","issue":12});
            m.body["can_write"] = json!(false);
        }),
        turn(&p, "ended", "ended", |_| ()),
    ];
    for m in &quiet {
        play(&ctx, m).await;
    }
    for (id, edit) in [
        (
            "sender",
            (|m: &mut Message| m.env.sender = "roles".into()) as fn(&mut Message),
        ),
        ("text", |m| m.body["text"] = json!("")),
        ("task", |m| {
            m.env.about.as_mut().unwrap().issue = Some(13);
        }),
    ] {
        let mut m = blocked(&p, "kept", worker());
        m.env.id = format!("bad-{id}");
        edit(&mut m);
        let outcome = service().handle(&ctx, &m).await;
        assert!(matches!(outcome, Handled::Refused(_)), "{id}: {outcome:?}");
    }
    revise(&p, "bridge.host-a", IMPL, |d| d["cleared"] = json!(true)).await;
    play(&ctx, &failed(&p, "cleared", |_| ())).await;
    assert!(told(&p).is_empty(), "{:?}", told(&p));
}

/// The coordinator refuses each, so the contract can have them as bad
/// examples (#3659).
#[tokio::test]
async fn an_idle_that_breaks_its_contract_is_refused() {
    let (p, _, ctx) = coding().await;
    for (id, edit) in [
        (
            "empty",
            (|b: &mut Value| b["idle"]["refused"] = json!([])) as fn(&mut Value),
        ),
        ("no-reason", |b| {
            let item = &mut b["idle"]["refused"][0];
            item.as_object_mut().unwrap().remove("reason");
        }),
        ("no-object", |b| b["idle"] = json!(true)),
        ("outcome", |b| b["outcome"] = json!("stopped")),
        ("no-notes", |b| b["notes"] = json!([])),
        (
            "topic",
            |b| b["seat"] = json!({"kind":"topic","name":"arch","repo":"demo","issue":12}),
        ),
        ("failed", |b| {
            b["phase"] = json!("failed");
            b["ending"] = json!({"kind":"crashed"});
        }),
    ] {
        let m = idle(&p, id, |m| edit(&mut m.body));
        let outcome = service().handle(&ctx, &m).await;
        assert!(matches!(outcome, Handled::Refused(_)), "{id}: {outcome:?}");
    }
    assert!(told(&p).is_empty());
}

#[tokio::test]
async fn a_restart_at_any_write_tells_it_once_and_not_after_the_end() {
    for (point, after) in [
        ("doc.coordinator.pool", 0),
        ("doc.coordinator.pool", 1),
        ("evt.coordinator.decision", 0),
    ] {
        for ends in [false, true] {
            let at = format!("{point} {after} {ends}");
            let (p, _, ctx) = coding().await;
            let m = blocked(&p, "blocked-1", worker());
            stopped(&p, &ctx, &m, point, after).await;
            let out = told(&p).len();
            if ends {
                close(&p, &ctx).await;
            }
            for _ in 0..2 {
                play(&ctx, &m).await;
            }
            let want = if ends { out } else { 1 };
            assert_eq!(told(&p).len(), want, "{at}");
            let old = failed(&p, "failed-1", |m| m.body["binding"] = json!(9));
            play(&ctx, &old).await;
            assert_eq!(told(&p).len(), want + usize::from(!ends), "{at}");
        }
    }
}

/// A note that was kept back before #3677 goes out once after an upgrade,
/// unless the worker went on or the task ended; a lost ack still gives one
/// note; without a single controller seat it stays a decision only.
#[tokio::test]
async fn a_kept_note_goes_out_once_or_ends_with_the_next_turn() {
    for case in [
        "stands",
        "started-before",
        "started-after",
        "ended-before",
        "ended-after",
        "lost-ack",
    ] {
        let (mut p, unit, ctx) = coding().await;
        let m = blocked(&p, "blocked-1", worker());
        assert_eq!(pre_upgrade().handle(&ctx, &m).await, Handled::Done);
        assert_eq!(told(&p).len(), 1, "{case}");
        assert!(all(&p, "note.escalate").is_empty(), "{case}");
        match case {
            "stands" => {
                // First visit after upgrade sends once; second restart sends none.
                play(&ctx, &m).await;
                play(&ctx, &m).await;
            }
            "started-before" => {
                let started = turn(&p, "started", "started-1", |_| ());
                assert_eq!(pre_upgrade().handle(&ctx, &started).await, Handled::Done);
                play(&ctx, &m).await;
            }
            "started-after" => {
                let started = turn(&p, "started", "started-1", |_| ());
                play(&ctx, &started).await;
                play(&ctx, &m).await;
            }
            "ended-before" => {
                let mut end = event("forge/evt.forge.issue.v1.examples/ok/closed", 0);
                end.env.about.as_mut().unwrap().repo = Some("demo".into());
                end.body["number"] = json!(12);
                inject(&p, &mut end);
                assert_eq!(pre_upgrade().handle(&ctx, &end).await, Handled::Done);
                play(&ctx, &m).await;
            }
            "ended-after" => {
                close(&p, &ctx).await;
                play(&ctx, &m).await;
            }
            _ => {
                let lost = played(true).handle(&ctx, &m).await;
                assert!(matches!(lost, Handled::Stuck(_)), "{lost:?}");
                play(&ctx, &m).await;
                play(&ctx, &m).await;
            }
        }
        let expects = matches!(case, "stands" | "lost-ack");
        let notes = all(&p, "note.escalate");
        assert_eq!(notes.len(), usize::from(expects), "{case}");
        let said = told(&p);
        assert_eq!(said.len(), 1, "{case}");
        if let Some(note) = notes.first() {
            assert_eq!(note.env.id, format!("note-{}", said[0].env.id));
            let step = &note.env.about.as_ref().unwrap().step;
            assert_eq!(step.as_ref(), Some(&said[0].env.id));
            assert_eq!(note.env.to.as_deref(), Some("controller"));
            let text = note.body["text"].as_str().unwrap();
            assert!(text.contains("demo#12") && text.contains("waits on demo#41"));
            assert!(text.contains("[redacted]"));
            assert!(!text.contains("sekrit"));
            let calls = p.hub.sent_calls();
            assert_eq!(calls.iter().filter(|(_, id)| id == &note.env.id).count(), 1);
        }
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
    // Pending under one controller, then rules change before delivery.
    for change in ["removed", "two", "renamed"] {
        let (mut p, unit, ctx) = coding().await;
        let m = blocked(&p, "blocked-1", worker());
        assert_eq!(pre_upgrade().handle(&ctx, &m).await, Handled::Done);
        assert_eq!(told(&p).len(), 1, "{change}");
        assert!(all(&p, "note.escalate").is_empty(), "{change}");
        revise(&p, "rules", "doc.rules.rules", |r| {
            change_controllers(r, change)
        })
        .await;
        play(&ctx, &m).await;
        play(&ctx, &m).await;
        assert_eq!(told(&p).len(), 1, "{change}");
        assert!(all(&p, "note.escalate").is_empty(), "{change}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
    for seats in [0usize, 2] {
        let (mut p, unit, ctx) = coding().await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            set_controllers(r, seats)
        })
        .await;
        play(&ctx, &idle(&p, "idle-1", |_| ())).await;
        let said = told(&p);
        assert_eq!(said.len(), 1, "seats {seats}");
        assert_eq!(said[0].body["to"], Value::Null, "seats {seats}");
        assert_eq!(said[0].body["state"], "applied", "seats {seats}");
        check_follow_up(&p, &ctx, "nothing open and no Ready in hand").await;
        assert!(all(&p, "note.escalate").is_empty(), "seats {seats}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[path = "one_more.rs"]
pub(super) mod one_more;

#[path = "rerun.rs"]
pub(super) mod rerun;

#[path = "quota.rs"]
pub(super) mod quota;

#[path = "failed.rs"]
mod failed;

#[path = "moved.rs"]
mod moved;

#[path = "landed.rs"]
pub(super) mod landed;

#[path = "older.rs"]
mod older;

#[path = "commit.rs"]
mod commit;

#[path = "full.rs"]
pub(super) mod full;

#[tokio::test]
async fn an_override_ready_turn_without_notes_resumes_the_work() {
    let (p, _, ctx) = coding().await;
    play(&ctx, &idle(&p, "stop", |_| ())).await;
    assert_eq!(told(&p).len(), 1);
    let started = turn(&p, "started", "override-ready", |m| {
        m.body["notes"] = json!([]);
        m.body.as_object_mut().unwrap().remove("note");
        m.body["override"] = json!("req-override-ready");
    });
    play(&ctx, &started).await;
    p.clock.advance(chrono::Duration::days(1));
    play(&ctx, &follow_up_tick(&p, "override")).await;
    assert!(reminders(&p).is_empty());
}

#[tokio::test]
async fn ready_before_a_queued_stop_is_judged_prevents_its_reminder() {
    let (p, _, ctx) = coding().await;
    revise(&p, "bridge.host-a", IMPL, |d| d["voided"] = json!("none")).await;
    play(&ctx, &blocked(&p, "queued-stop", worker())).await;
    let mut m = ready(0, HEAD, None);
    inject(&p, &mut m);
    play(&ctx, &m).await;
    assert!(told(&p).is_empty());
    revise(&p, "bridge.host-a", IMPL, |d| d["voided"] = json!([])).await;
    play(&ctx, &turn(&p, "ended", "end", |_| ())).await;
    assert_eq!(told(&p).len(), 1);
    p.clock.advance(chrono::Duration::days(1));
    play(&ctx, &follow_up_tick(&p, "queued")).await;
    assert!(reminders(&p).is_empty());
}

#[tokio::test]
async fn a_pin_ready_resolves_the_pin_stop() {
    let (p, unit, ctx, mut ready) = sendbacks::pin_ready(2).await;
    let _answering = p.answer_requests(&unit).await;
    upgrade(&p, 20);
    let seat = json!({"kind":"worker","role":"pin","repo":"demo","issue":12});
    play(&ctx, &blocked(&p, "stop", Some(seat))).await;
    assert_eq!(told(&p).len(), 1);
    let key = "doc.coordinator.pool";
    let pool = ctx.hub.doc_get(key).await.unwrap().unwrap();
    let mut reports = pool.value["row"]["reports"].clone();
    inject(&p, &mut ready);
    play(&ctx, &ready).await;
    // Earlier versions kept pin reminders even after folding Ready.
    revise(&p, "coordinator", key, |doc| {
        assert!(doc["row"]["reports"].as_array().is_none_or(Vec::is_empty));
        let old = reports[0].as_object_mut().unwrap();
        old.remove("binding");
        old.remove("reminder_seconds");
        doc["row"]["reports"] = reports;
    })
    .await;
    p.clock.advance(chrono::Duration::days(1));
    play(&ctx, &follow_up_tick(&p, "pin")).await;
    assert!(reminders(&p).is_empty());
}

#[tokio::test]
async fn a_helper_stop_ends_with_its_binding() {
    for cleared in [true, false] {
        let (p, _, ctx) = coding().await;
        let seat = json!({"kind":"worker","role":"debug","repo":"demo","issue":12});
        let key = "doc.bridge.seat.worker.debug.demo.12";
        let binding = |number: u64| json!({"number":number,"host":"host-a","account":"claude-a","model":"claude-opus-5-5"});
        p.connect("bridge.host-a")
            .doc_create(
                key,
                json!({"seat":seat,"repo":"demo","issue":12,"bindings":[binding(1)]}),
            )
            .await
            .unwrap();
        play(&ctx, &blocked(&p, "stop", Some(seat))).await;
        assert_eq!(told(&p).len(), 1);
        revise(&p, "bridge.host-a", key, |doc| {
            if cleared {
                doc["cleared"] = json!(true);
            } else {
                doc["bindings"].as_array_mut().unwrap().push(binding(2));
            }
        })
        .await;
        p.clock.advance(chrono::Duration::days(1));
        play(&ctx, &follow_up_tick(&p, "helper")).await;
        assert!(reminders(&p).is_empty());
    }
}

#[tokio::test]
async fn a_reloaded_reminder_interval_survives_restart() {
    use hgl_ai_kit::way::Level;
    let (p, _, ctx) = coding().await;
    let file = HostFile::new("worker-reminder");
    let d = file.start(service());
    file.set("worker_stop_reminder_seconds = 3600");
    let stop = blocked_with(&p, "stop", worker(), |m| {
        m.body["text"] = json!("\nWaiting for build capacity.\nextra detail");
    });
    assert_eq!(d.handle(&ctx, &stop).await, Handled::Done);
    assert_eq!(told(&p).len(), 1);
    file.set("worker_stop_reminder_seconds = 0");
    let check = d.tuning.check();
    assert_eq!(check.level, Level::Warn);
    assert!(check.detail.contains("worker_stop_reminder_seconds is 0"));
    assert_eq!(d.tuning.get().worker_stop_reminder_seconds, 3600);
    // Each play starts a fresh service with default tuning.
    for (id, seconds, count) in [("before", 3599, 0), ("due", 1, 1)] {
        p.clock.advance(chrono::Duration::seconds(seconds));
        let tick = follow_up_tick(&p, id);
        for _ in 0..2 {
            play(&ctx, &tick).await;
            assert_eq!(reminders(&p).len(), count);
        }
    }
    let reminders = reminders(&p);
    let why = reason(&reminders[0]);
    assert!(
        why.starts_with("Still waiting after 3600 seconds."),
        "{why}"
    );
    assert!(why.ends_with(" — Waiting for build capacity."), "{why}");
    assert!(!why.contains("extra detail"), "{why}");
    assert_eq!(all(&p, "note.escalate").len(), 1);
}

#[path = "waits.rs"]
mod waits;
