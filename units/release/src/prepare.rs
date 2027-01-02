//! Preparing a release: what is new, the version, the cut, the needs, and the note or the
//! issue that asks for it (hgl-ai#4351; the design on hgl-ai#4341, section 3); then the
//! proofs, the reviews and the blockers ([`prove`], hgl-ai#4352), and the rehearsal on GitHub
//! ([`rehearse`], hgl-ai#4353). It publishes nothing. It writes the unit's documents, asks for
//! builds, files issues for what is missing, and makes the branch of the rehearsal. Once the
//! recheck let the run out ([`question`]), [`publish`] tags and publishes (hgl-ai#4355), and
//! [`outcome`] checks what came out and ends the run (hgl-ai#4356).
//!
//! Each step first reads what is there and does only what is missing, and the document is
//! written by its revision. So a run that was stopped anywhere goes on from its document,
//! and nothing is done twice.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    sync::{Arc, Mutex, PoisonError},
};

use anyhow::{Context as _, Result};
use chrono::Duration;
use hgl_ai_kit::{
    Hub, HubError, Time,
    clock::{parse_stamp, utc_stamp, whole_second_up},
    hub::{Revision, is_id, new_id},
    way::{Check, Level},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{MutexGuard, Notify};

use crate::{
    cut,
    figures::{Figures, Live},
    heard,
    issue::{self, Issue},
    list::{Entry, List, Names, Next, Prepare},
    proof::Records,
    redact::line,
    reviews::{self, Rows, Unread},
    revoked::{Revoked, Rules},
    run::{self, Need, Run, State, StepState},
    sources::{Forge, Github, Publisher, Wrong, wrong},
    status::{self, Alert},
    stops::{self, Of, Stop, When},
    sync::Syncer,
    waits, want,
};

mod base;
mod outcome;
mod past;
mod prove;
mod publish;
mod question;
mod rehearse;
mod renew;
mod turn;
mod waive;

pub use base::{Stands, Word};
use past::PublishedState;
pub use past::{Act, Asked};
pub use prove::waits_of;
use prove::{Looked, STEPS};
use publish::TAG;
use question::{Decided, RECHECK, remove_step, withdraw_in_doc};
pub use rehearse::steps as on_github;
use rehearse::{Late, SYNC};
use turn::Turn;
pub use waive::Waiver;

/// What came of a wish to start a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Started {
    /// The run's document is there, now or since an earlier delivery of the same message.
    Yes,
    /// Why there is none.
    No(String),
}

/// Whether a step is over.
enum Went {
    On,
    /// It waits for something outside.
    Waits,
}

/// A run's document that this unit may write.
struct Held {
    value: Value,
    revision: Revision,
    run: Run,
}

/// Of the two checks of a run's stops: its document, and that of what it waits for.
const WAITS: &str = "waits";

/// The checks of `health` that `status` shows as stops, before the repository's name: no run
/// could be started, and an open run that the settings do not name or that the hub holds up.
pub const START: &str = "start-";
pub const IDLE: &str = "run-";

/// When a start wish that failed is tried again: `(repo, kind) -> (wish_id, retry_at)`.
type StartRetries = BTreeMap<(String, &'static str), (String, Time)>;

/// Durable record of an operator `prepare` request (`doc.release.started.ID`), written as `open`
/// with the prepared run document and target revision of `doc.release.run.REPO` immediately before
/// writing that run. Once `open` is written, every redelivery finishes committing that prepared run
/// at `at` until it either lands (`done`) or `doc.release.run.REPO` moves past `at` (`refused`).
/// `settle_started` settles the replaced run's own record to `done` by direct lookup before
/// overwriting `doc.release.run.REPO`. Terminal outcomes (`done`, `refused`) are immutable.
const STARTED_PREFIX: &str = "doc.release.started.";

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct StartedRecord {
    repo: String,
    came: StartedCame,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum StartedCame {
    /// Committed to writing `doc` to `doc.release.run.REPO` at `at` (`None` = `doc_create`,
    /// `Some(rev)` = `doc_update(rev)`).
    Open {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<Revision>,
        doc: Value,
    },
    Done,
    Refused(String),
}

enum StartedState {
    Absent,
    Decided(Started),
    Open { at: Option<Revision>, doc: Value },
}

/// Raw run id stored in a run document, including ids with the `unread-` prefix (which
/// [`run::id_of`] excludes only for command handles).
fn stored_run_id(value: &Value) -> Option<&str> {
    value["id"].as_str().filter(|id| is_id(id))
}

/// Validated pre-read snapshot for starting a run.
struct PreStart<'a> {
    r: &'a Entry,
    figures: Figures,
    earlier: Option<run::Doc>,
    abandoned: Vec<String>,
}

/// Eligibility rule for starting a run, re-evaluated whenever `doc.release.run.REPO` or
/// `doc.release.base.REPO` changes during reads.
enum StartGate<'a> {
    Operator,
    Due,
    After { from: &'a str, at: Time },
}

/// Outcome of a gated start attempt.
enum StartOutcome {
    Started(Started),
    /// Schedule or follow condition did not hold.
    NotDue,
}

/// One persisted event-driven start wish from `doc.release.want.REPO`.
enum StartWish {
    Due(want::Due),
    After(want::After),
}

impl StartWish {
    fn kind(&self) -> &'static str {
        match self {
            Self::Due(_) => "due",
            Self::After(_) => "after",
        }
    }

    fn id(&self) -> &str {
        match self {
            Self::Due(w) => &w.id,
            Self::After(w) => &w.id,
        }
    }

    fn until(&self) -> Time {
        match self {
            Self::Due(w) => w.until,
            Self::After(w) => w.until,
        }
    }

    fn eligible(&self, r: &Entry) -> bool {
        match self {
            Self::Due(_) => r.prepare.is_some(),
            Self::After(w) => matches!(&r.prepare, Some(Prepare::After(first)) if *first == w.from),
        }
    }

    fn gate(&self) -> StartGate<'_> {
        match self {
            Self::Due(_) => StartGate::Due,
            Self::After(w) => StartGate::After {
                from: &w.from,
                at: w.at,
            },
        }
    }

    async fn clear(&self, hub: &dyn Hub, repo: &str) -> Result<()> {
        match self {
            Self::Due(w) => want::clear_due(hub, repo, &w.id).await,
            Self::After(w) => want::clear_after(hub, repo, &w.id).await,
        }
    }
}

/// Conditionally create (`revision == None`) or update (`revision == Some(rev)`)
/// `doc.release.started.ID`. Returns `Ok(true)` when written, `Ok(false)` on conflict.
async fn write_started_record(
    hub: &dyn Hub,
    key: &str,
    revision: Option<Revision>,
    repo: &str,
    came: StartedCame,
) -> Result<bool> {
    let value = json!(StartedRecord {
        repo: repo.to_owned(),
        came,
    });
    let written = match revision {
        None => hub.doc_create(key, value).await,
        Some(rev) => hub.doc_update(key, value, rev).await,
    };
    match written {
        Ok(_) => Ok(true),
        Err(HubError::Conflict { .. }) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Before replacing `earlier`, settle `earlier`'s own request record to `done` by direct
/// lookup so `doc.release.started.ID` does not stay `open` after `earlier` is overwritten.
/// Competing `open` attempts for other ids are never marked refused here; they settle as
/// overtaken only once `doc.release.run.REPO` moves past the revision they could write.
async fn settle_started(hub: &dyn Hub, repo: &str, earlier: &run::Doc) -> Result<()> {
    let Some(earlier_id) = stored_run_id(&earlier.value) else {
        return Ok(());
    };
    let key = format!("{STARTED_PREFIX}{earlier_id}");
    loop {
        let Some(held) = hub.doc_get(&key).await? else {
            return Ok(());
        };
        let Ok(rec) = serde_json::from_value::<StartedRecord>(held.value) else {
            return Ok(());
        };
        if rec.repo != repo || !matches!(rec.came, StartedCame::Open { .. }) {
            return Ok(());
        }
        if write_started_record(hub, &key, Some(held.revision), repo, StartedCame::Done).await? {
            return Ok(());
        }
    }
}

/// Inspect `doc.release.started.ID`, promoting an `open` record to `done` when
/// `doc.release.run.REPO` holds `id`, and settling an `open` record as overtaken once
/// `doc.release.run.REPO` has moved past the revision `at` that the attempt could write.
async fn inspect_started(hub: &dyn Hub, repo: &str, id: &str) -> Result<StartedState> {
    let key = format!("{STARTED_PREFIX}{id}");
    loop {
        let Some(doc) = hub.doc_get(&key).await? else {
            return Ok(StartedState::Absent);
        };
        let Ok(rec) = serde_json::from_value::<StartedRecord>(doc.value) else {
            return Ok(StartedState::Decided(Started::No(format!(
                "{key}, what this request was for, cannot be read"
            ))));
        };
        match rec.came {
            StartedCame::Done => return Ok(StartedState::Decided(Started::Yes)),
            StartedCame::Refused(why) => return Ok(StartedState::Decided(Started::No(why))),
            StartedCame::Open { at, doc: prepared } => {
                let current = run::of(hub, repo).await?;
                if current
                    .as_ref()
                    .and_then(|run_doc| stored_run_id(&run_doc.value))
                    == Some(id)
                {
                    let won = record_started_done(hub, id, repo).await?;
                    return Ok(StartedState::Decided(won));
                }
                let current_rev = current.as_ref().map(|run_doc| run_doc.revision);
                if current_rev != at {
                    let why = line(&format!(
                        "the run of {repo} was overtaken before this request started it"
                    ));
                    if write_started_record(
                        hub,
                        &key,
                        Some(doc.revision),
                        repo,
                        StartedCame::Refused(why.clone()),
                    )
                    .await?
                    {
                        return Ok(StartedState::Decided(Started::No(why)));
                    }
                    continue;
                }
                return Ok(StartedState::Open { at, doc: prepared });
            }
        }
    }
}

/// Durably commit `doc.release.started.ID` to `open { at, doc }` before writing
/// `doc.release.run.REPO`. Never reopens an immutable terminal outcome (`done` or `refused`),
/// returning the winning outcome instead; if another delivery already committed `open`, returns
/// that committed `(at, doc)` so both deliveries converge on the same run.
async fn record_started_open(
    hub: &dyn Hub,
    id: &str,
    repo: &str,
    at: Option<Revision>,
    doc: &Value,
) -> Result<Result<(Option<Revision>, Value), Started>> {
    let key = format!("{STARTED_PREFIX}{id}");
    loop {
        match inspect_started(hub, repo, id).await? {
            StartedState::Decided(started) => return Ok(Err(started)),
            StartedState::Open { at, doc } => return Ok(Ok((at, doc))),
            StartedState::Absent => {
                let came = StartedCame::Open {
                    at,
                    doc: doc.clone(),
                };
                if write_started_record(hub, &key, None, repo, came).await? {
                    return Ok(Ok((at, doc.clone())));
                }
            }
        }
    }
}

/// Persist `done` for `id`, preserving any existing immutable terminal decision on conflict.
async fn record_started_done(hub: &dyn Hub, id: &str, repo: &str) -> Result<Started> {
    let key = format!("{STARTED_PREFIX}{id}");
    loop {
        match hub.doc_get(&key).await? {
            None => {
                if write_started_record(hub, &key, None, repo, StartedCame::Done).await? {
                    return Ok(Started::Yes);
                }
            }
            Some(doc) => {
                let Ok(rec) = serde_json::from_value::<StartedRecord>(doc.value) else {
                    return Ok(Started::No(format!(
                        "{key}, what this request was for, cannot be read"
                    )));
                };
                match rec.came {
                    StartedCame::Done => return Ok(Started::Yes),
                    StartedCame::Refused(why) => return Ok(Started::No(why)),
                    StartedCame::Open { .. } => {
                        if write_started_record(
                            hub,
                            &key,
                            Some(doc.revision),
                            repo,
                            StartedCame::Done,
                        )
                        .await?
                        {
                            return Ok(Started::Yes);
                        }
                    }
                }
            }
        }
    }
}

/// Poll all futures concurrently without adding a crate dependency.
async fn join_all<F: std::future::Future>(futs: Vec<F>) -> Vec<F::Output> {
    let mut slots: Vec<Option<std::pin::Pin<Box<F>>>> =
        futs.into_iter().map(|f| Some(Box::pin(f))).collect();
    let mut out: Vec<Option<F::Output>> = (0..slots.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (slot, result) in slots.iter_mut().zip(out.iter_mut()) {
            if let Some(fut) = slot.as_mut() {
                match fut.as_mut().poll(cx) {
                    std::task::Poll::Ready(val) => {
                        *result = Some(val);
                        *slot = None;
                    }
                    std::task::Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
    out.into_iter().map(|v| v.expect("all completed")).collect()
}

pub struct Preparer {
    hub: Arc<dyn Hub>,
    pub list: Arc<List>,
    figures: Arc<Live>,
    forge: Arc<dyn Forge>,
    github: Arc<dyn Github>,
    /// `None`: a run that may go out waits before its tag.
    publisher: Option<Arc<dyn Publisher>>,
    rules: Rules,
    /// The sync beside it, which brings what a run needs on GitHub.
    syncer: Option<Arc<Syncer>>,
    /// One thing at a time, by repository: a run is read, taken on and written by one.
    turns: BTreeMap<String, Turn>,
    wake: Notify,
    /// Per-repository wakeups for event-driven start wishes, so one slow fetch never holds up
    /// another repository.
    start_wakes: BTreeMap<String, Notify>,
    /// When a start wish that failed is tried again.
    start_retries: Mutex<StartRetries>,
    /// The forge said something of an issue, which is kept for the next look.
    told: Notify,
    records: Records,
    /// The rows of the landings, held beside the hub's.
    copies: reviews::Copies,
    /// Why no run could be started, by repository. A run's own trouble is in its document.
    trouble: Mutex<BTreeMap<String, String>>,
    /// Why a repository's persisted start wishes could not be read from the hub. Cleared on the
    /// next successful read without clobbering `trouble`.
    want_trouble: Mutex<BTreeMap<String, String>>,
    /// The repositories whose last tag on GitHub stands for a landing that is not known: why,
    /// and the operator's way past it.
    unknown: Mutex<BTreeMap<String, (String, String)>>,
    /// The repositories with a run that waits for the settings to name them, each with what
    /// `health` says of it and the command that ends the run, if one can.
    idle: Mutex<BTreeMap<String, (String, Option<String>)>>,
    /// The repositories whose last look the hub held up: since when, and why.
    held_up: Mutex<BTreeMap<String, (Time, String)>>,
    /// The repositories that `serves` does not name whose old rows are to be looked for.
    unserved: Mutex<BTreeSet<String>>,
    /// The cut that each sync was asked for, and the number of that wish. After a restart it is
    /// asked for anew, which does no harm.
    syncs: Mutex<BTreeMap<String, (String, u64)>>,
}

impl Preparer {
    pub fn new(
        hub: Arc<dyn Hub>,
        list: Arc<List>,
        figures: Arc<Live>,
        forge: Arc<dyn Forge>,
        github: Arc<dyn Github>,
        rules: Rules,
    ) -> Self {
        let turns = list.releases.iter();
        let turns = turns.map(|r| (r.repo.clone(), Turn::default())).collect();
        let start_wakes = list
            .releases
            .iter()
            .map(|r| (r.repo.clone(), Notify::new()))
            .collect();
        Self {
            hub,
            list,
            figures,
            forge,
            github,
            publisher: None,
            rules,
            syncer: None,
            turns,
            wake: Notify::new(),
            start_wakes,
            start_retries: Mutex::default(),
            told: Notify::new(),
            records: Records::default(),
            copies: reviews::Copies::default(),
            trouble: Mutex::default(),
            want_trouble: Mutex::default(),
            unknown: Mutex::default(),
            idle: Mutex::default(),
            held_up: Mutex::default(),
            unserved: Mutex::default(),
            syncs: Mutex::default(),
        }
    }

    /// Go on beside this sync.
    pub fn beside(self, syncer: Arc<Syncer>) -> Self {
        let syncer = Some(syncer);
        Self { syncer, ..self }
    }

    /// Tag and publish by this. Without it nothing here can.
    pub fn publishing(self, publisher: Arc<dyn Publisher>) -> Self {
        let publisher = Some(publisher);
        Self { publisher, ..self }
    }

    fn now(&self) -> Time {
        self.hub.clock().now()
    }

    pub fn figures(&self) -> Figures {
        self.figures.now(&self.list)
    }

    pub fn checks(&self) -> Vec<Check> {
        let mut checks = vec![self.figures.check(&self.list), self.rules.check()];
        checks.extend(self.github.check());
        let unknown = self.unknown.lock().unwrap_or_else(PoisonError::into_inner);
        let trouble = self.trouble.lock().unwrap_or_else(PoisonError::into_inner);
        let want_trouble = self
            .want_trouble
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let repos: BTreeSet<&String> = unknown
            .keys()
            .chain(trouble.keys())
            .chain(want_trouble.keys())
            .collect();
        checks.extend(repos.into_iter().map(|repo| {
            let wish = want_trouble
                .get(repo)
                .map(|why| format!("start wishes could not be read: {why}. It is tried again"));
            if let Some((why, way)) = unknown.get(repo) {
                let also = wish.map(|w| format!("{}{w}", status::ALSO));
                let detail = format!(
                    "no run can be started: {why}. COMMIT is the landing that was released. In \
                     doubt take an earlier one: what counts as released is never reviewed{}",
                    also.unwrap_or_default()
                );
                Check::warn(format!("{START}{repo}"), detail, way.clone())
            } else if let Some(why) = trouble.get(repo) {
                let also = wish.map(|w| format!("{}{w}", status::ALSO));
                let detail = format!(
                    "no run could be started: {why}. The next tick tries it again{}",
                    also.unwrap_or_default()
                );
                Check::warn(
                    format!("{START}{repo}"),
                    detail,
                    format!("hgl-ai release prepare {repo}"),
                )
            } else {
                let detail = format!(
                    "no run could be started: {}",
                    wish.expect("repo came from want_trouble")
                );
                Check::warn(
                    format!("{START}{repo}"),
                    detail,
                    format!("hgl-ai release prepare {repo}"),
                )
            }
        }));
        let idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        let held_up = self.held_up.lock().unwrap_or_else(PoisonError::into_inner);
        let late = |repo: &String| {
            let (since, why) = held_up.get(repo)?;
            Some(format!(
                "since {} no look at the release of {repo} came to its end: {why}. It is tried \
                 again and again",
                utc_stamp(*since)
            ))
        };
        // One check for each repository, with all that holds there.
        checks.extend(idle.iter().map(|(repo, (what, ends))| {
            let also = late(repo).map(|late| format!("{}{late}", status::ALSO));
            let what = format!("{what}{}", also.unwrap_or_default());
            Check {
                name: format!("{IDLE}{repo}"),
                level: Level::Warn,
                detail: what,
                fix: ends.clone(),
            }
        }));
        let other = held_up.keys().filter(|repo| !idle.contains_key(*repo));
        checks.extend(other.filter_map(|repo| {
            Some(Check {
                name: format!("{IDLE}{repo}"),
                level: Level::Warn,
                detail: late(repo)?,
                // No command mends it: it is a right, a document, or the hub itself.
                fix: None,
            })
        }));
        checks
    }

    /// The turn of a repository, for what a look does not hold up. `None`: it is not released
    /// here, so it has no run.
    async fn take(&self, repo: &str) -> Option<MutexGuard<'_, ()>> {
        Some(self.turns.get(repo)?.take().await)
    }

    /// The look at this repository is not given up any more.
    fn keep_turn(&self, repo: &str) {
        if let Some(turn) = self.turns.get(repo) {
            turn.keep();
        }
    }

    /// Look at the open runs now.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Retry any pending event-driven start wishes for `repo` right away.
    pub(super) fn wake_starts(&self, repo: &str) {
        let mut retries = self
            .start_retries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        retries.retain(|(r, _), _| r != repo);
        drop(retries);
        if let Some(wake) = self.start_wakes.get(repo) {
            wake.notify_one();
        }
    }

    /// The repository's entry. An error says why it is not released here.
    fn released(&self, repo: &str) -> Result<&Entry, String> {
        self.list
            .release(repo)
            .ok_or_else(|| match self.list.synced(repo) {
                Some(_) => format!("{repo} is only synced, by the release list"),
                None => format!("{repo} is not in the release list"),
            })
    }

    // --- Starting -----------------------------------------------------------------------

    /// Start a run of `repo` for the message `id`. `version`: the one that the operator
    /// named. An error is a read that failed, and nothing was written.
    pub async fn start(&self, repo: &str, id: &str, version: Option<&str>) -> Result<Started> {
        let started = match self
            .start_one_gated(repo, id, version, StartGate::Operator, false)
            .await
        {
            Ok(StartOutcome::Started(started)) => Ok(started),
            Ok(StartOutcome::NotDue) => unreachable!("operator start is always eligible"),
            Err(e) => Err(e),
        };
        if matches!(started, Ok(Started::Yes)) {
            // Whoever started it, what kept an earlier try from it is past.
            let mut trouble = self.trouble.lock().unwrap_or_else(PoisonError::into_inner);
            trouble.remove(repo);
        }
        started
    }

    /// Look up any already-decided outcome for an operator `prepare` request `id` on the hub,
    /// without reading the forge or GitHub.
    pub async fn started_decided(&self, repo: &str, id: &str) -> Result<Option<Started>> {
        match inspect_started(self.hub.as_ref(), repo, id).await? {
            StartedState::Decided(started) => Ok(Some(started)),
            StartedState::Absent | StartedState::Open { .. } => Ok(None),
        }
    }

    /// Finish committing an already-durable `open { at, doc }` record to `doc.release.run.REPO`.
    /// On conflict, re-inspects `doc.release.started.ID` so a concurrent completion returns
    /// `Started::Yes` and a genuine replacement by another run settles as `overtaken`.
    async fn finish_started_open(
        &self,
        repo: &str,
        id: &str,
        mut at: Option<Revision>,
        mut doc: Value,
    ) -> Result<Started> {
        let hub = self.hub.as_ref();
        let key = run::key(repo)?;
        loop {
            let written = match at {
                None => hub.doc_create(&key, doc.clone()).await,
                Some(rev) => hub.doc_update(&key, doc.clone(), rev).await,
            };
            match written {
                Ok(_) => {
                    if let Err(e) = record_started_done(hub, id, repo).await {
                        tracing::warn!(%repo, %id, why = %line(&format!("{e:#}")), "not written: started");
                    }
                    let version = doc["version"].as_str().unwrap_or_default();
                    tracing::info!(%repo, %id, %version, "a release is prepared");
                    self.trouble
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(repo);
                    self.wake();
                    return Ok(Started::Yes);
                }
                Err(HubError::Conflict { .. }) => match inspect_started(hub, repo, id).await? {
                    StartedState::Decided(started) => return Ok(started),
                    StartedState::Open {
                        at: next_at,
                        doc: next_doc,
                    } => {
                        at = next_at;
                        doc = next_doc;
                    }
                    StartedState::Absent => {
                        return Err(HubError::Conflict {
                            key,
                            expected: at.map_or(0, |r| r.0),
                        }
                        .into());
                    }
                },
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Return any already-decided outcome for `id`, or finish committing an already-durable
    /// `open` record without reading the forge or GitHub.
    async fn complete_started(&self, repo: &str, id: &str) -> Result<Option<Started>> {
        match inspect_started(self.hub.as_ref(), repo, id).await? {
            StartedState::Absent => Ok(None),
            StartedState::Decided(started) => Ok(Some(started)),
            StartedState::Open { at, doc } => {
                Ok(Some(self.finish_started_open(repo, id, at, doc).await?))
            }
        }
    }

    /// Persist a refusal for `id` if no record exists yet; if another delivery already committed
    /// `open`, complete that committed run instead of refusing so replay and `doc.release.run.REPO`
    /// never disagree.
    async fn record_started_refusal(&self, id: &str, repo: &str, why: &str) -> Result<Started> {
        let hub = self.hub.as_ref();
        let key = format!("{STARTED_PREFIX}{id}");
        let why = line(why);
        loop {
            match inspect_started(hub, repo, id).await? {
                StartedState::Decided(started) => return Ok(started),
                StartedState::Open { at, doc } => {
                    return self.finish_started_open(repo, id, at, doc).await;
                }
                StartedState::Absent => {
                    if write_started_record(
                        hub,
                        &key,
                        None,
                        repo,
                        StartedCame::Refused(why.clone()),
                    )
                    .await?
                    {
                        return Ok(Started::No(why));
                    }
                }
            }
        }
    }

    /// Fast pre-check for an operator `prepare` request before reading the forge or GitHub.
    /// `Some(Started)` says the outcome is settled and persisted; `None` means external reads are
    /// needed.
    pub(crate) async fn prepare_fast(&self, repo: &str, id: &str) -> Result<Option<Started>> {
        if let Some(decided) = self.complete_started(repo, id).await? {
            return Ok(Some(decided));
        }
        match self.pre_start(repo, id, true).await? {
            Ok(_) => Ok(None),
            Err(Started::Yes) => {
                let won = record_started_done(self.hub.as_ref(), id, repo).await?;
                Ok(Some(won))
            }
            Err(Started::No(why)) => {
                let won = self.record_started_refusal(id, repo, &why).await?;
                Ok(Some(won))
            }
        }
    }

    /// Execute an operator `prepare` request with durable outcome persistence in
    /// `doc.release.started.ID`. Non-hub errors are persisted as refusals so redeliveries and
    /// restarts return the same outcome; hub errors propagate for retry.
    pub async fn start_request(
        &self,
        repo: &str,
        id: &str,
        version: Option<&str>,
    ) -> Result<Started> {
        if let Some(decided) = self.complete_started(repo, id).await? {
            return Ok(decided);
        }
        let started = self
            .start_one_gated(repo, id, version, StartGate::Operator, true)
            .await;
        match started {
            Ok(StartOutcome::Started(Started::Yes)) => {
                let mut trouble = self.trouble.lock().unwrap_or_else(PoisonError::into_inner);
                trouble.remove(repo);
                Ok(Started::Yes)
            }
            Ok(StartOutcome::Started(Started::No(why))) => {
                self.record_started_refusal(id, repo, &why).await
            }
            Ok(StartOutcome::NotDue) => unreachable!("operator start is always eligible"),
            Err(e) if e.is::<HubError>() => Err(e),
            Err(e) => {
                let why = format!(
                    "{}. Ask again, unless `hgl-ai release status` shows the run.",
                    line(&format!("{e:#}"))
                );
                self.record_started_refusal(id, repo, &why).await
            }
        }
    }

    /// Validate release list, `serves`, and any existing run document without reading the forge or
    /// GitHub. Returns either the validated snapshot or an already-settled [`Started`] outcome.
    /// For event-driven starts (`operator == false`), an unreadable existing run propagates as an
    /// error so `health` names it and retries continue until expiry.
    async fn pre_start(
        &self,
        repo: &str,
        id: &str,
        operator: bool,
    ) -> Result<Result<PreStart<'_>, Started>> {
        let no = |why: String| Ok(Err(Started::No(why)));
        let r = match self.released(repo) {
            Ok(r) => r,
            Err(why) => return no(why),
        };
        let figures = self.figures();
        if !figures.serves(repo) {
            return no(format!(
                "the unit does not release {repo} yet: `serves` of [release.prepare] does not name it"
            ));
        }
        let mut earlier = run::of(self.hub.as_ref(), repo).await?;
        if let Some(doc) = &mut earlier {
            self.reconcile_doc(doc).await?;
        }
        let mut abandoned = Vec::new();
        if let Some(doc) = &earlier {
            match &doc.run {
                Err(e) if !operator => {
                    return Err(anyhow::anyhow!("the run of {repo} cannot be read: {e:#}"));
                }
                Err(e) => {
                    return match self.published_state(repo, doc).await? {
                        PublishedState::Published => no(format!(
                            "the run of {repo} cannot be read: {e:#}. The release is already \
                             published, so it cannot be abandoned: repair the document to finish \
                             publication"
                        )),
                        PublishedState::Unknown => {
                            let way = run::way_past(repo, &doc.value);
                            no(format!(
                                "the run of {repo} cannot be read: {e:#}. Whether it is already \
                                 tagged on the forge could not be checked; if not, `{way}` ends it"
                            ))
                        }
                        PublishedState::No => {
                            let way = run::way_past(repo, &doc.value);
                            no(format!(
                                "the run of {repo} cannot be read: {e:#}. `{way}` ends it"
                            ))
                        }
                    };
                }
                Ok(run) if run.id == id => return Ok(Err(Started::Yes)),
                Ok(run) if !run.state.over() => {
                    let state = run.state.word();
                    return match self.published_state(repo, doc).await? {
                        PublishedState::Published => no(format!(
                            "{repo} has a run that is not over: {state}. The release is already \
                             published, so it cannot be abandoned; let the service finish \
                             publication"
                        )),
                        PublishedState::Unknown => {
                            let way = run::way_past(repo, &doc.value);
                            no(format!(
                                "{repo} has a run that is not over: {state}. Whether it is \
                                 already tagged on the forge could not be checked; if not, \
                                 `{way}` ends it"
                            ))
                        }
                        PublishedState::No => {
                            let way = run::way_past(repo, &doc.value);
                            no(format!(
                                "{repo} has a run that is not over: {state}. `{way}` ends it"
                            ))
                        }
                    };
                }
                Ok(run) => abandoned.extend(run.abandoned.iter().map(|a| a.version.clone())),
            }
        }
        Ok(Ok(PreStart {
            r,
            figures,
            earlier,
            abandoned,
        }))
    }

    async fn start_one_gated(
        &self,
        repo: &str,
        id: &str,
        version: Option<&str>,
        gate: StartGate<'_>,
        record_started: bool,
    ) -> Result<StartOutcome> {
        loop {
            let operator = matches!(gate, StartGate::Operator);
            let pre = match self.pre_start(repo, id, operator).await? {
                Ok(pre) => pre,
                Err(started) => return Ok(StartOutcome::Started(started)),
            };
            let PreStart {
                r,
                figures,
                earlier,
                abandoned,
            } = pre;
            let own = earlier.as_ref().and_then(|doc| doc.run.as_ref().ok());
            // Eligibility checks tied to this `earlier` snapshot, before external reads.
            let mut days_wait = None;
            match gate {
                StartGate::Operator => {}
                StartGate::Due => match &r.prepare {
                    None => return Ok(StartOutcome::NotDue),
                    Some(Prepare::After(first)) => {
                        let first = self.run(first).await?;
                        let out = first.filter(|run| run.state == State::Published);
                        let out = out.and_then(|run| ended(&run));
                        if !out.is_some_and(|at| follows(own, at)) {
                            return Ok(StartOutcome::NotDue);
                        }
                    }
                    Some(Prepare::EveryDays(_)) => {
                        let days = figures.every_days(r).unwrap_or(u64::MAX);
                        let wait = i64::try_from(days).ok().and_then(Duration::try_days);
                        let wait = wait.context("every_days is too large")?;
                        let now = self.now();
                        let counts = |run: &&Run| run.state != State::Abandoned;
                        if own
                            .filter(counts)
                            .and_then(ended)
                            .is_some_and(|at| now < at + wait)
                        {
                            return Ok(StartOutcome::NotDue);
                        }
                        days_wait = Some(wait);
                    }
                },
                StartGate::After { from, at } => {
                    if !matches!(&r.prepare, Some(Prepare::After(first)) if first == from)
                        || !follows(own, at)
                    {
                        return Ok(StartOutcome::NotDue);
                    }
                }
            }
            // Forge and GitHub reads run without holding the repository's turn, so commands on
            // the repository and `health` never wait for a fetch.
            let forge = self.forge.as_ref();
            let (view, base_rev) = self.view_with_rev(r, &abandoned).await?;
            if let Some(wait) = days_wait
                && !view
                    .last
                    .as_ref()
                    .is_none_or(|last| self.now() >= last.at + wait)
            {
                return Ok(StartOutcome::NotDue);
            }
            let no = |why: String| Ok(StartOutcome::Started(Started::No(why)));
            if !view.is_new(forge, r).await? {
                let tag = view.last.map_or_else(String::new, |l| l.since.tag);
                return no(format!("nothing is new in {repo} since {tag}"));
            }
            let by_file = r.how.next() == Next::File;
            let held = match by_file {
                true => Some(view.held(forge, r).await?),
                false => None,
            };
            let scheme = cut::scheme(r)?;
            let used = || {
                let used = view.tagged.iter().chain(&abandoned).chain(&held);
                used.map(String::as_str)
            };
            // One that is on `main` and was not released is the one to release.
            let landed = held
                .as_deref()
                .filter(|v| scheme.after(view.version(), v) && !abandoned.iter().any(|a| a == v));
            let version = match (version, landed) {
                (Some(asked), Some(landed)) if asked != landed => {
                    return no(format!("main of {repo} already holds {landed}"));
                }
                (Some(asked), None) if used().any(|v| v == asked) => {
                    return no(format!("{asked} was used before"));
                }
                (Some(asked), _) if !scheme.after(view.version(), asked) => {
                    let last = view.version().unwrap_or("no release");
                    return no(format!("{asked} is no version of {repo} after {last}"));
                }
                (Some(asked), _) => asked.to_owned(),
                (None, Some(landed)) => landed.to_owned(),
                (None, None) => scheme.next(used(), self.now().date_naive())?,
            };
            let at = utc_stamp(self.now());
            let mut doc = json!({
                "repo": repo, "id": id, "state": "preparing", "started_at": at, "version": version,
                "steps": [{ "name": "version", "state": "open", "at": at }],
            });
            if let Some(earlier) = &earlier
                && let Some(numbers) = earlier.value.get("abandoned")
            {
                doc["abandoned"] = numbers.clone();
            }
            let mut changes = Vec::new();
            if let Some(last) = &view.last {
                // Up to the cut, where it is known: what landed after it is not in this release.
                let found = match landed {
                    Some(_) => view.landed(forge, r, &abandoned, None).await?,
                    None => None,
                };
                let new = view.up_to(found.map_or(view.line.len() - 1, |(_, at)| at));
                changes = cut::changes(forge, repo, new, &[], &figures).await?;
                doc["since"] = json!(last.since);
                doc["changes"] = json!(changes);
            }
            if !by_file {
                let main = &view.seen.main;
                doc["commit"] = json!(main);
                doc["note"] = json!(cut::note(forge, r, main, &version, &changes, &figures).await?);
                set_step(&mut doc, "version", json!({ "state": "done", "at": at }));
            }
            Run::read(doc.clone()).context("the new run")?;
            let _turn = self.take(repo).await;
            let current_run = run::of(self.hub.as_ref(), repo).await?;
            let current_base = self.base_revision(repo).await?;
            if current_run.as_ref().map(|d| d.revision) != earlier.as_ref().map(|d| d.revision)
                || current_base != base_rev
            {
                // Re-read and re-evaluate eligibility against the new run or base state.
                continue;
            }
            if record_started && let Some(decided) = self.complete_started(repo, id).await? {
                return Ok(StartOutcome::Started(decided));
            }
            let key = run::key(repo)?;
            if let Some(earlier) = &earlier {
                if let Ok(run) = &earlier.run {
                    waive::remember(self.hub.as_ref(), run).await?;
                    self.flush_withdraw(run).await?;
                }
                past::settle(self.hub.as_ref(), repo, earlier).await?;
                settle_started(self.hub.as_ref(), repo, earlier).await?;
            }
            // The earlier run is over. What it left that cannot be read would stop this one too.
            waits::clear(self.hub.as_ref(), repo).await?;
            heard::clear(self.hub.as_ref(), repo).await?;
            if record_started {
                let (open_at, open_doc) = match record_started_open(
                    self.hub.as_ref(),
                    id,
                    repo,
                    earlier.as_ref().map(|d| d.revision),
                    &doc,
                )
                .await?
                {
                    Ok(open) => open,
                    Err(decided) => return Ok(StartOutcome::Started(decided)),
                };
                let started = self
                    .finish_started_open(repo, id, open_at, open_doc)
                    .await?;
                if started == Started::Yes && view.last.is_none() {
                    self.prune_reviews(repo, &view).await;
                }
                return Ok(StartOutcome::Started(started));
            }
            match &earlier {
                None => self.hub.doc_create(&key, doc).await?,
                Some(earlier) => self.hub.doc_update(&key, doc, earlier.revision).await?,
            };
            tracing::info!(%repo, %id, %version, "a release is prepared");
            // A first release has no base to pin and only ages out old receipts.
            if view.last.is_none() {
                self.prune_reviews(repo, &view).await;
            }
            self.wake();
            return Ok(StartOutcome::Started(Started::Yes));
        }
    }

    /// Record the wish of a `release-prepare` tick for the start drive beside the messages, so
    /// the event handler does no forge or GitHub reads and a restart loses no wish. Each
    /// successful write wakes that repository's start drive at once so a later write error cannot
    /// strand earlier repositories.
    pub async fn ask_due(&self, id: &str, until: Time) -> Result<()> {
        let figures = self.figures();
        for r in &self.list.releases {
            if figures.serves(&r.repo) {
                if r.prepare.is_some() {
                    let due = want::Due {
                        id: id.to_owned(),
                        until,
                    };
                    want::set_due(self.hub.as_ref(), &r.repo, due).await?;
                    if let Some(wake) = self.start_wakes.get(&r.repo) {
                        wake.notify_one();
                    }
                }
            } else {
                // No run of it takes them away. The next look does, beside the messages.
                let mut unserved = self.unserved.lock().unwrap_or_else(PoisonError::into_inner);
                unserved.insert(r.repo.clone());
                drop(unserved);
                self.wake();
            }
        }
        self.wake();
        Ok(())
    }

    /// Record the wish of `evt.release.published` for the start drive beside the messages.
    pub async fn ask_after(&self, repo: &str, id: &str, at: Time, until: Time) -> Result<()> {
        let figures = self.figures();
        for r in &self.list.releases {
            if figures.serves(&r.repo)
                && matches!(&r.prepare, Some(Prepare::After(first)) if first == repo)
            {
                let after = want::After {
                    id: id.to_owned(),
                    from: repo.to_owned(),
                    at,
                    until,
                };
                want::set_after(self.hub.as_ref(), &r.repo, after).await?;
                if let Some(wake) = self.start_wakes.get(&r.repo) {
                    wake.notify_one();
                }
            }
        }
        self.wake();
        Ok(())
    }

    /// Act on every recorded start wish beside the messages and beside open-run looks, with each
    /// repository driven independently so one slow fetch never delays or expires another.
    pub async fn drive_starts(self: Arc<Self>) {
        let loops = self
            .list
            .releases
            .iter()
            .map(|r| self.drive_starts_for(r))
            .collect();
        join_all(loops).await;
    }

    async fn drive_starts_for(&self, r: &Entry) {
        let clock = self.hub.clock();
        let Some(wake) = self.start_wakes.get(&r.repo) else {
            return;
        };
        loop {
            let next = self.advance_starts_for(r).await;
            let later = async {
                match next {
                    Some(at) => clock.until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = wake.notified() => {}
                () = later => {}
            }
        }
    }

    /// Try each recorded start wish whose time has come across all repositories independently,
    /// once. When the next retry is due.
    pub async fn advance_starts(&self) -> Option<Time> {
        let passes = self
            .list
            .releases
            .iter()
            .map(|r| self.advance_starts_for(r))
            .collect();
        join_all(passes).await.into_iter().flatten().min()
    }

    async fn advance_starts_for(&self, r: &Entry) -> Option<Time> {
        let wants = match want::read(self.hub.as_ref(), &r.repo).await {
            Ok(wants) => {
                self.want_trouble
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&r.repo);
                wants
            }
            Err(e) => {
                let why = line(&format!("{e:#}"));
                tracing::warn!(repo = %r.repo, %why, "start wishes cannot be read");
                self.want_trouble
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(r.repo.clone(), why);
                return Some(self.now() + self.figures().retry_every);
            }
        };
        let mut next: Option<Time> = None;
        for wish in wants
            .due
            .map(StartWish::Due)
            .into_iter()
            .chain(wants.after.map(StartWish::After))
        {
            if let Some(at) = self.try_wish(r, wish).await {
                next = Some(next.map_or(at, |old| old.min(at)));
            }
        }
        next
    }

    fn retry_at(&self, repo: &str, kind: &'static str, id: &str) -> Option<Time> {
        let retries = self
            .start_retries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        retries
            .get(&(repo.to_owned(), kind))
            .filter(|(saved, _)| saved == id)
            .map(|(_, at)| *at)
    }

    fn set_retry(&self, repo: &str, kind: &'static str, next: Option<(String, Time)>) {
        let mut retries = self
            .start_retries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let key = (repo.to_owned(), kind);
        match next {
            Some(entry) => {
                retries.insert(key, entry);
            }
            None => {
                retries.remove(&key);
            }
        }
    }

    async fn try_wish(&self, r: &Entry, wish: StartWish) -> Option<Time> {
        let figures = self.figures();
        let (kind, id, until) = (wish.kind(), wish.id(), wish.until());
        let clear = async |now: Time| -> Option<Time> {
            self.set_retry(&r.repo, kind, None);
            if let Err(e) = wish.clear(self.hub.as_ref(), &r.repo).await {
                tracing::warn!(repo = %r.repo, why = %line(&format!("{e:#}")), "start wish not cleared");
                return Some(now + figures.retry_every);
            }
            None
        };
        let now = self.now();
        if !figures.serves(&r.repo) || !wish.eligible(r) || now > until {
            return clear(now).await;
        }
        if let Some(at) = self.retry_at(&r.repo, kind, id)
            && now < at
        {
            return Some(at);
        }
        let failed = self.start_gated(r, id, wish.gate()).await;
        let now = self.now();
        if failed.is_none() || now >= until {
            return clear(now).await;
        }
        let at = (now + figures.retry_every).min(until);
        self.set_retry(&r.repo, kind, Some((id.to_owned(), at)));
        Some(at)
    }

    /// Start what is due at the tick `id`. The repositories that could not be read, each
    /// with the reason.
    pub async fn start_due(&self, id: &str) -> Vec<String> {
        let mut failed = Vec::new();
        for r in &self.list.releases {
            if self.figures().serves(&r.repo) {
                failed.extend(self.start_gated(r, id, StartGate::Due).await);
            } else {
                // No run of it takes them away. The next look does, beside the messages.
                let mut unserved = self.unserved.lock().unwrap_or_else(PoisonError::into_inner);
                unserved.insert(r.repo.clone());
            }
        }
        failed
    }

    /// Start what the list has follow a release of `repo`, which came out `at` with the
    /// event `id`.
    pub async fn start_after(&self, repo: &str, id: &str, at: Time) -> Vec<String> {
        let mut failed = Vec::new();
        for r in &self.list.releases {
            if self.figures().serves(&r.repo)
                && matches!(&r.prepare, Some(Prepare::After(first)) if first == repo)
            {
                let gate = StartGate::After { from: repo, at };
                failed.extend(self.start_gated(r, id, gate).await);
            }
        }
        failed
    }

    async fn start_gated(&self, r: &Entry, id: &str, gate: StartGate<'_>) -> Option<String> {
        let started = self.start_one_gated(&r.repo, id, None, gate, false).await;
        let why = match started {
            Ok(StartOutcome::Started(Started::Yes)) | Ok(StartOutcome::NotDue) => None,
            Ok(StartOutcome::Started(Started::No(why))) => {
                tracing::info!(repo = %r.repo, %why, "no run");
                None
            }
            Err(e) => Some(line(&format!("{e:#}"))),
        };
        let mut trouble = self.trouble.lock().unwrap_or_else(PoisonError::into_inner);
        match &why {
            Some(why) => trouble.insert(r.repo.clone(), why.clone()),
            None => trouble.remove(&r.repo),
        };
        why.map(|why| format!("{}: {why}", r.repo))
    }

    async fn run(&self, repo: &str) -> Result<Option<Run>> {
        let doc = run::of(self.hub.as_ref(), repo).await?;
        let read = doc.map(|doc| doc.run).transpose();
        read.with_context(|| format!("the run of {repo} cannot be read"))
    }

    // --- Going on -----------------------------------------------------------------------

    /// Take every open run as far as it goes, again and again: when it is woken, when a
    /// step is to be tried again, and every `look_every`. The service runs it beside its
    /// messages, from its start, so a run goes on after a restart without waiting for one.
    /// What the forge says of an issue is taken in between, and only what matters to a run has
    /// it looked at.
    pub async fn drive(self: Arc<Self>) {
        let clock = self.hub.clock();
        loop {
            let mut next = self.advance_all().await;
            loop {
                let synced = async {
                    match &self.syncer {
                        Some(syncer) => syncer.ended().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    () = self.wake.notified() => break,
                    () = synced => break,
                    () = clock.until(next) => break,
                    () = self.told.notified() => {}
                }
                if let Some(again) = self.take_told().await {
                    next = next.min(again);
                }
            }
        }
    }

    /// Every open run once. When to look again.
    pub async fn advance_all(&self) -> Time {
        let mut next = self.now() + self.figures().look_every;
        for r in &self.list.releases {
            if let Some(at) = self.advance(r).await {
                next = next.min(at);
            }
        }
        next
    }

    /// Take the open run of a repository as far as it goes. When it is to be tried again;
    /// `None`: there is nothing for this unit to do now. Who wants the repository meanwhile does
    /// not wait for that: the look is given up where it is, and then begins anew.
    pub async fn advance(&self, r: &Entry) -> Option<Time> {
        let turn = self.turns.get(&r.repo)?;
        loop {
            let _turn = turn.look().await;
            tokio::select! {
                biased;
                () = turn.is_wanted() => {}
                next = self.go(r) => return next,
            }
            tracing::info!(repo = %r.repo, "a look is given up for a request, and made anew");
        }
    }

    /// One look at the open run of a repository. It can be dropped at any wait, as by a stop of the
    /// service: each step is written down around what it does outside. From the tag on the forge on
    /// it keeps its turn ([`Self::keep_turn`]): the release is out, and no command may end the run
    /// before that is written down.
    async fn go(&self, r: &Entry) -> Option<Time> {
        let figures = self.figures();
        match self.pass(r, &figures).await {
            Ok(next) => {
                let mut held_up = self.held_up.lock().unwrap_or_else(PoisonError::into_inner);
                held_up.remove(&r.repo);
                next
            }
            Err(e) => Some(self.held_up(&r.repo, &e, &figures)),
        }
    }

    /// The hub kept a look from its end, so nothing can be written about it there either:
    /// `health` says it until one went well. When to try again.
    fn held_up(&self, repo: &str, e: &anyhow::Error, figures: &Figures) -> Time {
        let (now, why) = (self.now(), line(&format!("{e:#}")));
        tracing::warn!(%repo, %why, "a look was held up");
        let mut held_up = self.held_up.lock().unwrap_or_else(PoisonError::into_inner);
        let since = held_up.get(repo).map_or(now, |(since, _)| *since);
        held_up.insert(repo.to_owned(), (since, why));
        now + figures.retry_every
    }

    /// One look at a repository. An error is one that its run cannot say.
    async fn pass(&self, r: &Entry, figures: &Figures) -> Result<Option<Time>> {
        // What the settings say of it holds whatever becomes of the rest.
        let served = figures.serves(&r.repo);
        match served {
            true => self.set_idle(&r.repo, None),
            false => self.idles(&r.repo).await?,
        }
        // What was said of issues and cannot be read keeps nothing from its look. A run stops for
        // it below; `health` says it also where there is none.
        let unread = match self.take_issues(r, figures).await {
            Err(e) if !e.is::<HubError>() => Some(e),
            told => told.map(|_| None)?,
        };
        let next = match served {
            true => self.served(r, figures).await?,
            false => {
                self.prune_unserved(r).await;
                None
            }
        };
        unread.map_or(Ok(next), Err)
    }

    async fn served(&self, r: &Entry, figures: &Figures) -> Result<Option<Time>> {
        let began = self.now();
        let went = match self.go_on(r, figures).await {
            Ok(next) => {
                let again = self.say(&r.repo, figures).await;
                again.map(|again| [next, again].into_iter().flatten().min())
            }
            Err(e) => Err(e),
        };
        if went.as_ref().is_err_and(|e| e.is::<HubError>()) {
            return went;
        }
        let due = self.tell(&r.repo, began, figures).await?;
        went.map(|next| [next, due].into_iter().flatten().min())
    }

    /// The rows of the repository's landings, as the hub has them now.
    async fn rows<'a>(&'a self, repo: &'a str) -> Result<Rows<'a>> {
        self.copies.rows(self.hub.as_ref(), repo).await
    }

    /// The number of the wish for the sync up to this cut.
    fn asked_sync(&self, repo: &str, cut: &str) -> Option<u64> {
        let syncs = self.syncs.lock().unwrap_or_else(PoisonError::into_inner);
        let asked = syncs.get(repo).filter(|(of, _)| of == cut);
        asked.map(|(_, asked)| *asked)
    }

    /// The sync that was asked for. `None`: the next look asks for one.
    fn set_sync(&self, repo: &str, asked: Option<(String, u64)>) {
        let mut syncs = self.syncs.lock().unwrap_or_else(PoisonError::into_inner);
        match asked {
            Some(asked) => syncs.insert(repo.to_owned(), asked),
            None => syncs.remove(repo),
        };
    }

    fn set_idle(&self, repo: &str, what: Option<(String, Option<String>)>) {
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        match what {
            Some(what) => idle.insert(repo.to_owned(), what),
            None => idle.remove(repo),
        };
    }

    /// Look at the run of a repository that the settings do not name, and take it no further.
    /// `health` says that it waits. The operator is told of one that cannot be read, as of any
    /// other: naming the repository would not mend it.
    async fn idles(&self, repo: &str) -> Result<()> {
        let hub = self.hub.as_ref();
        let Some(mut doc) = run::of(hub, repo).await? else {
            self.set_idle(repo, None);
            return Ok(());
        };
        self.reconcile_doc(&mut doc).await?;
        let unnamed = status::unnamed(repo);
        match &doc.run {
            Err(e) => {
                let why = line(&format!("{e:#}"));
                let state = self.published_state(repo, &doc).await?;
                let (what, ends) = match state {
                    PublishedState::Published => (
                        format!(
                            "the run of {repo} cannot be read: {why}. {unnamed} either. The \
                             release is already published, so it cannot be abandoned: repair the \
                             document and name {repo} in `serves` to finish publication"
                        ),
                        None,
                    ),
                    PublishedState::Unknown => (
                        format!(
                            "the run of {repo} cannot be read: {why}. {unnamed} either. Whether \
                             the release is already tagged on the forge could not be checked; \
                             restore forge access, or repair the document and name {repo} in \
                             `serves`"
                        ),
                        None,
                    ),
                    PublishedState::No => (
                        format!(
                            "the run of {repo} cannot be read: {why}. {unnamed} either. The \
                             command ends the run"
                        ),
                        Some(run::way_past(repo, &doc.value)),
                    ),
                };
                self.set_idle(repo, Some((what, ends)));
                self.tell_unread(repo, &doc, e, state == PublishedState::Published)
                    .await?;
            }
            Ok(run) => {
                let open = !run.state.over();
                let idle = if open {
                    let (what, ends) = match self.published_state(repo, &doc).await? {
                        PublishedState::Published => (
                            format!(
                                "the run of {repo} waits: {unnamed}. The release is already \
                                 published, so it cannot be abandoned: name it there to finish \
                                 publication"
                            ),
                            None,
                        ),
                        PublishedState::Unknown => (
                            format!(
                                "the run of {repo} waits: {unnamed}. Whether the release is \
                                 already tagged on the forge could not be checked; restore forge \
                                 access or name it there"
                            ),
                            None,
                        ),
                        PublishedState::No => (
                            format!(
                                "the run of {repo} waits: {unnamed}. Name it there, or the \
                                 command ends the run"
                            ),
                            Some(run::way_past(repo, &doc.value)),
                        ),
                    };
                    Some((what, ends))
                } else {
                    None
                };
                self.set_idle(repo, idle);
                let of = Of {
                    repo,
                    run: Some(stops::Run {
                        id: &run.id,
                        version: run.version.as_deref(),
                    }),
                };
                stops::is_read(hub, &of).await?;
            }
        }
        Ok(())
    }

    async fn go_on(&self, r: &Entry, figures: &Figures) -> Result<Option<Time>> {
        let Some(doc) = run::of(self.hub.as_ref(), &r.repo).await? else {
            return Ok(None);
        };
        // `status` names one that cannot be read.
        let Ok(run) = doc.run else { return Ok(None) };
        let mut held = Held {
            value: doc.value,
            revision: doc.revision,
            run,
        };
        // A withdrawal recorded on the run (also by `withdraw` or `abandon`) goes out once.
        self.flush_withdraw(&held.run).await?;
        if held.run.state.over() {
            return Ok(None);
        }
        if self.reconcile_published(&mut held).await? {
            return Ok(None);
        }
        if held.run.stop.is_some() {
            return Ok(None);
        }
        if !self.figures.taken() {
            return Ok(None);
        }
        if held.run.state == State::Preparing
            && held.run.stop.is_none()
            && let Err(e) = self.hold(r, &held.run).await
        {
            if e.is::<HubError>() {
                return Err(e);
            }
            let steps = ["version", "needs"].into_iter().chain(STEPS);
            let step = steps
                .chain(on_github(r).iter().copied())
                .find(|step| !held.run.done(step));
            return self
                .failed(&mut held, step.unwrap_or("reviews"), &e, figures)
                .await;
        }
        // `late`: something came between the recheck and the tag.
        let (mut again, mut late) = (false, false);
        loop {
            let figures = &self.figures();
            if held.run.state.over() || held.run.stop.is_some() {
                return Ok(None);
            }
            if held.run.state == State::Publishing && held.run.done(TAG) {
                return Box::pin(self.publish(r, &mut held, figures)).await;
            }
            // Also what came while a step took its time: a blocker counts until the tag.
            match self.take_issues(r, figures).await {
                Ok(_) => {}
                Err(e) if e.is::<HubError>() => return Err(e),
                Err(e) => return self.failed(&mut held, "blockers", &e, figures).await,
            }
            let (step, went) = if held.run.state == State::Preparing && !held.run.done("version") {
                ("version", self.version(r, &mut held, figures).await)
            } else if held.run.state == State::Preparing && !held.run.done("needs") {
                ("needs", self.needs(r, &mut held).await)
            } else if held.run.state == State::Preparing
                && !STEPS.iter().all(|step| held.run.done(step))
            {
                let mut step = STEPS[0];
                match self.prove(r, &mut held, figures, &mut step).await {
                    Ok(Looked::On) => (step, Ok(Went::On)),
                    Ok(Looked::Waits(next)) => return Ok(next),
                    Err(e) => (step, Err(e)),
                }
            } else if held.run.state == State::Preparing
                && !again
                && held
                    .run
                    .step("reviews")
                    .is_some_and(|s| s.state == StepState::Done)
                && !match self.reviews_stand(&held.run).await {
                    Ok(stand) => stand,
                    Err(e) if e.is::<HubError>() => return Err(e),
                    Err(e) => return self.failed(&mut held, "reviews", &e, figures).await,
                }
            {
                again = true;
                tracing::warn!(repo = %r.repo, "a review counts no longer, by the revoked bridges");
                let open = json!({ "state": "open", "at": utc_stamp(self.now()) });
                set_step(&mut held.value, "reviews", open);
                self.save(&mut held).await?;
                continue;
            } else if held.run.state == State::Preparing
                && !again
                && held
                    .run
                    .step("blockers")
                    .is_some_and(|s| s.state == StepState::Done)
                && match self.has_blocker_cause(&held.run).await {
                    Ok(has) => has,
                    Err(e) if e.is::<HubError>() => return Err(e),
                    Err(e) => return self.failed(&mut held, "blockers", &e, figures).await,
                }
            {
                again = true;
                let open = json!({ "state": "open", "at": utc_stamp(self.now()) });
                set_step(&mut held.value, "blockers", open);
                self.save(&mut held).await?;
                continue;
            } else if held.run.state == State::Preparing
                && let Some(step) = on_github(r).iter().find(|step| match **step {
                    SYNC => !held
                        .run
                        .step(SYNC)
                        .is_some_and(|s| s.state == StepState::Done),
                    _ => !held.run.done(step),
                })
            {
                let looked = match *step {
                    SYNC => self.on_github(r, &mut held, figures).await,
                    _ => self.rehearse(r, &mut held, figures).await,
                };
                match looked {
                    Ok(Looked::On) => (*step, Ok(Went::On)),
                    Ok(Looked::Waits(next)) => return Ok(next),
                    Err(e) => (*step, Err(e)),
                }
            } else {
                let mut step = RECHECK;
                let seen = waits::revision(self.hub.as_ref(), &r.repo).await?;
                match self.decide(r, &mut held, &mut step).await {
                    Ok(Decided::Done) => {
                        if held.run.state != State::Publishing || !self.figures.taken() {
                            return Ok(None);
                        }
                        // It was there.
                        if held.run.done(TAG) {
                            continue;
                        }
                        let Some(publisher) = self.publisher.as_deref() else {
                            return Ok(None);
                        };
                        // What is out cannot be taken back, so all that follows has to be
                        // possible first.
                        match publisher.can_check(r) {
                            Err(e) => (RECHECK, Err(Late(format!("{e:#}")).into())),
                            Ok(()) => {
                                // The recheck took its time, and a blocker that was closed by
                                // hand since is in no list any more. So it is decided again
                                // where anything came meanwhile, whoever took it.
                                match self.lets_out(r, figures, seen).await {
                                    Ok(true) => {}
                                    // Other repositories and the operator have their turn.
                                    Ok(false) if late => {
                                        return Ok(Some(self.now() + figures.retry_every));
                                    }
                                    Ok(false) => {
                                        late = true;
                                        continue;
                                    }
                                    Err(e) if e.is::<HubError>() => return Err(e),
                                    Err(e) => {
                                        let step = "blockers";
                                        return self.failed(&mut held, step, &e, figures).await;
                                    }
                                }
                                match Box::pin(self.make_tag(r, &mut held, publisher)).await {
                                    Ok(()) => continue,
                                    Err(e) => (TAG, Err(e)),
                                }
                            }
                        }
                    }
                    Ok(Decided::Reopened) => {
                        if again {
                            return Ok(Some(self.now() + figures.retry_every));
                        }
                        again = true;
                        continue;
                    }
                    Err(e) => (step, Err(e)),
                }
            };
            match went {
                Ok(Went::On) => {}
                Ok(Went::Waits) => {
                    self.open(&mut held, step).await?;
                    return Ok(None);
                }
                Err(e) if e.is::<HubError>() => return Err(e),
                Err(e) => return self.failed(&mut held, step, &e, figures).await,
            }
        }
    }

    /// Let the run go on to its tag, if nothing that it waits for has changed since its waits were
    /// at `seen`, whoever changed it. `false`: it is to be decided on again. What was said of other
    /// issues is taken without that, a few times.
    async fn lets_out(&self, r: &Entry, figures: &Figures, seen: Option<Revision>) -> Result<bool> {
        let (hub, repo) = (self.hub.as_ref(), r.repo.as_str());
        for _ in 0..3 {
            if self.take_issues(r, figures).await? {
                return Ok(false);
            }
            let quiet = heard::quiet(hub, repo).await?;
            // After that: another process writes the waits before it takes off what it read.
            if waits::revision(hub, repo).await? != seen {
                return Ok(false);
            }
            if let Some(at) = quiet
                && heard::let_out(hub, repo, at).await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Tell the operator of each stop of the run, once. `began`: when this look at it did.
    /// When the next one is to be told of.
    async fn tell(&self, repo: &str, began: Time, figures: &Figures) -> Result<Option<Time>> {
        let hub = self.hub.as_ref();
        let Some(doc) = run::of(hub, repo).await? else {
            return Ok(None);
        };
        let run = match &doc.run {
            Ok(run) => run,
            Err(e) => {
                let published =
                    self.published_state(repo, &doc).await? == PublishedState::Published;
                return self.tell_unread(repo, &doc, e, published).await;
            }
        };
        let waits = match waits_of(hub, run).await {
            Err(e) if e.is::<HubError>() => return Err(e),
            waits => waits,
        };
        // Of those that cannot be read, nothing that only they say begins or ends.
        let known = waits.is_ok();
        let mut met = Vec::new();
        for stall in status::stalls(run, &waits, &self.list) {
            let Some(alert) = stall.alert else { continue };
            // What else a run waits for is not looked at once it has stopped.
            let now = match run.stop.is_some() {
                true => When::Held,
                false => When::Now,
            };
            let later = match now {
                When::Now => When::After(figures.stop_wait),
                now => now,
            };
            let (mut id, mut at) = (None, None);
            let check = match alert {
                Alert::NoReceipt(_) | Alert::Other { .. } => WAITS,
                _ => "run",
            };
            let (cause, of, when) = match alert {
                Alert::Stopped { id: own, at: since } => {
                    (id, at) = (own, Some(since));
                    ("stopped".to_owned(), None, When::Now)
                }
                Alert::NotRun(of) => ("not_run".to_owned(), Some(of), now),
                Alert::Unread(of) => ("unread".to_owned(), Some(of.to_owned()), now),
                Alert::NoReceipt(commit) => ("no_receipt".to_owned(), Some(commit), now),
                Alert::Other { cause, of, kept } => {
                    let when = if kept { When::Held } else { later };
                    (cause, Some(of), when)
                }
                Alert::Need(need) => {
                    let when = match self.brings(run, &need, began, figures).await? {
                        true => When::Held,
                        false => later,
                    };
                    let of = format!("{} {}", need.repo, need.value);
                    ("need".to_owned(), Some(of), when)
                }
            };
            met.push(Stop {
                cause,
                of,
                step: Some(stall.step),
                reason: line(&stall.reason),
                command: stall.command,
                check: check.into(),
                id,
                at,
                when,
            });
        }
        let of = Of {
            repo,
            run: Some(stops::Run {
                id: &run.id,
                version: run.version.as_deref(),
            }),
        };
        // The documents say what the last look found, so what is not there is gone.
        let next = stops::keep(hub, &of, &met, |check| known || check != WAITS).await?;
        stops::send(hub, &of).await?;
        Ok(next)
    }

    /// Tell the operator that the run's document cannot be read, once.
    async fn tell_unread(
        &self,
        repo: &str,
        doc: &run::Doc,
        why: &anyhow::Error,
        published: bool,
    ) -> Result<Option<Time>> {
        let value = &doc.value;
        let id = value["id"].as_str().filter(|id| is_id(id));
        let of = Of {
            repo,
            run: Some(stops::Run {
                id: id.unwrap_or("unknown"),
                version: None,
            }),
        };
        let stall = status::unread_run(repo, value, why, published);
        let stop = Stop {
            cause: stops::UNREAD.into(),
            of: Some(stops::RUN.into()),
            step: Some(stall.step),
            reason: line(&stall.reason),
            command: stall.command,
            check: "run".into(),
            id: None,
            at: None,
            when: When::Now,
        };
        // What else the run waited for is not known.
        let next = stops::keep(self.hub.as_ref(), &of, &[stop], |check| check == "run").await?;
        stops::send(self.hub.as_ref(), &of).await?;
        Ok(next)
    }

    /// Whether what the run needs comes without a person: by a run of the other repository, or
    /// by its sync. Each tells of its own stop.
    async fn brings(&self, run: &Run, need: &Need, began: Time, figures: &Figures) -> Result<bool> {
        match need.names {
            Names::Release => {
                let other = run::of(self.hub.as_ref(), &need.repo).await?;
                let other = other.and_then(|doc| doc.run.ok());
                // One that is out has its tag on the forge soon.
                Ok(figures.serves(&need.repo)
                    && other.is_some_and(|other| {
                        let goes = !other.state.over() || other.state == State::Published;
                        goes && other.version.is_none_or(|v| v == need.value)
                    }))
            }
            Names::Commit => {
                let since = run
                    .step("needs")
                    .and_then(|s| parse_stamp(s.at.as_deref()?));
                let syncer = self.syncer.as_ref();
                Ok(self.list.to_github(&need.repo)
                    && syncer.is_some_and(|s| s.brings(&need.repo, since.unwrap_or(began), began)))
            }
        }
    }

    /// Whether the reviews that passed still count, which holds until the tag.
    async fn reviews_stand(&self, run: &Run) -> Result<bool> {
        if run
            .step("reviews")
            .is_none_or(|s| s.state != StepState::Done)
        {
            return Ok(true);
        }
        let revoked = self.rules.now().map_or(Revoked::Unknown, Revoked::Rows);
        reviews::stand(&self.rows(&run.repo).await?, &run.changes, &revoked).await
    }

    /// The version and its cut, where a file holds the version: found on `main`, or asked
    /// for by one issue.
    async fn version(&self, r: &Entry, held: &mut Held, figures: &Figures) -> Result<Went> {
        let forge = self.forge.as_ref();
        let abandoned: Vec<_> = held
            .run
            .abandoned
            .iter()
            .map(|a| a.version.clone())
            .collect();
        let mut view = self.view_of(r, &held.run).await?;
        if held.run.since.is_none() {
            // Its first release, also where a tag has come since the run started.
            view.last = None;
        }
        let waits = waits::of(self.hub.as_ref(), &held.run).await?.waits;
        let after = match &waits.after {
            None => None,
            Some(after) => {
                let at = view.line.iter().position(|l| l.commit == *after);
                Some(at.ok_or_else(|| wrong("the landing to cut after is not on main"))?)
            }
        };
        let found = match (after, r.how.next() == Next::File) {
            (Some(at), false) => {
                let version = held.run.version.clone();
                Some((version.context("the run has no version")?, at))
            }
            _ => view.landed(forge, r, &abandoned, after).await?,
        };
        if let Some((version, at)) = found {
            let commit = view.line[at].commit.clone();
            let mut changes = Vec::new();
            if view.last.is_some() {
                let new = view.up_to(at);
                changes = cut::changes(forge, &r.repo, new, &held.run.changes, figures).await?;
                held.value["changes"] = json!(changes);
            }
            let note = cut::note(forge, r, &commit, &version, &changes, figures).await?;
            held.value["version"] = json!(version);
            held.value["commit"] = json!(commit);
            held.value["note"] = json!(note);
            let mut step = json!({ "state": "done", "at": utc_stamp(self.now()) });
            if held.run.issue.is_none() {
                step["found"] = json!(true);
            }
            set_step(&mut held.value, "version", step);
            self.save(held).await?;
            return Ok(Went::On);
        }
        if held.run.issue.is_none() {
            let after = waits.after.as_deref();
            let issue = self.ask_author(r, &held.run, after, figures).await?;
            held.value["issue"] = json!(issue);
            self.save(held).await?;
        }
        Ok(Went::Waits)
    }

    /// File the one issue of the run, or find the one that an earlier try filed: the key
    /// and the body are the run's, so the forge adaptor makes it once.
    async fn ask_author(
        &self,
        r: &Entry,
        run: &Run,
        after: Option<&str>,
        figures: &Figures,
    ) -> Result<u64> {
        let version = run.version.as_deref().context("the run has no version")?;
        let started = parse_stamp(&run.started_at).context("the run has no start")?;
        let (title, body) = cut::issue(r, run, version);
        let mut key = format!("version:{}:{}", r.repo, run.started_at);
        if let Some(after) = after {
            // Each new cut that needs a version asks for its own.
            key = format!("{key}:{}", after.get(..12).unwrap_or(after));
        }
        let issue = Issue {
            key,
            repo: &r.repo,
            title,
            body,
            first: started,
        };
        issue::file(self.hub.as_ref(), &issue, figures.ask_wait).await
    }

    /// What the cut needs first. One that was met stays so: no tag moves, and no `main`
    /// loses a commit.
    async fn needs(&self, r: &Entry, held: &mut Held) -> Result<Went> {
        let (forge, github) = (self.forge.as_ref(), self.github.as_ref());
        let mut needs = match &held.run.needs {
            Some(needs) => needs.clone(),
            None => {
                let commit = held.run.commit.as_deref();
                let commit = commit.ok_or_else(|| wrong("the run has no cut"))?;
                forge
                    .look(&r.repo)
                    .await
                    .context("the forge cannot be read")?;
                cut::needs(forge, &self.list, r, commit).await?
            }
        };
        for need in needs.iter_mut().filter(|n| !n.met) {
            need.met = cut::met(forge, github, &self.list, need).await?;
        }
        let met = needs.iter().all(|n| n.met);
        if held.run.needs.as_ref() != Some(&needs) || met {
            held.value["needs"] = json!(needs);
            if met {
                let done = json!({ "state": "done", "at": utc_stamp(self.now()) });
                set_step(&mut held.value, "needs", done);
            }
            self.save(held).await?;
        }
        Ok(if met { Went::On } else { Went::Waits })
    }

    /// The step waits, and its last try went well.
    async fn open(&self, held: &mut Held, name: &str) -> Result<()> {
        let as_it_is = held
            .run
            .step(name)
            .is_some_and(|s| s.state == StepState::Open && s.tries.is_none());
        if !as_it_is {
            let step = json!({ "state": "open", "at": utc_stamp(self.now()) });
            set_step(&mut held.value, name, step);
            self.save(held).await?;
        }
        Ok(())
    }

    /// The step could not be done. It is tried again until its limit; then, and at once
    /// where trying again mends nothing, the run stops with the reason. A row of a landing that
    /// cannot be read is of the reviews, whichever look met it.
    async fn failed(
        &self,
        held: &mut Held,
        name: &str,
        error: &anyhow::Error,
        figures: &Figures,
    ) -> Result<Option<Time>> {
        let (now, repo) = (self.now(), held.run.repo.clone());
        let unread = error.downcast_ref::<Unread>();
        let name = if unread.is_some() { "reviews" } else { name };
        // Never overwrite an explicit `set_aside` waiver with a transient retry/stop; track
        // retries on `recheck` instead.
        let name = match held
            .run
            .step(name)
            .is_some_and(|s| s.state == StepState::SetAside)
        {
            true => RECHECK,
            false => name,
        };
        let step = held.run.step(name).filter(|s| s.state == StepState::Open);
        let tries = step.and_then(|s| s.tries).unwrap_or(0) + 1;
        // Without a try that failed it is the limit of a workflow.
        let until = step.filter(|s| s.tries.is_some());
        let until = until.and_then(|s| parse_stamp(s.until.as_deref()?));
        let until = until.unwrap_or_else(|| whole_second_up(now + figures.retry_for));
        let mut reason = match unread {
            Some(unread) => self.past_unread(held, unread).await?,
            None => line(&format!("{error:#}")),
        };
        let at = utc_stamp(now);
        let command = match unread.is_some() || error.is::<Wrong>() {
            true => {
                let entry = self.list.release(&repo).filter(|_| name == "needs");
                if let Some(then) = entry.and_then(cut::moves) {
                    write!(reason, ". Land the mend{then}").unwrap();
                }
                if withdraw_in_doc(&mut held.value, &at, &reason) {
                    remove_step(&mut held.value, question::QUESTION);
                }
                if held.run.state == State::Publishing && held.run.step("tag").is_none() {
                    held.value["state"] = json!("preparing");
                    if let Some(obj) = held.value.as_object_mut() {
                        obj.remove("approval");
                    }
                }
                if run::is_tagged_on_forge(&repo, &held.value) {
                    format!("hgl-ai release again {repo}")
                } else {
                    run::way_past(&repo, &held.value)
                }
            }
            false if error.is::<Late>() => format!("hgl-ai release again {repo}"),
            false if now >= until => {
                reason.push_str(" (tried until the limit)");
                format!("hgl-ai release again {repo}")
            }
            false => {
                tracing::warn!(%repo, step = name, tries, why = %reason, "tried again later");
                let open = json!({
                    "state": "open", "at": utc_stamp(now), "tries": tries,
                    "until": utc_stamp(until),
                });
                set_step(&mut held.value, name, open);
                self.save(held).await?;
                return Ok(Some((now + figures.retry_every).min(until)));
            }
        };
        tracing::warn!(%repo, step = name, why = %reason, "the run stops");
        set_step(
            &mut held.value,
            name,
            json!({ "state": "stopped", "at": at, "tries": tries }),
        );
        held.value["stop"] = json!({
            "id": new_id(), "step": name, "reason": reason, "at": at,
            "command": command,
        });
        self.save(held).await?;
        self.flush_withdraw(&held.run).await?;
        Ok(None)
    }

    /// Write the document over the revision that was read, and only as the contract has it.
    async fn save(&self, held: &mut Held) -> Result<()> {
        let run = Run::read(held.value.clone())?;
        // A new cut, a reopened check or a changed plan can erase the last
        // evidence of an override whose acknowledgement was interrupted.
        if held.run.steps.iter().any(|old| {
            old.state == StepState::SetAside
                && run.step(&old.name).is_none_or(|new| {
                    new.state != StepState::SetAside || new.override_id != old.override_id
                })
        }) {
            waive::remember(self.hub.as_ref(), &held.run).await?;
        }
        let key = run::key(&run.repo)?;
        let value = held.value.clone();
        held.revision = self.hub.doc_update(&key, value, held.revision).await?;
        held.run = run;
        Ok(())
    }
}

/// When a run came to its end.
fn ended(run: &Run) -> Option<Time> {
    parse_stamp(run.ended_at.as_deref()?)
}

/// Whether a release that came out `at` is one that the last run has not followed yet: it
/// came after that run started, or after the end of one that the owner or the operator
/// ended.
fn follows(own: Option<&Run>, at: Time) -> bool {
    let Some(own) = own else { return true };
    let counted = match own.state {
        State::Declined | State::Withdrawn => ended(own),
        state if state.over() => parse_stamp(&own.started_at),
        _ => return false,
    };
    counted.is_none_or(|counted| at > counted)
}

/// Put the step in the place of the one of its name, or after the others.
fn set_step(doc: &mut Value, name: &str, mut step: Value) {
    step["name"] = json!(name);
    if !doc["steps"].is_array() {
        doc["steps"] = json!([]);
    }
    let steps = doc["steps"].as_array_mut().expect("an array");
    match steps.iter_mut().find(|s| s["name"] == name) {
        Some(old) => *old = step,
        None => steps.push(step),
    }
}
