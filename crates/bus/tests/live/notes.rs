use super::*;

#[tokio::test]
async fn coordinator_observes_the_oldest_note_without_touching_the_inbox() {
    let Some(hub) = Hub::start(Layout::Accounts) else {
        return;
    };
    let ctl = seat("controller");
    let bus = hub.ready().await;
    let coord = hub.as_role(HubRole::Coord).await;
    let old = bus.send(&note("w1", "all", "old broadcast")).await.unwrap();
    let first = bus.send(&note("w1", "controller", "first")).await.unwrap();
    let mut stream = hub
        .raw()
        .await
        .get_stream(hgl_ai_proto::STREAM_NOTES)
        .await
        .unwrap();
    let oldest = || async { coord.oldest_inbox_note(&ctl).await.unwrap().map(|n| n.seq) };
    assert_eq!(oldest().await, Some(first.seq));
    assert!(
        stream.consumer_info(ctl.consumer()).await.is_err(),
        "the read created no inbox"
    );

    let mut inbox = bus.inbox(&ctl).await.unwrap();
    let second = bus.send(&note("w1", "all", "new broadcast")).await.unwrap();
    let third = bus.send(&note("w1", "controller", "third")).await.unwrap();
    // A read must not advance delivery or the acknowledgement floor.
    // Check the backlog by sequence below: num_pending is still being initialized.
    let before = stream.consumer_info(ctl.consumer()).await.unwrap();
    let consumers = stream.info().await.unwrap().state.consumer_count;
    assert!(old.seq < first.seq);
    assert_eq!(oldest().await, Some(first.seq));
    let after = stream.consumer_info(ctl.consumer()).await.unwrap();
    assert_eq!(after.delivered, before.delivered);
    assert_eq!(after.ack_floor, before.ack_floor);
    assert_eq!(after.num_ack_pending, before.num_ack_pending);
    assert_eq!(stream.info().await.unwrap().state.consumer_count, consumers);
    // A no-wait pull can see only part of a new consumer's backlog.
    let mut got = Vec::new();
    for _ in 0..3 {
        let batch = inbox.fetch(1, Duration::MAX).await.unwrap();
        assert_eq!(batch.len(), 1);
        got.extend(batch);
    }
    assert_eq!(
        got.iter().map(|d| (d.seq, d.delivered)).collect::<Vec<_>>(),
        [(first.seq, 1), (second.seq, 1), (third.seq, 1),]
    );
    got[1].ack().await.unwrap();
    assert_eq!(oldest().await, Some(first.seq));
    got[0].ack().await.unwrap();
    assert_eq!(
        oldest().await,
        Some(third.seq),
        "an out-of-order ack still counts"
    );
    got[2].ack().await.unwrap();
    assert_eq!(oldest().await, None);
}

async fn send_fetch_ack(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let mut inbox = bus.inbox(&seat("claude")).await.unwrap();
    let mut n = note("w1", "claude", "[codex] Ready: hgl-compiler#980");
    n.kind = Kind::Ready;
    n.repo = Some("hgl-compiler".into());
    n.issue = 980;
    n.head = Some("8a5c3d264c2edbbdaa61530d810bff276c3eebba".into());
    let r = bus.send(&n).await.unwrap();
    assert!(!r.duplicate);
    assert!(r.seq > 0);

    let got = inbox.fetch(10, LONG).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].seq, got[0].delivered), (r.seq, 1));
    assert_eq!(got[0].note, n);
    got[0].ack().await.unwrap();
    assert!(inbox.fetch(10, SHORT).await.unwrap().is_empty());

    // Another seat's note does not reach this inbox.
    bus.send(&note("w1", "w2", "not for claude")).await.unwrap();
    assert!(inbox.fetch(10, SHORT).await.unwrap().is_empty());
}

async fn fetch_returns_at_the_first_note_and_respects_max(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let sender = hub.ready().await;
    let proxy = SlowAck::start(&hub.url).await;
    let bus = hub.connect_at(&proxy.url, HubRole::Seat).await;
    let mut inbox = bus.inbox(&seat("w4")).await.unwrap();
    let prefix = if bus.uses_role_account() {
        HUB_API_PREFIX
    } else {
        "$JS.API"
    };
    let (seen, release) =
        proxy.hold_next_outbound(format!("{prefix}.CONSUMER.MSG.NEXT.HGL_NOTES.inbox-w4"));
    let publish = async {
        seen.await.unwrap();
        release.send(()).unwrap();
        // A reply on the same proxied connection puts MSG.NEXT at the
        // server before the publisher on the other connection runs.
        bus.inbox_info(&seat("w4")).await.unwrap();
        sender.send(&note("claude", "w4", "late")).await.unwrap();
    };
    let fetch = tokio::time::timeout(Duration::from_secs(20), inbox.fetch(10, Duration::MAX));
    let (got, ()) = tokio::join!(fetch, publish);
    let got = got.expect("the first note must complete the pull").unwrap();
    assert_eq!(got.len(), 1);
    got[0].ack().await.unwrap();

    // Create a fresh durable over an already committed backlog. DeliverAll
    // snapshots the three notes at creation, before the first waiting pull
    // can race a live publish and leave the no-wait part of fetch empty.
    for i in 0..3 {
        bus.send(&note("claude", "w3", &format!("n{i}")))
            .await
            .unwrap();
    }
    let mut inbox = bus.inbox(&seat("w3")).await.unwrap();
    let stream = hub
        .raw()
        .await
        .get_stream(hgl_ai_proto::STREAM_NOTES)
        .await
        .unwrap();
    let pending = stream.consumer_info("inbox-w3").await.unwrap();
    assert_eq!(pending.num_pending, 3);
    let got = inbox.fetch(2, LONG).await.unwrap();
    assert_eq!(
        got.iter().map(|d| d.note.body.as_str()).collect::<Vec<_>>(),
        ["n0\n", "n1\n"]
    );
    for d in &got {
        d.ack().await.unwrap();
    }
    let rest = inbox.fetch(10, Duration::ZERO).await.unwrap();
    assert_eq!(rest.len(), 1, "a zero wait still returns what is pending");
    assert_eq!(rest[0].note.body, "n2\n");
    rest[0].ack().await.unwrap();
}

async fn duplicate_send_is_reported(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let n = note("w1", "claude", "same body");
    let a = bus.send(&n).await.unwrap();
    let b = bus.send(&n).await.unwrap();
    assert!(!a.duplicate);
    assert!(b.duplicate);
    assert_eq!(a.seq, b.seq);
    let mut inbox = bus.inbox(&seat("claude")).await.unwrap();
    let got = inbox.fetch(10, LONG).await.unwrap();
    assert_eq!(got.len(), 1, "the duplicate was not stored");
}

/// PROTO-9: one body from one sender in the same second, to two recipients and for two
/// tasks (what `gh land` sends), is four notes, not one and three duplicates.
async fn same_body_to_other_recipients_or_tasks_is_not_a_duplicate(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let mut w1 = bus.inbox(&seat("w1")).await.unwrap();
    let mut w2 = bus.inbox(&seat("w2")).await.unwrap();
    let landed = |to: &str, issue: u64| {
        let mut n = Note::new(
            seat("claude"),
            Seat::new(to).unwrap(),
            Kind::Landed,
            "[claude] Landed: hgl-compiler#981",
        );
        n.created_at = "20261127T041100Z".into();
        n.repo = Some("hgl-compiler".into());
        n.issue = issue;
        n.base = Some("01e99ea5e46457bac035ca8a2699b6b6575b32ed".into());
        n
    };
    let sends = [
        landed("w1", 980),
        landed("all", 980),
        landed("all", 981),
        landed("w2", 981),
    ];
    let mut seqs = Vec::new();
    for n in &sends {
        let r = bus.send(n).await.unwrap();
        assert!(!r.duplicate, "{} {}", n.recipient, n.issue);
        seqs.push(r.seq);
    }
    // A retry of the same note is still dropped.
    let again = bus.send(&sends[0]).await.unwrap();
    assert!(again.duplicate);
    assert_eq!(again.seq, seqs[0]);

    for (inbox, want) in [
        (&mut w1, vec![("w1", 980), ("all", 980), ("all", 981)]),
        (&mut w2, vec![("all", 980), ("all", 981), ("w2", 981)]),
    ] {
        let got = inbox.fetch(10, LONG).await.unwrap();
        let seen: Vec<(&str, u64)> = got
            .iter()
            .map(|d| (d.note.recipient.as_str(), d.note.issue))
            .collect();
        assert_eq!(seen, want);
        for d in &got {
            d.ack().await.unwrap();
        }
    }
}

async fn broadcasts_reach_only_inboxes_created_before_publish(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let w1 = seat("w1");
    let w2 = seat("w2");
    drop(bus.inbox(&w1).await.unwrap());
    let mut old = note("claude", "all", "old broadcast");
    old.created_at = "20990101T000000Z".into();
    let old = bus.send(&old).await.unwrap();
    let direct = bus
        .send(&note("claude", "w2", "early unicast"))
        .await
        .unwrap();
    let older = bus
        .send(&note("claude", "all", "another old broadcast"))
        .await
        .unwrap();
    let owner = hub
        .as_role(HubRole::Console)
        .await
        .send(&note("owner", "w2", "early owner note"))
        .await
        .unwrap();
    let peek = bus.peek(&w2, 10, Duration::ZERO).await.unwrap();
    assert_eq!(
        peek.iter().map(|n| n.seq).collect::<Vec<_>>(),
        [direct.seq, owner.seq]
    );
    drop(bus.inbox(&w2).await.unwrap());

    let mut fresh = note("claude", "all", "fresh broadcast");
    fresh.created_at = "20000101T000000Z".into();
    let fresh = bus.send(&fresh).await.unwrap();
    // The original cutoff survives reopening from another connection.
    let reopened = hub.bus().await;
    let mut first = reopened.inbox(&w1).await.unwrap();
    let mut second = reopened.inbox(&w2).await.unwrap();
    let peek = reopened.peek(&w2, 1, Duration::ZERO).await.unwrap();
    assert_eq!(peek.len(), 1);
    assert_eq!(peek[0].seq, direct.seq);
    let peek = reopened.peek(&w2, 10, LONG).await.unwrap();
    assert_eq!(
        peek.iter().map(|n| n.seq).collect::<Vec<_>>(),
        [direct.seq, owner.seq, fresh.seq]
    );

    let got = first.fetch(10, LONG).await.unwrap();
    assert_eq!(
        got.iter().map(|d| d.seq).collect::<Vec<_>>(),
        [old.seq, older.seq, fresh.seq]
    );
    for d in got {
        d.ack().await.unwrap();
    }
    for seq in [direct.seq, owner.seq, fresh.seq] {
        let got = second.fetch(1, Duration::ZERO).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].seq, got[0].delivered), (seq, 1));
        got[0].ack().await.unwrap();
    }
    assert!(second.fetch(1, Duration::ZERO).await.unwrap().is_empty());
    let history = bus
        .read_notes(&[Seat::broadcast()], 1, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(
        history.iter().map(|n| n.seq).collect::<Vec<_>>(),
        [old.seq, older.seq, fresh.seq]
    );
    assert!(
        bus.inbox(&Seat::broadcast()).await.is_err(),
        "`all` has no inbox"
    );
    assert!(
        bus.peek(&Seat::broadcast(), 1, Duration::ZERO)
            .await
            .is_err()
    );
}

async fn unread_broadcast_survives_hub_restart(layout: Layout) {
    let Some(mut hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let recipient = seat("w2");
    bus.send(&note("claude", "all", "before inbox creation"))
        .await
        .unwrap();
    drop(bus.inbox(&recipient).await.unwrap());
    let unread = bus
        .send(&note("claude", "all", "unread before restart"))
        .await
        .unwrap();
    drop(bus);

    hub.restart();
    let bus = hub.bus().await;
    let mut inbox = bus.inbox(&recipient).await.unwrap();
    let got = inbox.fetch(10, Duration::ZERO).await.unwrap();
    assert_eq!(
        got.iter().map(|d| (d.seq, d.delivered)).collect::<Vec<_>>(),
        [(unread.seq, 1)]
    );
    got[0].ack().await.unwrap();
}

async fn nak_redelivers_with_the_count_incremented(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let mut inbox = bus.inbox(&seat("w4")).await.unwrap();
    bus.send(&note("claude", "w4", "retry me")).await.unwrap();

    let first = inbox.fetch(10, LONG).await.unwrap();
    assert_eq!(first[0].delivered, 1);
    first[0].nak(Duration::ZERO).await.unwrap();
    let second = inbox.fetch(10, LONG).await.unwrap();
    assert_eq!((second[0].seq, second[0].delivered), (first[0].seq, 2));

    second[0].nak(Duration::from_secs(2)).await.unwrap();
    assert!(
        inbox.fetch(10, Duration::ZERO).await.unwrap().is_empty(),
        "held back for the delay"
    );
    let third = inbox.fetch(10, LONG).await.unwrap();
    assert_eq!(third[0].delivered, 3);
    third[0].ack().await.unwrap();
}

async fn in_progress_holds_a_note_past_ack_wait(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let opts = InboxOptions {
        ack_wait: Duration::from_secs(1),
        ..InboxOptions::default()
    };
    let mut a = bus.inbox_with(&seat("w5"), opts).await.unwrap();
    let mut b = bus.inbox_with(&seat("w5"), opts).await.unwrap();

    bus.send(&note("claude", "w5", "long turn")).await.unwrap();
    let held = a.fetch(1, LONG).await.unwrap();
    // A control delivery comes due while the first is extended.
    let control = bus.send(&note("claude", "w5", "control")).await.unwrap();
    let pending = b.fetch(1, LONG).await.unwrap();
    assert_eq!(pending[0].seq, control.seq);
    for _ in 0..3 {
        redelivery_after(&bus, Duration::from_millis(250)).await;
        held[0].in_progress().await.unwrap();
    }
    let again = b.fetch(1, LONG).await.unwrap();
    assert_eq!((again[0].seq, again[0].delivered), (control.seq, 2));
    again[0].ack().await.unwrap();
    held[0].ack().await.unwrap();

    // Without in_progress, the waiting fetch receives the redelivery when ack_wait expires.
    bus.send(&note("claude", "w5", "abandoned turn"))
        .await
        .unwrap();
    let dropped = a.fetch(1, LONG).await.unwrap();
    let again = b.fetch(1, LONG).await.unwrap();
    assert_eq!((again[0].seq, again[0].delivered), (dropped[0].seq, 2));
    again[0].ack().await.unwrap();
}

async fn malformed_messages_are_terminated(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let opts = InboxOptions {
        ack_wait: Duration::from_secs(1),
        ..InboxOptions::default()
    };
    let mut inbox = bus.inbox_with(&seat("claude"), opts).await.unwrap();
    let js = hub.raw().await;
    js.publish("hgl.notes.claude", "not json".into())
        .await
        .unwrap()
        .await
        .unwrap();
    // A well-formed note on the wrong subject is rejected too.
    let stray = serde_json::to_vec(&note("w1", "w2", "stray")).unwrap();
    js.publish("hgl.notes.claude", stray.into())
        .await
        .unwrap()
        .await
        .unwrap();
    let good = bus.send(&note("w1", "claude", "good")).await.unwrap();

    let got = inbox.fetch(10, LONG).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].seq, good.seq);
    got[0].ack().await.unwrap();
    // The confirmed ack floor proves the malformed deliveries were settled.
    let info = js
        .get_stream("HGL_NOTES")
        .await
        .unwrap()
        .consumer_info("inbox-claude")
        .await
        .unwrap();
    assert_eq!((info.num_pending, info.num_ack_pending), (0, 0));
}

async fn oversized_notes_are_refused_and_terminated(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let big = note("w1", "claude", &"x".repeat(hgl_ai_bus::MAX_NOTE_BYTES));
    let err = bus.send(&big).await.unwrap_err().to_string();
    assert!(err.contains("limit"), "{err}");
    assert!(
        bus.state_put("prs", &"x".repeat(hgl_ai_bus::MAX_VALUE_BYTES + 1))
            .await
            .is_err()
    );

    let info = hub
        .raw()
        .await
        .get_stream("HGL_NOTES")
        .await
        .unwrap()
        .cached_info()
        .config
        .clone();
    assert!(
        info.max_message_size > hgl_ai_bus::MAX_NOTE_BYTES as i32,
        "the hub bounds messages too"
    );
}

/// `peek` reads what the inbox has not acknowledged without a delivery, so any number of
/// peeks leave the note to the inbox (hgl-ai#5); naks never drop a note (max_deliver is
/// unlimited; the bridge dead-letters, PROTO-8).
async fn peeks_spend_no_delivery_and_naks_never_drop(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let claude = seat("claude");
    let mut inbox = bus.inbox(&claude).await.unwrap();
    let first = bus.send(&note("w1", "claude", "one")).await.unwrap();
    bus.send(&note("w1", "w2", "not for claude")).await.unwrap();
    let all = bus
        .send(&Note::new(seat("w1"), Seat::broadcast(), Kind::Note, "all"))
        .await
        .unwrap();
    for _ in 0..8 {
        let p = bus.peek(&claude, 10, SHORT).await.unwrap();
        let seqs: Vec<u64> = p.iter().map(|n| n.seq).collect();
        assert_eq!(seqs, [first.seq, all.seq]);
        assert_eq!(p[0].note.body.trim(), "one");
    }
    let got = inbox.fetch(10, LONG).await.unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].delivered, 1, "peeks spent no delivery");
    got[0].ack().await.unwrap();
    // After the floor: only the unacknowledged one; `max` and an empty wait.
    let p = bus.peek(&claude, 10, SHORT).await.unwrap();
    assert_eq!(p.iter().map(|n| n.seq).collect::<Vec<_>>(), [all.seq]);
    assert_eq!(bus.peek(&claude, 0, SHORT).await.unwrap(), []);
    got[1].ack().await.unwrap();
    assert!(bus.peek(&claude, 10, SHORT).await.unwrap().is_empty());
    // A whole subject's history from a sequence, with a cap.
    let r = bus
        .read_notes(&[seat("w2")], 1, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].note.body.trim(), "not for claude");

    // Twenty naks, and the note is still there. An inbox made with the old limit of 5 is
    // brought to unlimited when it is opened.
    let n = bus.send(&note("claude", "w4", "retry me")).await.unwrap();
    let old = InboxOptions {
        max_deliver: 5,
        ..InboxOptions::default()
    };
    drop(bus.inbox_with(&seat("w4"), old).await.unwrap());
    let mut w4 = bus.inbox(&seat("w4")).await.unwrap();
    let info = hub
        .raw()
        .await
        .get_stream("HGL_NOTES")
        .await
        .unwrap()
        .consumer_info("inbox-w4")
        .await
        .unwrap();
    assert_eq!(info.config.max_deliver, -1);
    for i in 1..=20u64 {
        let d = w4.fetch(1, LONG).await.unwrap();
        assert_eq!((d[0].seq, d[0].delivered), (n.seq, i));
        d[0].nak(Duration::ZERO).await.unwrap();
    }
    let d = w4.fetch(1, LONG).await.unwrap();
    assert_eq!(d[0].delivered, 21);
    d[0].ack().await.unwrap();
}

/// A whole-history read goes on past a message it cannot read: each page names the last
/// sequence read, a skipped one included.
async fn pages_go_on_past_a_malformed_message(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let js = hub.raw().await;
    let bad = js
        .publish("hgl.notes.claude", "not json".into())
        .await
        .unwrap()
        .await
        .unwrap();
    let good = bus.send(&note("w1", "claude", "good")).await.unwrap();
    let c = [seat("claude")];
    let (notes, last) = bus.read_page(&c, 1, 1).await.unwrap();
    assert!(notes.is_empty());
    assert_eq!(last, Some(bad.sequence));
    let (notes, last) = bus.read_page(&c, bad.sequence + 1, 1).await.unwrap();
    assert_eq!((notes.len(), last), (1, Some(good.seq)));
    let (notes, last) = bus.read_page(&c, good.seq + 1, 10).await.unwrap();
    assert_eq!((notes.len(), last), (0, None));
}

/// hgl-ai#1530: a durable's pending-ack cap is set in place. Its pending delivery and ack
/// floor survive the update, an open without a cap keeps it, the cap holds back a fresh
/// note, and a returned note still comes back at the cap.
async fn a_pending_ack_cap_is_set_in_place_and_redelivers_at_it(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let w = seat("w5");
    let mut inbox = bus.inbox(&w).await.unwrap();
    for body in ["one", "two", "three"] {
        bus.send(&note("claude", "w5", body)).await.unwrap();
    }
    let first = inbox.fetch(1, LONG).await.unwrap();
    first[0].ack().await.unwrap();
    let held = inbox.fetch(1, LONG).await.unwrap();
    assert_eq!(held[0].note.body.trim(), "two");
    let stream = hub
        .raw()
        .await
        .get_stream(hgl_ai_proto::STREAM_NOTES)
        .await
        .unwrap();
    let before = stream.consumer_info(w.consumer()).await.unwrap();
    assert_eq!(before.config.max_ack_pending, -1);

    let capped = InboxOptions {
        max_ack_pending: Some(1),
        ..InboxOptions::default()
    };
    let mut inbox = bus.inbox_with(&w, capped).await.unwrap();
    let after = stream.consumer_info(w.consumer()).await.unwrap();
    assert_eq!(after.config.max_ack_pending, 1);
    assert_eq!(
        after.ack_floor.stream_sequence,
        before.ack_floor.stream_sequence
    );
    assert_eq!(after.num_ack_pending, 1, "the pending delivery survives");
    let _plain = bus.inbox(&w).await.unwrap();
    let kept = stream.consumer_info(w.consumer()).await.unwrap();
    assert_eq!(
        kept.config.max_ack_pending, 1,
        "an open without a cap keeps it"
    );

    assert!(
        inbox.fetch(1, SHORT).await.unwrap().is_empty(),
        "no fresh note at the cap"
    );
    held[0].nak(Duration::ZERO).await.unwrap();
    let again = inbox.fetch(1, LONG).await.unwrap();
    assert_eq!((again[0].seq, again[0].delivered), (held[0].seq, 2));
    again[0].ack().await.unwrap();
    let three = inbox.fetch(1, LONG).await.unwrap();
    assert_eq!(three[0].note.body.trim(), "three");
    three[0].ack().await.unwrap();
}

live_cases! { shared_token: Token, single_account: Users, role_accounts: Accounts; {
    a_pending_ack_cap_is_set_in_place_and_redelivers_at_it,
    send_fetch_ack,
    fetch_returns_at_the_first_note_and_respects_max,
    duplicate_send_is_reported,
    same_body_to_other_recipients_or_tasks_is_not_a_duplicate,
    broadcasts_reach_only_inboxes_created_before_publish,
    unread_broadcast_survives_hub_restart,
    nak_redelivers_with_the_count_incremented,
    in_progress_holds_a_note_past_ack_wait,
    malformed_messages_are_terminated,
    oversized_notes_are_refused_and_terminated,
    peeks_spend_no_delivery_and_naks_never_drop,
    pages_go_on_past_a_malformed_message,
} }

/// HGL_NOTES with room for one consumer, as a hub whose readers hold every slot but one.
async fn one_consumer_slot(hub: &Hub) -> jetstream::stream::Stream {
    let js = hub.raw().await;
    let mut config = js
        .get_stream("HGL_NOTES")
        .await
        .unwrap()
        .cached_info()
        .config
        .clone();
    // The server refuses to change `max_consumers` in place.
    js.delete_stream("HGL_NOTES").await.unwrap();
    config.max_consumers = 1;
    js.create_stream(config).await.unwrap()
}

#[tokio::test]
async fn a_read_at_the_consumer_limit_waits_for_a_slot() {
    let Some(hub) = Hub::start(Layout::Accounts) else {
        return;
    };
    let bus = hub.ready().await;
    let stream = one_consumer_slot(&hub).await;
    bus.send(&note("w1", "w2", "review this")).await.unwrap();

    let other = jetstream::consumer::pull::Config {
        inactive_threshold: Duration::from_secs(2),
        ..Default::default()
    };
    stream.create_consumer(other.clone()).await.unwrap();
    let refused = stream.create_consumer(other).await.unwrap_err();
    assert!(refused.to_string().contains("10026"), "{refused}");

    let notes = bus
        .read_notes(&[seat("w2")], 1, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
}

#[tokio::test]
async fn a_reader_waiting_longer_than_its_idle_limit_still_reads() {
    let Some(hub) = Hub::start(Layout::Accounts) else {
        return;
    };
    let bus = hub.ready().await;
    let seats = [seat("w2")];
    let read = bus.read_notes(&seats, 1, 10, Duration::from_secs(20));
    let send = async {
        // Past the 5 s an unused reader lives.
        redelivery_after(&bus, Duration::from_secs(6)).await;
        bus.send(&note("w1", "w2", "late")).await.unwrap();
    };
    let (notes, ()) = tokio::join!(read, send);
    assert_eq!(notes.unwrap().len(), 1);
}
