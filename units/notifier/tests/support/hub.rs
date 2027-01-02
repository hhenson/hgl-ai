//! Shared `Hub` forwarding wrapper for unit and integration tests with per-test fault hooks.

use std::{
    num::NonZeroUsize,
    ops::{Deref, DerefMut},
    sync::Arc,
};

use async_trait::async_trait;
use hgl_ai_kit::{
    Answer, Clock, Deliveries, Doc, Draft, EventStep, Held, HeldKeys, Hub, KeyPart, Message,
    NoteInbox, Place, Revision, Revisions, Seat, SendReceipt, StreamState, Time, hub,
};
use serde_json::Value;

pub trait Hooks: Send + Sync {
    fn before_event_batch(&self, _after: &Place) -> hub::Result<()> {
        Ok(())
    }
    fn before_doc_get(&self, _name: &str) -> hub::Result<()> {
        Ok(())
    }
    fn after_doc_create(&self, _name: &str) -> hub::Result<()> {
        Ok(())
    }
    fn after_doc_update(&self, _name: &str) -> hub::Result<()> {
        Ok(())
    }
    fn on_doc_hold_keys(&self, _prefix: &str) {}
    fn before_doc_keys(&self, _prefix: &str) -> hub::Result<()> {
        Ok(())
    }
    fn on_doc_keys(&self, _prefix: &str) {}
    fn doc_keys_page_size(&self, _prefix: &str, _from: Option<&str>) -> Option<usize> {
        None
    }
}

pub struct FaultHub<H> {
    pub inner: Arc<dyn Hub>,
    pub hooks: H,
}

impl<H> FaultHub<H> {
    pub fn wrap(inner: Arc<dyn Hub>, hooks: H) -> Self {
        Self { inner, hooks }
    }
}

impl<H> Deref for FaultHub<H> {
    type Target = H;

    fn deref(&self) -> &Self::Target {
        &self.hooks
    }
}

impl<H> DerefMut for FaultHub<H> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.hooks
    }
}

#[async_trait]
impl<H: Hooks> Hub for FaultHub<H> {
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

    async fn answer_once(&self, request: &Message, body: Value) -> hub::Result<()> {
        self.inner.answer_once(request, body).await
    }

    async fn consume(&self, durable: &str, filters: &[String]) -> hub::Result<Deliveries> {
        self.inner.consume(durable, filters).await
    }

    async fn note_inbox(&self, durable: &str, seat: &Seat) -> hub::Result<NoteInbox> {
        self.inner.note_inbox(durable, seat).await
    }

    async fn control_inbox(&self, durable: &str, name: &str) -> hub::Result<NoteInbox> {
        self.inner.control_inbox(durable, name).await
    }

    async fn fetch(&self, id: &str) -> hub::Result<Option<Message>> {
        self.inner.fetch(id).await
    }

    async fn read_at(&self, place: &Place) -> hub::Result<Option<Message>> {
        self.inner.read_at(place).await
    }

    async fn events_tail(&self) -> hub::Result<Place> {
        self.inner.events_tail().await
    }

    async fn stream_state(&self, of: &str) -> hub::Result<StreamState> {
        self.inner.stream_state(of).await
    }

    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> hub::Result<EventStep> {
        self.inner.event_next(filters, after, through).await
    }

    async fn event_batch(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
        limit: NonZeroUsize,
    ) -> hub::Result<Vec<EventStep>> {
        self.hooks.before_event_batch(after)?;
        self.inner.event_batch(filters, after, through, limit).await
    }

    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> hub::Result<bool> {
        self.inner.settled(identity, durable, place).await
    }

    async fn doc_get(&self, name: &str) -> hub::Result<Option<Doc>> {
        self.hooks.before_doc_get(name)?;
        self.inner.doc_get(name).await
    }

    async fn doc_get_at(&self, name: &str, revision: Revision) -> hub::Result<Option<Doc>> {
        self.inner.doc_get_at(name, revision).await
    }

    async fn doc_create(&self, name: &str, value: Value) -> hub::Result<Revision> {
        let rev = self.inner.doc_create(name, value).await?;
        self.hooks.after_doc_create(name)?;
        Ok(rev)
    }

    async fn doc_update(
        &self,
        name: &str,
        value: Value,
        revision: Revision,
    ) -> hub::Result<Revision> {
        let rev = self.inner.doc_update(name, value, revision).await?;
        self.hooks.after_doc_update(name)?;
        Ok(rev)
    }

    async fn doc_delete(&self, name: &str, revision: Revision) -> hub::Result<()> {
        self.inner.doc_delete(name, revision).await
    }

    async fn doc_watch(&self, name: &str) -> hub::Result<Revisions> {
        self.inner.doc_watch(name).await
    }

    async fn doc_watch_all(&self, prefix: &str) -> hub::Result<Revisions> {
        self.inner.doc_watch_all(prefix).await
    }

    async fn doc_hold(&self, prefix: &str) -> hub::Result<Held> {
        self.inner.doc_hold(prefix).await
    }

    async fn doc_hold_keys(&self, prefix: &str) -> hub::Result<HeldKeys> {
        self.hooks.on_doc_hold_keys(prefix);
        self.inner.doc_hold_keys(prefix).await
    }

    async fn doc_keys(&self, prefix: &str) -> hub::Result<Vec<String>> {
        self.hooks.before_doc_keys(prefix)?;
        self.hooks.on_doc_keys(prefix);
        self.inner.doc_keys(prefix).await
    }

    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> hub::Result<KeyPart> {
        self.hooks.on_doc_keys(prefix);
        if let Some(limit) = self.hooks.doc_keys_page_size(prefix, from) {
            let mut all = self.inner.doc_keys(prefix).await?;
            all.sort();
            all.retain(|k| from.is_none_or(|f| k.as_str() >= f));
            let next = all.get(limit).cloned();
            let names = all.into_iter().take(limit).collect();
            return Ok(KeyPart { names, next });
        }
        self.inner.doc_keys_from(prefix, from).await
    }
}
