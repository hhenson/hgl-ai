//! A connected JetStream operation can be rejected as Invalid. MemoryHub's
//! cut models a disconnect, so delegate everything except one chosen call.
use futures::StreamExt;
use hgl_ai_kit::{
    Answer, Clock, Deliveries, Doc, Draft, Hub, HubError, Message, Place, Revision, Revisions,
    Seat, SendReceipt, Time, hub::Result,
};
use serde_json::Value;
use std::sync::{Arc, Mutex};

pub struct RejectOnce {
    hub: Arc<dyn Hub>,
    point: Mutex<Option<String>>,
    reads: Arc<Mutex<Vec<String>>>,
    removal: Mutex<Option<(String, Arc<Removal>)>>,
    consumer: Mutex<Option<Arc<Removal>>>,
    requests: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    always: Mutex<Option<String>>,
}

/// A call that is held until it is let go.
#[derive(Default)]
pub struct Removal {
    pub reached: tokio::sync::Notify,
    pub open: tokio::sync::Notify,
}

impl RejectOnce {
    pub fn new(hub: Arc<dyn Hub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            point: Mutex::default(),
            reads: Arc::default(),
            removal: Mutex::default(),
            consumer: Mutex::default(),
            requests: Mutex::default(),
            always: Mutex::default(),
        })
    }

    /// Inject an error into the next request stream on signal.
    pub fn fail_requests(&self) -> tokio::sync::oneshot::Sender<()> {
        let (send, receive) = tokio::sync::oneshot::channel();
        *self.requests.lock().unwrap() = Some(receive);
        send
    }

    pub fn hold_consumer(&self) -> Arc<Removal> {
        let held = Arc::<Removal>::default();
        *self.consumer.lock().unwrap() = Some(held.clone());
        held
    }

    /// Hold the next removal of the document `name`.
    pub fn hold_removal(&self, name: &str) -> Arc<Removal> {
        let held = Arc::<Removal>::default();
        *self.removal.lock().unwrap() = Some((name.into(), held.clone()));
        held
    }

    pub fn arm(&self, point: &str) {
        *self.point.lock().unwrap() = Some(point.into());
    }

    /// As [`Self::arm`], for every call until this is given none.
    pub fn refuse(&self, point: Option<&str>) {
        *self.always.lock().unwrap() = point.map(Into::into);
    }

    pub fn fired(&self) -> bool {
        self.point.lock().unwrap().is_none()
    }

    /// The names of the documents read since the last call. Among them, in order:
    /// `consume:<durable>` as it is opened, `given` for each delivery of it and
    /// `publish:<kind>`.
    pub fn take_reads(&self) -> Vec<String> {
        std::mem::take(&mut self.reads.lock().unwrap())
    }

    fn check(&self, key: &str) -> Result<()> {
        let mut point = self.point.lock().unwrap();
        let once = point.as_deref() == Some(key);
        if once {
            *point = None;
        }
        if once || self.always.lock().unwrap().as_deref() == Some(key) {
            return Err(HubError::Invalid(format!("operation rejected on {key}")));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Hub for RejectOnce {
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
        let point = format!("publish:{}", event.kind);
        self.reads.lock().unwrap().push(point);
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
        let requests = self.hub.requests(unit).await?;
        let Some(signal) = self.requests.lock().unwrap().take() else {
            return Ok(requests);
        };
        let failure = futures::stream::once(async move {
            signal.await.unwrap();
            Err(HubError::Invalid("lost request stream".into()))
        });
        Ok(futures::stream::select(requests, failure).boxed())
    }
    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.hub.pass(request, host).await
    }
    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        self.hub.answer(request, body).await
    }
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        let held = self.consumer.lock().unwrap().take();
        if let Some(held) = held {
            held.reached.notify_one();
            held.open.notified().await;
        }
        let point = format!("consume:{durable}");
        self.check(&point)?;
        let deliveries = self.hub.consume(durable, filters).await?;
        self.reads.lock().unwrap().push(point);
        let reads = self.reads.clone();
        let given = move |_: &_| reads.lock().unwrap().push("given".into());
        Ok(deliveries.inspect(given).boxed())
    }
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.hub.fetch(id).await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.hub.settled(identity, durable, place).await
    }
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.reads.lock().unwrap().push(name.into());
        self.hub.doc_get(name).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.hub.doc_get_at(name, revision).await
    }
    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.hub.doc_create(name, value).await
    }
    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.check(name)?;
        let accepting = name == "doc.state.handoff" && value["accepted"] == true;
        let written = self.hub.doc_update(name, value, revision).await?;
        if accepting && self.check("accepted").is_err() {
            return Err(HubError::Unreachable {
                url: "memory".into(),
                reason: "lost acceptance reply".into(),
            });
        }
        Ok(written)
    }
    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        let held = {
            let mut removal = self.removal.lock().unwrap();
            removal.take_if(|(of, _)| of == name)
        };
        if let Some((_, held)) = held {
            held.reached.notify_one();
            held.open.notified().await;
        }
        self.hub.doc_delete(name, revision).await
    }
    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.hub.doc_watch(name).await
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        if self.check(&format!("listing timeout:{prefix}")).is_err() {
            return Err(HubError::Unreachable {
                url: "memory".into(),
                reason: "opening the listing timed out".into(),
            });
        }
        self.check(prefix)?;
        self.hub.doc_keys(prefix).await
    }
}
