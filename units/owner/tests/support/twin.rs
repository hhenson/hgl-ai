//! The hub as each of two instances of the unit has it: what they write goes through [`Steps`],
//! where a test sees it and holds one of them, and a test says which of them is given anything.

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt as _;
use hgl_ai_kit::{Deliveries, Hub, Place, hub::memory::MemoryClient};
use hgl_ai_owner::over::Layer;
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
    /// The place of each message that one was given, and which.
    given: Vec<(Place, usize)>,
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

    /// Which of the two was given the message at `place` last.
    pub(super) fn given(&self, place: &Place) -> usize {
        let state = self.0.borrow();
        let mut given = state.given.iter();
        given.rfind(|(at, _)| at == place).unwrap().1
    }

    /// A step begins, once a test that holds it lets it go: its number.
    async fn begin(&self, by: usize, name: String, value: Value) -> usize {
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
        n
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

#[async_trait]
impl Layer for Twin {
    fn hub(&self) -> &dyn Hub {
        &self.hub
    }

    async fn before(&self, what: &str, name: &str, value: &Value) -> usize {
        let name = format!("{what} {name}");
        self.steps.begin(self.by, name, value.clone()).await
    }

    fn after(&self, write: usize, _name: &str, done: bool) {
        let over = |state: &mut State| state.steps[write].done = Some(done);
        self.steps.0.send_modify(over);
    }

    fn given(&self, all: Deliveries) -> Deliveries {
        let from = (all, self.hears.subscribe());
        let (steps, by) = (self.steps.clone(), self.by);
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
        .inspect(move |next| {
            if let Ok(d) = next
                && let Ok(m) = &d.message
            {
                let place = m.place.clone();
                steps.0.send_modify(|state| state.given.push((place, by)));
            }
        })
        .boxed()
    }
}
