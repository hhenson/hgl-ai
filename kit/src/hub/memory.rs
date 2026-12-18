//! The hub in memory: the same trait with no process and no real time, for the unit tier.
//!
//! One [`MemoryHub`] is the server; [`MemoryHub::connect`] gives a [`Hub`] for one
//! identity. Rights follow the names, as on the hub on NATS: an identity publishes
//! `evt.<identity>.>` and writes `doc.<identity>.>`, plus what [`MemoryHub::grant`]
//! adds; [`MemoryHub::only`] limits who may send a request or a note. Waits run on the
//! hub's clock, so a [`ManualClock`] drives them by hand.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::Value;
use tokio::sync::watch;

use crate::clock::{Clock, ManualClock, Time};
use crate::hub::{
    Acker, Answer, Deliveries, Delivery, Doc, Draft, Hub, HubError, Malformed, Message, Place,
    Published, Result, Revision, Revisions, check_name, matches, reply_subject, unit_of,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Stream {
    Evt,
    Note,
    Req,
}

impl Stream {
    fn of(subject: &str) -> Option<Self> {
        match subject.split('.').next()? {
            "evt" => Some(Self::Evt),
            "note" => Some(Self::Note),
            "req" => Some(Self::Req),
            _ => None,
        }
    }
}

/// One message as the hub stored it.
#[derive(Debug, Clone)]
pub struct Stored {
    pub subject: String,
    pub place: Place,
    pub bytes: Vec<u8>,
    /// Arrival across the streams, for a consumer of more than one.
    order: u64,
    stream: Stream,
}

impl Stored {
    pub fn decode(&self) -> std::result::Result<Message, Malformed> {
        Message::decode(&self.bytes, self.place).map_err(|reason| Malformed {
            subject: self.subject.clone(),
            place: self.place,
            bytes: self.bytes.clone(),
            reason,
        })
    }
}

/// One write of a document, as the hub keeps it.
#[derive(Debug, Clone, PartialEq)]
pub struct Write {
    pub name: String,
    pub value: Value,
    pub revision: Revision,
    pub writer: String,
}

#[derive(Default)]
struct Consumer {
    acked: HashSet<u64>,
    taken: HashSet<u64>,
}

#[derive(Default)]
struct State {
    order: u64,
    places: HashMap<Stream, u64>,
    messages: Vec<Stored>,
    /// (stream, id) → place, for once for an id.
    ids: HashMap<(Stream, String), (Place, u64)>,
    consumers: HashMap<String, Consumer>,
    replies: HashMap<String, Message>,
    /// Every reply sent, with its subject, taken or not.
    answered: Vec<(String, Message)>,
    reply_place: u64,
    /// Bucket (unit) → its last revision.
    buckets: HashMap<String, u64>,
    docs: BTreeMap<String, (Value, Revision)>,
    writes: Vec<Write>,
    grants: Vec<(String, String)>,
    only: Vec<(String, Vec<String>)>,
}

impl State {
    fn store(&mut self, subject: &str, bytes: Vec<u8>, stream: Stream) -> Stored {
        self.order += 1;
        let place = self.places.entry(stream).or_default();
        *place += 1;
        let stored = Stored {
            subject: subject.to_owned(),
            place: Place(*place),
            bytes,
            order: self.order,
            stream,
        };
        self.messages.push(stored.clone());
        stored
    }

    fn may_write(&self, identity: &str, subject: &str) -> bool {
        unit_of(subject) == Some(identity)
            || self
                .grants
                .iter()
                .any(|(who, filter)| who == identity && matches(filter, subject))
    }

    fn may_send(&self, identity: &str, subject: &str) -> bool {
        self.only
            .iter()
            .filter(|(filter, _)| matches(filter, subject))
            .all(|(_, senders)| senders.iter().any(|s| s == identity))
    }

    fn denied(identity: &str, subject: &str) -> HubError {
        HubError::Denied {
            sender: identity.to_owned(),
            subject: subject.to_owned(),
        }
    }
}

/// The hub in memory.
#[derive(Clone)]
pub struct MemoryHub {
    state: Arc<Mutex<State>>,
    changed: Arc<watch::Sender<u64>>,
    clock: Arc<dyn Clock>,
}

impl MemoryHub {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            state: Arc::default(),
            changed: Arc::new(watch::Sender::new(0)),
            clock,
        }
    }

    /// A hub on a [`ManualClock`] at its epoch, and the clock.
    pub fn manual() -> (Self, ManualClock) {
        let clock = ManualClock::at_epoch();
        (Self::new(Arc::new(clock.clone())), clock)
    }

    /// Connect as `identity`.
    pub fn connect(&self, identity: &str) -> MemoryClient {
        MemoryClient {
            hub: self.clone(),
            identity: identity.to_owned(),
        }
    }

    /// Let `identity` publish or write what `filter` matches, beyond its own names: the
    /// bridges and `evt.roles.>`, a unit that writes a note.
    pub fn grant(&self, identity: &str, filter: &str) {
        self.lock()
            .grants
            .push((identity.to_owned(), filter.to_owned()));
    }

    /// Accept a request or a note that `filter` matches only from `senders`.
    pub fn only(&self, filter: &str, senders: &[&str]) {
        self.lock().only.push((
            filter.to_owned(),
            senders.iter().map(|s| (*s).to_owned()).collect(),
        ));
    }

    /// Store raw bytes on `subject` as if a sender had published them, checking nothing:
    /// how the player gives a unit an example, `bad` ones included.
    pub fn inject(&self, subject: &str, bytes: Vec<u8>) -> Place {
        let stream = Stream::of(subject).expect("evt., note. or req.");
        let place = self.lock().store(subject, bytes, stream).place;
        self.bump();
        place
    }

    /// Every event, note and request stored, in the order it arrived.
    pub fn stored(&self) -> Vec<Stored> {
        self.lock().messages.clone()
    }

    /// Every reply sent, with its subject, in order, taken by its asker or not.
    pub fn replies(&self) -> Vec<(String, Message)> {
        self.lock().answered.clone()
    }

    /// Every write of a document, in order.
    pub fn writes(&self) -> Vec<Write> {
        self.lock().writes.clone()
    }

    /// The reply on `subject`, taken: what an asker that went away would have had.
    pub fn take_reply(&self, subject: &str) -> Option<Message> {
        self.lock().replies.remove(subject)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn bump(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    /// The deliveries of `consumer` for the messages of `streams` that match `filters`.
    fn deliveries(
        &self,
        consumer: String,
        streams: Vec<Stream>,
        filters: Vec<String>,
    ) -> Deliveries {
        let hub = self.clone();
        let rx = self.changed.subscribe();
        futures::stream::unfold((hub, rx), move |(hub, mut rx)| {
            let consumer = consumer.clone();
            let streams = streams.clone();
            let filters = filters.clone();
            async move {
                loop {
                    rx.borrow_and_update();
                    let next = {
                        let mut state = hub.lock();
                        let state = &mut *state;
                        let c = state.consumers.entry(consumer.clone()).or_default();
                        let found = state
                            .messages
                            .iter()
                            .filter(|m| streams.contains(&m.stream))
                            .filter(|m| filters.iter().any(|f| matches(f, &m.subject)))
                            .find(|m| !c.acked.contains(&m.order) && !c.taken.contains(&m.order))
                            .cloned();
                        if let Some(m) = &found {
                            c.taken.insert(m.order);
                        }
                        found
                    };
                    if let Some(stored) = next {
                        let acker = MemoryAck {
                            hub: hub.clone(),
                            consumer: consumer.clone(),
                            order: stored.order,
                            done: false,
                        };
                        let delivery =
                            Delivery::new(stored.subject.clone(), stored.decode(), Box::new(acker));
                        return Some((Ok(delivery), (hub, rx)));
                    }
                    if rx.changed().await.is_err() {
                        return None;
                    }
                }
            }
        })
        .boxed()
    }

    fn settle(&self, consumer: &str, order: u64, ack: bool) {
        {
            let mut state = self.lock();
            let c = state.consumers.entry(consumer.to_owned()).or_default();
            c.taken.remove(&order);
            if ack {
                c.acked.insert(order);
            }
        }
        self.bump();
    }
}

struct MemoryAck {
    hub: MemoryHub,
    consumer: String,
    order: u64,
    done: bool,
}

#[async_trait]
impl Acker for MemoryAck {
    async fn ack(mut self: Box<Self>) -> Result<()> {
        self.done = true;
        self.hub.settle(&self.consumer, self.order, true);
        Ok(())
    }

    async fn nak(mut self: Box<Self>) -> Result<()> {
        self.done = true;
        self.hub.settle(&self.consumer, self.order, false);
        Ok(())
    }
}

impl Drop for MemoryAck {
    /// A delivery dropped unacknowledged, as by a reader that stopped, comes again.
    fn drop(&mut self) {
        if !self.done {
            self.hub.settle(&self.consumer, self.order, false);
        }
    }
}

/// The hub in memory as one identity has connected to it.
#[derive(Clone)]
pub struct MemoryClient {
    hub: MemoryHub,
    identity: String,
}

impl MemoryClient {
    pub fn hub(&self) -> &MemoryHub {
        &self.hub
    }

    /// Store a stamped message once for its id in its stream.
    fn put_once(&self, subject: &str, stream: Stream, msg: &Message) -> Published {
        let id = msg.env.id.clone();
        let published = {
            let mut state = self.hub.lock();
            let key = (stream, id.clone());
            let live = state.ids.get(&key).copied().filter(|(_, order)| {
                // A request is once for its id only while it waits to be taken.
                stream != Stream::Req
                    || !state
                        .consumers
                        .get(&request_consumer(subject))
                        .is_some_and(|c| c.acked.contains(order))
            });
            match live {
                Some((place, _)) => Published {
                    id,
                    place,
                    duplicate: true,
                },
                None => {
                    let stored = state.store(subject, msg.encode(), stream);
                    state.ids.insert(key, (stored.place, stored.order));
                    Published {
                        id,
                        place: stored.place,
                        duplicate: false,
                    }
                }
            }
        };
        if !published.duplicate {
            self.hub.bump();
        }
        published
    }

    fn message(&self, draft: Draft) -> Message {
        let (env, body) = draft.stamp(&self.identity, self.hub.clock.as_ref());
        Message {
            env,
            body,
            place: Place(0),
        }
    }
}

/// The one consumer of a unit's requests, whoever takes them.
fn request_consumer(subject: &str) -> String {
    format!("\0req.{}", unit_of(subject).unwrap_or_default())
}

fn check_doc(name: &str) -> Result<&str> {
    check_name("doc", name)?;
    Ok(unit_of(name).expect("a checked name"))
}

#[async_trait]
impl Hub for MemoryClient {
    fn identity(&self) -> &str {
        &self.identity
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.hub.clock.clone()
    }

    async fn publish(&self, event: Draft) -> Result<Published> {
        check_name("evt", &event.kind)?;
        let subject = event.kind.clone();
        if !self.hub.lock().may_write(&self.identity, &subject) {
            return Err(State::denied(&self.identity, &subject));
        }
        let msg = self.message(event);
        Ok(self.put_once(&subject, Stream::Evt, &msg))
    }

    async fn send_note(&self, seat: &str, note: Draft) -> Result<Published> {
        let subject = format!("note.{seat}");
        if note.kind.strip_prefix("note.").is_none_or(|k| k.is_empty()) || seat.contains('.') {
            return Err(HubError::Invalid(format!(
                "a note of kind {:?} to seat {seat:?}",
                note.kind
            )));
        }
        if !self.hub.lock().may_send(&self.identity, &note.kind) {
            return Err(State::denied(&self.identity, &note.kind));
        }
        let mut msg = self.message(note);
        msg.env.to = Some(seat.to_owned());
        Ok(self.put_once(&subject, Stream::Note, &msg))
    }

    async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
        check_name("req", &request.kind)?;
        let subject = request.kind.clone();
        if !self.hub.lock().may_send(&self.identity, &subject) {
            return Err(State::denied(&self.identity, &subject));
        }
        let mut msg = self.message(request);
        let reply = reply_subject(&self.identity, &msg.env.id);
        msg.env.until = Some(until);
        msg.env.reply = Some(reply.clone());
        let id = msg.env.id.clone();
        let mut rx = self.hub.changed.subscribe();
        self.put_once(&subject, Stream::Req, &msg);
        let clock = self.hub.clock.clone();
        let late = clock.until(until);
        tokio::pin!(late);
        loop {
            rx.borrow_and_update();
            if let Some(reply) = self.hub.take_reply(&reply) {
                return Ok(Answer::Reply(Box::new(reply)));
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
        let filter = format!("req.{unit}.>");
        check_name("req", &format!("req.{unit}.x"))?;
        Ok(self
            .hub
            .deliveries(request_consumer(&filter), vec![Stream::Req], vec![filter]))
    }

    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        let subject =
            request.env.reply.clone().ok_or_else(|| {
                HubError::Invalid(format!("request {} has no reply", request.env.id))
            })?;
        let mut draft = Draft::new("reply", body);
        draft.about = request.env.about.clone();
        let mut reply = self.message(draft);
        {
            let mut state = self.hub.lock();
            state.reply_place += 1;
            reply.place = Place(state.reply_place);
            state.answered.push((subject.clone(), reply.clone()));
            state.replies.insert(subject, reply);
        }
        self.hub.bump();
        Ok(())
    }

    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        for f in filters {
            if !matches!(Stream::of(f), Some(Stream::Evt | Stream::Note)) {
                return Err(HubError::Invalid(format!("{f:?} is not of evt. or note.")));
            }
        }
        Ok(self.hub.deliveries(
            format!("{}\0{durable}", self.identity),
            vec![Stream::Evt, Stream::Note],
            filters.to_vec(),
        ))
    }

    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        let state = self.hub.lock();
        let found = [Stream::Evt, Stream::Note]
            .into_iter()
            .find_map(|s| state.ids.get(&(s, id.to_owned())))
            .and_then(|(_, order)| state.messages.iter().find(|m| m.order == *order));
        Ok(found.and_then(|m| m.decode().ok()))
    }

    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        check_doc(name)?;
        Ok(self.hub.lock().docs.get(name).map(|(value, revision)| Doc {
            name: name.to_owned(),
            value: value.clone(),
            revision: *revision,
        }))
    }

    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        check_doc(name)?;
        Ok(self
            .hub
            .lock()
            .writes
            .iter()
            .find(|w| w.name == name && w.revision == revision)
            .map(|w| Doc {
                name: w.name.clone(),
                value: w.value.clone(),
                revision: w.revision,
            }))
    }

    async fn doc_put(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.write(name, value, Some(revision))
    }

    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.write(name, value, None)
    }

    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        check_doc(name)?;
        let hub = self.hub.clone();
        let rx = self.hub.changed.subscribe();
        let name = name.to_owned();
        // The current value first, then each write after it: a position in the writes.
        let (current, from) = {
            let state = hub.lock();
            let current = state.docs.get(&name).map(|(value, revision)| Doc {
                name: name.clone(),
                value: value.clone(),
                revision: *revision,
            });
            (current, state.writes.len())
        };
        let later = futures::stream::unfold((hub, rx, from), move |(hub, mut rx, from)| {
            let name = name.clone();
            async move {
                loop {
                    rx.borrow_and_update();
                    let next = {
                        let state = hub.lock();
                        state.writes[from..]
                            .iter()
                            .position(|w| w.name == name)
                            .map(|i| (from + i, state.writes[from + i].clone()))
                    };
                    if let Some((at, w)) = next {
                        let doc = Doc {
                            name: w.name,
                            value: w.value,
                            revision: w.revision,
                        };
                        return Some((Ok(doc), (hub, rx, at + 1)));
                    }
                    if rx.changed().await.is_err() {
                        return None;
                    }
                }
            }
        });
        Ok(futures::stream::iter(current.map(Ok)).chain(later).boxed())
    }

    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        let state = self.hub.lock();
        Ok(state
            .docs
            .range(prefix.to_owned()..)
            .map(|(k, _)| k)
            .take_while(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }
}

impl MemoryClient {
    fn write(&self, name: &str, value: Value, expected: Option<Revision>) -> Result<Revision> {
        let unit = check_doc(name)?.to_owned();
        let revision = {
            let mut state = self.hub.lock();
            if !state.may_write(&self.identity, name) {
                return Err(State::denied(&self.identity, name));
            }
            let current = state.docs.get(name).map(|(_, r)| *r);
            if current != expected {
                return Err(HubError::Conflict {
                    name: name.to_owned(),
                    expected,
                });
            }
            let last = state.buckets.entry(unit).or_default();
            *last += 1;
            let revision = Revision(*last);
            state
                .docs
                .insert(name.to_owned(), (value.clone(), revision));
            state.writes.push(Write {
                name: name.to_owned(),
                value,
                revision,
                writer: self.identity.clone(),
            });
            revision
        };
        self.hub.bump();
        Ok(revision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::hub_suite;
    use serde_json::json;

    #[tokio::test]
    async fn the_hub_suite() {
        hub_suite::run(&hub_suite::Memory::default()).await;
    }

    #[tokio::test]
    async fn a_dropped_delivery_comes_again() {
        let (hub, _clock) = MemoryHub::manual();
        let c = hub.connect("u");
        let p = c.publish(Draft::new("evt.u.x", json!(1))).await.unwrap();
        let mut d = c.consume("c", &["evt.u.>".into()]).await.unwrap();
        drop(d.next().await.unwrap().unwrap());
        assert_eq!(d.next().await.unwrap().unwrap().place(), p.place);
    }

    #[tokio::test]
    async fn rights_are_granted_and_limited() {
        let (hub, _clock) = MemoryHub::manual();
        hub.grant("bridge-1", "evt.roles.>");
        hub.only("req.*.override", &["operator"]);
        let bridge = hub.connect("bridge-1");
        bridge
            .publish(Draft::new("evt.roles.ready", json!({})))
            .await
            .unwrap();
        let until = hub.clock.now();
        assert!(matches!(
            bridge
                .request(Draft::new("req.lander.override", json!({})), until)
                .await,
            Err(HubError::Denied { .. })
        ));
        let op = hub.connect("operator");
        let answer = op
            .request(Draft::new("req.lander.override", json!({})), until)
            .await
            .unwrap();
        assert!(matches!(answer, Answer::NoAnswer { .. }));
    }

    #[tokio::test]
    async fn an_injected_message_that_is_malformed_still_comes() {
        let (hub, _clock) = MemoryHub::manual();
        let place = hub.inject("evt.u.x", b"not json".to_vec());
        let c = hub.connect("r");
        let mut d = c.consume("c", &["evt.>".into()]).await.unwrap();
        let got = d.next().await.unwrap().unwrap();
        assert!(matches!(&got.message, Err(m) if m.place == place));
    }
}
