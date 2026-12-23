//! Send-backs when events come late, twice or out of order.
use super::*;

const LATER: &str = "b2c3d4e5f60718293a4b5c6d7e8f901122334455";

/// The writer's turn that ended at NEXT.
fn next_turn(seq: u64) -> Message {
    let mut w = writer(seq);
    w.body["id"] = json!("20261220T090000Z-next");
    w.body["start_head"] = json!(HEAD);
    w.body["end_head"] = json!(NEXT);
    w.body["family"] = json!("gpt");
    w
}

fn asked(mut m: Message, request: &str) -> Message {
    m.body["request"] = json!(request);
    m
}

fn told(p: &Player) -> (usize, usize) {
    (
        all(p, "note.sendback").len(),
        decisions(p, "sendback").len(),
    )
}

fn waits(p: &Player) -> Vec<Value> {
    let mut said = decisions(p, "park");
    said.retain(|m| m.body["reason"].to_string().contains("sent back by"));
    said.iter().map(|m| m.body["trigger"].clone()).collect()
}

#[tokio::test]
async fn a_late_read_of_an_earlier_head_starts_no_new_visit() {
    for gate in [true, false] {
        let (p, unit, ctx, _) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        push(&ctx, 10, NEXT).await;
        play(&ctx, &next_turn(13)).await;
        play(&ctx, &ready(14, NEXT, Some(40))).await;
        assert_eq!(asks(&p).len(), 1);
        let failed = if gate {
            let mut m = asked(refused(15, "BLOCKED", "checks_failed"), "req-next");
            m.env.about.as_mut().unwrap().head = Some(NEXT.into());
            m
        } else {
            receipt(&asks(&p)[0], 15, NEON, "findings")
        };
        play(&ctx, &failed).await;
        assert_eq!(told(&p), (1, 1));
        play(&ctx, &pr(8, "read", HEAD, Some(12))).await;
        play(&ctx, &failed).await;
        play(&ctx, &changed(16)).await;
        assert_eq!(told(&p), (1, 1), "gate {gate}");
        assert_eq!(asks(&p).len(), 1, "gate {gate}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_pin_takeover_settles_the_reviewers_lost_bind_first() {
    for won in [true, false] {
        let (mut p, unit, ctx, m) = pin_ready(1).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["models"][CARBON]["family"] = r["models"][OPUS]["family"].clone();
        })
        .await;
        let binds = |p: &Player| all(p, "req.bridge.bind");
        let d = service();
        let (result, ()) = tokio::join!(d.handle(&ctx, &m), async {
            p.hub
                .until(|h| {
                    let mut sent = h.stored().into_iter().map(|s| s.decode().unwrap());
                    sent.any(|m| m.env.kind == "req.bridge.bind")
                })
                .await;
            p.clock.set(binds(&p)[0].env.until.unwrap());
        });
        assert!(matches!(result, Handled::Stuck(_)));
        let first = binds(&p)[0].clone();
        assert_eq!(first.body["model"], CARBON);
        let failed = refused(10, "BLOCKED", "checks_failed");
        let bridge = p.connect("bridge.host-b");
        let answers = async {
            let mut n = 1;
            loop {
                p.hub
                    .until(|h| {
                        let sent = h.stored().into_iter().map(|s| s.decode().unwrap());
                        sent.filter(|m| m.env.kind == "req.bridge.bind").count() > n
                    })
                    .await;
                let req = binds(&p)[n].clone();
                // The review's bind is settled before anybody else's is asked.
                if n == 1 && won {
                    bridge_wrote(&p, &first).await;
                } else if n == 1 {
                    let worker: Seat =
                        serde_json::from_value(first.body["worker"].clone()).unwrap();
                    let key = format!("doc.bridge.seat.{}", worker.key().unwrap());
                    let voided = json!({"seat":worker,"repo":"demo","issue":12,"bindings":[],
                        "voided":[req.body["number"]]});
                    bridge.doc_create(&key, voided).await.unwrap();
                }
                bridge
                    .answer(&req, Reply::done().body(&req.env.id))
                    .await
                    .unwrap();
                n += 1;
            }
        };
        tokio::select! {
            result = d.handle(&ctx, &failed) => assert_eq!(result, Handled::Done),
            () = answers => unreachable!(),
        }
        let sent = binds(&p);
        assert_eq!(sent[1].body["void"], true, "won {won}");
        assert_eq!(sent[1].body["worker"], first.body["worker"]);
        // A reviewer that is bound is on record, though it gets no request.
        let bound = decisions(&p, "review");
        assert_eq!(bound.len(), usize::from(won));
        if won {
            assert_eq!(bound[0].env.id, first.body["step"]);
            assert_eq!(bound[0].body["binding"]["worker"], first.body["worker"]);
            // Its reviewer shares the implementor's family, so nobody starts.
            assert_eq!(sent.len(), 2);
            assert_eq!(told(&p), (0, 0));
            let parked = decisions(&p, "park");
            assert_eq!(parked.last().unwrap().body["rule"], "gate-failed");
        } else {
            assert_eq!(sent.len(), 3);
            assert_eq!(sent[2].body["worker"], json!(author()));
            assert_eq!(told(&p), (1, 1));
        }
        assert!(asks(&p).is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_failed_pin_counts_the_slots_and_pull_requests_of_other_tasks() {
    let (p, unit, ctx, m) = pin_update(5).await;
    let answering = p.answer_requests(&unit).await;
    let mut other = example("state/doc.state.task.v1.examples/ok/assigned.json");
    other["repo"] = json!("demo");
    let key = "doc.state.task.assigned";
    let state = p.connect("state");
    state.doc_create(key, other).await.unwrap();
    play(&ctx, &m).await;
    assert_eq!(told(&p), (0, 0));
    assert!(all(&p, "req.bridge.bind").is_empty());
    let parked = decisions(&p, "park");
    let reason = parked.last().unwrap().body["reason"].as_str().unwrap();
    assert!(reason.contains("cap reached"), "{reason}");
    revise(&p, "state", key, |r| {
        r.as_object_mut().unwrap().remove("slot");
    })
    .await;
    play(&ctx, &changed(11)).await;
    started(&p).await;
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_contradicting_answer_withdraws_findings_nobody_was_told_of() {
    for written in [false, true] {
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        let note = asks(&p)[0].clone();
        let finding = receipt(&note, 10, NEON, "findings");
        let point = if written { "inbox-ack" } else { "inbox" };
        stopped(&p, &ctx, &finding, point, 0).await;
        assert_eq!(told(&p), (usize::from(written), 0));
        play(&ctx, &receipt(&note, 9, NEON, "clean")).await;
        play(&ctx, &finding).await;
        play(&ctx, &changed(11)).await;
        if written {
            // The author has the note, so its decision is completed.
            sent_back(&p, ["note", "decision"]);
        } else {
            assert_eq!(told(&p), (0, 0));
        }
        assert_eq!(decisions(&p, "escalate").len(), 1, "written {written}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_failure_before_its_pull_request_is_known_goes_back_later() {
    for (issue, sent) in [(None, 1), (Some(12), 1), (Some(13), 0)] {
        let mut w = writer(3);
        w.body["family"] = json!("gpt");
        let (mut p, unit, ctx) = setup_unopened(19, true, Some(MAIN), Some(w)).await;
        let answering = p.answer_requests(&unit).await;
        let mut failed = refused(9, "BLOCKED", "checks_failed");
        failed.env.about.as_mut().unwrap().issue = issue;
        play(&ctx, &failed).await;
        play(&ctx, &failed).await;
        play(&ctx, &pr(5, "opened-with-files", HEAD, Some(12))).await;
        play(&ctx, &pr(6, "read", HEAD, Some(12))).await;
        assert_eq!(told(&p), (0, 0));
        play(&ctx, &ready(10, HEAD, Some(40))).await;
        assert_eq!(told(&p), (sent, sent), "{issue:?}");
        assert_eq!(asks(&p).len(), 1 - sent);
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_late_answer_to_an_earlier_visits_ask_sends_nothing_back() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    let mut wait = asked(refused(8, "WAIT", "checks_failed"), "req-first");
    wait.body["retry"] = json!(true);
    play(&ctx, &wait).await;
    push(&ctx, 10, NEXT).await;
    push(&ctx, 13, HEAD).await;
    play(&ctx, &ready(16, HEAD, Some(40))).await;
    let failed = |seq| refused(seq, "BLOCKED", "checks_failed");
    play(&ctx, &asked(failed(17), "req-first")).await;
    assert_eq!(told(&p), (0, 0));
    play(&ctx, &asked(failed(18), "req-second")).await;
    assert_eq!(told(&p), (1, 1));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_failure_on_an_overtaken_main_waits_for_a_fresh_gate() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    play(&ctx, &status(21, LATER)).await;
    play(&ctx, &refused(20, "BLOCKED", "checks_failed")).await;
    assert_eq!(told(&p), (0, 0));
    let mut fresh = refused(22, "BLOCKED", "checks_failed");
    fresh.body["main"] = json!(LATER);
    play(&ctx, &fresh).await;
    assert_eq!(told(&p), (1, 1));
    let note = all(&p, "note.sendback").remove(0);
    assert!(text(&note).contains(LATER));
    assert!(!text(&note).contains(MAIN));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn the_next_head_that_conflicts_is_sent_back_with_the_newer_main() {
    let (mut p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    play(&ctx, &asked(refused(9, "CONFLICT", "blocked"), "req-first")).await;
    push(&ctx, 10, NEXT).await;
    play(&ctx, &next_turn(13)).await;
    play(&ctx, &ready(14, NEXT, Some(40))).await;
    let mut again = asked(refused(15, "CONFLICT", "blocked"), "req-next");
    again.env.about.as_mut().unwrap().head = Some(NEXT.into());
    again.body["main"] = json!(LATER);
    play(&ctx, &again).await;
    let notes = all(&p, "note.sendback");
    let bases: Vec<_> = notes.iter().map(|n| &n.body["conflict"]["base"]).collect();
    assert_eq!(bases, [MAIN, LATER]);
    assert_eq!(told(&p), (2, 2));
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_conflict_that_names_another_failure_is_refused() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    for failure in ["build_not_run", "checks_failed", "review", "stacked"] {
        let odd = refused(10, "CONFLICT", failure);
        let outcome = service().handle(&ctx, &odd).await;
        assert!(matches!(outcome, Handled::Refused(_)), "{failure}");
    }
    assert_eq!(told(&p), (0, 0));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_note_with_many_failures_stays_within_its_bound_and_names_each() {
    for max in [None, Some(20_000)] {
        let file = HostFile::new(&format!("sendback-note-{}", max.is_some()));
        let (p, unit, ctx, m) = pin_update(0).await;
        let answering = p.answer_requests(&unit).await;
        let d = file.start(service());
        let set = |more: String| file.set(&format!("lander_text_bytes = 16384\n{more}"));
        set(max.map_or(String::new(), |n| format!("sendback_note_bytes = {n}")));
        let play = async |m: &Message| assert_eq!(d.handle(&ctx, m).await, Handled::Done);
        play(&m).await;
        let places = 20..53;
        for seq in places.clone() {
            let mut failed = refused(seq, "BLOCKED", "checks_failed");
            failed.body["line"] = json!("\"\\".repeat(8192));
            play(&asked(failed, &format!("req-{seq}"))).await;
        }
        assert_eq!(told(&p), (0, 0));
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["tasks_in_hand"] = json!(1);
        })
        .await;
        play(&changed(60)).await;
        assert_eq!(told(&p), (1, 1));
        let note = all(&p, "note.sendback").remove(0);
        let size = note.body["text"].to_string().len();
        assert!(size <= max.unwrap_or(262_144) + 2, "{size}");
        assert!(size > max.unwrap_or(262_144) / 2, "{size}");
        for seq in places {
            assert!(text(&note).contains(&format!("at EVT {seq})")), "{seq}");
        }
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn each_ready_after_the_note_records_one_wait_in_any_order() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    // This Ready is here before the failure, whatever its place.
    play(&ctx, &ready(12, HEAD, Some(40))).await;
    play(&ctx, &refused(10, "BLOCKED", "checks_failed")).await;
    play(&ctx, &changed(13)).await;
    assert_eq!(told(&p), (1, 1));
    assert_eq!(waits(&p), Vec::<Value>::new());
    for seq in [16, 14, 16, 14, 12] {
        play(&ctx, &ready(seq, HEAD, Some(40))).await;
    }
    play(&ctx, &changed(17)).await;
    assert_eq!(waits(&p), [json!(16), json!(14)]);
    assert_eq!(told(&p), (1, 1));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn late_history_that_shows_a_return_keeps_what_was_done_since() {
    for late in ["read", "synchronized-with-files"] {
        for gate in [true, false] {
            let (p, unit, ctx, _) = setup_route(19, true, false).await;
            let answering = p.answer_requests(&unit).await;
            // The push to NEXT at 10 is not known yet.
            push(&ctx, 13, HEAD).await;
            play(&ctx, &ready(16, HEAD, Some(40))).await;
            assert_eq!(asks(&p).len(), 1);
            let failed = if gate {
                refused(17, "BLOCKED", "checks_failed")
            } else {
                receipt(&asks(&p)[0], 17, NEON, "findings")
            };
            play(&ctx, &failed).await;
            assert_eq!(told(&p), (1, 1));
            let mut m = pr(10, late, NEXT, Some(12));
            if late != "read" {
                m.body["whole"] = json!(true);
                m.body["push"] = json!(10);
            }
            play(&ctx, &m).await;
            play(&ctx, &failed).await;
            play(&ctx, &changed(18)).await;
            assert_eq!(told(&p), (1, 1), "{late} gate {gate}");
            assert_eq!(asks(&p).len(), 1, "{late} gate {gate}");
            assert!(answering.findings().is_empty());
        }
    }
}

#[tokio::test]
async fn a_request_saved_before_this_slice_still_gets_its_findings_back() {
    let (p, unit, ctx, _) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    push(&ctx, 10, NEXT).await;
    play(&ctx, &next_turn(13)).await;
    play(&ctx, &ready(14, NEXT, Some(40))).await;
    let note = asks(&p)[0].clone();
    // #2946 kept the place after which the visit starts: the read at 6.
    revise(&p, "coordinator", "doc.coordinator.pool", |r| {
        let row = &mut r["row"];
        row["routing"]["review"]["visit"] = json!(6);
        row["proofs"]["requests"][note.place.seq.to_string()]["visit"] = json!(6);
    })
    .await;
    play(&ctx, &receipt(&note, 15, NEON, "findings")).await;
    assert_eq!(told(&p), (1, 1));
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_status_dates_the_request_that_a_later_failure_answers() {
    for (known, sent) in [("owned", 0), ("before the task", 0), ("first visit", 1)] {
        let mut w = writer(3);
        w.body["family"] = json!("gpt");
        let (p, unit, ctx) = setup_unopened(19, true, Some(MAIN), Some(w)).await;
        let answering = p.answer_requests(&unit).await;
        let named = |seq| asked(status(seq, MAIN), "req-known");
        if known != "owned" {
            play(&ctx, &named(4)).await;
        }
        play(&ctx, &pr(5, "opened-with-files", HEAD, Some(12))).await;
        play(&ctx, &pr(6, "read", HEAD, Some(12))).await;
        if known == "owned" {
            play(&ctx, &named(8)).await;
        }
        if known != "first visit" {
            push(&ctx, 10, NEXT).await;
            push(&ctx, 13, HEAD).await;
        }
        play(&ctx, &ready(16, HEAD, Some(40))).await;
        let failed = refused(17, "BLOCKED", "checks_failed");
        play(&ctx, &asked(failed, "req-known")).await;
        assert_eq!(told(&p), (sent, sent), "{known}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_request_from_before_a_known_change_of_head_sends_nothing_back() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    let at_next = |mut m: Message, request: &str| {
        m.env.about.as_mut().unwrap().head = Some(NEXT.into());
        if m.env.kind == "evt.lander.status" {
            m.body["head"] = json!(NEXT);
        }
        asked(m, request)
    };
    // The lander saw NEXT before the other head was read at 10. No forge
    // event says so, and the push at 13 looks like its first visit.
    play(&ctx, &at_next(status(8, MAIN), "req-old")).await;
    play(&ctx, &pr(10, "read", HEAD, Some(12))).await;
    play(&ctx, &next_turn(12)).await;
    push(&ctx, 13, NEXT).await;
    play(&ctx, &ready(16, NEXT, Some(40))).await;
    let failed = |seq| refused(seq, "BLOCKED", "checks_failed");
    play(&ctx, &at_next(failed(17), "req-old")).await;
    assert_eq!(told(&p), (0, 0));
    play(&ctx, &at_next(failed(18), "req-new")).await;
    assert_eq!(told(&p), (1, 1));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_refusal_that_names_no_real_main_is_refused_and_hides_no_failure() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    let mut wait = asked(refused(21, "WAIT", "checks_failed"), "req-wait");
    wait.body["retry"] = json!(true);
    wait.body["main"] = json!("0".repeat(40));
    let outcome = service().handle(&ctx, &wait).await;
    assert!(matches!(outcome, Handled::Refused(_)), "{outcome:?}");
    play(&ctx, &refused(20, "BLOCKED", "checks_failed")).await;
    assert_eq!(told(&p), (1, 1));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn any_later_lander_event_that_names_main_overtakes_a_failure() {
    let wait = |seq| {
        let mut m = asked(refused(seq, "WAIT", "checks_failed"), "req-wait");
        m.body["retry"] = json!(true);
        m.body["main"] = json!(LATER);
        m
    };
    let unread = |seq| {
        let mut m = status(seq, LATER);
        m.body["main"] = Value::Null;
        m
    };
    for (case, events) in [
        ("a wait", vec![wait(21)]),
        ("then unread", vec![status(21, LATER), unread(22)]),
        ("unread first", vec![unread(22), status(21, LATER)]),
    ] {
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        for m in &events {
            play(&ctx, m).await;
        }
        play(&ctx, &refused(20, "BLOCKED", "checks_failed")).await;
        assert_eq!(told(&p), (0, 0), "{case}");
        let mut fresh = refused(23, "BLOCKED", "checks_failed");
        fresh.body["main"] = json!(LATER);
        play(&ctx, &fresh).await;
        assert_eq!(told(&p), (1, 1), "{case}");
        assert!(answering.findings().is_empty());
    }
}
