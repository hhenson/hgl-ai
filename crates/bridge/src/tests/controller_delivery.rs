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
            ..Default::default()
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
    eventually("the record empties", || {
        h.bus.held_record("claude") == Some(InboxHeld::default())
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

/// r6 6158102452: a dead letter is reported once the note is terminated, not before;
/// a terminal decision the previous bridge recorded is carried out on redelivery
/// without running the note again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dead_letters_report_after_termination_and_survive_a_restart() {
    use hgl_ai_bus::{InboxHeld, Released};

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
    eventually("the turn fails", || h.calls("codex").len() == 1).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        h.bus.events(failing).is_empty(),
        "not terminated before the record"
    );
    assert_eq!(dead_letters(&h), 0, "not reported before termination");
    h.bus.fail_removal(failing, 0);
    eventually("terminated", || h.bus.events(failing) == [Ev::Term]).await;
    eventually("reported once", || dead_letters(&h) == 1).await;
    stop(tx, j).await;

    // A restarted bridge finds a terminal decision it did not make.
    let decided = h.bus.push(
        "claude",
        message(Kind::Note, "coord", "[coord] Alert: decided before"),
    );
    h.bus.set_held_record(
        "claude",
        InboxHeld {
            released: [(decided, Released::Term)].into(),
            ..Default::default()
        },
    );
    let (tx, j) = h.start(&["claude"]);
    eventually("terminated without running", || {
        h.bus.events(decided) == [Ev::Term]
    })
    .await;
    eventually("reported once", || dead_letters(&h) == 2).await;
    assert_eq!(h.calls("codex").len(), 1, "the decided note did not run");
    stop(tx, j).await;
}

/// r6 6158102452: settling one tick's batch keeps the restart date of a former hold
/// that is pending on another path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settling_a_batch_keeps_other_restart_dates() {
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
    let held = h.bus.push("claude", disk_notice());
    eventually("held", || h.bus.progressed(held)).await;
    let tick = h
        .bus
        .push("claude", message(Kind::Tick, "console", "tick checklist"));
    eventually("the tick runs", || h.calls("codex").len() == 1).await;
    // The former hold comes back as a decision and waits behind the tick's turn.
    h.bus.redeliver(
        "claude",
        former,
        message(Kind::Note, "coord", "[coord] Alert: forwarded now"),
    );
    eventually("it waits", || h.bus.progressed(former)).await;
    std::fs::write(&gate, "").unwrap();
    eventually("the tick settles and the former hold runs", || {
        h.bus.events(tick) == [Ev::Ack] && h.bus.events(former) == [Ev::Ack]
    })
    .await;
    let between: Vec<_> = h
        .bus
        .held_records("claude")
        .into_iter()
        .filter(|(_, acked)| acked.contains(&held) && !acked.contains(&former))
        .collect();
    assert!(!between.is_empty());
    for (rec, _) in between {
        assert_eq!(rec.settling.get(&former), Some(&restart), "{rec:?}");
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
