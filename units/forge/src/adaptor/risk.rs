//! The two retained documents of each open pull request: its risk,
//! `doc.forge.risk.*` (contracts/forge/doc.forge.risk.v2), and the owner's
//! review, `doc.forge.owner-review.*`. Each has its own queue, with one worker
//! that makes every attempt: it writes `refreshing`, reads the forge, and commits
//! what it read at that revision. A document is current only after that second write.
use super::{ForgejoForge, Ingress, figures::Source, read::pause, read::transient_lookup, ready};
use crate::MAX_JSON;
use chrono::SecondsFormat;
pub(super) use evidence::closes;
use evidence::{Evidence, IssueRef, Seen, Visit};
use hgl_ai_kit::hub::{nats::MAX_DOC_BYTES, new_id};
use hgl_ai_kit::{Check, Hub, HubError, Revision, Time, key_token};
use memory::{Memory, Sighting};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, oneshot};

mod evidence;
mod figures;
mod memory;
mod owner;
mod request;
pub use figures::Figures;
pub(super) use request::{REFRESHED, Waiting, answer};

const HUB: &str = "the hub could not be read or written";
// Both are the contract's: a result leaves this much for the next
// `refreshing`, which names at most so many requests. The figures can only be
// smaller, so any document can still be marked `refreshing`.
const ROOM: usize = 16 << 10;
const MAX_ASKS: usize = 64;

/// A pull request: the repository's bare name and the number.
type Target = (String, u64);

/// Every issue and pull request that a risk document watches, by the full names
/// of their repositories. The receiver reads the same ones (#7131).
#[cfg(target_os = "linux")]
pub(crate) fn watched(doc: &Value) -> impl Iterator<Item = Target> {
    let known = memory::known(doc).into_iter();
    known.map(|issue| (issue.full_repo, issue.number))
}

/// The lander's refusal states this as it is, beside the labels in an order of
/// its own. So it says where the one label is found.
pub(crate) const UNACCOUNTED: &str = "the history does not account for a label that was seen here, the first \
    of this subject in seen.labels of doc.forge.risk. \
    The owner has to add and remove that label again on the forge";

/// The writer puts the unexplained label first among its subject's rows.
/// Only a committed read has that order. A webhook can rewrite it afterwards.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn missing_label(doc: &Value) -> Option<String> {
    if doc["state"] != "read" {
        return None;
    }
    let subject = doc["read"]["subjects"]
        .as_array()?
        .iter()
        .find(|s| s["transitions"]["reason"] == UNACCOUNTED)?;
    let row = doc["seen"]["labels"]
        .as_array()?
        .iter()
        .find(|r| r["full_repo"] == subject["full_repo"] && r["number"] == subject["number"])?;
    Some(format!(
        "PR #{} has incomplete risk history for label {} on {}#{}. Have the owner add and remove the label again on the forge",
        doc["pr"],
        row["label"],
        row["full_repo"].as_str()?,
        row["number"]
    ))
}

/// Which of the documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Risk,
    OwnerReview,
}

impl Kind {
    /// The document that this request asks for.
    pub fn of(request: &str) -> Option<Self> {
        let mut all = [Self::Risk, Self::OwnerReview].into_iter();
        all.find(|kind| kind.request() == request)
    }

    pub fn request(self) -> &'static str {
        match self {
            Self::Risk => "req.forge.refresh-risk",
            Self::OwnerReview => "req.forge.refresh-owner-review",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Risk => "doc.forge.risk.",
            Self::OwnerReview => "doc.forge.owner-review.",
        }
    }

    fn name(self, target: &Target) -> Result<String, HubError> {
        let repo = key_token(&target.0).map_err(HubError::Invalid)?;
        Ok(format!("{}{repo}.{}", self.prefix(), target.1))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Cause {
    Bound,
    Event,
    Asked,
    Reconcile,
    Start,
}

impl Cause {
    fn as_str(self) -> &'static str {
        match self {
            Self::Bound => "bound",
            Self::Event => "event",
            Self::Asked => "asked",
            Self::Reconcile => "reconcile",
            Self::Start => "start",
        }
    }
}

/// What the attempt that answers a request came to.
#[derive(Debug, Clone, PartialEq)]
enum Answered {
    Done { revision: Revision, refresh: String },
    Refused(&'static str),
}

/// A request that the next attempt answers.
struct Ask {
    id: String,
    /// The stay that the asker judges, and where to answer it. An explicit
    /// `read` names neither.
    asker: Option<(String, Visit, oneshot::Sender<Answered>)>,
}

impl Ask {
    /// Whether somebody still waits for the answer. An explicit `read` always counts.
    fn waits(&self) -> bool {
        let asker = self.asker.as_ref();
        asker.is_none_or(|(_, _, reply)| !reply.is_closed())
    }

    fn refuse(self, why: &'static str) {
        if let Some((_, _, reply)) = self.asker {
            // The asker may have stopped waiting.
            let _ = reply.send(Answered::Refused(why));
        }
    }
}

#[derive(Default)]
struct Entry {
    causes: BTreeSet<Cause>,
    asks: VecDeque<Ask>,
    /// Its place among those that are due.
    order: u64,
    after: Option<Time>,
    running: bool,
    /// Events about to be published, or a binding about to be saved. No attempt
    /// begins or ends well meanwhile.
    held: usize,
    /// Issues that changed during the attempt that runs.
    touched: BTreeSet<IssueRef>,
    /// The issues whose change makes the document old. None: any can.
    subjects: Option<BTreeSet<IssueRef>>,
    /// The issues that the document names, or that the attempt found. An event
    /// that shows a label on one of them is remembered.
    known: BTreeSet<IssueRef>,
    /// Labels that events showed during an attempt on issues that it had not
    /// found. They stay until an attempt finds the issue or the whole set. No
    /// document names the issue yet, so none has them: a stop loses them.
    passed: BTreeSet<(IssueRef, String)>,
    trouble: Option<&'static str>,
    /// The last result that says what the owner decided.
    decided: Option<Value>,
}

impl Entry {
    fn due(&self) -> bool {
        !self.causes.is_empty() || !self.asks.is_empty()
    }

    // Drop the requests that nobody waits for. An attempt for one can have left
    // the document `refreshing`, so another is made, with no priority.
    fn expire(&mut self) {
        let before = self.asks.len();
        self.asks.retain(Ask::waits);
        if self.asks.len() < before && !self.due() {
            self.causes.insert(Cause::Reconcile);
        }
    }
}

/// A binding that is about to be saved, or whose save did not end well.
struct Doubt {
    /// The task before it.
    old: Option<u64>,
    /// Which try to save it this is.
    turn: u64,
}

#[derive(Default)]
struct State {
    entries: BTreeMap<Target, Entry>,
    /// The issue of each pull request that has a verified binding, also of one
    /// that is closed and has no document.
    bound: BTreeMap<Target, u64>,
    /// Those of `bound` that the hub may not have. Under no fence, the next
    /// attempt asks the hub.
    doubts: BTreeMap<Target, Doubt>,
    /// The issues that have an event on its way to the hub.
    coming: Vec<IssueRef>,
    order: u64,
}

impl State {
    fn entry(&mut self, target: &Target) -> &mut Entry {
        self.order += 1;
        let order = self.order;
        let entry = self.entries.entry(target.clone()).or_default();
        if !entry.due() {
            entry.order = order;
        }
        entry
    }

    // An attempt that runs may have passed what changed. Until one ends well,
    // any issue can be a subject.
    fn changed(&mut self, issue: &IssueRef) {
        let mut due = Vec::new();
        for (target, entry) in &mut self.entries {
            if entry.running {
                entry.touched.insert(issue.clone());
            } else if entry.subjects.as_ref().is_none_or(|s| s.contains(issue)) {
                due.push(target.clone());
            }
        }
        for target in due {
            self.entry(&target).causes.insert(Cause::Event);
        }
    }
}

/// What an event is about.
#[derive(Clone, Copy)]
pub(super) enum Subject {
    Pull(u64),
    /// A comment or a review: what it says can name a closing issue.
    Text(u64),
    Issue(u64),
}

/// While this is held, no result is committed for its documents, and each is
/// `refreshing`. The attempt that takes the change in comes after it.
pub(super) struct Fence<'a> {
    queue: &'a Queue,
    targets: Vec<Target>,
    issue: Option<IssueRef>,
    cause: Cause,
}

impl Fence<'_> {
    async fn write(&self, hub: &dyn Hub, sighting: &Sighting) -> Result<(), HubError> {
        for target in &self.targets {
            keep(
                hub,
                self.queue.kind,
                target,
                sighting,
                Some(self.cause),
                None,
                &mut None,
            )
            .await?;
        }
        Ok(())
    }

    /// The hub has the binding that this fence is for. Without this, the next
    /// attempt looks whether it has.
    pub fn saved(self) {
        let mut state = self.queue.state.lock().unwrap();
        for target in &self.targets {
            state.doubts.remove(target);
        }
        // The end of the fence takes the lock again.
        drop(state);
    }
}

impl Drop for Fence<'_> {
    fn drop(&mut self) {
        let mut state = self.queue.state.lock().unwrap();
        for target in &self.targets {
            let entry = state.entry(target);
            entry.held -= 1;
            entry.causes.insert(self.cause);
        }
        if let Some(issue) = &self.issue {
            if let Some(at) = state.coming.iter().position(|i| i == issue) {
                state.coming.swap_remove(at);
            }
            state.changed(issue);
        }
        drop(state);
        self.queue.wake();
    }
}

/// What is due, in memory. A stop loses it: the start makes an attempt for
/// every open pull request and every document that is there.
pub(super) struct Queue {
    kind: Kind,
    /// The full name of each configured repository.
    full: BTreeMap<String, String>,
    pub(in crate::adaptor) figures: Source<Figures>,
    state: Mutex<State>,
    wake: Notify,
    #[cfg(test)]
    moved: tokio::sync::watch::Sender<()>,
    /// How often the worker found nothing that it can do now.
    #[cfg(test)]
    pub waits: tokio::sync::watch::Sender<usize>,
}

/// What one attempt is for, and the task that it reads.
struct Taken {
    causes: BTreeSet<Cause>,
    asks: Vec<Ask>,
    task: Option<u64>,
}

enum Next {
    Run(Target),
    Wait(Option<Time>),
}

enum Outcome {
    Read {
        evidence: Box<Evidence>,
        revision: Revision,
        refresh: String,
    },
    TooLarge(Box<Evidence>),
    /// The forge says that the pull request is closed. With a task, the document stays until the
    /// task is over too.
    Gone {
        waits_for: Option<IssueRef>,
    },
    /// The pull request or the document moved.
    Again,
    Failed(&'static str),
}

/// The fences of one change, each for the documents of one kind.
pub(super) struct Fences<'a>([Option<Fence<'a>>; 2]);

impl Fences<'_> {
    /// The hub has the binding that these are for.
    pub fn saved(self) {
        self.0.into_iter().flatten().for_each(Fence::saved);
    }
}

pub(super) struct Documents {
    pub risk: Queue,
    pub review: Queue,
}

impl Documents {
    /// Both go by the figures of `[forge.risk]`.
    pub fn new(
        repos: &BTreeMap<String, ForgejoForge>,
        figures: Figures,
        file: Option<std::path::PathBuf>,
    ) -> Self {
        Self {
            risk: Queue::new(Kind::Risk, repos, figures, file.clone()),
            review: Queue::new(Kind::OwnerReview, repos, figures, file),
        }
    }

    fn queue(&self, kind: Kind) -> &Queue {
        match kind {
            Kind::Risk => &self.risk,
            Kind::OwnerReview => &self.review,
        }
    }

    fn all(&self) -> [&Queue; 2] {
        [&self.risk, &self.review]
    }

    /// The wait after a kept answer of either kind could not be removed.
    pub fn kept_retry_s(&self) -> u32 {
        self.risk.figures.now().0.kept_retry_s
    }

    /// The scan at the start found this pull request open.
    pub fn found_open(&self, repo: &str, pr: u64) {
        for queue in self.all() {
            queue.found_open(repo, pr);
        }
    }

    /// An explicit `read` of the pull request, under the override's id.
    pub fn read_asked(&self, repo: &str, pr: u64, id: &str) {
        for queue in self.all() {
            queue.read_asked(repo, pr, id);
        }
    }

    /// As [`Queue::before`]. `decides`: the owner's review can be another one now.
    pub async fn before(
        &self,
        hub: &dyn Hub,
        repo: &str,
        about: Subject,
        names: &[Value],
        decides: bool,
    ) -> Result<Fences<'_>, HubError> {
        let risk = self.risk.before(hub, repo, about, names).await?;
        // The document of a closed pull request goes when its task is over.
        let review = if decides || matches!(about, Subject::Issue(_)) {
            self.review.before(hub, repo, about, &[]).await?
        } else {
            None
        };
        Ok(Fences([risk, review]))
    }

    /// As [`Queue::bind`].
    pub async fn bind(
        &self,
        hub: &dyn Hub,
        repo: &str,
        pr: u64,
        issue: u64,
    ) -> Result<Fences<'_>, HubError> {
        let risk = self.risk.bind(hub, repo, pr, issue).await?;
        let review = self.review.bind(hub, repo, pr, issue).await?;
        Ok(Fences([risk, review]))
    }
}

impl Queue {
    fn new(
        kind: Kind,
        repos: &BTreeMap<String, ForgejoForge>,
        figures: Figures,
        file: Option<std::path::PathBuf>,
    ) -> Self {
        Self {
            kind,
            full: repos
                .iter()
                .map(|(full, r)| (r.repo.clone(), full.clone()))
                .collect(),
            figures: Source::new(figures, file, |cfg| cfg.risk.valid()),
            state: Mutex::default(),
            wake: Notify::new(),
            #[cfg(test)]
            moved: Default::default(),
            #[cfg(test)]
            waits: Default::default(),
        }
    }

    /// The issue of the pull request's binding, which can still be on its way
    /// to the hub.
    pub fn task(&self, repo: &str, pr: u64) -> Option<u64> {
        let state = self.state.lock().unwrap();
        state.bound.get(&(repo.to_owned(), pr)).copied()
    }

    fn wake(&self) {
        self.wake.notify_one();
        #[cfg(test)]
        self.moved.send_replace(());
    }

    fn due(&self, target: &Target, cause: Cause) {
        self.state
            .lock()
            .unwrap()
            .entry(target)
            .causes
            .insert(cause);
        self.wake();
    }

    /// The scan at the start found this pull request open.
    pub fn found_open(&self, repo: &str, pr: u64) {
        self.due(&(repo.to_owned(), pr), Cause::Start);
    }

    // Hold these documents from here on. An issue whose event is on its way is
    // held also for an attempt that has yet to find it.
    fn fence(
        &self,
        state: &mut State,
        targets: Vec<Target>,
        issue: Option<IssueRef>,
        cause: Cause,
    ) -> Fence<'_> {
        for target in &targets {
            state.entry(target).held += 1;
        }
        if let Some(issue) = &issue {
            state.coming.push(issue.clone());
        }
        Fence {
            queue: self,
            targets,
            issue,
            cause,
        }
    }

    /// Before an event is published: every document that it concerns says that
    /// it is not current, and has the labels that the event shows.
    pub async fn before(
        &self,
        hub: &dyn Hub,
        repo: &str,
        about: Subject,
        names: &[Value],
    ) -> Result<Option<Fence<'_>>, HubError> {
        let Some(full) = self.full.get(repo) else {
            return Ok(None);
        };
        let (number, pull) = match about {
            Subject::Pull(n) | Subject::Text(n) => (n, true),
            Subject::Issue(n) => (n, false),
        };
        let who = IssueRef::new(full, number);
        let target = (repo.to_owned(), number);
        let sighting = Sighting::shown(&who, names);
        // What an issue says is no part of the owner's review.
        let risk = self.kind == Kind::Risk;
        let fence = {
            let mut state = self.state.lock().unwrap();
            let is_task = |t: &Target| t.0 == repo && state.bound.get(t) == Some(&number);
            let targets = match about {
                Subject::Pull(_) => vec![target],
                // Nobody relies on what a closed pull request says.
                Subject::Text(_) if !state.entries.contains_key(&target) => vec![],
                Subject::Text(_) => vec![target],
                Subject::Issue(_) => {
                    let named = state
                        .entries
                        .iter()
                        .filter(|(t, e)| e.known.contains(&who) || (risk && is_task(t)))
                        .map(|(t, _)| t);
                    // A label on a task is kept also before the first document.
                    let tasks = state
                        .bound
                        .keys()
                        .filter(|t| !sighting.is_empty() && is_task(t));
                    let all = named.chain(tasks).cloned().collect::<BTreeSet<_>>();
                    all.into_iter().collect()
                }
            };
            if !pull {
                // An attempt that runs can still be about to find this issue.
                let labels = names.iter().filter_map(Value::as_str);
                let shown = labels.map(|label| (who.clone(), label.to_owned()));
                let shown = shown.collect::<Vec<_>>();
                for (target, entry) in &mut state.entries {
                    if entry.running && !targets.contains(target) {
                        entry.passed.extend(shown.iter().cloned());
                    }
                }
            }
            let issue = (!pull && risk).then_some(who);
            self.fence(&mut state, targets, issue, Cause::Event)
        };
        fence.write(hub, &sighting).await?;
        Ok(Some(fence))
    }

    /// Before a binding is saved, or where a saved one is not known here yet:
    /// an attempt with another task does not end well any more. Another task in
    /// place of an earlier one is a new binding too.
    pub async fn bind(
        &self,
        hub: &dyn Hub,
        repo: &str,
        pr: u64,
        issue: u64,
    ) -> Result<Option<Fence<'_>>, HubError> {
        let target = (repo.to_owned(), pr);
        let fence = {
            let mut state = self.state.lock().unwrap();
            let old = state.bound.insert(target.clone(), issue);
            let earlier = state.doubts.remove(&target);
            if old == Some(issue) && earlier.is_none() {
                return Ok(None);
            }
            // After a try that did not end well, the next holds the document again.
            let old = earlier.map_or(old, |doubt| doubt.old);
            state.order += 1;
            let turn = state.order;
            state.doubts.insert(target.clone(), Doubt { old, turn });
            self.fence(&mut state, vec![target], None, Cause::Bound)
        };
        let none = Sighting::shown(&IssueRef::new(repo, issue), &[]);
        fence.write(hub, &none).await?;
        Ok(Some(fence))
    }

    /// The issue of a binding that the hub may not have, and which try it is.
    fn doubt(&self, target: &Target) -> Option<(u64, u64)> {
        let state = self.state.lock().unwrap();
        let doubt = state.doubts.get(target)?;
        Some((*state.bound.get(target)?, doubt.turn))
    }

    /// What the hub says of that try. It says nothing of a later one.
    fn reconcile(&self, target: &Target, turn: u64, saved: bool) {
        let mut state = self.state.lock().unwrap();
        let held = state.entries.get(target).is_some_and(|e| e.held > 0);
        if held || state.doubts.get(target).is_none_or(|d| d.turn != turn) {
            return;
        }
        let old = state.doubts.remove(target).and_then(|doubt| doubt.old);
        if !saved {
            match old {
                Some(old) => _ = state.bound.insert(target.clone(), old),
                None => _ = state.bound.remove(target),
            }
        }
    }

    /// The document names these issues, or the attempt that runs found them.
    /// This gives the labels that events showed on them during the attempt.
    fn watch(&self, target: &Target, issues: &BTreeSet<IssueRef>) -> BTreeSet<(IssueRef, String)> {
        let mut state = self.state.lock().unwrap();
        let entry = state.entry(target);
        entry.known.extend(issues.iter().cloned());
        let passed = std::mem::take(&mut entry.passed).into_iter();
        let (found, rest) = passed.partition(|(who, _)| issues.contains(who));
        entry.passed = rest;
        found
    }

    /// The last result that says what the owner decided, given the one that is
    /// replaced. One that is unknown has no room for what was before it, so that is
    /// in memory alone.
    fn earlier(&self, target: &Target, read: Option<&Value>) -> Option<Value> {
        let mut state = self.state.lock().unwrap();
        let entry = state.entry(target);
        if let Some(read) = read.filter(|read| read["decision"]["state"] != "unknown") {
            entry.decided = Some(read.clone());
        }
        entry.decided.clone()
    }

    /// The wait before a call of the hub that failed is made again.
    pub async fn wait(&self, hub: &dyn Hub) {
        pause(hub, self.figures.now().0.hub_retry_s.into()).await;
    }

    /// Whether an event of it, or its binding, is on its way to the hub.
    fn held(&self, target: &Target) -> bool {
        let state = self.state.lock().unwrap();
        state.entries.get(target).is_some_and(|e| e.held > 0)
    }

    /// Once none of these has an event on its way that began before the attempt
    /// found it. Later ones hold the document. Only the worker waits here.
    async fn came(&self, issues: &BTreeSet<IssueRef>) {
        let coming = || {
            let state = self.state.lock().unwrap();
            state.coming.iter().any(|issue| issues.contains(issue))
        };
        while coming() {
            self.wake.notified().await;
        }
    }

    /// Once nothing runs and nothing is due but a later retry.
    #[cfg(test)]
    pub async fn idle(&self, hub: &dyn Hub) {
        let mut moved = self.moved.subscribe();
        let idle = |()| {
            let now = hub.clock().now();
            let state = self.state.lock().unwrap();
            state.entries.values().all(|e| {
                let later = e.asks.is_empty() && e.after.is_some_and(|at| at > now);
                !e.running && e.held == 0 && (!e.due() || later)
            })
        };
        moved.wait_for(|()| idle(())).await.unwrap();
    }

    /// Once so many requests wait for the next attempts.
    #[cfg(test)]
    pub async fn asked(&self, count: usize) {
        let mut moved = self.moved.subscribe();
        let asks = |()| {
            let state = self.state.lock().unwrap();
            state.entries.values().map(|e| e.asks.len()).sum::<usize>()
        };
        moved.wait_for(|()| asks(()) >= count).await.unwrap();
    }

    /// An explicit `read` of the pull request, under the override's id.
    pub fn read_asked(&self, repo: &str, pr: u64, id: &str) {
        let ask = Ask {
            id: id.to_owned(),
            asker: None,
        };
        self.ask(&(repo.to_owned(), pr), ask);
    }

    fn ask(&self, target: &Target, ask: Ask) {
        self.state.lock().unwrap().entry(target).asks.push_back(ask);
        self.wake();
    }

    // A request does not wait for a retry, nor behind work nobody waits for.
    fn next(&self, now: Time) -> Next {
        let mut state = self.state.lock().unwrap();
        state.entries.values_mut().for_each(Entry::expire);
        let first = |asked: bool| {
            state
                .entries
                .iter()
                .filter(|(_, e)| e.held == 0)
                .filter(|(_, e)| match asked {
                    true => !e.asks.is_empty(),
                    false => e.due() && e.after.is_none_or(|at| at <= now),
                })
                .min_by_key(|(_, e)| e.order)
                .map(|(target, _)| target.clone())
        };
        match first(true).or_else(|| first(false)) {
            Some(target) => Next::Run(target),
            None => Next::Wait(
                state
                    .entries
                    .values()
                    // What is held has no time: the fence wakes the worker.
                    .filter(|e| e.held == 0 && e.due())
                    .filter_map(|e| e.after)
                    .min(),
            ),
        }
    }

    /// Until when the worker would sleep now. None: it has work.
    #[cfg(test)]
    pub fn sleeps(&self, now: Time) -> Option<Option<Time>> {
        match self.next(now) {
            Next::Run(_) => None,
            Next::Wait(until) => Some(until),
        }
    }

    fn take(&self, target: &Target) -> Taken {
        let most = self.figures.now().0.asks;
        let mut state = self.state.lock().unwrap();
        let task = state.bound.get(target).copied();
        let entry = state.entry(target);
        entry.running = true;
        entry.after = None;
        entry.touched.clear();
        entry.expire();
        let count = entry.asks.len().min(most);
        let asks = entry.asks.drain(..count).collect::<Vec<_>>();
        let mut causes = std::mem::take(&mut entry.causes);
        causes.remove(&Cause::Asked);
        if !asks.is_empty() {
            causes.insert(Cause::Asked);
        }
        Taken { causes, asks, task }
    }

    fn settle(&self, target: &Target, taken: Taken, mut outcome: Outcome, now: Time) {
        let Taken {
            mut causes,
            asks,
            task,
        } = taken;
        let retry = self.figures.now().0.retry_s;
        let mut state = self.state.lock().unwrap();
        // Bound to another task while the commit was on its way.
        if state.bound.get(target).copied() != task {
            causes.insert(Cause::Bound);
            outcome = Outcome::Again;
        }
        let entry = state.entry(target);
        // An event is on its way: the attempt after it answers. A failure already
        // means another attempt.
        if entry.held > 0 && !matches!(outcome, Outcome::Failed(_)) {
            outcome = Outcome::Again;
        }
        entry.running = false;
        entry.trouble = None;
        // Known is what this attempt read. Until one ends well, any issue counts.
        let mut subjects = None;
        match outcome {
            Outcome::Read {
                evidence,
                revision,
                refresh,
            } => {
                for ask in asks {
                    let Some((head, visit, reply)) = ask.asker else {
                        continue;
                    };
                    let answer = if head != evidence.head {
                        Answered::Refused("the pull request is not at that head")
                    } else if evidence.visit != Visit::Unknown && evidence.visit != visit {
                        Answered::Refused("the pull request is not in that stay at the head")
                    } else {
                        Answered::Done {
                            revision,
                            refresh: refresh.clone(),
                        }
                    };
                    let _ = reply.send(answer);
                }
                subjects = evidence.subjects;
            }
            Outcome::TooLarge(evidence) => {
                let why = "the evidence is too large for a document";
                asks.into_iter().for_each(|ask| ask.refuse(why));
                entry.trouble = Some(why);
                subjects = evidence.subjects;
            }
            Outcome::Gone { waits_for } => {
                asks.into_iter()
                    .for_each(|ask| ask.refuse("the pull request is not open"));
                match waits_for {
                    Some(task) => subjects = Some(BTreeSet::from([task])),
                    None if !entry.due() && entry.held == 0 && entry.touched.is_empty() => {
                        state.entries.remove(target);
                        drop(state);
                        self.wake();
                        return;
                    }
                    None => (),
                }
            }
            Outcome::Again => {
                // Only a request that still waits is a cause of that kind.
                causes.remove(&Cause::Asked);
                entry.causes.extend(causes);
                for ask in asks.into_iter().rev() {
                    entry.asks.push_front(ask);
                }
                entry.expire();
            }
            Outcome::Failed(why) => {
                asks.into_iter().for_each(|ask| ask.refuse(why));
                entry.trouble = Some(why);
                entry.causes.extend(causes);
                entry.causes.remove(&Cause::Asked);
                if entry.causes.is_empty() {
                    entry.causes.insert(Cause::Reconcile);
                }
                entry.after = Some(now + chrono::Duration::seconds(retry.into()));
            }
        }
        let touched = std::mem::take(&mut entry.touched);
        let old = match &subjects {
            Some(subjects) => !touched.is_disjoint(subjects),
            None => !touched.is_empty(),
        };
        entry.subjects = subjects;
        if let Some(subjects) = &entry.subjects {
            entry.known.clone_from(subjects);
            entry.passed.clear();
        }
        if old {
            entry.causes.insert(Cause::Event);
        }
        drop(state);
        self.wake();
    }

    pub fn check(&self) -> Check {
        let (figures, wrong) = self.figures.now();
        let state = self.state.lock().unwrap();
        let mut troubles = state
            .entries
            .iter()
            .filter_map(|((repo, pr), e)| Some(format!("{repo}#{pr}: {}", e.trouble?)));
        let first = troubles.next();
        let more = troubles.count();
        let (name, what, repair) = match self.kind {
            Kind::Risk => (
                "risk",
                "evidence",
                "repair the forge, or shorten what the pull request closes",
            ),
            Kind::OwnerReview => ("owner-review", "read of the reviews", "repair the forge"),
        };
        match (wrong, first) {
            (None, None) => Check::ok(name, figures.to_string()),
            (Some(why), _) => Check::warn(
                name,
                format!("{figures}, as last read: {why}"),
                "correct [forge.risk] in the host file",
            ),
            (None, Some(first)) => Check::warn(
                name,
                format!("{figures}; no {what} for {first}; {more} more"),
                repair,
            ),
        }
    }
}

/// Give the document this label, as an event that shows it does.
#[cfg(test)]
pub(super) fn see(doc: &mut Value, who: &Value, label: &str) {
    let who = IssueRef::new(
        who["full_repo"].as_str().unwrap(),
        who["number"].as_u64().unwrap(),
    );
    Sighting::shown(&who, &[json!(label)]).write(doc, false);
}

/// Before the first event is published: which issues each document has.
pub(super) async fn load(ingress: &Ingress) -> crate::Result<()> {
    for (full, pr, issue) in ready::indexed(ingress).await? {
        // Another owner's repository can have the same bare name.
        if let Some(repo) = ingress.repos.get(&full.to_ascii_lowercase()) {
            for queue in ingress.docs.all() {
                let mut state = queue.state.lock().unwrap();
                state.bound.insert((repo.repo.clone(), pr), issue);
            }
        }
    }
    for queue in ingress.docs.all() {
        for key in ingress.list(queue.kind.prefix()).await? {
            let Some(doc) = ingress.get(&key).await? else {
                continue;
            };
            // Also one of a repository that is no longer configured: it must not
            // stay current.
            let (repo, pr) = (&doc.value["repo"], &doc.value["pr"]);
            if let (Some(repo), Some(pr)) = (repo.as_str(), pr.as_u64()) {
                queue.found_open(repo, pr);
                let target = (repo.to_owned(), pr);
                queue.watch(&target, &memory::known(&doc.value));
            }
        }
    }
    Ok(())
}

/// Before the first request is answered: no document from before the stop is
/// current any more. The worker then makes the attempts.
pub(super) async fn start(ingress: &Ingress) -> crate::Result<()> {
    let hub = &super::later::ServiceHub::startup(ingress);
    let unread = |_| hub.failure("could not begin the refreshes");
    let causes = BTreeSet::from([Cause::Start]);
    for queue in ingress.docs.all() {
        let targets = {
            let state = queue.state.lock().unwrap();
            let due = state.entries.iter().filter(|(_, e)| e.due());
            due.map(|(target, _)| target.clone()).collect::<Vec<_>>()
        };
        for target in targets {
            let begun = begin(hub, queue.kind, &target, &causes, &[]).await;
            begun.map_err(unread)?;
        }
    }
    Ok(())
}

pub(super) async fn work(ingress: Arc<Ingress>, kind: Kind) {
    let clock = ingress.hub.clock();
    let queue = ingress.docs.queue(kind);
    loop {
        let now = clock.now();
        let next = queue.next(now);
        #[cfg(test)]
        if let Next::Wait(until) = &next {
            queue.waits.send_modify(|turns| *turns += 1);
            assert!(until.is_none_or(|at| at > now), "it would not sleep");
        }
        match next {
            Next::Run(target) => run(&ingress, queue, &target).await,
            Next::Wait(None) => queue.wake.notified().await,
            Next::Wait(Some(at)) => tokio::select! {
                () = queue.wake.notified() => (),
                () = clock.until(at) => (),
            },
        }
    }
}

async fn run(ingress: &Ingress, queue: &Queue, target: &Target) {
    let mut taken = queue.take(target);
    let outcome = attempt(ingress, queue, target, &mut taken).await;
    let now = ingress.hub.clock().now();
    queue.settle(target, taken, outcome, now);
}

struct Begun {
    name: String,
    refresh: Value,
    revision: Revision,
    /// The last complete result, from the document that this one replaces.
    complete: Option<Value>,
    /// The last result there, complete or not.
    read: Option<Value>,
    memory: Memory,
    /// The pull request changed while it was read.
    moved: bool,
}

// The place is the hub's and comes before any read of the forge. Whatever an
// event up to there tells had happened before that read.
async fn refresh(hub: &dyn Hub, causes: &BTreeSet<Cause>) -> Result<Value, HubError> {
    Ok(json!({
        "id": new_id(),
        "through": hub.events_tail().await?.seq,
        "causes": causes.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
        "at": hub.clock().now().to_rfc3339_opts(SecondsFormat::AutoSi, true),
    }))
}

async fn begin(
    hub: &dyn Hub,
    kind: Kind,
    target: &Target,
    causes: &BTreeSet<Cause>,
    asks: &[Ask],
) -> Result<Begun, HubError> {
    let name = kind.name(target)?;
    let mut refresh = refresh(hub, causes).await?;
    if !asks.is_empty() {
        refresh["asks"] = json!(asks.iter().map(|a| &a.id).collect::<Vec<_>>());
    }
    loop {
        let doc = hub.doc_get(&name).await?;
        let mut value = json!({"repo":target.0,"pr":target.1,"state":"refreshing",
            "refreshing":refresh});
        let mut complete = None;
        let old = doc.as_ref().map_or(&Value::Null, |doc| &doc.value);
        let memory = Memory::of(old);
        let read = old.get("read").cloned();
        if let Some(seen) = old.get("seen") {
            value["seen"] = seen.clone();
        }
        if let Some(doc) = &doc {
            for part in ["read", "kept"] {
                if let Some(result) = doc.value.get(part) {
                    value[part] = result.clone();
                    if result["complete"] == true {
                        complete = Some(result.clone());
                    }
                }
            }
        }
        let written = match doc {
            Some(doc) => hub.doc_update(&name, value, doc.revision).await,
            None => hub.doc_create(&name, value).await,
        };
        match written {
            Ok(revision) => {
                return Ok(Begun {
                    name,
                    refresh,
                    revision,
                    complete,
                    read,
                    memory,
                    moved: false,
                });
            }
            Err(HubError::Conflict { .. }) => (),
            Err(e) => return Err(e),
        }
    }
}

async fn attempt(ingress: &Ingress, queue: &Queue, target: &Target, taken: &mut Taken) -> Outcome {
    let hub = ingress.hub.as_ref();
    let Some(repo) = ingress.repos.values().find(|r| r.repo == target.0) else {
        return Outcome::Gone { waits_for: None };
    };
    // The save of a binding failed, or its answer was lost. The hub knows.
    while let Some((issue, turn)) = queue.doubt(target) {
        if queue.held(target) {
            return Outcome::Again;
        }
        let Ok(saved) = ready::is_bound(hub, repo, target.1, issue).await else {
            return Outcome::Failed(HUB);
        };
        queue.reconcile(target, turn, saved);
        taken.task = queue.task(&target.0, target.1);
    }
    let Ok(mut begun) = begin(hub, queue.kind, target, &taken.causes, &taken.asks).await else {
        return Outcome::Failed(HUB);
    };
    let outcome = result(ingress, queue, repo, target, taken.task, &mut begun).await;
    if matches!(
        outcome,
        Outcome::Read { .. } | Outcome::Gone { waits_for: None }
    ) {
        return outcome;
    }
    // No result says what this attempt saw, so the document itself does.
    let sighting = begun.memory.unread(begun.moved);
    if sighting.is_empty() {
        return outcome;
    }
    let mut sent = None;
    while let Err(e) = keep(
        hub,
        queue.kind,
        target,
        &sighting,
        None,
        Some(begun.revision),
        &mut sent,
    )
    .await
    {
        if !transient_lookup(&e) {
            return Outcome::Failed(HUB);
        }
        queue.wait(hub).await;
    }
    outcome
}

async fn result(
    ingress: &Ingress,
    queue: &Queue,
    repo: &ForgejoForge,
    target: &Target,
    task: Option<u64>,
    begun: &mut Begun,
) -> Outcome {
    let hub = ingress.hub.as_ref();
    let figures = queue.figures.now().0;
    let seen = match queue.kind {
        Kind::Risk => {
            let most = figures.references;
            evidence::read(ingress, repo, target, task, most, &mut begun.memory).await
        }
        Kind::OwnerReview => {
            let earlier = queue.earlier(target, begun.read.as_ref());
            let refresh = &begun.refresh["id"];
            owner::read(hub, repo, target.1, refresh, earlier.as_ref()).await
        }
    };
    let evidence = match seen {
        Seen::Read(evidence) => evidence,
        Seen::Moved => {
            begun.moved = true;
            return Outcome::Again;
        }
        Seen::Unreadable(why) => return Outcome::Failed(why),
        Seen::Closed => return gone(hub, queue, repo, target, task, begun).await,
    };
    let mut read = evidence.value.clone();
    read["refresh"] = begun.refresh.clone();
    let value = loop {
        let mut value = json!({"repo":target.0,"pr":target.1,"state":"read","read":read});
        if read["complete"] != true
            && let Some(kept) = &begun.complete
        {
            value["kept"] = kept.clone();
        }
        begun.memory.commit(&mut value, figures.result_bytes);
        // A row that this write leaves out can be later than a removal that
        // accounted for a label. Each turn makes one more history unknown.
        let doubted = memory::doubted(&value);
        if doubted.is_empty() {
            break value;
        }
        for at in doubted {
            read["subjects"][at]["transitions"] =
                evidence::unknown("a removal can be older than a label that did not fit");
        }
        read["complete"] = json!(false);
    };
    if value.to_string().len() > figures.result_bytes {
        return Outcome::TooLarge(evidence);
    }
    // This attempt can have begun after the fence wrote its `refreshing`. A fence that
    // comes after this look has yet to write, so it replaces the result or prevents it.
    if queue.held(target) {
        return Outcome::Again;
    }
    // Where an event or a new task came meanwhile, the document has moved.
    match commit(hub, queue, &begun.name, value, begun.revision).await {
        Ok(Some(revision)) => Outcome::Read {
            evidence,
            revision,
            refresh: begun.refresh["id"].as_str().unwrap_or_default().to_owned(),
        },
        Ok(None) => Outcome::Again,
        Err(_) => Outcome::Failed(HUB),
    }
}

// Write what was seen into the document, which is then not current. With a cause
// this is a new `refreshing`, also where the document is one already, so that an
// attempt that runs cannot commit. `sent` is what was written at `began`: a
// document that is the same has it, though the answer was lost.
async fn keep(
    hub: &dyn Hub,
    kind: Kind,
    target: &Target,
    sighting: &Sighting,
    cause: Option<Cause>,
    began: Option<Revision>,
    sent: &mut Option<Value>,
) -> Result<(), HubError> {
    let name = kind.name(target)?;
    loop {
        let doc = hub.doc_get(&name).await?;
        let mut value = match (&doc, cause) {
            (Some(doc), _) => doc.value.clone(),
            (None, Some(_)) => json!({"repo":target.0,"pr":target.1}),
            (None, None) => return Ok(()),
        };
        if sent.as_ref() == Some(&value) {
            return Ok(());
        }
        if cause.is_some() || value["state"] != "refreshing" {
            let causes = BTreeSet::from([cause.unwrap_or(Cause::Event)]);
            value["refreshing"] = refresh(hub, &causes).await?;
            value["state"] = json!("refreshing");
        }
        // Recheck after every conflict. A webhook may have added the
        // same label without an order since the attempt began.
        let unchanged = doc.as_ref().is_some_and(|d| Some(d.revision) == began);
        sighting.write(&mut value, unchanged);
        if unchanged {
            *sent = Some(value.clone());
        }
        let written = match doc {
            Some(doc) if doc.value == value => return Ok(()),
            Some(doc) => hub.doc_update(&name, value, doc.revision).await,
            None => hub.doc_create(&name, value).await,
        };
        match written {
            Ok(_) => return Ok(()),
            // Another write, or this one where its answer was lost.
            Err(HubError::Conflict { .. }) => (),
            Err(e) => return Err(e),
        }
    }
}

// None: another write came first, so this result is discarded. A lost answer
// can hide a commit, which the next write then finds.
async fn commit(
    hub: &dyn Hub,
    queue: &Queue,
    name: &str,
    value: Value,
    revision: Revision,
) -> Result<Option<Revision>, HubError> {
    loop {
        match hub.doc_update(name, value.clone(), revision).await {
            Ok(revision) => return Ok(Some(revision)),
            Err(HubError::Conflict { .. }) => break,
            Err(e) if transient_lookup(&e) => queue.wait(hub).await,
            Err(e) => return Err(e),
        }
    }
    Ok(hub
        .doc_get(name)
        .await?
        .filter(|doc| doc.value == value)
        .map(|doc| doc.revision))
}

// The document goes once the pull request is closed and its task is over.
async fn gone(
    hub: &dyn Hub,
    queue: &Queue,
    repo: &ForgejoForge,
    target: &Target,
    task: Option<u64>,
    begun: &Begun,
) -> Outcome {
    if let Some(issue) = task {
        // Until now no event of the task concerned the owner's review. One that comes
        // after the read below must begin an attempt.
        if queue.kind == Kind::OwnerReview {
            let task = IssueRef::new(&repo.full(&repo.repo), issue);
            queue.watch(target, &BTreeSet::from([task]));
        }
        let Ok(api) = repo.repo_api(&repo.repo) else {
            return Outcome::Failed(HUB);
        };
        let row = repo
            .get("task", &format!("{api}/issues/{issue}"), MAX_JSON)
            .await;
        match row {
            Ok(row) if row["number"] == issue && row["state"] == "closed" => (),
            Ok(row) if row["number"] == issue && row["state"] == "open" => {
                let full = repo.full(&repo.repo);
                return Outcome::Gone {
                    waits_for: Some(IssueRef::new(&full, issue)),
                };
            }
            _ => return Outcome::Failed("the task could not be read"),
        }
    }
    match hub.doc_delete(&begun.name, begun.revision).await {
        Ok(()) => Outcome::Gone { waits_for: None },
        Err(HubError::Conflict { .. }) => Outcome::Again,
        Err(_) => Outcome::Failed(HUB),
    }
}
