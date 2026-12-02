//! The controller inbox watchdog against deliveries held for the tick (hgl-ai#731).
//! Deliveries and acknowledgements run on live JetStream; the clock is scripted, so
//! the default thresholds apply: a 20-minute inbox limit before a 30-minute tick.

use std::collections::BTreeSet;

use super::*;
use chrono::{DateTime, Utc};
use hgl_ai_bus::{InboxCheck, InboxCheckResult, inbox_check_key, inbox_held_key};
use hgl_ai_owner::{self as owner};

use crate::tasks::inbox_watch::check_at;

const THRESHOLD: Duration = Duration::from_secs(20 * 60);

fn minutes(m: i64) -> chrono::Duration {
    chrono::Duration::minutes(m)
}

async fn owner_reports(bus: &Bus) -> Vec<owner::Status> {
    owner::statuses(bus, DateTime::UNIX_EPOCH, 10)
        .await
        .unwrap()
        .into_iter()
        .rev()
        .map(|(_, report)| report)
        .collect()
}

async fn last_check(bus: &Bus, controller: &Seat) -> InboxCheck {
    let entry = bus
        .state_get(&inbox_check_key(controller))
        .await
        .unwrap()
        .unwrap();
    let value: serde_json::Value = serde_json::from_str(&entry.value).unwrap();
    serde_json::from_value(value["check"].clone()).unwrap()
}

fn routine(to: &Seat) -> Note {
    Note::new(
        Seat::new("bridge-host").unwrap(),
        to.clone(),
        Kind::Note,
        "[bridge] bridge-host: work_root uses 2 GB, 100 GB free (min 20); 2 trees.",
    )
}

#[tokio::test]
async fn a_held_delivery_waits_for_its_tick_but_a_decision_behind_it_alerts() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let controller = &s.controller;
    let check = async |at: DateTime<Utc>| {
        check_at(&bus, controller, &s.coord_seat, THRESHOLD, &move || at)
            .await
            .unwrap();
    };
    let mut inbox = bus.inbox(controller).await.unwrap();

    // A healthy controller: an informational note held for the tick, and a decision
    // handled at once. Its next tick is 30 minutes away.
    let held = bus.send(&routine(controller)).await.unwrap().seq;
    let handled = bus
        .send(&Note::new(
            Seat::new("w1").unwrap(),
            controller.clone(),
            Kind::Blocked,
            "handled",
        ))
        .await
        .unwrap()
        .seq;
    let ds = inbox.fetch(10, Duration::ZERO).await.unwrap();
    assert_eq!(
        ds.iter().map(|d| d.seq).collect::<Vec<_>>(),
        [held, handled]
    );
    bus.inbox_held_put(controller, &BTreeSet::from([held]))
        .await
        .unwrap();
    ds[1].ack().await.unwrap();
    let t0 = ds[0].published_at;
    check(t0 + minutes(25)).await;
    assert_eq!(
        last_check(&bus, controller).await.result,
        InboxCheckResult::Clear,
        "a delivery held for its tick is not overdue past the inbox threshold"
    );
    assert!(owner_reports(&bus).await.is_empty());

    // A decision arrives behind the held note, and the controller does not take it.
    let decision = bus
        .send(&Note::new(
            Seat::new("w2").unwrap(),
            controller.clone(),
            Kind::Question,
            "a decision",
        ))
        .await
        .unwrap()
        .seq;
    let ds = inbox.fetch(10, Duration::ZERO).await.unwrap();
    assert_eq!(ds.iter().map(|d| d.seq).collect::<Vec<_>>(), [decision]);
    let t1 = ds[0].published_at;
    check(t1 + minutes(10)).await;
    assert_eq!(
        last_check(&bus, controller).await.result,
        InboxCheckResult::Clear
    );
    check(t1 + minutes(21)).await;
    assert!(matches!(
        last_check(&bus, controller).await.result,
        InboxCheckResult::Overdue(note) if note.seq == decision
    ));
    let reports = owner_reports(&bus).await;
    assert_eq!(reports.len(), 1);
    assert!(
        reports[0]
            .body
            .contains(&format!("unread note #{decision}")),
        "{}",
        reports[0].body
    );

    // The decision is handled; the held note still waits for its tick.
    ds[0].ack().await.unwrap();
    check(t1 + minutes(22)).await;
    assert_eq!(
        last_check(&bus, controller).await.result,
        InboxCheckResult::Clear
    );
    let reports = owner_reports(&bus).await;
    assert_eq!(reports.len(), 2);
    assert!(reports[1].body.starts_with("Controller inbox clear"));
}

#[tokio::test]
async fn a_stopped_controller_is_overdue_on_its_tick_and_the_tick_clears_the_hold() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let controller = &s.controller;
    let check = async |at: DateTime<Utc>| {
        check_at(&bus, controller, &s.coord_seat, THRESHOLD, &move || at)
            .await
            .unwrap();
    };
    let mut inbox = bus.inbox(controller).await.unwrap();
    let held = bus.send(&routine(controller)).await.unwrap().seq;
    let ds = inbox.fetch(10, Duration::ZERO).await.unwrap();
    assert_eq!(ds.len(), 1);
    bus.inbox_held_put(controller, &BTreeSet::from([held]))
        .await
        .unwrap();

    // The bridge stops: the held delivery is handed back, and the tick goes unread.
    ds[0].nak(Duration::ZERO).await.unwrap();
    drop(inbox);
    let before = Utc::now();
    let tick = bus
        .send(&Note::new(
            Seat::console(),
            controller.clone(),
            Kind::Tick,
            "tick",
        ))
        .await
        .unwrap()
        .seq;
    let after = Utc::now();
    check(before + minutes(5)).await;
    assert_eq!(
        last_check(&bus, controller).await.result,
        InboxCheckResult::Clear
    );
    check(after + minutes(21)).await;
    assert!(matches!(
        last_check(&bus, controller).await.result,
        InboxCheckResult::Overdue(note) if note.seq == tick
    ));
    assert_eq!(owner_reports(&bus).await.len(), 1);

    // A restarted bridge takes the tick: it drops the hold from its record, then acks
    // the held delivery and the tick.
    let mut inbox = bus.inbox(controller).await.unwrap();
    let mut ds = inbox.fetch(10, Duration::ZERO).await.unwrap();
    ds.sort_by_key(|d| d.seq);
    assert_eq!(ds.iter().map(|d| d.seq).collect::<Vec<_>>(), [held, tick]);
    bus.inbox_held_put(controller, &BTreeSet::new())
        .await
        .unwrap();
    for d in &ds {
        d.ack().await.unwrap();
    }
    assert!(
        bus.state_get(&inbox_held_key(controller))
            .await
            .unwrap()
            .is_none(),
        "an empty hold deletes its record"
    );
    assert_eq!(
        bus.oldest_waiting_note(controller, &BTreeSet::new())
            .await
            .unwrap(),
        None
    );
    check(after + minutes(22)).await;
    assert_eq!(
        last_check(&bus, controller).await.result,
        InboxCheckResult::Clear
    );
    let reports = owner_reports(&bus).await;
    assert_eq!(reports.len(), 2);
    assert!(reports[1].body.starts_with("Controller inbox clear"));
}
