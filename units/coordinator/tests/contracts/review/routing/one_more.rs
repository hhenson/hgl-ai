//! `req.coordinator.again`: the controller gives a worker that stands still
//! one more turn (#3683).
use super::*;
use crate::review::routing::followed::follows;
use crate::step::{CutNote, assign, over, request, set_aside, take};
use hgl_ai_kit::State;

const WHY: &str = "the builder is back";

pub(in crate::review::routing) fn again(id: &str, escalation: &str) -> Message {
    let e = json!({
        "env":{"id":id,"kind":"req.coordinator.again","v":1,"time":"20261223T170000Z",
            "sender":"bridge.host-a","about":{"repo":"demo","issue":12},
            "seat":"controller","role":"controller","until":"20261223T170500Z"},
        "body":{"escalation":escalation,"reason":WHY}
    });
    Message::decode(&serde_json::to_vec(&e).unwrap(), Place::new("REQ", 1)).unwrap()
}

/// The decision that gives the turn, and whether it was given before.
async fn given(ctx: &Ctx, m: &Message) -> (String, bool) {
    let reply = service().request(ctx, m).await;
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    let id = reply.value.unwrap()["id"].as_str().unwrap().to_owned();
    (id, reply.repeated)
}

async fn refused(d: &Dispatch, ctx: &Ctx, m: &Message) -> String {
    let reply = d.request(ctx, m).await;
    assert_eq!(reply.state, State::Refused, "{reply:?}");
    reply.reason.unwrap()
}

fn assigns(p: &Player) -> Vec<Message> {
    all(p, "note.assign")
}

/// The ID of the last escalation of a worker.
fn last(p: &Player) -> String {
    told(p).pop().unwrap().env.id
}

/// The worker's turn on this note ended, and nothing is open.
fn idle_on(p: &Player, id: &str, note: &Message, head: &str) -> Message {
    idle(p, id, |m| {
        m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
        m.body["end_head"] = json!(head);
    })
}

/// The decision names the request, the seat, the worker and the note.
fn names_all(decision: &Message, by: &str, escalation: &str, note: &Message) {
    let b = &decision.body;
    let seat = json!({"kind":"control","name":"controller"});
    assert_eq!(b["rule"], "asked");
    assert_eq!(b["asked"], json!({"request":by,"seat":seat}));
    assert_eq!(b["supersedes"], escalation);
    assert_eq!(b["worker"], json!(note.env.recipient()));
    assert_eq!(b["note"]["id"], note.env.id);
    assert_eq!(b["note"]["seq"], note.place.seq);
    assert!(b.get("binding").is_none() && b.get("override").is_none());
    assert!(reason(decision).ends_with(&format!("the controller: {WHY}")));
    let step = &note.env.about.as_ref().unwrap().step;
    assert_eq!(step.as_ref(), Some(&decision.env.id));
    let text = note.body["text"].as_str().unwrap();
    assert!(text.contains("the controller's word") && text.contains(WHY));
}

#[tokio::test]
async fn the_controller_cannot_repeat_a_review_answered_during_a_question() {
    use crate::question::{answer, ask};
    use crate::review::routing::landing::{asked, give, lands};
    for main in [Some(MAIN), None] {
        let (p, unit, ctx, first) = quota::reviewing_on(false, main).await;
        let answering = p.answer_requests(&unit).await;
        give(&ctx, &reviewer_idle(&p, "stop-1", &first)).await;
        over(&p, &first).await;
        let escalation = told(&p).pop().unwrap();
        ask(&p, "q-0123abcd", Some("demo#12")).await;
        let mut clean = receipt(&first, 0, NEON, "clean");
        clean.env.id = "clean-after-question".into();
        inject(&p, &mut clean);
        give(&ctx, &clean).await;
        assert!(asked(&p).is_empty());
        answer(&p, "q-0123abcd", "closed").await;
        let request = again("ask-1", &escalation.env.id);
        for _ in 0..2 {
            let why = refused(&lands(), &ctx, &request).await;
            assert!(why.contains("already answered"), "{why}");
        }
        give(&ctx, &changed(900)).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn each_escalation_of_an_implementor_is_answered_once_in_its_binding() {
    for how in ["idle", "failed", "blocked"] {
        let (mut p, unit, ctx) = coding().await;
        let stop = match how {
            "idle" => idle(&p, "stop-1", |_| ()),
            // Of a binding that is not in force, so it is not run again.
            "failed" => failed(&p, "stop-1", |m| m.body["binding"] = json!(9)),
            _ => blocked(&p, "stop-1", worker()),
        };
        play(&ctx, &stop).await;
        let escalation = last(&p);
        let ask = again("ask-1", &escalation);
        let (decision, before) = given(&ctx, &ask).await;
        assert!(!before);
        assert_eq!(given(&ctx, &ask).await, (decision.clone(), true));

        let notes = assigns(&p);
        assert_eq!(notes.len(), 1, "{how}");
        assert_eq!(json!(notes[0].env.recipient()), worker().unwrap());
        let steps = decisions(&p, "assign");
        assert_eq!(steps.len(), 1, "{how}");
        assert_eq!(steps[0].env.id, decision);
        names_all(&steps[0], "ask-1", &escalation, &notes[0]);
        assert!(all(&p, "req.bridge.bind").is_empty());

        let why = refused(&service(), &ctx, &again("ask-2", &escalation)).await;
        assert!(why.contains("answered before"), "{how}: {why}");
        assert_eq!(assigns(&p).len(), 1);
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// The turn is new work, which the owner's answer comes before (#4503).
#[tokio::test]
async fn a_worker_gets_no_turn_while_a_question_to_the_owner_is_open() {
    use crate::question::{answer, ask};
    let (p, _, ctx) = coding().await;
    play(&ctx, &idle(&p, "stop-1", |_| ())).await;
    ask(&p, "q-0123abcd", Some("demo#12")).await;
    let turn = again("ask-1", &last(&p));
    let why = refused(&service(), &ctx, &turn).await;
    assert!(why.contains("the owner to answer q-0123abcd"), "{why}");
    assert!(assigns(&p).is_empty());
    answer(&p, "q-0123abcd", "withdrawn").await;
    given(&ctx, &turn).await;
    assert_eq!(assigns(&p).len(), 1);
}

#[tokio::test]
async fn each_escalation_of_a_reviewer_repeats_its_request_once() {
    for how in ["idle", "failed", "blocked"] {
        let (mut p, unit, ctx, first) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        let stop = match how {
            "idle" => reviewer_idle(&p, "stop-1", &first),
            "failed" => reviewer_turn(&p, "failed", "stop-1", &first, |m| {
                m.body["ending"] = json!({"kind":"controller-ended"});
            }),
            _ => blocked(&p, "stop-1", Some(json!(first.env.recipient().unwrap()))),
        };
        play(&ctx, &stop).await;
        over(&p, &first).await;
        let escalation = last(&p);
        let ask = again("ask-1", &escalation);
        let (decision, _) = given(&ctx, &ask).await;
        assert_eq!(given(&ctx, &ask).await, (decision.clone(), true));

        let notes = asks(&p);
        assert_eq!(notes.len(), 2, "{how}");
        let second = &notes[1];
        assert_ne!(second.env.id, first.env.id);
        assert_eq!(second.env.recipient(), first.env.recipient());
        assert_eq!(second.body["review"], first.body["review"]);
        assert_eq!(second.env.about.as_ref().unwrap().head, Some(HEAD.into()));
        let steps = decisions(&p, "review");
        assert_eq!(steps.len(), 2, "{how}");
        assert_eq!(steps[1].env.id, decision);
        names_all(&steps[1], "ask-1", &escalation, second);
        assert_eq!(all(&p, "req.bridge.bind").len(), 1);
        assert!(assigns(&p).is_empty());

        // It stands still again at this head.
        over(&p, second).await;
        play(&ctx, &reviewer_idle(&p, "stop-2", second)).await;
        let said = told(&p).pop().unwrap();
        assert_ne!(said.env.id, escalation);
        is_the_owners(&said);
        let why = refused(&service(), &ctx, &again("ask-2", &said.env.id)).await;
        assert!(why.contains("the owner decides"), "{why}");
        assert_eq!(asks(&p).len(), 2);
        p.clock.advance(chrono::Duration::days(1));
        let tick = follow_up_tick(&p, "owner-reminder");
        play(&ctx, &tick).await;
        let reminders = reminders(&p);
        assert_eq!(reminders.len(), 1, "{how}");
        assert!(reason(&reminders[0]).contains("the owner decides"));
        assert_eq!(all(&p, "note.escalate").len(), 1, "{how}");
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// Applied, so that state shows the task as waiting for the owner.
fn is_the_owners(m: &Message) {
    assert_eq!(m.body["to"], Value::Null);
    assert_eq!(m.body["state"], "applied");
    let start = "the one more turn at this head is used, so the owner decides";
    assert!(reason(m).starts_with(start), "{}", reason(m));
}

#[tokio::test]
async fn a_second_stall_at_the_same_head_is_the_owners_and_a_push_the_controllers() {
    let (p, _, ctx) = coding().await;
    let play = async |m: &Message| {
        assert_eq!(played(false).handle(&ctx, m).await, Handled::Done);
    };
    play(&idle(&p, "stop-1", |_| ())).await;
    let first = last(&p);
    let notes = all(&p, "note.escalate");
    assert_eq!(notes.len(), 1);
    let command = format!("hgl-ai coordinator again {first} --reason TEXT");
    let text = notes[0].body["text"].as_str().unwrap();
    assert!(text.contains(&command), "{text}");
    given(&ctx, &again("ask-1", &first)).await;
    let note = assigns(&p).pop().unwrap();
    over(&p, &note).await;
    play(&turn(&p, "started", "turn-2", |_| ())).await;
    play(&idle_on(&p, "stop-2", &note, HEAD)).await;

    let said = told(&p);
    assert_eq!(said.len(), 2);
    is_the_owners(&said[1]);
    assert!(reason(&said[1]).contains("stop-2"));
    assert_eq!(all(&p, "note.escalate").len(), 1);
    let why = refused(&service(), &ctx, &again("ask-2", &said[1].env.id)).await;
    assert!(why.contains("the owner decides"), "{why}");
    assert_eq!(assigns(&p).len(), 1);

    // A head that cannot be read counts as the same one.
    let unread = idle(&p, "stop-3", |m| {
        m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
        m.body.as_object_mut().unwrap().remove("end_head");
    });
    play(&unread).await;
    is_the_owners(&told(&p)[2]);

    play(&idle_on(&p, "stop-4", &note, NEXT)).await;
    let said = told(&p).pop().unwrap();
    assert_eq!(said.body["to"], "controller");
    assert_eq!(all(&p, "note.escalate").len(), 2);
    given(&ctx, &again("ask-3", &said.env.id)).await;
    assert_eq!(assigns(&p).len(), 2);
}

/// It speaks while its turn runs, so only the turn's end gives the head.
#[tokio::test]
async fn a_blocked_worker_is_judged_at_the_head_where_its_turn_ends() {
    for end in [
        "same",
        "ready",
        "new",
        "lost",
        "both lost",
        "remade",
        "task over",
    ] {
        let (p, _, ctx) = coding().await;
        upgrade(&p, 60);
        let play = async |m: &Message| {
            assert_eq!(played(false).handle(&ctx, m).await, Handled::Done);
        };
        play(&idle(&p, "stop-1", |_| ())).await;
        given(&ctx, &again("ask-1", &last(&p))).await;
        let note = assigns(&p).pop().unwrap();
        over(&p, &note).await;
        let started = turn(&p, "started", "turn-2", |_| ());
        play(&started).await;
        let id = started.body["id"].clone();
        revise(&p, "bridge.host-a", IMPL, |d| {
            d["turn"] = json!({"id":id,"started_at":"20261218T160000Z",
                "notes":[note.env.id],"end_id":"e","binding":1});
        })
        .await;
        let spoke = blocked(&p, "spoke-1", worker());
        for _ in 0..2 {
            play(&spoke).await;
            assert_eq!(told(&p).len(), 1, "{end}");
        }
        if end == "ready" {
            let mut m = ready(0, HEAD, None);
            inject(&p, &mut m);
            play(&m).await;
            assert_eq!(told(&p).len(), 1);
        }
        revise(&p, "bridge.host-a", IMPL, |d| {
            d.as_object_mut().unwrap().remove("turn");
        })
        .await;
        let next = match end {
            "task over" => {
                close(&p, &ctx).await;
                assert_eq!(told(&p).len(), 1);
                continue;
            }
            "lost" => turn(&p, "started", "turn-3", |_| ()),
            // The start of the later turn is lost too, here or with its EVT.
            "both lost" => turn(&p, "ended", "turn-3", |_| ()),
            "remade" => {
                crate::review::routing::landing::restored::remake(&p);
                upgrade(&p, 20);
                turn(&p, "ended", "turn-3", |_| ())
            }
            _ => turn(&p, "ended", "turn-2-end", |m| {
                m.body["id"] = id.clone();
                m.body["end_head"] = json!(if end == "new" { NEXT } else { HEAD });
            }),
        };
        for _ in 0..2 {
            play(&next).await;
        }
        let mut said = told(&p);
        if end == "remade" {
            // What was said before has gone with its EVT.
            assert!(next.place.seq < spoke.place.seq);
            said.insert(0, spoke.clone());
        }
        assert_eq!(said.len(), 2, "{end}");
        assert_eq!(said[1].body["trigger"], spoke.place.seq);
        if matches!(end, "same" | "ready") {
            p.clock.advance(chrono::Duration::days(1));
            play(&follow_up_tick(&p, end)).await;
            assert_eq!(reminders(&p).len(), usize::from(end == "same"), "{end}");
        }
        let notes = all(&p, "note.escalate");
        if end != "new" {
            is_the_owners(&said[1]);
            assert_eq!(notes.len(), 1, "{end}");
            continue;
        }
        assert_eq!(said[1].body["to"], "controller");
        assert_eq!(notes.len(), 2);
        let text = notes[1].body["text"].as_str().unwrap();
        let command = format!("hgl-ai coordinator again {}", said[1].env.id);
        assert!(text.contains(&command), "{text}");
        given(&ctx, &again("ask-2", &said[1].env.id)).await;
        assert_eq!(assigns(&p).len(), 2);
    }
}

#[tokio::test]
async fn a_turn_given_at_an_unread_head_counts_at_the_head_where_it_starts() {
    let (p, _, ctx) = coding().await;
    let unread = idle(&p, "stop-1", |m| {
        m.body.as_object_mut().unwrap().remove("end_head");
    });
    play(&ctx, &unread).await;
    given(&ctx, &again("ask-1", &last(&p))).await;
    let note = assigns(&p).pop().unwrap();
    over(&p, &note).await;
    play(&ctx, &turn(&p, "started", "turn-2", |_| ())).await;
    play(&ctx, &idle_on(&p, "stop-2", &note, HEAD)).await;
    is_the_owners(&told(&p)[1]);
    play(&ctx, &idle_on(&p, "stop-3", &note, NEXT)).await;
    let said = told(&p).pop().unwrap();
    assert_eq!(said.body["to"], "controller");
    given(&ctx, &again("ask-2", &said.env.id)).await;
}

/// #5232: a turn that ends with no `end_head` keeps the known head instead of
/// refusing `again` at a newer head.
#[tokio::test]
async fn a_turn_ending_without_end_head_keeps_the_known_head() {
    for how in ["controller-ended", "restart", "busy", "round-end-alone"] {
        let (p, _, ctx) = coding().await;
        let play = async |m: &Message| {
            assert_eq!(played(false).handle(&ctx, m).await, Handled::Done);
        };
        play(&idle(&p, "stop-1", |_| ())).await;
        given(&ctx, &again("ask-1", &last(&p))).await;
        let note = assigns(&p).pop().unwrap();
        over(&p, &note).await;
        play(&turn(&p, "started", "turn-2", |_| ())).await;
        play(&turn(&p, "ended", "turn-2-end", |m| {
            m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
            m.body["end_head"] = json!(NEXT);
        }))
        .await;
        let started = turn(&p, "started", "turn-3", |m| {
            m.body["start_head"] = json!(NEXT);
            m.body.as_object_mut().unwrap().remove("end_head");
        });
        play(&started).await;
        match how {
            "controller-ended" => {
                play(&failed(&p, "fail-next", |m| {
                    m.body["start_head"] = json!(NEXT);
                    m.body["ending"] = json!({"kind":"controller-ended","reason":"stuck"});
                    m.body.as_object_mut().unwrap().remove("end_head");
                }))
                .await;
            }
            "restart" => {
                play(&failed(&p, "fail-next", |m| {
                    m.body["start_head"] = json!(NEXT);
                    m.body["ending"] = json!({"kind":"restart"});
                    m.body["notes"] = json!([]);
                    m.body["forge_has"] = json!(false);
                    m.body["owed_host"] = json!("host-a");
                    m.body.as_object_mut().unwrap().remove("end_head");
                }))
                .await;
            }
            "busy" => {
                let id = started.body["id"].clone();
                revise(&p, "bridge.host-a", IMPL, |d| {
                    d["turn"] = json!({"id":id,"started_at":"20261218T160000Z",
                        "notes":["n"],"end_id":"e","binding":1});
                })
                .await;
                play(&blocked(&p, "spoke-next", worker())).await;
                revise(&p, "bridge.host-a", IMPL, |d| {
                    d.as_object_mut().unwrap().remove("turn");
                })
                .await;
                play(&turn(&p, "ended", "busy-next", |m| {
                    m.body["id"] = id;
                    m.body["start_head"] = json!(NEXT);
                    m.body["outcome"] = json!("busy");
                    m.body["error"] = json!("no commit: a git is running in the checkout");
                    m.body["forge_has"] = json!(false);
                    m.body["owed_host"] = json!("host-a");
                    m.body.as_object_mut().unwrap().remove("end_head");
                }))
                .await;
            }
            _ => {
                play(&turn(&p, "ended", "alone-next", |m| {
                    m.body["can_write"] = json!(false);
                    m.body["family"] = Value::Null;
                    m.body["notes"] = json!([]);
                    let b = m.body.as_object_mut().unwrap();
                    for field in ["start_head", "end_head", "forge_has", "model"] {
                        b.remove(field);
                    }
                }))
                .await;
                play(&failed(&p, "fail-next", |m| {
                    m.body["ending"] = json!({"kind":"controller-ended","reason":"stuck"});
                    let b = m.body.as_object_mut().unwrap();
                    b.remove("start_head");
                    b.remove("end_head");
                }))
                .await;
            }
        }
        let said = told(&p);
        assert_eq!(said.len(), 2, "{how}");
        assert_eq!(said[1].body["to"], "controller", "{how}");
        assert_eq!(all(&p, "note.escalate").len(), 2, "{how}");
        given(&ctx, &again("ask-2", &said[1].env.id)).await;
        assert_eq!(assigns(&p).len(), 2, "{how}");

        // A second stall at NEXT, even with no `end_head`, is the owner's.
        let note = assigns(&p).pop().unwrap();
        over(&p, &note).await;
        play(&idle(&p, "stop-next-2", |m| {
            m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
            m.body["start_head"] = json!(NEXT);
            m.body.as_object_mut().unwrap().remove("end_head");
        }))
        .await;
        is_the_owners(&told(&p)[2]);
    }
}

/// #5232: an owed round end is stated apart from its turn's end. It gives the
/// head of the last turn that could write, and never an older one back.
#[tokio::test]
async fn an_owed_round_end_gives_the_head_of_the_last_writer_alone() {
    for how in [
        "an earlier turn's, late",
        "run alone",
        "before its turn's end",
        "of a turn that stated no head",
    ] {
        let (p, _, ctx) = coding().await;
        let play = async |m: &Message| {
            assert_eq!(played(false).handle(&ctx, m).await, Handled::Done);
        };
        // The heads that a turn states, and no other.
        let heads = |m: &mut Message, start: Option<&str>, end: Option<&str>| {
            let b = m.body.as_object_mut().unwrap();
            for (key, head) in [("start_head", start), ("end_head", end)] {
                b.remove(key);
                if let Some(head) = head {
                    b.insert(key.into(), json!(head));
                }
            }
        };
        let began = |name: &str, start| {
            turn(&p, "started", &format!("{name}-start"), |m| {
                m.body["id"] = json!(format!("20261220T100000Z-host-a-{name}"));
                heads(m, start, None);
            })
        };
        let ended = |name: &str, start, end, owed: bool| {
            turn(&p, "ended", &format!("{name}-end"), |m| {
                m.body["id"] = json!(format!("20261220T100000Z-host-a-{name}"));
                m.body["forge_has"] = json!(!owed);
                if owed {
                    m.body["owed_host"] = json!("host-a");
                }
                heads(m, start, end);
            })
        };
        let done = |name: &str, head| {
            turn(&p, "round-end-done", &format!("{name}-done"), |m| {
                m.body["id"] = json!(format!("20261220T100000Z-host-a-{name}"));
                m.body["from_turn"] = json!(format!("{name}-end"));
                heads(m, None, Some(head));
            })
        };

        play(&idle(&p, "stop-1", |_| ())).await;
        given(&ctx, &again("ask-1", &last(&p))).await;
        let note = assigns(&p).pop().unwrap();
        over(&p, &note).await;
        play(&began("turn-2", Some(HEAD))).await;
        match how {
            "an earlier turn's, late" => {
                play(&ended("turn-2", Some(HEAD), Some(HEAD), true)).await;
                play(&began("turn-3", Some(HEAD))).await;
                play(&ended("turn-3", Some(HEAD), Some(NEXT), false)).await;
                play(&done("turn-2", HEAD)).await;
            }
            "run alone" => {
                play(&ended("turn-2", Some(HEAD), None, true)).await;
                // The bridge prepares nothing for it, so it states no head.
                let alone = |m: &mut Message| {
                    m.body["id"] = json!("20261220T110000Z-host-a-alone");
                    m.body["from_turn"] = json!("turn-2-end");
                    m.body["can_write"] = json!(false);
                    m.body["family"] = Value::Null;
                    m.body["notes"] = json!([]);
                    m.body.as_object_mut().unwrap().remove("model");
                    heads(m, None, None);
                };
                play(&turn(&p, "started", "alone-start", alone)).await;
                play(&done("turn-2", NEXT)).await;
                play(&turn(&p, "no-model-round-end-alone", "alone-end", alone)).await;
            }
            "before its turn's end" => {
                play(&done("turn-2", NEXT)).await;
                play(&ended("turn-2", Some(HEAD), None, true)).await;
            }
            _ => {
                play(&ended("turn-2", Some(HEAD), Some(HEAD), false)).await;
                play(&began("turn-3", None)).await;
                play(&ended("turn-3", None, None, true)).await;
                play(&done("turn-3", NEXT)).await;
            }
        }
        // It stands still in a turn that states no head: what is known counts.
        play(&failed(&p, "stop-2", |m| {
            m.body["ending"] = json!({"kind":"controller-ended","reason":"stuck"});
            heads(m, None, None);
        }))
        .await;
        let said = told(&p);
        assert_eq!(said.len(), 2, "{how}");
        assert_eq!(said[1].body["to"], "controller", "{how}");
        given(&ctx, &again("ask-2", &said[1].env.id)).await;
        assert_eq!(assigns(&p).len(), 2, "{how}");
    }
}

/// #5232: a `Given` recorded while no head was known is filled even when the
/// next `started` event lacks `start_head`.
#[tokio::test]
async fn an_unread_given_head_is_filled_when_started_lacks_start_head() {
    for how in ["end_only", "start_on_end"] {
        let (p, _, ctx) = setup_unopened(19, true, None, None).await;
        implementor(&p, 12).await;
        upgrade(&p, 20);
        let unread = idle(&p, "stop-1", |m| {
            let b = m.body.as_object_mut().unwrap();
            b.remove("start_head");
            b.remove("end_head");
        });
        play(&ctx, &unread).await;
        given(&ctx, &again("ask-1", &last(&p))).await;
        let note = assigns(&p).pop().unwrap();
        over(&p, &note).await;

        let began = turn(&p, "started", "turn-2", |m| {
            let b = m.body.as_object_mut().unwrap();
            b.remove("start_head");
            b.remove("end_head");
        });
        play(&ctx, &began).await;

        if how == "end_only" {
            let same = idle(&p, "stop-2", |m| {
                m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
                m.body["end_head"] = json!(HEAD);
                m.body.as_object_mut().unwrap().remove("start_head");
            });
            play(&ctx, &same).await;
            is_the_owners(&told(&p)[1]);

            let moved = idle(&p, "stop-3", |m| {
                m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
                m.body["end_head"] = json!(NEXT);
                m.body.as_object_mut().unwrap().remove("start_head");
            });
            play(&ctx, &moved).await;
        } else {
            let moved = idle(&p, "stop-2", |m| {
                m.body["notes"] = json!([{"id":note.env.id,"kind":"assign"}]);
                m.body["start_head"] = json!(HEAD);
                m.body["end_head"] = json!(NEXT);
            });
            play(&ctx, &moved).await;
        }

        let said = told(&p).pop().unwrap();
        assert_eq!(said.body["to"], "controller", "{how}");
        given(&ctx, &again("ask-2", &said.env.id)).await;
        assert_eq!(assigns(&p).len(), 2, "{how}");
    }
}

/// The settings only follow the repository (#3110).
#[tokio::test]
async fn no_turn_is_given_in_a_followed_repository() {
    let (p, _, ctx) = coding().await;
    let stop = idle(&p, "stop-1", |_| ());
    assert_eq!(follows().handle(&ctx, &stop).await, Handled::Done);
    assert_eq!(told(&p)[0].body["to"], "controller");
    let note = all(&p, "note.escalate").pop().unwrap();
    let text = note.body["text"].as_str().unwrap();
    assert!(!text.contains("coordinator again"), "{text}");
    let ask = again("ask-1", &last(&p));
    let why = refused(&follows(), &ctx, &ask).await;
    assert!(why.contains("demo is followed"), "{why}");
    assert!(assigns(&p).is_empty());
    // Once it is served, the escalation still stands.
    given(&ctx, &ask).await;
}

#[tokio::test]
async fn an_operators_step_does_not_count_and_is_not_refused() {
    let (p, _, ctx) = coding().await;
    let step = async |id: &str| {
        let mut ask = request(id, 12, assign());
        ask.body["item"]["repo"] = json!("demo");
        set_aside(take(&ctx, &ask).await);
        assigns(&p).pop().unwrap()
    };
    play(&ctx, &idle(&p, "stop-1", |_| ())).await;
    let note = step("ov-1").await;
    // The escalation stands until the turn starts, and its note is out.
    let why = refused(&service(), &ctx, &again("ask-1", &last(&p))).await;
    assert!(why.contains(&note.env.id), "{why}");
    over(&p, &note).await;
    play(&ctx, &turn(&p, "started", "turn-2", |_| ())).await;
    play(&ctx, &idle_on(&p, "stop-2", &note, HEAD)).await;
    let said = told(&p).pop().unwrap();
    assert_eq!(said.body["to"], "controller");
    given(&ctx, &again("ask-2", &said.env.id)).await;
    let note = assigns(&p).pop().unwrap();
    over(&p, &note).await;
    play(&ctx, &idle_on(&p, "stop-3", &note, HEAD)).await;
    is_the_owners(&told(&p)[2]);
    step("ov-2").await;
    assert_eq!(assigns(&p).len(), 3);
}

#[tokio::test]
async fn a_later_turn_ending_during_the_rest_check_refuses_again() {
    let (p, _, ctx) = coding().await;
    let stop = idle(&p, "stop-1", |_| ());
    play(&ctx, &stop).await;
    let again = again("ask-1", &last(&p));
    let mut operator = request("ov-1", 12, assign());
    operator.body["item"]["repo"] = json!("demo");
    set_aside(take(&ctx, &operator).await);
    let note = assigns(&p).pop().unwrap();
    over(&p, &note).await;

    // Only the bridge document sees the later turn during the request.
    let later = json!({"id":"20261220T110000Z-host-a-turn-2",
        "binding":1,"notes":[{"id":note.env.id,"kind":"assign"}]});
    revise(&p, "bridge.host-a", IMPL, |d| {
        d["turns"] = json!([{"body":stop.body}]);
        d["turn"] = later.clone();
    })
    .await;

    // The note read falls between the two worker reads in at_rest.
    let gate = p.hub.gate(&format!("get:doc.bridge.note.{}", note.env.id));
    let finish = async {
        gate.reached().await;
        revise(&p, "bridge.host-a", IMPL, |d| {
            d.as_object_mut().unwrap().remove("turn");
            d["turns"]
                .as_array_mut()
                .unwrap()
                .push(json!({"body":later}));
        })
        .await;
        gate.open();
        std::future::pending::<()>().await;
    };
    let dispatch = service();
    let why = tokio::select! {
        why = refused(&dispatch, &ctx, &again) => why,
        () = finish => unreachable!(),
    };
    assert!(
        why.contains("a later turn of its worker has started"),
        "{why}"
    );
    assert_eq!(assigns(&p).len(), 1);
    assert!(
        !decisions(&p, "assign").iter().any(|d| {
            d.body["state"] == "applied" && d.body["asked"]["request"] == again.env.id
        })
    );
}

#[tokio::test]
async fn a_round_end_alone_in_the_worker_document_leaves_again_eligible() {
    let (p, _, ctx) = coding().await;
    let stop = idle(&p, "stop-1", |_| ());
    play(&ctx, &stop).await;
    revise(&p, "bridge.host-a", IMPL, |d| {
        d["turns"] = json!([{"body":stop.body},{"body":{
            "id":"20261220T110000Z-host-a-alone","binding":1,"can_write":false,"notes":[]
        }}]);
    })
    .await;
    given(&ctx, &again("ask-1", &last(&p))).await;
    assert_eq!(assigns(&p).len(), 1);
}

#[tokio::test]
async fn what_the_controller_cannot_answer_is_refused_with_the_reason() {
    let (p, _, ctx) = coding().await;
    play(&ctx, &idle(&p, "stop-1", |_| ())).await;
    let id = last(&p);
    let route = json!({"trigger":1,"rule":"ready-review","action":"escalate","to":"controller",
        "reason":"no candidate","candidates":[],"state":"applied"});
    let route = Draft::new("evt.coordinator.decision", route)
        .v(2)
        .id("review-route-1")
        .about(hgl_ai_kit::About {
            repo: Some("demo".into()),
            issue: Some(12),
            ..Default::default()
        });
    ctx.hub.publish(route).await.unwrap();
    for (edit, part) in [
        (
            (|m: &mut Message| m.body["escalation"] = json!("halted-1-none")) as fn(&mut Message),
            "there is no escalation halted-1-none",
        ),
        (
            |m| m.body["escalation"] = json!("review-route-1"),
            "its rule is ready-review",
        ),
        (
            |m| m.env.about.as_mut().unwrap().issue = Some(13),
            "of another task",
        ),
        (|m| m.env.about = None, "names no task"),
        (
            |m| m.body["account"] = json!("claude-a"),
            "not a req.coordinator.again.v1",
        ),
        (|m| m.body["reason"] = json!(" "), "no reason"),
        (
            |m| m.env.role = Some("architect".into()),
            "only the controller",
        ),
        (|m| m.env.sender = "operator".into(), "only the controller"),
        (
            |m| m.env.kind = "req.coordinator.other".into(),
            "not a request",
        ),
    ] {
        let mut m = again("ask-1", &id);
        edit(&mut m);
        let why = refused(&service(), &ctx, &m).await;
        assert!(why.contains(part), "{part}: {why}");
    }

    let bridge = async |edit: fn(&mut Value)| revise(&p, "bridge.host-a", IMPL, edit).await;
    let ask = again("ask-1", &id);
    bridge(|d| d["turn"] = json!({"id":"20261223T160000Z-host-a-now"})).await;
    let why = refused(&service(), &ctx, &ask).await;
    assert!(why.contains("20261223T160000Z-host-a-now"), "{why}");
    bridge(|d| {
        d.as_object_mut().unwrap().remove("turn");
    })
    .await;
    bridge(|d| {
        let mut b = d["bindings"][0].clone();
        b["number"] = json!(2);
        d["bindings"].as_array_mut().unwrap().push(b);
    })
    .await;
    let why = refused(&service(), &ctx, &ask).await;
    assert!(why.contains("bound again"), "{why}");
    bridge(|d| {
        d["bindings"].as_array_mut().unwrap().pop();
    })
    .await;

    // A round end alone is no later turn. A turn for a note is.
    let alone = turn(&p, "started", "alone", |m| m.body["notes"] = json!([]));
    play(&ctx, &alone).await;
    let started = turn(&p, "started", "turn-2", |_| ());
    play(&ctx, &started).await;
    let why = refused(&service(), &ctx, &ask).await;
    assert!(
        why.contains("a later turn of its worker has started"),
        "{why}"
    );

    play(&ctx, &idle(&p, "stop-2", |_| ())).await;
    let next = again("ask-2", &last(&p));
    close(&p, &ctx).await;
    let why = refused(&service(), &ctx, &next).await;
    assert!(why.contains("the task is over"), "{why}");
    assert!(assigns(&p).is_empty());
}

#[tokio::test]
async fn a_replaced_review_and_an_escalation_to_nobody_are_refused() {
    let (p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &reviewer_idle(&p, "stop-1", &first)).await;
    over(&p, &first).await;
    let mut push = pr(0, "synchronized-with-files", NEXT, Some(12));
    push.env.id = "push-1".into();
    push.body["push"] = json!(1);
    inject(&p, &mut push);
    play(&ctx, &push).await;
    let why = refused(&service(), &ctx, &again("ask-1", &last(&p))).await;
    assert!(why.contains("has been replaced"), "{why}");
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());

    let (p, _, ctx) = coding().await;
    revise(&p, "rules", "doc.rules.rules", |r| r["seat"] = json!([])).await;
    play(&ctx, &idle(&p, "stop-1", |_| ())).await;
    let why = refused(&service(), &ctx, &again("ask-1", &last(&p))).await;
    assert!(why.contains("the owner decides"), "{why}");
    assert!(assigns(&p).is_empty());
}

/// Stop at each write in turn, then take the same request again.
#[tokio::test]
async fn a_restart_at_any_write_gives_one_note_and_one_decision() {
    let once = HostFile::new("one-more");
    once.set("step_tries = 1");
    for reviewer in [false, true] {
        for (point, after) in [
            ("doc.coordinator.steps", 0),
            ("doc.coordinator.steps", 1),
            ("doc.coordinator.pool", 0),
            ("doc.coordinator.pool", 1),
            ("note", 0),
            ("note", 1),
            ("evt.coordinator.decision", 0),
        ] {
            let at = format!("{reviewer} {point} {after}");
            let (p, ctx) = if reviewer {
                let (p, _, ctx, first) = under_review().await;
                play(&ctx, &reviewer_idle(&p, "stop-1", &first)).await;
                over(&p, &first).await;
                (p, ctx)
            } else {
                let (p, _, ctx) = coding().await;
                play(&ctx, &idle(&p, "stop-1", |_| ())).await;
                (p, ctx)
            };
            let (kind, action) = match reviewer {
                true => ("note.review", "review"),
                false => ("note.assign", "assign"),
            };
            let counts = || (all(&p, kind).len(), decisions(&p, action).len());
            let (notes, steps) = counts();
            let mut d = once.start(service());
            if point == "note" {
                d.notes = Arc::new(CutNote(after == 1));
            } else {
                p.hub.cut(point, after);
            }
            let ask = again("ask-1", &last(&p));
            let why = refused(&d, &ctx, &ask).await;
            assert!(why.contains("no outcome after 1 tries"), "{at}: {why}");
            for _ in 0..2 {
                given(&ctx, &ask).await;
            }
            assert_eq!(counts(), (notes + 1, steps + 1), "{at}");
        }
    }
}

/// The worker goes on before the note is out, so none is sent.
#[tokio::test]
async fn a_cut_turn_whose_worker_went_on_sends_nothing() {
    let once = HostFile::new("one-more-gone");
    once.set("step_tries = 1");
    let (p, _, ctx) = coding().await;
    play(&ctx, &idle(&p, "stop-1", |_| ())).await;
    let d = Dispatch {
        notes: Arc::new(CutNote(false)),
        ..once.start(service())
    };
    let ask = again("ask-1", &last(&p));
    let why = refused(&d, &ctx, &ask).await;
    assert!(why.contains("no outcome after 1 tries"), "{why}");
    play(&ctx, &turn(&p, "started", "turn-2", |_| ())).await;
    for _ in 0..2 {
        let why = refused(&service(), &ctx, &ask).await;
        assert!(
            why.contains("a later turn of its worker has started"),
            "{why}"
        );
    }
    assert!(assigns(&p).is_empty());
    // No turn was given, so the next escalation is still the controller's.
    play(&ctx, &idle(&p, "stop-2", |_| ())).await;
    assert_eq!(told(&p).pop().unwrap().body["to"], "controller");
}

crate::integration_items!("tests_contracts_review_routing_one_more.rs");

#[tokio::test]
async fn an_assignment_held_across_the_reminder_answers_the_stop() {
    for controller in [true, false] {
        let (p, _, ctx) = coding().await;
        play(&ctx, &idle(&p, "stop", |_| ())).await;
        assert_eq!(told(&p).len(), 1);
        p.clock.advance(chrono::Duration::hours(1));
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["dispatch_hold"]["holds"] = json!([{"id":1,"covers":{"kind":"fleet"},
                "reason":"night","by":"operator","at":"20261218T120000Z"}]);
        })
        .await;
        if controller {
            given(&ctx, &again("ask-1", &last(&p))).await;
        } else {
            let mut ask = request("ov-1", 12, assign());
            ask.body["item"]["repo"] = json!("demo");
            set_aside(take(&ctx, &ask).await);
        }
        let note = assigns(&p).pop().unwrap();
        let assignment = decisions(&p, "assign").pop().unwrap();
        assert_eq!(assignment.body["note"]["id"], note.env.id);
        p.clock.advance(chrono::Duration::hours(23));
        play(&ctx, &follow_up_tick(&p, "held")).await;
        assert!(reminders(&p).is_empty());

        revise(&p, "rules", "doc.rules.rules", |r| {
            r["dispatch_hold"]["holds"] = json!([]);
        })
        .await;
        let admit = |m: &mut Message| {
            m.body["id"] = json!("20261220T100000Z-host-a-resumed");
            m.body["notes"][0]["id"] = json!(note.env.id);
            m.body["notes"][0]["seq"] = json!(note.place.seq);
            if m.body["phase"] == "started" {
                m.body["note"]["seq"] = json!(note.place.seq);
            } else {
                m.body["trigger"][0]["seq"] = json!(note.place.seq);
            }
        };
        play(&ctx, &turn(&p, "started", "resume-start", admit)).await;
        let mut build = event(
            "builder/evt.builder.progress.v1.examples/ok/build-starts",
            0,
        );
        let about = build.env.about.as_mut().unwrap();
        about.repo = Some("demo".into());
        about.issue = Some(12);
        about.head = Some(HEAD.into());
        build.body["task"] = json!({"repo":"demo","issue":12});
        inject(&p, &mut build);
        play(&ctx, &turn(&p, "ended", "resume-end", admit)).await;
        assert!(
            decisions(&p, "escalate")
                .iter()
                .all(|m| m.place.seq < assignment.place.seq)
        );
    }
}
