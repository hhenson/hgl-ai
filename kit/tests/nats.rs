//! The hub on NATS, in the integration tier: a real `nats-server` with the layout applied
//! (hgl-ai#2384). The hub suite that the hub in memory passes in the unit tier; a publish
//! that the layout does not grant, refused on the tree's own `contracts/*/hub.toml`; and
//! the sample unit of hgl-ai#2383 under its own identity. Every wait is on the hub's
//! events or the scripted clock; real time bounds only a hang.

#![cfg(feature = "integration")]

#[path = "../src/testing/data.rs"]
mod data;
#[path = "sample_unit/sample.rs"]
mod sample;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_nats::StatusCode;
use async_nats::jetstream::consumer::{DeliverPolicy, PullConsumer, pull::BatchConfig};
use async_nats::jetstream::stream::Stream;
use async_trait::async_trait;
use futures::{StreamExt, TryStreamExt};
use hgl_ai_kit::hub::cred::Credential;
use hgl_ai_kit::hub::nats::{
    MAX_DOC_BYTES, MAX_MESSAGE_BYTES, NatsHub, bucket, consumer_name, reply_subject,
    request_consumer,
};
use hgl_ai_kit::hub::{Answer, Draft, Hub, HubError, Revision};
use hgl_ai_kit::testing::hub_process::OwnedDir;
use hgl_ai_kit::testing::hub_suite::{self, Fixture};
use hgl_ai_kit::testing::layout::{LaidOut, Layout, Target, UnitRights};
use hgl_ai_kit::{Clock, Message, Place, Reply, ScriptedClock, Seat, State, WayOutcome};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const COMMON: &str = "operator = \"operator\"\n\
    [[stream]]\nname = \"EVT\"\nsubjects = [\"evt.>\"]\n\
    [[stream]]\nname = \"NOTE\"\nsubjects = [\"note.>\"]\n\
    [[request]]\nname = \"req.*.health\"\nsenders = [\"operator\"]\n";

/// A layout of `common/hub.toml` and one unit for each text.
fn layout(units: &[String]) -> Layout {
    let mut files = vec![("common/hub.toml".to_owned(), COMMON.to_owned())];
    files.extend(
        units
            .iter()
            .enumerate()
            .map(|(i, t)| (format!("unit{i}"), t.clone())),
    );
    Layout::from_files(&files).expect("a layout")
}

fn unit(name: &str, more: &str) -> String {
    format!("unit = \"{name}\"\nidentity = \"{name}\"\n{more}")
}

/// The suite's hub: its identities, with the rows that [`Fixture`] names.
struct Nats {
    hub: LaidOut,
    clock: ScriptedClock,
}

impl Nats {
    /// Put the two-hour cutoff immediately after this event's hub timestamp.
    async fn age_through(&self, seq: u64) {
        let events = self.hub.admin().get_stream("EVT").await.unwrap();
        let last = events.get_raw_message(seq).await.unwrap();
        let ns = last.time.unix_timestamp_nanos();
        self.clock.set(
            chrono::DateTime::from_timestamp_nanos(i64::try_from(ns).unwrap() + 1)
                + chrono::Duration::hours(2),
        );
    }

    async fn start() -> Self {
        let mut units: Vec<String> = [
            "state",
            "watcher",
            "stamp",
            "once",
            "order",
            "again",
            "durable",
            "seat-host",
            "asker",
            "asker2",
            "asker3",
            "fetch",
            "docs",
            "watch",
            "shelf",
            "rights",
            "stranger",
            "unread",
            "bounds",
            "streams",
        ]
        .iter()
        .map(|u| unit(u, ""))
        .collect();
        let grant = |s: &str| {
            format!(
                "[[access]]\naccess = \"w\"\ntarget = {{ kind = \"subjects\", subject = \"{s}\" }}\n"
            )
        };
        units.push(unit("noter", &grant("note.>")));
        let ask = |name: &str, sender: &str| {
            format!("[[request]]\nname = \"{name}\"\nsenders = [\"{sender}\"]\n")
        };
        let mut worker = format!("per_host = true\n{}", grant("evt.roles.>"));
        for name in ["work.item", "health", "override"] {
            worker += &ask(&format!("req.per-host.{name}"), "asker");
        }
        units.push(unit("per-host", &worker));
        units.push(unit("answerer", &ask("req.answerer.add", "asker")));
        units.push(unit("intake", &ask("req.intake.x", "asker")));
        units.push(unit("late", &ask("req.late.x", "asker2")));
        units.push(unit("due", &ask("req.due.x", "asker3")));
        units.push(unit("aside", &ask("req.aside.override", "asker")));
        let mut ids: Vec<&str> = vec![
            "state",
            "watcher",
            "stamp",
            "once",
            "order",
            "again",
            "durable",
            "seat-host",
            "asker",
            "asker2",
            "asker3",
            "fetch",
            "docs",
            "watch",
            "shelf",
            "rights",
            "stranger",
            "unread",
            "bounds",
            "streams",
            "noter",
            "answerer",
            "intake",
            "late",
            "due",
            "aside",
        ];
        ids.extend(["per-host.host-a", "per-host.host-b", "per-host.host-c"]);
        let hub = LaidOut::start(&layout(&units), &ids).await;
        Self {
            hub,
            clock: ScriptedClock::at_epoch(),
        }
    }
}

#[async_trait]
impl Fixture for Nats {
    async fn connect(&self, identity: &str) -> Arc<dyn Hub> {
        let clock: Arc<dyn Clock> = Arc::new(self.clock.clone());
        Arc::new(self.hub.connect(identity, clock).await.expect("connects"))
    }

    async fn inject_note(&self, subject: &str, note: &Message) {
        let publish = async_nats::jetstream::context::Publish::build()
            .message_id(&note.env.id)
            .payload(note.encode().into());
        self.hub
            .admin()
            .send_publish(subject.to_owned(), publish)
            .await
            .unwrap()
            .await
            .unwrap();
    }

    async fn inject(&self, subject: &str, bytes: Vec<u8>) -> Place {
        let sent = self.hub.admin().publish(subject.to_owned(), bytes.into());
        let ack = sent.await.unwrap().await.unwrap();
        Place::new(&ack.stream, ack.sequence)
    }

    async fn inject_request_with_id(
        &self,
        subject: &str,
        id: &str,
        msg_id: &str,
        bytes: Vec<u8>,
    ) -> hgl_ai_kit::SendReceipt {
        let publish = async_nats::jetstream::context::Publish::build()
            .message_id(msg_id)
            .payload(bytes.into());
        let sent = self.hub.admin().send_publish(subject.to_owned(), publish);
        let ack = sent.await.unwrap().await.unwrap();
        hgl_ai_kit::SendReceipt {
            id: id.to_owned(),
            place: Place::new(&ack.stream, ack.sequence),
            duplicate: ack.duplicate,
        }
    }

    async fn inject_reply(&self, subject: &str, binding: &str, reply: &Message) {
        let publish = async_nats::jetstream::context::Publish::build()
            .message_id(&reply.env.id)
            .header("Hgl-Request", binding)
            .payload(reply.encode().into());
        let sent = self.hub.admin().send_publish(subject.to_owned(), publish);
        sent.await.unwrap().await.unwrap();
    }

    async fn remove(&self, place: &Place) {
        let stream = self.hub.admin().get_stream(&place.stream).await.unwrap();
        assert!(stream.delete_message(place.seq).await.unwrap());
    }

    async fn remake(&self, stream: &str) {
        let js = self.hub.admin();
        let old = js.get_stream(stream).await.unwrap();
        js.delete_stream(stream).await.unwrap();
        let config = old.cached_info().config.clone();
        js.create_stream(config).await.unwrap();
    }

    async fn expire_requests(&self, _: hgl_ai_kit::Time) {
        // Recreate REQ after stopping its readers. Keep sequence order
        // and the replies, but forget duplicate ids without waiting a day.
        let js = self.hub.admin();
        let old = js.get_stream("REQ").await.unwrap();
        let mut config = old.cached_info().config.clone();
        config.first_sequence = Some(old.cached_info().state.last_sequence + 1);
        js.delete_stream("REQ").await.unwrap();
        js.create_stream(config).await.unwrap();
    }

    async fn window(&self, stream: &str) -> std::time::Duration {
        let stream = self.hub.admin().get_stream(stream).await.unwrap();
        stream.cached_info().config.duplicate_window
    }

    async fn check_request_time(&self, message: &Message) {
        // Work-queue retention removes the record on ack. Read it directly
        // before returning it for replay through the service.
        let stream = self.hub.admin().get_stream("REQ").await.unwrap();
        let raw = stream.get_raw_message(message.place.seq).await.unwrap();
        assert_eq!(raw.payload.as_ref(), message.encode());
        let nanos = message
            .accepted_at()
            .unwrap()
            .timestamp_nanos_opt()
            .unwrap();
        assert_eq!(i128::from(nanos), raw.time.unix_timestamp_nanos());
    }

    /// By the hub's advisory of each. The hub sends it under the consumer's lock, in which it
    /// also closes the consumer, and tells a closed one as not found (nats-server 2.15.3,
    /// `stopWithFlags`, `infoWithSnapAndReply`): no later look finds it.
    async fn end_note_readers(&self, reader: &dyn Hub, durables: &[&str], after: Duration) {
        let client = self.hub.admin_client();
        let mut ends = Vec::new();
        for durable in durables {
            let name = consumer_name(reader.identity(), durable);
            let ended = format!("$JS.EVENT.ADVISORY.CONSUMER.DELETED.NOTE.{name}");
            ends.push(client.subscribe(ended).await.unwrap());
        }
        client.flush().await.unwrap();
        for durable in durables {
            let retired = reader.retire_note_reader(durable, after, false).await;
            assert!(retired.unwrap(), "{durable}");
        }
        for mut ended in ends {
            ended.next().await.expect("the end of the consumer");
        }
    }

    fn clock(&self) -> &ScriptedClock {
        &self.clock
    }
}

#[tokio::test]
async fn observes_reader_cursors_on_nats() {
    hub_suite::observes_reader_cursors(&Nats::start().await).await;
}

#[tokio::test]
async fn observes_state_on_nats() {
    let f = Nats::start().await;
    let events = f.hub.admin().get_stream("EVT").await.unwrap();
    hub_suite::observes_a_reader(&f, async || {
        events.delete_consumer("state~state").await.unwrap();
    })
    .await;
    let watcher = f.connect("watcher").await;
    f.hub.admin().delete_stream("EVT").await.unwrap();
    assert!(watcher.reader_state("state", "state", "EVT").await.is_err());
}

/// The suite that the hub in memory passes, on NATS.
#[tokio::test]
async fn the_hub_suite() {
    hub_suite::run(&Nats::start().await).await;
}

/// Only a reply or a pass without the request sequence is an older program's. One whose
/// sequence cannot be read is not taken for it, though its content is bound.
#[tokio::test]
async fn a_request_sequence_that_cannot_be_read_is_not_a_missing_one() {
    let f = Nats::start().await;
    let js = f.hub.admin();
    let asker = f.connect("asker").await;
    let until = || f.clock.now() + chrono::Duration::minutes(1);
    let unit = f.connect("answerer").await;
    let mut requests = unit.requests("answerer").await.unwrap();
    for (id, bad) in [("word", "x"), ("overflow", "18446744073709551616")] {
        let ask = || Draft::new("req.answerer.add", json!({})).id(id);
        let none = asker.request(ask(), f.clock.now()).await.unwrap();
        assert_eq!(none, Answer::NoAnswer { id: id.into() });
        let given = requests.next().await.unwrap().unwrap();
        let request = given.message.as_ref().unwrap();
        // A reply of this unit, with its sequence spoilt on the way.
        let stale = Reply::value(json!("stale")).body(id);
        unit.answer(request, stale).await.unwrap();
        let replies = js.get_stream("REPLY").await.unwrap();
        let subject = request.env.reply.clone().unwrap();
        let raw = replies.get_last_raw_message_by_subject(&subject).await;
        let raw = raw.unwrap();
        let mut headers = async_nats::HeaderMap::new();
        let binding = raw.headers.get("Hgl-Request").unwrap().as_str();
        headers.insert("Hgl-Request", binding);
        headers.insert("Hgl-Request-Sequence", bad);
        let sent = js.publish_with_headers(subject, headers, raw.payload);
        let sent = sent.await.unwrap().await.unwrap();
        assert!(sent.sequence > raw.sequence && !sent.duplicate);

        // It is no answer to the record, so the unit's takes its place. That an asker
        // passes over it is tested in `hub::nats`, where the order is fixed.
        let good = Reply::value(json!("good")).body(id);
        let serve = unit.answer_once(request, good.clone());
        let (answer, served) = tokio::join!(asker.request(ask(), until()), serve);
        served.unwrap();
        assert!(
            matches!(&answer, Ok(Answer::Reply(r)) if r.body == good),
            "{answer:?}"
        );
        given.ack().await.unwrap();
    }

    let router = f.connect("per-host.host-a").await;
    let host = f.connect("per-host.host-b").await;
    let mut shared = router.requests("per-host").await.unwrap();
    let mut copies = host.addressed_requests("per-host").await.unwrap();
    let ask = Draft::new("req.per-host.work.item", json!({})).id("spoilt-pass");
    asker.request(ask, f.clock.now()).await.unwrap();
    let given = shared.next().await.unwrap().unwrap();
    let sent = router.pass(given.message.as_ref().unwrap(), "host-b").await;
    let passed = js.get_stream("REQ").await.unwrap();
    let raw = passed.get_raw_message(sent.unwrap().place.seq).await;
    let raw = raw.unwrap();
    let good = copies.next().await.unwrap().unwrap();
    assert!(good.message.is_ok());
    good.ack().await.unwrap();
    let mut headers = async_nats::HeaderMap::new();
    headers.insert("Hgl-Request-Sequence", "x");
    let sent = js.publish_with_headers(raw.subject.to_string(), headers, raw.payload);
    assert!(!sent.await.unwrap().await.unwrap().duplicate);
    let spoilt = copies.next().await.unwrap().unwrap();
    let why = &spoilt.message.as_ref().unwrap_err().reason;
    assert!(why.contains("Hgl-Request-Sequence"), "{why}");
    spoilt.ack().await.unwrap();
    given.ack().await.unwrap();
}

#[tokio::test]
async fn a_malformed_binding_leaves_the_jetstream_reply_readable() {
    hub_suite::rejects_malformed_binding_without_replacing_reply(&Nats::start().await).await;
}

/// The suite's fetches by the reads of each unit, on a layout with units (hgl-ai#5184).
#[tokio::test]
async fn a_fetch_goes_by_the_reads_of_a_layout_with_units() {
    let (hub_tomls, unit_tomls) = hub_suite::units_that_fetch();
    let texts: Vec<String> = hub_tomls.into_iter().map(|(_, text)| text).collect();
    let layout = layout(&texts).with_units(&unit_tomls).unwrap();
    let ids = ["teller", "sender", "asker", "reader"];
    let hub = LaidOut::start(&layout, &ids).await;
    let clock = ScriptedClock::at_epoch();
    let connect = async |id: &str| {
        let clock: Arc<dyn Clock> = Arc::new(clock.clone());
        let hub: Arc<dyn Hub> = Arc::new(hub.connect(id, clock).await.unwrap());
        hub
    };
    let events = hub.admin().get_stream("EVT").await.unwrap();
    let remove = async |place: &Place| {
        events.delete_message(place.seq).await.unwrap();
    };
    hub_suite::fetches_by_the_reads_of_its_unit(connect, remove).await;
    let restricted = async || {
        hub.connect("reader", Arc::new(clock.clone()))
            .await
            .unwrap()
    };
    let reader = restricted().await;
    assert!(reader.fetch("said").await.unwrap().is_some());
    let bytes = reader
        .checkpoint_ids(hub.credential("reader"))
        .await
        .unwrap();
    let snapshot: serde_json::Value = serde_json::from_slice(&bytes[64..]).unwrap();
    assert!(snapshot[2].is_null());
    let resumed = restricted().await.with_id_checkpoint(&bytes);
    assert!(matches!(
        resumed.fetch("other").await,
        Err(HubError::Denied { .. })
    ));
    assert!(resumed.fetch("said").await.unwrap().is_some());
}

/// A bounded read leaves no consumer behind and moves none, with the rights that the
/// layout already gives every unit.
#[tokio::test]
async fn a_bounded_read_makes_no_consumer() {
    let f = Nats::start().await;
    let hub = f.connect("order").await;
    let sent = hub
        .publish(Draft::new("evt.order.x", json!({})))
        .await
        .unwrap();
    drop(hub.consume("c", &["evt.order.>".into()]).await.unwrap());
    let state = async || {
        let mut stream = f.hub.admin().get_stream("EVT").await.unwrap();
        let count = stream.info().await.unwrap().state.consumer_count;
        let c = stream.consumer_info("order~c").await.unwrap();
        (count, c.delivered, c.ack_floor, c.num_pending)
    };
    let before = state().await;
    // An identity with no rows of its own.
    let other = f.connect("stranger").await;
    let reader = other
        .reader_state("order", "c", "EVT")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((reader.settled, reader.waiting), (0, 1));
    assert_eq!(
        other.reader_state("order", "absent", "EVT").await.unwrap(),
        None
    );
    assert_eq!(state().await, before);
    let through = other.events_tail().await.unwrap();
    assert_eq!(through, sent.place);
    let start = Place::new("EVT", 0);
    let step = other
        .event_next(&["evt.order.>".into()], &start, &through)
        .await
        .unwrap();
    assert_eq!(step.place(), Some(&through));
    assert_eq!(state().await, before);
}

/// A fetch reads each header of a stream once: one of an id that is known makes no reader,
/// nor does one of an unknown id while nothing is new. The first message of an id counts,
/// and one that is gone, or whose stream was made again, is not found (hgl-ai#4308).
#[tokio::test]
async fn a_fetch_reads_a_stream_from_its_start_only_once() {
    let f = Nats::start().await;
    let hub = f.connect("fetch").await;
    let sent = async |id: &str| {
        let event = Draft::new("evt.fetch.x", json!({})).id(id);
        hub.publish(event).await.unwrap().place
    };
    let readers = async || {
        let mut stream = f.hub.admin().get_stream("EVT").await.unwrap();
        stream.info().await.unwrap().state.consumer_count
    };
    let place = async |id: &str| hub.fetch(id).await.unwrap().map(|m| m.place.seq);
    let (a, b) = (sent("a").await, sent("b").await);
    assert_eq!(place("b").await, Some(b.seq));
    let before = readers().await;
    for _ in 0..3 {
        assert_eq!(place("a").await, Some(a.seq));
        assert_eq!(place("none").await, None);
    }
    assert!(readers().await <= before);
    // What came later is found, and does not take the place of an earlier one.
    let c = sent("c").await;
    let raw = f.hub.admin().get_stream("EVT").await.unwrap();
    let raw = raw.get_raw_message(a.seq).await.unwrap();
    let mut again = async_nats::HeaderMap::new();
    again.insert("Nats-Msg-Id", "d");
    let subject = "evt.fetch.x".to_owned();
    let copy = f
        .hub
        .admin()
        .publish_with_headers(subject, again, raw.payload);
    let d = copy.await.unwrap().await.unwrap().sequence;
    assert_eq!(place("c").await, Some(c.seq));
    assert_eq!(place("d").await, Some(d));
    // Deleted, the last one too.
    f.remove(&b).await;
    f.remove(&Place::new("EVT", d)).await;
    assert_eq!(place("b").await, None);
    assert_eq!(place("d").await, None);
    assert_eq!(place("a").await, Some(a.seq));
    // Other messages at the same places.
    f.remake("EVT").await;
    let c = sent("c").await;
    assert_eq!(c.seq, a.seq);
    assert_eq!(place("a").await, None);
    assert_eq!(place("c").await, Some(c.seq));
}

#[tokio::test]
async fn a_sparse_checkpoint_checks_all_gaps_in_one_request_per_lookup() {
    let f = Nats::start().await;
    let connect = async || {
        f.hub
            .connect("fetch", Arc::new(f.clock.clone()))
            .await
            .unwrap()
    };
    let hub = connect().await;
    for seq in 1..=17 {
        hub.publish(Draft::new("evt.fetch.x", json!({})).id(format!("copy-{seq}")))
            .await
            .unwrap();
    }
    for seq in (2..17).step_by(2) {
        f.remove(&Place::new("EVT", seq)).await;
    }
    assert_eq!(hub.fetch("missing").await.unwrap(), None);
    let bytes = hub.checkpoint_ids(f.hub.credential("fetch")).await.unwrap();
    let resumed = connect().await.with_id_checkpoint(&bytes);
    for round in 1..=3 {
        assert_eq!(resumed.fetch("copy-3").await.unwrap().unwrap().place.seq, 3);
        assert_eq!(resumed.fetch("missing").await.unwrap(), None);
        // One body per hit, no bodies for misses, one deletion list per lookup.
        assert_eq!(resumed.index_reads(), (round, 2 * round));
        assert_eq!(resumed.read_counts(), (0, 0, 0));
    }
}

#[tokio::test]
async fn a_quiet_filter_reads_once_per_batch() {
    let f = Nats::start().await;
    let hub = f
        .hub
        .connect("bounds", Arc::new(f.clock.clone()))
        .await
        .unwrap();
    for n in 0..8 {
        hub.publish(Draft::new("evt.bounds.other", json!(n)))
            .await
            .unwrap();
    }
    let start = Place::new("EVT", 0);
    let through = hub.events_tail().await.unwrap();
    let filters = ["evt.bounds.quiet".into()];
    let mut at = start.clone();
    for _ in 0..8 {
        let step = hub.event_next(&filters, &at, &through).await.unwrap();
        at = step.place().unwrap().clone();
    }
    assert_eq!(hub.read_counts().0, 8);
    let limit = std::num::NonZeroUsize::new(8).unwrap();
    let steps = hub
        .event_batch(&filters, &start, &through, limit)
        .await
        .unwrap();
    assert_eq!(steps.len(), 8);
    assert!(
        steps
            .iter()
            .all(|s| matches!(s, hgl_ai_kit::EventStep::Passed(_)))
    );
    assert_eq!(hub.read_counts().0, 9);

    // A saved upper bound can outlive its stream's tail.
    f.remake("EVT").await;
    let one = hub
        .publish(Draft::new("evt.bounds.other", json!(1)))
        .await
        .unwrap();
    let steps = hub
        .event_batch(&filters, &start, &through, limit)
        .await
        .unwrap();
    assert_eq!(
        steps,
        [
            hgl_ai_kit::EventStep::Passed(one.place),
            hgl_ai_kit::EventStep::Gap {
                first: Place::new("EVT", 2),
                last: through
            },
        ]
    );
}

#[tokio::test]
async fn a_new_connection_reads_only_headers_after_its_checkpoint() {
    let f = Nats::start().await;
    let connect = async || {
        f.hub
            .connect("seat-host", Arc::new(f.clock.clone()))
            .await
            .unwrap()
    };
    let hub = connect().await;
    let sender = f.connect("noter").await;
    let event = |id: &str| Draft::new("evt.seat-host.x", json!({})).id(id);
    let first = hub.publish(event("first")).await.unwrap();
    let mut reader = hub
        .consume("warm", &["evt.seat-host.>".into()])
        .await
        .unwrap();
    let delivery = reader.next().await.unwrap().unwrap();
    delivery.nak(std::time::Duration::ZERO).await.unwrap();
    let note = sender
        .send_note("desk", Draft::new("note.assign", json!({})))
        .await
        .unwrap();
    assert_eq!(
        hub.fetch(&note.id).await.unwrap().unwrap().place,
        note.place
    );
    assert_eq!(hub.read_counts(), (0, 1, 1));
    let mut bytes = hub
        .checkpoint_ids(f.hub.credential("seat-host"))
        .await
        .unwrap();
    drop(reader);
    drop(hub);
    let resumed = connect().await.with_id_checkpoint(&bytes);
    let mut reader = resumed
        .consume("warm", &["evt.seat-host.>".into()])
        .await
        .unwrap();
    let again = reader.next().await.unwrap().unwrap();
    assert_eq!(again.place(), &first.place);
    assert_eq!(
        resumed.fetch(&first.id).await.unwrap().unwrap().place,
        first.place
    );
    again.ack().await.unwrap();
    assert_eq!(
        resumed.fetch(&note.id).await.unwrap().unwrap().place,
        note.place
    );
    assert_eq!(resumed.fetch("missing").await.unwrap(), None);
    assert_eq!(resumed.read_counts(), (0, 0, 0));
    resumed.publish(event("second")).await.unwrap();
    let other = sender
        .send_note("desk", Draft::new("note.assign", json!({})))
        .await
        .unwrap();
    assert_eq!(
        resumed.fetch(&other.id).await.unwrap().unwrap().place,
        other.place
    );
    assert_eq!(resumed.read_counts(), (0, 1, 1));
    f.remove(&first.place).await;
    assert_eq!(
        connect()
            .await
            .with_id_checkpoint(&bytes)
            .fetch("first")
            .await
            .unwrap(),
        None
    );
    f.remake("EVT").await;
    let new = resumed.publish(event("new")).await.unwrap();
    assert_eq!(new.place, first.place);
    assert_eq!(
        connect()
            .await
            .with_id_checkpoint(&bytes)
            .fetch("new")
            .await
            .unwrap()
            .unwrap()
            .place,
        new.place
    );
    bytes[0] ^= 1;
    let cold = connect().await.with_id_checkpoint(&bytes);
    assert_eq!(cold.fetch("missing").await.unwrap(), None);
    assert_eq!(cold.read_counts(), (0, 1, 2));
}

/// Where each reader of `stream` starts, the oldest reader first.
async fn starts(stream: &Stream) -> Vec<DeliverPolicy> {
    let mut all: Vec<_> = stream.consumers().try_collect().await.unwrap();
    all.sort_by_key(|c| c.created);
    all.into_iter().map(|c| c.config.deliver_policy).collect()
}

/// A later fetch reads on after the last message read, even when a cached id
/// expires. A remade stream invalidates even a hit at the same sequence.
#[tokio::test]
async fn a_later_fetch_reads_only_what_is_new() {
    let f = Nats::start().await;
    let stream = f.hub.admin().get_stream("EVT").await.unwrap();
    let hub = f.connect("fetch").await;
    let sent = async |id: &str| {
        let event = Draft::new("evt.fetch.x", json!({})).id(id);
        hub.publish(event).await.unwrap().place.seq
    };
    let place = async |id: &str| hub.fetch(id).await.unwrap().map(|m| m.place.seq);
    let a = sent("a").await;
    let b = sent("b").await;
    assert_eq!(place("b").await, Some(b));
    assert_eq!(starts(&stream).await, [DeliverPolicy::All]);

    f.remove(&Place::new("EVT", a)).await;
    let c = sent("c").await;
    assert_eq!(place("a").await, None);
    assert_eq!(place("c").await, Some(c));
    let next = DeliverPolicy::ByStartSequence {
        start_sequence: b + 1,
    };
    assert_eq!(starts(&stream).await, [DeliverPolicy::All, next]);

    f.remake("EVT").await;
    sent("x").await;
    assert_eq!(sent("b").await, b);
    sent("z").await;
    assert_eq!(place("b").await, Some(b));
    assert_eq!(starts(&stream).await, [DeliverPolicy::All]);
    assert_eq!(place("c").await, None);
}

/// A line to the hub at `url` that loses the first delivery containing `mark` followed by
/// CRLF, and whether it has. `goes`: delete the message before forwarding the matching frame.
async fn lossy(
    url: &str,
    mark: &str,
    goes: Option<(Stream, u64, &'static str)>,
) -> (String, Arc<AtomicBool>) {
    line(url, mark, goes, Fault::Drop).await
}

#[derive(Clone)]
enum Fault {
    Drop,
    /// Drop each delivery with the mark, not the first alone.
    DropEach,
    Interrupt(Arc<tokio::sync::Notify>),
    LoseReply(Arc<tokio::sync::Notify>),
    /// Drop each listed reply once, in order, notifying on each drop.
    LoseReplies(Vec<(Vec<u8>, Arc<tokio::sync::Notify>)>),
    DropEnd,
    End,
    CorruptGet,
    /// Answer the request after a batch that ends with the mark with 503.
    NoResponder,
    /// Create this document before the first delivery with the mark goes on. Nothing is lost.
    Write(Arc<dyn Hub>, &'static str),
}

#[derive(Clone)]
struct UpGate {
    mark: Vec<u8>,
    hit: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

/// Drop a delivery, end its pull early, or corrupt a matching raw GET response.
async fn line(
    url: &str,
    mark: &str,
    goes: Option<(Stream, u64, &'static str)>,
    fault: Fault,
) -> (String, Arc<AtomicBool>) {
    line_gated(url, mark, goes, fault, None).await
}

async fn line_gated(
    url: &str,
    mark: &str,
    goes: Option<(Stream, u64, &'static str)>,
    fault: Fault,
    gate: Option<UpGate>,
) -> (String, Arc<AtomicBool>) {
    let to = url.strip_prefix("nats://").unwrap().to_owned();
    let mark = match fault {
        Fault::LoseReply(_)
        | Fault::LoseReplies(_)
        | Fault::DropEnd
        | Fault::CorruptGet
        | Fault::NoResponder => mark.as_bytes().to_vec(),
        _ => format!("{mark}\r\n").into_bytes(),
    };
    let lost = Arc::new(AtomicBool::new(false));
    let seen = lost.clone();
    let step = Arc::new(AtomicUsize::new(0));
    let gated = Arc::new(AtomicBool::new(false));
    let goes = Arc::new(tokio::sync::Mutex::new(goes));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let (to, mark, seen) = (to.clone(), mark.clone(), seen.clone());
            let (step, gated, gate) = (step.clone(), gated.clone(), gate.clone());
            let goes = goes.clone();
            let fault = fault.clone();
            tokio::spawn(async move {
                let (mut from_client, mut to_client) = client.into_split();
                let hub = TcpStream::connect(to).await.unwrap();
                let (from_hub, mut to_hub) = hub.into_split();
                let mut from_hub = BufReader::new(from_hub);
                let mut refuse = false;
                let down = async {
                    loop {
                        let mut frame = Vec::new();
                        if from_hub.read_until(b'\n', &mut frame).await? == 0 {
                            return Ok(());
                        }
                        if frame.starts_with(b"MSG ") || frame.starts_with(b"HMSG ") {
                            let line = String::from_utf8_lossy(&frame);
                            let size = line.split_whitespace().last().unwrap();
                            let end = frame.len() + size.parse::<usize>().unwrap() + 2;
                            let start = frame.len();
                            frame.resize(end, 0);
                            from_hub.read_exact(&mut frame[start..]).await?;
                        }
                        let has = |text: &[u8]| {
                            !text.is_empty() && frame.windows(text.len()).any(|w| w == text)
                        };
                        if let Some((stream, seq, _)) = goes
                            .lock()
                            .await
                            .take_if(|(_, _, text)| has(text.as_bytes()))
                        {
                            assert!(stream.delete_message(seq).await.unwrap());
                        }
                        if has(&mark)
                            && let Fault::Interrupt(retry) = &fault
                        {
                            if seen.swap(true, Ordering::SeqCst) {
                                retry.notify_one();
                            }
                            continue;
                        }
                        if let Fault::Write(hub, name) = &fault {
                            if has(&mark) && !seen.swap(true, Ordering::SeqCst) {
                                hub.doc_create(name, json!(1)).await.unwrap();
                            }
                            to_client.write_all(&frame).await?;
                            continue;
                        }
                        if let Fault::LoseReplies(plan) = &fault {
                            let at = step.load(Ordering::SeqCst);
                            if let Some((want, notify)) = plan.get(at)
                                && has(want)
                            {
                                step.store(at + 1, Ordering::SeqCst);
                                if at + 1 == plan.len() {
                                    seen.store(true, Ordering::SeqCst);
                                }
                                notify.notify_one();
                                continue;
                            }
                            to_client.write_all(&frame).await?;
                            continue;
                        }
                        if matches!(fault, Fault::NoResponder) {
                            if refuse && frame.starts_with(b"HMSG ") {
                                refuse = false;
                                seen.store(true, Ordering::SeqCst);
                                let head = String::from_utf8_lossy(&frame);
                                let to: Vec<_> = head.split_whitespace().take(3).collect();
                                let end = "NATS/1.0 503\r\n\r\n";
                                let (to, size) = (to.join(" "), end.len());
                                frame = format!("{to} {size} {size}\r\n{end}\r\n").into_bytes();
                            } else if has(&mark) {
                                refuse = !seen.load(Ordering::SeqCst);
                            }
                            to_client.write_all(&frame).await?;
                            continue;
                        }
                        if has(&mark)
                            && (!seen.swap(true, Ordering::SeqCst)
                                || matches!(fault, Fault::DropEach))
                        {
                            if let Fault::LoseReply(sent) = &fault {
                                sent.notify_one();
                            } else if matches!(fault, Fault::CorruptGet) {
                                // Leave the frame length intact so the next request can succeed.
                                let body = frame.iter().position(|b| *b == b'{').unwrap();
                                frame[body] = b'?';
                                to_client.write_all(&frame).await?;
                            } else if matches!(fault, Fault::End) {
                                let head = String::from_utf8_lossy(&frame);
                                let reader = head.split_whitespace().nth(2).unwrap();
                                let end = "NATS/1.0 404 No Messages\r\n\r\n";
                                let size = end.len();
                                let end = format!("HMSG end {reader} {size} {size}\r\n{end}\r\n");
                                to_client.write_all(end.as_bytes()).await?;
                            }
                            continue;
                        }
                        to_client.write_all(&frame).await?;
                    }
                };
                let up = async {
                    if let Some(gate) = gate
                        && !gated.load(Ordering::SeqCst)
                    {
                        let mut reader = BufReader::new(&mut from_client);
                        loop {
                            let mut line = Vec::new();
                            if reader.read_until(b'\n', &mut line).await? == 0 {
                                return Ok(());
                            }
                            let hit = line
                                .windows(gate.mark.len())
                                .any(|w| w == gate.mark.as_slice())
                                && !gated.swap(true, Ordering::SeqCst);
                            if hit {
                                gate.hit.notify_one();
                                gate.release.notified().await;
                                to_hub.write_all(&line).await?;
                                let buf = reader.buffer().to_vec();
                                if !buf.is_empty() {
                                    to_hub.write_all(&buf).await?;
                                }
                                break;
                            }
                            to_hub.write_all(&line).await?;
                        }
                    }
                    tokio::io::copy(&mut from_client, &mut to_hub)
                        .await
                        .map(drop)
                };
                // Either end closes both.
                let _: std::io::Result<()> = tokio::select! {
                    r = down => r,
                    r = up => r,
                };
            });
        }
    });
    (format!("nats://{address}"), lost)
}

/// Connect `id` through a proxy that drops the first reply matching `mark`, and
/// poll `op` until that reply is lost, returning the hub and the suspended call.
async fn until_lost_reply<T, F>(
    f: &Nats,
    id: &str,
    mark: &str,
    op: impl FnOnce(Arc<NatsHub>) -> F,
) -> (Arc<NatsHub>, std::pin::Pin<Box<F>>)
where
    T: std::fmt::Debug,
    F: Future<Output = T>,
{
    let sent = Arc::new(tokio::sync::Notify::new());
    let (url, _) = line(f.hub.url(), mark, None, Fault::LoseReply(sent.clone())).await;
    let hub = Arc::new(
        NatsHub::connect_with(&url, f.hub.credential(id), Arc::new(f.clock.clone()))
            .await
            .unwrap(),
    );
    let mut running = Box::pin(op(hub.clone()));
    tokio::select! {
        _ = sent.notified() => {}
        result = &mut running => panic!("expected a lost reply matching {mark}, got {result:?}"),
    }
    (hub, running)
}

#[tokio::test]
async fn an_interrupted_event_merge_retries_from_the_original_cursor() {
    let f = Nats::start().await;
    let direct = f.connect("bounds").await;
    for name in ["y.one", "other", "y.two", "y.broken"] {
        direct
            .publish(Draft::new(format!("evt.bounds.{name}"), json!({})))
            .await
            .unwrap();
    }
    let start = Place::new("EVT", 0);
    let through = direct.events_tail().await.unwrap();
    let filters = ["evt.bounds.y.*".into(), "evt.bounds.quiet".into()];
    let limit = std::num::NonZeroUsize::new(4).unwrap();
    let (url, lost) = line(f.hub.url(), "evt.bounds.y.broken", None, Fault::CorruptGet).await;
    let hub = NatsHub::connect_with(&url, f.hub.credential("bounds"), Arc::new(f.clock.clone()))
        .await
        .unwrap();
    assert!(
        hub.event_batch(&filters, &start, &through, limit)
            .await
            .is_err()
    );
    assert!(lost.load(Ordering::SeqCst));
    assert_eq!(hub.read_counts().0, 4);
    let mut expected = Vec::new();
    let mut at = start.clone();
    for _ in 0..4 {
        let step = direct.event_next(&filters, &at, &through).await.unwrap();
        at = step.place().unwrap().clone();
        expected.push(step);
    }
    assert_eq!(
        hub.event_batch(&filters, &start, &through, limit)
            .await
            .unwrap(),
        expected
    );
}

/// A fetch resumes from the lost message before answering (hgl-ai#4308).
#[tokio::test]
async fn a_fetch_after_a_broken_read_goes_on_from_the_lost_message() {
    for interrupt in [false, true] {
        fetch_with_loss(interrupt).await;
    }
}

async fn fetch_with_loss(interrupt: bool) {
    let f = Nats::start().await;
    let direct = f.connect("fetch").await;
    let mut seqs = Vec::new();
    for id in ["a", "b", "c"] {
        let event = Draft::new("evt.fetch.x", json!({})).id(id);
        seqs.push(direct.publish(event).await.unwrap().place.seq);
    }
    let retry = Arc::new(tokio::sync::Notify::new());
    let fault = if interrupt {
        Fault::Interrupt(retry.clone())
    } else {
        Fault::Drop
    };
    let (url, lost) = line(f.hub.url(), "Nats-Msg-Id: b", None, fault).await;
    let clock: Arc<dyn Clock> = Arc::new(f.clock.clone());
    let key = f.hub.credential("fetch");
    let hub = NatsHub::connect_with(&url, key, clock).await.unwrap();
    if interrupt {
        // Cancel as the retry reaches b. Only a can be checkpointed.
        tokio::select! {
            _ = retry.notified() => {}
            result = hub.fetch("c") => panic!("fetch ended before retry: {result:?}"),
        }
    } else {
        let recovered = hub.fetch("c").await.unwrap().unwrap();
        assert_eq!(recovered.place.seq, seqs[2]);
    }
    assert!(lost.load(Ordering::SeqCst));
    let bytes = hub.checkpoint_ids(key).await.unwrap();
    let hub = f
        .hub
        .connect("fetch", Arc::new(f.clock.clone()))
        .await
        .unwrap()
        .with_id_checkpoint(&bytes);
    for (id, seq) in ["b", "c", "a"].into_iter().zip([seqs[1], seqs[2], seqs[0]]) {
        let found = hub.fetch(id).await.unwrap();
        assert_eq!(found.map(|m| m.place.seq), Some(seq), "{id}");
    }
    assert_eq!(hub.read_counts().1, if interrupt { 2 } else { 0 });
    let stream = f.hub.admin().get_stream("EVT").await.unwrap();
    let start_sequence = seqs[1];
    assert_eq!(
        starts(&stream).await.last(),
        Some(&DeliverPolicy::ByStartSequence { start_sequence })
    );
}

/// A read that ends early since a message was deleted meanwhile, and that lost its last one,
/// does not say that the last one is not there (hgl-ai#4424): nothing after it tells of it.
#[tokio::test]
async fn a_fetch_whose_read_ends_early_reads_on() {
    let f = Nats::start().await;
    let direct = f.connect("fetch").await;
    let mut seqs = Vec::new();
    for id in ["a", "b", "c"] {
        let event = Draft::new("evt.fetch.x", json!({})).id(id);
        seqs.push(direct.publish(event).await.unwrap().place.seq);
    }
    let stream = f.hub.admin().get_stream("EVT").await.unwrap();
    let goes = Some((stream.clone(), seqs[0], "consumer_create_response"));
    let (url, lost) = lossy(f.hub.url(), "Nats-Msg-Id: c", goes).await;
    let clock: Arc<dyn Clock> = Arc::new(f.clock.clone());
    let key = f.hub.credential("fetch");
    let hub = NatsHub::connect_with(&url, key, clock).await.unwrap();
    let found = hub.fetch("c").await.unwrap();
    assert!(lost.load(Ordering::SeqCst));
    assert_eq!(found.map(|m| m.place.seq), Some(seqs[2]));
    assert_eq!(hub.fetch("a").await.unwrap(), None);
    // One reader more, from the message that was lost.
    let start_sequence = seqs[2];
    let last = DeliverPolicy::ByStartSequence { start_sequence };
    let all = starts(&stream).await;
    assert_eq!((all.len(), all.last()), (2, Some(&last)));
}

#[tokio::test]
async fn a_fetch_whose_body_expires_after_its_header_keeps_the_index() {
    let f = Nats::start().await;
    let direct = f.connect("fetch").await;
    for id in ["a", "b"] {
        direct
            .publish(Draft::new("evt.fetch.x", json!({})).id(id))
            .await
            .unwrap();
    }
    let stream = f.hub.admin().get_stream("EVT").await.unwrap();
    let goes = Some((stream.clone(), 1, "Nats-Msg-Id: a"));
    let (url, _) = lossy(f.hub.url(), "unused", goes).await;
    let key = f.hub.credential("fetch");
    let hub = NatsHub::connect_with(&url, key, Arc::new(f.clock.clone()))
        .await
        .unwrap();
    assert_eq!(hub.fetch("a").await.unwrap(), None);
    assert_eq!(hub.fetch("b").await.unwrap().unwrap().place.seq, 2);
    assert_eq!(starts(&stream).await, [DeliverPolicy::All]);
}

/// A listing whose pull ended before its last key came reads again, and names no shorter
/// list (hgl-ai#6675).
#[tokio::test]
async fn a_listing_whose_pull_ends_early_is_whole() {
    // A reader of only the shelf must use the filtered consumer. The
    // fixture already holds shelf.a and keys outside the reader's grant.
    let f = Read::start().await;
    let keeper = f.connect("keeper").await;
    let keys = [
        "doc.keeper.shelf.a",
        "doc.keeper.shelf.b",
        "doc.keeper.shelf.c",
    ];
    keeper.doc_create(keys[1], json!(1)).await.unwrap();
    // The consumer gives headers only. The size identifies the last key.
    keeper
        .doc_create(keys[2], json!("c".repeat(1000)))
        .await
        .unwrap();
    let (url, lost) = line(f.hub.url(), "Nats-Msg-Size: 1002", None, Fault::End).await;
    let key = f.hub.credential("reader");
    let hub = NatsHub::connect_with(&url, key, Arc::new(f.clock.clone()))
        .await
        .unwrap();
    assert_eq!(hub.doc_keys("doc.keeper.shelf.").await.unwrap(), keys);
    assert!(lost.load(Ordering::SeqCst));
}

/// So does one that left its first batch for a reader, as the place is large (hgl-ai#8090).
#[tokio::test]
async fn a_large_listing_whose_pull_ends_early_is_whole() {
    let f = Nats::start().await;
    let direct = f.connect("shelf").await;
    let keys: Vec<_> = (0..7).map(|i| format!("doc.shelf.big.{i}")).collect();
    for (i, key) in keys.iter().enumerate() {
        let size = if i == 6 { 1000 } else { 900_000 };
        let value = json!("x".repeat(size));
        direct.doc_create(key, value).await.unwrap();
    }
    // Only a reader gives the size in place of the value.
    let (url, lost) = line(f.hub.url(), "Nats-Msg-Size: 1002", None, Fault::End).await;
    let key = f.hub.credential("shelf");
    let hub = NatsHub::connect_with(&url, key, Arc::new(f.clock.clone()))
        .await
        .unwrap();
    assert_eq!(hub.doc_keys("doc.shelf.big.").await.unwrap(), keys);
    assert!(lost.load(Ordering::SeqCst));
}

/// Where no batch comes whole, a listing of names is the reader's (hgl-ai#8090).
#[tokio::test]
async fn a_listing_whose_batch_fails_each_time_comes_from_a_reader() {
    let f = Nats::start().await;
    let direct = f.connect("shelf").await;
    let prefix = "doc.shelf.list.";
    let keys = ["a", "b", "c"].map(|key| format!("{prefix}{key}"));
    for key in &keys {
        direct.doc_create(key, json!(1)).await.unwrap();
    }
    // Only a batch names the subject in a header.
    let mark = "Nats-Subject: $KV.doc_shelf.list.c";
    let (url, lost) = line(f.hub.url(), mark, None, Fault::DropEach).await;
    let key = f.hub.credential("shelf");
    let hub = NatsHub::connect_with(&url, key, Arc::new(f.clock.clone()))
        .await
        .unwrap();
    let batch = hub.doc_list(prefix, 4).await;
    assert!(matches!(batch, Err(HubError::Invalid(_))), "{batch:?}");
    assert!(lost.load(Ordering::SeqCst));
    assert_eq!(hub.doc_keys(prefix).await.unwrap(), keys);
    assert_eq!(hub.key_reads(), (3, 0));
}

/// A place past the first batch is read as headers. Both ways keep to the same budget.
#[tokio::test]
async fn a_large_listing_reads_headers_and_each_way_bounds_its_names() {
    let f = Nats::start().await;
    let hub = f
        .hub
        .connect("shelf", Arc::new(f.clock.clone()))
        .await
        .unwrap();
    let prefix = "doc.shelf.list.";
    let keys: Vec<_> = (0..300).map(|i| format!("{prefix}{i:03}")).collect();
    for (i, key) in keys.iter().rev().enumerate() {
        // The size marks the first that a reader gives.
        let size = if i == 0 { 1000 } else { 16 << 10 };
        hub.doc_create(key, json!("x".repeat(size))).await.unwrap();
    }
    let few = "doc.shelf.few.";
    let one = format!("{few}a");
    hub.doc_create(&one, json!(1)).await.unwrap();
    assert_eq!(hub.doc_keys(few).await.unwrap(), [one]);
    assert_eq!(hub.key_reads(), (0, 0), "a small place needs no reader");
    assert_eq!(hub.doc_keys(prefix).await.unwrap(), keys);
    assert_eq!(hub.key_reads(), (keys.len() as u64, 0));

    // Another key of the bucket, written between two pulls, does not disturb the reader, as it
    // does a list at one sequence (hgl-ai#8598).
    let write = Fault::Write(f.connect("shelf").await, "doc.shelf.sign");
    let (url, written) = line(f.hub.url(), "Nats-Msg-Size: 1002", None, write).await;
    let key = f.hub.credential("shelf");
    let beside = NatsHub::connect_with(&url, key, Arc::new(f.clock.clone()))
        .await
        .unwrap();
    assert_eq!(beside.doc_keys(prefix).await.unwrap(), keys);
    assert!(written.load(Ordering::SeqCst));
    assert_eq!(beside.key_reads(), (keys.len() as u64, 0), "one reader");

    // Room for more names than the 4 MiB of the first batch bring, and not for all.
    let name = format!("doc.{}.{}", "shelf", "list.000").capacity();
    let limited = hub.with_key_listing_limit(280 * (name + 4 * size_of::<String>()));
    let over = limited.doc_keys(prefix).await;
    assert!(matches!(over, Err(HubError::Invalid(_))), "{over:?}");
    let (read, bodies) = limited.key_reads();
    assert_eq!(bodies, 0);
    let all = keys.len() as u64;
    assert!(
        (all + 1..2 * all).contains(&read),
        "the reader stops: {read}"
    );
    // Without room for one, the batch ends the listing.
    let limited = limited.with_key_listing_limit(1);
    assert_eq!(limited.doc_keys(few).await, over);
    assert_eq!(limited.doc_keys(prefix).await, over);
    assert_eq!(limited.key_reads(), (read, 0));
    // No part has room for the first name.
    assert!(matches!(
        limited.doc_keys_from(prefix, None).await,
        Err(HubError::Invalid(_))
    ));
    // Room for some of the names: they come in parts, each once and in order.
    let limited = limited.with_key_listing_limit(16 << 10);
    assert!(limited.doc_keys(prefix).await.is_err());
    let mut part = limited.doc_keys_from(prefix, None).await.unwrap();
    let (mut given, mut parts) = (part.names, 1);
    while let Some(next) = part.next {
        part = limited.doc_keys_from(prefix, Some(&next)).await.unwrap();
        given.append(&mut part.names);
        parts += 1;
    }
    assert_eq!(given, keys);
    assert!(parts > 1);
    assert_eq!(limited.key_reads().1, 0);
    assert!(
        limited
            .doc_keys("doc.shelf.empty.")
            .await
            .unwrap()
            .is_empty()
    );
}

/// The end of a direct batch still names its last sequence when that reply was lost.
#[tokio::test]
async fn a_document_list_whose_direct_batch_loses_its_last_key_is_whole() {
    let f = Nats::start().await;
    let direct = f.connect("shelf").await;
    let keys = ["doc.shelf.list.a", "doc.shelf.list.b", "doc.shelf.list.c"];
    for key in keys {
        direct.doc_create(key, json!(1)).await.unwrap();
    }
    let stream = f.hub.admin().get_stream("KV_doc_shelf").await.unwrap();
    let last = "Nats-Subject: $KV.doc_shelf.list.c";
    let end = "NATS/1.0 204";
    // A batch without its end got no answer. Names are then a reader's at once: their batch
    // is not asked for again until the outage is over (hgl-ai#8090).
    for (names_only, mark, fault, readers) in [
        (false, last, Fault::Drop, vec![]),
        (true, last, Fault::Drop, vec![]),
        (false, end, Fault::DropEnd, vec![]),
        (
            true,
            end,
            Fault::DropEnd,
            vec![DeliverPolicy::LastPerSubject],
        ),
    ] {
        let (url, lost) = line(f.hub.url(), mark, None, fault).await;
        let key = f.hub.credential("shelf");
        let hub = NatsHub::connect_with(&url, key, Arc::new(f.clock.clone()))
            .await
            .unwrap();
        let prefix = "doc.shelf.list.";
        let names = match names_only {
            true => hub.doc_keys(prefix).await.unwrap(),
            false => {
                let docs = hub.doc_list(prefix, 4).await.unwrap();
                docs.into_iter().map(|d| d.name).collect()
            }
        };
        assert_eq!(names, keys);
        assert_eq!(starts(&stream).await, readers, "{mark}, {names_only}");
        assert!(lost.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn held_empty_prefix_needs_no_reader_after_an_unrelated_write() {
    let f = Nats::start().await;
    let hub = f.connect("shelf").await;
    let stream = f.hub.admin().get_stream("KV_doc_shelf").await.unwrap();
    let keys = hub.doc_hold_keys("doc.shelf.empty.").await.unwrap();
    assert!(keys.newest().await.unwrap().is_empty());
    hub.doc_create("doc.shelf.other", json!(1)).await.unwrap();
    assert!(keys.newest().await.unwrap().is_empty());
    assert_eq!(starts(&stream).await, [DeliverPolicy::LastPerSubject]);
}

#[tokio::test]
async fn held_refresh_counts_markers_without_another_full_reader() {
    let f = Nats::start().await;
    let hub = f.connect("shelf").await;
    let admin = f.hub.admin();
    let stream = admin.get_stream("KV_doc_shelf").await.unwrap();
    let held = hub.doc_hold("doc.shelf.count.").await.unwrap();
    let a = "doc.shelf.count.a";
    let b = "doc.shelf.count.b";
    let first = hub.doc_create(a, json!(0)).await.unwrap();
    hub.doc_update(a, json!(1), first).await.unwrap();
    let gone = hub.doc_create(b, json!(1)).await.unwrap();
    hub.doc_delete(b, gone).await.unwrap();
    let was = held.newest().await.unwrap();
    assert_eq!(was.keys().collect::<Vec<_>>(), [a]);
    hub.doc_create("doc.shelf.other", json!(1)).await.unwrap();
    assert!(Arc::ptr_eq(&was[a], &held.newest().await.unwrap()[a]));
    let follow = DeliverPolicy::ByStartSequence {
        start_sequence: gone.0 + 1,
    };
    assert_eq!(
        starts(&stream).await,
        [DeliverPolicy::LastPerSubject, follow, follow]
    );

    let filter = "$KV.doc_shelf.count.>";
    let reader = stream
        .create_consumer(async_nats::jetstream::consumer::pull::Config {
            filter_subject: filter.into(),
            deliver_policy: DeliverPolicy::LastPerSubject,
            ..Default::default()
        })
        .await
        .unwrap();
    let request = json!({"subjects_filter": filter, "offset": i64::MAX / 2});
    let info: serde_json::Value = admin
        .request("STREAM.INFO.KV_doc_shelf", &request)
        .await
        .unwrap();
    assert_eq!(info["total"], reader.cached_info().num_pending);
    assert_eq!(info["total"], 2);
    assert!(info["state"]["subjects"].is_null());
}

#[tokio::test]
async fn held_keys_skip_bad_bodies_and_recover_a_purge_without_a_marker() {
    let f = Nats::start().await;
    let hub = f.connect("shelf").await;
    let keys = hub.doc_hold_keys("doc.shelf.names.").await.unwrap();
    let stream = f.hub.admin().get_stream("KV_doc_shelf").await.unwrap();
    let bad = "$KV.doc_shelf.names.bad";
    f.inject(bad, b"bad".to_vec()).await;
    hub.doc_create("doc.shelf.names.a", json!(1)).await.unwrap();
    assert!(keys.newest().await.unwrap().contains("doc.shelf.names.bad"));
    f.inject(bad, b"still bad".to_vec()).await;
    assert_eq!(keys.newest().await.unwrap().len(), 2);
    let readers: Vec<_> = stream.consumers().try_collect().await.unwrap();
    assert!(readers.iter().all(|r| r.config.headers_only));
    stream
        .purge()
        .filter("$KV.doc_shelf.names.a")
        .await
        .unwrap();
    hub.doc_create("doc.shelf.names.b", json!(1)).await.unwrap();
    assert_eq!(
        keys.newest().await.unwrap().iter().collect::<Vec<_>>(),
        ["doc.shelf.names.b", "doc.shelf.names.bad"]
    );
}

#[tokio::test]
async fn held_keys_miss_no_lost_deletion() {
    let f = Nats::start().await;
    let direct = f.connect("shelf").await;
    let (url, lost) = lossy(f.hub.url(), "KV-Operation: PURGE", None).await;
    let key = f.hub.credential("shelf");
    let hub = NatsHub::connect_with(&url, key, Arc::new(f.clock.clone()))
        .await
        .unwrap();
    let keys = hub.doc_hold_keys("doc.shelf.lost.").await.unwrap();
    let name = "doc.shelf.lost.a";
    let first = direct.doc_create(name, json!(1)).await.unwrap();
    direct
        .doc_create("doc.shelf.lost.b", json!(1))
        .await
        .unwrap();
    assert!(keys.newest().await.unwrap().contains(name));
    direct.doc_delete(name, first).await.unwrap();
    assert!(!keys.newest().await.unwrap().contains(name));
    assert!(lost.load(Ordering::SeqCst));
}

/// A held set whose read lost the last delivery, a deletion's marker, does not end there.
#[tokio::test]
async fn a_held_set_misses_no_lost_deletion() {
    let f = Nats::start().await;
    let direct = f.connect("shelf").await;
    let (removed, still, changed) = ("doc.shelf.lost.a", "doc.shelf.lost.b", "doc.shelf.lost.c");
    direct.doc_create(still, json!(1)).await.unwrap();
    let old = direct.doc_create(changed, json!(1)).await.unwrap();
    let first = direct.doc_create(removed, json!(1)).await.unwrap();
    let mark = "KV-Operation: PURGE";
    let (url, lost) = lossy(f.hub.url(), mark, None).await;
    let clock: Arc<dyn Clock> = Arc::new(f.clock.clone());
    let key = f.hub.credential("shelf");
    let hub = NatsHub::connect_with(&url, key, clock).await.unwrap();
    let held = hub.doc_hold("doc.shelf.lost.").await.unwrap();
    let was = held.newest().await.unwrap();
    direct.doc_update(changed, json!(2), old).await.unwrap();
    direct.doc_delete(removed, first).await.unwrap();
    let docs = held.newest().await.unwrap();
    assert!(lost.load(Ordering::SeqCst));
    assert_eq!(docs.keys().collect::<Vec<_>>(), [still, changed]);
    assert_eq!(docs[changed].value, json!(2));
    assert!(Arc::ptr_eq(&was[still], &docs[still]));
}

/// A held set keeps untouched documents when the last revision rolls off.
#[tokio::test]
async fn a_held_set_goes_on_after_its_last_revision_rolled_off() {
    let f = Nats::start().await;
    let hub = f.connect("shelf").await;
    let value = json!("last retained value");
    let (url, lost) = lossy(f.hub.url(), &value.to_string(), None).await;
    let key = f.hub.credential("shelf");
    let reader = NatsHub::connect_with(&url, key, Arc::new(f.clock.clone()))
        .await
        .unwrap();
    let held = reader.doc_hold("doc.shelf.roll.").await.unwrap();
    let (still, busy) = ("doc.shelf.roll.a", "doc.shelf.roll.b");
    hub.doc_create(still, json!(0)).await.unwrap();
    let first = hub.doc_create(busy, json!(0)).await.unwrap();
    let was = held.newest().await.unwrap();
    let mut last = first;
    for n in 1..=7 {
        last = hub.doc_update(busy, json!(n), last).await.unwrap();
    }
    hub.doc_update(busy, value.clone(), last).await.unwrap();
    assert_eq!(hub.doc_get_at(busy, first).await.unwrap(), None);
    let is = held.newest().await.unwrap();
    assert!(lost.load(Ordering::SeqCst));
    assert_eq!((is.len(), &is[busy].value), (2, &value));
    assert!(Arc::ptr_eq(&was[still], &is[still]));
}

/// Removing the last revision by hand can expose an older value.
#[tokio::test]
async fn a_held_set_reloads_after_its_last_revision_is_removed() {
    let f = Nats::start().await;
    // The normal KV stream forbids message deletion. Allow it for this fixture.
    let admin = f.hub.admin();
    let bucket = "KV_doc_shelf";
    let original = admin.get_stream(bucket).await.unwrap();
    let mut config = original.cached_info().config.clone();
    config.deny_delete = false;
    admin.delete_stream(bucket).await.unwrap();
    let stream = admin.create_stream(config).await.unwrap();

    let hub = f.connect("shelf").await;
    let value = json!("last unrelated value");
    let (url, lost) = lossy(f.hub.url(), &value.to_string(), None).await;
    let key = f.hub.credential("shelf");
    let reader = NatsHub::connect_with(&url, key, Arc::new(f.clock.clone()))
        .await
        .unwrap();
    let held = reader.doc_hold("doc.shelf.removed.").await.unwrap();
    let (still, other, removed) = (
        "doc.shelf.removed.a",
        "doc.shelf.removed.b",
        "doc.shelf.removed.c",
    );
    hub.doc_create(still, json!(0)).await.unwrap();
    let other_rev = hub.doc_create(other, json!(0)).await.unwrap();
    let first = hub.doc_create(removed, json!(0)).await.unwrap();
    let last = hub.doc_update(removed, json!(1), first).await.unwrap();
    let was = held.newest().await.unwrap();

    assert!(stream.delete_message(last.0).await.unwrap());
    let other_rev = hub.doc_update(other, json!(2), other_rev).await.unwrap();
    hub.doc_update(other, value.clone(), other_rev)
        .await
        .unwrap();

    let is = held.newest().await.unwrap();
    assert!(lost.load(Ordering::SeqCst));
    assert_eq!(is[removed].value, json!(0));
    assert_eq!(is[other].value, value);
    assert!(!Arc::ptr_eq(&was[still], &is[still]));
}

async fn restore_after<T>(
    f: &Nats,
    stream: &str,
    change: impl std::future::Future<Output = T>,
) -> T {
    let client = f.hub.admin_client();
    let ask = async |call: &str, body: serde_json::Value| {
        let subject = format!("$JS.API.STREAM.{call}.{stream}");
        let answer = client.request(subject, body.to_string().into()).await;
        let answer: serde_json::Value = serde_json::from_slice(&answer.unwrap().payload).unwrap();
        assert!(answer.get("error").is_none(), "{answer}");
        answer
    };
    let inbox = client.new_inbox();
    let mut chunks = client.subscribe(inbox.clone()).await.unwrap();
    let snapshot = json!({ "deliver_subject": inbox, "no_consumers": true });
    let snapshot = ask("SNAPSHOT", snapshot).await;
    let mut saved = Vec::new();
    loop {
        let chunk = chunks.next().await.unwrap();
        if chunk.payload.is_empty() {
            break;
        }
        if let Some(reply) = chunk.reply {
            client.publish(reply, "".into()).await.unwrap();
        }
        saved.push(chunk.payload);
    }

    let result = change.await;
    f.hub.admin().delete_stream(stream).await.unwrap();
    let parts = json!({ "config": snapshot["config"], "state": snapshot["state"] });
    let to = ask("RESTORE", parts).await["deliver_subject"].clone();
    for chunk in saved.into_iter().chain([Default::default()]) {
        let to = to.as_str().unwrap().to_owned();
        client.request(to, chunk).await.unwrap();
    }
    result
}

#[tokio::test]
async fn a_running_server_restoring_a_snapshot_invalidates_both_indexes() {
    check_reused_place(Restore::Snapshot).await;
}

/// A held set that had read past the snapshot from which its bucket was put back has what
/// was written since, and nothing that the bucket lost. The hub gives such a bucket a new
/// creation time, on which the set relies.
#[tokio::test]
async fn a_held_set_reads_a_restored_bucket_anew() {
    let f = Nats::start().await;
    let hub = f.connect("shelf").await;
    let held = hub.doc_hold("doc.shelf.back.").await.unwrap();
    let keys = hub.doc_hold_keys("doc.shelf.back.").await.unwrap();
    hub.doc_create("doc.shelf.back.a", json!(1)).await.unwrap();
    let made = hub.stream_state("doc.shelf.>").await.unwrap().created;

    let old = restore_after(&f, "KV_doc_shelf", async {
        let old = hub.doc_create("doc.shelf.back.old", json!(2)).await;
        assert_eq!(held.newest().await.unwrap().len(), 2);
        assert_eq!(keys.newest().await.unwrap().len(), 2);
        old
    })
    .await;
    let state = hub.stream_state("doc.shelf.>").await.unwrap();
    assert_eq!(state.last, 1, "put back");
    assert_ne!(state.created, made);

    let new = hub.doc_create("doc.shelf.back.new", json!(2)).await;
    assert_eq!(new.unwrap(), old.unwrap());
    hub.doc_create("doc.shelf.back.other", json!(3))
        .await
        .unwrap();
    let docs = held.newest().await.unwrap();
    let want = ["a", "new", "other"].map(|k| format!("doc.shelf.back.{k}"));
    assert_eq!(
        keys.newest()
            .await
            .unwrap()
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        want
    );
    assert_eq!(docs.keys().cloned().collect::<Vec<_>>(), want);
}

fn copy_all(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_all(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

async fn save_store(f: &mut Nats) -> OwnedDir {
    let kept = OwnedDir::new("kit-store").unwrap();
    f.hub
        .while_stopped(|store| copy_all(store, kept.path()))
        .await;
    kept
}

async fn restore(f: &mut Nats, kept: &OwnedDir) {
    f.hub
        .while_stopped(|store| {
            std::fs::remove_dir_all(store).unwrap();
            copy_all(kept.path(), store);
        })
        .await;
}

#[tokio::test]
async fn an_unconfirmed_purge_cannot_delete_a_restored_revision() {
    purge_across_restore(r#""stream":"KV_doc_watch""#, true).await;
}

#[tokio::test]
async fn a_lost_lookup_cannot_authorize_a_purge_of_a_restored_revision() {
    purge_across_restore("Nats-Subject: $KV.doc_watch.purge", false).await;
}

async fn purge_across_restore(mark: &str, committed: bool) {
    let mut f = Nats::start().await;
    let direct = f.connect("watch").await;
    let name = "doc.watch.purge";
    let base = direct.doc_create(name, json!(0)).await.unwrap();
    let kept = save_store(&mut f).await;
    assert_eq!(direct.doc_get(name).await.unwrap().unwrap().revision, base);
    let old = direct.doc_update(name, json!(1), base).await.unwrap();
    let (hub, purge) = until_lost_reply(&f, "watch", mark, |hub| async move {
        hub.doc_delete(name, old).await
    })
    .await;
    assert_eq!(direct.doc_get(name).await.unwrap().is_none(), committed);
    restore(&mut f, &kept).await;
    assert_eq!(direct.doc_get(name).await.unwrap().unwrap().revision, base);
    let replacement = direct.doc_update(name, json!(2), base).await.unwrap();
    assert_eq!(replacement, old);
    // A read proves that the writer has reconnected before it resumes.
    assert_eq!(hub.doc_get(name).await.unwrap().unwrap().value, json!(2));
    assert!(matches!(purge.await, Err(HubError::Invalid(_))));
    assert_eq!(direct.doc_get(name).await.unwrap().unwrap().value, json!(2));
    assert_eq!(
        direct.doc_get_at(name, base).await.unwrap().unwrap().value,
        json!(0)
    );
}

#[tokio::test]
async fn a_watch_ends_when_restored_files_reuse_its_last_revision() {
    let mut f = Nats::start().await;
    let hub = f.connect("watch").await;
    let name = "doc.watch.back";
    let base = hub.doc_create(name, json!(0)).await.unwrap();
    let kept = save_store(&mut f).await;
    assert_eq!(hub.doc_get(name).await.unwrap().unwrap().revision, base);
    let old = hub.doc_update(name, json!(1), base).await.unwrap();
    let mut watch = hub.doc_watch(name).await.unwrap();
    assert_eq!(watch.next().await.unwrap().unwrap().revision, old);

    restore(&mut f, &kept).await;
    assert_eq!(hub.doc_get(name).await.unwrap().unwrap().revision, base);
    let new = hub.doc_update(name, json!(2), base).await.unwrap();
    assert_eq!(new, old);
    // Give even a reader that skipped the replacement something to return.
    hub.doc_update(name, json!(3), new).await.unwrap();
    let next = watch.next().await;
    assert!(matches!(&next, Some(Err(HubError::Invalid(_)))), "{next:?}");
    assert!(watch.next().await.is_none());
}

#[tokio::test]
async fn a_fetch_finds_a_new_id_at_a_place_reused_after_restore() {
    check_reused_place(Restore::Files).await;
}

enum Restore {
    Snapshot,
    Files,
}

async fn check_reused_place(method: Restore) {
    let mut f = Nats::start().await;
    let hub = f
        .hub
        .connect("fetch", Arc::new(f.clock.clone()))
        .await
        .unwrap();
    let send = async |id: &str| {
        hub.publish(Draft::new("evt.fetch.x", json!({})).id(id))
            .await
            .unwrap()
            .place
    };
    send("base").await;
    let key = f.hub.credential("fetch").clone();
    let index = async {
        let old = send("old").await;
        assert_eq!(hub.fetch("old").await.unwrap().unwrap().place, old);
        (old, hub.checkpoint_ids(&key).await.unwrap())
    };
    let (old, saved) = match method {
        Restore::Snapshot => restore_after(&f, "EVT", index).await,
        Restore::Files => {
            let kept = save_store(&mut f).await;
            let indexed = index.await;
            restore(&mut f, &kept).await;
            indexed
        }
    };
    let new = send("new").await;
    assert_eq!(new, old);
    let message = hub.read_at(&new).await.unwrap().unwrap();
    assert_eq!(message.env.id, "new");
    let resumed = f
        .hub
        .connect("fetch", Arc::new(f.clock.clone()))
        .await
        .unwrap()
        .with_id_checkpoint(&saved);
    for reader in [&hub, &resumed] {
        assert_eq!(reader.fetch("new").await.unwrap().as_ref(), Some(&message));
        assert_eq!(reader.fetch("old").await.unwrap(), None);
    }
}

/// So too where the files of an older store were put back. The bucket then has its creation
/// time, the last message that the set was given and as many keys as the set knows: only the
/// connection, which was made again, shows that one key came back and another is gone.
#[tokio::test]
async fn a_held_set_reads_a_bucket_whose_files_were_put_back_anew() {
    let mut f = Nats::start().await;
    let hub = f.connect("shelf").await;
    let held = hub.doc_hold("doc.shelf.back.").await.unwrap();
    let keys = hub.doc_hold_keys("doc.shelf.back.").await.unwrap();
    for key in ["a", "b"] {
        let name = format!("doc.shelf.back.{key}");
        hub.doc_create(&name, json!(1)).await.unwrap();
    }
    let z = "doc.shelf.back.z";
    let was_z = hub.doc_create(z, json!(1)).await.unwrap();
    let was = hub.stream_state("doc.shelf.>").await.unwrap();
    let purge = async |f: &Nats, key: &str| {
        let bucket = f.hub.admin().get_stream("KV_doc_shelf").await.unwrap();
        let filter = format!("$KV.doc_shelf.back.{key}");
        bucket.purge().filter(filter).await.unwrap();
    };
    let names = async || {
        let docs = held.newest().await.unwrap();
        let of = |name: &String| name.strip_prefix("doc.shelf.back.").unwrap().to_owned();
        assert!(keys.newest().await.unwrap().iter().eq(docs.keys()));
        docs.keys().map(of).collect::<Vec<_>>()
    };

    let kept = save_store(&mut f).await;
    purge(&f, "a").await;
    assert_eq!(names().await, ["b", "z"]);
    restore(&mut f, &kept).await;
    let is = hub.stream_state("doc.shelf.>").await.unwrap();
    assert_eq!((is.created, is.last), (was.created, was.last));
    purge(&f, "b").await;
    hub.doc_update(z, json!(2), was_z).await.unwrap();
    assert_eq!(names().await, ["a", "z"]);
}

/// The hub's own text of the time, to the nanosecond, and never what a kept handle of
/// the bucket says: a bucket that is gone is an error at once.
#[tokio::test]
async fn a_stream_state_is_the_hubs_at_each_call() {
    let f = Nats::start().await;
    let hub = f.connect("streams").await;
    let name = "doc.streams.a";
    hub.doc_create(name, json!(1)).await.unwrap();
    for (of, stream) in [("evt.>", "EVT"), (name, "KV_doc_streams")] {
        let subject = format!("STREAM.INFO.{stream}");
        let info: serde_json::Value = f.hub.admin().request(subject, &()).await.unwrap();
        let created = info["created"].as_str().unwrap();
        let state = hub.stream_state(of).await.unwrap();
        assert_eq!(state.created, created.parse::<hgl_ai_kit::Time>().unwrap());
        assert_eq!(state.last, info["state"]["last_seq"]);
    }
    f.hub.admin().delete_stream("KV_doc_streams").await.unwrap();
    let gone = hub.stream_state(name).await;
    assert!(matches!(gone, Err(HubError::Invalid(_))), "{gone:?}");
}

/// hgl-ai#7651: an append from before the stream was made again, at a sequence that the new
/// stream has come to with the same last event as the old one had before the fence. The id
/// of the append is in the new stream and no longer in the hub's index of repeats: `inject`
/// stores it with no id header, as it is once the duplicate window is over. The sequence
/// alone, or with the id of that last event, admits a second copy. The fence refuses it.
#[tokio::test]
async fn a_fence_refuses_a_late_append_to_a_stream_made_again() {
    let f = Nats::start().await;
    let hub = f.connect("streams").await;
    let said = |id: &str| Draft::new("evt.streams.said", json!({})).id(id);
    hub.publish(said("tail-1")).await.unwrap();
    let marker = Draft::new("evt.streams.fence", json!({}));
    let fence = hub.events_fence(marker).await.unwrap();

    f.remake("EVT").await;
    let (env, body) = said("sent-1").stamp("streams", &f.clock);
    let place = Place::new("", 0);
    let copy = Message { env, body, place }.encode();
    f.inject("evt.streams.said", copy).await;
    let tail = hub.publish(said("tail-1")).await.unwrap().place;
    assert_eq!(tail.seq, fence.seq);

    let late = hub.publish(said("sent-1").expected_events_fence(&fence));
    let refused = HubError::Conflict {
        key: "evt.streams.said".into(),
        expected: fence.seq,
    };
    assert_eq!(late.await.unwrap_err(), refused);
    assert_eq!(hub.events_tail().await.unwrap(), tail);

    let unfenced = said("sent-1").expected_events_tail(fence.seq);
    let copy = hub.publish(unfenced).await.unwrap();
    assert_eq!((copy.duplicate, copy.place.seq), (false, fence.seq + 1));
}

/// A hub that has stopped gives no state, and no earlier one.
#[tokio::test]
async fn a_stream_state_needs_the_hub() {
    let f = Nats::start().await;
    let hub = f.connect("streams").await;
    hub.stream_state("evt.>").await.unwrap();
    drop(f);
    let away = hub.stream_state("evt.>").await;
    assert!(
        matches!(away, Err(HubError::Unreachable { .. })),
        "{away:?}"
    );
}

// The old bridge interpolated the raw control name in both subjects.
// Changing a durable's filters carries over its pending notes and cursor.
async fn incompatible_control_inbox(name: &str, pending: bool) {
    let f = Nats::start().await;
    let reader = f.connect("seat-host").await;
    let sender = f.connect("noter").await;
    let seat = Seat::Control { name: name.into() };
    let durable = format!("control-{name}");
    let filters = [format!("note.{name}"), format!("note.control.{name}")];
    let mut old = reader.consume(&durable, &filters).await.unwrap();
    let note = || Draft::new("note.note", json!({}));
    let sent = if pending {
        // The raw spelling a_5fb is the encoded key of a different seat, a_b.
        let other = Seat::from_key("control.a_5fb").unwrap();
        assert_ne!(seat, other);
        sender.send_note_to(&other, note()).await.unwrap()
    } else {
        // The cursor passes an encoded note that the old filters missed.
        let missed = sender.send_note_to(&seat, note()).await.unwrap();
        let legacy = sender.send_note(name, note()).await.unwrap();
        assert!(missed.place.seq < legacy.place.seq);
        legacy
    };
    let got = old.next().await.unwrap().unwrap();
    assert_eq!(got.place(), &sent.place);
    if pending {
        got.nak(std::time::Duration::ZERO).await.unwrap();
    } else {
        got.ack().await.unwrap();
    }
    drop(old);
    let stream = f.hub.admin().get_stream("NOTE").await.unwrap();
    let consumer = format!("seat-host~{durable}");
    let before = stream.consumer_info(&consumer).await.unwrap();
    assert_eq!(before.num_ack_pending, usize::from(pending));
    assert_eq!(before.delivered.stream_sequence, sent.place.seq);
    let result = reader.note_inbox(&durable, &seat).await.map(drop);
    assert!(matches!(result, Err(HubError::Invalid(_))), "{result:?}");
    let after = stream.consumer_info(&consumer).await.unwrap();
    assert_eq!(after.config, before.config);
    assert_eq!(after.delivered, before.delivered);
    assert_eq!(after.ack_floor, before.ack_floor);
    assert_eq!(after.num_ack_pending, before.num_ack_pending);
}

#[tokio::test]
async fn inbox_refuses_a_foreign_pending_control_note() {
    incompatible_control_inbox("a_5fb", true).await;
}

#[tokio::test]
async fn inbox_refuses_a_control_cursor_past_an_unread_note() {
    incompatible_control_inbox("c_d", false).await;
}

#[tokio::test]
async fn inbox_stops_on_a_foreign_redelivery_inherited_through_a_serial_reader() {
    let f = Nats::start().await;
    let sender = f.connect("noter").await;
    let other = Seat::from_key("control.a_5fb").unwrap();
    let seat = Seat::from_key("control.a_5f5fb").unwrap();
    let durable = "control-a_5fb";
    let note = || Draft::new("note.note", json!({}));
    let foreign = sender.send_note_to(&other, note()).await.unwrap();
    {
        let reader = f.connect("seat-host").await;
        let raw = ["note.a_5fb".into(), "note.control.a_5fb".into()];
        let mut old = reader.consume(durable, &raw).await.unwrap();
        let got = old.next().await.unwrap().unwrap();
        assert_eq!(got.place(), &foreign.place);
        got.nak(std::time::Duration::ZERO).await.unwrap();
    }
    // A serial reader updates the subjects without pulling the pending note.
    {
        let reader = f.connect("seat-host").await;
        drop(
            reader
                .consume(durable, &seat.note_filters().unwrap())
                .await
                .unwrap(),
        );
    }
    sender.send_note_to(&seat, note()).await.unwrap();
    let reader = f.connect("seat-host").await;
    let mut inbox = reader.note_inbox(durable, &seat).await.unwrap();
    assert_eq!(inbox.opened_pending, 1);
    let result = inbox.deliveries.next().await.unwrap();
    assert!(matches!(result, Err(HubError::Invalid(_))), "{result:?}");
    assert!(inbox.deliveries.next().await.is_none());
    let stream = f.hub.admin().get_stream("NOTE").await.unwrap();
    let info = stream
        .consumer_info("seat-host~control-a_5fb")
        .await
        .unwrap();
    assert_eq!(info.delivered.consumer_sequence, 2);
    assert_eq!((info.num_ack_pending, info.num_pending), (1, 1));
    assert!(info.ack_floor.stream_sequence < foreign.place.seq);
}

#[tokio::test]
async fn inbox_stops_on_a_foreign_subject_after_replacement_between_pulls() {
    let f = Nats::start().await;
    let reader = f.connect("seat-host").await;
    let sender = f.connect("noter").await;
    let seat = Seat::from_key("worker.impl.x.1").unwrap();
    let other = Seat::from_key("worker.impl.x.2").unwrap();
    let mut notes = reader.note_inbox("work", &seat).await.unwrap().deliveries;
    let note = || Draft::new("note.note", json!({}));
    sender.send_note_to(&seat, note()).await.unwrap();
    notes.next().await.unwrap().unwrap().ack().await.unwrap();

    // The next pull succeeds by name without going through Reader::reopen.
    let stream = f.hub.admin().get_stream("NOTE").await.unwrap();
    let name = "seat-host~work";
    stream.delete_consumer(name).await.unwrap();
    drop(reader.note_inbox("work", &other).await.unwrap());
    let foreign = sender.send_note_to(&other, note()).await.unwrap();
    let result = notes.next().await.unwrap();
    assert!(matches!(result, Err(HubError::Invalid(_))), "{result:?}");
    assert!(notes.next().await.is_none());
    let info = stream.consumer_info(name).await.unwrap();
    assert_eq!(info.delivered.stream_sequence, foreign.place.seq);
    assert_eq!(info.delivered.consumer_sequence, 1);
    assert_eq!(info.num_ack_pending, 1);
    assert!(info.ack_floor.stream_sequence < foreign.place.seq);
}

#[tokio::test]
async fn inbox_accepts_the_same_control_subjects_in_reverse_order() {
    let f = Nats::start().await;
    let reader = f.connect("seat-host").await;
    let seat = Seat::from_key("control.desk").unwrap();
    let mut filters = seat.note_filters().unwrap();
    filters.reverse();
    let mut old = reader.consume("control-desk", &filters).await.unwrap();
    let sent = f
        .connect("noter")
        .await
        .send_note("desk", Draft::new("note.note", json!({})))
        .await
        .unwrap();
    let held = old.next().await.unwrap().unwrap();
    drop(old);
    // Both the cap upgrade and a subsequent strict-create conflict
    // preserve the existing order and pending delivery.
    drop(reader.note_inbox("control-desk", &seat).await.unwrap());
    let mut inbox = reader.note_inbox("control-desk", &seat).await.unwrap();
    let stream = f.hub.admin().get_stream("NOTE").await.unwrap();
    let info = stream
        .consumer_info("seat-host~control-desk")
        .await
        .unwrap();
    assert_eq!(info.config.filter_subjects, filters);
    assert_eq!(info.config.max_ack_pending, -1);
    assert_eq!(inbox.opened_pending, 1);
    held.nak(std::time::Duration::ZERO).await.unwrap();
    let replay = inbox.deliveries.next().await.unwrap().unwrap();
    assert_eq!((replay.place(), replay.delivered), (&sent.place, 2));
    replay.ack().await.unwrap();
}

#[tokio::test]
async fn only_the_seat_inbox_can_read_ahead_and_its_floor_stops_at_a_gap() {
    let f = Nats::start().await;
    let hub = f.connect("seat-host").await;
    let sender = f.connect("noter").await;
    let seat = Seat::from_key("control.desk_5fa").unwrap();
    let filters = seat.note_filters().unwrap();
    let mut general = filters.clone();
    general.push("evt.docs.>".into());
    let _serial = hub.consume("service", &general).await.unwrap();
    let _events = hub.consume("desk", &["evt.docs.>".into()]).await.unwrap();
    let mut notes = hub.note_inbox("desk", &seat).await.unwrap().deliveries;
    let admin = f.hub.admin();
    let stream = admin.get_stream("NOTE").await.unwrap();
    let events = admin.get_stream("EVT").await.unwrap();
    for (s, name) in [
        (&stream, "seat-host~service"),
        (&events, "seat-host~service"),
        (&events, "seat-host~desk"),
    ] {
        assert_eq!(
            s.consumer_info(name).await.unwrap().config.max_ack_pending,
            1
        );
    }
    let name = "seat-host~desk";
    let info = stream.consumer_info(name).await.unwrap();
    assert_eq!(info.config.max_ack_pending, -1);
    assert_eq!(info.config.filter_subjects, filters);
    let first = sender
        .send_note("desk_a", Draft::new("note.note", json!({})))
        .await
        .unwrap();
    let answer = sender
        .send_note_to(&seat, Draft::new("note.test", json!({})))
        .await
        .unwrap();
    let held = notes.next().await.unwrap().unwrap();
    assert_eq!(held.place(), &first.place);
    let held = held.into_acker();
    held.in_progress().await.unwrap();
    let info = stream.consumer_info(name).await.unwrap();
    assert_eq!((info.num_ack_pending, info.num_pending), (1, 1));
    let got = notes.next().await.unwrap().unwrap();
    assert_eq!(got.place(), &answer.place);
    got.ack().await.unwrap();
    let info = stream.consumer_info(name).await.unwrap();
    assert_eq!((info.num_ack_pending, info.num_pending), (1, 0));
    assert!(info.ack_floor.stream_sequence < first.place.seq);
    assert!(
        !hub.settled("seat-host", "desk", &answer.place)
            .await
            .unwrap()
    );
    held.term().await.unwrap();
    assert!(
        hub.settled("seat-host", "desk", &answer.place)
            .await
            .unwrap()
    );
}

/// What the hub in memory's own tests hold of it, on NATS: a delivery dropped unsettled
/// comes again; an ask again after the reply finds the reply; a settled delivery is
/// settled for its consumer only.
#[tokio::test]
async fn deliveries_and_replies_as_the_hub_in_memory_has_them() {
    let f = Nats::start().await;
    let hub = f.connect("again").await;
    let p = hub
        .publish(Draft::new("evt.again.y", json!(1)))
        .await
        .unwrap();
    let mut d = hub.consume("drop", &["evt.again.y".into()]).await.unwrap();
    drop(d.next().await.unwrap().unwrap());
    let again = d.next().await.unwrap().unwrap();
    assert_eq!((again.place(), again.delivered), (&p.place, 2));
    assert!(!hub.settled("again", "drop", &p.place).await.unwrap());
    again.ack().await.unwrap();
    assert!(hub.settled("again", "drop", &p.place).await.unwrap());
    assert!(!hub.settled("again", "other", &p.place).await.unwrap());
    assert!(!hub.settled("stamp", "drop", &p.place).await.unwrap());

    let asker = f.connect("asker").await;
    let unit = f.connect("answerer").await;
    let until = f.clock().now() + chrono::Duration::seconds(30);
    let ask = || Draft::new("req.answerer.add", json!({ "a": 1 })).id("r-1");
    let mut taken = unit.requests("answerer").await.unwrap();
    let serve = async {
        let got = taken.next().await.unwrap().unwrap();
        let m = got.message.as_ref().unwrap().clone();
        let reply = m.env.reply.clone().unwrap();
        assert!(reply.len() <= 256 && reply.starts_with("_reply.answerer."));
        // Not on another reply subject: the hub holds the unit to its own.
        let mut elsewhere = m.clone();
        elsewhere.env.reply = Some(reply.replace("_reply.answerer.", "_reply.late."));
        let body = json!({ "id": "r-1", "state": "done" });
        assert!(unit.answer(&elsewhere, body.clone()).await.is_err());
        // Nor on the reply subject of another request to it (r18 P2-3).
        let key = f.hub.credential("asker").public_key();
        let mut swapped = m.clone();
        swapped.env.reply = Some(reply_subject("answerer", &key, "req.answerer.add", "r-2"));
        let refused = unit.answer(&swapped, body.clone()).await;
        assert!(matches!(refused, Err(HubError::Invalid(_))), "{refused:?}");
        unit.answer(&m, body).await.unwrap();
        got.ack().await.unwrap();
    };
    let (first, ()) = tokio::join!(asker.request(ask(), until), serve);
    assert!(matches!(first, Ok(Answer::Reply(_))));
    // Answered and taken: asked again under its id, the reply is there.
    let again = asker.request(ask(), until).await.unwrap();
    assert!(matches!(again, Answer::Reply(r) if r.body["state"] == "done"));
    // Asked again under its id with another body, it is not that reply (r18 P1-2).
    let changed = Draft::new("req.answerer.add", json!({ "a": 2 })).id("r-1");
    let changed = asker.request(changed, until).await;
    assert!(matches!(changed, Err(HubError::Invalid(_))), "{changed:?}");
}

/// The hub identity of a unit of the tree, on `host-a` where each host has one.
fn identity(u: &UnitRights) -> Option<String> {
    let id = u.identity.clone()?;
    Some(if u.per_host {
        format!("{id}.host-a")
    } else {
        id
    })
}

/// The tree's own layout on a real server: each unit publishes and writes its own names,
/// and the hub refuses what the layout does not grant.
#[tokio::test]
async fn a_publish_that_the_layout_does_not_grant_is_refused() {
    let layout = Layout::read(&data::contracts()).expect("the tree's layout");
    let mut ids: Vec<String> = layout.units.iter().filter_map(identity).collect();
    ids.push(layout.operator.clone());
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let hub = LaidOut::start(&layout, &ids).await;
    let clock = ScriptedClock::at_epoch();
    let connect = async |id: &str| {
        let c: Arc<dyn Clock> = Arc::new(clock.clone());
        hub.connect(id, c).await.unwrap()
    };
    let rules = connect("rules").await;
    rules
        .publish(Draft::new("evt.rules.changed", json!({})))
        .await
        .unwrap();
    rules.doc_create("doc.rules.k", json!(1)).await.unwrap();
    fn denied<T>(r: Result<T, HubError>) -> bool {
        matches!(r, Err(HubError::Denied { .. }))
    }
    assert!(denied(
        rules
            .publish(Draft::new("evt.lander.landed", json!({})))
            .await
    ));
    assert!(denied(rules.doc_create("doc.lander.k", json!(1)).await));
    assert!(denied(
        rules
            .send_note("w1", Draft::new("note.assign", json!({})))
            .await
    ));
    let until = clock.now();
    let land = Draft::new("req.lander.land", json!({}));
    assert!(denied(rules.request(land.clone(), until).await));
    assert!(denied(rules.requests("lander").await.map(drop)));
    // Those the rows name may: a note from the tester, a landing asked by the coordinator.
    let of = |u: &&UnitRights| u.unit == "tester";
    let tester = layout.units.iter().find(of).and_then(identity).unwrap();
    let tester = connect(&tester).await;
    let note = Draft::new("note.test", json!({}));
    tester.send_note("w1", note).await.unwrap();
    let coordinator = connect("coordinator").await;
    let asked = coordinator.request(land, until).await.unwrap();
    assert!(matches!(asked, Answer::NoAnswer { .. }));
    // The operator asks any unit's health, and the unit alone takes it.
    let lander = connect("lander").await;
    let mut taken = lander.requests("lander").await.unwrap();
    let health = Draft::new("req.lander.health", json!({}));
    let operator = connect("operator").await;
    assert!(matches!(
        operator.request(health, until).await,
        Ok(Answer::NoAnswer { .. })
    ));
    let first = taken.next().await.unwrap().unwrap();
    assert_eq!(first.subject, "req.lander.land");
    first.ack().await.unwrap();
    let second = taken.next().await.unwrap().unwrap();
    assert_eq!(second.subject, "req.lander.health");
}

fn unit_toml(name: &str, consumes: &[&str]) -> (String, String) {
    let text = format!("name = \"{name}\"\nconsumes = {}\n", json!(consumes));
    (format!("units/{name}/unit.toml"), text)
}

/// A hub whose layout has each `unit.toml`, with an event, a note and documents on it.
/// `reader` consumes some of them, `noted` the notes, and `sender` writes notes and
/// consumes nothing. `receiver` has no `unit.toml` and a row for the events by sequence.
struct Read {
    hub: LaidOut,
    clock: ScriptedClock,
    /// `evt.feed.say`, `evt.feed.other`, `evt.feed.up` and a note, each under its last
    /// token as its id.
    say: Place,
    other: Place,
    note: Place,
}

impl Read {
    async fn start() -> Self {
        let row = |target: &str, access: &str| {
            format!("[[access]]\naccess = \"{access}\"\ntarget = {{ {target} }}\n")
        };
        let writes = row("kind = \"subjects\", subject = \"note.>\"", "w");
        let events = row("kind = \"by-sequence\", stream = \"EVT\"", "r");
        let layout = layout(&[
            unit("feed", ""),
            unit("keeper", ""),
            unit("whole", ""),
            unit("reader", ""),
            unit(
                "probe",
                &row(r#"kind = "canary", bucket = "doc_keeper""#, "r"),
            ),
            unit("noted", ""),
            unit("sender", &writes),
            unit("receiver", &events),
        ])
        .with_units(&[
            unit_toml("feed", &[]),
            unit_toml("keeper", &[]),
            unit_toml("whole", &[]),
            unit_toml(
                "reader",
                &[
                    "evt.feed.say.v1",
                    "up.v1",
                    "doc.keeper.shelf.v1",
                    "doc.whole.v1",
                ],
            ),
            unit_toml("probe", &[]),
            unit_toml("noted", &["note.assign.v1"]),
            unit_toml("sender", &[]),
        ])
        .expect("the units' reads");
        let ids = [
            "feed", "keeper", "whole", "reader", "probe", "noted", "sender", "receiver", "operator",
        ];
        let hub = LaidOut::start(&layout, &ids).await;
        let clock = ScriptedClock::at_epoch();
        let connect = async |id: &str| {
            let c: Arc<dyn Clock> = Arc::new(clock.clone());
            hub.connect(id, c).await.unwrap()
        };
        let feed = connect("feed").await;
        let mut places = Vec::new();
        for name in ["say", "other", "up"] {
            let event = Draft::new(format!("evt.feed.{name}"), json!({})).id(name);
            places.push(feed.publish(event).await.unwrap().place);
        }
        let keeper = connect("keeper").await;
        for name in ["shelf.a", "shelfy.a", "mine.b"] {
            let name = format!("doc.keeper.{name}");
            keeper.doc_create(&name, json!(name)).await.unwrap();
        }
        let whole = connect("whole").await;
        whole.doc_create("doc.whole.k", json!(1)).await.unwrap();
        let note = Draft::new("note.assign", json!({})).id("note");
        let note = connect("sender").await.send_note("w1", note).await.unwrap();
        Self {
            say: places[0].clone(),
            other: places[1].clone(),
            note: note.place,
            hub,
            clock,
        }
    }

    async fn connect(&self, id: &str) -> NatsHub {
        let clock: Arc<dyn Clock> = Arc::new(self.clock.clone());
        self.hub.connect(id, clock).await.unwrap()
    }
}

fn refused<T>(r: Result<T, HubError>) {
    match r {
        Err(HubError::Denied { .. }) => {}
        Err(e) => panic!("not a refusal: {e:?}"),
        Ok(_) => panic!("read"),
    }
}

async fn waiting_with_lost_reply(
    hub: &LaidOut,
    id: &str,
    mark: &str,
    seconds: u64,
) -> (NatsHub, Arc<AtomicBool>) {
    let dir = OwnedDir::new("kit-wait").unwrap();
    let seed = dir.path().join("seed");
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.create_new(true).write(true).open(&seed).unwrap();
    std::io::Write::write_all(&mut file, hub.credential(id).render().as_bytes()).unwrap();
    let (url, lost) = line(hub.url(), mark, None, Fault::LoseReply(Arc::default())).await;
    let client = NatsHub::connect_waiting(
        &url,
        &seed,
        Arc::new(ScriptedClock::at_epoch()),
        Duration::from_secs(seconds),
    )
    .await
    .unwrap();
    (client, lost)
}

#[tokio::test]
async fn a_fenced_append_recovers_its_receipt_after_a_lost_ack() {
    let f = Nats::start().await;
    let hub = f.connect("streams").await;
    let marker = Draft::new("evt.streams.fence", json!({}));
    let fence = hub.events_fence(marker).await.unwrap();
    let (sender, lost) = waiting_with_lost_reply(&f.hub, "streams", r#""stream":"EVT""#, 60).await;
    let event = Draft::new("evt.streams.said", json!({}))
        .id("fenced-1")
        .expected_events_fence(&fence);
    let receipt = sender.publish(event).await.unwrap();
    assert!(lost.load(Ordering::SeqCst));
    assert!(receipt.duplicate);
    assert_eq!(receipt.id, "fenced-1");
    assert_eq!(receipt.place.seq, fence.seq + 1);
    assert_eq!(hub.events_tail().await.unwrap(), receipt.place);
}

#[tokio::test]
async fn state_retries_a_lost_event_ack_with_the_same_id() {
    let f = Nats::start().await;
    let (state, lost) = waiting_with_lost_reply(&f.hub, "state", r#""stream":"EVT""#, 60).await;
    let event = Draft::new("evt.state.up", json!({})).id("state-up");
    let receipt = state.publish(event).await.unwrap();
    assert!(lost.load(Ordering::SeqCst));
    assert!(receipt.duplicate);
    assert_eq!(receipt.id, "state-up");
    assert_eq!(
        f.hub
            .admin()
            .get_stream("EVT")
            .await
            .unwrap()
            .cached_info()
            .state
            .messages,
        1
    );
}

#[tokio::test]
async fn a_custom_wait_returns_a_lost_revision_reply_to_the_caller() {
    let f = Read::start().await;
    let name = "doc.keeper.shelf.a";
    let first = f
        .connect("keeper")
        .await
        .doc_get(name)
        .await
        .unwrap()
        .unwrap();
    let check = async |id: &str, mark: &str| {
        let (hub, lost) = waiting_with_lost_reply(&f.hub, id, mark, 6).await;
        let got = hub.doc_get_at(name, first.revision).await;
        assert!(lost.load(Ordering::SeqCst), "{id}: {got:?}");
        assert!(
            matches!(got, Err(HubError::Unreachable { .. })),
            "{id}: {got:?}"
        );
        assert_eq!(
            hub.doc_get_at(name, first.revision).await.unwrap().as_ref(),
            Some(&first)
        );
    };
    tokio::join!(
        check("keeper", "Nats-Subject: $KV.doc_keeper.shelf.a"),
        check("probe", r#""subject":"$KV.doc_keeper.shelf.a""#),
        check("reader", r#""doc.keeper.shelf.a""#),
    );
}

/// The hub stored the write and its answer was lost. The repeat finds the document past the
/// revision, and that is no conflict with another writer (hgl-ai#8600).
#[tokio::test]
async fn a_write_whose_answer_was_lost_is_no_conflict() {
    let f = Nats::start().await;
    let docs = f.connect("docs").await;
    let (known, gone) = ("doc.docs.known", "doc.docs.gone");
    let at = docs.doc_create(known, json!(1)).await.unwrap();
    let old = docs.doc_create(gone, json!(1)).await.unwrap();
    docs.doc_delete(gone, old).await.unwrap();
    let writer = async || {
        let mark = r#""stream":"KV_doc_docs""#;
        let fault = Fault::LoseReply(Arc::default());
        let (url, lost) = line(f.hub.url(), mark, None, fault).await;
        let key = f.hub.credential("docs");
        let hub = NatsHub::connect_with(&url, key, Arc::new(f.clock.clone()));
        (hub.await.unwrap(), lost)
    };

    // The same value again, as a lease is renewed.
    let (hub, lost) = writer().await;
    let renewed = hub.doc_update(known, json!(1), at).await.unwrap();
    assert!(lost.load(Ordering::SeqCst) && renewed > at);
    let live = docs.doc_get(known).await.unwrap().unwrap();
    assert_eq!((live.revision, live.value), (renewed, json!(1)));

    for name in ["doc.docs.new", gone] {
        let (hub, lost) = writer().await;
        let made = hub.doc_create(name, json!(2)).await.unwrap();
        assert!(lost.load(Ordering::SeqCst), "{name}");
        let live = docs.doc_get(name).await.unwrap().unwrap();
        assert_eq!((live.revision, live.value), (made, json!(2)), "{name}");
    }

    let (hub, lost) = writer().await;
    hub.doc_delete(known, renewed).await.unwrap();
    assert!(lost.load(Ordering::SeqCst));
    assert_eq!(docs.doc_get(known).await.unwrap(), None);
}

/// A committed write whose reply was lost recovers its own revision even if
/// another writer immediately overwrites it with the identical value.
#[tokio::test]
async fn a_lost_write_followed_by_an_identical_update_returns_its_own_revision() {
    let f = Nats::start().await;
    let docs = f.connect("docs").await;
    let name = "doc.docs.known";
    let at = docs.doc_create(name, json!(1)).await.unwrap();
    let mark = r#""stream":"KV_doc_docs""#;
    let (_hub, write) = until_lost_reply(&f, "docs", mark, |hub| async move {
        hub.doc_update(name, json!(2), at).await
    })
    .await;
    let live = docs.doc_get(name).await.unwrap().unwrap();
    let next = docs
        .doc_update(name, json!(2), live.revision)
        .await
        .unwrap();
    assert!(next > live.revision);
    assert_eq!(write.await.unwrap(), live.revision);
    // A subsequent conditional update at `live.revision` still conflicts against `next`.
    let conflict = docs.doc_update(name, json!(3), live.revision).await;
    assert!(
        matches!(conflict, Err(HubError::Conflict { expected, .. }) if expected == live.revision.0),
        "{conflict:?}"
    );
}

/// Connect `"docs"` through a proxy that gates the first conditional publish to `key`
/// and applies `fault`, poll `doc_update` until the gate is hit, and return the hub,
/// release trigger, fault flag, and suspended write.
async fn gated_doc_update(
    f: &Nats,
    key: &str,
    value: serde_json::Value,
    expected: Revision,
    mark: &str,
    fault: Fault,
) -> (
    Arc<NatsHub>,
    Arc<tokio::sync::Notify>,
    Arc<AtomicBool>,
    std::pin::Pin<Box<impl Future<Output = hgl_ai_kit::hub::Result<Revision>> + use<>>>,
) {
    let name = format!("doc.docs.{key}");
    let hit = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = UpGate {
        mark: format!("HPUB JS.HUB.API.$KV.doc_docs.{key} ").into_bytes(),
        hit: hit.clone(),
        release: release.clone(),
    };
    let (url, lost) = line_gated(f.hub.url(), mark, None, fault, Some(gate)).await;
    let hub = Arc::new(
        NatsHub::connect_with(&url, f.hub.credential("docs"), Arc::new(f.clock.clone()))
            .await
            .unwrap(),
    );
    let writer = hub.clone();
    let mut write = Box::pin(async move { writer.doc_update(&name, value, expected).await });
    tokio::select! {
        _ = hit.notified() => {}
        result = &mut write => panic!("expected first write to hit gate, got {result:?}"),
    }
    (hub, release, lost, write)
}

/// Two conditional writers read the same revision and write the identical value.
/// B wins; A loses the rejection reply to its first send and still gets Conflict.
#[tokio::test]
async fn a_lost_rejection_with_an_identical_competing_value_is_a_conflict() {
    let f = Nats::start().await;
    let docs = f.connect("docs").await;
    let name = "doc.docs.same";
    let at = docs.doc_create(name, json!(1)).await.unwrap();
    let (_hub, release, lost, write) = gated_doc_update(
        &f,
        "same",
        json!(2),
        at,
        r#""err_code":10071"#,
        Fault::LoseReply(Arc::default()),
    )
    .await;
    let b_rev = docs.doc_update(name, json!(2), at).await.unwrap();
    release.notify_one();
    let result = write.await;
    assert!(lost.load(Ordering::SeqCst));
    assert!(
        matches!(result, Err(HubError::Conflict { expected, .. }) if expected == at.0),
        "{result:?}"
    );
    assert_eq!(docs.doc_get(name).await.unwrap().unwrap().revision, b_rev);
}

/// A reconnect to a restored bucket during readback must return Invalid rather than
/// Conflict, even when the restored bucket shows a nonmatching revision and value.
#[tokio::test]
async fn a_reconnect_during_readback_with_a_nonmatching_value_is_invalid() {
    let mut f = Nats::start().await;
    let docs = f.connect("docs").await;
    let name = "doc.docs.readback";
    let base = docs.doc_create(name, json!(1)).await.unwrap();
    let kept = save_store(&mut f).await;
    let readback_lost = Arc::new(tokio::sync::Notify::new());
    let fault = Fault::LoseReplies(vec![
        (b"\"err_code\":10071".to_vec(), Arc::default()),
        (
            b"Nats-Subject: $KV.doc_docs.readback".to_vec(),
            readback_lost.clone(),
        ),
    ]);
    let (hub, release, lost, mut write) =
        gated_doc_update(&f, "readback", json!(2), base, "", fault).await;
    docs.doc_update(name, json!(3), base).await.unwrap();
    release.notify_one();
    tokio::select! {
        _ = readback_lost.notified() => {}
        result = &mut write => panic!("expected readback reply loss, got {result:?}"),
    }
    restore(&mut f, &kept).await;
    // Proves the writer reconnected to the restored bucket (base revision, value 1).
    let restored = hub.doc_get(name).await.unwrap().unwrap();
    assert_eq!((restored.revision, restored.value), (base, json!(1)));
    let result = write.await;
    assert!(lost.load(Ordering::SeqCst));
    assert!(matches!(result, Err(HubError::Invalid(_))), "{result:?}");
}

/// A document that exactly fills `MAX_DOC_BYTES` with only the CAS header still
/// renews on a live bucket, and a lost reply on that boundary returns `Unreachable`
/// (never retrying into a false `Conflict`) while a document with 47 bytes of
/// headroom keeps `Nats-Msg-Id` recovery.
#[tokio::test]
async fn an_old_limit_full_document_renews_and_survives_a_lost_reply() {
    let f = Nats::start().await;
    let docs = f.connect("docs").await;
    let cas_header = |rev: Revision| {
        format!(
            "NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: {}\r\n\r\n",
            rev.0
        )
        .len()
    };
    let sized = |target: usize| {
        let overhead = serde_json::to_vec(&json!({ "padding": "" })).unwrap().len();
        let value = json!({ "padding": "a".repeat(target - overhead) });
        assert_eq!(serde_json::to_vec(&value).unwrap().len(), target);
        value
    };

    let full_name = "doc.docs.full";
    let rev1 = docs.doc_create(full_name, json!({})).await.unwrap();
    let full = sized(MAX_DOC_BYTES - cas_header(rev1));
    let rev2 = docs
        .doc_update(full_name, full.clone(), rev1)
        .await
        .unwrap();
    assert!(rev2 > rev1);
    assert_eq!(docs.doc_get(full_name).await.unwrap().unwrap().value, full);

    // On a lost reply at the exact old limit, kit returns Unreachable rather than
    // retrying into a false Conflict, so callers like the bridge can read back.
    let mark = r#""stream":"KV_doc_docs""#;
    let (url, lost) = line(f.hub.url(), mark, None, Fault::LoseReply(Arc::default())).await;
    let hub = NatsHub::connect_with(&url, f.hub.credential("docs"), Arc::new(f.clock.clone()))
        .await
        .unwrap();
    let lost_full = sized(MAX_DOC_BYTES - cas_header(rev2));
    let result = hub.doc_update(full_name, lost_full.clone(), rev2).await;
    assert!(lost.load(Ordering::SeqCst));
    assert!(
        matches!(result, Err(HubError::Unreachable { .. })),
        "{result:?}"
    );
    let live = docs.doc_get(full_name).await.unwrap().unwrap();
    assert!(live.revision > rev2 && live.value == lost_full);

    // With 47 bytes of headroom, Nats-Msg-Id still fits and recovers the revision directly.
    let id_name = "doc.docs.with_id";
    let id_rev = docs.doc_create(id_name, json!({})).await.unwrap();
    let (url, lost) = line(f.hub.url(), mark, None, Fault::LoseReply(Arc::default())).await;
    let hub = NatsHub::connect_with(&url, f.hub.credential("docs"), Arc::new(f.clock.clone()))
        .await
        .unwrap();
    let with_id = sized(MAX_DOC_BYTES - cas_header(id_rev) - 47);
    let renewed = hub
        .doc_update(id_name, with_id.clone(), id_rev)
        .await
        .unwrap();
    assert!(lost.load(Ordering::SeqCst) && renewed > id_rev);
    let live = docs.doc_get(id_name).await.unwrap().unwrap();
    assert_eq!((live.revision, live.value), (renewed, with_id));
}

/// A read of a revision that was lost on its way does not say that it is gone, also where a
/// later one came (hgl-ai#6675). A unit that reads some keys only has a reader of it.
#[tokio::test]
async fn a_lost_revision_is_not_read_as_gone() {
    let f = Read::start().await;
    let keeper = f.connect("keeper").await;
    let name = "doc.keeper.shelf.a";
    let first = keeper.doc_get(name).await.unwrap().unwrap();
    let value = json!("the second");
    let second = keeper.doc_update(name, value.clone(), first.revision);
    let second = second.await.unwrap();
    keeper.doc_update(name, json!(3), second).await.unwrap();
    let (url, lost) = lossy(f.hub.url(), &value.to_string(), None).await;
    let key = f.hub.credential("reader");
    let reader = NatsHub::connect_with(&url, key, Arc::new(f.clock.clone()))
        .await
        .unwrap();
    let read = reader.doc_get_at(name, second).await;
    assert!(lost.load(Ordering::SeqCst));
    let read = read.unwrap().unwrap();
    assert_eq!((read.revision, read.value), (second, value));
}

/// A batch that goes on after its byte limit and finds no responder is a broken snapshot,
/// and no refusal of batches: it is read again, and not by a get of each.
#[tokio::test]
async fn bounded_rows_survive_no_responder_after_a_byte_split() {
    let f = Read::start().await;
    let store = f.hub.admin().get_key_value("doc_whole").await.unwrap();
    let large = json!("x".repeat(512 * 1024));
    for i in 0..9 {
        let value = large.to_string().into();
        store.put(format!("big.{i}"), value).await.unwrap();
    }
    let (url, refused) = line(f.hub.url(), "NATS/1.0 204", None, Fault::NoResponder).await;
    let clock = Arc::new(f.clock.clone());
    let whole = NatsHub::connect_with(&url, f.hub.credential("whole"), clock)
        .await
        .unwrap();
    let rows = whole.doc_rows("doc.whole.big.", 16).await.unwrap();
    assert!(refused.load(Ordering::SeqCst));
    let names: Vec<_> = rows.map(|r| r.unwrap().name().to_owned()).collect().await;
    let all: Vec<_> = (0..9).map(|i| format!("doc.whole.big.{i}")).collect();
    assert_eq!(names, all);
    let mut stream = f.hub.admin().get_stream("KV_doc_whole").await.unwrap();
    assert_eq!(stream.info().await.unwrap().state.consumer_count, 0);
}

/// What a unit's `consumes` lists it reads, in each way that the hub reads (hgl-ai#2479).
#[tokio::test]
async fn a_unit_reads_what_its_unit_toml_consumes() {
    let f = Read::start().await;
    let reader = f.connect("reader").await;
    // Events: consumed, several filters in one durable in the stream's order, and fetched.
    let filters = ["evt.feed.say".into(), "evt.*.up".into()];
    let mut events = reader.consume("d", &filters).await.unwrap();
    for id in ["say", "up"] {
        let got = events.next().await.unwrap().unwrap();
        assert_eq!(got.message.as_ref().unwrap().env.id, id);
        got.ack().await.unwrap();
        assert!(reader.fetch(id).await.unwrap().is_some());
    }
    assert!(reader.read_at(&f.say).await.unwrap().is_some());
    let start = Place::new("EVT", 0);
    let step = reader.event_next(&filters, &start, &f.say).await.unwrap();
    assert_eq!(step.place(), Some(&f.say));
    // No such event, and no note that it could have sent.
    assert_eq!(reader.fetch("none").await.unwrap(), None);
    // Documents: one contract's keys, and a bucket that is one contract.
    let keeper = f.connect("keeper").await;
    let whole = f.connect("whole").await;
    for (name, prefix, owner) in [
        ("doc.keeper.shelf.a", "doc.keeper.shelf.", &keeper),
        ("doc.whole.k", "doc.whole.", &whole),
    ] {
        let first = reader.doc_get(name).await.unwrap().unwrap();
        let mut watch = reader.doc_watch(name).await.unwrap();
        assert_eq!(watch.next().await.unwrap().unwrap(), first);
        let second = owner.doc_update(name, json!(2), first.revision).await;
        let second = second.unwrap();
        assert_eq!(watch.next().await.unwrap().unwrap().revision, second);
        // At each revision, and at one that is not its own.
        let at = reader.doc_get_at(name, first.revision).await.unwrap();
        assert_eq!(at, Some(first));
        let at = reader.doc_get_at(name, second).await.unwrap().unwrap();
        assert_eq!((at.revision, at.value), (second, json!(2)));
        let past = hgl_ai_kit::hub::Revision(second.0 + 1);
        assert_eq!(reader.doc_get_at(name, past).await.unwrap(), None);
        assert_eq!(reader.doc_keys(prefix).await.unwrap(), [name]);
        assert_eq!(
            reader.doc_list(prefix, 64).await.unwrap(),
            [reader.doc_get(name).await.unwrap().unwrap()]
        );
        let rows = reader.doc_rows(prefix, 64).await.unwrap();
        let rows: Vec<_> = rows.map(|row| row.unwrap()).collect().await;
        let now = reader.doc_get(name).await.unwrap().unwrap();
        assert_eq!(rows, [hgl_ai_kit::DocRow::Doc(now)]);
        let held = reader.doc_hold(prefix).await.unwrap();
        for value in [2, 3] {
            let docs = held.newest().await.unwrap();
            assert_eq!(docs.keys().collect::<Vec<_>>(), [name]);
            assert_eq!(docs[name].value, json!(value));
            let _ = owner.doc_update(name, json!(3), second).await;
        }
        assert!(reader.stream_state(&format!("{prefix}>")).await.is_ok());
    }
    // Its own names, which no unit.toml lists.
    let own = Draft::new("evt.reader.x", json!({})).id("own");
    reader.publish(own).await.unwrap();
    assert!(reader.fetch("own").await.unwrap().is_some());
    let mine = ["evt.reader.>".into()];
    drop(reader.consume("own", &mine).await.unwrap());
    reader.doc_create("doc.reader.k", json!(1)).await.unwrap();
    assert!(reader.doc_get("doc.reader.k").await.unwrap().is_some());
    // The notes, of a unit that consumes one.
    let noted = f.connect("noted").await;
    let mut notes = noted.consume("n", &["note.w1".into()]).await.unwrap();
    assert_eq!(notes.next().await.unwrap().unwrap().place(), &f.note);
    assert!(noted.fetch("note").await.unwrap().is_some());
    assert!(noted.read_at(&f.note).await.unwrap().is_some());
    // The operator is no unit, and reads everything.
    let operator = f.connect("operator").await;
    assert!(operator.fetch("other").await.unwrap().is_some());
    let doc = operator.doc_get("doc.keeper.mine.b").await.unwrap();
    assert!(doc.is_some());
    // A row's read is kept where there is no unit.toml.
    let receiver = f.connect("receiver").await;
    assert!(receiver.read_at(&f.other).await.unwrap().is_some());
}

/// What a unit's `consumes` does not list is `Denied`, in each way that the hub reads.
#[tokio::test]
async fn a_unit_is_denied_what_its_unit_toml_does_not_consume() {
    let f = Read::start().await;
    let reader = f.connect("reader").await;
    for filter in ["evt.feed.other", "evt.feed.>", "evt.>", "note.w1"] {
        // Alone, and beside one that it consumes.
        refused(reader.consume("d", &[filter.into()]).await);
        let both = ["evt.feed.say".into(), filter.into()];
        refused(reader.consume("d", &both).await);
    }
    refused(reader.fetch("other").await);
    refused(reader.read_at(&f.other).await);
    refused(reader.read_at(&f.note).await);
    refused(reader.stream_state("evt.>").await);
    let (start, filters) = (Place::new("EVT", 0), ["evt.>".into()]);
    refused(reader.event_next(&filters, &start, &f.other).await);
    let seat = Seat::Control { name: "w1".into() };
    refused(reader.note_inbox("w1", &seat).await);
    // Another contract's keys in a bucket that it reads some of, and other buckets.
    let first = hgl_ai_kit::hub::Revision(1);
    for name in [
        "doc.keeper.mine.b",
        "doc.keeper.shelfy.a",
        "doc.feed.k",
        "doc.sender.k",
    ] {
        refused(reader.doc_get(name).await);
        refused(reader.doc_get_at(name, first).await);
        refused(reader.doc_watch(name).await);
    }
    for prefix in [
        "doc.keeper.",
        "doc.keeper.shelf",
        "doc.keeper.mine.",
        "doc.feed.",
    ] {
        refused(reader.doc_keys(prefix).await);
        refused(reader.doc_list(prefix, 64).await);
        refused(reader.doc_rows(prefix, 64).await.map(drop));
        if prefix.ends_with('.') {
            let held = reader.doc_hold(prefix).await.unwrap();
            refused(held.newest().await);
            let keys = reader.doc_hold_keys(prefix).await.unwrap();
            refused(keys.newest().await);
        }
    }
    // A unit that consumes nothing, and a sender of notes that may not read them back: it
    // is not told that its own note is not there.
    let sender = f.connect("sender").await;
    refused(sender.fetch("say").await);
    refused(sender.fetch("note").await);
    refused(sender.doc_get("doc.whole.k").await);
    // No unit.toml: its rows only.
    let receiver = f.connect("receiver").await;
    refused(receiver.consume("d", &["evt.feed.say".into()]).await);
    refused(receiver.doc_get("doc.keeper.shelf.a").await);
}

/// The hub holds a reader of some keys to them by itself: the filter that the subject of
/// the request names is the one that the consumer has.
#[tokio::test]
async fn the_hub_refuses_a_reader_of_other_keys_than_its_subject_names() {
    let f = Read::start().await;
    let cred = f.hub.credential("reader");
    let client = async_nats::ConnectOptions::new()
        .nkey(cred.keypair().seed().unwrap())
        .custom_inbox_prefix(cred.inbox_prefix())
        .connect(f.hub.url())
        .await
        .unwrap();
    let open = async |name: &str, key: &str| {
        let subject =
            format!("JS.HUB.API.CONSUMER.CREATE.KV_doc_keeper.{name}.$KV.doc_keeper.shelf.a");
        let config = json!({
            "stream_name": "KV_doc_keeper",
            "config": {
                "name": name,
                "deliver_policy": "all",
                "ack_policy": "none",
                "replay_policy": "instant",
                "filter_subject": format!("$KV.doc_keeper.{key}"),
                "inactive_threshold": 5_000_000_000_u64,
                "mem_storage": true
            }
        });
        let asked = client.request(subject, config.to_string().into()).await;
        serde_json::from_slice::<serde_json::Value>(&asked.unwrap().payload).unwrap()
    };
    let made = open("fair", "shelf.a").await;
    assert_eq!(made["num_pending"], 1, "{made}");
    let sly = open("sly", "mine.b").await;
    assert!(sly["error"].is_object(), "{sly}");
}

/// The forge's receiver has a `hub.toml` and no `unit.toml`: each stream that its rows name
/// it reads by sequence, and no other. A landing binds these; one that the layout drops
/// refuses every landing.
#[tokio::test]
async fn the_receiver_reads_the_streams_of_its_rows_and_no_other() {
    let layout = Layout::read(&data::contracts()).expect("the tree's layout");
    let layout = layout.with_units(&[]).expect("no unit.toml");
    let of = |u: &&UnitRights| u.unit == "receiver";
    let receiver = layout.units.iter().find(of).expect("the receiver");
    let streams: Vec<String> = receiver
        .access
        .iter()
        .map(|row| match &row.target {
            Target::BySequence { stream } => stream.clone(),
            other => panic!("not a read by sequence: {other:?}"),
        })
        .collect();
    let owners = ["rules", "builder", "tester", "owner"];
    for wanted in owners.map(bucket) {
        assert!(streams.contains(&format!("KV_{wanted}")), "{wanted}");
    }
    assert!(streams.contains(&"EVT".to_owned()));
    let docs: Vec<&str> = streams
        .iter()
        .filter_map(|s| s.strip_prefix("KV_doc_"))
        .collect();
    let owners: Vec<(&str, String)> = docs
        .iter()
        .chain(&["state"])
        .map(|unit| {
            let own = layout.units.iter().find(|u| u.unit == *unit).unwrap();
            (*unit, identity(own).unwrap())
        })
        .collect();
    let mut ids = vec!["receiver"];
    ids.extend(owners.iter().map(|(_, id)| id.as_str()));
    let hub = LaidOut::start(&layout, &ids).await;
    let clock = ScriptedClock::at_epoch();
    let connect = async |id: &str| {
        let c: Arc<dyn Clock> = Arc::new(clock.clone());
        hub.connect(id, c).await.unwrap()
    };
    for (unit, id) in &owners {
        let made = connect(id).await;
        let name = format!("doc.{unit}.k");
        made.doc_create(&name, json!(1)).await.unwrap();
    }
    let kit = connect("receiver").await;
    let report = Draft::new("evt.receiver.report", json!({}));
    kit.publish(report).await.unwrap();
    refused(kit.publish(Draft::new("evt.forge.pr", json!({}))).await);

    // The hub's own answers, as the receiver asks it with no kit client between.
    let (told, mut violations) = tokio::sync::mpsc::unbounded_channel();
    let cred = hub.credential("receiver");
    let client = async_nats::ConnectOptions::new()
        .nkey(cred.keypair().seed().unwrap())
        .custom_inbox_prefix(cred.inbox_prefix())
        .event_callback(move |event| {
            let told = told.clone();
            async move {
                let _ = told.send(event.to_string());
            }
        })
        .connect(hub.url())
        .await
        .unwrap();
    for stream in &streams {
        for (what, body) in [("INFO", json!({})), ("MSG.GET", json!({ "seq": 1 }))] {
            let subject = format!("JS.HUB.API.STREAM.{what}.{stream}");
            let asked = client.request(subject, body.to_string().into()).await;
            let answer: serde_json::Value =
                serde_json::from_slice(&asked.unwrap().payload).unwrap();
            assert!(answer["error"].is_null(), "{what} {stream}: {answer}");
        }
    }
    for what in ["INFO", "MSG.GET"] {
        let subject = format!("JS.HUB.API.STREAM.{what}.KV_doc_state");
        client.publish(subject.clone(), "{}".into()).await.unwrap();
        // The hub says so on the connection; a lost word hangs, and the gate stops that.
        loop {
            let event = violations.recv().await.expect("the connection's events");
            if event.contains(&subject) {
                assert!(
                    event.to_lowercase().contains("permissions violation"),
                    "{event}"
                );
                break;
            }
        }
    }
}

/// The sample unit of hgl-ai#2383 on the hub on NATS, under its own identity: it says
/// what `feed` publishes, publishes `up`, and answers the operator's `health`.
#[tokio::test]
async fn the_sample_unit_runs_under_its_own_identity() {
    let hub = LaidOut::start(
        &layout(&[unit("sample", ""), unit("feed", "")]),
        &["sample", "feed", "operator"],
    )
    .await;
    let clock = ScriptedClock::at_epoch();
    let as_ = async |id: &str| {
        let c: Arc<dyn Clock> = Arc::new(clock.clone());
        let hub: Arc<dyn Hub> = Arc::new(hub.connect(id, c).await.unwrap());
        hub
    };
    let dir = OwnedDir::new("kit-sample").unwrap();
    let host_file = dir.path().join("host.toml");
    std::fs::write(&host_file, "[sample]\ngreeting = \"hello\"\n").unwrap();
    let said = sample::Sample::default().said.clone();
    let unit = sample::Sample {
        said: said.clone(),
        ..Default::default()
    };
    let mut running = sample::start(as_("sample").await, &host_file, unit)
        .await
        .unwrap();
    let feed = as_("feed").await;
    let p = feed
        .publish(Draft::new("evt.feed.say", json!({ "text": "hi" })))
        .await
        .unwrap();
    running
        .wait(|s| s.handled.iter().any(|h| h.0 == p.place))
        .await;
    assert_eq!(*said.lock().unwrap(), ["hello hi"]);
    let operator = as_("operator").await;
    let until = clock.now() + chrono::Duration::seconds(30);
    let answer = operator
        .request(Draft::new("req.sample.health", json!({})), until)
        .await
        .unwrap();
    let Answer::Reply(reply) = answer else {
        panic!("no reply")
    };
    assert_eq!(reply.env.sender, "sample");
    let (_, body) = Reply::of(&reply.body).unwrap();
    assert_eq!(body.state, State::Done);
    let mut up = operator
        .consume("ups", &["evt.sample.up".into()])
        .await
        .unwrap();
    let up = up.next().await.unwrap().unwrap();
    assert_eq!(up.message.unwrap().env.sender, "sample");
    running.stop().await.unwrap();
}

/// Answers with a value of as many characters as it is asked for.
struct Sized;

#[async_trait]
impl hgl_ai_kit::Unit for Sized {
    async fn request(&self, _: &hgl_ai_kit::Ctx, m: &Message) -> Reply {
        let n = m.body["size"].as_u64().unwrap() as usize;
        Reply::value(json!("x".repeat(n)))
    }
}

/// Let `stream` take no more, or as before: a stand-in for a full store, which JetStream
/// refuses with the same status, 503.
async fn set_full(f: &Nats, stream: &str, full: bool) {
    use async_nats::jetstream::stream::DiscardPolicy;
    let mut s = f.hub.admin().get_stream(stream).await.unwrap();
    let mut config = s.info().await.unwrap().config.clone();
    config.max_bytes = if full { 1 } else { -1 };
    config.discard = if full {
        DiscardPolicy::New
    } else {
        DiscardPolicy::Old
    };
    f.hub.admin().update_stream(config).await.unwrap();
}

/// A unit whose way `loosen` gives its values, and gives none when it is run again.
struct Rewrites([serde_json::Value; 2], Arc<AtomicBool>);

#[async_trait]
impl hgl_ai_kit::Unit for Rewrites {
    async fn way(&self, _: &hgl_ai_kit::Ctx, _: &Message, _: &hgl_ai_kit::Override) -> WayOutcome {
        if self.1.swap(true, Ordering::SeqCst) {
            return WayOutcome::Refused("it ran twice".into());
        }
        let [before, after] = self.0.clone().map(Some);
        WayOutcome::Done(hgl_ai_kit::Changed {
            before,
            after,
            ..Default::default()
        })
    }
}

/// The record of an override on a real hub (hgl-ai#2719): small values are inline, those
/// that an event has no room for are in parts and read back whole, and a request over a
/// bound is refused with a record. Asked again, each is answered as before.
#[tokio::test]
async fn an_override_of_any_size_is_recorded_and_answered_again() {
    use hgl_ai_kit::way::Side;
    let f = Nats::start().await;
    let hub = f.connect("aside").await;
    let asker = f.connect("asker").await;
    let text = |n: usize| json!({ "text": "\u{e9}\"".repeat(n) });
    let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
    let mut wide = body.clone();
    wide["item"]["more"] = json!("x".repeat(1_000_000));
    let over = Reply::refused("its item is over 16384 bytes");
    let events = f.hub.admin().get_stream("EVT").await.unwrap();
    for (id, values, body, first, in_parts) in [
        (
            "small",
            [json!(1), json!(null)],
            &body,
            Reply::done(),
            false,
        ),
        (
            "large",
            [text(600_000), text(400_000)],
            &body,
            Reply::done(),
            true,
        ),
        ("over", [json!(1), json!(2)], &wide, over, false),
    ] {
        let ran = Arc::new(AtomicBool::new(false));
        for want in [first.clone(), first.clone().repeated()] {
            if want.repeated {
                // Let the second ask store its own record. Injecting a copy
                // would leave the asker joined to the first REQ sequence.
                f.expire_requests(f.clock.now()).await;
            }
            let unit = Rewrites(values.clone(), ran.clone());
            let mut service = hgl_ai_kit::Service::new("aside", "v1", hub.clone())
                .boot(f.clock.now(), None)
                .ways(&["loosen"])
                .start(unit)
                .await
                .unwrap();
            let until = f.clock.now() + chrono::Duration::seconds(30);
            let ask = Draft::new("req.aside.override", body.clone()).id(id);
            let Answer::Reply(reply) = asker.request(ask, until).await.unwrap() else {
                panic!("no reply")
            };
            assert_eq!(Reply::of(&reply.body).unwrap().1, want, "{id}");
            service.wait(|s| s.settled.len() == 1).await;
            service.stop().await.unwrap();
        }
        let name = format!("doc.aside.override.{id}");
        let kept = hub.doc_get(&name).await.unwrap().unwrap().value;
        let event = events.get_last_raw_message_by_subject("evt.aside.override");
        let event = event.await.unwrap();
        let event = Message::decode(&event.payload, Place::new("EVT", event.sequence)).unwrap();
        assert!(event.body == kept, "{id}");
        assert_eq!(kept.get("before_parts").is_some(), in_parts, "{id}");
        let refused = first.state == State::Refused;
        assert_eq!(kept.get("cut").is_some(), refused, "{id}");
        let record: hgl_ai_kit::Record = serde_json::from_value(kept).unwrap();
        for (side, value) in [Side::Before, Side::After].into_iter().zip(values) {
            let read = record.value(&*hub, "aside", side).await.unwrap();
            assert!(read == (!refused).then_some(value), "{id} {side:?}");
        }
    }
}

/// A reply that the hub cannot store now keeps its request: the service ends, and the
/// next one answers it, by then late. One that may never be sent is still settled
/// without an answer (hgl-ai#3037).
#[tokio::test]
async fn a_request_whose_reply_cannot_be_stored_now_is_kept() {
    let f = Nats::start().await;
    let asker = f.connect("asker").await;
    let start = async || {
        hgl_ai_kit::Service::new("answerer", "v1", f.connect("answerer").await)
            .boot(f.clock.now(), None)
            .start(Sized)
            .await
            .unwrap()
    };
    let ask = async |id: &str, size: usize| {
        let until = f.clock.now() + chrono::Duration::seconds(30);
        let draft = Draft::new("req.answerer.add", json!({ "size": size })).id(id);
        asker.request(draft, until).await.unwrap()
    };
    let kept = async || {
        let mut s = f.hub.admin().get_stream("REQ").await.unwrap();
        s.info().await.unwrap().state.messages
    };
    let service = start().await;
    set_full(&f, "REPLY", true).await;
    let (none, ()) = tokio::join!(ask("full", 1), async {
        let ended = service.join().await;
        assert!(
            matches!(ended, Err(HubError::Unreachable { .. })),
            "{ended:?}"
        );
        f.clock.advance(chrono::Duration::seconds(31));
    });
    assert_eq!(none, Answer::NoAnswer { id: "full".into() });
    assert_eq!(kept().await, 1);
    set_full(&f, "REPLY", false).await;
    let mut service = start().await;
    let Answer::Reply(reply) = ask("full", 1).await else {
        panic!("no reply")
    };
    assert_eq!(
        reply.body,
        json!({ "id": "full", "state": "done", "value": "x" })
    );
    // Larger than any message.
    let (none, ()) = tokio::join!(ask("large", MAX_MESSAGE_BYTES), async {
        let status = service.wait(|s| s.settled.len() == 2).await;
        assert_eq!((status.answered.len(), status.unread.len()), (1, 1));
        f.clock.advance(chrono::Duration::seconds(31));
    });
    assert_eq!(none, Answer::NoAnswer { id: "large".into() });
    // Its status comes before its acknowledgement, which the stop waits for.
    service.stop().await.unwrap();
    assert_eq!(kept().await, 0);
}

/// A document that the hub could not make is not refused: the hub is away, whether the
/// key is new or was deleted, and it is made once the hub can (hgl-ai#2787).
#[tokio::test]
async fn a_document_that_cannot_be_stored_now_is_the_hub_away() {
    let f = Nats::start().await;
    let docs = f.connect("docs").await;
    let gone = docs.doc_create("doc.docs.gone", json!(1)).await.unwrap();
    docs.doc_delete("doc.docs.gone", gone).await.unwrap();
    let held = docs.doc_create("doc.docs.held", json!(1)).await.unwrap();
    set_full(&f, "KV_doc_docs", true).await;
    for name in ["doc.docs.new", "doc.docs.gone"] {
        let made = docs.doc_create(name, json!(2)).await;
        assert!(
            matches!(made, Err(HubError::Unreachable { .. })),
            "{name}: {made:?}"
        );
    }
    set_full(&f, "KV_doc_docs", false).await;
    for name in ["doc.docs.new", "doc.docs.gone"] {
        docs.doc_create(name, json!(2)).await.unwrap();
        let again = docs.doc_create(name, json!(3)).await;
        assert!(matches!(again, Err(HubError::Conflict { expected: 0, .. })));
        assert_eq!(docs.doc_get(name).await.unwrap().unwrap().value, json!(2));
    }
    let kept = docs.doc_get("doc.docs.held").await.unwrap().unwrap();
    assert_eq!((kept.value, kept.revision), (json!(1), held));
}

/// A document that the hub dropped for its age, with a marker in its place, is not there,
/// and a watch passes the marker over (hgl-ai#2824).
#[tokio::test]
async fn an_expired_document_is_not_there() {
    let f = Nats::start().await;
    let docs = f.connect("docs").await;
    let name = "doc.docs.row";
    let first = docs.doc_create(name, json!(1)).await.unwrap();
    let mut watch = docs.doc_watch(name).await.unwrap();
    assert_eq!(watch.next().await.unwrap().unwrap().revision, first);
    let admin = f.hub.admin();
    let store = admin.get_key_value("doc_docs").await.unwrap();
    let mut raw = store.watch("row").await.unwrap();
    let set_age = async |age: std::time::Duration| {
        let mut s = admin.get_stream("KV_doc_docs").await.unwrap();
        let mut config = s.info().await.unwrap().config.clone();
        config.max_age = age;
        config.duplicate_window = std::time::Duration::from_secs(1);
        config.allow_message_ttl = true;
        config.subject_delete_marker_ttl = Some(std::time::Duration::from_secs(600));
        admin.update_stream(config).await.unwrap();
    };
    set_age(std::time::Duration::from_secs(1)).await;
    let marker = raw.next().await.unwrap().unwrap();
    assert!(marker.revision > first.0 && marker.value.is_empty());
    // No age for what follows.
    set_age(std::time::Duration::ZERO).await;
    assert_eq!(docs.doc_get(name).await.unwrap(), None);
    assert!(docs.doc_keys("doc.docs.").await.unwrap().is_empty());
    let at = hgl_ai_kit::Revision(marker.revision);
    assert_eq!(docs.doc_get_at(name, at).await.unwrap(), None);
    let restored = docs.doc_create(name, json!(2)).await.unwrap();
    let seen = watch.next().await.unwrap().unwrap();
    assert_eq!((seen.revision, seen.value), (restored, json!(2)));
}

/// Fails its own check, or not: which of two processes it is.
struct Checked(bool);

#[async_trait::async_trait]
impl hgl_ai_kit::Unit for Checked {
    async fn checks(&self, _: &hgl_ai_kit::Ctx) -> Vec<hgl_ai_kit::Check> {
        match self.0 {
            true => vec![hgl_ai_kit::Check::ok("own", "fine")],
            false => vec![hgl_ai_kit::Check::fail("own", "broken", "roll back")],
        }
    }
}

/// While an old and a new process of one unit run, either can take a health request.
/// The answer names the one that gave it, by the `id` of its `up`.
#[tokio::test]
async fn health_names_which_of_two_live_processes_answered() {
    let hub = LaidOut::start(&layout(&[unit("sample", "")]), &["sample", "operator"]).await;
    let clock = ScriptedClock::at_epoch();
    let as_ = async |id: &str| {
        let c: Arc<dyn Clock> = Arc::new(clock.clone());
        let hub: Arc<dyn Hub> = Arc::new(hub.connect(id, c).await.unwrap());
        hub
    };
    let operator = as_("operator").await;
    let mut ups = operator
        .consume("ups", &["evt.sample.up".into()])
        .await
        .unwrap();
    let mut running = vec![];
    let mut ids = vec![];
    for good in [true, false] {
        running.push(
            hgl_ai_kit::Service::new("sample", "0.1.0", as_("sample").await)
                .boot(clock.now(), None)
                .start(Checked(good))
                .await
                .unwrap(),
        );
        let up = ups.next().await.unwrap().unwrap();
        ids.push(up.message.as_ref().unwrap().body["id"].clone());
        up.ack().await.unwrap();
    }
    assert_ne!(ids[0], ids[1]);
    let ask = async || {
        let until = clock.now() + chrono::Duration::seconds(30);
        let answer = operator
            .request(Draft::new("req.sample.health", json!({})), until)
            .await
            .unwrap();
        let Answer::Reply(reply) = answer else {
            panic!("no reply")
        };
        Reply::of(&reply.body).unwrap().1.value.unwrap()
    };
    for _ in 0..6 {
        let health = ask().await;
        let good = health["checks"][1]["level"] == "ok";
        assert_eq!(health["id"], ids[usize::from(!good)]);
    }
    running.remove(0).stop().await.unwrap();
    assert_eq!(ask().await["id"], ids[1]);
    running.remove(0).stop().await.unwrap();
}

/// Holds its request until it is let go.
#[derive(Clone, Default)]
struct Busy {
    began: Arc<tokio::sync::Notify>,
    go: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl hgl_ai_kit::Unit for Busy {
    async fn request(&self, _: &hgl_ai_kit::Ctx, _: &Message) -> Reply {
        self.began.notify_one();
        self.go.notified().await;
        Reply::value(json!(null))
    }
}

/// An event that the hub gives a service as it stops, which the service does not read, is
/// there for the next process of the unit as soon as the service has stopped: the hub has
/// it for a pull that does not wait (hgl-ai#4165). The service may still take the event and
/// return it unhandled, as it did before; so several units, twice.
#[tokio::test]
async fn an_event_given_to_a_service_that_stops_is_there_for_the_next() {
    let f = Nats::start().await;
    let one = async |unit: &str, ask: &str, asker: &str| {
        let filters = ["a", "b"].map(|e| format!("evt.{asker}.{unit}-{e}"));
        let asker = f.connect(asker).await;
        let publish = async |kind: &str| {
            let sent = asker.publish(Draft::new(kind, json!({}))).await;
            sent.unwrap().place
        };
        for _ in 0..2 {
            let busy = Busy::default();
            let mut service = hgl_ai_kit::Service::new(unit, "v1", f.connect(unit).await)
                .boot(f.clock.now(), None)
                .consume(&filters.each_ref().map(String::as_str))
                .start(busy.clone())
                .await
                .unwrap();
            let first = publish(&filters[0]).await;
            service
                .wait(|s| s.handled.iter().any(|h| h.0 == first))
                .await;
            let until = f.clock.now() + chrono::Duration::seconds(30);
            let ask = asker.request(Draft::new(format!("req.{unit}.{ask}"), json!({})), until);
            let stop = async {
                // The service waits for an event as it works on the request, and reads none.
                busy.began.notified().await;
                let second = publish(&filters[1]).await;
                let mut stop = std::pin::pin!(service.stop());
                assert!(futures::poll!(&mut stop).is_pending());
                busy.go.notify_one();
                stop.await.unwrap();
                second
            };
            let (answer, second) = tokio::join!(ask, stop);
            assert!(matches!(answer, Ok(Answer::Reply(_))), "{answer:?}");
            let events = f.hub.admin().get_stream("EVT").await.unwrap();
            let name = format!("{unit}~{unit}");
            // A pull of the service that the hub still has would take the next message.
            for (stream, name) in [("EVT", &name), ("REQ", &request_consumer(unit))] {
                let stream = f.hub.admin().get_stream(stream).await.unwrap();
                let info = stream.consumer_info(name).await.unwrap();
                assert_eq!(info.num_waiting, 0, "{name}: a pull is left");
            }
            let next: async_nats::jetstream::consumer::PullConsumer =
                events.get_consumer(&name).await.unwrap();
            let mut now = next.fetch().max_messages(1).messages().await.unwrap();
            let got = now.next().await;
            let got = got.unwrap_or_else(|| panic!("{unit}: held back"));
            let got = got.unwrap();
            assert_eq!(got.info().unwrap().stream_sequence, second.seq);
            got.double_ack().await.unwrap();
        }
    };
    tokio::join!(
        one("answerer", "add", "asker"),
        one("intake", "x", "asker"),
        one("late", "x", "asker2"),
        one("due", "x", "asker3"),
    );
}

/// A reader goes on when the hub drops its consumer, as it drops an idle reader's or
/// loses one on a restart: a watch gives the revision written after it, and a durable,
/// made again, gives what its new consumer has not acknowledged.
#[tokio::test]
async fn a_reader_whose_consumer_the_hub_dropped_reads_on() {
    let f = Nats::start().await;
    let drop_consumers = async |stream: &str| {
        let s = f.hub.admin().get_stream(stream).await.unwrap();
        let names: Vec<String> = s.consumer_names().map(|n| n.unwrap()).collect().await;
        assert!(!names.is_empty(), "{stream} has a reader");
        for n in names {
            s.delete_consumer(&n).await.unwrap();
        }
    };
    let hub = f.connect("watch").await;
    let name = "doc.watch.dropped";
    let r1 = hub.doc_create(name, json!(1)).await.unwrap();
    let mut w = hub.doc_watch(name).await.unwrap();
    assert_eq!(w.next().await.unwrap().unwrap().revision, r1);
    drop_consumers("KV_doc_watch").await;
    let r2 = hub.doc_update(name, json!(2), r1).await.unwrap();
    let got = w.next().await.unwrap().unwrap();
    assert_eq!((got.revision, got.value), (r2, json!(2)));

    let hub = f.connect("again").await;
    let p1 = hub.publish(Draft::new("evt.again.d1", json!(1))).await;
    let mut d = hub
        .consume("dropped", &["evt.again.>".into()])
        .await
        .unwrap();
    let first = d.next().await.unwrap().unwrap();
    assert_eq!(first.place(), &p1.unwrap().place);
    first.ack().await.unwrap();
    drop_consumers("EVT").await;
    let p2 = hub.publish(Draft::new("evt.again.d2", json!(2))).await;
    let mut places = Vec::new();
    for _ in 0..2 {
        let got = d.next().await.unwrap().unwrap();
        places.push(got.place().clone());
        got.ack().await.unwrap();
    }
    assert_eq!(places.last(), Some(&p2.unwrap().place));

    // The only peer covering older work disappears with the timed reader.
    let peer = f.connect("per-host.host-a").await;
    let joining = f.connect("per-host.host-b").await;
    let kind = "evt.per-host.work";
    let filters = [kind.to_owned()];
    let publish = async |n: u32| {
        peer.publish(Draft::new(kind, json!(n)))
            .await
            .unwrap()
            .place
    };
    let old = publish(1).await;
    f.age_through(old.seq).await;
    drop(peer.consume("per-host", &filters).await.unwrap());
    let start = hgl_ai_kit::StartBack::new("linux-arm64", [("host-a", "linux-arm64")]);
    let recent = publish(2).await;
    let mut timed = joining
        .consume_with_start("per-host", &filters, Some(&start))
        .await
        .unwrap();
    let got = timed.next().await.unwrap().unwrap();
    assert_eq!(got.place(), &recent);
    got.ack().await.unwrap();
    drop_consumers("EVT").await;
    let recovered = timed.next().await.unwrap().unwrap();
    assert_eq!(recovered.place(), &old);
    recovered.ack().await.unwrap();

    // Dropped before its first pull, a watch still gives each revision written after it
    // began (r18 P2-8).
    let hub = f.connect("watch").await;
    let name = "doc.watch.early";
    let mut w = hub.doc_watch(name).await.unwrap();
    drop_consumers("KV_doc_watch").await;
    let r1 = hub.doc_create(name, json!(1)).await.unwrap();
    let r2 = hub.doc_update(name, json!(2), r1).await.unwrap();
    assert_eq!(w.next().await.unwrap().unwrap().revision, r1);
    assert_eq!(w.next().await.unwrap().unwrap().revision, r2);

    // So does a watch of a prefix, over a bucket never written, one with documents of other
    // prefixes only, and one with a document of its own (hgl-ai#4669).
    let hub = f.connect("shelf").await;
    for (n, there) in ["", "doc.shelf.other.a", "doc.shelf.p2.old"]
        .into_iter()
        .enumerate()
    {
        let mut expected = Vec::new();
        if !there.is_empty() {
            let r = hub.doc_create(there, json!(0)).await.unwrap();
            if there.starts_with(&format!("doc.shelf.p{n}.")) {
                expected.push((there.to_owned(), r));
            }
        }
        let mut w = hub
            .doc_watch_all(&format!("doc.shelf.p{n}."))
            .await
            .unwrap();
        drop_consumers("KV_doc_shelf").await;
        let name = format!("doc.shelf.p{n}.a");
        let r1 = hub.doc_create(&name, json!(1)).await.unwrap();
        let r2 = hub.doc_update(&name, json!(2), r1).await.unwrap();
        expected.extend([(name.clone(), r1), (name, r2)]);
        for want in expected {
            let got = w.next().await.unwrap().unwrap();
            assert_eq!((got.name, got.revision), want, "p{n}");
        }
    }
}

/// Its way answers not yet, until the request `req.aside.release`.
#[derive(Clone, Default)]
struct Waits(Arc<std::sync::atomic::AtomicBool>);

#[async_trait]
impl hgl_ai_kit::Unit for Waits {
    async fn request(&self, _: &hgl_ai_kit::Ctx, _: &Message) -> Reply {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        Reply::done()
    }

    async fn way_or_later(
        &self,
        _: &hgl_ai_kit::Ctx,
        _: &Message,
        _: &hgl_ai_kit::Override,
    ) -> Option<hgl_ai_kit::WayOutcome> {
        let released = self.0.load(std::sync::atomic::Ordering::SeqCst);
        released.then(|| hgl_ai_kit::WayOutcome::Done(Default::default()))
    }
}

/// PC-22, PC-10: more ways that answer not yet than JetStream's default cap on pending
/// deliveries (1000) keep no later request from the unit, also after a restart, and on a
/// consumer that an earlier version made with that cap (hgl-ai#4669).
#[tokio::test]
async fn ways_that_answer_not_yet_leave_the_requests_after_them_a_way_in() {
    const MANY: usize = 1001;
    let f = Nats::start().await;
    let stream = f.hub.admin().get_stream("REQ").await.unwrap();
    let old = async_nats::jetstream::consumer::pull::Config {
        durable_name: Some("req_aside".into()),
        description: Some("the requests of aside".into()),
        filter_subject: "req.aside.>".into(),
        ack_policy: async_nats::jetstream::consumer::AckPolicy::Explicit,
        ack_wait: std::time::Duration::from_secs(300),
        max_deliver: -1,
        ..Default::default()
    };
    stream.create_consumer(old).await.unwrap();
    let cap = async || {
        let info = stream.consumer_info("req_aside").await.unwrap();
        (info.config.max_ack_pending, info.num_ack_pending)
    };
    assert_eq!(cap().await, (1000, 0));
    let send = async |name: &str, id: String, body: serde_json::Value| {
        let request = json!({
            "env": { "id": id, "kind": format!("req.aside.{name}"), "v": 1,
                     "time": "20261218T000000Z", "sender": "asker" },
            "body": body,
        });
        let bytes = serde_json::to_vec(&request).unwrap();
        f.inject(&format!("req.aside.{name}"), bytes).await;
    };
    let ways = (0..MANY).map(|n| {
        let body = json!({ "way": "loosen", "item": { "id": "m9" }, "reason": "r" });
        send("override", format!("w{n}"), body)
    });
    futures::future::join_all(ways).await;
    let unit = Waits::default();
    let start = async || {
        hgl_ai_kit::Service::new("aside", "v1", f.connect("aside").await)
            .boot(f.clock.now(), None)
            .ways(&["loosen"])
            // On the hub's own clock: none comes again in this test.
            .retry(chrono::Duration::hours(1))
            .start(unit.clone())
            .await
            .unwrap()
    };
    let mut service = start().await;
    service.wait(|s| s.deferred.len() == MANY).await;
    send("health", "h1".into(), json!({})).await;
    service.wait(|s| s.answered == ["h1"]).await;
    service.stop().await.unwrap();
    assert_eq!(cap().await, (-1, MANY));
    let mut service = start().await;
    send("health", "h2".into(), json!({})).await;
    send("release", "r1".into(), json!({})).await;
    service.wait(|s| s.answered == ["h2", "r1"]).await;
    assert!(unit.0.load(std::sync::atomic::Ordering::SeqCst));
    service.stop().await.unwrap();
}

/// What the hub in memory refuses or keeps open, on NATS: no key is at revision 0, a
/// consumer of no filter stays open, a consumer's settlement is read only by its own
/// rights and names; and a request has no age in the stream that keeps it.
#[tokio::test]
async fn the_hub_on_nats_refuses_and_keeps_what_the_hub_in_memory_does() {
    use futures::FutureExt;
    use hgl_ai_kit::hub::{Place, Revision};
    let f = Nats::start().await;
    let hub = f.connect("docs").await;
    let name = "doc.docs.never";
    let at_zero = hub.doc_update(name, json!(1), Revision(0)).await;
    assert_eq!(
        at_zero,
        Err(HubError::Conflict {
            key: name.into(),
            expected: 0
        })
    );
    assert_eq!(hub.doc_get(name).await.unwrap(), None);
    assert!(matches!(
        hub.doc_keys("doc..a").await,
        Err(HubError::Invalid(_))
    ));
    let mut none = hub.consume("none", &[]).await.unwrap();
    assert!(none.next().now_or_never().is_none(), "stays open");

    let place = Place::new("EVT", 1);
    let dotted = hub.settled("docs", "a.b", &place).await;
    assert!(matches!(dotted, Err(HubError::Invalid(_))), "{dotted:?}");
    let other = hub.settled("late", "x", &Place::new("REQ", 1)).await;
    assert!(matches!(other, Err(HubError::Denied { .. })), "{other:?}");

    // An envelope that envelope.v1 refuses is not sent (r18 P2-12).
    let v0 = hub.publish(Draft::new("evt.docs.v0", json!({})).v(0)).await;
    assert!(matches!(v0, Err(HubError::Invalid(_))), "{v0:?}");
    // A document holds a whole message and what is kept beside it (r18 P2-11).
    let held = json!({ "message": "x".repeat(MAX_MESSAGE_BYTES), "why": "stuck" });
    hub.doc_create("doc.docs.held", held).await.unwrap();
    // A durable has one delivery out at a time, so its ack floor confirms each (P2-17).
    let _one = hub.consume("one", &["evt.docs.>".into()]).await.unwrap();
    let evt = f.hub.admin().get_stream("EVT").await.unwrap();
    let info = evt.consumer_info("docs~one").await.unwrap();
    assert_eq!(info.config.max_ack_pending, 1);

    let req = f.hub.admin().get_stream("REQ").await.unwrap();
    let config = req.cached_info().config.clone();
    assert_eq!(config.max_age, std::time::Duration::ZERO);
    assert_eq!(
        config.retention,
        async_nats::jetstream::stream::RetentionPolicy::WorkQueue
    );
}

/// The sender is the identity that the hub knows the key as: a credential whose `user`
/// names another identity is refused, and the one it names is the hub's (r18 P1-1).
#[tokio::test]
async fn a_credential_is_the_identity_the_hub_knows_its_key_as() {
    let f = Nats::start().await;
    let own = f.hub.credential("stamp").render();
    let mislabeled = Credential::parse(&own.replace("user = \"stamp\"", "user = \"once\""));
    let clock: Arc<dyn Clock> = Arc::new(f.clock.clone());
    let refused = NatsHub::connect_with(f.hub.url(), &mislabeled.unwrap(), clock.clone()).await;
    let err = refused.unwrap_err();
    assert!(
        matches!(&err, HubError::Invalid(why) if why.contains("knows this key as stamp")),
        "{err:?}"
    );
    let hub = NatsHub::connect_with(f.hub.url(), f.hub.credential("stamp"), clock).await;
    assert_eq!(hub.unwrap().identity(), "stamp");
}

/// Does nothing but run.
struct Runs;
impl hgl_ai_kit::Unit for Runs {}

#[tokio::test]
async fn a_new_host_answers_without_replaying_a_hundred_thousand_events() {
    use hgl_ai_kit::{Handled, Service, StartBack, Unit};
    struct Worker;
    #[async_trait]
    impl Unit for Worker {
        async fn handle(&self, _: &hgl_ai_kit::Ctx, m: &Message) -> Handled {
            assert_eq!(m.body, json!("live"));
            Handled::Done
        }
        async fn request(&self, _: &hgl_ai_kit::Ctx, _: &Message) -> Reply {
            Reply::value(json!("ok"))
        }
    }

    let f = Nats::start().await;
    let peer = f.connect("per-host.host-a").await;
    let joining = f.connect("per-host.host-b").await;
    let asker = f.connect("asker").await;
    let kind = "evt.per-host.work";
    let filters = [kind.to_owned()];
    let admin = f.hub.admin();
    let clock = &f.clock;
    futures::stream::iter(0..100_000)
        .for_each_concurrent(256, |i| async move {
            let (env, body) = Draft::new(kind, json!(i))
                .id(format!("old-{i}"))
                .stamp("per-host.host-a", clock);
            let old = Message {
                env,
                body,
                place: Place::new("EVT", 0),
            };
            admin
                .publish(kind, old.encode().into())
                .await
                .unwrap()
                .await
                .unwrap();
        })
        .await;
    f.age_through(100_000).await;
    let start = StartBack::new("linux-arm64", [("host-a", "linux-arm64")]);
    drop(
        peer.consume_with_start("per-host", &filters, Some(&start))
            .await
            .unwrap(),
    );
    let state = async |h: &dyn Hub| {
        h.reader_state(h.identity(), "per-host", "EVT")
            .await
            .unwrap()
            .unwrap()
    };
    assert_eq!(state(&*peer).await.waiting, 100_000);
    let mut created = None;
    for version in ["v1", "v2"] {
        let service = Service::new("per-host", version, joining.clone())
            .boot(f.clock.now(), Some("host-b"))
            .consume(&[kind])
            .start_back(start.clone());
        let publish = peer.publish(Draft::new(kind, json!("live")));
        let began = std::time::Instant::now();
        let (running, sent) = tokio::join!(service.start(Worker), publish);
        let mut running = running.unwrap();
        let ask = Draft::new("req.per-host.work.item", json!({})).host("host-b");
        let reply = asker
            .request(ask, f.clock.now() + chrono::Duration::minutes(1))
            .await
            .unwrap();
        let Answer::Reply(reply) = reply else {
            panic!("missing reply")
        };
        assert_eq!(Reply::of(&reply.body).unwrap().1.value, Some(json!("ok")));
        eprintln!("{version} first request after {:?}", began.elapsed());
        let status = running.wait(|s| !s.handled.is_empty()).await;
        assert_eq!(status.handled.len(), 1);
        assert_eq!(status.handled[0].0, sent.unwrap().place);
        running.stop().await.unwrap();
        let now = state(&*joining).await;
        assert_eq!(now.waiting, 0);
        assert_eq!(*created.get_or_insert(now.created), now.created);
    }
    // A later version without the option must bind the same timed consumer too.
    drop(joining.consume("per-host", &filters).await.unwrap());
    assert_eq!(Some(state(&*joining).await.created), created);
}

/// Two units on a real hub state that they run, and a unit that consumes `alive.v1` reads
/// both records as they move on, and no other document of theirs (hgl-ai#3889).
#[tokio::test]
async fn a_consumer_of_alive_reads_every_units_sign_and_nothing_else() {
    let toml = |name: &str, consumes: &str| {
        let text = format!("name = \"{name}\"\nconsumes = [{consumes}]\n");
        (format!("units/{name}/unit.toml"), text)
    };
    let units = [
        unit("one", ""),
        unit("two", "per_host = true\n"),
        unit("page", ""),
    ];
    let files = [
        toml("one", ""),
        toml("two", ""),
        toml("page", "\"alive.v1\""),
    ];
    let layout = layout(&units).with_units(&files).unwrap();
    let hub = LaidOut::start(&layout, &["one", "two.host-b", "page"]).await;
    let clock = ScriptedClock::at_epoch();
    let as_ = async |id: &str| {
        let c: Arc<dyn Clock> = Arc::new(clock.clone());
        let hub: Arc<dyn Hub> = Arc::new(hub.connect(id, c).await.unwrap());
        hub
    };
    let dir = OwnedDir::new("kit-alive").unwrap();
    let file = dir.path().join("host.toml");
    let page = as_("page").await;
    let mut running = Vec::new();
    let mut watched = Vec::new();
    for (name, identity, host) in [("one", "one", "host-a"), ("two", "two.host-b", "host-b")] {
        let own = as_(identity).await;
        let secret = format!("doc.{name}.secret");
        own.doc_create(&secret, json!(1)).await.unwrap();
        let mut signs = page
            .doc_watch_all(&format!("doc.{name}.alive."))
            .await
            .unwrap();
        let service = hgl_ai_kit::Service::new(name, "0.1.0", own)
            .boot(clock.now(), Some(host))
            .host_file(&file);
        running.push(service.start(Runs).await.unwrap());
        let sign = signs.next().await.unwrap().unwrap();
        assert_eq!(sign.name, format!("doc.{name}.alive.{host}"));
        assert_eq!(sign.value["at"], "20261218T000000Z");
        watched.push((sign.name, signs));

        let denied = page.doc_get(&secret).await;
        assert!(matches!(denied, Err(HubError::Denied { .. })), "{denied:?}");
        let all = page.doc_watch_all(&format!("doc.{name}.")).await;
        assert!(matches!(all, Err(HubError::Denied { .. })));
    }
    let denied = as_("one").await.doc_get("doc.two.alive.host-b").await;
    assert!(matches!(denied, Err(HubError::Denied { .. })), "{denied:?}");

    // One stops: its sign stays as it was, and the other's moves on.
    running.remove(0).stop().await.unwrap();
    clock.advance(chrono::Duration::seconds(60));
    let (name, signs) = &mut watched[1];
    let sign = signs.next().await.unwrap().unwrap();
    assert_eq!(sign.value["at"], "20261218T000100Z", "{name}");
    let stopped = page.doc_get(&watched[0].0).await.unwrap().unwrap();
    assert_eq!(stopped.value["at"], "20261218T000000Z");
    running.remove(0).stop().await.unwrap();
}

/// The health of `sample` as the operator is told it.
async fn sample_health(operator: &dyn Hub, now: hgl_ai_kit::Time) -> serde_json::Value {
    let until = now + chrono::Duration::seconds(30);
    let ask = Draft::new("req.sample.health", json!({}));
    let answer = operator.request(ask, until).await.unwrap();
    let Answer::Reply(reply) = answer else {
        panic!("no reply")
    };
    Reply::of(&reply.body).unwrap().1.value.unwrap()["checks"][0].clone()
}

/// What health says of the delivery that the consumer of `sample` has out: given again once
/// the hub's wait for it is over.
async fn waits_until(hub: &LaidOut) -> String {
    let events = hub.admin().get_stream("EVT").await.unwrap();
    let info = events.consumer_info("sample~sample").await.unwrap();
    let given = info.delivered.last_active.expect("a delivery");
    let until = given + info.config.ack_wait;
    let nanos = i64::try_from(until.unix_timestamp_nanos()).unwrap();
    let until = chrono::DateTime::from_timestamp_nanos(nanos);
    let until = hgl_ai_kit::clock::whole_second_up(until);
    let until = hgl_ai_kit::clock::utc_stamp(until);
    format!("waits for a message that the former process holds, until {until}")
}

/// The next pull of the service of `sample`, which health needs to name a former delivery.
struct NextPull {
    consumer: PullConsumer,
    client: async_nats::Client,
    pulls: async_nats::Subscriber,
}

impl NextPull {
    /// From before the service starts. Its consumer is there already.
    async fn watch(hub: &LaidOut) -> Self {
        let client = hub.admin_client().clone();
        let pulls = "$JS.API.CONSUMER.MSG.NEXT.EVT.sample~sample";
        let pulls = client.subscribe(pulls).await.unwrap();
        // Answered on the same connection, so the hub has the subscription before it.
        let events = hub.admin().get_stream("EVT").await.unwrap();
        let consumer = events.get_consumer("sample~sample").await.unwrap();
        Self {
            consumer,
            client,
            pulls,
        }
    }

    /// Once the pull waits at the hub, where `service` is the service's own connection.
    ///
    /// The pull seen here may not be in the consumer's queue yet. The hub reads a connection
    /// in turn and queues a pull as it reads it, so it is there once the hub has answered
    /// what the service's connection asked after it. The hub takes that queue in turn too:
    /// once it has answered a later pull, the service's waits.
    async fn waits(mut self, service: &dyn Hub) {
        self.pulls.next().await.expect("the service's pull");
        service.doc_get("doc.sample.none").await.unwrap();
        let inbox = async_nats::Subject::from(self.client.new_inbox());
        let mut answers = self.client.subscribe(inbox.clone()).await.unwrap();
        let now = BatchConfig {
            batch: 1,
            no_wait: true,
            ..Default::default()
        };
        self.consumer.request_batch(now, inbox).await.unwrap();
        let answer = answers.next().await.expect("the hub's answer");
        assert!(answer.status.is_some_and(|s| s != StatusCode::OK));
    }
}

/// Its message is done at once.
struct Quick;

#[async_trait]
impl hgl_ai_kit::Unit for Quick {
    async fn handle(&self, _: &hgl_ai_kit::Ctx, _: &Message) -> hgl_ai_kit::Handled {
        hgl_ai_kit::Handled::Done
    }
}

/// `sample` on JetStream, whose service has a host file of its own. It pulls for longer than
/// a test runs, so that its pull is out whenever health looks.
struct Sample {
    laid: LaidOut,
    clock: Arc<dyn Clock>,
    hub: Arc<dyn Hub>,
    operator: NatsHub,
    dir: OwnedDir,
}

const SAMPLE_WORK: &str = "evt.sample.work";

impl Sample {
    async fn new() -> Self {
        let laid = LaidOut::start(&layout(&[unit("sample", "")]), &["sample", "operator"]).await;
        let clock: Arc<dyn Clock> = Arc::new(hgl_ai_kit::UtcClock);
        let hub = laid.connect("sample", clock.clone()).await.unwrap();
        let operator = laid.connect("operator", clock.clone()).await.unwrap();
        let dir = OwnedDir::new("kit-sample").unwrap();
        std::fs::write(dir.path().join("host.toml"), "[kit]\npull_for = \"30s\"\n").unwrap();
        Self {
            laid,
            clock,
            hub: Arc::new(hub),
            operator,
            dir,
        }
    }

    async fn start(&self) -> hgl_ai_kit::Running {
        hgl_ai_kit::Service::new("sample", "v1", self.hub.clone())
            .boot(self.clock.now(), None)
            .host_file(&self.dir.path().join("host.toml"))
            .consume(&[SAMPLE_WORK])
            .start(Quick)
            .await
            .unwrap()
    }

    async fn publish(&self) -> Place {
        let work = Draft::new(SAMPLE_WORK, json!({}));
        self.hub.publish(work).await.unwrap().place
    }

    async fn health(&self) -> serde_json::Value {
        sample_health(&self.operator, self.clock.now()).await
    }
}

/// While a former process has a message, health names the wait and its end; once the hub
/// has it back, the service goes on and health no longer says so (hgl-ai#4869).
#[tokio::test]
async fn health_names_a_message_that_a_former_process_holds_until_it_is_back() {
    let sample = Sample::new().await;
    let filters = [SAMPLE_WORK.to_owned()];
    let mut former = sample.hub.consume("sample", &filters).await.unwrap();
    let place = sample.publish().await;
    let held = former.next().await.unwrap().unwrap();
    drop(former);
    let pull = NextPull::watch(&sample.laid).await;
    let mut service = sample.start().await;
    pull.waits(&*sample.hub).await;
    let health = sample.health().await;
    assert_eq!(health["level"], "warn", "{health}");
    assert_eq!(health["detail"], waits_until(&sample.laid).await);
    drop(held);
    service
        .wait(|s| s.handled.iter().any(|h| h.0 == place))
        .await;
    let health = sample.health().await;
    assert_eq!(health["detail"], "none stuck", "{health}");
    service.stop_unless(std::future::ready(())).await;
}

/// A service as a program of its own that gets a signal in the middle of a message
/// (hgl-ai#4869).
#[cfg(unix)]
mod stopped {
    use std::path::PathBuf;
    use std::process::{ExitCode, Stdio};

    use hgl_ai_kit::UtcClock;
    use hgl_ai_kit::command::{self, Command, Done};

    use super::*;

    const WORK: &str = "evt.sample.work";
    const GO: &str = "doc.sample.go";

    /// Says that it has the message, and is done with it once [`GO`] is there.
    struct Works;

    #[async_trait]
    impl hgl_ai_kit::Unit for Works {
        async fn handle(&self, ctx: &hgl_ai_kit::Ctx, _: &Message) -> hgl_ai_kit::Handled {
            let mut go = ctx.hub.doc_watch(GO).await.unwrap();
            let began = Draft::new("evt.sample.began", json!({}));
            ctx.hub.publish(began).await.unwrap();
            go.next().await.unwrap().unwrap();
            hgl_ai_kit::Handled::Done
        }
    }

    struct Serve {
        url: String,
        seed: PathBuf,
    }

    impl Command for Serve {
        fn unit(&self) -> &str {
            "sample"
        }
        fn version(&self) -> &str {
            "v1"
        }
        fn run(&self, _: &command::Ctx) -> anyhow::Result<Done> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(async {
                let hub = NatsHub::connect(&self.url, &self.seed, Arc::new(UtcClock)).await?;
                let service = hgl_ai_kit::Service::new("sample", "v1", Arc::new(hub));
                let service = service.boot(UtcClock.now(), None).consume(&[WORK]);
                service.start(Works).await?.join().await?;
                Ok(Done::new(json!({}), ""))
            })
        }
    }

    /// The child: with `KIT_STOP` set, it is that service until it is stopped.
    #[test]
    fn kit_stop_service() {
        if let Ok(url) = std::env::var("KIT_STOP") {
            let seed = std::env::var_os("KIT_STOP_SEED").unwrap().into();
            let code = command::main(&Serve { url, seed });
            assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::SUCCESS));
        }
    }

    enum How {
        /// SIGTERM, and the message is done within the stop time.
        InTime,
        /// SIGTERM, and it is not.
        Cut,
        /// SIGKILL.
        Killed,
    }

    async fn stop(how: How) {
        use std::os::unix::fs::OpenOptionsExt as _;
        let hub = LaidOut::start(&layout(&[unit("sample", "")]), &["sample", "operator"]).await;
        let clock: Arc<dyn Clock> = Arc::new(UtcClock);
        let sample: Arc<dyn Hub> = Arc::new(hub.connect("sample", clock.clone()).await.unwrap());
        let operator = hub.connect("operator", clock.clone()).await.unwrap();
        let dir = OwnedDir::new("kit-stop").unwrap();
        let (seed, host) = (dir.path().join("seed"), dir.path().join("host.toml"));
        let mut file = std::fs::OpenOptions::new();
        let file = file.write(true).create_new(true).mode(0o600).open(&seed);
        let text = hub.credential("sample").render();
        std::io::Write::write_all(&mut file.unwrap(), text.as_bytes()).unwrap();
        let stop_for = match how {
            How::Cut => "1s",
            _ => "1h",
        };
        // A pull of the next process is out whenever health looks.
        let pull_for = match how {
            How::Killed => "30s",
            _ => "2s",
        };
        let table = format!("[kit]\nstop_for = \"{stop_for}\"\npull_for = \"{pull_for}\"\n");
        std::fs::write(&host, table).unwrap();
        let mut began = operator
            .consume("began", &["evt.sample.began".into()])
            .await
            .unwrap();
        let mut service = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["stopped::kit_stop_service", "--exact", "--nocapture"])
            .env("KIT_STOP", hub.url())
            .env("KIT_STOP_SEED", &seed)
            .env("HGL_AI_HOST_FILE", &host)
            .env("HGL_AI_LOG", "info")
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut log = BufReader::new(service.stderr.take().unwrap()).lines();
        let place = sample.publish(Draft::new(WORK, json!({}))).await;
        let place = place.unwrap().place;
        tokio::select! {
            began = began.next() => drop(began.unwrap().unwrap()),
            ended = service.wait() => panic!("the service ended first: {ended:?}"),
        }
        let pid = i32::try_from(service.id().unwrap()).unwrap();
        let signal = match how {
            How::Killed => libc::SIGKILL,
            _ => libc::SIGTERM,
        };
        // SAFETY: the child is not collected yet, so its number is still its own.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
        if !matches!(how, How::Killed) {
            loop {
                let line = log
                    .next_line()
                    .await
                    .unwrap()
                    .expect("it says that it stops");
                if line.contains("asked to stop") {
                    break;
                }
            }
        }
        if matches!(how, How::InTime) {
            sample.doc_create(GO, json!({})).await.unwrap();
        }
        // Its log is read to the end, so that it never waits to write it.
        let rest = async { while let Ok(Some(_)) = log.next_line().await {} };
        let (ended, ()) = tokio::join!(service.wait(), rest);
        assert_eq!(ended.unwrap().success(), !matches!(how, How::Killed));
        if matches!(how, How::Killed) {
            let pull = NextPull::watch(&hub).await;
            let next = hgl_ai_kit::Service::new("sample", "v1", sample.clone())
                .boot(clock.now(), None)
                .host_file(&host)
                .consume(&[WORK])
                .start(Quick)
                .await
                .unwrap();
            pull.waits(&*sample).await;
            let health = sample_health(&operator, clock.now()).await;
            assert_eq!(health["detail"], waits_until(&hub).await);
            next.stop_unless(std::future::ready(())).await;
            return;
        }
        let after = sample.publish(Draft::new(WORK, json!({}))).await;
        let next = match how {
            How::InTime => after.unwrap().place,
            _ => place,
        };
        // A pull that does not wait has it.
        let events = hub.admin().get_stream("EVT").await.unwrap();
        let consumer: async_nats::jetstream::consumer::PullConsumer =
            events.get_consumer("sample~sample").await.unwrap();
        let mut now = consumer.fetch().max_messages(1).messages().await.unwrap();
        let got = now.next().await.expect("held back").unwrap();
        assert_eq!(got.info().unwrap().stream_sequence, next.seq);
    }

    #[tokio::test]
    async fn at_sigterm_a_message_that_is_done_in_time_is_finished() {
        stop(How::InTime).await;
    }

    #[tokio::test]
    async fn at_sigterm_a_message_that_is_not_done_in_time_is_there_for_the_next() {
        stop(How::Cut).await;
    }

    #[tokio::test]
    async fn after_a_kill_health_names_the_wait_for_the_message() {
        stop(How::Killed).await;
    }
}
