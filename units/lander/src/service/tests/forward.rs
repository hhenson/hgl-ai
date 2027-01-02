//! Shared by the counting and interrupted test hubs. Expand the whole
//! implementation so async_trait sees the custom methods too.
macro_rules! forward_hub {
    ($wrapper:ty, $($custom:item)*) => {
        #[async_trait]
        impl Hub for $wrapper {
            fn identity(&self) -> &str {
                self.0.identity()
            }
            fn host(&self) -> Option<&str> {
                self.0.host()
            }
            fn clock(&self) -> Arc<dyn Clock> {
                self.0.clock()
            }
            async fn publish(&self, event: Draft) -> hub::Result<SendReceipt> {
                self.0.publish(event).await
            }
            async fn send_note(&self, seat: &str, note: Draft) -> hub::Result<SendReceipt> {
                self.0.send_note(seat, note).await
            }
            async fn send_note_to(&self, seat: &Seat, note: Draft) -> hub::Result<SendReceipt> {
                self.0.send_note_to(seat, note).await
            }
            async fn request(&self, request: Draft, until: Time) -> hub::Result<Answer> {
                self.0.request(request, until).await
            }
            async fn requests(&self, unit: &str) -> hub::Result<Deliveries> {
                self.0.requests(unit).await
            }
            async fn pass(&self, request: &Message, host: &str) -> hub::Result<SendReceipt> {
                self.0.pass(request, host).await
            }
            async fn answer(&self, request: &Message, body: Value) -> hub::Result<()> {
                self.0.answer(request, body).await
            }
            async fn answer_once(&self, request: &Message, body: Value) -> hub::Result<()> {
                self.0.answer_once(request, body).await
            }
            async fn answer_first(&self, request: &Message, body: Value) -> hub::Result<bool> {
                self.0.answer_first(request, body).await
            }
            async fn consume(&self, durable: &str, filters: &[String]) -> hub::Result<Deliveries> {
                self.0.consume(durable, filters).await
            }
            async fn doc_create(&self, name: &str, value: Value) -> hub::Result<Revision> {
                self.0.doc_create(name, value).await
            }
            async fn doc_update(&self, name: &str, value: Value, at: Revision) -> hub::Result<Revision> {
                self.0.doc_update(name, value, at).await
            }
            async fn doc_delete(&self, name: &str, at: Revision) -> hub::Result<()> {
                self.0.doc_delete(name, at).await
            }
            async fn doc_watch(&self, name: &str) -> hub::Result<Revisions> {
                self.0.doc_watch(name).await
            }

            $($custom)*
        }
    };
}

pub(crate) use forward_hub;

use futures::StreamExt;
use hgl_ai_kit::{Clock, Draft, Hub, Message, Place, Reply, ScriptedClock, hub::memory::MemoryHub};
use serde_json::{Value, json};

pub(crate) async fn answer_once_keeps_the_first_reply(
    hub: &dyn Hub,
    memory: &MemoryHub,
    clock: &ScriptedClock,
) -> anyhow::Result<()> {
    let mut requests = hub.requests("lander").await?;
    let (mut env, body) = Draft::new("req.lander.land", Value::Null)
        .id("once-1")
        .stamp("operator", clock);
    let subject = "_INBOX.operator.once-1".to_owned();
    env.until = Some(clock.now() + chrono::Duration::minutes(1));
    env.reply = Some(subject.clone());
    let request = Message {
        env,
        body,
        place: Place::new("REQ", 0),
    };
    memory.inject(&request.env.kind, request.encode());
    let delivery = requests.next().await.unwrap()?;
    let req = delivery.message.as_ref().unwrap();
    let first = Reply::value(json!("first")).body(&req.env.id);
    let second = Reply::value(json!("second")).body(&req.env.id);
    hub.answer_once(req, first.clone()).await?;
    hub.answer_once(req, second).await?;
    assert_eq!(memory.take_reply(&subject).unwrap().body, first);
    delivery.ack().await?;
    Ok(())
}
