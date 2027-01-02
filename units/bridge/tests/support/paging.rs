use futures::StreamExt;
use hgl_ai_kit::{
    Answer, Clock, Deliveries, Delivery, Doc, Draft, Hub, Message, Place, Time,
    clock::ScriptedClock,
    hub::{self, KeyPart, Revision, Revisions, Seat, SendReceipt, memory::MemoryHub},
};
use serde_json::{Value, json};
use std::sync::Arc;

type AnswerCall = dyn Fn(&Message) -> hub::Result<()> + Send + Sync;
type KeysCall = dyn Fn(&str, Option<&str>) -> hub::Result<()> + Send + Sync;

/// A hub over [`MemoryHub`] whose `doc_keys_from` returns a paged part and refuses `doc_keys`.
pub(crate) struct PagedOnce {
    inner: Arc<dyn Hub>,
    answer_call: Box<AnswerCall>,
    keys_call: Box<KeysCall>,
}

impl PagedOnce {
    #[allow(dead_code)]
    pub(crate) fn new(inner: Arc<dyn Hub>) -> Arc<Self> {
        Self::on_calls(inner, |_| Ok(()), |_, _| Ok(()))
    }

    #[allow(dead_code)]
    pub(crate) fn on_calls(
        inner: Arc<dyn Hub>,
        answer_call: impl Fn(&Message) -> hub::Result<()> + Send + Sync + 'static,
        keys_call: impl Fn(&str, Option<&str>) -> hub::Result<()> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            answer_call: Box::new(answer_call),
            keys_call: Box::new(keys_call),
        })
    }
}

#[async_trait::async_trait]
impl Hub for PagedOnce {
    fn identity(&self) -> &str {
        self.inner.identity()
    }
    fn host(&self) -> Option<&str> {
        self.inner.host()
    }
    fn clock(&self) -> Arc<dyn Clock> {
        self.inner.clock()
    }
    async fn publish(&self, _: Draft) -> hub::Result<SendReceipt> {
        unimplemented!()
    }
    async fn send_note(&self, _: &str, _: Draft) -> hub::Result<SendReceipt> {
        unimplemented!()
    }
    async fn send_note_to(&self, _: &Seat, _: Draft) -> hub::Result<SendReceipt> {
        unimplemented!()
    }
    async fn request(&self, _: Draft, _: Time) -> hub::Result<Answer> {
        unimplemented!()
    }
    async fn requests(&self, unit: &str) -> hub::Result<Deliveries> {
        self.inner.requests(unit).await
    }
    async fn pass(&self, _: &Message, _: &str) -> hub::Result<SendReceipt> {
        unimplemented!()
    }
    async fn answer(&self, _: &Message, _: Value) -> hub::Result<()> {
        panic!("answer must not be called")
    }
    async fn answer_once(&self, request: &Message, body: Value) -> hub::Result<()> {
        (self.answer_call)(request)?;
        self.inner.answer_once(request, body).await
    }
    async fn consume(&self, _: &str, _: &[String]) -> hub::Result<Deliveries> {
        unimplemented!()
    }
    async fn fetch(&self, _: &str) -> hub::Result<Option<Message>> {
        unimplemented!()
    }
    async fn settled(&self, _: &str, _: &str, _: &Place) -> hub::Result<bool> {
        unimplemented!()
    }
    async fn doc_get(&self, _: &str) -> hub::Result<Option<Doc>> {
        unimplemented!()
    }
    async fn doc_get_at(&self, _: &str, _: Revision) -> hub::Result<Option<Doc>> {
        unimplemented!()
    }
    async fn doc_create(&self, _: &str, _: Value) -> hub::Result<Revision> {
        unimplemented!()
    }
    async fn doc_update(&self, _: &str, _: Value, _: Revision) -> hub::Result<Revision> {
        unimplemented!()
    }
    async fn doc_watch(&self, _: &str) -> hub::Result<Revisions> {
        unimplemented!()
    }
    async fn doc_keys(&self, _: &str) -> hub::Result<Vec<String>> {
        panic!("unpaged doc_keys must not be called")
    }
    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> hub::Result<KeyPart> {
        (self.keys_call)(prefix, from)?;
        Ok(KeyPart {
            names: vec![from.unwrap_or(prefix).into()],
            next: Some(format!("{prefix}next")),
        })
    }
}

pub(crate) struct ScriptedRequest {
    pub(crate) memory: MemoryHub,
    #[allow(dead_code)]
    pub(crate) clock: ScriptedClock,
    pub(crate) inner: Arc<dyn Hub>,
    pub(crate) delivery: Delivery,
    pub(crate) subject: String,
}

impl ScriptedRequest {
    pub(crate) async fn new() -> Self {
        let (memory, clock) = MemoryHub::scripted();
        let inner = Arc::new(memory.connect("bridge"));
        let mut requests = inner.requests("bridge").await.unwrap();
        let (mut env, body) = Draft::new("req.bridge.run", json!({}))
            .id("req-once")
            .stamp("operator", &clock);
        let subject = "_INBOX.operator.req-once".to_string();
        env.until = Some(clock.now() + chrono::Duration::minutes(1));
        env.reply = Some(subject.clone());
        let injected = Message {
            env,
            body,
            place: Place::new("REQ", 0),
        };
        memory.inject(&injected.env.kind, injected.encode());
        let delivery = requests.next().await.unwrap().unwrap();
        Self {
            memory,
            clock,
            inner,
            delivery,
            subject,
        }
    }

    pub(crate) fn request(&self) -> &Message {
        self.delivery.message.as_ref().unwrap()
    }
}
