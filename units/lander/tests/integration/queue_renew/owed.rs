//! The document that owes the refusal of 34 is not JSON, so the hub gives neither its value nor
//! its revision. What is owed takes another name.
use super::*;
use hgl_ai_kit::{
    Deliveries, Doc, EventStep, HubError, Place, Seat,
    hub::{self, Revision, Revisions, SendReceipt, StreamState},
};

pub(super) const SPARE: &str = "doc.lander.owed.demo.land-34.1";

/// The memory hub holds JSON only, so this one gives the error of the real one for [OWED].
struct Garbled(Arc<dyn Hub>);

#[async_trait]
impl Hub for Garbled {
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
    async fn answer_first(&self, request: &Message, body: Value) -> hub::Result<bool> {
        self.0.answer_first(request, body).await
    }
    async fn consume(&self, durable: &str, filters: &[String]) -> hub::Result<Deliveries> {
        self.0.consume(durable, filters).await
    }
    async fn fetch(&self, id: &str) -> hub::Result<Option<Message>> {
        self.0.fetch(id).await
    }
    async fn read_at(&self, place: &Place) -> hub::Result<Option<Message>> {
        self.0.read_at(place).await
    }
    async fn events_tail(&self) -> hub::Result<Place> {
        self.0.events_tail().await
    }
    async fn stream_state(&self, of: &str) -> hub::Result<StreamState> {
        self.0.stream_state(of).await
    }
    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> hub::Result<EventStep> {
        self.0.event_next(filters, after, through).await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> hub::Result<bool> {
        self.0.settled(identity, durable, place).await
    }
    async fn doc_get(&self, name: &str) -> hub::Result<Option<Doc>> {
        if name == OWED {
            return Err(HubError::Invalid(format!("{name} is not JSON")));
        }
        self.0.doc_get(name).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> hub::Result<Option<Doc>> {
        self.0.doc_get_at(name, revision).await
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
    async fn doc_watch_all(&self, prefix: &str) -> hub::Result<Revisions> {
        self.0.doc_watch_all(prefix).await
    }
    async fn doc_hold(&self, prefix: &str) -> hub::Result<hub::Held> {
        self.0.doc_hold(prefix).await
    }
    async fn doc_keys(&self, prefix: &str) -> hub::Result<Vec<String>> {
        self.0.doc_keys(prefix).await
    }
}

/// From now on the document is there and cannot be read.
async fn garble(fleet: &mut Fleet) -> Result<()> {
    fleet.hub("lander").doc_create(OWED, json!("text")).await?;
    let none: Connect = Box::new(|who: &str| -> Arc<dyn Hub> { unreachable!("{who}") });
    let plain = std::mem::replace(&mut fleet.connect, none);
    fleet.connect = Box::new(move |who| Arc::new(Garbled(plain(who))));
    Ok(())
}

async fn assert_owed(fleet: &Fleet) -> Result<()> {
    let owed = fleet.hub("lander").doc_get(SPARE).await?.unwrap().value;
    let head = &fleet.rig.staged.head;
    assert_eq!(owed, json!({"pr":34,"head":head,"issue":12}));
    Ok(())
}

/// The attempt of 34 stayed and then missed. Its refusal is stated, or owed while the ID of
/// that event is taken.
#[tokio::test]
async fn a_miss_is_told_past_an_owed_document_that_is_no_json() -> Result<()> {
    for taken in [false, true] {
        let (mut fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        left_open(&fleet, &hub, false).await?;
        garble(&mut fleet).await?;
        let (at, _) = edit(&fleet, |value| value["dropping"] = json!(7)).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at).await?);
        if taken {
            take_refused_id(&fleet, "land-34").await?;
        }
        let ended = |hub: &MemoryHub| {
            attempt_of(hub)["state"] == "Missed" && (taken || !refused(hub).is_empty())
        };
        retried(&fleet, &lander, &hub, &idle, ended).await;
        if taken {
            assert_owed(&fleet).await?;
        } else {
            assert_refusal_of_34(&fleet, &hub);
        }
        assert!(stated(&hub, LANDED).is_empty());
        running.stop().await?;
    }
    Ok(())
}

/// The renewal refuses the ask of 34, whose event ID is taken.
#[tokio::test]
async fn a_renewal_owes_past_an_owed_document_that_is_no_json() -> Result<()> {
    let (mut fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    left_queued(&fleet).await?;
    garble(&mut fleet).await?;
    take_refused_id(&fleet, "land-34").await?;
    let (at, _) = edit(&fleet, |value| value["accepted"]["land-34"] = json!(7)).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    done(renewal(&fleet, at).await?);
    assert_eq!(fleet.asks().await?, json!([]));
    assert!(refused(&hub).is_empty());
    assert_owed(&fleet).await?;
    running.stop().await?;
    Ok(())
}

/// The renewal told the refusal of 34 and stopped before the new queue was saved. The hub no
/// longer has that event when the next lander goes on. The document that is no JSON is left.
#[tokio::test]
async fn a_told_refusal_is_not_owed_again_beside_a_document_that_is_no_json() -> Result<()> {
    let (mut fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    left_queued(&fleet).await?;
    garble(&mut fleet).await?;
    let (at, _) = edit(&fleet, |value| value["accepted"]["land-34"] = json!(7)).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let ask = renewal(&fleet, at);
    tokio::pin!(ask);
    let told = |hub: &MemoryHub| !refused(hub).is_empty();
    held_at(&hub, ask.as_mut(), &format!("put:{KEY}"), told).await;
    assert_refusal_of_34(&fleet, &hub);
    let own = fleet.hub("lander");
    assert!(own.doc_get(SPARE).await?.is_none());
    let (_lander, mut running) = restarted(&fleet, &hub, lander, running).await?;
    hub.remove(&stated(&hub, REFUSED)[0].place);
    let (reply, _) = reply_of(&fleet, &mut running, ask).await?;
    done(reply);
    assert!(refused(&hub).is_empty());
    assert!(own.doc_get(SPARE).await?.is_none());
    assert_eq!(fleet.asks().await?, json!([]));
    running.stop().await?;
    Ok(())
}

/// The ask of 34 is open and ready. The refusal that is saved for 35 cannot be stated.
#[tokio::test]
async fn an_owed_ask_does_not_land_beside_a_refusal_that_cannot_be_stated() -> Result<()> {
    let (mut fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    left_queued(&fleet).await?;
    let main = fleet.on(MAIN).await?;
    garble(&mut fleet).await?;
    edit(&fleet, refusing_35).await?;
    take_refused_id(&fleet, "land-35").await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let told = |hub: &MemoryHub| !refused(hub).is_empty();
    retried(&fleet, &lander, &hub, &idle, told).await;
    assert_eq!(refused(&hub), ["land-34"]);
    assert_refusal_of_34(&fleet, &hub);
    let asks = fleet.asks().await?;
    assert_eq!(asks.as_array().unwrap().len(), 1);
    assert_eq!(asks[0]["request"], "land-35");
    assert!(stated(&hub, LANDED).is_empty());
    assert_eq!(fleet.on(MAIN).await?, main);
    running.stop().await?;
    Ok(())
}
