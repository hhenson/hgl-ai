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
use futures::{StreamExt, future::LocalBoxFuture, future::join_all, stream::FuturesUnordered};
use hgl_ai_kit::{
    Answer, Changed, Ctx, Draft, Handled, Hub, HubError, LeaseError, Message, Override, Place,
    Reply, Revision, Running, Service, State as Said, Time, Unit, WayOutcome, hub,
    way::{At, Check},
};
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{Mutex, MutexGuard, Notify, mpsc, watch};

mod batch;
mod cancel;
mod merge;
mod train;
use batch::Batch;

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

struct Repo {
    slot: Mutex<Slot>,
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
    /// The last status of each ask.
    told: BTreeMap<String, Value>,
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
    /// Per-look train state. Rebuild from the journal on every look.
    train: Option<train::Train>,
    batch: Batch,
    flow_destination: bool,
    merges: BTreeMap<String, train::Merges>,
    review_ancestry: BTreeMap<(String, String), bool>,
    /// Conflicts that cannot be decided on this look's view of main.
    main_wait: BTreeMap<String, (String, String)>,
    /// Why the last formation that tried an ask left it out of the gate.
    passed_over: BTreeMap<String, String>,
    train_recheck_at: Option<Time>,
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
            told: BTreeMap::new(),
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
            train: None,
            batch: Batch::Unavailable,
            flow_destination: false,
            merges: BTreeMap::new(),
            review_ancestry: BTreeMap::new(),
            main_wait: BTreeMap::new(),
            passed_over: BTreeMap::new(),
            train_recheck_at: None,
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

/// The lander's own gates, as a new head of a pull request has to know them.
#[derive(Clone, Copy)]
struct Own<'a> {
    train_tip: Option<&'a str>,
    sent: &'a [SentGate],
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
    /// The paths that the change can have.
    scope: Vec<String>,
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

/// What a gate stands on that depends on asks ahead of it.
enum Above {
    On(Planned),
    /// It cannot be asked for yet, and why. `stands`: a later ask is to stand on it.
    Waits {
        why: String,
        stands: bool,
    },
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

impl Judged {
    /// A scan failure describes the queued head on one published main.
    /// Check the live pull ref first, even when its merge was cached.
    fn check_head(
        &mut self,
        ask: &LandAsk,
        head: Option<&str>,
        path_failure: Option<(String, anyhow::Error)>,
    ) -> bool {
        let why = match head {
            None => anyhow::anyhow!("missing pull request head ref"),
            Some(head) if head != ask.head => {
                gone("BLOCKED", format!("the pull request head moved to {head}"))
            }
            Some(_) => match path_failure {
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

    fn status(&self, ask: &LandAsk, place: (usize, usize)) -> Result<Value> {
        let main = self.main.as_deref();
        let mut body = self.standing.status(ask, main, &self.targets, place);
        if let Some(batch) = self.batch {
            batch.show(&mut body);
        }
        ensure!(
            schema::accepts("evt.lander.status.v1", &body),
            "invalid land status"
        );
        Ok(body)
    }

    fn unproven(&mut self, ask: &LandAsk, place: (usize, usize), why: &str) -> Result<Value> {
        self.standing.replace(1, on(1, why));
        self.status(ask, place)
    }
}

/// The gates of one round, in the order of landing.
struct Ahead {
    eligible: BTreeMap<String, LandAsk>,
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

impl Ahead {
    fn members(&self, under: &[String], tip: &str) -> Option<Vec<&LandAsk>> {
        let mut members = Vec::new();
        for request in under {
            members.push(self.eligible.get(request)?);
        }
        members.push(self.eligible.get(tip)?);
        Some(members)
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

enum Next {
    Waits,
    /// Something changed: look at the whole queue again.
    Again,
}

#[derive(Default)]
struct GateDelay {
    landing: Option<(String, Time)>,
    waiting: bool,
    last_ms: Option<i64>,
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

type GateDelays = std::sync::Mutex<BTreeMap<String, GateDelay>>;

async fn request_gate(
    hub: &dyn Hub,
    delays: &GateDelays,
    request: Draft,
    until: Time,
) -> hub::Result<Answer> {
    let timing = request.body["repo"].as_str().and_then(|repo| {
        let delays = delays.lock().expect("gate delays");
        let delay = delays.get(repo).filter(|d| d.waiting)?;
        let (nonce, _) = delay.landing.as_ref()?;
        Some((repo.to_owned(), nonce.clone(), hub.clock().now()))
    });
    let answer = hub.request(request, until).await?;
    // Both a reply and NoAnswer confirm dispatch. A hub error does not.
    if let Some((repo, nonce, sent)) = timing
        && let Some(delay) = delays.lock().expect("gate delays").get_mut(&repo)
    {
        delay.requested(&nonce, sent);
    }
    Ok(answer)
}

pub struct Lander {
    cancellations: cancel::Work,
    hub: Arc<dyn Hub>,
    site: Box<dyn Site>,
    settings: Live,
    holder: String,
    history: Mutex<History>,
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
}

struct Front(Arc<Lander>);

fn landing_file(s: &Settings) -> Result<Value> {
    let text = std::fs::read_to_string(&s.landing).context("cannot read landing settings")?;
    let file = toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid landing TOML"))?;
    ensure!(
        schema::accepts("file.lander.landing.v1", &file),
        "invalid landing settings"
    );
    Ok(file)
}

/// Whether the sender may override in this repository. The settings and its name. Only
/// `skip-merge` moves nothing on the forge, so it is for a followed one too. A `drop` and a
/// `set-aside` are also for one that left the settings, as its journal can owe a settlement.
fn permitted<'a>(s: &Settings, req: &Message, ov: &'a Override) -> Result<(Value, &'a str)> {
    let file = landing_file(s)?;
    ensure!(
        file["landing"]["overriders"]
            .as_array()
            .is_some_and(|a| a.iter().any(|who| *who == req.env.sender)),
        "the landing settings do not name this sender as one that may override"
    );
    ensure!(
        schema::accepts(&format!("override.lander.v{}", req.env.v), &req.body),
        "invalid override request"
    );
    let repo = ov.item.repo.as_deref().context("missing repository")?;
    ensure!(
        ov.way == SKIP_MERGE || !follow::is_followed(&file, repo),
        follow::REFUSED
    );
    ensure!(
        !matches!(ov.way.as_str(), "merge" | SKIP_MERGE)
            || file["github"]["gate"][repo].is_object(),
        "no landing settings for this repository"
    );
    Ok((file, repo))
}

/// Why this ask, which is over, stays all the same, with the operator's way past it.
fn unstated(ask: &LandAsk, why: &anyhow::Error) -> anyhow::Error {
    let command = format!(
        "hgl-ai land override drop {}#{} {} --at {} --ask-id {} --reason TEXT",
        ask.repo, ask.pr, ask.head, ask.revision, ask.request
    );
    let why = format!("this ask is refused, and that cannot be stated: {why:#}");
    let then = ". If it stays, drop the ask: ";
    anyhow::Error::msg(way_past(&why, then, &command))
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

/// The answer to a `drop` or `set-aside` that was saved.
fn dropped(ask: &LandAsk, after: Value) -> Changed {
    Changed {
        before: Some(json!(ask)),
        after: Some(after),
        ..Default::default()
    }
}

/// The answer to a `queue-renew` that is done.
fn renewed(done: Renewed) -> Changed {
    Changed {
        set_aside: done.set_aside,
        before: done.before,
        ..Default::default()
    }
}

fn renewable_error(
    repo: &str,
    at: u64,
    why: &anyhow::Error,
    identity: Result<String>,
    receiver_error_chars: usize,
) -> anyhow::Error {
    let why = cut(&format!("{why:#}"), LINE);
    let (receiver, then) = match identity {
        Ok(now) => (now, String::new()),
        Err(e) => {
            let e = cut(&format!("{e:#}"), receiver_error_chars);
            (
                "ID".into(),
                format!(" (the receiver's ID is not known: {e})"),
            )
        }
    };
    let command = overrides::renewal(repo, at, &receiver);
    anyhow::anyhow!("{why}. If the forge is no copy, renew the queue: {command}{then}")
}

/// Where the saved queue cannot be read: why, with the operator's whole command past it.
async fn renewable(
    repo: &str,
    remotes: &Remotes,
    e: anyhow::Error,
    receiver_error_chars: usize,
) -> anyhow::Error {
    let Some(at) = e.downcast_ref::<Unread>().map(|unread| unread.at) else {
        return e;
    };
    let identity = remotes.identity().await;
    renewable_error(repo, at, &e, identity, receiver_error_chars)
}

fn wrong_task(task: u64) -> String {
    format!("Forge binds this pull request to task {task}")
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
                let h = self.hub.as_ref();
                let tip = &record.staged.merge;
                let sent = journal.sent();
                let stop = self.cancellations.covered(h, &prefix, tip, sent, wait);
                if let Err(e) = stop.await {
                    tracing::warn!(why = %e, "could not stop a shorter gate");
                }
            }
            let finished = journal.finish(remotes).await;
            show(journal);
            journal.unstage(remotes).await;
            finished?;
        }
        Ok(())
    }

    pub async fn open(hub: Arc<dyn Hub>, site: Box<dyn Site>, settings: Live) -> Result<Arc<Self>> {
        ensure!(hub.identity() == "lander", "requires lander identity");
        let figures = settings.current().figures;
        let mut history = History::open(hub.clone(), &figures).await?;
        let mended = Arc::new(Mended::default());
        if let Some((name, how)) = history.mended() {
            mended.add(name, how);
        }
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
        }))
    }

    /// Take the hub's requests and events. [Self::work] lands beside it.
    pub async fn start(self: &Arc<Self>, service: Service) -> hub::Result<Running> {
        service
            .consume(&["evt.>"])
            .ways(&["merge", "drop", SET_ASIDE, SKIP_MERGE, QUEUE_RENEW])
            .override_versions(&[1, 2, 3])
            .start(Front(self.clone()))
            .await
    }

    pub async fn run(self: Arc<Self>, version: &str) -> Result<()> {
        let running = self
            .start(Service::new("lander", version, self.hub.clone()))
            .await?;
        tokio::select! {
            ended = running.join() => Ok(ended?),
            failed = self.work() => failed,
        }
    }

    fn now(&self) -> Time {
        self.hub.clock().now()
    }

    fn repo(&self, name: &str) -> Arc<Repo> {
        let mut repos = self.repos.lock().expect("repositories");
        let repo = repos.entry(name.to_owned()).or_insert_with(|| {
            Arc::new(Repo {
                slot: Default::default(),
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

    /// The slot with its journal. A lander that stopped without letting go is
    /// waited for once, to the end of its lease. The slot is free meanwhile.
    async fn open_slot<'a>(
        &self,
        r: &'a Repo,
        repo: &str,
        figures: &Figures,
    ) -> Result<MutexGuard<'a, Slot>> {
        match self.free_slot(r, repo, figures).await {
            Err(e) if matches!(e.downcast_ref(), Some(LeaseError::Held { .. })) => {}
            done => return done,
        }
        if let Some(until) = Journal::held_until(self.hub.as_ref(), repo).await? {
            tracing::info!(repo, "waiting for the previous lease");
            self.hub.clock().until(until).await;
        }
        self.free_slot(r, repo, figures).await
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
            let mut taken = Journal::acquire(self.hub.clone(), repo, &self.holder, ttl).await?;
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
            && let Err(e) = journal.release().await
        {
            tracing::warn!(why = %redact(&e.to_string()), "lease not released");
        }
    }

    /// [Self::take_ask]. An ask that comes again can be saved already, by a
    /// lander that stopped before its reply. The hub keeps the answer, so none
    /// is a refusal before the saved queue was read.
    async fn answer_ask(&self, msg: &Message) -> Reply {
        let e = match self.take_ask(msg).await {
            Ok(reply) => return reply,
            Err(e) => e,
        };
        let about = msg.env.about.as_ref();
        let repo = about.and_then(|a| a.repo.as_deref());
        let Some(repo) = repo.filter(|r| hub::is_repo(r)) else {
            return no(&e);
        };
        loop {
            match Journal::saved(self.hub.as_ref(), repo, Revision(0), msg).await {
                Ok(Saved::Taken(queue, entry)) => {
                    self.poke(Some(repo));
                    return taken(&queue, &entry);
                }
                Ok(_) => return no(&e),
                Err(unread) => {
                    let why = redact(&format!("{unread:#}"));
                    tracing::warn!(repo, id = %msg.env.id, %why, "the saved queue is unread");
                    // Every other request waits behind this one.
                    if !passes(&unread) {
                        return no(&unread.context(NotNow("the lander cannot read its queue")));
                    }
                }
            }
            let retry = self.settings.current().figures.retry_seconds;
            self.hub.clock().until(self.now() + seconds(retry)).await;
        }
    }

    async fn take_ask(&self, msg: &Message) -> Result<Reply> {
        let about = msg.env.about.as_ref().context("the ask names no target")?;
        let repo = about
            .repo
            .as_deref()
            .context("the ask names no repository")?;
        let pr = about.pr.context("the ask names no pull request")?;
        ensure!(
            about.head.as_deref().is_some_and(full_head),
            "the ask names no full head"
        );
        let intake = msg.accepted_at().context("the ask has no intake time")?;
        let s = self.settings.current();
        let landing = landing_file(&s).context(NotNow("the lander has no usable settings"))?;
        ensure!(
            landing["github"]["gate"].get(repo).is_some(),
            "no landing settings for this repository"
        );
        ensure!(!follow::is_followed(&landing, repo), follow::REFUSED);
        let named = about.issue.unwrap_or(pr);
        let binds = |task: Option<u64>| match task.filter(|t| *t != named) {
            Some(task) => {
                anyhow::bail!("name the task of this pull request in about.issue: {task}")
            }
            None => Ok(()),
        };
        // The copy can be behind, so it alone refuses and ends nothing.
        let (task, made) = {
            let mut history = self.history.lock().await;
            history.configure(&s.figures);
            (history.task_of(repo, pr).await, history.made())
        };
        let task = task.context(NotNow("the lander cannot read its evidence"))?;
        if binds(task).is_err() {
            binds(self.task_now(repo, pr).await?)?;
        }
        let r = self.repo(repo);
        let mut tries = 0;
        // The last failed try, and the revision that its save was sent at.
        let mut failed: Option<(Revision, anyhow::Error)> = None;
        loop {
            // It can be saved all the same, and that is read without a lease.
            if let Some((sent, _)) = &failed
                && let Ok(Saved::Taken(queue, entry)) =
                    Journal::saved(self.hub.as_ref(), repo, *sent, msg).await
            {
                r.news.send_modify(|n| *n += 1);
                return Ok(taken(&queue, &entry));
            }
            // Every other request waits behind this one, so the lease of another holder is
            // not waited for: the asker asks again.
            let mut slot = match self.free_slot(&r, repo, &s.figures).await {
                Ok(slot) => slot,
                Err(e) => {
                    let e = e.context(NotNow("the lander cannot open its queue"));
                    let Some((sent, _)) = &failed else {
                        return Err(e);
                    };
                    // The hub keeps the answer, so there is none while the ask
                    // can be saved without this lander knowing.
                    match Journal::saved(self.hub.as_ref(), repo, *sent, msg).await {
                        Ok(Saved::Taken(queue, entry)) => {
                            r.news.send_modify(|n| *n += 1);
                            return Ok(taken(&queue, &entry));
                        }
                        Ok(Saved::No) => return Err(e),
                        Err(e) if !passes(&e) => {
                            return Err(e.context(NotNow("the lander cannot read its queue")));
                        }
                        Ok(Saved::Unknown) if !passes(&e) => return Err(e),
                        Ok(Saved::Unknown) | Err(_) => {}
                    }
                    self.note(repo, Some(format!("ask {}: {e:#}", msg.env.id)));
                    let again = self.now() + seconds(s.figures.retry_seconds);
                    self.hub.clock().until(again).await;
                    continue;
                }
            };
            let journal = self.journal(&mut slot, repo, &s.figures).await?;
            if tries > s.figures.lease_retries
                && let Some((_, e)) = failed.take()
                && journal.taken(msg).await?.is_none()
            {
                return Err(e);
            }
            let result = async {
                // Sent before its sender knew of the drop (#3384).
                if msg.env.sender == "coordinator" && journal.taken(msg).await?.is_none() {
                    let head = about.head.as_deref().unwrap_or_default();
                    let task = about.issue.unwrap_or(pr);
                    if let Some(after) = journal.dropped_at(pr, task, head, made).await? {
                        let back = self.came_back((repo, pr, head), after).await?;
                        ensure!(back, DROPPED);
                    }
                }
                // One taken before Forge named the task cannot be judged. It
                // must not hold off the ask that names the right one.
                let asks = journal.queue().asks();
                let old = asks.iter().find(|a| a.pr == pr && !a.under_way).cloned();
                if let Some(old) = old.filter(|a| a.task() != named) {
                    // Also where the copy has no task yet.
                    let task = self.task_now(repo, pr).await?;
                    binds(task)?;
                    if task.is_some() {
                        let end = End {
                            failure: "blocked",
                            kind: "BLOCKED",
                        };
                        let body = refused(&old, end, &wrong_task(named), None);
                        let ended = journal.refuse(&old, body).await;
                        ended.context(NotNow("the earlier ask is not ended yet"))?;
                    }
                }
                journal.enqueue(msg, intake).await
            }
            .await;
            // Saved, although its public view may be owed: the next round
            // publishes it. A refusal here would be about a queued ask.
            let e = match (journal.taken(msg).await, result) {
                (Ok(Some(entry)), _) => {
                    r.news.send_modify(|n| *n += 1);
                    return Ok(taken(journal.queue(), &entry));
                }
                (Ok(None), Ok(())) => anyhow::bail!("no accepted ask"),
                (_, Err(e)) | (Err(e), Ok(())) => e,
            };
            if !lease_lost(&e) {
                return Err(e);
            }
            failed = Some((journal.revision(), e));
            self.let_go(repo, &mut slot).await;
            tries += 1;
        }
    }

    /// The task that Forge names for this pull request, read to the EVT tail.
    async fn task_now(&self, repo: &str, pr: u64) -> Result<Option<u64>> {
        let figures = self.settings.current().figures;
        self.history.lock().await.configure(&figures);
        self.of_evt(history::task_now(self.hub.as_ref(), &self.history, repo, pr).await)
    }

    /// What was read of EVT. If that was made again, this run ends.
    fn of_evt<T>(&self, read: Result<T>) -> Result<T> {
        if read.as_ref().is_err_and(|e| e.is::<Remade>()) {
            self.remade.notify_one();
        }
        read
    }

    /// Whether the branch has left this head and come back since an EVT place.
    /// The asker can have read further than this lander has.
    async fn came_back(&self, change: (&str, u64, &str), after: u64) -> Result<bool> {
        let (repo, pr, _) = change;
        let figures = self.settings.current().figures;
        self.history.lock().await.configure(&figures);
        let pulls = history::pulls_now(self.hub.as_ref(), &self.history, repo, pr).await;
        let pulls = self.of_evt(pulls)?;
        Ok(visits::came_back(pulls.iter(), change, after))
    }

    /// The ways `drop` and `set-aside`. `None`: not known yet whether it was done.
    /// The kit asks again and takes other messages meanwhile.
    async fn drop_(&self, req: &Message, ov: &Override) -> Result<Option<Changed>> {
        let id = &req.env.id;
        let waited = self.waiting.lock().expect("overrides").remove(id);
        let s = self.settings.current();
        if let Err(no) = permitted(&s, req, ov) {
            let Some(repo) = ov.item.repo.as_deref() else {
                return Err(no);
            };
            // One that this run allowed can be saved by now, whatever changed since.
            if waited {
                return self.saved_drop(repo, id, &s, no).await;
            }
            // So can one that an earlier run or another instance allowed.
            return self.dropped_before(repo, id, no).await;
        }
        let repo = ov.item.repo.as_deref().context("missing repository")?;
        let later = |e: &anyhow::Error| self.drop_later(repo, id, e);
        let aside = match Aside::of(&ov.way, &ov.item)? {
            None => None,
            Some(named) => match self.own_remotes(repo, &s, None).await {
                Ok(remotes) => Some((named, remotes)),
                // It can be saved by now, so this is no refusal.
                Err(e) if waited => {
                    later(&e);
                    return Ok(None);
                }
                // An earlier run can have saved it.
                Err(e) => return self.dropped_before(repo, id, e).await,
            },
        };
        let r = self.repo(repo);
        let mut slot = r.slot.lock().await;
        let tried = async {
            let journal = self.journal(&mut slot, repo, &s.figures).await?;
            if let Some(done) = journal.dropped_by(id).await? {
                return Ok(Some(done));
            }
            let tail = self.hub.stream_state("evt.>").await?;
            let item = json!(ov.item);
            // The settings can have changed during the waits before this.
            let allowed = || permitted(&self.settings.current(), req, ov).map(drop);
            if let Some((named, remotes)) = &aside {
                let done = journal.set_aside(id, &item, &tail, remotes, named, &allowed);
                return done.await.map(Some);
            }
            let done = journal.drop_ask(id, &item, &tail, &allowed).await?;
            Ok(done.map(|(ask, action)| {
                let after = left(&ask, action);
                (ask, after)
            }))
        }
        .await;
        // The kit records this answer for good, so give it only once the
        // journal says whether the entry was dropped.
        let (ask, after) = match tried {
            Ok(done) => done.context("entry changed")?,
            Err(e) if unknown(&e) => {
                later(&e);
                self.let_go(repo, &mut slot).await;
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        // The mark can have moved.
        slot.fenced &= aside.is_none();
        r.news.send_modify(|n| *n += 1);
        Ok(Some(dropped(&ask, after)))
    }

    /// The way `queue-renew` (hgl-ai#4581). `None`: another lander's lease is in force, or
    /// something is written and the rest is not. The kit asks again. An error is the refusal.
    async fn queue_renew(&self, req: &Message, ov: &Override) -> Result<Option<Changed>> {
        let id = req.env.id.as_str();
        let s = self.settings.current();
        let hub = self.hub.as_ref();
        let file = match permitted(&s, req, ov) {
            Ok((file, _)) => file,
            Err(no) => {
                let Some(repo) = ov.item.repo.as_deref() else {
                    return Err(no);
                };
                // It can be done by now, whatever changed since.
                return match Journal::renewed(hub, repo, id).await {
                    Ok(Some(done)) => {
                        self.poke(Some(repo));
                        Ok(Some(renewed(done)))
                    }
                    Err(e) if lease_lost(&e) => Ok(None),
                    _ => Err(no),
                };
            }
        };
        let repo = ov.item.repo.as_deref().context("missing repository")?;
        let Some(At::Revision(at)) = ov.item.at else {
            anyhow::bail!("name the revision of the document");
        };
        let receiver = ov.item.extra.get("receiver").and_then(Value::as_str);
        let receiver = receiver.context("name the forge's receiver")?;
        let mut began = match Journal::renewal_began(hub, repo, id).await {
            Ok(began) => began,
            // Not known, so this is no refusal.
            Err(e) if passes(&e) => {
                self.note(repo, Some(format!("override {id}: {e:#}")));
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        // A plan is made only once, so its events have to be of one EVT. Where that was made
        // again, the next start takes the request up.
        if let Err(e) = self.same_evt().await {
            if began || passes(&e) || e.is::<Remade>() {
                self.note(repo, Some(format!("override {id}: {e:#}")));
                return Ok(None);
            }
            return Err(e);
        }
        // The settings can have changed during the waits.
        let allowed = || match permitted(&self.settings.current(), req, ov) {
            Ok(_) => Ok(()),
            Err(no) => Err(anyhow::Error::msg(NotRenewed(format!("{no:#}")))),
        };
        let r = self.repo(repo);
        let tried = async {
            let remotes = self.own_remotes(repo, &s, None).await?;
            let mut slot = r.slot.lock().await;
            // One that this run still has is of a document that is gone.
            if slot.journal.is_some() && Journal::is_unread(hub, repo).await? {
                self.let_go(repo, &mut slot).await;
            }
            let renewal = Renewal {
                by: id,
                at,
                receiver,
                sender: &req.env.sender,
                over: ov,
                remotes: &remotes,
                file: &file,
                history: &self.history,
                mended: &self.mended,
                figures: &s.figures,
                holder: &self.holder,
                allowed: &allowed,
            };
            let done = Journal::renew(self.hub.clone(), repo, &renewal, &mut began).await;
            // The mark can have moved.
            slot.fenced = false;
            let done = done?;
            // A try that stopped after its save left the public queue as it was. Taking the
            // journal writes that. Another holder has written it already.
            match self.journal(&mut slot, repo, &s.figures).await {
                Err(e) if !matches!(e.downcast_ref(), Some(LeaseError::Held { .. })) => Err(e),
                _ => Ok(done),
            }
        }
        .await;
        match tried {
            Ok(done) => {
                r.news.send_modify(|n| *n += 1);
                Ok(Some(renewed(done)))
            }
            Err(e) if e.is::<NotRenewed>() => Err(e),
            Err(e) if began || matches!(e.downcast_ref(), Some(LeaseError::Held { .. })) => {
                self.note(repo, Some(format!("override {id}: {e:#}")));
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// The answer to a `drop` or `set-aside` that cannot be done now, for the reason `no`:
    /// what an earlier run or another instance did of it, read without the lease.
    async fn dropped_before(
        &self,
        repo: &str,
        id: &str,
        no: anyhow::Error,
    ) -> Result<Option<Changed>> {
        let hub = self.hub.as_ref();
        // Before the drop is looked for: a renewal can come between.
        let unread = Journal::is_unread(hub, repo).await;
        match Journal::dropped(hub, repo, id).await {
            Ok(Some((ask, after))) => {
                self.poke(Some(repo));
                Ok(Some(dropped(&ask, after)))
            }
            Err(e) if lease_lost(&e) => Ok(None),
            Err(e) if e.is::<UnreadDrop>() => {
                self.drop_later(repo, id, &e);
                Ok(None)
            }
            _ => refused_unless(unread, no),
        }
    }

    /// The kit asks for this `drop` or `set-aside` again.
    fn drop_later(&self, repo: &str, id: &str, why: &anyhow::Error) {
        // The loop shows an unread queue, with the command past it.
        if !why.is::<Unread>() {
            self.note(repo, Some(format!("override {id}: {why:#}")));
        }
        self.waiting.lock().expect("overrides").insert(id.into());
    }

    /// The answer to a `drop` or `set-aside` that this run allowed and could not end, and
    /// that the settings no longer allow, for the reason `no`. It is read under a new
    /// lease, which fences a write still on its way, and nothing else is done.
    async fn saved_drop(
        &self,
        repo: &str,
        id: &str,
        s: &Settings,
        no: anyhow::Error,
    ) -> Result<Option<Changed>> {
        let r = self.repo(repo);
        let mut slot = r.slot.lock().await;
        let held = slot.journal.is_some();
        let saved = async {
            // Without a queue nothing was dropped. The lease would make one, and a repository
            // that is followed by now would count as served before ([follow::look]).
            if !held && !Journal::exists(self.hub.as_ref(), repo).await? {
                return Ok(None);
            }
            let journal = self.journal(&mut slot, repo, &s.figures).await?;
            journal.dropped_by(id).await
        }
        .await;
        // No loop may be left to let go of a lease that was taken for this answer alone.
        if !held {
            self.let_go(repo, &mut slot).await;
        }
        match saved {
            Ok(Some((ask, after))) => {
                r.news.send_modify(|n| *n += 1);
                Ok(Some(dropped(&ask, after)))
            }
            Ok(None) => Err(no),
            Err(e) if unknown(&e) => {
                self.drop_later(repo, id, &e);
                self.let_go(repo, &mut slot).await;
                Ok(None)
            }
            Err(e) => Err(e),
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

    /// It ends only with an error, as where EVT was made again: this run holds
    /// places of the old one in many hands. The two are polled side by side: a
    /// loop can be next in line for the history that the watch waits for.
    pub async fn work(&self) -> Result<()> {
        tokio::select! {
            biased;
            ended = self.watch_evt() => ended,
            ended = self.merges() => ended,
            ended = self.serve() => ended,
        }
    }

    /// Ends once EVT was made again. What a start could not save of the
    /// bridge's stream is tried again here, before there is a loss.
    async fn watch_evt(&self) -> Result<()> {
        loop {
            if let Err(e) = self.same_evt().await
                && e.is::<Remade>()
            {
                return Err(e);
            }
            self.save_seats().await;
            let figures = self.settings.current().figures;
            {
                let mut history = self.history.lock().await;
                if history.recovery_pending() {
                    history.configure(&figures);
                    if let Err(e) = history.try_recovery().await {
                        if e.is::<Remade>() {
                            return Err(e);
                        }
                        tracing::warn!(why = %redact(&e.to_string()), "writer decision recovery failed");
                    }
                }
            }
            let again = self.now() + seconds(figures.recheck_seconds);
            let clock = self.hub.clock();
            tokio::select! {
                () = self.remade.notified() => {}
                () = clock.until(again) => {}
            }
        }
    }

    async fn save_seats(&self) {
        let lacks = self.history.lock().await.lacks_seats();
        let Some(made) = lacks else { return };
        let Some(seats) = crate::history::seats(self.hub.as_ref(), made).await else {
            return;
        };
        if let Err(e) = self.history.lock().await.save_seats(seats).await {
            let why = redact(&e.to_string());
            tracing::warn!(%why, "the time of the seat documents is not saved");
        }
    }

    /// One loop for each repository.
    async fn serve(&self) -> Result<()> {
        let mut loops = FuturesUnordered::new();
        let mut known = BTreeSet::new();
        loop {
            let s = self.settings.current();
            match self.served(&s).await {
                Ok(names) => {
                    self.note("", None);
                    for name in names {
                        if known.insert(name.clone()) {
                            loops.push(Box::pin(self.keep(name)));
                        }
                    }
                }
                Err(e) => self.note("", Some(e.to_string())),
            }
            let again = self.now() + seconds(s.figures.recheck_seconds);
            let clock = self.hub.clock();
            tokio::select! {
                Some(()) = loops.next() => anyhow::bail!("a landing loop ended"),
                () = clock.until(again) => {}
            }
        }
    }

    async fn keep(&self, name: String) {
        let mut news = self.repo(&name).news.subscribe();
        let mut lane = Lane::new(name);
        loop {
            news.borrow_and_update();
            let figures = self.settings.current().figures;
            let result = self.round(&mut lane).await;
            let retry = lane.retry_delay(&figures);
            let (wait, why) = match result {
                Ok((true, _)) => continue,
                // Refresh the lease well inside its time.
                Ok((false, None)) => {
                    let most = (figures.lease_seconds / figures.lease_refreshes).max(1);
                    (figures.recheck_seconds.min(most), None)
                }
                Ok((false, why)) => (retry, why),
                Err(e) => (retry, Some(format!("{e:#}"))),
            };
            self.note(&lane.repo, why);
            let next = self.now() + seconds(wait);
            let next = lane.train_recheck_at.map_or(next, |due| next.min(due));
            let clock = self.hub.clock();
            tokio::select! {
                changed = news.changed() => if changed.is_err() { return },
                () = clock.until(next) => {}
            }
        }
    }

    /// Look at every ask once. `true`: look again now. An ask that waits for
    /// evidence holds up no other. One whose gate is under way lands before those after
    /// it that are not independent of it ([Stack::held_up]). Those that lack their gate alone get one, in the order of landing
    /// ([Ahead], [stack::order]).
    async fn round(&self, lane: &mut Lane) -> Result<(bool, Option<String>)> {
        lane.main_wait.clear();
        lane.train_recheck_at = None;
        lane.refused_push = false;
        let s = self.settings.current();
        let r = self.repo(&lane.repo);
        // An error leaves the workspace, with the history that it has fetched.
        let held = lane.remotes.as_ref();
        let new = self.site.remotes(&lane.repo, &s, held).await?;
        if let Some(new) = new {
            lane.merges.clear();
            lane.remotes = Some(new);
            (lane.mark, lane.kept) = (None, None);
            r.slot.lock().await.fence = None;
        }
        let remotes = lane.remotes.as_mut().context("no Git remotes")?;
        remotes
            .ws
            .set_timeout(std::time::Duration::from_secs(s.figures.git_seconds.into()));
        let remotes = &*remotes;
        let file = landing_file(&s);
        // Unreadable settings do not say whose `main` it is. A repository that was
        // served stays so: no push gets past them, and an earlier one is settled.
        let followed = match &file {
            Ok(file) => follow::is_followed(file, &lane.repo),
            Err(_) => !lane.served,
        };
        if followed {
            let file = file?;
            lane.served = false;
            // Held during the look, so that no merge event is set aside in the middle of it.
            let mut slot = r.slot.lock().await;
            let hub = self.hub.as_ref();
            // A switch can interrupt either roster write. Drain under
            // lease, without asking the receiver or moving any ref.
            // Its error waits, as the merges of the other lander do not.
            let drain = self.drain_followed(&mut slot, &lane.repo, &s.figures).await;
            if slot.journal.is_some() {
                self.let_go(&lane.repo, &mut slot).await;
            }
            // No question to the receiver and no mark either: both are pushes.
            let by = follow::By::Followed;
            let look = follow::look(hub, remotes, &file, &lane.repo, by, &self.mended);
            Box::pin(look).await?;
            drain?;
            return Ok((false, None));
        }
        if !lane.served {
            follow::end(self.hub.as_ref(), &lane.repo).await?;
            lane.served = true;
        }
        (lane.batch, lane.flow_destination) =
            Batch::for_repo(self.hub.as_ref(), &lane.repo, &s).await?;
        let mut trouble = None;
        lane.stuck = None;
        lane.unread = false;
        lane.gate_records.lock().expect("recorded").clear();
        let (mut asks, refusing, stated, pinned_gate) = {
            {
                let mut slot = r.slot.lock().await;
                // A changed lease length needs another lease.
                if slot.journal.is_some() && slot.lease_seconds != s.figures.lease_seconds {
                    self.let_go(&lane.repo, &mut slot).await;
                }
            }
            let mut slot = match self.open_slot(&r, &lane.repo, &s.figures).await {
                Ok(slot) => slot,
                Err(e) => {
                    return Err(
                        renewable(&lane.repo, remotes, e, s.figures.receiver_error_chars).await,
                    );
                }
            };
            let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
            let show = |j: &Journal| self.show_count(&lane.repo, j);
            let settled = self.settle(journal, remotes, show).await;
            self.show_count(&lane.repo, journal);
            let unsettled = settled.is_err();
            let stated = match settled {
                Ok(()) => match journal.state_owed().await {
                    Ok(owed) => {
                        trouble = owed;
                        journal.state_refusal().await
                    }
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            };
            if !unsettled
                && (!journal.ahead().rows.is_empty() || !journal.ahead().retired.is_empty())
            {
                let discard =
                    journal.queue().asks().is_empty() || !s.compile_ahead.contains_key(&lane.repo);
                self.clean_ahead(journal, &s.figures, discard).await?;
            }
            let queue = journal.queue();
            let word = |a: &LandAsk| Some((a.request.clone(), queue.word(&a.request)?));
            lane.words = queue.asks().iter().filter_map(word).collect();
            let life = |a: &LandAsk| Some((a.request.clone(), queue.life(&a.request)?));
            lane.lives = queue.asks().iter().filter_map(life).collect();
            lane.gates = journal.gates().to_vec();
            lane.sent = journal.sent().to_vec();
            lane.train_tip = journal.train_gate().map(|g| g.tip().merge.clone());
            // Each with its place, which one that is over still counts for.
            let of = queue.asks().len();
            let all = queue.asks().iter().cloned().enumerate();
            let mut asks: Vec<_> = all.map(|(i, ask)| (ask, (i + 1, of))).collect();
            let refusing = journal.refusing().cloned();
            match stated {
                Ok(()) => {}
                // Its event cannot be stated. It is over all the same, and
                // holds up no other ask. A push that is not settled does.
                Err(e) if refusing.is_some() && !unsettled && !lease_lost(&e) => {
                    let said = refusing.as_ref().map(|ask| unstated(ask, &e));
                    let e = said.unwrap_or(e);
                    let is_over = |a: &mut (LandAsk, _)| Some(&a.0) == refusing.as_ref();
                    let over: Vec<_> = asks.extract_if(.., is_over).collect();
                    let told = self.tell_all(&mut lane.told, &lane.words, lane.batch, &over, &e);
                    if let Err(untold) = told.await {
                        let why = redact(&untold.to_string());
                        tracing::warn!(repo = lane.repo, %why, "status not sent");
                    }
                    trouble = Some(format!("{e:#}"));
                }
                Err(mut e) => {
                    // A push that is not settled holds up every ask.
                    let waits = journal.outstanding() && !lease_lost(&e);
                    if waits {
                        if let Ok(now) = remotes.identity().await {
                            e = journal.stuck(&e, &now).into();
                        }
                        let told =
                            self.tell_all(&mut lane.told, &lane.words, lane.batch, &asks, &e);
                        if let Err(untold) = told.await {
                            let why = redact(&untold.to_string());
                            tracing::warn!(repo = lane.repo, %why, "status not sent");
                        }
                    }
                    self.let_go(&lane.repo, &mut slot).await;
                    drop(slot);
                    let own = Own {
                        train_tip: lane.train_tip.as_deref(),
                        sent: &lane.sent,
                    };
                    // It can take long. A head pushed meanwhile is noted all the
                    // same, or its evidence would not count afterwards.
                    if waits
                        && let Err(unseen) = self
                            .see(
                                &mut lane.visits,
                                &lane.repo,
                                remotes,
                                &asks,
                                &s.figures,
                                own,
                                &mut BTreeSet::new(),
                                &BTreeSet::new(),
                                None,
                            )
                            .await
                    {
                        let why = redact(&format!("{unseen:#}"));
                        tracing::warn!(repo = lane.repo, %why, "visits not known");
                    }
                    // A person can land by hand because of this very push.
                    if waits && let Err(unread) = self.by_hand(&lane.repo, remotes, &file).await {
                        let merge = format!("{UNRECORDED}: {unread:#}");
                        e = anyhow::Error::msg(beside(&format!("{e:#}"), &merge));
                    }
                    return Err(e);
                }
            }
            // Before any new attempt: no push of an earlier holder can still
            // arrive. A forge without a receiver keeps its refs.
            if !asks.is_empty() && !(slot.fenced && lane.mark.is_some()) {
                // Known before a mark and a status of each round are spent on it.
                let stuck = match &slot.journal {
                    Some(journal) => journal.blocks(remotes).await,
                    None => None,
                };
                lane.stuck = stuck.as_ref().map(Stuck::to_string);
                let mark = match stuck {
                    Some(stuck) => Err(stuck.into()),
                    None => remotes.advance_mark().await,
                };
                match mark {
                    Ok(mark) => {
                        lane.mark = Some(mark);
                        slot.fenced = true;
                    }
                    // No attempt without a fence: see `consider`.
                    Err(e) => {
                        lane.mark = None;
                        trouble.get_or_insert(match &lane.stuck {
                            Some(stuck) => stuck.clone(),
                            None => format!("no new mark on the forge: {e:#}"),
                        });
                    }
                }
            }
            let stated = slot.journal.as_ref().and_then(Journal::stated);
            let pinned_gate = slot.journal.as_ref().and_then(Journal::train_gate).cloned();
            (asks, refusing, stated, pinned_gate)
        };
        // The landing is stated by now, and a drop can be taken meanwhile.
        if let Some(done) = stated.filter(|(merge, _)| lane.mirrored.as_ref() != Some(merge)) {
            lane.owed = Some(done);
        }
        let mut behind = None;
        if let Some((merge, primary)) = lane.owed.clone() {
            let brought = remotes.mirror_main(&merge, &primary).await;
            match brought {
                Ok(()) => (lane.owed, lane.mirrored) = (None, Some(merge)),
                Err(e) => {
                    behind = Some(format!("the second host lacks the last landing: {e:#}"));
                }
            }
        }
        let open = asks.iter().map(|(ask, _)| ask).chain(&refusing);
        let open: BTreeSet<_> = open.map(|a| a.request.clone()).collect();
        let open = |request: &String| open.contains(request);
        lane.told.retain(|request, _| open(request));
        lane.unproven.retain(|request, _| open(request));
        lane.untaken.retain(open);
        lane.taken.retain(|(request, _)| open(request));
        lane.wide_begun.retain(|request, _| open(request));
        lane.wide_idle.retain(open);
        for gates in &mut lane.pending_gates {
            gates.retain(|row| open(&row.request));
        }
        lane.pending_gates.retain(|gates| !gates.is_empty());
        lane.merges.retain(|request, _| open(request));
        lane.changes.retain(|request, _| open(request));
        lane.passed_over.retain(|request, _| open(request));
        lane.asked.retain(|_, (request, _)| open(request));
        // As soon as a head is known: evidence counts only from here on.
        let selected = s.train_repositories.contains(&lane.repo) || lane.flow_destination;
        let enabled = selected && lane.batch.allows_train(pinned_gate.is_some());
        let prioritize = match &lane.train {
            Some(train) => train.dispatches(),
            None => enabled,
        };
        // A pinned head can contain a queued ancestor whose own flow
        // proofs are still missing. Check the full queue before dispatch.
        // Formation still takes gate membership from the saved admissions.
        let pinned_gate = pinned_gate.as_ref().filter(|_| prioritize);
        let pinned_pulls = pinned_gate.map(|gate| {
            let mut pulls = gate
                .members
                .iter()
                .map(|m| m.staged.pr)
                .collect::<BTreeSet<_>>();
            if lane.flow_destination {
                pulls.extend(asks.iter().map(|(ask, _)| ask.pr));
            }
            pulls
        });
        // Before any landing of this round, so that the events keep the order of `main`.
        let (more, unrecorded) = match self.by_hand(&lane.repo, remotes, &file).await {
            Ok(more) => (more, None),
            Err(e) => {
                let why = format!("{UNRECORDED}: {e:#}");
                (false, Some(why))
            }
        };
        let mut conflicts = BTreeSet::new();
        if (lane.train.is_some() || enabled)
            && trouble.is_none()
            && unrecorded.is_none()
            && file.is_ok()
        {
            let scope = |pr| pinned_pulls.as_ref().is_none_or(|set| set.contains(&pr));
            Box::pin(self.check_main(lane, &r, &s, &mut asks, &mut conflicts, scope)).await?;
        }
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let mut refused_visits = BTreeSet::new();
        let own = Own {
            train_tip: lane.train_tip.as_deref(),
            sent: &lane.sent,
        };
        let mut unseen = self
            .see(
                &mut lane.visits,
                &lane.repo,
                remotes,
                &asks,
                &s.figures,
                own,
                &mut refused_visits,
                &conflicts,
                pinned_pulls.as_ref(),
            )
            .await;
        if unseen.is_ok()
            && lane.train.is_none()
            && !selected
            && let Some(pr) = refused_visits.first()
        {
            let why = "the forge's receiver does not answer about it";
            unseen = Err(anyhow::anyhow!("the visit of #{pr} is not known: {why}"));
        }
        let live = lane.train.is_none() && (selected || lane.train_tip.is_some());
        if live && !enabled {
            let finished =
                if selected && lane.batch == Batch::Unavailable && lane.train_tip.is_some() {
                    // A failed read cannot revoke a saved gate or its reservation.
                    trouble.get_or_insert_with(|| lane.batch.held().into());
                    false
                } else {
                    let mut slot = r.slot.lock().await;
                    let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
                    self.drain_train(journal, &lane.repo).await?
                };
            if selected {
                self.hold_train(lane, &asks, lane.batch.held()).await?;
            }
            return Ok(self.finish_round(lane, finished, more, trouble, unseen, behind, unrecorded));
        }
        if lane.train.is_none() && lane.train_tip.is_none() {
            // Only journals with an admission in progress touch the roster.
            let mut slot = r.slot.lock().await;
            let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
            train::capacity::release(self.hub.as_ref(), journal, &lane.repo).await?;
        }
        if live {
            // Visit uncertainty forbids admission and dispatch. It need
            // not reserve a place for a gate that nobody can still use.
            if unseen.is_err() && lane.train_tip.is_some() {
                let mut slot = r.slot.lock().await;
                let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
                let queued = journal.queue().asks();
                if let Some(gate) = journal.train_gate()
                    && gate.members.iter().all(|m| {
                        refused_visits.contains(&m.staged.pr)
                            || !queued.iter().any(|a| a.request == m.request)
                    })
                {
                    self.drain_train(journal, &lane.repo).await?;
                }
            }
            file?;
            if lane.train_tip.is_none() && !asks.is_empty() {
                self.flush_pending_gates(lane, &r, &s).await?;
                if self
                    .cancellations
                    .gates_running(self.hub.as_ref(), &lane.repo)
                    .await?
                {
                    self.hold_train(lane, &asks, "waiting for individual gates to finish")
                        .await?;
                    return Ok(
                        self.finish_round(lane, false, more, trouble, unseen, behind, unrecorded)
                    );
                }
            }
        }
        if lane.train.is_some() || (live && (!asks.is_empty() || lane.train_tip.is_some())) {
            unseen?;
            ensure!(
                trouble.is_none() && unrecorded.is_none(),
                "cannot form a train while settlement or merge recording is incomplete"
            );
            // Set the deletion fence before a train can reuse a staged ref.
            self.bases(lane, &r, 1).await?;
            if live {
                lane.train = Some(train::Train::live(lane.batch));
            }
            let formation = pinned_gate
                .filter(|_| !lane.flow_destination)
                .map_or(train::Formation::All, train::Formation::Pinned);
            let form = self.form_train(lane, &r, &s, &asks, &refused_visits, formation);
            let mut result = Box::pin(form).await;
            // Once the pinned gate has had its decision, waiting work can
            // receive its usual visit checks and train statuses.
            if result.is_ok()
                && let Some(pinned) = &pinned_pulls
                && lane
                    .train
                    .as_ref()
                    .is_some_and(train::Train::can_judge_later)
            {
                let scope = |pr| !pinned.contains(&pr);
                result =
                    Box::pin(self.check_main(lane, &r, &s, &mut asks, &mut conflicts, scope)).await;
                let remotes = lane.remotes.as_ref().context("no Git remotes")?;
                let own = Own {
                    train_tip: lane.train_tip.as_deref(),
                    sent: &lane.sent,
                };
                if result.is_ok() {
                    result = self
                        .see(
                            &mut lane.visits,
                            &lane.repo,
                            remotes,
                            &asks,
                            &s.figures,
                            own,
                            &mut refused_visits,
                            &conflicts,
                            None,
                        )
                        .await;
                }
                if result.is_ok() && asks.iter().any(|(ask, _)| !pinned.contains(&ask.pr)) {
                    lane.train.as_mut().expect("train").start_formation();
                    let form = self.form_train(
                        lane,
                        &r,
                        &s,
                        &asks,
                        &refused_visits,
                        train::Formation::Later,
                    );
                    result = Box::pin(form).await;
                }
            }
            let alarm = lane.train.as_mut().and_then(|t| t.alarm.take());
            let again = live && lane.train.take().is_some_and(|t| t.passed || t.again);
            result?;
            let trouble = match (alarm, behind) {
                (Some(why), Some(behind)) => Some(beside(&why, &behind)),
                (why, behind) => why.or(behind),
            };
            return Ok((again || more || lane.unread, trouble));
        }
        ensure!(lane.train_tip.is_none(), "a train still owns the gate");
        self.bases(lane, &r, s.figures.stack_ahead).await?;
        self.flush_pending_gates(lane, &r, &s).await?;
        let asks = self.in_order(lane, &r, &s, asks).await?;
        lane.stack = Stack::new(s.figures.stack_ahead);
        let prs = asks
            .iter()
            .map(|(ask, _)| (ask.request.clone(), ask.pr))
            .collect();
        let mut ahead = Ahead {
            eligible: BTreeMap::new(),
            left: s.figures.gates_ahead,
            prs,
            wide_active: BTreeMap::new(),
            wide_begun: BTreeSet::new(),
            wide_seen: BTreeSet::new(),
            wide_assumed: BTreeSet::new(),
            wide_recheck: false,
            open: Vec::new(),
        };
        for (ask, place) in &asks {
            self.keep_lease(&lane.repo, &r, &s).await?;
            match self.consider(lane, &r, &s, ask, *place, &mut ahead).await {
                Ok(Next::Waits) => {}
                Ok(Next::Again) => return Ok((true, None)),
                Err(e) => {
                    lane.refused_push |= e.is::<crate::journal::PushRefused>();
                    trouble.get_or_insert(format!("{}#{}: {e:#}", ask.repo, ask.pr));
                }
            }
        }
        let wide_begun = ahead.wide_begun.len();
        match Box::pin(self.ask_gates(lane, &r, &s, ahead.open, wide_begun)).await {
            // Each status is to name the build that was asked for.
            Ok(true) => return Ok((true, None)),
            Ok(false) => {}
            Err(e) => {
                trouble.get_or_insert(format!("{e:#}"));
            }
        }
        Ok(self.finish_round(
            lane,
            false,
            more || ahead.wide_recheck,
            trouble,
            unseen,
            behind,
            unrecorded,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_round(
        &self,
        lane: &Lane,
        again: bool,
        more: bool,
        trouble: Option<String>,
        unseen: Result<()>,
        behind: Option<String>,
        unrecorded: Option<String>,
    ) -> (bool, Option<String>) {
        let trouble = trouble.or(unseen.err().map(|e| format!("{e:#}")));
        let trouble = trouble.or(behind);
        // It can stay for long, so it stands beside the trouble of an ask and hides none.
        let trouble = match (trouble, unrecorded) {
            (Some(why), Some(merge)) => Some(beside(&why, &merge)),
            (why, merge) => why.or(merge),
        };
        // The asks wait for it, whatever else is wrong. Each round reads on, so this ends.
        if again || lane.unread {
            self.note(&lane.repo, trouble.clone());
            return (true, trouble);
        }
        // After an error the rest is read at the next look.
        let more = more && trouble.is_none();
        if more {
            // `keep` runs the next round at once and does not say that this one was well.
            self.note(&lane.repo, None);
        }
        (more, trouble)
    }

    /// Bring the staged merges of the saved gates into the workspace, and delete each on the
    /// forge that no gate names. One that stays is tried again at the next look, and holds
    /// nothing up. With `most` 0 there is nothing more to read once none is left.
    ///
    /// Under a new lease the fence moves before anything else, and the lease is confirmed
    /// after that. So no earlier holder can delete what is listed or pushed from then on.
    async fn bases(&self, lane: &mut Lane, r: &Repo, most: u32) -> Result<()> {
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let staged = lane.gates.iter().filter(|row| row.is_staged());
        let named: BTreeSet<_> = staged.map(|row| row.main.as_str()).collect();
        for base in &named {
            remotes.fetch_ahead(base).await?;
        }
        let unused = most == 0 && named.is_empty();
        if unused && lane.kept.as_ref().is_some_and(BTreeSet::is_empty) {
            return Ok(());
        }
        // Not known until it is read again.
        lane.kept = None;
        let warn = |e: anyhow::Error| {
            let why = redact(&format!("{e:#}"));
            tracing::warn!(repo = lane.repo, %why, "the staged merges on the forge are not in order");
        };
        if unused {
            match remotes.kept_ahead().await {
                Ok(kept) if !kept.is_empty() => {}
                Ok(none) => {
                    lane.kept = Some(none);
                    return Ok(());
                }
                Err(e) => {
                    warn(e);
                    return Ok(());
                }
            }
        }
        let mut slot = r.slot.lock().await;
        let slot = &mut *slot;
        let mut fence = match slot.held_fence() {
            Some(fence) => fence.to_owned(),
            None => match self.move_fence(&lane.repo, slot, remotes).await? {
                Ok(fence) => fence,
                Err(e) => {
                    warn(e);
                    return Ok(());
                }
            },
        };
        let mut kept = match remotes.kept_ahead().await {
            Ok(kept) => kept,
            Err(e) => {
                warn(e);
                return Ok(());
            }
        };
        let gates = slot
            .journal
            .as_ref()
            .map(Journal::gates)
            .unwrap_or_default();
        let over = |base: &&String| {
            if slot
                .journal
                .as_ref()
                .and_then(Journal::train_gate)
                .is_some_and(|g| g.tip().merge == **base)
            {
                return false;
            }
            if slot.journal.as_ref().is_some_and(|j| {
                j.ahead()
                    .rows
                    .iter()
                    .any(|p| p.member.staged.merge == **base)
            }) {
                return false;
            }
            let mut staged = gates.iter().filter(|row| row.is_staged());
            !staged.any(|row| row.main == **base)
        };
        let over: Vec<_> = kept.iter().filter(over).cloned().collect();
        let mut failed = false;
        for base in &over {
            // Not known until the push has ended, also if this look is given up meanwhile.
            slot.fence = None;
            match remotes.drop_ahead(base, &fence).await {
                Ok(next) => {
                    slot.hold_fence(&next);
                    fence = next;
                    kept.remove(base);
                }
                // The gates of this look need the fence, whatever became of the deletion.
                Err(e) => {
                    warn(e);
                    failed = true;
                    match self.move_fence(&lane.repo, slot, remotes).await? {
                        Ok(next) => fence = next,
                        Err(e) => {
                            warn(e);
                            return Ok(());
                        }
                    }
                }
            }
        }
        if failed {
            // One can be gone all the same. No earlier push deletes any more.
            kept = match remotes.kept_ahead().await {
                Ok(kept) => kept,
                Err(e) => {
                    warn(e);
                    return Ok(());
                }
            };
        }
        lane.kept = Some(kept);
        Ok(())
    }

    /// Move the fence of the staged bases, and confirm the lease after that. The outer error
    /// is a lost lease, the inner one says why the fence is not known to have moved.
    async fn move_fence(
        &self,
        repo: &str,
        slot: &mut Slot,
        remotes: &Remotes,
    ) -> Result<Result<String>> {
        slot.fence = None;
        let Some(journal) = slot.journal.as_mut() else {
            return Ok(Err(anyhow::anyhow!("no lease")));
        };
        let fence = match remotes.fence_ahead().await {
            Ok(fence) => fence,
            Err(e) => return Ok(Err(e)),
        };
        if let Err(e) = journal.refresh().await {
            self.let_go(repo, slot).await;
            return Err(e);
        }
        slot.hold_fence(&fence);
        Ok(Ok(fence))
    }

    /// Retry gate rows whose post-dispatch journal write failed in an earlier round,
    /// before `in_order` reads `lane.gates`.
    async fn flush_pending_gates(&self, lane: &mut Lane, r: &Repo, s: &Settings) -> Result<()> {
        while let Some(gates) = lane.pending_gates.first().cloned() {
            self.record_dispatched_gates(lane, r, s, &gates).await?;
            lane.pending_gates.remove(0);
        }
        Ok(())
    }

    async fn recorded_for_ask(&self, lane: &Lane, ask: &LandAsk) -> Result<BTreeSet<String>> {
        let stamp = plan::ask_stamp(ask);
        if let Some(ids) = lane.gate_records.lock().expect("recorded").get(&stamp) {
            return Ok(ids.clone());
        }
        let hub = self.hub.as_ref();
        let ids = self.cancellations.recorded_for(hub, ask).await?;
        lane.gate_records
            .lock()
            .expect("recorded")
            .insert(stamp, ids.clone());
        Ok(ids)
    }

    /// Before `stack::order`, restore or promote `AskedOn` rows for any fresh ask that already
    /// has recorded or built work on `main`, in whichever life of its task (after a stop between
    /// builder acceptance and `record_dispatched_gates`, or after delayed builder admission).
    async fn reconcile_gates(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        asks: &[(LandAsk, (usize, usize))],
        main: &str,
    ) -> Result<()> {
        let Ok(file) = landing_file(s) else {
            return Ok(());
        };
        let rows = plan::rows(&file, &lane.repo);
        let repository_only = plan::whole(rows);
        let mut started_rows = Vec::new();
        for (ask, _) in asks {
            let Some(change) = lane.changes.get(&ask.request) else {
                continue;
            };
            if !plan::is_area(&change.unit) && !repository_only {
                continue;
            }
            if lane
                .gates
                .iter()
                .any(|row| row.request == ask.request && row.main == main && !row.pending)
            {
                continue;
            }
            let targets = admission_targets(&change.unit, rows);
            if targets.is_empty() {
                continue;
            }
            let target = Target {
                repo: &ask.repo,
                issue: ask.task(),
                pr: ask.pr,
                head: &ask.head,
                main,
            };
            let (mut view, made) = {
                let mut history = self.history.lock().await;
                history.configure(&s.figures);
                let view = history.view_past(target, Default::default(), None).await?;
                (view, history.made())
            };
            let seen = self.visits(&mut lane.visits, &lane.repo).await?;
            let moved = seen.move_bound(ask.pr, made);
            let visit = seen.timed_visit(ask.pr, made).map(str::to_owned);
            let observed = seen.after(ask.pr, made).unwrap_or(0);
            if moved.is_some() {
                view.restore_visit_times(self.hub.as_ref(), made).await?;
            }
            let Ok(originals) = complete_originals(&view.events, &view.passed) else {
                continue;
            };
            let Ok((tier, _)) = crate::tier::bound(target, &originals) else {
                continue;
            };
            let cutoff =
                crate::evidence::VisitCutoff::for_visit(tier.after, observed, false, moved);
            let visit_after = cutoff.request_after(&originals);
            let mut started = false;
            let hub = self.hub.as_ref();
            let recorded_ids = self.recorded_for_ask(lane, ask).await?;
            let known = (originals.as_slice(), &recorded_ids);
            let life = lane.lives.get(&ask.request).copied();
            let key = plan::request_visit(visit_after, visit.as_deref());
            for (unit, platform) in &targets {
                let pair = (unit.as_str(), platform.as_str());
                if plan::started_on(
                    hub,
                    known,
                    ask,
                    main,
                    pair,
                    (visit_after, cutoff.timed_bound(), visit.as_deref()),
                    life,
                )
                .await?
                    || plan::begun_in_another_life(
                        hub,
                        &recorded_ids,
                        ask,
                        main,
                        pair,
                        (&key, life),
                    )
                    .await?
                {
                    started = true;
                    break;
                }
            }
            if started {
                lane.untaken.remove(&ask.request);
                lane.wide_idle.remove(&ask.request);
                for (unit, platform) in targets {
                    started_rows.push(AskedOn {
                        request: ask.request.clone(),
                        unit,
                        platform,
                        main: main.to_owned(),
                        on: Vec::new(),
                        pending: false,
                    });
                }
            }
        }
        if !started_rows.is_empty() {
            self.record_dispatched_gates(lane, r, s, &started_rows)
                .await?;
        }
        Ok(())
    }

    /// The asks in the order in which they are to land ([stack::order]).
    async fn in_order(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        asks: Vec<(LandAsk, (usize, usize))>,
    ) -> Result<Vec<(LandAsk, (usize, usize))>> {
        if s.figures.stack_ahead == 0 || asks.len() < 2 {
            return Ok(asks);
        }
        let can_reconcile = landing_file(s).ok().is_some_and(|file| {
            let rows = plan::rows(&file, &lane.repo);
            plan::whole(rows)
                || rows.get(plan::KIT).is_some()
                || rows.get(plan::CONTRACTS).is_some()
        });
        if lane.gates.is_empty() && !can_reconcile {
            return Ok(asks);
        }
        let main = {
            let remotes = lane.remotes.as_ref().context("no Git remotes")?;
            let (ws, forge) = (&remotes.ws, &remotes.forge);
            let main = ws.fetch_ref_history(forge, MAIN, "refs/hgl/main").await?;
            let main = main.context("main is absent")?;
            // After a restart no look has told yet. An ask whose change cannot be read holds up
            // no other here: its own look says why.
            for (ask, _) in &asks {
                if !lane.changes.contains_key(&ask.request)
                    && let Ok(change) = changed(remotes, s, ask, &main).await
                {
                    lane.changes.insert(ask.request.clone(), change);
                }
            }
            main
        };
        Box::pin(self.reconcile_gates(lane, r, s, &asks, &main)).await?;
        if lane.gates.is_empty() {
            return Ok(asks);
        }
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let ws = &remotes.ws;
        let requests: Vec<_> = asks.iter().map(|(ask, _)| ask.request.as_str()).collect();
        let mut live = BTreeSet::new();
        for request in &requests {
            let mut counts = lane.under_way(request);
            for row in lane.gates.iter().filter(|row| row.request == *request) {
                // What it would be asked for on now: `main` with those under it that are
                // still to land. One that landed is in `main`.
                let open = |on: &String| asks.iter().find(|(ask, _)| ask.request == *on);
                let under = row.on.iter().filter_map(open);
                let under: Vec<_> = under.map(|(a, _)| (a.pr, a.head.as_str())).collect();
                counts = counts
                    && match remotes.stacked(&main, &under).await {
                        Ok(Ok(bases)) => {
                            let now = bases.last().expect("main");
                            same_inputs(ws, &row.unit, &row.main, now).await
                        }
                        // It conflicts, or its base is gone.
                        _ => false,
                    };
            }
            if counts {
                live.insert((*request).to_owned());
            }
        }
        let order = stack::order(&requests, &lane.gates, &live, &lane.changes);
        Ok(order.into_iter().map(|at| asks[at].clone()).collect())
    }

    /// Record what a person merged on a served repository (#4328). `true`: there is
    /// more to read. Without the settings its units are not known, so it waits. A
    /// repository that they no longer name is not served.
    async fn by_hand(&self, repo: &str, remotes: &Remotes, file: &Result<Value>) -> Result<bool> {
        let Ok(file) = file else { return Ok(false) };
        if !file["github"]["gate"][repo].is_object() {
            return Ok(false);
        }
        // No override lands between the look at `main` and the record that names it.
        let r = self.repo(repo);
        let _slot = r.slot.lock().await;
        let (hub, by) = (self.hub.as_ref(), follow::By::Owner);
        let look = follow::look(hub, remotes, file, repo, by, &self.mended);
        Box::pin(look).await
    }

    /// Asks that only wait can take longer than the lease, one after another.
    async fn keep_lease(&self, repo: &str, r: &Repo, s: &Settings) -> Result<()> {
        let mut slot = r.slot.lock().await;
        let slot = &mut *slot;
        let Some(journal) = slot.journal.as_mut() else {
            return Ok(());
        };
        let share = (slot.lease_seconds / s.figures.lease_refreshes).max(1);
        let left = journal.until() - self.now();
        if left > seconds(slot.lease_seconds.saturating_sub(share)) {
            return Ok(());
        }
        if let Err(e) = journal.refresh().await {
            self.let_go(repo, slot).await;
            return Err(e);
        }
        Ok(())
    }

    /// An identity probe skips Forge's repository lookup. A successful PR
    /// question on this same receiver proves that it can bind the base.
    async fn confirms_base(
        remotes: &Remotes,
        receiver: &str,
        missing: u64,
        asks: &[(LandAsk, (usize, usize))],
    ) -> Result<bool> {
        for (ask, _) in asks {
            let pr = ask.pr;
            if pr == missing {
                continue;
            }
            match remotes.ask(Some((pr, &[]))).await {
                Ok(answer) => return Ok(answer.receiver == receiver),
                Err(e) => {
                    let Some(no) = e.downcast_ref::<NoAnswer>() else {
                        return Err(e);
                    };
                    if !no.lasts(pr) && !no.missing_repository() {
                        return Err(e);
                    }
                }
            }
        }
        Ok(false)
    }

    /// Ask the receiver for the visit of each head that Forge has told of
    /// since the last look. Keep the queued refusals even on error so
    /// withdrawn work can drain without allowing any new work. A scoped
    /// look leaves unknown visits outside the scope for the next look.
    #[allow(clippy::too_many_arguments)]
    async fn see(
        &self,
        seen: &mut Option<Visits>,
        repo: &str,
        remotes: &Remotes,
        asks: &[(LandAsk, (usize, usize))],
        figures: &Figures,
        own: Own<'_>,
        unanswered: &mut BTreeSet<u64>,
        conflicts: &BTreeSet<u64>,
        only: Option<&BTreeSet<u64>>,
    ) -> Result<()> {
        let known = self.visits(seen, repo).await?.pulls();
        let (pulls, through) = {
            let mut history = self.history.lock().await;
            history.configure(figures);
            (history.told(repo, &known).await?, history.whole_through())
        };
        let known = self.visits(seen, repo).await?;
        if let Err(e) = known.forget(|pr| pulls.get(&pr) == Some(&None)).await {
            *seen = None;
            return Err(e);
        }
        let evt = known.evt().await?;
        let mut unseen = Ok(());
        let mut skipped = false;
        let open = pulls.into_iter().filter_map(|(pr, told)| Some((pr, told?)));
        for (pr, told) in open {
            let known = self.visits(seen, repo).await?;
            if known.knows(pr, told, &evt) {
                continue;
            }
            if conflicts.contains(&pr) || only.is_some_and(|only| !only.contains(&pr)) {
                skipped = true;
                continue;
            }
            let queued = asks.iter().any(|(ask, _)| ask.pr == pr);
            if !known.refused(pr, told, &evt) {
                let asked = self.asked(seen, repo, remotes, (pr, &[]), told, own).await;
                let Err(mut e) = asked else { continue };
                // Without a receiver the others need no question.
                let receiver = remotes.identity().await?;
                let refusal = e.downcast_ref::<NoAnswer>();
                if unseen.is_ok()
                    && refusal.is_some_and(NoAnswer::missing_repository)
                    && Self::confirms_base(remotes, &receiver, pr, asks).await?
                {
                    // Preserve the observation cutoff even if this round
                    // completes a rebuild. The miss itself stays retryable.
                    self.visits(seen, repo).await?.missing_fork(pr, told, &evt);
                    // The base may have recovered between questions.
                    if !queued {
                        continue;
                    }
                    let retry = self.asked(seen, repo, remotes, (pr, &[]), told, own);
                    let Err(err) = retry.await else { continue };
                    let no = err.downcast_ref::<NoAnswer>();
                    if no.is_some_and(NoAnswer::missing_repository) {
                        unanswered.insert(pr);
                        continue;
                    }
                    e = err;
                }
                let refusal = e.downcast_ref::<NoAnswer>().filter(|no| no.lasts(pr));
                let Some(NoAnswer(said)) = refusal else {
                    unseen = Err(e.context(format!("the visit of #{pr} is not known")));
                    continue;
                };
                let said = cut(said, LINE);
                tracing::warn!(repo, pr, %said, "the receiver does not answer about it");
                if let Err(e) = self.visits(seen, repo).await?.refuse(pr, told, &evt).await {
                    *seen = None;
                    return Err(e);
                }
            }
            if queued {
                unanswered.insert(pr);
            }
        }
        unseen?;
        if skipped {
            return Ok(());
        }
        if let Err(e) = self.visits(seen, repo).await?.sure(through).await {
            *seen = None;
            return Err(e);
        }
        Ok(())
    }

    async fn visits<'a>(&self, seen: &'a mut Option<Visits>, repo: &str) -> Result<&'a mut Visits> {
        if seen.is_none() {
            let visits = Visits::load(self.hub.clone(), repo).await?;
            if let Some((name, how)) = visits.mended() {
                self.mended.add(name, how);
            }
            *seen = Some(visits);
        }
        Ok(seen.as_mut().expect("visits"))
    }

    /// Ask the receiver about a pull request and these issues: the head of
    /// its source branch, and what an attempt binds. Ask before reading the
    /// evidence, so that the receiver refuses a later change.
    async fn asked(
        &self,
        seen: &mut Option<Visits>,
        repo: &str,
        remotes: &Remotes,
        about: (u64, &[u64]),
        told: u64,
        own: Own<'_>,
    ) -> Result<(String, Asked)> {
        let answer = remotes.ask(Some(about)).await?;
        let source = answer.source.context("the receiver named no source")?;
        let known = self.visits(seen, repo).await?;
        // Use the receiver's live head, never an old push delivered again.
        // Save the visit only once all pending owners have been told.
        if !known.same_visit(about.0, &source.visit) || told > 0 {
            let facts = self.history.lock().await.of_pull(repo, about.0).await?;
            self.cancellations
                .replaced(
                    self.hub.as_ref(),
                    repo,
                    about.0,
                    (&source.head, own.train_tip, own.sent),
                    &facts,
                    &self.settings.current().figures,
                )
                .await?;
        }
        let after = match known
            .note_head(about.0, &source.visit, told, &source.head, source.moved)
            .await
        {
            Ok(after) => after,
            Err(e) => {
                *seen = None;
                return Err(e);
            }
        };
        let began = known.began(about.0).context("missing visit")?;
        let moved = known.move_bound(about.0, known.evt().await?.created);
        let asked = Asked {
            receiver: answer.receiver,
            trail: known.trail(about.0).to_vec(),
            visit: source.visit,
            facts: source.facts,
            issues: about.1.to_vec(),
            after,
            began,
            moved,
        };
        Ok((source.head, asked))
    }

    /// Ask the receiver, read the evidence and judge. It decides nothing.
    async fn look(
        &self,
        lane: &mut Lane,
        s: &Settings,
        ask: &LandAsk,
        path_failure: Option<(String, anyhow::Error)>,
    ) -> Result<(Result<Asked, String>, View, Judged)> {
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        // The task and the closing issues, whose labels and state count. The
        // receiver always covers the pull request itself.
        let full = s.full(&ask.repo);
        let (issues, own) = risk::issues(self.hub.as_ref(), &ask.repo, &full, ask.pr).await?;
        let named: Vec<_> = own.into_iter().collect();
        let own = Own {
            train_tip: lane.train_tip.as_deref(),
            sent: &lane.sent,
        };
        let asked = match self
            .asked(
                &mut lane.visits,
                &lane.repo,
                remotes,
                (ask.pr, &named),
                0,
                own,
            )
            .await
        {
            Ok((head, asked)) if head == ask.head => Ok(asked),
            Ok((head, _)) => Err(format!("the source branch is at {head}")),
            Err(e) => Err(format!("{e:#}")),
        };
        let timed = asked.as_ref().is_ok_and(|a| a.moved.is_some());
        let (view, task) = self.read_change(lane, s, ask, issues, timed).await?;
        let said = asked.as_ref().map_err(String::as_str);
        let mut judged = self
            .judge(lane, s, ask, said, (&view, task), path_failure)
            .await?;
        judged.batch = Some(lane.batch);
        Ok((asked, view, judged))
    }

    async fn read_change(
        &self,
        lane: &mut Lane,
        s: &Settings,
        ask: &LandAsk,
        issues: risk::Issues,
        timed: bool,
    ) -> Result<(View, Option<u64>)> {
        let target = Target {
            repo: &ask.repo,
            issue: ask.task(),
            pr: ask.pr,
            head: &ask.head,
            main: "",
        };
        let lost = self.history.lock().await.lost();
        let turns = match lost {
            Some(lost) => {
                let turns = loss::turns(self.hub.as_ref(), &lost, &ask.repo, ask.task()).await?;
                Some((lost, turns))
            }
            None => None,
        };
        let (mut view, task, made) = {
            let mut history = self.history.lock().await;
            history.configure(&s.figures);
            let view = history.view_past(target, issues, turns.as_ref()).await?;
            (
                view,
                history.task_of(&ask.repo, ask.pr).await?,
                history.made(),
            )
        };
        if timed {
            view.restore_visit_times(self.hub.as_ref(), made).await?;
        }
        let read = lane.mains.read(self.hub.as_ref(), &lane.repo, &self.mended);
        Box::pin(read).await?;
        lane.unread |= !lane.mains.whole();
        Ok((view, task))
    }

    /// Why this judgement cannot end the ask: it was made against an older `main` than the
    /// head merged, or that is not known yet. Forge can have told of the merge since.
    async fn unsure(
        &self,
        lane: &mut Lane,
        ask: &LandAsk,
        judged: &Judged,
    ) -> Result<Option<String>> {
        if !judged.fetched || judged.standing.end().is_none() {
            return Ok(None);
        }
        let main = judged.main.as_deref().context("missing main")?;
        let mut compared: Option<BTreeSet<String>> = None;
        for _ in 0..COMPARISONS {
            let read = lane.mains.read(self.hub.as_ref(), &lane.repo, &self.mended);
            Box::pin(read).await?;
            if !lane.mains.whole() {
                break;
            }
            // Only a merge that came since the comparison calls for another, so other
            // events hold up nothing.
            let known = lane.known_mains();
            let is_old = |of: &BTreeSet<String>| known.iter().all(|main| of.contains(*main));
            if compared.as_ref().is_some_and(is_old) {
                return Ok(None);
            }
            let remotes = lane.remotes.as_ref().context("no Git remotes")?;
            match remotes.newer_main(main, &ask.head, &known).await {
                Ok(Some(newer)) => return Ok(Some(older_main(main, &newer))),
                Ok(None) => {}
                Err(e) if e.is::<Unmet>() => return Ok(Some(e.to_string())),
                Err(e) => return Err(e),
            }
            compared = Some(known.into_iter().map(str::to_owned).collect());
        }
        lane.unread = true;
        Ok(Some(UNREAD.into()))
    }

    async fn fresh_decision(
        &self,
        lane: &mut Lane,
        ask: &LandAsk,
        view: &mut View,
        judged: &Judged,
    ) -> Result<bool> {
        if view.extend(self.hub.as_ref(), self.newest().await?).await? {
            return Ok(false);
        }
        if self.unsure(lane, ask, judged).await?.is_some() {
            lane.unread = true;
            return Ok(false);
        }
        Ok(true)
    }

    async fn terminal(
        &self,
        r: &Repo,
        s: &Settings,
        ask: &LandAsk,
        judged: &Judged,
        end: End,
        why: &str,
    ) -> Result<Next> {
        let mut body = refused(ask, end, why, judged.main.as_deref());
        let lacked = judged.standing.lacked();
        if !lacked.is_empty() {
            body["ids"] = json!(lacked);
        }
        ensure!(
            schema::accepts("evt.lander.refused.v1", &body),
            "invalid refusal"
        );
        self.refuse(r, s, ask, body).await
    }

    async fn consider(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        ask: &LandAsk,
        place: (usize, usize),
        ahead: &mut Ahead,
    ) -> Result<Next> {
        self.same_evt().await?;
        let (asked, mut view, mut judged) = self.look(lane, s, ask, None).await?;
        if let Some(why) = self.unsure(lane, ask, &judged).await? {
            judged = Judged {
                batch: judged.batch,
                main: judged.main.take(),
                ..Default::default()
            };
            judged.standing.take::<()>(1, Err(on(1, why)));
        }
        let asked = asked.as_ref().map_err(String::as_str);
        judged.standing.word = lane.words.get(&ask.request).cloned();
        let wide = judged
            .change
            .as_ref()
            .is_some_and(|c| plan::is_area(&c.unit));
        // A wide ask whose gate has already begun (work running or a proof passed on this main)
        // may finish even after `wide.hours` ends or `wide.at_once` falls.
        let begun = judged.running || !judged.work.is_empty();
        if judged.running {
            // After a restart no reply tells of it.
            let rows = lane.gates.iter().filter(|row| row.request == ask.request);
            let at = rows.map(|row| (row.request.clone(), row.main.clone()));
            lane.taken.extend(at);
        }
        let fresh_repository = plan::whole(&judged.rows) && !begun && !judged.gate_failed;
        if fresh_repository
            && judged.standing.end().is_none()
            && judged.gating
            && lane.batch.limit() == 0
        {
            judged.standing.replace(5, on(5, lane.batch.held()));
            judged.unplanned();
            judged.stands = false;
        }
        if wide && judged.standing.end().is_none() && !begun && judged.gating {
            let wide_cfg = self.settings.current().wide;
            let now = self.now();
            let only_gate_pre = !judged.standing.holds() && judged.standing.join_gate();
            let defer = if wide_cfg.at_once == 0 {
                Some(WIDE_HELD.into())
            } else if let Some(until) = wide_cfg.next_open(now) {
                Some(format!(
                    "no build yet: kit/ and contracts/ landings wait until {} \
                     (wide.hours is {} UTC)",
                    hgl_ai_kit::clock::utc_stamp(until),
                    wide_cfg.hours
                ))
            } else if only_gate_pre {
                let busy = ahead.wide_busy(&ask.request, judged.main.as_deref(), lane);
                if busy.len() >= wide_cfg.at_once as usize {
                    for (req, _, assumed) in &busy {
                        if *assumed {
                            ahead.wide_assumed.insert(req.clone());
                        }
                    }
                    let names = busy
                        .iter()
                        .map(|(_, pr, _)| format!("#{pr}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    Some(format!(
                        "no build yet: kit/ and contracts/ landings wait for {names} to land \
                         (wide.at_once is {})",
                        wide_cfg.at_once
                    ))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(why) = defer {
                judged.standing.replace(5, on(5, why));
                judged.unplanned();
                judged.stands = false;
            }
        }
        let body = judged.status(ask, place)?;
        let end = judged.standing.end();
        let waits = end.is_none() && !judged.standing.holds();
        let news = lane.told.get(&ask.request) != Some(&body);
        let only_gate = waits && judged.standing.join_gate();
        let lacks_gate = only_gate && judged.gating;
        // One that no builder takes is asked for again when that is due, and has no place: it
        // would keep that from those behind it for as long as its builder is away.
        let taken = !lane.untaken.contains(&ask.request);
        let untaken = judged.gating && !judged.running && !taken;
        let placed = lacks_gate && !untaken && ahead.left > 0;
        ahead.left -= u32::from(placed);
        let gates = placed || lacks_gate && untaken;
        ahead.wide_seen.insert(ask.request.clone());
        if wide && end.is_none() {
            let active = (begun && (judged.running || judged.standing.holds() || lacks_gate))
                || (gates && (!untaken || !judged.open.is_empty()));
            if active {
                lane.wide_idle.remove(&ask.request);
                ahead.wide_active.insert(ask.request.clone(), ask.pr);
                if begun {
                    ahead.wide_begun.insert(ask.request.clone());
                    if let Some(main) = &judged.main {
                        lane.wide_begun.insert(ask.request.clone(), main.clone());
                    }
                } else {
                    lane.wide_begun.remove(&ask.request);
                }
            } else {
                lane.wide_begun.remove(&ask.request);
                lane.wide_idle.insert(ask.request.clone());
                if ahead.wide_assumed.contains(&ask.request) {
                    ahead.wide_recheck = true;
                }
            }
        }
        let change = judged.change.take();
        if let Some(change) = &change {
            let ready = judged.standing.can_join();
            if end.is_none() && ready && judged.stands && !untaken {
                if lane.stack.most > 0 {
                    ahead.eligible.insert(ask.request.clone(), ask.clone());
                }
                lane.stack.add(&ask.request, ask.pr, &ask.head, change);
            }
            lane.changes.insert(ask.request.clone(), change.clone());
        }
        // One that runs keeps its place, whatever the figure is now or the last reply was.
        // Without a builder that takes it, a gate can stay out for long.
        let next = gates && taken;
        // Behind another that waits, one that lacks a place, or waits for those under it, keeps
        // its order too. One whose gate cannot be planned gives up its turn here as well.
        let kept = lacks_gate || only_gate && judged.on_top;
        let behind = kept && taken && lane.stack.has_waiters();
        if lacks_gate && judged.running || next || behind {
            // A landing ends the round before its requests leave, so a new one goes first.
            let unsent = next && !judged.running && !judged.open.is_empty();
            lane.stack.wait(ask.pr, change.clone().filter(|_| !unsent));
        }
        // Judging took a while. A drop or a newer ask can have come since.
        if (!waits || news) && !self.still(r, s, ask).await? {
            return Ok(Next::Again);
        }
        if waits {
            if news {
                self.tell(ask, &body).await?;
                lane.told.insert(ask.request.clone(), body);
            }
            if only_gate
                && lane.mark.is_some()
                && !lane.unread
                && let Some(tip) = judged.passed_stack.take()
                && let Some((_, under)) = &judged.base
                && let Some(main) = &judged.main
                && let Some(members) = ahead.members(under, &ask.request)
                && lane.stack.can_land(&members, &lane.changes)
                && Box::pin(self.land_stack(lane, r, s, &members, main, &tip)).await?
            {
                return Ok(Next::Again);
            }
            if gates && !judged.open.is_empty() {
                ahead.open.push(Asking {
                    ask: ask.clone(),
                    requests: judged.open,
                    base: judged.base,
                    held: judged.held.is_some(),
                    fresh_wide: wide && !begun,
                    fresh_repository,
                });
                return Ok(Next::Waits);
            }
            return not_taken(judged.held.filter(|_| gates));
        }
        // Until it has landed no later ask that is not independent of it does, whatever keeps
        // it from landing at this look.
        let held_up = match &end {
            Some(_) => None,
            None => {
                let why = lane.stack.held_up(change.as_ref());
                lane.stack.wait(ask.pr, change);
                why
            }
        };
        // The round has the trouble, and looks again after its wait.
        if end.is_none() && lane.mark.is_none() {
            // An earlier ask of this round can have used the mark up in vain.
            let why = lane.stuck.as_deref().unwrap_or(UNFENCED);
            judged.standing.gone |= lane.stuck.is_some();
            let body = judged.unproven(ask, place, why)?;
            if lane.told.get(&ask.request) != Some(&body) {
                self.tell(ask, &body).await?;
                lane.told.insert(ask.request.clone(), body);
            }
            return Ok(Next::Waits);
        }
        if let Some(why) = held_up {
            let body = judged.unproven(ask, place, &why)?;
            if lane.told.get(&ask.request) != Some(&body) {
                self.tell(ask, &body).await?;
                lane.told.insert(ask.request.clone(), body);
            }
            return Ok(Next::Waits);
        }
        // It is not ready before the forge has answered for this attempt.
        let said = match &end {
            Some(_) => body.clone(),
            None => {
                let why = lane.unproven.get(&ask.request);
                judged.unproven(ask, place, why.map_or(UNPROVEN, String::as_str))?
            }
        };
        if lane.told.get(&ask.request) != Some(&said) {
            self.tell(ask, &said).await?;
            lane.told.insert(ask.request.clone(), said);
        }
        // An end and a landing both rest on the whole record so far.
        if !self.fresh_decision(lane, ask, &mut view, &judged).await? {
            return Ok(Next::Waits);
        }
        if let Some((end, why)) = end {
            return self.terminal(r, s, ask, &judged, end, &why).await;
        }
        self.land(lane, r, s, ask, asked, &view, judged, body, place)
            .await
    }

    /// The copy of the events is of the EVT that the hub has now.
    async fn same_evt(&self) -> Result<()> {
        let made = self.history.lock().await.made();
        self.of_evt(crate::history::same_evt(self.hub.as_ref(), made).await)
    }

    /// The EVT tail bounds what a judgement rests on. In an EVT made again it
    /// would be a low one, with nothing left to read before it.
    async fn newest(&self) -> Result<u64> {
        let place = self.hub.events_tail().await?.seq;
        self.same_evt().await?;
        self.tail.fetch_max(place, Ordering::Relaxed);
        Ok(place)
    }

    /// A malformed turn cannot prove it belongs to another task.
    async fn attempt_event(&self, seq: u64) -> Result<Message> {
        let place = Place::new(hub::EVENTS, seq);
        let m = self
            .hub
            .read_at(&place)
            .await?
            .with_context(|| format!("unreadable EVT {seq}"))?;
        ensure!(m.place == place, "wrong event at EVT {seq}");
        if m.env.kind == "evt.bridge.turn" {
            ensure!(
                crate::evidence::understood_turn(&m),
                "unreadable turn at EVT {seq}"
            );
        }
        Ok(m)
    }

    async fn tell(&self, ask: &LandAsk, body: &Value) -> Result<()> {
        let event = Draft::new("evt.lander.status", body.clone())
            .id(format!("status-{}", hub::new_id()))
            .about(ask.about());
        let place = self.hub.publish(event).await?.place.seq;
        self.same_evt().await?;
        self.tail.fetch_max(place, Ordering::Relaxed);
        Ok(())
    }

    /// Each ask waits for the same reason, before any of it is judged. Line 1 has
    /// the command past that, so line 8 names no other.
    async fn tell_all(
        &self,
        told: &mut BTreeMap<String, Value>,
        words: &BTreeMap<String, String>,
        batch: Batch,
        asks: &[(LandAsk, (usize, usize))],
        why: &anyhow::Error,
    ) -> Result<()> {
        for (ask, place) in asks {
            let mut judged = Judged {
                batch: Some(batch),
                ..Judged::default()
            };
            judged.standing.gone = true;
            judged.standing.word = words.get(&ask.request).cloned();
            let body = judged.unproven(ask, *place, &format!("{why:#}"))?;
            if told.get(&ask.request) != Some(&body) {
                self.tell(ask, &body).await?;
                told.insert(ask.request.clone(), body);
            }
        }
        Ok(())
    }

    /// Whether the entry stands under a lease that is still ours.
    async fn still(&self, r: &Repo, s: &Settings, ask: &LandAsk) -> Result<bool> {
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, &ask.repo, &s.figures).await?;
        if let Err(e) = journal.refresh().await {
            self.let_go(&ask.repo, &mut slot).await;
            return Err(e);
        }
        Ok(journal.queue().asks().contains(ask))
    }

    async fn refuse(&self, r: &Repo, s: &Settings, ask: &LandAsk, body: Value) -> Result<Next> {
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, &ask.repo, &s.figures).await?;
        if !journal.queue().asks().contains(ask) {
            return Ok(Next::Again);
        }
        if let Err(e) = journal.refuse(ask, body).await {
            self.let_go(&ask.repo, &mut slot).await;
            return Err(e);
        }
        Ok(Next::Again)
    }

    #[allow(clippy::too_many_arguments)]
    fn decision_gate<'a>(
        s: &'a Settings,
        asked: Result<&'a Asked, &'a str>,
        view: &'a View,
        scope: &'a [&'a str],
        full_repo: &'a str,
        unit: &'a str,
        rows: &'a Value,
        work: &'a Works,
        hold_labels: &'a dyn Fn() -> Vec<String>,
        news: &'a dyn Fn() -> bool,
        held: &'a dyn Fn() -> LocalBoxFuture<'a, Result<()>>,
    ) -> Gate<'a> {
        Gate {
            write_v5: s.write_v5,
            write_scoped: s.write_scoped,
            asked,
            events: &view.events,
            passed: &view.passed,
            settings: &s.landing,
            scope,
            full_repo,
            issues: &view.issues,
            risk_wait: seconds(s.figures.risk_seconds),
            hold_labels,
            limits: s.figures.review(),
            unit,
            rows: Some(rows),
            checks: s.checks.as_deref(),
            work,
            revoked: &|_, _| false,
            news,
            held,
        }
    }

    /// Read git, the settings, the evidence and the gate. It writes only the
    /// staged merge on the second host.
    async fn judge(
        &self,
        lane: &mut Lane,
        s: &Settings,
        ask: &LandAsk,
        asked: Result<&Asked, &str>,
        (view, task): (&View, Option<u64>),
        path_failure: Option<(String, anyhow::Error)>,
    ) -> Result<Judged> {
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let (ws, forge) = (&remotes.ws, &remotes.forge);
        let main = ws.remote_ref(forge, MAIN).await;
        // What the record alone ends needs nothing of git: the pull ref of a
        // closed change can be gone, and its merge need not stage.
        if let Some(over) = over(ask, view, task) {
            let mut j = Judged {
                main: main.ok().flatten(),
                ..Default::default()
            };
            j.standing.take::<()>(1, Err(over));
            return Ok(j);
        }
        let main = main?.context("main is absent")?;
        let head = ws.remote_ref(forge, &pull_ref(ask.pr)).await?;
        let mut j = Judged {
            main: Some(main.clone()),
            ..Default::default()
        };
        if !j.check_head(ask, head.as_deref(), path_failure) {
            return Ok(j);
        }
        let cached = lane.train.is_some()
            && lane
                .merges
                .get(&ask.request)
                .is_some_and(|m| m.matches(&main, ask));
        let ends = if cached {
            Ok(())
        } else {
            remotes.fetch_ends(ask.pr, &main, &ask.head).await
        };
        if ends.is_ok() {
            j.fetched = true;
            // Against an older `main` its own landings would count as the change's (#4815).
            let known = lane.known_mains();
            let newer = match remotes.newer_main(&main, &ask.head, &known).await {
                Ok(newer) => newer,
                Err(e) if e.is::<Unmet>() => {
                    j.standing.take::<()>(1, Err(e));
                    return Ok(j);
                }
                Err(e) => return Err(e),
            };
            if let Some(newer) = newer {
                let why = older_main(&main, &newer);
                j.standing.take::<()>(1, Err(on(1, why)));
                return Ok(j);
            }
            // Nor is a gate asked for or a merge staged on one that can be older.
            if !lane.mains.whole() {
                j.standing.take::<()>(1, Err(on(1, UNREAD)));
                return Ok(j);
            }
        }
        let staged = match ends {
            Ok(()) if let Some(train) = &lane.train => {
                let cache = lane.merges.get_mut(&ask.request).filter(|_| cached);
                train.stage(ws, &main, ask, cache).await
            }
            Ok(()) => {
                let now = self.now();
                remotes.stage_fetched(ask.pr, &main, &ask.head, now).await
            }
            Err(e) => Err(e),
        };
        let staged = match staged {
            Ok(staged) => staged,
            Err(ref e) if let Some(conflict) = e.downcast_ref::<train::PrefixConflict>() => {
                j.prefix_conflict = true;
                // An included ancestor still needs its own flow judgement.
                let ahead = matches!(conflict, train::PrefixConflict::Merge(_))
                    && lane.train.as_ref().is_some_and(|t| t.compiling);
                let why = train::ahead::conflict(ahead, &e.to_string());
                j.standing.take::<()>(6, Err(why));
                return Ok(j);
            }
            Err(e) if e.is::<Unmet>() => {
                j.standing.take::<()>(6, Err(e));
                return Ok(j);
            }
            Err(e) => return Err(e),
        };
        let stage = match &lane.train {
            Some(_) => Stage::Member {
                base: &main,
                merge: &staged.merge,
            },
            None => Stage::Single,
        };
        let main = &staged.main;
        // The push brings these commits to `main`, and the forge acts on their
        // closing keywords then.
        let commits = match ws.commit_messages(main, &ask.head).await {
            Ok(commits) => commits,
            Err(e) if e.is::<Unmet>() => {
                j.standing.take::<()>(1, Err(e));
                return Ok(j);
            }
            Err(e) => return Err(e),
        };
        let closes = closing::check(&s.full(&ask.repo), ask.task(), &commits);
        let clean = if closes.is_ok() {
            hygiene::check(ws, &staged).await?
        } else {
            closes
        };
        if clean.is_err() && !lane.flow_destination {
            j.standing.take(1, clean);
            return Ok(j);
        }
        if let Some(why) = &view.unproved {
            j.standing.take::<()>(1, Err(on(1, why.as_str())));
            return Ok(j);
        }
        let target = Target {
            repo: &ask.repo,
            issue: ask.task(),
            pr: ask.pr,
            head: &ask.head,
            main,
        };
        let changes = match remotes.landing_changes(target, &staged.merge, stage).await {
            Ok(paths) => paths,
            Err(e) if e.is::<Unmet>() => {
                j.standing.take::<()>(1, Err(e));
                return Ok(j);
            }
            Err(e) => return Err(e),
        };
        let paths = changes.combined();
        let mut unplanned = None;
        let chosen = match landing_file(s) {
            Ok(file) => match choose(ws, &ask.repo, &file, &paths, [main, &staged.merge]).await? {
                Err(e) if lane.flow_destination => {
                    unplanned = Some(e);
                    Ok((plan::REPOSITORY.to_owned(), file))
                }
                other => other.map(|unit| (unit, file)),
            },
            Err(e) => Err(on(5, e.to_string())),
        };
        let Some((unit, file)) = j.standing.take(1, chosen) else {
            return Ok(j);
        };
        j.rows = plan::rows(&file, &ask.repo).clone();
        j.scope = plan::scope(&unit, &j.rows);
        j.change = Some(Changes {
            unit: unit.clone(),
            paths,
        });
        let source = Source {
            ws,
            file: &file,
            repo: &ask.repo,
            staged: &staged,
            checks: s.checks.as_deref(),
        };
        let targets = if let Some(e) = unplanned {
            Err(e)
        } else if lane.train.is_some() && !plan::whole(&j.rows) {
            source.member_targets(&unit, &changes).await
        } else {
            Box::pin(source.targets(&unit)).await
        };
        if lane.train.is_some() {
            j.member_paths = Some(changes);
        }
        let gate = match targets {
            Ok(targets) => {
                j.targets = targets;
                let own = lane.gates.iter().filter(|row| row.request == ask.request);
                let own: Vec<_> = own.cloned().collect();
                let past = Past::new(ws, &staged, &unit, &own);
                let above = if lane.train.is_some() {
                    Ok(None)
                } else {
                    Box::pin(self.above(lane, &source, ask, &unit, &own, &mut j)).await
                };
                match above {
                    Ok(above) => {
                        let on = (&staged, &past, above.as_ref());
                        Box::pin(self.gate(lane, ask, asked, view, on, &mut j)).await
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        };
        let scope: Vec<_> = j.scope.iter().map(String::as_str).collect();
        let full = s.full(&ask.repo);
        let holds = || s.hold_labels.clone();
        let judge = Self::decision_gate(
            s,
            asked,
            view,
            &scope,
            &full,
            &unit,
            &j.rows,
            &j.work,
            &holds,
            &|| false,
            &|| Box::pin(async { Ok(()) }),
        );
        j.standing = judge
            .standing(
                self.hub.as_ref(),
                remotes,
                ask,
                &staged,
                lane.mark.as_deref(),
                stage,
            )
            .await;
        if let Err(e) = clean {
            if j.standing.flow.as_ref().is_some_and(|f| f.mark.is_some()) {
                j.standing.proof::<()>(1, Err(e));
            } else {
                j.standing.take::<()>(1, Err(e));
            }
        }
        if !j.standing.needs(5) && lane.train.is_some() {
            // An optional gate may have failed after choosing platforms,
            // for example when a unit recipe was missing. Keep that member
            // out of shared tests in either position in the train.
            if gate.is_err() {
                j.targets.clear();
            }
            if j.targets.is_empty() {
                let originals =
                    complete_originals(&view.events, &view.passed).map_err(anyhow::Error::msg)?;
                let push = crate::tier::bound(target, &originals)?.0.after;
                let cutoff = Asked::cutoff(asked.ok(), push);
                j.after = cutoff.request_after(&originals);
                j.moved = cutoff.timed_bound();
                // A gate-free admission carries no test platforms. Dispatch
                // derives the deployment from the actual first-parent diff.
                j.targets.push(GateUnit {
                    unit,
                    platforms: Vec::new(),
                });
            }
            j.stands = true;
        }
        if let Err(e) = gate
            && j.standing.needs(5)
        {
            j.standing.replace(5, e);
        }
        j.staged = Some(staged);
        Ok(j)
    }

    /// What the gate of this change stands on, if it depends on asks ahead of it. Its base
    /// is the `main` of now with those merged in the order of landing.
    async fn above(
        &self,
        lane: &Lane,
        source: &Source<'_>,
        ask: &LandAsk,
        unit: &str,
        own: &[AskedOn],
        j: &mut Judged,
    ) -> Result<Option<Above>> {
        let under = lane.stack.under(unit);
        if under.is_empty() {
            return Ok(None);
        }
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let most = lane.stack.most;
        let names = under.iter().map(|below| format!("#{}", below.pr));
        let names = names.collect::<Vec<_>>().join(", ");
        let why = format!(
            "no build yet: its gate would stand on {} changes ({names}), and \
             figures.stack_ahead is {most}",
            under.len()
        );
        let deep = || Above::Waits {
            why: why.clone(),
            stands: true,
        };
        // A gate from before the figure fell stays.
        let over = under.len() > most;
        if over && !own.iter().any(AskedOn::is_staged) {
            return Ok(Some(deep()));
        }
        let heads: Vec<_> = under.iter().map(|b| (b.pr, b.head.as_str())).collect();
        let (base, tree) = match remotes
            .stack(&source.staged.main, &heads, &ask.head)
            .await?
        {
            Ok(made) => made,
            Err(pr) => {
                return Ok(Some(Above::Waits {
                    why: format!("no build yet: it conflicts with #{pr}, which is to land first"),
                    stands: false,
                }));
            }
        };
        let staged = Staged {
            pr: ask.pr,
            main: base.clone(),
            head: ask.head.clone(),
            merge: tree.clone(),
            tree,
        };
        if over {
            let past = Past::new(&remotes.ws, &staged, unit, own);
            for row in own {
                if row.main != base && !matches!(past.counts(&row.main).await, Ok(Some(_))) {
                    return Ok(Some(deep()));
                }
            }
        }
        let planned = Source {
            staged: &staged,
            ..*source
        };
        let platforms = match Box::pin(planned.targets(unit)).await {
            Ok(mut targets) => {
                ensure!(targets.len() == 1, "a stacked change has one target");
                targets.remove(0).platforms
            }
            // It can be the fault of one ahead.
            Err(e) if e.is::<Unmet>() => {
                return Ok(Some(Above::Waits {
                    why: format!("no build yet on top of {names}: {e}"),
                    stands: false,
                }));
            }
            Err(e) => return Err(e),
        };
        let on = under.iter().map(|below| below.request.clone()).collect();
        j.base = Some((base, on));
        Ok(Some(Above::On(Planned {
            staged,
            platforms,
            names,
            over: over.then_some(why),
        })))
    }

    /// The gate of a change that depends on asks ahead, which `gate` is on the staged main.
    /// An exact pass can cover the stack. A failure can be the fault of one below.
    async fn gate_above(
        &self,
        ws: &GitWorkspace,
        gate: plan::Gate<'_>,
        above: &Above,
        (own, sent): (&[AskedOn], &[SentGate]),
        j: &mut Judged,
    ) -> Result<()> {
        j.on_top = true;
        let planned = match above {
            Above::On(planned) => planned,
            Above::Waits { why, stands } => {
                j.stands = *stands;
                anyhow::bail!("{why}");
            }
        };
        let (staged, names) = (&planned.staged, &planned.names);
        let file = plan::tests_file(&gate.ask.repo, gate.unit, staged);
        let recipe = ws.texts(&[file]).await?.pop().flatten();
        let recipe = recipe.with_context(|| format!("missing tests.toml on top of {names}"))?;
        let past = Past::new(ws, staged, gate.unit, own);
        let gate = plan::Gate {
            staged,
            test_recipe: plan::recipe_rev(recipe.as_bytes()),
            past: Some(&past),
            ..gate
        };
        let (mut waits, mut failed, mut stop) = (Vec::new(), false, false);
        let settings = self.settings.current();
        let more = format!(" on top of {names}");
        let mut exact = 0;
        for platform in &planned.platforms {
            waits.push(match gate.state(self.hub.as_ref(), platform).await {
                Ok(State::Pass(work)) => {
                    if work.base.is_none()
                        && own.iter().any(|row| {
                            row.is_of(&gate.ask.request, gate.unit, platform)
                                && row.main == staged.main
                                && j.base.as_ref().is_some_and(|(_, on)| *on == row.on)
                        })
                    {
                        exact += 1;
                    }
                    format!("{platform}: passed on top of {names}, and waits for that to land")
                }
                Ok(State::Open(_) | State::Held(_)) if planned.over.is_some() => {
                    planned.over.clone().unwrap_or_default()
                }
                Ok(state) => {
                    let said = j.note((gate.unit, platform), platform, state, &more);
                    said.unwrap_or_default()
                }
                Err(e) if plan::is_end(&e) => {
                    failed = true;
                    if e.downcast_ref::<Unmet>().is_some_and(Unmet::gate_failed) {
                        if settings.gate.stop_on_failure {
                            j.open.clear();
                        }
                        stop |= self
                            .cancellations
                            .failed(self.hub.as_ref(), (&gate, sent), platform, &settings, true)
                            .await?;
                    } else {
                        stop = true;
                    }
                    format!("{e}. That was on top of {names}, and counts once they have landed")
                }
                Err(e) => {
                    j.unplanned();
                    return Err(e);
                }
            });
        }
        if stop {
            // Nothing more is asked for on this base.
            j.gating = j.running;
            j.open.clear();
            j.held = None;
        }
        if exact > 0 && exact == planned.platforms.len() {
            j.passed_stack = Some(staged.clone());
        }
        j.stands = !failed;
        anyhow::bail!(waits.join("; "))
    }

    /// The pass of each target on each platform into `work`, and what is still
    /// to ask for.
    async fn gate(
        &self,
        lane: &Lane,
        ask: &LandAsk,
        asked: Result<&Asked, &str>,
        view: &View,
        (staged, past, above): (&Staged, &Past<'_>, Option<&Above>),
        j: &mut Judged,
    ) -> Result<()> {
        let targets = j.targets.clone();
        let changed = targets.first().context("missing gate target")?;
        let target = Target {
            repo: &ask.repo,
            issue: ask.task(),
            pr: ask.pr,
            head: &ask.head,
            main: &staged.main,
        };
        let originals =
            complete_originals(&view.events, &view.passed).map_err(anyhow::Error::msg)?;
        let after = crate::tier::bound(target, &originals)?.0.after;
        let cutoff = Asked::cutoff(asked.ok(), after);
        let after = cutoff.request_after(&originals);
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        // Area plans are trusted only on published main, never on a
        // preceding member's unlanded change of the builder.
        let main = j.main.as_deref().context("missing main")?;
        let files: Vec<_> = targets
            .iter()
            .map(|t| plan::tests_file_at(&ask.repo, &t.unit, main, &staged.merge))
            .collect();
        if lane.train.is_some() {
            j.after = after;
            j.moved = cutoff.timed_bound();
        }
        let recipes = remotes.ws.texts(&files).await?;
        // Without it no pass of a whole repository counts, so none is asked for.
        let change = match changed.unit.as_str() {
            plan::REPOSITORY => Some(Change::read(&remotes.ws, staged).await?),
            _ => None,
        };
        let required = |unit: &str, recipe: Option<String>| {
            recipe.with_context(|| match plan::is_area(unit) {
                true => format!("main has no reviewed plan of the tests of {unit}"),
                false => "missing tests.toml in the merge".into(),
            })
        };
        if lane.train.is_some() {
            for (target, recipe) in targets.iter().zip(recipes) {
                required(&target.unit, recipe)?;
            }
            j.after = after;
            j.moved = cutoff.timed_bound();
            j.stands = true;
            return Ok(());
        }
        // After a restart these alone tell which retry the builder took.
        let recorded_ids = self.recorded_for_ask(lane, ask).await?;
        let many = targets.len() > 1;
        let life = lane.lives.get(&ask.request).copied();
        let sent = lane.sent.as_slice();
        let (mut waits, mut whole) = (Vec::new(), true);
        let mut ended = None;
        let settings = self.settings.current();
        for (target, recipe) in targets.iter().zip(recipes) {
            let unit = target.unit.as_str();
            let recipe = required(unit, recipe)?;
            let gate = plan::Gate {
                ask,
                life,
                staged,
                unit,
                test_recipe: plan::recipe_rev(recipe.as_bytes()),
                change: change.as_ref(),
                originals: &originals,
                after,
                visit: asked
                    .ok()
                    .filter(|a| a.moved.is_some())
                    .map(|a| a.visit.as_str()),
                moved: cutoff.timed_bound(),
                asked: &lane.asked,
                past: Some(past),
                recorded: Some(&recorded_ids),
            };
            // Such a change has one target.
            if let Some(above) = above {
                // Such a pass lets it land now. While one before it holds it up it cannot,
                // and that one can void the pass: it is gated on top meanwhile, if it can be.
                let free = lane.stack.held_up(j.change.as_ref()).is_none();
                let mut works = Works::new();
                for platform in &target.platforms {
                    match gate.decided(self.hub.as_ref(), platform).await {
                        Ok(Some(work)) => {
                            works.insert((unit.to_owned(), platform.clone()), work);
                        }
                        Ok(None) => {}
                        // Nor does a failure end the ask then: that one can mend it.
                        Err(e) if !free && plan::is_end(&e) => {}
                        Err(e) => {
                            if e.downcast_ref::<Unmet>().is_some_and(Unmet::gate_failed) {
                                self.cancellations
                                    .failed(
                                        self.hub.as_ref(),
                                        (&gate, sent),
                                        platform,
                                        &settings,
                                        false,
                                    )
                                    .await?;
                            }
                            return Err(e);
                        }
                    }
                }
                let stands = match above {
                    Above::On(_) => free.then_some(true),
                    Above::Waits { stands, .. } => Some(*stands),
                };
                if works.len() == target.platforms.len()
                    && let Some(stands) = stands
                {
                    (j.work, j.stands) = (works, stands);
                    return Ok(());
                }
                let own = (past.own(), sent);
                return Box::pin(self.gate_above(&remotes.ws, gate, above, own, j)).await;
            }
            for platform in &target.platforms {
                let on = match many {
                    true => format!("{unit} {platform}"),
                    false => platform.clone(),
                };
                let past = || {
                    let past = gate.earlier(platform);
                    past.map_or(String::new(), |why| format!(" ({why})"))
                };
                let state = match gate.state(self.hub.as_ref(), platform).await {
                    Ok(state) => state,
                    Err(e) if plan::is_end(&e) => {
                        let failed = e.downcast_ref::<Unmet>().is_some_and(Unmet::gate_failed);
                        j.gate_failed |= failed;
                        let e = if many { of_target(unit, e) } else { e };
                        if failed && settings.gate.stop_on_failure {
                            j.unplanned();
                            self.cancellations
                                .failed(
                                    self.hub.as_ref(),
                                    (&gate, sent),
                                    platform,
                                    &settings,
                                    false,
                                )
                                .await?;
                            return Err(e);
                        }
                        // A stopped sibling can be first on a replay. Keep looking
                        // for the actual failure. With both results requested,
                        // an outstanding sibling still gets its turn.
                        if failed || ended.is_none() {
                            ended = Some(e);
                        }
                        continue;
                    }
                    Err(e) if !many => {
                        j.unplanned();
                        return Err(e);
                    }
                    Err(e) => {
                        let e = of_target(unit, e);
                        // The other proofs are asked for and shown all the same.
                        waits.push(e.to_string());
                        whole = false;
                        continue;
                    }
                };
                // It has begun: neither the hours nor the figures of new gates hold it.
                if matches!(state, State::Open(_) | State::Held(_)) {
                    match gate
                        .begun_in_another_life(self.hub.as_ref(), platform)
                        .await
                    {
                        Ok(begun) => j.running |= begun,
                        Err(e) => {
                            j.unplanned();
                            return Err(e);
                        }
                    }
                }
                waits.extend(j.note((unit, platform), &on, state, &past()));
            }
        }
        if let Some(e) = ended {
            if settings.gate.stop_on_failure || !j.gating {
                j.unplanned();
                return Err(e);
            }
            waits.push(e.to_string());
            whole = false;
        }
        j.stands = whole;
        if many && !waits.is_empty() {
            // The status line can cut the list, never the count.
            let all: usize = targets.iter().map(|t| t.platforms.len()).sum();
            anyhow::bail!(
                "{} of {all} proofs missing: {}",
                waits.len(),
                waits.join("; ")
            );
        }
        ensure!(waits.is_empty(), "{}", waits.join("; "));
        Ok(())
    }

    /// Have the forge keep the staged merge that each of these requests names, planned now or
    /// saved before. A request whose base it does not take leaves at a later look, and the
    /// others go on.
    async fn keep_bases(&self, lane: &mut Lane, open: &mut Vec<Asking>) -> Option<anyhow::Error> {
        let remotes = lane.remotes.as_ref()?;
        let (kept, mut trouble) = (lane.kept.get_or_insert_default(), None);
        for mut asking in std::mem::take(open) {
            for request in std::mem::take(&mut asking.requests) {
                let base = asking.staged(&request, &lane.gates).map(str::to_owned);
                if let Some(base) = base.filter(|base| !kept.contains(base)) {
                    if let Err(e) = remotes.keep_ahead(&base).await {
                        trouble.get_or_insert(e.context(asking.unkept()));
                        continue;
                    }
                    kept.insert(base);
                }
                asking.requests.push(request);
            }
            if !asking.requests.is_empty() {
                open.push(asking);
            }
        }
        trouble
    }

    /// Recheck fresh wide asks against live `[lander.wide]`, the clock and begun wide asks of
    /// this round before sending. Retries of already-begun wide gates stay.
    fn filter_fresh_wide(
        &self,
        lane: &mut Lane,
        open: &mut Vec<Asking>,
        wide_begun: usize,
    ) -> bool {
        if !open.iter().any(|asking| asking.fresh_wide) {
            return false;
        }
        let wide = self.settings.current().wide;
        let mut room = match wide.allows(self.now()) {
            true => (wide.at_once as usize).saturating_sub(wide_begun),
            false => 0,
        };
        let mut dropped = false;
        open.retain(|asking| {
            if !asking.fresh_wide {
                return true;
            }
            if room > 0 {
                room -= 1;
                return true;
            }
            lane.wide_idle.insert(asking.ask.request.clone());
            dropped = true;
            false
        });
        dropped
    }

    /// `batch = 0` holds fresh gates while allowing work of begun gates to finish.
    async fn filter_paused_batches(&self, repo: &str, open: &mut Vec<Asking>) -> bool {
        let s = self.settings.current();
        let held = open.iter().any(|a| a.fresh_repository)
            && Batch::read(self.hub.as_ref(), repo, s.figures.batch)
                .await
                .limit()
                == 0;
        let before = open.len();
        open.retain(|asking| {
            !s.train_repositories.contains(&asking.ask.repo) && (!asking.fresh_repository || !held)
        });
        before != open.len()
    }

    /// Send the gate requests of a round together, once the main of each gate that is not
    /// subject to live admission is saved. Fresh wide and repository-only gates are rechecked
    /// right before sending and recorded after dispatch. `true`: look again, as the builder
    /// took all of an ask, a fresh ask was held back, or no entry is left. The builder answers
    /// an unanswered request sent again under its own id. One it did not take is an error here, and goes again
    /// under another id after the wait ([plan::Told]).
    async fn ask_gates(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        mut open: Vec<Asking>,
        mut wide_begun: usize,
    ) -> Result<bool> {
        let mut unkept = self.keep_bases(lane, &mut open).await;
        let mut dropped = self.filter_fresh_wide(lane, &mut open, wide_begun);
        dropped |= self.filter_paused_batches(&lane.repo, &mut open).await;
        if open.is_empty() {
            return unkept.map_or(Ok(dropped), Err);
        }
        let mut any_sent = false;
        let mut trouble = unkept.take();
        while !open.is_empty() {
            // Save each run of fresh asks before recording any later ask, so recovery keeps
            // dispatch order if the lander stops before recording the fresh ones.
            let split = match open.iter().position(Asking::fresh) {
                Some(first) => open[first..]
                    .iter()
                    .position(|asking| !asking.fresh())
                    .map_or(open.len(), |offset| first + offset),
                None => open.len(),
            };
            let rest = open.split_off(split);
            let mut batch = open;
            open = rest;
            if !self
                .save_gates(lane, r, s, &mut batch, &mut trouble)
                .await?
            {
                if !any_sent && open.is_empty() {
                    return trouble.map_or(Ok(true), Err);
                }
                dropped = true;
                continue;
            }
            // The fresh asks have no journal rows yet, so dropping them takes no further write.
            dropped |= self.filter_fresh_wide(lane, &mut batch, wide_begun);
            dropped |= self.filter_paused_batches(&lane.repo, &mut batch).await;
            if batch.is_empty() {
                continue;
            }
            let mut pairs = Vec::with_capacity(batch.len());
            for asking in batch {
                let fresh_rows = if asking.fresh() {
                    let (ask, base) = (&asking.ask, asking.base.as_ref());
                    let mut rows = Vec::with_capacity(asking.requests.len());
                    for request in &asking.requests {
                        rows.push(plan::asked_on(ask, request, &lane.gates, base)?);
                    }
                    rows
                } else {
                    Vec::new()
                };
                pairs.push((asking, fresh_rows));
            }
            let until =
                hgl_ai_kit::clock::whole_second_up(self.now() + seconds(s.figures.ask_seconds));
            let answers = join_all(pairs.into_iter().map(|(asking, fresh_rows)| async move {
                let each = asking.requests.into_iter().map(|request| async move {
                    let text = |key: &str| request.body[key].as_str().map(str::to_owned);
                    let (build, base) = (text("id"), text("base"));
                    (build, base, self.send(s, request, until).await)
                });
                (
                    asking.ask,
                    asking.held,
                    asking.fresh_wide,
                    fresh_rows,
                    join_all(each).await,
                )
            }));
            let mut dispatched = Vec::new();
            let mut started_count = 0usize;
            let mut uncertain = false;
            for (ask, held, fresh_wide, fresh_rows, answers) in answers.await {
                let fresh = !fresh_rows.is_empty();
                let mut failed = None;
                let mut accepted = false;
                let mut timed_out = false;
                let mut untaken = false;
                for (build, base, answer) in answers {
                    let mut took = false;
                    match answer {
                        Ok((id, told)) => {
                            let why = match &told {
                                Told::Accepted => {
                                    took = true;
                                    None
                                }
                                Told::Late { .. } => Some(plan::LATE.to_owned()),
                                Told::Refused { why, .. } => Some(why.clone()),
                            };
                            if why.is_some() {
                                untaken = true;
                                failed = not_taken(why).err();
                            }
                            lane.asked.insert(id, (ask.request.clone(), told));
                        }
                        Err(e) => {
                            let recorded = match build.as_deref() {
                                Some(id) => plan::recorded(self.hub.as_ref(), id).await,
                                None => Ok(false),
                            };
                            match recorded {
                                Ok(true) => took = true,
                                Ok(false) => {
                                    untaken = true;
                                    if fresh {
                                        timed_out = true;
                                    }
                                }
                                Err(check_err) => {
                                    untaken = true;
                                    if fresh {
                                        uncertain = true;
                                    }
                                    let where_ = format!("{}#{}", ask.repo, ask.pr);
                                    trouble.get_or_insert(check_err.context(where_));
                                }
                            }
                            failed = Some(e);
                        }
                    }
                    if let Some(base) = base.filter(|_| took) {
                        accepted = true;
                        lane.taken.insert((ask.request.clone(), base));
                    }
                }
                if accepted {
                    lane.wide_idle.remove(&ask.request);
                }
                if accepted && fresh {
                    dispatched.extend(fresh_rows);
                    started_count += usize::from(fresh_wide);
                } else if timed_out && fresh {
                    dispatched.extend(fresh_rows.into_iter().map(|mut row| {
                        row.pending = true;
                        row
                    }));
                }
                match failed {
                    Some(e) => {
                        if untaken {
                            lane.untaken.insert(ask.request);
                        } else if !held {
                            lane.untaken.remove(&ask.request);
                        }
                        trouble.get_or_insert(e.context(format!("{}#{}", ask.repo, ask.pr)));
                    }
                    None => {
                        if !held {
                            lane.untaken.remove(&ask.request);
                        }
                        any_sent = true;
                    }
                }
            }
            if !dispatched.is_empty() {
                let save = self.record_dispatched_gates(lane, r, s, &dispatched);
                if let Err(e) = save.await {
                    lane.pending_gates.push(dispatched);
                    return Err(e);
                }
                wide_begun += started_count;
            }
            if uncertain {
                break;
            }
        }
        match trouble {
            Some(e) if !any_sent => Err(e),
            _ => Ok(any_sent || dropped),
        }
    }

    /// Persist `AskedOn` rows for fresh asks once a builder has accepted, recorded, or
    /// timed out on at least one request. Always promotes any matching `pending` rows on the
    /// same `main` to live in place so a request confirmed after a timeout keeps its original
    /// dispatch order.
    async fn record_dispatched_gates(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        gates: &[AskedOn],
    ) -> Result<()> {
        let mut slot = r.slot.lock().await;
        self.journal(&mut slot, &lane.repo, &s.figures).await?;
        let journal = slot.journal.as_mut().context("no lease")?;
        let open: BTreeSet<String> = journal
            .queue()
            .asks()
            .iter()
            .map(|ask| ask.request.clone())
            .collect();
        let gates: Vec<_> = gates
            .iter()
            .filter(|row| open.contains(&row.request))
            .cloned()
            .collect();
        if gates.is_empty() {
            return Ok(());
        }
        if let Err(e) = journal.promote_gates(gates).await {
            self.let_go(&lane.repo, &mut slot).await;
            return Err(e);
        }
        lane.gates = journal.gates().to_vec();
        Ok(())
    }

    /// Save the main of each of these gates, as a restart has to ask by the same one.
    /// Entries that left meanwhile are dropped from `open`. So are requests on a staged base
    /// under a lease that has not moved the fence: an earlier holder could still delete it.
    /// Fresh gates subject to live admission are recorded after they are dispatched.
    /// `false`: none is left.
    async fn save_gates(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        open: &mut Vec<Asking>,
        unkept: &mut Option<anyhow::Error>,
    ) -> Result<bool> {
        let mut slot = r.slot.lock().await;
        self.journal(&mut slot, &lane.repo, &s.figures).await?;
        let fenced = slot.held_fence().is_some();
        let journal = slot.journal.as_mut().context("no lease")?;
        if !fenced {
            for asking in open.iter_mut() {
                let all = std::mem::take(&mut asking.requests);
                let on_main = |m: &Draft| asking.staged(m, &lane.gates).is_none();
                let (left, held): (Vec<_>, Vec<_>) = all.into_iter().partition(on_main);
                asking.requests = left;
                if !held.is_empty() {
                    let e = anyhow::anyhow!("the fence of the staged bases has not moved");
                    unkept.get_or_insert(e.context(asking.unkept()));
                }
            }
            open.retain(|asking| !asking.requests.is_empty());
        }
        let saved = async {
            journal.refresh().await?;
            open.retain(|asking| journal.queue().asks().contains(&asking.ask));
            let mut gates = Vec::new();
            for asking in open.iter().filter(|asking| !asking.fresh()) {
                for request in &asking.requests {
                    let saved = journal.gates();
                    gates.push(plan::asked_on(
                        &asking.ask,
                        request,
                        saved,
                        asking.base.as_ref(),
                    )?);
                }
            }
            let hub = self.hub.as_ref();
            let mut sent = Vec::new();
            for asking in open.iter() {
                for request in &asking.requests {
                    let row = SentGate::of(&asking.ask, request)?;
                    // One more row does no harm, so what cannot be read counts as not there.
                    if !plan::recorded(hub, &row.build).await.unwrap_or(false) {
                        sent.push(row);
                    }
                }
            }
            let mut over = BTreeSet::new();
            for row in journal.sent().iter().filter(|row| !sent.contains(row)) {
                if self.is_over(lane, row).await {
                    over.insert(row.build.clone());
                }
            }
            journal.send_gates(gates, sent, &over).await
        };
        if let Err(e) = saved.await {
            self.let_go(&lane.repo, &mut slot).await;
            return Err(e);
        }
        lane.gates = journal.gates().to_vec();
        lane.sent = journal.sent().to_vec();
        Ok(!open.is_empty())
    }

    /// Whether nothing is left to stop by this row alone: the builder recorded the build or did
    /// not take it, it is stopped, or its pull request is over.
    async fn is_over(&self, lane: &Lane, row: &SentGate) -> bool {
        let told = lane.asked.get(&row.request).map(|(_, told)| told);
        let pulls = lane.visits.as_ref().map(Visits::pulls);
        if matches!(told, Some(Told::Late { .. } | Told::Refused { .. }))
            || pulls.is_some_and(|pulls| !pulls.contains(&row.pr))
        {
            return true;
        }
        let hub = self.hub.as_ref();
        plan::recorded(hub, &row.build).await.unwrap_or(false)
            || cancel::is_stopped(hub, &row.build).await.unwrap_or(false)
    }

    async fn send(&self, s: &Settings, request: Draft, until: Time) -> Result<(String, Told)> {
        let id = request.id.clone().context("missing gate id")?;
        let answer = request_gate(self.hub.as_ref(), &self.gate_delays, request, until).await?;
        let Answer::Reply(m) = answer else {
            anyhow::bail!("no builder answered gate request {id}");
        };
        let (_, reply) = Reply::of(&m.body)
            .filter(|(of, _)| *of == id && is_service(&m.env.sender, "builder"))
            .context("invalid reply to a gate request")?;
        let again = self.now() + seconds(s.figures.retry_seconds);
        let told = match (reply.state, reply.reason) {
            (Said::Refused, Some(why)) if why == plan::LATE => Told::Late { again },
            (Said::Refused, why) => Told::Refused {
                why: why.unwrap_or_else(|| "refused".into()),
                again,
            },
            _ => Told::Accepted,
        };
        Ok((id, told))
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
        ready: Value,
        place: (usize, usize),
    ) -> Result<Next> {
        let staged = judged.staged.take().context("nothing staged")?;
        let unit = &judged.targets.first().context("no gate target")?.unit;
        let scope: Vec<_> = judged.scope.iter().map(String::as_str).collect();
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let told = Cell::new(false);
        let held = || -> LocalBoxFuture<'_, Result<()>> {
            Box::pin(async {
                self.tell(ask, &ready).await?;
                told.set(true);
                Ok(())
            })
        };
        let full = s.full(&ask.repo);
        let holds = || self.settings.current().hold_labels;
        let news = || {
            if self
                .settings
                .current()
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
                return self.missed(lane, ask, &mut judged, place, e, false).await;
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
        let last = Cell::new(view.through);
        // Each check reads the tail once, so a second read follows a first
        // check that held.
        let reads = Cell::new(0);
        let tail = async || {
            reads.set(reads.get() + 1);
            let place = self.newest().await?;
            ensure!(place >= last.get(), "event history moved back");
            for seq in last.get() + 1..=place {
                let m = self.attempt_event(seq).await?;
                if view.concerns(&m) {
                    return Ok(place);
                }
            }
            last.set(place);
            Ok(view.through)
        };
        let read = || last.get();
        *r.heard.lock().expect("heard") = Some(Vec::new());
        let sent = journal
            .dispatch(remotes, staged, mark, &gate, &proof, tail, read)
            .await;
        *r.heard.lock().expect("heard") = None;
        let proven = reads.get() > 1;
        if told.get() {
            lane.told.insert(ask.request.clone(), ready.clone());
        }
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
        if journal
            .queue()
            .asks()
            .iter()
            .any(|a| a.request == ask.request)
        {
            let e = sent.err();
            let e = e.unwrap_or_else(|| anyhow::anyhow!("the push did not land"));
            return self.missed(lane, ask, &mut judged, place, e, proven).await;
        }
        Ok(Next::Again)
    }

    /// Say why the attempt did not land. The ask waits, and the next attempt needs a proof
    /// of its own. `proven`: this one had its proof, and its first check held.
    async fn missed(
        &self,
        lane: &mut Lane,
        ask: &LandAsk,
        judged: &mut Judged,
        place: (usize, usize),
        e: anyhow::Error,
        proven: bool,
    ) -> Result<Next> {
        lane.stuck = e.downcast_ref::<Stuck>().map(Stuck::to_string);
        let why = match e.downcast_ref::<Unmet>() {
            Some(unmet) if !proven && unmet.is_on(1) => {
                lane.unproven.insert(ask.request.clone(), unmet.to_string());
                unmet.to_string()
            }
            unmet => {
                lane.unproven.remove(&ask.request);
                match unmet {
                    // The next look shows it on its own line.
                    Some(_) => UNPROVEN.into(),
                    // Its command has to stay whole.
                    None => match &lane.stuck {
                        Some(stuck) => stuck.clone(),
                        None => format!("the last attempt did not land: {e:#}"),
                    },
                }
            }
        };
        // What the forge showed for this attempt alone, such as a hold.
        if let Some(unmet) = e.downcast_ref::<Unmet>().filter(|u| u.is_on(7)) {
            judged.standing.replace(7, unmet.clone().into());
        }
        judged.standing.gone |= lane.stuck.is_some();
        let body = judged.unproven(ask, place, &why)?;
        if lane.told.get(&ask.request) != Some(&body) {
            self.tell(ask, &body).await?;
            lane.told.insert(ask.request.clone(), body);
        }
        Err(e)
    }
}

/// Candidate `(unit, platform)` pairs from the landing settings for a gate with live admission.
fn admission_targets(primary: &str, rows: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(map) = rows.as_object() else {
        return out;
    };
    let mut push_row = |unit: &str| {
        if let Some(verdicts) = map.get(unit).and_then(|r| r["verdicts"].as_array()) {
            for platform in verdicts.iter().filter_map(Value::as_str) {
                out.push((unit.to_owned(), platform.to_owned()));
            }
        }
    };
    push_row(primary);
    if primary == plan::KIT {
        for unit in map.keys() {
            if plan::is_unit(unit) {
                push_row(unit);
            }
        }
    }
    out
}

/// An error, so that health shows it and the round looks again after its wait.
fn not_taken(held: Option<String>) -> Result<Next> {
    match held {
        Some(why) => anyhow::bail!("the builder did not take the gate request: {why}"),
        None => Ok(Next::Waits),
    }
}

/// What an ask changes on this `main`, which is in the workspace.
async fn changed(remotes: &Remotes, s: &Settings, ask: &LandAsk, main: &str) -> Result<Changes> {
    let (ws, name) = (&remotes.ws, pull_ref(ask.pr));
    let head = ws
        .fetch_ref_history(&remotes.forge, &name, "refs/hgl/head")
        .await?;
    ensure!(head.as_ref() == Some(&ask.head), "the head moved");
    let (tree, paths) = remotes.merged_paths(main, &ask.head, Stage::Single).await?;
    let paths = paths.combined();
    let file = landing_file(s)?;
    let unit = choose(ws, &ask.repo, &file, &paths, [main, &tree]).await??;
    Ok(Changes { unit, paths })
}

/// The gate of these paths. The outer error is git's, the inner says why
/// there is no gate. `commits` are `main` and the merge.
async fn choose(
    ws: &GitWorkspace,
    repo: &str,
    file: &Value,
    paths: &BTreeSet<String>,
    commits: [&str; 2],
) -> Result<Result<String>> {
    let rows = plan::rows(file, repo);
    if plan::whole(rows) {
        let trees = ["units/ in main", "units/ in the merge"];
        for (commit, which) in commits.into_iter().zip(trees) {
            match ws.first_unit_in(commit, which).await {
                Ok(Some(unit)) => return Ok(Err(plan::out_of_date(repo, &unit))),
                Ok(None) => {}
                Err(e) if e.is::<Unmet>() => return Ok(Err(e)),
                Err(e) => return Err(e),
            }
        }
    }
    Ok(plan::unit_of(repo, rows, paths))
}

/// Why the record so far ends this ask, whatever git and the gate say: the
/// pull request is over, or Forge binds it to another task.
fn over(ask: &LandAsk, view: &View, task: Option<u64>) -> Option<anyhow::Error> {
    if let Some(task) = task.filter(|t| *t != ask.task()) {
        return Some(blocked(wrong_task(task)));
    }
    let target = Target {
        repo: &ask.repo,
        issue: ask.task(),
        pr: ask.pr,
        head: &ask.head,
        main: "",
    };
    let originals = complete_originals(&view.events, &view.passed).ok()?;
    let e = crate::tier::from_originals(target, &originals).err()?;
    e.downcast_ref::<Unmet>()
        .is_some_and(Unmet::is_end)
        .then_some(e)
}

/// Whether every place so far was read: the next one is empty, and `tail`, the
/// newest that this run knows of, is not past it.
async fn caught_up(hub: &dyn Hub, history: (Time, u64, Option<Lost>), tail: u64) -> Check {
    let (made, read, lost) = history;
    if let Err(e) = crate::history::same_evt(hub, made).await {
        let why = redact(&e.to_string());
        return match e.is::<Remade>() {
            true => Check::fail(
                "evidence",
                why,
                "wait: the lander starts again by itself, keeps this evidence and begins anew. \
                 Do not reset or edit it by hand",
            ),
            false => Check::warn(
                "evidence",
                format!("not known whether EVT is still the same: {why}"),
                "see that the hub answers",
            ),
        };
    }
    let through = format!("read through EVT {read}");
    // One set aside in an EVT that is gone is refused, so do not send for it.
    let unskip = match lost.as_ref().is_some_and(|l| !l.ranges.is_empty()) {
        true => "unskip the message if one is set aside there. Else ",
        false => "",
    };
    // A change can land past it, by the rule of `loss.rs`.
    let without = match &lost {
        None => None,
        Some(lost) => match loss::same_seats(hub, lost).await {
            Ok(Ok(())) => Some(format!(
                "{lost} is lost: a change lands only if each turn that could write it began later"
            )),
            Ok(Err(why)) => {
                return Check::fail(
                    "evidence",
                    format!("{through}. {lost} is lost, and {why}: nothing lands"),
                    format!("{unskip}ask the architect"),
                );
            }
            Err(e) => Some(format!(
                "{lost} is lost, and it is not known whether anything lands: {}",
                redact(&e.to_string())
            )),
        },
    };
    let next = hub.read_at(&Place::new(hub::EVENTS, read + 1)).await;
    let behind = match next {
        Err(e) => Some(format!("{through}, the next place is unread: {e}")),
        Ok(Some(_)) => Some(format!("{through}, EVT {} waits", read + 1)),
        Ok(None) if tail == 0 => Some(format!("{through}, not known to be the newest")),
        Ok(None) if read < tail => Some(format!("{through} of at least {tail}")),
        Ok(None) => None,
    };
    match (behind, without) {
        (None, None) => Check::ok("evidence", format!("{through}, the newest place")),
        (behind, Some(without)) => {
            let line = behind.unwrap_or_else(|| format!("{through}, the newest place"));
            Check::warn(
                "evidence",
                redact(&format!("{line}. {without}")),
                format!("{unskip}a change from before that needs a new task and pull request"),
            )
        }
        (Some(line), None) => Check::warn(
            "evidence",
            redact(&line),
            "wait for it to catch up. If the place stays, see the health of its message",
        ),
    }
}

/// How long a trouble is shown at most: the name of an ask and a line with its command
/// have room.
const TROUBLE: usize = 2 * LINE;

/// `why`, masked before it is cut, as half a secret has no shape.
fn cut(why: &str, room: usize) -> String {
    let why = redact(why);
    if why.chars().count() <= room {
        return why;
    }
    if room <= 3 {
        return why.chars().take(room).collect();
    }
    let kept: String = why.chars().take(room - 3).collect();
    kept + "..."
}

/// Two troubles of one repository, each with its own room, so that neither hides the other.
fn beside(why: &str, merge: &str) -> String {
    format!("{}; {}", cut(why, TROUBLE), cut(merge, TROUBLE))
}

/// The health check `landing`, with the trouble of each repository. `; ` can stand
/// within one, so ` | ` is between them.
fn deferred(trouble: &BTreeMap<String, String>) -> Check {
    if trouble.is_empty() {
        return Check::ok("landing", "no landing deferred by an error");
    }
    let room = 2 * TROUBLE + 2;
    let each = trouble.iter();
    let each = each.map(|(repo, why)| format!("{repo}: {}", cut(why, room).replace(" | ", "; ")));
    let all = each.collect::<Vec<_>>().join(" | ");
    Check::warn("landing", all, "see hgl-ai land pending")
}

/// The health check `documents`: the own documents that this run could not read.
fn rebuilt(lines: &[String]) -> Check {
    if lines.is_empty() {
        return Check::ok("documents", "no saved document had to be rebuilt");
    }
    Check::warn(
        "documents",
        redact(&lines.join(" | ")),
        "nothing: the lander goes on by itself. A change whose evidence no longer counts needs \
         it again, or merge",
    )
}

#[async_trait]
impl Unit for Front {
    async fn checks(&self, _: &Ctx) -> Vec<Check> {
        let lander = &self.0;
        let (mut line, bad) = lander.settings.shown();
        for (repo, held) in lander.leases.lock().expect("leases").iter() {
            line += &format!(", {repo} holds a lease of {held} s");
        }
        let mut checks = vec![match bad {
            None => Check::ok("settings", line),
            Some(why) => Check::warn("settings", format!("last good in force: {line}"), why),
        }];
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
            if let Err(e) = lander.of_evt(history.refresh(&figures).await) {
                return Handled::Stuck(redact(&e.to_string()));
            }
            if let Some((name, how)) = history.mended() {
                lander.mended.add(name, how);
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
        if msg.env.kind != "req.lander.land" || msg.env.v != 1 {
            return Reply::refused("not a request of the lander");
        }
        self.0.answer_ask(msg).await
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
