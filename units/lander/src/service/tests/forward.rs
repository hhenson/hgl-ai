//! Shared by the counting, interrupted and tracing test hubs. Expand the whole
//! implementation so async_trait sees the custom methods too.
macro_rules! forward_hub {
    ($wrapper:ty, $($custom:item)*) => {
        forward_hub!(@with_writes impl, $wrapper, [$($custom)*]);
    };
    (writes $wrapper:ty, $($custom:item)*) => {
        forward_hub!(@with_reads $wrapper, [
            async fn doc_get(&self, name: &str) -> hgl_ai_kit::hub::Result<Option<hgl_ai_kit::Doc>> {
                self.0.doc_get(name).await
            }
            $($custom)*
        ]);
    };
    (doc_get $wrapper:ty, $($custom:item)*) => {
        forward_hub!(@with_writes with_reads, $wrapper, [$($custom)*]);
    };
    (@with_writes $next:ident, $wrapper:ty, [$($acc:item)*]) => {
        forward_hub!(@$next $wrapper, [
            async fn publish(&self, event: hgl_ai_kit::Draft) -> hgl_ai_kit::hub::Result<hgl_ai_kit::hub::SendReceipt> {
                self.0.publish(event).await
            }
            async fn doc_create(&self, name: &str, value: serde_json::Value) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revision> {
                self.0.doc_create(name, value).await
            }
            async fn doc_update(
                &self,
                name: &str,
                value: serde_json::Value,
                at: hgl_ai_kit::Revision,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revision> {
                self.0.doc_update(name, value, at).await
            }
            $($acc)*
        ]);
    };
    (@with_reads $wrapper:ty, [$($acc:item)*]) => {
        forward_hub!(@impl $wrapper, [
            async fn fetch(&self, id: &str) -> hgl_ai_kit::hub::Result<Option<hgl_ai_kit::Message>> {
                self.0.fetch(id).await
            }
            async fn read_at(
                &self,
                place: &hgl_ai_kit::Place,
            ) -> hgl_ai_kit::hub::Result<Option<hgl_ai_kit::Message>> {
                self.0.read_at(place).await
            }
            async fn events_tail(&self) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Place> {
                self.0.events_tail().await
            }
            async fn stream_state(&self, of: &str) -> hgl_ai_kit::hub::Result<hgl_ai_kit::hub::StreamState> {
                self.0.stream_state(of).await
            }
            async fn event_next(
                &self,
                filters: &[String],
                after: &hgl_ai_kit::Place,
                through: &hgl_ai_kit::Place,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::hub::EventStep> {
                self.0.event_next(filters, after, through).await
            }
            async fn event_batch(
                &self,
                filters: &[String],
                after: &hgl_ai_kit::Place,
                through: &hgl_ai_kit::Place,
                limit: std::num::NonZeroUsize,
            ) -> hgl_ai_kit::hub::Result<Vec<hgl_ai_kit::hub::EventStep>> {
                self.0.event_batch(filters, after, through, limit).await
            }
            async fn settled(
                &self,
                identity: &str,
                durable: &str,
                place: &hgl_ai_kit::Place,
            ) -> hgl_ai_kit::hub::Result<bool> {
                self.0.settled(identity, durable, place).await
            }
            async fn doc_get_at(
                &self,
                name: &str,
                revision: hgl_ai_kit::Revision,
            ) -> hgl_ai_kit::hub::Result<Option<hgl_ai_kit::Doc>> {
                self.0.doc_get_at(name, revision).await
            }
            async fn doc_hold(&self, prefix: &str) -> hgl_ai_kit::hub::Result<hgl_ai_kit::hub::Held> {
                self.0.doc_hold(prefix).await
            }
            async fn doc_keys(&self, prefix: &str) -> hgl_ai_kit::hub::Result<Vec<String>> {
                self.0.doc_keys(prefix).await
            }
            async fn doc_keys_from(
                &self,
                prefix: &str,
                from: Option<&str>,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::hub::KeyPart> {
                self.0.doc_keys_from(prefix, from).await
            }
            $($acc)*
        ]);
    };
    (@impl $wrapper:ty, [$($rest:item)*]) => {
        #[async_trait]
        impl hgl_ai_kit::Hub for $wrapper {
            fn identity(&self) -> &str {
                self.0.identity()
            }
            fn host(&self) -> Option<&str> {
                self.0.host()
            }
            fn clock(&self) -> std::sync::Arc<dyn hgl_ai_kit::Clock> {
                self.0.clock()
            }
            async fn send_note(
                &self,
                seat: &str,
                note: hgl_ai_kit::Draft,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::hub::SendReceipt> {
                self.0.send_note(seat, note).await
            }
            async fn send_note_to(
                &self,
                seat: &hgl_ai_kit::hub::Seat,
                note: hgl_ai_kit::Draft,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::hub::SendReceipt> {
                self.0.send_note_to(seat, note).await
            }
            async fn request(
                &self,
                request: hgl_ai_kit::Draft,
                until: hgl_ai_kit::Time,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Answer> {
                self.0.request(request, until).await
            }
            async fn requests(&self, unit: &str) -> hgl_ai_kit::hub::Result<hgl_ai_kit::hub::Deliveries> {
                self.0.requests(unit).await
            }
            async fn pass(
                &self,
                request: &hgl_ai_kit::Message,
                host: &str,
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::hub::SendReceipt> {
                self.0.pass(request, host).await
            }
            async fn answer(&self, request: &hgl_ai_kit::Message, body: serde_json::Value) -> hgl_ai_kit::hub::Result<()> {
                self.0.answer(request, body).await
            }
            async fn answer_once(
                &self,
                request: &hgl_ai_kit::Message,
                body: serde_json::Value,
            ) -> hgl_ai_kit::hub::Result<()> {
                self.0.answer_once(request, body).await
            }
            async fn answer_first(
                &self,
                request: &hgl_ai_kit::Message,
                body: serde_json::Value,
            ) -> hgl_ai_kit::hub::Result<bool> {
                self.0.answer_first(request, body).await
            }
            async fn consume(
                &self,
                durable: &str,
                filters: &[String],
            ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::hub::Deliveries> {
                self.0.consume(durable, filters).await
            }
            async fn doc_delete(&self, name: &str, at: hgl_ai_kit::Revision) -> hgl_ai_kit::hub::Result<()> {
                self.0.doc_delete(name, at).await
            }
            async fn doc_watch(&self, name: &str) -> hgl_ai_kit::hub::Result<hgl_ai_kit::hub::Revisions> {
                self.0.doc_watch(name).await
            }

            $($rest)*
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
