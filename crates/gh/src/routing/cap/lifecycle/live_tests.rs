use super::*;
use crate::forge::{RateLimit, RepoRound};
use crate::live_tests::{bus, hub};
use crate::testutil::forgejo::Fixture;
use hgl_ai_proto::STREAM_NOTES;
use serde_json::json;

/// A watchdog, not a delay: each read returns as soon as its note arrives.
const ARRIVAL: Duration = Duration::from_secs(30);

/// The next `n` notes the hub already stored for this inbox. A no-wait pull
/// can run before the inbox's consumer has seen a just-acknowledged publish,
/// and it then returns nothing under load. Wait for each arrival instead.
async fn arrived(inbox: &mut hgl_ai_bus::Inbox, n: usize) -> Vec<hgl_ai_bus::Delivery> {
    let mut out = Vec::new();
    for _ in 0..n {
        out.extend(inbox.fetch(1, ARRIVAL).await.unwrap());
    }
    out
}

fn assignment_note(issue: u64) -> Note {
    let mut note = Note::new(
        Seat::new("controller").unwrap(),
        Seat::new("worker").unwrap(),
        Kind::Assign,
        "work",
    );
    note.repo = Some("demo".into());
    note.issue = issue;
    note
}

fn tree(note: &Note, seq: u64) -> TreeRecord {
    serde_json::from_value(json!({
        "host":"test", "seat":note.recipient, "task":note.task(), "seq":seq, "assign_seq":seq,
        "path":"unused", "branch":"work", "created_at":"20260401T080000Z"
    }))
    .unwrap()
}

async fn publish(bus: &Bus, history: &mut History) -> Snapshot {
    let fx = Fixture::new(&["demo"]);
    fx.api.set(|r| {
        for issue in 1..=4 {
            r.issue(issue);
        }
    });
    let round = Round {
        repos: vec![RepoRound {
            repo: "demo".into(),
            complete: true,
            pulls: Some(vec![]),
            ..Default::default()
        }],
        missing: vec![],
        allowance: RateLimit::unmetered(),
    };
    let forge = crate::forge::by_repo(&fx.gh, &fx.s, bus);
    fx.run(history.publish(&forge, bus, &fx.s, &round, |_| 60))
        .await
        .unwrap()
        .unwrap()
        .0
}

#[tokio::test]
async fn settled_after_checkpoint_recovers_only_matching_completion() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let mut inbox = b.inbox(&note.recipient).await.unwrap();
    let seq = b.send(&note).await.unwrap().seq;
    let first = publish(&b, &mut History::default()).await;
    assert!(first.pending[0].in_flight);
    let delivery = arrived(&mut inbox, 1).await.pop().unwrap();
    let tree = tree(&note, seq);
    b.tree_put(&tree).await.unwrap();
    b.assign_done_put(&tree.seat, &tree.task, seq)
        .await
        .unwrap();
    delivery.ack().await.unwrap();
    b.tree_del_of(&tree).await.unwrap();
    let recovered = publish(&b, &mut History::default()).await;
    assert_eq!(recovered.repos["demo"].tasks, [1]);
    assert!(!recovered.pending[0].in_flight);
    assert_eq!(recovered.pending[0].seq, seq);
    b.ended_put(&tree.seat, &tree.task, seq + 1).await.unwrap();
    assert!(
        publish(&b, &mut History::default())
            .await
            .pending
            .is_empty()
    );
}

async fn try_last_slot(b: &Bus, mut checkpoint: serde_json::Value) -> Admission {
    let mut fx = Fixture::new(&["demo"]);
    fx.s.open_pr_caps.insert("demo".into(), 1);
    fx.api.set(|r| {
        r.issue(1);
        r.issue(2);
    });
    checkpoint["feature_intake"] = json!(true);
    checkpoint["repos"]["demo"]["cap"] = json!(1);
    b.state_put(KEY, &checkpoint.to_string()).await.unwrap();
    let dispatch = Dispatch::new(&fx.s, b, GhLaunch::Unattended);
    let mut other = assignment_note(2);
    other.recipient = Seat::new("other").unwrap();
    fx.run(dispatch.send(&other, None, None, async |pos| {
        b.send_with_id_after(&other, "second", &pos).await
    }))
    .await
    .unwrap()
}

#[tokio::test]
async fn replay_after_exact_write_keeps_the_last_slot_without_a_tree() {
    use hgl_ai_bridge::bus::TaskBus;
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let seat = &note.recipient;
    let mut inbox = b.inbox(seat).await.unwrap();
    let seq = b.send(&note).await.unwrap().seq;
    let first = publish(&b, &mut History::default()).await;
    assert!(first.pending[0].in_flight);
    let delivery = arrived(&mut inbox, 1).await.pop().unwrap();
    let t = tree(&note, seq);
    b.tree_put(&t).await.unwrap();

    // Stop after the exact delivery commit, before the shared .assign CAS.
    let stream = delivery.stamp().stream_created;
    let key = hgl_ai_proto::ended_key(seat, &t.task);
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    js.get_key_value(hgl_ai_proto::KV_ENDED)
        .await
        .unwrap()
        .put(
            format!("{key}.assign.{stream}.{seq}.done"),
            json!({"seq":seq,"stream":stream,"ended_at":"interrupted"})
                .to_string()
                .into(),
        )
        .await
        .unwrap();
    b.tree_del_of(&t).await.unwrap();
    delivery.nak(Duration::ZERO).await.unwrap();
    let successor = Bus::connect_url(&h.url, None).await.unwrap();
    assert_eq!(
        successor.assign_done_get(seat, &t.task).await.unwrap(),
        None
    );
    let mut inbox = successor.inbox(seat).await.unwrap();
    let replay = arrived(&mut inbox, 1).await.pop().unwrap();
    assert_eq!(replay.stamp(), delivery.stamp());
    assert!(
        successor
            .recover_assign_completion(seat, &t.task, replay.stamp())
            .await
            .unwrap()
    );
    replay.ack().await.unwrap();
    assert_eq!(b.inbox_settled_through(seat).await.unwrap(), Some(seq));
    let recovered = publish(&b, &mut History::default()).await;
    assert_eq!(recovered.repos["demo"].tasks, [1]);
    assert!(!recovered.pending[0].in_flight);
    let result = try_last_slot(&b, json!(recovered)).await;
    assert!(matches!(result, Admission::Refused(why) if why.contains("cap reached: demo 1 of 1")));
    assert_eq!(
        b.assign_done_marker(seat, &t.task).await.unwrap(),
        Some((seq, stream))
    );
}

#[tokio::test]
async fn buffered_assignment_holds_last_slot_across_expiry_and_replacement() {
    for replace in [false, true] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let note = assignment_note(1);
        let task = note.task().unwrap();
        let mut inbox = b.inbox(&note.recipient).await.unwrap();
        let seq = b.send(&note).await.unwrap().seq;
        let d = arrived(&mut inbox, 1).await.pop().unwrap();
        assert_eq!(d.seq, seq);
        let mut history = History::default();
        let before = publish(&b, &mut history).await;
        assert!(before.pending[0].in_flight);
        let mut lease = b
            .lock_acquire(&hgl_ai_proto::seat_lock_key(&note.recipient), "bridge")
            .await
            .unwrap();
        assert!(
            b.buffer_handoff(&note.recipient, &task, d.stamp(), &lease.record().token)
                .await
                .unwrap()
        );
        lease.refresh().await.unwrap();
        let token = lease.record().token.clone();
        if replace {
            recreate(&h.url).await;
        } else {
            let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
            js.get_stream(STREAM_NOTES)
                .await
                .unwrap()
                .purge()
                .await
                .unwrap();
        }
        let snapshot = publish(&b, &mut History::default()).await;
        assert_eq!(snapshot.repos["demo"].tasks, [1]);
        assert!(snapshot.pending[0].in_flight);
        assert!(
            b.reserve_handoffs(&note.recipient, &token, vec![(task.clone(), d.stamp())])
                .await
                .unwrap()
                .is_empty()
        );
        let result = try_last_slot(&b, json!(snapshot)).await;
        assert!(
            matches!(result, Admission::Refused(why) if why.contains("cap reached: demo 1 of 1"))
        );
        b.assign_done_delivery(&note.recipient, &task, d.stamp())
            .await
            .unwrap();
        assert!(lease.release().await.unwrap());
        let admitted = publish(&b, &mut History::default()).await;
        assert_eq!(admitted.repos["demo"].tasks, [1]);
        assert!(!admitted.pending[0].in_flight);
        b.ended_put(&note.recipient, &task, seq + 1).await.unwrap();
        assert!(
            publish(&b, &mut History::default())
                .await
                .pending
                .is_empty()
        );
        assert!(
            !b.reserve_handoffs(&note.recipient, &token, vec![(task.clone(), d.stamp())])
                .await
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn unobserved_buffer_cannot_start_after_replacement_reuses_its_sequence() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let seat = &note.recipient;
    let task = note.task().unwrap();
    let mut inbox = b.inbox(seat).await.unwrap();
    b.send(&note).await.unwrap();
    let d = arrived(&mut inbox, 1).await.pop().unwrap();
    let lease = b
        .lock_acquire(&hgl_ai_proto::seat_lock_key(seat), "bridge")
        .await
        .unwrap();
    assert!(
        b.buffer_handoff(seat, &task, d.stamp(), &lease.record().token)
            .await
            .unwrap()
    );
    assert!(
        b.handoff_at(seat, &task, d.seq, d.stamp().stream_created)
            .await
            .unwrap()
    );
    recreate(&h.url).await;
    assert_eq!(b.send(&note).await.unwrap().seq, d.seq);
    let snapshot = publish(&b, &mut History::default()).await;
    assert_eq!(snapshot.repos["demo"].tasks, [1]);
    assert!(
        !b.reserve_handoffs(seat, &lease.record().token, vec![(task.clone(), d.stamp())])
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn selective_deletion_requires_a_checkpoint_to_keep_the_last_slot() {
    for checkpoint in [false, true] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let note = assignment_note(1);
        let seat = &note.recipient;
        let task = note.task().unwrap();
        let lease = b
            .lock_acquire(&hgl_ai_proto::seat_lock_key(seat), "bridge")
            .await
            .unwrap();
        let side = Note::new(seat.clone(), note.sender.clone(), Kind::Note, "retained");
        let first = b.send(&side).await.unwrap().seq;
        let mut inbox = b.inbox(seat).await.unwrap();
        let seq = b.send(&note).await.unwrap().seq;
        let last = b.send_with_id(&side, "after").await.unwrap().seq;
        assert!(first < seq && seq < last);
        let d = arrived(&mut inbox, 1).await.pop().unwrap();
        assert_eq!(d.seq, seq);
        let handoff = || vec![(task.clone(), d.stamp())];
        assert!(
            b.buffer_handoff(seat, &task, d.stamp(), &lease.record().token)
                .await
                .unwrap()
        );
        assert!(
            b.handoff_at(seat, &task, seq, d.stamp().stream_created)
                .await
                .unwrap()
        );
        if checkpoint {
            assert_eq!(
                publish(&b, &mut History::default()).await.repos["demo"].tasks,
                [1]
            );
        }
        let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
        js.get_stream(STREAM_NOTES)
            .await
            .unwrap()
            .delete_message(seq)
            .await
            .unwrap();
        assert_eq!(
            b.notes_window().await.unwrap(),
            (d.stamp().stream_created.to_string(), first, last)
        );
        assert!(
            !b.handoff_at(seat, &task, seq, d.stamp().stream_created)
                .await
                .unwrap()
        );
        let snapshot = publish(&b, &mut History::default()).await;
        assert_eq!(snapshot.repos["demo"].tasks.len(), usize::from(checkpoint));
        let result = try_last_slot(&b, json!(snapshot)).await;
        if checkpoint {
            assert!(
                matches!(result, Admission::Refused(why) if why.contains("cap reached: demo 1 of 1"))
            );
        } else {
            assert!(matches!(result, Admission::Sent(_)));
        }
        assert_eq!(
            b.reserve_handoffs(seat, &lease.record().token, handoff())
                .await
                .unwrap()
                .is_empty(),
            checkpoint
        );
        assert!(lease.release().await.unwrap());
        let after = publish(&b, &mut History::default()).await;
        assert!(!after.repos["demo"].tasks.contains(&1));
    }
}

#[tokio::test]
async fn deletion_after_lookup_cannot_steal_the_starting_handoffs_slot() {
    for lose_fence in [false, true] {
        Box::pin(race_handoff_start(lose_fence)).await;
    }
}

async fn race_handoff_start(lose_fence: bool) {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let before = publish(&b, &mut History::default()).await;
    let mut note = assignment_note(1);
    note.class = Some(hgl_ai_proto::TaskClass::Complex);
    let seat = &note.recipient;
    let task = note.task().unwrap();
    let lease = b
        .lock_acquire(&hgl_ai_proto::seat_lock_key(seat), "bridge")
        .await
        .unwrap();
    let token = &lease.record().token;
    let mut inbox = b.inbox(seat).await.unwrap();
    b.send(&note).await.unwrap();
    let d = arrived(&mut inbox, 1).await.pop().unwrap();
    let handoff = || vec![(task.clone(), d.stamp())];
    assert!(
        b.buffer_handoff(seat, &task, d.stamp(), token)
            .await
            .unwrap()
    );
    // The exact lookup succeeded. Remove the note before the start write.
    let pause = b.pause_write_fixture("commit:_dispatch.starts", 0);
    let mut start = Box::pin(b.reserve_handoffs(seat, token, handoff()));
    tokio::select! {
        _ = pause.wait() => {}
        result = &mut start => panic!("missing handoff commit: {result:?}"),
    }
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    js.get_stream(STREAM_NOTES)
        .await
        .unwrap()
        .delete_message(d.seq)
        .await
        .unwrap();
    if lose_fence {
        // The publisher fences the suspended start and consumes the last
        // slot. A late write must fail and retry against the missing note.
        let writer = b
            .lock_snapshot("lock.dispatch.commit")
            .await
            .unwrap()
            .unwrap();
        assert!(writer.release_unchanged().await.unwrap());
        assert!(matches!(
            try_last_slot(&b, json!(before)).await,
            Admission::Sent(_)
        ));
        pause.wait().await;
        assert!(start.await.is_err());
        assert_eq!(
            b.reserve_handoffs(seat, token, handoff()).await.unwrap(),
            handoff()
        );
        assert!(b.handoff_starts().await.unwrap().0.is_empty());
        assert!(!b.buffered_handoff(seat, &task, d.stamp()).await.unwrap());
        return;
    }
    pause.wait().await;
    assert!(start.await.unwrap().is_empty());
    let (starts, revision) = b.handoff_starts().await.unwrap();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].class, note.class);
    assert!(revision > 0);
    assert!(
        matches!(try_last_slot(&b, json!(before)).await, Admission::Refused(why) if why.contains("cap reached: demo 1 of 1"))
    );
    assert!(
        b.reserve_handoffs(seat, token, handoff())
            .await
            .unwrap()
            .is_empty()
    );
    // Another start between the coordinator's read and cleanup preserves
    // both claims. Only the checkpoint that read them both can retire them.
    let second = assignment_note(3);
    b.send(&second).await.unwrap();
    let next = arrived(&mut inbox, 1).await.pop().unwrap();
    let other = second.task().unwrap();
    assert!(
        b.buffer_handoff(seat, &other, next.stamp(), token)
            .await
            .unwrap()
    );
    assert!(
        b.reserve_handoffs(seat, token, vec![(other, next.stamp())])
            .await
            .unwrap()
            .is_empty()
    );
    b.checkpoint_handoff_starts(revision).await.unwrap();
    assert_eq!(b.handoff_starts().await.unwrap().0.len(), 2);
    let snapshot = publish(&b, &mut History::default()).await;
    assert_eq!(snapshot.repos["demo"].tasks, [1, 3]);
    assert!(b.handoff_starts().await.unwrap().0.is_empty());
    assert!(
        b.reserve_handoffs(seat, token, handoff())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        publish(&b, &mut History::default()).await.repos["demo"].tasks,
        [1, 3]
    );
}

#[tokio::test]
async fn discarding_a_missing_handoff_retires_evidence_for_a_scan_in_progress() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let seat = &note.recipient;
    let task = note.task().unwrap();
    let mut lease = b
        .lock_acquire(&hgl_ai_proto::seat_lock_key(seat), "bridge")
        .await
        .unwrap();
    let token = &lease.record().token;
    let mut inbox = b.inbox(seat).await.unwrap();
    b.send(&note).await.unwrap();
    let d = arrived(&mut inbox, 1).await.pop().unwrap();
    assert!(
        b.buffer_handoff(seat, &task, d.stamp(), token)
            .await
            .unwrap()
    );
    // Stop at the boundary between scanning history and reconciling buffers.
    let mut scan = History {
        stream: d.stamp().stream_created.to_string(),
        ..Default::default()
    };
    let (page, last) = b.read_note_history_page(1, 1000).await.unwrap();
    for n in page {
        fold(&mut scan.pending, n.seq, &n.note);
    }
    scan.through = last.unwrap();
    assert_eq!(scan.pending.len(), 1);
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    js.get_stream(STREAM_NOTES)
        .await
        .unwrap()
        .delete_message(d.seq)
        .await
        .unwrap();
    let retired = b
        .reserve_handoffs(seat, token, vec![(task.clone(), d.stamp())])
        .await
        .unwrap();
    assert_eq!(retired, [(task.clone(), d.stamp())]);
    lease.refresh().await.unwrap();
    assert!(!b.buffered_handoff(seat, &task, d.stamp()).await.unwrap());
    assert!(publish(&b, &mut scan).await.pending.is_empty());
    let snapshot = publish(&b, &mut History::default()).await;
    assert!(snapshot.pending.is_empty());
    assert!(matches!(
        try_last_slot(&b, json!(snapshot)).await,
        Admission::Sent(_)
    ));
}

#[tokio::test]
async fn a_dead_bridge_cannot_pin_a_buffer_in_the_checkpoint() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let seat = &note.recipient;
    let task = note.task().unwrap();
    let key = hgl_ai_proto::seat_lock_key(seat);
    let lease = b.lock_acquire(&key, "bridge").await.unwrap();
    let mut inbox = b.inbox(seat).await.unwrap();
    b.send(&note).await.unwrap();
    let d = arrived(&mut inbox, 1).await.pop().unwrap();
    assert!(
        b.buffer_handoff(seat, &task, d.stamp(), &lease.record().token)
            .await
            .unwrap()
    );
    assert_eq!(publish(&b, &mut History::default()).await.pending.len(), 1);
    recreate(&h.url).await;
    let snapshot = publish(&b, &mut History::default()).await;
    assert_eq!(snapshot.repos["demo"].tasks, [1]);
    // Simulate a persisted flag from an older coordinator and a restart
    // that takes over the same seat before the next capacity refresh.
    let mut old = serde_json::to_value(snapshot).unwrap();
    old["pending"][0]["buffered"] = json!(true);
    b.state_put(KEY, &old.to_string()).await.unwrap();
    let _successor = b.lock_take_over(&key, "successor", "bridge").await.unwrap();
    assert!(!b.buffered_handoff(seat, &task, d.stamp()).await.unwrap());
    assert_eq!(
        b.reserve_handoffs(seat, &lease.record().token, vec![(task, d.stamp())])
            .await
            .unwrap()
            .len(),
        1
    );
    let result = try_last_slot(&b, old).await;
    assert!(matches!(result, Admission::Sent(_)));
    for _ in 0..2 {
        let restored = publish(&b, &mut History::default()).await;
        assert_eq!(restored.repos["demo"].tasks, [2]);
    }
}

#[tokio::test]
async fn expired_deliveries_require_exact_completion_evidence() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let first = assignment_note(1);
    let second = assignment_note(2);
    let seq = b.send(&first).await.unwrap().seq;
    b.send(&second).await.unwrap();
    let queued = publish(&b, &mut History::default()).await;
    assert_eq!(queued.pending.len(), 2);
    for note in [&first, &second] {
        b.assign_done_put(&note.recipient, &note.task().unwrap(), seq)
            .await
            .unwrap();
    }
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    js.get_stream(STREAM_NOTES)
        .await
        .unwrap()
        .purge()
        .await
        .unwrap();
    assert!(b.notes_window().await.unwrap().1 > queued.through);
    let recovered = publish(&b, &mut History::default()).await;
    assert_eq!(recovered.repos["demo"].tasks, [1]);
    assert!(!recovered.pending[0].in_flight);
}

#[tokio::test]
async fn later_unadmitted_delivery_never_extends_the_admitted_generation() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let task = note.task().unwrap();
    let seat = &note.recipient;
    let mut inbox = b.inbox(seat).await.unwrap();
    let seq = b.send(&note).await.unwrap().seq;
    b.assign_done_put(seat, &task, seq).await.unwrap();
    let mut history = History::default();
    let admitted = publish(&b, &mut history).await;
    assert!(!admitted.pending[0].in_flight);
    let mut end = note.clone();
    end.kind = Kind::Landed;
    end.pr = Some(5);
    end.head = Some("a".repeat(40));
    end.base = Some("b".repeat(40));
    let ended = b.send(&end).await.unwrap().seq;
    let next = b.send_with_id(&note, "next").await.unwrap().seq;
    let both = publish(&b, &mut history).await;
    assert_eq!(both.repos["demo"].count, 1);
    assert!(both.pending.iter().any(|a| a.seq == seq && !a.in_flight));
    assert!(both.pending.iter().any(|a| a.seq == next && a.in_flight));
    b.ended_put(seat, &task, ended).await.unwrap();
    let queued = publish(&b, &mut history).await;
    assert_eq!(queued.pending.len(), 1);
    assert!(queued.pending[0].in_flight);
    let deliveries = arrived(&mut inbox, 3).await;
    assert_eq!(deliveries.len(), 3);
    for d in deliveries {
        d.ack().await.unwrap();
    }
    assert!(publish(&b, &mut history).await.pending.is_empty());
    // Repeat with the end and settlement both between observations.
    b.state_put(KEY, &serde_json::to_string(&admitted).unwrap())
        .await
        .unwrap();
    assert!(
        publish(&b, &mut History::default())
            .await
            .pending
            .is_empty()
    );
}

#[tokio::test]
async fn a_resend_after_landing_must_pass_fresh_admission() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let seq = b.send(&note).await.unwrap().seq;
    let t = tree(&note, seq);
    b.tree_put(&t).await.unwrap();
    let snapshot = publish(&b, &mut History::default()).await;
    assert!(!snapshot.feature_intake);
    let settings = crate::testutil::settings();
    let dispatch = Dispatch::new(&settings, &b, GhLaunch::Unattended);
    let gate = async {
        let mut landed = note.clone();
        landed.kind = Kind::Landed;
        landed.pr = Some(5);
        landed.head = Some("a".repeat(40));
        landed.base = Some("b".repeat(40));
        let end = b.send(&landed).await?.seq;
        b.ended_put(&t.seat, &t.task, end).await?;
        b.tree_del_of(&t).await?;
        Ok(None)
    };
    let result = Box::pin(dispatch.guarded(
        &note,
        None,
        None,
        std::convert::identity,
        (std::future::ready(Ok(None)), gate),
        async |position| {
            Ok(Admission::Sent(
                b.send_with_id_after(&note, "resend", &position).await?,
            ))
        },
    ))
    .await
    .unwrap();
    assert!(matches!(result, Admission::Refused(why) if why == "feature intake paused"));
    assert_eq!(b.notes_tail().await.unwrap().1, seq + 1);
}

#[tokio::test]
async fn a_replacement_on_the_same_seat_cannot_inherit_a_resend() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let seq = b.send(&note).await.unwrap().seq;
    let t = tree(&note, seq);
    b.tree_put(&t).await.unwrap();
    let settings = crate::testutil::settings();
    let dispatch = Dispatch::new(&settings, &b, GhLaunch::Unattended);
    let gate = async {
        let mut closed = note.clone();
        closed.kind = Kind::Closed;
        let end = b.send(&closed).await?.seq;
        b.ended_put(&t.seat, &t.task, end).await?;
        let next = b.send_with_id(&note, "replacement").await?.seq;
        b.tree_put(&tree(&note, next)).await?;
        Ok(None)
    };
    let result = Box::pin(dispatch.guarded(
        &note,
        None,
        None,
        std::convert::identity,
        (std::future::ready(Ok(None)), gate),
        async |_| panic!("stale resend published"),
    ))
    .await
    .unwrap();
    assert!(matches!(result, Admission::Refused(why) if why == "assignment reservation changed"));
}

#[tokio::test]
async fn stream_recreation_replays_lower_sequences_and_reconciles_old_markers() {
    for restart in [false, true] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let mut history = History::default();
        let old = assignment_note(1);
        let task = old.task().unwrap();
        let seat = &old.recipient;
        let keep = assignment_note(2);
        let admitted = b.send(&keep).await.unwrap().seq;
        b.send(&assignment_note(3)).await.unwrap();
        let prior = b.send(&old).await.unwrap().seq;
        let snapshot = publish(&b, &mut history).await;
        b.assign_done_put(seat, &keep.task().unwrap(), admitted)
            .await
            .unwrap();
        b.assign_done_put(seat, &task, prior).await.unwrap();
        b.ended_put(seat, &task, prior + 1).await.unwrap();
        recreate(&h.url).await;
        let next = b.send(&old).await.unwrap().seq;
        assert!(next < snapshot.through);
        assert!(current_snapshot(&b).await.unwrap().repos.is_empty());
        if restart {
            history = History::default();
        }
        let fresh = publish(&b, &mut history).await;
        assert_ne!(fresh.stream, snapshot.stream);
        assert_eq!(fresh.through, next);
        assert_eq!(fresh.repos["demo"].tasks, [1, 2]);
        assert!(
            fresh
                .pending
                .iter()
                .any(|a| a.task == task && a.seq == next && a.in_flight)
        );
        assert_eq!(b.assign_done_put(seat, &task, next).await.unwrap(), next);
        assert_eq!(b.ended_put(seat, &task, next + 1).await.unwrap(), next + 1);
        assert_eq!(publish(&b, &mut history).await.repos["demo"].tasks, [2]);
    }
}

async fn recreate(url: &str) {
    let js = async_nats::jetstream::new(async_nats::connect(url).await.unwrap());
    let stream = js.get_stream(STREAM_NOTES).await.unwrap();
    js.delete_stream(STREAM_NOTES).await.unwrap();
    js.create_stream(stream.cached_info().config.clone())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_replacement_stream_end_retires_surviving_trees_and_turns_during_resend() {
    for use_turn in [false, true] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let note = assignment_note(1);
        for id in ["a", "b", "c"] {
            b.send_with_id(&note, id).await.unwrap();
        }
        let seq = b.send(&note).await.unwrap().seq;
        assert_eq!(seq, 4);
        let t = tree(&note, seq);
        let host: HostRecord = serde_json::from_value(json!({
            "host":"test", "memcap_gb":1, "work_root_free_gb":1, "updated_at":"now",
            "seats":[{"seat":note.recipient, "role":"implementor", "runtime":"codex",
                "family":"gpt", "model":"test", "turn":{"started_at":"now","task":t.task,"through":seq}}]
        })).unwrap();
        if use_turn {
            b.host_put(&host).await.unwrap();
        } else {
            b.tree_put(&t).await.unwrap();
        }
        let old = publish(&b, &mut History::default()).await;
        assert_eq!(old.repos["demo"].count, 1);
        assert!(old.pending.iter().any(|a| a.seq == seq && !a.in_flight));
        recreate(&h.url).await;
        // A heartbeat or tree repair must not move this registration to B.
        if use_turn {
            b.host_put(&host).await.unwrap();
        } else {
            b.tree_put(&t).await.unwrap();
        }
        let fresh = publish(&b, &mut History::default()).await;
        assert_eq!(fresh.pending.len(), 1);
        assert_eq!(fresh.pending[0].seq, seq);
        assert_eq!(fresh.pending[0].stream, Some(created(&old.stream).unwrap()));
        let settings = crate::testutil::settings();
        let dispatch = Dispatch::new(&settings, &b, GhLaunch::Unattended);
        let gate = async {
            let mut landed = note.clone();
            landed.kind = Kind::Landed;
            landed.pr = Some(5);
            landed.head = Some("a".repeat(40));
            landed.base = Some("b".repeat(40));
            let end = b.send(&landed).await?.seq;
            assert_eq!(end, 1);
            b.ended_put(&t.seat, &t.task, end).await?;
            Ok(None)
        };
        let result = Box::pin(dispatch.guarded(
            &note,
            None,
            None,
            std::convert::identity,
            (std::future::ready(Ok(None)), gate),
            async |_| panic!("ended registration allowed a resend"),
        ))
        .await
        .unwrap();
        assert!(matches!(result, Admission::Refused(why) if why == "feature intake paused"));
        assert_eq!(b.notes_tail().await.unwrap().1, 1);
        assert!(
            publish(&b, &mut History::default())
                .await
                .pending
                .is_empty()
        );
        let holders = crate::routing::worker::live_holders(
            &b,
            &b.trees_strict().await.unwrap(),
            &b.hosts().await.unwrap(),
            "demo",
            1,
        )
        .await
        .unwrap();
        assert!(holders.is_empty());
        if use_turn {
            b.host_del(&host.key()).await.unwrap();
        } else {
            b.tree_del_of(&t).await.unwrap();
        }
        assert_eq!(
            publish(&b, &mut History::default()).await.repos["demo"].count,
            0
        );
    }
}

#[tokio::test]
async fn taskless_controller_stamp_and_ack_floor_follow_stream_replacement() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let seat = Seat::new("controller").unwrap();
    let note = Note::new(
        Seat::new("worker").unwrap(),
        seat.clone(),
        Kind::Note,
        "work",
    );
    let mut prior = None;
    for _ in 0..2 {
        if prior.is_some() {
            recreate(&h.url).await;
        }
        let mut inbox = b.inbox(&seat).await.unwrap();
        inbox.bind_release_decisions();
        b.send(&note).await.unwrap();
        let d = arrived(&mut inbox, 1).await.pop().unwrap();
        let floor = b.inbox_progress(&seat).await.unwrap();
        assert_eq!(floor.seq, 0);
        assert_eq!(floor.stream_created, d.stamp().stream_created);
        assert!(floor.stream_created > 0);
        assert_eq!(d.seq, 1);
        assert!(Some(d.stamp()) > prior);
        d.ack().await.unwrap();
        assert_eq!(b.inbox_progress(&seat).await.unwrap(), d.stamp());
        prior = Some(d.stamp());
    }
}

#[tokio::test]
async fn old_marker_retries_neither_end_nor_admit_a_reused_sequence() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let task = note.task().unwrap();
    let seat = &note.recipient;
    let mut inbox = b.inbox(seat).await.unwrap();
    for id in ["one", "two", "three", "four"] {
        b.send_with_id(&note, id).await.unwrap();
    }
    let deliveries = arrived(&mut inbox, 4).await;
    let stamp = hgl_ai_bus::Delivery::stamp;
    let first = stamp(&deliveries[0]);
    let last = stamp(&deliveries[3]);
    b.assign_done_delivery(seat, &task, first).await.unwrap();
    b.ended_delivery(seat, &task, last).await.unwrap();
    recreate(&h.url).await;
    let mut inbox = b.inbox(seat).await.unwrap();
    assert_eq!(b.send(&note).await.unwrap().seq, 1);
    let fresh = arrived(&mut inbox, 1).await.pop().unwrap();
    let mut history = History::default();
    assert!(publish(&b, &mut history).await.pending[0].in_flight);
    b.ended_put(seat, &task, last.seq).await.unwrap();
    b.assign_done_put(seat, &task, first.seq).await.unwrap();
    b.ended_delivery(seat, &task, last).await.unwrap();
    b.assign_done_delivery(seat, &task, first).await.unwrap();
    let queued = publish(&b, &mut history).await;
    assert_eq!(queued.repos["demo"].tasks, [1]);
    assert!(queued.pending[0].in_flight);
    b.assign_done_delivery(seat, &task, stamp(&fresh))
        .await
        .unwrap();
    b.assign_done_delivery(seat, &task, last).await.unwrap();
    fresh.ack().await.unwrap();
    assert!(!publish(&b, &mut history).await.pending[0].in_flight);
    b.ended_delivery(seat, &task, stamp(&fresh)).await.unwrap();
    b.ended_delivery(seat, &task, last).await.unwrap();
    assert_eq!(b.ended_marker(seat, &task).await.unwrap().unwrap().0, 1);
    assert!(publish(&b, &mut history).await.pending.is_empty());
}

#[tokio::test]
async fn a_queued_sendback_cannot_rename_the_admitted_branch() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut note = assignment_note(1);
    let mut inbox = b.inbox(&note.recipient).await.unwrap();
    let seq = b.send(&note).await.unwrap().seq;
    let t = tree(&note, seq);
    b.tree_put(&t).await.unwrap();
    let mut history = History::default();
    publish(&b, &mut history).await;
    note.kind = Kind::Sendback;
    note.head = Some("a".repeat(40));
    note.branch = Some("other".into());
    let next = b.send(&note).await.unwrap().seq;
    let both = publish(&b, &mut history).await;
    assert!(both.pending.iter().any(|a| a.seq == next && a.in_flight));
    let work = Work::read(&b, &[], &both.pending, &both.stream)
        .await
        .unwrap();
    let mut row = Row::default();
    row.pulls.push(Pull {
        number: 2,
        branch: Some("work".into()),
        head: "a".repeat(40),
        draft: true,
        ready: false,
        clean: false,
        owner: false,
        release: None,
        reason: "draft".into(),
    });
    work.recount("demo", &mut row);
    assert_eq!(row.count, 1);
    assert!(row.tasks.is_empty());
    b.ended_put(&t.seat, &t.task, seq).await.unwrap();
    let left = publish(&b, &mut history).await;
    assert_eq!(left.pending.len(), 1);
    assert_eq!(left.pending[0].seq, next);
    for d in arrived(&mut inbox, 2).await {
        d.ack().await.unwrap();
    }
    assert!(publish(&b, &mut history).await.pending.is_empty());
}

#[tokio::test]
async fn last_slot_includes_a_delayed_publisher_after_lease_transfer() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut fx = Fixture::new(&["demo"]);
    fx.s.open_pr_caps.insert("demo".into(), 1);
    fx.api.set(|r| {
        r.issue(1);
        r.issue(2);
    });
    let mut snapshot = publish(&b, &mut History::default()).await;
    snapshot.feature_intake = true;
    snapshot.repos.get_mut("demo").unwrap().cap = Some(1);
    b.state_put(KEY, &serde_json::to_string(&snapshot).unwrap())
        .await
        .unwrap();
    let dispatch = Dispatch::new(&fx.s, &b, GhLaunch::Unattended);
    let first = assignment_note(1);
    let mut second = assignment_note(2);
    second.recipient = Seat::new("other").unwrap();
    fx.run(async {
        let delayed = b.pause_write_fixture(&first.subject(), 0);
        let mut a = Box::pin(dispatch.send(&first, None, None, async |pos| {
            b.send_with_id_after(&first, "first", &pos).await
        }));
        tokio::select! {
            _ = delayed.wait() => {}
            _ = &mut a => panic!("missing first publish"),
        }
        let lease = b
            .lock_snapshot("lock.dispatch.assign")
            .await
            .unwrap()
            .unwrap();
        assert!(lease.release_unchanged().await.unwrap());
        let fence = b.pause_write_fixture("assignment-fence/", 0);
        let mut next = Box::pin(dispatch.send(&second, None, None, async |pos| {
            b.send_with_id_after(&second, "second", &pos).await
        }));
        tokio::select! {
            _ = fence.wait() => {}
            _ = &mut next => panic!("missing successor fence"),
        }
        let (_, first) = tokio::join!(delayed.wait(), a);
        assert!(matches!(first.unwrap(), Admission::Sent(_)));
        let (_, result) = tokio::join!(fence.wait(), next);
        let Admission::Refused(why) = result.unwrap() else {
            panic!("last slot used twice")
        };
        assert!(why.contains("cap reached: demo 1 of 1"), "{why}");
        assert_eq!(b.notes_tail().await.unwrap().1, 3);
    })
    .await;
}

#[tokio::test]
async fn broadcast_assign_is_rejected_at_the_shared_guard() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = crate::testutil::settings();
    let dispatch = Dispatch::new(&s, &b, GhLaunch::Unattended);
    let mut note = assignment_note(1);
    note.recipient = Seat::broadcast();
    let result = dispatch
        .send(&note, None, None, async |_| panic!("broadcast published"))
        .await
        .unwrap();
    assert!(matches!(result, Admission::Refused(why) if why.contains("individual recipient")));
    assert_eq!(b.notes_tail().await.unwrap().1, 0);
}

#[tokio::test]
async fn coordinator_filling_the_last_slot_during_gates_blocks_publication() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut fx = Fixture::new(&["demo"]);
    fx.s.open_pr_caps.insert("demo".into(), 1);
    let note = assignment_note(1);
    let mut snapshot = publish(&b, &mut History::default()).await;
    snapshot.feature_intake = true;
    snapshot.repos.get_mut("demo").unwrap().cap = Some(1);
    b.state_put(KEY, &serde_json::to_string(&snapshot).unwrap())
        .await
        .unwrap();
    let dispatch = Dispatch::new(&fx.s, &b, GhLaunch::Unattended);
    let gate = async {
        let head = "a".repeat(40);
        fx.api.set(|r| r.pull(7, &head).draft = true);
        let row = snapshot.repos.get_mut("demo").unwrap();
        row.pulls.push(Pull {
            number: 7,
            head,
            branch: Some("other".into()),
            draft: true,
            ready: false,
            clean: false,
            owner: false,
            reason: "draft".into(),
            release: None,
        });
        row.count = 1;
        b.state_put(KEY, &serde_json::to_string(&snapshot).unwrap())
            .await?;
        Ok(None)
    };
    let outcome = fx
        .run(Box::pin(dispatch.guarded(
            &note,
            None,
            None,
            std::convert::identity,
            (std::future::ready(Ok(None)), gate),
            async |_| panic!("filled slot published"),
        )))
        .await
        .unwrap();
    let Admission::Refused(why) = outcome else {
        panic!("sent")
    };
    assert!(why.contains("cap reached: demo 1 of 1"), "{why}");
    assert_eq!(b.notes_tail().await.unwrap().1, 0);
}

#[tokio::test]
async fn a_settled_reroute_cannot_release_the_admission_but_a_takeover_can() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut note = assignment_note(1);
    let seq = b.send(&note).await.unwrap().seq;
    let original = tree(&note, seq);
    b.tree_put(&original).await.unwrap();
    publish(&b, &mut History::default()).await;
    b.tree_del_of(&original).await.unwrap();
    note.kind = Kind::Sendback;
    note.head = Some("a".repeat(40));
    note.recipient = Seat::new("next").unwrap();
    let mut inbox = b.inbox(&note.recipient).await.unwrap();
    b.send(&note).await.unwrap();
    let both = publish(&b, &mut History::default()).await;
    assert_eq!(both.pending.len(), 2);
    assert_eq!(both.repos["demo"].count, 1);
    arrived(&mut inbox, 1)
        .await
        .pop()
        .unwrap()
        .ack()
        .await
        .unwrap();
    let retained = publish(&b, &mut History::default()).await;
    assert_eq!(retained.pending.len(), 1);
    assert_eq!(retained.pending[0].seat, original.seat);
    let seq = b.send_with_id(&note, "takeover").await.unwrap().seq;
    let successor = tree(&note, seq);
    b.tree_put(&successor).await.unwrap();
    let moved = publish(&b, &mut History::default()).await;
    assert_eq!(moved.pending.len(), 1);
    assert_eq!(moved.pending[0].seat, successor.seat);
    b.ended_put(&successor.seat, &successor.task, seq + 1)
        .await
        .unwrap();
    assert!(
        publish(&b, &mut History::default())
            .await
            .pending
            .is_empty()
    );
}

#[tokio::test]
async fn completed_sendback_survives_settlement_and_tree_removal_until_its_end() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut note = assignment_note(1);
    let old = tree(&note, b.send(&note).await.unwrap().seq);
    b.tree_put(&old).await.unwrap();
    publish(&b, &mut History::default()).await;
    b.tree_del_of(&old).await.unwrap();
    note.kind = Kind::Sendback;
    note.head = Some("a".repeat(40));
    note.recipient = Seat::new("next").unwrap();
    let mut inbox = b.inbox(&note.recipient).await.unwrap();
    let seq = b.send(&note).await.unwrap().seq;
    let both = publish(&b, &mut History::default()).await;
    assert_eq!(both.pending.len(), 2);
    let d = arrived(&mut inbox, 1).await.pop().unwrap();
    let successor = tree(&note, seq);
    b.tree_put(&successor).await.unwrap();
    b.assign_done_delivery(&successor.seat, &successor.task, d.stamp())
        .await
        .unwrap();
    d.ack().await.unwrap();
    b.tree_del_of(&successor).await.unwrap();
    recreate(&h.url).await;
    let moved = publish(&b, &mut History::default()).await;
    assert_eq!(moved.pending.len(), 1);
    assert_eq!(moved.pending[0].seat, successor.seat);
    assert!(!moved.pending[0].in_flight);
    b.ended_put(&successor.seat, &successor.task, 1)
        .await
        .unwrap();
    assert!(
        publish(&b, &mut History::default())
            .await
            .pending
            .is_empty()
    );
}

#[tokio::test]
async fn branchless_admission_cannot_borrow_a_queued_branch() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut note = assignment_note(1);
    let mut t = tree(&note, b.send(&note).await.unwrap().seq);
    t.branch = None;
    b.tree_put(&t).await.unwrap();
    note.kind = Kind::Sendback;
    note.head = Some("a".repeat(40));
    note.branch = Some("unrelated".into());
    b.send(&note).await.unwrap();
    let both = publish(&b, &mut History::default()).await;
    let work = Work::read(&b, &[], &both.pending, &both.stream)
        .await
        .unwrap();
    let mut row = Row::default();
    row.pulls.push(Pull {
        number: 7,
        branch: note.branch,
        head: note.head.unwrap(),
        draft: true,
        ready: false,
        clean: false,
        owner: false,
        reason: "draft".into(),
        release: None,
    });
    work.recount("demo", &mut row);
    assert_eq!(row.tasks, [1]);
    assert_eq!(row.count, 2);
}

#[tokio::test]
async fn unobserved_tree_republication_and_repair_preserve_the_first_stream() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let mut t = tree(&note, 4);
    b.tree_put(&t).await.unwrap();
    recreate(&h.url).await;
    t.size_bytes += 1;
    b.tree_merge(&t).await.unwrap();
    b.repair_tree_assignment(&t, 4).await.unwrap();
    b.tree_put(&t).await.unwrap();
    b.ended_put(&t.seat, &t.task, 1).await.unwrap();
    assert!(
        crate::routing::worker::live_holders(&b, &[t], &[], "demo", 1)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        publish(&b, &mut History::default())
            .await
            .pending
            .is_empty()
    );
}

#[tokio::test]
async fn an_intermediate_stream_end_retires_a_higher_old_sequence() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let t = tree(&assignment_note(1), 4);
    b.tree_put(&t).await.unwrap();
    let old = publish(&b, &mut History::default()).await;
    assert_eq!(old.pending[0].seq, 4);
    recreate(&h.url).await;
    b.ended_put(&t.seat, &t.task, 1).await.unwrap();
    b.tree_del_of(&t).await.unwrap();
    recreate(&h.url).await;
    assert!(
        publish(&b, &mut History::default())
            .await
            .pending
            .is_empty()
    );
}

#[tokio::test]
async fn displaced_tree_stays_displaced_across_recreation() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let mut old = tree(&note, 2);
    old.seat = Seat::new("prior").unwrap();
    let mut new = tree(&note, 1);
    new.handoff_seq = Some(4);
    b.tree_put(&old).await.unwrap();
    b.tree_put(&new).await.unwrap();
    // Neither handoff is present in the checkpoint on first observation.
    recreate(&h.url).await;
    for _ in 0..2 {
        let snap = publish(&b, &mut History::default()).await;
        assert_eq!(snap.pending.len(), 1);
        assert_eq!(snap.pending[0].seat, new.seat);
        let trees = b.trees_strict().await.unwrap();
        assert_eq!(
            crate::routing::worker::live_holders(&b, &trees, &[], "demo", 1)
                .await
                .unwrap(),
            [new.seat.clone()]
        );
        recreate(&h.url).await;
        b.tree_put(&old).await.unwrap();
    }
    let s = crate::testutil::settings();
    let dispatch = Dispatch::new(&s, &b, GhLaunch::Unattended);
    assert!(matches!(
        assignment(&dispatch.adapters(), &b, &s, &[], &note, None)
            .await
            .unwrap(),
        Preflight::Resend(_)
    ));
    b.tree_del_of(&new).await.unwrap();
    b.ended_put(&new.seat, &new.task, 1).await.unwrap();
    b.tree_put(&old).await.unwrap();
    assert!(
        publish(&b, &mut History::default())
            .await
            .pending
            .is_empty()
    );
    assert!(
        crate::routing::worker::live_holders(&b, std::slice::from_ref(&old), &[], "demo", 1)
            .await
            .unwrap()
            .is_empty()
    );
    // A copy interrupted before source purge and a subsequent full relabel
    // must both preserve the displacement, even without a successor record.
    let mut copy = old.clone();
    copy.host = "next".into();
    b.tree_put(&copy).await.unwrap();
    assert!(
        publish(&b, &mut History::default())
            .await
            .pending
            .is_empty()
    );
    b.tree_del_of(&copy).await.unwrap();
    b.plan_tree_relabel("test", "next", true)
        .await
        .unwrap()
        .apply()
        .await
        .unwrap();
    assert!(
        publish(&b, &mut History::default())
            .await
            .pending
            .is_empty()
    );
    let trees = b.trees_strict().await.unwrap();
    assert_eq!(trees[0].host, "next");
    assert!(
        crate::routing::worker::live_holders(&b, &trees, &[], "demo", 1)
            .await
            .unwrap()
            .is_empty()
    );
    copy.notes_stream = Some(created(&b.notes_tail().await.unwrap().0).unwrap());
    copy.handoff_seq = Some(9);
    b.tree_put(&copy).await.unwrap();
    assert_eq!(
        publish(&b, &mut History::default()).await.pending[0].seat,
        copy.seat
    );
}

#[tokio::test]
async fn first_end_after_recreation_is_durable_and_only_ends_the_original_delivery() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let mut inbox = b.inbox(&note.recipient).await.unwrap();
    let t = tree(&note, b.send(&note).await.unwrap().seq);
    b.tree_put(&t).await.unwrap();
    let old = publish(&b, &mut History::default()).await;
    let mut end = note.clone();
    end.kind = Kind::Closed;
    b.send(&end).await.unwrap();
    let stamp = arrived(&mut inbox, 2).await.pop().unwrap().stamp();
    b.tree_del_of(&t).await.unwrap();
    recreate(&h.url).await;
    b.ended_delivery(&t.seat, &t.task, stamp).await.unwrap();
    assert_eq!(
        b.ended_marker(&t.seat, &t.task).await.unwrap(),
        Some((stamp.seq, created(&old.stream).unwrap()))
    );
    assert!(
        publish(&b, &mut History::default())
            .await
            .pending
            .is_empty()
    );
    b.send(&note).await.unwrap();
    b.ended_delivery(&t.seat, &t.task, stamp).await.unwrap();
    assert!(publish(&b, &mut History::default()).await.pending[0].in_flight);
}

#[tokio::test]
async fn broker_rejects_a_guarded_publish_into_a_replacement_stream() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    b.tree_put(&tree(&note, 1)).await.unwrap();
    let s = crate::testutil::settings();
    let dispatch = Dispatch::new(&s, &b, GhLaunch::Unattended);
    let result = Box::pin(dispatch.send(&note, None, None, async |position| {
        recreate(&h.url).await;
        let rival = b.reserve_note_position().await?;
        assert_eq!(rival.after, position.after);
        b.send_with_id_after(&note, &note.msg_id(), &position).await
    }))
    .await;
    assert!(result.is_err());
    assert_eq!(b.notes_tail().await.unwrap().1, 1);
}

#[tokio::test]
async fn intermediate_completion_cannot_admit_a_reused_old_sequence() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let prior = b.send(&note).await.unwrap().seq;
    assert!(publish(&b, &mut History::default()).await.pending[0].in_flight);
    recreate(&h.url).await;
    let next = b.send(&note).await.unwrap().seq;
    assert_eq!(next, prior);
    b.assign_done_put(&note.recipient, &note.task().unwrap(), next)
        .await
        .unwrap();
    recreate(&h.url).await;
    assert!(
        publish(&b, &mut History::default())
            .await
            .pending
            .is_empty()
    );
}

#[tokio::test]
async fn a_heartbeat_cannot_move_an_unobserved_turn_to_a_new_stream() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let host: HostRecord = serde_json::from_value(json!({
        "host":"test", "memcap_gb":1, "work_root_free_gb":1, "updated_at":"now",
        "seats":[{"seat":note.recipient, "role":"implementor", "runtime":"codex",
            "family":"gpt", "model":"test", "turn":{"started_at":"now","task":note.task(),"through":4}}]
    })).unwrap();
    b.host_put(&host).await.unwrap();
    recreate(&h.url).await;
    b.host_put(&host).await.unwrap();
    b.ended_put(&note.recipient, &note.task().unwrap(), 1)
        .await
        .unwrap();
    assert!(
        publish(&b, &mut History::default())
            .await
            .pending
            .is_empty()
    );
    assert!(
        crate::routing::worker::live_holders(&b, &[], &[host], "demo", 1)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_stalled_assignment_loses_its_position_on_capacity_change_or_matching_end() {
    for resend in [false, true] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let mut fx = Fixture::new(&["demo"]);
        fx.s.open_pr_caps.insert("demo".into(), 1);
        let note = assignment_note(1);
        let t = tree(&note, 1);
        if resend {
            b.send(&note).await.unwrap();
            b.tree_put(&t).await.unwrap();
        }
        let mut snapshot = publish(&b, &mut History::default()).await;
        snapshot.feature_intake = !resend;
        snapshot.repos.get_mut("demo").unwrap().cap = Some(1);
        b.state_put(KEY, &serde_json::to_string(&snapshot).unwrap())
            .await
            .unwrap();
        if resend {
            let mut landed = note.clone();
            landed.kind = Kind::Landed;
            landed.pr = Some(5);
            landed.head = Some("a".repeat(40));
            landed.base = Some("b".repeat(40));
            assert_eq!(b.send(&landed).await.unwrap().seq, 2);
        }
        let dispatch = Dispatch::new(&fx.s, &b, GhLaunch::Unattended);
        let pause = b.pause_write_fixture(&note.subject(), 0);
        let mut send = Box::pin(fx.run(dispatch.send(&note, None, None, async |position| {
            b.send_with_id_after(&note, "stalled", &position).await
        })));
        tokio::select! {
            _ = pause.wait() => {}
            _ = &mut send => panic!("did not reach note publication"),
        }
        if resend {
            b.tree_del_of(&t).await.unwrap();
            b.ended_put(&t.seat, &t.task, 2).await.unwrap();
        } else {
            fx.api.set(|r| r.pull(7, &"a".repeat(40)).draft = true);
            let row = snapshot.repos.get_mut("demo").unwrap();
            row.pulls.push(Pull {
                number: 7,
                head: "a".repeat(40),
                branch: Some("other".into()),
                draft: true,
                ready: false,
                clean: false,
                owner: false,
                reason: "draft".into(),
                release: None,
            });
            row.count = 1;
            b.state_put(KEY, &serde_json::to_string(&snapshot).unwrap())
                .await
                .unwrap();
        }
        let tail = b.notes_tail().await.unwrap();
        let (_, result) = tokio::join!(pause.wait(), send);
        let Admission::Refused(reason) = result.unwrap() else {
            panic!("stale decision retried")
        };
        let expected = if resend {
            "feature intake paused"
        } else {
            "cap reached: demo 1 of 1"
        };
        assert!(reason.contains(expected), "{reason}");
        assert_eq!(b.notes_tail().await.unwrap(), tail);
    }
}

#[tokio::test]
async fn unrelated_note_restarts_admission_and_publishes_once_at_a_fresh_position() {
    for replay in [false, true] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let note = assignment_note(1);
        let source = if replay {
            b.send(&note).await.unwrap().seq
        } else {
            0
        };
        let mut snapshot = publish(&b, &mut History::default()).await;
        snapshot.feature_intake = true;
        b.state_put(KEY, &serde_json::to_string(&snapshot).unwrap())
            .await
            .unwrap();
        let fx = Fixture::new(&["demo"]);
        fx.api.set(|r| {
            r.issue(1);
        });
        let dispatch = Dispatch::new(&fx.s, &b, GhLaunch::Unattended);
        let pause = b.pause_write_fixture(&note.subject(), 0);
        let mut send = Box::pin(fx.run(async {
            if replay {
                dispatch.replay(&note, source, &snapshot.stream).await
            } else {
                dispatch
                    .send(&note, None, None, async |position| {
                        b.send_with_id_after(&note, &note.msg_id(), &position).await
                    })
                    .await
            }
        }));
        tokio::select! {
            _ = pause.wait() => {}
            _ = &mut send => panic!("did not reach publication"),
        }
        let progress = Note::new(
            note.recipient.clone(),
            note.sender.clone(),
            Kind::Note,
            "progress",
        );
        let other = b.send(&progress).await.unwrap();
        let (_, result) = tokio::join!(pause.wait(), send);
        let Admission::Sent(receipt) = result.unwrap() else {
            panic!("retry refused")
        };
        assert_eq!(receipt.seq, other.seq + 2);
        let (sent, _) = b
            .read_page_with_ids(std::slice::from_ref(&note.recipient), source + 1, 10)
            .await
            .unwrap();
        assert_eq!(sent.len(), 1);
        let id = if replay {
            hgl_ai_proto::resend_note_id(&note.recipient, source)
        } else {
            note.msg_id()
        };
        assert_eq!(sent[0].1.as_ref(), Some(&id));
        assert_eq!(sent[0].0.seq, receipt.seq);
    }
}

#[tokio::test]
async fn lost_ack_does_not_retry_an_accepted_assignment() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    b.tree_put(&tree(&note, 1)).await.unwrap();
    let s = crate::testutil::settings();
    let dispatch = Dispatch::new(&s, &b, GhLaunch::Unattended);
    let calls = std::cell::Cell::new(0);
    let result = dispatch
        .send(&note, None, None, async |position| {
            calls.set(calls.get() + 1);
            b.send_with_id_after(&note, &note.msg_id(), &position)
                .await?;
            Err(hgl_ai_bus::BusError::Nats("lost acknowledgement".into()))
        })
        .await;
    assert!(result.is_err());
    assert_eq!(calls.get(), 1);
    assert_eq!(b.notes_tail().await.unwrap().1, 2);
}

fn active_turn(note: &Note, stream: i128, seq: u64) -> HostRecord {
    serde_json::from_value(json!({
        "host":"test", "memcap_gb":1, "work_root_free_gb":1, "updated_at":"now",
        "seats":[{"seat":note.recipient, "role":"implementor", "runtime":"codex",
            "family":"gpt", "model":"test", "turn":{"started_at":"now","task":note.task(),
            "notes_stream":stream,"handoff_seq":seq,"through":seq}}]
    }))
    .unwrap()
}

#[tokio::test]
async fn first_registration_after_replacement_keeps_the_delivered_generation() {
    for heartbeat in [false, true] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let note = assignment_note(1);
        let mut inbox = b.inbox(&note.recipient).await.unwrap();
        for id in ["a", "b", "c", "d"] {
            b.send_with_id(&note, id).await.unwrap();
        }
        let stamp = arrived(&mut inbox, 4).await.pop().unwrap().stamp();
        assert_eq!(stamp.seq, 4);
        let mut t = tree(&note, stamp.seq);
        t.notes_stream = Some(stamp.stream_created);
        let host = active_turn(&note, stamp.stream_created, stamp.seq);
        recreate(&h.url).await;
        for _ in 0..2 {
            if heartbeat {
                b.host_put(&host).await.unwrap();
                assert_eq!(
                    b.turn_stream(
                        "test",
                        &capacity::turn_id("test", &t.seat, host.seats[0].turn.as_ref().unwrap()),
                        0
                    )
                    .await
                    .unwrap(),
                    t.notes_stream
                );
            } else {
                b.tree_put(&t).await.unwrap();
                assert_eq!(
                    b.tree_stream(&t.key(), &capacity::tree_id(&t), 0)
                        .await
                        .unwrap(),
                    t.notes_stream
                );
            }
            let snapshot = publish(&b, &mut History::default()).await;
            assert_eq!(snapshot.pending[0].stream, t.notes_stream);
        }
        let mut end = note.clone();
        end.kind = Kind::Closed;
        assert_eq!(b.send(&end).await.unwrap().seq, 1);
        b.ended_put(&t.seat, &t.task, 1).await.unwrap();
        assert!(
            publish(&b, &mut History::default())
                .await
                .pending
                .is_empty()
        );
    }
}

#[tokio::test]
async fn a_legacy_completion_in_the_checkpoint_stream_survives_replacement() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let mut inbox = b.inbox(&note.recipient).await.unwrap();
    let seq = b.send(&note).await.unwrap().seq;
    let old = publish(&b, &mut History::default()).await;
    assert!(old.pending[0].in_flight);
    let delivery = arrived(&mut inbox, 1).await.pop().unwrap();
    let t = tree(&note, seq);
    b.tree_put(&t).await.unwrap();
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    js.get_key_value(hgl_ai_proto::KV_ENDED)
        .await
        .unwrap()
        .put(
            format!("{}.assign", hgl_ai_proto::ended_key(&t.seat, &t.task)),
            json!({"seq":seq,"ended_at":"legacy"}).to_string().into(),
        )
        .await
        .unwrap();
    delivery.ack().await.unwrap();
    b.tree_del_of(&t).await.unwrap();
    recreate(&h.url).await;
    let recovered = publish(&b, &mut History::default()).await;
    assert_eq!(recovered.repos["demo"].tasks, [1]);
    assert!(!recovered.pending[0].in_flight);
    assert_eq!(
        recovered.pending[0].stream,
        Some(created(&old.stream).unwrap())
    );
}

#[tokio::test]
async fn a_displaced_turn_cannot_block_a_lower_sequence_successor_in_a_new_stream() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut prior = assignment_note(1);
    prior.recipient = Seat::new("prior").unwrap();
    let host = active_turn(
        &prior,
        created(&b.notes_tail().await.unwrap().0).unwrap(),
        4,
    );
    b.host_put(&host).await.unwrap();
    recreate(&h.url).await;
    let note = assignment_note(1);
    let t = tree(&note, 1);
    b.tree_put(&t).await.unwrap();
    let s = crate::testutil::settings();
    let dispatch = Dispatch::new(&s, &b, GhLaunch::Unattended);
    for _ in 0..2 {
        b.host_put(&host).await.unwrap();
        let hosts = b.hosts().await.unwrap();
        assert!(matches!(
            assignment(&dispatch.adapters(), &b, &s, &hosts, &note, None)
                .await
                .unwrap(),
            Preflight::Resend(_)
        ));
        let snapshot = publish(&b, &mut History::default()).await;
        assert_eq!(snapshot.pending.len(), 1);
        assert_eq!(snapshot.pending[0].seat, t.seat);
    }
    b.tree_del_of(&t).await.unwrap();
    b.ended_put(&t.seat, &t.task, 2).await.unwrap();
    assert!(
        publish(&b, &mut History::default())
            .await
            .pending
            .is_empty()
    );
}

#[tokio::test]
async fn raw_legacy_tree_keeps_its_predecessor_on_rewrite_repair_and_relabel() {
    for action in ["resize", "repair", "relabel", "replace"] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let mut t = tree(&assignment_note(1), 4);
        let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
        let store = js.get_key_value(hgl_ai_proto::KV_TREES).await.unwrap();
        let mut raw = serde_json::to_value(&t).unwrap();
        raw.as_object_mut().unwrap().remove("notes_stream");
        store.put(t.key(), raw.to_string().into()).await.unwrap();
        recreate(&h.url).await;
        match action {
            "relabel" => {
                b.plan_tree_relabel("test", "next", false)
                    .await
                    .unwrap()
                    .apply()
                    .await
                    .unwrap();
                t.host = "next".into();
            }
            "repair" => b.repair_tree_assignment(&t, 4).await.unwrap(),
            _ => {
                t.size_bytes += 1;
                if action == "replace" {
                    t.handoff_seq = Some(5);
                }
                b.tree_put(&t).await.unwrap();
            }
        }
        b.ended_put(&t.seat, &t.task, 1).await.unwrap();
        let snapshot = publish(&b, &mut History::default()).await;
        assert_eq!(snapshot.pending.is_empty(), action != "replace", "{action}");
    }
}

#[tokio::test]
async fn interrupted_legacy_relabel_keeps_the_copied_origin_after_stream_replacement() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let old = created(&b.notes_tail().await.unwrap().0).unwrap();
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    let store = js.get_key_value(hgl_ai_proto::KV_TREES).await.unwrap();
    let mut t = tree(&assignment_note(1), 40);
    let source = t.key();
    let mut copy = serde_json::to_value(&t).unwrap();
    store
        .put(source.clone(), copy.to_string().into())
        .await
        .unwrap();
    t.host = "next".into();
    copy["host"] = t.host.clone().into();
    let id = capacity::tree_id(&t);
    copy["notes_streams"][&id] = json!(old);
    // Destination saved, source purge never reached the broker.
    store.put(t.key(), copy.to_string().into()).await.unwrap();
    recreate(&h.url).await;
    let mut changed = copy.clone();
    changed["size_bytes"] = json!(42);
    store
        .put(t.key(), changed.to_string().into())
        .await
        .unwrap();
    assert!(b.plan_tree_relabel("test", "next", true).await.is_err());
    changed = copy.clone();
    changed["notes_streams"][&id] = json!(created(&b.notes_tail().await.unwrap().0).unwrap());
    store
        .put(t.key(), changed.to_string().into())
        .await
        .unwrap();
    assert!(b.plan_tree_relabel("test", "next", true).await.is_err());
    store.put(t.key(), copy.to_string().into()).await.unwrap();
    let plan = b.plan_tree_relabel("test", "next", true).await.unwrap();
    assert_eq!(plan.keys().count(), 1);
    assert_eq!(plan.repairs().count(), 0);
    plan.apply().await.unwrap();
    assert!(store.get(source).await.unwrap().is_none());
    assert_eq!(b.tree_stream(&t.key(), &id, 0).await.unwrap(), Some(old));
    b.plan_tree_relabel("test", "next", true)
        .await
        .unwrap()
        .apply()
        .await
        .unwrap();
}

#[tokio::test]
async fn relabel_recovers_a_copied_tree_and_preserves_the_original_stream() {
    for retired in [false, true] {
        Box::pin(recover_copied_tree(retired)).await;
    }
}

async fn recover_copied_tree(retired: bool) {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut t = tree(&assignment_note(1), 4);
    b.tree_put(&t).await.unwrap();
    let old = created(&b.notes_tail().await.unwrap().0).unwrap();
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    let store = js.get_key_value(hgl_ai_proto::KV_TREES).await.unwrap();
    let mut copy: serde_json::Value =
        serde_json::from_slice(&store.get(t.key()).await.unwrap().unwrap()).unwrap();
    let source = t.key();
    t.host = "next".into();
    copy["host"] = t.host.clone().into();
    store.put(t.key(), copy.to_string().into()).await.unwrap();
    if retired {
        b.tree_del(&source).await.unwrap();
    }
    recreate(&h.url).await;
    let plan = b.plan_tree_relabel("test", "next", true).await.unwrap();
    assert_eq!(plan.keys().count(), usize::from(!retired));
    assert_eq!(plan.repairs().collect::<Vec<_>>(), [t.key()]);
    plan.apply().await.unwrap();
    b.tree_put(&t).await.unwrap();
    assert_eq!(
        b.tree_stream(&t.key(), &capacity::tree_id(&t), 0)
            .await
            .unwrap(),
        Some(old)
    );
    b.ended_put(&t.seat, &t.task, 1).await.unwrap();
    assert!(
        publish(&b, &mut History::default())
            .await
            .pending
            .is_empty()
    );
}

#[tokio::test]
async fn expired_writer_cannot_commit_in_flight_state_behind_a_resend() {
    for end in [true, false] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let note = assignment_note(1);
        let t = tree(&note, b.send(&note).await.unwrap().seq);
        b.tree_put(&t).await.unwrap();
        let snapshot = publish(&b, &mut History::default()).await;
        let checkpoint = b.state_get(KEY).await.unwrap().unwrap();
        let mut closed = note.clone();
        closed.kind = Kind::Closed;
        let seq = b.send(&closed).await.unwrap().seq;
        let key = if end {
            hgl_ai_proto::ended_key(&t.seat, &t.task)
        } else {
            KEY.into()
        };
        let commit = b.pause_write_fixture(&format!("commit:{key}"), 0);
        let mut writer = Box::pin(async {
            if end {
                b.ended_put(&t.seat, &t.task, seq).await
            } else {
                b.state_update(
                    KEY,
                    &serde_json::to_string(&snapshot).unwrap(),
                    checkpoint.revision,
                )
                .await
            }
        });
        tokio::select! {
            _ = commit.wait() => {}
            result = &mut writer => panic!("missing commit: {result:?}"),
        }
        let lease = b
            .lock_snapshot("lock.dispatch.commit")
            .await
            .unwrap()
            .unwrap();
        assert!(lease.release_unchanged().await.unwrap());

        let s = crate::testutil::settings();
        let dispatch = Dispatch::new(&s, &b, GhLaunch::Unattended);
        let pause = b.pause_write_fixture(&note.subject(), 0);
        let mut send = Box::pin(dispatch.send(&note, None, None, async |position| {
            b.send_with_id_after(&note, "resend", &position).await
        }));
        tokio::select! {
            _ = pause.wait() => {}
            _ = &mut send => panic!("did not reach resend"),
        }
        let (_, result) = tokio::join!(commit.wait(), writer);
        assert!(
            matches!(result, Err(hgl_ai_bus::BusError::LeaseLost { .. })),
            "{result:?}"
        );
        assert!(b.ended_get(&t.seat, &t.task).await.unwrap().is_none());
        assert_eq!(b.state_last(KEY).await.unwrap().1, checkpoint.revision);
        let (_, sent) = tokio::join!(pause.wait(), send);
        assert!(matches!(sent.unwrap(), Admission::Sent(_)));
    }
}

#[tokio::test]
async fn legacy_completion_in_an_unobserved_intermediate_stream_cannot_admit_a_checkpoint() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let seq = b.send(&note).await.unwrap().seq;
    let old = publish(&b, &mut History::default()).await;
    assert!(old.pending[0].in_flight);
    recreate(&h.url).await;
    assert_eq!(b.send(&note).await.unwrap().seq, seq);
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    let key = format!(
        "{}.assign",
        hgl_ai_proto::ended_key(&note.recipient, &note.task().unwrap())
    );
    js.get_key_value(hgl_ai_proto::KV_ENDED)
        .await
        .unwrap()
        .put(
            key,
            json!({"seq":seq,"ended_at":"legacy"}).to_string().into(),
        )
        .await
        .unwrap();
    recreate(&h.url).await;
    let recovered = publish(&b, &mut History::default()).await;
    assert!(recovered.pending.is_empty());
    assert_eq!(recovered.repos["demo"].count, 0);
}

#[tokio::test]
async fn followup_progress_cannot_displace_a_newer_proven_handoff() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let mut old = note.clone();
    old.recipient = Seat::new("prior").unwrap();
    let stream = created(&b.notes_tail().await.unwrap().0).unwrap();
    let first = b.send(&old).await.unwrap().seq;
    let t = tree(&old, first);
    b.tree_put(&t).await.unwrap();
    let successor = tree(&note, b.send(&note).await.unwrap().seq);
    b.tree_put(&successor).await.unwrap();
    let mut progress = old.clone();
    progress.kind = Kind::Note;
    let through = b.send(&progress).await.unwrap().seq;
    let trees = b.trees_strict().await.unwrap();
    for proof in [None, Some(first)] {
        let mut host = active_turn(&old, stream, through);
        host.seats[0].turn.as_mut().unwrap().handoff_seq = proof;
        b.host_put(&host).await.unwrap();
        let hosts = b.hosts().await.unwrap();
        assert_eq!(
            hosts[0].seats[0].turn.as_ref().unwrap().through,
            Some(through)
        );
        assert_eq!(
            crate::routing::worker::live_holders(&b, &trees, &hosts, "demo", 1)
                .await
                .unwrap(),
            std::slice::from_ref(&note.recipient)
        );
        let snapshot = publish(&b, &mut History::default()).await;
        assert_eq!(snapshot.pending.len(), 1);
        assert_eq!(snapshot.pending[0].seat, note.recipient);
    }
    // A real subsequent handoff still wins, including in a mixed batch.
    let handoff = b.send_with_id(&old, "takeover").await.unwrap().seq;
    let cursor = b.send_with_id(&progress, "follow-up").await.unwrap().seq;
    let mut host = active_turn(&old, stream, handoff);
    host.seats[0].turn.as_mut().unwrap().through = Some(cursor);
    b.host_put(&host).await.unwrap();
    let snapshot = publish(&b, &mut History::default()).await;
    assert_eq!(snapshot.pending[0].seat, old.recipient);
    assert_eq!(snapshot.pending[0].seq, handoff);
}

#[tokio::test]
async fn ordinary_activity_is_busy_but_grants_no_resend_exemption() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = assignment_note(1);
    let mut progress = note.clone();
    progress.kind = Kind::Note;
    let cursor = b.send(&progress).await.unwrap().seq;
    let stream = created(&b.notes_tail().await.unwrap().0).unwrap();
    let mut host = active_turn(&note, stream, cursor);
    host.seats[0].turn.as_mut().unwrap().handoff_seq = None;
    b.host_put(&host).await.unwrap();
    let hosts = b.hosts().await.unwrap();
    assert_eq!(
        crate::routing::worker::live_holders(&b, &[], &hosts, "demo", 1)
            .await
            .unwrap(),
        std::slice::from_ref(&note.recipient)
    );
    let snapshot = publish(&b, &mut History::default()).await;
    assert!(snapshot.pending.is_empty());
    let s = crate::testutil::settings();
    let dispatch = Dispatch::new(&s, &b, GhLaunch::Unattended);
    let result = dispatch
        .send(&note, None, None, async |_| {
            panic!("ordinary turn granted a resend")
        })
        .await
        .unwrap();
    assert!(matches!(result, Admission::Refused(why) if why == "feature intake paused"));
}
