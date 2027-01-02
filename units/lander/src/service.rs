//! The landing service: take the ask, stage the merge, get its gate, judge it
//! on the evidence so far, push once and state the outcome. A restart settles
//! an outstanding push before anything else (v2: crates/gh/src/land/service.rs).
use crate::{
    attempt::NoAnswer,
    builds::{Change, is_service},
    closing,
    count::Counted,
    evidence::{Target, complete_originals},
    follow,
    git::{GitWorkspace, full_head},
    history::{self, History, Remade, View, is_fact, is_news},
    hygiene,
    journal::{
        Asked, Gate, GateUnit, Journal, NotRenewed, Renewal, Renewed, Saved, SentGate, Stuck,
        Unread, UnreadDrop, Works, left,
    },
    landing::{MAIN, Remotes, Stage, Staged, pull_ref},
    loss::{self, Lost},
    overrides::{self, Aside, QUEUE_RENEW, SET_ASIDE, SKIP_MERGE},
    past::{AskedOn, Past, same_inputs},
    plan::{self, State, Told},
    queue::{LandAsk, NotNow, Queue, public_key},
    redact::redact,
    required::Source,
    risk, schema,
    settings::{Figures, Live, Settings, seconds},
    stack::{self, Change as Changes, Stack},
    standing::{End, LINE, Standing, Unmet, blocked, gone, of_target, on, refused, way_past},
    unread::Mended,
    visits::{self, Visits},
};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
#[cfg(test)]
use futures::StreamExt;
use futures::{future::BoxFuture, future::join_all};
use hgl_ai_kit::{
    Answer, Changed, Ctx, Draft, Handled, Hub, HubError, LeaseError, Message, Override, Place,
    Reply, Revision, Running, Service, State as Said, Time, Unit, WayOutcome, hub,
    way::{At, Check},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::{Mutex, MutexGuard, Notify, mpsc, watch};

mod check_rules;
mod gates;
mod intake;
mod judge;
mod needs;
mod rounds;
#[cfg(feature = "integration")]
pub use rounds::{RISK_RETRY, ROUND_REST};
mod told;
mod ways;
#[allow(unused_imports)]
use gates::*;
#[allow(unused_imports)]
use intake::*;
#[allow(unused_imports)]
use judge::*;
#[allow(unused_imports)]
use told::*;
#[allow(unused_imports)]
use ways::*;
mod batch;
mod cancel;
mod merge;
mod train;
use batch::Batch;

/// Seconds that a stop waits for the writes in work, after the `[kit] stop_for` of the message
/// in hand. The service manager has to give a stop at least the sum of both: 80 with the default
/// `stop_for` of 60, within the 90 of systemd's default `TimeoutStopSec`.
const STOP_WAIT: u32 = 20;

/// The two Git ends of a repository. The test tier plays the forge. On any
/// forge a landing needs the receiver's answer (#2962).
#[async_trait]
pub trait Site: Send + Sync {
    /// `held` is what this gave before. `None`: it still fits.
    async fn remotes(
        &self,
        repo: &str,
        s: &Settings,
        held: Option<&Remotes>,
    ) -> Result<Option<Remotes>>;
}

/// The hosts that the settings name.
pub struct Hosts;

#[async_trait]
impl Site for Hosts {
    async fn remotes(
        &self,
        repo: &str,
        s: &Settings,
        held: Option<&Remotes>,
    ) -> Result<Option<Remotes>> {
        let (forge, mirror) = (s.forge.endpoint(repo)?, s.mirror.endpoint(repo)?);
        match held {
            Some(r) if r.forge == forge && r.mirror == mirror => Ok(None),
            _ => Remotes::new(forge, mirror).await.map(Some),
        }
    }
}

#[derive(Default)]
struct Slot {
    journal: Option<Journal>,
    /// The lease keeps the length it was taken with.
    lease_seconds: u32,
    /// The mark moved since the lease was taken.
    fenced: bool,
    /// The lease under which the fence of the staged bases moved last, and where it is.
    fence: Option<(String, String)>,
}

impl Slot {
    /// The fence, if it moved under the lease of now.
    fn held_fence(&self) -> Option<&str> {
        let (lease, fence) = self.fence.as_ref()?;
        (self.journal.as_ref()?.lease_token() == lease).then_some(fence.as_str())
    }

    fn hold_fence(&mut self, fence: &str) {
        let lease = self.journal.as_ref().map(Journal::lease_token);
        self.fence = lease.map(|lease| (lease.to_owned(), fence.to_owned()));
    }
}

/// The slot of one repository. Once the lander stops, nothing that waits for it begins.
struct SlotLock {
    slot: Mutex<Slot>,
    stopping: Arc<AtomicBool>,
}

impl SlotLock {
    /// It never comes once the lander stops: work that is queued ahead of
    /// [Self::last] would else start a write or a push with the lease that is to go.
    async fn lock(&self) -> MutexGuard<'_, Slot> {
        let slot = self.slot.lock().await;
        if self.stopping.load(Ordering::Relaxed) {
            drop(slot);
            return std::future::pending().await;
        }
        slot
    }

    /// For the stop itself, after the use that is under way.
    async fn last(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().await
    }
}

struct Repo {
    slot: SlotLock,
    news: watch::Sender<u64>,
    /// The facts delivered during an attempt. `None`: there is none.
    heard: std::sync::Mutex<Option<Vec<Message>>>,
}

/// What one repository's loop keeps between its rounds. All of it can be
/// lost: the journal, the queue and the events hold what a landing needs.
struct Lane {
    repo: String,
    remotes: Option<Remotes>,
    mark: Option<String>,
    asked: plan::Asked,
    /// Unchanged stale evidence and when it first blocked each ask.
    stale: BTreeMap<String, Stale>,
    /// Loaded again after an error.
    visits: Option<Visits>,
    /// Why the last attempt of an ask had no proof of the risk.
    unproven: BTreeMap<String, String>,
    /// Why the last attempt let none of this round start.
    stuck: Option<String>,
    /// Who brought the owner's word for an ask, and its thread.
    words: BTreeMap<String, String>,
    /// The life of the task that an ask names, where it is not the first.
    lives: BTreeMap<String, u64>,
    /// The gate requests whose builds may not be recorded yet, as the journal has them.
    sent: Vec<SentGate>,
    /// The main of each gate, as the journal has it.
    gates: Vec<AskedOn>,
    /// The asks with a gate request that the builder refused or did not answer. One stays
    /// here while any of its gates waits to be asked for again.
    untaken: BTreeSet<String>,
    /// Where the builder took a gate of an ask (`request`, `main`). Such an ask is under way,
    /// also while another platform of it is in `untaken`.
    taken: BTreeSet<(String, String)>,
    /// Wide (`kit` or `contracts`) asks confirmed to have an active begun gate on `main`
    /// at the last look (`request -> main`).
    wide_begun: BTreeMap<String, String>,
    /// Wide (`kit` or `contracts`) asks whose saved gates on `main` were found neither
    /// running nor ready on the last look, so they do not hold up another wide ask.
    wide_idle: BTreeSet<String>,
    /// Fresh gates whose `AskedOn` rows could not yet be saved after dispatch.
    pending_gates: Vec<Vec<AskedOn>>,
    /// Per-round cache of `doc.builder.build.<asked_at>-*` IDs keyed by `ask_stamp`, shared
    /// between `reconcile_gates` and `Lander::gate`.
    gate_records: std::sync::Mutex<BTreeMap<String, BTreeSet<String>>>,
    /// What each open ask changes, as the last look saw it.
    changes: BTreeMap<String, Changes>,
    /// The asks of this round that a later one can stand on.
    stack: Stack,
    /// `main` commit for which `stack`'s library user graph was loaded.
    stack_libs_main: Option<String>,
    /// Per-look train state. Rebuild from the journal on every look.
    train: Option<train::Train>,
    /// The members of the gate that is saved: a label that only delays a start is late.
    started: BTreeSet<String>,
    /// The tip of a finished gate that stays while the forge reads labels again, and until when.
    rereads: Option<(String, Time)>,
    batch: Batch,
    flow_destination: bool,
    merges: BTreeMap<String, train::Merges>,
    review_ancestry: BTreeMap<(String, String), bool>,
    /// Conflicts that cannot be decided on this look's view of main: `(main, through, reason)`.
    main_wait: BTreeMap<String, (String, u64, String)>,
    /// Why the last formation that tried an ask left it out of the gate.
    passed_over: BTreeMap<String, String>,
    train_recheck_at: Option<Time>,
    gate_wait: Option<String>,
    /// Why nothing is compiled ahead. It holds up no landing, so health shows it beside
    /// the rest and no retry or lease refresh goes by it.
    ahead_stop: Option<String>,
    refused_push: bool,
    /// Synthetic gate heads must never be treated as old PR heads.
    train_tip: Option<String>,
    /// The staged merges that the forge keeps for gates. `None`: not known.
    kept: Option<BTreeSet<String>>,
    /// The landed merge that the second host is still to have on `main`, with the forge's
    /// identity, and the last one that it has.
    owed: Option<(String, String)>,
    mirrored: Option<String>,
    /// The `main`s that Forge has told of.
    mains: follow::Mains,
    /// They are not all read. The next round reads on at once.
    unread: bool,
    /// The last settings that could be read serve the repository.
    served: bool,
}

impl Lane {
    fn new(repo: String) -> Self {
        Self {
            repo,
            remotes: None,
            mark: None,
            asked: BTreeMap::new(),
            stale: BTreeMap::new(),
            visits: None,
            unproven: BTreeMap::new(),
            stuck: None,
            words: BTreeMap::new(),
            lives: BTreeMap::new(),
            sent: Vec::new(),
            gates: Vec::new(),
            untaken: BTreeSet::new(),
            taken: BTreeSet::new(),
            wide_begun: BTreeMap::new(),
            wide_idle: BTreeSet::new(),
            pending_gates: Vec::new(),
            gate_records: std::sync::Mutex::new(BTreeMap::new()),
            changes: BTreeMap::new(),
            stack: Stack::default(),
            stack_libs_main: None,
            train: None,
            started: BTreeSet::new(),
            rereads: None,
            batch: Batch::Unavailable,
            flow_destination: false,
            merges: BTreeMap::new(),
            review_ancestry: BTreeMap::new(),
            main_wait: BTreeMap::new(),
            passed_over: BTreeMap::new(),
            train_recheck_at: None,
            gate_wait: None,
            ahead_stop: None,
            refused_push: false,
            train_tip: None,
            kept: None,
            owed: None,
            mirrored: None,
            mains: follow::Mains::default(),
            unread: false,
            served: false,
        }
    }

    fn retry_delay(&self, figures: &Figures) -> u32 {
        if self.refused_push {
            figures.refusal_retry_seconds
        } else {
            figures.retry_seconds
        }
    }

    /// Whether a saved gate of this ask is under way, so that it keeps its order. A gate that
    /// is `pending` is not, nor is an ask of which the builder took nothing.
    fn under_way(&self, request: &str) -> bool {
        let taken = |row: &AskedOn| {
            let at = (row.request.clone(), row.main.clone());
            !self.untaken.contains(request) || self.taken.contains(&at)
        };
        let mut own = self.gates.iter().filter(|row| row.request == request);
        !self.wide_idle.contains(request) && own.any(|row| !row.pending && taken(row))
    }

    /// Each commit that a merge is known to have left as `main`. Forge tells of this
    /// lander's last landing a little later.
    fn known_mains(&self) -> BTreeSet<&str> {
        let own = self.owed.iter().map(|(merge, _)| merge);
        let own = own.chain(&self.mirrored).map(String::as_str);
        self.mains.known().chain(own).collect()
    }
}

/// In the health check, before the reason.
const UNRECORDED: &str = "a merge by hand is not recorded";
/// Line 1 where the head merged a newer `main` than the one that the forge gave (#4815).
fn older_main(main: &str, newer: &str) -> String {
    format!(
        "the head holds {newer}, which a merge left as main, and main was read at {main}, which \
         lacks it: main is read again"
    )
}

/// How often a head is compared in one turn before a refusal, where each time another merge
/// came meanwhile.
const COMPARISONS: usize = 3;
/// Line 1 while a merge that Forge has told of can still be unread (#4815).
const UNREAD: &str = "the merges that Forge has told of are still read: the change is judged \
                      against main once they are";
/// Line 1 until the forge has read the risk again for the attempt.
const UNPROVEN: &str = "the forge is to read the risk again for the landing";
/// Line 1 while no attempt can start. The reason can be another at each look, so the
/// health check alone has it.
const UNFENCED: &str = "the forge holds no unused mark, so no attempt can start. The health \
                        check landing has the forge's reason. If a push there has no recorded \
                        end, the way past it is the receiver's renew (units/forge/README.md)";
/// Line 5 while `wide.at_once` is 0.
const WIDE_HELD: &str = "no build yet: kit/ and contracts/ landings are held (wide.at_once is 0)";

#[derive(Default)]
struct Judged {
    batch: Option<Batch>,
    standing: Standing,
    /// The EVT place of the newest fact about this change that was counted.
    through: u64,
    /// What came after this judgement, for a minimum tier that it found.
    onward: Option<View>,
    /// EVT boundary of this member's gate, including the current visit.
    after: u64,
    moved: Option<(Time, u64)>,
    main: Option<String>,
    /// The change was judged against `main`, and both are in the workspace.
    fetched: bool,
    /// All that the change has to prove, the changed target first.
    targets: Vec<GateUnit>,
    staged: Option<Staged>,
    /// A conflict with the proposed prefix makes this ask ineligible for its gate.
    prefix_conflict: bool,
    blocking_member: Option<train::BlockingMember>,
    /// The paths that the change can have.
    scope: Vec<String>,
    /// True when the primary target lives under `libs/`.
    is_library: bool,
    /// The owner's rows that chose the unit.
    rows: Value,
    work: Works,
    /// Gate requests still to send, one for each target and platform.
    open: Vec<Draft>,
    /// Why the builder did not take the last one, while the next is not due.
    held: Option<String>,
    /// A build is to be asked for or under way. A gate that cannot be
    /// planned is neither, and leaves the turn to a later ask.
    gating: bool,
    /// The builder or the tester has work of it now.
    running: bool,
    /// A platform has passed on top of asks ahead. That alone lets nothing land.
    begun: bool,
    /// At least one platform failed, even if other platforms still need a result.
    gate_failed: bool,
    /// Its gate stands on asks ahead, or waits for one of them. A gate that cannot be
    /// planned does neither.
    on_top: bool,
    /// All platforms passed on this exact staged base.
    passed_stack: Option<Staged>,
    change: Option<Changes>,
    member_paths: Option<crate::tier::MemberPaths>,
    /// The staged merge that its gate is to stand on, with the requests under it.
    base: Option<(String, Vec<String>)>,
    /// A later ask can stand on this one, as far as its gate goes.
    stands: bool,
}

/// The merge of a head with the staged merge of those ahead. There is no commit of it: its
/// tree stands for the merge.
struct Planned {
    staged: Staged,
    platforms: Vec<String>,
    /// The pull requests under it.
    names: String,
    /// They are more than the figure allows now, in the words of line 5. What is under way
    /// goes on, and nothing more is asked for.
    over: Option<String>,
}

/// The gate requests of one ask.
struct Asking {
    ask: LandAsk,
    requests: Vec<Draft>,
    base: Option<(String, Vec<String>)>,
    /// Another gate of it was not taken, and is not due yet.
    held: bool,
    /// Wide (`kit` or `contracts`) ask whose gate has not begun yet: rechecked against live
    /// `[lander.wide]`, the clock and begun wide asks before saving and sending.
    fresh_wide: bool,
    /// An ask from a repository with only the `repository` unit, whose gate has not begun.
    fresh_repository: bool,
}

impl Asking {
    /// The live settings can still hold this gate before its requests leave.
    fn fresh(&self) -> bool {
        self.fresh_wide || self.fresh_repository
    }

    /// The base of this request, if it is a staged merge.
    fn staged<'a>(&self, request: &'a Draft, gates: &[AskedOn]) -> Option<&'a str> {
        let base = request.body["base"].as_str()?;
        let planned = self
            .base
            .as_ref()
            .is_some_and(|(planned, _)| planned == base);
        let mut saved = gates.iter().filter(|row| row.is_staged());
        (planned || saved.any(|row| row.main == base)).then_some(base)
    }

    fn unkept(&self) -> String {
        format!(
            "{}#{}: its staged base is not kept",
            self.ask.repo, self.ask.pr
        )
    }
}

/// The pull request is still at the head that was asked for.
fn at_head(ask: &LandAsk, head: Option<&str>) -> Result<()> {
    match head {
        None => anyhow::bail!("missing pull request head ref"),
        Some(head) if head != ask.head => Err(gone(
            "BLOCKED",
            format!("the pull request head moved to {head}"),
        )),
        Some(_) => Ok(()),
    }
}

impl Judged {
    /// A scan failure describes the queued head on one published main.
    /// Check the live pull ref first, even when its merge was cached.
    fn check_head(
        &mut self,
        ask: &LandAsk,
        head: Option<&str>,
        path_failure: Option<(String, anyhow::Error)>,
    ) -> bool {
        let why = match at_head(ask, head) {
            Err(why) => why,
            Ok(()) => match path_failure {
                None => return true,
                Some((main, why)) if self.main.as_ref() == Some(&main) => why,
                Some(_) => on(1, "main changed during the train path scan"),
            },
        };
        self.standing.take::<()>(1, Err(why));
        false
    }

    /// Where the gate of `on` stands. What line 5 says of it, unless it passed.
    fn note(&mut self, key: (&str, &str), on: &str, state: State, more: &str) -> Option<String> {
        Some(match state {
            State::Pass(work) => {
                self.work.insert((key.0.to_owned(), key.1.to_owned()), work);
                return None;
            }
            State::Testing(id) => {
                (self.gating, self.running) = (true, true);
                format!("{on}: tests of {id} not in")
            }
            State::Building(id) => {
                (self.gating, self.running) = (true, true);
                format!("{on}: build {id} asked{more}")
            }
            State::Held(why) => {
                self.gating = true;
                self.held = Some(why);
                format!("{on}: no build yet{more}")
            }
            State::Unheard(request) => {
                (self.gating, self.running) = (true, true);
                self.open.push(*request);
                format!("{on}: no reply of the builder yet{more}")
            }
            State::Open(request) => {
                self.gating = true;
                self.open.push(*request);
                format!("{on}: no build yet{more}")
            }
        })
    }

    /// A gate that cannot be planned whole claims no turn.
    fn unplanned(&mut self) {
        self.gating = false;
        self.running = false;
        self.on_top = false;
        self.open.clear();
        self.held = None;
    }

    fn status(&self, ask: &LandAsk, place: (usize, usize)) -> Result<Report> {
        let main = self.main.as_deref();
        let judgement = self.standing.judgement_at(&ask.head, self.through, main);
        let doc = judgement.document(
            &ask.repo,
            ask.pr,
            ask.issue,
            Some(crate::judgement::Ask {
                request: &ask.request,
                place: place.0,
                of: place.1,
            }),
            1,
        );
        ensure!(
            schema::accepts("doc.lander.judgement.v1", &doc),
            "invalid land judgement"
        );
        let mut body = judgement.status(&crate::judgement::Told {
            ask,
            word: self.standing.word.as_deref(),
            units: &self.targets,
            place,
        });
        if let Some(batch) = self.batch {
            batch.show(&mut body);
        }
        ensure!(
            schema::accepts("evt.lander.status.v1", &body),
            "invalid land status"
        );
        Ok(Report::new(doc, body, &self.standing))
    }

    /// `doc.lander.judgement.v1` for a Ready head without an open land ask.
    fn unasked_document(
        &self,
        repo: &str,
        pr: u64,
        issue: Option<u64>,
        head: &str,
    ) -> Result<Value> {
        let main = self.main.as_deref();
        let judgement = self.standing.judgement_at(head, self.through, main);
        let doc = judgement.document(repo, pr, issue, None, 1);
        ensure!(
            schema::accepts("doc.lander.judgement.v1", &doc),
            "invalid land judgement"
        );
        Ok(doc)
    }

    /// The minimum tier is of another main than the one that the status names.
    fn minimum_elsewhere(&self) -> bool {
        let minimum = self.standing.minimum.as_ref();
        minimum.is_some_and(|m| self.main.as_ref() != Some(&m.main))
    }

    fn unproven(&mut self, ask: &LandAsk, place: (usize, usize), why: &str) -> Result<Report> {
        self.standing.replace(1, on(1, why));
        self.status(ask, place)
    }
}

/// The gates of one round, in the order of landing.
struct Ahead {
    eligible: BTreeMap<String, (LandAsk, String)>,
    /// How many more asks can have one.
    left: u32,
    /// All open asks of this round (`request -> pr`), to see saved wide gates ahead of their turn.
    prs: BTreeMap<String, u64>,
    /// Wide (`kit` or `contracts`) asks judged active in this round (`request -> pr`).
    wide_active: BTreeMap<String, u64>,
    /// Wide asks judged in this round whose gate has already begun and is active.
    wide_begun: BTreeSet<String>,
    /// Asks already judged in this round.
    wide_seen: BTreeSet<String>,
    /// Later asks assumed active from `lane.wide_begun` or `lane.gates` when an earlier wide
    /// ask waited on them.
    wide_assumed: BTreeSet<String>,
    /// One of `wide_assumed` was no longer active when judged, so look again at once.
    wide_recheck: bool,
    /// The requests to send once every ask was looked at.
    open: Vec<Asking>,
}

struct IndividualStack<'a> {
    asks: Vec<&'a LandAsk>,
    mirror_refs: Vec<(u64, String)>,
}

impl Ahead {
    fn members(&self, under: &[String], tip: &str) -> Option<IndividualStack<'_>> {
        let mut asks = Vec::new();
        let mut mirror_refs = Vec::new();
        for request in under.iter().map(String::as_str).chain([tip]) {
            let (ask, merge) = self.eligible.get(request)?;
            asks.push(ask);
            mirror_refs.push((ask.pr, merge.clone()));
        }
        Some(IndividualStack { asks, mirror_refs })
    }

    /// Other wide asks currently active: already judged active in this round, confirmed begun
    /// on `main` at the last look, or saved on `main` for a later ask in this round that is not
    /// known idle. Does not skip `lane.untaken`, since one late platform marks the whole ask
    /// untaken even while other platforms are running.
    fn wide_busy(
        &self,
        self_request: &str,
        main: Option<&str>,
        lane: &Lane,
    ) -> Vec<(String, u64, bool)> {
        let mut busy: BTreeMap<String, (u64, bool)> = BTreeMap::new();
        for (req, &pr) in &self.wide_active {
            if req != self_request {
                busy.insert(req.clone(), (pr, false));
            }
        }
        if let Some(main) = main {
            for (req, saved_main) in &lane.wide_begun {
                if req != self_request
                    && saved_main == main
                    && !self.wide_seen.contains(req)
                    && let Some(&pr) = self.prs.get(req)
                {
                    busy.entry(req.clone()).or_insert((pr, true));
                }
            }
            for row in &lane.gates {
                if row.request != self_request
                    && row.main == main
                    && !row.pending
                    && plan::is_area(&row.unit)
                    && !self.wide_seen.contains(&row.request)
                    && !lane.wide_idle.contains(&row.request)
                    && let Some(&pr) = self.prs.get(&row.request)
                {
                    busy.entry(row.request.clone()).or_insert((pr, true));
                }
            }
        }
        let mut out: Vec<_> = busy
            .into_iter()
            .map(|(req, (pr, assumed))| (req, pr, assumed))
            .collect();
        out.sort_by_key(|(_, pr, _)| *pr);
        out
    }
}

impl GateDelay {
    fn observed(&mut self, nonce: &str, now: Time) {
        if self.landing.as_ref().is_none_or(|(id, _)| id != nonce) {
            self.landing = Some((nonce.to_owned(), now));
            self.waiting = true;
        }
    }

    fn requested(&mut self, nonce: &str, sent: Time) {
        if let Some((id, start)) = &self.landing
            && id == nonce
        {
            // Concurrent platform requests may be confirmed in reverse order.
            let ms = (sent - *start).num_milliseconds().max(0);
            if self.waiting || self.last_ms.is_none_or(|last| ms < last) {
                self.last_ms = Some(ms);
                self.waiting = false;
            }
        }
    }

    fn line(&self, repo: &str, now: Time) -> String {
        let mut line = match self.last_ms {
            Some(ms) => format!("{repo}: {ms} ms"),
            None => format!("{repo}: no sample"),
        };
        if self.waiting
            && let Some((_, start)) = &self.landing
        {
            let ms = (now - *start).num_milliseconds().max(0);
            line += &format!(", waiting {ms} ms");
        }
        line
    }
}

pub struct Lander {
    cancellations: cancel::Work,
    hub: Arc<dyn Hub>,
    site: Box<dyn Site>,
    settings: Live,
    holder: String,
    history: Mutex<History>,
    evidence: history::Published,
    evidence_health: watch::Receiver<history::EvidenceHealth>,
    /// EVT was made again. The next start begins a copy of the new one.
    remade: Notify,
    repos: std::sync::Mutex<BTreeMap<String, Arc<Repo>>>,
    trouble: std::sync::Mutex<BTreeMap<String, String>>,
    /// The saved documents that this run could not read and rebuilt.
    mended: Arc<Mended>,
    /// The leases held, each with its length in seconds.
    leases: std::sync::Mutex<BTreeMap<String, u32>>,
    /// The newest EVT place that this run knows of: of an own event, or of the
    /// tail that each attempt reads.
    tail: AtomicU64,
    /// The overrides that were allowed and wait for the journal.
    waiting: std::sync::Mutex<BTreeSet<String>>,
    /// The first landing attempts of each repository.
    counted: std::sync::Mutex<BTreeMap<String, Counted>>,
    gate_delays: GateDelays,
    started: Time,
    /// Each `merge` and `skip-merge` from the front to [Self::merges], which holds the other end.
    jobs: mpsc::UnboundedSender<merge::Job>,
    merging: Mutex<mpsc::UnboundedReceiver<merge::Job>>,
    late: std::sync::Mutex<merge::Late>,
    /// The leases are given back: see [SlotLock].
    stopping: Arc<AtomicBool>,
}

struct Front(Arc<Lander>);

fn held_elsewhere(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref(), Some(LeaseError::Held { .. }))
}

fn lease_lost(e: &anyhow::Error) -> bool {
    e.is::<LeaseError>() || e.is::<HubError>()
}

/// Whether it is not known what the journal holds: an override can be saved there. No answer
/// is given then, as the kit records it for good. A document that cannot be read has an
/// operator's way past it, and the kit asks again until then (hgl-ai#5258). So too where the
/// document of the override's own drop cannot be read.
fn unknown(e: &anyhow::Error) -> bool {
    lease_lost(e) || e.is::<Unread>() || e.is::<UnreadDrop>()
}

/// The refusal `no` of an override of which nothing is found. Not yet where the saved queue
/// is `unread`, or where that is not known.
fn refused_unless(unread: Result<bool>, no: anyhow::Error) -> Result<Option<Changed>> {
    match unread {
        Ok(true) => Ok(None),
        Err(e) if lease_lost(&e) => Ok(None),
        Ok(false) | Err(_) => Err(no),
    }
}

/// Whether waiting can end this fault. A missing right or a document that
/// cannot be read stays as it is.
fn passes(e: &anyhow::Error) -> bool {
    let hub = match e.downcast_ref::<LeaseError>() {
        Some(LeaseError::Hub(hub)) => Some(hub),
        Some(_) => return true,
        None => e.downcast_ref::<HubError>(),
    };
    matches!(
        hub,
        Some(HubError::Unreachable { .. } | HubError::Conflict { .. })
    )
}

/// A fault of this lander. It says nothing of the change, so the refusal is
/// marked, and the asker asks again under a new id (#3407): the hub keeps the
/// answer to this one.
fn not_now(e: &anyhow::Error) -> bool {
    lease_lost(e) || e.is::<NotNow>()
}

fn no(e: &anyhow::Error) -> Reply {
    if !not_now(e) {
        return Reply::refused(redact(&e.to_string()));
    }
    let mut reply = Reply::refused(redact(&format!("{e:#}")));
    reply.value = Some(json!({"again": true}));
    reply
}

/// Only the coordinator asks by itself. Everybody else who can ask brings the
/// word of a person, and that is the way to admit a dropped head again.
const DROPPED: &str = "an operator dropped this head: only the owner or the operator can ask for \
                       it again, until it is pushed anew";

/// The answer to an ask that was saved. The public view can lag, so it names
/// the entry (#3389).
fn taken(queue: &Queue, entry: &str) -> Reply {
    let mut value = json!({"request":entry});
    if let Some(i) = queue.asks().iter().position(|a| a.request == entry) {
        value["place"] = json!(i + 1);
        value["of"] = json!(queue.asks().len());
    }
    let mut reply = Reply::accepted();
    reply.value = Some(value);
    reply
}

impl Lander {
    /// Settle an earlier push against Git. Retire shorter gates only on
    /// confirmation, also on takeover before the first event is published.
    async fn settle(
        &self,
        journal: &mut Journal,
        remotes: &Remotes,
        show: impl FnOnce(&Journal),
    ) -> Result<()> {
        if journal.recover(remotes).await?.is_some() {
            let record = journal.record().expect("landed");
            self.gate_delays
                .lock()
                .expect("gate delays")
                .entry(record.ask.repo.clone())
                .or_default()
                .observed(&record.nonce, self.now());
            let prefix = record.stack_prefix();
            if !prefix.is_empty() {
                let wait = seconds(self.settings.current().figures.ask_seconds);
                let h = &self.hub;
                let tip = &record.staged.merge;
                let sent = journal.sent();
                let stop = self.cancellations.covered(h, &prefix, tip, sent, wait);
                if let Err(e) = stop.await {
                    tracing::warn!(why = %e, "could not stop a shorter gate");
                }
            }
            let finished = journal.finish(remotes).await;
            show(journal);
            finished?;
        }
        journal.unstage(remotes).await
    }

    pub async fn open(hub: Arc<dyn Hub>, site: Box<dyn Site>, settings: Live) -> Result<Arc<Self>> {
        ensure!(hub.identity() == "lander", "requires lander identity");
        let _ = settings.refresh_rules(hub.as_ref()).await;
        let figures = settings.current().figures;
        let mut history = History::open(hub.clone(), &figures).await?;
        let mended = Arc::new(Mended::default());
        history.report_mend(&mended);
        // It runs all the same: the health check says so too, and a push made
        // before can still be settled.
        if let Err(why) = crate::history::same_evt(hub.as_ref(), history.made()).await {
            tracing::error!(why = %redact(&why.to_string()), "evidence not confirmed");
        }
        let (jobs, merging) = mpsc::unbounded_channel();
        Ok(Arc::new(Self {
            cancellations: Default::default(),
            jobs,
            merging: Mutex::new(merging),
            late: Default::default(),
            evidence_health: history.observe(),
            evidence: history.publish(),
            history: Mutex::new(history),
            remade: Notify::new(),
            // Envelopes carry whole seconds.
            started: Time::from_timestamp(hub.clock().now().timestamp(), 0).context("no time")?,
            hub,
            site,
            settings,
            holder: hub::new_id(),
            repos: Default::default(),
            trouble: Default::default(),
            mended,
            leases: Default::default(),
            tail: AtomicU64::new(0),
            waiting: Default::default(),
            counted: Default::default(),
            gate_delays: Default::default(),
            stopping: Default::default(),
        }))
    }

    /// Take the hub's requests and events. [Self::work] lands beside it.
    pub async fn start(self: &Arc<Self>, service: Service) -> hub::Result<Running> {
        service
            .consume(&["evt.>"])
            .ways(&["merge", "drop", SET_ASIDE, SKIP_MERGE, QUEUE_RENEW])
            .override_versions(&[1, 2, 3])
            .read_only(&["check-rules", "needs"])
            .start(Front(self.clone()))
            .await
    }

    pub async fn run(self: Arc<Self>, version: &str) -> Result<()> {
        let running = self
            .start(Service::new("lander", version, self.hub.clone()))
            .await?;
        self.work_until(self.work(), running.join()).await
    }

    /// `work` until the service has `ended`. Then each lease is given back, so that the next
    /// lander need not wait for its end (hgl-ai#7299).
    async fn work_until(
        &self,
        work: impl Future<Output = Result<()>>,
        ended: impl Future<Output = hub::Result<()>>,
    ) -> Result<()> {
        let mut work = std::pin::pin!(work);
        tokio::select! {
            biased;
            ended = ended => ended?,
            failed = &mut work => return failed,
        }
        // Before the work is polled again: what waits for a slot must not begin.
        self.stopping.store(true, Ordering::Relaxed);
        let mut given = std::pin::pin!(self.give_back());
        // The loops go on meanwhile: one of them can be in the middle of a write. They come
        // first, so that a failure is told also where the leases are given back at once.
        tokio::select! {
            biased;
            failed = &mut work => {
                given.await;
                failed
            }
            () = &mut given => Ok(()),
        }
    }

    /// Release every lease, each once the use of its journal that is under way is over. One
    /// that is still in use after [STOP_WAIT] is left to its time.
    async fn give_back(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        let repos = self.repos.lock().expect("repositories").clone();
        let each = repos.iter().map(|(name, r)| async move {
            let mut slot = r.slot.last().await;
            self.let_go(name, &mut slot).await;
        });
        let clock = self.hub.clock();
        let end = clock.now() + seconds(STOP_WAIT);
        tokio::select! {
            biased;
            _ = join_all(each) => {}
            () = clock.until(end) => {
                tracing::warn!("a write is not done in {STOP_WAIT} s: its lease is left to its time");
            }
        }
    }

    fn now(&self) -> Time {
        self.hub.clock().now()
    }

    fn repo(&self, name: &str) -> Arc<Repo> {
        let mut repos = self.repos.lock().expect("repositories");
        let repo = repos.entry(name.to_owned()).or_insert_with(|| {
            Arc::new(Repo {
                slot: SlotLock {
                    slot: Default::default(),
                    stopping: self.stopping.clone(),
                },
                news: watch::Sender::new(0),
                heard: Default::default(),
            })
        });
        repo.clone()
    }

    /// Every loop that the message can concern looks at its queue again.
    fn poke(&self, repo: Option<&str>) {
        for (name, r) in self.repos.lock().expect("repositories").iter() {
            if repo.is_none_or(|repo| repo == name) {
                r.news.send_modify(|n| *n += 1);
            }
        }
    }

    fn note(&self, name: &str, why: Option<String>) {
        let mut trouble = self.trouble.lock().expect("trouble");
        match why {
            Some(why) => {
                let why = redact(&why);
                if trouble.get(name) != Some(&why) {
                    tracing::warn!(repo = name, %why, "landing deferred");
                }
                trouble.insert(name.into(), why);
            }
            None => {
                trouble.remove(name);
            }
        }
    }

    /// Intake can take the lease before the watch sees a release. Keep
    /// listening from the start of the failed round so its ask wakes us.
    async fn wait_lease_or_news(&self, repo: &str, news: &mut watch::Receiver<u64>) -> Result<()> {
        tokio::select! {
            changed = news.changed() => changed.context("repository news closed"),
            result = self.wait_lease(repo) => result,
        }
    }

    /// Wait outside round admission for a free lease or its deadline.
    async fn wait_lease(&self, repo: &str) -> Result<()> {
        let hub = self.hub.as_ref();
        if let Some(until) = Journal::held_until(hub, repo).await? {
            tracing::info!(repo, "waiting for the previous lease");
            let clock = hub.clock();
            tokio::select! {
                () = clock.until(until) => {}
                () = Journal::given_back(hub, repo) => {}
            }
        }
        Ok(())
    }

    /// The slot with its journal, if no other holder has the lease.
    async fn free_slot<'a>(
        &self,
        r: &'a Repo,
        repo: &str,
        figures: &Figures,
    ) -> Result<MutexGuard<'a, Slot>> {
        let mut slot = r.slot.lock().await;
        self.journal(&mut slot, repo, figures).await?;
        Ok(slot)
    }

    /// The journal under its lease, which is taken if it is free.
    async fn journal<'a>(
        &self,
        slot: &'a mut Slot,
        repo: &str,
        figures: &Figures,
    ) -> Result<&'a mut Journal> {
        if slot.journal.is_none() {
            (slot.fenced, slot.fence) = (false, None);
            let ttl = seconds(figures.lease_seconds);
            let taken = Journal::acquire(self.hub.clone(), repo, &self.holder, ttl);
            let mut taken = Box::pin(taken).await?;
            taken.mended_to(self.mended.clone());
            self.show_count(repo, &taken);
            slot.journal = Some(taken);
            slot.lease_seconds = figures.lease_seconds;
            let mut leases = self.leases.lock().expect("leases");
            leases.insert(repo.into(), figures.lease_seconds);
        }
        let journal = slot.journal.as_mut().expect("journal");
        journal.count_first(figures.attempts_counted, figures.attempts_reason_chars);
        journal.compact_batch(figures.dispatch_compact_batch);
        Ok(journal)
    }

    fn show_count(&self, repo: &str, journal: &Journal) {
        let mut counted = self.counted.lock().expect("attempts");
        counted.insert(repo.into(), journal.counted().clone());
    }

    /// Give up this lease, so the next use reads the saved state again.
    async fn let_go(&self, repo: &str, slot: &mut Slot) {
        (slot.fenced, slot.fence) = (false, None);
        self.leases.lock().expect("leases").remove(repo);
        if let Some(journal) = slot.journal.take()
            && let Err(e) = Box::pin(journal.release()).await
        {
            tracing::warn!(why = %redact(&e.to_string()), "lease not released");
        }
    }

    /// Remotes with a workspace of their own, beside the one of the loop: those `held`
    /// where they still fit.
    async fn own_remotes(
        &self,
        repo: &str,
        s: &Settings,
        held: Option<Remotes>,
    ) -> Result<Remotes> {
        let new = self.site.remotes(repo, s, held.as_ref()).await?;
        let mut remotes = new.or(held).context("no Git remotes")?;
        let limit = std::time::Duration::from_secs(s.figures.git_seconds.into());
        remotes.ws.set_timeout(limit);
        Ok(remotes)
    }

    /// The repositories with a loop: those of the landing settings, served or
    /// followed, and any whose journal can still owe a settlement.
    async fn served(&self, s: &Settings) -> Result<BTreeSet<String>> {
        let mut names: BTreeSet<String> = landing_file(s)?["github"]["gate"]
            .as_object()
            .into_iter()
            .flat_map(|gates| gates.keys().cloned())
            .collect();
        let prefix = public_key("x")?;
        let prefix = prefix.strip_suffix('x').expect("prefix");
        for key in self.hub.doc_keys(prefix).await? {
            let token = key.strip_prefix(prefix).context("wrong queue key")?;
            names.insert(hub::read_key_token(token).map_err(anyhow::Error::msg)?);
        }
        Ok(names)
    }

    #[allow(clippy::too_many_arguments)]
    async fn land(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        ask: &LandAsk,
        asked: Result<&Asked, &str>,
        view: &View,
        mut judged: Judged,
        ready: Report,
        place: (usize, usize),
    ) -> Result<Next> {
        let staged = judged.staged.take().context("nothing staged")?;
        let unit = &judged.targets.first().context("no gate target")?.unit;
        let scope: Vec<_> = judged.scope.iter().map(String::as_str).collect();
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let held = || -> BoxFuture<'_, Result<()>> {
            Box::pin(async { self.publish_status(ask, &ready.body).await })
        };
        let full = s.full(&ask.repo);
        let holds = || self.settings.for_repo(&ask.repo).hold_labels;
        let news = || {
            if self
                .settings
                .for_repo(&ask.repo)
                .train_repositories
                .contains(&ask.repo)
            {
                return true;
            }
            let heard = r.heard.lock().expect("heard");
            let new = |m: &Message| m.place.seq > view.through && view.concerns(m);
            heard.iter().flatten().any(new)
        };
        let gate = Self::decision_gate(
            s,
            asked,
            view,
            &scope,
            &full,
            unit,
            &judged.rows,
            &judged.work,
            &holds,
            &news,
            &held,
        );
        // The forge can take long to answer, so a drop finds the slot free meanwhile. The
        // lease is kept, and all that can have changed is looked at again below.
        let proving = {
            let mut slot = r.slot.lock().await;
            if !slot.fenced {
                return Ok(Next::Again);
            }
            let journal = self.journal(&mut slot, &ask.repo, &s.figures).await?;
            if !journal.queue().asks().contains(ask) {
                return Ok(Next::Again);
            }
            match journal.proving(remotes, &gate, &staged).await {
                Err(e) if lease_lost(&e) => {
                    self.let_go(&ask.repo, &mut slot).await;
                    return Err(e);
                }
                proving => proving,
            }
        };
        let proof = match proving {
            Ok(proving) => proving.wait(&gate).await,
            Err(e) => {
                // The next round looks first whether the last attempt lets one start.
                lane.mark = None;
                Err(e)
            }
        };
        let proof = match proof {
            Ok(proof) => proof,
            Err(e) => {
                if !self.still(r, s, ask).await? {
                    return Ok(Next::Again);
                }
                return self
                    .missed(lane, r, s, ask, &mut judged, place, e, false)
                    .await;
            }
        };
        let mut slot = r.slot.lock().await;
        if !slot.fenced {
            return Ok(Next::Again);
        }
        let journal = self.journal(&mut slot, &ask.repo, &s.figures).await?;
        if !journal.queue().asks().contains(ask) {
            return Ok(Next::Again);
        }
        // Used once, whatever comes of it.
        let mark = lane.mark.take().context("no mark")?;
        let last = AtomicU64::new(view.through);
        // Each check reads the tail once, so a second read follows a first
        // check that held.
        let reads = AtomicU64::new(0);
        let tail = || async {
            reads.fetch_add(1, Ordering::Relaxed);
            let _ = self.settings.refresh_rules(self.hub.as_ref()).await;
            let current = self.settings.for_repo(&ask.repo);
            ensure!(
                s.write_v5 == current.write_v5
                    && s.write_scoped == current.write_scoped
                    && !current.train_repositories.contains(&ask.repo),
                "landing mode changed"
            );
            let place = self.newest().await?;
            ensure!(
                place >= last.load(Ordering::Relaxed),
                "event history moved back"
            );
            for seq in last.load(Ordering::Relaxed) + 1..=place {
                let m = self.attempt_event(seq).await?;
                if view.concerns(&m) {
                    return Ok(place);
                }
            }
            last.store(place, Ordering::Relaxed);
            Ok(view.through)
        };
        let read = || last.load(Ordering::Relaxed);
        *r.heard.lock().expect("heard") = Some(Vec::new());
        let sent = journal
            .dispatch_telling(
                remotes,
                staged,
                mark,
                &gate,
                &proof,
                tail,
                read,
                ready.judgement.clone(),
            )
            .await;
        *r.heard.lock().expect("heard") = None;
        let proven = reads.load(Ordering::Relaxed) > 1;
        // A lost answer is settled now, and never sent again.
        let show = |j: &Journal| self.show_count(&ask.repo, j);
        if let Err(e) = self.settle(journal, remotes, show).await {
            self.let_go(&ask.repo, &mut slot).await;
            return Err(match sent {
                Err(sent) => sent.context(format!("{e:#}")),
                Ok(()) => e,
            });
        }
        self.show_count(&ask.repo, journal);
        let still_queued = journal
            .queue()
            .asks()
            .iter()
            .any(|a| a.request == ask.request);
        if still_queued {
            let e = sent.err();
            let e = e.unwrap_or_else(|| anyhow::anyhow!("the push did not land"));
            drop(slot);
            return self
                .missed(lane, r, s, ask, &mut judged, place, e, proven)
                .await;
        }
        lane.note_stale(&ask.request, ask.pr, None);
        Ok(Next::Again)
    }
}

/// An error, so that health shows it and the round looks again after its wait.
fn not_taken(held: Option<String>) -> Result<Next> {
    match held {
        Some(why) => anyhow::bail!("the builder did not take the gate request: {why}"),
        None => Ok(Next::Waits),
    }
}

#[async_trait]
impl Unit for Front {
    async fn checks(&self, _: &Ctx) -> Vec<Check> {
        let lander = &self.0;
        let _ = lander.settings.refresh_rules(lander.hub.as_ref()).await;
        let (mut line, bad) = lander.settings.shown();
        for (repo, held) in lander.leases.lock().expect("leases").iter() {
            line += &format!(", {repo} holds a lease of {held} s");
        }
        let mut checks = vec![match bad {
            None => Check::ok("settings", line),
            Some(why) => Check::warn("settings", format!("last good in force: {line}"), why),
        }];
        let (line, bad) = lander.settings.rules_shown();
        checks.push(match bad {
            None => Check::ok("operating_rules", line),
            Some(why) => Check::warn(
                "operating_rules",
                format!("last good in force: {line}"),
                why,
            ),
        });
        let history = lander.evidence_health.borrow().clone();
        if history.pending {
            checks.push(Check::warn(
                "writer_decisions",
                "writer decision recovery deferred, new landings wait for the evidence upgrade",
                "retries automatically when the other writer stops",
            ));
        }
        let tail = lander.tail.load(Ordering::Relaxed);
        checks.push(caught_up(lander.hub.as_ref(), history.progress, tail).await);
        let figures = lander.settings.current().figures;
        checks.push(Batch::health(lander.hub.as_ref(), figures.batch).await);
        checks.push(crate::flow::health(lander.hub.as_ref(), &figures.review()).await);
        let (first, most) = (figures.attempts_counted, figures.attempts_hub_percent);
        let counted = lander.counted.lock().expect("attempts").clone();
        let lines: Vec<_> = counted
            .iter()
            .map(|(repo, c)| format!("{repo}: {}", c.line(first)))
            .collect();
        let lines = match lines.is_empty() {
            true => "no repository held yet".into(),
            false => lines.join("; "),
        };
        checks.push(match counted.values().any(|c| c.over(first, most)) {
            false => Check::ok("attempts", lines),
            true => Check::warn(
                "attempts",
                format!("the hub refused more than {most} in 100. {lines}"),
                "read the forge's log for the unknown ones, then ask the architect (#2410)",
            ),
        });
        let now = lander.now();
        let delays = lander.gate_delays.lock().expect("gate delays");
        let lines: Vec<_> = delays
            .iter()
            .map(|(repo, delay)| delay.line(repo, now))
            .collect();
        checks.push(Check::ok(
            "landing_to_gate",
            if lines.is_empty() {
                "no landing observed".to_owned()
            } else {
                lines.join("; ")
            },
        ));
        let trouble = lander.trouble.lock().expect("trouble");
        checks.push(deferred(&trouble));
        checks.push(rebuilt(&lander.mended.lines()));
        checks
    }

    /// Saved at its place before it is acknowledged.
    async fn handle(&self, _: &Ctx, msg: &Message) -> Handled {
        let lander = &self.0;
        if is_fact(msg) {
            for r in lander.repos.lock().expect("repositories").values() {
                if let Some(heard) = &mut *r.heard.lock().expect("heard") {
                    heard.push(msg.clone());
                }
            }
        }
        // The hub's reader goes on in an EVT made again. Taken into this copy, or
        // acknowledged, its event would be missing from the next one.
        if let Err(e) = lander.same_evt().await {
            return Handled::Stuck(redact(&e.to_string()));
        }
        let figures = lander.settings.current().figures;
        let mut history = lander.history.lock().await;
        let mut taken = history.take(msg, &figures).await;
        if taken.is_err() {
            // Another instance wrote first, or the write's outcome is lost.
            let refreshed = history.refresh(&figures).await;
            history.report_mend(&lander.mended);
            if let Err(e) = lander.of_evt(refreshed) {
                return Handled::Stuck(redact(&e.to_string()));
            }
            taken = history.take(msg, &figures).await;
        }
        drop(history);
        match taken {
            Ok(_) => {
                // An event of this run, such as the kit's `up`: every place
                // that was taken before the start is below it.
                if msg.env.sender == "lander" && msg.env.time >= lander.started {
                    lander.tail.fetch_max(msg.place.seq, Ordering::Relaxed);
                }
                if msg.env.sender == "rules" && msg.env.kind == "evt.rules.changed" {
                    let _ = lander.settings.refresh_rules(lander.hub.as_ref()).await;
                    lander.poke(None);
                }
                if is_news(msg) {
                    let about = msg.env.about.as_ref();
                    lander.poke(about.and_then(|a| a.repo.as_deref()));
                }
                Handled::Done
            }
            Err(e) => Handled::Stuck(redact(&e.to_string())),
        }
    }

    async fn request(&self, _: &Ctx, msg: &Message) -> Reply {
        match (msg.env.kind.as_str(), msg.env.v) {
            ("req.lander.land", 1) => self.0.answer_ask(msg).await,
            ("req.lander.check-rules", 1) => self.0.check_rules(msg).await,
            ("req.lander.needs", 1) => self.0.review_needs(msg).await,
            _ => Reply::refused("not a request of the lander"),
        }
    }

    async fn way_or_later(&self, _: &Ctx, req: &Message, ov: &Override) -> Option<WayOutcome> {
        let refused = |why: String| Some(WayOutcome::Refused(redact(&why)));
        if ov.way == "merge" || ov.way == SKIP_MERGE {
            return match self.0.hand_over(req, ov).await {
                Ok(changed) => changed.map(WayOutcome::Done),
                Err(e) => refused(format!("{e:#}")),
            };
        }
        if ov.way == QUEUE_RENEW {
            return match self.0.queue_renew(req, ov).await {
                Ok(changed) => changed.map(WayOutcome::Done),
                Err(e) => refused(format!("{e:#}")),
            };
        }
        match self.0.drop_(req, ov).await {
            Ok(changed) => changed.map(WayOutcome::Done),
            Err(e) => refused(format!("{e:#}")),
        }
    }
}

#[cfg(test)]
mod tests;
