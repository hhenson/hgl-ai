//! A Ready that the forge refused goes back to its worker, or to the
//! controller (#3613).
use super::followed::{follows, offer};
use super::sendbacks::stopped;
use super::*;

const IMPL: &str = "doc.bridge.seat.worker.impl.demo.12";

/// The worker's Ready, stored on the hub and folded.
pub(super) async fn sent(p: &Player, ctx: &Ctx, id: &str) -> Message {
    let mut m = ready(0, HEAD, None);
    m.env.id = id.into();
    inject(p, &mut m);
    play(ctx, &m).await;
    m
}

/// The adaptor's refusal of it.
pub(super) fn refused(p: &Player, ready: &Message, to: &str) -> Message {
    let name = match to {
        "worker" => "outside-to-the-worker",
        _ => "unbound-to-the-operator",
    };
    let mut m = event(&format!("forge/evt.forge.refused.v1.examples/ok/{name}"), 0);
    m.env.id = format!("refused-{to}-{}", ready.env.id);
    m.env.about = ready.env.about.clone();
    m.body["ready"] = json!(ready.env.id);
    m.body["to"] = json!(to);
    inject(p, &mut m);
    m
}

fn handed(p: &Player) -> Vec<Message> {
    let mut all = all(p, "evt.coordinator.decision");
    all.retain(|m| m.body["rule"] == "ready-refused");
    all
}

fn text(m: &Message) -> &str {
    m.body["text"].as_str().unwrap()
}

/// Nothing went to the worker or the controller.
fn silent(p: &Player) {
    assert!(handed(p).is_empty());
    assert!(all(p, "note.sendback").is_empty());
    assert!(all(p, "note.escalate").is_empty());
}

/// The one send-back, with its decision and note tied to each other.
fn sent_back(p: &Player) -> (Message, Message) {
    let (mut said, mut notes) = (handed(p), all(p, "note.sendback"));
    assert_eq!((said.len(), notes.len()), (1, 1));
    let (decision, note) = (said.remove(0), notes.remove(0));
    assert_eq!(decision.body["action"], "sendback");
    assert_eq!(decision.body["note"]["id"], note.env.id);
    assert_eq!(decision.body["note"]["seq"], note.place.seq);
    let about = note.env.about.as_ref().unwrap();
    assert_eq!(about.step.as_ref(), Some(&decision.env.id));
    for about in [about, decision.env.about.as_ref().unwrap()] {
        assert_eq!((about.issue, about.pr), (Some(12), None));
        assert_eq!(about.head.as_deref(), Some(HEAD));
    }
    let calls = p.hub.sent_calls();
    let times = calls.iter().filter(|(_, id)| *id == note.env.id).count();
    assert_eq!(times, 1);
    (decision, note)
}

#[tokio::test]
async fn a_worker_that_can_put_it_right_gets_the_line_and_the_paths_once() {
    let (mut p, unit, ctx) = coding().await;
    let ready = sent(&p, &ctx, "ready-1").await;
    let mut m = refused(&p, &ready, "worker");
    // Not masked by the sender, and long.
    m.body["line"] = json!(format!(
        "token=sekrit-0123456789abcdef {}",
        "x".repeat(2000)
    ));
    m.body["paths"] = json!(["kit/src/hub.rs", "/home/someone/secret.rs"]);
    m.env.id.push_str("-long");
    inject(&p, &mut m);
    for _ in 0..2 {
        play(&ctx, &m).await;
    }
    let (decision, note) = sent_back(&p);
    let worker: Seat =
        serde_json::from_value(json!({"kind":"worker","role":"impl","repo":"demo","issue":12}))
            .unwrap();
    assert_eq!(note.env.recipient(), Some(worker.clone()));
    assert_eq!(decision.body["worker"], json!(worker));
    let said = text(&note);
    assert!(said.contains("cause outside"), "{said}");
    assert!(said.contains("\n> kit/src/hub.rs\n"), "{said}");
    assert!(said.contains("send a new Ready"), "{said}");
    let reason = decision.body["reason"].as_str().unwrap();
    assert!(reason.contains("stays bound"), "{reason}");
    for shown in [said, reason] {
        assert!(!shown.contains("sekrit") && !shown.contains("someone"));
        assert!(!shown.contains(&"x".repeat(1024)), "{}", shown.len());
        assert!(shown.contains('…'));
    }
    assert!(decisions(&p, "escalate").is_empty());
    assert!(all(&p, "req.bridge.bind").is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn the_controller_gets_what_no_worker_can_put_right() {
    for (to, cleared) in [("operator", false), ("worker", true)] {
        let (mut p, unit, ctx) = coding().await;
        if cleared {
            revise(&p, "bridge.host-a", IMPL, |d| d["cleared"] = json!(true)).await;
        }
        let ready = sent(&p, &ctx, "ready-1").await;
        let m = refused(&p, &ready, to);
        for _ in 0..2 {
            play(&ctx, &m).await;
        }
        let (said, notes) = (handed(&p), all(&p, "note.escalate"));
        assert_eq!((said.len(), notes.len()), (1, 1), "{to}");
        assert_eq!(said[0].body["action"], "escalate");
        assert_eq!(said[0].body["to"], "controller");
        let about = said[0].env.about.as_ref().unwrap();
        assert_eq!((about.issue, about.pr), (Some(12), None));
        let line = "The worker of demo#31 has no binding";
        let line = if cleared { "2 changed paths" } else { line };
        let reason = said[0].body["reason"].as_str().unwrap();
        assert!(reason.contains(line), "{reason}");
        assert_eq!(reason.contains("no worker is bound"), cleared, "{reason}");
        assert!(text(&notes[0]).contains(line));
        assert_eq!(notes[0].env.id, format!("note-{}", said[0].env.id));
        let step = &notes[0].env.about.as_ref().unwrap().step;
        assert_eq!(step.as_ref(), Some(&said[0].env.id));
        assert_eq!(notes[0].env.to.as_deref(), Some("controller"));
        let calls = p.hub.sent_calls();
        assert_eq!(
            calls
                .iter()
                .filter(|(_, id)| id == &notes[0].env.id)
                .count(),
            1
        );
        assert!(all(&p, "note.sendback").is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// EVT keeps an event for 14 days, and a Ready can wait longer.
#[tokio::test]
async fn a_ready_that_the_hub_has_dropped_counts_by_the_newest_head() {
    for (head, times) in [(HEAD, 1), (NEXT, 0)] {
        let (p, _, ctx) = coding().await;
        // Folded, and not on the hub.
        let mut ready = ready(21, head, None);
        ready.env.id = "ready-gone".into();
        play(&ctx, &ready).await;
        let mut m = refused(&p, &ready, "worker");
        m.env.about.as_mut().unwrap().head = Some(HEAD.into());
        m.env.id.push_str("-of-head");
        play(&ctx, &m).await;
        assert_eq!(all(&p, "note.sendback").len(), times);
        assert_eq!(handed(&p).len(), times);
    }
}

#[tokio::test]
async fn a_dropped_ready_of_a_later_evt_counts_below_the_place_where_its_task_opened() {
    let (p, _, ctx) = coding().await;
    for (seq, kind) in [(59, "issue-closed"), (60, "issue-opened")] {
        let mut m = event("forge/evt.forge.issue.v1.examples/ok/closed", seq);
        m.env.about.as_mut().unwrap().repo = Some("demo".into());
        m.body["number"] = json!(12);
        m.body["kind"] = json!(kind);
        if kind == "issue-opened" {
            m.body.as_object_mut().unwrap().remove("closed_at");
        }
        play(&ctx, &m).await;
    }
    super::landing::restored::remake(&p);
    upgrade(&p, 20);
    let mut ready = ready(20, HEAD, None);
    ready.env.id = "ready-gone".into();
    play(&ctx, &ready).await;
    play(&ctx, &refused(&p, &ready, "operator")).await;
    assert_eq!(handed(&p).len(), 1);
}

#[tokio::test]
async fn only_the_newest_ready_of_an_open_task_is_handed_back() {
    let (p, _, ctx) = coding().await;
    let first = sent(&p, &ctx, "ready-1").await;
    let second = sent(&p, &ctx, "ready-2").await;
    for to in ["worker", "operator"] {
        play(&ctx, &refused(&p, &first, to)).await;
    }
    silent(&p);

    // Not the adaptor's, of another head, or of no Ready that is known.
    for (n, edit) in [
        (|m: &mut Message| m.env.sender = "lander".into()) as fn(&mut Message),
        |m| m.env.about.as_mut().unwrap().head = Some(NEXT.into()),
        |m| m.env.about.as_mut().unwrap().issue = Some(13),
        |m| m.body["ready"] = json!("refused-worker-ready-1"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut m = refused(&p, &second, "worker");
        m.env.id = format!("bad-{n}");
        edit(&mut m);
        let outcome = service().handle(&ctx, &m).await;
        assert!(matches!(outcome, Handled::Refused(_)), "{n}: {outcome:?}");
    }
    silent(&p);

    // The task closed before the refusal came.
    let mut closed = event("forge/evt.forge.issue.v1.examples/ok/closed", 0);
    closed.env.about.as_mut().unwrap().repo = Some("demo".into());
    closed.body["number"] = json!(12);
    inject(&p, &mut closed);
    play(&ctx, &closed).await;
    for to in ["worker", "operator"] {
        play(&ctx, &refused(&p, &second, to)).await;
    }
    silent(&p);
}

/// What came between a cut and the redelivery.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Meanwhile {
    Nothing,
    Ready,
    Closed,
}

#[tokio::test]
async fn a_restart_at_any_write_hands_it_back_once_or_not_at_all() {
    use Meanwhile::*;
    for (point, after) in [
        ("doc.coordinator.pool", 0),
        ("doc.coordinator.pool", 1),
        ("inbox", 0),
        ("inbox-ack", 0),
        ("evt.coordinator.decision", 0),
    ] {
        for then in [Nothing, Ready, Closed] {
            let at = format!("{point} {after} {then:?}");
            let (p, _, ctx) = coding().await;
            let ready = sent(&p, &ctx, "ready-1").await;
            let m = refused(&p, &ready, "worker");
            stopped(&p, &ctx, &m, point, after).await;
            let told = !all(&p, "note.sendback").is_empty();
            match then {
                Nothing => (),
                Ready => drop(sent(&p, &ctx, "ready-2").await),
                Closed => {
                    let mut end = event("forge/evt.forge.issue.v1.examples/ok/closed", 0);
                    end.env.about.as_mut().unwrap().repo = Some("demo".into());
                    end.body["number"] = json!(12);
                    inject(&p, &mut end);
                    play(&ctx, &end).await;
                }
            }
            play(&ctx, &m).await;
            play(&ctx, &m).await;
            if then == Nothing || told {
                sent_back(&p);
            } else {
                assert!(all(&p, "note.sendback").is_empty(), "{at}");
                assert!(handed(&p).is_empty(), "{at}");
            }
        }
    }
}

/// A lost answer to the controller's note, then a second try; and a pending
/// refusal across an upgrade when it stands, is overtaken, or the task ends.
#[tokio::test]
async fn a_lost_answer_repeats_no_escalation_and_a_newer_ready_takes_it_back() {
    let (mut p, unit, ctx) = coding().await;
    let ready = sent(&p, &ctx, "ready-1").await;
    let m = refused(&p, &ready, "operator");
    let lost = played(true).handle(&ctx, &m).await;
    assert!(matches!(lost, Handled::Stuck(_)), "{lost:?}");
    play(&ctx, &m).await;
    play(&ctx, &m).await;
    let notes = all(&p, "note.escalate");
    assert_eq!((handed(&p).len(), notes.len()), (1, 1));
    let calls = p.hub.sent_calls();
    assert_eq!(
        calls
            .iter()
            .filter(|(_, id)| id == &notes[0].env.id)
            .count(),
        1
    );
    assert_eq!(p.check_published(&unit), Vec::<String>::new());

    for case in [
        "stands",
        "same-turn-ended",
        "withdrawn-reservation",
        "fast-bridge-clock",
        "ready",
        "started-before",
        "started-before-and-ended",
        "started-after",
        "ended-before",
        "ended-after",
    ] {
        let (mut p, unit, ctx) = coding().await;
        if case == "fast-bridge-clock" {
            // An earlier turn whose bridge clock is ahead of the forge's still
            // precedes the refusal in EVT order.
            let mut early = event("bridge/evt.bridge.turn.v2.examples/ok/started", 0);
            early.env.id = "started-early-1".into();
            early.env.about.as_mut().unwrap().issue = Some(12);
            early.body["id"] = json!("20991225T120000Z-host-a-early");
            early.body["started_at"] = json!("20991225T120000Z");
            early.body["seat"] = writer(3).body["seat"].clone();
            early.body["task"] = json!({"repo":"demo","issue":12});
            early.body["family"] = json!("gpt");
            early.body["model"] = json!("model-a");
            early.body["start_head"] = json!(HEAD);
            inject(&p, &mut early);
            assert_eq!(pre_upgrade().handle(&ctx, &early).await, Handled::Done);
            revise(&p, "bridge.host-a", IMPL, |d| {
                d["turns"] = json!([{"body": {
                    "id": "20991225T120000Z-host-a-early",
                    "started_at": "20991225T120000Z"
                }}]);
            })
            .await;
        }
        let ready = sent(&p, &ctx, "ready-1").await;
        let m = refused(&p, &ready, "operator");
        assert_eq!(pre_upgrade().handle(&ctx, &m).await, Handled::Done);
        assert_eq!(handed(&p).len(), 1, "{case}");
        assert!(all(&p, "note.escalate").is_empty(), "{case}");
        let saved_unserved = ctx
            .hub
            .doc_get("doc.coordinator.pool")
            .await
            .unwrap()
            .unwrap()
            .value["row"]["unserved"]
            .clone();
        assert_eq!(saved_unserved.as_array().unwrap().len(), 1, "{case}");
        let mut closed = event("forge/evt.forge.issue.v1.examples/ok/closed", 0);
        closed.env.about.as_mut().unwrap().repo = Some("demo".into());
        closed.body["number"] = json!(12);
        let mut started = event("bridge/evt.bridge.turn.v2.examples/ok/started", 0);
        started.env.id = "started-1".into();
        started.env.about.as_mut().unwrap().issue = Some(12);
        started.body["id"] = json!("20261220T100000Z-host-a-started-1");
        started.body["seat"] = writer(3).body["seat"].clone();
        started.body["task"] = json!({"repo":"demo","issue":12});
        started.body["family"] = json!("gpt");
        started.body["model"] = json!("model-a");
        started.body["start_head"] = json!(HEAD);
        match case {
            "stands" | "same-turn-ended" | "withdrawn-reservation" | "fast-bridge-clock" => {
                if case == "same-turn-ended" {
                    // The turn that sent Ready ended after the refusal; no new turn started.
                    let mut ended = writer(0);
                    ended.env.id = "ended-prior-1".into();
                    ended.body["id"] = json!("20261220T090000Z-prior");
                    inject(&p, &mut ended);
                    assert_eq!(pre_upgrade().handle(&ctx, &ended).await, Handled::Done);
                }
                if case == "withdrawn-reservation" {
                    // A provisional turn reservation in doc.bridge.seat that has
                    // not started (and is later withdrawn on conflict) must not
                    // drop the standing escalation.
                    revise(&p, "bridge.host-a", IMPL, |d| {
                        d["turn"] = json!({
                            "id": "20991225T120000Z-host-a-provisional",
                            "started_at": "20991225T120000Z",
                            "notes": ["n"],
                            "end_id": "e",
                            "binding": 1
                        });
                    })
                    .await;
                }
                // First visit after upgrade sends once; second restart sends none.
                play(&ctx, &m).await;
                if case == "withdrawn-reservation" {
                    revise(&p, "bridge.host-a", IMPL, |d| {
                        d.as_object_mut().unwrap().remove("turn");
                    })
                    .await;
                }
                play(&ctx, &m).await;
                let notes = all(&p, "note.escalate");
                assert_eq!((handed(&p).len(), notes.len()), (1, 1), "{case}");
                assert_eq!(notes[0].env.id, format!("note-{}", handed(&p)[0].env.id));
                let calls = p.hub.sent_calls();
                assert_eq!(
                    calls
                        .iter()
                        .filter(|(_, id)| id == &notes[0].env.id)
                        .count(),
                    1
                );
            }
            "ready" => {
                let mut third = super::ready(0, NEXT, None);
                third.env.id = "ready-3".into();
                inject(&p, &mut third);
                play(&ctx, &third).await;
                play(&ctx, &m).await;
                assert!(all(&p, "note.escalate").is_empty());
            }
            "started-before" | "started-before-and-ended" => {
                inject(&p, &mut started);
                assert_eq!(pre_upgrade().handle(&ctx, &started).await, Handled::Done);
                if case == "started-before-and-ended" {
                    let mut ended = writer(0);
                    ended.env.id = "ended-1".into();
                    ended.body["id"] = started.body["id"].clone();
                    inject(&p, &mut ended);
                    assert_eq!(pre_upgrade().handle(&ctx, &ended).await, Handled::Done);
                }
                // Simulate the persisted pre-#3677 row where the old service did
                // not drop `unserved` or record `started_at` on the folded start.
                revise(&p, "coordinator", "doc.coordinator.pool", |d| {
                    d["row"]["unserved"] = saved_unserved.clone();
                    if let Some(one_more) = d["row"]["one_more"].as_object_mut() {
                        one_more.remove("started_at");
                    }
                })
                .await;
                play(&ctx, &m).await;
                assert!(all(&p, "note.escalate").is_empty(), "{case}");
                let left = ctx
                    .hub
                    .doc_get("doc.coordinator.pool")
                    .await
                    .unwrap()
                    .unwrap()
                    .value["row"]["unserved"]
                    .clone();
                assert!(
                    left.as_array().is_none_or(Vec::is_empty),
                    "{case}: {left:?}"
                );
            }
            "started-after" => {
                inject(&p, &mut started);
                play(&ctx, &started).await;
                play(&ctx, &m).await;
                assert!(all(&p, "note.escalate").is_empty());
            }
            "ended-before" => {
                inject(&p, &mut closed);
                assert_eq!(pre_upgrade().handle(&ctx, &closed).await, Handled::Done);
                play(&ctx, &m).await;
                assert!(all(&p, "note.escalate").is_empty());
            }
            _ => {
                inject(&p, &mut closed);
                play(&ctx, &closed).await;
                play(&ctx, &m).await;
                assert!(all(&p, "note.escalate").is_empty());
            }
        }
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }

    // Pending under one controller, then rules change before delivery.
    for change in ["removed", "two", "renamed"] {
        let (mut p, unit, ctx) = coding().await;
        let ready = sent(&p, &ctx, "ready-1").await;
        let m = refused(&p, &ready, "operator");
        assert_eq!(pre_upgrade().handle(&ctx, &m).await, Handled::Done);
        assert_eq!(handed(&p).len(), 1, "{change}");
        assert!(all(&p, "note.escalate").is_empty(), "{change}");
        revise(&p, "rules", "doc.rules.rules", |r| {
            change_controllers(r, change)
        })
        .await;
        play(&ctx, &m).await;
        play(&ctx, &m).await;
        assert_eq!(handed(&p).len(), 1, "{change}");
        assert!(all(&p, "note.escalate").is_empty(), "{change}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }

    for seats in [0usize, 2] {
        let (mut p, unit, ctx) = coding().await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            set_controllers(r, seats)
        })
        .await;
        let ready = sent(&p, &ctx, "ready-1").await;
        play(&ctx, &refused(&p, &ready, "operator")).await;
        let said = handed(&p);
        assert_eq!(said.len(), 1, "seats {seats}");
        assert_eq!(said[0].body["to"], Value::Null, "seats {seats}");
        assert_eq!(said[0].body["state"], "not-acted", "seats {seats}");
        assert!(all(&p, "note.escalate").is_empty(), "seats {seats}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn the_same_refusal_at_the_same_head_goes_to_the_controller() {
    let (p, _, ctx) = coding().await;
    for id in ["ready-1", "ready-2"] {
        let ready = sent(&p, &ctx, id).await;
        play(&ctx, &refused(&p, &ready, "worker")).await;
    }
    let said = handed(&p);
    let actions: Vec<_> = said.iter().map(|m| m.body["action"].clone()).collect();
    assert_eq!(actions, ["sendback", "escalate"]);
    let why = said[1].body["reason"].as_str().unwrap();
    assert!(why.contains("told of this cause"), "{why}");
    assert_eq!(all(&p, "note.sendback").len(), 1);

    // Another head is another matter.
    let mut next = super::ready(0, NEXT, None);
    next.env.id = "ready-3".into();
    inject(&p, &mut next);
    play(&ctx, &next).await;
    play(&ctx, &refused(&p, &next, "worker")).await;
    assert_eq!(all(&p, "note.sendback").len(), 2);
}

#[tokio::test]
async fn causes_that_take_turns_at_one_head_give_one_send_back_each() {
    let (p, _, ctx) = coding().await;
    for (id, cause, to) in [
        ("ready-1", "outside", "worker"),
        ("ready-2", "comparison", "worker"),
        ("ready-3", "not-served", "operator"),
        ("ready-4", "outside", "worker"),
        ("ready-5", "comparison", "worker"),
    ] {
        let ready = sent(&p, &ctx, id).await;
        let mut m = refused(&p, &ready, to);
        m.body["cause"] = json!(cause);
        if cause != "outside" {
            m.body.as_object_mut().unwrap().remove("paths");
        }
        m.env.id.push_str("-played");
        inject(&p, &mut m);
        play(&ctx, &m).await;
    }
    let said = handed(&p);
    let actions: Vec<_> = said.iter().map(|m| m.body["action"].clone()).collect();
    let (back, up) = ("sendback", "escalate");
    assert_eq!(actions, [back, back, up, up, up]);
    assert_eq!(all(&p, "note.sendback").len(), 2);
}

/// The settings only follow the repository (#3110).
#[tokio::test]
async fn a_refused_ready_is_held_back_until_its_repository_is_served() {
    for to in ["worker", "operator"] {
        let (p, _, ctx) = coding().await;
        let ready = sent(&p, &ctx, "ready-1").await;
        let m = refused(&p, &ready, to);
        for m in [&m, &m, &offer(&p, "rules-1")] {
            assert_eq!(follows().handle(&ctx, m).await, Handled::Done);
            silent(&p);
        }
        let served = offer(&p, "rules-2");
        for _ in 0..2 {
            assert_eq!(played(false).handle(&ctx, &served).await, Handled::Done);
            assert_eq!(handed(&p).len(), 1, "{to}");
            let notes = [all(&p, "note.sendback"), all(&p, "note.escalate")];
            let want = if to == "worker" { [1, 0] } else { [0, 1] };
            assert_eq!(notes.map(|n| n.len()), want, "{to}");
        }
    }
}

/// The refusal of a Ready that has gone with its EVT comes after a new one at
/// the same head.
#[tokio::test]
async fn a_late_refusal_of_an_earlier_evt_is_not_of_a_newer_ready() {
    use super::landing::restored::{kept, remake};
    let (p, _, ctx) = coding().await;
    upgrade(&p, 60);
    let first = sent(&p, &ctx, "ready-1").await;
    let late = kept(&p, refused(&p, &first, "worker"));
    remake(&p);
    upgrade(&p, 20);
    let second = sent(&p, &ctx, "ready-2").await;
    assert!(second.place.seq < late.place.seq);
    for _ in 0..2 {
        play(&ctx, &late).await;
    }
    silent(&p);
    play(&ctx, &refused(&p, &second, "worker")).await;
    sent_back(&p);
}

/// The hand-back was kept by an earlier version, and EVT was made again since.
#[tokio::test]
async fn a_newer_ready_of_a_later_evt_takes_back_a_kept_hand_back() {
    use super::landing::restored::{remake, unmark};
    let (p, _, ctx) = coding().await;
    let first = sent(&p, &ctx, "ready-1").await;
    let m = refused(&p, &first, "worker");
    assert_eq!(follows().handle(&ctx, &m).await, Handled::Done);
    silent(&p);
    unmark(&ctx).await;
    remake(&p);
    let second = sent(&p, &ctx, "ready-2").await;
    assert!(second.place.seq < first.place.seq);
    let served = offer(&p, "rules-1");
    assert_eq!(played(false).handle(&ctx, &served).await, Handled::Done);
    silent(&p);
}
