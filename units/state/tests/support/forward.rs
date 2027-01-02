//! Shared test `Hub` delegation and forwarding helpers for library and unit tests.
use futures::StreamExt;
use hgl_ai_kit::{
    Answer, Draft, Hub, HubError, KeyPart, Message,
    hub::{Result, memory::MemoryHub},
};
use serde_json::Value;
use std::sync::{Arc, Mutex};

/// Expand a `Hub` impl forwarding all standard methods to `self.hub`,
/// leaving only the custom methods to the caller.
macro_rules! forward_hub {
    ($wrapper:ty, $($custom:item)*) => {
        #[async_trait::async_trait]
        impl hgl_ai_kit::Hub for $wrapper {
            fn identity(&self) -> &str {
                self.hub.identity()
            }
            fn host(&self) -> Option<&str> {
                self.hub.host()
            }
            fn clock(&self) -> std::sync::Arc<dyn hgl_ai_kit::Clock> {
                self.hub.clock()
            }
            async fn publish(
                &self,
                event: hgl_ai_kit::Draft,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
                self.hub.publish(event).await
            }
            async fn send_note(
                &self,
                seat: &str,
                note: hgl_ai_kit::Draft,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
                self.hub.send_note(seat, note).await
            }
            async fn send_note_to(
                &self,
                seat: &hgl_ai_kit::Seat,
                note: hgl_ai_kit::Draft,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
                self.hub.send_note_to(seat, note).await
            }
            async fn request(
                &self,
                request: hgl_ai_kit::Draft,
                until: hgl_ai_kit::Time,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Answer> {
                self.hub.request(request, until).await
            }
            async fn requests(
                &self,
                unit: &str,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Deliveries> {
                self.hub.requests(unit).await
            }
            async fn pass(
                &self,
                request: &hgl_ai_kit::Message,
                host: &str,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
                self.hub.pass(request, host).await
            }
            async fn consume(
                &self,
                durable: &str,
                filters: &[String],
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Deliveries> {
                self.hub.consume(durable, filters).await
            }
            async fn fetch(
                &self,
                id: &str,
            ) -> hgl_ai_kit::hub::Result<Option<hgl_ai_kit::Message>> {
                self.hub.fetch(id).await
            }
            async fn settled(
                &self,
                identity: &str,
                durable: &str,
                place: &hgl_ai_kit::Place,
            ) -> hgl_ai_kit::hub::Result<bool> {
                self.hub.settled(identity, durable, place).await
            }
            async fn doc_get(
                &self,
                name: &str,
            ) -> hgl_ai_kit::hub::Result<Option<hgl_ai_kit::Doc>> {
                self.hub.doc_get(name).await
            }
            async fn doc_get_at(
                &self,
                name: &str,
                revision: hgl_ai_kit::Revision,
            ) -> hgl_ai_kit::hub::Result<Option<hgl_ai_kit::Doc>> {
                self.hub.doc_get_at(name, revision).await
            }
            async fn doc_create(
                &self,
                name: &str,
                value: serde_json::Value,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revision> {
                self.hub.doc_create(name, value).await
            }
            async fn doc_update(
                &self,
                name: &str,
                value: serde_json::Value,
                revision: hgl_ai_kit::Revision,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revision> {
                self.hub.doc_update(name, value, revision).await
            }
            async fn doc_watch(
                &self,
                name: &str,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revisions> {
                self.hub.doc_watch(name).await
            }

            $($custom)*
        }
    };
}

#[allow(unused_imports)]
pub(crate) use forward_hub;

/// Test hub that rejects `answer` and `doc_keys` so wrappers must forward
/// `answer_once` and `doc_keys_from` directly.
pub(crate) struct ForwardSpy {
    hub: Arc<dyn Hub>,
    key_calls: Mutex<Vec<(String, Option<String>)>>,
    answer_once_calls: Mutex<usize>,
    part: KeyPart,
}

impl ForwardSpy {
    pub(crate) fn new(hub: Arc<dyn Hub>, part: KeyPart) -> Arc<Self> {
        Arc::new(Self {
            hub,
            key_calls: Mutex::default(),
            answer_once_calls: Mutex::default(),
            part,
        })
    }

    pub(crate) fn key_calls(&self) -> Vec<(String, Option<String>)> {
        self.key_calls.lock().unwrap().clone()
    }

    pub(crate) fn answer_once_calls(&self) -> usize {
        *self.answer_once_calls.lock().unwrap()
    }
}

forward_hub! {
    ForwardSpy,
    async fn answer(&self, _request: &Message, _body: Value) -> Result<()> {
        Err(HubError::Invalid(
            "answer called instead of answer_once".into(),
        ))
    }
    async fn answer_once(&self, request: &Message, body: Value) -> Result<()> {
        *self.answer_once_calls.lock().unwrap() += 1;
        self.hub.answer_once(request, body).await
    }
    async fn doc_keys(&self, _prefix: &str) -> Result<Vec<String>> {
        Err(HubError::Invalid(
            "doc_keys called instead of doc_keys_from".into(),
        ))
    }
    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> Result<KeyPart> {
        self.key_calls
            .lock()
            .unwrap()
            .push((prefix.into(), from.map(str::to_owned)));
        Ok(self.part.clone())
    }
}

/// Send `draft` to `state`, answer it twice via `answer_once`, acknowledge the
/// delivery, and assert the asker receives `first`.
pub(crate) async fn assert_answer_once_keeps_first(
    bus: &MemoryHub,
    hub: &dyn Hub,
    draft: Draft,
    first: Value,
    second: Value,
) {
    bus.only("req.state.>", &["asker"]);
    let asker = bus.connect("asker");
    let mut requests = hub.requests("state").await.unwrap();
    let until = hub.clock().now() + chrono::Duration::minutes(1);
    let (answer, delivery) = tokio::try_join!(asker.request(draft, until), async {
        let delivery = requests.next().await.unwrap()?;
        let req = delivery.message.as_ref().unwrap();
        hub.answer_once(req, first.clone()).await?;
        hub.answer_once(req, second).await?;
        Ok(delivery)
    })
    .unwrap();
    delivery.ack().await.unwrap();
    match answer {
        Answer::Reply(reply) => assert_eq!(reply.body, first),
        other => panic!("expected reply, got {other:?}"),
    }
}
