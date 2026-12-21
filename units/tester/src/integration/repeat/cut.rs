//! Drop the replacement write's response and fail its first readback.
//! The memory hub's own cut can independently prevent the write itself.
use async_trait::async_trait;
use hgl_ai_kit::{
    Answer, Clock, Deliveries, Doc, Draft, Hub, HubError, Message, Place, Revision, Revisions,
    Seat, SendReceipt, Time, hub::Result,
};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, oneshot};

pub(super) struct Cut {
    hub: Arc<dyn Hub>,
    create_reply: Mutex<Option<(String, oneshot::Receiver<()>)>>,
    unreadable: Mutex<Option<(String, usize)>>,
    pub read_failed: Notify,
    pub create_failed: Notify,
}

impl Cut {
    pub fn new(hub: Arc<dyn Hub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            create_reply: Mutex::default(),
            unreadable: Mutex::default(),
            read_failed: Notify::new(),
            create_failed: Notify::new(),
        })
    }

    pub fn fail_next_read(&self, name: &str) {
        self.fail_read_after(name, 0);
    }

    pub fn hold_create_reply(&self, name: &str) -> oneshot::Sender<()> {
        let (tx, rx) = oneshot::channel();
        *self.create_reply.lock().unwrap() = Some((name.into(), rx));
        tx
    }

    pub fn fail_read_after(&self, name: &str, skip: usize) {
        *self.unreadable.lock().unwrap() = Some((name.into(), skip));
    }
}

fn lost() -> HubError {
    HubError::Unreachable {
        url: "memory".into(),
        reason: "lost response".into(),
    }
}

#[async_trait]
impl Hub for Cut {
    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        let replacing = value["replaced"]["override"].is_string();
        let result = self.hub.doc_update(name, value, revision).await;
        if replacing {
            self.fail_next_read(name);
            return Err(lost());
        }
        result
    }

    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        if self
            .unreadable
            .lock()
            .unwrap()
            .take_if(|(key, skip)| {
                if key != name {
                    return false;
                }
                if *skip == 0 {
                    return true;
                }
                *skip -= 1;
                false
            })
            .is_some()
        {
            self.read_failed.notify_one();
            return Err(lost());
        }
        self.hub.doc_get(name).await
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
    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        self.hub.requests(unit).await
    }
    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.hub.pass(request, host).await
    }
    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        self.hub.answer(request, body).await
    }
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        self.hub.consume(durable, filters).await
    }
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.hub.fetch(id).await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.hub.settled(identity, durable, place).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.hub.doc_get_at(name, revision).await
    }
    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        let revision = self.hub.doc_create(name, value).await.inspect_err(|e| {
            if matches!(e, HubError::Unreachable { .. }) {
                self.create_failed.notify_one();
            }
        })?;
        let held = self
            .create_reply
            .lock()
            .unwrap()
            .take_if(|(k, _)| k == name);
        if let Some((_, reply)) = held {
            reply.await.map_err(|_| lost())?;
        }
        Ok(revision)
    }
    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.hub.doc_watch(name).await
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.hub.doc_keys(prefix).await
    }
}
