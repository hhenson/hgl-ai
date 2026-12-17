use super::*;
use hgl_ai_proto::{
    routing::RoutingEvent,
    screen::{ScreenAction, ScreenMode},
};

fn message(kind: Kind, sender: &str, body: &str) -> Note {
    let mut n = note(kind, "claude", 0, body);
    n.sender = seat(sender);
    n
}

/// The harness with `claude` as a headless controller and `w1` as triage.
fn headless_controller(h: &mut H) {
    let mut controller = h.cfg.seats[0].clone();
    controller.name = seat("claude");
    controller.role = Role::Controller;
    controller.headless = true;
    h.cfg.seats.push(controller);
    h.cfg.seats[0].role = Role::Triage;
    h.script("codex", &format!("cat '{}'", fixture("codex-ok.jsonl")));
}

fn disk_notice() -> Note {
    message(
        Kind::Note,
        "bridge-host",
        "[bridge] bridge-host: work_root uses 2 GB, 100 GB free (min 20); 2 trees.",
    )
}

/// The inbox watchdog's record (hgl-ai#731), against lost replies (r6 6156137262). It is
/// written only after the previous one is adopted, keeps a settling date across an
/// unreadable start, repeats a write whose reply was lost, lists the running turn as
/// owed, keeps an unconfirmed ack settling, and never lists an acknowledged delivery as
/// held or owed.
#[tokio::test(start_paused = true)]
async fn watchdog_record_survives_lost_replies_and_never_lists_acked_work() {
    use hgl_ai_bus::InboxHeld;

    let mut h = harness();
    headless_controller(&mut h);
    let gate = h.calls.join("go");
    h.script(
        "codex",
        &format!(
            "while [ ! -e '{}' ]; do sleep 0.05; done\ncat '{}'",
            gate.display(),
            fixture("codex-ok.jsonl")
        ),
    );
    let tick_date = chrono::DateTime::<chrono::Utc>::UNIX_EPOCH + chrono::Duration::days(20000);
    h.bus.set_held_record(
        "claude",
        InboxHeld {
            held: [900].into(),
            settling: [(901, tick_date)].into(),
            owed: [902].into(),
        },
    );
    h.bus.fail_held_reads(1);
    let (tx, j) = h.start(&["claude"]);
    paused_until("the previous record is adopted", || {
        !h.bus.held_records("claude").is_empty()
    })
    .await;
    let adopted = h.bus.held_records("claude")[0].0.clone();
    assert_eq!(adopted.settling.get(&901), Some(&tick_date), "{adopted:?}");
    assert!(adopted.settling.contains_key(&900), "{adopted:?}");
    assert!(adopted.owed.contains(&902) && adopted.held.is_empty());

    // The write that lists the hold commits, but its reply is lost: still held.
    h.bus.lose_held_record_replies(1);
    let held = h.bus.push("claude", disk_notice());
    paused_until("held for the tick", || h.bus.progressed(held)).await;
    paused_until("the lost write is repeated", || {
        h.bus
            .held_records("claude")
            .iter()
            .filter(|(rec, _)| rec.held.contains(&held))
            .count()
            >= 2
    })
    .await;
    assert!(h.bus.held_record("claude").unwrap().held.contains(&held));
    assert!(h.bus.events(held).is_empty());

    // A running decision is owed; its record entry goes before its ack.
    let decision = h.bus.push(
        "claude",
        message(
            Kind::Note,
            "coord",
            "[coord] Alert: a review needs attention",
        ),
    );
    paused_until("the running decision is owed", || {
        h.bus
            .held_record("claude")
            .is_some_and(|rec| rec.owed.contains(&decision))
    })
    .await;
    std::fs::write(&gate, "").unwrap();
    paused_until("the decision is handled", || {
        h.bus.events(decision) == [Ev::Ack]
    })
    .await;

    // First the batch cannot leave the held record: nothing is acked and the tick
    // returns. Then the hub takes the held delivery's ack but the reply is lost: it
    // stays settling, and the tick returns until a later ack is confirmed.
    h.bus
        .fail_settling(held, hgl_ai_bridge::testing::SETTLE_TRIES);
    h.bus.lose_ack_reply(held);
    let tick = h
        .bus
        .push("claude", message(Kind::Tick, "console", "tick checklist"));
    paused_until("the tick settles", || {
        h.bus.events(tick).last() == Some(&Ev::Ack)
    })
    .await;
    let naks = |seq| {
        h.bus
            .events(seq)
            .iter()
            .filter(|e| matches!(e, Ev::Nak(_)))
            .count()
    };
    assert_eq!(naks(tick), 2, "{:?}", h.bus.events(tick));
    assert_eq!(
        h.bus.events(held),
        [Ev::Ack, Ev::Ack],
        "one lost, one confirmed"
    );
    // Only the previous bridge's entries remain, waiting for their own deliveries; the
    // one adopted with an expired date is gone.
    paused_until("the record holds only adopted entries", || {
        h.bus.held_record("claude").is_some_and(|rec| {
            rec.held.is_empty()
                && rec.owed.iter().eq([902].iter())
                && rec.settling.keys().eq([900].iter())
        })
    })
    .await;

    let records = h.bus.held_records("claude");
    for (rec, acked) in &records {
        assert!(rec.held.is_disjoint(acked), "{rec:?} after acks {acked:?}");
        assert!(rec.owed.is_disjoint(acked), "{rec:?} after acks {acked:?}");
    }
    let first_ack = records
        .iter()
        .position(|(_, acked)| acked.contains(&held))
        .expect("the held delivery's ack");
    assert!(
        records[first_ack..]
            .iter()
            .any(|(rec, _)| rec.settling.contains_key(&held)),
        "an unconfirmed ack stays settling"
    );
    stop_paused(tx, j).await;
}

/// r6 6156880875: deliveries done with are acked only once the record drops them. A
/// completed turn's notes wait while writes are refused, and moot queued notes wait
/// where no turn can start them.
#[tokio::test(start_paused = true)]
async fn acks_wait_for_the_record_and_moot_notes_cannot_run() {
    let mut h = harness();
    headless_controller(&mut h);
    let gate = h.calls.join("go");
    h.script(
        "codex",
        &format!(
            "while [ ! -e '{}' ]; do sleep 0.05; done\ncat '{}'",
            gate.display(),
            fixture("codex-ok.jsonl")
        ),
    );
    let (tx, j) = h.start(&["claude"]);
    let decision = h.bus.push(
        "claude",
        message(
            Kind::Note,
            "coord",
            "[coord] Alert: a review needs attention",
        ),
    );
    paused_until("the decision runs", || h.calls("codex").len() == 1).await;
    let assign = h
        .bus
        .push("claude", note(Kind::Assign, "claude", 7, "work"));
    paused_until("the assignment waits behind the turn", || {
        h.bus.progressed(assign)
            && h.bus
                .held_record("claude")
                .is_some_and(|rec| rec.owed.contains(&assign))
    })
    .await;
    // Ending the task makes the assignment moot, but its removal is refused.
    h.bus.fail_removal(assign, usize::MAX);
    let closed = h
        .bus
        .push("claude", note(Kind::Closed, "claude", 7, "closed"));
    paused_until("the end is handled", || {
        h.bus.events(closed).last() == Some(&Ev::Ack)
    })
    .await;
    // The decision's turn ends while writes are refused.
    h.bus.refuse_held_records(true);
    std::fs::write(&gate, "").unwrap();
    settle(Duration::from_millis(800)).await;
    assert!(
        h.bus.events(decision).is_empty(),
        "not acked before the record"
    );
    assert!(h.bus.events(assign).is_empty());
    assert_eq!(h.calls("codex").len(), 1, "the moot assignment never runs");

    h.bus.refuse_held_records(false);
    h.bus.fail_removal(assign, 0);
    paused_until("both are acked once the record drops them", || {
        h.bus.events(decision) == [Ev::Ack] && h.bus.events(assign) == [Ev::Ack]
    })
    .await;
    assert_eq!(h.calls("codex").len(), 1);
    for (rec, acked) in h.bus.held_records("claude") {
        assert!(rec.owed.is_disjoint(&acked), "{rec:?} after acks {acked:?}");
    }
    stop_paused(tx, j).await;
}

/// r6 6156880875: a handle buffered before this bridge's confirmed ack is not held
/// again, and one whose ack is unconfirmed stays settling rather than held. The
/// previous record is adopted before a delivery is removed from it.
#[tokio::test(start_paused = true)]
async fn duplicates_of_acked_notes_are_not_held_again() {
    use hgl_ai_bus::InboxHeld;

    let mut h = harness();
    headless_controller(&mut h);
    // The previous bridge owed this decision; the first reads of its record fail.
    let owed = h.bus.push(
        "claude",
        message(
            Kind::Note,
            "coord",
            "[coord] Alert: owed before the restart",
        ),
    );
    h.bus.set_held_record(
        "claude",
        InboxHeld {
            owed: [owed].into(),
            ..Default::default()
        },
    );
    h.bus.fail_held_reads(hgl_ai_bridge::testing::SETTLE_TRIES);
    let (tx, j) = h.start(&["claude"]);
    paused_until("the owed decision is handled", || {
        h.bus.events(owed) == [Ev::Ack]
    })
    .await;

    let held = h.bus.push("claude", disk_notice());
    let unconfirmed = h.bus.push("claude", disk_notice());
    paused_until("both held", || {
        h.bus.progressed(held) && h.bus.progressed(unconfirmed)
    })
    .await;
    h.bus.lose_ack_reply(unconfirmed);
    let tick = h
        .bus
        .push("claude", message(Kind::Tick, "console", "tick checklist"));
    paused_until("the tick returns for the unconfirmed ack", || {
        h.bus.events(tick).iter().any(|e| matches!(e, Ev::Nak(_)))
    })
    .await;
    // Handles of both, buffered before the acks, arrive after them.
    h.bus.redeliver("claude", held, disk_notice());
    h.bus.redeliver("claude", unconfirmed, disk_notice());
    paused_until("the tick settles", || {
        h.bus.events(tick).last() == Some(&Ev::Ack)
    })
    .await;
    paused_until("the stale handle is acked", || {
        h.bus.events(held) == [Ev::Ack, Ev::Ack]
    })
    .await;
    paused_until("the record empties", || {
        h.bus.held_record("claude") == Some(InboxHeld::default())
    })
    .await;
    for (rec, acked) in h.bus.held_records("claude") {
        assert!(rec.held.is_disjoint(&acked), "{rec:?} after acks {acked:?}");
        assert!(rec.owed.is_disjoint(&acked), "{rec:?} after acks {acked:?}");
    }
    stop_paused(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn replacement_tick_only_settles_its_own_deferred_notes() {
    let mut h = harness();
    headless_controller(&mut h);
    let (tx, j) = h.start(&["claude"]);
    for seq in [1, 2] {
        h.bus.deliver_in_stream("claude", 10, seq, 1, disk_notice());
    }
    paused_until("old holds", || h.bus.progressed(1) && h.bus.progressed(2)).await;
    h.bus.fail_ack(1, 1);
    h.bus.deliver_in_stream("claude", 20, 2, 2, disk_notice());
    h.bus.deliver_in_stream(
        "claude",
        20,
        5,
        1,
        message(Kind::Tick, "console", "replacement tick"),
    );
    h.bus
        .until("tick outcome", || !h.bus.events(5).is_empty())
        .await;
    assert_eq!(h.bus.events(5), [Ev::Ack]);
    assert_eq!(h.bus.last_ack_attempt(1), None);
    assert_eq!(h.bus.last_ack_attempt(2), Some(2));
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].stdin.matches("work_root uses").count(), 1);
    stop_after_fetch(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn running_tick_cannot_settle_a_replacement_hold_at_the_same_sequence() {
    let mut h = harness();
    headless_controller(&mut h);
    let (started, gate) = h.gate_first_turn();
    let (tx, j) = h.start(&["claude"]);
    h.bus.deliver_in_stream("claude", 10, 1, 1, disk_notice());
    h.bus.wait_until(|| h.bus.progressed(1)).await;
    h.bus.deliver_in_stream(
        "claude",
        10,
        3,
        1,
        message(Kind::Tick, "console", "old tick"),
    );
    assert_eq!(started.next().await, "ready");
    h.bus.deliver_in_stream("claude", 20, 1, 2, disk_notice());
    h.bus.deliver_in_stream("claude", 20, 2, 1, disk_notice());
    h.bus.wait_until(|| h.bus.progressed(2)).await;
    gate.release();
    h.bus.deliver_in_stream(
        "claude",
        20,
        5,
        1,
        message(Kind::Tick, "console", "new tick"),
    );
    assert_eq!(h.bus.wait_settled(5).await, [Ev::Ack]);
    assert!(h.bus.events(3).is_empty());
    assert_eq!(h.bus.events(1), [Ev::Ack]);
    assert_eq!(h.bus.last_ack_attempt(1), Some(2));
    assert_eq!(h.bus.events(2), [Ev::Ack]);
    assert_eq!(
        h.calls("codex")[1].stdin.matches("work_root uses").count(),
        2
    );
    stop(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn a_running_tick_rechecks_the_broker_before_acknowledging_held_work() {
    let mut h = harness();
    headless_controller(&mut h);
    let (started, gate) = h.gate_first_turn();
    let (tx, j) = h.start(&["claude"]);
    h.bus.deliver_in_stream("claude", 10, 1, 1, disk_notice());
    h.bus.until("old hold", || h.bus.progressed(1)).await;
    h.bus
        .deliver_in_stream("claude", 10, 3, 1, message(Kind::Tick, "console", "tick"));
    assert_eq!(started.next().await, "ready");
    // Only a different seat has a delivery from the replacement stream.
    h.bus
        .deliver_in_stream("w1", 20, 7, 1, note(Kind::Note, "w1", 11, "new stream"));
    gate.release();
    h.bus
        .until("retired batch cleared", || {
            h.bus
                .held_record("claude")
                .is_some_and(|r| r.held.is_empty() && r.settling.is_empty())
        })
        .await;
    assert_eq!(h.bus.last_ack_attempt(1), None);
    assert!(h.bus.events(3).is_empty());
    stop_after_fetch(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn late_release_after_replacement_needs_the_original_delivery_stream() {
    use hgl_ai_bus::{InboxRelease, NoticeReason, PendingNotice, ReleaseDecision, ReleaseEntry};

    // An outgoing bridge finishes after stream 20 has already replaced 10.
    // Its last write may be entirely unstamped. Both times are late enough
    // to pass the old migration predicate, even for a reused sequence.
    for origin in [None, Some(10), Some(20)] {
        for floor in [false, true] {
            let mut h = harness();
            headless_controller(&mut h);
            let controller = seat("claude");
            if floor {
                // No delivery handle on this restart. Only the new floor
                // could release the waiting notice.
                h.bus
                    .deliver_in_stream("w1", 20, 7, 1, note(Kind::Note, "w1", 11, "new stream"));
                h.bus.set_ack_floor("claude", 6);
            } else {
                // Exercise dispatch even when startup reconciliation fails.
                h.bus.fail_settled_through(1);
                for seq in 4..=6 {
                    let body = format!("[coord] Alert: replacement work {seq}");
                    h.bus.deliver_in_stream(
                        "claude",
                        20,
                        seq,
                        1,
                        message(Kind::Note, "coord", &body),
                    );
                }
            }
            let now = chrono::Utc::now();
            let id = hgl_ai_proto::cannot_start_notice_id(&controller, &[5, 6]);
            let notice = PendingNotice {
                id: id.clone(),
                reason: NoticeReason::CannotStart,
                wait_for: [5, 6].into(),
                after_seq: 6,
                from: controller,
                task: None,
                body: "[bridge] cannot start: pending before replacement".into(),
                created_at: now,
            };
            let revision = h.bus.set_release_notice("claude", 0, notice.clone());
            let entry = |decision| ReleaseEntry {
                decision,
                decided_at: now,
            };
            h.bus.set_release_record(
                "claude",
                InboxRelease {
                    notes_stream: origin,
                    // 6 has only a notice wait, as after an interrupted chunk.
                    decisions: [
                        (4, entry(ReleaseDecision::Ack)),
                        (
                            5,
                            entry(ReleaseDecision::CannotStart {
                                notice_id: id.clone(),
                            }),
                        ),
                    ]
                    .into(),
                    notices: [(id, notice.meta(0, revision))].into(),
                    ..Default::default()
                },
            );
            let (tx, j) = h.start(&["claude"]);
            h.bus
                .until("release migration and slot cleanup", || {
                    h.bus
                        .release_record("claude")
                        .is_some_and(|r| r.notes_stream == Some(20) && r.is_empty())
                        && (floor || (4..=6).all(|seq| !h.bus.events(seq).is_empty()))
                })
                .await;
            stop_after_fetch(tx, j).await;
            let proved = origin == Some(20);
            assert!(!h.bus.release_notice_live("claude", 0));
            assert_eq!(
                h.bus.sent_containing(&notice.body).len(),
                usize::from(proved)
            );
            if !floor {
                for seq in 4..=6 {
                    let expected = if proved && seq != 4 {
                        Ev::Term
                    } else {
                        Ev::Ack
                    };
                    assert_eq!(h.bus.events(seq), [expected]);
                    let body = format!("replacement work {seq}");
                    assert_eq!(
                        h.calls("codex")
                            .iter()
                            .filter(|c| c.stdin.contains(&body))
                            .count(),
                        usize::from(!proved)
                    );
                }
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn lost_ack_before_replacement_does_not_block_or_settle_reused_sequence() {
    for (restart, stream) in [(true, 20), (false, 20), (true, 10)] {
        let mut h = harness();
        headless_controller(&mut h);
        let n = note(Kind::Note, "claude", 11, "[coord] Alert: controller work");
        h.bus.set_settled_through("claude", 0);
        h.bus.lose_ack_reply(4);
        let mut bridge = Some(h.start(&["claude"]));
        h.bus.deliver_in_stream("claude", 10, 4, 1, n.clone());
        h.bus
            .until("unconfirmed ACK persisted", || {
                h.bus.events(4) == [Ev::Ack]
                    && h.bus
                        .release_record("claude")
                        .is_some_and(|r| r.decisions.contains_key(&4))
            })
            .await;
        assert_eq!(
            h.bus.release_record("claude").unwrap().notes_stream,
            Some(10)
        );
        if restart {
            let (tx, j) = bridge.take().unwrap();
            stop_after_fetch(tx, j).await;
        }
        // No intervening floor confirmation. The replacement consumer's
        // floor cannot advance through 4 until this delivery runs.
        h.bus.deliver_in_stream("claude", stream, 4, 2, n);
        if restart {
            bridge = Some(h.start(&["claude"]));
        }
        h.bus
            .until("reused sequence settled", || {
                h.bus.events(4) == [Ev::Ack, Ev::Ack]
                    && h.bus.release_record("claude").is_some_and(|r| r.is_empty())
            })
            .await;
        assert_eq!(h.calls("codex").len(), if stream == 10 { 1 } else { 2 });
        assert_eq!(
            h.bus.release_record("claude").unwrap().notes_stream,
            Some(stream)
        );
        let (tx, j) = bridge.unwrap();
        stop_after_fetch(tx, j).await;
    }
}

#[tokio::test(start_paused = true)]
async fn lost_ack_floor_settles_only_the_buffered_delivery_generation() {
    let mut h = harness();
    headless_controller(&mut h);
    let n = note(Kind::Note, "claude", 11, "[coord] Alert: controller work");
    let (tx, j) = h.start(&["claude"]);
    h.bus
        .until("release fence", || h.bus.release_record("claude").is_some())
        .await;
    h.bus.hold_release_updates();
    h.bus.lose_ack_reply(4);
    h.bus.deliver_in_stream("claude", 10, 4, 1, n.clone());
    h.bus
        .until("decision awaiting persistence", || {
            h.bus.release_updates_held() == 1
        })
        .await;
    // Buffer a redelivery before the broker accepts the first ACK. The
    // consumer floor is the only confirmation the seat will get for it.
    h.bus.deliver_in_stream("claude", 10, 4, 2, n.clone());
    h.bus
        .until("redelivery fetched", || h.bus.queued("claude") == 0)
        .await;
    assert!(h.bus.events(4).is_empty());
    h.bus.set_settled_through("claude", 4);
    h.bus.release_release_updates();
    h.bus
        .until("buffered handle acknowledged", || {
            h.bus.events(4) == [Ev::Ack, Ev::Ack]
                && h.bus.release_record("claude").is_some_and(|r| r.is_empty())
        })
        .await;
    assert_eq!(h.calls("codex").len(), 1);
    h.bus.set_settled_through("claude", 0);
    h.bus.deliver_in_stream("claude", 20, 4, 1, n);
    h.bus
        .until("replacement acknowledged", || {
            h.bus.events(4) == [Ev::Ack, Ev::Ack, Ev::Ack]
        })
        .await;
    assert_eq!(h.calls("codex").len(), 2);
    stop_after_fetch(tx, j).await;
}

/// hgl-ai#764: a release decision must be persisted before the watchdog record drops the
/// delivery or settles it. If release writes are refused before a stop, the note stays
/// owed and replays cleanly after restart; if a release write's reply is lost after
/// committing, the restarted bridge honors the committed decision without replaying.
#[tokio::test(start_paused = true)]
async fn release_decision_must_persist_before_dropping_or_settling() {
    let mut h = harness();
    headless_controller(&mut h);
    let (tx, j) = h.start(&["claude"]);
    paused_until("bridge adopted and fenced its release record", || {
        h.bus
            .release_record("claude")
            .and_then(|rec| rec.fence)
            .is_some()
    })
    .await;
    // Now refuse release writes before the delivery arrives: turn runs, but the decision
    // cannot persist so the delivery stays owed and unacked.
    h.bus.refuse_release_records(true);
    let decision = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: persist first"),
    );
    paused_until("turn ran while release writes refused", || {
        h.calls("codex").len() == 1
    })
    .await;
    settle(Duration::from_millis(400)).await;
    assert!(
        h.bus.events(decision).is_empty(),
        "not acked while release decision is unpersisted"
    );
    assert!(
        h.bus
            .held_record("claude")
            .is_some_and(|rec| rec.owed.contains(&decision)),
        "still owed in watchdog record until release decision persists"
    );

    // Stop before the release decision ever commits: replays cleanly on restart.
    stop_paused(tx, j).await;
    h.bus.refuse_release_records(false);
    // Commit the release write but lose its reply, so the bridge never sees confirmation
    // and cannot ack before stopping.
    h.bus.lose_release_write_replies(usize::MAX);
    let (tx, j) = h.start(&["claude"]);
    paused_until("replayed once and committed release record", || {
        h.calls("codex").len() == 2
            && h.bus
                .release_record("claude")
                .is_some_and(|rec| rec.decisions.contains_key(&decision))
    })
    .await;
    assert!(
        !h.bus.events(decision).contains(&Ev::Ack),
        "not acked before confirmation"
    );
    stop_paused(tx, j).await;

    // On restart, the committed release decision is honored without a third turn.
    h.bus.lose_release_write_replies(0);
    let (tx, j) = h.start(&["claude"]);
    paused_until("acked from committed release decision", || {
        h.bus.events(decision).last() == Some(&Ev::Ack)
    })
    .await;
    assert_eq!(h.calls("codex").len(), 2, "no third turn");
    paused_until("release record empties", || {
        h.bus
            .release_record("claude")
            .is_some_and(|rec| rec.is_empty())
    })
    .await;
    stop_paused(tx, j).await;
}

/// r6 6159253333 (inbox_record.rs:307): a release decision whose ACK or TERM fails stays
/// pending across subsequent refreshes and restarts, and is retried on redelivery without
/// running the note again.
#[tokio::test(start_paused = true)]
async fn failed_ack_and_term_keep_their_decisions_across_refresh_and_restart() {
    // Part 1: failed ACK stays pending and retries on redelivery after restart.
    let mut h = harness();
    headless_controller(&mut h);
    let ack_note = message(Kind::Note, "coord", "[coord] Alert: ack fails once");
    let seq = h.bus.push("claude", ack_note.clone());
    h.bus.fail_ack(seq, 1);
    let (tx, j) = h.start(&["claude"]);
    paused_until("turn ran and ack failed once", || {
        h.calls("codex").len() == 1
            && h.bus
                .release_record("claude")
                .is_some_and(|rec| rec.decisions.contains_key(&seq))
    })
    .await;
    // Trigger an unrelated refresh (a held disk notice) to prove refresh never erases it.
    let unrelated = h.bus.push("claude", disk_notice());
    paused_until("unrelated note held and refreshed", || {
        h.bus
            .held_record("claude")
            .is_some_and(|rec| rec.held.contains(&unrelated))
    })
    .await;
    assert!(
        h.bus
            .release_record("claude")
            .is_some_and(|rec| rec.decisions.contains_key(&seq)),
        "failed ack decision survives refresh"
    );
    assert!(h.bus.events(seq).is_empty());
    stop_paused(tx, j).await;

    // Restart and redeliver `seq`: acks without running a second turn.
    h.bus.redeliver("claude", seq, ack_note);
    let (tx, j) = h.start(&["claude"]);
    paused_until("retried ack succeeds", || h.bus.events(seq) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 1, "no second turn on redelivery");
    paused_until("decision cleared after confirmed ack", || {
        h.bus
            .release_record("claude")
            .is_some_and(|rec| rec.is_empty())
    })
    .await;
    stop_paused(tx, j).await;

    // Part 2: failed TERM stays pending, sends no notice, and retries on redelivery.
    let mut h = harness();
    headless_controller(&mut h);
    h.opts
        .bins
        .insert(Runtime::Codex, h.bin.join("missing-codex"));
    let term_note = message(Kind::Note, "coord", "[coord] Alert: term fails once");
    let seq = h.bus.push("claude", term_note.clone());
    h.bus.fail_term(seq, 1);
    let (tx, j) = h.start(&["claude"]);
    paused_until("the turn could not start and term failed once", || {
        h.bus
            .release_record("claude")
            .is_some_and(|rec| rec.decisions.contains_key(&seq))
    })
    .await;
    let unrelated = h.bus.push("claude", disk_notice());
    paused_until("unrelated refresh after failed term", || {
        h.bus
            .held_record("claude")
            .is_some_and(|rec| rec.held.contains(&unrelated))
    })
    .await;
    assert!(h.bus.events(seq).is_empty());
    assert!(
        h.bus.sent_containing("cannot start a turn in").is_empty(),
        "no notice before term succeeds"
    );
    assert!(
        h.bus
            .release_record("claude")
            .is_some_and(|rec| rec.decisions.contains_key(&seq) && rec.notices.len() == 1),
        "failed term decision and pending notice survive refresh"
    );
    stop_paused(tx, j).await;

    h.bus.redeliver("claude", seq, term_note);
    let (tx, j) = h.start(&["claude"]);
    paused_until("retried term succeeds", || h.bus.events(seq) == [Ev::Term]).await;
    assert_eq!(h.calls("codex").len(), 0, "no turn after failed term");
    paused_until("the cannot-start notice sent once", || {
        h.bus.sent_containing("cannot start a turn in").len() == 1
    })
    .await;
    paused_until("release record empties", || {
        h.bus
            .release_record("claude")
            .is_some_and(|rec| rec.is_empty())
    })
    .await;
    stop_paused(tx, j).await;
}

/// r6 6159253333 (inbox_record.rs:376): a saved TERM decision and its pending notice
/// survive an unrelated tick settling first, and are carried out when the delayed
/// redelivery finally arrives.
#[tokio::test(start_paused = true)]
async fn delayed_saved_term_survives_an_unrelated_tick_settlement() {
    use hgl_ai_bus::{InboxRelease, NoticeReason, PendingNotice, ReleaseDecision, ReleaseEntry};

    let mut h = harness();
    headless_controller(&mut h);
    let delayed = 500u64;
    let notice_id = hgl_ai_proto::dead_letter_notice_id(&seat("claude"), delayed);
    let now = chrono::Utc::now();
    let notice = PendingNotice {
        id: notice_id.clone(),
        reason: NoticeReason::DeadLetter,
        wait_for: [delayed].into(),
        after_seq: delayed,
        from: seat("claude"),
        task: None,
        body: "[bridge] Dead letter: delayed failure".into(),
        created_at: now,
    };
    let slot_rev = h.bus.set_release_notice("claude", 0, notice.clone());
    h.bus.set_release_record(
        "claude",
        InboxRelease {
            notes_stream: Some(0),
            fence: None,
            decisions: [(
                delayed,
                ReleaseEntry {
                    decision: ReleaseDecision::DeadLetter {
                        notice_id: Some(notice_id.clone()),
                    },
                    decided_at: now,
                },
            )]
            .into(),
            notices: [(notice_id.clone(), notice.meta(0, slot_rev))].into(),
            reserved_slots: Default::default(),
            purge_slots: Default::default(),
        },
    );
    let (tx, j) = h.start(&["claude"]);
    // An unrelated held note and tick settle before `delayed` comes back.
    let held = h.bus.push("claude", disk_notice());
    paused_until("held", || h.bus.progressed(held)).await;
    let tick = h
        .bus
        .push("claude", message(Kind::Tick, "console", "tick checklist"));
    paused_until("unrelated tick settles", || {
        h.bus.events(tick) == [Ev::Ack] && h.bus.events(held) == [Ev::Ack]
    })
    .await;
    assert_eq!(h.calls("codex").len(), 1);
    assert!(
        h.bus.release_record("claude").is_some_and(
            |rec| rec.decisions.contains_key(&delayed) && rec.notices.contains_key(&notice_id)
        ),
        "tick settlement did not erase the saved TERM or its notice"
    );
    assert!(h.bus.sent_containing("[bridge] Dead letter:").is_empty());

    // Now the delayed delivery returns: terminated without a turn, notice delivered once.
    h.bus.redeliver(
        "claude",
        delayed,
        message(Kind::Note, "coord", "[coord] Alert: delayed note"),
    );
    paused_until("delayed delivery terminated", || {
        h.bus.events(delayed) == [Ev::Term]
    })
    .await;
    assert_eq!(h.calls("codex").len(), 1, "delayed delivery never ran");
    paused_until("delayed dead-letter notice sent", || {
        h.bus
            .sent_containing("[bridge] Dead letter: delayed failure")
            .len()
            == 1
    })
    .await;
    paused_until("release record empties", || {
        h.bus
            .release_record("claude")
            .is_some_and(|rec| rec.is_empty())
    })
    .await;
    stop_paused(tx, j).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cannot_start_waits_only_for_the_current_stream_across_restart() {
    for restart in [false, true] {
        let mut h = harness();
        headless_controller(&mut h);
        let (started, gate) = h.gate_first_turn();
        let (tx, j) = h.start(&["claude"]);
        let alert = |body| message(Kind::Note, "coord", body);
        h.bus
            .deliver_in_stream("claude", 10, 3, 1, alert("[coord] Alert: busy"));
        assert_eq!(started.next().await, "ready");

        // Both handles reach the same pending inbox turn before its binary disappears.
        h.bus
            .deliver_in_stream("claude", 10, 4, 1, alert("[coord] Alert: retired"));
        h.bus.until("old note buffered", || h.bus.admitted(4)).await;
        let current = alert("[coord] Alert: current");
        h.bus.deliver_in_stream("claude", 20, 1, 1, current.clone());
        h.bus.until("new note buffered", || h.bus.admitted(1)).await;
        let bin = h.bin.join("codex");
        let saved = h.bin.join("saved-codex");
        std::fs::rename(&bin, &saved).unwrap();
        if restart {
            h.bus.fail_term(1, usize::MAX);
        }
        gate.release();
        if restart {
            h.bus
                .until("cannot-start persisted", || {
                    h.bus
                        .release_record("claude")
                        .is_some_and(|r| r.decisions.contains_key(&1))
                })
                .await;
        } else {
            assert_eq!(h.bus.wait_settled(1).await, [Ev::Term]);
        }
        std::fs::rename(saved, bin).unwrap();
        let id = hgl_ai_proto::cannot_start_notice_id(&seat("claude"), &[1]);
        let index = if restart {
            assert!(h.bus.events(1).is_empty());
            assert!(h.bus.sent_containing("cannot start a turn in").is_empty());
            h.bus.release_record("claude").unwrap()
        } else {
            h.bus
                .release_records("claude")
                .into_iter()
                .find(|r| r.decisions.contains_key(&1))
                .unwrap()
        };
        assert_eq!(index.notes_stream, Some(20));
        assert_eq!(index.notices.len(), 1);
        assert_eq!(index.notices[&id].wait_for, [1].into());
        assert_eq!(index.notices[&id].after_seq, 1);
        assert!(
            index
                .decision_for(hgl_ai_bus::DeliveryStamp {
                    stream_created: 20,
                    seq: 4
                })
                .is_none()
        );
        let (tx, j) = if restart {
            stop(tx, j).await;
            h.bus.fail_term(1, 0);
            h.bus.deliver_in_stream("claude", 20, 1, 2, current);
            h.start(&["claude"])
        } else {
            (tx, j)
        };
        h.bus
            .until("current TERM and notice cleared", || {
                h.bus.events(1).contains(&Ev::Term)
                    && h.bus.release_record("claude").is_some_and(|r| r.is_empty())
            })
            .await;
        let notices = h.bus.sent_containing("cannot start a turn in");
        assert_eq!(notices.len(), 1);
        assert!(notices[0].body.contains("seq 1 "));
        assert!(!notices[0].body.contains("seq 4 "));
        assert!(h.bus.events(4).is_empty());
        h.bus
            .deliver_in_stream("claude", 20, 4, 1, alert("[coord] Alert: unrelated"));
        assert_eq!(h.bus.wait_settled(4).await, [Ev::Ack]);
        stop(tx, j).await;
        assert_eq!(
            h.calls("codex")
                .iter()
                .filter(|c| c.stdin.contains("Alert: unrelated"))
                .count(),
            1
        );
    }
}

/// r6 6159253333 (inbox_record.rs:46): `CannotStart` stays distinct from `DeadLetter`
/// across failed release writes, partial termination and restart. No notice is sent while
/// any delivery sharing it remains unterminated, and after restart the matching
/// cannot-start notice (never a dead-letter notice) is delivered once with a stable ID.
#[tokio::test(start_paused = true)]
async fn cannot_start_stays_distinct_from_dead_letter_across_restart_and_partial_term() {
    let mut h = harness();
    headless_controller(&mut h);
    h.opts
        .bins
        .insert(Runtime::Codex, h.bin.join("missing-codex"));
    let dropped = |h: &H| h.bus.sent_containing("cannot start a turn in").len();
    let dead_letters = |h: &H| h.bus.sent_containing("[bridge] Dead letter:").len();

    let n1_msg = message(Kind::Note, "coord", "[coord] Alert: cannot start one");
    let n2_msg = message(Kind::Note, "coord", "[coord] Alert: cannot start two");
    let n1 = h.bus.push("claude", n1_msg);
    let n2 = h.bus.push("claude", n2_msg.clone());
    h.bus.refuse_release_records(true);
    let (tx, j) = h.start(&["claude"]);
    paused_until("both notes queued and owed", || {
        h.bus
            .held_record("claude")
            .is_some_and(|rec| rec.owed.contains(&n1) && rec.owed.contains(&n2))
    })
    .await;
    settle(Duration::from_millis(400)).await;
    assert!(h.bus.events(n1).is_empty() && h.bus.events(n2).is_empty());
    assert_eq!(dropped(&h), 0, "no notice while release writes refused");

    // Allow release persistence, but fail termination of `n2` once so only `n1` settles.
    h.bus.fail_term(n2, 1);
    h.bus.refuse_release_records(false);
    paused_until("first note terminated while second stays pending", || {
        h.bus.events(n1) == [Ev::Term]
            && h.bus.release_record("claude").is_some_and(|rec| {
                !rec.decisions.contains_key(&n1)
                    && rec.decisions.contains_key(&n2)
                    && rec.notices.values().any(|n| {
                        n.reason == hgl_ai_bus::NoticeReason::CannotStart
                            && n.wait_for.len() == 1
                            && n.wait_for.contains(&n2)
                    })
            })
    })
    .await;
    assert!(h.bus.events(n2).is_empty());
    assert_eq!(
        dropped(&h),
        0,
        "notice waits for all deliveries to terminate"
    );
    assert_eq!(dead_letters(&h), 0);
    stop_paused(tx, j).await;

    // Restart and redeliver `n2`: finishes terminating and sends the cannot-start notice,
    // never a dead-letter notice.
    h.bus.redeliver("claude", n2, n2_msg);
    let (tx, j) = h.start(&["claude"]);
    paused_until("second note terminated after restart", || {
        h.bus.events(n2) == [Ev::Term]
    })
    .await;
    paused_until("cannot-start notice sent once", || dropped(&h) == 1).await;
    assert_eq!(dead_letters(&h), 0, "never misclassified as dead letter");
    let want_id = hgl_ai_proto::cannot_start_notice_id(&seat("claude"), &[n1, n2]);
    assert!(
        h.bus
            .sent_id_calls()
            .iter()
            .any(|(id, n)| id == &want_id && n.body.contains("cannot start a turn in")),
        "stable cannot-start message ID"
    );
    paused_until("release record empties", || {
        h.bus
            .release_record("claude")
            .is_some_and(|rec| rec.is_empty())
    })
    .await;
    stop_paused(tx, j).await;
}

/// r6 6159253333 (inbox_record.rs:314): pending dead-letter and cannot-start notices stay
/// persisted across termination, failed sends, lost send replies and restarts, reusing
/// the same stable message ID until publication is confirmed. A post-term release-write
/// failure before a crash is reconciled via the consumer's `ack_floor` on restart.
#[tokio::test(start_paused = true)]
async fn pending_notices_survive_failed_send_lost_reply_and_restart_with_stable_id() {
    // Part 1: a cannot-start TERM succeeds while send fails; restart recovers and sends once.
    let mut h = harness();
    headless_controller(&mut h);
    h.opts
        .bins
        .insert(Runtime::Codex, h.bin.join("missing-codex"));
    h.bus.fail_sends(Kind::Note, usize::MAX as u64);
    let failing = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: send fails after term"),
    );
    let (tx, j) = h.start(&["claude"]);
    paused_until("terminated with the pending notice persisted", || {
        h.bus.events(failing) == [Ev::Term]
            && h.bus.release_record("claude").is_some_and(|rec| {
                rec.decisions.is_empty()
                    && rec.notices.len() == 1
                    && rec.notices.values().all(|n| n.wait_for.is_empty())
            })
    })
    .await;
    assert!(h.bus.sent_containing("cannot start a turn in").is_empty());
    stop_paused(tx, j).await;

    // Restart with sends working: notice is recovered at startup with no redelivery.
    h.bus.fail_sends(Kind::Note, 0);
    let (tx, j) = h.start(&["claude"]);
    paused_until("the notice recovered after restart", || {
        h.bus.sent_containing("cannot start a turn in").len() == 1
    })
    .await;
    let dl_id = hgl_ai_proto::cannot_start_notice_id(&seat("claude"), &[failing]);
    let dl_calls: Vec<_> = h
        .bus
        .sent_id_calls()
        .into_iter()
        .filter(|(id, _)| id == &dl_id)
        .collect();
    assert!(dl_calls.len() >= 2, "retried with stable ID: {dl_calls:?}");
    paused_until("release record empties", || {
        h.bus
            .release_record("claude")
            .is_some_and(|rec| rec.is_empty())
    })
    .await;
    stop_paused(tx, j).await;

    // Part 2: cannot-start notice whose first send commits on the hub but loses its reply
    // is reconciled via `retained_note` on retry without publishing a duplicate.
    let mut h = harness();
    headless_controller(&mut h);
    h.opts
        .bins
        .insert(Runtime::Codex, h.bin.join("missing-codex"));
    h.bus.lose_send_reply(Kind::Note, 1);
    let missing = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: lost send reply"),
    );
    let (tx, j) = h.start(&["claude"]);
    paused_until("terminated and reconciled lost send reply", || {
        h.bus.events(missing) == [Ev::Term]
            && h.bus
                .release_record("claude")
                .is_some_and(|rec| rec.is_empty())
    })
    .await;
    let cs_id = hgl_ai_proto::cannot_start_notice_id(&seat("claude"), &[missing]);
    let cs_calls: Vec<_> = h
        .bus
        .sent_id_calls()
        .into_iter()
        .filter(|(id, _)| id == &cs_id)
        .collect();
    assert_eq!(
        cs_calls.len(),
        1,
        "reconciled prior commit via retained_note without resending"
    );
    assert_eq!(
        h.bus.sent_containing("cannot start a turn in").len(),
        1,
        "exactly one notice delivered"
    );
    stop_paused(tx, j).await;

    // Part 3: TERM succeeded on the hub, post-term release write failed before crash;
    // on restart, consumer `ack_floor` reconciles `seq` and delivers the pending notice.
    let mut h = harness();
    headless_controller(&mut h);
    let settled = 77u64;
    let id = hgl_ai_proto::dead_letter_notice_id(&seat("claude"), settled);
    let now = chrono::Utc::now();
    let notice = hgl_ai_bus::PendingNotice {
        id: id.clone(),
        reason: hgl_ai_bus::NoticeReason::DeadLetter,
        wait_for: [settled].into(),
        after_seq: settled,
        from: seat("claude"),
        task: None,
        body: "[bridge] Dead letter: settled before crash".into(),
        created_at: now,
    };
    let slot_rev = h.bus.set_release_notice("claude", 0, notice.clone());
    h.bus.set_release_record(
        "claude",
        hgl_ai_bus::InboxRelease {
            notes_stream: Some(0),
            fence: None,
            decisions: [(
                settled,
                hgl_ai_bus::ReleaseEntry {
                    decision: hgl_ai_bus::ReleaseDecision::DeadLetter {
                        notice_id: Some(id.clone()),
                    },
                    decided_at: now,
                },
            )]
            .into(),
            notices: [(id, notice.meta(0, slot_rev))].into(),
            reserved_slots: Default::default(),
            purge_slots: Default::default(),
        },
    );
    h.bus.set_settled_through("claude", settled);
    let (tx, j) = h.start(&["claude"]);
    paused_until("reconciled via ack_floor and sent notice", || {
        h.bus
            .sent_containing("[bridge] Dead letter: settled before crash")
            .len()
            == 1
            && h.bus
                .release_record("claude")
                .is_some_and(|rec| rec.is_empty())
    })
    .await;
    stop_paused(tx, j).await;
}

/// r6 6159253333: the notice for notes that cannot start is sent once they are
/// terminated, matching what happened.
#[tokio::test(start_paused = true)]
async fn a_cannot_start_notice_follows_termination() {
    let mut h = harness();
    headless_controller(&mut h);
    h.opts
        .bins
        .insert(Runtime::Codex, h.bin.join("missing-codex"));
    let dropped = |h: &H| h.bus.sent_containing("cannot start a turn in").len();
    let note = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: cannot start"),
    );
    h.bus.fail_removal(note, usize::MAX);
    let (tx, j) = h.start(&["claude"]);
    paused_until("the note is listed as owed", || {
        h.bus
            .held_record("claude")
            .is_some_and(|rec| rec.owed.contains(&note))
    })
    .await;
    settle(Duration::from_millis(800)).await;
    assert!(
        h.bus.events(note).is_empty(),
        "not terminated before the record"
    );
    assert_eq!(dropped(&h), 0, "no notice before termination");
    h.bus.fail_removal(note, 0);
    paused_until("terminated", || h.bus.events(note) == [Ev::Term]).await;
    paused_until("told once", || dropped(&h) == 1).await;
    stop_paused(tx, j).await;
}

/// r6 6158102452 and 6159253333: an adopted restart date is retired with its own
/// delivery. A tick that settles first leaves it, and it lasts until the delayed
/// redelivery is handled.
#[tokio::test(start_paused = true)]
async fn adopted_restart_dates_retire_with_their_own_delivery() {
    use hgl_ai_bus::InboxHeld;

    let mut h = harness();
    headless_controller(&mut h);
    let former = 500;
    h.bus.set_held_record(
        "claude",
        InboxHeld {
            held: [former].into(),
            ..Default::default()
        },
    );
    let (tx, j) = h.start(&["claude"]);
    paused_until("the previous hold is adopted", || {
        h.bus
            .held_records("claude")
            .first()
            .is_some_and(|(rec, _)| rec.settling.contains_key(&former))
    })
    .await;
    let restart = h.bus.held_records("claude")[0].0.settling[&former];
    // An unrelated tick settles before the former hold comes back.
    let held = h.bus.push("claude", disk_notice());
    paused_until("held", || h.bus.progressed(held)).await;
    let tick = h
        .bus
        .push("claude", message(Kind::Tick, "console", "tick checklist"));
    paused_until("the tick settles", || {
        h.bus.events(tick) == [Ev::Ack] && h.bus.events(held) == [Ev::Ack]
    })
    .await;
    paused_until("the restart date stands", || {
        h.bus
            .held_record("claude")
            .is_some_and(|rec| rec.settling.get(&former) == Some(&restart))
    })
    .await;
    // The former hold returns as a decision, runs, and only then is its date retired.
    h.bus.redeliver(
        "claude",
        former,
        message(Kind::Note, "coord", "[coord] Alert: forwarded now"),
    );
    paused_until("handled", || h.bus.events(former) == [Ev::Ack]).await;
    for (rec, acked) in h.bus.held_records("claude") {
        if acked.contains(&held) && !acked.contains(&former) {
            assert_eq!(rec.settling.get(&former), Some(&restart), "{rec:?}");
        }
    }
    paused_until("retired after its ack", || {
        h.bus
            .held_record("claude")
            .is_some_and(|rec| !rec.settling.contains_key(&former))
    })
    .await;
    stop_paused(tx, j).await;
}

/// r6 6159253333: a legal record near the KV limit, mostly owed sequences, keeps its
/// hold's restart date on adoption. The record lists only the oldest owed deliveries.
#[tokio::test(start_paused = true)]
async fn a_near_limit_mixed_record_keeps_its_restart_date() {
    use hgl_ai_bus::InboxHeld;

    let mut h = harness();
    headless_controller(&mut h);
    let hold = 1_000_000_000u64;
    let previous = InboxHeld {
        held: [hold].into(),
        owed: (1..=95_321u64).map(|i| hold + i * 3).collect(),
        ..Default::default()
    };
    let size = serde_json::to_string(&previous).unwrap().len();
    assert!(
        size > hgl_ai_bus::MAX_VALUE_BYTES - 16_384 && size <= hgl_ai_bus::MAX_VALUE_BYTES,
        "{size}"
    );
    h.bus.set_held_record("claude", previous);
    let (tx, j) = h.start(&["claude"]);
    paused_until("adopted", || !h.bus.held_records("claude").is_empty()).await;
    let adopted = h.bus.held_records("claude")[0].0.clone();
    assert!(
        adopted.settling.contains_key(&hold),
        "the restart date stands"
    );
    assert!(adopted.owed.len() <= 1024, "{}", adopted.owed.len());
    assert_eq!(
        adopted.owed.first(),
        Some(&(hold + 3)),
        "the oldest owed are kept"
    );
    assert!(serde_json::to_string(&adopted).unwrap().len() < hgl_ai_bus::MAX_VALUE_BYTES);
    stop_paused(tx, j).await;
}

/// r6 6160003185: an adopted delivery acked directly (here a note of a task that has
/// since ended, acked as moot) retires its restart date once the ack is confirmed. An
/// unconfirmed ack keeps it.
#[tokio::test(start_paused = true)]
async fn a_confirmed_direct_ack_retires_an_adopted_date() {
    use hgl_ai_bridge::bus::TaskBus;
    use hgl_ai_bus::InboxHeld;

    let mut h = harness();
    headless_controller(&mut h);
    let confirmed = h.bus.push("claude", note(Kind::Note, "claude", 7, "moot"));
    let unconfirmed = h
        .bus
        .push("claude", note(Kind::Note, "claude", 7, "moot, reply lost"));
    let task = TaskKey {
        repo: "demo".into(),
        issue: 7,
    };
    h.bus
        .ended_put(&seat("claude"), &task, unconfirmed + 100)
        .await
        .unwrap();
    h.bus.set_held_record(
        "claude",
        InboxHeld {
            held: [confirmed, unconfirmed].into(),
            ..Default::default()
        },
    );
    h.bus.lose_ack_reply(unconfirmed);
    let (tx, j) = h.start(&["claude"]);
    paused_until("both acked directly", || {
        h.bus.events(confirmed) == [Ev::Ack] && h.bus.events(unconfirmed) == [Ev::Ack]
    })
    .await;
    paused_until("the confirmed one's date is retired", || {
        h.bus.held_record("claude").is_some_and(|rec| {
            !rec.settling.contains_key(&confirmed) && rec.settling.contains_key(&unconfirmed)
        })
    })
    .await;
    stop_paused(tx, j).await;
}

/// r6 6160003185: a legal record whose settling entries fill it keeps every date when a
/// restart adopts its hold. The dates merge onto the latest, so none moves earlier.
#[tokio::test(start_paused = true)]
async fn a_record_full_of_settling_dates_keeps_them_on_adoption() {
    use hgl_ai_bus::InboxHeld;

    let mut h = harness();
    headless_controller(&mut h);
    let before = chrono::Utc::now() - chrono::Duration::minutes(30);
    let base = 1_000_000_000u64;
    let record = |count: u64| InboxHeld {
        held: [base].into(),
        owed: [base + 1].into(),
        settling: (1..=count)
            .map(|i| (base + 1 + i * 10_007, before))
            .collect(),
    };
    // The largest such record the KV value limit allows.
    let (mut lo, mut hi) = (1u64, 400_000u64);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if serde_json::to_string(&record(mid)).unwrap().len() <= hgl_ai_bus::MAX_VALUE_BYTES {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let previous = record(lo);
    let size = serde_json::to_string(&previous).unwrap().len();
    assert!(size > hgl_ai_bus::MAX_VALUE_BYTES - 16, "{size}");
    h.bus.set_held_record("claude", previous.clone());
    let (tx, j) = h.start(&["claude"]);
    paused_until("adopted", || !h.bus.held_records("claude").is_empty()).await;
    let adopted = h.bus.held_records("claude")[0].0.clone();
    assert!(serde_json::to_string(&adopted).unwrap().len() <= hgl_ai_bus::MAX_VALUE_BYTES);
    assert_eq!(
        adopted.settling.len(),
        previous.settling.len() + 1,
        "every date kept, the hold's added"
    );
    for (seq, at) in &previous.settling {
        assert!(adopted.settling[seq] >= *at, "{seq} moved earlier");
    }
    assert!(adopted.settling[&base] >= before);
    stop_paused(tx, j).await;
}

/// r6 receipt 15704: when a task's end stops a turn that then fails, the notes sent
/// before the end are acked through the record. The next record retires the adopted
/// note's restart date.
#[tokio::test(start_paused = true)]
async fn a_failed_turn_stopped_by_its_end_retires_the_adopted_date() {
    use hgl_ai_bus::InboxHeld;

    let mut h = harness();
    headless_controller(&mut h);
    // The turn fails on its own once the trigger appears.
    let fail = h.calls.join("fail");
    h.script(
        "codex",
        &format!(
            "while [ ! -e '{}' ]; do sleep 0.05; done\nexit 9",
            fail.display()
        ),
    );
    let assign = h
        .bus
        .push("claude", note(Kind::Assign, "claude", 7, "work"));
    h.bus.set_held_record(
        "claude",
        InboxHeld {
            held: [assign].into(),
            ..Default::default()
        },
    );
    let (tx, j) = h.start(&["claude"]);
    paused_until("the adopted note's turn runs", || {
        h.calls("codex").len() == 1
    })
    .await;
    assert!(
        h.bus
            .held_record("claude")
            .is_some_and(|rec| rec.settling.contains_key(&assign)),
        "adopted with its restart date"
    );
    // The end is held in its lookup while the turn fails, so the bridge finds a failed
    // turn when it acts on the end.
    h.bus.delay_ended_reads(Duration::from_secs(1));
    let closed = h
        .bus
        .push("claude", note(Kind::Closed, "claude", 7, "closed"));
    settle(Duration::from_millis(200)).await;
    std::fs::write(&fail, "").unwrap();
    paused_until("the stopped turn's note is acked", || {
        h.bus.events(assign) == [Ev::Ack]
    })
    .await;
    paused_until("the end is handled", || {
        h.bus.events(closed).last() == Some(&Ev::Ack)
    })
    .await;
    let records = h.bus.held_records("claude");
    let after = records
        .iter()
        .position(|(_, acked)| acked.contains(&assign))
        .expect("a record after the ack");
    for (rec, _) in &records[after..] {
        assert!(
            !rec.settling.contains_key(&assign),
            "the date is retired: {rec:?}"
        );
    }
    stop_paused(tx, j).await;
}

/// On live JetStream the held delivery stays unacknowledged and recorded, across a bridge
/// restart, until a tick turn succeeds. That acknowledges it and clears the record and
/// the pending state.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_tick_acks_the_held_delivery_and_clears_its_pending_state() {
    let Some(hub) = super::priority::LiveHub::start() else {
        panic!("controller-delivery-integration requires nats-server on PATH");
    };
    let seed = hgl_ai_bus::generate_release_seed();
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap()
        .with_release_signer_seed(&seed)
        .unwrap();
    bus.provision().await.unwrap();
    let mut h = harness();
    headless_controller(&mut h);
    let controller = seat("claude");
    let bridge = h.bridge(&h.cfg, bus);
    let bus = bridge.bus();
    let start = |bridge: Arc<hgl_ai_bridge::Bridge<hgl_ai_bus::Bus>>| {
        let (tx, rx) = watch::channel(RunState::Serving);
        let only = [controller.clone()];
        (tx, tokio::spawn(async move { bridge.run(&only, rx).await }))
    };
    async fn until<F: std::future::Future<Output = bool>>(what: &str, f: impl Fn() -> F) {
        let end = std::time::Instant::now() + Duration::from_secs(20);
        while !f().await {
            assert!(
                std::time::Instant::now() < end,
                "timed out waiting for: {what}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let record = async || bus.inbox_held(&controller).await.unwrap().0;

    let (tx, run) = start(bridge.clone());
    let held = bus.send(&disk_notice()).await.unwrap().seq;
    until("the delivery is recorded as held", || async {
        record().await.held.contains(&held)
    })
    .await;
    // The bridge's own startup notice may be held beside it.
    let recorded = record().await;
    let unacked = bus.oldest_inbox_note(&controller).await.unwrap();
    assert_eq!(unacked.map(|n| n.seq), recorded.held.first().copied());
    assert_eq!(
        bus.oldest_waiting_note(&controller).await.unwrap(),
        None,
        "nothing is owed while the delivery waits for its tick"
    );

    // Restart: the new bridge holds the redelivered original again.
    stop(tx, run).await;
    assert!(record().await.held.contains(&held), "held across the stop");
    let (tx, run) = start(
        h.bridge(
            &h.cfg,
            hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
                .await
                .unwrap()
                .with_release_signer_seed(&seed)
                .unwrap(),
        ),
    );
    until("the restarted bridge holds it again", || async {
        let rec = record().await;
        rec.held.contains(&held) && rec.settling.is_empty()
    })
    .await;
    assert_eq!(bus.oldest_waiting_note(&controller).await.unwrap(), None);
    assert!(h.calls("codex").is_empty());

    let tick = bus
        .send(&message(Kind::Tick, "console", "tick checklist"))
        .await
        .unwrap()
        .seq;
    // A notice the restarted bridge publishes after the tick waits for the next one.
    until("the tick acknowledges every delivery up to it", || async {
        bus.oldest_inbox_note(&controller)
            .await
            .unwrap()
            .is_none_or(|n| n.seq > tick)
    })
    .await;
    until("the record lists nothing up to the tick", || async {
        let rec = record().await;
        rec.held.range(..=tick).next().is_none() && rec.settling.is_empty() && rec.owed.is_empty()
    })
    .await;
    assert_eq!(
        bus.oldest_waiting_note(&controller).await.unwrap(),
        None,
        "nothing is owed"
    );
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 1, "only the tick woke the controller");
    let (_, deferred) = calls[0]
        .stdin
        .split_once("Deferred until this tick.")
        .unwrap();
    assert!(deferred.contains(&format!("(seq {held},")));
    assert!(calls[0].stdin.contains(&format!("(seq {tick},")));
    stop(tx, run).await;
}

/// r6 6159253333: a release decision in a record written by the previous revision is
/// ignored. The note it names runs as any other (live JetStream).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_an_old_release_marker_does_not_suppress_the_note() {
    let Some(hub) = super::priority::LiveHub::start() else {
        panic!("controller-delivery-integration requires nats-server on PATH");
    };
    let seed = hgl_ai_bus::generate_release_seed();
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap()
        .with_release_signer_seed(&seed)
        .unwrap();
    bus.provision().await.unwrap();
    let mut h = harness();
    headless_controller(&mut h);
    let controller = seat("claude");
    let decision = bus
        .send(&message(Kind::Note, "coord", "[coord] Alert: must run"))
        .await
        .unwrap()
        .seq;
    let old = format!(r#"{{"released":{{"{decision}":"term"}},"owed":[{decision}]}}"#);
    bus.state_put(&hgl_ai_bus::inbox_held_key(&controller), &old)
        .await
        .unwrap();
    let bridge = h.bridge(&h.cfg, bus);
    let bus = bridge.bus();
    let (tx, rx) = watch::channel(RunState::Serving);
    let run = tokio::spawn({
        let bridge = bridge.clone();
        let only = [controller.clone()];
        async move { bridge.run(&only, rx).await }
    });
    eventually("the note runs", || {
        h.calls("codex")
            .iter()
            .any(|c| c.stdin.contains("[coord] Alert: must run"))
    })
    .await;
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while bus
        .oldest_inbox_note(&controller)
        .await
        .unwrap()
        .is_some_and(|n| n.seq <= decision)
    {
        assert!(std::time::Instant::now() < end, "the note was never acked");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop(tx, run).await;
}

/// hgl-ai#764 (live JetStream): durable release decisions and pending notices survive a
/// restart, reconcile prior publication via `HGL_NOTES` retention, and reject unsigned
/// or forged records.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_durable_release_decisions_and_notices_recover_on_jetstream() {
    Box::pin(check_release_restart(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_late_legacy_release_cannot_settle_replacement_on_jetstream() {
    Box::pin(check_release_restart(true)).await;
}

async fn check_release_restart(late_legacy: bool) {
    use hgl_ai_bus::{InboxRelease, NoticeReason, PendingNotice, ReleaseDecision, ReleaseEntry};

    let Some(hub) = super::priority::LiveHub::start() else {
        panic!("controller-delivery-integration requires nats-server on PATH");
    };
    let seed = hgl_ai_bus::generate_release_seed();
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap()
        .with_release_signer_seed(&seed)
        .unwrap();
    bus.provision().await.unwrap();
    let mut h = harness();
    headless_controller(&mut h);
    let controller = seat("claude");

    // 1. Seed a saved Ack decision and two pending notices (one already committed to
    //    HGL_NOTES just before crash, one unsent).
    let stream = bus.notes_created().await.unwrap();
    if late_legacy {
        // The old controller received two notes on A. It finishes and
        // writes its signed legacy index only after B has reused both IDs.
        for seq in 1..=2 {
            let old = message(
                Kind::Note,
                "coord",
                &format!("[coord] Alert: retired {seq}"),
            );
            assert_eq!(bus.send(&old).await.unwrap().seq, seq);
        }
        let client = async_nats::ConnectOptions::new()
            .token(hub.token.clone())
            .connect(&hub.url)
            .await
            .unwrap();
        let js = async_nats::jetstream::new(client);
        let old = js.get_stream(hgl_ai_proto::STREAM_NOTES).await.unwrap();
        js.delete_stream(hgl_ai_proto::STREAM_NOTES).await.unwrap();
        js.create_stream(old.cached_info().config.clone())
            .await
            .unwrap();
        assert_ne!(stream, bus.notes_created().await.unwrap());
    }
    let handled = bus
        .send(&message(
            Kind::Note,
            "coord",
            "[coord] Alert: already handled",
        ))
        .await
        .unwrap()
        .seq;
    let replacement = "[coord] Alert: replacement for retired TERM";
    let last = if late_legacy {
        assert_eq!(handled, 1);
        let note = message(Kind::Note, "coord", replacement);
        let seq = bus.send(&note).await.unwrap().seq;
        assert_eq!(seq, 2);
        seq
    } else {
        handled
    };
    let notice_id = hgl_ai_proto::dead_letter_notice_id(&controller, 999);
    let body = "[bridge] Dead letter: recovered on live JetStream".to_string();
    let mut pre = Note::new(
        controller.clone(),
        controller.clone(),
        Kind::Note,
        body.clone(),
    );
    pre.created_at = hgl_ai_proto::utc_now_stamp();
    let first_receipt = bus.send_with_id(&pre, &notice_id).await.unwrap();
    assert!(!first_receipt.duplicate);
    let unsent_id = hgl_ai_proto::cannot_start_notice_id(&controller, &[998]);
    let unsent_body = "[bridge] host/claude: cannot start recovered live".to_string();
    let now = chrono::Utc::now();
    let pre_notice = PendingNotice {
        id: notice_id.clone(),
        reason: NoticeReason::DeadLetter,
        wait_for: Default::default(),
        after_seq: handled,
        from: controller.clone(),
        task: None,
        body: body.clone(),
        created_at: now,
    };
    let unsent_notice = PendingNotice {
        id: unsent_id.clone(),
        reason: NoticeReason::CannotStart,
        wait_for: Default::default(),
        after_seq: handled,
        from: controller.clone(),
        task: None,
        body: unsent_body.clone(),
        created_at: now,
    };
    let pre_rev = bus
        .inbox_release_notice_put(&controller, 0, 0, &pre_notice)
        .await
        .unwrap();
    let unsent_rev = bus
        .inbox_release_notice_put(&controller, 1, 0, &unsent_notice)
        .await
        .unwrap();
    let mut seeded = InboxRelease {
        notes_stream: (!late_legacy).then_some(stream),
        fence: None,
        decisions: [(
            handled,
            ReleaseEntry {
                decision: ReleaseDecision::Ack,
                decided_at: now,
            },
        )]
        .into(),
        notices: [
            (notice_id.clone(), pre_notice.meta(0, pre_rev)),
            (unsent_id.clone(), unsent_notice.meta(1, unsent_rev)),
        ]
        .into(),
        reserved_slots: Default::default(),
        purge_slots: Default::default(),
    };
    let stale_body = "[bridge] Dead letter: retired TERM";
    if late_legacy {
        let id = hgl_ai_proto::dead_letter_notice_id(&controller, last);
        let notice = PendingNotice {
            id: id.clone(),
            wait_for: [last].into(),
            after_seq: last,
            body: stale_body.into(),
            ..pre_notice
        };
        let rev = bus
            .inbox_release_notice_put(&controller, 2, 0, &notice)
            .await
            .unwrap();
        seeded.notices.insert(id.clone(), notice.meta(2, rev));
        seeded.decisions.insert(
            last,
            ReleaseEntry {
                decision: ReleaseDecision::DeadLetter {
                    notice_id: Some(id),
                },
                decided_at: now,
            },
        );
    }
    bus.inbox_release_update(&controller, &seeded, 0)
        .await
        .unwrap();

    let bridge = h.bridge(&h.cfg, bus);
    let bus = bridge.bus();
    let (tx, rx) = watch::channel(RunState::Serving);
    let run = tokio::spawn({
        let bridge = bridge.clone();
        let only = [controller.clone()];
        async move { bridge.run(&only, rx).await }
    });
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while !bus
        .inbox_release_get(&controller)
        .await
        .unwrap()
        .0
        .is_empty()
    {
        assert!(
            std::time::Instant::now() < end,
            "release record never cleared: {:?}",
            bus.inbox_release_get(&controller).await.unwrap()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    while bus
        .oldest_inbox_note(&controller)
        .await
        .unwrap()
        .is_some_and(|n| n.seq <= last)
    {
        assert!(
            std::time::Instant::now() < end,
            "handled note never settled"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for body in ["[coord] Alert: already handled", replacement] {
        assert_eq!(
            h.calls("codex")
                .iter()
                .filter(|c| c.stdin.contains(body))
                .count(),
            usize::from(late_legacy),
            "{body}"
        );
    }
    let stream_notes = bus
        .read_notes(
            std::slice::from_ref(&controller),
            1,
            100,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(
        stream_notes
            .iter()
            .filter(|n| n.note.body.trim_end() == body)
            .count(),
        1,
        "recovered dead-letter notice reconciled to exactly 1 on stream"
    );
    assert_eq!(
        stream_notes
            .iter()
            .filter(|n| n.note.body.trim_end() == unsent_body)
            .count(),
        1,
        "unsent cannot-start notice published once after restart"
    );
    assert!(
        !stream_notes
            .iter()
            .any(|n| n.note.body.contains(stale_body))
    );
    assert!(
        !bus.inbox_release_notice_state(&controller, 2)
            .await
            .unwrap()
            .0
    );
    stop(tx, run).await;
}

#[tokio::test(start_paused = true)]
async fn restart_keeps_deferred_originals_for_the_tick_and_counts_actual_wakes() {
    let mut h = harness();
    headless_controller(&mut h);

    let digest = h.bus.push(
        "claude",
        message(
            Kind::Note,
            "coord",
            "[coord] Review routing\n\n- digest content",
        ),
    );
    let triage = h
        .bus
        .push("claude", message(Kind::Done, "w1", "build watch completed"));
    let disk = h.bus.push(
        "claude",
        message(
            Kind::Note,
            "bridge-host",
            "[bridge] bridge-host: work_root uses 2 GB, 100 GB free (min 20); 2 trees.",
        ),
    );
    let mut waiting = vec![digest, triage, disk];
    for (kind, action) in [(Kind::Ready, "review"), (Kind::Receipt, "candidate")] {
        let seq = h.bus.push("claude", message(kind, "r1", "already routed"));
        h.bus.set_route(RoutingEvent {
            id: format!("test-{seq}"),
            at: hgl_ai_proto::utc_now_stamp(),
            task: TaskKey {
                repo: "demo".into(),
                issue: 7,
            },
            trigger: seq,
            rule: "test".into(),
            action: action.into(),
            to: Some("reviewer".into()),
            reason: String::new(),
            candidates: vec![],
            state: "applied".into(),
            by: h.cfg.github.coord_seat.clone(),
            supersedes: None,
        });
        waiting.push(seq);
    }
    let (tx, j) = h.start(&["claude"]);
    paused_until("routine notes held alive", || {
        waiting.iter().all(|s| h.bus.progressed(*s))
    })
    .await;
    assert!(h.calls("codex").is_empty());
    assert!(waiting.iter().all(|s| h.bus.events(*s).is_empty()));
    let decisions = h.bus.delivery_decisions();
    assert_eq!(decisions.len(), waiting.len());
    assert!(
        decisions
            .iter()
            .all(|log| log.action == ScreenAction::Defer && log.mode == ScreenMode::Act)
    );

    let alert = h.bus.push(
        "claude",
        message(
            Kind::Note,
            "coord",
            "[coord] Alert: a review needs attention",
        ),
    );
    paused_until("alert wakes immediately", || {
        h.bus.events(alert) == [Ev::Ack]
    })
    .await;
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 1);
    assert!(calls[0].stdin.contains("[coord] Alert:"));
    assert!(!calls[0].stdin.contains("digest content"));
    stop_paused(tx, j).await;
    assert!(
        waiting
            .iter()
            .all(|s| matches!(&h.bus.events(*s)[..], [Ev::Nak(_)]))
    );
    paused_until("originals returned to durable inbox", || {
        h.bus.queued("claude") == waiting.len()
    })
    .await;
    let tick = h
        .bus
        .push("claude", message(Kind::Tick, "console", "tick checklist"));
    let (tx, j) = h.start(&["claude"]);
    paused_until("tick settled", || h.bus.events(tick) == [Ev::Ack]).await;
    assert!(
        waiting
            .iter()
            .all(|s| h.bus.events(*s).last() == Some(&Ev::Ack))
    );
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 2);
    let prompt = &calls[1].stdin;
    assert!(prompt.contains("tick checklist"));
    let (_, deferred) = prompt.split_once("Deferred until this tick.").unwrap();
    for seq in &waiting {
        assert_eq!(deferred.matches(&format!("(seq {seq},")).count(), 1);
    }

    let mut turns = vec![(Kind::Note, alert), (Kind::Tick, tick)];
    for (kind, sender, body) in [
        (Kind::Ready, "w1", "unrouted Ready"),
        (Kind::Receipt, "r1", "unrouted receipt"),
        (
            Kind::Ready,
            "w1",
            "[coord] Escalated to controller: review needed",
        ),
        (Kind::Blocked, "w1", "blocked"),
        (Kind::Question, "w1", "question"),
        (
            Kind::Note,
            "bridge-host",
            "[bridge] Dead letter: task failed",
        ),
        (Kind::Answer, "w1", "answer"),
        (Kind::Note, "owner", "owner instruction"),
        (Kind::Done, "operator", "operator instruction"),
    ] {
        let seq = h.bus.push("claude", message(kind, sender, body));
        paused_until("decision starts its turn", || {
            h.bus.events(seq) == [Ev::Ack]
        })
        .await;
        turns.push((kind, seq));
    }
    let unknown = 1000;
    h.bus.redeliver(
        "claude",
        unknown,
        message(Kind::Unknown, "r1", "future decision"),
    );
    paused_until("an unknown delivery wakes", || {
        h.bus.events(unknown) == [Ev::Ack]
    })
    .await;
    turns.push((Kind::Unknown, unknown));
    let next = h
        .bus
        .push("claude", message(Kind::Tick, "console", "next tick"));
    paused_until("another tick", || h.bus.events(next) == [Ev::Ack]).await;
    assert!(
        !h.calls("codex")
            .last()
            .unwrap()
            .stdin
            .contains("digest content")
    );
    turns.push((Kind::Tick, next));
    assert_eq!(h.bus.controller_turns(), turns);
    stop_paused(tx, j).await;
}

/// r5 6163310921 (P1 · Fence release writes across seat takeover): when an old bridge
/// pauses during settlement and a replacement takes over the seat lease and persists its
/// own decision, the old bridge's delayed write fails with `Conflict`, stops the old
/// writer immediately, and never erases the replacement's confirmed decision.
#[tokio::test(start_paused = true)]
async fn stale_release_writer_is_fenced_and_stopped_on_takeover() {
    use hgl_ai_bus::{InboxRelease, ReleaseDecision, ReleaseEntry, ReleaseFence};

    let mut h = harness();
    headless_controller(&mut h);
    let seq_old = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: old holder note"),
    );
    // Start Bridge A; let it adopt the release record and finish the turn, pausing it
    // right as it attempts to commit its release decision.
    let (tx_a, j_a) = h.start(&["claude"]);
    paused_until(
        "Bridge A adopted release fence and acked initial note",
        || {
            h.bus
                .release_record("claude")
                .and_then(|r| r.fence)
                .is_some_and(|f| f.generation == 1)
                && h.bus.events(seq_old) == [Ev::Ack]
                && h.bus.release_record("claude").is_some_and(|r| r.is_empty())
        },
    )
    .await;
    // Pause the next release update right before seq_paused finishes its turn.
    h.bus.hold_release_updates();
    let seq_paused = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: paused settlement"),
    );
    paused_until("Bridge A paused inside inbox_release_update", || {
        h.bus.release_updates_held() == 1
    })
    .await;

    // Simulate seat takeover while Bridge A is paused: another host steals the seat lease
    // and commits a newer fenced decision (generation 2, decision for seq 900).
    h.bus
        .steal_lease(&hgl_ai_proto::seat_lock_key(&seat("claude")), "replacement");
    let now = chrono::Utc::now();
    let replacement = InboxRelease {
        notes_stream: None,
        fence: Some(ReleaseFence {
            generation: 2,
            lease_token: "replacement-lease-token".into(),
        }),
        decisions: [(
            900,
            ReleaseEntry {
                decision: ReleaseDecision::Ack,
                decided_at: now,
            },
        )]
        .into(),
        notices: Default::default(),
        reserved_slots: Default::default(),
        purge_slots: Default::default(),
    };
    h.bus.set_release_record("claude", replacement.clone());

    // Resume Bridge A: its stale CAS write fails with Conflict, it detects displacement,
    // stops without acking `seq_paused`, and leaves the replacement's decision untouched.
    h.bus.release_release_updates();
    paused_until("Bridge A stops after detecting displacement", || {
        h.bus.lease_stops().contains_key(&seat("claude"))
    })
    .await;
    assert!(
        !h.bus.events(seq_paused).contains(&Ev::Ack),
        "displaced Bridge A must not ack seq_paused"
    );
    assert_eq!(
        h.bus.release_record("claude"),
        Some(replacement),
        "replacement decision must remain intact"
    );
    stop_paused(tx_a, j_a).await;
}

/// r5 6163310921 (P1 · Reconcile pending settlements after startup):
/// - Part 1: seq 2 terminated before recording settlement while earlier seq 1 held the
///   floor at 0 across restart + a transient consumer_info error. Once seq 1 acks and the
///   floor advances to 2, the bridge reconciles seq 2 without a second restart and sends
///   its pending notice.
/// - Part 2: a lost TERM confirmation reply keeps the decision pending until consumer
///   `ack_floor` confirms settlement, then clears the decision and sends the notice once.
#[tokio::test(start_paused = true)]
async fn out_of_order_terminated_delivery_reconciles_when_earlier_seq_acks_and_after_consumer_info_error()
 {
    use hgl_ai_bus::{InboxRelease, NoticeReason, PendingNotice, ReleaseDecision, ReleaseEntry};

    // Part 1: out-of-order seq 2 blocked behind held seq 1 + startup consumer_info error.
    let mut h = harness();
    headless_controller(&mut h);
    let seq1 = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: earlier seq 1"),
    );
    let seq2 = seq1 + 1;
    let id = hgl_ai_proto::dead_letter_notice_id(&seat("claude"), seq2);
    let now = chrono::Utc::now();
    let notice = PendingNotice {
        id: id.clone(),
        reason: NoticeReason::DeadLetter,
        wait_for: [seq2].into(),
        after_seq: seq2,
        from: seat("claude"),
        task: None,
        body: "[bridge] Dead letter: out-of-order seq 2".into(),
        created_at: now,
    };
    let slot_rev = h.bus.set_release_notice("claude", 0, notice.clone());
    h.bus.set_release_record(
        "claude",
        InboxRelease {
            notes_stream: Some(0),
            fence: None,
            decisions: [(
                seq2,
                ReleaseEntry {
                    decision: ReleaseDecision::DeadLetter {
                        notice_id: Some(id.clone()),
                    },
                    decided_at: now,
                },
            )]
            .into(),
            notices: [(id.clone(), notice.meta(0, slot_rev))].into(),
            reserved_slots: Default::default(),
            purge_slots: Default::default(),
        },
    );
    // Floor starts pinned at 0 behind seq 1, and the first consumer_info call errors.
    h.bus.set_settled_through("claude", 0);
    h.bus.fail_settled_through(1);
    let (tx, j) = h.start(&["claude"]);
    paused_until("seq 1 acked while seq 2 still awaits floor", || {
        h.bus.events(seq1) == [Ev::Ack]
    })
    .await;
    assert!(
        h.bus
            .sent_containing("[bridge] Dead letter: out-of-order seq 2")
            .is_empty(),
        "notice stays blocked while floor is 0"
    );
    // Advance floor to seq2 (as JetStream does once seq1 acks).
    h.bus.set_settled_through("claude", seq2);
    paused_until(
        "seq 2 reconciled via periodic ack_floor retry and notice sent once",
        || {
            h.bus
                .sent_containing("[bridge] Dead letter: out-of-order seq 2")
                .len()
                == 1
                && h.bus
                    .release_record("claude")
                    .is_some_and(|rec| rec.is_empty())
        },
    )
    .await;
    stop_paused(tx, j).await;

    // Part 2: lost TERM reply keeps decision pending until ack_floor proves termination.
    let mut h = harness();
    headless_controller(&mut h);
    h.opts
        .bins
        .insert(Runtime::Codex, h.bin.join("missing-codex"));
    let seq = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: lost term reply"),
    );
    h.bus.lose_term_reply(seq);
    h.bus.set_settled_through("claude", 0);
    let (tx, j) = h.start(&["claude"]);
    paused_until(
        "term attempted but reply lost; decision kept pending",
        || {
            h.bus.events(seq) == [Ev::Term]
                && h.bus
                    .release_record("claude")
                    .is_some_and(|rec| rec.decisions.contains_key(&seq))
        },
    )
    .await;
    assert!(
        h.bus.sent_containing("cannot start a turn in").is_empty(),
        "no notice before consumer confirms TERM"
    );
    // Once consumer ack_floor reflects the applied TERM, bridge reconciles and sends notice.
    h.bus.set_settled_through("claude", seq);
    paused_until(
        "lost TERM reply reconciled via ack_floor and the notice sent",
        || {
            h.bus.sent_containing("cannot start a turn in").len() == 1
                && h.bus
                    .release_record("claude")
                    .is_some_and(|rec| rec.is_empty())
        },
    )
    .await;
    stop_paused(tx, j).await;
}

/// r5 6163310921 (P1 · Recover publication beyond the duplicate window): when a pending
/// notice commits to `HGL_NOTES`, its reply is lost, and the bridge restarts after the
/// 24-hour JetStream duplicate window has expired, `retained_note` reconciles the prior
/// publication so no second notice is published.
#[tokio::test(start_paused = true)]
async fn pending_notice_reconciles_prior_publication_after_duplicate_window_expires() {
    let mut h = harness();
    headless_controller(&mut h);
    h.opts
        .bins
        .insert(Runtime::Codex, h.bin.join("missing-codex"));
    // Commit the first send, lose its reply, and refuse the post-send release clear so
    // the notice remains persisted when we stop.
    h.bus.lose_send_reply(Kind::Note, 1);
    let seq = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: expired dup window"),
    );
    let (tx, j) = h.start(&["claude"]);
    paused_until("first send committed on stream", || {
        h.bus.events(seq) == [Ev::Term]
            && h.bus.sent_containing("cannot start a turn in").len() == 1
    })
    .await;
    stop_paused(tx, j).await;

    // Re-seed the notice as if the bridge crashed right after the first publish committed
    // and BEFORE clearing `InboxRelease`, then expire the duplicate window so a naive
    // resend would publish a second copy!
    let id = hgl_ai_proto::cannot_start_notice_id(&seat("claude"), &[seq]);
    let now = chrono::Utc::now();
    let notice = hgl_ai_bus::PendingNotice {
        id: id.clone(),
        reason: hgl_ai_bus::NoticeReason::CannotStart,
        wait_for: Default::default(),
        after_seq: seq,
        from: seat("claude"),
        task: None,
        body: "[bridge] test-host/claude: cannot start a turn in ...".into(),
        created_at: now,
    };
    let slot_rev = h.bus.set_release_notice("claude", 0, notice.clone());
    h.bus.set_release_record(
        "claude",
        hgl_ai_bus::InboxRelease {
            notes_stream: None,
            fence: None,
            decisions: Default::default(),
            notices: [(id.clone(), notice.meta(0, slot_rev))].into(),
            reserved_slots: Default::default(),
            purge_slots: Default::default(),
        },
    );
    h.bus.expire_dup_window();
    let calls_before = h.bus.sent_id_calls().len();

    let (tx, j) = h.start(&["claude"]);
    paused_until(
        "restarted bridge reconciles via retained_note and clears",
        || {
            h.bus
                .release_record("claude")
                .is_some_and(|rec| rec.is_empty())
        },
    )
    .await;
    assert_eq!(
        h.bus.sent_id_calls().len(),
        calls_before,
        "reconciled via retained_note without calling send_with_id after dup-window expiry"
    );
    assert_eq!(
        h.bus.sent_containing("cannot start a turn in").len(),
        1,
        "no duplicate notice published after duplicate window expired"
    );
    stop_paused(tx, j).await;
}

/// r5 6164097737 (P2 · Share the cannot-start batch notice): a multi-note
/// `CannotStart` batch shares a single `Arc<PendingNotice>` and issues only one
/// `inbox_release_notice_put` for the whole group.
#[tokio::test(start_paused = true)]
async fn cannot_start_batch_shares_one_notice_record() {
    // Part 2: a 12-note CannotStart batch writes ONE shared notice KV record.
    let mut h = harness();
    headless_controller(&mut h);
    h.opts
        .bins
        .insert(Runtime::Codex, h.bin.join("missing-codex"));
    let mut seqs = Vec::new();
    for i in 0..12 {
        seqs.push(h.bus.push(
            "claude",
            message(Kind::Note, "coord", &format!("[coord] Alert: batch {i}")),
        ));
    }
    let (tx, j) = h.start(&["claude"]);
    paused_until("all 12 cannot-start notes terminated with 1 notice", || {
        seqs.iter().all(|s| h.bus.events(*s) == [Ev::Term])
            && h.bus.sent_containing("cannot start a turn in").len() == 1
            && h.bus
                .release_record("claude")
                .is_some_and(|rec| rec.is_empty())
    })
    .await;
    assert_eq!(
        h.bus.release_notice_puts(),
        1,
        "cannot-start batch shares one notice record instead of cloning per delivery"
    );
    stop_paused(tx, j).await;
}

/// Whether SIGSTOP has taken effect on the nats-server child: `waitpid` reports the
/// child stopped (or gone). `kill` only queues the signal, so until this reports true
/// the server may still answer a request that is already in flight, and a `term()` raced
/// against the pause could still confirm (hgl-ai#906).
fn nats_stopped(pid: libc::pid_t) -> bool {
    let mut status: libc::c_int = 0;
    match unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG | libc::WUNTRACED) } {
        r if r == pid => {
            libc::WIFSTOPPED(status) || libc::WIFEXITED(status) || libc::WIFSIGNALED(status)
        }
        _ => false,
    }
}

/// Whether SIGCONT has taken effect: `waitpid` reports the continuation. Until then the
/// server is still stopped and the resumed-path requests below would time out.
fn nats_resumed(pid: libc::pid_t) -> bool {
    let mut status: libc::c_int = 0;
    match unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG | libc::WCONTINUED) } {
        r if r == pid => libc::WIFCONTINUED(status),
        _ => false,
    }
}

/// r5 6163310921 (P1 · Confirm TERM before retiring its decision): on live JetStream,
/// `Delivery::term()` waits for consumer confirmation and fails when the broker is paused
/// (SIGSTOP), then succeeds once resumed (SIGCONT).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_term_confirms_with_consumer_and_fails_when_broker_is_paused() {
    let Some(hub) = super::priority::LiveHub::start() else {
        panic!("controller-delivery-integration requires nats-server on PATH");
    };
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let controller = seat("claude");
    let seq = bus
        .send(&message(Kind::Note, "coord", "[coord] Alert: term confirm"))
        .await
        .unwrap()
        .seq;
    let mut inbox = bus.inbox(&controller).await.unwrap();
    let ds = inbox.fetch(1, Duration::from_secs(5)).await.unwrap();
    assert_eq!(ds.len(), 1);
    assert_eq!(ds[0].seq, seq);

    // Pause the live nats-server process: Delivery::term() MUST NOT return Ok while the
    // consumer cannot confirm termination. Wait until the OS reports the child stopped
    // before racing the term, so the request cannot be confirmed in the window between
    // `kill` queuing SIGSTOP and the server's next schedule (hgl-ai#906).
    let pid = hub.pid() as libc::pid_t;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    eventually("the SIGSTOP takes effect", || nats_stopped(pid)).await;
    let paused_term = tokio::time::timeout(Duration::from_secs(12), ds[0].term()).await;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
    eventually("the SIGCONT takes effect", || nats_resumed(pid)).await;
    match paused_term {
        Ok(Err(_)) | Err(_) => {}
        Ok(Ok(())) => panic!("Delivery::term() returned Ok while JetStream was stopped"),
    }

    // With the broker resumed, a fresh term confirms cleanly and advances ack_floor.
    let second = bus
        .send(&message(
            Kind::Note,
            "coord",
            "[coord] Alert: term confirm resumed",
        ))
        .await
        .unwrap()
        .seq;
    let ds2 = inbox.fetch(1, Duration::from_secs(5)).await.unwrap();
    assert_eq!(ds2.len(), 1);
    assert_eq!(ds2[0].seq, second);
    ds2[0].term().await.unwrap();
    // Ensure seq 1 is also terminated so ack_floor advances past both.
    let _ = ds[0].term().await;
    let end = std::time::Instant::now() + Duration::from_secs(10);
    while bus.inbox_settled_through(&controller).await.unwrap() != Some(second) {
        assert!(
            std::time::Instant::now() < end,
            "ack_floor never reached {second}: {:?}",
            bus.inbox_settled_through(&controller).await.unwrap()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// r5 6163310921 (P1 · Out-of-order reconciliation & expired duplicate window on live
/// JetStream):
/// - Part 1: seq 1 held, seq 2 terminated before recording settlement -> restart sees
///   floor pinned at 0 -> seq 1 acks -> floor jumps to 2 -> bridge reconciles seq 2 and
///   delivers its dead-letter notice once.
/// - Part 2: shorten `HGL_NOTES` `duplicate_window` to 1s, publish a notice, wait past
///   expiry, then start a bridge with that notice still pending in `InboxRelease`: it
///   reconciles via `retained_note` and publishes ZERO duplicates.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_out_of_order_reconciliation_and_expired_dup_window_on_jetstream() {
    use hgl_ai_bus::{InboxRelease, NoticeReason, PendingNotice, ReleaseDecision, ReleaseEntry};

    let Some(hub) = super::priority::LiveHub::start() else {
        panic!("controller-delivery-integration requires nats-server on PATH");
    };
    let seed = hgl_ai_bus::generate_release_seed();
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap()
        .with_release_signer_seed(&seed)
        .unwrap();
    bus.provision().await.unwrap();

    // Shrink HGL_NOTES duplicate_window to 1s so we can exercise post-window recovery live.
    let raw_client = async_nats::ConnectOptions::new()
        .token(hub.token.clone())
        .connect(&hub.url)
        .await
        .unwrap();
    let js = async_nats::jetstream::new(raw_client);
    let mut stream = js.get_stream(hgl_ai_proto::STREAM_NOTES).await.unwrap();
    let mut cfg = stream.info().await.unwrap().config.clone();
    cfg.duplicate_window = Duration::from_secs(1);
    js.update_stream(cfg).await.unwrap();

    let controller = seat("claude");
    // Part 1: seq1 stays unacked (pinning ack_floor at 0) while seq2 is already TERMed.
    let _seq1 = bus
        .send(&message(
            Kind::Note,
            "coord",
            "[coord] Alert: live seq1 pins floor",
        ))
        .await
        .unwrap()
        .seq;
    let seq2 = bus
        .send(&message(
            Kind::Note,
            "coord",
            "[coord] Alert: live seq2 termed out of order",
        ))
        .await
        .unwrap()
        .seq;
    let mut inbox = bus.inbox(&controller).await.unwrap();
    inbox.bind_release_decisions();
    let fetched = inbox.fetch(2, Duration::from_secs(5)).await.unwrap();
    assert_eq!(fetched.len(), 2);
    // Terminate seq2, nak seq1 so seq1 will redeliver to the restarted bridge.
    fetched[1].term().await.unwrap();
    fetched[0].nak(Duration::ZERO).await.unwrap();
    drop(inbox);
    assert_eq!(
        bus.inbox_settled_through(&controller).await.unwrap(),
        Some(0),
        "seq1 pins ack_floor at 0 even though seq2 is terminated"
    );

    // Part 2 setup: publish a notice, wait past the 1s duplicate window, and seed BOTH
    // seq2's pending decision/notice AND the already-published notice in InboxRelease.
    let ooo_id = hgl_ai_proto::dead_letter_notice_id(&controller, seq2);
    let ooo_body = "[bridge] Dead letter: live out-of-order seq2".to_string();
    let dup_id = hgl_ai_proto::cannot_start_notice_id(&controller, &[9001]);
    let dup_body = "[bridge] host/claude: cannot start past dup window".to_string();
    let mut pre = Note::new(
        controller.clone(),
        controller.clone(),
        Kind::Note,
        dup_body.clone(),
    );
    pre.created_at = hgl_ai_proto::utc_now_stamp();
    let r1 = bus.send_with_id(&pre, &dup_id).await.unwrap();
    assert!(!r1.duplicate);
    // Wait past the 1s duplicate_window so a naive send_with_id WOULD publish a duplicate!
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let now = chrono::Utc::now();
    let ooo_notice = PendingNotice {
        id: ooo_id.clone(),
        reason: NoticeReason::DeadLetter,
        wait_for: [seq2].into(),
        after_seq: seq2,
        from: controller.clone(),
        task: None,
        body: ooo_body.clone(),
        created_at: now,
    };
    let dup_notice = PendingNotice {
        id: dup_id.clone(),
        reason: NoticeReason::CannotStart,
        wait_for: Default::default(),
        after_seq: seq2,
        from: controller.clone(),
        task: None,
        body: dup_body.clone(),
        created_at: now,
    };
    let ooo_rev = bus
        .inbox_release_notice_put(&controller, 0, 0, &ooo_notice)
        .await
        .unwrap();
    let dup_rev = bus
        .inbox_release_notice_put(&controller, 1, 0, &dup_notice)
        .await
        .unwrap();
    let seeded = InboxRelease {
        notes_stream: Some(fetched[1].stamp().stream_created),
        fence: None,
        decisions: [(
            seq2,
            ReleaseEntry {
                decision: ReleaseDecision::DeadLetter {
                    notice_id: Some(ooo_id.clone()),
                },
                decided_at: now,
            },
        )]
        .into(),
        notices: [
            (ooo_id.clone(), ooo_notice.meta(0, ooo_rev)),
            (dup_id.clone(), dup_notice.meta(1, dup_rev)),
        ]
        .into(),
        reserved_slots: Default::default(),
        purge_slots: Default::default(),
    };
    bus.inbox_release_update(&controller, &seeded, 0)
        .await
        .unwrap();

    let mut h = harness();
    headless_controller(&mut h);
    let bridge = h.bridge(&h.cfg, bus);
    let bus = bridge.bus();
    let (tx, rx) = watch::channel(RunState::Serving);
    let run = tokio::spawn({
        let bridge = bridge.clone();
        let only = [controller.clone()];
        async move { bridge.run(&only, rx).await }
    });
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while !bus
        .inbox_release_get(&controller)
        .await
        .unwrap()
        .0
        .is_empty()
    {
        assert!(
            std::time::Instant::now() < end,
            "release record never cleared: {:?}",
            bus.inbox_release_get(&controller).await.unwrap()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        bus.inbox_settled_through(&controller)
            .await
            .unwrap()
            .is_some_and(|f| f >= seq2),
        "ack_floor advanced past seq2 once seq1 acked"
    );
    let stream_notes = bus
        .read_notes(
            std::slice::from_ref(&controller),
            1,
            100,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(
        stream_notes
            .iter()
            .filter(|n| n.note.body.trim_end() == ooo_body)
            .count(),
        1,
        "out-of-order seq2 reconciled and noticed once"
    );
    assert_eq!(
        stream_notes
            .iter()
            .filter(|n| n.note.body.trim_end() == dup_body)
            .count(),
        1,
        "post-dup-window notice reconciled via retained_note with zero duplicates"
    );
    assert!(
        h.calls("codex")
            .iter()
            .any(|c| c.stdin.contains("live seq1 pins floor")),
        "seq1 ran normally"
    );
    assert!(
        !h.calls("codex")
            .iter()
            .any(|c| c.stdin.contains("live seq2 termed out of order")),
        "seq2 never ran"
    );
    stop(tx, run).await;
}

/// r5 6163723246 (P1 · Prevent a stale bridge from claiming the replacement's fence):
/// `adopt_release_record` reads the KV revision BEFORE confirming the seat lease, then
/// CAS-updates that revision. A takeover on EITHER side of lease confirmation stops the
/// stale bridge without overwriting the replacement's fence.
#[tokio::test(start_paused = true)]
async fn stale_adoption_is_fenced_on_either_side_of_lease_confirmation() {
    use hgl_ai_bus::{InboxRelease, ReleaseDecision, ReleaseEntry, ReleaseFence};

    let now = chrono::Utc::now();
    let replacement = InboxRelease {
        notes_stream: None,
        fence: Some(ReleaseFence {
            generation: 2,
            lease_token: "replacement-token".into(),
        }),
        decisions: [(
            901,
            ReleaseEntry {
                decision: ReleaseDecision::Ack,
                decided_at: now,
            },
        )]
        .into(),
        notices: Default::default(),
        reserved_slots: Default::default(),
        purge_slots: Default::default(),
    };

    // Part A: takeover occurs BETWEEN `inbox_release_get` and `confirm_seat_lease`.
    let mut h = harness();
    headless_controller(&mut h);
    h.bus.hold_release_gets();
    let (tx, j) = h.start(&["claude"]);
    paused_until("Bridge A paused after inbox_release_get", || {
        h.bus.release_gets_held() == 1
    })
    .await;
    h.bus
        .steal_lease(&hgl_ai_proto::seat_lock_key(&seat("claude")), "replacement");
    h.bus.set_release_record("claude", replacement.clone());
    h.bus.release_release_gets();
    paused_until(
        "Bridge A stops at confirm_seat_lease without writing gen 3",
        || h.bus.lease_stops().contains_key(&seat("claude")),
    )
    .await;
    assert_eq!(
        h.bus.release_record("claude"),
        Some(replacement.clone()),
        "replacement generation 2 must remain intact (takeover before lease confirmation)"
    );
    stop_paused(tx, j).await;

    // Part B: takeover occurs BETWEEN `confirm_seat_lease` and `inbox_release_update`.
    let mut h = harness();
    headless_controller(&mut h);
    h.bus.hold_release_updates();
    let (tx, j) = h.start(&["claude"]);
    paused_until(
        "Bridge A paused after confirm_seat_lease, before CAS",
        || h.bus.release_updates_held() == 1,
    )
    .await;
    h.bus
        .steal_lease(&hgl_ai_proto::seat_lock_key(&seat("claude")), "replacement");
    h.bus.set_release_record("claude", replacement.clone());
    h.bus.release_release_updates();
    paused_until("Bridge A stops after CAS Conflict + LeaseLost", || {
        h.bus.lease_stops().contains_key(&seat("claude"))
    })
    .await;
    assert_eq!(
        h.bus.release_record("claude"),
        Some(replacement),
        "replacement generation 2 must remain intact (takeover after lease confirmation)"
    );
    stop_paused(tx, j).await;
}

/// r5 6163723246 (P1 · Drain saved settlements when the index is full): when the release
/// index is filled up to `RELEASE_VALUE_LIMIT` and a new settlement cannot fit yet,
/// already-persisted saved ACKs still settle immediately, freeing room so the new one
/// then persists and the note is released.
#[tokio::test(start_paused = true)]
async fn saved_settlement_drains_when_release_index_is_full() {
    use hgl_ai_bus::{
        InboxRelease, RELEASE_VALUE_LIMIT, ReleaseDecision, ReleaseEntry, ReleaseFence,
        encoded_inbox_release_size,
    };

    let controller = seat("claude");
    let now = chrono::Utc::now();
    // Build a valid index right at `RELEASE_VALUE_LIMIT` (leaving room for the fence
    // token that adoption will install, but NOT enough room for a new dead-letter + meta).
    let base_seq = 1_000_000u64;
    let build = |count: u64| InboxRelease {
        notes_stream: Some(0),
        fence: Some(ReleaseFence {
            generation: 1,
            lease_token: "fake-000000000000000000000001".into(),
        }),
        decisions: (0..count)
            .map(|i| {
                (
                    base_seq + i,
                    ReleaseEntry {
                        decision: ReleaseDecision::Ack,
                        decided_at: now,
                    },
                )
            })
            .collect(),
        notices: Default::default(),
        reserved_slots: Default::default(),
        purge_slots: Default::default(),
    };
    let (mut lo, mut hi) = (10u64, 30_000u64);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if encoded_inbox_release_size(&controller, &build(mid)).unwrap() <= RELEASE_VALUE_LIMIT - 32
        {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let full = build(lo);
    let size = encoded_inbox_release_size(&controller, &full).unwrap();
    assert!(
        size > RELEASE_VALUE_LIMIT - 200 && size <= RELEASE_VALUE_LIMIT,
        "unexpected boundary size: {size}"
    );

    let mut h = harness();
    headless_controller(&mut h);
    h.script("codex", "echo fail >&2; exit 9");
    h.bus.set_release_record("claude", full);
    let (tx, j) = h.start(&["claude"]);
    paused_until("bridge adopted full release index", || {
        h.bus
            .release_record("claude")
            .and_then(|r| r.fence)
            .is_some_and(|f| f.generation == 2)
    })
    .await;

    // Push a new failing note: the turn runs and publishes its `failed` event, but its
    // Ack cannot fit into the full index yet, so it waits unpersisted in `st.releasing`.
    let new_failed = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: new failed run"),
    );
    paused_until("the new failed run is waiting on the full index", || {
        h.calls("codex").len() == 1 && h.bus.failed_events().len() == 1
    })
    .await;
    settle(Duration::from_millis(300)).await;
    assert!(
        h.bus.events(new_failed).is_empty(),
        "the note cannot settle before its decision persists"
    );

    // Redeliver 10 saved ACK entries from the full index: they MUST settle immediately
    // even while `new_failed` is stuck unpersisted in `st.releasing`, freeing room below
    // `RELEASE_ADMIT_LIMIT` so `new_failed` then persists and the note is released.
    let saved_seqs: Vec<u64> = (0..10).map(|i| base_seq + i).collect();
    for &s in &saved_seqs {
        h.bus.redeliver(
            "claude",
            s,
            message(Kind::Note, "coord", "[coord] Alert: saved ack"),
        );
    }
    paused_until(
        "saved ACKs drained and freed space for the new settlement",
        || {
            saved_seqs.iter().all(|s| h.bus.events(*s) == [Ev::Ack])
                && h.bus.events(new_failed) == [Ev::Ack]
        },
    )
    .await;
    assert_eq!(h.calls("codex").len(), 1, "saved ACKs never ran turns");
    stop_paused(tx, j).await;
}

/// r5 6163723246 (P1 · Recover a cannot-start group between chunks): after Chunk 1 has
/// terminated and cleared its `decisions`, leaving only the suffix in `notices[id].wait_for`,
/// a restarted bridge keeps the fresh notice, terminates the redelivered suffix without
/// running a turn, and publishes the one shared cannot-start notice.
#[tokio::test(start_paused = true)]
async fn cannot_start_group_recovers_across_restart_between_chunks() {
    use hgl_ai_bus::{InboxRelease, NoticeReason, PendingNotice};

    let mut h = harness();
    headless_controller(&mut h);
    let controller = seat("claude");
    let suffix_a = 201u64;
    let suffix_b = 202u64;
    let id = hgl_ai_proto::cannot_start_notice_id(&controller, &[199, 200, suffix_a, suffix_b]);
    let now = chrono::Utc::now();
    let notice = PendingNotice {
        id: id.clone(),
        reason: NoticeReason::CannotStart,
        wait_for: [suffix_a, suffix_b].into(),
        after_seq: suffix_b,
        from: controller.clone(),
        task: None,
        body: "[bridge] test-host/claude: cannot start a turn in the inbox directory: missing bin"
            .into(),
        created_at: now,
    };
    let slot_rev = h.bus.set_release_notice("claude", 0, notice.clone());
    // Note: `decisions` is EMPTY (Chunk 1 finished and cleared its entries before crash),
    // and only `notices[id].wait_for` carries the remaining suffix.
    h.bus.set_release_record(
        "claude",
        InboxRelease {
            notes_stream: Some(0),
            fence: None,
            decisions: Default::default(),
            notices: [(id.clone(), notice.meta(0, slot_rev))].into(),
            reserved_slots: Default::default(),
            purge_slots: Default::default(),
        },
    );

    let (tx, j) = h.start(&["claude"]);
    paused_until(
        "restarted bridge kept fresh group notice across startup prune",
        || {
            h.bus
                .release_record("claude")
                .is_some_and(|rec| rec.fence.is_some() && rec.notices.contains_key(&id))
        },
    )
    .await;
    assert!(
        h.bus.sent_containing("cannot start a turn in").is_empty(),
        "notice waits until suffix terminates"
    );

    // Redeliver the suffix: both must terminate WITHOUT running a turn in codex, then the
    // single shared cannot-start notice publishes once and slot 0 is purged.
    h.bus.redeliver(
        "claude",
        suffix_a,
        message(Kind::Note, "coord", "[coord] Alert: suffix a"),
    );
    h.bus.redeliver(
        "claude",
        suffix_b,
        message(Kind::Note, "coord", "[coord] Alert: suffix b"),
    );
    paused_until(
        "suffix terminated and shared cannot-start notice sent once",
        || {
            h.bus.events(suffix_a) == [Ev::Term]
                && h.bus.events(suffix_b) == [Ev::Term]
                && h.bus.sent_containing("cannot start a turn in").len() == 1
                && h.bus
                    .release_record("claude")
                    .is_some_and(|rec| rec.is_empty())
                && !h.bus.release_notice_live("claude", 0)
        },
    )
    .await;
    assert!(
        h.calls("codex").is_empty(),
        "recovered suffix must never run a turn"
    );
    stop_paused(tx, j).await;
}

/// r5 6163723246 & 6164097737 (P2 · Reclaim every interrupted or finished notice payload):
/// - Part 1: purge interrupted after index marks notice sent (`purge_slots` persisted);
///   restarted bridge completes the CAS purge and clears `purge_slots`.
/// - Part 2: crash between Phase 1 (`reserved_slots`) + Phase 2 (`notice_put`) and Phase 3
///   index commit recovers EVERY interrupted slot regardless of holes (slot 1 with slot 0
///   empty) or count (70 reserved slots past the old 64-slot cap).
#[tokio::test(start_paused = true)]
async fn notice_payload_purge_recovers_after_interrupted_cleanup_and_orphan_put() {
    use hgl_ai_bus::{InboxRelease, NoticeReason, PendingNotice};

    // Part 1: interrupted purge after index update recovers on restart.
    let mut h = harness();
    headless_controller(&mut h);
    h.opts
        .bins
        .insert(Runtime::Codex, h.bin.join("missing-codex"));
    h.bus.fail_notice_purges(usize::MAX);
    let seq = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: purge fails"),
    );
    let (tx, j) = h.start(&["claude"]);
    paused_until("notice sent and slot 0 persisted in purge_slots", || {
        h.bus.events(seq) == [Ev::Term]
            && h.bus.sent_containing("cannot start a turn in").len() == 1
            && h.bus
                .release_record("claude")
                .is_some_and(|rec| rec.notices.is_empty() && rec.purge_slots.contains_key(&0))
            && h.bus.release_notice_live("claude", 0)
    })
    .await;
    stop_paused(tx, j).await;

    h.bus.fail_notice_purges(0);
    let (tx, j) = h.start(&["claude"]);
    paused_until(
        "restarted bridge purges slot 0 and empties purge_slots",
        || {
            !h.bus.release_notice_live("claude", 0)
                && h.bus
                    .release_record("claude")
                    .is_some_and(|rec| rec.is_empty())
        },
    )
    .await;
    stop_paused(tx, j).await;

    // Part 2a: lone interrupted payload at slot 1 with slot 0 empty (hole before orphan).
    let mut h = harness();
    headless_controller(&mut h);
    let orphan = PendingNotice {
        id: hgl_ai_proto::dead_letter_notice_id(&seat("claude"), 555),
        reason: NoticeReason::DeadLetter,
        wait_for: [555].into(),
        after_seq: 555,
        from: seat("claude"),
        task: None,
        body: format!("[bridge] Dead letter: {}", "z".repeat(32 * 1024)),
        created_at: chrono::Utc::now(),
    };
    // Simulate Phase 1 reserving slot 1 at rev 0, then Phase 2 writing slot 1 before crash.
    let _put_rev = h.bus.set_release_notice("claude", 1, orphan);
    h.bus.set_release_record(
        "claude",
        InboxRelease {
            notes_stream: None,
            fence: None,
            decisions: Default::default(),
            notices: Default::default(),
            reserved_slots: [(1, 0)].into(),
            purge_slots: Default::default(),
        },
    );
    assert!(h.bus.release_notice_live("claude", 1));
    let (tx, j) = h.start(&["claude"]);
    paused_until(
        "startup recovery purges reserved slot 1 across empty slot 0 hole",
        || {
            !h.bus.release_notice_live("claude", 1)
                && h.bus
                    .release_record("claude")
                    .is_some_and(|rec| rec.is_empty())
        },
    )
    .await;
    stop_paused(tx, j).await;

    // Part 2b: 70 interrupted payload writes (slots 0..70, including slots 65..69 above
    // the former 64-slot sweep limit) are ALL recovered and purged on restart.
    let mut h = harness();
    headless_controller(&mut h);
    let mut reserved = std::collections::BTreeMap::new();
    for slot in 0..70u64 {
        let n = PendingNotice {
            id: hgl_ai_proto::dead_letter_notice_id(&seat("claude"), 1000 + slot),
            reason: NoticeReason::DeadLetter,
            wait_for: [1000 + slot].into(),
            after_seq: 1000 + slot,
            from: seat("claude"),
            task: None,
            body: format!("[bridge] Dead letter: orphan slot {slot}"),
            created_at: chrono::Utc::now(),
        };
        let _ = h.bus.set_release_notice("claude", slot, n);
        reserved.insert(slot, 0);
    }
    h.bus.set_release_record(
        "claude",
        InboxRelease {
            notes_stream: None,
            fence: None,
            decisions: Default::default(),
            notices: Default::default(),
            reserved_slots: reserved,
            purge_slots: Default::default(),
        },
    );
    let (tx, j) = h.start(&["claude"]);
    paused_until(
        "startup recovery purges all 70 interrupted notice slots",
        || {
            (0..70u64).all(|s| !h.bus.release_notice_live("claude", s))
                && h.bus
                    .release_record("claude")
                    .is_some_and(|rec| rec.is_empty())
        },
    )
    .await;
    stop_paused(tx, j).await;
}

/// r5 6164097737 (P1 · Fence writes and purges of reusable notice slots):
/// - Part A: Bridge A commits its durable slot-0 reservation and pauses inside
///   `inbox_release_notice_put(slot=0, expected_rev=0)` while Bridge B takes over,
///   CAS-purges slot 0, and reuses slot 0 for its own notice. When Bridge A resumes, its
///   delayed put fails with `Conflict`, stops Bridge A, and leaves Bridge B's notice intact.
/// - Part B: Bridge A sends its notice and pauses inside `inbox_release_notice_purge`
///   while Bridge B takes over, purges slot 0, and reuses slot 0 for a new notice. When
///   Bridge A resumes, its delayed purge fails with `Conflict`, stops Bridge A, and leaves
///   Bridge B's reused slot 0 live and intact.
#[tokio::test(start_paused = true)]
async fn displaced_bridge_cannot_overwrite_or_purge_reused_notice_slot() {
    use hgl_ai_bus::{InboxRelease, NoticeReason, PendingNotice, ReleaseFence};

    // Part A: delayed `inbox_release_notice_put` after reservation cannot overwrite B's slot.
    let mut h = harness();
    headless_controller(&mut h);
    h.opts
        .bins
        .insert(Runtime::Codex, h.bin.join("missing-codex"));
    let (tx_a, j_a) = h.start(&["claude"]);
    paused_until("Bridge A adopted gen 1", || {
        h.bus
            .release_record("claude")
            .and_then(|r| r.fence)
            .is_some_and(|f| f.generation == 1)
    })
    .await;

    h.bus.hold_notice_puts();
    let seq_a = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: paused slot put"),
    );
    paused_until("Bridge A reserved slot 0 and paused in notice_put", || {
        h.bus.notice_puts_held() == 1
            && h.bus
                .release_record("claude")
                .is_some_and(|r| r.reserved_slots.get(&0) == Some(&0))
    })
    .await;

    // Replacement Bridge B takes over, purges the reserved slot 0 (0 -> purged_rev),
    // writes B's own notice into slot 0, and installs gen 2.
    let controller = seat("claude");
    h.bus
        .steal_lease(&hgl_ai_proto::seat_lock_key(&controller), "replacement");
    let purged_rev = h.bus.purge_release_notice_at("claude", 0, 0).unwrap();
    let b_id = hgl_ai_proto::dead_letter_notice_id(&controller, 910);
    let b_notice = PendingNotice {
        id: b_id.clone(),
        reason: NoticeReason::DeadLetter,
        wait_for: [910].into(),
        after_seq: 910,
        from: controller.clone(),
        task: None,
        body: "[bridge] Dead letter: replacement owns slot 0 (Part A)".into(),
        created_at: chrono::Utc::now(),
    };
    let b_slot_rev = h
        .bus
        .set_release_notice_at("claude", 0, purged_rev, b_notice.clone())
        .unwrap();
    let b_index = InboxRelease {
        notes_stream: None,
        fence: Some(ReleaseFence {
            generation: 2,
            lease_token: "replacement-token-a".into(),
        }),
        decisions: Default::default(),
        notices: [(b_id.clone(), b_notice.meta(0, b_slot_rev))].into(),
        reserved_slots: Default::default(),
        purge_slots: Default::default(),
    };
    h.bus.set_release_record("claude", b_index.clone());

    // Resume Bridge A: its delayed put at rev 0 fails with Conflict, A stops immediately,
    // and B's slot-0 payload and gen-2 index remain untouched.
    h.bus.unblock_notice_puts();
    paused_until("Bridge A stopped after slot-put conflict", || {
        h.bus
            .lease_stops()
            .get(&controller)
            .is_some_and(|(_, end)| end.is_some())
    })
    .await;
    assert!(
        !h.bus.events(seq_a).contains(&Ev::Term) && !h.bus.events(seq_a).contains(&Ev::Ack),
        "displaced Bridge A must not terminate or ack seq_a: {:?}",
        h.bus.events(seq_a)
    );
    assert_eq!(
        h.bus.release_notice("claude", 0),
        Some(b_notice),
        "Bridge B's reused slot-0 payload must not be overwritten by displaced A"
    );
    assert_eq!(
        h.bus.release_record("claude"),
        Some(b_index),
        "Bridge B's gen-2 index stays intact"
    );
    stop_paused(tx_a, j_a).await;

    // Part B: delayed `inbox_release_notice_purge` cannot purge B's reused slot 0.
    let mut h = harness();
    headless_controller(&mut h);
    h.opts
        .bins
        .insert(Runtime::Codex, h.bin.join("missing-codex"));
    let (tx_a, j_a) = h.start(&["claude"]);
    paused_until("Bridge A adopted gen 1 (Part B)", || {
        h.bus
            .release_record("claude")
            .and_then(|r| r.fence)
            .is_some_and(|f| f.generation == 1)
    })
    .await;

    h.bus.hold_notice_purges();
    let seq_b = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: paused slot purge"),
    );
    paused_until(
        "Bridge A sent notice and paused inside inbox_release_notice_purge",
        || {
            h.bus.events(seq_b) == [Ev::Term]
                && h.bus.sent_containing("cannot start a turn in").len() == 1
                && h.bus.notice_purges_held() == 1
        },
    )
    .await;
    let a_slot_rev = h
        .bus
        .release_record("claude")
        .and_then(|r| r.purge_slots.get(&0).copied())
        .expect("slot 0 recorded in purge_slots with its exact slot_rev");

    // Replacement takes over, purges A's slot 0 at `a_slot_rev`, and reuses slot 0 for B.
    h.bus
        .steal_lease(&hgl_ai_proto::seat_lock_key(&controller), "replacement");
    let purged_rev = h
        .bus
        .purge_release_notice_at("claude", 0, a_slot_rev)
        .unwrap();
    let b2_id = hgl_ai_proto::dead_letter_notice_id(&controller, 911);
    let b2_notice = PendingNotice {
        id: b2_id.clone(),
        reason: NoticeReason::DeadLetter,
        wait_for: [911].into(),
        after_seq: 911,
        from: controller.clone(),
        task: None,
        body: "[bridge] Dead letter: replacement owns slot 0 (Part B)".into(),
        created_at: chrono::Utc::now(),
    };
    let b2_slot_rev = h
        .bus
        .set_release_notice_at("claude", 0, purged_rev, b2_notice.clone())
        .unwrap();
    let b2_index = InboxRelease {
        notes_stream: None,
        fence: Some(ReleaseFence {
            generation: 2,
            lease_token: "replacement-token-b".into(),
        }),
        decisions: Default::default(),
        notices: [(b2_id.clone(), b2_notice.meta(0, b2_slot_rev))].into(),
        reserved_slots: Default::default(),
        purge_slots: Default::default(),
    };
    h.bus.set_release_record("claude", b2_index.clone());

    // Resume Bridge A: its delayed purge at `a_slot_rev` fails with Conflict, A stops
    // immediately, and B's reused slot 0 stays live and intact.
    h.bus.unblock_notice_purges();
    paused_until("Bridge A stopped after slot-purge conflict", || {
        h.bus.lease_stops().contains_key(&controller)
    })
    .await;
    assert_eq!(
        h.bus.release_notice("claude", 0),
        Some(b2_notice),
        "Bridge B's reused slot-0 payload must not be purged by displaced A"
    );
    assert_eq!(
        h.bus.release_record("claude"),
        Some(b2_index),
        "Bridge B's gen-2 index stays intact"
    );
    stop_paused(tx_a, j_a).await;
}

/// r5 6163723246 & 6164097737 (P1 · Reserve CAS headers; P2 · Leave room for the next
/// lease generation): live JetStream boundary check verifying that:
/// 1. A signed `InboxRelease` right at `RELEASE_VALUE_LIMIT` (`1,044,480` bytes) at
///    generation `9` transitions cleanly via live CAS to generation `10` (`1,044,481`
///    bytes) AND to `u64::MAX` on `nats-server` using the fence-headroom margin
///    (`RELEASE_FENCE_LIMIT`), never deadlocking startup adoption.
/// 2. Any record exceeding `RELEASE_FENCE_LIMIT` is refused locally at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_release_cas_boundary_and_chunking_on_jetstream() {
    use hgl_ai_bus::{
        InboxRelease, RELEASE_FENCE_LIMIT, RELEASE_VALUE_LIMIT, ReleaseDecision, ReleaseEntry,
        ReleaseFence, encoded_inbox_release_size,
    };

    let Some(hub) = super::priority::LiveHub::start() else {
        panic!("controller-delivery-integration requires nats-server on PATH");
    };
    let seed = hgl_ai_bus::generate_release_seed();
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap()
        .with_release_signer_seed(&seed)
        .unwrap();
    bus.provision().await.unwrap();

    let controller = seat("claude");
    let now = chrono::Utc::now();
    let base_seq = 1_000_000u64;
    let build = |count: u64, generation: u64, token: &str| InboxRelease {
        notes_stream: None,
        fence: Some(ReleaseFence {
            generation,
            lease_token: token.into(),
        }),
        decisions: (0..count)
            .map(|i| {
                (
                    base_seq + i,
                    ReleaseEntry {
                        decision: ReleaseDecision::Ack,
                        decided_at: now,
                    },
                )
            })
            .collect(),
        notices: Default::default(),
        reserved_slots: Default::default(),
        purge_slots: Default::default(),
    };
    let tok_short = "0123456789abcdef0123456789abcdef";
    let (mut lo, mut hi) = (10u64, 30_000u64);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if encoded_inbox_release_size(&controller, &build(mid, 9, tok_short)).unwrap()
            <= RELEASE_VALUE_LIMIT
        {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    // Pad the lease_token slightly so the gen-9 record sits at the exact 1,044,480-byte
    // `RELEASE_VALUE_LIMIT` boundary, making gen-10 strictly 1,044,481 bytes!
    let mut gen9 = build(lo, 9, tok_short);
    let pad = RELEASE_VALUE_LIMIT - encoded_inbox_release_size(&controller, &gen9).unwrap();
    gen9.fence
        .as_mut()
        .unwrap()
        .lease_token
        .push_str(&"a".repeat(pad));
    assert_eq!(
        encoded_inbox_release_size(&controller, &gen9).unwrap(),
        RELEASE_VALUE_LIMIT,
        "gen-9 record sits at exact RELEASE_VALUE_LIMIT"
    );

    let mut gen10 = gen9.clone();
    gen10.fence.as_mut().unwrap().generation = 10;
    assert_eq!(
        encoded_inbox_release_size(&controller, &gen10).unwrap(),
        RELEASE_VALUE_LIMIT + 1,
        "gen-10 grows by 1 byte past RELEASE_VALUE_LIMIT"
    );

    let mut gen_max = gen9.clone();
    gen_max.fence.as_mut().unwrap().generation = u64::MAX;
    let max_size = encoded_inbox_release_size(&controller, &gen_max).unwrap();
    assert!(
        max_size > RELEASE_VALUE_LIMIT && max_size <= RELEASE_FENCE_LIMIT,
        "u64::MAX generation fits inside RELEASE_FENCE_LIMIT: {max_size}"
    );

    // 1. Live CAS at exact RELEASE_VALUE_LIMIT (gen 9), then gen 10 (1,044,481 bytes),
    //    then u64::MAX all commit cleanly via live CAS on JetStream!
    let rev1 = bus
        .inbox_release_update(&controller, &gen9, 0)
        .await
        .unwrap();
    assert_eq!(
        bus.inbox_release_get(&controller).await.unwrap(),
        (gen9, rev1)
    );
    let rev2 = bus
        .inbox_release_update(&controller, &gen10, rev1)
        .await
        .unwrap();
    assert!(rev2 > rev1);
    let rev3 = bus
        .inbox_release_update(&controller, &gen_max, rev2)
        .await
        .unwrap();
    assert!(rev3 > rev2);
    assert_eq!(
        bus.inbox_release_get(&controller).await.unwrap(),
        (gen_max.clone(), rev3)
    );

    // 2. Anything above RELEASE_FENCE_LIMIT fails locally at once without hitting the broker.
    let over_limit = build(lo + 20, 1, tok_short);
    assert!(encoded_inbox_release_size(&controller, &over_limit).unwrap() > RELEASE_FENCE_LIMIT);
    assert!(
        bus.inbox_release_update(&controller, &over_limit, rev3)
            .await
            .is_err()
    );
    assert_eq!(
        bus.inbox_release_get(&controller).await.unwrap(),
        (gen_max, rev3)
    );
}

/// r5 forge review 5569 (P1 · `inbox_record.rs:828`): the purge conflict handler reads the
/// candidate slot revision FIRST, then confirms fence and seat-lease ownership, and
/// CAS-purges only that exact revision. A takeover either BEFORE ownership confirmation
/// (while inspecting the slot) or AFTER ownership confirmation (before the retry purge)
/// stops the stale bridge and leaves the replacement's pending notice intact.
#[tokio::test(start_paused = true)]
async fn purge_conflict_retry_is_fenced_against_takeover_before_and_after_ownership_check() {
    use hgl_ai_bus::{InboxRelease, NoticeReason, PendingNotice, ReleaseFence};

    let controller = seat("claude");
    let make_notice = |seq: u64, label: &str| PendingNotice {
        id: hgl_ai_proto::dead_letter_notice_id(&controller, seq),
        reason: NoticeReason::DeadLetter,
        wait_for: [seq].into(),
        after_seq: seq,
        from: controller.clone(),
        task: None,
        body: format!("[bridge] Dead letter: {label}"),
        created_at: chrono::Utc::now(),
    };

    // Part A: initial purge at rev 0 conflicts because slot 0 holds an orphan at `a_rev`;
    // takeover happens while Bridge A is paused at `inbox_release_notice_state`, installing
    // Bridge B's pending notice at `b_rev`. Bridge A reads `b_rev` then confirms ownership,
    // detects takeover (`LeaseLost`), and never purges B's notice.
    let mut h = harness();
    headless_controller(&mut h);
    let a_orphan = make_notice(801, "orphan from prior run (Part A)");
    let a_rev = h.bus.set_release_notice("claude", 0, a_orphan);
    h.bus.set_release_record(
        "claude",
        InboxRelease {
            notes_stream: None,
            fence: None,
            decisions: Default::default(),
            notices: Default::default(),
            reserved_slots: [(0, 0)].into(),
            purge_slots: Default::default(),
        },
    );
    h.bus.hold_notice_states();
    let (tx_a, j_a) = h.start(&["claude"]);
    paused_until(
        "Bridge A hit purge Conflict and paused in inbox_release_notice_state",
        || h.bus.notice_states_held() == 1,
    )
    .await;

    h.bus
        .steal_lease(&hgl_ai_proto::seat_lock_key(&controller), "replacement");
    let purged_rev = h.bus.purge_release_notice_at("claude", 0, a_rev).unwrap();
    let b_notice = make_notice(802, "replacement notice (Part A)");
    let b_rev = h
        .bus
        .set_release_notice_at("claude", 0, purged_rev, b_notice.clone())
        .unwrap();
    let b_index = InboxRelease {
        notes_stream: None,
        fence: Some(ReleaseFence {
            generation: 2,
            lease_token: "replacement-purge-retry-a".into(),
        }),
        decisions: Default::default(),
        notices: [(b_notice.id.clone(), b_notice.meta(0, b_rev))].into(),
        reserved_slots: Default::default(),
        purge_slots: Default::default(),
    };
    h.bus.set_release_record("claude", b_index.clone());

    h.bus.unblock_notice_states();
    paused_until(
        "Bridge A stopped at confirm_fence_ownership without purging B's notice",
        || h.bus.lease_stops().contains_key(&controller),
    )
    .await;
    assert_eq!(
        h.bus.release_notice("claude", 0),
        Some(b_notice),
        "Part A: replacement pending notice must survive stale purge conflict retry"
    );
    assert_eq!(
        h.bus.release_record("claude"),
        Some(b_index),
        "Part A: replacement index stays intact"
    );
    stop_paused(tx_a, j_a).await;

    // Part B: Bridge A reads `a_rev` and confirms ownership, then pauses right before the
    // retry CAS purge at `a_rev`. Replacement takes over, purges `a_rev`, and writes its
    // own notice at `b2_rev`. Bridge A's retry CAS purge at `a_rev` conflicts and stops A.
    let mut h = harness();
    headless_controller(&mut h);
    let a2_orphan = make_notice(803, "orphan from prior run (Part B)");
    let a2_rev = h.bus.set_release_notice("claude", 0, a2_orphan);
    h.bus.set_release_record(
        "claude",
        InboxRelease {
            notes_stream: None,
            fence: None,
            decisions: Default::default(),
            notices: Default::default(),
            reserved_slots: [(0, 0)].into(),
            purge_slots: Default::default(),
        },
    );
    h.bus.hold_notice_states();
    let (tx_a, j_a) = h.start(&["claude"]);
    paused_until(
        "Bridge A paused in inbox_release_notice_state (Part B)",
        || h.bus.notice_states_held() == 1,
    )
    .await;
    h.bus.hold_notice_purges();
    h.bus.unblock_notice_states();
    paused_until(
        "Bridge A confirmed ownership and paused before retry CAS purge at a2_rev",
        || h.bus.notice_purges_held() == 1,
    )
    .await;

    h.bus
        .steal_lease(&hgl_ai_proto::seat_lock_key(&controller), "replacement");
    let purged_rev = h.bus.purge_release_notice_at("claude", 0, a2_rev).unwrap();
    let b2_notice = make_notice(804, "replacement notice (Part B)");
    let b2_rev = h
        .bus
        .set_release_notice_at("claude", 0, purged_rev, b2_notice.clone())
        .unwrap();
    let b2_index = InboxRelease {
        notes_stream: None,
        fence: Some(ReleaseFence {
            generation: 2,
            lease_token: "replacement-purge-retry-b".into(),
        }),
        decisions: Default::default(),
        notices: [(b2_notice.id.clone(), b2_notice.meta(0, b2_rev))].into(),
        reserved_slots: Default::default(),
        purge_slots: Default::default(),
    };
    h.bus.set_release_record("claude", b2_index.clone());

    h.bus.unblock_notice_purges();
    paused_until("Bridge A stopped after retry CAS purge Conflict", || {
        h.bus.lease_stops().contains_key(&controller)
    })
    .await;
    assert_eq!(
        h.bus.release_notice("claude", 0),
        Some(b2_notice),
        "Part B: replacement pending notice must survive delayed retry CAS purge"
    );
    assert_eq!(
        h.bus.release_record("claude"),
        Some(b2_index),
        "Part B: replacement index stays intact"
    );
    stop_paused(tx_a, j_a).await;
}

/// r5 forge review 5569 (P1 · `inbox_record.rs:1625`): when Phase 3 commits the final
/// decision and notice on the broker but loses its reply, and subsequent inline retries
/// cannot read the hub, the retry timer reconciles the broker record BEFORE syncing dirty
/// local state or purging slots. Stopping before TERM and restarting carries out the saved
/// decision without re-running the handled delivery.
#[tokio::test(start_paused = true)]
async fn retry_timer_reconciles_lost_phase3_reply_before_sync_or_purge_and_survives_restart() {
    let mut h = harness();
    headless_controller(&mut h);
    h.opts.hub_retry = Duration::from_millis(50);
    h.opts
        .bins
        .insert(Runtime::Codex, h.bin.join("missing-codex"));

    let (tx_a, j_a) = h.start(&["claude"]);
    paused_until("Bridge A adopted gen 1", || {
        h.bus
            .release_record("claude")
            .and_then(|r| r.fence)
            .is_some_and(|f| f.generation == 1)
    })
    .await;

    h.bus.hold_notice_puts();
    let seq = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: lost phase 3 reply"),
    );
    paused_until(
        "Bridge A could not start, committed Phase 1 reservation, and paused before Phase 2 put",
        || {
            h.bus.notice_puts_held() == 1
                && h.bus
                    .release_record("claude")
                    .is_some_and(|r| r.reserved_slots.get(&0) == Some(&0))
        },
    )
    .await;

    // Phase 3 commits the final decision + notice and loses its reply; the next 3 reads
    // fail (2 remaining attempts in `finish` + 1 inline `flush_releasing` in the loop),
    // leaving recovery to `tick_release_retry`. Fail TERM so we can stop before TERM.
    h.bus.lose_release_write_replies(1);
    h.bus.fail_release_reads(3);
    h.bus.fail_term(seq, usize::MAX);
    h.bus.unblock_notice_puts();

    paused_until(
        "retry timer reconciled committed Phase 3 record and dropped seq from owed",
        || {
            h.bus
                .held_record("claude")
                .is_some_and(|r| !r.owed.contains(&seq))
        },
    )
    .await;
    // Allow several retry ticks to run while TERM still fails.
    settle(Duration::from_millis(180)).await;
    assert!(
        h.bus.events(seq).is_empty(),
        "TERM is still blocked before restart"
    );
    let rec = h.bus.release_record("claude").unwrap();
    assert!(
        rec.decisions.contains_key(&seq),
        "committed decision must stay intact on broker: {rec:?}"
    );
    assert_eq!(
        rec.notices.len(),
        1,
        "committed notice metadata must stay intact on broker: {rec:?}"
    );
    assert!(
        rec.reserved_slots.is_empty(),
        "bare reservation must never overwrite committed decision: {rec:?}"
    );
    assert_eq!(
        h.bus.release_notice_puts(),
        1,
        "notice slot payload must not be purged and rewritten"
    );
    assert!(
        h.bus.release_notice_live("claude", 0),
        "committed notice payload in slot 0 must stay live before TERM"
    );
    let history = h.bus.release_records("claude");
    let first_committed = history
        .iter()
        .position(|r| r.decisions.contains_key(&seq) && r.notices.len() == 1)
        .expect("Phase 3 decision+notice committed");
    assert!(
        history[first_committed + 1..].iter().all(|r| {
            !(r.decisions.is_empty() && r.notices.is_empty() && !r.reserved_slots.is_empty())
        }),
        "broker record must never revert from committed decision+notice to bare reservation: {history:?}"
    );

    // Simulate crash before TERM, then restart a fresh bridge and redeliver `seq`.
    stop_paused(tx_a, j_a).await;
    h.bus.fail_term(seq, 0);
    let (tx_b, j_b) = h.start(&["claude"]);
    h.bus.redeliver(
        "claude",
        seq,
        message(Kind::Note, "coord", "[coord] Alert: lost phase 3 reply"),
    );
    paused_until(
        "restarted bridge terminated saved decision and sent the notice once",
        || {
            h.bus.events(seq) == [Ev::Term]
                && h.bus.sent_containing("cannot start a turn in").len() == 1
                && h.bus.release_record("claude").is_some_and(|r| r.is_empty())
                && !h.bus.release_notice_live("claude", 0)
        },
    )
    .await;
    assert_eq!(
        h.calls("codex").len(),
        0,
        "handled delivery must never run a turn after restart"
    );
    stop_paused(tx_b, j_b).await;
}

/// r5 forge review 5569 (P2 · `completion.rs:414`): ordinary (non-headless) seats have no
/// durable release index and keep one cannot-start notice per failed turn across the
/// 256/257 delivery boundary.
#[tokio::test(start_paused = true)]
async fn ordinary_seat_keeps_one_cannot_start_notice_across_256_257_boundary() {
    for count in [256usize, 257usize] {
        let mut h = harness();
        h.opts
            .bins
            .insert(Runtime::Codex, h.bin.join("missing-codex"));
        let seqs: Vec<u64> = (0..count)
            .map(|i| {
                h.bus.push(
                    "w1",
                    Note::new(seat("claude"), seat("w1"), Kind::Note, format!("note {i}")),
                )
            })
            .collect();
        let (tx, j) = h.start(&["w1"]);
        paused_until(
            "all deliveries terminated and cannot-start notice sent",
            || {
                seqs.iter().all(|&s| h.bus.events(s) == [Ev::Term])
                    && !h.bus.sent_containing("cannot start a turn in").is_empty()
            },
        )
        .await;
        settle(Duration::from_millis(150)).await;
        let notices = h.bus.sent_containing("cannot start a turn in");
        assert_eq!(
            notices.len(),
            1,
            "ordinary seat with {count} deliveries must send exactly one cannot-start notice"
        );
        assert!(
            notices[0]
                .body
                .contains(&format!("seq {} note from claude", seqs[0])),
            "notice must reference first delivery for count={count}"
        );
        stop_paused(tx, j).await;
    }
}

/// r5 forge review 5777 (P1 · `inbox_record.rs:761, :874`): after a Phase 3 commit loses
/// its reply, a lagged direct-get read returning the reservation revision must NEVER let
/// cleanup purge the committed notice payload. Claiming cleanup with an index CAS at the
/// reservation revision fails with `Conflict` against the committed index, rereads and
/// adopts the committed notice (or retries cleanly if reads stay lagged), and a fresh
/// restart before TERM terminates once and delivers the cannot-start notice once.
#[tokio::test(start_paused = true)]
async fn stale_reservation_read_after_lost_phase3_reply_preserves_notice_payload_across_restart() {
    // Test both 1 lagged recovery read (r5's exact repro) and 6 consecutive lagged reads
    // spanning inline retries and `tick_release_retry`.
    for stale_reads in [1usize, 6usize] {
        let mut h = harness();
        headless_controller(&mut h);
        h.opts.hub_retry = Duration::from_millis(50);
        h.opts
            .bins
            .insert(Runtime::Codex, h.bin.join("missing-codex"));

        let (tx_a, j_a) = h.start(&["claude"]);
        paused_until("Bridge A adopted gen 1", || {
            h.bus
                .release_record("claude")
                .and_then(|r| r.fence)
                .is_some_and(|f| f.generation == 1)
        })
        .await;

        h.bus.hold_notice_puts();
        let seq = h.bus.push(
            "claude",
            message(
                Kind::Note,
                "coord",
                &format!("[coord] Alert: lagged read after lost Phase 3 ({stale_reads})"),
            ),
        );
        paused_until(
            "Bridge A could not start, committed Phase 1 reservation, and paused before Phase 2 put",
            || {
                h.bus.notice_puts_held() == 1
                    && h.bus
                        .release_record("claude")
                        .is_some_and(|r| r.reserved_slots.get(&0) == Some(&0))
            },
        )
        .await;

        let (reserve_rec, reserve_rev) = h.bus.release_record_with_rev("claude").unwrap();
        // Phase 3 commits the final decision + notice on the broker leader and loses its
        // reply; the next `stale_reads` direct-get reads return the lagged reservation.
        // Fail TERM so we stop before TERM and recover with fresh in-memory state.
        h.bus.lose_release_write_replies(1);
        h.bus
            .lag_release_reads(reserve_rec, reserve_rev, stale_reads);
        h.bus.fail_term(seq, usize::MAX);
        h.bus.unblock_notice_puts();

        paused_until(
            "cleanup-claim CAS conflicted, adopted committed decision+notice, and dropped seq from owed",
            || {
                h.bus
                    .held_record("claude")
                    .is_some_and(|r| !r.owed.contains(&seq))
            },
        )
        .await;
        settle(Duration::from_millis(150)).await;
        assert!(
            h.bus.events(seq).is_empty(),
            "stale_reads={stale_reads}: TERM still blocked before restart"
        );
        assert!(
            h.bus.release_notice_live("claude", 0),
            "stale_reads={stale_reads}: committed notice payload must NOT be purged on stale read"
        );
        assert_eq!(
            h.bus.release_notice_puts(),
            1,
            "stale_reads={stale_reads}: notice payload written once"
        );
        let rec = h.bus.release_record("claude").unwrap();
        assert!(
            rec.decisions.contains_key(&seq)
                && rec.notices.len() == 1
                && rec.reserved_slots.is_empty()
                && rec.purge_slots.is_empty(),
            "stale_reads={stale_reads}: broker index keeps committed decision and notice: {rec:?}"
        );

        // Crash/stop before TERM, then recover with fresh in-memory state and redeliver.
        stop_paused(tx_a, j_a).await;
        h.bus.fail_term(seq, 0);
        let (tx_b, j_b) = h.start(&["claude"]);
        h.bus.redeliver(
            "claude",
            seq,
            message(
                Kind::Note,
                "coord",
                &format!("[coord] Alert: lagged read after lost Phase 3 ({stale_reads})"),
            ),
        );
        paused_until(
            "fresh restart terminated once, delivered the notice once, and cleared index",
            || {
                h.bus.events(seq) == [Ev::Term]
                    && h.bus.sent_containing("cannot start a turn in").len() == 1
                    && h.bus.release_record("claude").is_some_and(|r| r.is_empty())
                    && !h.bus.release_notice_live("claude", 0)
            },
        )
        .await;
        assert_eq!(
            h.calls("codex").len(),
            0,
            "stale_reads={stale_reads}: handled delivery never runs a turn"
        );
        stop_paused(tx_b, j_b).await;
    }
}

/// r5 forge reviews 5816 (P1 · `inbox_record.rs:1639`) & 5827 (P2 · `inbox_record.rs:1657`):
/// after restart with a valid committed payload at `slot_rev`, a lagged payload lookup
/// returning an earlier absent revision (`rev = 0`), an earlier mismatched body
/// (`rev < slot_rev`), or an earlier payload with the SAME notice ID and a different
/// failure body (`rev < slot_rev`) must retain the pending notice and retry without
/// caching, sending, dropping, or purging it, then deliver the committed body once when
/// reads catch up. A genuinely missing/purged slot at `rev >= slot_rev` still cleans up.
#[tokio::test(start_paused = true)]
async fn stale_notice_slot_read_after_restart_retains_notice_and_delivers_on_retry() {
    use hgl_ai_bus::{NoticeReason, PendingNotice};

    let controller = seat("claude");
    for case in [
        "absent_rev_0",
        "stale_mismatched_body_below_slot_rev",
        "stale_same_id_different_body_below_slot_rev",
    ] {
        let mut h = harness();
        headless_controller(&mut h);
        h.opts.hub_retry = Duration::from_millis(50);
        h.opts
            .bins
            .insert(Runtime::Codex, h.bin.join("missing-codex"));

        let (tx_a, j_a) = h.start(&["claude"]);
        paused_until("Bridge A adopted gen 1", || {
            h.bus
                .release_record("claude")
                .and_then(|r| r.fence)
                .is_some_and(|f| f.generation == 1)
        })
        .await;

        let seq = h.bus.push(
            "claude",
            message(Kind::Note, "coord", &format!("[coord] Alert: {case}")),
        );
        h.bus.fail_term(seq, usize::MAX);
        paused_until(
            "Bridge A persisted decision and notice payload in slot 0 before TERM",
            || {
                h.bus.release_notice_live("claude", 0)
                    && h.bus
                        .release_record("claude")
                        .is_some_and(|r| r.decisions.contains_key(&seq) && r.notices.len() == 1)
            },
        )
        .await;
        let meta = h
            .bus
            .release_record("claude")
            .unwrap()
            .notices
            .values()
            .next()
            .unwrap()
            .clone();
        let slot_rev = meta.slot_rev;
        assert!(slot_rev > 0, "{case}: slot_rev must be recorded");
        stop_paused(tx_a, j_a).await;

        // Inject lagged slot reads below `slot_rev`, then restart with fresh in-memory
        // state and allow TERM to succeed.
        match case {
            "absent_rev_0" => {
                h.bus.lag_notice_reads("claude", 0, None, 0, 2);
            }
            "stale_mismatched_body_below_slot_rev" => {
                let old_notice = PendingNotice {
                    id: hgl_ai_proto::cannot_start_notice_id(&controller, &[9999]),
                    reason: NoticeReason::CannotStart,
                    wait_for: [9999].into(),
                    after_seq: 9999,
                    from: controller.clone(),
                    task: None,
                    body:
                        "[bridge] cannot start a turn in the inbox directory: older slot occupant"
                            .into(),
                    created_at: chrono::Utc::now(),
                };
                h.bus
                    .lag_notice_reads("claude", 0, Some(old_notice), slot_rev - 1, 2);
            }
            "stale_same_id_different_body_below_slot_rev" => {
                // Same stable notice ID as the committed final payload, but an earlier
                // uncommitted attempt's failure body at a lower slot revision.
                let first_failure = PendingNotice {
                    id: meta.id.clone(),
                    reason: NoticeReason::CannotStart,
                    wait_for: [seq].into(),
                    after_seq: seq,
                    from: controller.clone(),
                    task: None,
                    body: "[bridge] cannot start a turn in the inbox directory: first attempt"
                        .into(),
                    created_at: chrono::Utc::now(),
                };
                h.bus
                    .lag_notice_reads("claude", 0, Some(first_failure), slot_rev - 1, 2);
            }
            _ => unreachable!(),
        }
        h.bus.fail_term(seq, 0);
        let (tx_b, j_b) = h.start(&["claude"]);
        h.bus.redeliver(
            "claude",
            seq,
            message(Kind::Note, "coord", &format!("[coord] Alert: {case}")),
        );
        paused_until(
            "restarted bridge retained notice across lagged slot reads and sent it once",
            || {
                h.bus.events(seq) == [Ev::Term]
                    && h.bus.sent_containing("cannot start a turn in").len() == 1
                    && h.bus.release_record("claude").is_some_and(|r| r.is_empty())
                    && !h.bus.release_notice_live("claude", 0)
            },
        )
        .await;
        let sent = h.bus.sent_containing("cannot start a turn in");
        assert_eq!(sent.len(), 1, "{case}: exactly one notice sent");
        assert!(
            sent[0].body.contains("missing-codex"),
            "{case}: must publish the committed body, got: {}",
            sent[0].body
        );
        assert!(
            !sent[0].body.contains("first attempt"),
            "{case}: must never publish a stale lower-revision body, got: {}",
            sent[0].body
        );
        assert_eq!(
            h.calls("codex").len(),
            0,
            "{case}: handled delivery never runs a turn"
        );
        stop_paused(tx_b, j_b).await;
    }

    // Sanity check: if slot 0 truly IS purged at `rev > slot_rev`, cleanup drops the
    // unrecoverable notice instead of retrying forever.
    let mut h = harness();
    headless_controller(&mut h);
    h.opts.hub_retry = Duration::from_millis(50);
    let dead_id = hgl_ai_proto::dead_letter_notice_id(&controller, 777);
    let dead = PendingNotice {
        id: dead_id.clone(),
        reason: NoticeReason::DeadLetter,
        wait_for: Default::default(),
        after_seq: 777,
        from: controller.clone(),
        task: None,
        body: "[bridge] Dead letter: purged payload".into(),
        created_at: chrono::Utc::now(),
    };
    let slot_rev = h.bus.set_release_notice("claude", 0, dead.clone());
    let _purged_rev = h
        .bus
        .purge_release_notice_at("claude", 0, slot_rev)
        .unwrap();
    h.bus.set_release_record(
        "claude",
        hgl_ai_bus::InboxRelease {
            notes_stream: None,
            fence: None,
            decisions: Default::default(),
            notices: [(dead_id, dead.meta(0, slot_rev))].into(),
            reserved_slots: Default::default(),
            purge_slots: Default::default(),
        },
    );
    let (tx, j) = h.start(&["claude"]);
    paused_until(
        "genuinely purged slot at rev > slot_rev drops unrecoverable notice and empties index",
        || h.bus.release_record("claude").is_some_and(|r| r.is_empty()),
    )
    .await;
    stop_paused(tx, j).await;
}

/// r5 forge review 5816 (P2 · `inbox_record.rs:738`): after generation 2 restarts and
/// claims the seat lease and index, a lagged read returning generation 1's older revision
/// must be rejected BEFORE interpreting the fence mismatch across:
/// - Part A: recovery (`reconcile_uncertain_release_write`),
/// - Part B: index-CAS conflict (`put_release_record`),
/// - Part C: cleanup conflict (`confirm_fence_ownership` in `flush_purge_slots`).
#[tokio::test(start_paused = true)]
async fn stale_older_generation_read_does_not_displace_current_holder_across_recovery_cleanup_and_cas_conflict()
 {
    use hgl_ai_bus::{InboxRelease, NoticeReason, PendingNotice, ReleaseFence};

    let controller = seat("claude");
    let gen1_fence = ReleaseFence {
        generation: 1,
        lease_token: "prior-gen1-token".into(),
    };

    // Part A: recovery (`reconcile_uncertain_release_write`) sees gen 1's older revision.
    {
        let mut h = harness();
        headless_controller(&mut h);
        h.opts.hub_retry = Duration::from_millis(50);
        h.opts
            .bins
            .insert(Runtime::Codex, h.bin.join("missing-codex"));

        let gen1_rec = InboxRelease {
            notes_stream: None,
            fence: Some(gen1_fence.clone()),
            ..Default::default()
        };
        let gen1_rev = h.bus.set_release_record("claude", gen1_rec.clone());

        let (tx, j) = h.start(&["claude"]);
        paused_until("gen 2 adopted over gen 1", || {
            h.bus
                .release_record("claude")
                .and_then(|r| r.fence)
                .is_some_and(|f| f.generation == 2)
        })
        .await;

        h.bus.hold_notice_puts();
        let seq = h.bus.push(
            "claude",
            message(Kind::Note, "coord", "[coord] Alert: gen1 stale recovery"),
        );
        paused_until("gen 2 paused before Phase 2 put", || {
            h.bus.notice_puts_held() == 1
        })
        .await;
        h.bus.lose_release_write_replies(1);
        h.bus.lag_release_reads(gen1_rec, gen1_rev, 2);
        h.bus.unblock_notice_puts();

        paused_until(
            "Part A: gen 2 ignored stale gen-1 recovery read, terminated seq, and sent notice",
            || {
                h.bus.events(seq) == [Ev::Term]
                    && h.bus.sent_containing("cannot start a turn in").len() == 1
                    && h.bus.release_record("claude").is_some_and(|r| r.is_empty())
                    && !h.bus.release_notice_live("claude", 0)
            },
        )
        .await;
        assert!(
            !h.bus.lease_stops().contains_key(&controller),
            "Part A: current gen-2 holder must not be falsely displaced by stale gen-1 read"
        );
        stop_paused(tx, j).await;
    }

    // Part B: index-CAS conflict (`put_release_record`) sees gen 1's older revision.
    {
        let mut h = harness();
        headless_controller(&mut h);
        h.opts.hub_retry = Duration::from_millis(50);
        h.opts
            .bins
            .insert(Runtime::Codex, h.bin.join("missing-codex"));

        let gen1_rec = InboxRelease {
            notes_stream: None,
            fence: Some(gen1_fence.clone()),
            ..Default::default()
        };
        let gen1_rev = h.bus.set_release_record("claude", gen1_rec.clone());

        let (tx, j) = h.start(&["claude"]);
        paused_until("Part B: gen 2 adopted over gen 1", || {
            h.bus
                .release_record("claude")
                .and_then(|r| r.fence)
                .is_some_and(|f| f.generation == 2)
        })
        .await;

        h.bus.hold_notice_puts();
        let seq = h.bus.push(
            "claude",
            message(
                Kind::Note,
                "coord",
                "[coord] Alert: gen1 stale CAS conflict",
            ),
        );
        paused_until(
            "Part B: gen 2 reserved slot 0 and paused at Phase 2",
            || {
                h.bus.notice_puts_held() == 1
                    && h.bus
                        .release_record("claude")
                        .is_some_and(|r| r.reserved_slots.get(&0) == Some(&0))
            },
        )
        .await;
        let (reserve_rec, reserve_rev) = h.bus.release_record_with_rev("claude").unwrap();
        h.bus.lose_release_write_replies(1);
        // 1st read (`reconcile_uncertain_release_write`) returns gen 2's reservation ->
        // triggers `claim_cleanup_slots` CAS at `reserve_rev`, which conflicts against the
        // committed Phase 3; 2nd read (inside `put_release_record` Conflict handler) returns
        // gen 1's older revision!
        h.bus.lag_release_reads(reserve_rec, reserve_rev, 1);
        h.bus.lag_release_reads(gen1_rec, gen1_rev, 1);
        h.bus.unblock_notice_puts();

        paused_until(
            "Part B: gen 2 ignored stale gen-1 read on CAS conflict, adopted notice, and sent it",
            || {
                h.bus.events(seq) == [Ev::Term]
                    && h.bus.sent_containing("cannot start a turn in").len() == 1
                    && h.bus.release_record("claude").is_some_and(|r| r.is_empty())
                    && !h.bus.release_notice_live("claude", 0)
            },
        )
        .await;
        assert!(
            !h.bus.lease_stops().contains_key(&controller),
            "Part B: current gen-2 holder must not be falsely displaced on index-CAS conflict"
        );
        stop_paused(tx, j).await;
    }

    // Part C: cleanup conflict (`confirm_fence_ownership` in `flush_purge_slots`) sees
    // gen 1's older revision.
    {
        let mut h = harness();
        headless_controller(&mut h);
        h.opts.hub_retry = Duration::from_millis(50);

        let orphan = PendingNotice {
            id: hgl_ai_proto::dead_letter_notice_id(&controller, 888),
            reason: NoticeReason::DeadLetter,
            wait_for: [888].into(),
            after_seq: 888,
            from: controller.clone(),
            task: None,
            body: "[bridge] Dead letter: gen1 orphan for cleanup conflict".into(),
            created_at: chrono::Utc::now(),
        };
        let _orphan_rev = h.bus.set_release_notice("claude", 0, orphan);
        let gen1_rec = InboxRelease {
            notes_stream: None,
            fence: Some(gen1_fence),
            decisions: Default::default(),
            notices: Default::default(),
            reserved_slots: [(0, 0)].into(),
            purge_slots: Default::default(),
        };
        let gen1_rev = h.bus.set_release_record("claude", gen1_rec.clone());

        h.bus.hold_notice_states();
        let (tx, j) = h.start(&["claude"]);
        paused_until(
            "Part C: gen 2 adopted, claimed cleanup, hit purge Conflict, and paused in notice_state",
            || h.bus.notice_states_held() == 1,
        )
        .await;
        // Inject gen 1's older revision for `confirm_fence_ownership` right after
        // `inbox_release_notice_state`.
        h.bus.lag_release_reads(gen1_rec, gen1_rev, 1);
        h.bus.unblock_notice_states();

        paused_until(
            "Part C: gen 2 rejected stale gen-1 read, retried, purged orphan slot 0, and emptied index",
            || {
                !h.bus.release_notice_live("claude", 0)
                    && h.bus
                        .release_record("claude")
                        .is_some_and(|r| r.is_empty())
            },
        )
        .await;
        assert!(
            !h.bus.lease_stops().contains_key(&controller),
            "Part C: current gen-2 holder must not be falsely displaced on cleanup conflict"
        );
        stop_paused(tx, j).await;
    }
}
