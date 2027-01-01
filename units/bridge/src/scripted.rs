//! What tests of several modules share: a hub that only reads, as its test scripts it, and
//! a seat's build with its records.
use super::*;
use kit::hub::{EventStep, Result, StreamState};
use kit::{Clock, Place};

/// What a [`Scripted`] hub answers. A read that a test does not expect has no answer.
#[async_trait::async_trait]
pub(crate) trait Reads: Send + Sync {
    fn identity(&self) -> &str {
        "bridge.one"
    }
    fn host(&self) -> Option<&str> {
        Some("one")
    }
    fn clock(&self) -> Arc<dyn Clock> {
        Arc::new(kit::ScriptedClock::at_epoch())
    }
    async fn fetch(&self, _: &str) -> Result<Option<Message>> {
        unimplemented!()
    }
    async fn events_tail(&self) -> Result<Place> {
        unimplemented!()
    }
    async fn stream_state(&self, _: &str) -> Result<StreamState> {
        unimplemented!()
    }
    async fn event_next(&self, _: &[String], _: &Place, _: &Place) -> Result<EventStep> {
        unimplemented!()
    }
    async fn doc_get(&self, _: &str) -> Result<Option<Doc>> {
        unimplemented!()
    }
    async fn doc_keys(&self, _: &str) -> Result<Vec<String>> {
        unimplemented!()
    }
}

/// A hub that has the reads of `R`, and nothing else.
pub(crate) struct Scripted<R>(pub R);

#[async_trait::async_trait]
impl<R: Reads> Hub for Scripted<R> {
    fn identity(&self) -> &str {
        self.0.identity()
    }
    fn host(&self) -> Option<&str> {
        self.0.host()
    }
    fn clock(&self) -> Arc<dyn Clock> {
        self.0.clock()
    }
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.0.fetch(id).await
    }
    async fn events_tail(&self) -> Result<Place> {
        self.0.events_tail().await
    }
    async fn stream_state(&self, of: &str) -> Result<StreamState> {
        self.0.stream_state(of).await
    }
    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> Result<EventStep> {
        self.0.event_next(filters, after, through).await
    }
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.0.doc_get(name).await
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.0.doc_keys(prefix).await
    }
    async fn publish(&self, _: Draft) -> Result<kit::SendReceipt> {
        unimplemented!()
    }
    async fn send_note(&self, _: &str, _: Draft) -> Result<kit::SendReceipt> {
        unimplemented!()
    }
    async fn send_note_to(&self, _: &kit::hub::Seat, _: Draft) -> Result<kit::SendReceipt> {
        unimplemented!()
    }
    async fn request(&self, _: Draft, _: Time) -> Result<kit::Answer> {
        unimplemented!()
    }
    async fn requests(&self, _: &str) -> Result<kit::Deliveries> {
        unimplemented!()
    }
    async fn pass(&self, _: &Message, _: &str) -> Result<kit::SendReceipt> {
        unimplemented!()
    }
    async fn answer(&self, _: &Message, _: Value) -> Result<()> {
        unimplemented!()
    }
    async fn consume(&self, _: &str, _: &[String]) -> Result<kit::Deliveries> {
        unimplemented!()
    }
    async fn settled(&self, _: &str, _: &str, _: &Place) -> Result<bool> {
        unimplemented!()
    }
    async fn doc_get_at(&self, _: &str, _: Revision) -> Result<Option<Doc>> {
        unimplemented!()
    }
    async fn doc_create(&self, _: &str, _: Value) -> Result<Revision> {
        unimplemented!()
    }
    async fn doc_update(&self, _: &str, _: Value, _: Revision) -> Result<Revision> {
        unimplemented!()
    }
    async fn doc_watch(&self, _: &str) -> Result<kit::Revisions> {
        unimplemented!()
    }
}

/// The turn that asked for a [`build`].
pub(crate) const TURN: &str = "20261219T120000Z-one-review-demo-13-1";

/// The ask `ask` of `seat` for the `iterate` build `build`, what the builder says of it, and
/// the builder's record of it.
pub(crate) fn build(seat: &Value, ask: &str, build: &str) -> (Value, Value, Value) {
    let of = json!({"repo":"demo","issue":seat["issue"]});
    let row = json!({"kind":"build","id":ask,"ref":build,"purpose":"iterate",
        "expected":"build","turn":TURN,"task":of});
    let head = "1111111111111111111111111111111111111111";
    let summary = json!({"v":1,"id":build,"repo":"demo","head":head,"host":"build-a",
        "platform":"linux","arch":"x86_64","executor":"local","status":"pass",
        "steps":[{"name":"compile","status":"pass"}],
        "started_at":"20261217T000000Z","log_dir":""});
    let mut record = summary.clone();
    record["purpose"] = json!("iterate");
    record["unit"] = json!("demo");
    record["notify_parts"] = seat.clone();
    let role = ["designer", "implementor"][usize::from(seat["kind"] == "worker")];
    record["asked"] = json!({"request":{
        "env":{"id":ask,"kind":"req.builder.run","v":2,"time":"20261217T000000Z",
            "sender":"bridge.one","about":of,"role":role,
            "seat_parts":seat,"reply":"_INBOX.bridge.one.ask",
            "until":"20261217T000500Z"},
        "body":{"id":build,"repo":"demo","issue":of["issue"],"head":head,
            "purpose":"iterate","unit":"demo"}}});
    (row, summary, record)
}
