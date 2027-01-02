//! One suite for every implementation of [`Hub`]: the hub in memory in the unit tier and
//! the hub on NATS in the integration tier run the same checks. Each check waits on the
//! hub's own events; none waits on real time.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::TimeDelta;
use futures::StreamExt;
use serde_json::{Value, json};

use crate::clock::utc_stamp;
use crate::hub::memory::MemoryHub;
use crate::hub::{
    About, Answer, Deliveries, Delivery, Doc, Draft, Held, Hub, HubError, ReplyTarget, Result,
    Revision, Revisions, SendReceipt,
};
use crate::testing::layout::DUPLICATE_WINDOW;
use crate::{
    Clock, Ctx, EventStep, Message, Place, Reply, Running, ScriptedClock, Seat, SeatKind, Service,
    Status, Unit,
};

/// A hub to run the suite on. Its identities have the rights that follow the names, and
/// these rows: `noter` writes notes; `asker` sends `req.answerer.add` and `req.intake.x`, `asker2`
/// `req.late.x` and `asker3` `req.due.x`; `aside` accepts overrides from `asker`; `per-host` is a unit on every host, which
/// writes `evt.roles.>` and accepts `req.per-host.work.item`, health and override
/// from `asker`.
#[async_trait]
pub trait Fixture: Send + Sync {
    async fn connect(&self, identity: &str) -> Arc<dyn Hub>;
    /// Store a note under its id without the sender's address checks.
    async fn inject_note(&self, subject: &str, note: &Message);
    /// Store `bytes` as they are, under no id that the hub knows a repeat by.
    async fn inject(&self, subject: &str, bytes: Vec<u8>) -> Place;
    /// Store a request on `subject` under duplicate key `msg_id`, with no request
    /// sequence or acceptance time (e.g. a legacy `pass:<kind>:<id>` from an older router).
    async fn inject_request_with_id(
        &self,
        subject: &str,
        id: &str,
        msg_id: &str,
        bytes: Vec<u8>,
    ) -> SendReceipt;
    /// Store `reply` on `subject` as an older program does: with the binding of its
    /// request and without the sequence.
    async fn inject_reply(&self, subject: &str, binding: &str, reply: &Message);
    /// Drop the record at `place`, as its age or a purge does.
    async fn remove(&self, place: &Place);
    /// Delete `stream` with all that it holds, and make it again as it was made.
    async fn remake(&self, stream: &str);
    /// End the duplicate window of a request stored at the given fixture
    /// time, keeping sequence order and later replies.
    async fn expire_requests(&self, stored: crate::Time);
    /// How long an id is admitted once in `stream`.
    async fn window(&self, stream: &str) -> Duration;
    /// Check the first delivery against the hub before advancing the clock.
    async fn check_request_time(&self, message: &Message);
    /// Retire each of the note readers `durables` of `reader` and return once the hub has
    /// ended them all, no sooner than `after` from now.
    async fn end_note_readers(&self, reader: &dyn Hub, durables: &[&str], after: Duration);
    /// The clock that the hub's connections wait on.
    fn clock(&self) -> &ScriptedClock;
}

/// The suite on the hub in memory.
pub struct Memory {
    hub: MemoryHub,
    clock: ScriptedClock,
}

impl Default for Memory {
    fn default() -> Self {
        let (hub, clock) = MemoryHub::scripted();
        hub.keep_receipts();
        hub.grant("noter", "note.>");
        hub.reads("seat-host", &["note.>".into()]);
        hub.only("req.answerer.add", &["asker"]);
        hub.only("req.intake.x", &["asker"]);
        hub.only("req.late.x", &["asker2"]);
        hub.only("req.due.x", &["asker3"]);
        hub.only("req.aside.override", &["asker"]);
        hub.grant("per-host", "evt.roles.>");
        hub.unit("per-host", "per-host", true);
        hub.unit("streams", "streams", false);
        for name in ["work.item", "health", "override"] {
            hub.only(&format!("req.per-host.{name}"), &["asker"]);
        }
        Self { hub, clock }
    }
}

#[async_trait]
impl Fixture for Memory {
    async fn connect(&self, identity: &str) -> Arc<dyn Hub> {
        Arc::new(self.hub.connect(identity))
    }

    async fn inject_note(&self, subject: &str, note: &Message) {
        self.hub.inject(subject, note.encode());
    }

    async fn inject(&self, subject: &str, bytes: Vec<u8>) -> Place {
        self.hub.inject(subject, bytes)
    }

    async fn inject_request_with_id(
        &self,
        subject: &str,
        id: &str,
        msg_id: &str,
        bytes: Vec<u8>,
    ) -> SendReceipt {
        self.hub.inject_request_with_id(subject, id, msg_id, bytes)
    }

    async fn inject_reply(&self, subject: &str, binding: &str, reply: &Message) {
        self.hub.inject_reply(subject, binding, reply.clone());
    }

    async fn remove(&self, place: &Place) {
        self.hub.remove(place);
    }

    async fn remake(&self, stream: &str) {
        self.hub.remake_stream(stream);
    }

    async fn expire_requests(&self, stored: crate::Time) {
        self.clock.set(stored + DUPLICATE_WINDOW);
    }

    /// Of every stream: the hub in memory shows it by its clock (`hub/memory.rs`).
    async fn window(&self, _: &str) -> Duration {
        DUPLICATE_WINDOW
    }

    async fn check_request_time(&self, message: &Message) {
        assert_eq!(message.accepted_at(), Some(self.clock.now()));
    }

    async fn end_note_readers(&self, reader: &dyn Hub, durables: &[&str], after: Duration) {
        for durable in durables {
            let retired = reader.retire_note_reader(durable, after, false).await;
            assert!(retired.unwrap(), "{durable}");
        }
        self.clock.advance(TimeDelta::from_std(after).unwrap());
    }

    fn clock(&self) -> &ScriptedClock {
        &self.clock
    }
}

/// Every check, in order, each on names of its own.
pub async fn run(f: &dyn Fixture) {
    // First, while the stream has no event.
    Box::pin(reads_events_to_a_fixed_place(f)).await;
    // Next, while the stream has few: it makes the stream again and fills it past them.
    Box::pin(states_a_stream(f)).await;
    Box::pin(a_marker_sent_again_is_no_fence(f)).await;
    stamps_the_envelope(f).await;
    Box::pin(recovers_a_durable_event_at_its_first_time(f)).await;
    publishes_once_for_an_id(f).await;
    Box::pin(publishes_at_the_expected_events_tail(f)).await;
    Box::pin(publishes_at_an_events_fence(f)).await;
    gives_each_message_its_place(f).await;
    gives_again_what_is_not_acknowledged(f).await;
    Box::pin(keeps_the_time_of_a_message_set_aside(f)).await;
    Box::pin(an_effect_may_land_after_its_unskip_is_taken_over(f)).await;
    keeps_what_a_durable_acknowledged(f).await;
    Box::pin(delivers_by_parts(f)).await;
    Box::pin(answer_past_held_notes(f)).await;
    Box::pin(control_inbox_reads_past_held_notes(f)).await;
    control_inbox_keeps_to_its_seat(f).await;
    Box::pin(retires_note_readers(f)).await;
    delivers_a_note_to_its_seat(f).await;
    refuses_a_misaddressed_note(f).await;
    checks_explicit_control_recipients(f).await;
    refuses_bad_seat_stamps(f).await;
    answers_a_request(f).await;
    answers_first_only_where_none(f).await;
    Box::pin(rejects_malformed_binding_without_replacing_reply(f)).await;
    Box::pin(saved_reply_targets_outlive_their_requests(f)).await;
    Box::pin(keeps_request_intake(f)).await;
    Box::pin(requests_by_host(f)).await;
    Box::pin(leaves_shared_requests_to_the_others(f)).await;
    Box::pin(moves_a_request_from_a_host_that_is_away(f)).await;
    Box::pin(answers_what_it_did_when_given_again_late(f)).await;
    a_request_with_no_answer_is_asked_again(f).await;
    fetches_a_message_by_id(f).await;
    reads_a_message_at_its_place(f).await;
    keeps_documents_at_revisions(f).await;
    watches_a_document(f).await;
    watches_a_set_of_documents(f).await;
    Box::pin(ends_a_watch_with_its_bucket(f)).await;
    Box::pin(holds_a_set_of_documents(f)).await;
    Box::pin(holds_what_was_written_before_it_was_asked(f)).await;
    Box::pin(holds_a_bucket_made_again(f)).await;
    deletes_only_the_current_revision(f).await;
    a_new_name_is_used_once(f).await;
    a_purge_cannot_cross_bucket_replacement(f).await;
    refuses_what_the_names_do_not_grant(f).await;
    refuses_what_no_reader_reads(f).await;
    keeps_a_deadline_in_whole_seconds(f).await;
    Box::pin(crate::lease::suite::run(f)).await;
    // Last, since this resets the request stream on JetStream.
    Box::pin(answers_once_per_record(f)).await;
    Box::pin(forwards_each_request_record(f)).await;
    Box::pin(hears_older_programs(f)).await;
}

async fn next(d: &mut Deliveries) -> Delivery {
    d.next().await.expect("a delivery").expect("no hub error")
}

fn event(kind: &str, n: u64) -> Draft {
    Draft::new(kind, json!({ "n": n }))
}

/// On a fresh EVT stream, observe State while idle, working, absent and replaced.
pub async fn observes_a_reader(f: &dyn Fixture, remove: impl AsyncFnOnce()) {
    let state = f.connect("state").await;
    let watcher = f.connect("watcher").await;
    let observe = async || {
        watcher
            .reader_state("state", "state", crate::hub::EVENTS)
            .await
            .unwrap()
    };
    let filters = ["evt.state.work".into()];
    assert_eq!(observe().await, None);
    let mut deliveries = state.consume("state", &filters).await.unwrap();
    let publish = async |n| state.publish(event("evt.state.work", n)).await.unwrap();
    for n in 1..=20 {
        assert_eq!(publish(n).await.place.seq, n);
        next(&mut deliveries).await.ack().await.unwrap();
    }
    let start = observe().await.unwrap();
    assert_eq!((start.settled, start.waiting), (20, 0));
    for n in 21..=32 {
        publish(n).await;
    }
    // A later record on a different subject must not enter the waiting count.
    state.publish(event("evt.state.other", 1)).await.unwrap();
    let idle = crate::ReaderState {
        waiting: 12,
        ..start
    };
    assert_eq!(observe().await, Some(idle));
    assert_eq!(observe().await, Some(idle));
    let last = publish(33).await.place;
    state.publish(event("evt.state.other", 2)).await.unwrap();
    let more = crate::ReaderState {
        waiting: 13,
        ..start
    };
    assert_eq!(observe().await, Some(more));
    let one = next(&mut deliveries).await;
    assert_eq!((one.place().seq, one.delivered), (21, 1));
    assert_eq!(observe().await, Some(more));
    one.ack().await.unwrap();
    assert_eq!(
        observe().await,
        Some(crate::ReaderState {
            settled: 21,
            ..idle
        })
    );
    for _ in 0..12 {
        next(&mut deliveries).await.ack().await.unwrap();
    }
    assert_eq!(
        observe().await,
        Some(crate::ReaderState {
            settled: last.seq,
            ..start
        })
    );
    drop(deliveries);
    remove().await;
    assert_eq!(observe().await, None);
    assert_eq!(observe().await, None);
    drop(state.consume("state", &filters).await.unwrap());
    let new = observe().await.unwrap();
    assert_ne!(new.created, start.created);
    assert_eq!((new.settled, new.waiting), (0, 33));
}

/// On a fresh EVT stream, a wider filter cannot replay skipped work. A new
/// reader after retention starts immediately before the first retained event.
pub async fn observes_reader_cursors(f: &dyn Fixture) {
    let state = f.connect("state").await;
    let watcher = f.connect("watcher").await;
    let observe = async |durable: &str| {
        watcher
            .reader_state("state", durable, crate::hub::EVENTS)
            .await
            .unwrap()
            .unwrap()
    };
    let a = "evt.state.a";
    let b = "evt.state.b";
    let first = state.publish(event(a, 1)).await.unwrap().place;
    let second = state.publish(event(b, 2)).await.unwrap().place;
    assert_eq!((first.seq, second.seq), (1, 2));
    let mut narrow = state.consume("state", &[b.into()]).await.unwrap();
    let delivery = next(&mut narrow).await;
    assert_eq!(delivery.place(), &second);
    delivery.ack().await.unwrap();
    drop(narrow);
    let before = observe("state").await;
    assert_eq!((before.settled, before.waiting), (2, 0));
    let both = [a.into(), b.into()];
    let mut wide = state.consume("state", &both).await.unwrap();
    assert_eq!(observe("state").await, before);
    let third = state.publish(event(a, 3)).await.unwrap().place;
    let delivery = next(&mut wide).await;
    assert_eq!(delivery.place(), &third);
    delivery.ack().await.unwrap();

    f.remove(&first).await;
    let mut fresh = state.consume("fresh", &both).await.unwrap();
    let initial = observe("fresh").await;
    assert_eq!((initial.settled, initial.waiting), (1, 2));
    let delivery = next(&mut fresh).await;
    assert_eq!(delivery.place(), &second);
    delivery.ack().await.unwrap();
    assert_eq!(observe("fresh").await.settled, 2);
}

#[cfg(test)]
#[tokio::test]
async fn observes_reader_cursors_in_memory() {
    observes_reader_cursors(&Memory::default()).await;
}

#[cfg(test)]
#[tokio::test]
async fn observes_state_in_memory() {
    let f = Memory::default();
    observes_a_reader(&f, async || {
        f.hub.remove_reader("state", "state", crate::hub::EVENTS)
    })
    .await;
}

pub async fn stamps_the_envelope(f: &dyn Fixture) {
    let hub = f.connect("stamp").await;
    let p = hub.publish(event("evt.stamp.done", 1)).await.unwrap();
    let mut d = hub.consume("c", &["evt.stamp.>".into()]).await.unwrap();
    let got = next(&mut d).await;
    let m = got.message.as_ref().unwrap().clone();
    assert_eq!(m.env.id, p.id);
    assert_eq!(m.env.kind, "evt.stamp.done");
    assert_eq!(m.env.v, 1);
    assert_eq!(m.env.sender, "stamp");
    assert_eq!(m.env.time, f.clock().now());
    assert_eq!(m.body, json!({ "n": 1 }));
    assert_eq!(m.place, p.place);
    got.ack().await.unwrap();
}

async fn recovers_a_durable_event_at_its_first_time(f: &dyn Fixture) {
    let hub = f.connect("fetch").await;
    let fired = f.clock().now();
    let body = json!({
        "schedule": "watch",
        "seq": 1,
        "manual": true,
        "due": utc_stamp(fired),
        "not_after": utc_stamp(fired + TimeDelta::seconds(300))
    });
    let draft = Draft::new("evt.fetch.tick", body.clone())
        .id("tick-watch-1-g1-1")
        .event_time(fired);
    f.clock().advance(TimeDelta::seconds(5));
    let first = hub.publish(draft.clone()).await.unwrap();
    assert!(!first.duplicate);
    f.clock().advance(TimeDelta::seconds(5));
    let retry = hub.publish(draft).await.unwrap();
    assert!(retry.duplicate);
    assert_eq!(retry.place, first.place);

    let stored = hub.read_at(&retry.place).await.unwrap().unwrap();
    assert_eq!(stored.env.id, "tick-watch-1-g1-1");
    assert_eq!(stored.env.sender, "fetch");
    assert_eq!(stored.env.time, fired);
    assert_eq!(stored.body, body);
    assert_eq!(stored.body["due"], utc_stamp(stored.env.time));
    assert_eq!(
        stored.body["not_after"],
        utc_stamp(stored.env.time + TimeDelta::seconds(300))
    );
}

pub async fn publishes_once_for_an_id(f: &dyn Fixture) {
    for stream in [crate::hub::EVENTS, crate::hub::NOTES] {
        assert_eq!(f.window(stream).await, DUPLICATE_WINDOW, "{stream}");
    }
    let hub = f.connect("once").await;
    let first = hub.publish(event("evt.once.x", 1).id("e1")).await.unwrap();
    let again = hub.publish(event("evt.once.x", 2).id("e1")).await.unwrap();
    assert!(!first.duplicate);
    assert!(again.duplicate);
    assert_eq!(again.place, first.place);
    hub.publish(event("evt.once.x", 3).id("e2")).await.unwrap();
    let mut d = hub.consume("c", &["evt.once.>".into()]).await.unwrap();
    let a = next(&mut d).await;
    assert_eq!(a.message.as_ref().unwrap().body["n"], 1);
    a.ack().await.unwrap();
    let b = next(&mut d).await;
    assert_eq!(b.message.as_ref().unwrap().env.id, "e2");
    b.ack().await.unwrap();
}

async fn publishes_at_the_expected_events_tail(f: &dyn Fixture) {
    let hub = f.connect("once").await;
    let subject = "evt.once.checked";
    let tail = hub.events_tail().await.unwrap();
    let draft = event(subject, 1)
        .id("checked-1")
        .expected_events_tail(tail.seq);
    let first = hub.publish(draft.clone()).await.unwrap();
    assert!(!first.duplicate);

    // An event on a different subject invalidates the stream-wide expectation.
    let intervening = hub.publish(event("evt.once.other", 2)).await.unwrap();
    let stale = event(subject, 3).id("checked-2");
    assert_eq!(
        hub.publish(stale.clone().expected_events_tail(first.place.seq))
            .await
            .unwrap_err(),
        HubError::Conflict {
            key: subject.into(),
            expected: first.place.seq,
        },
    );

    let duplicate = hub.publish(draft).await.unwrap();
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.place, first.place);
    assert_eq!(hub.events_tail().await.unwrap(), intervening.place);

    let accepted = hub
        .publish(stale.expected_events_tail(intervening.place.seq))
        .await
        .unwrap();
    assert!(!accepted.duplicate);
    assert_eq!(hub.events_tail().await.unwrap(), accepted.place);
}

async fn publishes_at_an_events_fence(f: &dyn Fixture) {
    let hub = f.connect("once").await;
    let subject = "evt.once.fenced";
    let marker = || event("evt.once.fence", 0);
    let named = hub.events_fence(marker().id("fence-1")).await;
    assert!(matches!(named, Err(HubError::Invalid(_))), "{named:?}");

    let before = hub.stream_state(subject).await.unwrap();
    let fence = hub.events_fence(marker()).await.unwrap();
    assert_eq!(
        (fence.created, fence.seq),
        (before.created, before.last + 1)
    );
    let draft = event(subject, 1)
        .id("fenced-1")
        .expected_events_fence(&fence);
    let first = hub.publish(draft.clone()).await.unwrap();
    assert_eq!((first.duplicate, first.place.seq), (false, fence.seq + 1));

    // The tail went on: a repeat gets its first receipt, and another id is refused.
    let again = hub.publish(draft).await.unwrap();
    assert!(again.duplicate);
    assert_eq!(again.place, first.place);
    let late = event(subject, 2).expected_events_fence(&fence);
    assert_eq!(
        hub.publish(late).await.unwrap_err(),
        HubError::Conflict {
            key: subject.into(),
            expected: fence.seq,
        },
    );
    assert_eq!(hub.events_tail().await.unwrap(), first.place);

    // Who may not publish the marker gets no fence, and nothing is stored.
    let denied = f.connect("stranger").await.events_fence(marker()).await;
    assert!(matches!(denied, Err(HubError::Denied { .. })), "{denied:?}");
    assert_eq!(hub.events_tail().await.unwrap(), first.place);
}

/// A marker sent again into the stream made again, which would end as the fence has it. As
/// read from the stream it is refused. A kept clone of the draft is another event, with an
/// id of its own. So the late append of the fence is refused.
async fn a_marker_sent_again_is_no_fence(f: &dyn Fixture) {
    let hub = f.connect("streams").await;
    let subject = "evt.streams.fenced";
    let draft = event("evt.streams.fence", 0);
    let fence = hub.events_fence(draft.clone()).await.unwrap();
    let marker = hub.read_at(&Place::new("EVT", fence.seq)).await;
    let marker = marker.unwrap().unwrap();
    let again = || Draft::new(marker.env.kind.clone(), marker.body.clone()).id(&marker.env.id);
    let replayed = hub.publish(again()).await;
    assert!(
        matches!(replayed, Err(HubError::Invalid(_))),
        "{replayed:?}"
    );

    f.remake("EVT").await;
    for n in 1..fence.seq {
        hub.publish(event(subject, n)).await.unwrap();
    }
    let replayed = hub.publish(again()).await;
    assert!(
        matches!(replayed, Err(HubError::Invalid(_))),
        "{replayed:?}"
    );
    let kept = hub.publish(draft).await.unwrap();
    assert_ne!(kept.id, marker.env.id);
    let tail = kept.place;
    assert_eq!(tail.seq, fence.seq);
    let late = event(subject, 0).expected_events_fence(&fence);
    let refused = HubError::Conflict {
        key: subject.into(),
        expected: fence.seq,
    };
    assert_eq!(hub.publish(late).await.unwrap_err(), refused);
    assert_eq!(hub.events_tail().await.unwrap(), tail);
}

pub async fn gives_each_message_its_place(f: &dyn Fixture) {
    let hub = f.connect("order").await;
    let mut places = Vec::new();
    for n in 0..3 {
        places.push(hub.publish(event("evt.order.x", n)).await.unwrap().place);
    }
    assert!(places.windows(2).all(|w| w[0] < w[1]));
    let mut d = hub.consume("c", &["evt.order.>".into()]).await.unwrap();
    for place in places {
        let got = next(&mut d).await;
        assert_eq!(got.place(), &place);
        got.ack().await.unwrap();
    }
}

pub async fn gives_again_what_is_not_acknowledged(f: &dyn Fixture) {
    let hub = f.connect("again").await;
    let p = hub.publish(event("evt.again.x", 1)).await.unwrap();
    let mut d = hub.consume("c", &["evt.again.>".into()]).await.unwrap();
    let first = next(&mut d).await;
    let taken = first.message.as_ref().unwrap().accepted_at();
    assert!(taken.is_some());
    // Given again later: the time is still when the hub took it.
    f.clock().advance(chrono::Duration::seconds(5));
    first.nak(Duration::ZERO).await.unwrap();
    let got = next(&mut d).await;
    assert_eq!(got.place(), &p.place);
    assert_eq!(got.message.as_ref().unwrap().accepted_at(), taken);
    let fetched = hub.fetch(&p.id).await.unwrap().unwrap();
    assert_eq!(fetched.accepted_at(), taken);
    got.ack().await.unwrap();
}

/// Stuck on what it is first given, and has it when it is given again: the times at which
/// the hub took each.
struct Jams(
    Option<tokio::sync::mpsc::UnboundedSender<Option<crate::Time>>>,
    std::sync::atomic::AtomicBool,
);

#[async_trait]
impl Unit for Jams {
    async fn handle(&self, _: &Ctx, m: &Message) -> crate::Handled {
        if let Some(given) = &self.0 {
            given.send(m.accepted_at()).unwrap();
        }
        match self.1.swap(false, std::sync::atomic::Ordering::SeqCst) {
            true => crate::Handled::Stuck("jammed".into()),
            false => crate::Handled::Done,
        }
    }
}

/// A message set aside and given again later has the time at which the hub took it, to
/// the fraction of a second, and not that of its skip or unskip.
pub async fn keeps_the_time_of_a_message_set_aside(f: &dyn Fixture) {
    let clock = f.clock();
    clock.advance(chrono::Duration::nanoseconds(123_456_789));
    let hub = f.connect("aside").await;
    let asker = f.connect("asker").await;
    let sent = hub.publish(event("evt.aside.jam", 1)).await.unwrap();
    let taken = hub.fetch(&sent.id).await.unwrap().unwrap().accepted_at();
    assert!(taken.is_some());
    let (tx, mut given) = tokio::sync::mpsc::unbounded_channel();
    let mut service = Service::new("aside", "v1", hub)
        .boot(clock.now(), None)
        .started(clock.now())
        .consume(&["evt.aside.jam"])
        .start(Jams(Some(tx), true.into()))
        .await
        .unwrap();
    service.wait(|s| s.stuck.is_some()).await;
    assert_eq!(given.recv().await.unwrap(), taken);
    for way in ["skip", "unskip"] {
        clock.advance(chrono::Duration::seconds(5));
        let body = json!({ "way": way, "item": { "id": sent.id }, "reason": "jammed" });
        let until = clock.now() + chrono::Duration::seconds(30);
        let asked = asker.request(Draft::new("req.aside.override", body), until);
        assert_eq!(reply(asked.await).body["state"], "done");
    }
    assert_eq!(given.recv().await.unwrap(), taken);
    service.stop().await.unwrap();
    clock.set(crate::clock::whole_second_up(clock.now()));
}

/// A hub that is slow to apply an update: `update` holds it, once the call is made.
struct SlowHub {
    hub: Arc<dyn Hub>,
    made: tokio::sync::Notify,
    apply: tokio::sync::Notify,
}

#[async_trait]
impl Hub for SlowHub {
    fn identity(&self) -> &str {
        self.hub.identity()
    }
    fn host(&self) -> Option<&str> {
        self.hub.host()
    }
    fn clock(&self) -> Arc<dyn Clock> {
        self.hub.clock()
    }
    async fn publish(&self, event: Draft) -> Result<SendReceipt> {
        self.hub.publish(event).await
    }
    async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
        self.hub.send_note(seat, note).await
    }
    async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt> {
        self.hub.send_note_to(seat, note).await
    }
    async fn request(&self, request: Draft, until: crate::Time) -> Result<Answer> {
        self.hub.request(request, until).await
    }
    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        self.hub.requests(unit).await
    }
    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.hub.pass(request, host).await
    }
    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        self.hub.answer(request, body).await
    }
    async fn answer_once(&self, request: &Message, body: Value) -> Result<()> {
        self.hub.answer_once(request, body).await
    }
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        self.hub.consume(durable, filters).await
    }
    async fn reader_state(
        &self,
        identity: &str,
        durable: &str,
        stream: &str,
    ) -> Result<Option<crate::ReaderState>> {
        self.hub.reader_state(identity, durable, stream).await
    }

    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.hub.settled(identity, durable, place).await
    }
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.hub.fetch(id).await
    }
    async fn read_at(&self, place: &Place) -> Result<Option<Message>> {
        self.hub.read_at(place).await
    }
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.hub.doc_get(name).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.hub.doc_get_at(name, revision).await
    }
    async fn stream_state(&self, of: &str) -> Result<crate::StreamState> {
        self.hub.stream_state(of).await
    }
    async fn doc_purge_before(
        &self,
        name: &str,
        keep: Revision,
        created: crate::Time,
    ) -> Result<()> {
        self.hub.doc_purge_before(name, keep, created).await
    }
    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.hub.doc_create(name, value).await
    }
    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        if name == LEDGER {
            self.made.notify_one();
            self.apply.notified().await;
        }
        self.hub.doc_update(name, value, revision).await
    }
    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.hub.doc_watch(name).await
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.hub.doc_keys(prefix).await
    }
    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> Result<crate::KeyPart> {
        self.hub.doc_keys_from(prefix, from).await
    }
}

const LEDGER: &str = "doc.aside.ledger";

#[derive(Clone, Copy)]
enum Keeps {
    Stuck,
    Refuses,
    /// Writes the message's id to [`LEDGER`], unless it is there.
    Writes,
}

/// Its write goes on where its handler is stopped, as one that the hub has does.
struct Keeper {
    does: Arc<std::sync::Mutex<Keeps>>,
    wrote: tokio::sync::mpsc::UnboundedSender<Result<Revision>>,
}

#[async_trait]
impl Unit for Keeper {
    async fn handle(&self, ctx: &Ctx, m: &Message) -> crate::Handled {
        let does = *self.does.lock().unwrap();
        match does {
            Keeps::Stuck => return crate::Handled::Stuck("jammed".into()),
            Keeps::Refuses => return crate::Handled::Refused("not now".into()),
            Keeps::Writes => {}
        }
        let doc = ctx.hub.doc_get(LEDGER).await.unwrap().unwrap();
        let mut ids = doc.value.as_array().unwrap().clone();
        if ids.contains(&json!(m.env.id)) {
            return crate::Handled::Done;
        }
        ids.push(json!(m.env.id));
        let (hub, wrote) = (ctx.hub.clone(), self.wrote.clone());
        let write = tokio::spawn(async move {
            let written = hub.doc_update(LEDGER, json!(ids), doc.revision).await;
            wrote.send(written).unwrap();
        });
        write.await.unwrap();
        crate::Handled::Done
    }
}

/// An effect that a unit began in its attempt's lease, and that the hub applies only once
/// another attempt has taken the `unskip` over and refused it, lands (rule 5 of
/// `design/v3/3-contracts.md`, hgl-ai#2418). Keyed by the message's id it is there once,
/// also after the next `unskip`.
pub async fn an_effect_may_land_after_its_unskip_is_taken_over(f: &dyn Fixture) {
    let clock = f.clock();
    let hub = f.connect("aside").await;
    let asker = f.connect("asker").await;
    hub.doc_create(LEDGER, json!([])).await.unwrap();
    let id = "aside-held";
    let retry = chrono::Duration::seconds(1);
    let does = Arc::new(std::sync::Mutex::new(Keeps::Stuck));
    let (wrote, mut written) = tokio::sync::mpsc::unbounded_channel();
    let start = async |hub: Arc<dyn Hub>| {
        let keeper = Keeper {
            does: does.clone(),
            wrote: wrote.clone(),
        };
        Service::new("aside", "v1", hub)
            .boot(clock.now(), None)
            .started(clock.now())
            .retry(retry)
            .consume(&["evt.aside.held"])
            .start(keeper)
            .await
            .unwrap()
    };
    let over = |way: &str, by: &str| {
        let body = json!({ "way": way, "item": { "id": id }, "reason": "jammed" });
        let until = clock.now() + chrono::Duration::hours(1);
        asker.request(Draft::new("req.aside.override", body).id(by), until)
    };
    let slow = Arc::new(SlowHub {
        hub: hub.clone(),
        made: Default::default(),
        apply: Default::default(),
    });
    let mut a = start(slow.clone()).await;
    hub.publish(event("evt.aside.held", 1).id(id))
        .await
        .unwrap();
    a.wait(|s| s.stuck.is_some()).await;
    assert_eq!(reply(over("skip", "held-skip").await).body["state"], "done");

    *does.lock().unwrap() = Keeps::Writes;
    let first = over("unskip", "held-first");
    tokio::pin!(first);
    tokio::select! {
        () = slow.made.notified() => {}
        r = &mut first => panic!("answered before the write: {r:?}"),
    }
    // The lease of A's attempt ends, two retries, and a retry more: B may take it over.
    clock.advance(retry * 4);
    a.wait(|s| s.deferred.iter().any(|d| d == "held-first"))
        .await;
    a.stop().await.unwrap();
    assert!(written.try_recv().is_err());
    *does.lock().unwrap() = Keeps::Refuses;
    let b = start(hub.clone()).await;
    clock.advance(retry);
    let refused = reply(first.await).body.clone();
    assert_eq!(refused["state"], "refused", "{refused}");
    let aside = format!("doc.aside.aside.{id}");
    assert!(hub.doc_get(&aside).await.unwrap().is_some());

    slow.apply.notify_one();
    let landed = written.recv().await.unwrap().unwrap();
    *does.lock().unwrap() = Keeps::Writes;
    let done = reply(over("unskip", "held-second").await).body.clone();
    assert_eq!(done["state"], "done", "{done}");
    let ledger = hub.doc_get(LEDGER).await.unwrap().unwrap();
    assert_eq!((ledger.value, ledger.revision), (json!([id]), landed));
    b.stop().await.unwrap();
}

pub async fn keeps_what_a_durable_acknowledged(f: &dyn Fixture) {
    let hub = f.connect("durable").await;
    hub.publish(event("evt.durable.x", 1)).await.unwrap();
    let second = hub.publish(event("evt.durable.x", 2)).await.unwrap();
    {
        let mut d = hub.consume("c", &["evt.durable.>".into()]).await.unwrap();
        next(&mut d).await.ack().await.unwrap();
    }
    let mut d = hub.consume("c", &["evt.durable.>".into()]).await.unwrap();
    let got = next(&mut d).await;
    assert_eq!(got.place(), &second.place);
    got.ack().await.unwrap();
    // Another name reads from the start.
    let mut other = hub
        .consume("other", &["evt.durable.>".into()])
        .await
        .unwrap();
    assert!(next(&mut other).await.place() < &second.place);
}

pub async fn delivers_a_note_to_its_seat(f: &dyn Fixture) {
    let sender = f.connect("noter").await;
    let seat = f.connect("seat-host").await;
    let p = sender
        .send_note("s1", Draft::new("note.assign", json!({ "task": 1 })))
        .await
        .unwrap();
    let mut d = seat.consume("s1", &["note.s1".into()]).await.unwrap();
    let got = next(&mut d).await;
    let m = got.message.as_ref().unwrap();
    assert_eq!(m.env.kind, "note.assign");
    assert_eq!(m.env.to.as_deref(), Some("s1"));
    assert_eq!(m.env.sender, "noter");
    assert_eq!(m.place, p.place);
    got.ack().await.unwrap();
    // A seat and a kind of `envelope.v1`'s form only.
    for (to, kind) in [
        ("", "note.assign"),
        ("*", "note.assign"),
        (">", "note.assign"),
        ("a b", "note.assign"),
        ("s.1", "note.assign"),
        ("s1", "note.a.b"),
        ("s1", "note."),
        ("s1", "evt.x.y"),
    ] {
        let r = sender.send_note(to, Draft::new(kind, json!({}))).await;
        assert!(matches!(r, Err(HubError::Invalid(_))), "{to:?} {kind:?}");
    }
    assert!(matches!(
        seat.requests("a.b").await,
        Err(HubError::Invalid(_))
    ));
}

pub async fn delivers_by_parts(f: &dyn Fixture) {
    let sender = f.connect("noter").await;
    let reader = f.connect("seat-host").await;
    let a = Seat::from_key("worker.review-final.x.7").unwrap();
    let b = Seat::from_key("worker.review.final-x.7").unwrap();
    assert_eq!(a.written(), b.written());
    assert_ne!(a.key().unwrap(), b.key().unwrap());
    let worker = Seat::Worker {
        role: "impl".into(),
        repo: "a.b_c".into(),
        issue: 3,
    };
    assert_eq!(worker.key().unwrap(), "worker.impl.a_2eb_5fc.3");
    assert_eq!(Seat::from_key(&worker.key().unwrap()).unwrap(), worker);
    let topic = Seat::from_key("topic.seat_5fa.a_2eb_5fc.3").unwrap();
    let control = Seat::Control {
        name: "seat_a".into(),
    };
    let note = || Draft::new("note.assign", json!({}));
    let stamped = note()
        .from_parts(worker.clone(), "implementor")
        .binding("a_1", "a/B.2:+-");
    let legacy = sender
        .send_note("seat_a", note().from_seat("s1", "designer"))
        .await
        .unwrap();
    let current = sender.send_note_to(&control, note()).await.unwrap();
    let t = sender.send_note_to(&topic, stamped).await.unwrap();
    let w = sender
        .send_note_to(&worker, note().from_parts(topic.clone(), "designer"))
        .await
        .unwrap();
    // An intervening note for the other worker must be skipped in each inbox.
    let first = sender.send_note_to(&a, note()).await.unwrap();
    let middle = sender.send_note_to(&b, note()).await.unwrap();
    let last = sender.send_note_to(&a, note()).await.unwrap();
    let mut one = reader
        .consume("one", &a.note_filters().unwrap())
        .await
        .unwrap();
    let mut two = reader
        .consume("two", &b.note_filters().unwrap())
        .await
        .unwrap();
    for (inbox, sent) in [(&mut one, &first), (&mut two, &middle)] {
        let got = next(inbox).await;
        assert_eq!(got.place(), &sent.place);
        got.ack().await.unwrap();
    }
    assert_eq!(next(&mut one).await.place(), &last.place);

    let mut workers = reader
        .consume("workers", &SeatKind::Worker.note_filters())
        .await
        .unwrap();
    for (sent, to) in [(&w, &worker), (&first, &a), (&middle, &b), (&last, &a)] {
        let got = next(&mut workers).await;
        let m = got.message.as_ref().unwrap();
        assert_eq!(m.place, sent.place);
        assert_eq!(m.env.recipient().as_ref(), Some(to));
        assert_eq!(m.env.to, None);
        assert_eq!(got.subject, format!("note.{}", to.key().unwrap()));
        if to == &worker {
            assert_eq!(m.env.from_seat().as_ref(), Some(&topic));
            assert_eq!(m.env.role.as_deref(), Some("designer"));
        }
        got.ack().await.unwrap();
    }
    for (durable, filters) in [
        ("topic", topic.note_filters().unwrap()),
        ("topics", SeatKind::Topic.note_filters()),
    ] {
        let mut inbox = reader.consume(durable, &filters).await.unwrap();
        let got = next(&mut inbox).await;
        let m = got.message.as_ref().unwrap();
        assert_eq!(m.place, t.place);
        assert_eq!(m.env.recipient().as_ref(), Some(&topic));
        assert_eq!(m.env.from_seat().as_ref(), Some(&worker));
        assert_eq!(m.env.seat, None);
        assert_eq!(m.env.role.as_deref(), Some("implementor"));
        assert_eq!(m.env.account.as_deref(), Some("a_1"));
        assert_eq!(m.env.model.as_deref(), Some("a/B.2:+-"));
        got.ack().await.unwrap();
    }
    for (durable, filters) in [
        ("control", control.note_filters().unwrap()),
        ("controls", SeatKind::Control.note_filters()),
    ] {
        let mut inbox = reader.consume(durable, &filters).await.unwrap();
        for (sent, subject) in [
            (&legacy, "note.seat_a"),
            (&current, "note.control.seat_5fa"),
        ] {
            let got = next(&mut inbox).await;
            let m = got.message.as_ref().unwrap();
            assert_eq!(m.place, sent.place);
            assert_eq!(got.subject, subject);
            assert_eq!(m.env.recipient().as_ref(), Some(&control));
            assert_eq!(m.env.to_parts, None);
            if subject == "note.seat_a" {
                assert_eq!(m.env.from_seat(), Some(Seat::Control { name: "s1".into() }));
            }
            got.ack().await.unwrap();
        }
    }
}

/// Upgrade a full serial inbox in place. Read past held deliveries with
/// just their handles resident, then reconnect with a gap in the ack floor.
pub async fn answer_past_held_notes(f: &dyn Fixture) {
    let worker = Seat::from_key("worker.impl.x_2ey.42").unwrap();
    let (original, answer) = Box::pin(hold_through_answer(f, &worker)).await;

    let reader = f.connect("seat-host").await;
    let inbox = reader.note_inbox("held", &worker).await.unwrap();
    assert_eq!(inbox.opened_pending, 1);
    let mut notes = inbox.deliveries;
    let replay = next(&mut notes).await;
    assert_eq!(replay.delivered, 2);
    assert_eq!(replay.message.as_ref().unwrap(), &original);
    replay.ack().await.unwrap();
    // A fresh marker follows the replay directly, without the settled answer.
    let marker = f
        .connect("noter")
        .await
        .send_note_to(&worker, Draft::new("note.note", json!({})))
        .await
        .unwrap();
    let got = next(&mut notes).await;
    assert_eq!(got.place(), &marker.place);
    got.ack().await.unwrap();
    assert!(reader.settled("seat-host", "held", &answer).await.unwrap());
}

async fn hold_through_answer(f: &dyn Fixture, worker: &Seat) -> (Message, Place) {
    use crate::About;
    let sender = f.connect("noter").await;
    let reader = f.connect("seat-host").await;
    let topic = Seat::from_key("topic.help.x_2ey.42").unwrap();
    let ordinary = || Draft::new("note.note", json!({"text":"waiting"}));
    let first = sender.send_note_to(worker, ordinary()).await.unwrap();
    let mut serial = reader
        .consume("held", &worker.note_filters().unwrap())
        .await
        .unwrap();
    let got = next(&mut serial).await;
    assert_eq!(got.place(), &first.place);
    let original = got.message.as_ref().unwrap().clone();
    let held = got.into_acker();
    held.in_progress().await.unwrap();
    drop(serial);

    let inbox = reader.note_inbox("held", worker).await.unwrap();
    assert_eq!(
        (inbox.opened_pending, inbox.opened_through),
        (1, first.place.seq)
    );
    let mut notes = inbox.deliveries;
    let displaced = sender.send_note_to(worker, ordinary()).await.unwrap();
    let moving = next(&mut notes).await;
    assert_eq!(moving.place(), &displaced.place);
    let moving = moving.into_acker();
    let moved = Draft::new("note.moved", json!({})).about(About {
        note: Some(displaced.id.clone()),
        ..Default::default()
    });
    let destination = sender.send_note_to(&topic, moved).await.unwrap();

    // Each pull gives one fresh place. No cycling the backlog with NAK.
    let mut backlog = Vec::new();
    for n in 0..64 {
        let sent = sender
            .send_note_to(worker, event("note.note", n))
            .await
            .unwrap();
        let got = next(&mut notes).await;
        assert_eq!((got.place(), got.delivered), (&sent.place, 1));
        backlog.push(got.into_acker());
    }
    let answer = Draft::new("note.test", json!({"result":"pass"})).about(About {
        ask: Some("build".into()),
        ..Default::default()
    });
    let sent = sender.send_note_to(worker, answer).await.unwrap();
    let got = next(&mut notes).await;
    assert_eq!(got.place(), &sent.place);
    let env = &got.message.as_ref().unwrap().env;
    assert_eq!(env.about.as_ref().unwrap().ask.as_deref(), Some("build"));
    got.ack().await.unwrap();
    // The answer will not replay, but the held note still pins the floor.
    assert!(
        !reader
            .settled("seat-host", "held", &sent.place)
            .await
            .unwrap()
    );
    let closure = sender
        .send_note_to(worker, Draft::new("note.closed", json!({})))
        .await
        .unwrap();
    let closed = next(&mut notes).await;
    assert_eq!(closed.place(), &closure.place);
    closed.ack().await.unwrap();
    for handle in backlog {
        handle.ack().await.unwrap();
    }
    let mut other = reader.note_inbox("help", &topic).await.unwrap().deliveries;
    let moved = next(&mut other).await;
    assert_eq!(moved.place(), &destination.place);
    let env = &moved.message.as_ref().unwrap().env;
    assert_eq!(
        env.about.as_ref().unwrap().note.as_ref(),
        Some(&displaced.id)
    );
    assert!(
        !reader
            .settled("seat-host", "held", &displaced.place)
            .await
            .unwrap()
    );
    moved.ack().await.unwrap();
    moving.ack().await.unwrap();
    assert!(
        !reader
            .settled("seat-host", "held", &first.place)
            .await
            .unwrap()
    );
    // Disconnect with only the first delivery left unsettled.
    (original, sent.place)
}

/// Upgrade a control seat's serial durable in place. Later notes arrive while
/// earlier ones are unsettled, also of a topic that no note had named when the
/// inbox was opened, and the notes of other seats are not given.
pub async fn control_inbox_reads_past_held_notes(f: &dyn Fixture) {
    let sender = f.connect("noter").await;
    let reader = f.connect("seat-host").await;
    let seat = |key: &str| Seat::from_key(key).unwrap();
    let desk = seat("control.desk_5fc");
    let note = || Draft::new("note.note", json!({}));
    let first = sender.send_note_to(&desk, note()).await.unwrap();
    let mut filters = desk.note_filters().unwrap();
    filters.insert(0, "note.topic.desk_5fc.*.*".into());
    let mut serial = reader.consume("control-desk_c", &filters).await.unwrap();
    let got = next(&mut serial).await;
    assert_eq!(got.place(), &first.place);
    let mut held = vec![got.into_acker()];
    drop(serial);

    let inbox = reader
        .control_inbox("control-desk_c", "desk_c")
        .await
        .unwrap();
    assert_eq!(
        (inbox.opened_pending, inbox.opened_through),
        (1, first.place.seq)
    );
    let mut notes = inbox.deliveries;
    // The bare name, then a topic first named now.
    let legacy = sender.send_note("desk_c", note()).await.unwrap();
    let topic = sender
        .send_note_to(&seat("topic.desk_5fc.late.7"), note())
        .await
        .unwrap();
    for sent in [&legacy, &topic] {
        let got = next(&mut notes).await;
        assert_eq!((got.place(), got.delivered), (&sent.place, 1));
        held.push(got.into_acker());
    }
    // Other names, their topics and the workers of its task.
    for other in [
        "control.desk_5fd",
        "topic.desk_5fd.late.7",
        "worker.impl.late.7",
    ] {
        sender.send_note_to(&seat(other), note()).await.unwrap();
    }
    sender.send_note("desk_d", note()).await.unwrap();
    let answer = sender.send_note_to(&desk, note()).await.unwrap();
    let got = next(&mut notes).await;
    assert_eq!(got.place(), &answer.place);
    got.ack().await.unwrap();
    for handle in held {
        handle.ack().await.unwrap();
    }
}

/// A control inbox is of one name's three subjects: a durable of other
/// subjects is refused, and so is a note of another seat that it inherits.
pub async fn control_inbox_keeps_to_its_seat(f: &dyn Fixture) {
    let sender = f.connect("noter").await;
    let reader = f.connect("seat-host").await;
    let desk = Seat::from_key("control.desk_5fe").unwrap();
    let invalid = |result: Result<(), HubError>| {
        assert!(matches!(result, Err(HubError::Invalid(_))), "{result:?}");
    };
    invalid(reader.control_inbox("control-bad", "a.b").await.map(drop));
    drop(reader.note_inbox("two-subjects", &desk).await.unwrap());
    invalid(
        reader
            .control_inbox("two-subjects", "desk_e")
            .await
            .map(drop),
    );
    drop(
        reader
            .control_inbox("control-desk_e", "desk_e")
            .await
            .unwrap(),
    );
    invalid(
        reader
            .control_inbox("control-desk_e", "desk_f")
            .await
            .map(drop),
    );

    let others = [
        ("keeps-control", "control.desk_5ff", "note.control.desk_5ff"),
        (
            "keeps-topic",
            "topic.desk_5ff.late.7",
            "note.topic.desk_5ff.*.*",
        ),
        (
            "keeps-worker",
            "worker.impl.other.7",
            "note.worker.impl.other.7",
        ),
    ];
    for (durable, to, filter) in others {
        let to = Seat::from_key(to).unwrap();
        let note = || Draft::new("note.note", json!({}));
        let foreign = sender.send_note_to(&to, note()).await.unwrap();
        let mut old = reader.consume(durable, &[filter.into()]).await.unwrap();
        // Earlier cases may have left notes of this filter.
        loop {
            let got = next(&mut old).await;
            if got.place() == &foreign.place {
                got.nak(Duration::ZERO).await.unwrap();
                break;
            }
            got.ack().await.unwrap();
        }
        drop(old);
        // A serial reader takes the durable over without a pull.
        let mut filters = desk.note_filters().unwrap();
        filters.push("note.topic.desk_5fe.*.*".into());
        drop(reader.consume(durable, &filters).await.unwrap());
        let mut inbox = reader.control_inbox(durable, "desk_e").await.unwrap();
        assert_eq!(inbox.opened_pending, 1, "{durable}");
        let got = inbox.deliveries.next().await.expect("a delivery");
        invalid(got.map(drop));
        assert!(inbox.deliveries.next().await.is_none());
    }
}

/// An inactivity limit is set in place, a retired reader goes a little later, and one that
/// is opened again before that stays. No note is lost by either, and no reader of another
/// identity is listed or retired.
pub async fn retires_note_readers(f: &dyn Fixture) {
    const LONG: Duration = Duration::from_secs(14 * 86_400);
    let sender = f.connect("noter").await;
    let reader = f.connect("seat-host").await;
    let other = f.connect("watcher").await;
    let seat = |n: u8| Seat::from_key(&format!("worker.impl.retire.{n}")).unwrap();
    let (kept, spent) = (seat(1), seat(2));
    let send = async |to: &Seat| {
        let sent = sender.send_note_to(to, Draft::new("note.note", json!({})));
        sent.await.unwrap().place
    };
    let state = async |durable: &str| {
        let state = reader.reader_state("seat-host", durable, crate::hub::NOTES);
        state.await.unwrap()
    };
    let filters = async |hub: &dyn Hub, durable: &str| {
        let all = hub.note_readers().await.unwrap();
        all.into_iter().find(|(name, _)| name == durable)
    };
    let retire = async |hub: &dyn Hub, durable: &str, empty_only: bool| {
        let after = Duration::from_secs(10);
        let retired = hub.retire_note_reader(durable, after, empty_only).await;
        retired.unwrap()
    };

    // A reader with no limit, one note unanswered and one waiting, is given one. The notes
    // are there before their readers: the hub answers a write before it counts it.
    let [unanswered, waiting] = [send(&kept).await, send(&kept).await];
    let untold = send(&spent).await;
    let mut inbox = reader.note_inbox("kept", &kept).await.unwrap();
    let held = next(&mut inbox.deliveries).await;
    assert_eq!(held.place(), &unanswered);
    let held = held.into_acker();
    drop(inbox);
    let before = state("kept").await.unwrap();
    assert_eq!(before.waiting, 2);
    let inbox = reader.expiring_note_inbox("kept", &kept, LONG).await;
    let inbox = inbox.unwrap();
    assert_eq!(
        (inbox.opened_pending, inbox.opened_through),
        (1, unanswered.seq)
    );
    drop(inbox);
    assert_eq!(state("kept").await, Some(before));
    held.ack().await.unwrap();
    assert!(!retire(&*reader, "kept", true).await);

    // It is its own identity's alone, also under a name that both use.
    let own = Some(("kept".to_owned(), kept.note_filters().unwrap()));
    assert_eq!(filters(&*reader, "kept").await, own);
    assert_eq!(filters(&*other, "kept").await, None);
    assert!(!retire(&*other, "kept", false).await);
    let theirs = other.expiring_note_inbox("kept", &spent, LONG).await;
    drop(theirs.unwrap());
    let own_of_other = Some(("kept".to_owned(), spent.note_filters().unwrap()));
    assert_eq!(filters(&*other, "kept").await, own_of_other);
    assert_eq!(filters(&*reader, "kept").await, own);

    let control = reader.expiring_control_inbox("ends", "retire", LONG).await;
    drop(control.unwrap());
    let topics = crate::hub::control_inbox_filters("retire").unwrap();
    assert_eq!(
        filters(&*reader, "ends").await,
        Some(("ends".into(), topics))
    );
    for none in [
        reader
            .retire_note_reader("ends", Duration::ZERO, false)
            .await,
        (reader
            .expiring_note_inbox("kept", &kept, Duration::ZERO)
            .await)
            .map(|_| true),
    ] {
        assert!(matches!(none, Err(HubError::Invalid(_))), "{none:?}");
    }

    // Two are retired and opened again in time, with a limit and with none. Two more go,
    // by when the first two would have gone.
    drop(reader.note_inbox("plain", &kept).await.unwrap());
    let made = [state("kept").await, state("plain").await].map(|s| s.unwrap().created);
    assert!(retire(&*reader, "kept", false).await);
    assert!(retire(&*reader, "plain", false).await);
    let again = reader.expiring_note_inbox("kept", &kept, LONG).await;
    drop(again.unwrap());
    drop(reader.note_inbox("plain", &kept).await.unwrap());
    let inbox = reader.expiring_note_inbox("spent", &spent, LONG).await;
    drop(inbox.unwrap());
    // Later than the first two by more than the second that the hub may add to a limit.
    let ended = ["ends", "spent"];
    f.end_note_readers(&*reader, &ended, Duration::from_secs(12))
        .await;
    for gone in ended {
        assert_eq!(state(gone).await, None, "{gone}");
        assert_eq!(filters(&*reader, gone).await, None, "{gone}");
        assert!(!retire(&*reader, gone, false).await, "{gone}");
    }
    let still = [state("kept").await, state("plain").await].map(|s| s.unwrap().created);
    assert_eq!(still, made);
    assert_eq!(filters(&*other, "kept").await, own_of_other);

    // The one that stayed goes on where it was. The one made again tells the note.
    for (durable, seat, place) in [("kept", &kept, &waiting), ("spent", &spent, &untold)] {
        let inbox = reader.expiring_note_inbox(durable, seat, LONG).await;
        let mut notes = inbox.unwrap().deliveries;
        let note = next(&mut notes).await;
        assert_eq!((note.place(), note.delivered), (place, 1), "{durable}");
        assert!(!retire(&*reader, durable, true).await, "{durable}");
        note.ack().await.unwrap();
        drop(notes);
        assert!(retire(&*reader, durable, true).await, "{durable}");
    }
}

pub async fn refuses_a_misaddressed_note(f: &dyn Fixture) {
    let reader = f.connect("seat-host").await;
    let worker = Seat::from_key("worker.impl.x.2").unwrap();
    let filters = worker.note_filters().unwrap();
    let (mut env, body) = Draft::new("note.assign", json!({})).stamp("noter", f.clock());
    env.to_parts = Some(Seat::from_key("worker.impl.x.3").unwrap().into());
    env.check().unwrap();
    let wrong = Message {
        env,
        body,
        place: Place::new("NOTE", 0),
    };
    f.inject_note(&filters[0], &wrong).await;
    let mut inbox = reader.consume("misaddressed", &filters).await.unwrap();
    let got = next(&mut inbox).await;
    assert_eq!(got.message.as_ref().unwrap_err().bytes, wrong.encode());
    assert_eq!(reader.fetch(&wrong.env.id).await.unwrap(), None);
    got.ack().await.unwrap();

    // A valid pin stamp carries only the role and seat. Both reads agree.
    let pin = Seat::from_key("worker.pin.x.2").unwrap();
    let draft = Draft::new("note.assign", json!({})).from_parts(pin.clone(), "pin");
    let sent = f
        .connect("noter")
        .await
        .send_note_to(&worker, draft)
        .await
        .unwrap();
    let got = next(&mut inbox).await;
    let note = got.message.as_ref().unwrap();
    assert_eq!(note.env.from_seat(), Some(pin));
    assert_eq!(reader.fetch(&sent.id).await.unwrap().as_ref(), Some(note));
    got.ack().await.unwrap();
}

pub async fn checks_explicit_control_recipients(f: &dyn Fixture) {
    let reader = f.connect("seat-host").await;
    let sender = f.connect("noter").await;
    let seat = Seat::Control {
        name: "desk_a".into(),
    };
    let filters = seat.note_filters().unwrap();
    let mut inbox = reader.consume("desk", &filters).await.unwrap();
    let note = || {
        let (env, body) = Draft::new("note.assign", json!({})).stamp("noter", f.clock());
        Message {
            env,
            body,
            place: Place::new("NOTE", 0),
        }
    };
    for subject in &filters {
        let mut wrong = note();
        wrong.env.to = Some("desk_b".into());
        f.inject_note(subject, &wrong).await;
        let got = next(&mut inbox).await;
        assert_eq!(got.message.as_ref().unwrap_err().bytes, wrong.encode());
        assert_eq!(reader.fetch(&wrong.env.id).await.unwrap(), None);
        // A duplicate proves the ID was indexed even though fetch refused the subject.
        let retry = Draft::new("note.assign", json!({})).id(wrong.env.id);
        let receipt = sender.send_note_to(&seat, retry).await.unwrap();
        assert!(receipt.duplicate);
        assert_eq!(&receipt.place, got.place());
        got.ack().await.unwrap();
    }

    // The bridge also accepts a control note addressed by the subject alone.
    let implicit = note();
    f.inject_note("note.control.desk_5fa", &implicit).await;
    let got = next(&mut inbox).await;
    let read = got.message.as_ref().unwrap();
    assert_eq!(read.env, implicit.env);
    assert_eq!(
        reader.fetch(&implicit.env.id).await.unwrap().as_ref(),
        Some(read)
    );
    got.ack().await.unwrap();
}

pub async fn refuses_bad_seat_stamps(f: &dyn Fixture) {
    let sender = f.connect("noter").await;
    let worker = Seat::from_key("worker.impl.x.1").unwrap();
    let control = Seat::from_key("control.a").unwrap();
    let bad = Seat::Worker {
        role: "other".into(),
        repo: "x".into(),
        issue: 1,
    };
    let note = || Draft::new("note.assign", json!({}));
    let stamped = || note().from_parts(worker.clone(), "implementor");
    let mut no_model = stamped();
    no_model.account = Some("a".into());
    let mut no_account = stamped();
    no_account.model = Some("m".into());
    let mut no_role = stamped();
    no_role.role = None;
    let pin = Seat::from_key("worker.pin.x.1").unwrap();
    for draft in [
        no_role,
        note().from_parts(pin, "pin").binding("a", "m"),
        stamped().from_seat("a", "designer"),
        note().from_parts(control.clone(), "designer"),
        note().from_parts(bad.clone(), "implementor"),
        no_model,
        no_account,
        stamped().binding("A", "m"),
        stamped().binding("a", "bad model"),
        stamped().binding("a".repeat(33), "m"),
        stamped().binding("a", "m".repeat(129)),
    ] {
        let (mut env, body) = draft.clone().stamp("noter", f.clock());
        env.to = Some("a".into());
        assert!(env.check().is_err(), "{env:?}");
        let bytes = serde_json::to_vec(&json!({"env":env, "body":body})).unwrap();
        assert!(Message::decode(&bytes, Place::new("NOTE", 1)).is_err());
        let sent = sender.send_note_to(&control, draft).await;
        assert!(matches!(sent, Err(HubError::Invalid(_))), "{sent:?}");
    }
    assert!(matches!(
        sender.send_note_to(&bad, note()).await,
        Err(HubError::Invalid(_))
    ));
    assert!(matches!(
        sender.send_note_to(&worker, event("evt.x.y", 1)).await,
        Err(HubError::Invalid(_))
    ));
    let (mut env, _) = note().stamp("noter", f.clock());
    for (name, parts) in [(Some("a".into()), worker), (None, control), (None, bad)] {
        env.to = name;
        env.to_parts = Some(parts.into());
        assert!(env.check().is_err());
        let bytes = serde_json::to_vec(&json!({"env":env, "body":{}})).unwrap();
        assert!(Message::decode(&bytes, Place::new("NOTE", 1)).is_err());
    }
}

pub async fn answers_a_request(f: &dyn Fixture) {
    let asker = f.connect("asker").await;
    let unit = f.connect("answerer").await;
    let until = f.clock().now() + chrono::Duration::seconds(30);
    let mut taken = unit.requests("answerer").await.unwrap();
    assert_eq!(unit.host(), None);
    let ask = asker.request(
        Draft::new("req.answerer.add", json!({ "a": 2 })).host("h-1"),
        until,
    );
    let serve = async {
        let got = next(&mut taken).await;
        let m = got.message.as_ref().unwrap().clone();
        assert_eq!(m.env.until, Some(until));
        assert_eq!(m.env.host.as_deref(), Some("h-1"));
        assert_eq!(m.env.sender, "asker");
        let sum = m.body["a"].as_u64().unwrap() + 1;
        // Only the unit answers, and its reply names the request.
        let stranger = f.connect("stranger").await;
        let named = json!({ "id": m.env.id, "state": "done" });
        assert!(matches!(
            stranger.answer(&m, named).await,
            Err(HubError::Denied { .. })
        ));
        let other = json!({ "id": "another", "state": "done" });
        assert!(matches!(
            unit.answer(&m, other).await,
            Err(HubError::Invalid(_))
        ));
        let body = json!({ "id": m.env.id, "state": "done", "value": sum });
        unit.answer(&m, body).await.unwrap();
        got.ack().await.unwrap();
        m.env.id
    };
    let (answer, id) = tokio::join!(ask, serve);
    let Answer::Reply(reply) = answer.unwrap() else {
        panic!("no reply")
    };
    assert_eq!(reply.env.kind, "reply.answerer.add");
    assert_eq!(reply.body, json!({ "id": id, "state": "done", "value": 3 }));
    assert_eq!(reply.env.sender, "answerer");
}

/// The kit's own refusal as late (hgl-ai#3236): `answer` stores it only where the subject
/// holds no reply. One given again, `repeated`, and one for another reason replace.
pub async fn answers_first_only_where_none(f: &dyn Fixture) {
    let asker = f.connect("asker").await;
    let unit = f.connect("answerer").await;
    let until = f.clock().now() + chrono::Duration::seconds(30);
    let mut taken = unit.requests("answerer").await.unwrap();
    let late = || Reply::refused(crate::way::LATE);
    for (id, first) in [
        ("late-first", late()),
        ("done-first", Reply::done()),
        ("conditional-first", Reply::value(json!("first data"))),
    ] {
        let draft = || Draft::new("req.answerer.add", json!({ "a": 7 })).id(id);
        let ask = asker.request(draft(), until);
        let serve = async {
            let got = next(&mut taken).await;
            let m = got.message.as_ref().unwrap().clone();
            if id == "conditional-first" {
                unit.answer_if_empty(&m, first.body(id)).await.unwrap();
                // Always give the asker a reply, even if the conditional write is broken.
                unit.answer(&m, late().body(id)).await.unwrap();
            } else {
                unit.answer(&m, first.body(id)).await.unwrap();
            }
            (m, got)
        };
        let (answer, (m, got)) = tokio::join!(ask, serve);
        assert_eq!(reply(answer).body, first.body(id));
        for (next, kept) in [
            (Reply::done(), false),
            // It holds one: a refusal as late that comes after it is not stored.
            (late(), true),
            (late().repeated(), false),
            (late(), true),
            (Reply::refused("late"), false),
            (late(), true),
        ] {
            let before = reply(asker.request(draft(), until).await).body;
            unit.answer(&m, next.body(id)).await.unwrap();
            let after = reply(asker.request(draft(), until).await).body;
            let want = if kept { before } else { next.body(id) };
            assert_eq!(after, want, "{next:?}");
        }
        // Both conditional forms preserve the answer that is there.
        let before = reply(asker.request(draft(), until).await).body;
        assert!(unit.answer_first(&m, late().body(id)).await.unwrap());
        let after = reply(asker.request(draft(), until).await).body;
        assert_eq!(after, before);
        unit.answer_if_empty(&m, Reply::value(json!("new data")).body(id))
            .await
            .unwrap();
        assert_eq!(reply(asker.request(draft(), until).await).body, before);
        let replacement = Reply::value(json!("replacement")).body(id);
        unit.replace_reply(&m.reply_target().unwrap(), replacement.clone())
            .await
            .unwrap();
        assert_eq!(reply(asker.request(draft(), until).await).body, replacement);
        // Kept until now: a retry joins a request that is not yet acknowledged.
        got.ack().await.unwrap();
    }
}

pub async fn answers_once_per_record(f: &dyn Fixture) {
    let asker = f.connect("asker").await;
    let unit = f.connect("answerer").await;
    let until = || f.clock().now() + chrono::Duration::minutes(1);
    for id in ["old-refusal", "slow-first"] {
        let ask = || Draft::new("req.answerer.add", json!({"a": 7})).id(id);
        let value = |v: &str| Reply::value(json!(v)).body(id);
        let mut requests = unit.requests("answerer").await.unwrap();
        let stored = f.clock().now();
        let expired = asker.request(ask(), stored).await.unwrap();
        assert_eq!(expired, Answer::NoAnswer { id: id.into() });
        let delivery = next(&mut requests).await;
        let first = delivery.message.as_ref().unwrap().clone();
        f.clock().advance(chrono::Duration::seconds(1));
        if id == "old-refusal" {
            let late = Reply::refused(crate::way::LATE).body(id);
            unit.answer(&first, late.clone()).await.unwrap();
            unit.answer_once(&first, value("duplicate")).await.unwrap();
            assert_eq!(reply(asker.request(ask(), until()).await).body, late);
        }
        delivery.ack().await.unwrap();
        drop(requests);
        f.expire_requests(stored).await;

        let mut requests = unit.requests("answerer").await.unwrap();
        let serve = async {
            let delivery = next(&mut requests).await;
            let second = delivery.message.as_ref().unwrap();
            assert!(second.place.seq > first.place.seq);
            assert_eq!(second.env.reply, first.env.reply);
            if id == "old-refusal" {
                // Even on a newer record a late refusal must leave the subject alone.
                unit.answer_once(second, Reply::refused(crate::way::LATE).body(id))
                    .await
                    .unwrap();
            }
            unit.answer_once(second, value("second")).await.unwrap();
            unit.answer_once(second, value("duplicate")).await.unwrap();
            unit.answer_once(&first, value("delayed")).await.unwrap();
            delivery
        };
        let (answer, delivery) = tokio::join!(asker.request(ask(), until()), serve);
        assert_eq!(reply(answer).body, value("second"));
        assert_eq!(
            reply(asker.request(ask(), until()).await).body,
            value("second")
        );
        delivery.ack().await.unwrap();
        // An acknowledgement removes the work, but the duplicate receipt
        // still points at the same reply. No reader handles this retry.
        drop(requests);
        assert_eq!(
            reply(asker.request(ask(), until()).await).body,
            value("second")
        );
        let second = delivery.message.as_ref().unwrap();
        unit.replace_reply(&second.reply_target().unwrap(), value("replacement"))
            .await
            .unwrap();
        unit.answer_once(second, value("duplicate")).await.unwrap();
        assert_eq!(
            reply(asker.request(ask(), until()).await).body,
            value("replacement")
        );
    }
}

/// A pass of the first record delayed until the original id expires
/// must not consume the pass of the second record under the same id.
async fn forwards_each_request_record(f: &dyn Fixture) {
    let asker = f.connect("asker").await;
    let router = f.connect("per-host.host-a").await;
    let host = f.connect("per-host.host-b").await;
    let id = "delayed-pass";
    let ask = || Draft::new("req.per-host.work.item", json!({})).id(id);
    let stored = f.clock().now();
    let mut shared = router.requests("per-host").await.unwrap();
    assert!(matches!(
        asker.request(ask(), stored).await.unwrap(),
        Answer::NoAnswer { .. }
    ));
    let delivery = next(&mut shared).await;
    let first = delivery.message.as_ref().unwrap().clone();
    delivery.ack().await.unwrap();
    drop(shared);
    f.expire_requests(stored).await;

    let mut copies = host.addressed_requests("per-host").await.unwrap();
    let delayed = router.pass(&first, "host-b").await.unwrap();
    let copy = next(&mut copies).await;
    assert_eq!(copy.place(), &delayed.place);
    host.answer_once(
        copy.message.as_ref().unwrap(),
        Reply::value(json!("first")).body(id),
    )
    .await
    .unwrap();
    copy.ack().await.unwrap();

    let mut shared = router.requests("per-host").await.unwrap();
    let until = f.clock().now() + chrono::Duration::minutes(1);
    let serve = async {
        let original = next(&mut shared).await;
        let second = original.message.as_ref().unwrap();
        assert!(second.place.seq > first.place.seq);
        let sent = router.pass(second, "host-b").await.unwrap();
        assert!(!sent.duplicate);
        assert_ne!(sent.place, delayed.place);
        let retry = router.pass(second, "host-b").await.unwrap();
        assert!(retry.duplicate);
        assert_eq!(retry.place, sent.place);
        original.ack().await.unwrap();
        let copy = next(&mut copies).await;
        assert_eq!(copy.place(), &sent.place);
        let passed = copy.message.as_ref().unwrap();
        assert_eq!(passed.env.origin, Some(second.place.seq));
        host.answer_once(passed, Reply::value(json!("second")).body(id))
            .await
            .unwrap();
        copy.ack().await.unwrap();
    };
    let (answer, ()) = tokio::join!(asker.request(ask(), until), serve);
    assert_eq!(reply(answer).body["value"], "second");
    assert_eq!(
        reply(asker.request(ask(), until).await).body["value"],
        "second"
    );
}

/// Hosts are upgraded one after the other, so an older program answers, passes and has
/// saved targets beside this one. It writes no request sequence.
async fn hears_older_programs(f: &dyn Fixture) {
    let asker = f.connect("asker").await;
    let unit = f.connect("answerer").await;
    let until = || f.clock().now() + chrono::Duration::minutes(1);
    let value = |id: &str, v: &str| Reply::value(json!(v)).body(id);
    let legacy_reply = async |target: &ReplyTarget, body: Value| {
        let unit = crate::hub::unit_of(&target.kind).unwrap_or("answerer");
        let (env, body) =
            Draft::new(crate::hub::reply_kind(&target.kind), body).stamp(unit, f.clock());
        let place = Place::new("", 0);
        let reply = Message { env, body, place };
        f.inject_reply(target.subject(), &target.binding, &reply)
            .await;
    };

    // Its reply, and one to a target that it saved.
    for id in ["older-reply", "older-target"] {
        let ask = || Draft::new("req.answerer.add", json!({"a": 7})).id(id);
        let mut requests = unit.requests("answerer").await.unwrap();
        let serve = async {
            let delivery = next(&mut requests).await;
            let request = delivery.message.as_ref().unwrap();
            let target = request.reply_target().unwrap();
            if id == "older-reply" {
                legacy_reply(&target, value(id, "older")).await;
                // Given again to this program, the record has its answer.
                unit.answer_once(request, value(id, "newer")).await.unwrap();
            } else {
                let mut saved = serde_json::to_value(&target).unwrap();
                assert!(saved.as_object_mut().unwrap().remove("origin").is_some());
                let saved: ReplyTarget = serde_json::from_value(saved).unwrap();
                unit.replace_reply(&saved, value(id, "older"))
                    .await
                    .unwrap();
            }
            delivery.ack().await.unwrap();
        };
        let (answer, ()) = tokio::join!(asker.request(ask(), until()), serve);
        assert_eq!(reply(answer).body, value(id, "older"));
        let again = asker.request(ask(), until()).await;
        assert_eq!(reply(again).body, value(id, "older"));
    }

    // Its late reply to a record is not one to other content under the id.
    let id = "older-content";
    let stored = f.clock().now();
    let mut requests = unit.requests("answerer").await.unwrap();
    let ask = |n: u32| Draft::new("req.answerer.add", json!({"a": n})).id(id);
    let expired = asker.request(ask(7), stored).await.unwrap();
    assert_eq!(expired, Answer::NoAnswer { id: id.into() });
    let delivery = next(&mut requests).await;
    let target = delivery.message.as_ref().unwrap().reply_target().unwrap();
    delivery.ack().await.unwrap();
    drop(requests);
    f.clock().advance(chrono::Duration::seconds(1));
    legacy_reply(&target, value(id, "older")).await;
    f.expire_requests(stored).await;
    let other = asker.request(ask(8), until()).await;
    assert!(matches!(other, Err(HubError::Invalid(_))), "{other:?}");
    // The second record is done with: no later test is given it.
    let mut requests = unit.requests("answerer").await.unwrap();
    next(&mut requests).await.ack().await.unwrap();
    drop(requests);

    // Its pass, under an id whose earlier record has a reply with its sequence.
    let id = "older-pass";
    let ask = || Draft::new("req.per-host.work.item", json!({})).id(id);
    let router = f.connect("per-host.host-a").await;
    let host = f.connect("per-host.host-b").await;
    let stored = f.clock().now();
    let mut shared = router.requests("per-host").await.unwrap();
    let expired = asker.request(ask(), stored).await.unwrap();
    assert_eq!(expired, Answer::NoAnswer { id: id.into() });
    let first = next(&mut shared).await;
    f.clock().advance(chrono::Duration::seconds(1));
    let request = first.message.as_ref().unwrap();
    router.answer(request, value(id, "first")).await.unwrap();
    first.ack().await.unwrap();
    drop(shared);
    f.expire_requests(stored).await;

    let mut shared = router.requests("per-host").await.unwrap();
    let mut copies = host.addressed_requests("per-host").await.unwrap();
    f.clock().advance(chrono::Duration::milliseconds(1));
    let serve = async {
        let original = next(&mut shared).await;
        let pass = original.message.as_ref().unwrap().to_host("host-b");
        let pass = pass.unwrap();
        let place = f.inject(&pass.env.request_subject(), pass.encode()).await;
        original.ack().await.unwrap();
        let copy = next(&mut copies).await;
        assert_eq!(copy.place(), &place);
        let passed = copy.message.as_ref().unwrap();
        assert_eq!(passed.env.origin, None);
        // The first record's reply does not count as one to this pass. Its own does.
        for v in ["second", "duplicate"] {
            host.answer_once(passed, value(id, v)).await.unwrap();
        }
        copy.ack().await.unwrap();
    };
    let (answer, ()) = tokio::join!(asker.request(ask(), until()), serve);
    assert_eq!(reply(answer).body, value(id, "second"));
    // The first record given again does not undo the later reply, which has no sequence.
    router
        .answer_once(request, value(id, "delayed"))
        .await
        .unwrap();
    let again = asker.request(ask(), until()).await;
    assert_eq!(reply(again).body, value(id, "second"));

    // Mixed-version router retry after a lost ack: an older router seeds the legacy
    // `pass:<kind>:<id>` key without sequence or acceptance time and stops before ack,
    // then an upgraded router takes the redelivered original and passes it with the
    // sequence-tagged ID. Both copies reach the destination; `answer_once` preserves
    // the first reply in either order, even when the untagged reply predates the new
    // pass copy, without blocking a later record under the same ID.
    let legacy_pass = async |req: &Message, host: &str| {
        let pass = req.to_host(host).unwrap();
        let key = format!("pass:{}:{}", pass.env.kind, pass.env.id);
        f.inject_request_with_id(
            &pass.env.request_subject(),
            &pass.env.id,
            &key,
            pass.encode(),
        )
        .await
    };
    let pass_and_answer = async |original: Delivery, copies: &mut Deliveries, body: Value| {
        let req = original.message.as_ref().unwrap();
        let sent = router.pass(req, "host-b").await.unwrap();
        assert!(!sent.duplicate);
        original.ack().await.unwrap();
        let copy = next(copies).await;
        assert_eq!(copy.place(), &sent.place);
        let passed = copy.message.as_ref().unwrap();
        assert_eq!(passed.env.origin, Some(req.place.seq));
        assert_eq!(passed.env.origin_accepted_at, req.accepted_at());
        host.answer_once(passed, body).await.unwrap();
        copy.ack().await.unwrap();
    };
    let long_until = || f.clock().now() + chrono::Duration::minutes(10);
    for (id, old_before_retry) in [
        ("older-pass-retry-old-first", true),
        ("older-pass-retry-new-first", false),
    ] {
        let ask = || Draft::new("req.per-host.work.item", json!({})).id(id);
        let stored = f.clock().now();
        let serve = async {
            let original = next(&mut shared).await;
            let orig_place = original.place().clone();
            let req = original.message.as_ref().unwrap();
            let old_sent = legacy_pass(req, "host-b").await;
            assert!(!old_sent.duplicate);
            let old_dup = legacy_pass(req, "host-b").await;
            assert!(old_dup.duplicate && old_dup.place == old_sent.place);
            // Lost ack on the old router: the original is redelivered.
            original.nak(Duration::ZERO).await.unwrap();

            let mut old_copy = None;
            if old_before_retry {
                // Host B answers the legacy pass at t=1, before the upgraded router retries.
                f.clock().advance(chrono::Duration::seconds(1));
                let copy = next(&mut copies).await;
                assert_eq!(copy.place(), &old_sent.place);
                let old_msg = copy.message.as_ref().unwrap();
                assert_eq!(old_msg.env.origin, None);
                assert_eq!(old_msg.env.origin_accepted_at, None);
                host.answer_once(old_msg, value(id, "old")).await.unwrap();
                copy.ack().await.unwrap();
                f.clock().advance(chrono::Duration::seconds(299));
            } else {
                f.clock().advance(chrono::Duration::seconds(300));
            }

            // Upgraded router receives the redelivered original at t=300 and passes it.
            let redelivered = next(&mut shared).await;
            assert_eq!(redelivered.place(), &orig_place);
            let req = redelivered.message.as_ref().unwrap();
            let new_sent = router.pass(req, "host-b").await.unwrap();
            assert!(!new_sent.duplicate);
            assert_ne!(new_sent.place, old_sent.place);
            let new_dup = router.pass(req, "host-b").await.unwrap();
            assert!(new_dup.duplicate && new_dup.place == new_sent.place);
            redelivered.ack().await.unwrap();

            let new_copy = if old_before_retry {
                next(&mut copies).await
            } else {
                let first_copy = next(&mut copies).await;
                let second_copy = next(&mut copies).await;
                if first_copy.place() == &old_sent.place {
                    old_copy = Some(first_copy);
                    second_copy
                } else {
                    old_copy = Some(second_copy);
                    first_copy
                }
            };
            assert_eq!(new_copy.place(), &new_sent.place);
            let new_msg = new_copy.message.as_ref().unwrap();
            assert_eq!(new_msg.env.origin, Some(orig_place.seq));
            assert_eq!(new_msg.env.origin_accepted_at, req.accepted_at());
            // When `old_before_retry`, the untagged reply at t=1 predates the pass copy
            // at t=300, but postdates the original record at t=0 with matching binding,
            // so `answer_once` preserves "old".
            host.answer_once(new_msg, value(id, "new")).await.unwrap();
            new_copy.ack().await.unwrap();
            if let Some(old_copy) = old_copy {
                let old_msg = old_copy.message.as_ref().unwrap();
                assert_eq!(old_msg.env.origin, None);
                host.answer_once(old_msg, value(id, "old")).await.unwrap();
                old_copy.ack().await.unwrap();
            }
        };
        let want = if old_before_retry { "old" } else { "new" };
        let (answer, ()) = tokio::join!(asker.request(ask(), long_until()), serve);
        assert_eq!(reply(answer).body, value(id, want));
        let again = asker.request(ask(), long_until()).await;
        assert_eq!(reply(again).body, value(id, want));

        if old_before_retry {
            // After the original's duplicate window expires, a new record under the same ID
            // still supersedes that untagged reply.
            drop(shared);
            drop(copies);
            f.expire_requests(stored).await;
            shared = router.requests("per-host").await.unwrap();
            copies = host.addressed_requests("per-host").await.unwrap();
            let serve = async {
                let original = next(&mut shared).await;
                pass_and_answer(original, &mut copies, value(id, "later")).await;
            };
            let (answer, ()) = tokio::join!(asker.request(ask(), long_until()), serve);
            // The first ask can read the untagged legacy reply before `host` supersedes it;
            // once `host` answers the later record, retries read "later".
            let first_body = reply(answer).body;
            assert!(
                first_body == value(id, "old") || first_body == value(id, "later"),
                "{first_body:?}"
            );
            let again = asker.request(ask(), long_until()).await;
            assert_eq!(reply(again).body, value(id, "later"));
        }
    }

    // Different bodies reusing the same ID after A's duplicate window expires:
    // 1. Delayed untagged legacy reply for A arriving at t=1 after B (t=0) and before B's
    //    pass (t=300) must not suppress B's answer.
    // 2. Reverse ordering: B gets an untagged reply via a legacy pass, and a delayed
    //    `answer_once` for tagged A must leave B's untagged reply in place.
    let expire_first = async |id: &str, mut shared: Deliveries, copies: Deliveries| {
        let ask_a = Draft::new("req.per-host.work.item", json!({"n": 1})).id(id);
        let stored = f.clock().now();
        assert_eq!(
            asker
                .request(ask_a, stored - chrono::Duration::seconds(1))
                .await
                .unwrap(),
            Answer::NoAnswer { id: id.into() }
        );
        let first = next(&mut shared).await;
        let msg = first.message.as_ref().unwrap().clone();
        first.ack().await.unwrap();
        drop(shared);
        drop(copies);
        f.expire_requests(stored).await;
        let shared = router.requests("per-host").await.unwrap();
        let copies = host.addressed_requests("per-host").await.unwrap();
        (msg, shared, copies)
    };

    let id = "older-pass-other-content";
    let ask_b = || Draft::new("req.per-host.work.item", json!({"n": 2})).id(id);
    let (req_a, mut shared, mut copies) = expire_first(id, shared, copies).await;
    let target_a = req_a.reply_target().unwrap();
    // Accept B at t=0 (after A's duplicate window).
    assert_eq!(
        asker
            .request(ask_b(), f.clock().now() - chrono::Duration::seconds(1))
            .await
            .unwrap(),
        Answer::NoAnswer { id: id.into() }
    );
    let original_b = next(&mut shared).await;
    // Delayed untagged legacy reply for A arrives at t=1.
    f.clock().advance(chrono::Duration::seconds(1));
    legacy_reply(&target_a, value(id, "A")).await;
    // B is passed at t=300; its `origin_accepted_at` is t=0 <= t=1, so only the
    // binding check distinguishes A's reply from an answer to B.
    f.clock().advance(chrono::Duration::seconds(299));
    pass_and_answer(original_b, &mut copies, value(id, "B")).await;
    let again = asker.request(ask_b(), long_until()).await;
    assert_eq!(reply(again).body, value(id, "B"));

    let id = "older-pass-other-content-reverse";
    let ask_b = || Draft::new("req.per-host.work.item", json!({"n": 2})).id(id);
    let (req_a, mut shared, mut copies) = expire_first(id, shared, copies).await;
    let serve = async {
        let original_b = next(&mut shared).await;
        let req_b = original_b.message.as_ref().unwrap();
        let sent_b = legacy_pass(req_b, "host-b").await;
        assert!(!sent_b.duplicate);
        original_b.ack().await.unwrap();
        let copy_b = next(&mut copies).await;
        assert_eq!(copy_b.place(), &sent_b.place);
        let passed_b = copy_b.message.as_ref().unwrap();
        assert_eq!(passed_b.env.origin, None);
        host.answer_once(passed_b, value(id, "B")).await.unwrap();
        copy_b.ack().await.unwrap();
    };
    let (answer, ()) = tokio::join!(asker.request(ask_b(), long_until()), serve);
    assert_eq!(reply(answer).body, value(id, "B"));
    router
        .answer_once(&req_a, value(id, "delayed-A"))
        .await
        .unwrap();
    let again = asker.request(ask_b(), long_until()).await;
    assert_eq!(reply(again).body, value(id, "B"));
}

pub async fn rejects_malformed_binding_without_replacing_reply(f: &dyn Fixture) {
    let asker = f.connect("asker").await;
    let unit = f.connect("answerer").await;
    let id = "malformed-binding";
    let until = f.clock().now() + chrono::Duration::seconds(30);
    let draft = || Draft::new("req.answerer.add", json!({})).id(id);
    let prior = Reply::value(json!("prior reply")).body(id);
    let mut requests = unit.requests("answerer").await.unwrap();
    let publish = async {
        let delivery = next(&mut requests).await;
        let request = delivery.message.as_ref().unwrap();
        unit.answer(request, prior.clone()).await.unwrap();
        (request.reply_target().unwrap(), delivery)
    };
    let (answer, (target, delivery)) = tokio::join!(asker.request(draft(), until), publish);
    assert_eq!(reply(answer).body, prior);

    let mut too_long = target.clone();
    too_long.binding.push('0');
    let mut malformed = target;
    malformed.binding.replace_range(..1, "g");
    for forged in [too_long, malformed] {
        assert!(matches!(
            unit.replace_reply(&forged, Reply::done().body(id)).await,
            Err(HubError::Invalid(_))
        ));
        assert_eq!(reply(asker.request(draft(), until).await).body, prior);
    }
    delivery.ack().await.unwrap();
}

pub async fn saved_reply_targets_outlive_their_requests(f: &dyn Fixture) {
    let asker = f.connect("asker").await;
    let stranger = f.connect("stranger").await;
    let mut about = About {
        repo: Some("demo".into()),
        issue: Some(7),
        ..Default::default()
    };
    about
        .extra
        .insert("extension".into(), json!("request only"));
    for (forward, id, kind, reader) in [
        (false, "saved-direct", "req.answerer.add", "answerer"),
        (
            true,
            "saved-forwarded",
            "req.per-host.work.item",
            "per-host.host-a",
        ),
    ] {
        let first = f.connect(reader).await;
        let mut requests = first
            .requests(crate::hub::unit_of(kind).unwrap())
            .await
            .unwrap();
        let draft = Draft::new(kind, json!({ "a": 3 }))
            .id(id)
            .about(about.clone());
        let ask = asker.request(draft, f.clock().now() + chrono::Duration::seconds(30));
        let replace = async {
            let direct = next(&mut requests).await;
            let (unit, delivery) = if forward {
                let host = "host-b";
                let sent = first
                    .pass(direct.message.as_ref().unwrap(), host)
                    .await
                    .unwrap();
                direct.ack().await.unwrap();
                let unit = f.connect("per-host.host-b").await;
                let mut forwarded = unit.requests("per-host").await.unwrap();
                let delivery = next(&mut forwarded).await;
                assert_eq!(delivery.place(), &sent.place);
                (unit, delivery)
            } else {
                (first, direct)
            };
            let request = delivery.message.as_ref().unwrap();
            assert_eq!(request.env.about.as_ref(), Some(&about));
            let mut no_route = request.clone();
            no_route.env.reply = None;
            assert!(matches!(no_route.reply_target(), Err(HubError::NoRoute(_))));
            let saved = request.reply_target().unwrap();
            let bytes = serde_json::to_vec(&saved).unwrap();
            let target: ReplyTarget = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(target.id(), id);
            assert_eq!(Some(target.subject()), request.env.reply.as_deref());
            f.remove(delivery.place()).await;

            let body = Reply::value(json!("saved reply")).body(id);
            assert!(matches!(
                unit.replace_reply(&target, Reply::done().body("other"))
                    .await,
                Err(HubError::Invalid(_))
            ));
            assert!(matches!(
                stranger.replace_reply(&target, body.clone()).await,
                Err(HubError::Denied { .. })
            ));
            let mut forged = target.clone();
            forged.subject.push_str(".wrong");
            assert!(matches!(
                unit.replace_reply(&forged, body.clone()).await,
                Err(HubError::Invalid(_))
            ));
            unit.replace_reply(&target, body.clone()).await.unwrap();
            body
        };
        let (answer, expected) = tokio::join!(ask, replace);
        let answer = reply(answer);
        assert_eq!(answer.body, expected);
        let shown = answer.env.about.unwrap();
        assert_eq!(shown.repo, about.repo);
        assert_eq!(shown.issue, about.issue);
        assert!(shown.extra.is_empty());
    }
}

struct Intake(tokio::sync::mpsc::UnboundedSender<Message>);

#[async_trait]
impl Unit for Intake {
    async fn request(&self, _: &Ctx, msg: &Message) -> Reply {
        self.0.send(msg.clone()).unwrap();
        Reply::value(json!({}))
    }
}

/// A retry joins the retained record. Return the batch to the same reader,
/// a reopened reader and finally a service running the request handler.
pub async fn keeps_request_intake(f: &dyn Fixture) {
    let clock = f.clock();
    let asker = f.connect("asker").await;
    let open = async || f.connect("intake").await.requests("intake").await.unwrap();
    let mut requests = open().await;
    let start = crate::clock::whole_second_up(clock.now());
    let until = start + chrono::Duration::minutes(1);
    let ask = |id: &str| Draft::new("req.intake.x", json!({})).id(id);
    let mut batch = Vec::new();
    let mut first = Vec::new();
    // Two in the same second, then the sender clock steps back.
    for (id, ms) in [("intake-c", 250), ("intake-b", 250), ("intake-a", -1000)] {
        clock.set(start + chrono::Duration::milliseconds(ms));
        let got = tokio::select! {
            r = asker.request(ask(id), until) => panic!("ended before delivery: {r:?}"),
            got = next(&mut requests) => got,
        };
        let m = got.message.as_ref().unwrap();
        assert_eq!(got.delivered, 1);
        assert_eq!(m.env.id, id);
        assert_eq!(m.place.stream, crate::hub::memory::REQUESTS);
        f.check_request_time(m).await;
        // Its stream holds the request now, and still it is not read by place.
        let refused = asker.read_at(&m.place).await;
        assert!(matches!(refused, Err(HubError::Invalid(_))), "{refused:?}");
        first.push(m.clone());
        batch.push(got);
        if id == "intake-c" {
            // The immediate deadline lets the retry finish publishing before
            // the next distinct request. A second record would arrive next.
            clock.set(start + chrono::Duration::seconds(2));
            let retry = asker.request(ask(id), clock.now()).await.unwrap();
            assert_eq!(retry, Answer::NoAnswer { id: id.into() });
        }
    }
    assert_eq!(first[0].env.time, first[1].env.time);
    assert!(first[1].env.time > first[2].env.time);
    assert!(first.windows(2).all(|w| w[0].place.seq < w[1].place.seq));
    let check = |m: &Message, original: &Message| {
        assert_eq!(m.place, original.place);
        assert_eq!(m.accepted_at(), original.accepted_at());
        assert_eq!(m.env, original.env);
    };
    clock.set(start + chrono::Duration::seconds(5));
    for count in [2, 3] {
        for d in batch.drain(..) {
            d.nak(Duration::ZERO).await.unwrap();
        }
        if count == 3 {
            drop(requests);
            clock.advance(chrono::Duration::seconds(5));
            requests = open().await;
        }
        for original in &first {
            let again = next(&mut requests).await;
            assert_eq!(again.delivered, count);
            check(again.message.as_ref().unwrap(), original);
            batch.push(again);
        }
    }
    drop(requests);
    clock.advance(chrono::Duration::seconds(5));
    for d in batch {
        d.nak(Duration::ZERO).await.unwrap();
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut service = Service::new("intake", "v1", f.connect("intake").await)
        .boot(clock.now(), None)
        .started(clock.now())
        .start(Intake(tx))
        .await
        .unwrap();
    for original in &first {
        check(&rx.recv().await.unwrap(), original);
    }
    let status = service.wait(|s| s.settled.len() == first.len()).await;
    assert_eq!(status.answered, ["intake-c", "intake-b", "intake-a"]);
    service.stop().await.unwrap();
}

/// Sets a document once for a request's id, and repeats what it did. The first time, it
/// stops where the request says, its work done, and says that it has. It counts what it
/// is asked.
struct Setter {
    asked: Arc<std::sync::atomic::AtomicUsize>,
    stopped: tokio::sync::mpsc::UnboundedSender<()>,
}

const BEFORE_ITS_ANSWER: &str = "before";
const AFTER_ITS_ANSWER: &str = "after";

#[async_trait]
impl Unit for Setter {
    async fn request(&self, ctx: &Ctx, m: &Message) -> Reply {
        self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let name = format!("doc.answerer.set.{}", m.env.id);
        let reply = Reply::value(json!("set"));
        match ctx.hub.doc_create(&name, json!(1)).await {
            Ok(_) => {}
            Err(HubError::Conflict { .. }) => return reply.repeated(),
            Err(e) => panic!("{e}"),
        }
        if m.body["stop"] == AFTER_ITS_ANSWER {
            ctx.hub.answer(m, reply.body(&m.env.id)).await.unwrap();
        }
        self.stopped.send(()).unwrap();
        std::future::pending().await
    }
}

/// A unit that did a request and stopped before the hub had its answer, or had it
/// acknowledged, is given it again after its `until`: it is asked, and repeats what it
/// did. One first taken after its `until` is refused, and the unit is not asked.
///
/// Each service but the last stops with a request in hand, so that none leaves a pull at
/// the hub that the next request could go to.
pub async fn answers_what_it_did_when_given_again_late(f: &dyn Fixture) {
    let asker = f.connect("asker").await;
    let clock = f.clock();
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tx, mut stopped) = tokio::sync::mpsc::unbounded_channel();
    let start = async || {
        Service::new("answerer", "v1", f.connect("answerer").await)
            .boot(clock.now(), None)
            .started(clock.now())
            .start(Setter {
                asked: asked.clone(),
                stopped: tx.clone(),
            })
            .await
            .unwrap()
    };
    let count = || asked.swap(0, std::sync::atomic::Ordering::SeqCst);
    let late = chrono::Duration::seconds(31);
    let until = || clock.now() + chrono::Duration::seconds(30);
    let mut service = start().await;
    for stop in [BEFORE_ITS_ANSWER, AFTER_ITS_ANSWER] {
        let id = format!("stopped-{stop}");
        let set = || Draft::new("req.answerer.add", json!({ "stop": stop })).id(&id);
        let (first, ()) = tokio::join!(asker.request(set(), until()), async {
            stopped.recv().await.unwrap();
            if stop == BEFORE_ITS_ANSWER {
                clock.advance(late);
            }
        });
        match stop {
            AFTER_ITS_ANSWER => assert_eq!(reply(first).body["value"], "set"),
            _ => assert_eq!(first.unwrap(), Answer::NoAnswer { id: id.clone() }),
        }
        // Another, whose time passes before the unit has it.
        let other = format!("late-{stop}");
        let ask = Draft::new("req.answerer.add", json!({})).id(&other);
        let (none, ()) = tokio::join!(asker.request(ask, until()), async { clock.advance(late) });
        assert_eq!(none.unwrap(), Answer::NoAnswer { id: other.clone() });
        // Its delivery is dropped, unacknowledged, and comes again.
        assert!(service.stop_unless(async {}).await.is_none());
        let name = format!("doc.answerer.set.{id}");
        let before = asker.doc_get(&name).await.unwrap().unwrap();
        service = start().await;
        let mut answered = service.wait(|s| s.settled.len() == 2).await.answered;
        answered.sort();
        assert_eq!((answered, count()), (vec![other, id.clone()], 2));
        // The operator asks again under the id, and reads what was done.
        let answer = reply(asker.request(set(), until()).await);
        assert_eq!(
            answer.body,
            json!({ "id": id, "state": "done", "value": "set", "repeated": true })
        );
        assert_eq!(asker.doc_get(&name).await.unwrap().unwrap(), before);
        count();
    }
    // Another request under its id, which the hub no longer knows as a repeat, is refused
    // in time and late; the first is still asked.
    let again = |stop: &str| {
        let env = json!({ "id": "stopped-after", "kind": "req.answerer.add", "v": 1,
            "time": utc_stamp(clock.now()), "sender": "asker", "until": utc_stamp(until()) });
        serde_json::to_vec(&json!({ "env": env, "body": { "stop": stop } })).unwrap()
    };
    for (stop, wait, asked) in [
        ("changed", chrono::Duration::zero(), 0),
        ("changed", late, 0),
        (AFTER_ITS_ANSWER, late, 1),
    ] {
        let bytes = again(stop);
        clock.advance(wait);
        let place = f.inject("req.answerer.add", bytes).await;
        service.wait(|s| s.settled.contains(&place)).await;
        assert_eq!(count(), asked, "{stop} after {wait}");
    }
    service.stop().await.unwrap();
}

struct Worker;

#[async_trait]
impl Unit for Worker {
    async fn request_host(&self, _: &Ctx, m: &Message) -> crate::hub::Result<Option<String>> {
        assert_eq!(m.env.kind, "req.per-host.work.item");
        assert!(m.env.host.is_none());
        Ok(m.body["owner"].as_str().map(str::to_owned))
    }

    async fn request(&self, ctx: &Ctx, m: &Message) -> Reply {
        assert_eq!(m.env.sender, "asker");
        if let Some(host) = m.env.host.as_deref() {
            assert_eq!(ctx.hub.host(), Some(host));
            assert!(matches!(
                ctx.hub.pass(m, "host-c").await,
                Err(HubError::Invalid(_))
            ));
        }
        Reply::value(m.body.clone())
    }
}

async fn start_worker(f: &dyn Fixture, identity: &str) -> Running {
    start_reader(f, identity, &[]).await
}

/// [`start_worker`], where the requests `read_only` only read.
async fn start_reader(f: &dyn Fixture, identity: &str, read_only: &[&str]) -> Running {
    Service::new("per-host", "v1", f.connect(identity).await)
        .boot(f.clock().now(), Some("Machine-Name"))
        .started(f.clock().now())
        .read_only(read_only)
        .start(Worker)
        .await
        .unwrap()
}

fn reply(answer: crate::hub::Result<Answer>) -> Box<Message> {
    let Answer::Reply(m) = answer.unwrap() else {
        panic!("missing answer")
    };
    m
}

/// A stops after publishing to B. B answers in time, then gets the original
/// after expiry and would now choose C. Neither a late refusal nor a second
/// pass may replace B's answer. Each queue is drained up to a known marker.
pub async fn requests_by_host(f: &dyn Fixture) {
    let asker = f.connect("asker").await;
    let a = f.connect("per-host.host-a").await;
    let deadline = || f.clock().now() + chrono::Duration::seconds(30);
    let work = |id: &str, owner: &str| {
        Draft::new("req.per-host.work.item", json!({"owner": owner})).id(id)
    };
    let cut = work("cut", "host-c");
    let mut shared = a.requests("per-host").await.unwrap();
    let ask = asker.request(cut.clone(), deadline());
    tokio::pin!(ask);
    let original = tokio::select! {
        got = next(&mut shared) => got,
        r = &mut ask => panic!("ended before delivery: {r:?}"),
    };
    drop(shared);
    let m = original.message.as_ref().unwrap();
    assert!(matches!(
        asker.pass(m, "host-b").await,
        Err(HubError::Denied { .. })
    ));
    let sent = a.pass(m, "host-b").await.unwrap();
    assert!(!sent.duplicate);
    let mut b = start_worker(f, "per-host.host-b").await;
    let first = reply(ask.await);
    assert_eq!(first.env.sender, "per-host.host-b");
    assert_eq!(first.body["value"], cut.body);
    f.clock().advance(chrono::Duration::seconds(31));
    original.nak(Duration::ZERO).await.unwrap();
    let status = b.wait(|s| s.settled.contains(original.place())).await;
    assert_eq!(status.passed, [(original.place().clone(), sent.place)]);
    assert_eq!(status.answered, ["cut"]);
    let retained = reply(asker.request(cut.clone(), deadline()).await);
    assert!(first.accepted_at().is_some());
    assert_eq!(retained.accepted_at(), first.accepted_at());
    assert_eq!(retained, first);
    assert!(matches!(
        asker.request(cut.host("host-c"), deadline()).await,
        Err(HubError::Invalid(_))
    ));

    // A live shared request taken by B, passed by the service and answered by A.
    let forward = work("forward", "host-a");
    let take = async {
        b.wait(|s| s.passed.len() == 2).await;
        start_worker(f, "per-host.host-a").await
    };
    let (answer, mut a) = tokio::join!(asker.request(forward.clone(), deadline()), take);
    let answer = reply(answer);
    assert_eq!(answer.env.sender, "per-host.host-a");
    assert_eq!(answer.body["value"], forward.body);
    assert_eq!(reply(asker.request(forward, deadline()).await), answer);

    let named = work("named", "host-c").host("host-b");
    let answer = reply(asker.request(named.clone(), deadline()).await);
    assert_eq!(answer.env.sender, "per-host.host-b");
    assert_eq!(answer.body["value"], named.body);
    assert!(matches!(
        asker.request(named.host("host-c"), deadline()).await,
        Err(HubError::Invalid(_))
    ));
    let any = Draft::new("req.per-host.work.item", json!({})).id("any");
    let winner = reply(asker.request(any, deadline()).await);
    assert!(matches!(
        winner.env.sender.as_str(),
        "per-host.host-a" | "per-host.host-b"
    ));
    for kind in ["health", "override"] {
        let kit = Draft::new(format!("req.per-host.{kind}"), json!({}))
            .id(kind)
            .host("host-b");
        let r = reply(asker.request(kit, deadline()).await);
        assert_eq!(r.env.sender, "per-host.host-b");
        assert_eq!(
            r.body["state"],
            if kind == "health" { "done" } else { "refused" }
        );
    }

    // C is down. Its request remains on the queue past the asker's deadline.
    let absent = work("absent", "host-a").host("host-c");
    let ask = asker.request(absent.clone(), deadline());
    let advance = async { f.clock().advance(chrono::Duration::seconds(31)) };
    let (no, ()) = tokio::join!(ask, advance);
    assert_eq!(
        no.unwrap(),
        Answer::NoAnswer {
            id: "absent".into()
        }
    );
    let mut c = start_worker(f, "per-host.host-c").await;
    let late = reply(asker.request(absent, deadline()).await);
    assert_eq!(late.env.sender, "per-host.host-c");
    assert!(late.body["reason"].as_str().unwrap().starts_with("late"));
    assert_eq!(
        c.wait(|s| !s.answered.is_empty()).await.answered,
        ["absent"]
    );
    let last_a = if winner.env.sender == "per-host.host-a" {
        "any"
    } else {
        "forward"
    };
    a.wait(|s| s.answered.iter().any(|id| id == last_a)).await;
    b.wait(|s| s.answered.iter().any(|id| id == "override"))
        .await;
    let answered = [a.status().answered, b.status().answered].concat();
    for id in ["any", "named", "cut", "forward", "health", "override"] {
        assert_eq!(
            answered.iter().filter(|x| *x == id).count(),
            1,
            "{answered:?}"
        );
    }
    a.stop().await.unwrap();
    b.stop().await.unwrap();
    c.stop().await.unwrap();
}

/// C takes only what names it. A shared request is stored first and C, the only one up,
/// never has it: B then gets it as a first delivery.
pub async fn leaves_shared_requests_to_the_others(f: &dyn Fixture) {
    let single = f.connect("answerer").await;
    assert!(matches!(
        single.addressed_requests("answerer").await,
        Err(HubError::Invalid(_))
    ));
    let asker = f.connect("asker").await;
    let clock = f.clock();
    clock.set(crate::clock::whole_second_up(clock.now()));
    let until = clock.now() + chrono::Duration::seconds(30);
    let mut c = Service::new("per-host", "v1", f.connect("per-host.host-c").await)
        .boot(clock.now(), Some("Machine-Name"))
        .started(clock.now())
        .addressed_only()
        .start(Worker)
        .await
        .unwrap();
    let work = |id: &str| Draft::new("req.per-host.work.item", json!({})).id(id);
    // The immediate deadline ends the wait once the hub has stored the request.
    let shared = asker.request(work("left-shared"), clock.now()).await;
    let id = "left-shared".to_owned();
    assert_eq!(shared.unwrap(), Answer::NoAnswer { id });
    for named in [
        Draft::new("req.per-host.health", json!({})).id("left-health"),
        work("left-named"),
    ] {
        let answer = reply(asker.request(named.host("host-c"), until).await);
        assert_eq!(answer.env.sender, "per-host.host-c");
        assert_eq!(answer.body["state"], "done");
    }
    let b = f.connect("per-host.host-b").await;
    let mut requests = b.requests("per-host").await.unwrap();
    let left = async {
        loop {
            let got = next(&mut requests).await;
            if got.message.as_ref().unwrap().env.id == "left-shared" {
                break got;
            }
            // The original of an earlier check, whose passed copy was answered.
            got.ack().await.unwrap();
        }
    };
    // Where C settled it, as late by now, it never comes to B.
    let taken = |s: &Status| s.settled.len() > 2 || !s.passed.is_empty() || !s.deferred.is_empty();
    let got = tokio::select! {
        did = c.wait(taken) => panic!("C had the shared request, or ended: {did:?}"),
        got = left => got,
    };
    assert_eq!(got.delivered, 1, "another instance had it");
    let m = got.message.as_ref().unwrap();
    b.answer(m, Reply::done().body(&m.env.id)).await.unwrap();
    got.ack().await.unwrap();
    let answer = reply(asker.request(work("left-shared"), until).await);
    assert_eq!(answer.env.sender, "per-host.host-b");
    let did = c.wait(|s| s.settled.len() == 2).await;
    assert_eq!(did.answered, ["left-health", "left-named"]);
    assert!(did.passed.is_empty() && did.deferred.is_empty(), "{did:?}");
    c.stop().await.unwrap();
}

/// A unit on each host that chooses by a list, one entry for each choice, and stays with the
/// last. It says which host did what.
#[derive(Clone, Default)]
struct Chooser {
    choices: Arc<std::sync::Mutex<Vec<Option<&'static str>>>>,
    did: Arc<std::sync::Mutex<Vec<String>>>,
    /// Of each request that it did: when the hub took the original, and when this record.
    times: Arc<std::sync::Mutex<Vec<[Option<crate::Time>; 2]>>>,
    /// Where set, a request that is begun does not end.
    stuck: Option<Arc<tokio::sync::Notify>>,
}

impl Chooser {
    /// The next request is for `choices`, in turn.
    fn next(&self, choices: &[Option<&'static str>]) {
        *self.choices.lock().unwrap() = choices.to_vec();
        self.did.lock().unwrap().clear();
        self.times.lock().unwrap().clear();
    }

    fn times(&self) -> Vec<[Option<crate::Time>; 2]> {
        self.times.lock().unwrap().clone()
    }

    fn did(&self) -> Vec<String> {
        self.did.lock().unwrap().clone()
    }
}

#[async_trait]
impl Unit for Chooser {
    async fn request_host(&self, _: &Ctx, _: &Message) -> crate::hub::Result<Option<String>> {
        let mut choices = self.choices.lock().unwrap();
        let choice = match choices.len() {
            1 => choices[0],
            _ => choices.remove(0),
        };
        Ok(choice.map(str::to_owned))
    }

    async fn request(&self, ctx: &Ctx, m: &Message) -> Reply {
        let here = ctx.hub.host().unwrap().to_owned();
        self.did.lock().unwrap().push(here);
        let times = [m.original_accepted_at(), m.accepted_at()];
        self.times.lock().unwrap().push(times);
        if let Some(begun) = &self.stuck {
            begun.notify_one();
            std::future::pending::<()>().await;
        }
        Reply::done()
    }
}

/// The service of `host`, known by that name, once it has given its sign of life.
async fn start_chooser(
    f: &dyn Fixture,
    host: &str,
    unit: &Chooser,
    retry: chrono::Duration,
) -> Running {
    let hub = f.connect(&format!("per-host.{host}")).await;
    let sign = crate::Alive::name("per-host", host).unwrap();
    let before = hub.doc_get(&sign).await.unwrap().map(|d| d.revision);
    let mut signs = hub.doc_watch(&sign).await.unwrap();
    let running = Service::new("per-host", "v1", hub)
        .boot(f.clock().now(), Some(host))
        .started(f.clock().now())
        .retry(retry)
        .start(unit.clone())
        .await
        .unwrap();
    loop {
        let sign = signs.next().await.unwrap().unwrap();
        if Some(sign.revision) != before {
            return running;
        }
    }
}

/// The last sign of life of `host` holds no longer than until the next one of another.
async fn silence(f: &dyn Fixture, host: &str) {
    let hub = f.connect(&format!("per-host.{host}")).await;
    let sign = crate::Alive::name("per-host", host).unwrap();
    let value = serde_json::to_value(crate::Alive {
        unit: "per-host".into(),
        host: host.into(),
        version: "v1".into(),
        id: "gone".into(),
        started_at: utc_stamp(f.clock().now()),
        at: utc_stamp(f.clock().now()),
        every_s: 0,
        silent_after: crate::Alive::SILENT_AFTER,
    })
    .unwrap();
    match hub.doc_get(&sign).await.unwrap() {
        Some(doc) => hub.doc_update(&sign, value, doc.revision).await.unwrap(),
        None => hub.doc_create(&sign, value).await.unwrap(),
    };
    // By the hub's time, which on the hub in memory is this clock's.
    f.clock().advance(chrono::Duration::seconds(1));
}

/// A request was passed to A, which goes down before it takes its copy: the request goes to
/// the host that the unit chooses now, or is refused where that is A again, and A drops the
/// copy that it finds when it is back. One that A had taken stays A's (hgl-ai#3122).
pub async fn moves_a_request_from_a_host_that_is_away(f: &dyn Fixture) {
    let asker = f.connect("asker").await;
    let unit = Chooser::default();
    let retry = chrono::Duration::seconds(1);
    let mut last = 0;
    let until = || f.clock().now() + chrono::Duration::hours(1);
    let work = |id: &str| Draft::new("req.per-host.work.item", json!({})).id(id);
    let mut c = start_chooser(f, "host-c", &unit, retry).await;
    for (id, then, by) in [
        ("away-here", None, "host-b"),
        ("away-other", Some("host-c"), "host-c"),
        ("away-same", Some("host-a"), ""),
    ] {
        // The others give a sign after the last one of A.
        silence(f, "host-a").await;
        let mut b = start_chooser(f, "host-b", &unit, retry).await;
        // C may get the shared request too: one service has the first look at it.
        c.stop().await.unwrap();
        unit.next(&[Some("host-a"), then]);
        let ask = asker.request(work(id), until());
        tokio::pin!(ask);
        // An earlier original may come again too, whose copy is taken.
        let passed = tokio::select! {
            s = b.wait(|s| s.passed.iter().any(|p| p.0.seq > last)) => {
                let new = s.passed.iter().find(|p| p.0.seq > last);
                new.unwrap().1.clone()
            }
            r = &mut ask => panic!("answered before it was passed: {r:?}"),
        };
        // The next look at it.
        f.clock().advance(retry);
        c = start_chooser(f, "host-c", &unit, retry).await;
        let answer = reply(ask.await);
        match by {
            "" => {
                assert_eq!(answer.body["state"], "refused");
                let why = answer.body["reason"].as_str().unwrap();
                assert!(
                    why.starts_with("per-host on host-a is away: last seen"),
                    "{why}"
                );
            }
            by => {
                assert_eq!(answer.body["state"], "done", "{}", answer.body);
                assert_eq!(answer.env.sender, format!("per-host.{by}"));
            }
        }
        // A is back, with its copy still queued.
        let mut a = start_chooser(f, "host-a", &unit, retry).await;
        let status = a.wait(|s| s.settled.contains(&passed)).await;
        assert!(status.answered.is_empty(), "{id}: {status:?}");
        assert_eq!(
            unit.did(),
            by.split_terminator(' ').collect::<Vec<_>>(),
            "{id}"
        );
        // B acts on the original itself, and C on a later copy.
        for [original, own] in unit.times() {
            assert!(original.is_some(), "{id}");
            assert_eq!(
                original < own,
                by == "host-c",
                "{id}: {original:?}, {own:?}"
            );
        }
        assert_eq!(reply(asker.request(work(id), until()).await), answer);
        a.stop().await.unwrap();
        let places = b
            .status()
            .passed
            .into_iter()
            .flat_map(|p| [p.0.seq, p.1.seq]);
        last = places.max().unwrap();
        b.stop().await.unwrap();
    }
    c.stop().await.unwrap();

    // A took its copy, and goes down at work.
    let b = f.connect("per-host.host-b").await;
    let mut shared = b.requests("per-host").await.unwrap();
    unit.next(&[None]);
    let ask = asker.request(work("away-taken"), until());
    tokio::pin!(ask);
    let original = tokio::select! {
        got = next(&mut shared) => got,
        r = &mut ask => panic!("ended before delivery: {r:?}"),
    };
    drop(shared);
    let m = original.message.as_ref().unwrap();
    let copy = b.pass(m, "host-a").await.unwrap().place;
    let begun = Arc::new(tokio::sync::Notify::new());
    let busy = Chooser {
        stuck: Some(begun.clone()),
        ..unit.clone()
    };
    let a = start_chooser(f, "host-a", &busy, retry).await;
    begun.notified().await;
    assert!(a.stop_unless(async {}).await.is_none());
    silence(f, "host-a").await;
    let mut b = start_chooser(f, "host-b", &unit, retry).await;
    original.nak(Duration::ZERO).await.unwrap();
    let status = b.wait(|s| s.settled.contains(original.place())).await;
    let same = (original.place().clone(), copy.clone());
    assert!(status.passed.contains(&same), "{status:?}");
    assert!(status.answered.is_empty());
    assert_eq!(unit.did(), ["host-a"]);
    let mut a = start_chooser(f, "host-a", &unit, retry).await;
    a.wait(|s| s.settled.contains(&copy)).await;
    let answer = reply(ask.await);
    assert_eq!(answer.env.sender, "per-host.host-a");
    assert_eq!(unit.did(), ["host-a", "host-a"]);
    a.stop().await.unwrap();
    b.stop().await.unwrap();
}

/// By the beats of the services themselves: a request passed to A stays A's while its last
/// sign of life holds, three beats, and is then B's; late by then, it is refused with the
/// reason.
#[cfg(test)]
#[tokio::test]
async fn a_request_stays_with_its_host_until_that_is_silent() {
    for (wait, late) in [(3600, false), (30, true)] {
        let f = Memory::default();
        let unit = Chooser::default();
        unit.next(&[Some("host-a"), None]);
        let retry = chrono::Duration::seconds(30);
        start_chooser(&f, "host-a", &unit, retry)
            .await
            .stop()
            .await
            .unwrap();
        let mut b = start_chooser(&f, "host-b", &unit, retry).await;
        let asker = f.connect("asker").await;
        let work = || Draft::new("req.per-host.work.item", json!({})).id("beats");
        let until = |secs| f.clock.now() + chrono::Duration::seconds(secs);
        let ask = asker.request(work(), until(wait));
        tokio::pin!(ask);
        tokio::select! {
            _ = b.wait(|s| s.passed.len() == 1) => {}
            r = &mut ask => panic!("answered before it was passed: {r:?}"),
        }
        let sign = crate::Alive::name("per-host", "host-b").unwrap();
        for beats in 2..=5 {
            assert!(b.status().answered.is_empty(), "after {beats} beats");
            f.clock.advance(chrono::Duration::seconds(60));
            let signs = |h: &MemoryHub| h.writes().iter().filter(|w| w.name == sign).count();
            f.hub.until(|h| signs(h) == beats).await;
        }
        f.clock.advance(retry);
        b.wait(|s| s.answered == ["beats"]).await;
        // Under its id, also once the first wait is over.
        let answer = asker.request(work(), until(30)).await;
        let body = reply(answer).body.clone();
        match late {
            false => assert_eq!(
                (body["state"].as_str(), unit.did()),
                (Some("done"), vec!["host-b".to_owned()])
            ),
            true => {
                let why = body["reason"].as_str().unwrap();
                assert!(why.starts_with("late: per-host on host-a is away"), "{why}");
                assert!(unit.did().is_empty());
            }
        }
        b.stop().await.unwrap();
    }
}

/// A request passed to A was refused while A was away, and its copy is still queued there. A
/// later record under its id is passed to A too. A, back, drops the first copy, also one
/// that is late by then, and acts on the second alone (hgl-ai#3122).
#[cfg(test)]
#[tokio::test]
async fn a_copy_of_a_refused_record_is_not_taken_for_a_later_one() {
    for late in [false, true] {
        let f = Memory::default();
        let unit = Chooser::default();
        unit.next(&[Some("host-a")]);
        let retry = chrono::Duration::seconds(1);
        silence(&f, "host-a").await;
        let mut b = start_chooser(&f, "host-b", &unit, retry).await;
        let asker = f.connect("asker").await;
        let work = Draft::new("req.per-host.work.item", json!({})).id("again");
        let ask = asker.request(work, f.clock.now() + chrono::Duration::seconds(30));
        tokio::pin!(ask);
        tokio::select! {
            _ = b.wait(|s| s.passed.len() == 1) => {}
            r = &mut ask => panic!("answered before it was passed: {r:?}"),
        }
        f.clock.advance(retry);
        assert_eq!(reply(ask.await).body["state"], "refused");
        if late {
            f.clock.advance(chrono::Duration::seconds(30));
        }

        // Asked again under the id, once the hub no longer knows it.
        let stored = f.hub.stored();
        let first = stored.iter().find(|s| s.place == Place::new("REQ", 1));
        let mut again: Value = serde_json::from_slice(&first.unwrap().bytes).unwrap();
        again["env"]["until"] = json!(utc_stamp(f.clock.now() + chrono::Duration::hours(1)));
        let again = serde_json::to_vec(&again).unwrap();
        let second = f.hub.inject("req.per-host.work.item", again);
        let status = b.wait(|s| s.passed.len() == 2).await;
        assert_eq!(status.passed[1].0, second);
        let copies = [status.passed[0].1.clone(), status.passed[1].1.clone()];
        assert!(copies[0] < second && second < copies[1], "{copies:?}");

        let mut a = start_chooser(&f, "host-a", &unit, retry).await;
        let status = a.wait(|s| s.settled.len() == 2).await;
        assert_eq!(status.settled, copies);
        assert_eq!(status.answered, ["again"], "late: {late}");
        assert_eq!(unit.did(), ["host-a"]);
        let last = f.hub.replies().pop().unwrap().1;
        assert_eq!(last.env.sender, "per-host.host-a");
        assert_eq!(last.body["state"], "done", "{}", last.body);
        a.stop().await.unwrap();
        b.stop().await.unwrap();
    }
}

/// What an earlier kit left does not say whether A took its copy. Its choice stays, and so
/// does one where A's claim is there.
#[cfg(test)]
#[tokio::test]
async fn a_request_that_an_earlier_kit_passed_or_took_is_not_moved() {
    for claimed in [false, true] {
        let f = Memory::default();
        let unit = Chooser::default();
        unit.next(&[None]);
        silence(&f, "host-a").await;
        let a = f.connect("per-host.host-a").await;
        let mut route = json!({ "host": "host-a", "passed": true });
        if claimed {
            route["taken"] = json!(false);
            let place = Place::new("REQ", 2);
            let claim = json!({ "late": false, "bound": "", "place": place });
            let name = "doc.per-host.request-claim.req.per-host.work.item.old";
            a.doc_create(name, claim).await.unwrap();
        }
        let name = "doc.per-host.request-host.req.per-host.work.item.old";
        a.doc_create(name, route).await.unwrap();
        let mut b = start_chooser(&f, "host-b", &unit, chrono::Duration::seconds(30)).await;
        let asker = f.connect("asker").await;
        let work = Draft::new("req.per-host.work.item", json!({})).id("old");
        let ask = asker.request(work, f.clock.now() + chrono::Duration::seconds(30));
        tokio::pin!(ask);
        tokio::select! {
            _ = b.wait(|s| s.passed.len() == 1) => {}
            r = &mut ask => panic!("{r:?}"),
        }
        assert!(unit.did().is_empty());
        b.stop().await.unwrap();
        // Taken, so the original is not looked at again.
        let route = a.doc_get(name).await.unwrap().unwrap().value;
        assert_ne!(route["taken"], json!(false), "{route}");
    }
}

/// The document of the choice of host for the shared request `id`.
#[cfg(test)]
fn route_of(id: &str) -> String {
    format!("doc.per-host.request-host.req.per-host.work.item.{id}")
}

/// Store the shared request `id` at a time that is no whole second, and let 7 s pass before
/// anybody has it: its place, and when the hub took it.
#[cfg(test)]
fn store_shared(f: &Memory, id: &str) -> (Place, crate::Time) {
    f.clock.advance(chrono::Duration::nanoseconds(123_456_789));
    let at = f.clock.now();
    let env = json!({ "id": id, "kind": "req.per-host.work.item", "v": 1,
        "time": utc_stamp(at), "sender": "asker",
        "until": utc_stamp(at + chrono::Duration::hours(1)) });
    let bytes = serde_json::to_vec(&json!({ "env": env, "body": {} })).unwrap();
    let place = f.hub.inject("req.per-host.work.item", bytes);
    f.clock.advance(chrono::Duration::seconds(7));
    (place, at)
}

/// B passes the request to A, its first choice: A gets the time of the original, whole, and
/// that of its copy.
#[cfg(test)]
#[tokio::test]
async fn a_passed_request_keeps_the_time_of_its_original() {
    let f = Memory::default();
    let unit = Chooser::default();
    unit.next(&[Some("host-a")]);
    let retry = chrono::Duration::seconds(30);
    let (_, at) = store_shared(&f, "first");
    let mut b = start_chooser(&f, "host-b", &unit, retry).await;
    b.wait(|s| s.passed.len() == 1).await;
    let copied = f.clock.now();
    f.clock.advance(chrono::Duration::seconds(1));
    let mut a = start_chooser(&f, "host-a", &unit, retry).await;
    a.wait(|s| s.settled.len() == 1).await;
    assert_eq!(unit.did(), ["host-a"]);
    assert_eq!(unit.times(), [[Some(at), Some(copied)]]);
    let hub = f.connect("per-host.host-a").await;
    let route = hub.doc_get(&route_of("first")).await.unwrap().unwrap();
    assert_eq!(route.value["taken"], json!(true));
    assert_eq!(route.value["accepted_at"], json!(at));
    a.stop().await.unwrap();
    b.stop().await.unwrap();
}

/// A chooses itself and stops before it acts. B gets the original again and passes it to A,
/// which has the time of the original with the copy.
#[cfg(test)]
#[tokio::test]
async fn a_local_choice_that_becomes_a_pass_keeps_the_time_of_its_original() {
    let f = Memory::default();
    let unit = Chooser::default();
    unit.next(&[None]);
    let retry = chrono::Duration::seconds(30);
    let (_, at) = store_shared(&f, "local");
    let claim = "doc.per-host.request-claim.req.per-host.work.item.local";
    f.hub.cut(claim, 0);
    let hub = f.connect("per-host.host-a").await;
    let a = Service::new("per-host", "v1", hub.clone())
        .boot(f.clock.now(), Some("host-a"))
        .started(f.clock.now())
        .start(unit.clone())
        .await
        .unwrap();
    assert!(matches!(a.join().await, Err(HubError::Unreachable { .. })));
    assert!(unit.did().is_empty());
    let route = hub.doc_get(&route_of("local")).await.unwrap().unwrap();
    assert_eq!(route.value["passed"], json!(false));
    assert_eq!(route.value["accepted_at"], json!(at));

    f.clock.advance(chrono::Duration::seconds(1));
    let mut b = start_chooser(&f, "host-b", &unit, retry).await;
    b.wait(|s| s.passed.len() == 1).await;
    let copied = f.clock.now();
    f.clock.advance(chrono::Duration::seconds(1));
    let mut a = start_chooser(&f, "host-a", &unit, retry).await;
    a.wait(|s| s.settled.len() == 1).await;
    assert_eq!(unit.did(), ["host-a"]);
    assert_eq!(unit.times(), [[Some(at), Some(copied)]]);
    a.stop().await.unwrap();
    b.stop().await.unwrap();
}

/// The request was passed to A, which is away, and is moved to C: C has the time of the
/// original, and not that of the copy passed to A.
#[cfg(test)]
#[tokio::test]
async fn a_moved_request_keeps_the_time_of_its_original() {
    let f = Memory::default();
    let unit = Chooser::default();
    unit.next(&[Some("host-a"), Some("host-c")]);
    let retry = chrono::Duration::seconds(1);
    let c = start_chooser(&f, "host-c", &unit, retry).await;
    c.stop().await.unwrap();
    silence(&f, "host-a").await;
    let (_, at) = store_shared(&f, "moved");
    let mut b = start_chooser(&f, "host-b", &unit, retry).await;
    b.wait(|s| s.passed.len() == 1).await;
    f.clock.advance(retry);
    b.wait(|s| s.passed.len() == 2).await;
    let copied = f.clock.now();
    b.stop().await.unwrap();
    f.clock.advance(chrono::Duration::milliseconds(1));
    let mut c = start_chooser(&f, "host-c", &unit, retry).await;
    c.wait(|s| s.settled.len() == 1).await;
    assert_eq!(unit.did(), ["host-c"]);
    assert_eq!(unit.times(), [[Some(at), Some(copied)]]);
    c.stop().await.unwrap();
}

/// A choice that an earlier kit wrote, a pass or a local one, has no time of the original:
/// A can tell that it has the time of its copy alone.
#[cfg(test)]
#[tokio::test]
async fn a_choice_of_an_earlier_kit_gives_no_time_of_the_original() {
    for passed in [true, false] {
        let f = Memory::default();
        let unit = Chooser::default();
        unit.next(&[None]);
        let retry = chrono::Duration::seconds(30);
        // A has given its sign of life, so the request stays with it.
        let a = start_chooser(&f, "host-a", &unit, retry).await;
        a.stop().await.unwrap();
        let (place, _) = store_shared(&f, "old");
        let hub = f.connect("per-host.host-a").await;
        let route = json!({ "host": "host-a", "passed": passed, "taken": !passed,
            "moves": 0, "from": place });
        hub.doc_create(&route_of("old"), route).await.unwrap();
        let mut b = start_chooser(&f, "host-b", &unit, retry).await;
        b.wait(|s| s.passed.len() == 1).await;
        let copied = f.clock.now();
        let mut a = start_chooser(&f, "host-a", &unit, retry).await;
        a.wait(|s| s.settled.len() == 1).await;
        assert_eq!(unit.did(), ["host-a"], "passed: {passed}");
        assert_eq!(unit.times(), [[None, Some(copied)]], "passed: {passed}");
        let route = hub.doc_get(&route_of("old")).await.unwrap().unwrap();
        assert_eq!(route.value["taken"], json!(true));
        assert!(route.value.get("accepted_at").is_none(), "{}", route.value);
        a.stop().await.unwrap();
        b.stop().await.unwrap();
    }
}

/// Store the shared request `id` with `ttl` and a sub-second timestamp, then advance `wait`.
#[cfg(test)]
fn store_shared_ttl(
    f: &Memory,
    id: &str,
    ttl: chrono::Duration,
    wait: chrono::Duration,
) -> (Place, crate::Time) {
    f.clock.advance(chrono::Duration::nanoseconds(123_456_789));
    let at = f.clock.now();
    let env = json!({ "id": id, "kind": "req.per-host.work.item", "v": 1,
        "time": utc_stamp(at), "sender": "asker", "until": utc_stamp(at + ttl) });
    let bytes = serde_json::to_vec(&json!({ "env": env, "body": {} })).unwrap();
    let place = f.hub.inject("req.per-host.work.item", bytes);
    f.clock.advance(wait);
    (place, at)
}

/// A later record under the same request id (after the first was refused as late, on a
/// passed choice, a local choice switched to a pass, or a choice of an earlier kit) keeps
/// its own original storage time rather than the first record's or `None`.
#[cfg(test)]
#[tokio::test]
async fn a_later_record_under_the_same_id_keeps_its_own_original_time() {
    #[derive(Clone, Copy, Debug)]
    enum First {
        Passed,
        Local,
        EarlierWithFrom,
        EarlierBare,
    }
    for case in [
        First::Passed,
        First::Local,
        First::EarlierWithFrom,
        First::EarlierBare,
    ] {
        let f = Memory::default();
        let unit = Chooser::default();
        let retry = chrono::Duration::seconds(30);
        let hub = f.connect("per-host.host-a").await;
        // First record expires before host-a acts, so host-a refuses it as late.
        let (first_place, first_at) = store_shared_ttl(
            &f,
            "later",
            chrono::Duration::seconds(1),
            chrono::Duration::seconds(5),
        );
        match case {
            First::Passed => {
                unit.next(&[Some("host-a")]);
                let mut b = start_chooser(&f, "host-b", &unit, retry).await;
                b.wait(|s| s.passed.len() == 1).await;
                let mut a = start_chooser(&f, "host-a", &unit, retry).await;
                a.wait(|s| s.settled.len() == 1).await;
                assert!(unit.did().is_empty(), "{case:?}");
                a.stop().await.unwrap();
                b.stop().await.unwrap();
            }
            First::Local => {
                unit.next(&[None]);
                let mut a = start_chooser(&f, "host-a", &unit, retry).await;
                a.wait(|s| s.settled.len() == 1).await;
                assert!(unit.did().is_empty(), "{case:?}");
                a.stop().await.unwrap();
                let route = hub.doc_get(&route_of("later")).await.unwrap().unwrap();
                assert_eq!(route.value["passed"], json!(false), "{case:?}");
            }
            First::EarlierWithFrom | First::EarlierBare => {
                // Consume and settle the first record directly so only the seeded route stands.
                let mut shared = hub.requests("per-host").await.unwrap();
                let first = next(&mut shared).await;
                first.ack().await.unwrap();
                drop(shared);
                let route = match case {
                    First::EarlierWithFrom => {
                        json!({ "host": "host-a", "passed": true, "taken": true,
                            "moves": 0, "from": first_place })
                    }
                    First::EarlierBare => json!({ "host": "host-a", "passed": true }),
                    _ => unreachable!(),
                };
                hub.doc_create(&route_of("later"), route).await.unwrap();
            }
        }

        // A later record under the same id is admitted and forwarded by host-b to host-a.
        let (second_place, second_at) = store_shared(&f, "later");
        assert!(second_at > first_at);
        let mut b = start_chooser(&f, "host-b", &unit, retry).await;
        b.wait(|s| s.passed.iter().any(|p| p.0 == second_place))
            .await;
        let copied = f.clock.now();
        f.clock.advance(chrono::Duration::seconds(1));
        let mut a = start_chooser(&f, "host-a", &unit, retry).await;
        a.wait(|s| !s.settled.is_empty()).await;
        assert_eq!(unit.did(), ["host-a"], "{case:?}");
        assert_eq!(unit.times(), [[Some(second_at), Some(copied)]], "{case:?}");
        let route = hub.doc_get(&route_of("later")).await.unwrap().unwrap();
        assert_eq!(
            route.value["origins"][second_place.seq.to_string()],
            json!(second_at),
            "{case:?}: {}",
            route.value
        );
        if matches!(case, First::Passed | First::Local) {
            assert_eq!(route.value["from"], json!(first_place), "{case:?}");
            assert_eq!(route.value["accepted_at"], json!(first_at), "{case:?}");
        }
        a.stop().await.unwrap();
        b.stop().await.unwrap();
    }
}

/// Forwarding a later record under the same id while the first copy is still untaken does
/// not advance `from` (so the first copy is not dropped), and each copy carries its own
/// original storage time.
#[cfg(test)]
#[tokio::test]
async fn a_later_record_keeps_an_untaken_first_copy_and_each_gets_its_own_time() {
    let f = Memory::default();
    let unit = Chooser::default();
    unit.next(&[Some("host-a")]);
    let retry = chrono::Duration::seconds(30);
    // A has given its sign of life, so the request stays with it.
    let a = start_chooser(&f, "host-a", &unit, retry).await;
    a.stop().await.unwrap();

    let (first_place, first_at) = store_shared(&f, "both");
    let mut b = start_chooser(&f, "host-b", &unit, retry).await;
    b.wait(|s| s.passed.len() == 1).await;
    let first_copied = f.clock.now();
    let (second_place, second_at) = store_shared(&f, "both");
    b.wait(|s| s.passed.len() == 2).await;
    let second_copied = f.clock.now();
    b.stop().await.unwrap();

    f.clock.advance(chrono::Duration::seconds(1));
    let mut a = start_chooser(&f, "host-a", &unit, retry).await;
    a.wait(|s| s.settled.len() == 2).await;
    assert_eq!(unit.did(), ["host-a", "host-a"]);
    assert_eq!(
        unit.times(),
        [
            [Some(first_at), Some(first_copied)],
            [Some(second_at), Some(second_copied)],
        ]
    );
    let hub = f.connect("per-host.host-a").await;
    let route = hub.doc_get(&route_of("both")).await.unwrap().unwrap();
    assert_eq!(route.value["taken"], json!(true));
    assert_eq!(route.value["from"], json!(first_place));
    assert_eq!(route.value["accepted_at"], json!(first_at));
    assert_eq!(
        route.value["origins"][second_place.seq.to_string()],
        json!(second_at)
    );
    a.stop().await.unwrap();
}

/// If an earlier kit forwards a later record without recording its origin time in `Route`,
/// the destination does not attach the first record's `accepted_at` to the later copy.
#[cfg(test)]
#[tokio::test]
async fn an_unrecorded_later_copy_does_not_reuse_the_first_records_time() {
    let f = Memory::default();
    let unit = Chooser::default();
    unit.next(&[None]);
    let retry = chrono::Duration::seconds(30);
    let (_, first_at) = store_shared_ttl(
        &f,
        "mixed",
        chrono::Duration::seconds(1),
        chrono::Duration::seconds(5),
    );
    let mut a = start_chooser(&f, "host-a", &unit, retry).await;
    a.wait(|s| s.settled.len() == 1).await;
    assert!(unit.did().is_empty());
    a.stop().await.unwrap();
    let hub_a = f.connect("per-host.host-a").await;
    let route = hub_a.doc_get(&route_of("mixed")).await.unwrap().unwrap();
    assert_eq!(route.value["accepted_at"], json!(first_at));

    // Simulate an earlier kit forwarding m2 directly without updating Route::origins.
    let (second_place, _) = store_shared(&f, "mixed");
    let hub_b = f.connect("per-host.host-b").await;
    let mut shared = hub_b.requests("per-host").await.unwrap();
    let second = next(&mut shared).await;
    assert_eq!(second.place(), &second_place);
    let m2 = second.message.as_ref().unwrap();
    let copy = hub_b.pass(m2, "host-a").await.unwrap().place;
    let copied = f.clock.now();
    second.ack().await.unwrap();
    drop(shared);

    f.clock.advance(chrono::Duration::seconds(1));
    let mut a = start_chooser(&f, "host-a", &unit, retry).await;
    a.wait(|s| s.settled.contains(&copy)).await;
    assert_eq!(unit.did(), ["host-a"]);
    assert_eq!(unit.times(), [[None, Some(copied)]]);
    a.stop().await.unwrap();
}

/// Cut the service itself at the first delivery's acknowledgement. The
/// destination gets both the original and the pass. Its own routing decision
/// would be local, but only the pass may cause an answer.
#[cfg(test)]
#[tokio::test]
async fn the_destination_does_not_answer_the_redelivered_original() {
    let f = Memory::default();
    let a = start_worker(&f, "per-host.host-a").await;
    let asker = f.connect("asker").await;
    f.hub.cut("ack:REQ/1", 0);
    let work = Draft::new("req.per-host.work.item", json!({"owner":"host-b"})).id("restart");
    let until = f.clock.now() + chrono::Duration::seconds(30);
    let ask = asker.request(work, until);
    tokio::pin!(ask);
    tokio::select! {
        stopped = a.join() => assert!(matches!(stopped, Err(HubError::Unreachable { .. }))),
        r = &mut ask => panic!("answer before the destination started: {r:?}"),
    }
    f.clock.set(until);
    assert!(matches!(ask.await, Ok(Answer::NoAnswer { .. })));
    let mut b = start_worker(&f, "per-host.host-b").await;
    let status = b.wait(|s| s.settled.len() == 2).await;
    assert_eq!(status.passed.len(), 1);
    assert_eq!(status.answered, ["restart"]);
    let replies = f.hub.replies();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].1.env.sender, "per-host.host-b");
    assert!(
        replies[0].1.body["reason"]
            .as_str()
            .unwrap()
            .starts_with("late")
    );
    b.stop().await.unwrap();
}

/// A shared request that only reads has no `request-host` document. A passes it to B and
/// stops before acknowledging the original; given again, the original is passed again, and
/// the hub keeps the one pass. B alone answers, once.
#[cfg(test)]
#[tokio::test]
async fn a_read_passed_twice_is_one_pass_and_leaves_no_document() {
    let f = Memory::default();
    let read = &["work.item"];
    let asker = f.connect("asker").await;
    let a = start_reader(&f, "per-host.host-a", read).await;
    f.hub.cut("ack:REQ/1", 0);
    let work = Draft::new("req.per-host.work.item", json!({"owner":"host-b"})).id("read");
    let ask = asker.request(work, f.clock.now() + chrono::Duration::seconds(30));
    tokio::pin!(ask);
    tokio::select! {
        stopped = a.join() => assert!(matches!(stopped, Err(HubError::Unreachable { .. }))),
        r = &mut ask => panic!("answer before the destination started: {r:?}"),
    }
    let mut a = start_reader(&f, "per-host.host-a", read).await;
    let original = Place::new("REQ", 1);
    let status = a.wait(|s| s.settled.contains(&original)).await;
    assert_eq!(status.passed, [(original, Place::new("REQ", 2))]);
    let mut b = start_reader(&f, "per-host.host-b", read).await;
    let done = reply(ask.await);
    assert_eq!(done.env.sender, "per-host.host-b");
    assert_eq!(done.body["value"], json!({"owner":"host-b"}));
    let status = b.wait(|s| !s.settled.is_empty()).await;
    assert_eq!(status.settled, [Place::new("REQ", 2)]);
    assert_eq!(f.hub.replies().len(), 1);
    let stored = f.hub.stored();
    let requests = stored.iter().filter(|s| s.place.stream == "REQ");
    assert_eq!(requests.count(), 2);
    let kept = |w: &crate::hub::memory::Write| w.name.contains(".request-");
    assert!(!f.hub.writes().iter().any(kept));
    a.stop().await.unwrap();
    b.stop().await.unwrap();
}

/// A claimed the shared request locally but stopped before replying. B passes
/// it back to A and stops before acknowledging the original. Deliver the pass
/// in time and the original after expiry, as two JetStream queues can do.
#[cfg(test)]
#[tokio::test]
async fn a_peer_passing_a_local_claim_preserves_the_answer_after_expiry() {
    let f = Memory::default();
    let asker = f.connect("asker").await;
    let work = Draft::new("req.per-host.work.item", json!({})).id("local");
    let until = f.clock.now() + chrono::Duration::seconds(30);
    let ask = asker.request(work.clone(), until);
    tokio::pin!(ask);
    let a = start_worker(&f, "per-host.host-a").await;
    f.hub.cut("reply.per-host.work.item", 0);
    tokio::select! {
        stopped = a.join() => assert!(matches!(stopped, Err(HubError::Unreachable { .. }))),
        r = &mut ask => panic!("answered before the pass: {r:?}"),
    }
    f.hub.cut("ack:REQ/1", 0);
    let b = start_worker(&f, "per-host.host-b").await;
    assert!(matches!(b.join().await, Err(HubError::Unreachable { .. })));

    // Hold the original while A takes its addressed copy.
    let peer = f.connect("per-host.host-b").await;
    let mut shared = peer.requests("per-host").await.unwrap();
    let original = next(&mut shared).await;
    assert_eq!(original.delivered, 3);
    let mut a = start_worker(&f, "per-host.host-a").await;
    let done = reply(ask.await);
    assert_eq!(done.env.sender, "per-host.host-a");
    assert_eq!(done.body["state"], "done");
    f.clock.set(until + chrono::Duration::seconds(1));
    original.nak(Duration::ZERO).await.unwrap();
    let status = a.wait(|s| s.settled.contains(original.place())).await;
    assert_eq!(status.answered, ["local"]);
    assert_eq!(f.hub.replies().len(), 1);
    let again = asker
        .request(work, f.clock.now() + chrono::Duration::seconds(30))
        .await;
    assert_eq!(reply(again), done);
    a.stop().await.unwrap();
}

pub async fn a_request_with_no_answer_is_asked_again(f: &dyn Fixture) {
    let asker = f.connect("asker2").await;
    let unit = f.connect("late").await;
    let until = f.clock().now() + chrono::Duration::seconds(30);
    let ask = asker.request(Draft::new("req.late.x", json!({})).id("late-ask"), until);
    let pass = async { f.clock().advance(chrono::Duration::seconds(31)) };
    let (answer, ()) = tokio::join!(ask, pass);
    assert_eq!(
        answer.unwrap(),
        Answer::NoAnswer {
            id: "late-ask".into()
        }
    );
    // The unit takes it after all, and a second ask under the id gets the reply.
    let mut taken = unit.requests("late").await.unwrap();
    let until = f.clock().now() + chrono::Duration::seconds(30);
    let ask = asker.request(Draft::new("req.late.x", json!({})).id("late-ask"), until);
    let serve = async {
        // The first ask still waits to be taken, so the second is the same request.
        let got = next(&mut taken).await;
        let m = got.message.as_ref().unwrap().clone();
        assert_eq!(m.env.id, "late-ask");
        unit.answer(&m, json!({ "id": "late-ask", "state": "accepted" }))
            .await
            .unwrap();
        got.ack().await.unwrap();
    };
    let (answer, ()) = tokio::join!(ask, serve);
    assert!(matches!(answer.unwrap(), Answer::Reply(r) if r.body["state"] == "accepted"));
}

pub async fn fetches_a_message_by_id(f: &dyn Fixture) {
    let hub = f.connect("fetch").await;
    let p = hub.publish(event("evt.fetch.x", 7).id("f1")).await.unwrap();
    let got = hub.fetch("f1").await.unwrap().unwrap();
    assert_eq!(got.place, p.place);
    assert_eq!(got.body["n"], 7);
    assert_eq!(hub.fetch("none").await.unwrap(), None);
}

/// Files, each a name and its text.
pub type Files = Vec<(String, String)>;

/// The `hub.toml` and the `unit.toml` of each unit of [`fetches_by_the_reads_of_its_unit`],
/// each a name and its text. `teller` writes events and notes. `sender` writes notes and
/// reads none; `asker` writes them, and a row gives it their read, and one that of `teller`'s
/// documents; `reader` reads one event and writes no note.
pub fn units_that_fetch() -> (Files, Files) {
    let row = |target: &str, access: &str| {
        format!("[[access]]\naccess = \"{access}\"\ntarget = {{ {target} }}\n")
    };
    let writes = row("kind = \"subjects\", subject = \"note.>\"", "w");
    let reads = row("kind = \"stream\", stream = \"NOTE\"", "r")
        + &row(
            "kind = \"keys\", bucket = \"doc_teller\", keys = \">\"",
            "r",
        );
    let units = [
        ("teller", writes.clone(), ""),
        (
            "sender",
            writes.clone()
                + &row("kind = \"stream-info\", stream = \"KV_doc_teller\"", "r")
                + &row(
                    "kind = \"direct-keys\", bucket = \"doc_teller\", keys = \"b.>\"",
                    "r",
                ),
            "\"evt.teller.said.v1\"",
        ),
        ("asker", writes + &reads, "\"evt.teller.said.v1\""),
        (
            "reader",
            row("kind = \"canary\", bucket = \"doc_teller\"", "rw")
                + &row("kind = \"stream-info\", stream = \"EVT\"", "r"),
            "\"evt.teller.said.v1\"",
        ),
    ];
    let hub = |(unit, rows, _): &(&str, String, &str)| {
        let text = format!("unit = \"{unit}\"\nidentity = \"{unit}\"\n{rows}");
        (format!("{unit}/hub.toml"), text)
    };
    let own = |(unit, _, consumes): &(&str, String, &str)| {
        let text = format!("name = \"{unit}\"\nconsumes = [{consumes}]\n");
        (format!("units/{unit}/unit.toml"), text)
    };
    (
        units.iter().map(hub).collect(),
        units.iter().map(own).collect(),
    )
}

/// What a fetch says to each unit of [`units_that_fetch`], on a hub that holds them to both
/// their files (hgl-ai#5184). `connect` gives the hub as one of them, and `remove` takes the
/// message at a place out of it, as its age does.
pub async fn fetches_by_the_reads_of_its_unit(
    connect: impl AsyncFn(&str) -> Arc<dyn Hub>,
    remove: impl AsyncFn(&Place),
) {
    let teller = connect("teller").await;
    for (kind, id) in [("evt.teller.said", "said"), ("evt.teller.other", "other")] {
        teller.publish(event(kind, 1).id(id)).await.unwrap();
    }
    let note = |id: &str| Draft::new("note.assign", json!({})).id(id);
    let asker = connect("asker").await;
    let sender = connect("sender").await;
    let reader = connect("reader").await;
    // Consumer information follows the stream grant, even when subject reads differ.
    drop(
        teller
            .consume("observe", &["evt.teller.other".into()])
            .await
            .unwrap(),
    );
    let info = reader
        .reader_state("teller", "observe", "EVT")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info.waiting, 1);
    assert_eq!(
        asker
            .reader_state("teller", "observe", "NOTE")
            .await
            .unwrap(),
        None
    );
    assert!(matches!(
        sender.reader_state("teller", "observe", "NOTE").await,
        Err(HubError::Denied { .. })
    ));
    // The event that each consumes; first, so that each has read the events once.
    for hub in [&asker, &sender, &reader] {
        assert!(hub.fetch("said").await.unwrap().is_some());
    }
    // It may read the notes: an event not yet out is none, then is there; so is its note.
    assert_eq!(asker.fetch("later").await.unwrap(), None);
    asker
        .publish(event("evt.asker.x", 1).id("later"))
        .await
        .unwrap();
    assert!(asker.fetch("later").await.unwrap().is_some());
    assert_eq!(asker.fetch("mine").await.unwrap(), None);
    let mine = asker.send_note("desk_a", note("mine")).await.unwrap();
    let got = asker.fetch("mine").await.unwrap().unwrap();
    assert_eq!(got.place, mine.place);
    // It writes notes and reads none: it is not told that its own note is not there, and an
    // id of nothing may be of one.
    sender.send_note("desk_a", note("sent")).await.unwrap();
    for id in ["sent", "mine", "none"] {
        let refused = sender.fetch(id).await;
        assert!(
            matches!(&refused, Err(HubError::Denied { subject, .. }) if subject == "note.>"),
            "{id}: {refused:?}"
        );
    }
    // It has sent no note, and is not told of one.
    for id in ["sent", "none"] {
        assert_eq!(reader.fetch(id).await.unwrap(), None, "{id}");
    }
    // Metadata does not grant the event.
    reader.stream_state("evt.>").await.unwrap();
    let refused = reader.fetch("other").await;
    assert!(matches!(refused, Err(HubError::Denied { .. })));
    // An event that the hub no longer holds is as one that it never had, also to who had it.
    let gone = event("evt.teller.said", 2).id("gone");
    let gone = teller.publish(gone).await.unwrap().place;
    for hub in [&asker, &sender, &reader] {
        assert!(hub.fetch("gone").await.unwrap().is_some());
    }
    remove(&gone).await;
    assert_eq!(asker.fetch("gone").await.unwrap(), None);
    assert_eq!(reader.fetch("gone").await.unwrap(), None);
    let refused = sender.fetch("gone").await;
    assert!(
        matches!(&refused, Err(HubError::Denied { subject, .. }) if subject == "note.>"),
        "{refused:?}"
    );
    // Nor does it hide a note with its id.
    let same = asker.send_note("desk_a", note("gone")).await.unwrap();
    let got = asker.fetch("gone").await.unwrap().unwrap();
    assert_eq!(got.place, same.place);
    // A row of every key gives each read of the documents.
    let name = "doc.teller.a.x";
    let first = teller.doc_create(name, json!(1)).await.unwrap();
    let second = teller.doc_update(name, json!(2), first).await.unwrap();
    let doc = asker.doc_get(name).await.unwrap().unwrap();
    assert_eq!((doc.value, doc.revision), (json!(2), second));
    assert!(asker.doc_get_at(name, second).await.unwrap().is_some());
    assert_eq!(asker.doc_keys("doc.teller.").await.unwrap(), [name]);
    let mut watch = asker.doc_watch(name).await.unwrap();
    assert_eq!(watch.next().await.unwrap().unwrap().revision, second);
    let held = asker.doc_hold("doc.teller.a.").await.unwrap();
    assert!(held.newest().await.unwrap().contains_key(name));
    asker.stream_state("doc.teller.>").await.unwrap();
    // Stream info lets a direct-keys reader open the bucket, still only for its keys.
    sender.stream_state("doc.teller.>").await.unwrap();
    let allowed = "doc.teller.b.x";
    teller.doc_create(allowed, json!(3)).await.unwrap();
    assert_eq!(
        sender.doc_get(allowed).await.unwrap().unwrap().value,
        json!(3)
    );
    let refused = sender.doc_get(name).await;
    assert!(matches!(refused, Err(HubError::Denied { .. })));
    // A canary gives both gets but no reader. The sequence alone is not a key.
    reader.stream_state("doc.teller.>").await.unwrap();
    assert_eq!(
        reader.doc_get(name).await.unwrap().unwrap().revision,
        second
    );
    let old = reader.doc_get_at(name, first).await.unwrap().unwrap();
    assert_eq!(old.value, json!(1));
    assert_eq!(
        reader.doc_get_at("doc.teller.other", first).await.unwrap(),
        None
    );
    let refused = reader.doc_keys("doc.teller.").await;
    assert!(matches!(refused, Err(HubError::Denied { .. })));
}

pub async fn reads_a_message_at_its_place(f: &dyn Fixture) {
    let hub = f.connect("fetch").await;
    let one = hub
        .publish(event("evt.fetch.x", 8).id("at-1"))
        .await
        .unwrap();
    let two = hub
        .publish(event("evt.fetch.x", 9).id("at-2"))
        .await
        .unwrap();
    for (p, n) in [(&one.place, 8), (&two.place, 9)] {
        let got = hub.read_at(p).await.unwrap().unwrap();
        assert_eq!((&got.place, got.body["n"].as_u64()), (p, Some(n)));
        // The record's own time, whatever time the caller's place carries.
        let stored = hub.fetch(&got.env.id).await.unwrap().unwrap();
        assert!(stored.accepted_at().is_some());
        let bare = Place::new(&p.stream, p.seq);
        let stale = bare.clone().with_accepted_at(crate::Time::UNIX_EPOCH);
        for place in [bare, stale] {
            let got = hub.read_at(&place).await.unwrap().unwrap();
            assert_eq!(got.accepted_at(), stored.accepted_at());
        }
    }
    // A copy under the first one's id, with another body: each is read at its own place.
    let first = hub.read_at(&one.place).await.unwrap().unwrap();
    let mut copy = first.clone();
    copy.body["n"] = json!(10);
    let again = f.inject("evt.fetch.x", copy.encode()).await;
    assert!(again.seq > two.place.seq);
    let got = hub.read_at(&again).await.unwrap().unwrap();
    assert_eq!((&got.place, &got.env), (&again, &first.env));
    assert_eq!(got.body, copy.body);
    assert_eq!(hub.read_at(&one.place).await.unwrap().unwrap(), first);
    let note = Draft::new("note.assign", json!({ "n": 11 })).id("at-note");
    let sent = f.connect("noter").await.send_note("s1", note).await;
    let sent = sent.unwrap().place;
    let seat = f.connect("seat-host").await;
    let got = seat.read_at(&sent).await.unwrap().unwrap();
    assert_eq!((&got.place, got.env.id.as_str()), (&sent, "at-note"));
    assert_eq!(got.body, json!({ "n": 11 }));
    // Nothing to read: a record that is no message, a place past the last, and zero.
    let unreadable = f.inject("evt.fetch.x", b"not a message".to_vec()).await;
    let missing = Place::new(&unreadable.stream, unreadable.seq + 1000);
    let zero = Place::new(&unreadable.stream, 0);
    for place in [unreadable, missing, zero] {
        assert_eq!(hub.read_at(&place).await.unwrap(), None, "{place:?}");
    }
    let other = Place::new("OTHER", 1);
    let refused = hub.read_at(&other).await;
    assert!(matches!(refused, Err(HubError::Invalid(_))), "{refused:?}");
}

/// Every step from `after` to `through`, and that each goes on from the one before it.
async fn steps(hub: &dyn Hub, filter: &str, after: &Place, through: &Place) -> Vec<EventStep> {
    let filters = [filter.to_owned()];
    let (mut at, mut out) = (after.clone(), Vec::new());
    loop {
        let step = hub.event_next(&filters, &at, through).await.unwrap();
        let Some(place) = step.place() else {
            assert_eq!(step, EventStep::End);
            return out;
        };
        assert!(at < *place && place <= through, "{at} {step:?}");
        at = place.clone();
        out.push(step);
    }
}

/// Each key counts, also one of which only the marker is left; each revision kept is a record.
/// `name` is the one key of its bucket, at its second revision `at`.
async fn counts_what_a_bucket_holds(hub: &dyn Hub, name: &str, mut at: Revision) {
    let held = async || {
        let state = hub.stream_state(name).await.unwrap();
        ((state.keys, state.messages), state.bytes)
    };
    let (figures, two) = held().await;
    assert_eq!(figures, (1, 2));
    // Five revisions of a key are kept.
    for n in 3..=7 {
        at = hub.doc_update(name, json!(n), at).await.unwrap();
    }
    let (figures, five) = held().await;
    assert_eq!(figures, (1, 5));
    assert!(two > 0 && five > two, "{two} {five}");
    let other = "doc.streams.thread.b";
    let made = hub.doc_create(other, json!(1)).await.unwrap();
    assert_eq!(held().await.0, (2, 6));
    hub.doc_delete(name, at).await.unwrap();
    let (figures, marked) = held().await;
    assert_eq!(figures, (2, 2), "a live key and a marker");
    assert!(marked < five, "{marked} {five}");
    hub.doc_create(name, json!(2)).await.unwrap();
    assert_eq!(held().await.0, (2, 3), "after the marker");
    hub.doc_delete(other, made).await.unwrap();
    assert_eq!(held().await.0, (2, 3));
}

/// Each call says what the hub has then: the last sequence moves with each write, and
/// the time only with a stream made again.
pub async fn states_a_stream(f: &dyn Fixture) {
    let hub = f.connect("streams").await;
    // An identity with no rows of its own reads as well, of a unit that is not its own.
    let other = f.connect("stranger").await;

    let name = "doc.streams.thread.a";
    let empty = other.stream_state(name).await.unwrap();
    assert_eq!(empty.stream, "KV_doc_streams");
    assert_eq!(empty.subject, "$KV.doc_streams.thread.a");
    assert_eq!(empty.last, 0);
    // The bucket's handle is open and kept from here on.
    let first = hub.doc_create(name, json!(1)).await.unwrap();
    let one = hub.stream_state(name).await.unwrap();
    assert_eq!((one.last, one.created), (first.0, empty.created));
    let second = hub.doc_update(name, json!(2), first).await.unwrap();
    let set = "doc.streams.thread.>";
    let two = hub.stream_state(set).await.unwrap();
    assert_eq!((two.last, two.created), (second.0, empty.created));
    assert_eq!(two.subject, "$KV.doc_streams.thread.>");
    assert_eq!(other.stream_state(set).await.unwrap(), two);
    counts_what_a_bucket_holds(&*hub, name, second).await;

    f.remake("KV_doc_streams").await;
    let new = hub.stream_state(set).await.unwrap();
    assert_eq!(new.last, 0);
    assert_eq!((new.keys, new.messages, new.bytes), (0, 0, 0));
    assert_ne!(new.created, two.created);
    let mut at = hub.doc_create(name, json!(1)).await.unwrap();
    while at <= second {
        at = hub.doc_update(name, json!(at.0), at).await.unwrap();
    }
    let past = hub.stream_state(set).await.unwrap();
    assert_eq!((past.last, past.created), (at.0, new.created));

    let filter = "evt.streams.x";
    let before = other.stream_state(filter).await.unwrap();
    assert_eq!((&*before.stream, &*before.subject), ("EVT", filter));
    assert_eq!(before.last, other.events_tail().await.unwrap().seq);
    let sent = hub.publish(event(filter, 1)).await.unwrap().place;
    let after = hub.stream_state(filter).await.unwrap();
    assert_eq!((after.last, after.created), (sent.seq, before.created));
    assert_eq!(after.messages, before.messages + 1);
    assert!(after.bytes > before.bytes && after.keys >= before.keys.max(1));

    f.remake("EVT").await;
    let new = hub.stream_state(filter).await.unwrap();
    assert_eq!(new.last, 0);
    assert_ne!(new.created, after.created);
    let mut last = 0;
    while last <= after.last {
        last = hub.publish(event(filter, last)).await.unwrap().place.seq;
    }
    let past = hub.stream_state(filter).await.unwrap();
    assert_eq!((past.last, past.created), (last, new.created));

    for of in ["note.w1", "doc.streams", "doc.*.x"] {
        let refused = hub.stream_state(of).await;
        assert!(matches!(refused, Err(HubError::Invalid(_))), "{refused:?}");
    }
}

pub async fn reads_events_to_a_fixed_place(f: &dyn Fixture) {
    let hub = f.connect("bounds").await;
    let start = Place::new("EVT", 0);
    assert_eq!(hub.events_tail().await.unwrap(), start);
    assert_eq!(steps(&*hub, "evt.>", &start, &start).await, []);

    let mut sent = Vec::new();
    for n in 1..=5 {
        let kind = if n == 4 {
            "evt.bounds.z"
        } else {
            "evt.bounds.y"
        };
        sent.push(hub.publish(event(kind, n)).await.unwrap().place);
    }
    // A durable reader with one event done and one in hand.
    let mut d = hub.consume("held", &["evt.bounds.>".into()]).await.unwrap();
    next(&mut d).await.ack().await.unwrap();
    let held = next(&mut d).await;
    let through = hub.events_tail().await.unwrap();
    assert_eq!(through, sent[4]);
    // Later than the upper place, and never read below.
    let later = f.inject("evt.bounds.y", b"not a message".to_vec()).await;

    let read = steps(&*hub, "evt.bounds.y", &start, &through).await;
    assert_eq!(read.len(), 5);
    for (step, place) in read.iter().zip(&sent) {
        assert_eq!(step.place(), Some(place));
        match step {
            EventStep::Event(m) => {
                assert_eq!(m.body["n"], place.seq);
                assert!(m.accepted_at().is_some());
            }
            step => assert_eq!(
                (step, place),
                (&EventStep::Passed(sent[3].clone()), &sent[3])
            ),
        }
    }
    // From a place kept earlier, and one that the kit cannot read.
    let tail = steps(&*hub, "evt.>", &sent[3], &hub.events_tail().await.unwrap()).await;
    assert!(
        matches!(&tail[..], [EventStep::Event(m), EventStep::Unread(bad)]
            if m.place == sent[4] && bad.place == later && bad.bytes == b"not a message"),
        "{tail:?}"
    );

    // Stop between batches and resume from just the returned place. Two
    // matching filters must give the same record once.
    let filters = ["evt.bounds.y".into(), "evt.*.y".into()];
    let limit = std::num::NonZeroUsize::new(3).unwrap();
    let batch = hub
        .event_batch(&filters, &start, &through, limit)
        .await
        .unwrap();
    assert_eq!(batch, read[..3]);
    let at = batch.last().unwrap().place().unwrap();
    assert_eq!(
        hub.event_batch(&filters, at, &through, limit)
            .await
            .unwrap(),
        read[3..]
    );
    assert!(
        hub.event_batch(&filters, &through, &through, limit)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        hub.event_batch(&filters, &sent[3], &later, limit)
            .await
            .unwrap(),
        tail
    );
    assert!(
        hub.event_batch(&["note.>".into()], &start, &through, limit)
            .await
            .is_err()
    );

    // The durable reader is where it was: one done, one in hand.
    assert_eq!((held.place(), held.delivered), (&sent[1], 1));
    assert!(hub.settled("bounds", "held", &sent[0]).await.unwrap());
    assert!(!hub.settled("bounds", "held", &sent[1]).await.unwrap());

    // The oldest gone, one from the middle, and the last below the upper place.
    for i in [0, 2, 4] {
        f.remove(&sent[i]).await;
    }
    let gap = |i: usize| EventStep::Gap {
        first: sent[i].clone(),
        last: sent[i].clone(),
    };
    let read = steps(&*hub, "evt.>", &start, &through).await;
    let at: Vec<_> = read.iter().filter_map(EventStep::place).collect();
    assert_eq!(at, sent.iter().collect::<Vec<_>>());
    assert_eq!(
        (&read[0], &read[2], &read[4]),
        (&gap(0), &gap(2), &gap(4)),
        "{read:?}"
    );
    let sparse = hub
        .event_batch(
            &["evt.bounds.z".into()],
            &start,
            &through,
            std::num::NonZeroUsize::new(5).unwrap(),
        )
        .await
        .unwrap();
    assert!(
        matches!(&sparse[..], [EventStep::Gap { .. }, EventStep::Passed(p), EventStep::Gap { .. }, EventStep::Event(m), EventStep::Gap { .. }] if p == &sent[1] && m.place == sent[3])
    );
    // One done stays done once its record is gone.
    assert!(hub.settled("bounds", "held", &sent[0]).await.unwrap());
    // One gap for a whole range, and the upper place kept where all of it is gone.
    for i in [1, 3] {
        f.remove(&sent[i]).await;
    }
    f.remove(&later).await;
    let all = EventStep::Gap {
        first: sent[0].clone(),
        last: through.clone(),
    };
    assert_eq!(steps(&*hub, "evt.bounds.y", &start, &through).await, [all]);
    assert_eq!(hub.events_tail().await.unwrap(), later);

    // The durable reader goes on after the one in hand, given nothing meanwhile.
    held.ack().await.unwrap();
    let last = hub.publish(event("evt.bounds.y", 6)).await.unwrap();
    let got = next(&mut d).await;
    assert_eq!((got.place(), got.delivered), (&last.place, 1));
    got.ack().await.unwrap();

    let evt = ["evt.>".to_owned()];
    let note = Place::new("NOTE", 1);
    for refused in [
        hub.event_next(&evt, &start, &note).await,
        hub.event_next(&evt, &note, &through).await,
        hub.event_next(&["note.>".into()], &start, &through).await,
        hub.event_next(&["evt.>.x".into()], &start, &through).await,
        hub.event_next(&["evt".into()], &start, &through).await,
    ] {
        assert!(matches!(refused, Err(HubError::Invalid(_))), "{refused:?}");
    }
}

pub async fn keeps_documents_at_revisions(f: &dyn Fixture) {
    let hub = f.connect("docs").await;
    let name = "doc.docs.item.a";
    assert_eq!(hub.doc_get(name).await.unwrap(), None);
    let r1 = hub.doc_create(name, json!({ "n": 1 })).await.unwrap();
    assert!(matches!(
        hub.doc_create(name, json!({ "n": 9 })).await,
        Err(HubError::Conflict { expected: 0, .. })
    ));
    let r2 = hub.doc_update(name, json!({ "n": 2 }), r1).await.unwrap();
    assert!(r2 > r1);
    assert!(matches!(
        hub.doc_update(name, json!({ "n": 3 }), r1).await,
        Err(HubError::Conflict { expected, .. }) if expected == r1.0
    ));
    let now = hub.doc_get(name).await.unwrap().unwrap();
    assert_eq!((now.value, now.revision), (json!({ "n": 2 }), r2));
    let then = hub.doc_get_at(name, r1).await.unwrap().unwrap();
    assert_eq!(then.value, json!({ "n": 1 }));
    hub.doc_create("doc.docs.item.b", json!(1)).await.unwrap();
    hub.doc_create("doc.docs.other", json!(1)).await.unwrap();
    let listed = hub.doc_list("doc.docs.item.", 4).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0], hub.doc_get(name).await.unwrap().unwrap());
    assert_eq!(listed[1].name, "doc.docs.item.b");
    for reads in [0, 1, 4] {
        let rows = hub.doc_rows("doc.docs.item.", reads).await.unwrap();
        let rows: Vec<_> = rows.map(Result::unwrap).collect().await;
        assert_eq!(
            rows,
            listed
                .clone()
                .into_iter()
                .map(crate::DocRow::Doc)
                .collect::<Vec<_>>()
        );
    }
    let none = hub.doc_rows("doc.docs.none.", 4).await.unwrap();
    assert_eq!(none.count().await, 0);
    assert_eq!(
        hub.doc_keys("doc.docs.item.").await.unwrap(),
        ["doc.docs.item.a", "doc.docs.item.b"]
    );
    assert_eq!(
        hub.doc_get_at(name, Revision(r2.0 + 99)).await.unwrap(),
        None
    );
    // Other keys do not consume this key's history. Only its sixth put evicts r1.
    let mut last = r2;
    for n in 3..=5 {
        last = hub.doc_update(name, json!(n), last).await.unwrap();
    }
    assert_eq!(hub.doc_get_at(name, r1).await.unwrap(), Some(then));
    hub.doc_update(name, json!(6), last).await.unwrap();
    assert_eq!(hub.doc_get_at(name, r1).await.unwrap(), None);
    assert_eq!(
        hub.doc_get_at(name, r2).await.unwrap().unwrap().revision,
        r2
    );
}

pub async fn watches_a_document(f: &dyn Fixture) {
    let hub = f.connect("watch").await;
    let name = "doc.watch.v";
    let mut fresh = hub.doc_watch("doc.watch.w").await.unwrap();
    let r1 = hub.doc_create(name, json!(1)).await.unwrap();
    let mut w = hub.doc_watch(name).await.unwrap();
    assert_eq!(w.next().await.unwrap().unwrap().revision, r1);
    let r2 = hub.doc_update(name, json!(2), r1).await.unwrap();
    let got = w.next().await.unwrap().unwrap();
    assert_eq!((got.value, got.revision), (json!(2), r2));
    let rw = hub.doc_create("doc.watch.w", json!("w")).await.unwrap();
    assert_eq!(fresh.next().await.unwrap().unwrap().revision, rw);
}

/// One watch gives the current value of each document under a prefix, in the order of their
/// writes, then what is written and deleted after it, a document made later too.
pub async fn watches_a_set_of_documents(f: &dyn Fixture) {
    let hub = f.connect("shelf").await;
    let (a, b, c) = ("doc.shelf.set.a", "doc.shelf.set.b.2", "doc.shelf.set.c");
    let ra = hub.doc_create(a, json!(1)).await.unwrap();
    let rb = hub.doc_create(b, json!(1)).await.unwrap();
    hub.doc_create("doc.shelf.settled", json!(1)).await.unwrap();
    let ra = hub.doc_update(a, json!(2), ra).await.unwrap();
    let mut set = hub.doc_watch_all("doc.shelf.set.").await.unwrap();
    let mut unit = hub.doc_watch_all("doc.shelf.").await.unwrap();
    let mut next = async || {
        let doc = set.next().await.unwrap().unwrap();
        (doc.name.clone(), doc.value.clone(), doc.revision)
    };
    assert_eq!(next().await, (b.into(), json!(1), rb));
    assert_eq!(next().await, (a.into(), json!(2), ra));

    let rc = hub.doc_create(c, json!(3)).await.unwrap();
    assert_eq!(next().await, (c.into(), json!(3), rc));
    hub.doc_create("doc.shelf.other", json!(1)).await.unwrap();
    hub.doc_delete(b, rb).await.unwrap();
    assert_eq!(next().await, (b.into(), json!(null), Revision(0)));
    let rb = hub.doc_create(b, json!(4)).await.unwrap();
    assert_eq!(next().await, (b.into(), json!(4), rb));

    // A slow watch passes over what a deletion took with it.
    let mut names = Vec::new();
    while names.len() < 6 {
        names.push(unit.next().await.unwrap().unwrap().name);
    }
    let settled = "doc.shelf.settled";
    assert_eq!(names, [settled, a, c, "doc.shelf.other", b, b]);

    for not in ["doc.shelf.set", "doc.shelf", "doc.", "", "evt.shelf."] {
        let refused = hub.doc_watch_all(not).await.map(drop);
        assert!(matches!(refused, Err(HubError::Invalid(_))), "{refused:?}");
    }
    f.remake("KV_doc_shelf").await;
    for old in [&mut set, &mut unit] {
        let ended = old.next().await.expect("why it ended");
        assert!(matches!(ended, Err(HubError::Invalid(_))), "{ended:?}");
        assert!(old.next().await.is_none());
    }
}

/// A bucket made again counts its revisions anew: a watch of the old one ends, also
/// where the new one is past what it gave, and one begun now gives each from the first.
pub async fn ends_a_watch_with_its_bucket(f: &dyn Fixture) {
    let hub = f.connect("watch").await;
    let (name, other) = ("doc.watch.again", "doc.watch.other");
    let mut at = hub.doc_create(name, json!(0)).await.unwrap();
    for n in 1..5 {
        at = hub.doc_update(name, json!(n), at).await.unwrap();
    }
    let mut read = hub.doc_watch(name).await.unwrap();
    assert_eq!(read.next().await.unwrap().unwrap().revision, at);
    let mut unread = hub.doc_watch(name).await.unwrap();
    let mut absent = hub.doc_watch("doc.watch.never").await.unwrap();

    f.remake("KV_doc_watch").await;
    let mut fresh = hub.doc_watch(name).await.unwrap();
    let first = hub.doc_create(name, json!("new")).await.unwrap();
    assert!(first < at);
    let mut last = hub.doc_create(other, json!(0)).await.unwrap();
    while last <= at {
        last = hub.doc_update(other, json!(last.0), last).await.unwrap();
    }
    let next = hub.doc_update(name, json!("next"), first).await.unwrap();
    for old in [&mut read, &mut unread, &mut absent] {
        let ended = old.next().await.expect("why it ended");
        assert!(matches!(ended, Err(HubError::Invalid(_))), "{ended:?}");
        assert!(old.next().await.is_none());
    }
    for revision in [first, next] {
        assert_eq!(fresh.next().await.unwrap().unwrap().revision, revision);
    }
}

/// The names, values and revisions of a held set now.
async fn newest(held: &Held) -> Vec<(String, serde_json::Value, Revision)> {
    let docs = held.newest().await.unwrap();
    assert!(docs.iter().all(|(name, doc)| *name == doc.name));
    let row = |d: &Arc<Doc>| (d.name.clone(), d.value.clone(), d.revision);
    docs.values().map(row).collect()
}

/// A held set is the documents under its prefix, as `doc_get` gives each: also after more
/// writes than the hub keeps revisions, deletions, and more documents than one read has.
pub async fn holds_a_set_of_documents(f: &dyn Fixture) {
    let hub = f.connect("shelf").await;
    let reader = f.connect("rights").await;
    let (a, b, c) = ("doc.shelf.held.a", "doc.shelf.held.b.2", "doc.shelf.held.c");
    let held = reader.doc_hold("doc.shelf.held.").await.unwrap();
    let keys = reader.doc_hold_keys("doc.shelf.held.").await.unwrap();
    assert!(keys.newest().await.unwrap().is_empty());
    assert_eq!(newest(&held).await, []);
    hub.doc_create("doc.shelf.heldover", json!(0))
        .await
        .unwrap();
    assert_eq!(newest(&held).await, []);

    let mut ra = hub.doc_create(a, json!(0)).await.unwrap();
    let rb = hub.doc_create(b, json!(1)).await.unwrap();
    let rc = hub.doc_create(c, json!(null)).await.unwrap();
    let was = held.newest().await.unwrap();
    assert_eq!(*was[a], hub.doc_get(a).await.unwrap().unwrap());
    assert_eq!(was[c].revision, rc, "a stored null is a document");
    let before = keys.newest().await.unwrap();
    assert_eq!(before.iter().collect::<Vec<_>>(), [a, b, c]);

    // What was not written is the same value, and the answer before stays as it was.
    ra = hub.doc_update(a, json!(1), ra).await.unwrap();
    let is = held.newest().await.unwrap();
    assert_eq!((&is[a].value, is[a].revision), (&json!(1), ra));
    assert!(Arc::ptr_eq(&was[b], &is[b]) && Arc::ptr_eq(&was[c], &is[c]));
    assert_eq!((was.len(), &was[a].value), (3, &json!(0)));

    // Revisions that were not read before a later one, or a deletion, took their place.
    for n in 2..=10 {
        ra = hub.doc_update(a, json!(n), ra).await.unwrap();
    }
    hub.doc_delete(c, rc).await.unwrap();
    assert_eq!(
        keys.newest().await.unwrap().iter().collect::<Vec<_>>(),
        [a, b]
    );
    assert!(before.contains(c));
    let is = held.newest().await.unwrap();
    assert_eq!(is.keys().collect::<Vec<_>>(), [a, b]);
    assert_eq!((&is[a].value, is[a].revision), (&json!(10), ra));

    hub.doc_delete(b, rb).await.unwrap();
    assert!(!keys.newest().await.unwrap().contains(b));
    let rb = hub.doc_create(b, json!(2)).await.unwrap();
    let rc = hub.doc_create(c, json!(3)).await.unwrap();
    hub.doc_delete(c, rc).await.unwrap();
    assert_eq!(
        keys.newest().await.unwrap().iter().collect::<Vec<_>>(),
        [a, b]
    );
    let want = [(a.into(), json!(10), ra), (b.into(), json!(2), rb)];
    assert_eq!(newest(&held).await, want);
    // Two that ask at once, and one that begins now.
    let (one, two) = tokio::join!(newest(&held), newest(&held));
    assert_eq!((&one[..], &two[..]), (&want[..], &want[..]));
    let fresh = reader.doc_hold("doc.shelf.held.").await.unwrap();
    assert_eq!(newest(&fresh).await, want);

    hub.doc_delete(a, ra).await.unwrap();
    hub.doc_delete(b, rb).await.unwrap();
    assert!(keys.newest().await.unwrap().is_empty());
    assert_eq!(newest(&held).await, []);

    // More than one read of them, by a set that has read some and by one that has not.
    let mut many = Vec::new();
    for n in 0..300 {
        let name = format!("doc.shelf.held.n{n:03}");
        let r = hub.doc_create(&name, json!(n)).await.unwrap();
        many.push((name, json!(n), r));
    }
    assert_eq!(newest(&held).await, many);
    assert!(
        keys.newest()
            .await
            .unwrap()
            .iter()
            .eq(many.iter().map(|m| &m.0))
    );
    let fresh = reader.doc_hold("doc.shelf.held.").await.unwrap();
    assert_eq!(newest(&fresh).await, many);

    for not in ["doc.shelf.held", "doc.shelf", "doc.", "", "evt.shelf."] {
        let refused = hub.doc_hold_keys(not).await.map(drop);
        assert!(matches!(refused, Err(HubError::Invalid(_))), "{refused:?}");
        let refused = hub.doc_hold(not).await.map(drop);
        assert!(matches!(refused, Err(HubError::Invalid(_))), "{refused:?}");
    }
}

/// `newest()` has each write that had its answer when it was called, on another connection
/// too, while one goes on writing; a deletion likewise.
pub async fn holds_what_was_written_before_it_was_asked(f: &dyn Fixture) {
    let hub = f.connect("shelf").await;
    let held = f.connect("rights").await;
    let held = held.doc_hold("doc.shelf.seen.").await.unwrap();
    let (name, other) = ("doc.shelf.seen.a", "doc.shelf.seen.b");
    let mut at = hub.doc_create(name, json!(0)).await.unwrap();
    for n in 1..=100 {
        at = hub.doc_update(name, json!(n), at).await.unwrap();
        assert_eq!(held.newest().await.unwrap()[name].value, json!(n));
        let r = hub.doc_create(other, json!(n)).await.unwrap();
        assert_eq!(held.newest().await.unwrap()[other].revision, r);
        hub.doc_delete(other, r).await.unwrap();
        assert!(!held.newest().await.unwrap().contains_key(other));
    }
    // Each write that had its answer is asked for while the next ones are made.
    let (tell, mut told) = tokio::sync::mpsc::channel(1);
    let write = async move {
        for n in 101..=300u64 {
            at = hub.doc_update(name, json!(n), at).await.unwrap();
            tell.send(n).await.unwrap();
        }
    };
    let read = async {
        while let Some(n) = told.recv().await {
            let docs = held.newest().await.unwrap();
            assert!(docs[name].value.as_u64().unwrap() >= n);
        }
    };
    tokio::join!(write, read);
}

/// A bucket made again has none of the documents of the old one, whether it ends before
/// what the set has read, at the same revision or after it.
pub async fn holds_a_bucket_made_again(f: &dyn Fixture) {
    let hub = f.connect("shelf").await;
    let (old, new) = ("doc.shelf.made.old", "doc.shelf.made.new");
    for past in [None, Some(-1), Some(0), Some(1)] {
        f.remake("KV_doc_shelf").await;
        let held = hub.doc_hold("doc.shelf.made.").await.unwrap();
        let keys = hub.doc_hold_keys("doc.shelf.made.").await.unwrap();
        hub.doc_create("doc.shelf.made.older", json!(0))
            .await
            .unwrap();
        hub.doc_create("doc.shelf.other", json!(0)).await.unwrap();
        let last = hub.doc_create(old, json!("old")).await.unwrap();
        assert_eq!(newest(&held).await.len(), 2);
        assert!(keys.newest().await.unwrap().contains(old));
        f.remake("KV_doc_shelf").await;
        let Some(past) = past else {
            assert_eq!(newest(&held).await, []);
            assert!(keys.newest().await.unwrap().is_empty());
            continue;
        };
        let mut at = hub.doc_create(new, json!(0)).await.unwrap();
        while at.0 < last.0.saturating_add_signed(past) {
            at = hub.doc_update(new, json!(at.0), at).await.unwrap();
        }
        let docs = newest(&held).await;
        assert_eq!(
            keys.newest().await.unwrap().iter().collect::<Vec<_>>(),
            [new]
        );
        assert_eq!(docs.len(), 1, "{past}: {docs:?}");
        assert_eq!((docs[0].0.as_str(), docs[0].2), (new, at), "{past}");
    }
}

async fn a_purge_cannot_cross_bucket_replacement(f: &dyn Fixture) {
    let hub = f.connect("shelf").await;
    let name = "doc.shelf.stuck.one";
    f.remake("KV_doc_shelf").await;
    let old = hub.doc_create(name, json!("trying")).await.unwrap();
    let past = hub.doc_update(name, json!("past"), old).await.unwrap();
    let created = hub.stream_state(name).await.unwrap().created;
    assert_eq!(
        hub.doc_get_at(name, past).await.unwrap().unwrap().value,
        "past"
    );
    f.remake("KV_doc_shelf").await;
    let new = hub.doc_create(name, json!("stuck")).await.unwrap();
    assert!(hub.doc_purge_before(name, past, created).await.is_err());
    assert_eq!(hub.doc_get(name).await.unwrap().unwrap().revision, new);
    // Even the same sequence at the same key is a different boundary.
    let second = hub.doc_update(name, json!("trying"), new).await.unwrap();
    assert_eq!(second, past);
    assert!(hub.doc_purge_before(name, past, created).await.is_err());
    assert_eq!(
        hub.doc_get_at(name, new).await.unwrap().unwrap().value,
        "stuck"
    );
}

/// Publish a jam event through the underlying `aside` hub and start a service on
/// its wrapped connection. Return the running service, the event's place, and
/// the stuck document once the service has recorded it. The next delivery succeeds.
pub async fn start_wrapped_recovery(
    hub: &dyn Hub,
    wrapped: Arc<dyn Hub>,
    clock: &ScriptedClock,
) -> (Running, Place, Doc) {
    let sent = hub.publish(event("evt.aside.jam", 1)).await.unwrap();
    let name = format!("doc.aside.stuck.{}", sent.id);
    let mut service = Service::new("aside", "v1", wrapped)
        .boot(clock.now(), None)
        .started(clock.now())
        .consume(&["evt.aside.jam"])
        .start(Jams(None, true.into()))
        .await
        .unwrap();
    service.wait(|s| s.stuck.is_some()).await;
    let stuck = hub.doc_get(&name).await.unwrap().unwrap();
    (service, sent.place, stuck)
}

#[cfg(test)]
#[tokio::test]
async fn a_wrapped_service_trims_after_recovery() {
    let f = Memory::default();
    let hub = f.connect("aside").await;
    let wrapped = Arc::new(SlowHub {
        hub: hub.clone(),
        made: Default::default(),
        apply: Default::default(),
    });
    let (mut service, place, stuck) =
        start_wrapped_recovery(hub.as_ref(), wrapped, f.clock()).await;
    let name = &stuck.name;
    f.clock.advance(chrono::Duration::seconds(30));
    service
        .wait(|s| s.handled.iter().any(|(handled, _, _)| handled == &place))
        .await;
    assert_eq!(
        hub.doc_get(name).await.unwrap().unwrap().value["hold"],
        "past"
    );
    assert!(
        hub.doc_get_at(name, stuck.revision)
            .await
            .unwrap()
            .is_none()
    );
    service.stop().await.unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn purges_only_earlier_revisions_of_one_key() {
    let f = Memory::default();
    let hub = f.connect("docs").await;
    let name = "doc.docs.history.one";
    let other = "doc.docs.history.two";
    let old = hub.doc_create(name, json!(1)).await.unwrap();
    let neighbor = hub.doc_create(other, json!(2)).await.unwrap();
    let past = hub.doc_update(name, json!(3), old).await.unwrap();
    let newer = hub.doc_update(name, json!(4), past).await.unwrap();
    let created = hub.stream_state(name).await.unwrap().created;
    hub.doc_purge_before(name, neighbor, created).await.unwrap();
    assert!(hub.doc_get_at(name, old).await.unwrap().is_some());
    hub.doc_purge_before(name, past, created).await.unwrap();
    assert!(hub.doc_get_at(name, old).await.unwrap().is_none());
    assert_eq!(
        hub.doc_get_at(other, neighbor)
            .await
            .unwrap()
            .unwrap()
            .value,
        2
    );
    assert_eq!(hub.doc_get_at(name, past).await.unwrap().unwrap().value, 3);
    assert_eq!(hub.doc_get(name).await.unwrap().unwrap().revision, newer);
}

/// A late create of a document that was deleted is refused; only [`Hub::doc_create`] makes
/// it again.
pub async fn a_new_name_is_used_once(f: &dyn Fixture) {
    let hub = f.connect("docs").await;
    let name = "doc.docs.item.once";
    let conflict = Err(HubError::Conflict {
        key: name.into(),
        expected: 0,
    });
    let first = hub.doc_create_new(name, json!(1)).await.unwrap();
    assert_eq!(hub.doc_create_new(name, json!(2)).await, conflict);
    hub.doc_delete(name, first).await.unwrap();
    assert_eq!(hub.doc_create_new(name, json!(3)).await, conflict);
    assert_eq!(hub.doc_get(name).await.unwrap(), None);
    hub.doc_create(name, json!(4)).await.unwrap();
    assert_eq!(hub.doc_get(name).await.unwrap().unwrap().value, json!(4));
}

pub async fn deletes_only_the_current_revision(f: &dyn Fixture) {
    let hub = f.connect("docs").await;
    let name = "doc.docs.retire.part";
    let conflict = |r: Revision| {
        Err(HubError::Conflict {
            key: name.into(),
            expected: r.0,
        })
    };
    assert_eq!(
        hub.doc_delete(name, Revision(0)).await,
        conflict(Revision(0))
    );
    let first = hub.doc_create(name, json!(1)).await.unwrap();
    let mut watch = hub.doc_watch(name).await.unwrap();
    let mut slow = hub.doc_watch(name).await.unwrap();
    assert_eq!(watch.next().await.unwrap().unwrap().revision, first);
    let current = hub.doc_update(name, json!(null), first).await.unwrap();
    assert_eq!(hub.doc_delete(name, first).await, conflict(first));
    let live = hub.doc_get(name).await.unwrap().unwrap();
    assert_eq!(live.revision, current);
    assert!(!live.is_deleted());
    assert_eq!(watch.next().await.unwrap().unwrap(), live);
    assert_eq!(hub.doc_keys("doc.docs.retire.").await.unwrap(), [name]);

    hub.doc_delete(name, current).await.unwrap();
    let deleted = watch.next().await.unwrap().unwrap();
    assert_eq!(deleted.name, name);
    assert!(deleted.is_deleted());
    assert_eq!(slow.next().await.unwrap().unwrap(), deleted);
    assert_eq!(hub.doc_get(name).await.unwrap(), None);
    assert_eq!(hub.doc_get_at(name, deleted.revision).await.unwrap(), None);
    assert!(hub.doc_keys("doc.docs.retire.").await.unwrap().is_empty());
    assert_eq!(hub.doc_get_at(name, first).await.unwrap(), None);
    assert_eq!(hub.doc_get_at(name, current).await.unwrap(), None);
    assert_eq!(hub.doc_delete(name, current).await, conflict(current));
    // Even the purge marker's bucket sequence is not a live revision.
    let marker = Revision(current.0 + 1);
    assert_eq!(hub.doc_delete(name, marker).await, conflict(marker));
    assert_eq!(
        hub.doc_update(name, json!(3), marker).await.map(drop),
        conflict(marker)
    );

    // A watcher joining while absent sees only the recreation.
    let mut fresh = hub.doc_watch(name).await.unwrap();
    let reopened = hub.doc_create(name, json!(2)).await.unwrap();
    assert!(reopened > current);
    assert_eq!(hub.doc_delete(name, current).await, conflict(current));
    assert_eq!(watch.next().await.unwrap().unwrap().revision, reopened);
    assert_eq!(fresh.next().await.unwrap().unwrap().revision, reopened);
    assert_eq!(hub.doc_get_at(name, first).await.unwrap(), None);
}

pub async fn refuses_what_the_names_do_not_grant(f: &dyn Fixture) {
    let hub = f.connect("rights").await;
    let writer = f.connect("docs").await;
    let name = "doc.docs.readable";
    assert_eq!(hub.doc_get(name).await.unwrap(), None);
    let denied = async |revision| {
        assert!(matches!(
            hub.doc_delete(name, revision).await,
            Err(HubError::Denied { .. })
        ));
        assert!(matches!(
            hub.doc_update(name, json!(3), revision).await,
            Err(HubError::Denied { .. })
        ));
    };
    denied(Revision(1)).await;
    denied(Revision(0)).await;
    let first = writer.doc_create(name, json!(1)).await.unwrap();
    let current = writer.doc_update(name, json!(2), first).await.unwrap();
    denied(first).await;
    denied(current).await;
    assert_eq!(hub.doc_get(name).await.unwrap().unwrap().revision, current);
    assert!(matches!(
        hub.publish(event("evt.other.x", 1)).await,
        Err(HubError::Denied { .. })
    ));
    assert!(matches!(
        hub.doc_create("doc.other.k", json!(1)).await,
        Err(HubError::Denied { .. })
    ));
    assert!(matches!(
        hub.doc_delete("doc.other.k", Revision(1)).await,
        Err(HubError::Denied { .. })
    ));
    assert!(matches!(
        hub.publish(event("evt.rights", 1)).await,
        Err(HubError::Invalid(_))
    ));
    // A note, and a request that no row names: no one sends them.
    assert!(matches!(
        hub.send_note("s1", Draft::new("note.assign", json!({})))
            .await,
        Err(HubError::Denied { .. })
    ));
    let worker = Seat::from_key("worker.impl.x.1").unwrap();
    assert!(matches!(
        hub.send_note_to(&worker, Draft::new("note.assign", json!({})))
            .await,
        Err(HubError::Denied { .. })
    ));
    let until = f.clock().now();
    assert!(matches!(
        hub.request(Draft::new("req.other.x", json!({})), until)
            .await,
        Err(HubError::Denied { .. })
    ));
    // Another unit's requests are not this one's to take.
    assert!(matches!(
        hub.requests("other").await,
        Err(HubError::Denied { .. })
    ));
    // A unit on every host has an identity for each, with the unit's rights.
    let host = f.connect("per-host.host-a").await;
    host.publish(event("evt.per-host.x", 1)).await.unwrap();
    host.publish(event("evt.roles.x", 1)).await.unwrap();
    host.doc_create("doc.per-host.a/b=c", json!(1))
        .await
        .unwrap();
    drop(host.requests("per-host").await.unwrap());
    for bad in ["evt..x", "evt.a b", "evt.>.x"] {
        assert!(
            matches!(
                host.consume("bad", &[bad.into()]).await,
                Err(HubError::Invalid(_))
            ),
            "{bad}"
        );
    }
}

/// What a reader cannot read, an envelope that `envelope.v1` refuses, is not sent: a
/// request so refused does not wait for an answer that no taker gives.
pub async fn refuses_what_no_reader_reads(f: &dyn Fixture) {
    let unreadable = |r: Result<SendReceipt, HubError>| matches!(r, Err(HubError::Invalid(_)));
    let hub = f.connect("unread").await;
    assert!(unreadable(hub.publish(event("evt.unread.x", 1).v(0)).await));
    // Also under an id that the hub has stored: refused, not a duplicate.
    hub.publish(event("evt.unread.x", 1).id("u1"))
        .await
        .unwrap();
    let again = hub.publish(event("evt.unread.x", 1).id("u1").v(0)).await;
    assert!(unreadable(again));
    assert!(unreadable(hub.publish(event("evt.unread.X", 1)).await));
    let noter = f.connect("noter").await;
    let note = Draft::new("note.assign", json!({})).v(0);
    assert!(unreadable(noter.send_note("s2", note).await));
    let asker = f.connect("asker").await;
    let count = Draft::new("req.answerer.add", json!({ "a": 1 })).v(0);
    let asked = asker.request(count, f.clock().now()).await;
    assert!(matches!(asked, Err(HubError::Invalid(_))), "{asked:?}");
    let mut d = hub.consume("c", &["evt.unread.>".into()]).await.unwrap();
    let readable = hub.publish(event("evt.unread.x", 2)).await.unwrap();
    // What is stored is the readable ones only, in order.
    let first = next(&mut d).await;
    assert_eq!(first.message.as_ref().unwrap().env.id, "u1");
    first.ack().await.unwrap();
    let second = next(&mut d).await;
    assert_eq!(second.place(), &readable.place);
    second.ack().await.unwrap();
}

/// A request's deadline is the whole second that its envelope carries, at or after the
/// one asked: the sender waits to it, and the unit that takes it before then reads it
/// in time. At .250 a request due at .750 is due at the next second at both ends.
pub async fn keeps_a_deadline_in_whole_seconds(f: &dyn Fixture) {
    use chrono::SubsecRound;
    let clock = f.clock();
    let asker = f.connect("asker3").await;
    let unit = f.connect("due").await;
    let whole = clock.now().trunc_subsecs(0) + chrono::Duration::seconds(1);
    clock.set(whole + chrono::Duration::milliseconds(250));
    let due = clock.now() + chrono::Duration::milliseconds(500);
    let mut taken = unit.requests("due").await.unwrap();
    let ask = asker.request(Draft::new("req.due.x", json!({})).id("due-ask"), due);
    tokio::pin!(ask);
    // The ask goes on as the unit takes it: a hub may send it only once polled again.
    let got = tokio::select! {
        r = &mut ask => panic!("the ask ended before it was taken: {r:?}"),
        got = next(&mut taken) => got,
    };
    let until = got.message.as_ref().unwrap().env.until.unwrap();
    let second = whole + chrono::Duration::seconds(1);
    assert_eq!(until, second);
    assert!(clock.now() < until, "in time as it is read");
    // Past the fraction asked, short of the second: the sender still waits.
    clock.set(second - chrono::Duration::milliseconds(1));
    assert!(futures::poll!(&mut ask).is_pending());
    clock.set(second);
    assert_eq!(
        ask.await.unwrap(),
        Answer::NoAnswer {
            id: "due-ask".into()
        }
    );
    got.ack().await.unwrap();
}
