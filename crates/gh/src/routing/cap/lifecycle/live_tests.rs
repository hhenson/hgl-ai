use super::*;
use crate::forge::{RateLimit, RepoRound};
use crate::live_tests::{bus, hub};
use crate::testutil::forgejo::Fixture;
use hgl_ai_proto::STREAM_NOTES;
use serde_json::json;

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
    fx.run(history.publish(&forge, bus, &fx.s, &round, Duration::from_secs(60)))
        .await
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
    let delivery = inbox.fetch(1, Duration::ZERO).await.unwrap().pop().unwrap();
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
    let deliveries = inbox.fetch(3, Duration::ZERO).await.unwrap();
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
        async { Ok(Admission::Sent(b.send_with_id(&note, "resend").await?)) },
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
        async { panic!("stale resend published") },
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
        assert_eq!(fresh.pending[0].seq, 0);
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
            async { panic!("ended registration allowed a resend") },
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
    let deliveries = inbox.fetch(4, Duration::ZERO).await.unwrap();
    let stamp = |d: &hgl_ai_bus::Delivery| hgl_ai_bus::DeliveryStamp {
        seq: d.seq,
        published_at: d.published_at,
    };
    let first = stamp(&deliveries[0]);
    let last = stamp(&deliveries[3]);
    b.assign_done_delivery(seat, &task, first).await.unwrap();
    b.ended_delivery(seat, &task, last).await.unwrap();
    recreate(&h.url).await;
    let mut inbox = b.inbox(seat).await.unwrap();
    assert_eq!(b.send(&note).await.unwrap().seq, 1);
    let fresh = inbox.fetch(1, Duration::ZERO).await.unwrap().pop().unwrap();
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
    for d in inbox.fetch(2, Duration::ZERO).await.unwrap() {
        d.ack().await.unwrap();
    }
    assert!(publish(&b, &mut history).await.pending.is_empty());
}
