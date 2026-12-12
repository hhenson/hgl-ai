//! The controller inbox watchdog against deliveries held for the tick (hgl-ai#731).
//! Deliveries and acknowledgements run on live JetStream; the clock is scripted, so
//! the default thresholds apply: a 20-minute inbox limit before a 30-minute tick.

use super::*;
use chrono::{DateTime, Utc};
use hgl_ai_bus::{InboxCheck, InboxCheckResult, InboxHeld, inbox_check_key, inbox_held_key};
use hgl_ai_owner::{self as owner};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use crate::tasks::inbox_watch::check_at;

const THRESHOLD: Duration = Duration::from_secs(20 * 60);

/// The next `n` deliveries of `inbox`, in sequence order. Each pull waits for its
/// note: on a loaded hub a fresh publish can reach a new inbox after a no-wait pull.
async fn take(inbox: &mut hgl_ai_bus::Inbox, n: usize) -> Vec<hgl_ai_bus::Delivery> {
    let end = std::time::Instant::now() + Duration::from_secs(10);
    let mut ds = Vec::new();
    while ds.len() < n {
        assert!(
            std::time::Instant::now() < end,
            "only {} of {n} deliveries arrived",
            ds.len()
        );
        ds.extend(
            inbox
                .fetch(n - ds.len(), Duration::from_millis(500))
                .await
                .unwrap(),
        );
    }
    ds.sort_by_key(|d| d.seq);
    ds
}

/// A [`hgl_ai_bus::Deadline`] that a lookup passes (hgl-ai#1375): which lookups fit is the
/// test's to say, not the hub's latency under load.
struct Scripted(tokio::sync::watch::Sender<bool>);

impl Scripted {
    fn new() -> Self {
        Self(tokio::sync::watch::Sender::new(false))
    }

    fn pass(&self) {
        self.0.send_replace(true);
    }
}

impl hgl_ai_bus::Deadline for Scripted {
    fn passed(&self) -> bool {
        *self.0.borrow()
    }

    async fn cut<F: std::future::Future>(&self, read: F) -> Option<F::Output> {
        let mut passed = self.0.subscribe();
        tokio::select! {
            biased;
            read = read => Some(read),
            _ = passed.wait_for(|p| *p) => None,
        }
    }
}

/// A lookup that fits while `fit` lookups have not yet run; the next passes the deadline
/// and never answers, so only the deadline ends it. Counts every lookup started.
async fn lookup_past(deadline: &Scripted, started: &AtomicUsize, fit: usize) {
    if started.fetch_add(1, SeqCst) >= fit {
        deadline.pass();
        std::future::pending::<()>().await;
    }
}

/// A generous watchdog: a lookup the deadline failed to cut would hang the check.
const WATCHDOG: Duration = Duration::from_secs(60);

fn minutes(m: i64) -> chrono::Duration {
    chrono::Duration::minutes(m)
}

fn holding<const N: usize>(held: [u64; N]) -> InboxHeld {
    InboxHeld {
        held: held.into(),
        ..Default::default()
    }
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
    let ds = take(&mut inbox, 2).await;
    assert_eq!(
        ds.iter().map(|d| d.seq).collect::<Vec<_>>(),
        [held, handled]
    );
    bus.inbox_held_put(controller, &holding([held]))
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
    let ds = take(&mut inbox, 1).await;
    assert_eq!(ds.iter().map(|d| d.seq).collect::<Vec<_>>(), [decision]);
    // The bridge lists the delivered decision as owed.
    let owing = InboxHeld {
        held: [held].into(),
        owed: [decision].into(),
        ..Default::default()
    };
    bus.inbox_held_put(controller, &owing).await.unwrap();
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

    // The decision is handled: it leaves the record, then is acked. The held note
    // still waits for its tick.
    bus.inbox_held_put(controller, &holding([held]))
        .await
        .unwrap();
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
    let ds = take(&mut inbox, 1).await;
    assert_eq!(ds.len(), 1);
    bus.inbox_held_put(controller, &holding([held]))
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

    // A restarted bridge takes the tick: the record moves the hold to settling under
    // the tick's time, then the held delivery and the tick are acked.
    let mut inbox = bus.inbox(controller).await.unwrap();
    let ds = take(&mut inbox, 2).await;
    assert_eq!(ds.iter().map(|d| d.seq).collect::<Vec<_>>(), [held, tick]);
    let settling = InboxHeld {
        settling: [(held, ds[1].published_at)].into(),
        ..Default::default()
    };
    bus.inbox_held_put(controller, &settling).await.unwrap();
    for d in &ds {
        d.ack().await.unwrap();
    }
    bus.inbox_held_put(controller, &InboxHeld::default())
        .await
        .unwrap();
    assert!(
        bus.state_get(&inbox_held_key(controller))
            .await
            .unwrap()
            .is_none(),
        "an empty hold deletes its record"
    );
    assert_eq!(bus.oldest_waiting_note(controller).await.unwrap(), None);
    check(after + minutes(22)).await;
    assert_eq!(
        last_check(&bus, controller).await.result,
        InboxCheckResult::Clear
    );
    let reports = owner_reports(&bus).await;
    assert_eq!(reports.len(), 2);
    assert!(reports[1].body.starts_with("Controller inbox clear"));
}

fn decision(to: &Seat, body: &str) -> Note {
    Note::new(Seat::new("w2").unwrap(), to.clone(), Kind::Question, body)
}

/// r6 P1: every delivery acknowledged (floor == delivered), a stale held entry, and a
/// decision not yet delivered.
#[tokio::test]
async fn an_empty_delivered_interval_with_a_stale_hold_dates_the_queued_decision() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let controller = &s.controller;
    let mut inbox = bus.inbox(controller).await.unwrap();
    let done = bus.send(&routine(controller)).await.unwrap().seq;
    let ds = take(&mut inbox, 1).await;
    ds[0].ack().await.unwrap();
    bus.inbox_held_put(controller, &holding([done]))
        .await
        .unwrap();
    let queued = bus.send(&decision(controller, "queued")).await.unwrap().seq;
    let after = Utc::now();
    check_at(&bus, controller, &s.coord_seat, THRESHOLD, &move || {
        after + minutes(21)
    })
    .await
    .unwrap();
    assert!(matches!(
        last_check(&bus, controller).await.result,
        InboxCheckResult::Overdue(note) if note.seq == queued
    ));
}

/// r6 P2: a tick's batch settling under its tick is owed from the tick's time, and still
/// alerts if its ack never comes.
#[tokio::test]
async fn a_settling_batch_is_dated_from_its_tick() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let controller = &s.controller;
    let check = async |at: DateTime<Utc>| {
        check_at(&bus, controller, &s.coord_seat, THRESHOLD, &move || at)
            .await
            .unwrap();
        last_check(&bus, controller).await.result
    };
    let mut inbox = bus.inbox(controller).await.unwrap();
    let held = bus.send(&routine(controller)).await.unwrap().seq;
    let ds = take(&mut inbox, 1).await;
    let t0 = ds[0].published_at;
    // Its tick came 22 minutes after it; the batch is being acknowledged.
    let settling = InboxHeld {
        settling: [(held, t0 + minutes(22))].into(),
        ..Default::default()
    };
    bus.inbox_held_put(controller, &settling).await.unwrap();
    assert_eq!(check(t0 + minutes(25)).await, InboxCheckResult::Clear);
    assert!(matches!(
        check(t0 + minutes(43)).await,
        InboxCheckResult::Overdue(note) if note.seq == held
    ));
}

/// r6 P2: a listing cut short dates from the newest note, never from an older,
/// acknowledged one.
#[tokio::test]
async fn a_partial_listing_dates_from_the_newest_note() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let controller = &s.controller;
    let mut inbox = bus.inbox(controller).await.unwrap();
    let held = bus.send(&routine(controller)).await.unwrap().seq;
    for body in ["first", "second"] {
        bus.send(&decision(controller, body)).await.unwrap();
    }
    let fresh = bus.send(&decision(controller, "fresh")).await.unwrap().seq;
    let ds = take(&mut inbox, 4).await;
    assert_eq!(ds.len(), 4);
    for d in &ds[1..3] {
        d.ack().await.unwrap();
    }
    bus.inbox_held_put(controller, &holding([held]))
        .await
        .unwrap();
    for max_listed in [1, 2, hgl_ai_bus::MAX_LISTED] {
        let bound = bus
            .oldest_waiting_note_listing(controller, max_listed)
            .await
            .unwrap();
        let bound = bound.unwrap();
        assert_eq!(bound.seq, fresh, "listing {max_listed}");
        assert!(!bound.known, "acknowledged notes were listed");
    }
}

/// r6 6156137262: a decision the record lists as owed keeps its date however many later
/// notes are handled, including past the listing limit. Without that evidence the report
/// names no note.
#[tokio::test]
async fn owed_evidence_keeps_an_unread_decision_dated() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let controller = &s.controller;
    let mut inbox = bus.inbox(controller).await.unwrap();
    let held = bus.send(&routine(controller)).await.unwrap().seq;
    let unread = bus.send(&decision(controller, "unread")).await.unwrap().seq;
    let mut later = Vec::new();
    for i in 0..4 {
        later.push(
            bus.send(&decision(controller, &format!("later {i}")))
                .await
                .unwrap()
                .seq,
        );
    }
    let ds = take(&mut inbox, 6).await;
    assert_eq!(ds.len(), 6);
    for d in &ds[2..] {
        d.ack().await.unwrap();
    }
    let t1 = ds[1].published_at;
    bus.inbox_held_put(controller, &holding([held]))
        .await
        .unwrap();
    let bound = bus.oldest_waiting_note(controller).await.unwrap().unwrap();
    assert_eq!(bound.seq, later[3], "handled notes leave only a bound");
    assert!(!bound.known);
    check_at(&bus, controller, &s.coord_seat, THRESHOLD, &move || {
        t1 + minutes(21)
    })
    .await
    .unwrap();
    let reports = owner_reports(&bus).await;
    assert_eq!(reports.len(), 1);
    assert!(
        reports[0]
            .body
            .contains("A note has been unread since at least")
            && !reports[0].body.contains('#'),
        "a bound names no note: {}",
        reports[0].body
    );

    let rec = InboxHeld {
        held: [held].into(),
        owed: [unread].into(),
        ..Default::default()
    };
    bus.inbox_held_put(controller, &rec).await.unwrap();
    for max_listed in [1, 2, hgl_ai_bus::MAX_LISTED] {
        let note = bus
            .oldest_waiting_note_listing(controller, max_listed)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (note.seq, note.known),
            (unread, true),
            "listing {max_listed}"
        );
    }
    check_at(&bus, controller, &s.coord_seat, THRESHOLD, &move || {
        t1 + minutes(21)
    })
    .await
    .unwrap();
    assert!(matches!(
        last_check(&bus, controller).await.result,
        InboxCheckResult::Overdue(note) if note.seq == unread && note.known
    ));

    // A record listing more owed deliveries than are pending is out of date.
    let stale = InboxHeld {
        held: [held].into(),
        owed: [unread, later[0]].into(),
        ..Default::default()
    };
    bus.inbox_held_put(controller, &stale).await.unwrap();
    let note = bus.oldest_waiting_note(controller).await.unwrap().unwrap();
    assert!(!note.known, "{note:?}");
}

/// r6 6156137262: a listing cut short still dates a delivery adopted at a restart from
/// the restart, not from the newest publication.
#[tokio::test]
async fn a_partial_listing_keeps_restart_dates() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let controller = &s.controller;
    let mut inbox = bus.inbox(controller).await.unwrap();
    let adopted = bus.send(&routine(controller)).await.unwrap().seq;
    for i in 0..3 {
        bus.send(&decision(controller, &format!("handled {i}")))
            .await
            .unwrap();
    }
    let ds = take(&mut inbox, 4).await;
    assert_eq!(ds.len(), 4);
    for d in &ds[1..] {
        d.ack().await.unwrap();
    }
    let restart = ds[3].published_at + minutes(30);
    let rec = InboxHeld {
        settling: [(adopted, restart)].into(),
        ..Default::default()
    };
    bus.inbox_held_put(controller, &rec).await.unwrap();
    for max_listed in [1, hgl_ai_bus::MAX_LISTED] {
        let note = bus
            .oldest_waiting_note_listing(controller, max_listed)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(note.published_at, restart, "listing {max_listed}");
        assert!(!note.known);
    }
}

/// r6 6156137262: the record must be unchanged across the consumer read. If it keeps
/// changing, the check fails instead of subtracting a hold that was settled meanwhile.
#[tokio::test]
async fn a_record_that_keeps_changing_fails_the_check() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let controller = &s.controller;
    let mut inbox = bus.inbox(controller).await.unwrap();
    let pending = bus
        .send(&decision(controller, "pending"))
        .await
        .unwrap()
        .seq;
    let held = bus.send(&routine(controller)).await.unwrap().seq;
    let ds = take(&mut inbox, 2).await;
    assert_eq!(ds.len(), 2);
    bus.inbox_held_put(controller, &holding([held]))
        .await
        .unwrap();
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let writer = Bus::connect_url(&h.url, None).await.unwrap();
    let between = async || {
        let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let rec = InboxHeld {
            settling: [(held, Utc::now())].into(),
            owed: [pending].into(),
            ..Default::default()
        };
        // The record flips around every consumer read. On the last, the hold settles
        // and is acked, as a tick would.
        if n == 5 {
            writer.inbox_held_put(controller, &rec).await.unwrap();
            ds[1].ack().await.unwrap();
        } else if n.is_multiple_of(2) {
            writer.inbox_held_put(controller, &rec).await.unwrap();
        } else {
            writer
                .inbox_held_put(controller, &holding([held]))
                .await
                .unwrap();
        }
    };
    assert!(
        bus.oldest_waiting_note_between(
            controller,
            hgl_ai_bus::MAX_LISTED,
            hgl_ai_bus::CHECK_BUDGET,
            between,
            async || {}
        )
        .await
        .is_err()
    );
    let before = Utc::now();
    check_at(&bus, controller, &s.coord_seat, THRESHOLD, &move || {
        before + minutes(21)
    })
    .await
    .unwrap();
    // With the record steady, the pending decision is found.
    assert!(matches!(
        last_check(&bus, controller).await.result,
        InboxCheckResult::Overdue(note) if note.seq == pending
    ));
}

/// r6 6156880875: a hold written before the consumer read and deleted after it leaves an
/// absent key either side. The deletion's revision differs, so the snapshot is retried
/// and the handled hold is not named as unread.
#[tokio::test]
async fn a_hold_deleted_during_the_read_is_not_taken_for_an_absent_record() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let controller = &s.controller;
    let mut inbox = bus.inbox(controller).await.unwrap();
    let held = bus.send(&routine(controller)).await.unwrap().seq;
    let ds = take(&mut inbox, 1).await;
    assert_eq!(ds.len(), 1);
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let writer = Bus::connect_url(&h.url, None).await.unwrap();
    let between = async || match calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
        // Before the first consumer read: the bridge holds the delivery.
        0 => writer
            .inbox_held_put(controller, &holding([held]))
            .await
            .unwrap(),
        // After it: the tick settles it, acks it and empties the record.
        1 => {
            let settling = InboxHeld {
                settling: [(held, Utc::now())].into(),
                ..Default::default()
            };
            writer.inbox_held_put(controller, &settling).await.unwrap();
            ds[0].ack().await.unwrap();
            writer
                .inbox_held_put(controller, &InboxHeld::default())
                .await
                .unwrap();
        }
        _ => {}
    };
    let note = bus
        .oldest_waiting_note_between(
            controller,
            hgl_ai_bus::MAX_LISTED,
            hgl_ai_bus::CHECK_BUDGET,
            between,
            async || {},
        )
        .await
        .unwrap();
    assert_eq!(note, None, "the handled hold is not unread");
    assert!(
        calls.load(std::sync::atomic::Ordering::SeqCst) > 2,
        "retried"
    );
}

/// r6 6156880875: a delivery a restarted bridge adopted from a hold, then owes, is owed
/// from the restart: time held for the tick does not count.
#[tokio::test]
async fn owed_evidence_keeps_the_restart_date() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let controller = &s.controller;
    let mut inbox = bus.inbox(controller).await.unwrap();
    let adopted = bus.send(&routine(controller)).await.unwrap().seq;
    let ds = take(&mut inbox, 1).await;
    let t0 = ds[0].published_at;
    let restart = t0 + minutes(30);
    let rec = InboxHeld {
        settling: [(adopted, restart)].into(),
        owed: [adopted].into(),
        ..Default::default()
    };
    bus.inbox_held_put(controller, &rec).await.unwrap();
    let note = bus.oldest_waiting_note(controller).await.unwrap().unwrap();
    assert_eq!((note.seq, note.published_at), (adopted, restart));
    assert!(!note.known, "dated from the restart, not its queue time");
    let check = async |at: DateTime<Utc>| {
        check_at(&bus, controller, &s.coord_seat, THRESHOLD, &move || at)
            .await
            .unwrap();
        last_check(&bus, controller).await.result
    };
    assert_eq!(check(restart + minutes(5)).await, InboxCheckResult::Clear);
    assert!(matches!(
        check(restart + minutes(21)).await,
        InboxCheckResult::Overdue(n) if n.seq == adopted
    ));
}

/// r6 6156880875: owed evidence is read before the listing, so a listing that runs out
/// of time still returns the known overdue decision. The deadline is scripted: on the
/// wall clock, a loaded hub's snapshot reads could spend the budget first (hgl-ai#1375).
#[tokio::test]
async fn owed_evidence_survives_a_listing_out_of_time() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let controller = &s.controller;
    let mut inbox = bus.inbox(controller).await.unwrap();
    let unread = bus.send(&decision(controller, "unread")).await.unwrap().seq;
    for i in 0..3 {
        bus.send(&decision(controller, &format!("handled {i}")))
            .await
            .unwrap();
    }
    let ds = take(&mut inbox, 4).await;
    for d in &ds[1..] {
        d.ack().await.unwrap();
    }
    let rec = InboxHeld {
        owed: [unread].into(),
        ..Default::default()
    };
    bus.inbox_held_put(controller, &rec).await.unwrap();
    // One lookup fits; the listing's first runs out of time.
    let deadline = Scripted::new();
    let started = AtomicUsize::new(0);
    let read = bus.oldest_waiting_note_until(
        controller,
        hgl_ai_bus::MAX_LISTED,
        &deadline,
        async || {},
        async || lookup_past(&deadline, &started, 1).await,
    );
    let note = tokio::time::timeout(WATCHDOG, read)
        .await
        .expect("a lookup outlived the deadline")
        .unwrap()
        .unwrap();
    assert_eq!((note.seq, note.known), (unread, true));
    assert_eq!(
        started.load(SeqCst),
        2,
        "the evidence, then the listing's first"
    );
}

/// r6 6158102452: the whole check, owed evidence included, keeps to its budget, and the
/// evidence already found stands when the budget runs out. 65 owed decisions, each
/// lookup slowed to 250 ms.
#[tokio::test]
async fn a_slow_hub_still_reports_found_evidence_within_the_budget() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let controller = &s.controller;
    let mut inbox = bus.inbox(controller).await.unwrap();
    let mut owed = std::collections::BTreeSet::new();
    for i in 0..65 {
        owed.insert(
            bus.send(&decision(controller, &format!("decision {i}")))
                .await
                .unwrap()
                .seq,
        );
    }
    let ds = take(&mut inbox, 65).await;
    assert_eq!(ds.len(), 65);
    let first = *owed.first().unwrap();
    let rec = InboxHeld {
        owed,
        ..Default::default()
    };
    bus.inbox_held_put(controller, &rec).await.unwrap();
    let started = std::time::Instant::now();
    let note = bus
        .oldest_waiting_note_between(
            controller,
            hgl_ai_bus::MAX_LISTED,
            Duration::from_secs(2),
            async || {},
            async || tokio::time::sleep(Duration::from_millis(250)).await,
        )
        .await
        .unwrap()
        .unwrap();
    let took = started.elapsed();
    assert_eq!((note.seq, note.known), (first, true));
    // The budget, the lookup that crosses it, and the newest-note lookups of a cut
    // listing: well under the 16 s that 64 sequential evidence reads would take.
    assert!(took < Duration::from_secs(5), "took {took:?}");
}

/// r6 6159253333: every lookup, the newest-note fallback included, runs under what is
/// left of the budget. A lookup in flight at the deadline is cut, the evidence found
/// first still stands, and no fallback starts after the deadline. Scripted, as above.
#[tokio::test]
async fn no_lookup_outlives_the_budget() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let controller = &s.controller;
    let mut inbox = bus.inbox(controller).await.unwrap();
    let mut owed = std::collections::BTreeSet::new();
    for i in 0..65 {
        owed.insert(
            bus.send(&decision(controller, &format!("decision {i}")))
                .await
                .unwrap()
                .seq,
        );
    }
    let ds = take(&mut inbox, 65).await;
    assert_eq!(ds.len(), 65);
    let first = *owed.first().unwrap();
    let rec = InboxHeld {
        owed,
        ..Default::default()
    };
    bus.inbox_held_put(controller, &rec).await.unwrap();
    // The first evidence read fits; the second is in flight when the deadline passes.
    let deadline = Scripted::new();
    let started = AtomicUsize::new(0);
    let read = bus.oldest_waiting_note_until(
        controller,
        hgl_ai_bus::MAX_LISTED,
        &deadline,
        async || {},
        async || lookup_past(&deadline, &started, 1).await,
    );
    let note = tokio::time::timeout(WATCHDOG, read)
        .await
        .expect("a lookup outlived the deadline")
        .unwrap()
        .unwrap();
    assert_eq!((note.seq, note.known), (first, true));
    // Neither the listing nor the newest-note fallback started a lookup after it.
    assert_eq!(started.load(SeqCst), 2, "no lookup after the deadline");
}

/// r6 6160003185: when the deadline leaves pending work undated and nothing else dates
/// it, the check fails (the watchdog records Unavailable) instead of reporting clear.
#[tokio::test]
async fn pending_work_left_undated_by_the_deadline_is_unavailable_not_clear() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let controller = &s.controller;
    let mut inbox = bus.inbox(controller).await.unwrap();
    bus.send(&decision(controller, "unread")).await.unwrap();
    let ds = take(&mut inbox, 1).await;
    assert_eq!(ds.len(), 1);
    let read = bus
        .oldest_waiting_note_between(
            controller,
            hgl_ai_bus::MAX_LISTED,
            Duration::from_millis(300),
            async || {},
            async || tokio::time::sleep(Duration::from_millis(500)).await,
        )
        .await;
    assert!(read.is_err(), "{read:?}");
    // With time to read, the same inbox is dated.
    let note = bus.oldest_waiting_note(controller).await.unwrap().unwrap();
    assert_eq!(note.seq, ds[0].seq);
}
