//! A tester that starts beside the one it replaces (hgl-ai#4091). The kit has
//! it up and healthy, and until it has the lock on the work it is given none.
use super::{Bus, Worker};
use crate::lane::Lane;
use async_trait::async_trait;
use futures::{StreamExt, stream};
use hgl_ai_kit::{
    Answer, Clock, Deliveries, Doc, Draft, Held, Hub, Message, Place, Revision, Revisions, Seat,
    SendReceipt, StreamState, Time, hub::Result,
};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::watch;

const HEALTH: &str = "req.tester.health";

impl Worker {
    /// `hub` for the service of a standby, and what opens it once this worker
    /// has started.
    pub(crate) fn standby(&self, hub: Bus) -> anyhow::Result<(Bus, watch::Sender<bool>)> {
        self.check_identity(hub.as_ref())?;
        let (open, live) = watch::channel(false);
        let lane = self.lane.clone();
        Ok((Arc::new(Standby { hub, live, lane }), open))
    }
}

struct Standby {
    hub: Bus,
    live: watch::Receiver<bool>,
    lane: Arc<Lane>,
}

#[async_trait]
impl Hub for Standby {
    /// Both testers read one consumer, so either can be given a request. This
    /// one returns all but health, for the other or for itself later.
    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        let (live, lane) = (self.live.clone(), self.lane.clone());
        let given = self.hub.requests(unit).await?;
        let mine = given.filter_map(move |d| {
            let (live, lane) = (live.clone(), lane.clone());
            async move {
                let health = |m: &Message| m.env.kind == HEALTH;
                let d = match d {
                    Ok(d) if !*live.borrow() && !d.message.as_ref().is_ok_and(health) => d,
                    d => return Some(d),
                };
                // One that is not returned comes again after the hub's own wait.
                if let Err(e) = d.nak(lane.standby_return()).await {
                    tracing::warn!(place = ?d.place(), %e, "cannot return a request");
                }
                None
            }
        });
        Ok(mine.boxed())
    }
    /// Opened late, as an open consumer would take events from the other tester.
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        let (hub, mut live) = (self.hub.clone(), self.live.clone());
        let (durable, filters) = (durable.to_owned(), filters.to_vec());
        let opened = async move {
            if live.wait_for(|live| *live).await.is_err() {
                std::future::pending::<()>().await;
            }
            match hub.consume(&durable, &filters).await {
                Ok(events) => events,
                Err(e) => stream::iter([Err(e)]).boxed(),
            }
        };
        Ok(stream::once(opened).flatten().boxed())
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
    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.hub.pass(request, host).await
    }
    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        self.hub.answer(request, body).await
    }
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.hub.fetch(id).await
    }
    async fn read_at(&self, place: &Place) -> Result<Option<Message>> {
        self.hub.read_at(place).await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.hub.settled(identity, durable, place).await
    }
    async fn stream_state(&self, of: &str) -> Result<StreamState> {
        self.hub.stream_state(of).await
    }
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.hub.doc_get(name).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.hub.doc_get_at(name, revision).await
    }
    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.hub.doc_create(name, value).await
    }
    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.hub.doc_update(name, value, revision).await
    }
    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        self.hub.doc_delete(name, revision).await
    }
    async fn doc_purge_before(&self, name: &str, keep: Revision, created: Time) -> Result<()> {
        self.hub.doc_purge_before(name, keep, created).await
    }
    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.hub.doc_watch(name).await
    }
    async fn doc_watch_all(&self, prefix: &str) -> Result<Revisions> {
        self.hub.doc_watch_all(prefix).await
    }
    async fn doc_hold(&self, prefix: &str) -> Result<Held> {
        self.hub.doc_hold(prefix).await
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.hub.doc_keys(prefix).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::{hub::memory::MemoryHub, testing::hub_suite::start_wrapped_recovery};
    use serde_json::json;

    #[tokio::test(start_paused = true)]
    async fn standby_trims_recovered_history_after_ack() {
        let (memory, clock) = MemoryHub::scripted();
        memory.unit("aside", "aside", false);
        let hub = Arc::new(memory.connect("aside"));
        let root = tempfile::tempdir().unwrap();
        let settings = json!({"host":"test-a","root":root.path()});
        let worker = Worker::new(Lane::new(serde_json::from_value(settings).unwrap()).unwrap());
        let (standby, open) = worker.standby(hub.clone()).unwrap();
        open.send(true).unwrap();

        let (mut service, place, stuck) =
            start_wrapped_recovery(hub.as_ref(), standby, &clock).await;
        let name = &stuck.name;
        let ack = memory.gate(&format!("ack:{place}"));
        clock.advance(chrono::Duration::seconds(30));
        ack.reached().await;

        let past = hub.doc_get(name).await.unwrap().unwrap();
        assert_eq!(past.value["hold"], "past");
        assert_eq!(
            hub.doc_get_at(name, stuck.revision).await.unwrap(),
            Some(stuck.clone())
        );
        let mut value = past.value.clone();
        value["newer"] = json!({"message": "keep the whole document"});
        let revision = hub.doc_update(name, value, past.revision).await.unwrap();
        let newer = hub.doc_get(name).await.unwrap().unwrap();
        assert_eq!(newer.revision, revision);

        ack.open();
        service
            .wait(|s| s.handled.iter().any(|(handled, _, _)| handled == &place))
            .await;

        assert_eq!(hub.doc_get_at(name, stuck.revision).await.unwrap(), None);
        assert_eq!(
            hub.doc_get_at(name, past.revision).await.unwrap(),
            Some(past)
        );
        assert_eq!(hub.doc_get(name).await.unwrap(), Some(newer));
        service.stop().await.unwrap();
    }
}
