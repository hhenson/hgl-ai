//! A Ready that the forge refused goes back to its worker, or to the
//! controller (#3613).
use super::followed::{follows, offer};
use super::sendbacks::stopped;
use super::sendbacks::tested::{BUILD, RUN, build, run_doc, verdict};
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
    let mut m = refusal(ready, to);
    inject(p, &mut m);
    m
}

/// The ID that the forge adaptor gives it, where it tells both seats.
fn refusal_id(ready: &str, to: &str) -> String {
    use sha2::{Digest, Sha256};
    let of = match to {
        "worker" => format!("\"{ready}\""),
        _ => format!("[\"{ready}\",\"operator\"]"),
    };
    format!("refused-{:x}", Sha256::digest(of))
}

/// The same, not yet on the hub.
fn refusal(ready: &Message, to: &str) -> Message {
    let name = match to {
        "worker" => "outside-to-the-worker",
        _ => "unbound-to-the-operator",
    };
    let mut m = event(&format!("forge/evt.forge.refused.v1.examples/ok/{name}"), 0);
    m.env.id = refusal_id(&ready.env.id, to);
    m.env.about = ready.env.about.clone();
    m.body["ready"] = json!(ready.env.id);
    m.body["to"] = json!(to);
    m
}

/// The start of a turn of the implementor, not yet on the hub.
fn turn_start(event_id: &str, turn: &str) -> Message {
    let mut m = event("bridge/evt.bridge.turn.v2.examples/ok/started", 0);
    m.env.id = event_id.into();
    m.env.about.as_mut().unwrap().issue = Some(12);
    m.body["id"] = json!(turn);
    m.body["seat"] = writer(3).body["seat"].clone();
    m.body["task"] = json!({"repo":"demo","issue":12});
    m.body["family"] = json!("gpt");
    m.body["model"] = json!("model-a");
    m.body["start_head"] = json!(HEAD);
    m
}

async fn begins(p: &Player, ctx: &Ctx, started: &mut Message) {
    inject(p, started);
    play(ctx, started).await;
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
        |m| m.body["ready"] = json!(refusal_id("ready-1", "worker")),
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
        (POOL, 0),
        (POOL, 1),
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
            let mut early = turn_start("started-early-1", "20991225T120000Z-host-a-early");
            early.body["started_at"] = json!("20991225T120000Z");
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
        let saved_unserved = row::saved(&ctx).await["unserved"].clone();
        assert_eq!(saved_unserved.as_array().unwrap().len(), 1, "{case}");
        let mut closed = event("forge/evt.forge.issue.v1.examples/ok/closed", 0);
        closed.env.about.as_mut().unwrap().repo = Some("demo".into());
        closed.body["number"] = json!(12);
        let mut started = turn_start("started-1", "20261220T100000Z-host-a-started-1");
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
                row::edit(&p, |row| {
                    row["unserved"] = saved_unserved.clone();
                    if let Some(one_more) = row["one_more"].as_object_mut() {
                        one_more.remove("started_at");
                    }
                })
                .await;
                play(&ctx, &m).await;
                assert!(all(&p, "note.escalate").is_empty(), "{case}");
                let left = row::saved(&ctx).await["unserved"].clone();
                assert!(
                    left.as_array().is_none_or(Vec::is_empty),
                    "{case}: {left:?}"
                );
            }
            "started-after" => {
                begins(&p, &ctx, &mut started).await;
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

/// How many notes the worker and the controller have.
fn told(p: &Player) -> (usize, usize) {
    let escalated = all(p, "note.escalate");
    for note in &escalated {
        assert_eq!(note.env.to.as_deref(), Some("controller"));
    }
    (all(p, "note.sendback").len(), escalated.len())
}

/// The two events of one refusal, as the forge adaptor orders them (#7278).
fn both(p: &Player, ready: &Message) -> [Message; 2] {
    ["operator", "worker"].map(|to| {
        let mut m = refusal(ready, to);
        m.body["cause"] = json!("outside");
        inject(p, &mut m);
        m
    })
}

async fn bound(p: &Player, is: bool) {
    revise(p, "bridge.host-a", IMPL, |d| d["cleared"] = json!(!is)).await;
}

#[tokio::test]
async fn the_two_events_of_a_refusal_give_each_seat_one_note() {
    for (is, want) in [(true, (1, 1)), (false, (0, 1))] {
        for swapped in [false, true] {
            let (mut p, unit, ctx) = coding().await;
            bound(&p, is).await;
            let ready = sent(&p, &ctx, "ready-1").await;
            let mut events = both(&p, &ready);
            if swapped {
                events.reverse();
            }
            for m in events.iter().chain(&events) {
                play(&ctx, m).await;
            }
            assert_eq!(told(&p), want, "bound {is}, swapped {swapped}");
            assert_eq!(handed(&p).len(), want.0 + want.1);
            assert_eq!(p.check_published(&unit), Vec::<String>::new());
        }
    }
}

#[tokio::test]
async fn a_worker_unbound_between_the_two_events_is_told_of_the_next_refusal() {
    let (p, _, ctx) = coding().await;
    let ready = sent(&p, &ctx, "ready-1").await;
    let [operator, worker] = both(&p, &ready);
    play(&ctx, &operator).await;
    bound(&p, false).await;
    play(&ctx, &worker).await;
    assert_eq!(told(&p), (0, 1));
    bound(&p, true).await;
    // Given again, the old refusal does not spend the cause at this head.
    play(&ctx, &worker).await;
    assert_eq!(told(&p), (0, 1));
    let ready = sent(&p, &ctx, "ready-2").await;
    for m in both(&p, &ready) {
        play(&ctx, &m).await;
    }
    assert_eq!(told(&p), (1, 2));
}

#[tokio::test]
async fn the_same_cause_at_the_same_head_once_more_gives_the_controller_one_note() {
    let (p, _, ctx) = coding().await;
    for (id, want) in [
        ("ready-1", (1, 1)),
        ("ready-2", (1, 2)),
        ("ready-3", (1, 3)),
    ] {
        let ready = sent(&p, &ctx, id).await;
        for m in both(&p, &ready) {
            play(&ctx, &m).await;
        }
        assert_eq!(told(&p), want, "{id}");
    }
}

/// Both wait in the row, or the first is cut off once its note is out.
#[tokio::test]
async fn two_events_that_wait_or_are_cut_off_give_the_controller_one_note() {
    let (p, _, ctx) = coding().await;
    bound(&p, false).await;
    let ready = sent(&p, &ctx, "ready-1").await;
    for m in both(&p, &ready) {
        assert_eq!(follows().handle(&ctx, &m).await, Handled::Done);
    }
    silent(&p);
    let served = offer(&p, "rules-1");
    assert_eq!(played(false).handle(&ctx, &served).await, Handled::Done);
    assert_eq!((told(&p), handed(&p).len()), ((0, 1), 1));

    let (p, _, ctx) = coding().await;
    bound(&p, false).await;
    let ready = sent(&p, &ctx, "ready-1").await;
    let [operator, worker] = both(&p, &ready);
    let lost = played(true).handle(&ctx, &operator).await;
    assert!(matches!(lost, Handled::Stuck(_)), "{lost:?}");
    for m in [&worker, &operator, &worker] {
        play(&ctx, m).await;
    }
    assert_eq!((told(&p), handed(&p).len()), ((0, 1), 1));
}

/// Leave the row as a version from before #7358 saved it.
async fn unkept(p: &Player) {
    row::edit(p, |row| {
        let refused = row["refused_ready"].as_object_mut().unwrap();
        refused.remove("escalated").unwrap();
        refused.remove("settled");
        let kept = row.get_mut("unserved").and_then(Value::as_array_mut);
        for back in kept.into_iter().flatten() {
            back.as_object_mut().unwrap().remove("cause").unwrap();
        }
    })
    .await;
}

/// The earlier version told the controller, and the other event comes after the
/// upgrade or waited in the row. Either of the two can have been the first.
#[tokio::test]
async fn a_note_from_before_the_upgrade_is_not_sent_again() {
    for (waited, swapped) in [(false, false), (true, false), (false, true), (true, true)] {
        let (p, _, ctx) = coding().await;
        bound(&p, false).await;
        let ready = sent(&p, &ctx, "ready-1").await;
        let mut events = both(&p, &ready);
        if swapped {
            events.reverse();
        }
        let [first, second] = events;
        play(&ctx, &first).await;
        if waited {
            assert_eq!(follows().handle(&ctx, &second).await, Handled::Done);
        }
        unkept(&p).await;
        for _ in 0..2 {
            play(&ctx, &second).await;
        }
        let at = format!("waited {waited}, swapped {swapped}");
        assert_eq!((told(&p), handed(&p).len()), ((0, 1), 1), "{at}");
    }
}

/// The forge was cut between the two, much else happened meanwhile, and state has no
/// timeline of the task yet. What the recovery reads does not grow with that.
#[tokio::test]
async fn a_note_from_before_the_upgrade_is_found_however_far_away_it_is() {
    const FAR: u64 = 400;
    // Either of the two can have been handled first.
    for swapped in [false, true] {
        let (p, _, ctx) = coding().await;
        bound(&p, false).await;
        let ready = sent(&p, &ctx, "ready-1").await;
        let mut events = ["operator", "worker"].map(|to| {
            let mut m = refusal(&ready, to);
            m.body["cause"] = json!("outside");
            inject(&p, &mut m);
            upgrade(&p, m.place.seq + FAR);
            m
        });
        if swapped {
            events.reverse();
        }
        let [first, second] = events;
        play(&ctx, &first).await;
        unkept(&p).await;
        let (counting, calls) = super::altered::counted(&ctx);
        play(&counting, &second).await;
        assert_eq!((told(&p), handed(&p).len()), ((0, 1), 1), "{swapped}");
        let calls = calls.lock().unwrap();
        let reads = calls.iter().filter(|c| c.starts_with("event_next"));
        assert!((1..10).contains(&reads.count()), "{swapped}");
    }
}

/// An earlier version gave its notes no mark, so one of an EVT that has gone can
/// have the ID of a refusal at the same place today.
#[tokio::test]
async fn an_unmarked_note_of_an_earlier_evt_is_not_of_todays_refusal() {
    use super::landing::restored::remake;
    let (p, _, ctx) = coding().await;
    bound(&p, false).await;
    upgrade(&p, 60);
    let first = sent(&p, &ctx, "ready-1").await;
    play(&ctx, &refused(&p, &first, "operator")).await;
    let old = all(&p, "note.escalate").remove(0);
    // Where the second refusal of the new EVT will be.
    const PLACE: u64 = 25;
    let scope = old.env.id.splitn(5, '-').nth(4).unwrap();
    let id = format!("note-unserved-{PLACE}-{scope}");
    let copy = Draft::new("note.escalate", old.body.clone()).id(id);
    let copy = copy.about(old.env.about.clone().unwrap());
    let coordinator = p.connect("coordinator");
    let to = old.env.recipient().unwrap();
    coordinator.send_note_to(&to, copy).await.unwrap();
    let before = told(&p).1;

    remake(&p);
    upgrade(&p, 20);
    let second = sent(&p, &ctx, "ready-2").await;
    let events = both(&p, &second);
    assert_eq!(events[1].place.seq, PLACE);
    assert_eq!(follows().handle(&ctx, &events[0]).await, Handled::Done);
    unkept(&p).await;
    for m in &events {
        play(&ctx, m).await;
    }
    assert_eq!(told(&p), (0, before + 1));
}

/// Two causes of one Ready that an earlier version kept are two matters.
#[tokio::test]
async fn kept_refusals_of_two_causes_are_both_told_after_the_upgrade() {
    let (p, _, ctx) = coding().await;
    let ready = sent(&p, &ctx, "ready-1").await;
    for cause in ["not-served", "comparison"] {
        let mut m = refusal(&ready, "operator");
        m.env.id.push_str(cause);
        m.body["cause"] = json!(cause);
        inject(&p, &mut m);
        assert_eq!(follows().handle(&ctx, &m).await, Handled::Done);
    }
    silent(&p);
    unkept(&p).await;
    let served = offer(&p, "rules-1");
    assert_eq!(played(false).handle(&ctx, &served).await, Handled::Done);
    assert_eq!(told(&p), (0, 2));
}

/// The answer to the note is lost, and a turn starts before it is asked again.
#[tokio::test]
async fn a_turn_start_after_a_lost_answer_does_not_forget_the_note() {
    let (p, _, ctx) = coding().await;
    let ready = sent(&p, &ctx, "ready-1").await;
    let [operator, worker] = both(&p, &ready);
    let lost = played(true).handle(&ctx, &operator).await;
    assert!(matches!(lost, Handled::Stuck(_)), "{lost:?}");
    let mut started = turn_start("started-1", "20261220T100000Z-host-a-started-1");
    begins(&p, &ctx, &mut started).await;
    bound(&p, false).await;
    for m in [&worker, &operator] {
        play(&ctx, m).await;
    }
    assert_eq!((told(&p), handed(&p).len()), ((0, 1), 1));
}

/// A note that another controller seat has is none for this one.
#[tokio::test]
async fn a_controller_that_was_not_told_gets_the_second_event() {
    let (p, _, ctx) = coding().await;
    bound(&p, false).await;
    let ready = sent(&p, &ctx, "ready-1").await;
    let [operator, worker] = both(&p, &ready);
    play(&ctx, &operator).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        change_controllers(r, "renamed")
    })
    .await;
    play(&ctx, &worker).await;
    let notes = all(&p, "note.escalate");
    assert_eq!(notes.len(), 2);
    assert_ne!(notes[0].env.to, notes[1].env.to);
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

/// The refusal of a Ready whose head the branch has left.
fn left(p: &Player, ready: &Message) -> Message {
    let mut m = refused(p, ready, "worker");
    m.env.id.push_str("-moved");
    m.body["cause"] = json!("moved");
    m.body.as_object_mut().unwrap().remove("paths");
    inject(p, &mut m);
    m
}

const TURN: &str = "20261220T015000Z-host-a-impl-demo-12-1-2";

/// The turn that pushed this head is over, and its Ready build is asked for.
async fn asked(p: &Player, head: &str, edit: impl FnOnce(&mut Value)) {
    revise(p, "bridge.host-a", IMPL, |d| {
        d["turns"] = json!([{"id":"end-2","body":{"id":TURN,"can_write":true,
            "end_head":head,"forge_has":true}}]);
        d["asks"] = json!([{"id":"ask-1","kind":"build","purpose":"ready","ref":BUILD,
            "turn":TURN,"head":head}]);
        edit(d);
    })
    .await;
}

/// An attempt at that build, with this status.
async fn attempt(p: &Player, id: &str, status: &str, edit: impl FnOnce(&mut Value)) {
    build(p, id, |b| {
        b["head"] = json!(NEXT);
        b["status"] = json!(status);
        b["asked"]["request"]["env"]["id"] = json!("ask-1");
        edit(b);
    })
    .await;
}

const RETRY: &str = "20261220-030100-ab0002";
/// Made in the second of `BUILD`, with an ID that sorts before it.
const AT_ONCE: &str = "20261220-020100-aa0000";

/// A later end of the worker, with this in its body.
fn later(d: &mut Value, body: Value) {
    let mut end = json!({"id":"end-3","body":{"id":"later","can_write":true}});
    end["body"]
        .as_object_mut()
        .unwrap()
        .extend(body.as_object().unwrap().clone());
    d["turns"].as_array_mut().unwrap().push(end);
}

/// The old head's Ready is refused while the build of the new head runs (#7316).
#[tokio::test]
async fn a_ready_that_the_branch_has_left_is_not_handed_back_while_its_new_head_builds() {
    // The head is in the ask, in the build's record, or that of a running turn.
    for case in [
        "ask", "record", "running", "owed", "probe", "retried", "at-once",
    ] {
        let (p, _, ctx) = coding().await;
        let ready = sent(&p, &ctx, "ready-1").await;
        // The bridge keeps the reference to an attempt that was stopped.
        let first = match case {
            "retried" | "at-once" => "stopped",
            _ => "running",
        };
        attempt(&p, BUILD, first, |_| ()).await;
        let again = |b: &mut Value| b["again_of"] = json!(BUILD);
        match case {
            "retried" => attempt(&p, RETRY, "running", again).await,
            "at-once" => attempt(&p, AT_ONCE, "running", again).await,
            _ => (),
        }
        asked(&p, NEXT, |d| match case {
            "record" => drop(d["asks"][0].as_object_mut().unwrap().remove("head")),
            "running" => {
                d["turns"][0]["body"]["id"] = json!("20261220T010000Z-host-a-before");
                d["turns"][0]["body"]["end_head"] = json!(HEAD);
                d["turn"] = json!({"id":TURN,"started_at":"20261220T015000Z","notes":["n"]});
            }
            // A push that the forge refused moved nothing.
            "owed" => later(d, json!({"end_head":MAIN,"forge_has":false})),
            // Nor does the debt of a probe, whose end does not say `forge_has`.
            "probe" => later(d, json!({"end_head":MAIN,"can_write":false})),
            _ => (),
        })
        .await;
        let m = left(&p, &ready);
        for _ in 0..2 {
            play(&ctx, &m).await;
        }
        silent(&p);
        // The next refusal of the new head's own Ready is news.
        let mut next = super::ready(0, NEXT, None);
        next.env.id = "ready-2".into();
        inject(&p, &mut next);
        play(&ctx, &next).await;
        revise(&p, "bridge.host-a", IMPL, |d| d["asks"] = json!([])).await;
        play(&ctx, &left(&p, &next)).await;
        assert_eq!(all(&p, "note.sendback").len(), 1, "{case}");
    }
}

#[tokio::test]
async fn a_ready_that_the_branch_has_left_is_handed_back_without_ready_work_at_its_head() {
    for case in [
        "none",
        "same-head",
        "older-head",
        "unproven",
        "iterate",
        "stopped",
        "retry-stopped",
        "at-once-stopped",
        "run-stopped",
        "outside",
        "debug",
    ] {
        let (p, _, ctx) = coding().await;
        let ready = sent(&p, &ctx, "ready-1").await;
        let status = match case {
            "stopped" => "stopped",
            "retry-stopped" | "at-once-stopped" => "not-run",
            "run-stopped" => "pass",
            _ => "running",
        };
        attempt(&p, BUILD, status, |_| ()).await;
        let again = |b: &mut Value| b["again_of"] = json!(BUILD);
        match case {
            "retry-stopped" => attempt(&p, RETRY, "stopped", again).await,
            "at-once-stopped" => attempt(&p, AT_ONCE, "stopped", again).await,
            "run-stopped" => {
                run_doc(&p, RUN, |r| {
                    r["head"] = json!(NEXT);
                    r["status"] = json!("stopped");
                    r["build"] = json!(BUILD);
                    r["asked"]["event"]["build"] = json!(BUILD);
                    r["asked"]["event"]["ask"] = json!("ask-1");
                })
                .await;
            }
            _ => (),
        }
        asked(&p, NEXT, |d| match case {
            "none" => d["asks"] = json!([]),
            "same-head" => d["asks"][0]["head"] = json!(HEAD),
            // A later turn has pushed past the head that builds.
            "older-head" => later(d, json!({"end_head":MAIN,"forge_has":true})),
            "unproven" => drop(
                d["turns"][0]["body"]
                    .as_object_mut()
                    .unwrap()
                    .remove("forge_has"),
            ),
            "iterate" => d["asks"][0]["purpose"] = json!("iterate"),
            "debug" => d["asks"][0]["kind"] = json!("debug"),
            _ => (),
        })
        .await;
        let m = match case {
            "outside" => refused(&p, &ready, "worker"),
            _ => left(&p, &ready),
        };
        for _ in 0..2 {
            play(&ctx, &m).await;
        }
        sent_back(&p);
    }
}

/// The bridge has taken in the result, and the Ready is still to come.
#[tokio::test]
async fn a_pass_at_the_present_head_takes_back_the_refusal_of_the_old_one() {
    for (case, times) in [
        ("verdict", 0),
        ("admitted", 0),
        ("failed", 1),
        ("replaced", 1),
        ("admitted-replaced", 1),
        ("admitted-fenced", 1),
        // The fence is on another retry, and no build is linked yet.
        ("admitted-pair-fenced", 1),
        ("pair-fenced", 1),
        // The branch is back at a head that passed before.
        ("older", 0),
        ("other-head", 1),
    ] {
        let (p, _, ctx) = coding().await;
        let run = |head: &str| verdict(&p, RUN, head, |_| ());
        if case == "older" {
            play(&ctx, &run(NEXT)).await;
        }
        let ready = sent(&p, &ctx, "ready-1").await;
        build(&p, BUILD, |b| {
            b["head"] = json!(NEXT);
            if case.ends_with("replaced") {
                b["replaced"] = json!({"by":RETRY});
            }
        })
        .await;
        match case {
            "verdict" | "replaced" | "pair-fenced" => play(&ctx, &run(NEXT)).await,
            "other-head" => play(&ctx, &run(MAIN)).await,
            _ => (),
        }
        let admitted = case.starts_with("admitted") || case == "failed";
        if admitted {
            let said = example("tester/evt.tester.verdict.v2.examples/ok/ready-merged.json");
            run_doc(&p, RUN, |r| {
                r["head"] = json!(NEXT);
                r["build"] = json!(BUILD);
                for key in ["base_sha", "tree"] {
                    r[key] = said["body"][key].clone();
                }
                match case {
                    "failed" => r["status"] = json!("fail"),
                    "admitted-fenced" => r["ready_rebuild"] = json!(true),
                    _ => (),
                }
            })
            .await;
        }
        if case.ends_with("pair-fenced") {
            run_doc(&p, "20261220-030200-cd0003", |r| {
                r["head"] = json!(NEXT);
                r["status"] = json!("not-run");
                r["build"] = json!(BUILD);
                r["asked"]["event"]["build"] = json!(BUILD);
                r["ready_rebuild"] = json!(true);
            })
            .await;
        }
        asked(&p, NEXT, |d| {
            let mut ask = d["asks"][0].take();
            d["asks"] = json!([]);
            if admitted {
                // What the bridge saw then stays a pass.
                let status = if case == "failed" { "fail" } else { "pass" };
                ask["result"] = json!({"build":{"id":BUILD,"status":"pass"},
                    "test":{"id":RUN,"status":status}});
                d["turn"] = json!({"id":"20261220T030000Z-host-a-pass",
                    "started_at":"20261220T030000Z","notes":["n"],"matched":{"n":ask}});
            }
        })
        .await;
        play(&ctx, &left(&p, &ready)).await;
        assert_eq!(all(&p, "note.sendback").len(), times, "{case}");
        assert_eq!(handed(&p).len(), times, "{case}");
    }
}

/// The branch moved to a passing head. The fences are for a different build.
async fn moved_refusal(
    p: &Player,
    ctx: &Ctx,
    runs: &[&str],
    fences: &[&str],
) -> (Message, Ctx, Arc<std::sync::Mutex<Vec<String>>>) {
    let ready = sent(p, ctx, "ready-1").await;
    build(p, BUILD, |b| b["head"] = json!(NEXT)).await;
    for id in runs {
        play(ctx, &verdict(p, id, NEXT, |_| ())).await;
        run_doc(p, id, |r| r["head"] = json!(NEXT)).await;
    }
    for id in fences {
        run_doc(p, id, |r| {
            r["asked"]["event"]["build"] = json!(RETRY);
            r["ready_rebuild"] = json!(true);
        })
        .await;
    }
    asked(p, NEXT, |d| d["asks"] = json!([])).await;
    let (counting, calls) = super::altered::counted(ctx);
    (left(p, &ready), counting, calls)
}

/// However many runs passed there, the tester's runs are held once, and not at
/// all while the hand-back could not go out.
#[tokio::test]
async fn the_runs_are_held_once_for_a_refusal_that_can_go_out() {
    let (p, _, ctx) = coding().await;
    let (m, counting, calls) = moved_refusal(
        &p,
        &ctx,
        &[RUN, "20261220-020300-cd0004"],
        &["20261220-020400-cd0005"],
    )
    .await;
    let lists = || {
        let calls = calls.lock().unwrap();
        assert!(!calls.iter().any(|c| c == "doc_keys doc.tester.run."));
        let runs = calls.iter().filter(|c| *c == "doc_hold doc.tester.run.");
        runs.count()
    };
    assert_eq!(follows().handle(&counting, &m).await, Handled::Done);
    assert_eq!(lists(), 0);
    let served = offer(&p, "rules-1");
    assert_eq!(
        played(false).handle(&counting, &served).await,
        Handled::Done
    );
    assert_eq!(lists(), 1);
    silent(&p);
}

/// A hand-back that waits is judged by what the present head has once it can go.
#[tokio::test]
async fn a_queued_hand_back_goes_once_the_new_head_builds() {
    for builds in [true, false] {
        let (p, _, ctx) = coding().await;
        let ready = sent(&p, &ctx, "ready-1").await;
        let m = left(&p, &ready);
        assert_eq!(follows().handle(&ctx, &m).await, Handled::Done);
        silent(&p);
        if builds {
            asked(&p, NEXT, |_| ()).await;
        }
        let served = offer(&p, "rules-1");
        for _ in 0..2 {
            assert_eq!(played(false).handle(&ctx, &served).await, Handled::Done);
        }
        if builds {
            silent(&p);
        } else {
            sent_back(&p);
        }
    }
}

/// The note is out and its decision is not, when the new head's build starts.
#[tokio::test]
async fn a_send_back_that_is_out_keeps_its_decision_when_the_new_head_builds() {
    let (p, _, ctx) = coding().await;
    let ready = sent(&p, &ctx, "ready-1").await;
    let m = left(&p, &ready);
    stopped(&p, &ctx, &m, "inbox-ack", 0).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert!(handed(&p).is_empty());
    asked(&p, NEXT, |_| ()).await;
    for _ in 0..2 {
        play(&ctx, &m).await;
    }
    sent_back(&p);
}

/// The coordinator has given the build up, and nobody has begun it again.
#[tokio::test]
async fn a_build_that_was_given_up_does_not_hold_the_refusal_back() {
    // `at-once`: the attempt before it was made in the same second.
    for (case, times) in [("unrecorded", 1), ("last", 1), ("at-once", 1), ("again", 0)] {
        let (p, _, ctx) = coding().await;
        let ready = sent(&p, &ctx, "ready-1").await;
        asked(&p, NEXT, |_| ()).await;
        let work = super::report::rerun::Work { test: false };
        let end = work.ends(&p, 0, |m| {
            m.body["purpose"] = json!("iterate");
            m.body["not_run_cause"] = json!("invalid-request");
        });
        let end = end.await;
        play(&ctx, &end).await;
        let given_up = end.body["id"].as_str().unwrap();
        let before = "20261220-100100-ff0000";
        if case != "unrecorded" {
            attempt(&p, given_up, "not-run", |b| {
                if case == "at-once" {
                    b["again_of"] = json!(before);
                }
            })
            .await;
        }
        match case {
            "at-once" => attempt(&p, before, "not-run", |_| ()).await,
            "again" => {
                let again = |b: &mut Value| b["again_of"] = json!(given_up);
                attempt(&p, "20261220-100500-ab0007", "running", again).await;
            }
            _ => (),
        }
        play(&ctx, &left(&p, &ready)).await;
        assert_eq!(all(&p, "note.sendback").len(), times, "{case}");
    }
}

#[tokio::test]
async fn a_moved_ready_fence_is_seen_without_reading_unrelated_runs() {
    use super::altered::looks;
    let (p, _, ctx) = coding().await;
    let other = "20261220-020400-cd0005";
    let fence = "20261220-020500-cd0006";
    let (m, counting, calls) = moved_refusal(&p, &ctx, &[RUN], &[other, fence]).await;
    let d = played(false);
    let prefix = ["doc.tester.run."];
    let (done, cold) = looks(&p, prefix, d.handle(&counting, &m)).await;
    assert_eq!(done, Handled::Done);
    assert_eq!(cold, [1]);
    let initial = std::mem::take(&mut *calls.lock().unwrap());
    assert_eq!(
        initial
            .iter()
            .filter(|s| *s == "doc_hold doc.tester.run.")
            .count(),
        1
    );
    silent(&p);
    revise(
        &p,
        &p.identity("tester"),
        &format!("doc.tester.run.{fence}"),
        |r| {
            r["asked"]["event"]["build"] = json!(BUILD);
        },
    )
    .await;
    // Reconsider the same refusal now that its build has a fence.
    let (done, refresh) = looks(&p, prefix, d.handle(&counting, &m)).await;
    assert_eq!(done, Handled::Done);
    // A send can require one more reading after the hold check.
    assert!((1..=2).contains(&refresh[0]), "{refresh:?}");
    sent_back(&p);
    let calls = calls.lock().unwrap();
    assert!(!calls.iter().any(|s| s == "doc_hold doc.tester.run."));
    assert!(!calls.iter().chain(&initial).any(
        |s| s == "doc_keys doc.tester.run." || s.starts_with("doc_get ") && s.ends_with(other)
    ));
}

/// #8868: a wrong-branch refusal with `expected_branch` starts no hand-back and
/// no AI turn; a clean mend emits a new Ready and leaves nothing told. Other
/// `cause: "branch"` refusals keep their existing controller routing, and
/// `reader-bad/expected-branch-for-main` is refused.
#[tokio::test]
async fn an_expected_branch_refusal_sends_no_hand_back_and_a_clean_mend_stays_quiet() {
    let (mut p, unit, ctx) = coding().await;
    let first = sent(&p, &ctx, "ready-1").await;

    let mut mend_refusal = event(
        "forge/evt.forge.refused.v1.examples/ok/wrong-branch-for-the-service-to-mend",
        0,
    );
    mend_refusal.env.about = first.env.about.clone();
    mend_refusal.body["ready"] = json!(first.env.id);
    inject(&p, &mut mend_refusal);
    for _ in 0..2 {
        play(&ctx, &mend_refusal).await;
    }
    silent(&p);
    assert!(all(&p, "note.assign").is_empty());

    // The mend starts and ends clean, then emits a new Ready at the same head.
    let mut mend_start = event("bridge/evt.bridge.turn.v3.examples/ok/failed-mend", 0);
    mend_start.env.id = "mend-start-1".into();
    mend_start.body["phase"] = json!("started");
    mend_start.body["mend"] = json!(mend_refusal.env.id);
    mend_start.body["start_head"] = json!(HEAD);
    for key in [
        "ended_at",
        "outcome",
        "ending",
        "end_head",
        "forge_has",
        "error",
        "ready_refused",
    ] {
        mend_start.body.as_object_mut().unwrap().remove(key);
    }
    inject(&p, &mut mend_start);
    play(&ctx, &mend_start).await;

    let mut mend_clean = mend_start.clone();
    mend_clean.env.id = "mend-clean-1".into();
    mend_clean.body["phase"] = json!("ended");
    mend_clean.body["ended_at"] = json!("20261219T091100Z");
    mend_clean.body["duration_ms"] = json!(1000);
    mend_clean.body["outcome"] = json!("clean");
    mend_clean.body["end_head"] = json!(HEAD);
    mend_clean.body["forge_has"] = json!(true);
    inject(&p, &mut mend_clean);
    play(&ctx, &mend_clean).await;
    silent(&p);
    assert!(all(&p, "note.assign").is_empty());

    let second = sent(&p, &ctx, "ready-2").await;
    // The reader-bad example (expected_branch: "main", to: "operator") is refused.
    let mut bad = event(
        "forge/evt.forge.refused.v1.examples/reader-bad/expected-branch-for-main",
        0,
    );
    bad.env.about = second.env.about.clone();
    bad.body["ready"] = json!(second.env.id);
    inject(&p, &mut bad);
    let outcome = service().handle(&ctx, &bad).await;
    assert!(matches!(outcome, Handled::Refused(_)), "{outcome:?}");

    // A branch refusal without `expected_branch` still escalates to the controller.
    let mut plain_branch = refusal(&second, "operator");
    plain_branch.body["cause"] = json!("branch");
    plain_branch.body["line"] = json!("branch main is the main branch: push to a task branch");
    inject(&p, &mut plain_branch);
    play(&ctx, &plain_branch).await;
    assert_eq!((handed(&p).len(), all(&p, "note.escalate").len()), (1, 1));
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}
