//! Answers that come later than the kit's loop can wait. The kit asks the unit for one
//! request at a time and sends what it returns. A fresh read of the forge, or a write
//! there, takes as long as the forge does, so its answer is sent from here, and the loop
//! goes on. The kit still decides whether a request is taken. A delivery is acknowledged
//! only once it is answered: after a stop the hub gives it again.
use super::due::{Due, Job, Trouble};
use super::{Ingress, live, risk, standby, write};
use futures::stream::{FuturesUnordered, StreamExt};
use hgl_ai_kit::{
    Answer, Clock, Deliveries, Delivery, Doc, Draft, EventStep, Hub, HubError, KeyPart, Message,
    NoteInbox, Place, Reply, Revision, Revisions, Seat, SendReceipt, StreamState, Time,
    hub::{Acker, Result},
};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

type At = (String, u64);

fn at(place: &Place) -> At {
    (place.stream.clone(), place.seq)
}

/// What the answer waits for.
pub(super) enum Waiting {
    Read(live::Waiting),
    Refresh(risk::Waiting),
    Write(Box<write::Waiting>),
}

impl Waiting {
    pub async fn reply(self, ingress: &Ingress, hub: &dyn Hub) -> Reply {
        match self {
            Self::Read(waiting) => waiting.reply(ingress, hub).await,
            Self::Refresh(waiting) => waiting.reply(ingress, hub).await,
            Self::Write(waiting) => waiting.reply(ingress, hub).await,
        }
    }
}

/// A request whose answer is still to come.
struct Open {
    msg: Message,
    waiting: Waiting,
}

/// What becomes of a delivery that the kit has.
enum Given {
    /// The kit's own answer is sent.
    Now,
    Later(Box<Open>),
    /// Given again while its request is open. The one answer is for both.
    Joined,
}

pub(super) struct Later {
    given: Mutex<BTreeMap<At, Given>>,
    open: Mutex<VecDeque<Open>>,
    /// Every delivery of each request that is open. The hub gives one again that is not
    /// acknowledged for long, and at once where it is dropped.
    held: Mutex<BTreeMap<At, Vec<Arc<dyn Acker>>>>,
    wake: Notify,
    /// The kept answers, each due when nobody can ask for it again.
    kept: Due,
}

impl Default for Later {
    fn default() -> Self {
        Self {
            given: Mutex::default(),
            open: Mutex::default(),
            held: Mutex::default(),
            wake: Notify::new(),
            kept: Due::new("a kept answer was not removed"),
        }
    }
}

impl Later {
    /// The answer to this delivery comes later. Given back where the kit did not get the
    /// request through [`LaterHub`]: the caller then waits itself.
    pub fn hold(&self, msg: &Message, waiting: Waiting) -> Option<Waiting> {
        match self.given.lock().unwrap().get_mut(&at(&msg.place)) {
            Some(slot) => {
                let msg = msg.clone();
                *slot = Given::Later(Box::new(Open { msg, waiting }));
                None
            }
            None => Some(waiting),
        }
    }

    /// Whether this is given again while its request is open. It then asks for nothing.
    pub fn join(&self, msg: &Message) -> bool {
        let at = at(&msg.place);
        if !self.held.lock().unwrap().contains_key(&at) {
            return false;
        }
        let mut given = self.given.lock().unwrap();
        given
            .get_mut(&at)
            .map(|slot| *slot = Given::Joined)
            .is_some()
    }

    fn holds(&self, place: &Place) -> bool {
        let given = self.given.lock().unwrap();
        let slot = given.get(&at(place));
        slot.is_some_and(|slot| !matches!(slot, Given::Now))
    }

    /// Remove this kept answer at that time.
    pub fn forget(&self, key: String, until: Time) {
        self.kept.add(key, until);
    }

    /// Once the worker has tried to remove all that is due by now.
    #[cfg(test)]
    pub async fn idle(&self, now: Time) {
        self.kept.idle(now).await;
    }

    fn next(&self) -> Option<Open> {
        self.open.lock().unwrap().pop_front()
    }
}

pub(super) async fn work(ingress: Arc<Ingress>) {
    tokio::join!(send(&ingress), forget(&ingress));
}

async fn send(ingress: &Ingress) {
    let later = &ingress.later;
    let mut running = FuturesUnordered::new();
    loop {
        while let Some(open) = later.next() {
            running.push(finish(ingress, open));
        }
        tokio::select! {
            () = later.wake.notified() => (),
            Some(()) = running.next() => (),
        }
    }
}

async fn finish(ingress: &Ingress, open: Open) {
    let hub = ingress.hub.as_ref();
    let Open { msg, waiting } = open;
    let id = &msg.env.id;
    let body = waiting.reply(ingress, hub).await.with_reason().body(id);
    loop {
        // As the kit: one that names no reply is only acknowledged.
        if msg.env.reply.is_none() {
            break;
        }
        match hub.answer(&msg, body.clone()).await {
            Ok(()) => break,
            Err(HubError::Unreachable { .. }) => ingress.docs.risk.wait(hub).await,
            // As the kit too: one that the hub does not let this unit answer.
            Err(error) => {
                tracing::warn!(%id, %error, "cannot answer");
                break;
            }
        }
    }
    let held = ingress.later.held.lock().unwrap().remove(&at(&msg.place));
    for acker in held.into_iter().flatten() {
        // Else it comes again, and gets the answer that is kept.
        if let Err(error) = acker.ack().await {
            tracing::warn!(%id, %error, "cannot acknowledge a request that was answered");
        }
    }
}

async fn forget(ingress: &Ingress) {
    let hub = ingress.hub.as_ref();
    let clock = hub.clock();
    // Those from before the start. Each is looked at once, and says how long it stays.
    let keys = loop {
        match hub.doc_keys(risk::REFRESHED).await {
            Ok(keys) => break keys,
            Err(HubError::Unreachable { .. }) => ingress.docs.risk.wait(hub).await,
            Err(error) => {
                tracing::warn!(%error, "could not list the kept answers");
                break Vec::new();
            }
        }
    };
    for key in keys {
        ingress.later.kept.add(key, clock.now());
    }
    let job = Forget(ingress);
    ingress.later.kept.work(clock.as_ref(), &job).await;
}

struct Forget<'a>(&'a Ingress);

#[async_trait::async_trait]
impl Job for Forget<'_> {
    fn retry_s(&self) -> u32 {
        self.0.docs.kept_retry_s()
    }

    async fn attempt(&self, key: &str) -> std::result::Result<(), Trouble> {
        let hub = self.0.hub.as_ref();
        let failed = |error: HubError| (key.to_owned(), error.to_string());
        let Some(doc) = hub.doc_get(key).await.map_err(failed)? else {
            return Ok(());
        };
        // One from before this field was written has none, and goes now.
        let until = serde_json::from_value::<Option<Time>>(doc.value["until"].clone());
        if let Some(until) = until.ok().flatten()
            && until > hub.clock().now()
        {
            self.0.later.forget(key.to_owned(), until);
            return Ok(());
        }
        match hub.doc_delete(key, doc.revision).await {
            Ok(()) | Err(HubError::Conflict { .. }) => Ok(()),
            Err(error) => Err(failed(error)),
        }
    }
}

/// The delivery of a request that the unit can answer later.
struct LaterAck {
    ingress: Arc<Ingress>,
    at: At,
    acker: Arc<dyn Acker>,
}

impl LaterAck {
    fn take(&self) -> Option<Given> {
        self.ingress.later.given.lock().unwrap().remove(&self.at)
    }

    /// Keep the delivery with its open request. False: that is answered by now.
    fn joined(&self) -> bool {
        let mut held = self.ingress.later.held.lock().unwrap();
        held.get_mut(&self.at)
            .map(|all| all.push(self.acker.clone()))
            .is_some()
    }
}

#[async_trait::async_trait]
impl Acker for LaterAck {
    /// The kit is done with it. It is acknowledged once it is answered.
    async fn ack(&self) -> Result<()> {
        let later = &self.ingress.later;
        match self.take() {
            Some(Given::Later(open)) => {
                let all = vec![self.acker.clone()];
                later.held.lock().unwrap().insert(self.at.clone(), all);
                later.open.lock().unwrap().push_back(*open);
                later.wake.notify_one();
                Ok(())
            }
            Some(Given::Joined) if self.joined() => Ok(()),
            _ => self.acker.ack().await,
        }
    }

    async fn nak(&self, delay: std::time::Duration) -> Result<()> {
        self.acker.nak(delay).await
    }

    async fn term(&self) -> Result<()> {
        self.acker.term().await
    }

    async fn in_progress(&self) -> Result<()> {
        self.acker.in_progress().await
    }
}

impl Drop for LaterAck {
    fn drop(&mut self) {
        self.take();
    }
}

/// A service can hold replies. Startup retries only reads, including those
/// deep inside a recorder that converts hub errors to HTTP statuses.
pub(super) type LaterHub = ServiceHub<'static>;

enum Mode<'a> {
    Serving(Arc<Ingress>),
    Startup(&'a Ingress, Mutex<Option<String>>),
}

pub(super) struct ServiceHub<'a> {
    mode: Mode<'a>,
    hub: Arc<dyn Hub>,
    /// The service is a standby's, which takes no request but health.
    standby: bool,
}

impl<'a> ServiceHub<'a> {
    pub(super) fn startup(ingress: &'a Ingress) -> Self {
        Self {
            mode: Mode::Startup(ingress, Mutex::default()),
            hub: ingress.hub.clone(),
            standby: false,
        }
    }

    pub(super) fn failure(&self, fallback: impl ToString) -> crate::Error {
        if let Mode::Startup(_, reason) = &self.mode
            && let Some(detail) = reason.lock().unwrap().take()
        {
            return crate::invalid(detail);
        }
        crate::invalid(fallback.to_string())
    }

    async fn read<T, F: Future<Output = Result<T>>>(
        &self,
        op: &str,
        key: &str,
        mut run: impl FnMut() -> F,
    ) -> Result<T> {
        let Mode::Startup(ingress, reason) = &self.mode else {
            return run().await;
        };
        ingress.recover(op, key, run).await.map_err(|err| {
            let detail = err.to_string();
            *reason.lock().unwrap() = Some(detail.clone());
            HubError::Invalid(detail)
        })
    }
}

impl ServiceHub<'static> {
    pub fn new(ingress: Arc<Ingress>) -> Self {
        let hub = ingress.hub.clone();
        Self {
            mode: Mode::Serving(ingress),
            hub,
            standby: false,
        }
    }

    pub fn standby(ingress: Arc<Ingress>) -> Self {
        Self {
            standby: true,
            ..Self::new(ingress)
        }
    }
}

pub(super) fn wrapped(ingress: &Arc<Ingress>, d: Delivery) -> Delivery {
    let later =
        |kind: &str| [live::REQUEST, write::KIND].contains(&kind) || risk::Kind::of(kind).is_some();
    let place = match &d.message {
        Ok(msg) if later(&msg.env.kind) => at(&msg.place),
        _ => return d,
    };
    let given = &ingress.later.given;
    given.lock().unwrap().insert(place.clone(), Given::Now);
    let (subject, message, delivered) = (d.subject.clone(), d.message.clone(), d.delivered);
    let acker = LaterAck {
        ingress: ingress.clone(),
        at: place,
        acker: d.into_acker().into(),
    };
    Delivery::new(subject, message, delivered, Box::new(acker))
}

#[async_trait::async_trait]
impl Hub for ServiceHub<'_> {
    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        let requests = self.hub.requests(unit).await?;
        let Mode::Serving(ingress) = &self.mode else {
            return Ok(requests);
        };
        let ingress = ingress.clone();
        if self.standby {
            return Ok(standby::only_health(ingress, requests));
        }
        Ok(requests
            .map(move |d| d.map(|d| wrapped(&ingress, d)))
            .boxed())
    }

    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        if let Mode::Serving(ingress) = &self.mode
            && ingress.later.holds(&request.place)
        {
            return Ok(());
        }
        self.hub.answer(request, body).await
    }

    async fn answer_once(&self, request: &Message, body: Value) -> Result<()> {
        if let Mode::Serving(ingress) = &self.mode
            && ingress.later.holds(&request.place)
        {
            return Ok(());
        }
        self.hub.answer_once(request, body).await
    }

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

    async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
        self.hub.request(request, until).await
    }

    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.hub.pass(request, host).await
    }

    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        self.hub.consume(durable, filters).await
    }

    async fn note_inbox(&self, durable: &str, seat: &Seat) -> Result<NoteInbox> {
        self.hub.note_inbox(durable, seat).await
    }

    async fn control_inbox(&self, durable: &str, name: &str) -> Result<NoteInbox> {
        self.hub.control_inbox(durable, name).await
    }

    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.read("fetch message", id, || self.hub.fetch(id)).await
    }

    async fn read_at(&self, place: &Place) -> Result<Option<Message>> {
        self.read("read message", &format!("{place:?}"), || {
            self.hub.read_at(place)
        })
        .await
    }

    async fn events_tail(&self) -> Result<Place> {
        self.read("read tail", "events", || self.hub.events_tail())
            .await
    }

    async fn stream_state(&self, of: &str) -> Result<StreamState> {
        self.read("read stream", of, || self.hub.stream_state(of))
            .await
    }

    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> Result<EventStep> {
        self.hub.event_next(filters, after, through).await
    }

    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.hub.settled(identity, durable, place).await
    }

    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.read("read document", name, || self.hub.doc_get(name))
            .await
    }

    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.read(
            "read document revision",
            &format!("{name}@{revision:?}"),
            || self.hub.doc_get_at(name, revision),
        )
        .await
    }

    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.hub.doc_create(name, value).await
    }

    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.hub.doc_update(name, value, revision).await
    }

    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        self.hub.doc_delete(name, revision).await
    }

    async fn doc_purge_before(&self, name: &str, keep: Revision, created: Time) -> Result<()> {
        self.hub.doc_purge_before(name, keep, created).await
    }

    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.hub.doc_watch(name).await
    }

    async fn doc_watch_all(&self, prefix: &str) -> Result<Revisions> {
        self.hub.doc_watch_all(prefix).await
    }

    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.read("list documents", prefix, || self.hub.doc_keys(prefix))
            .await
    }

    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> Result<KeyPart> {
        self.read("list documents", prefix, || {
            self.hub.doc_keys_from(prefix, from)
        })
        .await
    }
}
