//! The hub as each of two instances of the unit has it: what they write goes through [`Steps`],
//! where a test sees it and holds one of them, and a test says which of them is given anything.

use std::{future::Future, sync::Arc};

use async_trait::async_trait;
use futures::StreamExt as _;
use hgl_ai_kit::{
    Answer, Clock, Deliveries, Doc, Draft, EventStep, Held, Hub, HubError, Message, Place,
    Revision, Revisions, Seat, SendReceipt, Time,
    hub::{Result, memory::MemoryClient},
};
use serde_json::Value;
use tokio::sync::{Notify, watch};

/// One write of an instance, of any kind.
#[derive(Clone, Debug)]
pub(super) struct Step {
    /// The instance: 0 or 1.
    pub(super) by: usize,
    /// What it does, and to what: `put doc.owner.acts`.
    pub(super) name: String,
    pub(super) value: Value,
    /// Once it is over: whether the hub took it.
    pub(super) done: Option<bool>,
}

type At = Box<dyn FnMut(&Step) -> bool + Send + Sync>;

struct Hold {
    at: At,
    /// The step that is held.
    step: Option<usize>,
    open: Arc<Notify>,
}

#[derive(Default)]
struct State {
    steps: Vec<Step>,
    holds: Vec<Hold>,
}

/// The writes of both, in the order in which they were begun.
#[derive(Clone, Default)]
pub(super) struct Steps(Arc<watch::Sender<State>>);

/// The first step that a test chose is held here before the hub has it.
pub(super) struct Stopped {
    steps: Steps,
    n: usize,
}

impl Steps {
    pub(super) fn all(&self) -> Vec<Step> {
        self.0.borrow().steps.clone()
    }

    pub(super) async fn until(&self, ready: impl Fn(&[Step]) -> bool) {
        let mut state = self.0.subscribe();
        drop(state.wait_for(|state| ready(&state.steps)).await);
    }

    /// Hold the next step of which `at` says so.
    pub(super) fn hold(&self, at: impl FnMut(&Step) -> bool + Send + Sync + 'static) -> Stopped {
        let mut n = 0;
        self.0.send_modify(|state| {
            n = state.holds.len();
            state.holds.push(Hold {
                at: Box::new(at),
                step: None,
                open: Arc::default(),
            });
        });
        let steps = self.clone();
        Stopped { steps, n }
    }

    async fn step<T>(
        &self,
        by: usize,
        name: String,
        value: Value,
        write: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let mut n = 0;
        let mut held = None;
        self.0.send_modify(|state| {
            n = state.steps.len();
            let step = Step {
                by,
                name,
                value,
                done: None,
            };
            for hold in state.holds.iter_mut().filter(|hold| hold.step.is_none()) {
                if (hold.at)(&step) {
                    hold.step = Some(n);
                    held = Some(hold.open.clone());
                }
            }
            state.steps.push(step);
        });
        if let Some(open) = held {
            open.notified().await;
        }
        let done = write.await;
        self.0
            .send_modify(|state| state.steps[n].done = Some(done.is_ok()));
        done
    }
}

impl Stopped {
    /// The instance that is held here, once one is.
    pub(super) async fn reached(&self) -> usize {
        let mut state = self.steps.0.subscribe();
        let state = state.wait_for(|s| s.holds[self.n].step.is_some()).await;
        let state = state.unwrap();
        state.steps[state.holds[self.n].step.unwrap()].by
    }

    pub(super) fn open(&self) {
        self.steps.0.borrow().holds[self.n].open.notify_one();
    }

    /// Whether the hub took the step, once it is over.
    pub(super) async fn over(&self) -> bool {
        let done = |s: &State| s.steps[s.holds[self.n].step?].done;
        let mut state = self.steps.0.subscribe();
        done(&state.wait_for(|s| done(s).is_some()).await.unwrap()).unwrap()
    }
}

/// The hub for the instance `by`.
pub(super) struct Twin {
    pub(super) hub: MemoryClient,
    pub(super) steps: Steps,
    pub(super) by: usize,
    /// Whether it is given what comes. What is held back goes to the other.
    pub(super) hears: Arc<watch::Sender<bool>>,
}

impl Twin {
    fn given(&self, all: Deliveries) -> Deliveries {
        let from = (all, self.hears.subscribe());
        futures::stream::unfold(from, |(mut all, mut hears)| async move {
            loop {
                hears.wait_for(|hears| *hears).await.ok()?;
                let next = tokio::select! {
                    biased;
                    _ = hears.wait_for(|hears| !*hears) => None,
                    next = all.next() => Some(next),
                };
                if let Some(next) = next {
                    return next.map(|next| (next, (all, hears)));
                }
            }
        })
        .boxed()
    }

    async fn writes<T>(
        &self,
        what: &str,
        name: &str,
        value: &Value,
        write: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let name = format!("{what} {name}");
        self.steps.step(self.by, name, value.clone(), write).await
    }
}

#[async_trait]
impl Hub for Twin {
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
        let (kind, body) = (event.kind.clone(), event.body.clone());
        self.writes("publish", &kind, &body, self.hub.publish(event))
            .await
    }

    async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
        let (kind, body) = (note.kind.clone(), note.body.clone());
        self.writes("note", &kind, &body, self.hub.send_note(seat, note))
            .await
    }

    async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt> {
        let (kind, body) = (note.kind.clone(), note.body.clone());
        self.writes("note", &kind, &body, self.hub.send_note_to(seat, note))
            .await
    }

    async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
        let (kind, body) = (request.kind.clone(), request.body.clone());
        self.writes("ask", &kind, &body, self.hub.request(request, until))
            .await
    }

    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        Ok(self.given(self.hub.requests(unit).await?))
    }

    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.hub.pass(request, host).await
    }

    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        let write = self.hub.answer(request, body.clone());
        self.writes("reply", &request.env.id, &body, write).await
    }

    async fn answer_if_empty(&self, request: &Message, body: Value) -> Result<()> {
        let write = self.hub.answer_if_empty(request, body.clone());
        self.writes("reply", &request.env.id, &body, write).await
    }

    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        Ok(self.given(self.hub.consume(durable, filters).await?))
    }

    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.hub.fetch(id).await
    }

    async fn events_tail(&self) -> Result<Place> {
        self.hub.events_tail().await
    }

    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> Result<EventStep> {
        self.hub.event_next(filters, after, through).await
    }

    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.hub.settled(identity, durable, place).await
    }

    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.hub.doc_get(name).await
    }

    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.hub.doc_get_at(name, revision).await
    }

    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        let write = self.hub.doc_create(name, value.clone());
        self.writes("create", name, &value, write).await
    }

    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        let write = self.hub.doc_update(name, value.clone(), revision);
        self.writes("put", name, &value, write).await
    }

    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        let write = self.hub.doc_delete(name, revision);
        self.writes("delete", name, &Value::Null, write).await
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

    // The kit asks these of a unit on more than one host, or of one that serves notes.
    async fn addressed_requests(&self, unit: &str) -> Result<Deliveries> {
        Err(HubError::Invalid(format!("{unit} is on one host")))
    }
}
