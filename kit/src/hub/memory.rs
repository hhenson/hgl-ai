//! The hub in memory: the same trait with no process and no real time, for the unit tier.
//!
//! v2's `FakeBus` (`crates/roles/src/fake.rs`) with its interface written anew to the
//! trait: its queues, its redelivery after `nak` (on the hub's clock in place of paused
//! Tokio time), its record of every ack, nak, term and in-progress, the ids it has sent
//! (`sent_ids`, `sent_id_calls`) and the revisions it keeps for each key
//! (`build_entries`). Its fault switches for release notices, trees and builds stay with
//! the bridge.
//!
//! One [`MemoryHub`] is the server; [`MemoryHub::connect`] gives a [`Hub`] for one
//! identity. Rights follow the names, as on the hub on NATS (`contracts/README.md`):
//! an identity's unit is its first token, so `bridge.host-a` is of `bridge`; it
//! publishes `evt.<unit>.>`, writes `doc.<unit>.>`, takes and answers `req.<unit>.>`,
//! and nothing else but what [`MemoryHub::grant`] adds, such as `note.>` for a unit that
//! writes a note. A request is sent only by the units that a [`MemoryHub::only`] row
//! names for it, and by a bridge only for a role that the row names where it names
//! roles; [`MemoryHub::rights`] reads both from a `hub.toml`, and the operator's
//! identity from the common one. A grant, a row and a limit name units: a declared unit
//! is its declared identity, not a connection of its name. Reading is open until
//! [`MemoryHub::reads`] limits an identity to what its `unit.toml` consumes, and what
//! it names of its own: the player does that for the unit under test, and records each
//! read refused ([`MemoryHub::refused_reads`]).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::watch;

use crate::clock::{Clock, ScriptedClock, Time, whole_second_up};
use crate::hub::held::{HeldCopy, Source};
use crate::hub::nats::{ACK_WAIT, bucket, check_doc, check_under};
use crate::hub::{
    Acker, Answer, Deliveries, Delivery, Doc, DocWrite, Draft, EVENTS, EventStep, EventsFence,
    ExpectedTail, HOST_PREFIX, Held, Hub, HubError, Malformed, Message, NOTES, NoteInbox,
    NoteTarget, Place, ReplyTarget, ReplyWrite, Result, Revision, Revisions, Seat, SendReceipt,
    StreamState, another_request, binding, bucket_made_again, check_durable, check_event_filters,
    check_inbox_filters, check_limit, check_message_stream, check_name, check_reader,
    control_inbox_filters, covers, event_step, expiring_control_filters, expiring_note_filters,
    first_after, gap_before, is_host, is_reply_to, is_seat, is_token, matches, needs_host,
    reply_kind, stream_and_subject, unit_of,
};
use crate::testing::layout::DUPLICATE_WINDOW;

/// The stream that keeps requests until their unit takes them.
pub const REQUESTS: &str = "REQ";

/// The unit whose asks are of a role (`file.hub.v1`, a request's `roles`).
const BRIDGE: &str = "bridge";

/// The unit that a row names for the operator's command line (`file.hub.v1`).
const OPERATOR: &str = "operator";

fn stream_of(subject: &str) -> Option<&'static str> {
    match subject.split('.').next()? {
        "evt" => Some(EVENTS),
        "note" => Some(NOTES),
        "req" | HOST_PREFIX => Some(REQUESTS),
        _ => None,
    }
}

/// Whether a call can take a cut of this name: the forms of each `take_cut`.
fn is_cut(name: &str) -> bool {
    // A reply is named by the subject that its request is stored on. Neither
    // [`MemoryHub::inject`] nor [`MemoryHub::unit`] checks its text, so a unit is any token
    // and its rest any text, a colon included.
    if let Some(of) = name.strip_prefix("reply.") {
        return of.split_once('.').is_some_and(|(unit, _)| !unit.is_empty());
    }
    if let Some((point, of)) = name.split_once(':') {
        return match point {
            "ack" => of.split_once('/').is_some_and(|(stream, seq)| {
                [EVENTS, NOTES, REQUESTS].contains(&stream)
                    && seq
                        .parse::<u64>()
                        .is_ok_and(|n| n > 0 && n.to_string() == seq)
            }),
            "reader" => of.split_once('/').is_some_and(|(stream, consumer)| {
                let parts = consumer.split_once('~');
                parts.is_some_and(|(identity, durable)| {
                    let identity = identity.replace('+', ".");
                    check_reader(&identity, durable, stream).is_ok()
                        && super::nats::consumer_name(&identity, durable) == consumer
                })
            }),
            "stream" => {
                let unit = of.strip_prefix("KV_doc_");
                of == EVENTS || unit.is_some_and(is_token)
            }
            "newest" => check_under(of).is_ok(),
            _ => false,
        };
    }
    match name.split('.').next() {
        Some("doc") => check_doc(name).is_ok(),
        Some("note") => name
            .strip_prefix("note.")
            .is_some_and(|seat| is_seat(seat) || Seat::from_key(seat).is_ok()),
        Some(kind @ ("evt" | "req")) => check_name(kind, name).is_ok(),
        _ => false,
    }
}

/// What a reader did with one delivery: v2's `Ev`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ev {
    Ack,
    Nak(Duration),
    Term,
    Progress,
}

/// One message as the hub stored it.
#[derive(Debug, Clone)]
pub struct Stored {
    pub subject: String,
    pub place: Place,
    pub accepted_at: Time,
    pub bytes: Vec<u8>,
    /// The identity that published it; `None`, given by [`MemoryHub::inject`].
    pub by: Option<String>,
    /// Original REQ sequence of a passed request.
    origin: Option<u64>,
    /// Original REQ acceptance time of a passed request.
    origin_accepted_at: Option<Time>,
    /// Arrival across the streams, for a consumer of more than one.
    order: u64,
}

impl Stored {
    pub fn decode(&self) -> std::result::Result<Message, Malformed> {
        let place = self.place.clone().with_accepted_at(self.accepted_at);
        Message::decode_on(&self.subject, &self.bytes, place)
            .map(|mut m| {
                m.env.origin = self.origin;
                m.env.origin_accepted_at = self.origin_accepted_at;
                m
            })
            .map_err(|reason| Malformed {
                subject: self.subject.clone(),
                place: self.place.clone(),
                bytes: self.bytes.clone(),
                reason,
            })
    }
}

/// One write of a document, as the hub keeps it: each key's revisions.
#[derive(Debug, Clone, PartialEq)]
pub struct Write {
    pub name: String,
    pub value: Value,
    pub revision: Revision,
    pub created: Time,
    pub writer: String,
}

/// A durable that a unit has open to read notes by ([`MemoryHub::note_readers`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct NoteReader {
    /// The identity and its durable name.
    consumer: String,
    /// The creation time of this durable's NOTE reader.
    created: Time,
    /// Those of notes of its open streams.
    pub filters: Vec<String>,
}

struct Reader {
    created: Time,
    filters: Vec<String>,
    initial_floor: u64,
    /// Last sequence delivered, preserved through filter changes and redelivery.
    through: u64,
    /// The inactivity limit of a reader of notes, zero for none. It ends by the timer of
    /// nats-server 2.15.3 ([`Consumer::over`]).
    idle: Duration,
    /// When it was made, a pull of it ended or, where `acks_count`, a delivery was answered.
    active: Time,
    /// When its timer looks at it next.
    check: Time,
    /// It was made with a limit. The hub on NATS takes an answer to a delivery as activity
    /// only then: it asks once, as it starts to read them (`processInboundAcks`), so a
    /// limit that is set later does not change it until the hub starts again.
    acks_count: bool,
}

impl Reader {
    /// The hub starts its timer again only where the limit is another.
    fn limit(&mut self, idle: Duration, now: Time) {
        if self.idle != idle {
            (self.idle, self.check) = (idle, after(now, idle));
        }
    }
}

/// `time` and `by`, or the last time that there is.
fn after(time: Time, by: Duration) -> Time {
    let by = chrono::Duration::from_std(by).ok();
    let sum = by.and_then(|by| time.checked_add_signed(by));
    sum.unwrap_or(Time::MAX_UTC)
}

/// A NOTE delivery with no final answer, as the hub on NATS times it.
struct Pending {
    /// When it was given, or its wait for an answer began again.
    since: Time,
    /// It waits to be given again.
    queued: bool,
}

impl Pending {
    /// Once its wait is over it is queued, and its time begins again, once.
    fn lapse(&mut self, now: Time) {
        if !self.queued && now >= self.since + ACK_WAIT {
            (self.since, self.queued) = (self.since + ACK_WAIT, true);
        }
    }
}

struct RecordedEvent {
    consumer: String,
    reader_created: Option<Time>,
    order: u64,
    event: Ev,
}

#[derive(Default)]
struct Consumer {
    readers: HashMap<&'static str, Reader>,
    note_filters: Vec<String>,
    /// The note filters of each stream of it that a reader holds, where it has any. The
    /// durable's own, `note_filters`, outlive its streams.
    open_notes: Vec<Vec<String>>,
    // All outstanding NOTE orders, including returns and deliveries from
    // previous filters. Events on the same durable have a separate floor.
    pending_notes: BTreeMap<u64, Pending>,
    /// The pulls of notes under way: the streams that somebody waits on. One that is open
    /// and that nobody asks for its next note pulls nothing. A wait that was begun and is
    /// neither over nor dropped counts as one that goes on.
    pulls: usize,
    acked: HashSet<u64>,
    taken: HashSet<u64>,
    delivered: HashMap<u64, u64>,
    /// Delivery counts for deleted NOTE readers, keyed by creation time and message order.
    past_note_deliveries: HashMap<(Time, u64), u64>,
}

impl Consumer {
    /// Whether the inactivity limit of its reader of notes has ended it by `now`: each look
    /// of the timer until then, as `deleteNotActive` of nats-server 2.15.3 does it.
    fn over(&mut self, now: Time) -> bool {
        let Some(reader) = self.readers.get_mut(NOTES) else {
            return false;
        };
        while !reader.idle.is_zero() && reader.check <= now {
            if self.pulls > 0 {
                reader.check = after(now, reader.idle);
                return false;
            }
            let at = reader.check;
            let mut from = reader.active;
            if after(from, reader.idle) <= at {
                // Each delivery with no answer holds it for its wait.
                for pending in self.pending_notes.values_mut() {
                    pending.lapse(at);
                    from = from.max(pending.since + ACK_WAIT);
                }
            }
            let next = after(from, reader.idle);
            if next <= at {
                return true;
            }
            reader.check = next;
        }
        false
    }

    /// Outstanding deliveries survive a filter change. Only new deliveries
    /// must match the current filters and be ahead of the stream cursor.
    fn waiting(&self, reader: &Reader, m: &Stored) -> bool {
        !self.acked.contains(&m.order)
            && (self.delivered.contains_key(&m.order)
                || (m.place.seq > reader.through
                    && reader.filters.iter().any(|f| matches(f, &m.subject))))
    }
}

/// The reply that a subject holds, and what it says of its request.
#[derive(Clone)]
struct KeptReply {
    /// The sequence of the request. An older program does not write it.
    seq: Option<u64>,
    binding: String,
    reply: Message,
}

#[derive(Default)]
struct State {
    order: u64,
    places: HashMap<&'static str, u64>,
    messages: Vec<Stored>,
    /// (stream, seq) → order, also of a record since removed: a settlement outlives it.
    orders: HashMap<(&'static str, u64), u64>,
    /// Saved reply targets still name their original request after it leaves REQ.
    removed_reply_routes: HashMap<Place, (ReplyTarget, String)>,
    /// (stream, id) → (place, order): of a request, once for an id; of an event or a note,
    /// the first of an id, which a fetch finds.
    ids: HashMap<(&'static str, String), (Place, u64)>,
    /// (stream, id) → the last record stored under an id, and when: another one is a
    /// duplicate of it for [`DUPLICATE_WINDOW`].
    once: HashMap<(&'static str, String), (Place, u64, Time)>,
    /// Every publish, note and request attempt (subject, id), in call order.
    sent_calls: Vec<(String, String)>,
    last_reader: Option<Time>,
    consumers: HashMap<String, Consumer>,
    /// By which consumer, too: each settles a message for itself alone. By the message's
    /// order: another stream of the name gives its place again.
    events: Vec<RecordedEvent>,
    replies: HashMap<String, KeptReply>,
    /// [`MemoryHub::keep_receipts`].
    receipts: bool,
    /// [`MemoryHub::reply_age`]; defaults to [`DUPLICATE_WINDOW`].
    reply_age: Option<Duration>,
    /// Every reply sent, with its subject, taken or not.
    answered: Vec<(String, Message)>,
    reply_seq: u64,
    /// Bucket (unit) → its last revision.
    buckets: HashMap<String, u64>,
    /// Each stream made again, and when.
    remade: HashMap<String, Time>,
    /// Positions in writes of each live value and each key's most recent purge.
    docs: BTreeMap<String, usize>,
    purged: HashMap<String, usize>,
    /// Position in writes of the oldest record of a key that the bucket can still hold. Unlike
    /// `purged` it keeps a deletion marker.
    kept: HashMap<String, usize>,
    /// Watch log. A purge consumes a bucket sequence but leaves no live revision.
    writes: Vec<Write>,
    /// The name and the value of each of them, in bytes.
    sizes: Vec<u64>,
    /// Stream → its bytes as a test sets them.
    weights: HashMap<String, u64>,
    grants: Vec<(String, String)>,
    /// A request's filter, its senders, and the roles that may ask where it names them.
    only: Vec<(String, Vec<String>, Option<Vec<String>>)>,
    /// Each unit that a `hub.toml` declares: its identity, and whether it is per host.
    units: Vec<(String, String, bool)>,
    /// The names whose write fails, after how many more of them: as where a reader stops.
    cuts: Vec<(String, usize)>,
    gates: Vec<(String, Gate)>,
    /// The filters that an identity or unit is limited to read, beyond its own names.
    reads: Vec<(String, Vec<String>)>,
    /// The filter that an `access` row of a unit adds to such a limit. It limits nothing by
    /// itself.
    row_reads: Vec<(String, String)>,
    /// Per-unit operation grants, kept out of the general subject filters.
    row_services: HashMap<String, Vec<String>>,
    /// Each read refused: the identity and the name or filter.
    refused: Vec<(String, String)>,
    /// The units that take their requests here, where they are limited.
    answerers: Option<Vec<String>>,
    /// Each request that no unit here takes: the identity and the subject.
    unrouted: Vec<(String, String)>,
}

/// A point where the hub holds one call until a test opens it: `get:<doc>`, after the
/// read and before it returns; `keys:<prefix>`, after listing and before returning;
/// `create:<doc>` and `put:<doc>`, a first write and an
/// update before it is written, and
/// `wrote:<doc>`, after it is written and before it returns;
/// `answer:<reply subject>`, a reply before it is stored;
/// `stream:<stream>`, before a read of [`Hub::stream_state`];
/// `newest:<prefix>`, before a held set ([`Hub::doc_hold`]) looks at the hub;
/// `ack:<stream>/<seq>`, before the delivery is acknowledged;
/// `nak:<stream>/<seq>`, before the delivery is returned;
/// `term:<stream>/<seq>`, before the delivery is settled.
#[derive(Clone, Default)]
pub struct Gate(Arc<(watch::Sender<bool>, tokio::sync::Notify)>);

impl Gate {
    /// Once a call is held at it.
    pub async fn reached(&self) {
        let mut rx = self.0.0.subscribe();
        drop(rx.wait_for(|held| *held).await);
    }

    /// Let the call that it holds go on.
    pub fn open(&self) {
        self.0.1.notify_one();
    }
}

impl State {
    /// The keys, records and bytes that `stream` holds, as [`StreamState`] has them.
    fn held_by(&self, stream: &str) -> (u64, u64, u64) {
        let mut keys: HashMap<&str, u64> = HashMap::new();
        let (mut messages, mut bytes) = (0, 0);
        let Some(unit) = stream.strip_prefix("KV_doc_") else {
            for m in self.messages.iter().filter(|m| m.place.stream == stream) {
                *keys.entry(&m.subject).or_default() += 1;
                messages += 1;
                bytes += (m.subject.len() + m.bytes.len()) as u64;
            }
            return (keys.len() as u64, messages, bytes);
        };
        let prefix = format!("doc.{unit}.");
        for (i, w) in self.writes.iter().enumerate().rev() {
            if !w.name.starts_with(&prefix) || self.kept.get(&w.name).is_some_and(|&from| i < from)
            {
                continue;
            }
            let revisions = keys.entry(&w.name).or_default();
            if *revisions < super::nats::HISTORY as u64 {
                *revisions += 1;
                messages += 1;
                bytes += self.sizes[i];
            }
        }
        (keys.len() as u64, messages, bytes)
    }

    // A late action on a delivery must not affect a replacement reader.
    fn current_reader(&self, consumer: &str, reader: Option<(&str, Time)>) -> bool {
        reader.is_none_or(|(stream, created)| {
            self.consumers
                .get(consumer)
                .and_then(|c| c.readers.get(stream))
                .is_some_and(|r| r.created == created)
        })
    }

    fn store(
        &mut self,
        subject: &str,
        bytes: Vec<u8>,
        stream: &'static str,
        by: Option<&str>,
        accepted_at: Time,
        origin: (Option<u64>, Option<Time>),
    ) -> Stored {
        self.order += 1;
        let seq = self.places.entry(stream).or_default();
        *seq += 1;
        let stored = Stored {
            subject: subject.to_owned(),
            place: Place::new(stream, *seq),
            accepted_at,
            bytes,
            by: by.map(str::to_owned),
            order: self.order,
            origin: origin.0,
            origin_accepted_at: origin.1,
        };
        self.orders.insert((stream, stored.place.seq), self.order);
        self.messages.push(stored.clone());
        stored
    }

    fn reply_window(&self) -> Duration {
        self.reply_age.unwrap_or(DUPLICATE_WINDOW)
    }

    /// The record that another one of its id, stored at `now`, is a duplicate of.
    fn known(&self, key: &(&'static str, String), now: Time) -> Option<(Place, u64)> {
        let (place, order, at) = self.once.get(key)?;
        let window = match key.0 {
            REQUESTS => self.reply_window(),
            _ => DUPLICATE_WINDOW,
        };
        (now < *at + window).then(|| (place.clone(), *order))
    }

    /// With receipts, REPLY ages from the write of the reply, independently of REQ.
    /// Without, neither a request's id nor its reply ends.
    fn live_reply(&mut self, subject: &str, now: Time) -> Option<&KeptReply> {
        let window = self.reply_window();
        if self.receipts
            && self
                .replies
                .get(subject)
                .and_then(|kept| kept.reply.accepted_at())
                .is_some_and(|at| now >= at + window)
        {
            self.replies.remove(subject);
        }
        self.replies.get(subject)
    }

    /// By the sequence and the id alone, as JetStream has it: it does not compare when the
    /// stream was made.
    fn ends_at(&self, expected: &ExpectedTail) -> bool {
        let seq = self.places.get(EVENTS).copied().unwrap_or_default();
        let last = || {
            let mut held = self.messages.iter().rev();
            held.find(|m| m.place.stream == EVENTS && m.place.seq == seq)
        };
        seq == expected.seq
            && expected
                .id
                .as_ref()
                .is_none_or(|id| last().is_some_and(|m| m.decode().is_ok_and(|m| m.env.id == *id)))
    }

    fn keep_id(&mut self, key: (&'static str, String), stored: &Stored) {
        let (place, order) = (stored.place.clone(), stored.order);
        let first = self.ids.entry(key.clone());
        first.or_insert((place.clone(), order));
        self.once.insert(key, (place, order, stored.accepted_at));
    }

    // A mixed durable has a separate JetStream consumer on each stream.
    // An update sets the inactivity limit of the notes' one to `idle`, as on NATS.
    // `since` is where a new one of the events starts.
    fn open_readers(
        &mut self,
        name: &str,
        filters: &[String],
        idle: Duration,
        now: Time,
        update: bool,
        since: Option<Time>,
    ) {
        let c = self.consumers.entry(name.to_owned()).or_default();
        for stream in [EVENTS, NOTES] {
            if !update && c.readers.contains_key(stream) {
                continue;
            }
            let selected: Vec<_> = filters
                .iter()
                .filter(|f| stream_of(f) == Some(stream))
                .cloned()
                .collect();
            if selected.is_empty() {
                continue;
            }
            if stream == NOTES {
                c.note_filters.clone_from(&selected);
            }
            let reader = c.readers.entry(stream).or_insert_with(|| {
                // Even a stopped scripted clock distinguishes a replacement.
                let created = self
                    .last_reader
                    .map_or(now, |last| now.max(last + chrono::Duration::nanoseconds(1)));
                self.last_reader = Some(created);
                let initial_floor = self
                    .messages
                    .iter()
                    .find(|m| {
                        m.place.stream == stream
                            && (stream != EVENTS || since.is_none_or(|t| m.accepted_at >= t))
                    })
                    .map_or_else(
                        || self.places.get(stream).copied().unwrap_or_default(),
                        |m| m.place.seq - 1,
                    );
                Reader {
                    created,
                    filters: Vec::new(),
                    initial_floor,
                    through: initial_floor,
                    idle: Duration::ZERO,
                    active: now,
                    check: now,
                    acks_count: stream == NOTES && !idle.is_zero(),
                }
            });
            reader.filters = selected;
            if stream == NOTES {
                reader.limit(idle, now);
            }
        }
    }

    /// Delete one durable of the consumer `name`, leaving the messages.
    fn remove_reader(&mut self, name: &str, stream: &str) {
        let Some(c) = self.consumers.get_mut(name) else {
            return;
        };
        let Some(reader) = c.readers.remove(stream) else {
            return;
        };
        for ((s, _), order) in &self.orders {
            if *s == stream {
                c.acked.remove(order);
                c.taken.remove(order);
                let delivered = c.delivered.remove(order);
                if stream == NOTES
                    && let Some(count) = delivered
                {
                    c.past_note_deliveries
                        .insert((reader.created, *order), count);
                }
            }
        }
        if stream == NOTES {
            c.note_filters.clear();
            c.pending_notes.clear();
        }
    }

    /// Delete each note reader whose inactivity limit has passed.
    fn expire(&mut self, clock: &dyn Clock) {
        let limited = |c: &Consumer| c.readers.get(NOTES).is_some_and(|r| !r.idle.is_zero());
        // The clock is read only where a reader can end.
        if !self.consumers.values().any(limited) {
            return;
        }
        let now = clock.now();
        let over: Vec<String> = (self.consumers.iter_mut())
            .filter_map(|(name, c)| c.over(now).then(|| name.clone()))
            .collect();
        for name in over {
            self.remove_reader(&name, NOTES);
        }
    }

    /// An answer to the delivery of the note `order` moves the time of the delivery, and can be
    /// activity of its note reader.
    fn answered_note(&mut self, consumer: &str, order: u64, event: &Ev, now: Time) {
        let Some(c) = self.consumers.get_mut(consumer) else {
            return;
        };
        if let Some(reader) = c.readers.get_mut(NOTES)
            && reader.acks_count
        {
            (reader.active, reader.check) = (now, after(now, reader.idle));
        }
        let Some(pending) = c.pending_notes.get_mut(&order) else {
            return;
        };
        pending.lapse(now);
        match event {
            Ev::Progress => pending.since = now,
            Ev::Nak(delay) if delay.is_zero() => pending.queued = true,
            Ev::Nak(delay) => {
                let delay = chrono::Duration::from_std(*delay).ok();
                let due = delay.and_then(|delay| now.checked_add_signed(delay));
                pending.since = due.unwrap_or(now) - ACK_WAIT;
                pending.queued = false;
            }
            Ev::Ack | Ev::Term => {}
        }
    }

    /// What each consumer did with the message at `place` of the stream as it is now.
    fn events_at(&self, place: &Place) -> impl Iterator<Item = &RecordedEvent> {
        let order = self
            .orders
            .get(&(place.stream.as_str(), place.seq))
            .copied();
        self.events.iter().filter(move |e| Some(e.order) == order)
    }

    /// The unit of an identity: as a `hub.toml` declares it, `<identity>`, and per host
    /// `<identity>.<host>`. Undeclared, an identity of one token that names no declared
    /// unit is its own unit.
    fn unit(&self, identity: &str) -> Option<String> {
        let of = |id: &str, per_host: bool| {
            (!per_host && identity == id)
                || (per_host
                    && identity
                        .strip_prefix(id)
                        .and_then(|h| h.strip_prefix('.'))
                        .is_some_and(is_host))
        };
        match self
            .units
            .iter()
            .find(|(_, id, per_host)| of(id, *per_host))
        {
            Some((unit, ..)) => Some(unit.clone()),
            None => (!identity.contains('.') && !self.units.iter().any(|(u, ..)| u == identity))
                .then(|| identity.to_owned()),
        }
    }

    /// `who`, a unit in a grant, a row or a limit, names `identity`: its unit, as the
    /// declared units resolve it.
    fn names(&self, who: &str, identity: &str) -> bool {
        self.unit(identity).as_deref() == Some(who)
    }

    fn may_write(&self, identity: &str, subject: &str) -> bool {
        (unit_of(subject).is_some() && unit_of(subject) == self.unit(identity).as_deref())
            || self
                .grants
                .iter()
                .any(|(who, filter)| self.names(who, identity) && matches(filter, subject))
    }

    /// A request: only from the senders that a row for it names; from a bridge, also of
    /// a role that it names where it names roles (`file.hub.v1`). No row is no one.
    fn may_ask(&self, identity: &str, subject: &str, role: Option<&str>) -> bool {
        let bridge = self.unit(identity).as_deref() == Some(BRIDGE);
        let mut rows = self
            .only
            .iter()
            .filter(|(filter, ..)| matches(filter, subject))
            .peekable();
        rows.peek().is_some()
            && rows.all(|(_, senders, roles)| {
                senders.iter().any(|s| self.names(s, identity))
                    && (!bridge
                        || roles
                            .as_ref()
                            .is_none_or(|r| role.is_some_and(|role| r.iter().any(|x| x == role))))
            })
    }

    /// The filters that `identity` is limited to read, its rows' too, beyond its own names;
    /// `None`: no limit names it.
    fn limits(&self, identity: &str) -> Option<Vec<&str>> {
        let limited = (self.reads.iter()).any(|(who, _)| self.names(who, identity));
        limited.then(|| {
            let own = self
                .reads
                .iter()
                .flat_map(|(who, fs)| fs.iter().map(move |f| (who, f)));
            let rows = self.row_reads.iter().map(|(who, f)| (who, f));
            own.chain(rows)
                .filter(|(who, _)| self.names(who, identity))
                .map(|(_, f)| f.as_str())
                .collect()
        })
    }

    /// The subject of the message that `stream` holds with the id `id`, and the message where
    /// it can be read. An id outlives its message ([`MemoryHub::remove`]).
    fn held(&self, stream: &'static str, id: &str) -> Option<(String, Option<Message>)> {
        let (_, order) = self.ids.get(&(stream, id.to_owned()))?;
        let m = self.messages.iter().find(|m| m.order == *order)?;
        Some((m.subject.clone(), m.decode().ok()))
    }

    fn reads_notes(&self, identity: &str) -> bool {
        let limits = self.limits(identity);
        limits.is_none_or(|l| l.iter().any(|f| f.starts_with("note.")))
    }

    /// A read of `wanted`, a name or a filter: open to an identity that no limit names;
    /// else to its own unit's names and what its limits cover. A refusal is kept,
    /// but not of the kit's own watch: what the unit reads is what its tests judge.
    /// `reported` is what a refusal names, where it is not what is checked.
    fn may_read(&mut self, identity: &str, wanted: &str, reported: &str) -> bool {
        let open = self.limits(identity).is_none_or(|limits| {
            unit_of(wanted).is_some_and(|u| self.unit(identity).as_deref() == Some(u))
                || limits.iter().any(|f| covers(f, wanted))
        });
        if !open && super::KIT_WATCH.try_with(|()| ()).is_err() {
            let refusal = (identity.to_owned(), reported.to_owned());
            if !self.refused.contains(&refusal) {
                self.refused.push(refusal);
            }
        }
        open
    }

    fn denied(identity: &str, subject: &str) -> HubError {
        HubError::Denied {
            subject: subject.to_owned(),
            who: identity.to_owned(),
        }
    }
}

/// The hub in memory.
#[derive(Clone)]
pub struct MemoryHub {
    state: Arc<Mutex<State>>,
    changed: Arc<watch::Sender<u64>>,
    clock: Arc<dyn Clock>,
    /// When each stream was made that [`MemoryHub::remake_stream`] did not make again.
    since: Time,
}

impl MemoryHub {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            since: clock.now(),
            state: Arc::default(),
            changed: Arc::new(watch::Sender::new(0)),
            clock,
        }
    }

    /// A hub on a [`ScriptedClock`] at its epoch, and the clock.
    pub fn scripted() -> (Self, ScriptedClock) {
        let clock = ScriptedClock::at_epoch();
        (Self::new(Arc::new(clock.clone())), clock)
    }

    /// Hold requests and replies as JetStream does: an id for its window, also once the
    /// request is settled, and a reply for its age. The tests of the units ask again past
    /// both, and a unit is given a settled request as a new one.
    pub(crate) fn keep_receipts(&self) {
        self.lock().receipts = true;
    }

    /// How long `REQ` knows a repeated request and `REPLY` keeps a reply when receipts are
    /// kept (`reply_age_seconds` on an installed hub). Defaults to [`DUPLICATE_WINDOW`].
    #[cfg(test)]
    pub(crate) fn reply_age(&self, age: Duration) {
        self.lock().reply_age = Some(age);
    }

    /// Connect as `identity`.
    pub fn connect(&self, identity: &str) -> MemoryClient {
        let host = self.lock().units.iter().find_map(|(_, id, per_host)| {
            let h = identity.strip_prefix(id)?.strip_prefix('.')?;
            (*per_host && is_host(h)).then(|| h.to_owned())
        });
        MemoryClient {
            hub: self.clone(),
            identity: identity.to_owned(),
            host,
            playing: false,
            timing: crate::settings::Timing::default(),
        }
    }

    /// Let the unit `who` publish or write what `filter` matches, beyond its own names:
    /// the bridges and `evt.roles.>`, a unit that writes a note. An undeclared identity of
    /// one token is its own unit.
    pub fn grant(&self, who: &str, filter: &str) {
        self.lock().grants.push((who.to_owned(), filter.to_owned()));
    }

    /// Accept a request that `filter` matches only from `senders`, units, or `operator`
    /// for the operator's identity. A request that no row matches is sent by no one.
    pub fn only(&self, filter: &str, senders: &[&str]) {
        let senders = senders.iter().map(|s| (*s).to_owned()).collect();
        self.lock().only.push((filter.to_owned(), senders, None));
    }

    /// Limit what the unit `who` reads to what `filters` cover: event
    /// subjects, notes, and documents as `doc.<unit>.<contract>.>`; and what its own unit
    /// names (`evt.<unit>.>`, `doc.<unit>.>`). Another read is refused and kept
    /// ([`Self::refused_reads`]). One that no limit names reads anything.
    pub fn reads(&self, who: &str, filters: &[String]) {
        self.lock().reads.push((who.to_owned(), filters.to_vec()));
    }

    /// Forget every document, so that the next case starts with none, as a hub of its
    /// own would. Revisions go on rising, and what was written stays in [`Self::writes`].
    pub fn drop_docs(&self) {
        self.lock().docs.clear();
    }

    /// Each read that a limit refused: the identity and the name or filter, once each. The
    /// kit's own watch of the timing rules is none.
    pub fn refused_reads(&self) -> Vec<(String, String)> {
        self.lock().refused.clone()
    }

    /// Declare `unit`'s hub identity, one for each host where `per_host`.
    pub fn unit(&self, unit: &str, identity: &str, per_host: bool) {
        let row = (unit.to_owned(), identity.to_owned(), per_host);
        self.lock().units.push(row);
    }

    /// The write of the document, subject, reply kind or `ack:<place>` after `after`
    /// more of them fails, as
    /// the hub's going away would: where a test stops a unit between two of its writes.
    /// A subject is that of an event, a note (`note.<seat>`) or a request, which is
    /// `req.<unit>.<name>` also where it goes to one host.
    /// `ack:<place>` is of a delivery given back (`nak`) too.
    /// `reader:EVT/state~state` fails a read of that durable's state.
    /// `stream:<stream>` is a read of [`Hub::stream_state`], as `stream:KV_doc_rules`, and
    /// `newest:<prefix>` one of a held set, as `newest:doc.state.task.`.
    ///
    /// # Panics
    /// Where no call can take `name`: such a cut would interrupt nothing, and its test
    /// would pass without its case. A case with no interruption makes no cut.
    #[track_caller]
    pub fn cut(&self, name: &str, after: usize) {
        assert!(is_cut(name), "no call takes a cut at {name:?}");
        self.lock().cuts.push((name.to_owned(), after));
    }

    /// From now on [`Hub::stream_state`] gives `stream` these bytes, whatever it holds: a
    /// bucket of many gigabytes, for a test.
    pub fn weigh(&self, stream: &str, bytes: u64) {
        self.lock().weights.insert(stream.to_owned(), bytes);
    }

    /// Hold the next call at `point` (see [`Gate`]) until the gate is opened.
    /// `publish:<subject>` pauses an event publish before storage.
    pub fn gate(&self, point: &str) -> Gate {
        let gate = Gate::default();
        self.lock().gates.push((point.to_owned(), gate.clone()));
        gate
    }

    async fn pass(&self, point: &str) {
        let gate = {
            let mut state = self.lock();
            let at = state.gates.iter().position(|(p, _)| p == point);
            at.map(|i| state.gates.remove(i).1)
        };
        if let Some(gate) = gate {
            gate.0.0.send_replace(true);
            gate.0.1.notified().await;
        }
    }

    fn take_cut(&self, name: &str) -> Result<()> {
        let mut state = self.lock();
        let Some(i) = state.cuts.iter().position(|(c, _)| c == name) else {
            return Ok(());
        };
        if state.cuts[i].1 > 0 {
            state.cuts[i].1 -= 1;
            return Ok(());
        }
        state.cuts.remove(i);
        Err(HubError::Unreachable {
            url: "memory".into(),
            reason: format!("cut at {name}"),
        })
    }

    /// The identity that `unit` connects as: as declared, and on `host` where it runs on
    /// each host; undeclared, its name.
    pub fn identity_of(&self, unit: &str, host: &str) -> String {
        match self.lock().units.iter().find(|(u, ..)| u == unit) {
            Some((_, id, true)) => format!("{id}.{host}"),
            Some((_, id, false)) => id.clone(),
            None => unit.to_owned(),
        }
    }

    /// The unit of `identity`, as the declared units name it.
    pub fn unit_of(&self, identity: &str) -> Option<String> {
        self.lock().unit(identity)
    }

    /// The rights of one `hub.toml` read as JSON (`file.hub.v1`): its unit's identity, or
    /// the operator's, each `request` row, and each `access` row that writes a subject.
    /// Whole streams and buckets add subject filters to [`Self::reads`]. Keep
    /// narrower rights by operation: a get or a stream's state grants no consumer.
    pub fn rights(&self, hub_toml: &Value) {
        use crate::testing::layout::{Access, Target};

        let who = hub_toml["unit"].as_str();
        if let (Some(unit), Some(identity)) = (who, hub_toml["identity"].as_str()) {
            self.unit(unit, identity, hub_toml["per_host"] == true);
        }
        if let Some(identity) = hub_toml["operator"].as_str() {
            self.unit(OPERATOR, identity, false);
        }
        let strings = |v: &Value| -> Option<Vec<String>> {
            let v = v.as_array()?.iter().filter_map(Value::as_str);
            Some(v.map(str::to_owned).collect())
        };
        for row in hub_toml["request"].as_array().into_iter().flatten() {
            if let Some(name) = row["name"].as_str() {
                let senders = strings(&row["senders"]).unwrap_or_default();
                let row = (name.to_owned(), senders, strings(&row["roles"]));
                self.lock().only.push(row);
            }
        }
        for row in hub_toml["access"].as_array().into_iter().flatten() {
            let writes = row["access"].as_str().is_some_and(|a| a.contains('w'));
            if let (Some(who), Some(subject), true) =
                (who, row["target"]["subject"].as_str(), writes)
            {
                self.grant(who, subject);
            }
            let reads = row["access"].as_str().is_some_and(|a| a.contains('r'));
            let (Some(who), true, Ok(target)) = (who, reads, Target::deserialize(&row["target"]))
            else {
                continue;
            };
            let filter = match &target {
                Target::Stream { stream } if stream == EVENTS => Some("evt.>".to_owned()),
                Target::Stream { stream } if stream == NOTES => Some("note.>".to_owned()),
                Target::Keys { bucket, keys } if keys == ">" => {
                    bucket.strip_prefix("doc_").map(|u| format!("doc.{u}.>"))
                }
                _ => None,
            };
            let mut state = self.lock();
            if let Some(filter) = filter {
                state.row_reads.push((who.to_owned(), filter));
            } else {
                let grants = state.row_services.entry(who.to_owned()).or_default();
                grants.extend(target.services(Access::R).into_iter().map(|s| s.subject));
                if let Target::Canary { bucket } = target {
                    grants.push(format!("canary.{bucket}"));
                }
            }
        }
    }

    /// Store raw bytes on `subject` as if a sender had published them, checking nothing:
    /// how the player gives a unit an example, `bad` ones included. Index the first
    /// readable envelope for each event or note id. Delivery and fetch check the subject.
    pub fn inject(&self, subject: &str, bytes: Vec<u8>) -> Place {
        let stream = stream_of(subject).expect("evt., note. or req.");
        let place = {
            let mut state = self.lock();
            let stored = state.store(subject, bytes, stream, None, self.clock.now(), (None, None));
            if stream != REQUESTS
                && let Ok(m) = Message::decode(&stored.bytes, stored.place.clone())
            {
                let key = (stream, m.env.id);
                // It is no other of an id that the hub still knows.
                let known = state.known(&key, stored.accepted_at).is_some();
                if !known {
                    state.keep_id(key, &stored);
                }
            }
            stored.place
        };
        self.bump();
        place
    }

    /// Store a request on `subject` under duplicate key `msg_id`, with no original
    /// sequence or acceptance time (e.g. a pass from an older router).
    pub fn inject_request_with_id(
        &self,
        subject: &str,
        id: &str,
        msg_id: &str,
        bytes: Vec<u8>,
    ) -> SendReceipt {
        let key = (REQUESTS, msg_id.to_owned());
        let receipt = {
            let mut state = self.lock();
            let now = self.clock.now();
            if let Some((place, _)) = state.known(&key, now) {
                SendReceipt {
                    id: id.to_owned(),
                    place,
                    duplicate: true,
                }
            } else {
                let stored = state.store(subject, bytes, REQUESTS, None, now, (None, None));
                state.keep_id(key, &stored);
                SendReceipt {
                    id: id.to_owned(),
                    place: stored.place,
                    duplicate: false,
                }
            }
        };
        self.bump();
        receipt
    }

    /// Store `reply` on `subject` as an older program did: with the binding of its request
    /// and no request sequence.
    pub fn inject_reply(&self, subject: &str, binding: &str, mut reply: Message) {
        {
            let mut state = self.lock();
            state.reply_seq += 1;
            let place = Place::new("REPLY", state.reply_seq);
            reply.place = place.with_accepted_at(self.clock.now());
            let kept = KeptReply {
                seq: None,
                binding: binding.to_owned(),
                reply,
            };
            state.replies.insert(subject.to_owned(), kept);
        }
        self.bump();
    }

    /// Only `units` take their requests here, as where a player stands in for each of
    /// them: a request to another unit fails at once with [`HubError::NoRoute`], as no
    /// taker of it comes, and is kept ([`Self::unrouted`]).
    pub fn answered_by(&self, units: &[String]) {
        self.lock().answerers = Some(units.to_vec());
    }

    /// Each request that [`Self::answered_by`] left with no taker: the identity that
    /// asked and the subject.
    pub fn unrouted(&self) -> Vec<(String, String)> {
        self.lock().unrouted.clone()
    }

    /// Drop the record at `place`, as the hub does once it is past its age, or an
    /// administrator who purges it: its place is given to no other. A note that a consumer
    /// still had pending is no longer pending for it, as one that the hub does not hold
    /// cannot be given again; what a consumer settled stays settled.
    pub fn remove(&self, place: &Place) {
        {
            let mut state = self.lock();
            let state = &mut *state;
            let mut gone = Vec::new();
            let routes = &mut state.removed_reply_routes;
            state.messages.retain(|m| {
                if m.place != *place {
                    return true;
                }
                gone.push(m.order);
                if m.place.stream == REQUESTS
                    && let Ok(request) = m.decode()
                    && let Ok(target) = request.reply_target()
                {
                    routes.insert(m.place.clone(), (target, m.subject.clone()));
                }
                false
            });
            for c in state.consumers.values_mut() {
                for order in &gone {
                    c.pending_notes.remove(order);
                }
            }
        }
        self.bump();
    }

    /// Delete just one durable, leaving the messages available to a new reader.
    pub fn remove_reader(&self, identity: &str, durable: &str, stream: &str) {
        self.lock()
            .remove_reader(&format!("{identity}\0{durable}"), stream);
    }

    /// Delete `stream` with all that it holds and make it again, as an administrator may:
    /// [`EVENTS`], or a unit's bucket, `KV_doc_<unit>`. Its sequence starts again after
    /// zero, and its time in [`Hub::stream_state`] is always another, also where the
    /// clock stood still. A watch of a document in it ends. Other streams have no
    /// state to read, and panic.
    pub fn remake_stream(&self, stream: &str) {
        let unit = stream.strip_prefix("KV_doc_").filter(|u| is_token(u));
        assert!(
            stream == EVENTS || unit.is_some(),
            "{stream:?} is not EVT or KV_doc_<unit>"
        );
        {
            let mut state = self.lock();
            let state = &mut *state;
            let now = self.clock.now();
            if let Some(unit) = unit {
                let prefix = format!("doc.{unit}.");
                // Nothing written so far is of the new bucket.
                let last = state.writes.len().saturating_sub(1);
                for w in state.writes.iter().filter(|w| w.name.starts_with(&prefix)) {
                    state.docs.remove(&w.name);
                    state.purged.insert(w.name.clone(), last);
                    state.kept.insert(w.name.clone(), last + 1);
                }
                state.buckets.insert(unit.to_owned(), 0);
            } else {
                state.messages.retain(|m| m.place.stream != EVENTS);
                state.orders.retain(|(s, _), _| *s != EVENTS);
                state.ids.retain(|(s, _), _| *s != EVENTS);
                state.once.retain(|(s, _), _| *s != EVENTS);
                for c in state.consumers.values_mut() {
                    c.readers.remove(EVENTS);
                }
                state.places.remove(EVENTS);
            }
            let made = state.remade.get(stream).copied().unwrap_or(self.since);
            let next = now.max(made + chrono::Duration::nanoseconds(1));
            state.remade.insert(stream.to_owned(), next);
        }
        self.bump();
    }

    /// Give the message at `place` again to each consumer whose delivery of it is not
    /// settled, as the hub does once its ack wait ends: the earlier delivery stays, and
    /// may still settle it.
    pub fn redeliver(&self, place: &Place) {
        {
            let mut state = self.lock();
            let state = &mut *state;
            let order = state.messages.iter().find(|m| m.place == *place);
            if let Some(order) = order.map(|m| m.order) {
                for c in state.consumers.values_mut() {
                    c.taken.remove(&order);
                }
            }
        }
        self.bump();
    }

    /// Observe the state and each later change until `ready` holds (`FakeBus::until`).
    pub async fn until(&self, ready: impl Fn(&MemoryHub) -> bool) {
        let mut rx = self.changed.subscribe();
        loop {
            rx.borrow_and_update();
            if ready(self) {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// Every event, note and request stored, in the order it arrived.
    pub fn stored(&self) -> Vec<Stored> {
        self.lock().messages.clone()
    }

    /// Every publish, note and request attempt (subject, id), retries and duplicates too.
    pub fn sent_calls(&self) -> Vec<(String, String)> {
        self.lock().sent_calls.clone()
    }

    /// What readers did with the message at `place`, in order; in-progress left out.
    pub fn events(&self, place: &Place) -> Vec<Ev> {
        let state = self.lock();
        let done = state.events_at(place).map(|e| &e.event);
        done.filter(|e| **e != Ev::Progress).cloned().collect()
    }

    /// Whether `reader` itself, and not another reader of it, ended the message at `place`.
    pub fn ended_by(&self, reader: &NoteReader, place: &Place) -> bool {
        let state = self.lock();
        let mut done = state.events_at(place);
        done.any(|e| {
            e.consumer == reader.consumer
                && e.reader_created == Some(reader.created)
                && e.event == Ev::Term
        })
    }

    /// Each durable of which `unit` holds a stream of notes now, in the
    /// order of their names: the inboxes that it has open.
    pub fn note_readers(&self, unit: &str) -> Vec<NoteReader> {
        let state = self.lock();
        let mut found: Vec<_> = state
            .consumers
            .iter()
            .filter(|(name, c)| {
                let (who, _) = name.split_once('\0').unwrap_or((name, ""));
                !c.open_notes.is_empty() && state.unit(who).as_deref() == Some(unit)
            })
            .filter_map(|(name, c)| {
                let created = c.readers.get(NOTES)?.created;
                let mut filters = Vec::new();
                for f in c.open_notes.iter().flatten() {
                    if !filters.contains(f) {
                        filters.push(f.clone());
                    }
                }
                let consumer = name.clone();
                Some(NoteReader {
                    consumer,
                    created,
                    filters,
                })
            })
            .collect();
        found.sort();
        found
    }

    /// How often `reader` was given the message at `place`.
    pub fn given(&self, reader: &NoteReader, place: &Place) -> u64 {
        let state = self.lock();
        let order = state.orders.get(&(place.stream.as_str(), place.seq));
        let given = order
            .zip(state.consumers.get(&reader.consumer))
            .and_then(|(order, c)| {
                if place.stream != NOTES {
                    return c.delivered.get(order);
                }
                if c.readers
                    .get(NOTES)
                    .is_some_and(|r| r.created == reader.created)
                {
                    c.delivered.get(order)
                } else {
                    c.past_note_deliveries.get(&(reader.created, *order))
                }
            });
        given.copied().unwrap_or_default()
    }

    pub fn progress_count(&self, place: &Place) -> usize {
        let state = self.lock();
        let done = state.events_at(place);
        done.filter(|e| e.event == Ev::Progress).count()
    }

    /// Every reply sent, with its subject, in order, taken by its asker or not.
    pub fn replies(&self) -> Vec<(String, Message)> {
        self.lock().answered.clone()
    }

    /// Every value written, including those since purged, in order.
    pub fn writes(&self) -> Vec<Write> {
        self.lock()
            .writes
            .iter()
            .filter(|w| w.revision != Revision(0))
            .cloned()
            .collect()
    }

    /// The reply on `subject`, taken: what an asker that went away would have had.
    pub fn take_reply(&self, subject: &str) -> Option<Message> {
        let mut state = self.lock();
        state.live_reply(subject, self.clock.now())?;
        state.replies.remove(subject).map(|kept| kept.reply)
    }

    /// The reply on `subject` to the request record `seq`, left for other askers, and what
    /// it is bound to.
    fn reply_on(&self, subject: &str, seq: u64) -> Option<KeptReply> {
        self.lock()
            .live_reply(subject, self.clock.now())
            .filter(|kept| is_reply_to(kept.seq, seq))
            .cloned()
    }

    /// The state as it is at this time of the clock.
    fn lock(&self) -> MutexGuard<'_, State> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.expire(self.clock.as_ref());
        state
    }

    fn bump(&self) {
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// All filters start with a literal stream prefix. A seat inbox also
    /// checks its durable and inherited deliveries on every pull; `inbox` is its
    /// name and its inactivity limit.
    fn deliveries(
        &self,
        consumer: String,
        filters: Vec<String>,
        inbox: Option<(String, Duration)>,
        since: Option<Time>,
    ) -> Deliveries {
        let rx = self.changed.subscribe();
        if inbox.is_none()
            && filters
                .iter()
                .any(|f| matches!(stream_of(f), Some(EVENTS | NOTES)))
        {
            let now = self.clock.now();
            self.lock()
                .open_readers(&consumer, &filters, Duration::ZERO, now, true, since);
        }
        let open = Open::new(self, &consumer, &filters);
        futures::stream::try_unfold((self.clone(), rx, open), move |(hub, mut rx, open)| {
            let (consumer, filters, inbox) = (consumer.clone(), filters.clone(), inbox.clone());
            async move {
                let _pull = open.pull();
                loop {
                    rx.borrow_and_update();
                    let next = {
                        let mut state = hub.lock();
                        let state = &mut *state;
                        let lost = state.consumers.get(&consumer).is_some_and(|c| {
                            filters
                                .iter()
                                .filter_map(|f| stream_of(f))
                                .any(|s| s != REQUESTS && !c.readers.contains_key(s))
                        });
                        if lost {
                            let idle = inbox.as_ref().map_or(Duration::ZERO, |(_, idle)| *idle);
                            // Peer coverage was checked only for the original open.
                            state.open_readers(
                                &consumer,
                                &filters,
                                idle,
                                hub.clock.now(),
                                false,
                                None,
                            );
                        }
                        let c = state.consumers.entry(consumer.clone()).or_default();
                        if let Some((durable, _)) = &inbox {
                            check_inbox_filters(durable, &c.note_filters, &filters)?;
                        }
                        let found = state
                            .messages
                            .iter()
                            .find(|m| {
                                if c.taken.contains(&m.order) {
                                    return false;
                                }
                                // A raw handle keeps its own filters even when another
                                // handle updates the durable. Only an inbox must inspect
                                // inherited pending notes outside its filters.
                                let inherited =
                                    inbox.is_some() && c.pending_notes.contains_key(&m.order);
                                if !inherited && !filters.iter().any(|f| matches(f, &m.subject)) {
                                    return false;
                                }
                                let stream = m.place.stream.as_str();
                                if stream == REQUESTS {
                                    return !c.acked.contains(&m.order);
                                }
                                c.readers.get(stream).is_some_and(|r| c.waiting(r, m))
                            })
                            .cloned();
                        found.map(|m| {
                            c.taken.insert(m.order);
                            if m.place.stream == NOTES {
                                let since = hub.clock.now();
                                let queued = false;
                                let pending = Pending { since, queued };
                                c.pending_notes.insert(m.order, pending);
                            }
                            if let Some(r) = c.readers.get_mut(m.place.stream.as_str()) {
                                r.through = r.through.max(m.place.seq);
                            }
                            let n = c.delivered.entry(m.order).or_default();
                            *n += 1;
                            let reader = c
                                .readers
                                .get_key_value(m.place.stream.as_str())
                                .map(|(&stream, r)| (stream, r.created));
                            (m, *n, reader)
                        })
                    };
                    if let Some((stored, delivered, reader)) = next {
                        if stored.place.stream == NOTES {
                            // For who waits until a note is given ([`MemoryHub::given`]).
                            hub.bump();
                        }
                        if inbox.is_some() && !filters.iter().any(|f| matches(f, &stored.subject)) {
                            return Err(HubError::Invalid(
                                "note delivered outside the seat's inbox subjects".into(),
                            ));
                        }
                        let acker = MemoryAck {
                            hub: hub.clone(),
                            consumer: consumer.clone(),
                            reader,
                            order: stored.order,
                            place: stored.place.clone(),
                            settled: AtomicBool::new(false),
                        };
                        let d = Delivery::new(
                            stored.subject.clone(),
                            stored.decode(),
                            delivered,
                            Box::new(acker),
                        );
                        return Ok(Some((d, (hub, rx, open))));
                    }
                    if rx.changed().await.is_err() {
                        return Ok(None);
                    }
                }
            }
        })
        .boxed()
    }

    /// Settle one delivery of `consumer`: `done`, it is not given again; else it is.
    fn settle(&self, consumer: &str, reader: Option<(&str, Time)>, order: u64, done: bool) {
        {
            let mut state = self.lock();
            if !state.current_reader(consumer, reader) {
                return;
            }
            let c = state.consumers.entry(consumer.to_owned()).or_default();
            c.taken.remove(&order);
            if done {
                c.pending_notes.remove(&order);
                c.acked.insert(order);
            }
        }
        self.bump();
    }
}

/// One stream of a consumer, open until its reader drops it.
struct Open {
    hub: MemoryHub,
    consumer: String,
    /// Of its filters, those of notes.
    notes: Vec<String>,
}

impl Open {
    fn new(hub: &MemoryHub, consumer: &str, filters: &[String]) -> Self {
        let notes = filters.iter().filter(|f| stream_of(f) == Some(NOTES));
        let open = Self {
            hub: hub.clone(),
            consumer: consumer.to_owned(),
            notes: notes.cloned().collect(),
        };
        open.change(|open, notes| open.push(notes.to_vec()));
        open
    }

    /// A stream that reads no note is none of its consumer's note readers.
    fn change(&self, f: impl FnOnce(&mut Vec<Vec<String>>, &[String])) {
        if self.notes.is_empty() {
            return;
        }
        {
            let mut state = self.hub.lock();
            let c = state.consumers.entry(self.consumer.clone()).or_default();
            f(&mut c.open_notes, &self.notes);
        }
        self.hub.bump();
    }

    /// Begin to wait for the next message; `None`: the stream reads no note.
    fn pull(&self) -> Option<Pull> {
        if self.notes.is_empty() {
            return None;
        }
        let mut state = self.hub.lock();
        let c = state.consumers.entry(self.consumer.clone()).or_default();
        c.pulls += 1;
        Some(Pull {
            hub: self.hub.clone(),
            consumer: self.consumer.clone(),
        })
    }
}

/// A pull of notes, until its stream has a message or is dropped.
struct Pull {
    hub: MemoryHub,
    consumer: String,
}

impl Drop for Pull {
    fn drop(&mut self) {
        let mut state = self.hub.lock();
        if let Some(c) = state.consumers.get_mut(&self.consumer) {
            c.pulls -= 1;
            if let Some(reader) = c.readers.get_mut(NOTES) {
                reader.active = self.hub.clock.now();
            }
        }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        self.change(|open, notes| {
            if let Some(i) = open.iter().position(|o| o == notes) {
                open.remove(i);
            }
        });
    }
}

struct MemoryAck {
    hub: MemoryHub,
    consumer: String,
    reader: Option<(&'static str, Time)>,
    order: u64,
    place: Place,
    settled: AtomicBool,
}

impl MemoryAck {
    fn first(&self) -> bool {
        !self.settled.swap(true, Ordering::SeqCst)
    }

    /// Of a note alone: an event is of another consumer, also under the same durable.
    fn answered(&self, state: &mut State, e: &Ev) {
        if self.place.stream == NOTES {
            state.answered_note(&self.consumer, self.order, e, self.hub.clock.now());
        }
    }

    fn record(&self, e: Ev) {
        let mut state = self.hub.lock();
        if state.current_reader(&self.consumer, self.reader) {
            self.answered(&mut state, &e);
            state.events.push(RecordedEvent {
                consumer: self.consumer.clone(),
                reader_created: self.reader.map(|(_, created)| created),
                order: self.order,
                event: e,
            });
            drop(state);
            self.hub.bump();
        }
    }
}

#[async_trait]
impl Acker for MemoryAck {
    async fn ack(&self) -> Result<()> {
        let point = format!("ack:{}", self.place);
        self.hub.take_cut(&point)?;
        self.hub.pass(&point).await;
        self.record(Ev::Ack);
        if self.first() {
            self.hub
                .settle(&self.consumer, self.reader, self.order, true);
        }
        Ok(())
    }

    async fn nak(&self, delay: Duration) -> Result<()> {
        self.hub.take_cut(&format!("ack:{}", self.place))?;
        self.hub.pass(&format!("nak:{}", self.place)).await;
        self.record(Ev::Nak(delay));
        if !self.first() {
            return Ok(());
        }
        if delay.is_zero() {
            self.hub
                .settle(&self.consumer, self.reader, self.order, false);
            return Ok(());
        }
        // A NAK outlives the reader: the hub gives it again at its time.
        let (hub, consumer, order, reader) = (
            self.hub.clone(),
            self.consumer.clone(),
            self.order,
            self.reader,
        );
        let delay = chrono::Duration::from_std(delay).unwrap_or(chrono::TimeDelta::MAX);
        let at = hub.clock.now() + delay;
        tokio::spawn(async move {
            hub.clock.until(at).await;
            hub.settle(&consumer, reader, order, false);
        });
        Ok(())
    }

    async fn term(&self) -> Result<()> {
        let point = format!("term:{}/{}", self.place.stream, self.place.seq);
        self.hub.pass(&point).await;
        self.record(Ev::Term);
        if self.first() {
            self.hub
                .settle(&self.consumer, self.reader, self.order, true);
        }
        Ok(())
    }

    async fn in_progress(&self) -> Result<()> {
        self.record(Ev::Progress);
        Ok(())
    }

    fn superseded(self: Box<Self>) {
        self.settled.store(true, Ordering::SeqCst);
    }
}

impl Drop for MemoryAck {
    /// A delivery dropped unsettled, as by a reader that stopped, comes again.
    fn drop(&mut self) {
        if self.first() {
            {
                let mut state = self.hub.lock();
                if state.current_reader(&self.consumer, self.reader) {
                    self.answered(&mut state, &Ev::Nak(Duration::ZERO));
                }
            }
            self.hub
                .settle(&self.consumer, self.reader, self.order, false);
        }
    }
}

/// The hub in memory as one identity has connected to it.
#[derive(Clone)]
pub struct MemoryClient {
    hub: MemoryHub,
    identity: String,
    host: Option<String>,
    playing: bool,
    timing: crate::settings::Timing,
}

impl MemoryClient {
    /// A narrow row can add one operation without adding the subject to every
    /// read. Check all the services that operation needs, including opening a bucket.
    fn row_allows(&self, services: &[&str]) -> bool {
        let state = self.hub.lock();
        let Some(unit) = state.unit(&self.identity) else {
            return false;
        };
        state.row_services.get(&unit).is_some_and(|rows| {
            services
                .iter()
                .all(|service| rows.iter().any(|f| covers(f, service)))
        })
    }

    pub(crate) fn playing(mut self) -> Self {
        self.playing = true;
        self
    }

    pub fn hub(&self) -> &MemoryHub {
        &self.hub
    }

    /// Refuse a read of `wanted` that this identity's limits do not cover.
    fn check_read(&self, wanted: &str) -> Result<()> {
        self.check_read_as(wanted, wanted)
    }

    /// [`Self::check_read`] of `wanted`, where a refusal names `reported`.
    fn check_read_as(&self, wanted: &str, reported: &str) -> Result<()> {
        let open = (self.hub.lock()).may_read(&self.identity, wanted, reported);
        if open {
            return Ok(());
        }
        // For who waits on what the reader would do next ([`MemoryHub::until`]).
        self.hub.bump();
        Err(State::denied(&self.identity, reported))
    }

    /// Store a stamped message once for its id in its stream; a request once for its
    /// id and kind, asked again only as it was first asked, and
    /// given the inbox of the request stored: a bounded token of this identity's.
    fn put_once(
        &self,
        subject: &str,
        stream: &'static str,
        msg: &mut Message,
        expected_events_tail: Option<ExpectedTail>,
    ) -> Result<SendReceipt> {
        let id = msg.env.id.clone();
        // What it stores is what a reader reads: an envelope that `envelope.v1` refuses is
        // not sent, nor counted as sent, also under an id already stored. A request's reply
        // subject is validated again once added below.
        if let Err(why) = Message::decode(&msg.encode(), Place::new(stream, 0)) {
            return Err(HubError::Invalid(format!(
                "{id} to {subject} cannot be read: {why}"
            )));
        }
        let receipt = {
            let mut state = self.hub.lock();
            let key = match stream {
                REQUESTS if msg.env.passed => (stream, msg.pass_id()),
                REQUESTS => (stream, format!("{}\0{id}", msg.env.kind)),
                _ => (stream, id.clone()),
            };
            let now = self.hub.clock.now();
            // Without receipts, the id of a request does not end with its window.
            let known = if !state.receipts && stream == REQUESTS {
                let last = state.once.get(&key);
                last.map(|(place, order, _)| (place.clone(), *order))
            } else {
                state.known(&key, now)
            };
            // What the record before fixed, and where its reply goes.
            let first = known
                .as_ref()
                .filter(|_| stream == REQUESTS)
                .and_then(|(place, order)| {
                    if let Some((target, _)) = state.removed_reply_routes.get(place) {
                        return Some((target.binding.clone(), target.subject.clone()));
                    }
                    let first = state
                        .messages
                        .iter()
                        .find(|m| m.order == *order)?
                        .decode()
                        .ok()?;
                    Some((binding(&first), first.env.reply?))
                });
            // Without receipts, an ask after settlement is a new one, whose reply has a
            // subject of its own, so that what the first was told hides no answer. Per-host
            // requests keep their place while a pass can still be taken.
            let live = known.clone().filter(|(_, order)| {
                state.receipts
                    || stream != REQUESTS
                    || state
                        .units
                        .iter()
                        .any(|(u, _, per)| *per && Some(u.as_str()) == unit_of(subject))
                    || !state
                        .consumers
                        .get(&request_consumer(subject))
                        .is_some_and(|c| c.acked.contains(order))
            });
            if stream == REQUESTS && !msg.env.passed {
                let reply = match (&live, &first) {
                    (Some(_), Some((_, reply))) => Some(reply.clone()),
                    (Some(_), None) => None,
                    (None, _) if known.is_some() => {
                        Some(format!("_INBOX.{}.{}", self.identity, state.order + 1))
                    }
                    (None, _) => Some(crate::hub::nats::reply_subject(
                        unit_of(subject).unwrap_or_default(),
                        &self.identity,
                        &msg.env.kind,
                        &id,
                    )),
                };
                if let Some(reply) = reply {
                    msg.env.reply = Some(reply);
                    if let Err(why) = Message::decode(&msg.encode(), Place::new(stream, 0)) {
                        return Err(HubError::Invalid(format!(
                            "{id} to {subject} cannot be read: {why}"
                        )));
                    }
                }
            }
            state.sent_calls.push((subject.to_owned(), id.clone()));
            if stream == REQUESTS && !msg.env.passed {
                // The id is bound to what its sender first fixed, also once it is taken.
                if let Some((bound, _)) = &first
                    && *bound != binding(msg)
                {
                    return Err(HubError::Invalid(format!(
                        "{id} names another request to {subject}"
                    )));
                }
                if live.is_some() && msg.env.reply.is_none() {
                    return Err(HubError::NoRoute(format!(
                        "request {id} has no saved reply subject"
                    )));
                }
            }
            match live {
                Some((place, _)) => SendReceipt {
                    id,
                    place,
                    duplicate: true,
                },
                None => {
                    if let Some(expected) = expected_events_tail
                        && !state.ends_at(&expected)
                    {
                        return Err(HubError::Conflict {
                            key: subject.to_owned(),
                            expected: expected.seq,
                        });
                    }
                    let stored = state.store(
                        subject,
                        msg.encode(),
                        stream,
                        Some(&self.identity),
                        now,
                        (msg.env.origin, msg.env.origin_accepted_at),
                    );
                    state.keep_id(key, &stored);
                    SendReceipt {
                        id,
                        place: stored.place,
                        duplicate: false,
                    }
                }
            }
        };
        self.hub.bump();
        Ok(receipt)
    }

    fn note(&self, target: NoteTarget<'_>, note: Draft) -> Result<SendReceipt> {
        let mut msg = self.message(note);
        let subject = msg.address_note(target)?;
        if !self.hub.lock().may_write(&self.identity, &subject) {
            return Err(State::denied(&self.identity, &subject));
        }
        self.hub.take_cut(&subject)?;
        self.put_once(&subject, NOTES, &mut msg, None)
    }

    /// Store an event that [`Hub::publish`] takes, or the marker of a fence.
    async fn put_event(&self, mut event: Draft) -> Result<SendReceipt> {
        let subject = event.kind.clone();
        if !self.hub.lock().may_write(&self.identity, &subject) {
            return Err(State::denied(&self.identity, &subject));
        }
        self.hub.take_cut(&subject)?;
        let expected = event.expected_events_tail.take();
        let mut msg = self.message(event);
        self.hub.pass(&format!("publish:{subject}")).await;
        self.put_once(&subject, EVENTS, &mut msg, expected)
    }

    fn message(&self, draft: Draft) -> Message {
        let (env, body) = draft.stamp(&self.identity, self.hub.clock.as_ref());
        Message {
            env,
            body,
            place: Place::new("", 0),
        }
    }

    fn write(&self, name: &str, change: DocWrite) -> Result<Revision> {
        let unit = check_doc(name)?.0.to_owned();
        let expected = change.expected();
        self.hub.take_cut(name)?;
        let revision = {
            let mut state = self.hub.lock();
            if !state.may_write(&self.identity, name) {
                return Err(State::denied(&self.identity, name));
            }
            let current = state.docs.get(name).map(|&i| state.writes[i].revision);
            let used = matches!(change, DocWrite::New(_)) && state.purged.contains_key(name);
            if current != expected || used {
                return Err(HubError::Conflict {
                    key: name.to_owned(),
                    expected: expected.map_or(0, |r| r.0),
                });
            }
            let at = state.writes.len();
            let last = state.buckets.entry(unit).or_default();
            *last += 1;
            let created = self.hub.clock.now();
            let (value, revision) = match change {
                DocWrite::Create(value) | DocWrite::New(value) | DocWrite::Update(value, _) => {
                    let revision = Revision(*last);
                    state.docs.insert(name.to_owned(), at);
                    (value, revision)
                }
                DocWrite::Delete(_) => {
                    state.docs.remove(name);
                    state.purged.insert(name.to_owned(), at);
                    state.kept.insert(name.to_owned(), at);
                    (Value::Null, Revision(0))
                }
            };
            // A marker has no value.
            let size = match revision {
                Revision(0) => 0,
                _ => value.to_string().len(),
            };
            state.sizes.push((name.len() + size) as u64);
            state.writes.push(Write {
                name: name.to_owned(),
                value,
                revision,
                created,
                writer: self.identity.clone(),
            });
            revision
        };
        self.hub.bump();
        Ok(revision)
    }
}

/// The one consumer of a unit's requests, whoever takes them.
fn request_consumer(subject: &str) -> String {
    format!("\0req.{}", unit_of(subject).unwrap_or_default())
}

/// A subscription filter: tokens of letters, digits, `-` and `_`, or `*`, and `>` last.
fn is_filter(f: &str) -> bool {
    let tokens: Vec<&str> = f.split('.').collect();
    let last = tokens.len() - 1;
    tokens.iter().enumerate().all(|(i, t)| {
        (*t == ">" && i == last)
            || *t == "*"
            || (!t.is_empty()
                && t.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    })
}

fn doc_of(w: &Write) -> Doc {
    Doc {
        name: w.name.clone(),
        value: w.value.clone(),
        revision: w.revision,
        created: w.created,
    }
}

impl MemoryClient {
    async fn answer_to(&self, request: &Message, body: Value, write: ReplyWrite) -> Result<()> {
        let write = write.for_body(&body);
        let mut target = request.reply_target()?;
        target.about.clone_from(&request.env.about);
        // To a request that the hub holds at its place, by the unit of its subject there.
        let routed = self.hub.lock().messages.iter().find_map(|m| {
            let same = m.place == request.place
                && m.decode()
                    .is_ok_and(|r| r.env == request.env && r.body == request.body);
            same.then(|| m.subject.clone())
        });
        self.answer_target(&target, routed, body, write).await
    }

    async fn answer_target(
        &self,
        target: &ReplyTarget,
        routed: Option<String>,
        body: Value,
        write: ReplyWrite,
    ) -> Result<()> {
        if body.get("id").and_then(Value::as_str) != Some(target.id.as_str()) {
            return Err(HubError::Invalid(format!(
                "a reply to {} names another request",
                target.id
            )));
        }
        let Some(routed) = routed else {
            return Err(HubError::Invalid(format!(
                "{} is not a request that the hub holds",
                target.id
            )));
        };
        let subject = &target.subject;
        // A subject that names no unit is a request to none, also for an identity of none.
        let unit = unit_of(&routed);
        if unit.is_none() || unit != self.hub.unit_of(&self.identity).as_deref() {
            return Err(State::denied(&self.identity, subject));
        }
        let kind = match routed.strip_prefix(&format!("{HOST_PREFIX}.")) {
            Some(rest) => {
                let mut parts = rest.splitn(4, '.');
                let unit = parts.next().unwrap_or_default();
                let name = parts.nth(2).unwrap_or_default();
                format!("reply.{unit}.{name}")
            }
            None => reply_kind(&routed),
        };
        self.hub.take_cut(&kind)?;
        let mut draft = Draft::new(kind, body);
        draft.about = target.about.clone();
        let mut reply = self.message(draft);
        self.hub.pass(&format!("answer:{subject}")).await;
        {
            let mut state = self.hub.lock();
            // Decided where it is stored, as the stream decides it.
            let now = self.hub.clock.now();
            if let Some(last) = state.live_reply(subject, now)
                && match write {
                    ReplyWrite::Replace => false,
                    ReplyWrite::IfEmpty => true,
                    ReplyWrite::Once => target.answered_by(
                        last.seq,
                        last.reply.accepted_at(),
                        Some(last.binding.as_str()),
                    ),
                }
            {
                return Ok(());
            }
            state.reply_seq += 1;
            reply.place = Place::new("REPLY", state.reply_seq).with_accepted_at(now);
            state.answered.push((subject.clone(), reply.clone()));
            let kept = KeptReply {
                seq: target.origin,
                binding: target.binding.clone(),
                reply,
            };
            state.replies.insert(subject.clone(), kept);
        }
        self.hub.bump();
        Ok(())
    }

    /// The revisions of the documents of `unit` that `of` takes, watched as `what`.
    fn watch(
        &self,
        unit: &str,
        what: &str,
        of: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> Revisions {
        let stream = format!("KV_{}", bucket(unit));
        let rx = self.hub.changed.subscribe();
        // The current values first, then each write after them: positions in the writes.
        let (now, from, made) = {
            let state = self.hub.lock();
            let mut now: Vec<usize> = (state.docs.iter())
                .filter(|(name, _)| of(name))
                .map(|(_, at)| *at)
                .collect();
            now.sort_unstable();
            let made = state.remade.get(&stream).copied();
            (VecDeque::from(now), state.writes.len(), made)
        };
        let absent = now.is_empty();
        let read = Arc::new((of, stream, what.to_owned()));
        let open = Some((self.hub.clone(), rx, now, from));
        let changes = futures::stream::unfold(open, move |open| {
            let read = read.clone();
            async move {
                let (of, stream, what) = &*read;
                let (hub, mut rx, mut now, mut from) = open?;
                loop {
                    rx.borrow_and_update();
                    let next = {
                        let state = hub.lock();
                        if state.remade.get(stream).copied() != made {
                            return Some((Err(bucket_made_again(what)), None));
                        }
                        // A purge rolls up even the revisions a slow watch has yet to read.
                        let kept = |at: usize| {
                            let purged = state.purged.get(&state.writes[at].name);
                            purged.is_none_or(|purged| {
                                at > *purged
                                    || (at == *purged && state.writes[at].revision == Revision(0))
                            })
                        };
                        let mut found = None;
                        while found.is_none()
                            && let Some(at) = now.pop_front()
                        {
                            found = kept(at).then_some(at);
                        }
                        while found.is_none() && from < state.writes.len() {
                            found = (of(&state.writes[from].name) && kept(from)).then_some(from);
                            from += 1;
                        }
                        found.map(|at| doc_of(&state.writes[at]))
                    };
                    if let Some(doc) = next {
                        return Some((Ok(doc), Some((hub, rx, now, from))));
                    }
                    if rx.changed().await.is_err() {
                        return None;
                    }
                }
            }
        })
        .boxed();
        super::watch_initial_absence(what, self.hub.clock.now(), absent, changes)
    }

    /// The inbox `durable` on the note subjects `filters`, with the inactivity limit
    /// `idle`; zero is none.
    fn inbox(&self, durable: &str, filters: Vec<String>, idle: Duration) -> Result<NoteInbox> {
        check_durable(durable)?;
        for f in &filters {
            self.check_read(f)?;
        }
        let name = format!("{}\0{durable}", self.identity);
        let mut state = self.hub.lock();
        let c = state.consumers.entry(name.clone()).or_default();
        if !c.note_filters.is_empty() {
            check_inbox_filters(durable, &c.note_filters, &filters)?;
        }
        let opened_pending = c.pending_notes.len();
        state.open_readers(&name, &filters, idle, self.hub.clock.now(), true, None);
        let opened_through = state.consumers[&name].readers[NOTES].through;
        drop(state);
        Ok(NoteInbox {
            opened_pending,
            opened_through,
            deliveries: (self.hub).deliveries(
                name,
                filters,
                Some((durable.to_owned(), idle)),
                None,
            ),
        })
    }

    /// Refuse what the hub's API `call` tells of the note readers to who reads no note.
    fn check_note_readers(&self, call: &str) -> Result<()> {
        let subject = format!("$JS.API.CONSUMER.{call}");
        if self.row_allows(&[&subject]) || self.hub.lock().reads_notes(&self.identity) {
            return Ok(());
        }
        Err(State::denied(&self.identity, &subject))
    }
}

/// The documents under `prefix`, for [`Hub::doc_hold`].
struct HeldHere {
    keys_only: bool,
    client: MemoryClient,
    prefix: String,
    /// The write that the copy has of each name, by its place in [`State::writes`]: what
    /// tells one write from another, whatever its value, its revision and the clock say.
    has: BTreeMap<String, usize>,
}

#[async_trait]
impl Source for HeldHere {
    async fn catch_up(&mut self, copy: &mut HeldCopy) -> Result<()> {
        let (hub, prefix) = (&self.client.hub, &self.prefix);
        let point = format!("newest:{prefix}");
        hub.pass(&point).await;
        self.client.check_read(&format!("{prefix}>"))?;
        hub.take_cut(&point)?;
        let state = hub.lock();
        self.has.retain(|name, _| {
            let there = state.docs.contains_key(name);
            if !there {
                if self.keys_only {
                    copy.set_key(name, false);
                } else {
                    copy.set(name, Ok(None));
                }
            }
            there
        });
        let held = state.docs.range(prefix.clone()..);
        for (name, at) in held.take_while(|(name, _)| name.starts_with(prefix)) {
            if self.has.get(name) != Some(at) {
                if self.keys_only {
                    copy.set_key(name, true);
                } else {
                    copy.set(name, Ok(Some(doc_of(&state.writes[*at]))));
                }
                self.has.insert(name.clone(), *at);
            }
        }
        Ok(())
    }
}

impl MemoryClient {
    /// The deliveries of [`Hub::requests`], or without the `shared` ones.
    fn take_requests(&self, unit: &str, shared: bool) -> Result<Deliveries> {
        let filter = format!("req.{unit}.>");
        // One unit: a single token, as `request_consumer` reads it.
        if unit.contains('.') {
            return Err(HubError::Invalid(format!("{unit:?} is not a unit")));
        }
        check_name("req", &format!("req.{unit}.x"))?;
        if self.hub.unit_of(&self.identity).as_deref() != Some(unit) {
            return Err(State::denied(&self.identity, &filter));
        }
        let consumer = request_consumer(&filter);
        let play = self.playing;
        let host = self.host().filter(|_| !play).unwrap_or("*");
        let mut filters = vec![format!("{HOST_PREFIX}.{unit}.{host}.>")];
        if shared {
            filters.push(filter);
        }
        let requests = self.hub.deliveries(consumer, filters, None, None);
        if !play {
            return Ok(requests);
        }
        let hub = self.hub.clone();
        let unit = unit.to_owned();
        Ok(requests
            .map(move |item| {
                let mut d = item?;
                if let Ok(m) = &d.message
                    && let Some(host) = &m.env.host
                {
                    d.instance = Some(Arc::new(hub.connect(&hub.identity_of(&unit, host))));
                }
                Ok(d)
            })
            .boxed())
    }
}

#[async_trait]
impl Hub for MemoryClient {
    fn kit_timing(&self) -> crate::settings::Timing {
        self.timing.clone()
    }

    fn identity(&self) -> &str {
        &self.identity
    }

    fn host(&self) -> Option<&str> {
        self.host.as_deref()
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.hub.clock.clone()
    }

    async fn publish(&self, event: Draft) -> Result<SendReceipt> {
        event.check_event()?;
        self.put_event(event).await
    }

    async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
        self.note(NoteTarget::Legacy(seat), note)
    }

    async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt> {
        self.note(NoteTarget::Seat(seat), note)
    }

    async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
        check_name("req", &request.kind)?;
        let subject = request.kind.clone();
        let mut msg = self.message(request);
        if !self
            .hub
            .lock()
            .may_ask(&self.identity, &subject, msg.env.role.as_deref())
        {
            return Err(State::denied(&self.identity, &subject));
        }
        {
            let mut state = self.hub.lock();
            let to = unit_of(&subject);
            let taken = |units: &Vec<String>| units.iter().any(|u| Some(u.as_str()) == to);
            if state.answerers.as_ref().is_some_and(|units| !taken(units)) {
                state
                    .unrouted
                    .push((self.identity.clone(), subject.clone()));
                return Err(HubError::NoRoute(subject));
            }
        }
        self.hub.take_cut(&subject)?;
        // The deadline as the envelope carries it, a whole second: where this wait ends,
        // the unit reads the request as late.
        let until = whole_second_up(until);
        msg.env.until = Some(until);
        let id = msg.env.id.clone();
        let bound = binding(&msg);
        // Subscribed before it asks: a reply already sent to the request that it joins
        // is seen, as is one sent later. Each asker leaves the reply for the others.
        let mut rx = self.hub.changed.subscribe();
        let sent = self.put_once(&msg.env.request_subject(), REQUESTS, &mut msg, None)?;
        let reply = msg.env.reply.clone().unwrap_or_default();
        let late = self.hub.clock.until(until);
        tokio::pin!(late);
        loop {
            rx.borrow_and_update();
            if let Some(kept) = self.hub.reply_on(&reply, sent.place.seq) {
                if kept.binding != bound {
                    return Err(another_request(&id, &subject));
                }
                return Ok(Answer::Reply(Box::new(kept.reply)));
            }
            tokio::select! {
                changed = rx.changed() => if changed.is_err() {
                    return Ok(Answer::NoAnswer { id });
                },
                () = &mut late => return Ok(Answer::NoAnswer { id }),
            }
        }
    }

    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        self.take_requests(unit, true)
    }

    async fn addressed_requests(&self, unit: &str) -> Result<Deliveries> {
        needs_host(self.host())?;
        self.take_requests(unit, false)
    }

    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        let mut msg = request.to_host(host)?;
        let subject = msg.env.request_subject();
        if self.host.is_none() || unit_of(&subject) != self.hub.unit_of(&self.identity).as_deref() {
            return Err(State::denied(&self.identity, &subject));
        }
        self.put_once(&subject, REQUESTS, &mut msg, None)
    }

    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        self.answer_to(request, body, ReplyWrite::Replace).await
    }

    async fn answer_once(&self, request: &Message, body: Value) -> Result<()> {
        self.answer_to(request, body, ReplyWrite::Once).await
    }

    async fn answer_if_empty(&self, request: &Message, body: Value) -> Result<()> {
        self.answer_to(request, body, ReplyWrite::IfEmpty).await
    }

    async fn replace_reply(&self, target: &ReplyTarget, body: Value) -> Result<()> {
        target.check()?;
        let routed = {
            let state = self.hub.lock();
            if let Some((saved, subject)) = state.removed_reply_routes.get(&target.place) {
                target.is_of(saved).then(|| subject.clone())
            } else {
                state.messages.iter().find_map(|m| {
                    let same = m.place == target.place
                        && m.decode().is_ok_and(|request| {
                            request
                                .reply_target()
                                .is_ok_and(|saved| target.is_of(&saved))
                        });
                    same.then(|| m.subject.clone())
                })
            }
        };
        self.answer_target(target, routed, body, ReplyWrite::Replace)
            .await
    }

    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        self.consume_with_start(durable, filters, None).await
    }

    async fn consume_with_start(
        &self,
        durable: &str,
        filters: &[String],
        start: Option<&crate::StartBack>,
    ) -> Result<Deliveries> {
        for f in filters {
            if !matches!(stream_of(f), Some(EVENTS | NOTES)) || !is_filter(f) {
                return Err(HubError::Invalid(format!(
                    "{f:?} is not a filter of evt. or note."
                )));
            }
            self.check_read(f)?;
        }
        let name = format!("{}\0{durable}", self.identity);
        let since = match start {
            Some(s) if filters.iter().any(|f| stream_of(f) == Some(EVENTS)) => {
                s.cutoff(self, durable).await
            }
            _ => None,
        };
        Ok(self.hub.deliveries(name, filters.to_vec(), None, since))
    }

    async fn note_inbox(&self, durable: &str, seat: &Seat) -> Result<NoteInbox> {
        let filters = seat.note_filters().map_err(HubError::Invalid)?;
        self.inbox(durable, filters, Duration::ZERO)
    }

    async fn control_inbox(&self, durable: &str, name: &str) -> Result<NoteInbox> {
        self.inbox(durable, control_inbox_filters(name)?, Duration::ZERO)
    }

    async fn expiring_note_inbox(
        &self,
        durable: &str,
        seat: &Seat,
        idle: Duration,
    ) -> Result<NoteInbox> {
        self.inbox(durable, expiring_note_filters(seat, idle)?, idle)
    }

    async fn expiring_control_inbox(
        &self,
        durable: &str,
        name: &str,
        idle: Duration,
    ) -> Result<NoteInbox> {
        self.inbox(durable, expiring_control_filters(name, idle)?, idle)
    }

    async fn note_readers(&self) -> Result<Vec<(String, Vec<String>)>> {
        self.check_note_readers(&format!("LIST.{NOTES}"))?;
        let own = format!("{}\0", self.identity);
        let state = self.hub.lock();
        let mut readers: Vec<_> = (state.consumers.iter())
            .filter_map(|(name, c)| {
                let durable = name.strip_prefix(&own)?.to_owned();
                Some((durable, c.readers.get(NOTES)?.filters.clone()))
            })
            .collect();
        readers.sort();
        Ok(readers)
    }

    async fn retire_note_reader(
        &self,
        durable: &str,
        after: Duration,
        empty_only: bool,
    ) -> Result<bool> {
        check_durable(durable)?;
        check_limit("the time to its end", after)?;
        let consumer = super::nats::consumer_name(&self.identity, durable);
        self.check_note_readers(&format!("INFO.{NOTES}.{consumer}"))?;
        let now = self.hub.clock.now();
        let mut state = self.hub.lock();
        let State {
            consumers,
            messages,
            ..
        } = &mut *state;
        let Some(c) = consumers.get_mut(&format!("{}\0{durable}", self.identity)) else {
            return Ok(false);
        };
        let Some(reader) = c.readers.get(NOTES) else {
            return Ok(false);
        };
        let has_note = !c.pending_notes.is_empty()
            || (messages.iter()).any(|m| m.place.stream == NOTES && c.waiting(reader, m));
        if empty_only && has_note {
            return Ok(false);
        }
        if let Some(reader) = c.readers.get_mut(NOTES) {
            reader.limit(after, now);
        }
        Ok(true)
    }

    async fn reader_state(
        &self,
        identity: &str,
        durable: &str,
        stream: &str,
    ) -> Result<Option<crate::ReaderState>> {
        super::check_reader(identity, durable, stream)?;
        let name = super::nats::consumer_name(identity, durable);
        let subject = format!("$JS.API.CONSUMER.INFO.{stream}.{name}");
        // Each unit reads its own events, hence has EVT consumer information.
        if stream == NOTES
            && !self.row_allows(&[&subject])
            && !self.hub.lock().reads_notes(&self.identity)
        {
            return Err(State::denied(&self.identity, &subject));
        }
        self.hub.take_cut(&format!("reader:{stream}/{name}"))?;
        let state = self.hub.lock();
        let Some(c) = state.consumers.get(&format!("{identity}\0{durable}")) else {
            return Ok(None);
        };
        let Some(reader) = c.readers.get(stream) else {
            return Ok(None);
        };
        let mut waiting = 0;
        let mut first_pending = None;
        for m in &state.messages {
            if m.place.stream != stream || !c.waiting(reader, m) {
                continue;
            }
            if c.delivered.contains_key(&m.order) {
                first_pending.get_or_insert(m.order);
            }
            waiting += 1;
        }
        // Settlement outlives a purge. A later ack cannot pass an outstanding delivery.
        let settled = state
            .orders
            .iter()
            .filter_map(|(&(s, seq), order)| {
                (s == stream && first_pending.is_none_or(|p| *order < p) && c.acked.contains(order))
                    .then_some(seq)
            })
            .max()
            .unwrap_or(reader.initial_floor);
        Ok(Some(crate::ReaderState {
            created: reader.created,
            settled,
            waiting,
        }))
    }

    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        let state = self.hub.lock();
        let consumer = state.consumers.get(&format!("{identity}\0{durable}"));
        let order = state.orders.get(&(place.stream.as_str(), place.seq));
        let (Some(&order), Some(c)) = (order, consumer) else {
            return Ok(false);
        };
        Ok(c.acked.contains(&order)
            && (place.stream != NOTES || c.pending_notes.range(..order).next().is_none()))
    }

    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        for stream in [EVENTS, NOTES] {
            let (found, reads_notes, writes_notes) = {
                let state = self.hub.lock();
                let who = &self.identity;
                let writes = state.may_write(who, "note.x");
                (state.held(stream, id), state.reads_notes(who), writes)
            };
            // As on NATS: of the notes, one that reads none is told nothing, or is refused.
            if stream == NOTES && !reads_notes {
                return match writes_notes {
                    true => self.check_read("note.>").map(|()| None),
                    false => Ok(None),
                };
            }
            if let Some((subject, message)) = found {
                self.check_read(&subject)?;
                if message.is_some() {
                    return Ok(message);
                }
            }
        }
        Ok(None)
    }

    async fn read_at(&self, place: &Place) -> Result<Option<Message>> {
        check_message_stream(place)?;
        let found = {
            let state = self.hub.lock();
            state
                .messages
                .iter()
                .find(|m| &m.place == place)
                .map(|m| (m.subject.clone(), m.decode().ok()))
        };
        let Some((subject, message)) = found else {
            return Ok(None);
        };
        if !self.row_allows(&[&format!("$JS.API.STREAM.MSG.GET.{}", place.stream)]) {
            self.check_read(&subject)?;
        }
        Ok(message)
    }

    async fn events_tail(&self) -> Result<Place> {
        let seq = self.hub.lock().places.get(EVENTS).copied();
        Ok(Place::new(EVENTS, seq.unwrap_or_default()))
    }

    async fn events_fence(&self, marker: Draft) -> Result<EventsFence> {
        let marker = marker.into_marker()?;
        let kind = marker.kind.clone();
        let before = self.stream_state(&kind).await?.created;
        let sent = self.put_event(marker).await?;
        let after = self.stream_state(&kind).await?.created;
        EventsFence::at(kind, sent, before, after)
    }

    /// Where units are declared, a bucket that is of none of them and was never written
    /// is a stream that the hub does not have, as the layout makes none. The operator is
    /// an identity, and no unit with a bucket.
    async fn stream_state(&self, of: &str) -> Result<StreamState> {
        let (stream, subject) = stream_and_subject(of)?;
        if !self.row_allows(&[&format!("$JS.API.STREAM.INFO.{stream}")]) {
            self.check_read(of)?;
        }
        self.hub.pass(&format!("stream:{stream}")).await;
        self.hub.take_cut(&format!("stream:{stream}"))?;
        let state = self.hub.lock();
        let last = match stream.strip_prefix("KV_doc_") {
            None => state.places.get(EVENTS).copied(),
            Some(unit) => {
                let last = state.buckets.get(unit).copied();
                let declared = unit != OPERATOR && state.units.iter().any(|(u, ..)| u == unit);
                if last.is_none() && !declared && !state.units.is_empty() {
                    return Err(HubError::Invalid(format!("stream {stream} not found")));
                }
                last
            }
        };
        let created = state.remade.get(&stream).copied();
        let (keys, messages, held) = state.held_by(&stream);
        let bytes = state.weights.get(&stream).copied().unwrap_or(held);
        Ok(StreamState {
            keys,
            messages,
            bytes,
            created: created.unwrap_or(self.hub.since),
            last: last.unwrap_or_default(),
            stream,
            subject,
        })
    }

    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> Result<EventStep> {
        check_event_filters(filters)?;
        if !self.row_allows(&["$JS.API.STREAM.MSG.GET.EVT"]) {
            for f in filters {
                self.check_read(f)?;
            }
        }
        let Some(first) = first_after(after, through)? else {
            return Ok(EventStep::End);
        };
        let found = {
            let state = self.hub.lock();
            let mut events = state.messages.iter().filter(|m| m.place.stream == EVENTS);
            events.find(|m| m.place.seq >= first).cloned()
        };
        if let Some(gap) = gap_before(first, found.as_ref().map(|m| m.place.seq), through) {
            return Ok(gap);
        }
        let m = found.expect("no gap: an event at the first place");
        let place = m.place.with_accepted_at(m.accepted_at);
        if !filters.iter().any(|f| matches(f, &m.subject)) {
            return Ok(EventStep::Passed(place));
        }
        Ok(event_step(&m.subject, &m.bytes, place))
    }

    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        let (unit, key) = check_doc(name)?;
        let bucket = bucket(unit);
        if !self.row_allows(&[
            &format!("$JS.API.STREAM.INFO.KV_{bucket}"),
            &format!("$JS.API.DIRECT.GET.KV_{bucket}.$KV.{bucket}.{key}"),
        ]) {
            self.check_read(name)?;
        }
        let doc = {
            let state = self.hub.lock();
            state.docs.get(name).map(|&i| doc_of(&state.writes[i]))
        };
        self.hub.pass(&format!("get:{name}")).await;
        Ok(doc)
    }

    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        let (unit, _) = check_doc(name)?;
        if !self.row_allows(&[&format!("canary.{}", bucket(unit))]) {
            self.check_read(name)?;
        }
        let state = self.hub.lock();
        let start = state.purged.get(name).map_or(0, |i| i + 1);
        Ok(state.writes[start..]
            .iter()
            .rev()
            .filter(|w| w.name == name)
            .take(super::nats::HISTORY as usize)
            .find(|w| w.revision == revision)
            .map(doc_of))
    }

    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.hub.pass(&format!("create:{name}")).await;
        self.write(name, DocWrite::Create(value))
    }

    async fn doc_create_new(&self, name: &str, value: Value) -> Result<Revision> {
        self.hub.pass(&format!("create:{name}")).await;
        self.write(name, DocWrite::New(value))
    }

    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.hub.pass(&format!("put:{name}")).await;
        let written = self.write(name, DocWrite::Update(value, revision));
        self.hub.pass(&format!("wrote:{name}")).await;
        written
    }

    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        self.write(name, DocWrite::Delete(revision)).map(drop)
    }

    async fn doc_purge_before(&self, name: &str, keep: Revision, created: Time) -> Result<()> {
        let (unit, _) = check_doc(name)?;
        let stream = format!("KV_{}", bucket(unit));
        let mut state = self.hub.lock();
        if state.unit(&self.identity).as_deref() != Some(unit) {
            return Err(State::denied(&self.identity, name));
        }
        if state.remade.get(&stream).copied().unwrap_or(self.hub.since) != created {
            return Err(bucket_made_again(name));
        }
        let start = state.purged.get(name).map_or(0, |i| i + 1);
        let at = state.writes[start..]
            .iter()
            .position(|w| w.name == name && w.revision == keep);
        if keep != Revision(0)
            && let Some(at) = at.map(|at| start + at)
        {
            // A marker before it goes too.
            state.kept.insert(name.to_owned(), at);
            if let Some(last) = state.writes[start..at].iter().rposition(|w| w.name == name) {
                state.purged.insert(name.to_owned(), start + last);
            }
        }
        Ok(())
    }

    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        let (unit, _) = check_doc(name)?;
        self.check_read(name)?;
        let of = name.to_owned();
        Ok(self.watch(unit, name, move |n| n == of))
    }

    async fn doc_watch_all(&self, prefix: &str) -> Result<Revisions> {
        let (unit, _) = check_under(prefix)?;
        self.check_read(&format!("{prefix}>"))?;
        let of = prefix.to_owned();
        Ok(self.watch(unit, prefix, move |n| n.starts_with(&of)))
    }

    async fn doc_hold(&self, prefix: &str) -> Result<Held> {
        check_under(prefix)?;
        Ok(Held::new(HeldHere {
            keys_only: false,
            client: self.clone(),
            prefix: prefix.to_owned(),
            has: BTreeMap::new(),
        }))
    }

    async fn doc_hold_keys(&self, prefix: &str) -> Result<crate::HeldKeys> {
        check_under(prefix)?;
        Ok(crate::HeldKeys::new(HeldHere {
            keys_only: true,
            client: self.clone(),
            prefix: prefix.to_owned(),
            has: BTreeMap::new(),
        }))
    }

    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        // What is listed is `prefix` and more: the names under it, as a filter. A prefix
        // that ends inside a token also reaches its siblings, so the whole of what
        // precedes its last token is what is read.
        match (prefix.ends_with('.'), prefix.rsplit_once('.')) {
            (true, _) => self.check_read(&format!("{prefix}>"))?,
            (false, Some((before, _))) => {
                self.check_read_as(&format!("{before}.>"), prefix)?;
            }
            (false, None) => self.check_read_as(">", prefix)?,
        }
        let keys = self
            .hub
            .lock()
            .docs
            .range(prefix.to_owned()..)
            .map(|(k, _)| k)
            .take_while(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        self.hub.pass(&format!("keys:{prefix}")).await;
        Ok(keys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::hub_suite;
    use crate::testing::player::{UnitToml, reads_of};
    use serde_json::json;

    #[tokio::test]
    async fn the_hub_suite() {
        hub_suite::run(&hub_suite::Memory::default()).await;
    }

    #[tokio::test]
    async fn a_reply_expires_a_window_after_its_own_write() {
        let (hub, clock) = MemoryHub::scripted();
        hub.only("req.a.x", &["op"]);
        hub.keep_receipts();
        let asker = hub.connect("op");
        let unit = hub.connect("a");
        let mut requests = unit.requests("a").await.unwrap();
        for id in ["conditional", "late"] {
            let ask = || Draft::new("req.a.x", json!({})).id(id);
            let start = clock.now();
            let _ = asker.request(ask(), start).await.unwrap();
            let first = requests.next().await.unwrap().unwrap();
            let m = first.message.as_ref().unwrap();
            let subject = m.env.reply.as_deref().unwrap();
            clock.advance(chrono::Duration::seconds(1));
            let old = crate::Reply::done().body(id);
            unit.answer(m, old.clone()).await.unwrap();
            first.ack().await.unwrap();
            clock.set(start + DUPLICATE_WINDOW);
            assert_eq!(hub.reply_on(subject, m.place.seq).unwrap().reply.body, old);

            let _ = asker.request(ask(), clock.now()).await.unwrap();
            let second = requests.next().await.unwrap().unwrap();
            let request = second.message.as_ref().unwrap();
            assert_eq!(request.env.reply, m.env.reply);
            assert_ne!(request.place, m.place);
            clock.advance(chrono::Duration::seconds(1));
            let body = if id == "late" {
                let late = crate::Reply::refused(crate::way::LATE).body(id);
                unit.answer(request, late.clone()).await.unwrap();
                late
            } else {
                let new = crate::Reply::value(json!("new")).body(id);
                unit.answer_if_empty(request, new.clone()).await.unwrap();
                new
            };
            let kept = hub.reply_on(subject, request.place.seq).unwrap();
            assert_eq!(kept.reply.body, body);
            second.ack().await.unwrap();
            clock.set(clock.now() + DUPLICATE_WINDOW);
            assert!(hub.take_reply(subject).is_none());
        }
    }

    /// The tests of a unit give it a settled request again as a new one. The refusal as late
    /// that the first was told does not keep the second's from its asker, whose clock
    /// stands still.
    #[tokio::test]
    async fn an_ask_again_after_settlement_has_an_answer_of_its_own() {
        let (hub, clock) = MemoryHub::scripted();
        hub.only("req.a.x", &["op"]);
        let asker = hub.connect("op");
        let unit = hub.connect("a");
        let mut requests = unit.requests("a").await.unwrap();
        let until = clock.now() + chrono::Duration::seconds(30);
        let late = crate::Reply::refused(crate::way::LATE).body("r");
        for _ in 0..3 {
            let ask = || asker.request(Draft::new("req.a.x", json!({})).id("r"), until);
            let serve = async {
                let given = requests.next().await.unwrap().unwrap();
                let request = given.message.as_ref().unwrap();
                unit.answer(request, late.clone()).await.unwrap();
                // Before it is settled, an ask again joins it.
                let joined = futures::FutureExt::now_or_never(ask());
                let joined = joined.expect("the reply is there");
                assert!(matches!(joined, Ok(Answer::Reply(r)) if r.body == late));
                given.ack().await.unwrap();
            };
            let (answer, ()) = tokio::join!(ask(), serve);
            assert!(matches!(answer, Ok(Answer::Reply(r)) if r.body == late));
        }
        // With receipts the same ask joins the last, and no unit is there to take it.
        hub.keep_receipts();
        let ask = asker.request(Draft::new("req.a.x", json!({})).id("r"), until);
        let joined = futures::FutureExt::now_or_never(ask).expect("the reply is there");
        assert!(matches!(joined, Ok(Answer::Reply(r)) if r.body == late));
    }

    /// The request of a unit on each host keeps its place once it is settled, and the reply
    /// stays as long, so an ask again days later has it.
    #[tokio::test]
    async fn a_settled_request_to_a_host_keeps_its_reply_as_long_as_its_id() {
        let (hub, clock) = MemoryHub::scripted();
        hub.unit("a", "a", true);
        hub.only("req.a.x", &["op"]);
        let asker = hub.connect("op");
        let unit = hub.connect("a.host-a");
        let mut requests = unit.addressed_requests("a").await.unwrap();
        let ask = || {
            let draft = Draft::new("req.a.x", json!({})).id("r").host("host-a");
            asker.request(draft, clock.now() + chrono::Duration::seconds(30))
        };
        let done = crate::Reply::done().body("r");
        let serve = async {
            let given = requests.next().await.unwrap().unwrap();
            let request = given.message.as_ref().unwrap();
            unit.answer(request, done.clone()).await.unwrap();
            given.ack().await.unwrap();
        };
        let (answer, ()) = tokio::join!(ask(), serve);
        assert!(matches!(answer, Ok(Answer::Reply(r)) if r.body == done));
        clock.advance(chrono::Duration::from_std(DUPLICATE_WINDOW).unwrap() * 2);
        let again = futures::FutureExt::now_or_never(ask()).expect("the reply is there");
        assert!(matches!(again, Ok(Answer::Reply(r)) if r.body == done));
    }

    #[tokio::test]
    async fn only_a_known_reader_on_this_platform_bounds_a_new_name() {
        let (hub, clock) = MemoryHub::scripted();
        hub.unit("worker", "pool", true);
        let sender = hub.connect("source");
        let filters = ["evt.source.a".into(), "evt.source.b".into()];
        let publish = async |kind: &str| {
            sender
                .publish(Draft::new(kind, json!({})))
                .await
                .unwrap()
                .place
        };
        let old = publish("evt.source.a").await;
        clock.advance(chrono::Duration::hours(1));
        let boundary = publish("evt.source.b").await;
        clock.advance(chrono::Duration::hours(2));
        let recent = publish("evt.source.a").await;
        let peers = [
            ("a", "linux-arm64"),
            ("b", "linux-x86_64"),
            ("c", "linux-x86_64"),
        ];
        let start = crate::StartBack::new("linux-x86_64", peers);
        let first = hub.connect("pool.a");
        let other = hub.connect("pool.b");
        let joining = hub.connect("pool.c");
        let mut a = first
            .consume_with_start(
                "worker",
                &filters,
                Some(&crate::StartBack::new("linux-arm64", peers)),
            )
            .await
            .unwrap();
        assert_eq!(a.next().await.unwrap().unwrap().place(), &old);
        // A is running on another architecture. C is configured but absent.
        let mut b = other
            .consume_with_start("worker", &filters, Some(&start))
            .await
            .unwrap();
        let delivery = b.next().await.unwrap().unwrap();
        assert_eq!(delivery.place(), &old);
        delivery.nak(Duration::ZERO).await.unwrap();
        drop(b);
        let mut c = joining
            .consume_with_start("worker", &filters, Some(&start))
            .await
            .unwrap();
        let delivery = c.next().await.unwrap().unwrap();
        assert_eq!(delivery.place(), &boundary);
        delivery.ack().await.unwrap();
        drop(c);
        clock.advance(chrono::Duration::hours(3));
        // A restart keeps both a pending delivery and an unread one below the new cutoff.
        let mut b = other
            .consume_with_start("worker", &filters, Some(&start))
            .await
            .unwrap();
        assert_eq!(b.next().await.unwrap().unwrap().place(), &old);
        let mut c = joining
            .consume_with_start("worker", &filters, Some(&start))
            .await
            .unwrap();
        assert_eq!(c.next().await.unwrap().unwrap().place(), &recent);

        let d = hub.connect("pool.d");
        hub.cut("reader:EVT/pool+b~worker", 0);
        let mut all = d
            .consume_with_start("worker", &filters, Some(&start))
            .await
            .unwrap();
        assert_eq!(all.next().await.unwrap().unwrap().place(), &old);
        let e = hub.connect("pool.e");
        let mut all = e.consume("worker", &filters).await.unwrap();
        assert_eq!(all.next().await.unwrap().unwrap().place(), &old);
    }

    #[tokio::test]
    async fn losing_both_event_readers_restores_the_whole_stream() {
        let (hub, clock) = MemoryHub::scripted();
        hub.unit("worker", "worker", true);
        let peer = hub.connect("worker.a");
        let joining = hub.connect("worker.b");
        let filters = ["evt.worker.work".into()];
        let publish = async || {
            peer.publish(Draft::new("evt.worker.work", json!({})))
                .await
                .unwrap()
                .place
        };
        let old = publish().await;
        clock.advance(chrono::Duration::hours(3));
        drop(peer.consume("worker", &filters).await.unwrap());
        let start = crate::StartBack::new("linux-arm64", [("a", "linux-arm64")]);
        let mut reader = joining
            .consume_with_start("worker", &filters, Some(&start))
            .await
            .unwrap();
        let recent = publish().await;
        let got = reader.next().await.unwrap().unwrap();
        assert_eq!(got.place(), &recent);
        got.ack().await.unwrap();
        hub.remove_reader("worker.a", "worker", EVENTS);
        hub.remove_reader("worker.b", "worker", EVENTS);
        assert_eq!(reader.next().await.unwrap().unwrap().place(), &old);
    }

    #[tokio::test]
    async fn a_removed_request_accepts_only_its_saved_reply_target() {
        let (hub, clock) = MemoryHub::scripted();
        let (mut env, body) = Draft::new("req.a.x", json!({})).id("r").stamp("op", &clock);
        env.reply = Some("_INBOX.op.saved".into());
        let request = Message {
            env,
            body,
            place: Place::new(REQUESTS, 0),
        };
        let place = hub.inject(&request.env.kind, request.encode());
        let unit = hub.connect("a");
        let mut requests = unit.requests("a").await.unwrap();
        let got = requests.next().await.unwrap().unwrap();
        let request = got.message.as_ref().unwrap();
        let target = request.reply_target().unwrap();
        let old = json!({"id": "r", "state": "done", "value": "old"});
        unit.answer(request, old.clone()).await.unwrap();
        hub.remove(&place);
        assert!(hub.stored().iter().all(|saved| saved.place != place));

        let mut wrong_binding = target.clone();
        let first = if target.binding.starts_with('0') {
            "1"
        } else {
            "0"
        };
        wrong_binding.binding.replace_range(..1, first);
        let mut wrong_place = target.clone();
        wrong_place.place = Place::new(REQUESTS, place.seq + 1);
        for forged in [wrong_binding, wrong_place] {
            assert!(matches!(
                unit.replace_reply(&forged, old.clone()).await,
                Err(HubError::Invalid(_))
            ));
        }
        let new = json!({"id": "r", "state": "done", "value": "new"});
        unit.replace_reply(&target, new.clone()).await.unwrap();
        assert_eq!(hub.take_reply(target.subject()).unwrap().body, new);
    }

    #[tokio::test]
    async fn an_ask_again_reads_its_own_replacement_after_req_removal() {
        let (hub, clock) = MemoryHub::scripted();
        hub.only("req.a.x", &["op"]);
        let asker = hub.connect("op");
        let unit = hub.connect("a");
        let mut requests = unit.requests("a").await.unwrap();
        let until = clock.now() + chrono::Duration::seconds(30);
        let draft = |id| Draft::new("req.a.x", json!({"key": id})).id(id);
        let response = |id| json!({"id": id, "state": "done", "value": id});
        let replace_a = async {
            let got = requests.next().await.unwrap().unwrap();
            let target = got.message.as_ref().unwrap().reply_target().unwrap();
            hub.remove(got.place());
            unit.replace_reply(&target, response("a")).await.unwrap();
            target
        };
        let (original, target) = tokio::join!(asker.request(draft("a"), until), replace_a);
        assert!(matches!(original, Ok(Answer::Reply(reply)) if reply.body == response("a")));

        let serve_b = async {
            let delivery = requests.next().await.unwrap().unwrap();
            let request = delivery.message.as_ref().unwrap();
            assert_eq!(request.env.id, "b");
            assert_ne!(request.env.reply.as_deref(), Some(target.subject()));
            unit.answer(request, response("b")).await.unwrap();
            delivery.ack().await.unwrap();
        };
        let (again, next, ()) = tokio::join!(
            asker.request(draft("a"), until),
            asker.request(draft("b"), until),
            serve_b,
        );
        assert!(matches!(again, Ok(Answer::Reply(reply)) if reply.body == response("a")));
        assert!(matches!(next, Ok(Answer::Reply(reply)) if reply.body == response("b")));

        let changed = Draft::new("req.a.x", json!({"key": "changed"})).id("a");
        let mut rejected = std::pin::pin!(asker.request(changed, until));
        assert!(matches!(
            futures::poll!(&mut rejected),
            std::task::Poll::Ready(Err(HubError::Invalid(_)))
        ));
    }

    #[tokio::test]
    async fn event_records_cannot_be_saved_reply_targets() {
        let (hub, clock) = MemoryHub::scripted();
        let (mut env, body) = Draft::new("evt.a.x", json!({})).id("e").stamp("a", &clock);
        let subject = "_INBOX.a.event";
        env.reply = Some(subject.into());
        let mut event = Message {
            env,
            body,
            place: Place::new(EVENTS, 0),
        };
        event.place = hub.inject(&event.env.kind, event.encode());
        let target = ReplyTarget {
            kind: event.env.kind.clone(),
            id: event.env.id.clone(),
            subject: subject.into(),
            binding: crate::hub::binding(&event),
            place: event.place.clone(),
            origin: None,
            origin_accepted_at: None,
            about: None,
        };
        let unit = hub.connect("a");
        assert!(matches!(
            unit.replace_reply(&target, json!({"id": "e", "state": "done"}))
                .await,
            Err(HubError::Invalid(_))
        ));
        assert!(hub.take_reply(subject).is_none());
        assert!(matches!(event.reply_target(), Err(HubError::Invalid(_))));
        let mut request_kind = event.clone();
        request_kind.env.kind = "req.a.x".into();
        assert!(matches!(
            request_kind.reply_target(),
            Err(HubError::Invalid(_))
        ));
        event.place = Place::new(REQUESTS, 1);
        assert!(matches!(event.reply_target(), Err(HubError::Invalid(_))));
    }

    #[tokio::test]
    async fn raw_handles_keep_their_filters_when_a_returned_event_is_pending() {
        let (hub, _) = MemoryHub::scripted();
        let state = hub.connect("state");
        let mut a = state.consume("d", &["evt.state.a".into()]).await.unwrap();
        let first = state
            .publish(Draft::new("evt.state.a", json!(1)))
            .await
            .unwrap();
        let returned = a.next().await.unwrap().unwrap();
        assert_eq!(returned.place(), &first.place);
        returned.nak(Duration::ZERO).await.unwrap();

        let mut b = state.consume("d", &["evt.state.b".into()]).await.unwrap();
        let waiting = async || {
            state
                .reader_state("state", "d", EVENTS)
                .await
                .unwrap()
                .unwrap()
                .waiting
        };
        assert_eq!(waiting().await, 1);
        assert!(futures::poll!(b.next()).is_pending());
        let second = state
            .publish(Draft::new("evt.state.b", json!(2)))
            .await
            .unwrap();
        assert_eq!(waiting().await, 2);
        let again = a.next().await.unwrap().unwrap();
        assert_eq!((again.place(), again.delivered), (&first.place, 2));
        again.ack().await.unwrap();
        assert_eq!(waiting().await, 1);
        assert!(futures::poll!(a.next()).is_pending());
        let matching = b.next().await.unwrap().unwrap();
        assert_eq!(matching.place(), &second.place);
        matching.ack().await.unwrap();
        assert_eq!(waiting().await, 0);
    }

    #[tokio::test]
    async fn observing_a_reader_respects_rights_and_hub_failure() {
        let (hub, _) = MemoryHub::scripted();
        hub.reads("watcher", &[]);
        let watcher = hub.connect("watcher");
        let state = hub.connect("state");
        let filters = ["evt.state.>".into(), "note.desk".into()];
        let mut deliveries = state.consume("state", &filters).await.unwrap();
        assert!(denied(&watcher.reader_state("state", "state", NOTES).await));
        let note = state
            .reader_state("state", "state", NOTES)
            .await
            .unwrap()
            .unwrap();
        let observe = async || watcher.reader_state("state", "state", EVENTS).await;
        hub.cut("reader:EVT/state~state", 0);
        assert!(matches!(observe().await, Err(HubError::Unreachable { .. })));
        assert_eq!(observe().await.unwrap().unwrap().waiting, 0);
        assert!(
            watcher
                .reader_state("state", "state", "missing")
                .await
                .is_err()
        );

        state
            .publish(Draft::new("evt.state.x", json!(1)))
            .await
            .unwrap();
        let old = deliveries.next().await.unwrap().unwrap();
        hub.remove_reader("state", "state", EVENTS);
        assert_eq!(observe().await.unwrap(), None);
        assert_eq!(
            state.reader_state("state", "state", NOTES).await.unwrap(),
            Some(note)
        );
        let new = deliveries.next().await.unwrap().unwrap();
        old.ack().await.unwrap();
        assert_eq!(observe().await.unwrap().unwrap().waiting, 1);
        new.ack().await.unwrap();
        assert_eq!(observe().await.unwrap().unwrap().waiting, 0);
    }

    #[tokio::test]
    async fn an_ack_gate_holds_settlement_until_it_opens() {
        let (hub, _) = MemoryHub::scripted();
        let unit = hub.connect("worker");
        let mut events = unit
            .consume("worker", &["evt.worker.x".into()])
            .await
            .unwrap();
        let event = unit
            .publish(Draft::new("evt.worker.x", json!({})))
            .await
            .unwrap();
        let delivery = events.next().await.unwrap().unwrap();
        assert_eq!(delivery.place(), &event.place);
        let gate = hub.gate(&format!("ack:{}", event.place));
        let mut ack = std::pin::pin!(delivery.ack());
        assert!(futures::poll!(&mut ack).is_pending());
        gate.reached().await;
        assert!(hub.events(&event.place).is_empty());
        assert!(
            !unit
                .settled("worker", "worker", &event.place)
                .await
                .unwrap()
        );
        gate.open();
        ack.await.unwrap();
        assert_eq!(hub.events(&event.place), [Ev::Ack]);
        assert!(
            unit.settled("worker", "worker", &event.place)
                .await
                .unwrap()
        );
    }

    /// A held set tells one write from another by the write alone (hgl-ai#4938): not by the
    /// value, the revision and the time, which a bucket made again can give once more. What
    /// was not written stays the same document.
    #[tokio::test]
    async fn a_held_set_follows_each_write_and_leaves_the_rest() {
        let (hub, _) = MemoryHub::scripted();
        let docs = hub.connect("docs");
        let held = docs.doc_hold("doc.docs.a.").await.unwrap();
        let (x, y) = ("doc.docs.a.x", "doc.docs.a.y");
        let first = docs.doc_create(x, json!(0.0)).await.unwrap();
        let second = docs.doc_create(y, json!(1)).await.unwrap();
        let had = held.newest().await.unwrap();
        docs.doc_update(y, json!(1), second).await.unwrap();
        let has = held.newest().await.unwrap();
        assert!(Arc::ptr_eq(&had[x], &has[x]) && !Arc::ptr_eq(&had[y], &has[y]));
        assert!(Arc::ptr_eq(&has, &held.newest().await.unwrap()));
        hub.remake_stream("KV_doc_docs");
        assert_eq!(docs.doc_create(x, json!(-0.0)).await.unwrap(), first);
        let has = held.newest().await.unwrap();
        assert_eq!((has.len(), &has[x]), (1, &had[x]), "equal, and yet another");
        let sign = |doc: &Doc| doc.value.as_f64().unwrap().is_sign_negative();
        assert!(sign(&has[x]) && !sign(&had[x]));
    }

    #[tokio::test]
    async fn held_keys_recover_after_a_cancelled_read_and_a_cut() {
        let (hub, _) = MemoryHub::scripted();
        let docs = hub.connect("docs");
        let keys = docs.doc_hold_keys("doc.docs.a.").await.unwrap();
        let (x, y) = ("doc.docs.a.x", "doc.docs.a.y");
        docs.doc_create(x, json!(1)).await.unwrap();
        assert!(keys.newest().await.unwrap().contains(x));
        let gate = hub.gate("newest:doc.docs.a.");
        let mut read = Box::pin(keys.newest());
        assert!(futures::poll!(&mut read).is_pending());
        gate.reached().await;
        drop(read);
        gate.open();
        hub.lock().docs.remove(x);
        docs.doc_create(y, json!(2)).await.unwrap();
        hub.cut("newest:doc.docs.a.", 0);
        assert!(matches!(
            keys.newest().await,
            Err(HubError::Unreachable { .. })
        ));
        assert_eq!(keys.newest().await.unwrap().iter().collect::<Vec<_>>(), [y]);
    }

    /// Held back or cut off, a held set gives nothing old, and then all.
    #[tokio::test]
    async fn a_held_set_waits_or_fails_and_never_gives_what_it_had() {
        let (hub, _) = MemoryHub::scripted();
        let docs = hub.connect("docs");
        let held = docs.doc_hold("doc.docs.a.").await.unwrap();
        let first = docs.doc_create("doc.docs.a.x", json!(1)).await.unwrap();
        assert_eq!(held.newest().await.unwrap()["doc.docs.a.x"].value, json!(1));

        let gate = hub.gate("newest:doc.docs.a.");
        let mut asked = Box::pin(held.newest());
        assert!(futures::poll!(&mut asked).is_pending());
        gate.reached().await;
        let write = docs.doc_update("doc.docs.a.x", json!(2), first);
        let second = write.await.unwrap();
        gate.open();
        assert_eq!(asked.await.unwrap()["doc.docs.a.x"].value, json!(2));

        hub.cut("newest:doc.docs.a.", 0);
        docs.doc_update("doc.docs.a.x", json!(3), second)
            .await
            .unwrap();
        let cut = held.newest().await;
        assert!(matches!(cut, Err(HubError::Unreachable { .. })), "{cut:?}");
        assert_eq!(held.newest().await.unwrap()["doc.docs.a.x"].value, json!(3));
    }

    #[tokio::test]
    async fn request_time_belongs_to_storage_even_before_the_first_reader() {
        let (hub, clock) = MemoryHub::scripted();
        let wire = json!({
            "env": {"kind": "req.a.x", "id": "r", "sender": "op", "v": 1,
                    "time": "20261217T010203Z", "accepted_at": "20261217T010203Z"},
            "body": {}
        });
        let accepted = clock.now();
        let place = hub.inject("req.a.x", serde_json::to_vec(&wire).unwrap());
        clock.advance(chrono::Duration::hours(1));
        let mut requests = hub.connect("a").requests("a").await.unwrap();
        let d = requests.next().await.unwrap().unwrap();
        let m = d.message.as_ref().unwrap();
        assert_eq!(m.accepted_at(), Some(accepted));
        assert_ne!(m.env.time, accepted);
        assert_eq!(m.to_json(), wire);
        assert_eq!(
            Message::decode(&m.encode(), place.clone())
                .unwrap()
                .accepted_at(),
            None
        );
        assert_eq!(
            serde_json::to_value(&m.place).unwrap(),
            json!({"stream":"REQ", "seq":1})
        );
        assert_eq!(m.place.cmp(&place), std::cmp::Ordering::Equal);
        assert!(std::collections::HashSet::from([place]).contains(&m.place));
        d.ack().await.unwrap();
    }

    #[tokio::test]
    async fn a_cut_of_a_note_fails_the_next_send_to_that_seat_alone() {
        let (hub, _) = MemoryHub::scripted();
        hub.grant("sender", "note.>");
        let sender = hub.connect("sender");
        let note = |id: &str| Draft::new("note.note", json!({})).id(id);
        let seat = Seat::from_key("worker.impl.demo.7").unwrap();

        hub.cut("note.desk", 1);
        hub.cut("note.worker.impl.demo.7", 0);
        sender.send_note("desk", note("a")).await.unwrap();
        sender.send_note("other", note("b")).await.unwrap();
        let cut = sender.send_note("desk", note("c")).await;
        assert!(matches!(cut, Err(HubError::Unreachable { .. })), "{cut:?}");
        let cut = sender.send_note_to(&seat, note("d")).await;
        assert!(matches!(cut, Err(HubError::Unreachable { .. })), "{cut:?}");
        let sent = || {
            let sent = hub.stored().into_iter().map(|s| s.subject);
            sent.collect::<Vec<_>>()
        };
        assert_eq!(sent(), ["note.desk", "note.other"]);

        // Each cut is of one send: the same note goes out at the next try.
        sender.send_note("desk", note("c")).await.unwrap();
        sender.send_note_to(&seat, note("d")).await.unwrap();
        assert_eq!(sent()[2..], ["note.desk", "note.worker.impl.demo.7"]);
    }

    #[tokio::test]
    async fn a_cut_of_a_request_fails_the_next_ask_and_stores_nothing() {
        let (hub, clock) = MemoryHub::scripted();
        hub.only("req.a.x", &["asker"]);
        let asker = hub.connect("asker");
        let ask = || asker.request(Draft::new("req.a.x", json!({})).id("r"), clock.now());
        hub.cut("req.a.x", 0);
        let cut = ask().await;
        assert!(matches!(cut, Err(HubError::Unreachable { .. })), "{cut:?}");
        assert!(hub.stored().is_empty());
        assert!(matches!(ask().await, Ok(Answer::NoAnswer { .. })));
        assert_eq!(hub.stored().len(), 1);
    }

    /// Each name is taken by the call itself, once: the check lets through what the calls
    /// form.
    #[tokio::test]
    async fn a_cut_has_the_name_of_a_point_that_a_call_takes() {
        async fn cut_once<T: std::fmt::Debug>(
            hub: &MemoryHub,
            name: &str,
            call: impl AsyncFn() -> Result<T>,
        ) {
            hub.cut(name, 0);
            let cut = call().await;
            let away = matches!(cut, Err(HubError::Unreachable { .. }));
            assert!(away, "{name}: {cut:?}");
            let next = call().await;
            assert!(next.is_ok(), "{name}: {next:?}");
        }
        let (hub, _) = MemoryHub::scripted();
        hub.grant("a", "note.>");
        let a = hub.connect("a");
        let filters = ["evt.a.x".into(), "note.desk".into()];
        let mut inbox = a.consume("worker", &filters).await.unwrap();

        let event = async || a.publish(Draft::new("evt.a.x", json!({})).id("e")).await;
        cut_once(&hub, "evt.a.x", event).await;
        let note = async || {
            a.send_note("desk", Draft::new("note.note", json!({})))
                .await
        };
        cut_once(&hub, "note.desk", note).await;
        for _ in 0..2 {
            let d = inbox.next().await.unwrap().unwrap();
            let point = format!("ack:{}", d.place());
            cut_once(&hub, &point, async || d.nak(Duration::ZERO).await).await;
            let d = inbox.next().await.unwrap().unwrap();
            assert_eq!(point, format!("ack:{}", d.place()));
            cut_once(&hub, &point, async || d.ack().await).await;
        }

        let doc = "doc.a.b.c/d=e";
        cut_once(&hub, doc, async || a.doc_create(doc, json!(1)).await).await;
        let held = a.doc_hold("doc.a.b.").await.unwrap();
        cut_once(&hub, "newest:doc.a.b.", async || held.newest().await).await;
        for (name, of) in [("stream:EVT", "evt.a.x"), ("stream:KV_doc_a", doc)] {
            cut_once(&hub, name, async || a.stream_state(of).await).await;
        }
        for (name, identity, stream) in [
            ("reader:EVT/a~worker", "a", EVENTS),
            ("reader:NOTE/pool+b~worker", "pool.b", NOTES),
        ] {
            let state = async || a.reader_state(identity, "worker", stream).await;
            cut_once(&hub, name, state).await;
        }

        // A reply has the name of the subject that its request came on.
        hub.unit("b!", "b", false);
        hub.unit("c:d", "c", false);
        for (who, subject, name) in [
            ("a", "req.a.x.y", "reply.a.x.y"),
            ("a", "_req.a.host-a.to.x.y", "reply.a.x.y"),
            ("a", "req.a.x!", "reply.a.x!"),
            ("a", "req.a.x:y", "reply.a.x:y"),
            ("a", "_req.a.host-a", "reply.a."),
            ("b", "req.b!.x", "reply.b!.x"),
            ("c", "req.c:d.x", "reply.c:d.x"),
        ] {
            let (request, body) = asked(&hub, subject);
            let unit = hub.connect(who);
            let answer = async || unit.answer(&request, body.clone()).await;
            cut_once(&hub, name, answer).await;
            assert_eq!(hub.replies().last().unwrap().1.env.kind, name);
        }
    }

    /// A request injected on `subject`, and the body of its reply.
    fn asked(hub: &MemoryHub, subject: &str) -> (Message, Value) {
        let id = format!("r{}", hub.stored().len());
        let wire = json!({
            "env": {"kind": "req.a.x.y", "id": id, "sender": "op", "v": 1,
                    "time": "20261217T010203Z", "reply": format!("_reply.a.op.{id}")},
            "body": {}
        });
        let bytes = serde_json::to_vec(&wire).unwrap();
        let place = hub.inject(subject, bytes.clone());
        let request = Message::decode(&bytes, place).unwrap();
        (request, json!({"id": id, "ok": true}))
    }

    /// Neither the subject nor the identity has a unit: that makes them no pair.
    #[tokio::test]
    async fn a_request_on_a_subject_of_no_unit_is_answered_by_nobody() {
        let (hub, _) = MemoryHub::scripted();
        for who in ["a", "pool.b"] {
            for subject in ["req", "req.a", "req..x", "_req.a"] {
                let (request, body) = asked(&hub, subject);
                let answer = hub.connect(who).answer(&request, body).await;
                assert!(denied(&answer), "{who} {subject}: {answer:?}");
            }
        }
        assert!(hub.replies().is_empty());
    }

    #[test]
    fn a_cut_that_no_call_can_take_is_refused_by_its_name() {
        let hub = MemoryHub::scripted().0;
        for name in [
            "",
            "none",
            "note",
            "evt.forge",
            "evt.forge.>",
            "evnt.forge.pr",
            "doc.docs",
            "doc.docs.a..b",
            "doc.docs.",
            "note.",
            "note.Desk",
            "note.worker.impl.demo",
            "_INBOX.a.x",
            "reply",
            "reply.a",
            "reply..x",
            "put:doc.docs.a",
            "ack:EVT",
            "ack:EVT/x",
            "ack:EVT/0",
            "ack:EVT/01",
            "ack:EVENTS/1",
            "reader:REQ/state~state",
            "reader:EVT/state",
            "reader:EVT/pool.b~worker",
            "stream:NOTE",
            "stream:doc_rules",
            "newest:doc.docs.a",
            "newest:evt.forge.",
        ] {
            let cut = std::panic::AssertUnwindSafe(|| hub.cut(name, 0));
            let why = std::panic::catch_unwind(cut).expect_err(name);
            let why = why.downcast_ref::<String>().unwrap();
            assert!(why.contains(&format!("{name:?}")), "{why}");
        }
        assert!(hub.lock().cuts.is_empty());
    }

    async fn note_for_desk() -> (MemoryHub, MemoryClient, Deliveries, Place) {
        let (hub, _) = MemoryHub::scripted();
        hub.grant("reader", "note.>");
        let reader = hub.connect("reader");
        let first = reader.consume("desk", &["note.desk".into()]).await.unwrap();
        let place = reader
            .send_note("desk", Draft::new("note.note", json!({})))
            .await
            .unwrap()
            .place;
        (hub, reader, first, place)
    }

    #[tokio::test]
    async fn a_replayed_note_keeps_each_readers_history() {
        let (hub, reader, mut first, place) = note_for_desk().await;
        let original = hub.note_readers("reader").remove(0);
        first.next().await.unwrap().unwrap().term().await.unwrap();
        assert!(hub.ended_by(&original, &place));

        drop(first);
        hub.remove_reader("reader", "desk", NOTES);
        let mut replacement = reader.consume("desk", &["note.desk".into()]).await.unwrap();
        let current = hub.note_readers("reader").remove(0);
        assert_eq!(hub.given(&original, &place), 1);
        assert_eq!(hub.given(&current, &place), 0);
        let replay = replacement.next().await.unwrap().unwrap();
        assert_eq!(replay.message.as_ref().unwrap().place, place);
        assert!(!hub.ended_by(&current, &place));
        assert!(hub.ended_by(&original, &place));
        assert_eq!(hub.events(&place), [Ev::Term]);

        drop(replay);
        let replay = replacement.next().await.unwrap().unwrap();
        assert_eq!(hub.given(&current, &place), 2);
        assert_eq!(hub.given(&original, &place), 1);
        replay.term().await.unwrap();
        assert!(hub.ended_by(&current, &place));
        assert!(hub.ended_by(&original, &place));
        assert_eq!(hub.events(&place), [Ev::Term, Ev::Term]);
    }

    #[tokio::test]
    async fn a_late_term_cannot_end_the_replacement_readers_note() {
        let (hub, reader, mut first, place) = note_for_desk().await;
        let old = first.next().await.unwrap().unwrap();
        drop(first);
        hub.remove_reader("reader", "desk", NOTES);
        let mut replacement = reader.consume("desk", &["note.desk".into()]).await.unwrap();
        let current = replacement.next().await.unwrap().unwrap();
        let desk = &hub.note_readers("reader")[0];
        old.term().await.unwrap();
        assert!(hub.events(&place).is_empty());
        assert!(!hub.ended_by(desk, &place));
        assert!(!reader.settled("reader", "desk", &place).await.unwrap());
        current.term().await.unwrap();
        assert!(hub.ended_by(desk, &place));
        assert_eq!(hub.events(&place), [Ev::Term]);
    }

    #[tokio::test]
    async fn inbox_counts_and_refuses_an_inherited_foreign_note() {
        let (hub, _) = MemoryHub::scripted();
        hub.grant("reader", "note.>");
        let reader = hub.connect("reader");
        let seat = Seat::from_key("control.a_5f5fb").unwrap();
        let other = Seat::from_key("control.a_5fb").unwrap();
        let raw = ["note.a_5fb".into(), "note.control.a_5fb".into()];
        let mut old = reader.consume("desk", &raw).await.unwrap();
        let note = || Draft::new("note.note", json!({}));
        let foreign = reader.send_note_to(&other, note()).await.unwrap();
        old.next()
            .await
            .unwrap()
            .unwrap()
            .nak(Duration::ZERO)
            .await
            .unwrap();
        drop(old);
        drop(
            reader
                .consume("desk", &seat.note_filters().unwrap())
                .await
                .unwrap(),
        );
        reader.send_note_to(&seat, note()).await.unwrap();
        let mut inbox = reader.note_inbox("desk", &seat).await.unwrap();
        assert_eq!(
            (inbox.opened_pending, inbox.opened_through),
            (1, foreign.place.seq)
        );
        assert!(matches!(
            inbox.deliveries.next().await,
            Some(Err(HubError::Invalid(_)))
        ));
        assert!(inbox.deliveries.next().await.is_none());
        assert_eq!(hub.events(&foreign.place), [Ev::Nak(Duration::ZERO)]);
        assert!(
            !reader
                .settled("reader", "desk", &foreign.place)
                .await
                .unwrap()
        );
    }

    /// A pull that is under way keeps a reader, a stream that nobody waits on does not.
    #[tokio::test]
    async fn a_note_reader_ends_by_the_clock_once_nothing_pulls() {
        let (hub, clock) = MemoryHub::scripted();
        hub.grant("reader", "note.>");
        let reader = hub.connect("reader");
        let seat = Seat::from_key("control.desk").unwrap();
        let idle = Duration::from_secs(14 * 86_400);
        let days = chrono::Duration::days;
        let second = chrono::Duration::seconds(1);
        let there = async || !reader.note_readers().await.unwrap().is_empty();
        let open = async || {
            let inbox = reader.expiring_note_inbox("desk", &seat, idle).await;
            inbox.unwrap()
        };
        let unpolled = open().await;
        clock.advance(days(14) - second);
        assert!(there().await);
        clock.advance(second);
        assert!(!there().await);
        drop(unpolled);

        let mut inbox = open().await;
        assert!(futures::poll!(inbox.deliveries.next()).is_pending());
        clock.advance(days(20));
        assert!(there().await);
        drop(inbox);
        clock.advance(days(14) - second);
        assert!(there().await);
        clock.advance(second);
        assert!(!there().await);

        // An open without a limit takes it away.
        drop(reader.note_inbox("desk", &seat).await.unwrap());
        clock.advance(days(100));
        assert!(there().await);

        hub.reads("blind", &["evt.a.said".into()]);
        let blind = hub.connect("blind");
        let refused = [
            blind.note_readers().await.map(drop),
            (blind.retire_note_reader("desk", idle, false).await).map(drop),
        ];
        for refused in refused {
            assert!(matches!(refused, Err(HubError::Denied { .. })));
        }
    }

    /// A durable has a consumer of its own on each stream: what becomes of an event is no
    /// activity of the reader of notes. An answer to a note is, also a second one.
    #[tokio::test]
    async fn an_answer_to_an_event_keeps_no_note_reader_of_its_durable() {
        let (hub, clock) = MemoryHub::scripted();
        hub.grant("reader", "note.>");
        let reader = hub.connect("reader");
        let seat = Seat::from_key("control.desk").unwrap();
        let there = async || !reader.note_readers().await.unwrap().is_empty();
        let pass = |seconds| clock.advance(chrono::Duration::seconds(seconds));
        let idle = Duration::from_secs(10);
        let inbox = reader.expiring_note_inbox("desk", &seat, idle).await;
        let mut inbox = inbox.unwrap();
        let note = Draft::new("note.note", json!({}));
        reader.send_note_to(&seat, note).await.unwrap();
        let note = inbox.deliveries.next().await.unwrap().unwrap().into_acker();
        drop(inbox);
        note.ack().await.unwrap();
        pass(5);
        note.ack().await.unwrap();
        pass(9);
        assert!(there().await);

        let filters = ["evt.reader.said".to_owned()];
        let mut events = reader.consume("desk", &filters).await.unwrap();
        for _ in 0..4 {
            let event = Draft::new("evt.reader.said", json!({}));
            reader.publish(event).await.unwrap();
        }
        let mut next = async || events.next().await.unwrap().unwrap();
        next().await.ack().await.unwrap();
        next().await.term().await.unwrap();
        next().await.into_acker().in_progress().await.unwrap();
        drop(next().await);
        assert!(there().await);
        pass(1);
        assert!(!there().await);
    }

    /// The end of a retired reader that has given a note, by what became of the note. The
    /// cases of an ack and of no answer were measured on nats-server 2.15.3, with other
    /// limits. The rest is as `deleteNotActive`, `checkPending` and `processNak` have it.
    #[tokio::test]
    async fn an_answer_moves_the_end_of_a_retired_reader_as_on_nats() {
        let (hub, clock) = MemoryHub::scripted();
        hub.grant("reader", "note.>");
        let reader = hub.connect("reader");
        let seat = Seat::from_key("control.desk").unwrap();
        let note = Draft::new("note.note", json!({}));
        let place = reader.send_note_to(&seat, note).await.unwrap().place;
        let there = async || !reader.note_readers().await.unwrap().is_empty();
        let s = Duration::from_secs;
        let wait = ACK_WAIT.as_secs();
        // Made with a limit, the answer, and in seconds from its retirement, which is when it
        // gave the note: the answer's time and the reader's end. The limit is 10 s.
        for (limited, answer, answered, end) in [
            (true, None, 2, 2 * wait + 10),
            (false, None, 2, 2 * wait + 10),
            // Before the timer's first look, and after it.
            (true, Some(Ev::Ack), 2, 12),
            (false, Some(Ev::Ack), 2, 10),
            (true, Some(Ev::Ack), 60, 70),
            (false, Some(Ev::Ack), 60, wait + 10),
            (true, Some(Ev::Term), 60, 70),
            (true, Some(Ev::Progress), 60, 60 + 2 * wait + 10),
            (true, Some(Ev::Nak(s(0))), 60, wait + 10),
            (true, Some(Ev::Nak(s(60))), 60, 120 + wait + 10),
        ] {
            let case = format!("{limited} {answer:?} {answered}");
            let inbox = match limited {
                true => reader.expiring_note_inbox("desk", &seat, s(86_400)).await,
                false => reader.note_inbox("desk", &seat).await,
            };
            let mut inbox = inbox.unwrap();
            assert_eq!(inbox.opened_pending, 0, "{case}");
            let held = inbox.deliveries.next().await.unwrap().unwrap();
            assert_eq!((held.place(), held.delivered), (&place, 1), "{case}");
            let held = held.into_acker();
            let retire = async |empty| reader.retire_note_reader("desk", s(10), empty).await;
            assert_eq!(retire(true).await, Ok(false), "{case}");
            assert_eq!(retire(false).await, Ok(true), "{case}");
            let start = clock.now();
            let at = |seconds| start + chrono::Duration::from_std(s(seconds)).unwrap();
            clock.set(at(answered));
            match &answer {
                None => {}
                Some(Ev::Progress) => held.in_progress().await.unwrap(),
                Some(Ev::Nak(delay)) => held.nak(*delay).await.unwrap(),
                Some(Ev::Ack) => held.ack().await.unwrap(),
                Some(Ev::Term) => held.term().await.unwrap(),
            }
            clock.set(at(end - 1));
            assert!(there().await, "{case}");
            clock.set(at(end));
            assert!(!there().await, "{case}");
            // What is held of the one that is gone settles nothing of the next.
            held.ack().await.unwrap();
        }
    }

    /// hgl-ai#3256: a note that was given back and is removed before it is given again is no
    /// longer pending, so it holds back neither the count of a reopened inbox nor the
    /// settlement of the notes after it.
    #[tokio::test]
    async fn a_removed_pending_note_holds_back_no_later_ack() {
        let (hub, _) = MemoryHub::scripted();
        hub.grant("reader", "note.>");
        let reader = hub.connect("reader");
        let seat = Seat::from_key("control.desk").unwrap();
        let note = || Draft::new("note.note", json!({}));
        let mut inbox = reader.note_inbox("desk", &seat).await.unwrap();
        let first = reader.send_note_to(&seat, note()).await.unwrap().place;
        let second = reader.send_note_to(&seat, note()).await.unwrap().place;
        let one = inbox.deliveries.next().await.unwrap().unwrap();
        let two = inbox.deliveries.next().await.unwrap().unwrap();
        assert_eq!((one.place(), two.place()), (&first, &second));
        one.nak(Duration::ZERO).await.unwrap();
        two.ack().await.unwrap();
        // Behind the first, which is still pending, the second is not settled.
        assert!(!reader.settled("reader", "desk", &second).await.unwrap());
        hub.remove(&first);
        assert!(reader.settled("reader", "desk", &second).await.unwrap());
        drop(inbox);
        let reopened = reader.note_inbox("desk", &seat).await.unwrap();
        assert_eq!(reopened.opened_pending, 0);
        // What the first was given and settled as stays on record.
        assert_eq!(hub.events(&first), [Ev::Nak(Duration::ZERO)]);
        assert_eq!(hub.events(&second), [Ev::Ack]);
        // A note after them is settled by its ack alone.
        let third = reader.send_note_to(&seat, note()).await.unwrap().place;
        let mut deliveries = reopened.deliveries;
        deliveries
            .next()
            .await
            .unwrap()
            .unwrap()
            .ack()
            .await
            .unwrap();
        assert!(reader.settled("reader", "desk", &third).await.unwrap());
    }

    /// The filters are what a bounded read reads, as a consumer's are: the events that it
    /// passes by need no limit of their own, and are not given.
    #[tokio::test]
    async fn a_bounded_read_is_limited_by_its_filters() {
        let (hub, _) = MemoryHub::scripted();
        hub.reads("reader", &["evt.a.said".into()]);
        let place = hub.inject("evt.b.said", b"{}".to_vec());
        let reader = hub.connect("reader");
        let through = reader.events_tail().await.unwrap();
        let start = Place::new(EVENTS, 0);
        let step = async |f: &str| reader.event_next(&[f.into()], &start, &through).await;
        assert_eq!(step("evt.a.said").await, Ok(EventStep::Passed(place)));
        assert!(matches!(step("evt.>").await, Err(HubError::Denied { .. })));
        assert_eq!(hub.refused_reads(), [("reader".into(), "evt.>".into())]);
    }

    #[tokio::test]
    async fn the_state_of_a_stream_is_limited_missing_or_cut() {
        let (hub, _) = MemoryHub::scripted();
        let reader = hub.connect("reader");
        // No unit is declared, so each bucket exists.
        assert_eq!(reader.stream_state("doc.feed.x").await.unwrap().last, 0);
        hub.unit("rules", "rules", false);
        assert_eq!(reader.stream_state("doc.rules.x").await.unwrap().last, 0);
        let missing = reader.stream_state("doc.feed.x").await;
        assert!(matches!(missing, Err(HubError::Invalid(_))), "{missing:?}");

        hub.cut("stream:KV_doc_rules", 0);
        let away = reader.stream_state("doc.rules.x").await;
        assert!(
            matches!(away, Err(HubError::Unreachable { .. })),
            "{away:?}"
        );
        assert!(reader.stream_state("doc.rules.x").await.is_ok());

        hub.reads("reader", &["doc.rules.fleet.>".into(), "evt.feed.x".into()]);
        for open in ["doc.rules.fleet.>", "doc.rules.fleet.a", "evt.feed.x"] {
            assert!(reader.stream_state(open).await.is_ok(), "{open}");
        }
        for closed in ["doc.rules.>", "evt.>"] {
            let refused = reader.stream_state(closed).await;
            assert!(
                matches!(refused, Err(HubError::Denied { .. })),
                "{refused:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_bucket_made_again_holds_nothing_of_the_old() {
        let (hub, _) = MemoryHub::scripted();
        let docs = hub.connect("docs");
        let other = hub.connect("other");
        other.doc_create("doc.other.a", 1.into()).await.unwrap();
        let first = docs.doc_create("doc.docs.a", 1.into()).await.unwrap();
        docs.doc_create("doc.docs.b", 1.into()).await.unwrap();
        let mut watch = docs.doc_watch("doc.docs.a").await.unwrap();
        assert_eq!(watch.next().await.unwrap().unwrap().revision, first);

        let mut behind = docs.doc_watch("doc.docs.b").await.unwrap();
        let mut others = other.doc_watch("doc.other.a").await.unwrap();
        others.next().await.unwrap().unwrap();

        hub.remake_stream("KV_doc_docs");
        for old in [&mut watch, &mut behind] {
            let ended = old.next().await.unwrap();
            assert!(matches!(ended, Err(HubError::Invalid(_))), "{ended:?}");
            assert!(old.next().await.is_none());
        }
        assert!(futures::poll!(others.next()).is_pending());
        assert_eq!(docs.doc_get("doc.docs.a").await.unwrap(), None);
        assert_eq!(docs.doc_get_at("doc.docs.a", first).await.unwrap(), None);
        assert_eq!(
            docs.doc_keys("doc.docs.").await.unwrap(),
            Vec::<String>::new()
        );
        // The same revision, of the new bucket.
        let again = docs.doc_create("doc.docs.a", 2.into()).await.unwrap();
        assert_eq!(again, first);
        let doc = docs.doc_get_at("doc.docs.a", again).await.unwrap().unwrap();
        assert_eq!(doc.value, 2);
        assert!(other.doc_get("doc.other.a").await.unwrap().is_some());
    }

    /// The place comes again in the stream made again, and what was done with the old
    /// message there is none of the new one's, a late delivery's progress too.
    #[tokio::test]
    async fn what_was_done_at_a_place_stays_with_its_message() {
        let (hub, _) = MemoryHub::scripted();
        let feed = hub.connect("feed");
        let said = || Draft::new("evt.feed.said", json!({}));
        let mut reader = feed.consume("all", &["evt.feed.>".into()]).await.unwrap();
        let old = feed.publish(said()).await.unwrap().place;
        reader.next().await.unwrap().unwrap().ack().await.unwrap();
        hub.redeliver(&old);
        let mut late = feed.consume("late", &["evt.feed.>".into()]).await.unwrap();
        let held = late.next().await.unwrap().unwrap().into_acker();
        held.in_progress().await.unwrap();
        assert_eq!(
            (hub.events(&old), hub.progress_count(&old)),
            (vec![Ev::Ack], 1)
        );

        hub.remake_stream(EVENTS);
        assert!(hub.events(&old).is_empty());
        let new = feed.publish(said()).await.unwrap().place;
        assert_eq!(new, old);
        held.in_progress().await.unwrap();
        held.term().await.unwrap();
        assert_eq!((hub.events(&new), hub.progress_count(&new)), (vec![], 0));
        let given = reader.next().await.unwrap().unwrap();
        given.in_progress().await.unwrap();
        given.ack().await.unwrap();
        assert_eq!(
            (hub.events(&new), hub.progress_count(&new)),
            (vec![Ev::Ack], 1)
        );
    }

    /// hgl-ai#7651: a publish held while the stream is made again, gets the same events from
    /// another sender and comes to the same sequence, and released once their ids are
    /// forgotten. The sequence alone admits it as a second copy, and so would the id of a
    /// last event that is sent again (`tail-1`). The fence refuses it.
    #[tokio::test]
    async fn a_fence_refuses_a_late_append_to_a_stream_made_again() {
        let said = |id: &str| Draft::new("evt.feed.said", json!({})).id(id);
        for fenced in [false, true] {
            let (hub, clock) = MemoryHub::scripted();
            let feed = hub.connect("feed");
            let (late, seq) = if fenced {
                feed.publish(said("tail-1")).await.unwrap();
                let marker = Draft::new("evt.feed.fence", json!({}));
                let fence = feed.events_fence(marker).await.unwrap();
                (said("sent-1").expected_events_fence(&fence), fence.seq)
            } else {
                feed.publish(said("first-1")).await.unwrap();
                let seq = feed.publish(said("tail-1")).await.unwrap().place.seq;
                (said("sent-1").expected_events_tail(seq), seq)
            };

            let gate = hub.gate("publish:evt.feed.said");
            let replace = async {
                gate.reached().await;
                hub.remake_stream(EVENTS);
                feed.publish(said("sent-1")).await.unwrap();
                let tail = feed.publish(said("tail-1")).await.unwrap().place;
                assert_eq!(tail.seq, seq);
                clock.advance(chrono::TimeDelta::from_std(DUPLICATE_WINDOW).unwrap());
                gate.open();
            };
            let (late, ()) = tokio::join!(feed.publish(late), replace);
            let end = feed.events_tail().await.unwrap().seq;
            if fenced {
                let refused = HubError::Conflict {
                    key: "evt.feed.said".into(),
                    expected: seq,
                };
                assert_eq!((late.unwrap_err(), end), (refused, seq));
            } else {
                assert_eq!((late.unwrap().duplicate, end), (false, seq + 1));
            }
        }
    }

    /// The marker is in one of the two streams, and it is not known in which.
    #[tokio::test]
    async fn a_stream_made_again_while_a_fence_is_taken_gives_none() {
        let (hub, _) = MemoryHub::scripted();
        let feed = hub.connect("feed");
        let marker = || Draft::new("evt.feed.fence", json!({}));
        let gate = hub.gate("publish:evt.feed.fence");
        let replace = async {
            gate.reached().await;
            hub.remake_stream(EVENTS);
            gate.open();
        };
        let (fence, ()) = tokio::join!(feed.events_fence(marker()), replace);
        let refused = HubError::Conflict {
            key: "evt.feed.fence".into(),
            expected: 1,
        };
        assert_eq!(fence.unwrap_err(), refused);
        assert_eq!(feed.events_fence(marker()).await.unwrap().seq, 2);
    }

    #[tokio::test]
    async fn only_a_stream_that_has_a_state_is_made_again() {
        let (hub, _) = MemoryHub::scripted();
        let docs = hub.connect("docs");
        docs.doc_create("doc.docs.a.b", 1.into()).await.unwrap();
        let before = docs.stream_state("doc.docs.>").await.unwrap();
        for bad in ["KV_doc_docs.a", "KV_doc_", "KV_doc_*", "NOTE", "docs"] {
            let hub = std::panic::AssertUnwindSafe(&hub);
            let made = std::panic::catch_unwind(|| hub.remake_stream(bad));
            assert!(made.is_err(), "{bad}");
        }
        assert!(docs.doc_get("doc.docs.a.b").await.unwrap().is_some());
        assert_eq!(docs.stream_state("doc.docs.>").await.unwrap(), before);
    }

    /// The hub on NATS refuses this purge, so it is not in the suite.
    #[tokio::test]
    async fn a_purge_takes_the_revisions_and_the_marker_before_it() {
        let (hub, _) = MemoryHub::scripted();
        let docs = hub.connect("docs");
        let name = "doc.docs.a";
        let held = async || {
            let state = docs.stream_state(name).await.unwrap();
            (state.created, (state.keys, state.messages, state.bytes))
        };
        // The name, and a value of one digit; a marker is the name alone.
        let (name_len, whole) = (name.len() as u64, name.len() as u64 + 1);
        let first = docs.doc_create(name, 1.into()).await.unwrap();
        assert_eq!(held().await.1, (1, 1, whole));
        docs.doc_delete(name, first).await.unwrap();
        assert_eq!(held().await.1, (1, 1, name_len));
        let again = docs.doc_create(name, 2.into()).await.unwrap();
        let (created, figures) = held().await;
        assert_eq!(figures, (1, 2, name_len + whole));
        docs.doc_purge_before(name, again, created).await.unwrap();
        assert_eq!(held().await.1, (1, 1, whole));
        let last = docs.doc_update(name, 3.into(), again).await.unwrap();
        assert_eq!(held().await.1, (1, 2, 2 * whole));
        docs.doc_purge_before(name, last, created).await.unwrap();
        assert_eq!(held().await.1, (1, 1, whole));
    }

    #[tokio::test]
    async fn the_operator_has_no_bucket() {
        let (hub, _) = MemoryHub::scripted();
        hub.rights(&json!({"operator": "op"}));
        hub.rights(&json!({"unit": "rules", "identity": "rules"}));
        let reader = hub.connect("rules");
        assert_eq!(reader.stream_state("doc.rules.x").await.unwrap().last, 0);
        let missing = reader.stream_state("doc.operator.x").await;
        assert!(matches!(missing, Err(HubError::Invalid(_))), "{missing:?}");
    }

    #[tokio::test]
    async fn retargeting_ends_a_waiting_inbox() {
        let (hub, _) = MemoryHub::scripted();
        let reader = hub.connect("reader");
        let seat = Seat::from_key("worker.impl.x.1").unwrap();
        let other = Seat::from_key("worker.impl.x.2").unwrap();
        let mut notes = reader.note_inbox("work", &seat).await.unwrap().deliveries;
        assert!(futures::poll!(notes.next()).is_pending());
        drop(
            reader
                .consume("work", &other.note_filters().unwrap())
                .await
                .unwrap(),
        );
        assert!(matches!(
            futures::poll!(notes.next()),
            std::task::Poll::Ready(Some(Err(HubError::Invalid(_))))
        ));
        assert!(notes.next().await.is_none());
    }

    #[tokio::test]
    async fn inbox_checks_the_note_filters_of_a_mixed_durable() {
        let (hub, _) = MemoryHub::scripted();
        let reader = hub.connect("reader");
        let seat = Seat::from_key("control.desk").unwrap();
        let mut filters = seat.note_filters().unwrap();
        filters.reverse();
        filters.push("evt.reader.>".into());
        let mut mixed = reader.consume("desk", &filters).await.unwrap();
        let event = reader
            .publish(Draft::new("evt.reader.x", json!({})))
            .await
            .unwrap();
        mixed.next().await.unwrap().unwrap().ack().await.unwrap();
        let desk = &hub.note_readers("reader")[0];
        assert_eq!(hub.given(desk, &event.place), 1);
        drop(mixed);
        let other = Seat::from_key("control.other").unwrap();
        assert!(matches!(
            reader.note_inbox("desk", &other).await,
            Err(HubError::Invalid(_))
        ));
        reader.note_inbox("desk", &seat).await.unwrap();
    }

    #[tokio::test]
    async fn inbox_checks_both_control_subjects_and_replaces_a_stale_handle() {
        let (hub, _) = MemoryHub::scripted();
        let seat = Seat::from_key("control.desk_5fa").unwrap();
        let reader = hub.connect("reader");
        hub.reads("reader", &["note.control.desk_5fa".into()]);
        assert!(matches!(reader.note_inbox("inbox", &seat).await,
            Err(HubError::Denied { subject, .. }) if subject == "note.desk_a"));
        assert_eq!(
            hub.refused_reads(),
            [("reader".into(), "note.desk_a".into())]
        );
        hub.reads("reader", &["note.desk_a".into()]);
        let mut notes = reader.note_inbox("inbox", &seat).await.unwrap().deliveries;
        hub.grant("noter", "note.>");
        let sent = hub
            .connect("noter")
            .send_note("desk_a", Draft::new("note.note", json!({})))
            .await
            .unwrap();
        let old = notes.next().await.unwrap().unwrap().into_acker();
        hub.redeliver(&sent.place);
        let new = notes.next().await.unwrap().unwrap();
        old.superseded();
        assert_eq!((new.place(), new.delivered), (&sent.place, 2));
        assert!(futures::poll!(notes.next()).is_pending());
        assert!(hub.events(&sent.place).is_empty());
        new.ack().await.unwrap();
        assert_eq!(hub.events(&sent.place), [Ev::Ack]);
    }

    #[tokio::test]
    async fn a_dropped_delivery_comes_again() {
        let (hub, _clock) = MemoryHub::scripted();
        let c = hub.connect("u");
        let p = c.publish(Draft::new("evt.u.x", json!(1))).await.unwrap();
        let mut d = c.consume("c", &["evt.u.>".into()]).await.unwrap();
        drop(d.next().await.unwrap().unwrap());
        let again = d.next().await.unwrap().unwrap();
        assert_eq!((again.place(), again.delivered), (&p.place, 2));
    }

    #[tokio::test]
    async fn a_nak_comes_again_after_its_delay_and_a_term_never() {
        let (hub, clock) = MemoryHub::scripted();
        let c = hub.connect("u");
        let first = c.publish(Draft::new("evt.u.x", json!(1))).await.unwrap();
        let mut d = c.consume("c", &["evt.u.>".into()]).await.unwrap();
        let got = d.next().await.unwrap().unwrap();
        got.in_progress().await.unwrap();
        got.nak(Duration::from_secs(15)).await.unwrap();
        // Not before its time: the next one given is the one published after it.
        let second = c.publish(Draft::new("evt.u.x", json!(2))).await.unwrap();
        let next = d.next().await.unwrap().unwrap();
        assert_eq!(next.place(), &second.place);
        next.term().await.unwrap();
        clock.advance(chrono::Duration::seconds(15));
        let again = d.next().await.unwrap().unwrap();
        assert_eq!((again.place(), again.delivered), (&first.place, 2));
        again.ack().await.unwrap();
        let nak = Ev::Nak(Duration::from_secs(15));
        assert_eq!(hub.events(&first.place), [nak, Ev::Ack]);
        assert_eq!(hub.progress_count(&first.place), 1);
        assert_eq!(hub.events(&second.place), [Ev::Term]);
        assert_eq!(hub.sent_calls().len(), 2);
    }

    #[tokio::test]
    async fn rights_are_granted_and_limited() {
        let (hub, _clock) = MemoryHub::scripted();
        hub.grant("bridge-1", "evt.roles.>");
        hub.only("req.*.override", &["operator"]);
        let bridge = hub.connect("bridge-1");
        bridge
            .publish(Draft::new("evt.roles.ready", json!({})))
            .await
            .unwrap();
        let until = hub.clock.now();
        let ask = Draft::new("req.lander.override", json!({}));
        assert!(matches!(
            bridge.request(ask.clone(), until).await,
            Err(HubError::Denied { .. })
        ));
        let op = hub.connect("operator");
        let answer = op.request(ask, until).await.unwrap();
        assert!(matches!(answer, Answer::NoAnswer { .. }));
    }

    /// A request id is bound to its subject, its sender and its body while it waits,
    /// and each asker that waits on it has the reply.
    #[tokio::test]
    async fn a_request_id_is_bound_and_every_asker_has_the_reply() {
        let (hub, clock) = MemoryHub::scripted();
        hub.only("req.a.x", &["op", "op2"]);
        hub.only("req.b.x", &["op"]);
        let op = hub.connect("op");
        let until = clock.now() + chrono::Duration::seconds(30);
        let ask = |kind: &str, n: u64| Draft::new(kind, json!({ "n": n })).id("r1");
        // The same id to another unit is another request.
        let mut a = hub.connect("a").requests("a").await.unwrap();
        let mut b = hub.connect("b").requests("b").await.unwrap();
        let first = op.request(ask("req.a.x", 1), until);
        let second = op.request(ask("req.a.x", 1), until);
        let other = op.request(ask("req.b.x", 1), until);
        let differs = async {
            let changed = op.request(ask("req.a.x", 2), until).await;
            assert!(matches!(changed, Err(HubError::Invalid(_))), "{changed:?}");
            let stranger = hub.connect("op2").request(ask("req.a.x", 1), until).await;
            assert!(
                matches!(stranger, Err(HubError::Invalid(_))),
                "{stranger:?}"
            );
        };
        let serve = async {
            for (taken, unit) in [(&mut a, "a"), (&mut b, "b")] {
                let got = taken.next().await.unwrap().unwrap();
                let m = got.message.as_ref().unwrap().clone();
                let answerer = hub.connect(unit);
                let body = json!({ "id": m.env.id, "state": "done", "value": unit });
                answerer.answer(&m, body).await.unwrap();
                got.ack().await.unwrap();
            }
        };
        let (first, second, other, (), ()) = tokio::join!(first, second, other, differs, serve);
        for (answer, unit) in [(first, "a"), (second, "a"), (other, "b")] {
            let Answer::Reply(r) = answer.unwrap() else {
                panic!("no reply")
            };
            assert_eq!(r.body["value"], unit);
        }
    }

    #[tokio::test]
    async fn a_retry_that_joins_an_answered_request_has_its_reply() {
        let (hub, clock) = MemoryHub::scripted();
        hub.only("req.a.x", &["op"]);
        let op = hub.connect("op");
        let until = clock.now() + chrono::Duration::seconds(30);
        let long = "x".repeat(160);
        let ask = || Draft::new("req.a.x", json!({})).id(&long);
        let mut a = hub.connect("a").requests("a").await.unwrap();
        let serve = async {
            let got = a.next().await.unwrap().unwrap();
            let m = got.message.as_ref().unwrap().clone();
            // The inbox is the hub's token, not the id: bounded.
            assert!(!m.env.reply.as_ref().unwrap().contains(&long));
            let (answerer, body) = (hub.connect("a"), json!({ "id": long, "state": "done" }));
            let mut elsewhere = m.clone();
            elsewhere.env.reply = Some("_INBOX.op.elsewhere".into());
            let mut moved = m.clone();
            moved.place = Place::new(REQUESTS, 99);
            for other in [elsewhere, moved] {
                let refused = answerer.answer(&other, body.clone()).await;
                assert!(matches!(refused, Err(HubError::Invalid(_))));
            }
            answerer.answer(&m, body).await.unwrap();
            got
        };
        let (first, _unacked) = tokio::join!(op.request(ask(), until), serve);
        assert!(matches!(first, Ok(Answer::Reply(_))));
        // Answered, not yet acknowledged: a retry joins it and has its reply.
        assert!(matches!(
            op.request(ask(), until).await,
            Ok(Answer::Reply(_))
        ));
        // Another major version is another request.
        let v2 = op.request(ask().v(2), until).await;
        assert!(matches!(v2, Err(HubError::Invalid(_))));
    }

    fn denied<T>(r: &Result<T>) -> bool {
        matches!(r, Err(HubError::Denied { .. }))
    }

    /// A read limit lets an identity read what its filters cover and its own unit's
    /// names, in every way that the hub reads; it keeps each read it refused, once.
    #[tokio::test]
    async fn a_read_limit_holds_every_way_of_reading() {
        let (hub, _clock) = MemoryHub::scripted();
        let keeper = hub.connect("keeper");
        for said in ["x", "y"] {
            let draft = Draft::new(format!("evt.keeper.{said}"), json!({})).id(said);
            keeper.publish(draft).await.unwrap();
        }
        let shelf = keeper
            .doc_create("doc.keeper.shelf.a", json!(1))
            .await
            .unwrap();
        keeper
            .doc_create("doc.keeper.mine.b", json!(2))
            .await
            .unwrap();
        hub.reads(
            "reader",
            &["doc.keeper.shelf.>".into(), "evt.keeper.x".into()],
        );
        let reader = hub.connect("reader");
        // Documents: by name, at a revision, watched and by prefix.
        assert!(
            reader
                .doc_get("doc.keeper.shelf.a")
                .await
                .unwrap()
                .is_some()
        );
        assert!(reader.doc_get_at("doc.keeper.shelf.a", shelf).await.is_ok());
        assert!(reader.doc_watch("doc.keeper.shelf.a").await.is_ok());
        assert_eq!(
            reader.doc_keys("doc.keeper.shelf.").await.unwrap(),
            ["doc.keeper.shelf.a"]
        );
        assert!(denied(&reader.doc_get("doc.keeper.mine.b").await));
        assert!(denied(&reader.doc_get_at("doc.keeper.mine.b", shelf).await));
        assert!(denied(
            &reader.doc_watch("doc.keeper.mine.b").await.map(drop)
        ));
        assert!(denied(&reader.doc_get("doc.keeper.shelfy.a").await));
        assert!(denied(&reader.doc_keys("doc.keeper.").await));
        assert!(denied(&reader.doc_keys("doc.keeper.sh").await));
        // Events: by a filter that the limit covers, and by id.
        assert!(reader.consume("d", &["evt.keeper.x".into()]).await.is_ok());
        assert!(denied(
            &reader
                .consume("d", &["evt.keeper.>".into()])
                .await
                .map(drop)
        ));
        assert!(denied(
            &reader.consume("d", &["evt.>".into()]).await.map(drop)
        ));
        assert!(reader.fetch("x").await.unwrap().is_some());
        assert!(denied(&reader.fetch("y").await));
        assert_eq!(reader.fetch("none").await.unwrap(), None);
        // Its own unit's names are its own; the limit is of the one it names.
        reader.doc_create("doc.reader.k", json!(3)).await.unwrap();
        assert!(reader.doc_get("doc.reader.k").await.unwrap().is_some());
        assert!(
            reader
                .consume("own", &["evt.reader.>".into()])
                .await
                .is_ok()
        );
        assert!(
            hub.connect("other")
                .doc_get("doc.keeper.mine.b")
                .await
                .is_ok()
        );
        let refused = hub.refused_reads();
        assert!(
            refused.iter().all(|(who, _)| who == "reader"),
            "{refused:?}"
        );
        let names: Vec<&str> = refused.iter().map(|(_, n)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "doc.keeper.mine.b",
                "doc.keeper.shelfy.a",
                "doc.keeper.>",
                "doc.keeper.sh",
                "evt.keeper.>",
                "evt.>",
                "evt.keeper.y"
            ]
        );
    }

    /// The suite's units with a `unit.toml` each, as a layout with units holds them.
    #[tokio::test]
    async fn a_fetch_goes_by_the_reads_of_a_layout_with_units() {
        let (hub, _clock) = MemoryHub::scripted();
        let (hub_tomls, unit_tomls) = hub_suite::units_that_fetch();
        for (_, text) in &hub_tomls {
            hub.rights(&toml::from_str(text).unwrap());
        }
        for (_, text) in &unit_tomls {
            let unit: UnitToml = toml::from_str(text).unwrap();
            hub.reads(&unit.name, &reads_of(&unit));
        }
        let connect = async |id: &str| {
            let hub: Arc<dyn Hub> = Arc::new(hub.connect(id));
            hub
        };
        let remove = async |place: &Place| hub.remove(place);
        hub_suite::fetches_by_the_reads_of_its_unit(connect, remove).await;
        // Each refusal is found by the player, that of an id with no message too.
        let refused = |who: &str, what: &str| (who.to_owned(), what.to_owned());
        assert_eq!(
            hub.refused_reads(),
            [
                refused("sender", "note.>"),
                refused("reader", "evt.teller.other"),
                refused("sender", "doc.teller.a.x"),
                refused("reader", "doc.teller.>"),
            ]
        );
    }

    /// A row adds its read to its own unit's limit, and limits no unit that has none. One
    /// that writes adds no read. A row for a single operation adds only that operation.
    #[tokio::test]
    async fn a_row_adds_a_read_that_is_whole_on_nats() {
        let (hub, _clock) = MemoryHub::scripted();
        hub.rights(&json!({ "unit": "keeper", "identity": "keeper" }));
        let keeper = hub.connect("keeper");
        let doc = "doc.keeper.a.x";
        keeper.doc_create(doc, json!(1)).await.unwrap();
        let event = Draft::new("evt.keeper.x", json!({})).id("x");
        let event = keeper.publish(event).await.unwrap().place;
        let keys =
            |kind: &str, keys: &str| json!({ "kind": kind, "bucket": "doc_keeper", "keys": keys });
        let of = |kind: &str, stream: &str| json!({ "kind": kind, "stream": stream });
        let feed = |kind: &str| json!({ "kind": kind, "stream": "EVT", "consumer": "c" });
        let last = json!({ "kind": "last-for-subject", "stream": "EVT",
            "subject": "evt.keeper.x" });
        // The target and the access of a row; whether it adds the document, and the event.
        let rows = [
            (keys("keys", ">"), "r", true, false),
            (keys("keys", ">"), "rw", true, false),
            (keys("keys", ">"), "w", false, false),
            (keys("keys", "a.>"), "r", false, false),
            (keys("direct-keys", ">"), "r", true, false),
            (of("stream", "EVT"), "r", false, true),
            (of("stream", "KV_doc_keeper"), "r", false, false),
            (of("by-sequence", "EVT"), "r", false, false),
            (of("by-sequence", "KV_doc_keeper"), "r", false, false),
            (feed("feed"), "r", false, false),
            (feed("provisioned-feed"), "r", false, false),
            (last, "r", false, false),
        ];
        for (i, (target, access, reads_doc, reads_event)) in rows.into_iter().enumerate() {
            let what = format!("{access} {target}");
            // A target that the layout cannot read would add nothing for another reason.
            crate::testing::layout::Target::deserialize(&target).expect(&what);
            let unit = format!("reader{i}");
            hub.rights(&json!({ "unit": unit, "identity": unit,
                "access": [{ "target": target, "access": access }] }));
            let reader = hub.connect(&unit);
            assert!(reader.doc_get(doc).await.is_ok(), "{what}");
            hub.reads(&unit, &[]);
            assert_eq!(denied(&reader.doc_get(doc).await), !reads_doc, "{what}");
            assert_eq!(denied(&reader.fetch("x").await), !reads_event, "{what}");
            let by_sequence = target == of("by-sequence", "EVT");
            assert_eq!(
                denied(&reader.read_at(&event).await),
                !(reads_event || by_sequence),
                "{what}"
            );
            let every_key = reads_doc && target["kind"] == "keys";
            assert_eq!(
                denied(&reader.doc_get_at(doc, Revision(1)).await),
                !every_key,
                "{what}"
            );
        }
        hub.reads("other", &[]);
        assert!(denied(&hub.connect("other").doc_get(doc).await));
    }

    /// A prefix that ends inside a token reaches its siblings: an exact name read does not
    /// list them, and the refusal names the prefix.
    #[tokio::test]
    async fn a_prefix_inside_a_token_lists_no_sibling() {
        let (hub, _clock) = MemoryHub::scripted();
        let deploy = hub.connect("deploy");
        for name in ["doc.deploy.set", "doc.deploy.set.x", "doc.deploy.settings"] {
            deploy.doc_create(name, json!(1)).await.unwrap();
        }
        hub.reads("reader", &["doc.deploy.set".into()]);
        let reader = hub.connect("reader");
        assert!(reader.doc_get("doc.deploy.set").await.unwrap().is_some());
        assert!(denied(&reader.doc_keys("doc.deploy.set").await));
        assert!(denied(&reader.doc_keys("doc.deploy.set.").await));
        assert!(denied(&reader.doc_keys("doc").await));
        let names: Vec<String> = hub.refused_reads().into_iter().map(|(_, n)| n).collect();
        assert_eq!(names, ["doc.deploy.set", "doc.deploy.set.>", "doc"]);
        // Read as a unit's stem and under it, the listing is of what the limit covers.
        hub.reads("lister", &["doc.deploy.>".into()]);
        let lister = hub.connect("lister");
        assert_eq!(lister.doc_keys("doc.deploy.set").await.unwrap().len(), 3);
    }

    /// A limit that names a unit holds each identity of it, on each host.
    #[tokio::test]
    async fn a_read_limit_of_a_unit_holds_its_identities() {
        let (hub, _clock) = MemoryHub::scripted();
        hub.unit("keeper", "keeper-svc", true);
        hub.reads("keeper", &[]);
        let keeper = hub.connect("keeper-svc.host-a");
        assert!(matches!(
            keeper.doc_get("doc.other.k").await,
            Err(HubError::Denied { .. })
        ));
        assert!(keeper.doc_get("doc.keeper.k").await.is_ok());
        assert!(hub.connect("other").doc_get("doc.other.k").await.is_ok());
    }

    #[tokio::test]
    async fn the_rights_of_a_hub_toml() {
        let (hub, clock) = MemoryHub::scripted();
        hub.rights(&json!({
            "unit": "bridge", "identity": "bridge", "per_host": true,
            "access": [{ "target": { "kind": "subjects", "subject": "note.>" }, "access": "w" }],
            "request": [{ "name": "req.bridge.run", "senders": ["coordinator"] }]
        }));
        let bridge = hub.connect("bridge.host-a");
        bridge
            .send_note("w1", Draft::new("note.moved", json!({})))
            .await
            .unwrap();
        let until = clock.now();
        let run = Draft::new("req.bridge.run", json!({}));
        assert!(matches!(
            hub.connect("operator").request(run.clone(), until).await,
            Err(HubError::Denied { .. })
        ));
        let answer = hub.connect("coordinator").request(run, until).await;
        assert!(matches!(answer, Ok(Answer::NoAnswer { .. })));
        hub.rights(&json!({
            "unit": "keeper", "identity": "keeper-svc",
            "request": [{ "name": "req.keeper.x", "senders": ["bridge"], "roles": ["reviewer"] }]
        }));
        // The declared identity has the unit's rights; its name, or a host's, has not.
        let write = async |who: &str| hub.connect(who).doc_create("doc.keeper.k", json!(1)).await;
        for other in ["keeper", "keeper-svc.host-a"] {
            assert!(matches!(write(other).await, Err(HubError::Denied { .. })));
        }
        assert!(write("keeper-svc").await.is_ok());
        // A row that names roles: a bridge asks it only for one of them.
        let mut x = Draft::new("req.keeper.x", json!({}));
        let denied = bridge.request(x.clone(), until).await;
        assert!(matches!(denied, Err(HubError::Denied { .. })));
        x.role = Some("reviewer".into());
        let asked = bridge.request(x, until).await;
        assert!(matches!(asked, Ok(Answer::NoAnswer { .. })));
    }

    fn example(name: &str) -> Value {
        let dir = crate::testing::data::contracts().join("common/file.hub.v1.examples/ok");
        let text = std::fs::read_to_string(dir.join(format!("{name}.json"))).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    /// `file.hub.v1`: a row's roles are of a bridge's asks. In the builder's example the
    /// coordinator, deploy and the operator ask `req.builder.again` with no role; a bridge
    /// asks it only as a controller.
    #[tokio::test]
    async fn roles_hold_of_a_bridge_alone() {
        let (hub, clock) = MemoryHub::scripted();
        for name in ["common", "builder", "bridge"] {
            hub.rights(&example(name));
        }
        let until = clock.now();
        let again = Draft::new("req.builder.again", json!({}));
        let ask = async |who: &str, role: Option<&str>| {
            let mut draft = again.clone();
            draft.role = role.map(str::to_owned);
            hub.connect(who).request(draft, until).await
        };
        for who in ["coordinator", "deploy", "operator"] {
            assert!(ask(who, None).await.is_ok(), "{who}");
            assert!(ask(who, Some("reviewer")).await.is_ok(), "{who}");
        }
        assert!(denied(&ask("bridge.host-a", None).await));
        assert!(denied(&ask("bridge.host-a", Some("reviewer")).await));
        assert!(ask("bridge.host-a", Some("controller")).await.is_ok());
        // A unit that the row does not name, with a role or none.
        assert!(denied(&ask("lander", Some("controller")).await));
    }

    /// A row, a grant and the operator go by the declared identity: a unit whose identity
    /// is another name is not a connection of its name, and nor is an operator of another
    /// identity.
    #[tokio::test]
    async fn rows_and_grants_go_by_the_declared_identity() {
        let (hub, clock) = MemoryHub::scripted();
        hub.rights(&json!({
            "unit": "keeper", "identity": "keeper-svc", "per_host": true,
            "access": [{ "target": { "kind": "subjects", "subject": "note.>" }, "access": "w" }],
        }));
        hub.rights(&json!({
            "unit": "shelf", "identity": "shelf",
            "request": [{ "name": "req.shelf.count", "senders": ["keeper", "operator"] }]
        }));
        hub.rights(&json!({ "operator": "ops", "stream": [] }));
        let until = clock.now();
        let count = Draft::new("req.shelf.count", json!({}));
        let ask = async |who: &str| hub.connect(who).request(count.clone(), until).await;
        let note = async |who: &str| {
            let draft = Draft::new("note.moved", json!({}));
            hub.connect(who).send_note("w1", draft).await
        };
        for host in ["keeper-svc.host-a", "keeper-svc.host-b"] {
            assert!(ask(host).await.is_ok(), "{host}");
            assert!(note(host).await.is_ok(), "{host}");
        }
        for name in ["keeper", "keeper.host-a"] {
            assert!(denied(&ask(name).await), "{name}");
            assert!(denied(&note(name).await), "{name}");
        }
        // The operator is its configured identity.
        assert!(ask("ops").await.is_ok());
        assert!(denied(&ask("operator").await));
        assert_eq!(hub.identity_of("operator", "h"), "ops");
    }

    /// A draft that no reader can read is not a send: it is not counted in what was sent,
    /// also under an id already stored.
    #[tokio::test]
    async fn an_unreadable_draft_is_not_counted_as_sent() {
        let (hub, _clock) = MemoryHub::scripted();
        let u = hub.connect("u");
        u.publish(Draft::new("evt.u.x", json!(1)).id("e1"))
            .await
            .unwrap();
        for draft in [
            Draft::new("evt.u.x", json!(1)).id("e1").v(0),
            Draft::new("evt.u.x", json!(1)).id("e2").v(0),
        ] {
            assert!(matches!(u.publish(draft).await, Err(HubError::Invalid(_))));
        }
        assert_eq!(hub.sent_calls(), [("evt.u.x".to_owned(), "e1".to_owned())]);
    }

    /// Adding the generated reply subject can push `env.reply` past `envelope.v1`'s
    /// 256-character limit; the memory hub must reject it before storing or counting it.
    #[tokio::test]
    async fn a_request_whose_reply_subject_is_too_long_is_refused_and_not_stored() {
        let (hub, clock) = MemoryHub::scripted();
        let long_unit = "a".repeat(220);
        let long_kind = format!("req.{long_unit}.x");
        hub.only(&long_kind, &["op"]);
        let op = hub.connect("op");
        let err = op
            .request(Draft::new(&long_kind, json!({})).id("r1"), clock.now())
            .await;
        assert!(matches!(err, Err(HubError::Invalid(_))), "{err:?}");
        assert!(hub.stored().is_empty());
        assert!(hub.sent_calls().is_empty());

        // `_reply.` (7) + unit (213) + `.` (1) + `op` (2) + `.` (1) + 32 hex = 256.
        let fit_unit = "a".repeat(213);
        let fit_kind = format!("req.{fit_unit}.x");
        hub.only(&fit_kind, &["op"]);
        let ok = op
            .request(Draft::new(&fit_kind, json!({})).id("r2"), clock.now())
            .await;
        assert_eq!(ok.unwrap(), Answer::NoAnswer { id: "r2".into() });
        let mut requests = hub.connect(&fit_unit).requests(&fit_unit).await.unwrap();
        let delivery = requests.next().await.unwrap().unwrap();
        let msg = delivery.message.unwrap();
        assert_eq!(msg.env.reply.as_deref().unwrap().chars().count(), 256);

        // Readable retries that conflict on binding are still counted in `sent_calls`.
        let conflict = op
            .request(
                Draft::new(&fit_kind, json!({"other": 1})).id("r2"),
                clock.now(),
            )
            .await;
        assert!(
            matches!(conflict, Err(HubError::Invalid(_))),
            "{conflict:?}"
        );
        assert_eq!(
            hub.sent_calls(),
            [(fit_kind.clone(), "r2".into()), (fit_kind, "r2".into())]
        );
    }

    /// Where the units that answer are named, a request to another fails as it is sent,
    /// and is kept; one to a unit named waits for its taker.
    #[tokio::test]
    async fn a_request_that_no_unit_here_takes_fails_as_it_is_sent() {
        let (hub, clock) = MemoryHub::scripted();
        hub.only("req.>", &["asker"]);
        hub.answered_by(&["a".to_owned()]);
        let asker = hub.connect("asker");
        let until = clock.now();
        let lost = asker.request(Draft::new("req.b.x", json!({})), until).await;
        assert_eq!(lost, Err(HubError::NoRoute("req.b.x".into())));
        let kept = asker.request(Draft::new("req.a.x", json!({})), until).await;
        assert!(matches!(kept, Ok(Answer::NoAnswer { .. })));
        assert_eq!(hub.unrouted(), [("asker".to_owned(), "req.b.x".to_owned())]);
        assert!(hub.stored().iter().all(|s| s.subject == "req.a.x"));
    }

    /// An event or note injected is fetched by its id at its place; the first of an id
    /// keeps it, and one that is malformed is stored with none.
    #[tokio::test]
    async fn an_injected_message_is_fetched_by_its_id() {
        let (hub, _clock) = MemoryHub::scripted();
        let said = |n: u64| {
            let m = json!({ "env": { "id": "e1", "kind": "evt.u.x", "v": 1,
                "time": "20261218T000000Z", "sender": "u" }, "body": { "n": n } });
            serde_json::to_vec(&m).unwrap()
        };
        let first = hub.inject("evt.u.x", said(1));
        hub.inject("evt.u.x", said(2));
        hub.inject("evt.u.x", b"not json".to_vec());
        let got = hub.connect("r").fetch("e1").await.unwrap().unwrap();
        assert_eq!((got.place, got.body), (first, json!({ "n": 1 })));
        // Published under that id, it is the one injected.
        let u = hub.connect("u");
        let again = u.publish(Draft::new("evt.u.x", json!(3)).id("e1")).await;
        assert!(again.unwrap().duplicate);
    }

    /// As on NATS, an id is admitted once for the layout's window only: the same one after it
    /// is another message, and a fetch still finds the first.
    #[tokio::test]
    async fn an_id_is_admitted_once_for_the_layouts_window() {
        let (hub, clock) = MemoryHub::scripted();
        hub.grant("u", "note.>");
        let u = hub.connect("u");
        let event = |n: u64| u.publish(Draft::new("evt.u.x", json!(n)).id("e"));
        let note = |n: u64| u.send_note("s", Draft::new("note.x", json!(n)).id("n"));
        let first = (event(1).await.unwrap(), note(1).await.unwrap());
        let second = chrono::Duration::seconds(1);
        clock.advance(chrono::Duration::from_std(DUPLICATE_WINDOW).unwrap() - second);
        let again = (event(2).await.unwrap(), note(2).await.unwrap());
        assert!(again.0.duplicate && again.1.duplicate);
        clock.advance(second);
        let after = (event(3).await.unwrap(), note(3).await.unwrap());
        assert!(!after.0.duplicate && !after.1.duplicate);
        assert!(after.0.place > first.0.place && after.1.place > first.1.place);
        // From the last one stored on.
        assert!(event(4).await.unwrap().duplicate);
        assert_eq!(u.fetch("e").await.unwrap().unwrap().place, first.0.place);
    }

    /// Two deliveries of one message to one durable at once, as where the hub's ack wait
    /// ends: each may settle it.
    #[tokio::test]
    async fn a_message_given_again_overlaps_its_first_delivery() {
        let (hub, _clock) = MemoryHub::scripted();
        let c = hub.connect("u");
        let p = c.publish(Draft::new("evt.u.x", json!(1))).await.unwrap();
        let mut a = c.consume("c", &["evt.u.>".into()]).await.unwrap();
        let mut b = c.consume("c", &["evt.u.>".into()]).await.unwrap();
        let first = a.next().await.unwrap().unwrap();
        hub.redeliver(&p.place);
        let second = b.next().await.unwrap().unwrap();
        assert_eq!((second.place(), second.delivered), (&p.place, 2));
        second.term().await.unwrap();
        first.ack().await.unwrap();
        assert_eq!(hub.events(&p.place), [Ev::Term, Ev::Ack]);
        assert!(c.settled("u", "c", &p.place).await.unwrap());
    }

    #[tokio::test]
    async fn an_injected_message_that_is_malformed_still_comes() {
        let (hub, _clock) = MemoryHub::scripted();
        let place = hub.inject("evt.u.x", b"not json".to_vec());
        let c = hub.connect("r");
        let mut d = c.consume("c", &["evt.>".into()]).await.unwrap();
        let got = d.next().await.unwrap().unwrap();
        assert!(matches!(&got.message, Err(m) if m.place == place));
    }
}
