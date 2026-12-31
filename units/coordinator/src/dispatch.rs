//! Dispatch, from routing/cap.rs. A revision of one private document fences
//! admission across tasks. Write the reservation before asking, then keep
//! the same step and note ids through redelivery. Each attempt asks anew.
use crate::{
    Binding, Complexity, For, Pool, Refusal, Request, Requirement, Rules, Snapshot, Stand, Task,
    Work, Worker,
    again::{self, BIND},
    allowance::{self, Short},
    events::{Bind, Fact, Step, fact},
    evt::{At, Origin, ranks},
    wake::On,
};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use futures::{StreamExt, TryStreamExt, future::BoxFuture};
use hgl_ai_kit::{
    Answer, Check, Ctx, Doc, Handled, Hub, HubError, Message, Place, Reply, Revision, Running,
    Seat, Service, State, Time, Unit,
    hub::{EVENTS, is_repo},
    settings::HubSettings,
    way::{Override, WayOutcome},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    pin::Pin,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

mod closing;
pub mod expected;
mod follow;
pub use follow::{Follow, watch_follow};
mod held;
mod helper;
mod join;
mod landing;
mod reading;
mod refill;
mod room;
mod routing;
mod seat_failures;
mod seats;
mod status;
mod step;
mod triage;
use closing::Lands;
pub(crate) use held::Questions;
pub use reading::Kept;
pub(crate) use reading::{Reading, Text};
pub use refill::Refiller;
pub(crate) use routing::control;
pub use triage::watch_retries;

pub(crate) const KEY: &str = "doc.coordinator.pool";
pub(crate) const RULES: &str = "doc.rules.rules";

/// The future of this step on the heap. A debug build makes a future on the stack
/// before it moves it there. In a call of its own that room is free again before the
/// future runs, which it is not where an async function calls `Box::pin` itself.
fn boxed<F: Future>(step: impl FnOnce() -> F) -> Pin<Box<F>> {
    Box::pin(step())
}

fn token(part: &str) -> Result<String> {
    hgl_ai_kit::key_token(part).map_err(anyhow::Error::msg)
}

async fn save(hub: &dyn Hub, key: &str, old: Option<&Doc>, value: Value) -> Result<()> {
    match old {
        Some(d) if d.value == value => (),
        Some(d) => {
            hub.doc_update(key, value, d.revision).await?;
        }
        None => {
            hub.doc_create(key, value).await?;
        }
    }
    Ok(())
}

/// Publish saved transitions under their original IDs, then commit the cleared outbox.
async fn publish_pending(
    hub: &dyn Hub,
    key: &str,
    revision: Option<Revision>,
    pending: impl IntoIterator<Item = hgl_ai_kit::Draft>,
    cleared: Value,
) -> Result<Revision> {
    for draft in pending {
        if routing::published(hub, &draft, None).await?.is_none() {
            hub.publish(draft).await?;
        }
    }
    crate::evidence::save(hub, key, revision, cleared).await
}

/// What others say of a task. The rules, the readings of accounts and the
/// coordinator's own decisions are of none.
const TASK_EVENTS: [&str; 17] = [
    "evt.forge.issue",
    "evt.roles.ready",
    "evt.roles.receipt",
    "evt.roles.signoff",
    "evt.bridge.seat",
    "evt.lander.status",
    "evt.lander.refused",
    "evt.lander.override",
    "evt.builder.not_run",
    "evt.tester.not_run",
    "evt.tester.verdict",
    "evt.forge.pr",
    "evt.forge.refused",
    "evt.bridge.turn",
    "evt.roles.blocked",
    "evt.roles.done",
    "evt.lander.landed",
];

const DECISION_USED: &str = "review decision id already used";

/// An event with its task, as far as one is proved.
struct Found {
    fact: Fact,
    task: Option<Task>,
    /// What the PR brings, if the event is of one.
    staged: Option<crate::pull::Staged>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub hub: HubSettings,
    pub landing: std::path::PathBuf,
    pub bind_seconds: u32,
    /// Read by [`crate::Live`], which judges each value alone.
    pub tuning: Option<toml::Value>,
    #[serde(default)]
    pub follow: BTreeMap<String, Follow>,
}

#[async_trait]
pub trait Notes: Send + Sync {
    /// Draft `note.escalate.v1` for an `escalate` decision. Overridden only in
    /// tests that replay pending orders from before it was sent.
    fn escalation(&self, body: Value) -> Option<hgl_ai_kit::Draft> {
        Some(hgl_ai_kit::Draft::new("note.escalate", body))
    }

    async fn send(
        &self,
        hub: &dyn Hub,
        seat: &hgl_ai_kit::Seat,
        note: hgl_ai_kit::Draft,
    ) -> Result<u64>;
}
pub struct Inbox;
#[async_trait]
impl Notes for Inbox {
    async fn send(
        &self,
        hub: &dyn Hub,
        seat: &hgl_ai_kit::Seat,
        note: hgl_ai_kit::Draft,
    ) -> Result<u64> {
        Ok(hub.send_note_to(seat, note).await?.place.seq)
    }
}

pub struct Dispatch {
    pub notes: std::sync::Arc<dyn Notes>,
    /// As read at the start. What `tuning` has read since goes before it.
    pub landing: crate::LandingSettings,
    pub bind_seconds: u32,
    pub tuning: crate::Live,
    /// What the next message goes on with: the tasks' rows and the documents of the
    /// other units.
    pub kept: Kept,
}

/// The dispatch of one message, with what that message has read.
struct Handling<'a> {
    dispatch: &'a Dispatch,
    // One reading for the whole message. It hides the field of `dispatch`.
    landing: crate::LandingSettings,
    reading: Reading,
    // The message itself, once it is known which copy counts.
    given: Mutex<Option<Message>>,
    // Whether it came as far as a task's row.
    folded: AtomicBool,
    // The EVT that was there as it came. Another can be made while it is handled.
    evt: Option<Origin>,
}

impl<'a> Handling<'a> {
    fn new(dispatch: &'a Dispatch) -> Self {
        Self {
            dispatch,
            landing: dispatch.landing_now(),
            reading: Reading::new(&dispatch.kept, dispatch.tuning.get()),
            given: Mutex::new(None),
            folded: AtomicBool::new(false),
            evt: None,
        }
    }

    /// The place of what a step is made for, with its EVT. An `unskip` gives a
    /// message of an EVT that has gone. Anything else is of today's. On the heap,
    /// as `boxed_routed` in `routing.rs`, and so are the row's reads below.
    fn place_of<'b>(&'b self, hub: &'b dyn Hub, seq: u64) -> BoxFuture<'b, Result<At>> {
        Box::pin(async move {
            let given = self.given.lock().unwrap().clone();
            let given = given.filter(|m| m.place == Place::new(EVENTS, seq));
            let origin = match given {
                Some(m) => Origin::read(hub, &m).await?,
                None => Origin::today(hub).await?,
            };
            Ok(At {
                seq,
                origin: Some(origin),
            })
        })
    }
}

impl std::ops::Deref for Handling<'_> {
    type Target = Dispatch;

    fn deref(&self) -> &Dispatch {
        self.dispatch
    }
}

#[derive(Serialize, Deserialize)]
struct Journal {
    // Until the bridge document is visible, keep the binding that was asked.
    reservations: Vec<(Worker, Binding)>,
    // A later ask reuses a visible binding. Only the ask's own transition
    // can turn this reservation into an open ask or release it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reserved_asks: Vec<ReservedAsk>,
    // On the heap: a debug build copies it in the frame of each step that takes it.
    row: Box<Row>,
    /// What the message that loaded it has read.
    #[serde(skip)]
    reading: Reading,
    /// When it was loaded, and when the reading began that its places are of.
    #[serde(skip)]
    loaded: u64,
    #[serde(skip)]
    judged: Option<u64>,
    /// The same of the reading that says whether a question holds the task.
    #[serde(skip)]
    held_by: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct ReservedAsk {
    worker: Worker,
    binding: Binding,
    ask: String,
}

#[derive(Serialize, Deserialize)]
struct Row {
    task: Task,
    work: Work,
    #[serde(default)]
    review: crate::review::History,
    #[serde(default)]
    proofs: crate::proof::Proofs,
    #[serde(default)]
    // On the heap, as the row itself: its orders are large.
    routing: Box<routing::Routing>,
    #[serde(default)]
    refusals: crate::refusal::Refusals,
    #[serde(default)]
    closing: closing::Closing,
    // A redelivered ask must stay ended when this task returns from the archive.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    ended_asks: BTreeMap<String, BTreeSet<String>>,
    label_id: Option<String>,
    // The EVT that the label's place in `work` is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    labels_in: Option<Origin>,
    pending: Option<Step>,
    // A replacement publishes under its new admission trigger. Remember
    // the scoped deliveries it consumed, which have no decision of their own.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    replaced_offers: BTreeSet<u64>,
    // The same with the EVT of each. The places above are of an earlier version.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    replaced: Vec<At>,
    deferred: Option<Waiting>,
    // Refused for want of room, held by `start_labels`, or of a repository
    // that is only followed. None has an event of its own that offers the task
    // again.
    #[serde(default)]
    wants_room: bool,
    // Due a worker once state has folded the task's document through this
    // EVT place. The wake then tries it again (wake.rs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    awaits: Option<u64>,
    // The refused step whose completion owes this wait another wake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    renewal: Option<String>,
    // What usage held back when the task was last refused. Its reset then
    // tries the task again (allowance.rs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    short: Option<Short>,
    // What the last refusal on record says that the task waits for (#3886).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parked: Option<For>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    repo_full: bool,
    // Rules delivery and the independent wake can both see one resume.
    // Save the revision and time with the reservation, before the bind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resume: Option<expected::Offer>,
    // The last note that this unit sent to the implementor. Older rows go by
    // the decision that bound it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_note: Option<String>,
    // The operator's last step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stepped: Option<step::Stepped>,
    // More than one request may still be waiting for its kit record.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    refused_binds: BTreeMap<String, String>,
    // Automatic offers refused by the bridge, scoped to the rules and login
    // state under which the reservation was selected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    refused_offers: Vec<RefusedOffer>,
    // A rules rejection received while an earlier attempt still needs fencing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rejected_bind: Option<(String, String)>,
    // The last open bind that a step's `--over` made void (#4435).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    voided: Option<Box<step::Voided>>,
    // The workers that stand still, and the turns that the controller gave.
    #[serde(default)]
    one_more: Box<routing::OneMore>,
    // Readies that the forge refused, until each is handed back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unserved: Vec<routing::HandBack>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused_ready: Option<routing::RefusedReady>,
    // The bridge's last refusal of a bind that no event of the task asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unassigned: Option<Unassigned>,
    // Workers that stand still, until the controller is told of each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reports: Vec<routing::Report>,
    // Workers' builds and test runs that were not run, by the first ask.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reruns: Vec<routing::Rerun>,
    // The implementor's turn ran out of allowance or failed, until its request
    // is out again or another turn starts (#4135, #3645).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spent: Option<Box<routing::Spent>>,
    // Events that are judged by their worker's document, in order, while it
    // cannot be read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unjudged: Vec<String>,
    // Failed turns in a row, by the worker's role.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    failures: BTreeMap<String, routing::Failures>,
    // The implementor's last refused commit (#4243).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused_commit: Option<routing::RefusedCommit>,
    // The implementor's Readies that the builder refused in a row (#4507).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused_builds: Option<routing::RefusedBuilds>,
    // The last of them, until its note to the implementor is out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unbuilt: Option<Box<routing::Unbuilt>>,
    // The settings only follow its repository, so what is due is held back.
    // Once they serve it, the next route takes it up (#3110).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    followed: bool,
    // The open questions to the owner that the last decision on them names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    questions: Vec<crate::question::Question>,
    // The first answer to each request for the review of a landed change, by the
    // request's ID (#4638). It outlives the lifetime that it was given in.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    landed_answers: BTreeMap<String, routing::Said>,
    // Whether a question is open now, so that nothing new goes out. Set for each route,
    // and never saved.
    #[serde(skip)]
    held: bool,
    // Whether the figures in force let the forge's word on a conflict send work
    // back by itself. Set for each route, and never saved.
    #[serde(skip)]
    forge_conflicts: bool,
    // When the record that this row was read from was saved. It tells of a place
    // with no EVT whether it can be of today's.
    #[serde(skip)]
    saved: Option<Time>,
}

/// Saved with the end of its step, before its park goes out.
#[derive(Serialize, Deserialize)]
struct Unassigned {
    /// The event whose delivery asked for the bind.
    at: u64,
    /// The EVT that this place is of. Only an offer's is kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at_in: Option<Origin>,
    why: String,
    /// The bind was for an offer of room. It is not made again for the same
    /// event: only a later one tries the task again.
    offered: bool,
    /// The automatic offer that passed admission. A retry can have a
    /// different delivery place. Operator steps and repeats have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    admission: Option<u64>,
    /// The park is on record.
    told: bool,
    /// No bind: a reviewer was to be asked again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    review: bool,
    /// No bind: the controller's one more turn did not go out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    turn: bool,
}

impl Step {
    fn admission(&self) -> Option<u64> {
        (self.asked.is_none() && !self.in_place()).then_some(self.trigger)
    }
}

#[derive(Serialize, Deserialize)]
struct RefusedOffer {
    binding: Binding,
    revision: crate::events::OfferRevision,
}

#[derive(Serialize, Deserialize)]
struct Waiting {
    worker: Worker,
    turn: Option<String>,
    after: u64,
    /// The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after_in: Option<Origin>,
}

impl Waiting {
    /// Find the EVT of its place if an earlier version saved it without.
    async fn date(&mut self, hub: &dyn Hub, saved: Option<Time>) -> Result<()> {
        if self.after_in.is_none() {
            self.after_in = Origin::left(hub, self.after, saved).await?;
        }
        Ok(())
    }

    fn completed(&self, m: &Message, at: At) -> bool {
        at.newer(&At::of(self.after, self.after_in))
            && matches!(m.body["phase"].as_str(), Some("ended" | "failed"))
            && self.turn.as_ref().is_none_or(|id| m.body["id"] == *id)
            && m.body["seat"]["kind"] == "worker"
            && serde_json::from_value::<Worker>(m.body["seat"].clone())
                .is_ok_and(|w| w == self.worker)
    }
}

#[derive(Deserialize)]
struct Archive {
    revision: Revision,
    row: Box<Row>,
}

impl Row {
    fn new(task: &Task) -> Self {
        Self {
            task: task.clone(),
            work: Work::default(),
            review: Default::default(),
            proofs: Default::default(),
            routing: Default::default(),
            refusals: Default::default(),
            closing: Default::default(),
            ended_asks: BTreeMap::new(),
            label_id: None,
            labels_in: None,
            pending: None,
            replaced_offers: BTreeSet::new(),
            replaced: Vec::new(),
            deferred: None,
            wants_room: false,
            awaits: None,
            renewal: None,
            short: None,
            parked: None,
            repo_full: false,
            resume: None,
            last_note: None,
            stepped: None,
            refused_binds: BTreeMap::new(),
            refused_offers: Vec::new(),
            rejected_bind: None,
            voided: None,
            one_more: Default::default(),
            unserved: Vec::new(),
            refused_ready: None,
            unassigned: None,
            reports: Vec::new(),
            reruns: Vec::new(),
            spent: None,
            unjudged: Vec::new(),
            failures: BTreeMap::new(),
            refused_commit: None,
            refused_builds: None,
            unbuilt: None,
            followed: false,
            questions: Vec::new(),
            landed_answers: BTreeMap::new(),
            held: false,
            forge_conflicts: false,
            saved: None,
        }
    }

    /// Find the EVT of each place that an earlier version saved without it,
    /// where a step compares it with one that came later.
    fn date<'b>(&'b mut self, hub: &'b dyn Hub) -> BoxFuture<'b, Result<()>> {
        Box::pin(async move {
            let saved = self.saved;
            self.review.date(hub, &self.task).await?;
            self.labels_in = self.label_place(hub).await?.origin;
            for back in &mut self.unserved {
                back.date(hub, &self.review, saved).await?;
            }
            let own = self.routing.own_ask(hub, &self.review).await?;
            let born = |pr: Option<u64>| self.review.born(pr?);
            self.refusals.date(hub, own, born).await?;
            self.proofs
                .date(hub, &self.task, &self.review, saved)
                .await?;
            let (said, history, proofs) = (&self.refusals, &self.review, &self.proofs);
            self.closing
                .date(hub, &self.task, &self.review.issue_state)
                .await?;
            if let Some(refused) = &mut self.refused_ready {
                refused.date(hub, &self.review).await?;
            }
            if let Some(unbuilt) = &mut self.unbuilt {
                unbuilt.date(hub).await?;
            }
            for rerun in &mut self.reruns {
                rerun.date(hub).await?;
            }
            if let Some(refused) = &mut self.refused_builds {
                let known = (&self.reruns[..], self.unbuilt.as_deref());
                refused.date(hub, known, saved).await?;
            }
            for report in &mut self.reports {
                report.date(hub, saved).await?;
            }
            // A legacy sequence can predate this EVT even when its creation
            // time is lost. GONE adds no mark to a saved request's IDs.
            let mut retries = Vec::new();
            for last in self.failures.values_mut() {
                retries.push((last.at, &mut last.at_in));
            }
            if let Some(last) = &mut self.refused_commit {
                retries.push((last.at, &mut last.at_in));
            }
            if let Some(spent) = &mut self.spent {
                retries.push((spent.request.at, &mut spent.request.at_in));
                retries.push((spent.tried, &mut spent.tried_in));
            }
            for (seq, origin) in retries {
                if seq != 0 && origin.is_none() {
                    *origin = Origin::left(hub, seq, saved).await?;
                }
            }
            self.one_more.date(hub, saved).await?;
            let mut changes = None;
            for offer in &mut self.refused_offers {
                offer
                    .revision
                    .date(hub, saved, Some(&offer.binding), &mut changes)
                    .await?;
            }
            if let Some(step) = &mut self.pending {
                step.date(hub, saved, &mut changes).await?;
            }
            if let Some(wait) = &mut self.deferred {
                wait.date(hub, saved).await?;
            }
            for seq in std::mem::take(&mut self.replaced_offers) {
                self.replaced.push(At::of(seq, None));
            }
            for at in self.replaced.iter_mut().filter(|at| at.origin.is_none()) {
                at.origin = Origin::left(hub, at.seq, saved).await?;
            }
            let refused = self.unassigned.as_mut();
            if let Some(u) = refused.filter(|u| u.offered && u.at_in.is_none()) {
                u.at_in = Origin::left(hub, u.at, saved).await?;
            }
            self.routing.date_wait(hub, saved).await?;
            let routing = &mut self.routing;
            routing.date(hub, &self.task, said, history, proofs).await?;
            // An earlier version kept no list of them, but the origins of much else.
            if self.proofs.none_noted() {
                for evt in Origin::all_in(&serde_json::to_value(&*self)?) {
                    self.proofs.note(Some(evt));
                }
            }
            Ok(())
        })
    }

    /// The place of the label in force.
    fn labelled(&self) -> At {
        At {
            seq: self.work.labels_at,
            origin: self.labels_in,
        }
    }

    /// The label at this place is in force now.
    fn label(&mut self, at: At, id: String) {
        (self.work.labels_at, self.labels_in) = (at.seq, at.origin);
        self.label_id = Some(id);
    }

    /// The same, with the EVT also where an earlier version saved it without.
    async fn label_place(&self, hub: &dyn Hub) -> Result<At> {
        let mut at = self.labelled();
        if at.seq > 0
            && at.origin.is_none()
            && let Some(id) = &self.label_id
        {
            let task = &self.task;
            let same = |m: &Message| matches!(fact(m), Ok(Fact::Labelled(t, _)) if t == *task);
            at.origin = Some(Origin::of_event(hub, at.seq, id, same).await?);
        }
        Ok(at)
    }

    /// State reads the same events and can be behind. That ends by itself, so
    /// it holds up no other task (#3559). An offer of room tries it too.
    fn await_state(&mut self, through: u64) {
        self.awaits = Some(through);
        self.wants_room = true;
    }

    /// The open bind of the implementor. An operator's step has a list of its
    /// own.
    fn open_step(&self) -> Option<&Step> {
        let step = self.pending.as_ref().filter(|_| !self.work.ended);
        step.filter(|p| p.asked.is_none() && p.choice.is_ok())
    }

    /// Whether a bind of the task has no known outcome: the implementor's, one
    /// of a review or a send-back, or one that its next lifetime waits for.
    fn binds(&self) -> bool {
        self.open_step().is_some()
            || (!self.work.ended && self.routing.asked(&self.task).next().is_some())
            || self.reopens_after_bind()
    }

    /// Whether one of them is for this seat.
    fn binds_seat(&self, seat: &hgl_ai_kit::Seat) -> bool {
        let mut asked = self.routing.asked(&self.task);
        !self.work.ended
            && (self.open_step().is_some_and(|p| p.worker.seat() == *seat)
                || asked.any(|(b, _)| b.worker.seat() == *seat))
    }

    /// The allowances whose reset tries this task again.
    fn waits_for_usage(&self) -> Option<&Short> {
        let waits = self.wants_room && !self.work.ended;
        let own = self.short.as_ref().filter(|_| waits);
        own.or_else(|| self.stopped_for_usage())
    }

    /// The same for a turn that ran out. It waits for no place.
    fn stopped_for_usage(&self) -> Option<&Short> {
        let author = self.spent.as_ref().and_then(|s| s.short.as_ref());
        author
            .or_else(|| self.routing.short())
            .filter(|_| !self.work.ended)
    }

    /// Whether a request that a spent or failed turn left is still due.
    fn stopped(&self) -> bool {
        let binds = self.pending.as_ref().is_some_and(|p| p.resent.is_some());
        !self.work.ended && (binds || self.spent.is_some() || self.routing.quota.is_some())
    }

    /// Whether work of the task has begun, by a note or by a change.
    fn begun(&self) -> bool {
        self.last_note.is_some() || self.review.step.is_some() || !self.work.writers.is_empty()
    }

    /// The questions to the owner that hold this task now (question.rs).
    async fn asks_owner(
        &self,
        hub: &dyn Hub,
        reading: &Reading,
    ) -> Result<Vec<crate::question::Question>> {
        if self.work.ended {
            return Ok(Vec::new());
        }
        let open = reading.questions(hub).await?;
        self.asks_of(hub, reading, &open).await
    }

    /// Those of these open questions that hold this task.
    async fn asks_of(
        &self,
        hub: &dyn Hub,
        reading: &Reading,
        open: &Questions,
    ) -> Result<Vec<crate::question::Question>> {
        if self.work.ended {
            return Ok(Vec::new());
        }
        let pulls: Vec<_> = self.review.numbers().collect();
        crate::question::of(hub, reading, open, &self.task, &pulls).await
    }

    /// The control seat that works the task itself: its topic wrote the change,
    /// and no implementor is bound or about to be. It stays that seat's while its
    /// pull request is closed and the issue is not.
    fn control(&self, s: &Snapshot) -> Option<String> {
        if s.bindings(&self.task.worker("impl")).next().is_some() {
            return None;
        }
        // A push alone, with no pull request yet, does not claim the task.
        self.review.numbers().next()?;
        let now = self.review.visit();
        let head = now.as_ref().map(|v| v.head.as_str());
        self.review.writers.control(head)
    }

    /// Whether an earlier lifetime of the task ended before this one.
    fn reopened(&self) -> bool {
        self.life().is_some()
    }

    /// The EVT place of the opening that began this lifetime. None in the first.
    fn life(&self) -> Option<u64> {
        Some(self.closing.started).filter(|at| *at > 0)
    }

    fn eligible(&self, rules: &Rules, followed: bool) -> bool {
        self.wants_room && !followed && rules.starts(&self.task.repo, self.review.labels())
    }

    fn key(task: &Task) -> String {
        format!("doc.coordinator.task.{}", task.key())
    }

    fn read<'b>(hub: &'b dyn Hub, task: &'b Task) -> BoxFuture<'b, Result<Box<Self>>> {
        Box::pin(async move {
            let key = Self::key(task);
            let found = crate::evidence::recover_dated::<Archive>(hub, &key).await?;
            Ok(match found {
                Some((archive, _, saved)) => archive.row.saved(saved),
                None => Box::new(Self::new(task)),
            })
        })
    }

    /// It was read from a record that was saved then.
    fn saved(mut self: Box<Self>, at: Time) -> Box<Self> {
        self.saved = Some(at);
        self
    }

    /// The task's row outside the pool. This only reads: the parts that a cut
    /// left are collected where the row is loaded for a change.
    fn look<'b>(hub: &'b dyn Hub, task: &'b Task) -> BoxFuture<'b, Result<Box<Self>>> {
        Box::pin(async move {
            let saved = beside::<Archive>(hub, &Self::key(task)).await?;
            Ok(saved.map_or_else(|| Box::new(Self::new(task)), |saved| saved.row))
        })
    }

    /// The task's newest saved row, which the pool can still hold. This only
    /// reads too.
    fn newest<'b>(hub: &'b dyn Hub, task: &'b Task) -> BoxFuture<'b, Result<Box<Self>>> {
        Box::pin(async move {
            match beside::<Journal>(hub, KEY).await? {
                Some(journal) if journal.row.task == *task => Ok(journal.row),
                _ => Self::look(hub, task).await,
            }
        })
    }

    // The shared CAS commits just one task's change with the reservations.
    // Before another task replaces it, copy that row out by pool revision.
    // A crash during the copy leaves the authoritative row in the pool.
    async fn archive(&self, hub: &dyn Hub, revision: Revision) -> Result<()> {
        let key = Self::key(&self.task);
        let expected =
            if let Some((saved, rev)) = crate::evidence::recover::<Archive>(hub, &key).await? {
                ensure!(saved.revision <= revision, "pool moved during admission");
                if saved.revision == revision {
                    return Ok(());
                }
                Some(rev)
            } else {
                None
            };
        let value = serde_json::json!({"revision":revision, "row":self});
        crate::evidence::save(hub, &key, expected, value).await?;
        Ok(())
    }
}

impl Journal {
    // Only a fold passes its trigger, since only a fold always saves.
    fn load<'b>(
        hub: &'b dyn Hub,
        reading: &'b Reading,
        task: &'b Task,
        trigger: Option<u64>,
        history_reads: usize,
    ) -> BoxFuture<'b, Result<(Self, Option<Revision>)>> {
        Box::pin(async move {
            let loaded;
            let found = crate::evidence::recover_dated::<Self>(hub, KEY).await?;
            let (mut journal, revision) = match found {
                Some((mut journal, revision, at)) => {
                    journal.row = journal.row.saved(at);
                    loaded = reading.loaded(hub, Some((revision, &*journal.row))).await?;
                    if journal.row.task != *task {
                        // Its copy is saved now, which tells less than the pool's time.
                        journal.row.date(hub).await?;
                        journal.row.archive(hub, revision).await?;
                        journal.row = Row::read(hub, task).await?;
                    }
                    (journal, Some(revision))
                }
                None => {
                    loaded = reading.loaded(hub, None).await?;
                    let row = Row::read(hub, task).await?;
                    (
                        Self {
                            reservations: Vec::new(),
                            reserved_asks: Vec::new(),
                            row,
                            reading: Reading::default(),
                            loaded: 0,
                            judged: None,
                            held_by: None,
                        },
                        None,
                    )
                }
            };
            journal.reading = reading.clone();
            journal.loaded = loaded;
            journal.row.date(hub).await?;
            // A stop after saving a refusal leaves its timer or the next request
            // to publish the wake before anything can replace the wait.
            journal.row.renew_wait(hub).await?;
            journal
                .row
                .review
                .writers
                .recover(hub, task, trigger, history_reads)
                .await?;
            Ok((journal, revision))
        })
    }

    /// On the heap by itself, as [`boxed`] does it: many steps save more than once.
    fn save<'b>(
        &'b self,
        hub: &'b dyn Hub,
        rev: Option<Revision>,
    ) -> BoxFuture<'b, Result<Revision>> {
        Box::pin(async move {
            let value = serde_json::to_value(self)?;
            let mut row = Box::<Row>::deserialize(&value["row"])?;
            // What is still undated in it is no newer than it was.
            row.saved = self.row.saved;
            let saved = crate::evidence::save(hub, KEY, rev, value).await?;
            self.reading.saved(rev, saved, row);
            Ok(saved)
        })
    }

    /// The snapshot for a step of the row's task. There is none while a seat
    /// document of that task cannot be read.
    fn snapshot<'b>(&'b mut self, hub: &'b dyn Hub) -> BoxFuture<'b, Result<Snapshot>> {
        Box::pin(async move {
            let s = self.taken(hub).await?;
            match self.unread(&s) {
                Some(unread) => Err(unread.into()),
                None => Ok(s),
            }
        })
    }

    /// Whether what this step goes by was read after its journal. Only then can
    /// new work go out: a note that starts a turn is never taken back (#4854). The
    /// places are also of the reading in hand, since what ended it can have moved
    /// them, and the save of a pick shows that the pool has not moved since.
    fn fresh(&self) -> bool {
        self.held_fresh()
            && self
                .judged
                .is_none_or(|began| began > self.loaded && began == self.reading.began())
    }

    /// Whether the questions that can hold the task were read after its journal.
    /// The reading can have ended since: a new try that gets no answer ends it each
    /// time, and the task would be judged again for ever.
    fn held_fresh(&self) -> bool {
        self.held_by.is_none_or(|began| began > self.loaded)
    }

    /// Hold the place of a pick until the bridge shows its bind.
    fn reserve(&mut self, worker: &Worker, binding: &Binding) -> Result<()> {
        ensure!(self.fresh(), "a pick by an old reading");
        self.reservations.push((worker.clone(), binding.clone()));
        Ok(())
    }

    fn unread(&self, s: &Snapshot) -> Option<Unreadable> {
        s.unread.get(&self.row.task).cloned().map(Unreadable)
    }

    /// The places taken, also by the workers whose documents cannot be read,
    /// with the tasks that a question to the owner holds.
    async fn taken(&mut self, hub: &dyn Hub) -> Result<Snapshot> {
        let mut s = self.bound(hub).await?;
        let reading = self.reading.clone();
        let reading = &reading;
        let open = &reading.questions(hub).await?;
        if open.is_empty() {
            return Ok(s);
        }
        let bound = s.workers.iter().filter(|(_, h)| !h.cleared);
        let mut tasks: BTreeSet<_> = bound.map(|(w, _)| w.task.clone()).collect();
        if tasks.remove(&self.row.task) && !self.row.asks_of(hub, reading, open).await?.is_empty() {
            s.asked.insert(self.row.task.clone());
        }
        let mut others = futures::stream::iter(tasks)
            .map(|task| async move {
                let row = reading.row(hub, &task).await?;
                let held = row.asks_of(hub, reading, open).await?;
                anyhow::Ok((!held.is_empty()).then_some(task))
            })
            .buffered(reading.document_reads());
        while let Some(held) = others.next().await {
            s.asked.extend(held?);
        }
        Ok(s)
    }

    /// The places taken, whether the owner is asked or not. This only reads.
    async fn bound(&mut self, hub: &dyn Hub) -> Result<Snapshot> {
        let reserved = self.reservations.iter().map(|(w, _)| w);
        let reserved = reserved.chain(self.reserved_asks.iter().map(|r| &r.worker));
        let named = reserved.map(|w| &w.task).chain([&self.row.task]);
        let named: Vec<_> = named.collect();
        let mut s = self.reading.seats(hub, &named).await?;
        self.judged = Some(self.reading.began());
        // Only a bind is settled by the bridge consuming its number. A worker
        // can still show as cleared while its next lifetime's bind is open.
        // A document that cannot be read settles none.
        self.reservations.retain(|(w, b)| {
            s.unread.contains_key(&w.task)
                || s.workers.get(w).is_none_or(|h| h.last_number < b.number)
        });
        s.pending.extend(self.reservations.iter().cloned());
        for r in &self.reserved_asks {
            s.pending.insert(r.worker.clone(), r.binding.clone());
        }
        if let Some(history) = s.tasks.remove(&self.row.task) {
            self.row.work.writers.extend(history.writers);
        }
        s.set_aside(&self.row.task, &self.row.work.prior, self.row.reopened());
        self.row.work.control = self.row.control(&s);
        s.silent = again::silent_hosts(hub, Some(&self.row.task)).await?;
        // A pick that is out already stands. Another needs its void first.
        for (bind, _) in self.row.routing.asked(&self.row.task) {
            s.silent.remove(&bind.binding.host);
        }
        Ok(s)
    }

    fn release_ask(&mut self, worker: &Worker, ask: &str) -> bool {
        let before = self.reserved_asks.len();
        self.reserved_asks
            .retain(|r| &r.worker != worker || r.ask != ask);
        self.reserved_asks.len() != before
    }

    fn end_ask(&mut self, worker: &Worker, ask: &str) {
        let reserved = self.release_ask(worker, ask);
        let open = self
            .row
            .work
            .asks
            .get_mut(&worker.role)
            .is_some_and(|ids| ids.remove(ask));
        if reserved || open {
            self.row
                .ended_asks
                .entry(worker.role.clone())
                .or_default()
                .insert(ask.into());
        }
    }
}

/// Why this worker's document cannot be read, if so.
async fn unread_worker(hub: &dyn Hub, w: &Worker) -> Result<Option<Unreadable>> {
    let key = closing::doc_key(&w.seat())?;
    let mut s = Snapshot::default();
    if let Some(doc) = hub.doc_get(&key).await? {
        s.take(&key, &doc.value);
    }
    Ok(s.unread.into_values().next().map(Unreadable))
}

/// The same for the worker that this event is of.
async fn unread_by(hub: &dyn Hub, m: &Message) -> Result<Option<Unreadable>> {
    let seat = match &m.env.seat_parts {
        Some(parts) if m.env.kind == "evt.roles.blocked" => serde_json::to_value(&parts.seat)?,
        _ if m.env.kind == "evt.builder.not_run" => m.body["notify_parts"].clone(),
        _ => m.body["seat"].clone(),
    };
    match serde_json::from_value::<Worker>(seat) {
        Ok(w) => unread_worker(hub, &w).await,
        Err(_) => Ok(None),
    }
}

async fn documents(hub: &dyn Hub, prefix: &str, reads: usize) -> Result<Vec<Doc>> {
    // One after the other, each would cost a round trip to the hub (#4679).
    futures::stream::iter(hub.doc_keys(prefix).await?)
        .map(|name| async move {
            let doc = hub.doc_get(&name).await?;
            doc.context("document moved during admission")
        })
        .buffered(reads)
        .try_collect()
        .await
}

pub(crate) async fn rules(hub: &dyn Hub) -> Result<Rules> {
    Ok(serde_json::from_value(
        hub.doc_get(RULES)
            .await?
            .context("no rules document")?
            .value,
    )?)
}

#[derive(PartialEq)]
enum Evidence {
    Written,
    Voided,
    Unknown,
}

// A retry can be refused by the kit before reaching the bridge. Only the
// seat's binding history can establish whether a previous attempt wrote.
async fn reconcile(
    (hub, reading): (&dyn Hub, &Reading),
    step: &Bind<'_>,
    reason: &str,
    deferred: &mut Option<Waiting>,
) -> Result<Evidence> {
    let binding = step.binding;
    let mut running = None;
    let key = closing::doc_key(&step.worker.seat())?;
    let doc = hub.doc_get(&key).await?.map(|d| d.value);
    reading.seen(&key, doc.as_ref());
    if let Some(doc) = doc.filter(|doc| closing::is_of(doc, step.worker)) {
        // Look for our write first, even if another step has since bound
        // the worker. Otherwise a consumed number can never arrive late.
        let mut fenced = doc["cleared"] == true && step.life.is_none();
        for entry in doc["bindings"].as_array().into_iter().flatten() {
            if entry["step"] == step.id {
                let written = Binding::deserialize(entry).map_err(|e| {
                    let seat = step.worker.seat().written();
                    Unreadable(format!("the binding of {seat} cannot be read: {e}"))
                })?;
                ensure!(written == *binding, "conflicting binding for step");
                if entry["void"] == true {
                    return Ok(Evidence::Voided);
                }
                // Also one with no `life`, from a coordinator that sent none
                // (#4450). It is in force: as void, its worker would get no
                // end note, and each new pick would ask for its number again.
                return Ok(Evidence::Written);
            }
            fenced |= entry["number"]
                .as_u64()
                .is_some_and(|n| n >= binding.number);
        }
        if fenced
            || doc["voided"]
                .as_array()
                .is_some_and(|numbers| numbers.iter().any(|n| *n == binding.number))
        {
            return Ok(Evidence::Voided);
        }
        running = doc["turn"]["id"].as_str().map(str::to_owned);
    }
    // The part that cannot be read could show it.
    if let Some(unread) = unread_worker(hub, step.worker).await? {
        return Err(unread.into());
    }
    let reason = reason.to_ascii_lowercase();
    if running.is_some() || (reason.contains("turn") && reason.contains("run")) {
        *deferred = Some(Waiting {
            worker: step.worker.clone(),
            turn: running,
            after: step.trigger,
            after_in: step.trigger_in,
        });
    }
    Ok(Evidence::Unknown)
}

/// The places taken now, as a decision counts them. This only reads: the
/// records are written and tidied by the steps that run beside it.
pub(crate) async fn places(hub: &dyn Hub, reading: Reading) -> Result<Snapshot> {
    let Some(doc) = hub.doc_get(KEY).await? else {
        return reading.seats(hub, &[]).await;
    };
    let mut journal: Journal = crate::evidence::decode(hub, doc.value).await?;
    journal.reading = reading;
    let mut s = journal.bound(hub).await?;
    let own = &journal.row.task;
    let bound = s.workers.iter().filter(|(_, h)| !h.cleared);
    let bound = bound.map(|(w, _)| w).chain(s.pending.keys());
    let tasks: BTreeSet<_> = bound
        .map(|w| &w.task)
        .filter(|t| *t != own)
        .cloned()
        .collect();
    s.tasks.insert(own.clone(), journal.row.work.clone());
    for task in tasks {
        let Some(doc) = hub.doc_get(&Row::key(&task)).await? else {
            continue;
        };
        let mut row = crate::evidence::decode::<Archive>(hub, doc.value)
            .await?
            .row;
        s.set_aside(&task, &row.work.prior, row.reopened());
        row.work.control = row.control(&s);
        s.tasks.insert(task, row.work);
    }
    Ok(s)
}

/// Read a record of the coordinator beside the steps that write it. A write can
/// collect the parts of the revision that is read here: then read the next one.
async fn beside<T: serde::de::DeserializeOwned>(hub: &dyn Hub, key: &str) -> Result<Option<T>> {
    loop {
        let Some(doc) = hub.doc_get(key).await? else {
            return Ok(None);
        };
        match crate::evidence::decode(hub, doc.value).await {
            Ok(record) => return Ok(Some(record)),
            Err(e) => {
                let now = hub.doc_get(key).await?;
                if now.is_none_or(|now| now.revision == doc.revision) {
                    return Err(e);
                }
            }
        }
    }
}

/// Those of these open questions that hold each of these tasks, by every pull
/// request that the coordinator knows of it. This only reads.
pub(crate) async fn holding(
    hub: &dyn Hub,
    reading: &Reading,
    open: &Questions,
    tasks: BTreeSet<Task>,
) -> Result<Vec<(Task, Vec<crate::question::Question>)>> {
    let mut found = Vec::new();
    if tasks.is_empty() {
        return Ok(found);
    }
    let pool = beside::<Journal>(hub, KEY).await?.map(|j| j.row);
    for task in tasks {
        let questions = match &pool {
            Some(row) if row.task == task => row.asks_of(hub, reading, open).await?,
            _ => {
                let row = Row::look(hub, &task).await?;
                row.asks_of(hub, reading, open).await?
            }
        };
        found.push((task, questions));
    }
    Ok(found)
}

/// What says which account can take a worker, as one step reads it.
struct Accounts {
    rules: Rules,
    usage: Vec<crate::UsageRecord>,
    signed_out: BTreeSet<allowance::Login>,
    now: Time,
}

impl Accounts {
    fn pool<'a>(&'a self, snapshot: &'a Snapshot) -> Pool<'a> {
        Pool {
            rules: &self.rules,
            snapshot,
            usage: &self.usage,
            signed_out: &self.signed_out,
            now: self.now,
        }
    }
}

/// A bridge gave no answer to a bind, or to its void. The outcome is not known,
/// so the task keeps its place, and no other task waits for it (#4239).
#[derive(Debug)]
struct Unanswered {
    host: String,
    why: String,
    /// It was asked now, and not left out since the host is known to be silent.
    asked: bool,
}

impl Unanswered {
    fn of(bind: &Bind<'_>) -> Self {
        let (role, host) = (&bind.worker.role, &bind.binding.host);
        Self {
            host: host.clone(),
            why: format!("the bridge of {host} did not answer the bind of {role}"),
            asked: true,
        }
    }

    fn known(bind: &Bind<'_>) -> Self {
        let (role, host) = (&bind.worker.role, &bind.binding.host);
        Self {
            host: host.clone(),
            why: format!(
                "the bind of {role} waits for the bridge of {host}, which does not answer"
            ),
            asked: false,
        }
    }
}

impl std::fmt::Display for Unanswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "binding unanswered: {}", self.why)
    }
}

impl std::error::Error for Unanswered {}

/// The mix gives a helper's role no account for the task's class, so no wait ends
/// with the ask served (#4333). The asker is told at once (`helper.rs`). Any other
/// error of [`Dispatch::reserve_ask`] is no such refusal.
#[derive(Debug, PartialEq, Eq)]
pub struct NotInMix {
    pub role: String,
    /// The role has a row with an account, but none for this class.
    pub class: Option<Complexity>,
}

impl std::fmt::Display for NotInMix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the mix has no row with an account for the role {}",
            self.role
        )?;
        match self.class {
            Some(class) => write!(f, " and the class {class:?}"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for NotInMix {}

/// A seat document of the task cannot be read. The task waits until it can,
/// and no other task waits for it (#4394).
#[derive(Debug)]
struct Unreadable(String);

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unreadable {}

/// The tasks that this event names, whatever it says of them.
fn named(m: &Message) -> BTreeSet<Task> {
    let about = m.env.about.as_ref();
    let about = about.and_then(|a| Some((a.repo.clone()?, a.issue?)));
    // The forge names an issue by its number in the body.
    let number = m.body["number"].as_u64();
    let number = number.filter(|_| m.env.kind == "evt.forge.issue");
    let repo = m.env.about.as_ref().and_then(|a| a.repo.clone());
    let sent = m.env.seat_parts.as_ref().map(|p| p.seat.clone());
    let of = |field: &str| Seat::deserialize(&m.body[field]).ok();
    let seats = [sent, of("seat"), of("notify_parts")];
    let seats = seats.into_iter().flatten();
    let seats = seats.filter_map(|seat| match seat {
        Seat::Worker { repo, issue, .. } | Seat::Topic { repo, issue, .. } => Some((repo, issue)),
        Seat::Control { .. } => None,
    });
    let all = about.into_iter().chain(repo.zip(number)).chain(seats);
    let all = all.filter(|(repo, issue)| is_repo(repo) && *issue > 0);
    all.map(|(repo, issue)| Task { repo, issue }).collect()
}

/// Whether a worker was bound anew, which frees its place on the account that
/// it had. A first binding frees none.
fn moved(m: &Message) -> bool {
    let b = &m.body;
    m.env.kind == "evt.bridge.seat"
        && b["state"] == "bound"
        && b["seat"]["kind"] == "worker"
        && b["binding"]["number"].as_u64().is_some_and(|n| n > 1)
}

/// What an event leaves free for other tasks.
#[derive(Clone, Copy, PartialEq)]
enum Left {
    Nothing,
    /// The places kept for its reviews: the task is parked.
    Reviews,
    /// Its place in `tasks_in_hand` too: it waits for the owner.
    Task,
}

/// What the end of this turn, or this new question, leaves free.
async fn left_free(hub: &dyn Hub, reading: &Reading, m: &Message) -> Result<Left> {
    let b = &m.body;
    let task = if let Some(task) = crate::question::asked(m) {
        task
    } else if m.env.kind == "evt.bridge.turn"
        && b["phase"] != "started"
        && b["seat"]["kind"] == "worker"
        && let Ok(w) = Worker::deserialize(&b["seat"])
    {
        w.task
    } else {
        return Ok(Left::Nothing);
    };
    let mut s = reading.seats(hub, &[&task]).await?;
    let row = Row::newest(hub, &task).await?;
    if !row.asks_owner(hub, reading).await?.is_empty() {
        s.asked.insert(task.clone());
    }
    if s.waits_for_owner(&task) {
        return Ok(Left::Task);
    }
    s.set_aside(&task, &row.work.prior, row.reopened());
    if row.work.ended || s.bindings(&task.worker("impl")).next().is_none() {
        return Ok(Left::Nothing);
    }
    s.tasks.insert(task, row.work.clone());
    let stand = reading.stand(hub, &row, &s, &rules(hub).await?).await?;
    Ok(if stand == Stand::Parked {
        Left::Reviews
    } else {
        Left::Nothing
    })
}

/// A concurrent rotation invalidates a read of all rows.
async fn unmoved(hub: &dyn Hub, read: Revision) -> Result<()> {
    let now = hub.doc_get(KEY).await?;
    ensure!(
        now.is_some_and(|now| now.revision == read),
        "pool moved during selection"
    );
    Ok(())
}

impl Dispatch {
    /// The landing settings in force. The lander reads the file at each check,
    /// so a tier by older ones can be below the one that it asks for (#7249).
    fn landing_now(&self) -> crate::LandingSettings {
        self.tuning
            .landing()
            .unwrap_or_else(|| self.landing.clone())
    }

    fn check_followed(&self) -> Check {
        self.tuning.refresh();
        let shown = self.landing_now().shown();
        if self.tuning.landing_unread() {
            return Check::warn(
                "followed",
                format!("{shown}; the landing settings cannot be read, so the last good ones hold"),
                "correct the file that coordinator.landing names in the host file",
            );
        }
        Check::ok("followed", shown)
    }

    /// The review inputs of every task. Routing fences the bind separately.
    pub async fn review_inputs(&self, hub: &dyn Hub) -> Result<Vec<crate::ReviewDecision>> {
        Handling::new(self).review_inputs(hub).await
    }

    /// Reserve a later ask before sending its note. No bridge bind is needed.
    pub async fn reserve_ask(&self, hub: &dyn Hub, worker: &Worker, ask: &str) -> Result<Binding> {
        Handling::new(self).reserve_ask(hub, worker, ask).await
    }

    /// Transfer the reservation to the task's open asks in one pool revision.
    pub async fn open_ask(&self, hub: &dyn Hub, worker: &Worker, ask: &str) -> Result<()> {
        Handling::new(self).open_ask(hub, worker, ask).await
    }

    /// A coordinator cancellation has the same scope as the helper's done.
    pub async fn cancel_ask(&self, hub: &dyn Hub, worker: &Worker, ask: &str) -> Result<()> {
        Handling::new(self).cancel_ask(hub, worker, ask).await
    }

    pub async fn start(self, service: Service) -> Result<Running, HubError> {
        service
            .consume(
                &[
                    &TASK_EVENTS[..],
                    &[
                        "evt.rules.changed",
                        "evt.coordinator.decision",
                        "evt.bridge.account",
                        "evt.bridge.note",
                        "evt.scheduler.tick",
                        "evt.roles.asked",
                        "evt.roles.refilled",
                    ],
                ]
                .concat(),
            )
            .ways(&[&step::WAYS[..], &crate::place::WAYS].concat())
            // The kit's own ways come at v1 too, as they did before the step. Those of a
            // standing role are of v3.
            .override_versions(&[1, 2, 3])
            .start(self)
            .await
    }
}

impl Handling<'_> {
    async fn review_inputs(&self, hub: &dyn Hub) -> Result<Vec<crate::ReviewDecision>> {
        let Some((rows, revision)) = self.reading.rows(hub).await? else {
            return Ok(Vec::new());
        };
        let rules = rules(hub).await?;
        let reads = self.tuning.get().history_reads;
        let mut open = Vec::new();
        for row in &rows {
            // A queued start without a review step cannot contribute an
            // input. Recover its writers when the task itself needs them.
            if row.review.step.is_none() {
                continue;
            }
            let mut review = row.review.clone();
            review.writers.recover(hub, &row.task, None, reads).await?;
            open.push((&row.task, review));
        }
        unmoved(hub, revision).await?;
        let mut out = Vec::new();
        for (task, review) in open {
            if let Some(step) = review.current(task, &rules, &self.landing) {
                out.push(step);
            }
        }
        out.sort_by(|a, b| a.order(&rules).cmp(&b.order(&rules)));
        Ok(out)
    }

    /// Publish the step that a stop can have kept off the record. The forge never
    /// lowers a label, so a tier that the settings have withdrawn since does not go
    /// out: the lower one takes its place. One on record stays as it is.
    ///
    /// Another handler can still hold the row with the old tier, and publish it at
    /// any time. Both use one ID, so the hub keeps the first. If that is the old one,
    /// the lower tier follows it.
    async fn publish_owed(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Option<Revision>,
    ) -> Result<()> {
        if let Some(now) = j.row.review.lowered(&self.landing)
            && let Some(step) = &j.row.review.step
            && hub.fetch(&step.id()).await?.is_none()
        {
            j.row.review.recall(now);
            *rev = Some(j.save(hub, *rev).await?);
        }
        if Self::on_record(hub, &j.row).await? {
            return Ok(());
        }
        ensure!(j.row.review.outrun(), DECISION_USED);
        *rev = Some(j.save(hub, *rev).await?);
        Self::publish_review(hub, &j.row).await
    }

    async fn publish_review(hub: &dyn Hub, row: &Row) -> Result<()> {
        ensure!(Self::on_record(hub, row).await?, DECISION_USED);
        Ok(())
    }

    /// Publish the step, if nothing has its ID. False: the hub has another decision
    /// under it.
    async fn on_record(hub: &dyn Hub, row: &Row) -> Result<bool> {
        let Some(step) = &row.review.step else {
            return Ok(true);
        };
        let id = step.id();
        let event = step.decision_event();
        let mut found = hub.fetch(&id).await?;
        if found.is_none() {
            if !hub.publish(step.decision_event()).await?.duplicate {
                return Ok(true);
            }
            found = hub.fetch(&id).await?;
        }
        let m = found.context("a review decision is not on record yet")?;
        Ok(m.env.sender == hub.identity()
            && m.env.kind == event.kind
            && m.env.v == event.v
            && m.env.about == event.about
            && m.body == event.body)
    }

    /// With `offer`, the step is for the room that this event made. Its refusal
    /// is then kept in the row, and `park` puts it on record.
    async fn finish(
        &self,
        hub: &dyn Hub,
        journal: &mut Journal,
        mut revision: Revision,
        retry: bool,
        offer: Option<u64>,
    ) -> Result<(Handled, Revision)> {
        let step = journal.row.pending.as_ref().context("missing step")?;
        let replay = step.delivery();
        let scope = step.scope.clone();
        let mut admission = step.admission();
        // Scoped wakes can be offered again on redelivery, even when the
        // preceding refusal ("yet to clear", for example) had no park word.
        let record_admission = scope.is_some() || journal.row.parked.is_some();
        // Both labels and turn ends can arrive while the delivery is
        // skipped. Recheck the queue through the newest such trigger.
        let labels = journal.row.labelled();
        let labels = labels.newer(&step.at()).then_some(labels);
        let retry_at = [step.completed(), labels]
            .into_iter()
            .flatten()
            .reduce(At::or_newer)
            // The row keeps a repeated request, and no label makes it anew.
            .filter(|_| !step.in_place());
        let held_class = journal.row.work.class;
        let refused_before = journal.row.refused_offers.len();
        let mut outcome = Box::pin(self.resolve(hub, journal, &mut revision, retry)).await?;
        let refused_offer = journal.row.refused_offers.len() > refused_before;
        if matches!(outcome, Handled::Refused(_))
            && !refused_offer
            && let Some(trigger) = retry_at
        {
            // The void is proven. Replace the old reservation and consume
            // the trigger together, before asking for a fresh bind.
            if scope.is_some() && admission.is_some() {
                journal.row.replaced.push(replay);
            }
            Box::pin(self.admit(hub, journal, (trigger, false), held_class)).await?;
            outcome = if let Some(next) = &mut journal.row.pending {
                (next.replay, next.delivered_in) = (Some(replay.seq), replay.origin);
                // It is still for the room, if the first one was.
                if scope.is_some() {
                    next.mark = Step::new_mark(next.at(), true);
                }
                next.scope = scope;
                admission = next.admission();
                revision = journal.save(hub, Some(revision)).await?;
                Box::pin(self.resolve(hub, journal, &mut revision, false)).await?
            } else {
                Handled::Done
            };
        }
        // Save the decision with the removal of the pending step. State
        // also needs a direct refusal when it supersedes a queue park.
        let record_admission = record_admission || refused_offer;
        if let Handled::Refused(why) = &outcome
            && let Some(at) = offer.or(admission.filter(|_| record_admission))
        {
            journal.row.unassigned = Some(Unassigned {
                admission,
                at_in: self.place_of(hub, at).await?.origin,
                ..self.unassigned(at, why, offer.is_some())
            });
        }
        revision = journal.save(hub, Some(revision)).await?;
        Ok((outcome, revision))
    }

    /// [`Self::finish`], but a bind that gets no answer is left for later.
    /// Nothing is given then: the step stays open and keeps its place.
    async fn try_finish(
        &self,
        hub: &dyn Hub,
        journal: &mut Journal,
        revision: Revision,
        retry: bool,
        offer: Option<u64>,
        trigger: u64,
    ) -> Result<Option<(Handled, Revision)>> {
        match Box::pin(self.finish(hub, journal, revision, retry, offer)).await {
            Ok((outcome, mut rev)) => {
                if offer.is_none() && matches!(outcome, Handled::Refused(_)) {
                    rev = self.park(hub, journal, rev).await?;
                }
                self.bind_over(hub, &journal.row.task).await?;
                Ok(Some((outcome, rev)))
            }
            Err(e) => {
                let task = &journal.row.task;
                self.bind_later(hub, task, trigger, e).await?;
                Ok(None)
            }
        }
    }

    /// The seat documents that cannot be read, for the health check.
    async fn seat_documents(&self, hub: &dyn Hub) -> Check {
        const NAME: &str = "seat-documents";
        let faults = match self.reading.seats(hub, &[]).await {
            Ok(s) => s.faults,
            Err(e) => vec![format!("they cannot be looked at: {e}")],
        };
        if faults.is_empty() {
            return Check::ok(NAME, "all can be read");
        }
        let bytes = self.tuning.get().escalation_bytes;
        Check::warn(
            NAME,
            crate::redact::single_line(&faults.join("; "), bytes),
            "put the named seat document right",
        )
    }

    /// Judge an event by its worker's document. While that cannot be read, keep
    /// the event and those after it. The caller saves the row.
    async fn judge_or_keep(&self, hub: &dyn Hub, row: &mut Row, m: &Message) -> Result<()> {
        if row.unjudged.contains(&m.env.id) {
            return Ok(());
        }
        if row.unjudged.is_empty() && unread_by(hub, m).await?.is_none() {
            return Box::pin(self.judge(hub, row, m)).await;
        }
        row.unjudged.push(m.env.id.clone());
        Ok(())
    }

    async fn judge(&self, hub: &dyn Hub, row: &mut Row, m: &Message) -> Result<()> {
        if m.env.kind == "evt.bridge.seat" {
            let w = Worker::deserialize(&m.body["seat"])?;
            let mut observed = Snapshot::default();
            if let Some(d) = hub.doc_get(&closing::doc_key(&w.seat())?).await? {
                observed.seat(d.value)?;
            }
            let at = At::read(hub, m).await?;
            row.proofs.seat(m, at, &w, observed.workers.get(&w));
            return Ok(());
        }
        if m.env.kind == "evt.builder.not_run" {
            if let Fact::NotRun(work) = fact(m)? {
                let at = At::read(hub, m).await?;
                Box::pin(self.not_run(hub, row, at, *work)).await?;
            }
            return Ok(());
        }
        self.halted(hub, row, m).await?;
        if m.env.kind == "evt.bridge.turn" {
            Box::pin(self.ran_out(hub, row, m)).await?;
        }
        Ok(())
    }

    /// Judge the events that were kept, in order, once the document can be read.
    async fn judge_kept(&self, hub: &dyn Hub, j: &mut Journal, rev: &mut Revision) -> Result<()> {
        while let Some(id) = j.row.unjudged.first().cloned() {
            // EVT can have dropped it by now.
            if let Some(m) = hub.fetch(&id).await? {
                if let Some(unread) = unread_by(hub, &m).await? {
                    return Err(unread.into());
                }
                Box::pin(self.judge(hub, &mut j.row, &m)).await?;
            }
            j.row.unjudged.remove(0);
            *rev = j.save(hub, Some(*rev)).await?;
        }
        Ok(())
    }

    /// Whether an open question to the owner holds the task. It is listed for the
    /// answer, and a decision names the questions once: at the `start` that they
    /// stop, or for work in hand. The caller saves the row.
    async fn hold(&self, hub: &dyn Hub, row: &mut Row, trigger: u64, start: bool) -> Result<bool> {
        use crate::question;
        let open = row.asks_owner(hub, &self.reading).await?;
        question::set(hub, &self.reading, &row.task, trigger, &open).await?;
        if open.is_empty() {
            // Whatever it waits for next is news, also a word of the owner's.
            if !row.questions.is_empty() && row.parked == Some(For::Owner) {
                row.parked = None;
            }
            row.questions.clear();
            return Ok(false);
        }
        if (start || row.begun()) && row.questions != open {
            question::tell(hub, &row.task, trigger, &open, start).await?;
            row.questions = open;
        }
        if start {
            row.parked = Some(For::Owner);
        }
        Ok(true)
    }

    /// List a task for its next try, whose seat document cannot be read.
    async fn read_later(
        &self,
        hub: &dyn Hub,
        task: &Task,
        trigger: u64,
        Unreadable(why): &Unreadable,
    ) -> Result<()> {
        let why = crate::redact::single_line(why, self.tuning.get().escalation_bytes);
        again::unread(hub, task, trigger, self.step_due(hub), &why).await
    }

    /// List a bind that got no answer for its next try, or a task whose seat
    /// document cannot be read. Any other error stays.
    async fn bind_later(
        &self,
        hub: &dyn Hub,
        task: &Task,
        trigger: u64,
        e: anyhow::Error,
    ) -> Result<()> {
        if let Some(unread) = e.downcast_ref::<Unreadable>() {
            return self.read_later(hub, task, trigger, unread).await;
        }
        let Some(Unanswered { host, why, asked }) = e.downcast_ref() else {
            return Err(e);
        };
        let at = self.step_due(hub);
        again::unanswered(hub, task, trigger, at, (host, why, *asked)).await
    }

    /// The task waits for no bridge now, unless a bind of it is still open. Its
    /// entry is due at once: `bind_again` takes it off and offers the room.
    async fn bind_over(&self, hub: &dyn Hub, task: &Task) -> Result<()> {
        if again::lists(&BIND, hub, task).await? && !Row::newest(hub, task).await?.binds() {
            again::over(hub, task).await?;
        }
        Ok(())
    }

    /// Try a bind again that got no answer. With none again it waits on, and
    /// holds back nothing else.
    async fn bind_again(&self, hub: &dyn Hub, task: &Task, trigger: u64) -> Result<()> {
        let reads = self.tuning.get().history_reads;
        let (mut j, mut rev) = Journal::load(hub, &self.reading, task, None, reads).await?;
        if let Some(mut at) = rev.filter(|_| j.row.work.ended) {
            // One that was opened again is still ended only if something held
            // that up. Any other can still owe what its end left open.
            let done = if j.row.reopens() {
                Box::pin(self.reopen(hub, &mut j, &mut at, trigger)).await
            } else {
                match Box::pin(self.close_out(hub, &mut j, &mut at)).await {
                    Ok(Some(silent)) => Err(silent.into()),
                    Ok(None) => Ok(()),
                    Err(e) => Err(e),
                }
            };
            if let Err(e) = done {
                return self.bind_later(hub, task, trigger, e).await;
            }
            (j, rev) = Journal::load(hub, &self.reading, task, None, reads).await?;
        }
        // The route below takes up a repeated request and a review.
        let own = j.row.open_step().is_some_and(|p| p.resent.is_none());
        if let Some(rev) = rev.filter(|_| own) {
            let offer = Some(trigger);
            let done = self.try_finish(hub, &mut j, rev, true, offer, trigger);
            let Some((_, rev)) = done.await? else {
                return Ok(());
            };
            self.park(hub, &mut j, rev).await?;
        }
        Box::pin(self.route(hub, task, trigger)).await?;
        // Unless the route has listed it anew.
        if !again::held(&BIND, hub).await?.contains(task) {
            // One that the route could not come to is tried again. Its host is
            // not known to be silent any more.
            let row = Row::newest(hub, task).await?;
            let mut seats = self.reading.seats(hub, &[task]).await?;
            let unread = seats.unread.remove(task);
            if let Some(why) = unread.filter(|_| !row.work.ended) {
                // The entry stays as long as the fault does.
                self.read_later(hub, task, trigger, &Unreadable(why))
                    .await?;
            } else {
                let later = row
                    .binds()
                    .then(|| again::Later::Record(self.step_due(hub)));
                again::set(&BIND, hub, task, trigger, later).await?;
            }
        }
        // A host that answers again can take what was refused for it.
        self.route_reviews(hub, trigger, None, Some(task), None)
            .await?;
        Box::pin(self.fill_room(hub, trigger, false)).await
    }

    /// Route the reviews of a repository, or of all, but not `past`. One whose
    /// bind had no answer waits for its next try, unless this event is its `own`.
    async fn route_reviews(
        &self,
        hub: &dyn Hub,
        trigger: u64,
        repo: Option<&str>,
        past: Option<&Task>,
        own: Option<&Task>,
    ) -> Result<()> {
        let inputs = self.review_inputs(hub).await?;
        let mut tasks: Vec<_> = inputs.into_iter().map(|input| input.task).collect();
        // A pushed pin can wait for the same account before it has any
        // review inputs. Offer it room before admitting a new task.
        if let Some((rows, _)) = self.reading.rows(hub).await? {
            for row in rows {
                if row.review.step.is_none() && row.has_pin_correction() {
                    tasks.push(row.task.clone());
                }
            }
        }
        for task in &tasks {
            if repo.is_some_and(|r| r != task.repo) || past == Some(task) {
                continue;
            }
            // Read for each: a route before this one can take a while.
            if own != Some(task) && again::held(&BIND, hub).await?.contains(task) {
                continue;
            }
            Box::pin(self.route(hub, task, trigger)).await?;
        }
        Ok(())
    }

    /// Offer what an event left free, or the place that a worker left on its old
    /// account, to what waits for one: first the reviews of work in hand, then new
    /// tasks. A task that waits for a place of `tasks_in_hand` can have another
    /// word, as where its account is spent too.
    async fn fill_moved(&self, hub: &dyn Hub, trigger: u64, left: Left) -> Result<()> {
        let Some((all, _)) = self.reading.rows(hub).await? else {
            return Ok(());
        };
        let reviews = all.iter().any(|r| r.routing.waits_for_room());
        let room = |r: &Row| r.wants_room && (left == Left::Task || r.parked == Some(For::Room));
        // The review of a landed change is not among the reviews above.
        let landed = |r: &Row| {
            r.routing.landed.is_some()
                && r.routing.quota.is_some()
                && (left != Left::Reviews || r.routing.waits_for_room())
        };
        let starts = all.iter().any(|r| room(r) || landed(r));
        if reviews {
            self.route_reviews(hub, trigger, None, None, None).await?;
        }
        if starts {
            Box::pin(self.fill_room(hub, trigger, false)).await?;
        }
        Ok(())
    }

    fn unassigned(&self, at: u64, why: &str, offered: bool) -> Unassigned {
        Unassigned {
            at,
            at_in: None,
            why: crate::redact::single_line(why, self.tuning.get().escalation_bytes),
            offered,
            admission: None,
            told: false,
            review: false,
            turn: false,
        }
    }

    /// Put a refused bind, or a reviewer not asked again, on record, once.
    async fn park(&self, hub: &dyn Hub, j: &mut Journal, rev: Revision) -> Result<Revision> {
        let Some(owed) = j.row.unassigned.as_mut().filter(|u| !u.told) else {
            return Ok(rev);
        };
        if owed.turn {
            crate::wake::not_given(hub, &j.row.task, owed.at, &owed.why).await?;
        } else if owed.review {
            crate::wake::unasked(hub, &j.row.task, owed.at, &owed.why).await?;
        } else {
            crate::wake::unassigned(hub, &j.row.task, owed.at, owed.admission, &owed.why).await?;
        }
        owed.told = true;
        j.save(hub, Some(rev)).await
    }

    async fn resolve(
        &self,
        hub: &dyn Hub,
        journal: &mut Journal,
        revision: &mut Revision,
        retry: bool,
    ) -> Result<Handled> {
        // Commit the removal only on a definite outcome. A timeout can
        // still mean the bridge wrote the binding.
        let step = journal.row.pending.as_ref().context("missing step")?;
        let decision = step.decision_event();
        let published = hub.fetch(&step.id()).await?;
        if let Some(m) = &published {
            ensure!(
                m.env.sender == hub.identity()
                    && m.env.kind == decision.kind
                    && m.env.about == decision.about
                    && m.body == decision.body,
                "decision id already used"
            );
        } else if let Ok(pick) = &step.choice {
            let bind = step.request().of_life(journal.row.life());
            if step.asked.is_none()
                && again::waits_for_host(hub, &journal.row.task, &pick.binding.host).await?
            {
                return Err(Unanswered::known(&bind).into());
            }
            let until = hub.clock().now() + chrono::Duration::seconds(self.bind_seconds.into());
            let request = bind.bind();
            let id = request.id.clone().unwrap();
            let Answer::Reply(answer) = self.reading.ask(hub, request, until).await? else {
                return Err(Unanswered::of(&bind).into());
            };
            let (reply_id, reply) = Reply::of(&answer.body).context("invalid bridge reply")?;
            ensure!(id == reply_id, "bind reply id mismatch");
            match reply.state {
                State::Done => (),
                State::Accepted => bail!("bind not complete"),
                State::Refused => {
                    let reason = reply.reason.unwrap_or_else(|| "bind refused".into());
                    if retry
                        && step.offer_revision.is_some()
                        && bind.choice_refused(&reason)
                        && journal
                            .row
                            .rejected_bind
                            .as_ref()
                            .is_none_or(|(id, _)| *id != bind.id)
                    {
                        journal.row.rejected_bind = Some((bind.id.clone(), reason.clone()));
                        *revision = journal.save(hub, Some(*revision)).await?;
                    }
                    let mut evidence = reconcile(
                        (hub, &self.reading),
                        &bind,
                        &reason,
                        &mut journal.row.deferred,
                    )
                    .await?;
                    if retry && evidence == Evidence::Unknown {
                        // A void can outlive the running turn. Save its wait
                        // alongside the pending step before asking the bridge.
                        if journal.row.deferred.is_some() {
                            *revision = journal.save(hub, Some(*revision)).await?;
                        }
                        // The earlier write can still win the race. Only a
                        // durable void fences its number. A done reply can
                        // also mean the bridge found the original binding.
                        let until =
                            hub.clock().now() + chrono::Duration::seconds(self.bind_seconds.into());
                        let answer = self.reading.ask(hub, bind.void(), until).await?;
                        evidence = reconcile(
                            (hub, &self.reading),
                            &bind,
                            &reason,
                            &mut journal.row.deferred,
                        )
                        .await?;
                        if evidence == Evidence::Unknown
                            && matches!(answer, Answer::NoAnswer { .. })
                        {
                            return Err(Unanswered::of(&bind).into());
                        }
                        ensure!(evidence != Evidence::Unknown, "waiting for binding or void");
                    }
                    if evidence != Evidence::Written {
                        let rejected = journal
                            .row
                            .rejected_bind
                            .take()
                            .filter(|(id, _)| *id == bind.id);
                        let choice_refused = rejected.is_some() || bind.choice_refused(&reason);
                        let reason = rejected.map_or(reason, |(_, reason)| reason);
                        let reason = match &pick.binding.effort {
                            Some(effort) if !reason.contains(&format!("effort {effort}")) => {
                                format!("{reason} (requested effort {effort})")
                            }
                            _ => reason,
                        };
                        journal
                            .reservations
                            .retain(|(w, b)| w != &step.worker || b != &pick.binding);
                        if step.incomplete_labels && !step.in_place() {
                            journal.row.work.class = None;
                        }
                        // Nothing of its own tries this task again. After an
                        // operator's step it waits as it did before, and a
                        // worker that is bound has its place.
                        if let Some(asked) = &step.asked {
                            let limit = self.tuning.get().escalation_bytes;
                            let why = journal.row.bind_refusal(&asked.request, &reason, limit);
                            journal.row.refused_binds.insert(asked.request.clone(), why);
                        } else if !step.in_place() {
                            journal.row.wants_room = journal.row.deferred.is_none();
                            // A fenced request or an active turn says nothing
                            // about whether the bridge takes this mix choice.
                            if (choice_refused || (!retry && evidence == Evidence::Unknown))
                                && journal.row.deferred.is_none()
                                && let Some(revision) = step.offer_revision
                            {
                                journal.row.refused_offers.push(RefusedOffer {
                                    binding: pick.binding.clone(),
                                    revision,
                                });
                            }
                            // Admission succeeded. No earlier admission wait
                            // describes the bridge's refusal to bind.
                            journal.row.parked = None;
                            journal.row.repo_full = false;
                        }
                        journal.row.pending = None;
                        return Ok(Handled::Refused(reason));
                    }
                }
            }
        }
        if published.is_none() {
            hub.publish(decision).await?;
        }
        journal.row.parked = step.choice.as_ref().err().and_then(Refusal::word);
        journal.row.repo_full =
            step.choice.as_ref().err().and_then(|r| r.cause) == Some(crate::Cause::RepoFull);
        if let Some(kept) = step.keeps() {
            // Older rows went by the decision that bound the worker, which is
            // another now.
            journal.row.last_note.get_or_insert_with(|| kept.to_owned());
        } else if step.choice.is_ok() {
            // The note can outlive JetStream's duplicate window.
            let note = step.note();
            let sent = hub.fetch(note.id.as_deref().unwrap()).await?;
            // The bind stands, but a request that was overtaken while it was open
            // does not follow it (#6593). One that is out does.
            let resent = step.resent.as_deref().filter(|_| sent.is_none());
            let overtaken = resent.is_some_and(|r| journal.row.overtaken(r));
            if !overtaken {
                journal.row.last_note = note.id.clone();
            }
            if let Some(m) = sent {
                ensure!(
                    m.env.sender == hub.identity()
                        && m.env.kind == note.kind
                        && m.env.v == note.v
                        && m.env.about == note.about
                        && m.env.recipient() == Some(step.worker.seat())
                        && m.body == note.body,
                    "assignment id already used"
                );
            } else if !overtaken {
                self.notes.send(hub, &step.worker.seat(), note).await?;
            }
        }
        if step.choice.is_ok() {
            journal.row.wants_room = false;
            journal.row.awaits = None;
            journal.row.short = None;
            journal.row.spent = None;
            journal.row.refused_offers.clear();
        }
        journal.row.pending = None;
        journal.row.rejected_bind = None;
        journal.row.deferred = None;
        Ok(Handled::Done)
    }

    async fn reserve_ask(&self, hub: &dyn Hub, worker: &Worker, ask: &str) -> Result<Binding> {
        ensure!(
            worker.helper() && hgl_ai_kit::hub::is_id(ask),
            "invalid helper ask"
        );
        let (mut journal, revision) = Journal::load(
            hub,
            &self.reading,
            &worker.task,
            None,
            self.tuning.get().history_reads,
        )
        .await?;
        ensure!(
            !journal
                .row
                .ended_asks
                .get(&worker.role)
                .is_some_and(|ids| ids.contains(ask)),
            "ask already ended"
        );
        if let Some(r) = journal
            .reserved_asks
            .iter()
            .find(|r| &r.worker == worker && r.ask == ask)
        {
            return Ok(r.binding.clone());
        }
        // Before anything that a later event can change, such as a full account.
        let class = journal.row.work.class;
        if let Some(why) = rules(hub).await?.not_in_mix(worker, class) {
            return Err(why.into());
        }
        let mut s = journal.snapshot(hub).await?;
        let work = &journal.row.work;
        let class = class.context("missing task class")?;
        s.tasks.insert(worker.task.clone(), work.clone());
        // Refused automatic offers belong to implementor admission. A helper
        // reservation verifies the binding already in force for that helper.
        let (choice, _) = self
            .recommend(hub, worker, class, &mut s, &mut Vec::new())
            .await?;
        let pick = choice.map_err(anyhow::Error::msg)?;
        ensure!(
            s.workers.get(worker).and_then(|h| h.current.as_ref()) == Some(&pick.binding),
            "ask requires a bind"
        );
        ensure!(journal.fresh(), "a pick by an old reading");
        journal.reserved_asks.push(ReservedAsk {
            worker: worker.clone(),
            binding: pick.binding.clone(),
            ask: ask.into(),
        });
        journal.save(hub, revision).await?;
        Ok(pick.binding)
    }

    async fn open_ask(&self, hub: &dyn Hub, worker: &Worker, ask: &str) -> Result<()> {
        let (mut journal, revision) = Journal::load(
            hub,
            &self.reading,
            &worker.task,
            None,
            self.tuning.get().history_reads,
        )
        .await?;
        let reserved = journal.release_ask(worker, ask);
        let open = journal
            .row
            .work
            .asks
            .entry(worker.role.clone())
            .or_default();
        if reserved {
            open.insert(ask.into());
            journal.save(hub, revision).await?;
        } else {
            ensure!(open.contains(ask), "ask not reserved");
        }
        Ok(())
    }

    async fn cancel_ask(&self, hub: &dyn Hub, worker: &Worker, ask: &str) -> Result<()> {
        let (mut journal, revision) = Journal::load(
            hub,
            &self.reading,
            &worker.task,
            None,
            self.tuning.get().history_reads,
        )
        .await?;
        journal.end_ask(worker, ask);
        journal.save(hub, revision).await?;
        Ok(())
    }

    /// The accounts as a worker that is bound already is picked for by them, with
    /// the task's own work and its ends in the snapshot.
    async fn accounts(
        &self,
        hub: &dyn Hub,
        rules: Rules,
        row: &Row,
        s: &mut Snapshot,
    ) -> Result<Accounts> {
        s.tasks.insert(row.task.clone(), row.work.clone());
        let review = Some((&self.landing, self.tuning.get()));
        let reading = &self.reading;
        reading.restore(hub, &row.task, s, &rules, review).await?;
        let usage = self.reading.usage(hub).await?;
        let (signed_out, waiting) = allowance::state(hub).await?;
        s.waiting_offers = waiting;
        Ok(Accounts {
            rules,
            usage,
            signed_out,
            now: hub.clock().now(),
        })
    }

    async fn recommend(
        &self,
        hub: &dyn Hub,
        worker: &Worker,
        class: Complexity,
        s: &mut Snapshot,
        refused: &mut Vec<RefusedOffer>,
    ) -> Result<(
        Result<crate::Recommendation, Refusal>,
        Option<crate::events::OfferRevision>,
    )> {
        let doc = hub.doc_get(RULES).await?.context("no rules document")?;
        let rules = serde_json::from_value::<Rules>(doc.value)?;
        self.reading
            .restore(
                hub,
                &worker.task,
                s,
                &rules,
                Some((&self.landing, self.tuning.get())),
            )
            .await?;
        let usage = self.reading.usage(hub).await?;
        let (signed_out, waiting, changes) = allowance::admission_state(hub).await?;
        s.waiting_offers = waiting;
        let revision = |binding: &Binding| {
            let login = allowance::Login::from(binding);
            let change = changes.get(&login).copied().unwrap_or_default();
            crate::events::OfferRevision(doc.revision, change.seq, change.origin)
        };
        refused.retain(|offer| offer.revision.matches(revision(&offer.binding)));
        let now = hub.clock().now();
        let pool = Pool {
            rules: &rules,
            snapshot: s,
            usage: &usage,
            signed_out: &signed_out,
            now,
        };
        let choice = pool.recommend_admission(worker, class, |binding| {
            refused.iter().any(|offer| {
                let old = &offer.binding;
                old.host == binding.host
                    && old.account == binding.account
                    && old.model == binding.model
                    && old.effort == binding.effort
            })
        });
        // Without a place no allowance helps, and an end offers the place.
        let short = choice.is_err()
            && pool
                .check_admission(&worker.task, &pool.snapshot.in_hand())
                .is_ok();
        s.spent = if short {
            rules.spent(&usage, &signed_out, now)
        } else {
            BTreeSet::new()
        };
        let offered = choice.as_ref().ok().map(|pick| revision(&pick.binding));
        Ok((choice, offered))
    }

    async fn ready(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        (at, freed): (At, bool),
        s: &mut Snapshot,
    ) -> Result<Option<Step>> {
        let trigger = at.seq;
        if self.landing.followed(&row.task.repo) {
            // Offered with the others once the settings serve it.
            row.wants_room = true;
            return Ok(None);
        }
        let mut queued = None;
        // A skipped label can occupy any place before this turn. The end of
        // another task, or a wake, is no event of this one.
        let turn = if freed { 0 } else { trigger.saturating_sub(1) };
        let due = row.work.labels_at.max(turn);
        let tasks = self.reading.slots(hub, s).await?;
        for doc in tasks.of(&row.task) {
            // State names no EVT with its place. A document from before that of
            // the label was made has yet to show it, whatever its place.
            let before = row.labels_in.is_some_and(|evt| evt.after(doc.created));
            let doc = &doc.value;
            let folded = &doc["folded"];
            let place = folded["place"].as_u64().context("missing state place")?;
            if place < due || before {
                row.await_state(due);
                return Ok(None);
            }
            queued = Some(
                doc["queue"].is_object()
                    && doc["withdrawn"] != true
                    && doc.get("closed_at").is_none()
                    && doc.get("landed").is_none(),
            );
            if queued == Some(true) {
                let anchor = (
                    row.work.labels_at,
                    row.label_id.as_deref().context("missing label id")?,
                );
                let through = (place, folded["id"].as_str().context("missing folded id")?);
                // A label read again for a new lifetime is folded, and
                // can come after the event that lets the task in.
                let known = if freed { row.work.labels_at } else { 0 };
                for label in
                    crate::timeline::labels(hub, &row.task, anchor, through, &row.review).await?
                {
                    // A later trigger will handle its own labels. Recover
                    // any intervening label skipped before this turn.
                    if label.at.seq > trigger.max(known) {
                        return Ok(None);
                    }
                    row.work.risk = Requirement::risk(&label.names);
                    row.review.issue(&label.id, label.names, true);
                    row.label(label.at, label.id);
                    row.work.class = label.class;
                }
            }
        }
        match queued {
            Some(true) => (),
            Some(false) => return Ok(None),
            None => {
                row.await_state(due);
                return Ok(None);
            }
        }
        let Some(class) = row.work.class else {
            return Ok(None);
        };
        if !rules(hub)
            .await?
            .starts(&row.task.repo, row.review.labels())
        {
            row.wants_room = true;
            return Ok(None);
        }
        if row.routing.landed.is_some() {
            // The receipt of the landed change's review offers the room.
            row.wants_room = true;
            return Ok(None);
        }
        if Box::pin(self.hold(hub, row, trigger, true)).await? {
            // Offered with the others once the last question is over.
            row.wants_room = true;
            return Ok(None);
        }
        s.tasks.insert(row.task.clone(), row.work.clone());
        let worker = row.task.worker("impl");
        let (choice, offer_revision) = self
            .recommend(hub, &worker, class, s, &mut row.refused_offers)
            .await?;
        let spent = std::mem::take(&mut s.spent);
        row.short = (!spent.is_empty()).then_some(Short {
            at: trigger,
            spent,
            waiting: BTreeMap::new(),
        });
        Ok(Some(Step {
            trigger,
            trigger_in: at.origin,
            mark: Step::new_mark(at, freed),
            completed: None,
            completed_in: None,
            incomplete_labels: false,
            replay: None,
            delivered_in: None,
            asked: None,
            resent: None,
            moved: None,
            scope: freed.then(|| crate::review::scope(&row.task)),
            worker,
            class,
            choice,
            offer_revision,
        }))
    }

    /// Offer the room that this event made to the tasks that were refused for
    /// want of it: those labelled `priority` first, then by the owner's order of
    /// repositories, then bundles, then in label order (#4552). None of them has
    /// an event of its own to try it again (#3407). One that `start_labels` holds
    /// waits with them until other rules list its labels (#3612).
    ///
    /// `causes`: the event can have changed what the tasks wait for, so each is
    /// tried, also while N is full.
    ///
    /// A bind that gets no answer leaves its task for later, and the others are
    /// still offered the room (#4239).
    async fn fill_room(&self, hub: &dyn Hub, trigger: u64, causes: bool) -> Result<()> {
        self.offer_room(hub, trigger, causes, None).await
    }

    async fn offer_room(
        &self,
        hub: &dyn Hub,
        trigger: u64,
        causes: bool,
        event: Option<&Message>,
    ) -> Result<()> {
        let recovery = event.is_some_and(|m| m.env.kind == "evt.coordinator.decision");
        let refused = event.filter(|m| m.body["rule"] == "queue-bind-refused");
        let refused_task = refused.and_then(|m| {
            let about = m.env.about.as_ref()?;
            Some(Task {
                repo: about.repo.clone()?,
                issue: about.issue?,
            })
        });
        let Some((mut all, mut revision)) = self.reading.rows(hub).await? else {
            return Ok(());
        };
        let at = self.place_of(hub, trigger).await?;
        // Work in hand goes before a new task.
        let held = again::held(&BIND, hub).await?;
        let served = |r: &Row| !self.landing.followed(&r.task.repo);
        let resumes = |r: &Row| r.followed && served(r);
        let stopped = all.iter().filter(|r| r.stopped() || resumes(r));
        let stopped = stopped.filter(|r| !held.contains(&r.task));
        let stopped: Vec<_> = stopped.map(|r| r.task.clone()).collect();
        if !recovery && !stopped.is_empty() {
            for task in &stopped {
                Box::pin(self.route(hub, task, trigger)).await?;
            }
            (all, revision) = self.reading.rows(hub).await?.context("missing task pool")?;
        }
        // Also those whose bind was asked for just now.
        let held = again::held(&BIND, hub).await?;
        let rows = all;
        // These need no place, so a full N does not take them off the list.
        let kept = rows
            .iter()
            .filter(|r| served(r))
            .filter_map(|r| Some((r.task.clone(), r.stopped_for_usage()?.clone())));
        let kept: Vec<_> = kept.collect();
        let doc = hub.doc_get(RULES).await?.context("no rules document")?;
        let rules: Rules = serde_json::from_value(doc.value.clone())?;
        // What the tasks tried here wait for. It is the whole list, written
        // once at the end: every task that an allowance can help is tried,
        // unless N is full.
        let mut short = allowance::Listed::new();
        let mut tried_refusal = false;
        let mut tried = |row: &Row| {
            tried_refusal |= refused_task.as_ref() == Some(&row.task);
            if let Some(s) = row.waits_for_usage() {
                short.insert(row.task.clone(), s.clone());
            }
        };
        let mut full = false;
        let listed = rows.iter().filter(|r| {
            r.short.is_some() && refused_task.as_ref().is_none_or(|task| *task == r.task)
        });
        let mut listed: BTreeSet<_> = listed.map(|r| r.task.clone()).collect();
        // A cut can have come between a refusal and its park.
        let untold = |r: &&std::sync::Arc<Row>| r.unassigned.as_ref().is_some_and(|u| !u.told);
        let owed = rows.iter().filter(untold);
        let owed: Vec<_> = owed.map(|r| r.task.clone()).collect();
        let mut refused_at = BTreeMap::new();
        for r in &rows {
            if let Some(u) = r.unassigned.as_ref().filter(|u| u.offered) {
                let known = match u.at_in {
                    Some(origin) => Some(origin),
                    None => Origin::left(hub, u.at, r.saved).await?,
                };
                refused_at.insert(r.task.clone(), At::of(u.at, known));
            }
        }
        let due = rows
            .into_iter()
            .filter(|r| !held.contains(&r.task))
            .filter(|r| {
                refused.is_none_or(|m| {
                    refused_task.as_ref() == Some(&r.task)
                        && r.unassigned
                            .as_ref()
                            .is_some_and(|u| u.admission == m.body["trigger"].as_u64())
                })
            })
            .filter(|r| match &r.pending {
                // A cut delivery of this same event left it.
                Some(step) => step.delivery().is(&at),
                None => {
                    let last = refused_at.get(&r.task);
                    last.is_none_or(|last| at.newer(last)) && r.eligible(&rules, !served(r))
                }
            });
        let mut due: Vec<_> = due.map(|r| (r, At::default())).collect();
        for (r, label) in &mut due {
            *label = r.label_place(hub).await?;
        }
        let order = ranks(due.iter().map(|(_, label)| *label));
        // An open step holds its place already. Finish it before the full
        // room ends the search below.
        let mut waiting: Vec<_> = due
            .into_iter()
            .map(|(r, label)| {
                let rank = order.iter().find(|(at, _)| at.is(&label));
                let lacks = |name: &str| !crate::tier::has_label(r.review.labels(), name);
                (
                    r.pending.is_none(),
                    lacks("priority"),
                    rules.priority(&r.task.repo),
                    lacks("bundle"),
                    rank.map(|(_, rank)| *rank),
                    r.task.clone(),
                )
            })
            .collect();
        waiting.sort();
        unmoved(hub, revision).await?;
        let reads = self.tuning.get().history_reads;
        for task in owed {
            let (mut j, rev) = Journal::load(hub, &self.reading, &task, None, reads).await?;
            let rev = rev.context("missing task pool")?;
            self.park(hub, &mut j, rev).await?;
        }
        let mut room = None;
        for (.., task) in waiting {
            if refused.is_none()
                && let Some(at_limit) =
                    boxed(|| self.still_waiting(hub, &doc, &task, trigger, &mut room)).await?
            {
                full |= at_limit;
                if at_limit && !causes {
                    break;
                }
                continue;
            }
            // A due retry no longer appears in held(). Its bind still
            // belongs to #3908 until the retry handler resolves it.
            if recovery && again::lists(&BIND, hub, &task).await? {
                continue;
            }
            // Loading and finishing a step can change the reservations
            // or end the shared reading.
            room = None;
            let (mut j, rev) = Journal::load(hub, &self.reading, &task, None, reads).await?;
            let mut rev = rev.context("missing task pool")?;
            let retry = j.row.pending.is_some();
            if recovery
                && j.row
                    .pending
                    .as_ref()
                    .is_some_and(|step| !step.delivery().is(&at))
            {
                // Another writer owns this bind. Only its own delivery or
                // existing retry handler may resolve it.
                continue;
            }
            let mut at_limit = false;
            if !retry {
                // An outstanding state wake, including a renewal recovered
                // by journal load, owns its offer (#5819).
                if recovery && j.row.awaits.is_some() {
                    // The row and the watch list are two durable writes.
                    crate::wake::set(hub, &task, On::Task, j.row.awaits).await?;
                    continue;
                }
                if recovery && (!j.row.wants_room || j.row.begun() || j.row.work.ended) {
                    continue;
                }
                if refused.is_none()
                    && let (Some(event), Some(last)) = (event, &j.row.resume)
                    && last.repeats(event, &doc)
                {
                    tried(&j.row);
                    continue;
                }
                let class = j.row.work.class;
                let before = j.row.short.is_some();
                let Some(in_hand) = Box::pin(self.admit(hub, &mut j, (at, true), class)).await?
                else {
                    tried(&j.row);
                    continue;
                };
                if event.is_some()
                    && j.row
                        .pending
                        .as_ref()
                        .is_some_and(|step| step.choice.is_ok())
                {
                    // No reservation has escaped. Give a concurrent withdrawal
                    // or rules edit a new reading on redelivery.
                    let docs = self
                        .reading
                        .slots(hub, &mut Snapshot::default())
                        .await?
                        .of(&task);
                    let [state] = docs.as_slice() else {
                        bail!("ambiguous task revision")
                    };
                    ensure!(
                        hub.doc_get(&state.name)
                            .await?
                            .is_some_and(|d| d.revision == state.revision)
                            && hub
                                .doc_get(RULES)
                                .await?
                                .is_some_and(|d| d.revision == doc.revision),
                        "task or rules changed during admission"
                    );
                    if refused.is_none() {
                        j.row.resume = Some(expected::Offer::new(&doc, hub.clock().now()));
                    }
                }
                let refused = j.row.pending.as_ref().filter(|s| s.choice.is_err());
                at_limit =
                    refused.is_some() && rules.tasks_in_hand.is_none_or(|limit| in_hand >= limit);
                // One that waits for something else now says so, or the owner
                // would not see that it needs them.
                let word = refused.and_then(|s| s.choice.as_ref().err()?.word());
                let told = word == j.row.parked;
                if let Some(step) = refused
                    && j.row.closing.replayed != trigger
                    && told
                {
                    // Its refusal is on record. Say nothing new, but keep what
                    // it waits for now.
                    let repo_full = step.choice.as_ref().err().and_then(|r| r.cause)
                        == Some(crate::Cause::RepoFull);
                    if before || j.row.short.is_some() || j.row.repo_full != repo_full {
                        j.row.repo_full = repo_full;
                        j.row.pending = None;
                        j.save(hub, Some(rev)).await?;
                    }
                    tried(&j.row);
                    full |= at_limit;
                    if at_limit && !causes {
                        break;
                    }
                    continue;
                }
                rev = j.save(hub, Some(rev)).await?;
                if j.row.pending.is_none() {
                    tried(&j.row);
                    crate::wake::set(hub, &task, On::Task, j.row.awaits).await?;
                    continue;
                }
            }
            let offer = Some(trigger);
            let done = self.try_finish(hub, &mut j, rev, retry, offer, trigger);
            if let Some((_, rev)) = done.await? {
                self.park(hub, &mut j, rev).await?;
                tried(&j.row);
            }
            crate::wake::set(hub, &task, On::Task, j.row.awaits).await?;
            full |= at_limit;
            if at_limit && !causes {
                break;
            }
        }
        // Without a place no allowance helps. The end that makes one offers it
        // to them all, so none of them waits for an account until then.
        if full {
            listed.extend(std::mem::take(&mut short).into_keys());
            for task in listed {
                let (mut j, rev) = Journal::load(hub, &self.reading, &task, None, reads).await?;
                if j.row.short.take().is_some() {
                    j.save(hub, rev).await?;
                }
            }
        }
        if refused.is_some() {
            if let Some(task) = refused_task.filter(|_| tried_refusal) {
                allowance::set(hub, &task, short.get(&task)).await?;
            }
            return Ok(());
        }
        short.extend(kept);
        allowance::replace(hub, &short).await
    }

    /// A park or a refused bind leaves the task waiting for a new offer.
    /// The row keeps only the last refusal, so check both published IDs.
    async fn offer_decided(hub: &dyn Hub, task: &Task, at: At) -> Result<bool> {
        let trigger = at.seq;
        let [own, before] = Step::offer_ids(at, task);
        for (id, rule) in [
            (own, "queue-assign"),
            (before, "queue-assign"),
            crate::wake::refused_offer(task, trigger),
        ] {
            let Some(m) = hub.fetch(&id).await? else {
                continue;
            };
            ensure!(
                m.env.sender == hub.identity()
                    && m.env.kind == "evt.coordinator.decision"
                    && m.env.v == 2
                    && m.env.about.as_ref().is_some_and(|a| {
                        a.repo.as_ref() == Some(&task.repo) && a.issue == Some(task.issue)
                    })
                    && m.body["rule"] == rule
                    && m.body["trigger"] == trigger,
                "decision id already used"
            );
            return Ok(true);
        }
        Ok(false)
    }

    /// Pick a worker for the task, if it is due one. Gives the tasks in hand,
    /// or None for an offer already decided on an earlier delivery.
    async fn admit(
        &self,
        hub: &dyn Hub,
        journal: &mut Journal,
        (at, freed): (At, bool),
        previous_class: Option<Complexity>,
    ) -> Result<Option<usize>> {
        let trigger = at.seq;
        // Room offers, state wakes and cleared workers all use a scoped ID.
        // Pending steps go straight to finish.
        if freed
            && (journal.row.replaced.iter().any(|old| old.is(&at))
                || Self::offer_decided(hub, &journal.row.task, at).await?)
        {
            return Ok(None);
        }
        loop {
            let mut snapshot = journal.taken(hub).await?;
            let unread = journal.unread(&snapshot);
            let row = &mut *journal.row;
            row.deferred = None;
            row.wants_room = false;
            row.awaits = None;
            row.short = None;
            // Label edits can arrive in pieces while the queue still shows
            // ready. A held task keeps its last complete class and its slot.
            if row.work.control.is_some() || snapshot.staffed().contains(&row.task) {
                row.work.class = row.work.class.or(previous_class);
            } else if let Some(unread) = unread {
                // The event is folded all the same. The next try offers the room.
                row.wants_room = true;
                self.read_later(hub, &row.task, trigger, &unread).await?;
            } else if row.work.class.is_some() || trigger > row.work.labels_at {
                // A skipped relabel before a turn end can restore the class.
                let step = self.ready(hub, row, (at, freed), &mut snapshot).await?;
                if step.as_ref().is_some_and(|s| s.choice.is_ok()) && !journal.fresh() {
                    self.reading.end();
                    continue;
                }
                let row = &mut *journal.row;
                row.pending = step;
                row.wants_room |= row.pending.as_ref().is_some_and(|s| s.choice.is_err());
                if let Some(step) = &row.pending
                    && let Ok(pick) = &step.choice
                {
                    let (worker, binding) = (step.worker.clone(), pick.binding.clone());
                    journal.reserve(&worker, &binding)?;
                }
            }
            return Ok(Some(snapshot.in_hand().len()));
        }
    }

    /// What this delivery says, with the message that says it: the first copy
    /// of its event, or each conflict between the two.
    async fn read(&self, hub: &dyn Hub, m: &Message) -> Result<Vec<(Message, Fact)>, Handled> {
        // A duplicate can arrive while the original delivery is set aside.
        // Resolve its first EVT place before ordering, dedup or publication.
        let original = match hub.fetch(&m.env.id).await {
            Ok(value) => value,
            Err(e) => return Err(Handled::Stuck(e.to_string())),
        };
        let inconsistent = || Err(Handled::Refused("inconsistent event identity".into()));
        let writes =
            |e: &Message| e.body["can_write"] == true || e.body["phase"] == "round-end-done";
        let m = match &original {
            Some(first)
                if first.place.seq <= m.place.seq
                    && crate::writers::authenticated(first)
                    && crate::writers::authenticated(m)
                    && (writes(first) || writes(m)) =>
            {
                // The retained ID can resolve before either delivery was
                // folded. A conflicting copy must invalidate the writer
                // even if the original has already been acknowledged. Mark
                // the task each copy claims writer evidence for, which may
                // differ from the task the other copy names.
                if first.body != m.body || crate::writers::fixed(first) != crate::writers::fixed(m)
                {
                    let mut tasks = Vec::new();
                    for copy in [first, m] {
                        if writes(copy)
                            && let Ok(Fact::Turn(task)) = fact(copy)
                            && !tasks.contains(&task)
                        {
                            tasks.push(task);
                        }
                    }
                    if tasks.is_empty() {
                        return inconsistent();
                    }
                    let conflict = |task| (m.clone(), Fact::WriterConflict(task));
                    return Ok(tasks.into_iter().map(conflict).collect());
                }
                first
            }
            // Two authenticated answers for one target under one EVT ID
            // contradict each other, in either delivery order. A copy with
            // the same fixed envelope and body is the original published
            // again, like an exact copy, and keeps the first place.
            Some(first)
                if first.place.seq <= m.place.seq
                    && (first.env != m.env || first.body != m.body)
                    && let (Ok(Fact::Receipt(task, one)), Ok(Fact::Receipt(again, other))) =
                        (fact(first), fact(m))
                    && task == again =>
            {
                if first.env.fixed() == m.env.fixed() && first.body == m.body {
                    first
                } else {
                    let signoff = [first, m]
                        .iter()
                        .any(|copy| copy.env.kind == "evt.roles.signoff");
                    let targets = vec![one.target(), other.target()];
                    let conflict = Fact::ReceiptConflict(task, signoff, targets);
                    return Ok(vec![(m.clone(), conflict)]);
                }
            }
            Some(first)
                if first.env != m.env
                    || first.body != m.body
                    || first.place.stream != m.place.stream
                    || first.place.seq > m.place.seq =>
            {
                return inconsistent();
            }
            Some(first) => first,
            None => m,
        };
        let mut fact = match fact(m) {
            Ok(Fact::Pull(mut o)) => {
                o.indexed = original.is_some();
                Fact::Pull(o)
            }
            Ok(f) => f,
            Err(e) => return Err(Handled::Refused(e.to_string())),
        };
        // Their order is told across a remade EVT.
        let origin = match &mut fact {
            Fact::Lander(a) => Some(&mut a.origin),
            Fact::Refusal(r) => Some(&mut r.origin),
            Fact::Receipt(_, seen) => Some(&mut seen.origin),
            Fact::Withheld(_, said) => Some(&mut said.origin),
            Fact::Pull(o) => Some(&mut o.origin),
            Fact::Said(_, said) => Some(&mut said.origin),
            Fact::Tested(_, run) => Some(&mut run.origin),
            _ => None,
        };
        if let Some(origin) = origin {
            let read = crate::evt::Origin::read(hub, m).await;
            *origin = Some(read.map_err(|e| Handled::Stuck(e.to_string()))?);
        }
        Ok(vec![(m.clone(), fact)])
    }

    /// The fact with its task, as far as one is proved, and what its PR
    /// brings to the task.
    async fn locate(
        &self,
        hub: &dyn Hub,
        m: &Message,
        fact: Fact,
    ) -> Result<Result<Found, &'static str>> {
        // Keep no copy of a refusal's text that is not masked and cut.
        let fact = match fact {
            Fact::Refusal(r) => Fact::Refusal(r.bound(self.tuning.get().lander_text_bytes)),
            Fact::Withheld(task, said) => {
                let kept = said.bound(self.tuning.get().round_evidence_bytes);
                Fact::Withheld(task, Box::new(kept))
            }
            fact => fact,
        };
        // The lander answers for a PR. Its task was proved first, or the
        // answer is kept until it is.
        let answered = match &fact {
            Fact::Lander(a) => {
                let keep = |r: &mut crate::refusal::Refusals| {
                    let status = matches!(a.what, crate::lander::What::Status(..));
                    let request = a.request.as_ref().filter(|_| status);
                    let asked = request.is_some_and(|id| r.asked(id, a.at()));
                    // What it says of the review counts once a step stands.
                    r.hear(a, None) | asked | r.dropped(a, None)
                };
                Some((
                    crate::pull::Observation::answered(hub, (&a.repo, a.pr), keep).await?,
                    a.issue,
                ))
            }
            Fact::Refusal(r) => {
                let keep = |kept: &mut crate::refusal::Refusals| {
                    kept.record(&m.env.id, r.clone(), None);
                    true
                };
                Some((
                    crate::pull::Observation::answered(hub, (&r.repo, r.pr), keep).await?,
                    r.issue,
                ))
            }
            Fact::Withheld(None, said) => {
                let target = said.target().context("missing PR")?;
                let id = &m.env.id;
                Some((
                    crate::pull::Observation::withheld(hub, target, id, said).await?,
                    None,
                ))
            }
            _ => None,
        };
        let task = match answered {
            Some((Some(task), Some(n))) if task.issue != n => {
                return Ok(Err("conflicting PR owner"));
            }
            Some((owner, _)) => owner,
            None => fact.task().cloned(),
        };
        let mut staged = None;
        let (fact, task) = match fact {
            Fact::Landed(l) => match Self::landed_task(hub, At::read(hub, m).await?, &l).await? {
                Ok(Some(task)) => (Fact::Closed(task.clone(), Some(l)), Some(task)),
                Ok(None) => (Fact::Other, None),
                Err(why) => return Ok(Err(why)),
            },
            Fact::Pull(o) => match o.stage(hub).await? {
                Ok(Some((task, with))) => {
                    staged = Some(with);
                    (Fact::Pull(o), Some(task))
                }
                Ok(None) => (Fact::Pull(o), None),
                Err(why) => return Ok(Err(why)),
            },
            fact => (fact, task),
        };
        Ok(Ok(Found { fact, task, staged }))
    }

    /// [`Self::handle_fact`] on the heap, as `boxed_routed` in `routing.rs`.
    fn boxed_handle_fact<'b>(
        &'b self,
        hub: &'b dyn Hub,
        m: &'b Message,
        fact: Fact,
    ) -> BoxFuture<'b, Result<Handled>> {
        Box::pin(self.handle_fact(hub, m, fact))
    }

    /// Keep in the row of each task that this event names, if there is one, that it
    /// had an event in the EVT that was there as it came. An event that is folded has
    /// done so.
    async fn note_unfolded(&self, hub: &dyn Hub, m: &Message) -> Result<()> {
        let Some(evt) = self.evt.filter(|_| !self.folded.load(Ordering::Relaxed)) else {
            return Ok(());
        };
        for task in named(m) {
            if self.kept.noted(&task, &evt) {
                continue;
            }
            let row = match beside::<Journal>(hub, KEY).await? {
                Some(journal) if journal.row.task == task => Some(journal.row),
                _ => {
                    let archive = beside::<Archive>(hub, &Row::key(&task)).await?;
                    archive.map(|archive| archive.row)
                }
            };
            if row.is_some_and(|row| !row.work.ended && !row.proofs.noted(&evt)) {
                let reads = self.tuning.get().history_reads;
                let (mut j, rev) = Journal::load(hub, &self.reading, &task, None, reads).await?;
                if j.row.proofs.note(Some(evt)) {
                    j.save(hub, rev).await?;
                }
            }
            self.kept.note(task, evt);
        }
        Ok(())
    }

    async fn handle_fact(&self, hub: &dyn Hub, m: &Message, fact: Fact) -> Result<Handled> {
        // Before anything picks an account by a reading from before this turn.
        if m.env.kind == "evt.bridge.turn" {
            boxed(|| allowance::ran_out(hub, &m.body)).await?;
            boxed(|| self.seat_failures(hub, m)).await?;
        }
        if m.env.kind == "evt.coordinator.decision"
            && m.env.sender == hub.identity()
            && m.body["state"] == "not-acted"
            && ((m.body["rule"] == expected::RECHECK && m.body["action"] == "again")
                || (m.body["rule"] == "queue-bind-refused" && m.body["action"] == "park"))
        {
            boxed(|| self.offer_room(hub, m.place.seq, true, Some(m))).await?;
            return Ok(Handled::Done);
        }
        if let Fact::Limited(worker) = &fact {
            boxed(|| self.move_worker(hub, worker, m.place.seq)).await?;
            return Ok(Handled::Done);
        }
        if m.env.kind == "evt.scheduler.tick" {
            boxed(|| expected::observe(hub, m)).await?;
            boxed(|| self.remind_controller(hub)).await?;
        }
        boxed(|| self.triage(hub, m)).await?;
        boxed(|| self.refill(hub, m)).await?;
        if let Fact::StepAgain(task) = &fact {
            boxed(|| self.step_again(hub, task, m.place.seq)).await?;
            return Ok(Handled::Done);
        }
        if let Fact::BindAgain(task) = &fact {
            // Another bind can have found the host silent since this wake. The
            // task then has a later one.
            if !again::held(&BIND, hub).await?.contains(task) {
                boxed(|| self.bind_again(hub, task, m.place.seq)).await?;
            }
            return Ok(Handled::Done);
        }
        if let Fact::Answered(task) = &fact {
            // Work in hand goes on, and a task that has yet to start takes its
            // turn among those that wait.
            boxed(|| self.route(hub, task, m.place.seq)).await?;
            boxed(|| self.fill_room(hub, m.place.seq, true)).await?;
            return Ok(Handled::Done);
        }
        if let Fact::Asked(task) = &fact {
            // The hold goes on record. If the task gives up its place, `handle`
            // offers the room.
            boxed(|| self.route(hub, task, m.place.seq)).await?;
            return Ok(Handled::Done);
        }
        if let Fact::HelperAsked(ask) = &fact {
            boxed(|| self.helper_asked(hub, m.place.seq, ask)).await?;
            return Ok(Handled::Done);
        }
        // A review that waits for the login alone is not listed, so the sign-in
        // itself offers the room. What usage still holds back is listed then.
        let back = match &fact {
            Fact::Reading(reading) => {
                if !allowance::heard(hub, reading, At::read(hub, m).await?).await? {
                    return Ok(Handled::Done);
                }
                true
            }
            fact => matches!(fact, Fact::Allowance),
        };
        if back {
            // A review of work in hand goes before a new task.
            boxed(|| self.route_reviews(hub, m.place.seq, None, None, None)).await?;
            boxed(|| self.fill_room(hub, m.place.seq, true)).await?;
            return Ok(Handled::Done);
        }
        let landed = m.env.kind == "evt.lander.landed";
        let names_main = landed
            || match &fact {
                Fact::Lander(a) => matches!(a.what, crate::lander::What::Status { .. }),
                Fact::Refusal(r) => r.main.is_some(),
                _ => false,
            };
        let mut main = if names_main {
            let Some(write) = boxed(|| routing::MainWrite::prepare(hub, m, &fact)).await? else {
                return Ok(Handled::Refused("contradictory train landing".into()));
            };
            Some(write)
        } else {
            None
        };
        let Found { fact, task, staged } = match boxed(|| self.locate(hub, m, fact)).await? {
            Ok(found) => found,
            Err(why) => return Ok(Handled::Refused(why.into())),
        };
        let rules = matches!(fact, Fact::Rules);
        if rules || names_main {
            let status = status::Status::of(&fact);
            if let Some(write) = &mut main {
                write.save(hub).await?;
            }
            let mut began = false;
            let mut current = None;
            let mut result = Handled::Done;
            // Release the landed task's reservations first so waiting
            // candidates see the newly available account on this event.
            if let Some(task) = &task {
                result = boxed(|| self.fold(hub, m, fact, task.clone(), None)).await?;
                // One that is refused can have finished the reading as well.
                let row = Row::newest(hub, task).await?;
                began = row.closing.replayed == m.place.seq;
                if !began && !matches!(result, Handled::Done) {
                    return Ok(result);
                }
                current = Some(row);
            }
            if !began
                && let (Some(status), Some(write)) = (status, &main)
                && !boxed(|| self.status_reviews(hub, status, current.as_deref(), write)).await?
            {
                return Ok(result);
            }
            drop(current);
            let repo = if let Some(write) = &mut main {
                Some(write.finish(hub).await?)
            } else {
                None
            };
            // Only an accepted train can offer its resulting main. MainWrite
            // has checked the entire remaining suffix and saved the tip.
            if landed
                && let Some(repo) = repo
                && !self.landing.followed(repo)
                && self.tuning.follow().get(repo).is_some_and(|f| f.enabled)
                && routing::newest_main(hub, repo)
                    .await?
                    .is_some_and(|(_, tip)| m.body["merge"]["resulting_main"] == tip)
            {
                follow::record(hub, repo, m).await?;
            }
            if let Some(task) = &task
                && (landed || began)
            {
                boxed(|| self.route(hub, task, m.place.seq)).await?;
            }
            // One that landed or began was routed above.
            let own = task.as_ref().filter(|_| !landed && !began);
            let closing = task.as_ref().filter(|_| landed);
            let repo = repo.filter(|_| closing.is_none());
            boxed(|| self.route_reviews(hub, m.place.seq, repo, closing, own)).await?;
            if let Some(write) = main {
                write.reviewed(hub).await?;
            }
            // An end makes room, and so can other rules.
            if rules || landed || began {
                boxed(|| self.offer_room(hub, m.place.seq, rules, rules.then_some(m))).await?;
            }
            return Ok(result);
        }
        let Some(task) = task else {
            return Ok(Handled::Done);
        };
        let seat = match &fact {
            Fact::Bound(_, seat) => Some(seat.clone()),
            _ => None,
        };
        let bound = seat.is_some();
        let opened = matches!(fact, Fact::Reopened(_));
        let answered = matches!(fact, Fact::Done(..));
        let receipt = matches!(fact, Fact::Receipt(..));
        let tested = matches!(fact, Fact::Tested(..));
        let result = boxed(|| self.fold(hub, m, fact, task.clone(), staged)).await?;
        // Any event of the task can finish the reading of a new lifetime.
        let (ended, began) = boxed(|| self.ended_or_began(hub, &task, m.place.seq)).await?;
        // It is only kept: the Ready that follows is what moves the task.
        if tested && !ended && !began {
            return Ok(result);
        }
        // The bridge wrote a bind that had no answer.
        if let Some(seat) = &seat
            && !began
            && again::lists(&BIND, hub, &task).await?
            && Row::newest(hub, &task).await?.binds_seat(seat)
        {
            boxed(|| self.bind_again(hub, &task, m.place.seq)).await?;
            return Ok(result);
        }
        if !began && (bound || !matches!(result, Handled::Done)) {
            // A refused bind ends the wait for the document all the same.
            if !bound && matches!(result, Handled::Refused(_)) {
                let reads = self.tuning.get().history_reads;
                let (j, _) = Journal::load(hub, &self.reading, &task, None, reads).await?;
                crate::wake::set(hub, &task, On::Task, j.row.awaits).await?;
            }
            return Ok(result);
        }
        boxed(|| self.route(hub, &task, m.place.seq)).await?;
        // An end without a landing frees the same accounts as one with it. The
        // row of a new lifetime no longer has the end of the one before. A
        // helper's finished ask frees its place on an account.
        if ended || began || answered {
            boxed(|| self.route_reviews(hub, m.place.seq, None, None, None)).await?;
        }
        // The review of a landed change held back the task's own author.
        let freed = receipt && {
            let row = Row::newest(hub, &task).await?;
            row.wants_room && !row.work.ended && row.routing.landed.is_none()
        };
        // A label of the new lifetime can have come before it began.
        if ended || opened || began || answered || freed {
            boxed(|| self.fill_room(hub, m.place.seq, false)).await?;
        }
        Ok(result)
    }

    /// Whether the task ended at this event, and whether this delivery read
    /// its new lifetime through. The row says so again to a redelivery.
    async fn ended_or_began(&self, hub: &dyn Hub, task: &Task, at: u64) -> Result<(bool, bool)> {
        let closing = Row::newest(hub, task).await?.closing;
        Ok((closing.ended_at(at), closing.replayed == at))
    }

    // The lander names the task where it knows it. A merge by the owner's
    // hand names its PR alone, whose proved binding then gives the task.
    async fn landed_task(
        hub: &dyn Hub,
        at: At,
        l: &crate::events::Landing,
    ) -> Result<Result<Option<Task>, &'static str>> {
        let proved = match l.pr {
            Some(pr) => crate::pull::Observation::landed(hub, (&l.repo, pr), at, l).await?,
            None => None,
        };
        if let (Some(named), Some(proved)) = (l.issue, &proved)
            && named != proved.issue
        {
            return Ok(Err("landing names another task than its PR"));
        }
        Ok(Ok(proved.or(l.issue.map(|issue| Task {
            repo: l.repo.clone(),
            issue,
        }))))
    }

    async fn fold(
        &self,
        hub: &dyn Hub,
        m: &Message,
        fact: Fact,
        task: Task,
        initial: Option<crate::pull::Staged>,
    ) -> Result<Handled> {
        let folded = self.boxed_fold_one(hub, m, fact, task.clone(), initial, false);
        match folded.await {
            // A reopened issue waits for the bind of its earlier lifetime.
            Err(e) => {
                self.bind_later(hub, &task, m.place.seq, e).await?;
                Ok(Handled::Done)
            }
            done => done,
        }
    }

    /// [`Self::fold_one`] on the heap. A replay holds one inside another.
    fn boxed_fold_one<'b>(
        &'b self,
        hub: &'b dyn Hub,
        m: &'b Message,
        fact: Fact,
        task: Task,
        initial: Option<crate::pull::Staged>,
        replay: bool,
    ) -> BoxFuture<'b, Result<Handled>> {
        Box::pin(self.fold_one(hub, m, fact, task, initial, replay))
    }

    /// With `replay`, of a lifetime that began before this event, only change
    /// the row: what was issued for it in the one before is not issued again.
    async fn fold_one(
        &self,
        hub: &dyn Hub,
        m: &Message,
        fact: Fact,
        task: Task,
        initial: Option<crate::pull::Staged>,
        replay: bool,
    ) -> Result<Handled> {
        self.folded.store(true, Ordering::Relaxed);
        let tuning = self.tuning.get();
        let trigger = m.place.seq;
        let load = async || {
            Journal::load(
                hub,
                &self.reading,
                &task,
                Some(trigger),
                tuning.history_reads,
            )
            .await
        };
        let (mut journal, mut revision) = load().await?;
        // A cut after a direct refusal can leave only its publication owed.
        if let Some(rev) = revision
            && journal.row.unassigned.as_ref().is_some_and(|u| !u.told)
        {
            revision = Some(self.park(hub, &mut journal, rev).await?);
        }
        if !replay && journal.row.closing.replay.is_some() {
            self.replay(hub, &task, trigger).await?;
            (journal, revision) = load().await?;
        }
        // A skipped delivery may still owe its publication. A later step
        // must never supersede an ID that the hub hasn't recorded.
        boxed(|| self.publish_owed(hub, &mut journal, &mut revision)).await?;
        // A skipped bind, or one with no answer, still reserves room. Only
        // its own redelivery or `bind_again` retries it, so unrelated tasks
        // and completions can proceed.
        // Another event can have its place in an EVT that was made again.
        let own = match journal.row.pending.as_ref().map(Step::delivery) {
            Some(delivery) if delivery.seq == trigger => delivery.is(&At::read(hub, m).await?),
            _ => false,
        };
        if own {
            // Fence a concurrent first refusal before another request can
            // be in flight. On replay the previous outcome is unknown.
            let revision = journal.save(hub, revision).await?;
            // A task can be offered the room of its own event. A wake's step
            // has a scope too, and is an offer only if a lifetime began there.
            let scoped = journal
                .row
                .pending
                .as_ref()
                .is_some_and(|p| p.scope.is_some());
            let woken = matches!(fact, Fact::Wake(_) | Fact::Cleared(_))
                && journal.row.closing.replayed != trigger;
            // The bind of a repeated request is not the event's own either.
            let resent = journal.row.pending.as_ref();
            let resent = resent.is_some_and(|p| p.resent.is_some());
            let offer = (resent || scoped && !woken).then_some(trigger);
            let done = self.try_finish(hub, &mut journal, revision, true, offer, trigger);
            let Some((outcome, revision)) = done.await? else {
                return Ok(Handled::Done);
            };
            if offer.is_some() {
                // The bind was refused, and not the event: the rest follows.
                self.park(hub, &mut journal, revision).await?;
                return Ok(Handled::Done);
            }
            return Ok(outcome);
        }
        if journal.row.work.ended {
            // Every event of an ended task takes up what its end still owes.
            let Some(mut rev) = revision else {
                return Ok(Handled::Done);
            };
            let at = At::read(hub, m).await?;
            let issue = &mut journal.row.review.issue_state;
            let newer = match fact {
                Fact::Closed(_, None) => issue.close(at, &m.body["closed_at"]),
                Fact::Reopened(_) => issue.open(at),
                _ => false,
            };
            match fact {
                Fact::Bound(_, seat) => self.late(hub, &mut journal, &mut rev, seat).await?,
                Fact::Seat(w) => self.late(hub, &mut journal, &mut rev, w.seat()).await?,
                Fact::Reopened(_) if journal.row.reopens() => {
                    self.reopen(hub, &mut journal, &mut rev, trigger).await?;
                    return Ok(Handled::Done);
                }
                Fact::Closed(_, Some(l))
                    if journal.row.corrects(&l) && journal.row.of_before(at, &l) =>
                {
                    journal.row.review.hold_former(at, l);
                    rev = journal.save(hub, Some(rev)).await?;
                }
                Fact::Closed(_, Some(l)) if journal.row.corrects(&l) => {
                    match journal.row.lands(hub, &l).await? {
                        Lands::Refused(why) => return Ok(Handled::Refused(why.into())),
                        Lands::Early => journal.row.review.hold(at, l),
                        Lands::Ends => journal.correct(hub, (at, at), l).await?,
                    }
                    rev = journal.save(hub, Some(rev)).await?;
                }
                Fact::Pull(o)
                    if journal.row.closing.unlanded() && journal.row.review.after_end(&o) =>
                {
                    journal.take_landings(hub, at).await?;
                    rev = journal.save(hub, Some(rev)).await?;
                }
                _ if newer => rev = journal.save(hub, Some(rev)).await?,
                _ => (),
            }
            if journal.row.reopens() {
                self.reopen(hub, &mut journal, &mut rev, trigger).await?;
            } else {
                self.close_out(hub, &mut journal, &mut rev).await?;
            }
            return Ok(Handled::Done);
        }
        // Keep the limits from before the load, even if a health check
        // refreshed them while we waited. The revision follows the last load.
        let live = (journal, revision, &tuning);
        Box::pin(self.fold_live(hub, m, fact, initial, replay, live)).await
    }

    /// `fold_one` of a task that has not ended. It has its own future, so that
    /// a reopened issue, whose events are folded inside that of its opening,
    /// does not hold this frame twice on one stack.
    async fn fold_live(
        &self,
        hub: &dyn Hub,
        m: &Message,
        fact: Fact,
        initial: Option<crate::pull::Staged>,
        replay: bool,
        (mut journal, mut revision, tuning): (Journal, Option<Revision>, &crate::Tuning),
    ) -> Result<Handled> {
        let task = journal.row.task.clone();
        let trigger = m.place.seq;
        let at = At::read(hub, m).await?;
        // On record at once, also if nothing else of this event is kept.
        let mut new = journal.row.proofs.note(self.evt);
        new |= journal.row.proofs.note(at.origin);
        if new && journal.row.saved.is_some() {
            revision = Some(journal.save(hub, revision).await?);
        }
        if let Fact::Bound(_, seat) = &fact {
            // The bridge wrote the bind of a step that had no answer.
            if let Some(rev) = revision
                && journal.row.binds_for_operator(seat)
            {
                let (_, rev) = self.resume(hub, &mut journal, rev, Some(trigger)).await?;
                self.park(hub, &mut journal, rev).await?;
            }
            return Ok(Handled::Done);
        }
        if journal.row.closing.stale(at, &fact) {
            return Ok(Handled::Done);
        }
        let row = &mut *journal.row;
        let previous_class = row.work.class;
        let shared = matches!(fact, Fact::WriterConflict(_));
        // Replays finish publication above. Never mint a second outcome
        // under an old trigger if the rules have changed in the meantime.
        let mut changed = false;
        let mut woken = false;
        let mut attempt = match fact {
            Fact::Seat(_) => {
                self.judge_or_keep(hub, row, m).await?;
                false
            }
            Fact::Refusal(refusal) => {
                if let Some(land) = &mut row.routing.land {
                    land.refused(&refusal);
                }
                let now = row.review.visit();
                row.refusals.record(&m.env.id, refusal, now.as_ref());
                false
            }
            Fact::Unserved(_, refusal) => {
                let why = self.unserved(hub, &mut journal, at, &refusal).await?;
                if let Some(why) = why {
                    return Ok(Handled::Refused(why.into()));
                }
                false
            }
            Fact::Receipt(_, proof) => {
                row.proofs
                    .record(&m.env.id, *proof, tuning.round_evidence_bytes);
                false
            }
            Fact::Withheld(_, said) => {
                row.proofs.withhold(&m.env.id, *said);
                false
            }
            Fact::Ready(_) => {
                match row.review.ready(m, at) {
                    Err(why) => {
                        journal.save(hub, revision).await?;
                        return Ok(Handled::Refused(why.into()));
                    }
                    Ok(false) => return Ok(Handled::Done),
                    Ok(true) => changed = true,
                };
                row.reports.retain(|r| !r.resolved_by_ready(at));
                if let Some(order) = self.told_before(hub, row, m, at).await? {
                    row.routing.repeat(at, order);
                }
                false
            }
            Fact::Pull(o) => {
                let mut staged = initial.context("missing staged PR")?;
                let pull = if row.closing.retires(Some(o.number)) {
                    let began = row.closing.began();
                    let Some(pull) = row.review.returns(hub, &o, began).await? else {
                        journal.save(hub, revision).await?;
                        return Ok(Handled::Done);
                    };
                    row.closing.retired.remove(&o.number);
                    pull
                } else if row.review.knows(o.number) {
                    staged.pull
                } else {
                    staged.date(hub, &task.repo).await?;
                    row.absorb(staged)
                };
                match row.review.observe(hub, &o, pull).await? {
                    Err(why) => {
                        // It can state the head of a landing all the same.
                        let landed = journal.take_landings(hub, at).await?;
                        if landed != Some(closing::Taken::Settled) {
                            journal.save(hub, revision).await?;
                            return Ok(Handled::Refused(why.into()));
                        }
                        changed = true;
                    }
                    Ok(false) => return Ok(Handled::Done),
                    Ok(true) => changed = true,
                };
                let row = &mut *journal.row;
                if !row.work.ended && row.review.over() {
                    row.reconcile_pulls(hub).await?;
                }
                if !row.work.ended && row.review.over() {
                    journal.end(hub, (at, at), None).await?;
                }
                false
            }
            Fact::WriterConflict(_) => {
                changed = row.review.writers.mark_conflict();
                false
            }
            Fact::ReceiptConflict(_, signoff, targets) => {
                row.proofs.mark_conflict(signoff, &targets);
                false
            }
            Fact::Turn(task) => {
                row.routing.complete_turn(m, at);
                row.routing.read_ended(m, at);
                changed = row.review.writers.record(m)?;
                let mut snapshot = Snapshot::default();
                snapshot.record_turn(&m.body)?;
                if let Some(history) = snapshot.tasks.remove(&task) {
                    row.work.writers.extend(history.writers);
                }
                self.judge_or_keep(hub, row, m).await?;
                let wait = row.deferred.as_ref();
                let completed = wait.is_some_and(|wait| wait.completed(m, at));
                if completed && let Some(step) = &mut row.pending {
                    step.complete(at);
                    row.deferred = None;
                    false
                } else {
                    completed
                }
            }
            Fact::Lander(a) => {
                // A drop names the queue's entry, not when it was asked for.
                if let Some(request) = &a.request
                    && matches!(a.what, crate::lander::What::Status(..))
                {
                    row.refusals.asked(request, a.at());
                }
                let now = row.review.visit();
                row.refusals.dropped(&a, now.as_ref());
                row.refusals.hear(&a, now.as_ref());
                row.routing.answered(&a);
                false
            }
            Fact::Closed(_, Some(landing)) if row.closing.retires(landing.pr) => {
                row.review.hold_former(at, landing);
                false
            }
            Fact::Closed(_, Some(landing)) if row.of_before(at, &landing) => {
                row.review.hold_former(at, landing);
                false
            }
            Fact::Closed(_, Some(landing)) => {
                match row.lands(hub, &landing).await? {
                    Lands::Refused(why) => return Ok(Handled::Refused(why.into())),
                    Lands::Early => {
                        row.review.hold(at, landing);
                        changed = true;
                    }
                    Lands::Ends => {
                        journal.end(hub, (at, at), Some(landing)).await?;
                    }
                }
                false
            }
            Fact::Closed(_, None) => {
                changed = row.review.issue_state.close(at, &m.body["closed_at"]);
                if row.review.over() {
                    changed |= row.reconcile_pulls(hub).await?;
                }
                if row.review.over() {
                    journal.end(hub, (at, at), None).await?;
                }
                false
            }
            Fact::Reopened(_) => {
                changed = row.review.issue_state.open(at);
                if !changed {
                    return Ok(Handled::Done);
                }
                false
            }
            Fact::Blocked(_) => {
                self.judge_or_keep(hub, row, m).await?;
                false
            }
            // It goes back to its worker, whose document has to show it bound.
            Fact::NotRun(work) if work.refused_change() => {
                self.judge_or_keep(hub, row, m).await?;
                false
            }
            Fact::NotRun(work) => {
                Box::pin(self.not_run(hub, row, at, *work)).await?;
                false
            }
            Fact::Tested(_, run) => {
                if routing::tested::keep(&mut row.routing.tested, *run) {
                    journal.save(hub, revision).await?;
                }
                return Ok(Handled::Done);
            }
            Fact::Said(_, said) => {
                row.routing.said(*said, tuning.escalation_bytes);
                false
            }
            Fact::Done(w, ask) => {
                journal.end_ask(&w, &ask);
                false
            }
            Fact::Labelled(_, _) if row.review.seen(&m.env.id) => {
                return Ok(Handled::Done);
            }
            Fact::Labelled(_, _) if !at.newer(&row.labelled()) => {
                row.review.issue(
                    &m.env.id,
                    serde_json::from_value(m.body["names"].clone())?,
                    false,
                );
                changed = true;
                false
            }
            Fact::Labelled(_, class) => {
                row.label(at, m.env.id.clone());
                row.work.risk = Requirement::risk(&serde_json::from_value::<Vec<String>>(
                    m.body["names"].clone(),
                )?);
                changed = true;
                row.review.issue(
                    &m.env.id,
                    serde_json::from_value(m.body["names"].clone())?,
                    true,
                );
                row.work.class = class;
                if let Some(step) = &mut row.pending {
                    // A label cannot displace the pending step or its wait.
                    // Keep the last complete class only for a possible write.
                    if step.choice.is_ok() {
                        step.incomplete_labels = class.is_none();
                        row.work.class = class.or(previous_class);
                    }
                    false
                } else {
                    true
                }
            }
            // Judge the covered history again and publish the step; route
            // below rechecks the task, head, rules and reservations. A task
            // that waited for its document is due its worker now.
            Fact::Wake(_) => {
                changed = true;
                woken = row.awaits.is_some() && row.pending.is_none();
                woken
            }
            // An implementor that was still to be cleared when the issue was
            // opened again can be bound now.
            Fact::Cleared(w) => {
                woken = w.role == "impl" && row.wants_room && row.pending.is_none();
                woken
            }
            // Nothing new is known. The route below tries the ask again.
            Fact::Again(_) => false,
            Fact::Rules
            | Fact::Limited(_)
            | Fact::Allowance
            | Fact::Reading(_)
            | Fact::HelperAsked(_)
            | Fact::Other
            | Fact::Landed(_)
            | Fact::Bound(..)
            | Fact::StepAgain(_)
            | Fact::BindAgain(_)
            | Fact::Answered(_)
            | Fact::Asked(_) => {
                return Ok(Handled::Done);
            }
        };
        changed |= journal.take_landings(hub, at).await?.is_some();
        if attempt && replay {
            // The room is offered once, when all is folded.
            journal.row.wants_room = true;
        } else if attempt {
            attempt = Box::pin(self.admit(hub, &mut journal, (at, woken), previous_class))
                .await?
                .is_some();
        }
        let row = &mut *journal.row;
        if (changed || attempt) && !replay && !row.work.ended && row.review.active() {
            let scope = shared.then(|| crate::review::scope(&task));
            row.review
                .refresh(&task, trigger, scope, &rules(hub).await?, &self.landing);
        }
        let mut revision = journal.save(hub, revision).await?;
        // Before anything below can end this delivery.
        if !replay {
            self.tell_controller(hub, &mut journal, &mut revision)
                .await?;
        }
        if journal
            .row
            .review
            .step
            .as_ref()
            .is_some_and(|step| step.trigger == trigger)
        {
            Self::publish_review(hub, &journal.row).await?;
        }
        if journal.row.work.ended {
            if journal.row.reopens() {
                self.reopen(hub, &mut journal, &mut revision, trigger)
                    .await?;
            } else {
                self.close_out(hub, &mut journal, &mut revision).await?;
            }
            return Ok(Handled::Done);
        }
        if journal
            .row
            .pending
            .as_ref()
            .is_some_and(|p| p.delivery().is(&at))
        {
            let done = self.try_finish(hub, &mut journal, revision, false, None, trigger);
            // With no answer the event is done, and the bind is tried again.
            return Ok(done.await?.map_or(Handled::Done, |(outcome, _)| outcome));
        }
        Ok(Handled::Done)
    }
}

#[async_trait]
impl Unit for Dispatch {
    async fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        let rules = rules(ctx.hub.as_ref()).await;
        let writers = match &rules {
            Ok(Rules {
                review: Some(policy),
                ..
            }) => match policy.writer_stages().as_slice() {
                [] => "off: a reviewer of the writer's family counts at no stage".into(),
                on => format!(
                    "on: a reviewer of the writer's family counts at {}",
                    on.join(", ")
                ),
            },
            _ => "off: no readable review policy".into(),
        };
        let starts = match &rules {
            Ok(r) if r.start_labels.is_empty() => "off: every task in the queue starts".into(),
            Ok(r) => r
                .start_labels
                .iter()
                .map(|(repo, labels)| format!("{repo}: {}", labels.join(", ")))
                .collect::<Vec<_>>()
                .join("; "),
            Err(_) => "unknown: no readable rules".into(),
        };
        let hub = ctx.hub.as_ref();
        let documents = Handling::new(self).seat_documents(hub).await;
        let not_run = crate::unrun::check(hub, rules.as_ref().ok(), &self.tuning.get()).await;
        let mut triage = triage::check(hub, rules.as_ref().ok()).await;
        let expected = expected::health(hub, &mut triage)
            .await
            .unwrap_or_else(|_| {
                Some(Check::warn(
                    "expected-work",
                    "unreadable work report",
                    "check the rules and hub",
                ))
            });
        let check = match &rules {
            Ok(r)
                if r.tasks_in_hand.is_some()
                    && r.mix
                        .iter()
                        .flat_map(|row| &row.models)
                        .all(|o| r.family(&o.model).is_ok())
                    && r.seat
                        .iter()
                        .filter_map(|s| s.model.as_deref())
                        .all(|model| r.family(model).is_ok()) =>
            {
                Check::ok("pool", "configured")
            }
            _ => Check::fail(
                "pool",
                "incomplete rules or model families",
                "check rules and coordinator settings",
            ),
        };
        let mut checks = vec![
            check,
            Check::ok("writer-family", writers),
            Check::ok("start-labels", starts),
            self.check_followed(),
            self.tuning.check(),
            crate::wake::check(ctx.hub.as_ref()).await,
            crate::again::check(&crate::again::LAND, ctx.hub.as_ref()).await,
            crate::again::check(&crate::again::STEP, ctx.hub.as_ref()).await,
            crate::again::check(&BIND, ctx.hub.as_ref()).await,
            documents,
            crate::again::check(&crate::again::RUN, ctx.hub.as_ref()).await,
            not_run,
            triage,
            refill::check(hub, rules.as_ref().ok()).await,
            Check::ok("nightly", "switched off"),
        ];
        if rules.as_ref().is_ok_and(|r| join::unreadable(&r.flow)) {
            checks.push(Check::warn(
                "flow",
                "unreadable flow row, using default join requirements where reached",
                "check flow selectors and join needs in the live rules",
            ));
        }
        checks.extend(expected);
        checks
    }
    async fn way(&self, ctx: &Ctx, req: &Message, ov: &Override) -> WayOutcome {
        self.tuning.refresh();
        Handling::new(self)
            .take_step(ctx.hub.as_ref(), req, ov)
            .await
    }
    async fn answer_or_later(
        &self,
        ctx: &Ctx,
        req: &Message,
        reply: Reply,
    ) -> Result<bool, HubError> {
        if crate::place::open(req, &reply) {
            return Ok(false);
        }
        self.answer(ctx, req, reply).await.map(|()| true)
    }
    async fn way_or_later(&self, ctx: &Ctx, req: &Message, ov: &Override) -> Option<WayOutcome> {
        if !crate::place::WAYS.contains(&ov.way.as_str()) {
            return Some(self.way(ctx, req, ov).await);
        }
        self.tuning.refresh();
        let reading = || Reading::new(&self.kept, self.tuning.get());
        let tries = self.tuning.get().step_tries;
        Box::pin(crate::place::way(ctx.hub.as_ref(), reading, req, tries)).await
    }
    async fn request(&self, ctx: &Ctx, req: &Message) -> Reply {
        self.tuning.refresh();
        if req.env.kind == crate::place::MOVE {
            let reading = || Reading::new(&self.kept, self.tuning.get());
            let tries = self.tuning.get().step_tries;
            return Box::pin(crate::place::request(ctx.hub.as_ref(), reading, req, tries)).await;
        }
        if req.env.kind == crate::ready_placement::REQUEST {
            return crate::ready_placement::answer(req, self.tuning.get());
        }
        if req.env.kind == "req.coordinator.review" {
            return Box::pin(Handling::new(self).take_review(ctx.hub.as_ref(), req)).await;
        }
        Box::pin(Handling::new(self).take_again(ctx.hub.as_ref(), req)).await
    }
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        self.tuning.refresh();
        let hub = ctx.hub.as_ref();
        let mut pass = Handling::new(self);
        // What a seat of no task says is of no use here.
        if m.env.kind != "evt.bridge.seat" || !named(m).is_empty() {
            pass.evt = match Origin::today(hub).await {
                Ok(evt) => Some(evt),
                Err(e) => return Handled::Stuck(e.to_string()),
            };
        }
        let seconds = self.tuning.get().seat_repeat_s;
        let done = match seats::says_now(hub, m, seconds, pass.evt).await {
            Ok(seats::Now::New) => Box::pin(pass.take(hub, m)).await,
            Ok(seats::Now::Again) => return Handled::Done,
            Ok(seats::Now::Aside) => Handled::Done,
            Err(e) => return Handled::Stuck(e.to_string()),
        };
        // Also of an event that is refused, or that no task's row is changed by.
        if !matches!(done, Handled::Stuck(_))
            && let Err(e) = Box::pin(pass.note_unfolded(hub, m)).await
        {
            return Handled::Stuck(e.to_string());
        }
        done
    }
}

impl Handling<'_> {
    async fn take(&self, hub: &dyn Hub, m: &Message) -> Handled {
        let facts = match self.read(hub, m).await {
            Ok(facts) => facts,
            Err(outcome) => return outcome,
        };
        for (m, fact) in facts {
            *self.given.lock().unwrap() = Some(m.clone());
            // Boxed, as each large step below it: a debug build must fit in
            // the stack of a test's thread.
            match self.boxed_handle_fact(hub, &m, fact).await {
                Ok(Handled::Done) => {
                    let left = match Box::pin(left_free(hub, &self.reading, &m)).await {
                        Ok(left) => left,
                        Err(e) => return Handled::Stuck(e.to_string()),
                    };
                    if (left != Left::Nothing || moved(&m))
                        && let Err(e) = Box::pin(self.fill_moved(hub, m.place.seq, left)).await
                    {
                        return Handled::Stuck(e.to_string());
                    }
                    if let Err(e) = seats::taken_up(hub, &m).await {
                        return Handled::Stuck(e.to_string());
                    }
                }
                Ok(outcome) => return outcome,
                Err(e) => return Handled::Stuck(e.to_string()),
            }
        }
        Handled::Done
    }
}
