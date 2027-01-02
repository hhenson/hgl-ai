//! A hub on which one chosen call fails as unreachable, before or after it took
//! effect. MemoryHub's own cut fails writes only, and always before.
use hgl_ai_kit::{
    Answer, Clock, Deliveries, Doc, Draft, Hub, HubError, Message, Place, Revision, Revisions,
    Seat, SendReceipt, Time, hub::Result,
};
use serde_json::Value;
use std::{
    future::Future,
    sync::{Arc, Mutex},
};

struct Fault {
    point: String,
    skip: usize,
    lands: bool,
}

pub struct FailOnce {
    hub: Arc<dyn Hub>,
    fault: Mutex<Option<Fault>>,
}

impl FailOnce {
    pub fn new(hub: Arc<dyn Hub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            fault: Mutex::default(),
        })
    }

    /// Fail the call after `skip` more whose point begins with `point`: a written
    /// document's name, an event's kind or `get:` and a read document's name.
    /// Where it `lands`, only its answer is lost.
    pub fn arm(&self, point: &str, skip: usize, lands: bool) {
        *self.fault.lock().unwrap() = Some(Fault {
            point: point.into(),
            skip,
            lands,
        });
    }

    pub fn fired(&self) -> bool {
        self.fault.lock().unwrap().is_none()
    }

    fn take(&self, point: &str) -> Option<Fault> {
        self.fault.lock().unwrap().take_if(|fault| {
            let named = point.starts_with(&fault.point);
            let due = named && fault.skip == 0;
            if named && !due {
                fault.skip -= 1;
            }
            due
        })
    }

    async fn call<T>(&self, point: &str, call: impl Future<Output = Result<T>>) -> Result<T> {
        let Some(fault) = self.take(point) else {
            return call.await;
        };
        if fault.lands {
            call.await?;
        }
        Err(HubError::Unreachable {
            url: "test".into(),
            reason: format!("failed at {point}"),
        })
    }
}

#[async_trait::async_trait]
impl Hub for FailOnce {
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
        let point = event.kind.clone();
        self.call(&point, self.hub.publish(event)).await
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
    async fn answer_once(&self, request: &Message, body: Value) -> Result<()> {
        self.hub.answer_once(request, body).await
    }
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        self.hub.consume(durable, filters).await
    }
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.call(&format!("fetch:{id}"), self.hub.fetch(id)).await
    }
    async fn events_tail(&self) -> Result<Place> {
        self.hub.events_tail().await
    }
    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> Result<hgl_ai_kit::EventStep> {
        self.hub.event_next(filters, after, through).await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.hub.settled(identity, durable, place).await
    }
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.call(&format!("get:{name}"), self.hub.doc_get(name))
            .await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.hub.doc_get_at(name, revision).await
    }
    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.call(name, self.hub.doc_create(name, value)).await
    }
    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.call(name, self.hub.doc_update(name, value, revision))
            .await
    }
    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.hub.doc_watch(name).await
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.hub.doc_keys(prefix).await
    }
    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> Result<hgl_ai_kit::KeyPart> {
        self.hub.doc_keys_from(prefix, from).await
    }
}
