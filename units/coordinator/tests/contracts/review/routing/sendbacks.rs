//! Failed work goes back to the seat that wrote it, once for each visit.
use super::report::full::{exhaust, fill_pin_account};
use super::*;

const OPUS: &str = "claude-opus-5-5";

pub(super) fn refused(seq: u64, kind: &str, failure: &str) -> Message {
    let mut m = event("lander/evt.lander.refused.v1.examples/ok/unresolved", seq);
    let a = m.env.about.as_mut().unwrap();
    a.repo = Some("demo".into());
    a.pr = Some(40);
    a.head = Some(HEAD.into());
    m.body["kind"] = json!(kind);
    m.body["failure"] = json!(failure);
    m.body["line"] = json!(format!("demo#40: linux-x86_64 step test failed {kind}"));
    m.body["main"] = json!(MAIN);
    m
}

fn author() -> Seat {
    serde_json::from_value(writer(3).body["seat"].clone()).unwrap()
}

/// The one send-back, with its decision and note tied to each other.
fn sent_back(p: &Player, order: [&str; 2]) -> (Message, Message) {
    let (mut said, mut notes) = (decisions(p, "sendback"), all(p, "note.sendback"));
    assert_eq!((said.len(), notes.len()), (1, 1));
    let (decision, note) = (said.remove(0), notes.remove(0));
    let about = note.env.about.as_ref().unwrap();
    assert_eq!(about.step.as_ref(), Some(&decision.env.id));
    for about in [about, decision.env.about.as_ref().unwrap()] {
        assert_eq!((about.issue, about.pr), (Some(12), Some(40)));
        assert_eq!(about.head.as_deref(), Some(HEAD));
    }
    let calls = p.hub.sent_calls();
    let at = order.map(|kind| {
        let id = if kind == "note" {
            &note.env.id
        } else {
            &decision.env.id
        };
        let at: Vec<_> = (0..calls.len()).filter(|&i| calls[i].1 == *id).collect();
        assert_eq!(at.len(), 1, "{kind} sent more than once");
        at[0]
    });
    assert!(at[0] < at[1], "{order:?}");
    (decision, note)
}

fn text(note: &Message) -> &str {
    note.body["text"].as_str().unwrap()
}

#[tokio::test]
async fn findings_go_to_the_bound_implementor_and_stop_further_reviews() {
    let (mut p, unit, ctx, m) = setup_route(19, true, true).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    let mut finding = receipt(&asks(&p)[0], 10, NEON, "findings");
    finding.body["evidence"] = json!("P1 `src/a.rs:3` wrong\ntoken=sekrit-0123456789abcdef");
    inject(&p, &mut finding);
    play(&ctx, &finding).await;
    play(&ctx, &finding).await;
    play(&ctx, &arch(finding.place.seq + 1, HEAD)).await;
    play(&ctx, &changed(finding.place.seq + 2)).await;
    let (decision, note) = sent_back(&p, ["note", "decision"]);
    assert_eq!(note.env.recipient(), Some(author()));
    assert_eq!(decision.body["rule"], "receipt-findings");
    assert_eq!(decision.body["worker"], json!(author()));
    assert_eq!(decision.body["note"]["seq"], note.place.seq);
    assert_eq!(decision.body["note"]["id"], json!(note.env.id));
    assert!(decision.body.get("binding").is_none());
    assert!(text(&note).contains("\n> P1 `src/a.rs:3` wrong\n> "));
    assert!(!text(&note).contains("sekrit"));
    assert!(note.body.get("conflict").is_none());
    // The bound author keeps its slot and no final review is asked for.
    assert_eq!(all(&p, "req.bridge.bind").len(), 1);
    assert_eq!(asks(&p).len(), 1);
    assert_eq!(decisions(&p, "review").len(), 1);
    assert!(decisions(&p, "escalate").is_empty());
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_failed_gate_or_a_conflict_goes_back_after_a_clean_review() {
    for (kind, failure, rule) in [
        ("BLOCKED", "checks_failed", "gate-failed"),
        ("BLOCKED", "build_failed", "gate-failed"),
        ("CONFLICT", "blocked", "merge-conflict"),
    ] {
        let (mut p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        play(&ctx, &receipt(&asks(&p)[0], 10, NEON, "clean")).await;
        let failed = refused(11, kind, failure);
        play(&ctx, &failed).await;
        play(&ctx, &failed).await;
        // Later evidence for the same head adds no second note.
        play(&ctx, &refused(12, "CONFLICT", "blocked")).await;
        play(&ctx, &receipt(&asks(&p)[1], 13, CARBON, "findings")).await;
        let (decision, note) = sent_back(&p, ["note", "decision"]);
        assert_eq!(decision.body["rule"], rule, "{kind} {failure}");
        assert_eq!(note.env.recipient(), Some(author()));
        assert!(text(&note).contains("> demo#40: linux-x86_64 step test failed"));
        assert!(text(&note).contains(MAIN));
        let base = (kind == "CONFLICT").then(|| json!({"base":MAIN}));
        assert_eq!(note.body.get("conflict"), base.as_ref(), "{kind}");
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// The builder refused the build of the Ready, and the worker is idle.
#[tokio::test]
async fn the_operator_gives_the_author_one_more_turn_when_the_send_back_is_over() {
    use crate::step::{assign, over, refusal, request, set_aside, take};
    let (mut p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    play(&ctx, &receipt(&asks(&p)[0], 10, NEON, "clean")).await;
    play(&ctx, &refused(11, "BLOCKED", "build_failed")).await;
    let (_, back) = sent_back(&p, ["note", "decision"]);
    let binds = all(&p, "req.bridge.bind").len();
    let key = format!("doc.bridge.seat.{}", author().key().unwrap());
    let bound = ctx.hub.doc_get(&key).await.unwrap().unwrap();

    let mut ask = request("ov-1", 12, assign());
    ask.body["item"]["repo"] = json!("demo");
    let why = refusal(take(&ctx, &ask).await);
    assert!(why.contains(&back.env.id), "{why}");
    assert!(all(&p, "note.assign").is_empty());
    over(&p, &back).await;
    ask.env.id = "ov-2".into();
    set_aside(take(&ctx, &ask).await);

    let notes = all(&p, "note.assign");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].env.recipient(), Some(author()));
    let decision = decisions(&p, "assign").pop().unwrap();
    assert_eq!(decision.body["worker"], json!(author()));
    assert_eq!(all(&p, "req.bridge.bind").len(), binds);
    let now = ctx.hub.doc_get(&key).await.unwrap().unwrap();
    assert_eq!((now.revision, now.value), (bound.revision, bound.value));
    // The PR keeps its place at this head: nothing is asked for again.
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// A change that went back for a conflict, with that note, and the operator's `assign` for
/// it. With `account` that names claude-b, which the mix then offers.
async fn conflicting(account: bool) -> (Player, UnitToml, Ctx, Answering, Message, Message) {
    use crate::step::{assign, request};
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    play(&ctx, &receipt(&asks(&p)[0], 10, NEON, "clean")).await;
    play(&ctx, &refused(11, "CONFLICT", "blocked")).await;
    let (_, back) = sent_back(&p, ["note", "decision"]);
    let mut value = assign();
    if account {
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["mix"].as_array_mut().unwrap().push(json!({"role":"impl",
                "class":"complex","models":[{"model":OPUS,"accounts":["claude-b"]}]}));
        })
        .await;
        value["account"] = json!("claude-b");
    }
    let mut ask = request("ov-1", 12, value);
    ask.body["item"]["repo"] = json!("demo");
    (p, unit, ctx, answering, back, ask)
}

/// Its worker is idle after the send-back, and `main` may have moved on. One that is
/// bound again has this as its first note.
#[tokio::test]
async fn the_operators_assign_names_the_main_that_the_head_conflicts_with() {
    use crate::step::{over, set_aside, take};
    for (account, moved) in [(false, false), (false, true), (true, false)] {
        let (mut p, unit, ctx, answering, back, ask) = conflicting(account).await;
        over(&p, &back).await;
        if moved {
            play(&ctx, &status(12, NEXT)).await;
        }
        set_aside(take(&ctx, &ask).await);
        set_aside(take(&ctx, &ask).await);

        assert!(all(&p, "note.assign").is_empty());
        let notes = all(&p, "note.sendback");
        assert_eq!(notes.len(), 2, "{account} {moved}");
        let note = &notes[1];
        assert_eq!(note.env.recipient(), Some(author()));
        assert_eq!(note.body["conflict"], json!({"base":MAIN}));
        assert!(text(note).contains("by the operator's word"));
        let about = note.env.about.as_ref().unwrap();
        assert_eq!((about.pr, about.head.as_deref()), (Some(40), Some(HEAD)));
        let decision = decisions(&p, "assign").pop().unwrap();
        assert_eq!(about.step.as_ref(), Some(&decision.env.id));
        assert_eq!(decision.body["rule"], "override");
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// The note that waits goes with the worker, and no send-back goes out beside it.
#[tokio::test]
async fn a_conflict_that_an_assign_does_not_send_is_in_its_decision() {
    use crate::step::{set_aside, take};
    let (mut p, unit, ctx, answering, back, ask) = conflicting(true).await;
    set_aside(take(&ctx, &ask).await);
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert!(all(&p, "note.assign").is_empty());
    let decision = decisions(&p, "assign").pop().unwrap();
    let why = decision.body["reason"].as_str().unwrap();
    assert!(why.contains(&back.env.id), "{why}");
    let conflict = format!("the merge conflict of {HEAD} with {MAIN}");
    assert!(why.contains(&conflict), "{why}");
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_wait_a_hold_a_moved_main_or_another_visit_is_no_send_back() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    let mut seq = 20;
    let mut next = |kind: &str, failure: &str| {
        seq += 1;
        refused(seq, kind, failure)
    };
    let mut cases = vec![
        next("WAIT", "checks_failed"),
        next("HOLD", "blocked"),
        next("BEHIND", "blocked"),
        next("BLOCKED", "build_not_run"),
        next("BLOCKED", "stacked"),
        next("BLOCKED", "blocked"),
        next("BLOCKED", "review"),
        next("BLOCKED", "findings"),
        next("BLOCKED", "unresolved"),
    ];
    let mut retried = next("BLOCKED", "checks_failed");
    retried.body["retry"] = json!(true);
    let mut other = next("CONFLICT", "blocked");
    other.env.about.as_mut().unwrap().head = Some(NEXT.into());
    let mut unknown = next("CONFLICT", "blocked");
    unknown.env.about.as_mut().unwrap().pr = Some(41);
    cases.extend([retried, other, unknown, status(40, NEXT)]);
    for m in &cases {
        play(&ctx, m).await;
    }
    let mut forged = refused(50, "CONFLICT", "blocked");
    forged.env.sender = "bridge.host-a".into();
    let mut elsewhere = refused(51, "CONFLICT", "blocked");
    elsewhere.env.about.as_mut().unwrap().issue = Some(13);
    for m in [forged, elsewhere] {
        assert!(matches!(
            service().handle(&ctx, &m).await,
            Handled::Refused(_)
        ));
    }
    assert!(decisions(&p, "sendback").is_empty());
    assert!(all(&p, "note.sendback").is_empty());
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn unrequested_stale_or_contradictory_findings_are_no_send_back() {
    for case in ["unrequested", "head", "contradictory"] {
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        let note = asks(&p)[0].clone();
        let mut answers = vec![receipt(&note, 10, NEON, "findings")];
        match case {
            "unrequested" => answers[0].body["receipt_checkout"]["request"] = json!(9999),
            "head" => {
                answers[0].body["head"] = json!(NEXT);
                answers[0].env.about.as_mut().unwrap().head = Some(NEXT.into());
            }
            // Slice 3 raises two answers to one request to the controller.
            _ => answers.insert(0, receipt(&note, 9, NEON, "clean")),
        }
        for m in &answers {
            service().handle(&ctx, m).await;
        }
        play(&ctx, &changed(11)).await;
        assert!(decisions(&p, "sendback").is_empty(), "{case}");
        assert!(all(&p, "note.sendback").is_empty(), "{case}");
        // A failed gate needs no review to stand on.
        play(&ctx, &refused(12, "BLOCKED", "build_failed")).await;
        let (decision, note) = sent_back(&p, ["note", "decision"]);
        assert_eq!(decision.body["rule"], "gate-failed", "{case}");
        assert!(!text(&note).contains("Findings from"), "{case}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_control_seat_gets_the_findings_on_its_own_topic() {
    for configured in [true, false] {
        let topic = json!({"kind":"topic","name":"designer","repo":"demo","issue":12});
        let (mut p, unit, ctx, _) = setup_candidate(19, true, false, Some(MAIN), None).await;
        let answering = p.answer_requests(&unit).await;
        let mut w = writer(7);
        w.body["family"] = json!("gpt");
        w.body["seat"] = topic.clone();
        w.body["role"] = json!("designer");
        play(&ctx, &w).await;
        if configured {
            revise(&p, "rules", "doc.rules.rules", |r| {
                r["seat"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name":"designer",
                    "role":"designer","account":"codex-b","model":"gpt-6.2-sol"}));
            })
            .await;
        }
        play(&ctx, &ready(8, HEAD, Some(40))).await;
        play(&ctx, &receipt(&asks(&p)[0], 10, NEON, "findings")).await;
        play(&ctx, &changed(11)).await;
        // One bind, for the reviewer. Nobody starts on a control seat's topic.
        assert_eq!(all(&p, "req.bridge.bind").len(), 1);
        if configured {
            let (decision, note) = sent_back(&p, ["note", "decision"]);
            assert_eq!(json!(note.env.recipient()), topic);
            assert_eq!(decision.body["to"], "designer");
            assert!(decision.body.get("worker").is_none());
        } else {
            assert!(all(&p, "note.sendback").is_empty());
            let said = decisions(&p, "escalate");
            assert_eq!(said.len(), 1);
            assert!(said[0].body["reason"].to_string().contains("designer"));
        }
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// The topic's turn shows whose task it is (#4571).
#[tokio::test]
async fn a_control_seats_own_task_counts_with_its_reviewer_and_gets_no_implementor() {
    use crate::room::assigned;
    let (p, unit, ctx, _) = setup_candidate(19, true, false, Some(MAIN), None).await;
    let answering = p.answer_requests(&unit).await;
    counts(&p, 1).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        let seats = r["seat"].as_array_mut().unwrap();
        seats.push(json!({"name":"designer","role":"designer",
            "account":"codex-b","model":"gpt-6.2-sol"}));
    })
    .await;
    let mut w = writer(7);
    w.body["family"] = json!("gpt");
    w.body["seat"] = json!({"kind":"topic","name":"designer","repo":"demo","issue":12});
    w.body["role"] = json!("designer");
    play(&ctx, &w).await;
    // It has no worker yet, so it takes no place.
    play(&ctx, &queued(&p, 8, 66).await).await;
    assert_eq!(assigned(&p), [66]);
    // Its review does not wait for one.
    play(&ctx, &ready(9, HEAD, Some(40))).await;
    let said = decisions(&p, "escalate");
    let said: Vec<_> = said.iter().map(|m| &m.body["reason"]).collect();
    assert_eq!(asks(&p).len(), 1, "{said:?}");
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(2);
    })
    .await;
    play(&ctx, &queued(&p, 10, 77).await).await;
    assert_eq!(assigned(&p), [66]);
    let counted = || {
        let parks = decisions(&p, "park");
        let why = parks.last().unwrap().body["reason"].as_str().unwrap();
        assert!(
            why.contains("tasks in hand: 2 of 2 (demo#12, demo#66)"),
            "{why}"
        );
    };
    let refused = async |id: &str| {
        let assign = super::ask_again::step(id, |b| {
            b["item"] = json!({"repo":"demo","issue":12});
            b["value"] = json!({"step":"assign"});
        });
        let outcome = super::ask_again::take(&service(), &ctx, &assign).await;
        let why = crate::step::refusal(outcome);
        assert!(why.contains("control seat designer works"), "{why}");
    };
    counted();
    refused("ov-1").await;

    // The task goes on without its pull request, and its reviewer stays bound.
    let binds = all(&p, "req.bridge.bind");
    let bound = binds.iter().find(|b| b.body["worker"]["issue"] == 12);
    bridge_wrote(&p, bound.unwrap()).await;
    let mut close = pr(11, "opened", HEAD, None);
    close.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-20T09:00:00Z"});
    play(&ctx, &close).await;
    play(&ctx, &queued(&p, 12, 88).await).await;
    assert_eq!(assigned(&p), [66]);
    counted();
    refused("ov-2").await;
    let mut binds = all(&p, "req.bridge.bind");
    binds.retain(|b| b.body["worker"]["issue"] == 12);
    assert_eq!(binds.len(), 1);
    assert!(answering.findings().is_empty());
}

/// Lose the write of a note of this kind, or only its acknowledgement.
pub(super) struct Lost {
    pub kind: &'static str,
    pub written: bool,
}
#[async_trait::async_trait]
impl Notes for Lost {
    async fn send(&self, hub: &dyn Hub, seat: &Seat, note: Draft) -> anyhow::Result<u64> {
        let lost = note.kind == self.kind;
        if lost && !self.written {
            return Err(hgl_ai_kit::HubError::Unreachable {
                url: "memory".into(),
                reason: "inbox unavailable".into(),
            }
            .into());
        }
        let seq = Inbox.send(hub, seat, note).await?;
        if lost {
            return Err(hgl_ai_kit::HubError::Unreachable {
                url: "memory".into(),
                reason: "lost acknowledgement".into(),
            }
            .into());
        }
        Ok(seq)
    }
}

/// Play the event over a hub or inbox that goes away at one write.
pub(super) async fn stopped(p: &Player, ctx: &Ctx, m: &Message, point: &str, after: usize) {
    stopped_by(service(), p, ctx, m, point, after).await;
}

async fn stopped_by(
    mut d: Dispatch,
    p: &Player,
    ctx: &Ctx,
    m: &Message,
    point: &str,
    after: usize,
) {
    // The hub in memory has no cut for a note.
    let lost = match point {
        "inbox" => Some(("note.sendback", false)),
        "inbox-ack" => Some(("note.sendback", true)),
        "review-inbox" => Some(("note.review", false)),
        "review-inbox-ack" => Some(("note.review", true)),
        "assign-inbox" => Some(("note.assign", false)),
        "assign-inbox-ack" => Some(("note.assign", true)),
        _ => None,
    };
    match lost {
        Some((kind, written)) => d.notes = Arc::new(Lost { kind, written }),
        None => p.hub.cut(point, after),
    }
    let outcome = d.handle(ctx, m).await;
    assert!(
        matches!(outcome, Handled::Stuck(_)),
        "{point} {after}: {outcome:?}"
    );
}

async fn push(ctx: &Ctx, seq: u64, head: &str) {
    let mut push = pr(seq, "synchronized-with-files", head, Some(12));
    push.body["whole"] = json!(true);
    push.body["push"] = json!(seq);
    play(ctx, &push).await;
    play(ctx, &pr(seq + 1, "read", head, Some(12))).await;
    play(ctx, &pr(seq + 2, "unlabelled", head, None)).await;
}

#[tokio::test]
async fn restart_after_each_write_sends_the_findings_back_once() {
    for (point, after) in [
        (POOL, 0),
        (POOL, 1),
        (POOL, 2),
        ("inbox", 0),
        ("inbox-ack", 0),
        ("evt.coordinator.decision", 0),
    ] {
        for moved in [false, true] {
            let (p, unit, ctx, m) = setup_route(19, true, false).await;
            let answering = p.answer_requests(&unit).await;
            play(&ctx, &m).await;
            let finding = receipt(&asks(&p)[0], 10, NEON, "findings");
            stopped(&p, &ctx, &finding, point, after).await;
            let told = all(&p, "note.sendback").len();
            if moved {
                // The author pushed before the finding came back again.
                push(&ctx, 12, NEXT).await;
            }
            play(&ctx, &finding).await;
            play(&ctx, &changed(15)).await;
            if moved && told == 0 {
                // Nobody has to correct a head that has gone.
                assert!(all(&p, "note.sendback").is_empty(), "{point} {after}");
                assert!(decisions(&p, "sendback").is_empty(), "{point} {after}");
            } else {
                sent_back(&p, ["note", "decision"]);
            }
            assert!(answering.findings().is_empty());
        }
    }
}

#[tokio::test]
async fn a_failure_counts_before_its_ready_but_not_when_its_head_returns() {
    let (p, unit, ctx, _) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    let failed = refused(7, "BLOCKED", "checks_failed");
    play(&ctx, &failed).await;
    assert!(decisions(&p, "sendback").is_empty());
    play(&ctx, &ready(8, HEAD, Some(40))).await;
    sent_back(&p, ["note", "decision"]);
    assert!(asks(&p).is_empty());
    push(&ctx, 10, NEXT).await;
    push(&ctx, 13, HEAD).await;
    play(&ctx, &failed).await;
    play(&ctx, &ready(16, HEAD, Some(40))).await;
    // The same head is a new candidate now. It gets its own review.
    sent_back(&p, ["note", "decision"]);
    assert_eq!(asks(&p).len(), 1);
    let mut again = refused(17, "BLOCKED", "checks_failed");
    again.body["request"] = json!("req-second-visit");
    play(&ctx, &again).await;
    assert_eq!(all(&p, "note.sendback").len(), 2);
    assert_eq!(decisions(&p, "sendback").len(), 2);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_later_ready_at_a_sent_back_head_records_its_wait_once() {
    for point in ["", "evt.coordinator.decision", POOL] {
        let (mut p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        play(&ctx, &receipt(&asks(&p)[0], 10, NEON, "clean")).await;
        play(&ctx, &refused(11, "CONFLICT", "blocked")).await;
        let waits = |p: &Player| {
            let mut said = decisions(p, "park");
            said.retain(|m| m.body["reason"].to_string().contains("sent back by"));
            said
        };
        // A replay of the Ready it was reviewed for says nothing.
        play(&ctx, &m).await;
        assert!(waits(&p).is_empty());
        let again = ready(12, HEAD, Some(40));
        if !point.is_empty() {
            // The candidate's own decision and save go first.
            stopped(&p, &ctx, &again, point, 1).await;
        }
        play(&ctx, &again).await;
        play(&ctx, &again).await;
        play(&ctx, &changed(13)).await;
        let said = waits(&p);
        assert_eq!(said.len(), 1, "{point}");
        assert_eq!(said[0].body["trigger"], 12);
        assert_eq!(said[0].body["state"], "not-acted");
        let (decision, _) = sent_back(&p, ["note", "decision"]);
        assert!(
            said[0].body["reason"]
                .to_string()
                .contains(&decision.env.id)
        );
        assert_eq!(asks(&p).len(), 2);
        play(&ctx, &ready(14, HEAD, Some(40))).await;
        assert_eq!(waits(&p).len(), 2, "{point}");
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// The turn in which the pin worker pushed HEAD.
fn pinned(seq: u64) -> Message {
    let mut w = writer(seq);
    for field in ["model", "account", "runtime"] {
        w.body.as_object_mut().unwrap().remove(field);
    }
    w.body["family"] = Value::Null;
    w.body["seat"]["role"] = json!("pin");
    w.body["role"] = json!("pin-updater");
    w
}

/// A pin update at HEAD that failed its gate, and its Ready.
pub(super) async fn pin_update(n: u64) -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, m) = pin_ready(n).await;
    play(&ctx, &refused(8, "BLOCKED", "checks_failed")).await;
    (p, unit, ctx, m)
}

/// A pin update at HEAD, ready, with room for `n` tasks in hand.
pub(super) async fn pin_ready(n: u64) -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, _) = setup_candidate(19, true, false, Some(MAIN), None).await;
    pin_worker(&p, &ctx, n).await;
    (p, unit, ctx, pin_updater_ready(9, HEAD, Some(40)))
}

/// The same with no Ready yet, where the forge never states the comparison.
pub(super) async fn unconfirmed_pin(n: u64) -> (Player, UnitToml, Ctx) {
    let (p, unit, ctx) = setup_unopened(19, true, Some(MAIN), None).await;
    pushed(&ctx).await;
    pin_worker(&p, &ctx, n).await;
    (p, unit, ctx)
}

/// A push to HEAD with no comparison.
async fn pushed(ctx: &Ctx) {
    let mut push = pr(5, "synchronized", HEAD, Some(12));
    push.body["push"] = json!(5);
    // The forge has not checked the new head yet, so this counts for nothing.
    push.body["mergeable"] = json!(false);
    play(ctx, &push).await;
    play(ctx, &pr(6, "read", HEAD, Some(12))).await;
}

/// The pin worker that wrote HEAD, and rules that offer an implementor.
async fn bind_pin(p: &Player, n: u64) {
    let pin = json!({"kind":"worker","role":"pin","repo":"demo","issue":12});
    p.connect("bridge.host-a")
        .doc_create(
            PIN,
            json!({"seat":pin,"repo":"demo","issue":12,"bindings":[{"number":1,"host":"host-a"}]}),
        )
        .await
        .unwrap();
    revise(p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(n);
        r["accounts"]["claude-a"]["models"][OPUS]["workers"] = json!(4);
        // The pin update's own PR fills the repository.
        r["fleet"]["open_prs"]["demo"] = json!(1);
        r["mix"].as_array_mut().unwrap().push(json!(
            {"role":"impl","class":"complex","models":[{"model":OPUS,"accounts":["claude-a"]}]}));
    })
    .await;
}

pub(super) async fn pin_worker(p: &Player, ctx: &Ctx, n: u64) {
    bind_pin(p, n).await;
    let open = json!({"repo":"demo","number":40,"head":HEAD,"task":{"repo":"demo","issue":12}});
    p.connect("state")
        .doc_create("doc.state.pr.demo.40", open)
        .await
        .unwrap();
    play(ctx, &pinned(7)).await;
}

const PIN: &str = "doc.bridge.seat.worker.pin.demo.12";

fn refused_pin(end: &Message) -> Message {
    let mut m = event("roles/evt.roles.blocked.v1.examples/ok/blocked", 0);
    let head = end.body["end_head"].as_str().unwrap();
    m.env.id = format!("blocked-{}", end.env.id);
    m.env.time = end.env.time;
    m.env.seat = None;
    m.env.seat_parts = Some(serde_json::from_value(end.body["seat"].clone()).unwrap());
    m.env.role = Some("pin-updater".into());
    m.env.about.as_mut().unwrap().head = Some(head.into());
    m.body["text"] = json!(format!(
        "[pin-updater] Pins pushed at {head} on update-pins and Ready blocked. Assign an implementor to inspect the merge and submit Ready with an explanation if the deletion is intended. Ready refused: src/lib.rs lost 50 lines from main in {head}. If intended, include `Intentional merge deletion {head} src/lib.rs: REASON` in the Ready body."
    ));
    m
}

async fn pin_end(p: &Player, end: &Message) {
    revise(p, "bridge.host-a", PIN, |doc| {
        doc.as_object_mut().unwrap().remove("turn");
        if doc["turns"].is_null() {
            doc["turns"] = json!([]);
        }
        let mut row = json!({"id":end.env.id,"body":end.body});
        if end.body["forge_has"] == false {
            row["owed"] = json!({"host":end.body["host"], "committed":end.body["end_head"]});
        }
        doc["turns"].as_array_mut().unwrap().push(row);
    })
    .await;
}

fn parked_pin(p: &Player) {
    assert!(all(p, "req.bridge.bind").is_empty());
    let parked: Vec<_> = decisions(p, "park")
        .into_iter()
        .filter(|m| m.body["rule"] == "pin-ready-blocked")
        .collect();
    assert_eq!(parked.len(), 1);
    assert_eq!(parked[0].body["for"], "room");
}

async fn offer_pin_room(p: &Player, ctx: &Ctx) {
    revise(p, "rules", "doc.rules.rules", |r| {
        r["accounts"]["claude-a"]["workers"] = json!(4);
    })
    .await;
    let mut room = changed(0);
    room.env.id = "room-for-pin".into();
    inject(p, &mut room);
    play(ctx, &room).await;
}

fn later_pin(push: bool) -> Message {
    let mut later = pinned(0);
    later.env.id = "later-pin".into();
    later.env.time = hgl_ai_kit::clock::parse_stamp("20261219T090100Z").unwrap();
    later.body["id"] = json!("20261219T090000Z-host-a-pin-demo-12-1-2");
    later.body["started_at"] = json!("20261219T090000Z");
    later.body["ended_at"] = json!("20261219T090100Z");
    later.body["duration_ms"] = json!(60000);
    if push {
        later.body["start_head"] = json!(HEAD);
        later.body["end_head"] = json!(NEXT);
    } else {
        later.body["can_write"] = json!(false);
        for key in ["start_head", "end_head", "forge_has"] {
            later.body.as_object_mut().unwrap().remove(key);
        }
    }
    later
}

async fn later_pin_turn(p: &Player, ctx: &Ctx, mut later: Message) {
    pin_end(p, &later).await;
    inject(p, &mut later);
    play(ctx, &later).await;
}

async fn park_blocked_pin(p: &Player, ctx: &Ctx) {
    bind_pin(p, 1).await;
    fill_pin_account(p).await;
    upgrade(p, 20);
    let mut end = pinned(0);
    end.body["outcome"] = json!("blocked");
    let mut blocked = refused_pin(&end);
    inject(p, &mut blocked);
    inject(p, &mut end);
    pin_end(p, &end).await;
    play(ctx, &end).await;
    play(ctx, &blocked).await;
    parked_pin(p);
}

#[tokio::test]
async fn room_during_a_pin_writer_waits_for_its_head_before_the_first_note() {
    for head in [HEAD, NEXT] {
        let (mut p, unit, ctx) = setup_unopened(19, true, None, None).await;
        let answering = p.answer_requests(&unit).await;
        park_blocked_pin(&p, &ctx).await;
        let mut later = later_pin(true);
        later.body["end_head"] = json!(head);
        revise(&p, "bridge.host-a", PIN, |doc| {
            doc["turn"] = json!({"id":later.body["id"], "binding":1,
                "started_at":later.body["started_at"], "prepared":{"writes":true},
                "start":{"can_write":true,"start_head":HEAD}});
        })
        .await;
        if head == NEXT {
            later.body["outcome"] = json!("blocked");
            let mut blocked = refused_pin(&later);
            inject(&p, &mut blocked);
            play(&ctx, &blocked).await;
        }
        offer_pin_room(&p, &ctx).await;
        parked_pin(&p);
        assert!(all(&p, "note.sendback").is_empty());
        later_pin_turn(&p, &ctx, later).await;
        let notes = all(&p, "note.sendback");
        assert_eq!(notes.len(), 1);
        assert_eq!(
            notes[0].env.about.as_ref().unwrap().head.as_deref(),
            Some(head)
        );
        assert!(text(&notes[0]).contains(&format!("Pins pushed at {head} on update-pins")));
        assert_eq!(all(&p, "req.bridge.bind").len(), 1);
        assert!(decisions(&p, "escalate").is_empty());
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// A pin whose push was refused under these rules, where one task may start. Its
/// decision gives this reason.
async fn waiting_pin(
    labelled: bool,
    edit: impl FnOnce(&mut Value),
    reason: &str,
) -> (Player, UnitToml, Ctx) {
    let (p, unit, ctx) = setup_unopened(19, true, None, None).await;
    bind_pin(&p, 1).await;
    revise(&p, "rules", "doc.rules.rules", edit).await;
    if !labelled {
        class_label(&p, &ctx, 2, false).await;
    }
    upgrade(&p, 20);
    let mut end = pinned(0);
    end.body["outcome"] = json!("blocked");
    let mut blocked = refused_pin(&end);
    inject(&p, &mut blocked);
    inject(&p, &mut end);
    pin_end(&p, &end).await;
    play(&ctx, &end).await;
    play(&ctx, &blocked).await;
    let parked: Vec<_> = decisions(&p, "park")
        .into_iter()
        .filter(|m| m.body["rule"] == "pin-ready-blocked")
        .collect();
    assert_eq!(parked.len(), 1);
    assert!(parked[0].body["reason"].to_string().contains(reason));
    assert!(inputs(&ctx).await.is_empty());
    (p, unit, ctx)
}

/// The task has its labels, with that of its class or without.
async fn class_label(p: &Player, ctx: &Ctx, seq: u64, has: bool) {
    let mut m = event("forge/evt.forge.issue.v1.examples/ok/labelled", seq);
    m.env.id = format!("class-{has}");
    m.env.about.as_mut().unwrap().repo = Some("demo".into());
    m.body["number"] = json!(12);
    if !has {
        m.body["names"].as_array_mut().unwrap().remove(0);
        m.body["labels"].as_array_mut().unwrap().remove(0);
    }
    if seq == 0 {
        inject(p, &mut m);
    }
    fold(p, &m).await;
    play(ctx, &m).await;
}

fn paused(r: &mut Value) {
    r["tasks_in_hand"] = json!(0);
}

fn no_mix(r: &mut Value) {
    let mix = r["mix"].as_array_mut().unwrap();
    mix.retain(|row| row["role"] != "impl");
}

/// How many tasks a change of this rule routes.
async fn routed(p: &Player, ctx: &Ctx, n: u64, key: &str) -> usize {
    let mut m = changed(0);
    m.env.id = format!("rule-{n}");
    m.body["keys"] = json!([key]);
    inject(p, &mut m);
    let d = service();
    assert_eq!(d.handle(ctx, &m).await, Handled::Done);
    d.kept.take_judged().routed
}

/// The row of the pin as an earlier version saved it.
async fn saved_before(p: &Player) {
    fn strip(v: &mut Value) -> usize {
        match v {
            Value::Object(all) => {
                let own = usize::from(all.remove("rule_frees").is_some());
                own + all.values_mut().map(strip).sum::<usize>()
            }
            Value::Array(all) => all.iter_mut().map(strip).sum(),
            _ => 0,
        }
    }
    let hub = p.connect("coordinator");
    let mut found = 0;
    for key in hub.doc_keys("doc.coordinator.").await.unwrap() {
        let mut doc = hub.doc_get(&key).await.unwrap().unwrap();
        let n = strip(&mut doc.value);
        if n > 0 {
            hub.doc_update(&key, doc.value, doc.revision).await.unwrap();
        }
        found += n;
    }
    assert!(found > 0);
}

/// Dispatch was paused when the push was refused, and one task may start now.
async fn resumed_pin() -> (Player, UnitToml, Ctx) {
    let (p, unit, ctx) = waiting_pin(true, paused, "paused").await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(1);
    })
    .await;
    (p, unit, ctx)
}

/// This event starts the implementor of the parked pin, and its copy starts none.
async fn starts_pin_once(p: &mut Player, unit: &UnitToml, ctx: &Ctx, m: &Message) {
    let answering = p.answer_requests(unit).await;
    play(ctx, m).await;
    play(ctx, m).await;
    assert_eq!(all(p, "req.bridge.bind").len(), 1);
    let notes = all(p, "note.sendback");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].env.recipient(), Some(author()));
    assert!(text(&notes[0]).contains(&format!("Pins pushed at {HEAD} on update-pins")));
    assert!(decisions(p, "escalate").is_empty());
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_pin_parked_by_a_pause_starts_when_the_limit_rises() {
    let (mut p, unit, ctx) = resumed_pin().await;
    let mut raised = changed(0);
    raised.env.id = "raised".into();
    raised.body["keys"] = json!(["tasks_in_hand"]);
    inject(&p, &mut raised);
    starts_pin_once(&mut p, &unit, &ctx, &raised).await;
}

/// No place gives a pin its labels. The event of the labels takes it up.
#[tokio::test]
async fn a_pin_parked_for_its_labels_is_not_routed_for_a_place() {
    let (mut p, unit, ctx) = waiting_pin(false, paused, "waits for task labels").await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(1);
    })
    .await;
    assert_eq!(routed(&p, &ctx, 0, "tasks_in_hand").await, 0);
    assert_eq!(routed(&p, &ctx, 1, "dispatch_hold.1").await, 0);
    assert_eq!(routed(&p, &ctx, 2, "review").await, 1);
    let answering = p.answer_requests(&unit).await;
    assert!(all(&p, "req.bridge.bind").is_empty());
    class_label(&p, &ctx, 0, true).await;
    assert_eq!(all(&p, "req.bridge.bind").len(), 1);
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// Nor a model in the mix, whether or not dispatch is paused too. The rule that gives
/// one takes the pin up.
#[tokio::test]
async fn a_pin_that_no_mix_gives_a_worker_is_not_routed_for_a_place() {
    for pause in [false, true] {
        let reason = if pause { "paused" } else { "no mix" };
        let edit = |r: &mut Value| {
            no_mix(r);
            if pause {
                paused(r);
            }
        };
        let (mut p, unit, ctx) = waiting_pin(true, edit, reason).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["tasks_in_hand"] = json!(1);
        })
        .await;
        for (n, key) in [(0, "tasks_in_hand"), (1, "fleet.open_prs.demo")] {
            assert_eq!(routed(&p, &ctx, n, key).await, 0, "{pause} {key}");
        }
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["mix"].as_array_mut().unwrap().push(json!(
                {"role":"impl","class":"complex","models":[{"model":OPUS,"accounts":["claude-a"]}]}));
        })
        .await;
        let mut given = changed(0);
        given.env.id = "given".into();
        given.body["keys"] = json!(["mix"]);
        inject(&p, &mut given);
        starts_pin_once(&mut p, &unit, &ctx, &given).await;
    }
}

/// What holds a parked pin can change with no other decision: the mix loses its model
/// while dispatch is paused.
#[tokio::test]
async fn a_parked_pin_goes_by_what_holds_it_now() {
    let (p, _, ctx) = waiting_pin(true, paused, "paused").await;
    revise(&p, "rules", "doc.rules.rules", no_mix).await;
    assert_eq!(routed(&p, &ctx, 0, "mix").await, 1);
    assert_eq!(routed(&p, &ctx, 1, "tasks_in_hand").await, 0);
    assert_eq!(decisions(&p, "park").len(), 1);
}

/// How many tasks the end of another task routes, without that one.
async fn end_routes(p: &Player, ctx: &Ctx) -> usize {
    let mut end = closing::issue_of(0, 78, "issue-closed");
    end.env.id = "other-end".into();
    inject(p, &mut end);
    let d = service();
    assert_eq!(d.handle(ctx, &end).await, Handled::Done);
    d.kept.take_judged().routed - 1
}

/// The end of a task gives a place. It ends no pause and gives no allowance, so it
/// looks at a pin only where that waits for a place.
#[tokio::test]
async fn an_end_looks_at_a_parked_pin_only_where_it_waits_for_a_place() {
    let (p, _, ctx) = setup_unopened(19, true, None, None).await;
    park_blocked_pin(&p, &ctx).await;
    assert_eq!(end_routes(&p, &ctx).await, 1);

    let (p, _, ctx) = waiting_pin(true, paused, "paused").await;
    assert_eq!(end_routes(&p, &ctx).await, 0);

    let (p, _, ctx) = waiting_pin(true, paused, "paused").await;
    exhaust(&p, &ctx, "claude-a", "all", 1).await;
    assert_eq!(routed(&p, &ctx, 0, "review").await, 1);
    assert_eq!(end_routes(&p, &ctx).await, 0);
}

/// A pause can hide that the account is spent. Once it ends the pin waits for the
/// allowance, by a decision that says so, and no rule about places alone looks at it.
#[tokio::test]
async fn a_paused_pin_with_a_spent_account_waits_for_the_allowance_after_the_pause() {
    let (mut p, unit, ctx) = waiting_pin(true, paused, "paused").await;
    exhaust(&p, &ctx, "claude-a", "all", 1).await;
    assert_eq!(routed(&p, &ctx, 0, "review").await, 1);
    assert_eq!(decisions(&p, "park").len(), 1);
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(1);
    })
    .await;
    assert_eq!(routed(&p, &ctx, 1, "tasks_in_hand").await, 1);
    let parks = decisions(&p, "park");
    assert_eq!(parks.len(), 2);
    assert_eq!(parks[1].body["for"], "allowance");
    assert_eq!(routed(&p, &ctx, 2, "tasks_in_hand").await, 0);
    // A hold can keep it from another account, as with each that waits for an allowance.
    assert_eq!(routed(&p, &ctx, 3, "dispatch_hold.1").await, 1);
    assert!(all(&p, "req.bridge.bind").is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// A repository whose limit gives no place at all is no wait for room, and a higher
/// limit ends it all the same.
#[tokio::test]
async fn a_pin_of_a_closed_repository_starts_when_its_limit_rises() {
    let closed = |r: &mut Value| r["fleet"]["open_prs"]["demo"] = json!(0);
    let (mut p, unit, ctx) = waiting_pin(true, closed, "cap reached").await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["fleet"]["open_prs"]["demo"] = json!(1);
    })
    .await;
    let mut raised = changed(0);
    raised.env.id = "raised".into();
    raised.body["keys"] = json!(["fleet.open_prs.demo"]);
    inject(&p, &mut raised);
    starts_pin_once(&mut p, &unit, &ctx, &raised).await;
}

/// An earlier version did not save whether a rule can free it. It is looked at once.
#[tokio::test]
async fn a_pin_parked_by_an_earlier_version_starts_or_is_looked_at_once() {
    let (mut p, unit, ctx) = resumed_pin().await;
    saved_before(&p).await;
    let mut raised = changed(0);
    raised.env.id = "raised".into();
    raised.body["keys"] = json!(["tasks_in_hand"]);
    inject(&p, &mut raised);
    starts_pin_once(&mut p, &unit, &ctx, &raised).await;

    let (p, _, ctx) = waiting_pin(true, no_mix, "no mix").await;
    saved_before(&p).await;
    assert_eq!(routed(&p, &ctx, 0, "tasks_in_hand").await, 1);
    assert_eq!(routed(&p, &ctx, 1, "tasks_in_hand").await, 0);
    assert_eq!(decisions(&p, "park").len(), 1);
}

/// Nothing else is in the queue or under review, so the pin alone asks for the round.
#[tokio::test]
async fn a_pin_parked_by_a_pause_starts_at_the_regular_round() {
    let (mut p, unit, ctx) = resumed_pin().await;
    crate::room::check_queue(&mut Default::default(), &ctx).await;
    let round = crate::room::work_events(&p, "evt.coordinator.decision");
    assert_eq!(round.len(), 1);
    starts_pin_once(&mut p, &unit, &ctx, &round[0]).await;
}

#[tokio::test]
async fn a_later_pin_push_confirmed_by_round_end_retires_the_parked_head() {
    let (mut p, unit, ctx) = setup_unopened(19, true, None, None).await;
    let answering = p.answer_requests(&unit).await;
    park_blocked_pin(&p, &ctx).await;
    let mut later = later_pin(true);
    later.body["forge_has"] = json!(false);
    later.body["owed_host"] = json!("host-a");
    let mut done = event("bridge/evt.bridge.turn.v2.examples/ok/round-end-done", 0);
    done.env.id = "paid-pin".into();
    done.body["from_turn"] = json!(later.env.id);
    for key in [
        "id", "seat", "host", "binding", "task", "family", "end_head",
    ] {
        done.body[key] = later.body[key].clone();
    }
    later_pin_turn(&p, &ctx, later).await;
    parked_pin(&p);
    revise(&p, "bridge.host-a", PIN, |doc| {
        doc["turns"][1]["owed"]["done"] = json!({"id":done.env.id, "body":done.body});
    })
    .await;
    inject(&p, &mut done);
    play(&ctx, &done).await;
    offer_pin_room(&p, &ctx).await;
    assert!(all(&p, "req.bridge.bind").is_empty());
    assert!(all(&p, "note.sendback").is_empty());
    assert!(decisions(&p, "escalate").is_empty());
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_pushed_pin_before_a_pr_waits_for_proof_and_room_then_starts_once() {
    for running in [true, false] {
        let (mut p, unit, ctx) = setup_unopened(19, true, None, None).await;
        bind_pin(&p, 1).await;
        upgrade(&p, 20);
        let mut end = pinned(0);
        end.body["outcome"] = json!("blocked");
        let mut blocked = refused_pin(&end);
        inject(&p, &mut blocked);
        inject(&p, &mut end);
        let answering = p.answer_requests(&unit).await;
        if running {
            revise(&p, "bridge.host-a", PIN, |doc| {
                doc["turn"] =
                    json!({"id":end.body["id"],"binding":1,"started_at":end.body["started_at"]});
            })
            .await;
            play(&ctx, &blocked).await;
            play(&ctx, &blocked).await;
            assert!(decisions(&p, "escalate").is_empty());
            assert!(all(&p, "req.bridge.bind").is_empty());
        } else {
            fill_pin_account(&p).await;
        }
        pin_end(&p, &end).await;
        play(&ctx, &end).await;
        play(&ctx, &blocked).await;
        play(&ctx, &blocked).await;
        if !running {
            parked_pin(&p);
            // The next turn ends without writing. The blocked push stands.
            later_pin_turn(&p, &ctx, later_pin(false)).await;
            parked_pin(&p);
        }
        offer_pin_room(&p, &ctx).await;
        assert_eq!(all(&p, "note.sendback").len(), 1);
        play(&ctx, &blocked).await;
        assert!(inputs(&ctx).await.is_empty());
        assert!(decisions(&p, "escalate").is_empty());
        assert!(all(&p, "note.assign").is_empty());
        let binds = all(&p, "req.bridge.bind");
        assert_eq!(binds.len(), 1);
        assert_eq!(binds[0].body["worker"], json!(author()));
        let sent = decisions(&p, "sendback");
        let notes = all(&p, "note.sendback");
        assert_eq!((sent.len(), notes.len()), (1, 1));
        assert_eq!(sent[0].body["rule"], "pin-ready-blocked");
        assert_eq!(notes[0].env.recipient(), Some(author()));
        assert_eq!(notes[0].body["branch"], "update-pins");
        assert!(text(&notes[0]).contains(text(&blocked)));
        for m in [&sent[0], &notes[0]] {
            let about = m.env.about.as_ref().unwrap();
            assert_eq!(about.head.as_deref(), Some(HEAD));
            assert_eq!(about.pr, None);
        }
        let pin = p
            .connect("bridge.host-a")
            .doc_get(PIN)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pin.value["bindings"], json!([{"number":1,"host":"host-a"}]));
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_parked_pin_stops_on_closure_or_merge_and_reports_lost_proof() {
    for change in ["closed", "merged", "pushed", "lost"] {
        let (mut p, unit, ctx, _) = setup_candidate(19, true, false, None, None).await;
        let answering = p.answer_requests(&unit).await;
        park_blocked_pin(&p, &ctx).await;
        match change {
            "closed" | "merged" => {
                let mut stop = if change == "closed" {
                    closing::issue(0, "issue-closed")
                } else {
                    pr(0, "merged", HEAD, None)
                };
                stop.env.id = format!("pin-{change}");
                inject(&p, &mut stop);
                play(&ctx, &stop).await;
            }
            "pushed" => later_pin_turn(&p, &ctx, later_pin(true)).await,
            _ => revise(&p, "bridge.host-a", PIN, |doc| doc["turns"] = json!([])).await,
        }
        offer_pin_room(&p, &ctx).await;
        assert!(all(&p, "req.bridge.bind").is_empty(), "{change}");
        assert!(all(&p, "note.sendback").is_empty(), "{change}");
        let reports = decisions(&p, "escalate")
            .into_iter()
            .filter(|m| m.body["rule"] == "worker-blocked")
            .count();
        assert_eq!(reports, usize::from(change == "lost"), "{change}");
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn ordinary_or_unproved_pin_blocks_still_reach_the_controller() {
    for mismatch in ["ordinary", "binding", "push", "head"] {
        let (p, _, ctx) = setup_unopened(19, true, None, None).await;
        bind_pin(&p, 1).await;
        upgrade(&p, 20);
        let mut end = pinned(0);
        end.body["outcome"] = json!("blocked");
        let mut blocked = refused_pin(&end);
        match mismatch {
            "ordinary" => blocked.body["text"] = json!("[pin-updater] Blocked awaiting input"),
            "binding" => end.body["binding"] = json!(2),
            "push" => end.body["forge_has"] = json!(false),
            _ => end.body["end_head"] = json!(MAIN),
        }
        pin_end(&p, &end).await;
        inject(&p, &mut blocked);
        play(&ctx, &blocked).await;
        let told = decisions(&p, "escalate");
        assert_eq!(told.len(), 1, "{mismatch}");
        assert_eq!(told[0].body["rule"], "worker-blocked");
        assert!(all(&p, "req.bridge.bind").is_empty());
    }
}

pub(super) async fn started(p: &Player) {
    let (decision, note) = sent_back(p, ["decision", "note"]);
    assert_eq!(note.env.recipient(), Some(author()));
    assert_eq!(decision.body["rule"], "gate-failed");
    assert!(text(&note).contains("linux-x86_64 step test failed"));
    assert!(decision.body.get("note").is_none());
    let binds = all(p, "req.bridge.bind");
    assert_eq!(binds.len(), 1);
    assert_eq!(binds[0].body["step"], json!(decision.env.id));
    assert_eq!(binds[0].body["worker"], json!(author()));
    for k in ["worker", "host", "account", "model", "number"] {
        assert_eq!(binds[0].body[k], decision.body["binding"][k]);
    }
    // The failure is the implementor's first note. The pin worker gets
    // none, and its binding stays for closure.
    assert!(all(p, "note.assign").is_empty());
    let pin = p.connect("bridge.host-a").doc_get(PIN).await.unwrap();
    assert_eq!(pin.unwrap().value["bindings"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_failed_pin_starts_one_implementor_across_a_restart_at_each_write() {
    for (point, after) in [
        ("", 0),
        (POOL, 0),
        (POOL, 1),
        (POOL, 2),
        ("evt.coordinator.decision", 0),
        ("evt.coordinator.decision", 1),
        ("inbox", 0),
        ("inbox-ack", 0),
    ] {
        let (mut p, unit, ctx, m) = pin_update(1).await;
        let answering = p.answer_requests(&unit).await;
        if !point.is_empty() {
            stopped(&p, &ctx, &m, point, after).await;
            // The bridge kept what it was asked, though nobody read the answer.
            if let Some(bind) = all(&p, "req.bridge.bind").first() {
                bridge_wrote(&p, bind).await;
            }
        }
        play(&ctx, &m).await;
        play(&ctx, &m).await;
        play(&ctx, &changed(10)).await;
        started(&p).await;
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_refused_takeover_is_tried_again_or_told() {
    let late = "late: received after its until";
    for (why, tries_again) in [
        (late, true),
        ("number voided", true),
        ("no such account", false),
    ] {
        let (mut p, unit, ctx, m) = pin_update(1).await;
        let d = service();
        let (first, ()) = tokio::join!(d.handle(&ctx, &m), async {
            p.hub
                .until(|h| {
                    let mut kept = h.stored().into_iter();
                    kept.any(|s| s.decode().unwrap().env.kind == "req.bridge.bind")
                })
                .await;
            let bind = all(&p, "req.bridge.bind").remove(0);
            let bridge = p.connect("bridge.host-a");
            if why == "number voided" {
                let voided = json!({"seat":bind.body["worker"],"repo":"demo","issue":12,
                    "bindings":[],"voided":[bind.body["number"]]});
                let key = "doc.bridge.seat.worker.impl.demo.12";
                bridge.doc_create(key, voided).await.unwrap();
            }
            let reply = Reply::refused(why).body(&bind.env.id);
            bridge.answer(&bind, reply).await.unwrap();
        });
        assert_eq!(first, Handled::Done, "{why}");
        let fault = crate::waiting::wait_of(&ctx, "demo", 12)
            .await
            .is_some_and(|w| w.on == "fault");
        assert_eq!(fault, tries_again, "{why}");
        assert!(all(&p, "note.sendback").is_empty());
        let told = || {
            let mut said = decisions(&p, "escalate");
            said.retain(|d| d.body["rule"] == "gate-failed");
            said
        };
        if !tries_again {
            // Told once, and not asked again under the same rules.
            for m in [&m, &changed(10), &changed(11)] {
                play(&ctx, m).await;
            }
            assert_eq!((told().len(), all(&p, "req.bridge.bind").len()), (1, 1));
            assert!(told()[0].body["reason"].as_str().unwrap().contains(why));
            revise(&p, "rules", "doc.rules.rules", |r| {
                r["tasks_in_hand"] = json!(2)
            })
            .await;
        }
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        play(&ctx, &changed(12)).await;
        let (decision, _) = sent_back(&p, ["decision", "note"]);
        let binds = all(&p, "req.bridge.bind");
        assert_eq!(binds.len(), 2, "{why}");
        assert_ne!(binds[0].env.id, binds[1].env.id);
        assert_eq!(binds[1].body["step"], json!(decision.env.id));
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_failed_pin_waits_for_room_then_starts_once() {
    for (limit, why) in [
        ("tasks", "dispatch paused"),
        ("account", "claude-a"),
        ("reviews", "independent"),
    ] {
        let (mut p, unit, ctx, m) = pin_update(u64::from(limit != "tasks")).await;
        let answering = p.answer_requests(&unit).await;
        let mut whole = Value::Null;
        revise(&p, "rules", "doc.rules.rules", |r| {
            whole = r.clone();
            match limit {
                "account" => r["accounts"]["claude-a"]["workers"] = json!(0),
                // Nobody could review what this implementor writes.
                "reviews" => {
                    let family = r["models"][OPUS]["family"].clone();
                    for model in [NEON, SOL, CARBON, ASTRA] {
                        r["models"][model]["family"] = family.clone();
                    }
                }
                _ => (),
            }
        })
        .await;
        play(&ctx, &m).await;
        play(&ctx, &m).await;
        play(&ctx, &changed(11)).await;
        // One record says why, however often it is tried again.
        let mut parked = decisions(&p, "park");
        parked.retain(|m| m.body["rule"] == "gate-failed");
        assert_eq!(parked.len(), 1, "{limit}");
        assert_eq!(parked[0].body["state"], "not-acted");
        let reason = parked[0].body["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
        assert!(all(&p, "req.bridge.bind").is_empty(), "{limit}");
        assert!(all(&p, "note.sendback").is_empty());
        whole["tasks_in_hand"] = json!(1);
        revise(&p, "rules", "doc.rules.rules", |r| *r = whole).await;
        play(&ctx, &changed(12)).await;
        play(&ctx, &changed(13)).await;
        started(&p).await;
        assert_eq!(
            decisions(&p, "sendback")[0].body["supersedes"],
            json!(parked[0].env.id)
        );
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_pin_takeover_for_a_head_that_has_gone_sends_nothing() {
    let (p, unit, ctx, m) = pin_update(1).await;
    // The hub goes away after the bind is saved and before it is asked.
    stopped(&p, &ctx, &m, POOL, 1).await;
    let answering = p.answer_requests(&unit).await;
    push(&ctx, 10, NEXT).await;
    play(&ctx, &m).await;
    play(&ctx, &changed(13)).await;
    assert!(decisions(&p, "sendback").is_empty());
    assert!(all(&p, "note.sendback").is_empty());
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_interrupted_return_cannot_send_an_earlier_head_for_merging() {
    use crate::step::{assign, over, request, set_aside, take};
    for pin in [false, true] {
        let (p, unit, ctx, _) = if pin {
            pin_ready(1).await
        } else {
            setup_route(19, true, false).await
        };
        let answering = p.answer_requests(&unit).await;
        for (seq, head) in [(20, NEXT), (23, HEAD)] {
            let mut pushed = pr(seq, "synchronized-with-files", head, Some(12));
            pushed.body["whole"] = json!(true);
            pushed.body["push"] = json!(seq);
            let mut events = [
                pushed,
                pr(seq + 1, "read", head, Some(12)),
                pr(seq + 2, "unlabelled", head, None),
            ];
            for m in &mut events {
                m.env.id = format!("visit-{}", m.place.seq);
                play(&ctx, m).await;
            }
        }
        let mut failed = refused(26, "CONFLICT", "blocked");
        failed.body["request"] = json!("req-return");
        play(&ctx, &failed).await;
        let mut bind = None;
        if pin {
            let m = pin_updater_ready(27, HEAD, Some(40));
            stopped(&p, &ctx, &m, "evt.coordinator.decision", 1).await;
            let written = all(&p, "req.bridge.bind").pop().unwrap();
            bridge_wrote(&p, &written).await;
            bind = Some(written);
        } else {
            play(&ctx, &ready(27, HEAD, Some(40))).await;
            let backs = all(&p, "note.sendback");
            assert_eq!(backs.len(), 1, "{:?}", one(&ctx).await.choice);
            over(&p, &backs[0]).await;
        }
        let mut read = pr(28, "read", NEXT, Some(12));
        read.env.id = "interrupt-return".into();
        play(&ctx, &read).await;
        assert_eq!(
            one(&ctx).await.choice.unwrap_err(),
            "waiting for a new push after conflicting PR heads"
        );

        if let Some(bind) = bind {
            play(&ctx, &changed(29)).await;
            let sent = decisions(&p, "sendback");
            assert_eq!(sent.len(), 1);
            assert_eq!(json!(sent[0].env.id), bind.body["step"]);
            assert!(all(&p, "note.sendback").is_empty());
        } else {
            let mut ask = request("ov-interrupted", 12, assign());
            ask.body["item"]["repo"] = json!("demo");
            for _ in 0..2 {
                set_aside(take(&ctx, &ask).await);
                assert_eq!(all(&p, "note.sendback").len(), 1);
            }
        }
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_pin_takeover_that_won_before_a_push_is_recorded_and_keeps_its_place() {
    let (mut p, unit, ctx, m) = pin_update(1).await;
    let answering = p.answer_requests(&unit).await;
    // After the candidate's own decision, the bind is done and not recorded.
    stopped(&p, &ctx, &m, "evt.coordinator.decision", 1).await;
    let bind = all(&p, "req.bridge.bind")[0].clone();
    bridge_wrote(&p, &bind).await;
    push(&ctx, 10, NEXT).await;
    let first = decisions(&p, "sendback");
    assert_eq!(first.len(), 1);
    assert_eq!(json!(first[0].env.id), bind.body["step"]);
    assert!(all(&p, "note.sendback").is_empty());
    // The next failure finds that implementor bound. Nobody else starts.
    let mut again = pinned(13);
    again.body["id"] = json!("20261220T090000Z-pin");
    again.body["start_head"] = json!(HEAD);
    again.body["end_head"] = json!(NEXT);
    play(&ctx, &again).await;
    play(&ctx, &ready(14, NEXT, Some(40))).await;
    let mut failed = refused(15, "CONFLICT", "blocked");
    failed.body["request"] = json!("req-next");
    failed.env.about.as_mut().unwrap().head = Some(NEXT.into());
    play(&ctx, &failed).await;
    let notes = all(&p, "note.sendback");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].env.recipient(), Some(author()));
    let said = decisions(&p, "sendback");
    assert_eq!(said.len(), 2);
    assert_eq!(said[1].body["note"]["id"], json!(notes[0].env.id));
    let impls: Vec<_> = all(&p, "req.bridge.bind")
        .into_iter()
        .filter(|b| b.body["worker"]["role"] == "impl")
        .collect();
    assert_eq!(impls.len(), 1);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[path = "sendback_order.rs"]
mod order;

#[path = "disputes.rs"]
mod disputes;

#[path = "tested.rs"]
pub(super) mod tested;

#[path = "objection.rs"]
mod objection;

#[path = "unmergeable.rs"]
mod unmergeable;
