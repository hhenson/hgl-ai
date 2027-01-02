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
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

mod asks;
mod claims;
mod documents;
mod ends;
mod fold;
mod group;
mod journal;
#[allow(unused_imports)]
pub use documents::NotInMix;
#[allow(unused_imports)]
use documents::*;
#[allow(unused_imports)]
pub(crate) use documents::{holding, places, rules};
#[allow(unused_imports)]
use fold::*;
#[allow(unused_imports)]
use room::*;
mod closing;
pub mod expected;
mod follow;
pub use follow::{Follow, watch_follow};
mod held;
mod helper;
mod join;
mod landing;
pub(crate) mod main_results;
mod reading;
mod record;
mod refill;
mod room;
mod routing;
mod seat_failures;
mod seats;
mod status;
mod step;
mod still;
mod touch;
mod triage;
mod waiting;
use closing::Lands;
use ends::Look;
pub(crate) use held::Questions;
pub(crate) use landing::DeadEnd;
pub use reading::{Judged, Kept};
pub(crate) use reading::{Reading, RulesAt, Text};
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
    fn bind_seconds(&self) -> u32 {
        self.tuning.bind_seconds(self.dispatch.bind_seconds)
    }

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

    /// Refresh `doc.coordinator.wait` for a task whose retry list changed without a
    /// subsequent `Journal::save`.
    pub(super) async fn sync_wait(&self, hub: &dyn Hub, task: &Task) -> Result<()> {
        self.sync_waits(hub, std::slice::from_ref(task)).await
    }

    /// Refresh `doc.coordinator.wait` for multiple tasks after a retry list change,
    /// invalidating the cached retry lists once for the whole batch.
    pub(super) async fn sync_waits(&self, hub: &dyn Hub, tasks: &[Task]) -> Result<()> {
        if tasks.is_empty() {
            return Ok(());
        }
        self.reading.invalidate_retries();
        for task in tasks {
            let row = match beside::<Journal>(hub, KEY).await? {
                Some(journal) if journal.row.task == *task => Some(journal.row),
                _ => beside::<Archive>(hub, &Row::key(task))
                    .await?
                    .map(|archive| archive.row),
            };
            if let Some(row) = row {
                crate::waiting::sync(hub, &self.reading, &row).await?;
            }
        }
        Ok(())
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
    /// Open tasks outside the pool, committed with the row and reservations.
    /// Older pools need one complete listing before they can supply this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open_archives: Option<BTreeSet<Task>>,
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
    /// What its load and its own saves saw of the mark for staged parts.
    #[serde(skip)]
    marked: crate::evidence::Marked,
}

#[derive(Serialize, Deserialize)]
struct ReservedAsk {
    worker: Worker,
    binding: Binding,
    ask: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Row {
    pub(crate) task: Task,
    pub(crate) work: Work,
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
    pub(crate) awaits: Option<u64>,
    // What usage held back when the task was last refused. Its reset then
    // tries the task again (allowance.rs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    short: Option<Short>,
    // What the last refusal on record says that the task waits for (#3886).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parked: Option<For>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) repo_full: bool,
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
    // What the implementor waits for, and what was told of its blocks (#7240).
    #[serde(default, skip_serializing_if = "crate::waits_for::Waits::is_empty")]
    waits: Box<crate::waits_for::Waits>,
    // The open questions to the owner that the last decision on them names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) questions: Vec<crate::question::Question>,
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
    // Live policy for all member-only refusals, including staged asks.
    #[serde(skip)]
    member_turn: bool,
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
            let saved = beside_dated::<Archive>(hub, &Self::key(task)).await?;
            Ok(saved.map_or_else(
                || Box::new(Self::new(task)),
                |(saved, at)| saved.row.saved(at),
            ))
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
            let found = crate::evidence::recover_marked::<Self>(hub, KEY).await?;
            let (mut journal, revision) = match found {
                Some((mut journal, revision, at, marked)) => {
                    journal.marked = marked;
                    journal.row = journal.row.saved(at);
                    loaded = reading.loaded(hub, Some((revision, &mut journal))).await?;
                    if journal.row.task != *task {
                        // Its copy is saved now, which tells less than the pool's time.
                        journal.row.date(hub).await?;
                        journal.row.archive(hub, revision).await?;
                        if let Some(open) = &mut journal.open_archives {
                            if !journal.row.work.ended {
                                open.insert(journal.row.task.clone());
                            }
                            open.remove(task);
                        }
                        journal.row = Row::read(hub, task).await?;
                    }
                    (journal, Some(revision))
                }
                None => {
                    loaded = reading.loaded(hub, None).await?;
                    let row = Row::read(hub, task).await?;
                    (
                        Self {
                            open_archives: None,
                            reservations: Vec::new(),
                            reserved_asks: Vec::new(),
                            row,
                            reading: Reading::default(),
                            loaded: 0,
                            judged: None,
                            held_by: None,
                            marked: Default::default(),
                        },
                        None,
                    )
                }
            };
            journal.reading = reading.clone();
            journal.loaded = loaded;
            journal.row.date(hub).await?;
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
            let saved = crate::evidence::save_marked(hub, KEY, rev, value, &self.marked).await?;
            self.reading.saved(rev, saved, row);
            crate::waiting::sync(hub, &self.reading, &self.row).await?;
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

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unreadable {}

impl Dispatch {
    /// The landing settings in force. The lander reads the file at each check,
    /// so a tier by older ones can be below the one that it asks for (#7249).
    fn landing_now(&self) -> crate::LandingSettings {
        self.tuning
            .landing()
            .unwrap_or_else(|| self.landing.clone())
    }

    /// An escalation goes to the one controller that the rules name. With none, or
    /// with two, it reaches nobody.
    fn check_controller(rules: Option<&Rules>) -> Check {
        const NAME: &str = "controller-seat";
        let Some(rules) = rules else {
            return Check::warn(NAME, "no readable rules", "check doc.rules.rules");
        };
        match control(rules, "controller") {
            Some(seat) => Check::ok(NAME, seat.written()),
            None => Check::fail(
                NAME,
                "the rules do not name exactly one controller seat, so an escalation reaches nobody",
                "give exactly one seat of the rules the role controller",
            ),
        }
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
        self.tuning.refresh_from(hub).await;
        let none = BTreeSet::new();
        Handling::new(self)
            .review_inputs(hub, &Look::all(), &none)
            .await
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
                        "evt.builder.built",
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
            // standing role are of v3. The designer's read is a v4 step.
            .override_versions(&[1, 2, 3, 4])
            .start(self)
            .await
    }
}

impl Handling<'_> {
    async fn review_inputs(
        &self,
        hub: &dyn Hub,
        look: &Look,
        still: &BTreeSet<Task>,
    ) -> Result<Vec<crate::ReviewDecision>> {
        let Some((rows, revision)) = self.reading.rows(hub).await? else {
            return Ok(Vec::new());
        };
        let main_waiters = if look.each() {
            BTreeSet::new()
        } else {
            self.reading.selected(&look.main_keys())
        };
        let rules = self.reading.rules(hub).await?;
        let rules = &rules.rules;
        let reads = self.tuning.get().history_reads;
        let mut open = Vec::new();
        for row in &rows {
            // A queued start without a review step cannot contribute an
            // input. Recover its writers when the task itself needs them.
            if row.review.step.is_none() || still.contains(&row.task) {
                continue;
            }
            // One that is due with nothing out has no order that says what it waits for.
            let due = || {
                row.routing.nothing_out() && {
                    self.kept.judges(|j| j.planned += 1);
                    let step = row.review.current(&row.task, rules, &self.landing);
                    step.is_some_and(|step| step.choice.is_ok())
                }
            };
            if !look.covers(row) && !main_waiters.contains(&row.task) && !(look.waiting && due()) {
                continue;
            }
            let mut review = row.review.clone();
            review.writers.recover(hub, &row.task, None, reads).await?;
            open.push((&row.task, review));
        }
        self.plan_reviews(hub, revision, open).await
    }

    /// Confirm the pool has not moved since `revision`, then plan and priority-order
    /// each recovered review step.
    async fn plan_reviews(
        &self,
        hub: &dyn Hub,
        revision: Revision,
        open: Vec<(&Task, crate::review::History)>,
    ) -> Result<Vec<crate::ReviewDecision>> {
        unmoved(hub, revision).await?;
        let rules = self.reading.rules(hub).await?;
        let rules = &rules.rules;
        let mut out = Vec::new();
        for (task, review) in open {
            self.kept.judges(|j| j.planned += 1);
            if let Some(step) = review.current(task, rules, &self.landing) {
                out.push(step);
            }
        }
        out.sort_by(|a, b| a.order(rules).cmp(&b.order(rules)));
        Ok(out)
    }

    /// Route each task in `tasks` (except `past`), skipping those held on an unanswered
    /// bind unless `own`. When `checked` is `Some`, record any task that saved a change
    /// without being in that set as a `touch-misses` entry.
    async fn route_tasks(
        &self,
        hub: &dyn Hub,
        trigger: u64,
        tasks: &[Task],
        (past, own): (Option<&Task>, Option<&Task>),
        mut inputs: BTreeMap<Task, still::Inputs>,
        checked: Option<&BTreeSet<Task>>,
    ) -> Result<()> {
        for task in tasks {
            if past == Some(task) {
                continue;
            }
            // Read for each: a route before this one can take a while.
            if own != Some(task) && again::held(&BIND, hub).await?.contains(task) {
                continue;
            }
            let before = if checked.is_some() {
                Some(self.reading.row(hub, task).await?)
            } else {
                None
            };
            let whole = Box::pin(self.route_whole(hub, task, trigger)).await?;
            if let (Some(before), Some(selected)) = (before, checked) {
                let after = self.reading.row(hub, task).await?;
                if !Arc::ptr_eq(&before, &after) && !selected.contains(task) {
                    self.kept.touch_miss(task.clone());
                }
            }
            if let Some(inputs) = inputs.remove(task).filter(|_| whole) {
                self.rests(hub, task, inputs).await?;
            }
        }
        Ok(())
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
            && !self.kept.has_record(hub, &step.id()).await?
        {
            j.row.review.recall(now);
            *rev = Some(j.save(hub, *rev).await?);
        }
        if self.on_record(hub, &j.row).await? {
            return Ok(());
        }
        ensure!(j.row.review.outrun(), DECISION_USED);
        *rev = Some(j.save(hub, *rev).await?);
        self.publish_review(hub, &j.row).await
    }

    async fn publish_review(&self, hub: &dyn Hub, row: &Row) -> Result<()> {
        ensure!(self.on_record(hub, row).await?, DECISION_USED);
        Ok(())
    }

    /// Publish the step, if nothing has its ID. False: the hub has another decision
    /// under it.
    async fn on_record(&self, hub: &dyn Hub, row: &Row) -> Result<bool> {
        let Some(step) = &row.review.step else {
            return Ok(true);
        };
        let event = step.decision_event();
        match self.kept.check_record(hub, &event, None).await? {
            record::Record::Same(_) => return Ok(true),
            record::Record::Other => return Ok(false),
            record::Record::Absent => (),
        }
        if !self.kept.publish(hub, event.clone()).await?.duplicate {
            return Ok(true);
        }
        match self.kept.check_record(hub, &event, None).await? {
            record::Record::Same(_) => Ok(true),
            record::Record::Other => Ok(false),
            record::Record::Absent => bail!("a review decision is not on record yet"),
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

    /// Route the reviews and pin corrections waiting on `keys`, in priority order,
    /// without walking every open row. Returns the tasks selected by `keys`.
    async fn route_waiters(
        &self,
        hub: &dyn Hub,
        trigger: u64,
        keys: &BTreeSet<touch::Key>,
        past: Option<&Task>,
        own: Option<&Task>,
    ) -> Result<BTreeSet<Task>> {
        if keys.is_empty() {
            return Ok(BTreeSet::new());
        }
        let Some((selected, revision)) = self.reading.waiters(hub, keys).await? else {
            return Ok(BTreeSet::new());
        };
        if selected.is_empty() {
            return Ok(selected);
        }
        let (still, inputs) = if keys.contains(&touch::Key::any_rule()) {
            self.still(hub, own).await?
        } else {
            Default::default()
        };
        let reads = self.tuning.get().history_reads;
        let mut open = Vec::new();
        let mut pins = Vec::new();
        for task in &selected {
            if past == Some(task) || still.contains(task) {
                continue;
            }
            let row = self.reading.row(hub, task).await?;
            if row.work.ended {
                continue;
            }
            if row.review.step.is_some() {
                let mut review = row.review.clone();
                review.writers.recover(hub, task, None, reads).await?;
                open.push((task, review));
            } else if row.has_pin_correction() {
                pins.push(task.clone());
            }
        }
        let mut tasks = Vec::new();
        if !open.is_empty() {
            let due = self.plan_reviews(hub, revision, open).await?;
            tasks.extend(due.into_iter().map(|input| input.task));
        }
        tasks.extend(pins);
        self.route_tasks(hub, trigger, &tasks, (None, own), inputs, None)
            .await?;
        Ok(selected)
    }

    /// Whether any selected task waits for room, a stopped retry, a followed
    /// repository or an untold refusal.
    async fn room_needed(&self, hub: &dyn Hub, tasks: &BTreeSet<Task>) -> Result<bool> {
        for task in tasks {
            let row = self.reading.row(hub, task).await?;
            if row.work.ended {
                continue;
            }
            if row.wants_room
                || row.stopped()
                || (row.followed && !self.landing.followed(&row.task.repo))
                || row.pending.is_some()
                || row.unassigned.as_ref().is_some_and(|u| !u.told)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Route the reviews that `look` covers, but not `past`. One whose bind had no
    /// answer waits for its next try, unless this event is its `own`. A look at each
    /// passes over those whose request is out and that nothing has changed for.
    async fn route_reviews(
        &self,
        hub: &dyn Hub,
        trigger: u64,
        look: Look,
        past: Option<&Task>,
        own: Option<&Task>,
    ) -> Result<()> {
        let (still, inputs) = if look.each() {
            self.still(hub, own).await?
        } else {
            Default::default()
        };
        let due = self.review_inputs(hub, &look, &still).await?;
        let selected = self.reading.selected(look.keys());
        let mut tasks: Vec<_> = due.into_iter().map(|input| input.task).collect();
        // A pushed pin can wait for the same account before it has any
        // review inputs. Offer it room before admitting a new task.
        if let Some((rows, _)) = self.reading.rows(hub).await? {
            for row in rows {
                if row.review.step.is_none() && row.has_pin_correction() && look.covers(&row) {
                    tasks.push(row.task.clone());
                }
            }
        }
        self.route_tasks(hub, trigger, &tasks, (past, own), inputs, Some(&selected))
            .await
    }
}

#[async_trait]
impl Unit for Dispatch {
    async fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        self.tuning.refresh_from(ctx.hub.as_ref()).await;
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
            Self::check_controller(rules.as_ref().ok()),
            self.check_followed(),
            self.tuning.check(),
            self.tuning.check_rules(self.bind_seconds),
            crate::wake::check(ctx.hub.as_ref()).await,
            crate::again::check(&crate::again::LAND, ctx.hub.as_ref()).await,
            crate::again::check(&crate::again::STEP, ctx.hub.as_ref()).await,
            crate::again::check(&BIND, ctx.hub.as_ref()).await,
            documents,
            self.kept.touch_check(),
            crate::again::check(&crate::again::RUN, ctx.hub.as_ref()).await,
            not_run,
            triage,
            refill::check(hub, rules.as_ref().ok()).await,
            Check::ok("nightly", "switched off"),
        ];
        match Handling::new(self).group_health(hub).await {
            Ok(Some(check)) => checks.push(check),
            Err(_) => checks.push(Check::warn(
                "group-conflict",
                "cannot check landing group waits",
                "check the pool and lander queue",
            )),
            Ok(None) => (),
        }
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
        self.tuning.refresh_from(ctx.hub.as_ref()).await;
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
        self.tuning.refresh_from(ctx.hub.as_ref()).await;
        let reading = || Reading::new(&self.kept, self.tuning.get());
        let tries = self.tuning.get().step_tries;
        Box::pin(crate::place::way(ctx.hub.as_ref(), reading, req, tries)).await
    }
    async fn request(&self, ctx: &Ctx, req: &Message) -> Reply {
        self.tuning.refresh_from(ctx.hub.as_ref()).await;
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
        // Of the builds that passed or failed, only those of a fixed main count here.
        if m.env.kind == "evt.builder.built" && m.env.v < 5 {
            return Handled::Done;
        }
        let hub = ctx.hub.as_ref();
        let seat = m.env.kind == "evt.bridge.seat";
        let mut seconds = 0;
        if seat {
            // Use the overlay from rules changes for the repeat filter. A
            // duplicate or irrelevant statement needs no extra document read,
            // but for the first one after a start.
            seconds = self.tuning.seat_repeat(hub).await;
        } else if m.env.kind == "evt.rules.changed" {
            self.tuning.rules_changed(hub).await;
        } else {
            self.tuning.refresh_from(hub).await;
        }
        let task = !seat || !named(m).is_empty();
        let evt = if task {
            match Origin::today(hub).await {
                Ok(evt) => Some(evt),
                Err(e) => return Handled::Stuck(e.to_string()),
            }
        } else {
            None
        };
        let now = match seats::says_now(hub, m, seconds, evt).await {
            Ok(now) => now,
            Err(e) => return Handled::Stuck(e.to_string()),
        };
        if matches!(now, seats::Now::Again) {
            return Handled::Done;
        }
        if seat && task && matches!(now, seats::Now::New) {
            self.tuning.refresh_from(hub).await;
        }
        let mut pass = Handling::new(self);
        pass.evt = evt;
        let done = match now {
            seats::Now::New => Box::pin(pass.take(hub, m)).await,
            seats::Now::Again | seats::Now::Aside => Handled::Done,
        };
        // Also of an event that is refused, or that no task's row is changed by.
        if !matches!(done, Handled::Stuck(_))
            && let Err(e) = Box::pin(pass.note_unfolded(hub, m)).await
        {
            return Handled::Stuck(e.to_string());
        }
        // Also after an event that freed nothing: the last end can have been refused.
        if !matches!(done, Handled::Stuck(_)) {
            let given = pass.given.lock().unwrap().as_ref().map(|m| m.place.seq);
            let at = given.unwrap_or(m.place.seq);
            // A copy has the place of its original in the row and in each ID. What waits
            // behind it is told from where it was delivered.
            if let Err(e) = Box::pin(pass.look_for_ends(hub, m.place.seq, at)).await {
                return Handled::Stuck(e.to_string());
            }
        }
        done
    }
}

#[cfg(test)]
mod touch_tests {
    use super::*;
    use serde_json::json;
    use touch::{Key, Waiters, rule_keys, touched};

    fn task(issue: u64) -> Task {
        Task {
            repo: "demo".into(),
            issue,
        }
    }

    fn login(host: &str, login: &str) -> Key {
        Key::Login(allowance::Login {
            host: host.into(),
            login: login.into(),
        })
    }

    #[test]
    fn waiters_are_added_removed_and_unioned_by_key() {
        let (one, two) = (task(1), task(2));
        let hand = BTreeSet::from([Key::Hand]);
        let main = BTreeSet::from([Key::Main("demo".into())]);
        let mut waiters = Waiters::default();
        waiters.put(&one, &BTreeSet::new(), &hand);
        waiters.put(&two, &BTreeSet::new(), &hand);
        waiters.put(&two, &hand, &main);
        assert_eq!(waiters.of(&hand), BTreeSet::from([one.clone()]));
        assert_eq!(waiters.of(&main), BTreeSet::from([two.clone()]));
        waiters.put(&one, &hand, &main);
        assert_eq!(waiters.of(&hand), BTreeSet::new());
        assert_eq!(waiters.of(&main), BTreeSet::from([one, two]));
    }

    #[test]
    fn a_row_names_its_open_waits() {
        let mut row = Row::new(&task(1));
        row.wants_room = true;
        row.repo_full = true;
        row.parked = Some(For::Hold);
        row.short = Some(allowance::Short {
            at: 1,
            spent: [allowance::Offered {
                account: "claude-a".into(),
                model: "model-a".into(),
            }]
            .into(),
            waiting: BTreeMap::new(),
        });
        row.waits.now = serde_json::from_value(json!({
            "waits_for":[{"issue":{"repo":"demo","issue":2}}],
            "since":"20270102T000000Z","said":{},"event":"e","first":"e",
            "role":"impl","prior_note":null
        }))
        .unwrap();
        let keys = row.waits();
        for key in [
            Key::any_rule(),
            Key::Fold(task(1)),
            Key::Hand,
            Key::Cap("demo".into()),
            Key::Rules("dispatch_hold".into()),
            login("", "claude-a"),
            Key::Item {
                repo: "demo".into(),
                number: 2,
            },
        ] {
            assert!(keys.contains(&key), "missing {key:?}");
        }
    }

    #[test]
    fn a_seat_touches_its_task_and_each_bound_host() {
        let mut message = Message::decode(
            include_str!("../../../contracts/bridge/evt.bridge.seat.v1.examples/ok/bound.json")
                .as_bytes(),
            Place::new("EVT", 1),
        )
        .unwrap();
        message.body = json!({"bindings":[{"host":"host-a"},{"host":"host-b"}]});
        let keys = touched(&message, &Fact::Seat(task(12).worker("impl")));
        assert!(keys.contains(&Key::Fold(task(12))));
        assert!(keys.contains(&Key::Host("host-a".into())));
        assert!(keys.contains(&Key::Host("host-b".into())));
    }

    #[test]
    fn known_rules_are_narrow_and_an_unknown_rule_touches_every_open_row() {
        let known = rule_keys(&["tasks_in_hand".into(), "fleet.open_prs.demo".into()]);
        assert_eq!(
            known,
            BTreeSet::from([
                Key::Hand,
                Key::Rules("tasks_in_hand".into()),
                Key::Cap("demo".into()),
            ])
        );
        assert_eq!(
            rule_keys(&["dispatch_hold".into()]),
            BTreeSet::from([Key::Hand, Key::Rules("dispatch_hold".into())])
        );
        assert_eq!(
            rule_keys(&["fleet.open_prs".into()]),
            BTreeSet::from([Key::Rules("fleet.open_prs".into()), Key::any_rule()])
        );
        assert_eq!(
            rule_keys(&["start_labels.demo".into()]),
            BTreeSet::from([Key::Rules("start_labels.demo".into())])
        );
        assert_eq!(
            rule_keys(&["start_labels".into()]),
            BTreeSet::from([Key::Rules("start_labels".into())])
        );
        assert_eq!(
            rule_keys(&["lander.hold_labels.demo".into()]),
            BTreeSet::from([Key::Rules("lander.hold_labels.demo".into())])
        );
        assert_eq!(
            rule_keys(&["lander.group_conflict.demo".into()]),
            BTreeSet::from([Key::Main("demo".into())])
        );
        assert_eq!(
            rule_keys(&["lander.group_conflict".into()]),
            BTreeSet::from([Key::any_rule()])
        );
        for ignored in [
            "builder.test_slots",
            "builder",
            "tester.run_slots",
            "state.history",
            "triage.repos",
            "refill.enabled",
            "expected_work",
            "standing",
            "lander.batch.demo",
            "lander.write_scoped",
            "fleet.builder_drains.linux",
            "coordinator.follow.demo",
        ] {
            assert!(
                rule_keys(&[ignored.into()]).is_empty(),
                "{ignored} should touch no task"
            );
        }
        assert_eq!(
            rule_keys(&["builder.test_slots".into(), "tasks_in_hand".into()]),
            BTreeSet::from([Key::Hand, Key::Rules("tasks_in_hand".into())])
        );
        assert_eq!(rule_keys(&[]), BTreeSet::from([Key::any_rule()]));
        assert_eq!(
            rule_keys(&["unknown_future_section.key".into()]),
            BTreeSet::from([Key::any_rule()])
        );
        let message = Message::decode(
            include_str!("../../../contracts/rules/evt.rules.changed.v1.examples/ok/set.json")
                .as_bytes(),
            Place::new("EVT", 1),
        )
        .unwrap();
        let fact = crate::events::fact(&message).unwrap();
        assert!(touched(&message, &fact).contains(&Key::any_rule()));
    }

    #[test]
    fn row_waits_cover_group_off_cap_signed_out_and_silent_host_reviews() {
        // Cause::Off when fleet.open_prs.<repo> == 0 leaves wants_room == true, repo_full == false.
        let mut off_row = Row::new(&task(1));
        off_row.wants_room = true;
        assert!(off_row.waits().contains(&Key::Cap("demo".into())));

        // A pending step or untold refusal with wants_room cleared keeps admission wait keys
        // so redelivery of a narrow rules change still selects it.
        let mut untold_row = Row::new(&task(5));
        untold_row.unassigned = Some(Unassigned {
            at: 1,
            at_in: None,
            why: "refused".into(),
            offered: true,
            admission: Some(1),
            told: false,
            review: false,
            turn: false,
        });
        for key in [
            Key::Hand,
            Key::Cap("demo".into()),
            Key::Rules("start_labels".into()),
            Key::Rules("start_labels.demo".into()),
        ] {
            assert!(untold_row.waits().contains(&key), "untold missing {key:?}");
        }
        untold_row.unassigned.as_mut().unwrap().told = true;
        assert!(!untold_row.waits().contains(&Key::Hand));

        // routing.group waits on its blocking member PR.
        let mut grouped = Row::new(&task(2));
        grouped.routing.group = Some(Box::new(
            serde_json::from_value(json!({
                "at": {"seq": 1},
                "member": {"pr": 55, "head": "a".repeat(40), "request": "req-1"},
                "released": false
            }))
            .unwrap(),
        ));
        assert!(grouped.waits().contains(&Key::Item {
            repo: "demo".into(),
            number: 55,
        }));

        // Review refused only by Cause::SignedOut or a silent host has escalate + missing + no review_short/refused_offers.
        let mut escalated = Row::new(&task(3));
        *escalated.routing = serde_json::from_value(json!({
            "review": {
                "id": "rev-1", "trigger": 1, "visit": 1, "revision": 1,
                "supersedes": null, "bind": false, "sent": true,
                "intent": {
                    "head": "a".repeat(40), "pr": 40, "action": "escalate",
                    "recipient": null, "reason": "signed-out or silent",
                    "missing": {"rule": "r", "path": "p", "stage": "s"},
                    "reviewer": null, "stamp": null, "answered": null
                }
            }
        }))
        .unwrap();
        // Healthy sent review on host-b / codex-b should not match host-a or unrelated allowance.
        let mut healthy = Row::new(&task(4));
        *healthy.routing = serde_json::from_value(json!({
            "review": {
                "id": "rev-2", "trigger": 1, "visit": 1, "revision": 1,
                "supersedes": null, "bind": true, "sent": true,
                "intent": {
                    "head": "b".repeat(40), "pr": 41, "action": "review",
                    "recipient": null, "reason": "ok",
                    "reviewer": [
                        {"repo": "demo", "issue": 4, "role": "review"},
                        {"number": 1, "host": "host-b", "account": "codex-b", "model": "m", "session": "s"}
                    ],
                    "stamp": null, "answered": null
                }
            }
        }))
        .unwrap();

        let mut waiters = Waiters::default();
        waiters.put(&task(3), &BTreeSet::new(), &escalated.waits());
        waiters.put(&task(4), &BTreeSet::new(), &healthy.waits());

        // Signed-in reading for host-a / claude-a selects escalated, not healthy.
        let reading = BTreeSet::from([login("host-a", "claude-a")]);
        assert_eq!(waiters.of(&reading), BTreeSet::from([task(3)]));
        // Allowance reset selects escalated, not healthy, and does not use Key::any_rule().
        let dummy = Message::decode(
            include_str!("../../../contracts/rules/evt.rules.changed.v1.examples/ok/set.json")
                .as_bytes(),
            Place::new("EVT", 1),
        )
        .unwrap();
        let allowance_keys = touched(&dummy, &Fact::Allowance);
        assert!(!allowance_keys.contains(&Key::any_rule()));
        assert_eq!(waiters.of(&allowance_keys), BTreeSet::from([task(3)]));
        // Silent host-a answering again selects escalated, not healthy on host-b.
        assert_eq!(
            waiters.of(&BTreeSet::from([Key::Host("host-a".into())])),
            BTreeSet::from([task(3)])
        );
    }

    #[test]
    fn touched_and_located_cover_hand_and_pr_only_landings() {
        let mut msg = Message::decode(
            include_str!("../../../contracts/bridge/evt.bridge.seat.v1.examples/ok/bound.json")
                .as_bytes(),
            Place::new("EVT", 1),
        )
        .unwrap();
        let landed_fact = Fact::Landed(crate::events::Landing {
            repo: "demo".into(),
            issue: None,
            pr: Some(40),
            head: "a".repeat(40),
            base: "b".repeat(40),
        });
        let mut keys = touched(&msg, &landed_fact);
        assert!(keys.contains(&Key::Hand));
        assert!(keys.contains(&Key::Cap("demo".into())));
        assert!(keys.contains(&Key::Main("demo".into())));
        assert!(keys.contains(&Key::Item {
            repo: "demo".into(),
            number: 40,
        }));
        // After locate() proves task demo#12 for a PR-only landing, located() adds Fold and Item(12).
        msg.env.kind = "evt.lander.landed".into();
        touch::located(
            &mut keys,
            &msg,
            &Fact::Closed(
                task(12),
                Some(crate::events::Landing {
                    repo: "demo".into(),
                    issue: None,
                    pr: Some(40),
                    head: "a".repeat(40),
                    base: "b".repeat(40),
                }),
            ),
            Some(&task(12)),
        );
        assert!(keys.contains(&Key::Fold(task(12))));
        assert!(keys.contains(&Key::Item {
            repo: "demo".into(),
            number: 12,
        }));

        // Closed without landing, Answered, Asked, and moved Bound all emit Key::Hand.
        for f in [
            Fact::Closed(task(12), None),
            Fact::Answered(task(12)),
            Fact::Asked(task(12)),
        ] {
            assert!(touched(&msg, &f).contains(&Key::Hand));
        }
        msg.env.kind = "evt.bridge.seat".into();
        msg.body = json!({
            "state": "bound",
            "host": "host-a",
            "seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12},
            "binding": {"number": 2, "host": "host-a"}
        });
        let bound_keys = touched(&msg, &Fact::Bound(task(12), task(12).worker("impl").seat()));
        assert!(bound_keys.contains(&Key::Hand));
        assert!(bound_keys.contains(&Key::Host("host-a".into())));
    }

    #[test]
    fn row_waits_for_main_only_when_main_can_change_its_route() {
        let head = "a".repeat(40);
        let main = "b".repeat(40);
        let with_visit = |mergeable: Option<bool>| {
            let mut row = Row::new(&task(12));
            let mut review = serde_json::to_value(crate::review::History::default()).unwrap();
            review["step"] = json!({
                "task": {"repo": "demo", "issue": 12},
                "trigger": 1,
                "head": head,
                "pr": 40,
                "choice": {"Err": "waiting"}
            });
            review["pull"] = json!({
                "number": 40,
                "closed": false,
                "seen": [],
                "timeline": {
                    "1": {
                        "head": head,
                        "issue": 12,
                        "change": {"Open": {"compared": true, "push": null}},
                        "mergeable": mergeable
                    },
                    "2": {
                        "head": head,
                        "issue": 12,
                        "change": {"Read": false}
                    }
                },
                "files": {},
                "risk_high": false
            });
            row.review = serde_json::from_value(review).unwrap();
            row
        };

        // An open review without receipts, refusals, land step or forge conflict
        // waits on lander.hold_labels.demo, not Key::Main("demo").
        let plain = with_visit(None);
        let plain_keys = plain.waits();
        assert!(!plain_keys.contains(&Key::Main("demo".into())));
        assert!(plain_keys.contains(&Key::Rules("lander.hold_labels.demo".into())));

        // A queued land step without receipts/refusals/conflict does not wait on main.
        let mut queued_land = with_visit(None);
        queued_land.routing.land = Some(
            serde_json::from_value(json!({
                "id": "land-1", "trigger": 1, "visit": 1, "pr": 40, "head": head,
                "revision": 1, "reason": "ok", "supersedes": null, "request": "req-1",
                "entry": "req-1", "prior": null, "denied_at": 0, "wrote": [],
                "status": [0, null], "state": "Queued"
            }))
            .unwrap(),
        );
        assert!(!queued_land.waits().contains(&Key::Main("demo".into())));

        // A denied land step waits on main.
        let mut denied_land = with_visit(None);
        denied_land.routing.land = Some(
            serde_json::from_value(json!({
                "id": "land-1", "trigger": 1, "visit": 1, "pr": 40, "head": head,
                "revision": 1, "reason": "ok", "supersedes": null, "request": "req-1",
                "entry": null, "prior": null, "denied_at": 0, "wrote": [],
                "status": [0, null],
                "state": {"Denied": {"seq": 5, "main": main, "reason": "busy"}}
            }))
            .unwrap(),
        );
        assert!(denied_land.waits().contains(&Key::Main("demo".into())));

        // An unmergeable PR waits on main.
        let unmergeable = with_visit(Some(false));
        assert!(unmergeable.waits().contains(&Key::Main("demo".into())));

        // A worker review receipt on the PR waits on main; an architect signoff alone does not.
        let with_proof = |id: &str, reviewer: Value| {
            let mut row = with_visit(None);
            let mut proofs = serde_json::to_value(crate::proof::Proofs::default()).unwrap();
            proofs["seen"][id] = json!({
                "seq": 5, "sender": "bridge.host-b", "pr": 40, "head": head, "main": main,
                "reviewer": reviewer,
                "original": format!("orig-{id}"), "model": "m", "family": "f",
                "effort": null, "account": "codex-b", "request": 1,
                "verdict": "clean", "evidence": "ok", "base": null
            });
            row.proofs = serde_json::from_value(proofs).unwrap();
            row
        };
        let with_signoff = with_proof("sig-1", json!({"kind": "control", "name": "arch"}));
        assert!(!with_signoff.waits().contains(&Key::Main("demo".into())));

        let with_receipt = with_proof(
            "rec-1",
            json!({"kind": "worker", "role": "review", "repo": "demo", "issue": 12}),
        );
        assert!(with_receipt.waits().contains(&Key::Main("demo".into())));

        // An ended refusal at this visit waits on main.
        let mut with_refusal = with_visit(None);
        with_refusal.refusals = serde_json::from_value(json!({
            "ended": {
                "ref-1": {
                    "repo": "demo", "pr": 40, "issue": 12, "head": head, "seq": 5,
                    "request": "req-1", "failure": "blocked", "kind": "WAIT",
                    "retry": false, "main": main, "line": "wait", "ids": []
                }
            },
            "asked": {"req-1": 5}
        }))
        .unwrap();
        assert!(with_refusal.waits().contains(&Key::Main("demo".into())));
    }
}
