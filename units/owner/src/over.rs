//! A hub over another one: what it does not care for goes through as it is.

use std::sync::Arc;

use async_trait::async_trait;
use hgl_ai_kit::{
    Answer, Clock, Deliveries, Doc, Draft, Held, HeldKeys, Hub, Message, Place, Revision,
    Revisions, Seat, SendReceipt, Time, hub::Result,
};
use serde_json::Value;

/// What a hub over another one sees of what goes through it.
#[async_trait]
pub trait Layer: Send + Sync {
    fn hub(&self) -> &dyn Hub;

    /// Before the write `what` (`create`, `put`, `delete`, `publish`, `note`, `ask` or `reply`)
    /// of `name`: a document, the kind of a message, or the id of the request that is answered.
    /// What it gives comes back in [`Self::after`].
    async fn before(&self, _what: &str, _name: &str, _value: &Value) -> usize {
        0
    }

    /// After it; `done`, the hub took it.
    fn after(&self, _write: usize, _name: &str, _done: bool) {}

    /// Before the read `what` (`fetch`, `get` or `keys`) of `name`: an id, a document or a prefix.
    /// An error is the answer to it.
    async fn read(&self, _what: &str, _name: &str) -> Result<()> {
        Ok(())
    }

    /// The names of the documents under `prefix`.
    async fn keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.hub().doc_keys(prefix).await
    }

    /// What the unit is given.
    fn given(&self, all: Deliveries) -> Deliveries {
        all
    }
}

pub struct Over<L>(pub L);

impl<L: Layer> Over<L> {
    fn hub(&self) -> &dyn Hub {
        self.0.hub()
    }

    fn after<T>(&self, write: usize, name: &str, done: Result<T>) -> Result<T> {
        self.0.after(write, name, done.is_ok());
        done
    }
}

#[async_trait]
impl<L: Layer> Hub for Over<L> {
    fn identity(&self) -> &str {
        self.hub().identity()
    }

    fn host(&self) -> Option<&str> {
        self.hub().host()
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.hub().clock()
    }

    async fn publish(&self, event: Draft) -> Result<SendReceipt> {
        let kind = event.kind.clone();
        let write = self.0.before("publish", &kind, &event.body).await;
        self.after(write, &kind, self.hub().publish(event).await)
    }

    async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
        let kind = note.kind.clone();
        let write = self.0.before("note", &kind, &note.body).await;
        self.after(write, &kind, self.hub().send_note(seat, note).await)
    }

    async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt> {
        let kind = note.kind.clone();
        let write = self.0.before("note", &kind, &note.body).await;
        self.after(write, &kind, self.hub().send_note_to(seat, note).await)
    }

    async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
        let kind = request.kind.clone();
        let write = self.0.before("ask", &kind, &request.body).await;
        self.after(write, &kind, self.hub().request(request, until).await)
    }

    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        Ok(self.0.given(self.hub().requests(unit).await?))
    }

    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.hub().pass(request, host).await
    }

    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        let id = &request.env.id;
        let write = self.0.before("reply", id, &body).await;
        self.after(write, id, self.hub().answer(request, body).await)
    }

    async fn answer_if_empty(&self, request: &Message, body: Value) -> Result<()> {
        let id = &request.env.id;
        let write = self.0.before("reply", id, &body).await;
        self.after(write, id, self.hub().answer_if_empty(request, body).await)
    }

    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        Ok(self.0.given(self.hub().consume(durable, filters).await?))
    }

    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.0.read("fetch", id).await?;
        self.hub().fetch(id).await
    }

    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.hub().settled(identity, durable, place).await
    }

    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.0.read("get", name).await?;
        self.hub().doc_get(name).await
    }

    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.hub().doc_get_at(name, revision).await
    }

    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        let write = self.0.before("create", name, &value).await;
        self.after(write, name, self.hub().doc_create(name, value).await)
    }

    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        let write = self.0.before("put", name, &value).await;
        let done = self.hub().doc_update(name, value, revision).await;
        self.after(write, name, done)
    }

    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        let write = self.0.before("delete", name, &Value::Null).await;
        self.after(write, name, self.hub().doc_delete(name, revision).await)
    }

    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.hub().doc_watch(name).await
    }

    async fn doc_watch_all(&self, prefix: &str) -> Result<Revisions> {
        self.hub().doc_watch_all(prefix).await
    }

    async fn doc_hold(&self, prefix: &str) -> Result<Held> {
        self.hub().doc_hold(prefix).await
    }

    async fn doc_hold_keys(&self, prefix: &str) -> Result<HeldKeys> {
        self.hub().doc_hold_keys(prefix).await
    }

    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.0.read("keys", prefix).await?;
        self.0.keys(prefix).await
    }
}
