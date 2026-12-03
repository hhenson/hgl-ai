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
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    eventually("the previous record is adopted", || {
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
    eventually("held for the tick", || h.bus.progressed(held)).await;
    eventually("the lost write is repeated", || {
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
    eventually("the running decision is owed", || {
        h.bus
            .held_record("claude")
            .is_some_and(|rec| rec.owed.contains(&decision))
    })
    .await;
    std::fs::write(&gate, "").unwrap();
    eventually("the decision is handled", || {
        h.bus.events(decision) == [Ev::Ack]
    })
    .await;

    // First the batch cannot leave the held record: nothing is acked and the tick
    // returns. Then the hub takes the held delivery's ack but the reply is lost: it
    // stays settling, and the tick returns until a later ack is confirmed.
    h.bus.fail_settling(held, crate::inbox_record::SETTLE_TRIES);
    h.bus.lose_ack_reply(held);
    let tick = h
        .bus
        .push("claude", message(Kind::Tick, "console", "tick checklist"));
    eventually("the tick settles", || {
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
    eventually("the record holds only adopted entries", || {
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
    stop(tx, j).await;
}

/// r6 6156880875: deliveries done with are acked only once the record drops them. A
/// completed turn's notes wait while writes are refused, and moot queued notes wait
/// where no turn can start them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    eventually("the decision runs", || h.calls("codex").len() == 1).await;
    let assign = h
        .bus
        .push("claude", note(Kind::Assign, "claude", 7, "work"));
    eventually("the assignment waits behind the turn", || {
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
    eventually("the end is handled", || {
        h.bus.events(closed).last() == Some(&Ev::Ack)
    })
    .await;
    // The decision's turn ends while writes are refused.
    h.bus.refuse_held_records(true);
    std::fs::write(&gate, "").unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        h.bus.events(decision).is_empty(),
        "not acked before the record"
    );
    assert!(h.bus.events(assign).is_empty());
    assert_eq!(h.calls("codex").len(), 1, "the moot assignment never runs");

    h.bus.refuse_held_records(false);
    h.bus.fail_removal(assign, 0);
    eventually("both are acked once the record drops them", || {
        h.bus.events(decision) == [Ev::Ack] && h.bus.events(assign) == [Ev::Ack]
    })
    .await;
    assert_eq!(h.calls("codex").len(), 1);
    for (rec, acked) in h.bus.held_records("claude") {
        assert!(rec.owed.is_disjoint(&acked), "{rec:?} after acks {acked:?}");
    }
    stop(tx, j).await;
}

/// r6 6156880875: a handle buffered before this bridge's confirmed ack is not held
/// again, and one whose ack is unconfirmed stays settling rather than held. The
/// previous record is adopted before a delivery is removed from it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    h.bus.fail_held_reads(crate::inbox_record::SETTLE_TRIES);
    let (tx, j) = h.start(&["claude"]);
    eventually("the owed decision is handled", || {
        h.bus.events(owed) == [Ev::Ack]
    })
    .await;

    let held = h.bus.push("claude", disk_notice());
    let unconfirmed = h.bus.push("claude", disk_notice());
    eventually("both held", || {
        h.bus.progressed(held) && h.bus.progressed(unconfirmed)
    })
    .await;
    h.bus.lose_ack_reply(unconfirmed);
    let tick = h
        .bus
        .push("claude", message(Kind::Tick, "console", "tick checklist"));
    eventually("the tick returns for the unconfirmed ack", || {
        h.bus.events(tick).iter().any(|e| matches!(e, Ev::Nak(_)))
    })
    .await;
    // Handles of both, buffered before the acks, arrive after them.
    h.bus.redeliver("claude", held, disk_notice());
    h.bus.redeliver("claude", unconfirmed, disk_notice());
    eventually("the tick settles", || {
        h.bus.events(tick).last() == Some(&Ev::Ack)
    })
    .await;
    eventually("the stale handle is acked", || {
        h.bus.events(held) == [Ev::Ack, Ev::Ack]
    })
    .await;
    eventually("the record empties", || {
        h.bus.held_record("claude") == Some(InboxHeld::default())
    })
    .await;
    for (rec, acked) in h.bus.held_records("claude") {
        assert!(rec.held.is_disjoint(&acked), "{rec:?} after acks {acked:?}");
        assert!(rec.owed.is_disjoint(&acked), "{rec:?} after acks {acked:?}");
    }
    stop(tx, j).await;
}

/// r6 6158102452, 6159253333 and hgl-ai#764: a dead-letter decision is persisted before
/// dropping the delivery from the watchdog record and before termination. A stop after
/// the release write commits carries out the saved termination after restart without
/// running the note again, and sends the dead-letter notice once with a stable message ID.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dead_letters_persist_decision_across_restart_without_replaying() {
    let mut h = harness();
    headless_controller(&mut h);
    h.opts.max_failures = 1;
    h.script("codex", "echo failing on purpose >&2; exit 9");
    let dead_letters = |h: &H| h.bus.sent_containing("[bridge] Dead letter:").len();

    let failing = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: this turn fails"),
    );
    h.bus.fail_removal(failing, usize::MAX);
    let (tx, j) = h.start(&["claude"]);
    eventually("the turn fails and persists its release decision", || {
        h.calls("codex").len() == 1
            && h.bus
                .release_record("claude")
                .is_some_and(|rec| rec.decisions.contains_key(&failing))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        h.bus.events(failing).is_empty(),
        "not terminated before the watchdog record drops it"
    );
    assert_eq!(dead_letters(&h), 0, "not reported before termination");

    // Stopped after persisting the release decision and before termination: even if the
    // first release-record read fails at startup, the restarted bridge waits until it
    // adopts the decision, terminates without running codex again, and reports once.
    stop(tx, j).await;
    h.bus.fail_removal(failing, 0);
    h.bus.fail_release_reads(2);
    let (tx, j) = h.start(&["claude"]);
    eventually("terminated without replaying", || {
        h.bus.events(failing).last() == Some(&Ev::Term)
    })
    .await;
    assert_eq!(h.calls("codex").len(), 1, "not replayed after the restart");
    eventually("reported once", || dead_letters(&h) == 1).await;
    let want_id = hgl_ai_proto::dead_letter_notice_id(&seat("claude"), failing);
    assert!(
        h.bus
            .sent_id_calls()
            .iter()
            .any(|(id, n)| id == &want_id && n.body.contains("[bridge] Dead letter:")),
        "stable dead-letter message ID"
    );
    eventually("release record empties after send confirmation", || {
        h.bus.release_record("claude") == Some(hgl_ai_bus::InboxRelease::default())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(dead_letters(&h), 1);
    stop(tx, j).await;
}

/// hgl-ai#764: a release decision must be persisted before the watchdog record drops the
/// delivery or settles it. If release writes are refused before a stop, the note stays
/// owed and replays cleanly after restart; if a release write's reply is lost after
/// committing, the restarted bridge honors the committed decision without replaying.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn release_decision_must_persist_before_dropping_or_settling() {
    let mut h = harness();
    headless_controller(&mut h);
    let decision = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: persist first"),
    );
    h.bus.refuse_release_records(true);
    let (tx, j) = h.start(&["claude"]);
    eventually("turn ran while release writes refused", || {
        h.calls("codex").len() == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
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
    stop(tx, j).await;
    h.bus.refuse_release_records(false);
    // Commit the release write but lose its reply, so the bridge never sees confirmation
    // and cannot ack before stopping.
    h.bus.lose_release_write_replies(usize::MAX);
    let (tx, j) = h.start(&["claude"]);
    eventually("replayed once and committed release record", || {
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
    stop(tx, j).await;

    // On restart, the committed release decision is honored without a third turn.
    h.bus.lose_release_write_replies(0);
    let (tx, j) = h.start(&["claude"]);
    eventually("acked from committed release decision", || {
        h.bus.events(decision).last() == Some(&Ev::Ack)
    })
    .await;
    assert_eq!(h.calls("codex").len(), 2, "no third turn");
    eventually("release record empties", || {
        h.bus.release_record("claude") == Some(hgl_ai_bus::InboxRelease::default())
    })
    .await;
    stop(tx, j).await;
}

/// r6 6159253333 (inbox_record.rs:307): a release decision whose ACK or TERM fails stays
/// pending across subsequent refreshes and restarts, and is retried on redelivery without
/// running the note again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_ack_and_term_keep_their_decisions_across_refresh_and_restart() {
    // Part 1: failed ACK stays pending and retries on redelivery after restart.
    let mut h = harness();
    headless_controller(&mut h);
    let ack_note = message(Kind::Note, "coord", "[coord] Alert: ack fails once");
    let seq = h.bus.push("claude", ack_note.clone());
    h.bus.fail_ack(seq, 1);
    let (tx, j) = h.start(&["claude"]);
    eventually("turn ran and ack failed once", || {
        h.calls("codex").len() == 1
            && h.bus
                .release_record("claude")
                .is_some_and(|rec| rec.decisions.contains_key(&seq))
    })
    .await;
    // Trigger an unrelated refresh (a held disk notice) to prove refresh never erases it.
    let unrelated = h.bus.push("claude", disk_notice());
    eventually("unrelated note held and refreshed", || {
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
    stop(tx, j).await;

    // Restart and redeliver `seq`: acks without running a second turn.
    h.bus.redeliver("claude", seq, ack_note);
    let (tx, j) = h.start(&["claude"]);
    eventually("retried ack succeeds", || h.bus.events(seq) == [Ev::Ack]).await;
    assert_eq!(h.calls("codex").len(), 1, "no second turn on redelivery");
    eventually("decision cleared after confirmed ack", || {
        h.bus.release_record("claude") == Some(hgl_ai_bus::InboxRelease::default())
    })
    .await;
    stop(tx, j).await;

    // Part 2: failed TERM stays pending, sends no notice, and retries on redelivery.
    let mut h = harness();
    headless_controller(&mut h);
    h.opts.max_failures = 1;
    h.script("codex", "echo boom >&2; exit 9");
    let term_note = message(Kind::Note, "coord", "[coord] Alert: term fails once");
    let seq = h.bus.push("claude", term_note.clone());
    h.bus.fail_term(seq, 1);
    let (tx, j) = h.start(&["claude"]);
    eventually("turn failed and term failed once", || {
        h.calls("codex").len() == 1
            && h.bus
                .release_record("claude")
                .is_some_and(|rec| rec.decisions.contains_key(&seq))
    })
    .await;
    let unrelated = h.bus.push("claude", disk_notice());
    eventually("unrelated refresh after failed term", || {
        h.bus
            .held_record("claude")
            .is_some_and(|rec| rec.held.contains(&unrelated))
    })
    .await;
    assert!(h.bus.events(seq).is_empty());
    assert!(
        h.bus.sent_containing("[bridge] Dead letter:").is_empty(),
        "no dead-letter notice before term succeeds"
    );
    assert!(
        h.bus
            .release_record("claude")
            .is_some_and(|rec| rec.decisions.contains_key(&seq) && rec.notices.len() == 1),
        "failed term decision and pending notice survive refresh"
    );
    stop(tx, j).await;

    h.bus.redeliver("claude", seq, term_note);
    let (tx, j) = h.start(&["claude"]);
    eventually("retried term succeeds", || h.bus.events(seq) == [Ev::Term]).await;
    assert_eq!(
        h.calls("codex").len(),
        1,
        "no second turn after failed term"
    );
    eventually("dead-letter notice sent once", || {
        h.bus.sent_containing("[bridge] Dead letter:").len() == 1
    })
    .await;
    eventually("release record empties", || {
        h.bus.release_record("claude") == Some(hgl_ai_bus::InboxRelease::default())
    })
    .await;
    stop(tx, j).await;
}

/// r6 6159253333 (inbox_record.rs:376): a saved TERM decision and its pending notice
/// survive an unrelated tick settling first, and are carried out when the delayed
/// redelivery finally arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delayed_saved_term_survives_an_unrelated_tick_settlement() {
    use hgl_ai_bus::{InboxRelease, NoticeReason, PendingNotice, ReleaseDecision, ReleaseEntry};

    let mut h = harness();
    headless_controller(&mut h);
    let delayed = 500u64;
    let notice_id = hgl_ai_proto::dead_letter_notice_id(&seat("claude"), delayed);
    let now = chrono::Utc::now();
    h.bus.set_release_record(
        "claude",
        InboxRelease {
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
            notices: [(
                notice_id.clone(),
                PendingNotice {
                    id: notice_id.clone(),
                    reason: NoticeReason::DeadLetter,
                    wait_for: [delayed].into(),
                    from: seat("claude"),
                    task: None,
                    body: "[bridge] Dead letter: delayed failure".into(),
                    created_at: now,
                },
            )]
            .into(),
        },
    );
    let (tx, j) = h.start(&["claude"]);
    // An unrelated held note and tick settle before `delayed` comes back.
    let held = h.bus.push("claude", disk_notice());
    eventually("held", || h.bus.progressed(held)).await;
    let tick = h
        .bus
        .push("claude", message(Kind::Tick, "console", "tick checklist"));
    eventually("unrelated tick settles", || {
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
    eventually("delayed delivery terminated", || {
        h.bus.events(delayed) == [Ev::Term]
    })
    .await;
    assert_eq!(h.calls("codex").len(), 1, "delayed delivery never ran");
    eventually("delayed dead-letter notice sent", || {
        h.bus
            .sent_containing("[bridge] Dead letter: delayed failure")
            .len()
            == 1
    })
    .await;
    eventually("release record empties", || {
        h.bus.release_record("claude") == Some(InboxRelease::default())
    })
    .await;
    stop(tx, j).await;
}

/// r6 6159253333 (inbox_record.rs:46): `CannotStart` stays distinct from `DeadLetter`
/// across failed release writes, partial termination and restart. No notice is sent while
/// any delivery sharing it remains unterminated, and after restart the matching
/// cannot-start notice (never a dead-letter notice) is delivered once with a stable ID.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    eventually("both notes queued and owed", || {
        h.bus
            .held_record("claude")
            .is_some_and(|rec| rec.owed.contains(&n1) && rec.owed.contains(&n2))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(h.bus.events(n1).is_empty() && h.bus.events(n2).is_empty());
    assert_eq!(dropped(&h), 0, "no notice while release writes refused");

    // Allow release persistence, but fail termination of `n2` once so only `n1` settles.
    h.bus.fail_term(n2, 1);
    h.bus.refuse_release_records(false);
    eventually("first note terminated while second stays pending", || {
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
    stop(tx, j).await;

    // Restart and redeliver `n2`: finishes terminating and sends the cannot-start notice,
    // never a dead-letter notice.
    h.bus.redeliver("claude", n2, n2_msg);
    let (tx, j) = h.start(&["claude"]);
    eventually("second note terminated after restart", || {
        h.bus.events(n2) == [Ev::Term]
    })
    .await;
    eventually("cannot-start notice sent once", || dropped(&h) == 1).await;
    assert_eq!(dead_letters(&h), 0, "never misclassified as dead letter");
    let want_id = hgl_ai_proto::cannot_start_notice_id(&seat("claude"), &[n1, n2]);
    assert!(
        h.bus
            .sent_id_calls()
            .iter()
            .any(|(id, n)| id == &want_id && n.body.contains("cannot start a turn in")),
        "stable cannot-start message ID"
    );
    eventually("release record empties", || {
        h.bus.release_record("claude") == Some(hgl_ai_bus::InboxRelease::default())
    })
    .await;
    stop(tx, j).await;
}

/// r6 6159253333 (inbox_record.rs:314): pending dead-letter and cannot-start notices stay
/// persisted across termination, failed sends, lost send replies and restarts, reusing
/// the same stable message ID until publication is confirmed. A post-term release-write
/// failure before a crash is reconciled via the consumer's `ack_floor` on restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_notices_survive_failed_send_lost_reply_and_restart_with_stable_id() {
    // Part 1: dead-letter TERM succeeds while send fails; restart recovers and sends once.
    let mut h = harness();
    headless_controller(&mut h);
    h.opts.max_failures = 1;
    h.script("codex", "echo fail >&2; exit 9");
    h.bus.fail_sends(Kind::Note, usize::MAX as u64);
    let failing = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: send fails after term"),
    );
    let (tx, j) = h.start(&["claude"]);
    eventually(
        "terminated with pending dead-letter notice persisted",
        || {
            h.bus.events(failing) == [Ev::Term]
                && h.bus.release_record("claude").is_some_and(|rec| {
                    rec.decisions.is_empty()
                        && rec.notices.len() == 1
                        && rec.notices.values().all(|n| n.wait_for.is_empty())
                })
        },
    )
    .await;
    assert!(h.bus.sent_containing("[bridge] Dead letter:").is_empty());
    stop(tx, j).await;

    // Restart with sends working: notice is recovered at startup with no redelivery.
    h.bus.fail_sends(Kind::Note, 0);
    let (tx, j) = h.start(&["claude"]);
    eventually("dead-letter notice recovered after restart", || {
        h.bus.sent_containing("[bridge] Dead letter:").len() == 1
    })
    .await;
    let dl_id = hgl_ai_proto::dead_letter_notice_id(&seat("claude"), failing);
    let dl_calls: Vec<_> = h
        .bus
        .sent_id_calls()
        .into_iter()
        .filter(|(id, _)| id == &dl_id)
        .collect();
    assert!(dl_calls.len() >= 2, "retried with stable ID: {dl_calls:?}");
    eventually("release record empties", || {
        h.bus.release_record("claude") == Some(hgl_ai_bus::InboxRelease::default())
    })
    .await;
    stop(tx, j).await;

    // Part 2: cannot-start notice whose first send commits on the hub but loses its reply
    // is retried across restart with the exact same stable message ID, deduplicating to 1.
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
    eventually("terminated and retried send with same stable ID", || {
        h.bus.events(missing) == [Ev::Term]
            && h.bus.release_record("claude") == Some(hgl_ai_bus::InboxRelease::default())
    })
    .await;
    let cs_id = hgl_ai_proto::cannot_start_notice_id(&seat("claude"), &[missing]);
    let cs_calls: Vec<_> = h
        .bus
        .sent_id_calls()
        .into_iter()
        .filter(|(id, _)| id == &cs_id)
        .collect();
    assert_eq!(cs_calls.len(), 2, "retried after lost reply with same ID");
    assert_eq!(
        h.bus.sent_containing("cannot start a turn in").len(),
        1,
        "deduplicated to exactly one notice"
    );
    stop(tx, j).await;

    // Part 3: TERM succeeded on the hub, post-term release write failed before crash;
    // on restart, consumer `ack_floor` reconciles `seq` and delivers the pending notice.
    let mut h = harness();
    headless_controller(&mut h);
    let settled = 77u64;
    let id = hgl_ai_proto::dead_letter_notice_id(&seat("claude"), settled);
    let now = chrono::Utc::now();
    h.bus.set_release_record(
        "claude",
        hgl_ai_bus::InboxRelease {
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
            notices: [(
                id.clone(),
                hgl_ai_bus::PendingNotice {
                    id,
                    reason: hgl_ai_bus::NoticeReason::DeadLetter,
                    wait_for: [settled].into(),
                    from: seat("claude"),
                    task: None,
                    body: "[bridge] Dead letter: settled before crash".into(),
                    created_at: now,
                },
            )]
            .into(),
        },
    );
    h.bus.set_settled_through("claude", settled);
    let (tx, j) = h.start(&["claude"]);
    eventually("reconciled via ack_floor and sent notice", || {
        h.bus
            .sent_containing("[bridge] Dead letter: settled before crash")
            .len()
            == 1
            && h.bus.release_record("claude") == Some(hgl_ai_bus::InboxRelease::default())
    })
    .await;
    stop(tx, j).await;
}

/// r6 6159253333: the notice for notes that cannot start is sent once they are
/// terminated, matching what happened.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    eventually("the note is listed as owed", || {
        h.bus
            .held_record("claude")
            .is_some_and(|rec| rec.owed.contains(&note))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        h.bus.events(note).is_empty(),
        "not terminated before the record"
    );
    assert_eq!(dropped(&h), 0, "no notice before termination");
    h.bus.fail_removal(note, 0);
    eventually("terminated", || h.bus.events(note) == [Ev::Term]).await;
    eventually("told once", || dropped(&h) == 1).await;
    stop(tx, j).await;
}

/// r6 6158102452 and 6159253333: an adopted restart date is retired with its own
/// delivery. A tick that settles first leaves it, and it lasts until the delayed
/// redelivery is handled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    eventually("the previous hold is adopted", || {
        h.bus
            .held_records("claude")
            .first()
            .is_some_and(|(rec, _)| rec.settling.contains_key(&former))
    })
    .await;
    let restart = h.bus.held_records("claude")[0].0.settling[&former];
    // An unrelated tick settles before the former hold comes back.
    let held = h.bus.push("claude", disk_notice());
    eventually("held", || h.bus.progressed(held)).await;
    let tick = h
        .bus
        .push("claude", message(Kind::Tick, "console", "tick checklist"));
    eventually("the tick settles", || {
        h.bus.events(tick) == [Ev::Ack] && h.bus.events(held) == [Ev::Ack]
    })
    .await;
    eventually("the restart date stands", || {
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
    eventually("handled", || h.bus.events(former) == [Ev::Ack]).await;
    for (rec, acked) in h.bus.held_records("claude") {
        if acked.contains(&held) && !acked.contains(&former) {
            assert_eq!(rec.settling.get(&former), Some(&restart), "{rec:?}");
        }
    }
    eventually("retired after its ack", || {
        h.bus
            .held_record("claude")
            .is_some_and(|rec| !rec.settling.contains_key(&former))
    })
    .await;
    stop(tx, j).await;
}

/// r6 6159253333: a legal record near the KV limit, mostly owed sequences, keeps its
/// hold's restart date on adoption. The record lists only the oldest owed deliveries.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    eventually("adopted", || !h.bus.held_records("claude").is_empty()).await;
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
    stop(tx, j).await;
}

/// r6 6160003185: an adopted delivery acked directly (here a note of a task that has
/// since ended, acked as moot) retires its restart date once the ack is confirmed. An
/// unconfirmed ack keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_confirmed_direct_ack_retires_an_adopted_date() {
    use crate::BusApi;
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
    eventually("both acked directly", || {
        h.bus.events(confirmed) == [Ev::Ack] && h.bus.events(unconfirmed) == [Ev::Ack]
    })
    .await;
    eventually("the confirmed one's date is retired", || {
        h.bus.held_record("claude").is_some_and(|rec| {
            !rec.settling.contains_key(&confirmed) && rec.settling.contains_key(&unconfirmed)
        })
    })
    .await;
    stop(tx, j).await;
}

/// r6 6160003185: a legal record whose settling entries fill it keeps every date when a
/// restart adopts its hold. The dates merge onto the latest, so none moves earlier.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    eventually("adopted", || !h.bus.held_records("claude").is_empty()).await;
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
    stop(tx, j).await;
}

/// r6 receipt 15704: when a task's end stops a turn that then fails, the notes sent
/// before the end are acked through the record. The next record retires the adopted
/// note's restart date.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    eventually("the adopted note's turn runs", || {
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
    tokio::time::sleep(Duration::from_millis(200)).await;
    std::fs::write(&fail, "").unwrap();
    eventually("the stopped turn's note is acked", || {
        h.bus.events(assign) == [Ev::Ack]
    })
    .await;
    eventually("the end is handled", || {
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
    stop(tx, j).await;
}

/// On live JetStream the held delivery stays unacknowledged and recorded, across a bridge
/// restart, until a tick turn succeeds. That acknowledges it and clears the record and
/// the pending state.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_tick_acks_the_held_delivery_and_clears_its_pending_state() {
    let Some(hub) = super::priority::LiveHub::start() else {
        return;
    };
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let mut h = harness();
    headless_controller(&mut h);
    let controller = seat("claude");
    let bridge = h.bridge(&h.cfg, bus);
    let bus = bridge.bus();
    let start = |bridge: Arc<crate::Bridge<hgl_ai_bus::Bus>>| {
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
        return;
    };
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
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
/// restart, deduplicate via `Nats-Msg-Id` on the real broker, and reject forged records
/// not authenticated by the seat's bridge authority.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_durable_release_decisions_and_notices_recover_on_jetstream() {
    use hgl_ai_bus::{InboxRelease, NoticeReason, PendingNotice, ReleaseDecision, ReleaseEntry};

    let Some(hub) = super::priority::LiveHub::start() else {
        return;
    };
    let bus = hgl_ai_bus::Bus::connect_url(&hub.url, Some(hub.token.clone()))
        .await
        .unwrap();
    bus.provision().await.unwrap();
    let mut h = harness();
    headless_controller(&mut h);
    let controller = seat("claude");

    // 1. Seed a saved Ack decision and a ready pending dead-letter notice (plus an
    //    already-sent duplicate of that notice on the stream to verify JetStream
    //    deduplicates by `Nats-Msg-Id`).
    let handled = bus
        .send(&message(
            Kind::Note,
            "coord",
            "[coord] Alert: already handled",
        ))
        .await
        .unwrap()
        .seq;
    let notice_id = hgl_ai_proto::dead_letter_notice_id(&controller, 999);
    let body = "[bridge] Dead letter: recovered on live JetStream".to_string();
    let mut pre = Note::new(
        controller.clone(),
        controller.clone(),
        Kind::Note,
        body.clone(),
    );
    pre.created_at = hgl_ai_proto::utc_now_stamp();
    // Simulate a notice that reached JetStream just before the previous bridge crashed.
    let first_receipt = bus.send_with_id(&pre, &notice_id).await.unwrap();
    assert!(!first_receipt.duplicate);
    // Advance past `first_receipt`? No, let's keep a second distinct unsent notice too.
    let unsent_id = hgl_ai_proto::cannot_start_notice_id(&controller, &[998]);
    let unsent_body = "[bridge] host/claude: cannot start recovered live".to_string();
    let now = chrono::Utc::now();
    let seeded = InboxRelease {
        decisions: [(
            handled,
            ReleaseEntry {
                decision: ReleaseDecision::Ack,
                decided_at: now,
            },
        )]
        .into(),
        notices: [
            (
                notice_id.clone(),
                PendingNotice {
                    id: notice_id.clone(),
                    reason: NoticeReason::DeadLetter,
                    wait_for: Default::default(),
                    from: controller.clone(),
                    task: None,
                    body: body.clone(),
                    created_at: now,
                },
            ),
            (
                unsent_id.clone(),
                PendingNotice {
                    id: unsent_id.clone(),
                    reason: NoticeReason::CannotStart,
                    wait_for: Default::default(),
                    from: controller.clone(),
                    task: None,
                    body: unsent_body.clone(),
                    created_at: now,
                },
            ),
        ]
        .into(),
    };
    bus.inbox_release_put(&controller, &seeded).await.unwrap();

    let bridge = h.bridge(&h.cfg, bus);
    let bus = bridge.bus();
    let (tx, rx) = watch::channel(RunState::Serving);
    let run = tokio::spawn({
        let bridge = bridge.clone();
        let only = [controller.clone()];
        async move { bridge.run(&only, rx).await }
    });
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while bus.inbox_release_get(&controller).await.unwrap() != InboxRelease::default() {
        assert!(
            std::time::Instant::now() < end,
            "release record never cleared: {:?}",
            bus.inbox_release_get(&controller).await.unwrap()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Wait until `handled` is acknowledged on the consumer (later bridge notices may be
    // deferred for the next tick).
    while bus
        .oldest_inbox_note(&controller)
        .await
        .unwrap()
        .is_some_and(|n| n.seq <= handled)
    {
        assert!(
            std::time::Instant::now() < end,
            "handled note never settled"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // `handled` was acked from the saved release decision and NEVER ran in codex.
    assert!(
        !h.calls("codex")
            .iter()
            .any(|c| c.stdin.contains("[coord] Alert: already handled")),
        "saved Ack decision must not run a turn"
    );
    // The recovered dead-letter notice was deduplicated by JetStream (only 1 on stream),
    // and the unsent cannot-start notice was published once.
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
        "JetStream deduplicated the retried dead-letter notice by Nats-Msg-Id"
    );
    assert_eq!(
        stream_notes
            .iter()
            .filter(|n| n.note.body.trim_end() == unsent_body)
            .count(),
        1,
        "unsent cannot-start notice published once after restart"
    );
    stop(tx, run).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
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
    eventually("routine notes held alive", || {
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
    eventually("alert wakes immediately", || {
        h.bus.events(alert) == [Ev::Ack]
    })
    .await;
    let calls = h.calls("codex");
    assert_eq!(calls.len(), 1);
    assert!(calls[0].stdin.contains("[coord] Alert:"));
    assert!(!calls[0].stdin.contains("digest content"));
    stop(tx, j).await;
    assert!(
        waiting
            .iter()
            .all(|s| matches!(&h.bus.events(*s)[..], [Ev::Nak(_)]))
    );
    eventually("originals returned to durable inbox", || {
        h.bus.queued("claude") == waiting.len()
    })
    .await;
    let tick = h
        .bus
        .push("claude", message(Kind::Tick, "console", "tick checklist"));
    let (tx, j) = h.start(&["claude"]);
    eventually("tick settled", || h.bus.events(tick) == [Ev::Ack]).await;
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
        eventually("decision starts its turn", || {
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
    eventually("an unknown delivery wakes", || {
        h.bus.events(unknown) == [Ev::Ack]
    })
    .await;
    turns.push((Kind::Unknown, unknown));
    let next = h
        .bus
        .push("claude", message(Kind::Tick, "console", "next tick"));
    eventually("another tick", || h.bus.events(next) == [Ev::Ack]).await;
    assert!(
        !h.calls("codex")
            .last()
            .unwrap()
            .stdin
            .contains("digest content")
    );
    turns.push((Kind::Tick, next));
    assert_eq!(h.bus.controller_turns(), turns);
    stop(tx, j).await;
}
