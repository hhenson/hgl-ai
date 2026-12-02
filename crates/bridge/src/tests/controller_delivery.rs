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

/// The inbox watchdog's record of held deliveries (hgl-ai#731) follows the tick batch: a
/// delivery is recorded before it is held, and leaves the record before its ack. Without
/// a record it wakes the controller instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_record_leads_the_tick_batch_and_its_failure_wakes_the_controller() {
    use std::collections::BTreeSet;

    let mut h = harness();
    headless_controller(&mut h);
    h.bus.fail_held_records(1);
    let woken = h.bus.push("claude", disk_notice());
    let (tx, j) = h.start(&["claude"]);
    eventually("an unrecorded hold wakes the controller", || {
        h.bus.events(woken) == [Ev::Ack]
    })
    .await;
    let decisions = h.bus.delivery_decisions();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].action, ScreenAction::Forward);
    assert_eq!(decisions[0].rule, None);
    assert!(h.bus.held_records("claude").is_empty());

    let held = h.bus.push("claude", disk_notice());
    eventually("held for the tick", || h.bus.progressed(held)).await;
    assert!(h.bus.events(held).is_empty());
    let tick = h
        .bus
        .push("claude", message(Kind::Tick, "console", "tick checklist"));
    eventually("tick settled", || h.bus.events(tick) == [Ev::Ack]).await;
    assert_eq!(h.bus.events(held), [Ev::Ack]);
    let records = h.bus.held_records("claude");
    assert_eq!(
        records,
        [
            (BTreeSet::from([held]), BTreeSet::from([woken])),
            (BTreeSet::new(), BTreeSet::from([woken])),
        ],
        "recorded while unacked, and cleared before the ack"
    );
    stop(tx, j).await;
}

/// On live JetStream, the held delivery stays unacknowledged and recorded until the tick
/// turn succeeds, which acknowledges it and clears both the record and the pending state.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_tick_acks_the_held_delivery_and_clears_its_pending_state() {
    use std::collections::BTreeSet;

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
    let (tx, rx) = watch::channel(RunState::Serving);
    let run = tokio::spawn({
        let bridge = bridge.clone();
        let only = [controller.clone()];
        async move { bridge.run(&only, rx).await }
    });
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

    let held = bus.send(&disk_notice()).await.unwrap().seq;
    until("the delivery is recorded as held", || async {
        bus.inbox_held(&controller).await.unwrap().contains(&held)
    })
    .await;
    // The bridge's own startup notice may be held beside it.
    let recorded = bus.inbox_held(&controller).await.unwrap();
    let unacked = bus.oldest_inbox_note(&controller).await.unwrap();
    assert_eq!(
        unacked.map(|n| n.seq),
        recorded.first().copied(),
        "held unacknowledged"
    );
    assert_eq!(
        bus.oldest_waiting_note(&controller, &recorded)
            .await
            .unwrap(),
        None,
        "nothing is owed while the delivery waits for its tick"
    );
    assert!(h.calls("codex").is_empty());

    let tick = bus
        .send(&message(Kind::Tick, "console", "tick checklist"))
        .await
        .unwrap()
        .seq;
    until("the tick acknowledges every delivery", || async {
        bus.oldest_inbox_note(&controller).await.unwrap().is_none()
    })
    .await;
    assert_eq!(
        bus.inbox_held(&controller).await.unwrap(),
        BTreeSet::new(),
        "the record is cleared"
    );
    assert!(
        bus.state_get(&hgl_ai_bus::inbox_held_key(&controller))
            .await
            .unwrap()
            .is_none()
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
