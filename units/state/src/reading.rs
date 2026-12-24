//! How far the first read of the history is, for health, and the gate that
//! keeps the events and the unit's `up` back until it ends. Requests are
//! answered meanwhile.
use async_trait::async_trait;
use futures::{StreamExt, stream};
use hgl_ai_kit::{
    Answer, Check, Clock, Deliveries, Doc, Draft, EventStep, Hub, Message, NoteInbox, Place,
    Revision, Revisions, Seat, SendReceipt, StreamState, Time, hub::EVENTS, hub::Result,
};
use serde_json::Value;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::watch;

/// The check of `health.v1` that says how far the reading is.
const CHECK: &str = "picture";
/// The steps between two chances for the service to answer a request.
const TURN: usize = 64;

#[derive(Default)]
struct Now {
    busy: bool,
    step: String,
    /// How the reading began: from a saved picture or not.
    from: String,
    unsaved: Option<String>,
    /// The place of the entry for which no picture is saved.
    unsettled: Option<u64>,
}

#[derive(Default)]
pub(super) struct Reading(Mutex<Now>);

impl Reading {
    fn now(&self) -> MutexGuard<'_, Now> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub fn begin(&self) {
        let mut now = self.now();
        now.busy = true;
        now.step = "the index is listed".into();
    }
    pub fn end(&self) {
        self.now().busy = false;
    }
    pub fn busy(&self) -> bool {
        self.now().busy
    }
    pub fn began(&self, from: String) {
        self.now().from = from;
    }
    pub fn saved(&self, failed: Option<String>) {
        self.now().unsaved = failed;
    }
    pub fn unsettled(&self, place: Option<u64>) {
        self.now().unsettled = place;
    }
    /// `done` of `total` are done. The fold itself waits for nothing, so this
    /// also lets the service answer.
    pub async fn step(&self, what: &str, done: usize, total: usize) {
        self.now().step = format!("{done} of {total} {what}");
        if done % TURN == TURN - 1 {
            tokio::task::yield_now().await;
        }
    }
    pub fn checks(&self) -> Vec<Check> {
        let now = self.now();
        let mut checks = vec![if now.busy {
            // Deploy asks once it has the `up`, which comes after this.
            Check::fail(
                CHECK,
                format!("reads its history{}: {}", now.from, now.step),
                "wait while this changes; if it stays the same, read the log",
            )
        } else {
            Check::ok(CHECK, format!("history read{}", now.from))
        }];
        if let Some(why) = &now.unsaved {
            checks.push(Check::warn(
                "saved picture",
                format!("not saved, so the next start reads more: {why}"),
                "mend what the hub refuses; it is tried again as events come",
            ));
        }
        if let Some(place) = now.unsettled {
            checks.push(Check::warn(
                "saved picture",
                format!(
                    "not saved, so the next start reads more: the event at EVT place \
                     {place} is not finished"
                ),
                "see in the log why state did not finish that event",
            ));
        }
        checks
    }
}

const UP: &str = "evt.state.up";

/// What opens the hub of [`gate`].
pub(super) struct Gate {
    open: watch::Sender<bool>,
    up: Arc<Mutex<Option<Draft>>>,
}
impl Gate {
    /// Publish the `up` that was kept back, and let the events begin.
    pub async fn open(self, hub: &dyn Hub) -> Result<()> {
        let up = self
            .up
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(up) = up {
            hub.publish(up).await?;
        }
        self.open.send_replace(true);
        Ok(())
    }
}

/// `hub` for the service, whose events and `up` wait for the gate. Deploy takes
/// an `up` as the proof that this version could restore its picture.
pub(super) fn gate(hub: Arc<dyn Hub>) -> (Arc<dyn Hub>, Gate) {
    let (open, live) = watch::channel(false);
    let up = Arc::default();
    let gate = Gate {
        open,
        up: Arc::clone(&up),
    };
    (Arc::new(Gated { hub, live, up }), gate)
}

struct Gated {
    hub: Arc<dyn Hub>,
    live: watch::Receiver<bool>,
    up: Arc<Mutex<Option<Draft>>>,
}

#[async_trait]
impl Hub for Gated {
    /// Opened late, so that no delivery waits past the hub's own limit.
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        let (hub, mut live) = (self.hub.clone(), self.live.clone());
        let (durable, filters) = (durable.to_owned(), filters.to_vec());
        let opened = async move {
            if live.wait_for(|live| *live).await.is_err() {
                // The start failed, and the service is being stopped.
                std::future::pending::<()>().await;
            }
            match hub.consume(&durable, &filters).await {
                Ok(events) => events,
                Err(e) => stream::iter([Err(e)]).boxed(),
            }
        };
        Ok(stream::once(opened).flatten().boxed())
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
        if event.kind == UP && !*self.live.borrow() {
            // The kit does not read the receipt of its `up`.
            let receipt = SendReceipt {
                id: event.id.clone().unwrap_or_default(),
                place: Place::new(EVENTS, 0),
                duplicate: false,
            };
            *self.up.lock().unwrap_or_else(PoisonError::into_inner) = Some(event);
            return Ok(receipt);
        }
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
    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        self.hub.requests(unit).await
    }
    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.hub.pass(request, host).await
    }
    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        self.hub.answer(request, body).await
    }
    async fn note_inbox(&self, durable: &str, seat: &Seat) -> Result<NoteInbox> {
        self.hub.note_inbox(durable, seat).await
    }
    async fn control_inbox(&self, durable: &str, name: &str) -> Result<NoteInbox> {
        self.hub.control_inbox(durable, name).await
    }
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.hub.fetch(id).await
    }
    async fn read_at(&self, place: &Place) -> Result<Option<Message>> {
        self.hub.read_at(place).await
    }
    async fn events_tail(&self) -> Result<Place> {
        self.hub.events_tail().await
    }
    async fn stream_state(&self, of: &str) -> Result<StreamState> {
        self.hub.stream_state(of).await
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
        self.hub.doc_get(name).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.hub.doc_get_at(name, revision).await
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
    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.hub.doc_watch(name).await
    }
    async fn doc_watch_all(&self, prefix: &str) -> Result<Revisions> {
        self.hub.doc_watch_all(prefix).await
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.hub.doc_keys(prefix).await
    }
}
