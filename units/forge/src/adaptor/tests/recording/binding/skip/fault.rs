//! MemoryHub::cut interrupts writes. Also simulate an unreadable
//! document, one transient failure for each selected read, or a write whose
//! answer is lost.
use hgl_ai_kit::{
    Answer, Clock, Deliveries, Doc, Draft, EventStep, Hub, HubError, KeyPart, Message, NoteInbox,
    Place, Revision, Revisions, Seat, SendReceipt, StreamState, Time, hub::Result,
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::sync::Notify;

/// A read whose answer is late: what it read is old once it is given.
#[derive(Default)]
pub(in super::super::super) struct Late {
    pub read: Notify,
    pub give: Notify,
}

pub(in super::super::super) struct FailReads {
    pub hub: Arc<dyn Hub>,
    pub invalid: Option<&'static str>,
    pub lose_create: Option<String>,
    pub stream_failures: Mutex<VecDeque<bool>>,
    pub listings: Mutex<Vec<String>>,
    pub reads: Mutex<VecDeque<String>>,
    /// For each next update of a document named here, whether its answer is lost.
    pub answers: Mutex<VecDeque<(String, bool)>>,
    /// The documents whose next read is late.
    pub late: Mutex<Vec<(String, Arc<Late>)>>,
    pub failed: Notify,
}

impl FailReads {
    pub fn new(hub: Arc<dyn Hub>) -> Self {
        Self {
            hub,
            invalid: None,
            lose_create: None,
            stream_failures: Default::default(),
            listings: Default::default(),
            reads: Default::default(),
            answers: Default::default(),
            late: Default::default(),
            failed: Default::default(),
        }
    }
}

#[async_trait::async_trait]
impl Hub for FailReads {
    fn identity(&self) -> &str {
        self.hub.identity()
    }

    fn host(&self) -> Option<&str> {
        self.hub.host()
    }

    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.hub.pass(request, host).await
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.hub.clock()
    }

    async fn publish(&self, event: Draft) -> Result<SendReceipt> {
        let sent = self.hub.publish(event).await;
        if sent.is_err() {
            self.failed.notify_one();
        }
        sent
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

    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        self.hub.answer(request, body).await
    }

    async fn answer_once(&self, request: &Message, body: Value) -> Result<()> {
        self.hub.answer_once(request, body).await
    }

    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        self.hub.consume(durable, filters).await
    }

    async fn note_inbox(&self, durable: &str, seat: &Seat) -> Result<NoteInbox> {
        self.hub.note_inbox(durable, seat).await
    }

    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.hub.fetch(id).await
    }

    async fn read_at(&self, place: &Place) -> Result<Option<Message>> {
        self.hub.read_at(place).await
    }

    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.hub.settled(identity, durable, place).await
    }

    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        if self.invalid == Some(name) {
            return Err(HubError::Invalid("unreadable document".into()));
        }
        let fail = {
            let mut reads = self.reads.lock().unwrap();
            if reads.front().is_some_and(|next| next == name) {
                reads.pop_front();
                true
            } else {
                false
            }
        };
        if fail {
            self.failed.notify_one();
            return Err(HubError::Unreachable {
                url: "memory".into(),
                reason: "one failed document read".into(),
            });
        }
        let doc = self.hub.doc_get(name).await;
        let late = {
            let mut late = self.late.lock().unwrap();
            let at = late.iter().position(|(next, _)| next == name);
            at.map(|at| late.remove(at))
        };
        if let Some((_, late)) = late {
            late.read.notify_one();
            late.give.notified().await;
        }
        doc
    }

    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.hub.doc_get_at(name, revision).await
    }

    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        let revision = self.hub.doc_create(name, value).await?;
        if self.lose_create.as_deref() == Some(name) {
            self.failed.notify_one();
            return Err(HubError::Unreachable {
                url: "memory".into(),
                reason: "lost create reply".into(),
            });
        }
        Ok(revision)
    }

    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        let written = self.hub.doc_update(name, value, revision).await;
        let lost = {
            let mut answers = self.answers.lock().unwrap();
            let next = answers.front().is_some_and(|(next, _)| next == name);
            next && answers.pop_front().unwrap().1
        };
        if lost && written.is_ok() {
            self.failed.notify_one();
            return Err(HubError::Unreachable {
                url: "memory".into(),
                reason: "the answer to a write is lost".into(),
            });
        }
        written
    }

    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.hub.doc_watch(name).await
    }

    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        self.hub.doc_delete(name, revision).await
    }

    async fn stream_state(&self, of: &str) -> Result<StreamState> {
        if self.stream_failures.lock().unwrap().pop_front() == Some(true) {
            return Err(HubError::NoRoute(of.into()));
        }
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

    async fn events_tail(&self) -> Result<Place> {
        self.hub.events_tail().await
    }

    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.listings.lock().unwrap().push(prefix.to_owned());
        {
            let mut reads = self.reads.lock().unwrap();
            if reads.front().is_some_and(|key| key == prefix) {
                reads.pop_front();
                return Err(HubError::Unreachable {
                    url: "memory".into(),
                    reason: "one failed listing".into(),
                });
            }
        }
        self.hub.doc_keys(prefix).await
    }

    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> Result<KeyPart> {
        self.hub.doc_keys_from(prefix, from).await
    }
}
