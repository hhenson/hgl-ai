//! Live tests of `HGL_EVENTS` (hgl-ai#1006, E1): the stream, the envelope, the
//! message-id dedup and restart persistence. The publish rows per kind and the
//! responders' durables come with the producers (E2) and later slices.

use super::*;
use hgl_ai_proto::{EVENTS_PREFIX, Event, EventKind, STREAM_EVENTS};

fn event(id: &str, kind: EventKind) -> Event {
    Event {
        v: 1,
        id: id.to_string(),
        at: "20261205T041100Z".to_string(),
        by: "w5".to_string(),
        kind,
        repo: Some("hgl-ai".into()),
        commit: Some("f53393f1a64070639cdb34a8ad9ef0a752ce3101".into()),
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

// The read row is the seat's: `hgl-ai event tail` works with a seat credential on the
// role-account layout, where publish is refused (the publish rows come with E2).
live_cases! { seat_on_accounts: Accounts; {
    a_seat_reads_events_but_cannot_publish_them,
} }

async fn a_seat_reads_events_but_cannot_publish_them(layout: Layout) {
    let Some(hub) = Hub::start(layout) else {
        return;
    };
    let bus = hub.ready().await;
    let admin = hub.as_role(HubRole::Admin).await;
    admin
        .publish_hub_event(&event("w5-seat-read", EventKind::Ready))
        .await
        .unwrap();

    let got = bus.event_find("w5-seat-read").await.unwrap().unwrap();
    assert_eq!(got.id, "w5-seat-read");

    let err = bus
        .publish_hub_event(&event("w5-seat-write", EventKind::Ready))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("may not publish"), "{err}");
    assert_eq!(admin.event_find("w5-seat-write").await.unwrap(), None);
}

live_cases! { shared_token: Token, single_account: Users, role_accounts: Accounts; {
    provision_makes_the_events_stream,
    an_event_is_published_and_found,
    events_survive_a_hub_restart,
    a_republished_event_is_dropped,
    an_invalid_event_is_refused,
} }
