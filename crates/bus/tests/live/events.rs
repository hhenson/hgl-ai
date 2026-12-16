//! Live tests of `HGL_EVENTS` (hgl-ai#1006, E1): the stream, the envelope, the
//! message-id dedup, the publish rows, the responders' durables and restart
//! persistence.

use super::*;
use hgl_ai_proto::timer::SCHEDULE_RELEASE_BACK;
use hgl_ai_proto::{EVENTS_PREFIX, Event, EventKind, STREAM_EVENTS, TickEvent};

fn event(id: &str, kind: EventKind) -> Event {
    let ending = match kind {
        EventKind::Failed => Some(hgl_ai_proto::EventEnding::Crashed {
            exit: Some(2),
            why: None,
        }),
        EventKind::AllowanceSpent => Some(hgl_ai_proto::EventEnding::AllowanceSpent),
        _ => None,
    };
    Event {
        v: 1,
        id: id.to_string(),
        at: "20261205T041100Z".to_string(),
        by: if kind == EventKind::Tick {
            "scheduler".to_string()
        } else {
            "w5".to_string()
        },
        kind,
        repo: (kind != EventKind::Tick).then(|| "hgl-ai".into()),
        commit: (kind != EventKind::Tick)
            .then(|| "f53393f1a64070639cdb34a8ad9ef0a752ce3101".into()),
        pr: None,
        merge: None,
        forge: None,
        task: None,
        note: None,
        turn: None,
        ending,
        progress: None,
        retry: None,
        usage: None,
        refusal: None,
        tick: (kind == EventKind::Tick).then(|| TickEvent {
            schedule: "watch".into(),
            seq: 1,
            due: "20261205T041000Z".into(),
            not_after: "20261205T041500Z".into(),
            manual: false,
        }),
    }
}

/// The hub-start provisioning makes `HGL_EVENTS`: file-backed, one subject per kind,
/// the note retention and dedup windows.
async fn provision_makes_the_events_stream(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let stream = hub.raw().await.get_stream(STREAM_EVENTS).await.unwrap();
    let config = &stream.cached_info().config;
    assert_eq!(config.subjects, vec![format!("{EVENTS_PREFIX}.>")]);
    assert_eq!(config.storage, jetstream::stream::StorageType::File);
    assert_eq!(config.retention, jetstream::stream::RetentionPolicy::Limits);
    assert_eq!(config.max_age, hgl_ai_proto::EVENTS_MAX_AGE);
    assert_eq!(
        config.duplicate_window,
        hgl_ai_proto::EVENTS_DUPLICATE_WINDOW
    );
}

/// An event published by the admin is found by id and read back on its kind's subject.
async fn an_event_is_published_and_found(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let admin = hub.as_role(HubRole::Admin).await;
    let want = event("w5-1", EventKind::Ready);
    admin.publish_hub_event(&want).await.unwrap();

    let got = admin.event_find("w5-1").await.unwrap().unwrap();
    assert_eq!(got, want);
    assert_eq!(admin.event_find("w5-2").await.unwrap(), None);

    let rows = bus
        .history(
            STREAM_EVENTS,
            &EventKind::Ready.subject(),
            chrono::DateTime::UNIX_EPOCH,
            10,
        )
        .await
        .unwrap();
    let events: Vec<Event> = rows
        .into_iter()
        .map(|m| serde_json::from_slice(&m.payload).unwrap())
        .collect();
    assert_eq!(events, [want]);
    // One subject per kind: another kind's subject holds nothing.
    let rows = bus
        .history(
            STREAM_EVENTS,
            &EventKind::Run.subject(),
            chrono::DateTime::UNIX_EPOCH,
            10,
        )
        .await
        .unwrap();
    assert!(rows.is_empty());
}

/// A hub restart keeps the events already in the stream (file storage).
async fn events_survive_a_hub_restart(layout: Layout) {
    let Some(mut hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let admin = hub.as_role(HubRole::Admin).await;
    admin
        .publish_hub_event(&event("w5-restart", EventKind::Failed))
        .await
        .unwrap();
    drop(admin);
    drop(bus);

    hub.restart();
    let bus = hub.bus().await;
    let got = bus.event_find("w5-restart").await.unwrap().unwrap();
    assert_eq!(got.kind, EventKind::Failed);
}

/// The event id is the message id: a republication within the dedup window is dropped.
async fn a_republished_event_is_dropped(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let admin = hub.as_role(HubRole::Admin).await;
    let first = admin
        .publish_hub_event(&event("w5-once", EventKind::Ready))
        .await
        .unwrap();
    assert!(!first.duplicate);
    let second = admin
        .publish_hub_event(&event("w5-once", EventKind::Ready))
        .await
        .unwrap();
    assert!(second.duplicate);

    let rows = admin
        .history(
            STREAM_EVENTS,
            &format!("{EVENTS_PREFIX}.>"),
            chrono::DateTime::UNIX_EPOCH,
            10,
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
}

/// A malformed envelope is refused before it reaches the hub.
async fn an_invalid_event_is_refused(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let admin = hub.as_role(HubRole::Admin).await;
    for (field, value) in [
        ("at", "20261205T041100".to_string()),
        ("by", "".to_string()),
        ("commit", "short".to_string()),
        ("repo", "no-such/repo..x".to_string()),
        ("id", "x".repeat(200)),
    ] {
        let mut e = event("w5-bad", EventKind::Ready);
        match field {
            "at" => e.at = value,
            "by" => e.by = value,
            "commit" => e.commit = Some(value),
            "repo" => e.repo = Some(value),
            "id" => e.id = value,
            _ => unreachable!(),
        }
        let err = admin.publish_hub_event(&e).await.unwrap_err();
        assert!(err.to_string().contains("invalid event"), "{field}: {err}");
    }
    // A code-scoped kind needs both the repository and the exact commit; a commit
    // never travels without its repository, whatever the kind.
    for (id, e) in [
        (
            "no-repo",
            Event {
                repo: None,
                ..event("w5-bad", EventKind::Ready)
            },
        ),
        (
            "no-commit",
            Event {
                commit: None,
                ..event("w5-bad", EventKind::Ready)
            },
        ),
        (
            "commit-without-repo",
            Event {
                repo: None,
                ..event("w5-bad", EventKind::Run)
            },
        ),
    ] {
        let err = admin.publish_hub_event(&e).await.unwrap_err();
        assert!(err.to_string().contains("invalid event"), "{id}: {err}");
    }
    // An unscoped kind stays valid without either.
    admin
        .publish_hub_event(&Event {
            repo: None,
            commit: None,
            ..event("w5-tick", EventKind::Tick)
        })
        .await
        .unwrap();
}

// The access table's rows bind on the role-account layout (hgl-ai#1006): each role
// publishes only its kinds, and is refused for every other kind and for the kinds no
// role may publish yet.
live_cases! { rows_on_accounts: Accounts; {
    a_seat_reads_events_and_publishes_only_its_kinds,
    each_role_publishes_only_its_kinds,
} }

async fn a_seat_reads_events_and_publishes_only_its_kinds(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let admin = hub.as_role(HubRole::Admin).await;
    // The seat publishes its kinds, and reads the stream by sequence.
    let want = event("w5-seat-ready", EventKind::Ready);
    bus.publish_hub_event(&want).await.unwrap();
    assert_eq!(bus.event_find("w5-seat-ready").await.unwrap(), Some(want));
    // The builder's, the console's, the lander's and the coordinator's kinds, and the
    // kinds no role may publish yet, are refused.
    for (id, kind) in [
        ("w5-no-verdict", EventKind::Verdict),
        ("w5-no-owner", EventKind::DecisionOwner),
        ("w5-no-gate", EventKind::Gate),
        ("w5-no-stall", EventKind::Stall),
        ("w5-no-merged", EventKind::Merged),
        ("w5-no-tick", EventKind::Tick),
    ] {
        let err = bus.publish_hub_event(&event(id, kind)).await.unwrap_err();
        assert!(err.to_string().contains("may not publish"), "{kind}: {err}");
        assert_eq!(admin.event_find(id).await.unwrap(), None, "{id}");
    }
}

async fn each_role_publishes_only_its_kinds(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let admin = hub.as_role(HubRole::Admin).await;

    let builder = hub.as_role(HubRole::Builder).await;
    builder
        .publish_hub_event(&event("b1", EventKind::Verdict))
        .await
        .unwrap();
    builder
        .publish_hub_event(&event("b2", EventKind::NotRun))
        .await
        .unwrap();
    let err = builder
        .publish_hub_event(&event("b3", EventKind::Ready))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("may not publish"), "{err}");
    builder
        .publish_hub_event(&event("b4", EventKind::Question))
        .await
        .unwrap();
    let mut builder_usage = Event::for_usage(&usage("builder", "20261205T041100Z"));
    builder_usage.id = "b5".into();
    builder.publish_hub_event(&builder_usage).await.unwrap();

    let console = hub.as_role(HubRole::Console).await;
    console
        .publish_hub_event(&event("c1", EventKind::DecisionOwner))
        .await
        .unwrap();
    let err = console
        .publish_hub_event(&event("c2", EventKind::Verdict))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("may not publish"), "{err}");

    let lander = hub.as_role(HubRole::Lander).await;
    lander
        .publish_hub_event(&event("l1", EventKind::Gate))
        .await
        .unwrap();
    lander
        .publish_hub_event(&event("l3", EventKind::Merged))
        .await
        .unwrap();
    let err = lander
        .publish_hub_event(&event("l2", EventKind::Verdict))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("may not publish"), "{err}");

    let coord = hub.as_role(HubRole::Coord).await;
    coord
        .publish_hub_event(&event("k1", EventKind::Stall))
        .await
        .unwrap();
    coord
        .publish_hub_event(&event("k2", EventKind::DecisionRouting))
        .await
        .unwrap();
    let err = coord
        .publish_hub_event(&event("k3", EventKind::Ready))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("may not publish"), "{err}");
    coord
        .publish_hub_event(&event("k4", EventKind::NotRun))
        .await
        .unwrap();
    coord
        .publish_hub_event(&event("k5", EventKind::Question))
        .await
        .unwrap();
    let mut coord_usage = Event::for_usage(&usage("coord", "20261205T041100Z"));
    coord_usage.id = "k6".into();
    coord.publish_hub_event(&coord_usage).await.unwrap();

    let scheduler = hub.as_role(HubRole::Scheduler).await;
    scheduler
        .publish_hub_event(&event("s1", EventKind::Tick))
        .await
        .unwrap();
    let err = scheduler
        .publish_hub_event(&event("s2", EventKind::Ready))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("may not publish"), "{err}");

    // Each published event reached the stream exactly once.
    for id in [
        "b1", "b2", "b4", "b5", "c1", "l1", "l3", "k1", "k2", "k4", "k5", "k6", "s1",
    ] {
        assert!(admin.event_find(id).await.unwrap().is_some(), "{id}");
    }
    for id in ["b3", "c2", "l2", "k3", "s2"] {
        assert_eq!(admin.event_find(id).await.unwrap(), None, "{id}");
    }
}

/// The provisioning makes each responder's durable: every event waits there while
/// the responder is away (hub.md §6).
async fn provision_makes_the_responders_durables(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let stream = hub.raw().await.get_stream(STREAM_EVENTS).await.unwrap();
    for responder in hgl_ai_proto::EVENT_RESPONDERS {
        let info = stream
            .consumer_info(&hgl_ai_proto::responder_consumer(responder))
            .await
            .unwrap_or_else(|e| panic!("{responder}: {e}"));
        assert_eq!(
            info.config.deliver_policy,
            jetstream::consumer::DeliverPolicy::All,
            "{responder}"
        );
        assert_eq!(
            info.config.ack_policy,
            jetstream::consumer::AckPolicy::Explicit,
            "{responder}"
        );
        let filter = if [
            hgl_ai_proto::host::DEPLOY_SCHEDULE,
            hgl_ai_proto::FORGE_BACKUP_SCHEDULE,
            hgl_ai_proto::timer::SCHEDULE_FORGE_DOCTOR,
            SCHEDULE_RELEASE_BACK,
            hgl_ai_proto::timer::SCHEDULE_FLEET_HEALTH,
            hgl_ai_proto::timer::SCHEDULE_NIGHTLY,
            hgl_ai_proto::timer::SCHEDULE_GATE_SPEED,
        ]
        .contains(&responder)
        {
            EventKind::Tick.subject()
        } else {
            format!("{EVENTS_PREFIX}.>")
        };
        assert_eq!(info.config.filter_subjects, vec![filter], "{responder}");
    }
}

async fn lander_can_ack_release_back_ticks_and_write_fenced_records(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let scheduler = hub.as_role(HubRole::Scheduler).await;
    let lander = hub.as_role(HubRole::Lander).await;
    let mut tick = event("release-back-1", EventKind::Tick);
    tick.tick.as_mut().unwrap().schedule = SCHEDULE_RELEASE_BACK.into();
    let sent = scheduler.publish_hub_event(&tick).await.unwrap();

    let mut feed = lander.events_feed(SCHEDULE_RELEASE_BACK).await.unwrap();
    let received = feed.next(Duration::from_secs(15)).await.unwrap().unwrap();
    assert_eq!(received.seq, sent.seq);
    assert_eq!(
        serde_json::from_slice::<Event>(&received.payload).unwrap(),
        tick
    );

    // The legacy release.* grant does not cover either of these fenced writes.
    let mut claim = lander
        .lock_acquire(&hgl_ai_bus::release_back_claim_key("alpha"), "lander")
        .await
        .unwrap();
    let fence = lander
        .release_back_epoch_advance(&mut claim, "alpha", "lander", 1, None, None)
        .await
        .unwrap();
    let key = "release-back.alpha";
    let revision = lander
        .release_back_build_fenced_put(&fence, key, b"{}", 0)
        .await
        .unwrap();
    assert_eq!(
        lander.build_get(key).await.unwrap().unwrap().revision,
        revision
    );
    claim.release().await.unwrap();
    received.ack().await.unwrap();

    let info = hub
        .raw()
        .await
        .get_stream(STREAM_EVENTS)
        .await
        .unwrap()
        .consumer_info(&hgl_ai_proto::responder_consumer(SCHEDULE_RELEASE_BACK))
        .await
        .unwrap();
    assert_eq!(info.num_ack_pending, 0);
    assert_eq!(info.ack_floor.stream_sequence, sent.seq);
}

/// An event published while its responder is away is delivered once when it returns;
/// a republication with the same id was already dropped at publish.
async fn an_event_waits_for_an_away_responder_and_is_delivered_once(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let admin = hub.as_role(HubRole::Admin).await;
    let coord = hub.as_role(HubRole::Coord).await;
    let first = admin
        .publish_hub_event(&event("w5-away", EventKind::Ready))
        .await
        .unwrap();
    assert!(!first.duplicate);
    // No responder read it yet: a redelivery (a republication) is dropped by id.
    let again = admin
        .publish_hub_event(&event("w5-away", EventKind::Ready))
        .await
        .unwrap();
    assert!(again.duplicate);

    let mut feed = coord.events_feed("coordinator").await.unwrap();
    let got = feed.next(SHORT).await.unwrap().unwrap();
    assert_eq!(got.seq, first.seq);
    got.ack().await.unwrap();
    assert!(
        feed.next(SHORT).await.unwrap().is_none(),
        "nothing but the one event"
    );
    // Delivered once, never redelivered.
    let info = hub
        .raw()
        .await
        .get_stream(STREAM_EVENTS)
        .await
        .unwrap()
        .consumer_info(&hgl_ai_proto::responder_consumer("coordinator"))
        .await
        .unwrap();
    assert_eq!((info.num_pending, info.num_redelivered), (0, 0));
}

/// An event published while its responder is away survives a hub restart and is
/// delivered once when the responder returns.
async fn an_away_event_survives_a_hub_restart(layout: Layout) {
    let Some(mut hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let admin = hub.as_role(HubRole::Admin).await;
    let sent = admin
        .publish_hub_event(&event("w5-away-restart", EventKind::Blocked))
        .await
        .unwrap();
    drop(admin);
    drop(bus);

    hub.restart();
    let coord = hub.as_role(HubRole::Coord).await;
    let mut feed = coord.events_feed("coordinator").await.unwrap();
    let got = feed.next(SHORT).await.unwrap().unwrap();
    assert_eq!(got.seq, sent.seq);
    got.ack().await.unwrap();
    assert!(feed.next(SHORT).await.unwrap().is_none());
}

/// A seat publishes how its run ended (hgl-ai#1023, R2): the `failed` event names the
/// task, the note, the ending and the progress, and a final event without an ending is
/// refused before it reaches the hub.
async fn a_failed_run_event_carries_its_task_note_and_progress(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let admin = hub.as_role(HubRole::Admin).await;
    let want = Event {
        id: "w5-failed-42".into(),
        kind: EventKind::Failed,
        task: Some(hgl_ai_proto::EventTask {
            repo: "hgl-ai".into(),
            issue: 1023,
        }),
        note: Some(hgl_ai_proto::EventNoteRef {
            seq: 42,
            kind: Kind::Assign,
            from: Seat::new("claude").unwrap(),
        }),
        ending: Some(hgl_ai_proto::EventEnding::Crashed {
            exit: Some(2),
            why: None,
        }),
        progress: Some("turn 3: two files edited, nothing pushed".into()),
        retry: Some(hgl_ai_proto::EventRetry {
            cause: "network".into(),
            attempt: 1,
            count: 2,
            wait_secs: 30,
        }),
        ..event("w5-failed-42", EventKind::Failed)
    };
    bus.publish_hub_event(&want).await.unwrap();
    assert_eq!(
        admin.event_find("w5-failed-42").await.unwrap(),
        Some(want.clone())
    );
    let rows = admin
        .history(
            STREAM_EVENTS,
            &EventKind::Failed.subject(),
            chrono::DateTime::UNIX_EPOCH,
            10,
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        serde_json::from_slice::<Event>(&rows[0].payload).unwrap(),
        want
    );
    // A failed run that does not say how it ended never reaches the hub.
    let mut bare = event("w5-failed-bare", EventKind::Failed);
    bare.ending = None;
    let err = bus.publish_hub_event(&bare).await.unwrap_err();
    assert!(err.to_string().contains("how the run ended"), "{err}");
    assert_eq!(admin.event_find("w5-failed-bare").await.unwrap(), None);
}

/// A reader pages events forward by sequence (`event_next`, hgl-ai#1023): the first
/// event of a subject after a sequence, in order, with no event skipped or re-read.
async fn an_event_is_read_forward_by_sequence(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    hub.ready().await;
    let admin = hub.as_role(HubRole::Admin).await;
    let subject = EventKind::Failed.subject();
    let mut seqs = Vec::new();
    for id in ["w5-page-1", "w5-page-2", "w5-page-3"] {
        seqs.push(
            admin
                .publish_hub_event(&event(id, EventKind::Failed))
                .await
                .unwrap()
                .seq,
        );
    }
    let mut from = 0;
    let mut read = Vec::new();
    while let Some(row) = admin.event_next(&subject, from).await.unwrap() {
        from = row.seq;
        read.push(row.seq);
        assert!(
            serde_json::from_slice::<Event>(&row.payload).is_ok(),
            "a read row is an event"
        );
    }
    assert_eq!(read, seqs, "oldest first, once each");
    assert!(
        admin.event_next(&subject, seqs[2]).await.unwrap().is_none(),
        "nothing after the last event"
    );
}

/// E2: a confirmed note or usage record has one matching event; an ordinary note has none,
/// a retry is deduplicated, and a refused event publish is counted without undoing the note.
async fn sidecars_match_notes_and_usage_and_fail_best_effort(layout: Layout) {
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _serial = SERIAL.lock().await;
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let controller = seat("controller");
    let mut ready = Note::new(seat("w5"), controller.clone(), Kind::Ready, "ready");
    ready.created_at = "20261205T041100Z".into();
    ready.repo = Some("hgl-ai".into());
    ready.issue = 365;
    ready.head = Some("f53393f1a64070639cdb34a8ad9ef0a752ce3101".into());
    bus.send(&ready).await.unwrap();
    let sidecar = Event::for_note(&ready).unwrap();
    bus.publish_hub_event_best_effort(&sidecar).await;
    bus.publish_hub_event_best_effort(&sidecar).await;
    bus.send(&Note::new(
        seat("w5"),
        controller.clone(),
        Kind::Note,
        "ordinary",
    ))
    .await
    .unwrap();

    let notes = bus
        .read_notes(&[controller], 1, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 2);
    let rows = bus
        .history(
            STREAM_EVENTS,
            &EventKind::Ready.subject(),
            chrono::DateTime::UNIX_EPOCH,
            10,
        )
        .await
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "one event beside one Ready, including its retry"
    );
    assert_eq!(
        serde_json::from_slice::<Event>(&rows[0].payload).unwrap(),
        sidecar
    );

    let record = usage("host-1", "20261205T041100Z");
    bus.usage_put(&record).await.unwrap();
    bus.usage_put(&record).await.unwrap();
    let refusal = hgl_ai_proto::QuotaRefusal {
        profile: None,
        runtime: record.runtime,
        account: record.account.clone(),
        host: record.host.clone(),
        seat: seat("w5"),
        family: Family::Gpt,
        model: "model".into(),
        at: "20261205T041200Z".into(),
    };
    bus.usage_quota_refusal(&refusal, "turn-a").await.unwrap();
    bus.usage_quota_refusal(&refusal, "turn-a").await.unwrap();
    for kind in [EventKind::Usage, EventKind::AllowanceSpent] {
        let rows = bus
            .history(
                STREAM_EVENTS,
                &kind.subject(),
                chrono::DateTime::UNIX_EPOCH,
                10,
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "{kind}");
        let event = serde_json::from_slice::<Event>(&rows[0].payload).unwrap();
        match kind {
            EventKind::Usage => assert_eq!(event.usage, Some(record.clone())),
            EventKind::AllowanceSpent => assert_eq!(event.refusal, Some(refusal.clone())),
            _ => unreachable!(),
        }
    }

    // hgl-ai#1587: a digit-leading seat's Ready and a digit-leading host's usage keep
    // their events.
    let mut ready = Note::new(seat("9w"), seat("controller"), Kind::Ready, "ready");
    ready.created_at = "20261205T041300Z".into();
    ready.repo = Some("hgl-ai".into());
    ready.issue = 1587;
    ready.head = Some("f53393f1a64070639cdb34a8ad9ef0a752ce3101".into());
    bus.send(&ready).await.unwrap();
    let digit_ready = Event::for_note(&ready).unwrap();
    bus.publish_hub_event(&digit_ready).await.unwrap();
    assert_eq!(
        bus.event_find(&digit_ready.id).await.unwrap(),
        Some(digit_ready)
    );
    let mut digit_host = usage("9host", "20261205T041300Z");
    digit_host.account = hgl_ai_proto::account_fingerprint("digit-host");
    bus.usage_put(&digit_host).await.unwrap();
    let id = Event::for_usage(&digit_host).id;
    let found = bus.event_find(&id).await.unwrap().expect("the usage event");
    assert_eq!(found.by, "9host");
    assert_eq!(found.usage, Some(digit_host));

    let mut invalid = sidecar.clone();
    invalid.by = "INVALID".into();
    let before = hgl_ai_bus::event_publish_failure_count();
    bus.publish_hub_event_best_effort(&invalid).await;
    assert_eq!(hgl_ai_bus::event_publish_failure_count(), before + 1);
    assert_eq!(bus.event_find(&sidecar.id).await.unwrap(), Some(sidecar));
}

live_cases! { shared_token: Token, single_account: Users, role_accounts: Accounts; {
    provision_makes_the_events_stream,
    provision_makes_the_responders_durables,
    an_event_is_published_and_found,
    events_survive_a_hub_restart,
    a_republished_event_is_dropped,
    an_invalid_event_is_refused,
    an_event_waits_for_an_away_responder_and_is_delivered_once,
    an_away_event_survives_a_hub_restart,
    a_failed_run_event_carries_its_task_note_and_progress,
    an_event_is_read_forward_by_sequence,
    sidecars_match_notes_and_usage_and_fail_best_effort,
} }

live_cases! { scoped_single_account: Users, scoped_role_accounts: Accounts; {
    lander_can_ack_release_back_ticks_and_write_fenced_records,
} }
