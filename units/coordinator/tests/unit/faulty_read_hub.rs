use hgl_ai_kit::clock::{Clock, Time};
use hgl_ai_kit::hub::{
    self, Answer, Deliveries, Doc, Draft, Hub, HubError, Message, Place, Revision, Revisions, Seat,
    SendReceipt,
};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};

pub(super) struct FaultyReadHub {
    pub(super) inner: Arc<dyn Hub>,
    pub(super) list_error: Option<HubError>,
    pub(super) extra_keys: Vec<String>,
    pub(super) faults: BTreeMap<String, HubError>,
}

#[async_trait::async_trait]
impl Hub for FaultyReadHub {
    fn identity(&self) -> &str {
        self.inner.identity()
    }

    fn host(&self) -> Option<&str> {
        self.inner.host()
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.inner.clock()
    }

    async fn publish(&self, event: Draft) -> hub::Result<SendReceipt> {
        self.inner.publish(event).await
    }

    async fn send_note(&self, seat: &str, note: Draft) -> hub::Result<SendReceipt> {
        self.inner.send_note(seat, note).await
    }

    async fn send_note_to(&self, seat: &Seat, note: Draft) -> hub::Result<SendReceipt> {
        self.inner.send_note_to(seat, note).await
    }

    async fn request(&self, request: Draft, until: Time) -> hub::Result<Answer> {
        self.inner.request(request, until).await
    }

    async fn requests(&self, unit: &str) -> hub::Result<Deliveries> {
        self.inner.requests(unit).await
    }

    async fn pass(&self, request: &Message, host: &str) -> hub::Result<SendReceipt> {
        self.inner.pass(request, host).await
    }

    async fn answer(&self, request: &Message, body: Value) -> hub::Result<()> {
        self.inner.answer(request, body).await
    }

    async fn consume(&self, durable: &str, filters: &[String]) -> hub::Result<Deliveries> {
        self.inner.consume(durable, filters).await
    }

    async fn fetch(&self, id: &str) -> hub::Result<Option<Message>> {
        self.inner.fetch(id).await
    }

    async fn read_at(&self, place: &Place) -> hub::Result<Option<Message>> {
        self.inner.read_at(place).await
    }

    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> hub::Result<bool> {
        self.inner.settled(identity, durable, place).await
    }

    async fn doc_get(&self, name: &str) -> hub::Result<Option<Doc>> {
        if let Some(err) = self.faults.get(name) {
            return Err(err.clone());
        }
        self.inner.doc_get(name).await
    }

    async fn doc_get_at(&self, name: &str, revision: Revision) -> hub::Result<Option<Doc>> {
        self.inner.doc_get_at(name, revision).await
    }

    async fn doc_create(&self, name: &str, value: Value) -> hub::Result<Revision> {
        self.inner.doc_create(name, value).await
    }

    async fn doc_update(
        &self,
        name: &str,
        value: Value,
        revision: Revision,
    ) -> hub::Result<Revision> {
        self.inner.doc_update(name, value, revision).await
    }

    async fn doc_watch(&self, name: &str) -> hub::Result<Revisions> {
        self.inner.doc_watch(name).await
    }

    async fn doc_keys(&self, prefix: &str) -> hub::Result<Vec<String>> {
        if let Some(err) = self.faults.get(prefix).or(self.list_error.as_ref()) {
            return Err(err.clone());
        }
        let mut keys = self.inner.doc_keys(prefix).await?;
        for extra in &self.extra_keys {
            if extra.starts_with(prefix) && !keys.contains(extra) {
                keys.push(extra.clone());
            }
        }
        Ok(keys)
    }
}
