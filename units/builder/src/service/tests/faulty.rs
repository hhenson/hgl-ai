//! A hub that goes away, or loses its answer, at the calls that a test picks. The scripted
//! hub's own `cut` fails a write before it is made, and no read.
use super::*;
use hgl_ai_kit::{
    Answer, Clock, Deliveries, Place, Revision, Revisions, SendReceipt, clock::Time, hub::Result,
};

#[derive(Clone, Copy)]
pub(crate) enum Fault {
    No,
    /// The hub does not get the call.
    Away,
    /// The hub does it, and the caller is not told.
    Lost,
    /// The hub rejects the call.
    Invalid,
    /// The hub answered, but the list changed while it was read.
    Changing,
    /// A listing ends after its first name, and the caller is not told.
    Short,
}

type Pick = dyn Fn(&str, &str, &Value) -> Fault + Send + Sync;

struct ReadPause {
    name: String,
    reached: tokio::sync::oneshot::Sender<()>,
    resume: tokio::sync::oneshot::Receiver<()>,
}

pub(crate) struct Faulty {
    hub: Bus,
    pick: Box<Pick>,
    turn: bool,
    before_get: Mutex<Option<ReadPause>>,
}

impl Faulty {
    /// The relay of a turn, which gives only the documents that `public` takes.
    pub(crate) fn in_turn(hub: &Bus, public: fn(&str) -> bool) -> Bus {
        Arc::new(Self {
            hub: hub.clone(),
            pick: Box::new(move |_, name, _| match public(name) {
                true => Fault::No,
                false => Fault::Invalid,
            }),
            turn: true,
            before_get: Mutex::new(None),
        })
    }

    /// `pick` gets the operation, its document, subject or request ID, and the value
    /// being written when available.
    pub(crate) fn picked(
        hub: &Bus,
        pick: impl Fn(&str, &str, &Value) -> Fault + Send + Sync + 'static,
    ) -> Bus {
        Arc::new(Self {
            hub: hub.clone(),
            pick: Box::new(pick),
            turn: false,
            before_get: Mutex::new(None),
        })
    }

    /// MemoryHub gates a read after taking its snapshot. Pause before it instead.
    pub(crate) fn before_get(
        hub: &Bus,
        name: String,
    ) -> (
        Bus,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (reached, wait) = tokio::sync::oneshot::channel();
        let (open, resume) = tokio::sync::oneshot::channel();
        let relay = Self {
            hub: hub.clone(),
            pick: Box::new(|_, _, _| Fault::No),
            turn: false,
            before_get: Mutex::new(Some(ReadPause {
                name,
                reached,
                resume,
            })),
        };
        (Arc::new(relay), wait, open)
    }

    /// [`Self::picked`] on a hub that gives no held copy, so that builds are read by name.
    pub(crate) fn unheld(
        hub: &Bus,
        pick: impl Fn(&str, &str, &Value) -> Fault + Send + Sync + 'static,
    ) -> Bus {
        Self::picked(hub, move |call, name, value| match call {
            "hold" => Fault::Invalid,
            _ => pick(call, name, value),
        })
    }

    /// The first `times` calls `call` of `name` have `fault`.
    pub(crate) fn at(hub: &Bus, call: &str, name: &str, fault: Fault, times: usize) -> Bus {
        let at = (call.to_owned(), name.to_owned());
        let left = Mutex::new(times);
        Self::picked(hub, move |call, name, _| {
            let mut left = left.lock().unwrap();
            if (call, name) != (at.0.as_str(), at.1.as_str()) || *left == 0 {
                return Fault::No;
            }
            *left -= 1;
            fault
        })
    }

    async fn call<T: Send>(
        &self,
        call: &str,
        name: &str,
        value: &Value,
        done: impl Future<Output = Result<T>> + Send,
    ) -> Result<T> {
        Self::faulted((self.pick)(call, name, value), call, name, done).await
    }

    async fn faulted<T: Send>(
        fault: Fault,
        call: &str,
        name: &str,
        done: impl Future<Output = Result<T>> + Send,
    ) -> Result<T> {
        if matches!(fault, Fault::No | Fault::Short) {
            return done.await;
        }
        if matches!(fault, Fault::Lost) {
            done.await?;
        }
        if matches!(fault, Fault::Changing) {
            return Err(HubError::Changing {
                url: "faulty".into(),
                reason: format!("{call} {name}: the list changed while it was read"),
            });
        }
        if matches!(fault, Fault::Invalid) {
            return Err(HubError::Invalid(format!("{call} {name}")));
        }
        Err(away(call, name))
    }
}

fn away(call: &str, name: &str) -> HubError {
    HubError::Unreachable {
        url: "faulty".into(),
        reason: format!("{call} {name}"),
    }
}

#[async_trait]
impl Hub for Faulty {
    fn identity(&self) -> &str {
        match self.turn {
            true => hgl_ai_kit::hub::relay::IDENTITY,
            false => self.hub.identity(),
        }
    }
    fn host(&self) -> Option<&str> {
        self.hub.host()
    }
    fn clock(&self) -> Arc<dyn Clock> {
        self.hub.clock()
    }
    async fn publish(&self, event: Draft) -> Result<SendReceipt> {
        let kind = event.kind.clone();
        self.call("publish", &kind, &Value::Null, self.hub.publish(event))
            .await
    }
    async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
        self.hub.send_note(seat, note).await
    }
    async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt> {
        let name = format!("note.{}", seat.key().unwrap());
        self.call(
            "note",
            &name,
            &Value::Null,
            self.hub.send_note_to(seat, note),
        )
        .await
    }
    async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
        self.hub.request(request, until).await
    }
    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        self.hub.requests(unit).await
    }
    async fn addressed_requests(&self, unit: &str) -> Result<Deliveries> {
        self.hub.addressed_requests(unit).await
    }
    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.hub.pass(request, host).await
    }
    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        let done = self.hub.answer(request, body.clone());
        self.call("answer", &request.env.id, &body, done).await
    }
    async fn answer_if_empty(&self, request: &Message, body: Value) -> Result<()> {
        let done = self.hub.answer_if_empty(request, body.clone());
        self.call("answer", &request.env.id, &body, done).await
    }
    async fn replace_reply(
        &self,
        target: &hgl_ai_kit::hub::ReplyTarget,
        body: Value,
    ) -> Result<()> {
        let done = self.hub.replace_reply(target, body.clone());
        self.call("answer", target.id(), &body, done).await
    }
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        self.hub.consume(durable, filters).await
    }
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.call("fetch", id, &Value::Null, self.hub.fetch(id))
            .await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.hub.settled(identity, durable, place).await
    }
    async fn read_at(&self, place: &hgl_ai_kit::Place) -> Result<Option<Message>> {
        self.call("at", &place.stream, &Value::Null, self.hub.read_at(place))
            .await
    }
    async fn event_next(
        &self,
        filters: &[String],
        after: &hgl_ai_kit::Place,
        through: &hgl_ai_kit::Place,
    ) -> Result<hgl_ai_kit::EventStep> {
        let step = self.hub.event_next(filters, after, through);
        self.call("next", &after.stream, &json!(after.seq), step)
            .await
    }
    async fn stream_state(&self, of: &str) -> Result<hgl_ai_kit::StreamState> {
        self.call("stream", of, &Value::Null, self.hub.stream_state(of))
            .await
    }
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        let pause = self.before_get.lock().unwrap().take_if(|p| p.name == name);
        if let Some(pause) = pause {
            pause.reached.send(()).unwrap();
            pause.resume.await.unwrap();
        }
        self.call("get", name, &Value::Null, self.hub.doc_get(name))
            .await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.hub.doc_get_at(name, revision).await
    }
    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        let done = self.hub.doc_create(name, value.clone());
        self.call("create", name, &value, done).await
    }
    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        let done = self.hub.doc_update(name, value.clone(), revision);
        self.call("put", name, &value, done).await
    }
    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        let done = self.hub.doc_delete(name, revision);
        self.call("delete", name, &Value::Null, done).await
    }
    /// `Lost`: the watch opens, and then fails.
    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        match (self.pick)("watch", name, &Value::Null) {
            Fault::No => self.hub.doc_watch(name).await,
            Fault::Lost => {
                let lost = std::future::ready(Err(away("watch", name)));
                Ok(futures::stream::once(lost).boxed())
            }
            _ => Err(away("watch", name)),
        }
    }
    async fn doc_watch_all(&self, prefix: &str) -> Result<Revisions> {
        match (self.pick)("watch_all", prefix, &Value::Null) {
            Fault::No => self.hub.doc_watch_all(prefix).await,
            Fault::Short => Ok(futures::stream::empty().boxed()),
            Fault::Lost => Ok(futures::stream::once(std::future::ready(Err(away(
                "watch_all",
                prefix,
            ))))
            .boxed()),
            _ => Err(away("watch_all", prefix)),
        }
    }
    /// The relay of a turn has none.
    async fn doc_hold(&self, prefix: &str) -> Result<hgl_ai_kit::Held> {
        if self.turn {
            return Err(HubError::Invalid(format!("hold {prefix}")));
        }
        self.call("hold", prefix, &Value::Null, self.hub.doc_hold(prefix))
            .await
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        let fault = (self.pick)("keys", prefix, &Value::Null);
        let listed = Self::faulted(fault, "keys", prefix, self.hub.doc_keys(prefix));
        let mut names = listed.await?;
        if matches!(fault, Fault::Short) {
            names.truncate(1);
        }
        Ok(names)
    }
}
