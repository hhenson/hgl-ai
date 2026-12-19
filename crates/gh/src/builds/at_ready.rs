//! Start a pull request's gate builds when its Ready arrives (hgl-ai#1741, BUILD-15).
//!
//! The gate's builds begin beside the review, not after it. [`watch`] reads the `ready`
//! notes sent to the controller and the coordinator seat, and for each one at the head the
//! pull request still has, in a repository whose gate names local build verdicts, asks the
//! builders for them as `hgl-ai build gate` does, marked as asked at Ready so a landing's
//! build starts before them (the builder's queue order). No controller turn is involved.
//!
//! - **One Ready, one ask.** `HGL_STATE/coord.atready` records the head asked per pull
//!   request, claimed by compare-and-set before the ask: a redelivered Ready, a second
//!   coordinator, or a restart between the read and the ask start no second build (PC-10,
//!   PC-11). The ask itself shares the gate's dispatch intent, so even a repeated ask
//!   attaches to one build. A claim whose ask is not finished after [`RESUME`] is asked
//!   again by whichever coordinator looks next, whatever the Ready cursor says. A Ready at
//!   a head the pull request no longer has asks for nothing (PC-1).
//! - **A build the pull request has left is cancelled by a look, not by a record.** Each
//!   look reads Ready and ahead dispatches whose run is queued or running and reads
//!   the pull request of each: a build of a head it has left (closed, or at another head) is
//!   cancelled, though a claim may still name that head. The intent is written before the
//!   build is sent, so a build is found whoever sent it and whenever its sender stopped. A
//!   cancellation that failed is tried again by the next look. It never stops a build a
//!   landing asked for. A landing marks the pair its own before it sends.
//! - **A failed build goes to the author** as one note with its summary, whatever the
//!   review says: the verdict is read by its key, so a build another command asked for
//!   counts as well.
//!
//! What a landing requires does not change: the verdict stays keyed by head, `main` and
//! recipe revision, and a pass is reused only where the merged tree is the same.
//! `[github.gate.<repo>] at_ready = false` turns it off for a repository.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_build_client::store;
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{BuildStatus, VerdictValue};
use hgl_ai_proto::{Kind, Note, Seat, parse_stamp, utc_stamp};
use serde::{Deserialize, Serialize};

use super::{
    Attempt, Dispatch, GateBuilds, VerdictSource, VerdictState, save_dispatch, verdict_state,
};
use crate::{Error, Result, Settings, invalid, short};

/// `HGL_STATE` key of the cursor and of what each pull request was asked at.
pub const KEY: &str = "coord.atready";
/// Between looks at the notes and at the builds asked.
const LOOK: Duration = Duration::from_secs(10);
/// A Ready older than this is left to the controller's own `build gate` and the landing.
const FRESH: TimeDelta = TimeDelta::hours(6);
/// A pull request's record is dropped this long after its ask, built or not.
const KEEP: TimeDelta = TimeDelta::hours(48);
/// A claim not asked after this long is asked again by the next look.
const RESUME: TimeDelta = TimeDelta::seconds(60);
const PAGE: usize = 256;

/// What a look needs of the forge and the gate, so the module stays apart from how they are
/// reached and a test scripts them.
#[allow(async_fn_in_trait)]
pub trait Ports {
    /// Reconcile clean receipts before settling any overlapping Ready failures.
    async fn ahead(&self, _bus: &Bus, _sender: &Seat) -> Vec<String> {
        Vec::new()
    }
    /// The pull request as the forge shows it now.
    async fn pull(&self, repo: &str, pr: u64) -> Result<Pull>;
    /// Ask for the gate's builds of `repo#pr` at `head`, as `hgl-ai build gate` does
    /// ([`super::gate`]): the `main` they were asked on and each verdict's state. A head
    /// the pull request no longer has asks for nothing and is an error.
    async fn gate(
        &self,
        bus: &Bus,
        builds: &GateBuilds,
        repo: &str,
        pr: u64,
        head: &str,
    ) -> Result<(String, Vec<(String, VerdictState)>)>;
    /// Work that rides this loop's cadence and needs no cadence of its own: the sweep of a
    /// seat's gate asks (hgl-ai#2471). A failure is logged and the loop goes on.
    async fn idle(&self, _bus: &Bus) -> Result<()> {
        Ok(())
    }
    /// Called with a build's dispatch read and not yet fenced ([`cancel_obsolete`]). It does
    /// nothing; a test scripts the rest of the world here.
    async fn after_read(&self, _id: &str) {}
    /// Test hook for a race or an unavailable hub just before cancellation.
    async fn before_cancel(&self) -> Result<()> {
        Ok(())
    }
}

/// A pull request as a Ready needs it.
pub struct Pull {
    pub open: bool,
    pub head: String,
}

/// What a look needs of the clock, so a test scripts time.
pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

/// The wall clock.
pub struct Wall;

impl Clock for Wall {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    /// The next note sequence to read.
    #[serde(default)]
    cursor: u64,
    /// `<repo>#<pr>` to what it was last asked at.
    #[serde(default)]
    prs: BTreeMap<String, Entry>,
    /// Stop orders of an earlier release, read and dropped: a look finds obsolete builds by
    /// what the hub and the forge show.
    #[serde(default, skip_serializing)]
    #[allow(dead_code)]
    stopping: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    head: String,
    /// The seat that sent the Ready: it gets a failed build.
    author: String,
    /// When it was claimed (a note stamp).
    at: String,
    /// The ask was made; until then a look after [`RESUME`] makes it.
    #[serde(default)]
    asked: bool,
    /// An unasked claim with a main and no verdict names was deferred to
    /// the projection. Keep the strict ledger schema readable by older
    /// coordinators, which resume all unasked claims after RESUME.
    #[serde(default)]
    main: String,
    /// Joined builds write verdicts under their original head and base.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    reused: BTreeMap<String, VerdictSource>,
    /// The verdict names asked for.
    #[serde(default)]
    names: Vec<String>,
    /// Verdict names whose end is settled: passed, or failed and the author told.
    #[serde(default)]
    settled: Vec<String>,
}

fn key(repo: &str, pr: u64) -> String {
    format!("{repo}#{pr}")
}

fn split(key: &str) -> Result<(&str, u64)> {
    key.rsplit_once('#')
        .and_then(|(repo, pr)| Some((repo, pr.parse().ok()?)))
        .ok_or_else(|| invalid("invalid coord.atready key"))
}

async fn load(bus: &Bus) -> Result<(Ledger, u64)> {
    match bus.state_get(KEY).await? {
        Some(e) => Ok((
            serde_json::from_str(&e.value).map_err(|_| invalid("invalid coord.atready record"))?,
            e.revision,
        )),
        None => Ok((Ledger::default(), 0)),
    }
}

async fn save(bus: &Bus, ledger: &Ledger, revision: u64) -> Result<u64> {
    let value = serde_json::to_string(ledger).expect("ledger encodes");
    Ok(bus.state_replace(KEY, &value, revision).await?)
}

fn conflict(e: &Error) -> bool {
    matches!(e, Error::Bus(hgl_ai_bus::BusError::Conflict { .. }))
}

/// A decision based on a pull read applies only to the observed revision.
/// Even an identical claim can be a replacement. Reload without replaying it.
async fn replace_if_current(
    bus: &Bus,
    ledger: &mut Ledger,
    revision: &mut u64,
    next: Ledger,
) -> Result<bool> {
    match save(bus, &next, *revision).await {
        Ok(r) => {
            *ledger = next;
            *revision = r;
            Ok(true)
        }
        Err(e) if conflict(&e) => {
            (*ledger, *revision) = load(bus).await?;
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Apply `change` to the newest record and write it, again on a lost compare-and-set
/// (another coordinator's write): nothing a look keeps is lost to a writer that came
/// between its read and its write.
async fn commit(
    bus: &Bus,
    ledger: &mut Ledger,
    revision: &mut u64,
    change: impl Fn(&mut Ledger),
) -> Result<()> {
    for _ in 0..8 {
        let mut next = ledger.clone();
        change(&mut next);
        if replace_if_current(bus, ledger, revision, next).await? {
            return Ok(());
        }
    }
    Err(Error::Bus(hgl_ai_bus::BusError::Conflict {
        key: KEY.into(),
        expected: *revision,
    }))
}

/// Errors that interrupt the whole look.
fn transient(e: &Error) -> bool {
    matches!(
        e,
        Error::Bus(_)
            | Error::Locked(_)
            | Error::RateLimited(_)
            | Error::Held { .. }
            | Error::LeaseLost(_)
            | Error::Auth(_)
    )
}

/// A gate read may get no answer, including when checking another PR's
/// retirement. Keep the claim for `resume` while the cursor and sweep continue.
fn retry_claim(e: &Error) -> bool {
    match e {
        // The HTTP transport reports a failed exchange as "forge request".
        // A malformed resource also lacks a status, but is not a transport error.
        Error::Response { what, msg } => match crate::exec::http_status(msg) {
            Some(status) => matches!(status, 408 | 500..=599),
            None => what == "forge request",
        },
        // The CLI can fail before headers arrive or while reading a 2xx
        // body. Neither failure gives the gate a complete answer.
        Error::Command { http_status, .. } => {
            matches!(http_status, None | Some(200..=299 | 408 | 500..=599))
        }
        _ => transient(e),
    }
}

/// Serve it beside the coordinator's rounds, until the process ends. `sender` is the seat
/// the build requests come from, as the coordinator's train sends its own.
pub async fn watch(ports: &impl Ports, bus: &Bus, s: &Settings, sender: &Seat) {
    loop {
        if let Err(e) = look(ports, bus, s, sender, &Wall).await {
            tracing::warn!("gate builds at Ready: {e}");
        }
        if let Err(e) = ports.idle(bus).await {
            tracing::warn!("gate builds at Ready, idle work: {e}");
        }
        tokio::time::sleep(LOOK).await;
    }
}

/// One look: the Ready notes since the cursor, the claims left unfinished, the
/// obsolete builds, then the builds asked. Two coordinators may look at once: a Ready is claimed by
/// compare-and-set before it is asked.
pub async fn look(
    ports: &impl Ports,
    bus: &Bus,
    s: &Settings,
    sender: &Seat,
    clock: &dyn Clock,
) -> Result<()> {
    let deferred = Box::pin(ports.ahead(bus, sender)).await;
    if s.repos.iter().all(|r| !wants(s, r) && !s.gate_ahead(r)) {
        return Ok(());
    }
    // A lost compare-and-set is another coordinator's write: it has the look, and the
    // next one starts from what it wrote.
    match Box::pin(serve(ports, bus, s, sender, clock, &deferred)).await {
        Err(e) if conflict(&e) => Ok(()),
        done => done,
    }
}

fn wants(s: &Settings, repo: &str) -> bool {
    s.gate_at_ready(repo) && !s.gate_rules(repo).verdicts.is_empty()
}

/// Whether `at_ready` can still schedule the exact landing-tree build for `(repo#pr, head)`:
/// true only for a resumable claim on `(repo#pr, head)` or an unread eligible Ready when no claim
/// already settled or asked for `head`.
pub(crate) async fn can_schedule(
    bus: &Bus,
    s: &Settings,
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<bool> {
    if !wants(s, repo) {
        return Ok(false);
    }
    let now = Utc::now();
    let (ledger, _) = load(bus).await?;
    if let Some(entry) = ledger.prs.get(&key(repo, pr)).filter(|e| e.head == head) {
        return Ok(!entry.asked && parse_stamp(&entry.at).is_some_and(|t| now - t <= KEEP));
    }
    let inbox = s.review_inboxes();
    let mut from = ledger.cursor.max(1);
    loop {
        let (notes, last) = bus.read_page(&inbox, from, PAGE).await?;
        if notes.iter().any(|item| {
            item.note.kind == Kind::Ready
                && Ready::of(&item.note, now)
                    .is_some_and(|r| r.repo == repo && r.pr == pr && r.head == head)
        }) {
            return Ok(true);
        }
        let Some(last) = last else { break };
        from = last + 1;
    }
    Ok(false)
}

/// What one look is made with.
struct Look<'a, P> {
    ports: &'a P,
    bus: &'a Bus,
    sender: &'a Seat,
    clock: &'a dyn Clock,
}

async fn serve(
    ports: &impl Ports,
    bus: &Bus,
    s: &Settings,
    sender: &Seat,
    clock: &dyn Clock,
    deferred: &[String],
) -> Result<()> {
    let at = Look {
        ports,
        bus,
        sender,
        clock,
    };
    let inbox = s.review_inboxes();
    let (mut ledger, mut revision) = load(bus).await?;
    loop {
        let from = ledger.cursor.max(1);
        let (notes, last) = bus.read_page(&inbox, from, PAGE).await?;
        for item in notes {
            let n = &item.note;
            if n.kind == Kind::Ready
                && let Some(ready) = Ready::of(n, clock.now()).filter(|r| wants(s, &r.repo))
            {
                match handle(&at, &mut ledger, &mut revision, &ready).await {
                    Ok(()) => {}
                    Err(e) if transient(&e) => return Err(e),
                    Err(e) => {
                        tracing::info!(repo = %ready.repo, pr = ready.pr, "no gate build at Ready: {e}");
                    }
                }
            }
            let next = item.seq + 1;
            ledger.cursor = ledger.cursor.max(next);
        }
        let Some(last) = last else { break };
        let cursor = ledger.cursor.max(last + 1);
        commit(bus, &mut ledger, &mut revision, |l| {
            l.cursor = l.cursor.max(cursor);
        })
        .await?;
    }
    // Claims whose ask was not finished, whatever the cursor says: the coordinator that
    // made one may have stopped, and the Ready that made it is already behind the cursor.
    resume(&at, s, &mut ledger, &mut revision).await?;
    Box::pin(cancel_obsolete(&at)).await?;
    check(bus, s, clock, deferred, &mut ledger, &mut revision).await
}

/// A Ready note at a head, fresh enough to act on.
struct Ready {
    repo: String,
    pr: u64,
    head: String,
    author: Seat,
}

impl Ready {
    fn of(n: &Note, now: DateTime<Utc>) -> Option<Self> {
        let head = n
            .head
            .clone()
            .filter(|h| hgl_ai_proto::check_head(h).is_ok())?;
        let at = parse_stamp(&n.created_at)?;
        if n.issue == 0 || now - at > FRESH || n.sender.is_reserved() {
            return None;
        }
        Some(Self {
            repo: n.repo.clone()?,
            pr: n.issue,
            head,
            author: n.sender.clone(),
        })
    }
}

async fn handle<P: Ports>(
    at: &Look<'_, P>,
    ledger: &mut Ledger,
    revision: &mut u64,
    ready: &Ready,
) -> Result<()> {
    let name = key(&ready.repo, ready.pr);
    // A Ready already claimed at this head (redelivered, forwarded by the coordinator, or
    // claimed by another coordinator): nothing more here. A claim not finished is asked
    // again by `resume`, not by the Ready.
    if ledger.prs.get(&name).is_some_and(|e| e.head == ready.head) {
        return Ok(());
    }
    // PC-1: a Ready at a head that is not the pull request's head asks for nothing.
    let pr = at.ports.pull(&ready.repo, ready.pr).await?;
    if !pr.open || pr.head != ready.head {
        return Ok(());
    }
    // The claim comes before the ask. A second coordinator loses this write and finds the
    // claim. The older head's builds are found by the next look, not by this write.
    let now = utc_stamp(at.clock.now());
    let claim = Entry {
        head: ready.head.clone(),
        author: ready.author.to_string(),
        at: now.clone(),
        asked: false,
        main: String::new(),
        reused: BTreeMap::new(),
        names: Vec::new(),
        settled: Vec::new(),
    };
    let mut next = ledger.clone();
    next.prs.insert(name.clone(), claim);
    if !replace_if_current(at.bus, ledger, revision, next).await? {
        return Ok(());
    }
    ask(at, ledger, revision, &name).await
}

async fn retire_claim(
    bus: &Bus,
    ledger: &mut Ledger,
    revision: &mut u64,
    name: &str,
) -> Result<()> {
    let mut next = ledger.clone();
    next.prs.remove(name);
    replace_if_current(bus, ledger, revision, next).await?;
    Ok(())
}

/// Ask for the builds of the claim `name` and record that it was asked.
async fn ask<P: Ports>(
    at: &Look<'_, P>,
    ledger: &mut Ledger,
    revision: &mut u64,
    name: &str,
) -> Result<()> {
    let Some(claim) = ledger.prs.get(name).filter(|e| !e.asked).cloned() else {
        return Ok(());
    };
    let (repo, pr) = split(name)?;
    let builds = GateBuilds::at_ready(at.sender.clone(), format!("{}, at Ready", at.sender));
    let (main, states) = match at.ports.gate(at.bus, &builds, repo, pr, &claim.head).await {
        Ok(asked) => asked,
        Err(e) => {
            // A claim that can ask no more is let go, so a later Ready may try again.
            if !retry_claim(&e) {
                retire_claim(at.bus, ledger, revision, name).await?;
            }
            return Err(e);
        }
    };
    let deferred = builds.deferred.into_inner();
    let names: Vec<String> = states.into_iter().map(|(n, _)| n).collect();
    let reused = builds
        .reused
        .into_inner()
        .unwrap_or_else(|e| e.into_inner());
    commit(at.bus, ledger, revision, |l| {
        if let Some(e) = l.prs.get_mut(name).filter(|e| e.head == claim.head) {
            if e.asked {
                return;
            }
            e.asked = !deferred;
            e.main.clone_from(&main);
            e.reused.clone_from(&reused);
            e.names.clone_from(&names);
        }
    })
    .await
}

/// Ask again for each claim not asked [`RESUME`] after it was made: its coordinator
/// stopped, or is still in the ask, which then attaches to the same dispatch.
async fn resume<P: Ports>(
    at: &Look<'_, P>,
    s: &Settings,
    ledger: &mut Ledger,
    revision: &mut u64,
) -> Result<()> {
    let now = at.clock.now();
    for name in ledger.prs.keys().cloned().collect::<Vec<_>>() {
        let Some(claim) = ledger.prs.get(&name) else {
            continue;
        };
        let (repo, pr) = split(&name)?;
        let deferred = !claim.asked && !claim.main.is_empty() && claim.names.is_empty();
        let due = parse_stamp(&claim.at)
            .is_some_and(|t| (deferred || now - t >= RESUME) && now - t <= KEEP);
        if claim.asked || !due || !wants(s, repo) {
            continue;
        }
        // This read only saves an unnecessary ask. The gate takes the
        // queue lease and checks the projection again before admission.
        if deferred
            && s.gate_ahead(repo)
            && super::ahead::defer_ready(at.bus, repo, pr, &claim.head, s.train_allowed(repo))
                .await?
        {
            continue;
        }
        // PC-1 again: the pull request may have moved on while the claim waited.
        // A failed recheck belongs to this claim just like a failed ask.
        let result = match at.ports.pull(repo, pr).await {
            Ok(head) if !head.open => {
                retire_claim(at.bus, ledger, revision, &name).await?;
                continue;
            }
            Ok(head) if head.head == claim.head => ask(at, ledger, revision, &name).await,
            Ok(_) => continue,
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => {}
            Err(e) if transient(&e) => return Err(e),
            Err(e) => tracing::info!(repo, pr, "no gate build at Ready: {e}"),
        }
    }
    Ok(())
}

pub(super) fn coordinator_run(
    d: &Dispatch,
    attempt: &Attempt,
    run: &hgl_ai_proto::build::Summary,
) -> bool {
    // Ready can publish an interrupted coordinator ahead intent. An
    // explicit --ahead has an ordinary requester without either tag.
    matches!(run.status, BuildStatus::Queued | BuildStatus::Running)
        && !store::cancelling(run)
        && (!attempt.ahead
            || run
                .requester
                .as_deref()
                .is_some_and(|r| r.ends_with(", ahead") || r.ends_with(", at Ready")))
        && run.builder_job
        && !run.worktree
        && run.id == attempt.id
        && d.repo.as_ref() == Some(&run.repo)
        && run.issue == Some(attempt.pr)
        && run.head.as_ref() == Some(&d.asked.head)
        && run.base.as_ref() == Some(&d.asked.main)
}

/// Invalidate any delayed stop before permitting adoption of a restored
/// pair. Copy the exact bytes so replay can recognize every fence on the
/// same provisional claim and keep its delivery binding and queue age.
pub(super) async fn release_retirement(
    bus: &Bus,
    pair: &str,
    d: &mut Dispatch,
    revision: u64,
    lock: Option<&super::LandLock>,
) -> Result<u64> {
    let Some(attempt) = d.owned() else {
        return Ok(revision);
    };
    let key = hgl_ai_proto::build::run_key(&attempt.id);
    let Some(raw) = bus.build_get(&key).await? else {
        return Ok(revision);
    };
    let run = serde_json::from_slice::<hgl_ai_proto::build::Summary>(&raw.value)
        .map_err(|_| invalid("unreadable retiring gate run"))?;
    if !coordinator_run(d, &attempt, &run) {
        return Ok(revision);
    }
    bus.build_update_revision(&key, &raw.value, raw.revision)
        .await?;
    d.retiring = false;
    save_dispatch(bus, pair, d, revision, lock).await
}

/// Discover unsettled attempts even after a retry has replaced a dispatch.
/// Only the current attempt can still be adopted. Its retirement CAS and
/// landing adoption compete on the same revision, after a fresh forge read.
/// A crash after retirement leaves the attempt visible for the next look.
async fn cancel_obsolete<P: Ports>(at: &Look<'_, P>) -> Result<()> {
    type Outstanding = (
        String,
        String,
        Attempt,
        u64,
        Option<hgl_ai_proto::build::Summary>,
    );
    let mut owed: BTreeMap<String, Vec<Outstanding>> = BTreeMap::new();
    for dispatch_key in at.bus.state_keys("gate.build.").await? {
        let Some(e) = at.bus.state_get(&dispatch_key).await? else {
            continue;
        };
        let Ok(d) = serde_json::from_str::<Dispatch>(&e.value) else {
            continue;
        };
        let Some(repo) = d.repo.as_deref() else {
            continue;
        };
        for attempt in d.previous.iter().cloned().chain(d.owned()) {
            if let Ok(Some((run, revision))) = store::run_revision(at.bus, &attempt.id).await
                && coordinator_run(&d, &attempt, &run)
            {
                owed.entry(key(repo, attempt.pr)).or_default().push((
                    dispatch_key.clone(),
                    d.asked.head.clone(),
                    attempt,
                    revision,
                    (run.status == BuildStatus::Queued).then_some(run),
                ));
            }
        }
    }
    for (name, builds) in owed {
        let (repo, pr) = split(&name)?;
        let pull = match at.ports.pull(repo, pr).await {
            Ok(p) => p,
            Err(e) => {
                tracing::info!(repo, pr, "gate builds at Ready not looked at: {e}");
                continue;
            }
        };
        for (dispatch_key, head, attempt, revision, queued) in builds {
            let id = &attempt.id;
            let moved =
                pull.open && hgl_ai_proto::check_head(&pull.head).is_ok() && pull.head != head;
            let matching = pull.open && pull.head == head;
            if !matching && !moved && (pull.open || attempt.ahead || queued.is_none()) {
                continue;
            }
            // A replacement may have archived this attempt or a landing
            // may have taken ownership since discovery. Even a matching
            // head must check for retirement begun during the PR read.
            let Some(e) = at.bus.state_get(&dispatch_key).await? else {
                continue;
            };
            let Ok(mut d) = serde_json::from_str::<Dispatch>(&e.value) else {
                continue;
            };
            let active = d.owned().as_ref() == Some(&attempt);
            if (matching && (!active || !d.retiring))
                || (!active && !d.previous.contains(&attempt))
                || d.asked.head != head
                || d.repo.as_deref() != Some(repo)
            {
                continue;
            }
            at.ports.after_read(id).await;
            let result = async {
                at.ports.before_cancel().await?;
                let current = at.ports.pull(repo, pr).await?;
                if current.open != pull.open || current.head != pull.head {
                    return Ok(());
                }
                if matching {
                    release_retirement(at.bus, &dispatch_key, &mut d, e.revision, None).await?;
                    return Ok(());
                }
                // A sent Ready can be adopted only after a builder claim.
                // Fence unsent adoption, then compete with the claim on
                // exactly the queued revision. Never carry a stop across a
                // successful claim into a recovered or landing-owned run.
                if !attempt.ahead
                    && let Some(run) = queued
                {
                    if active && !d.sent {
                        let fenced = Dispatch {
                            sent: true,
                            recover_send: true,
                            ..d.clone()
                        };
                        save_dispatch(at.bus, &dispatch_key, &fenced, e.revision, None).await?;
                    }
                    return store::cancel_queued_revision(at.bus, run, revision)
                        .await
                        .map(drop)
                        .map_err(super::store_err);
                }
                // Reacquire even an interrupted retirement. A concurrent
                // restoration must defeat either this CAS or the run CAS.
                if active {
                    d.retiring = true;
                    let fence = save_dispatch(at.bus, &dispatch_key, &d, e.revision, None).await?;
                    // A restored look that finished before this write saw
                    // no marker to release. Check again with it visible.
                    let confirmed = at.ports.pull(repo, pr).await?;
                    if confirmed.open && confirmed.head == head {
                        release_retirement(at.bus, &dispatch_key, &mut d, fence, None).await?;
                        return Ok(());
                    }
                    if !confirmed.open || confirmed.head != pull.head {
                        return Ok(());
                    }
                }
                let reason = format!("superseded by a Ready at {}", &pull.head[..12]);
                store::cancel_checked(at.bus, id, Some(revision), Some(&reason), |run, _| {
                    std::future::ready(Ok(coordinator_run(&d, &attempt, run)))
                })
                .await
                .map(drop)
                .map_err(super::store_err)
            }
            .await;
            if let Err(e) = result {
                tracing::info!(repo, pr, id, "obsolete gate build not cancelled: {e}");
            }
        }
    }
    Ok(())
}

/// Read each build asked, and tell its author of one that failed, once.
async fn check(
    bus: &Bus,
    s: &Settings,
    clock: &dyn Clock,
    deferred: &[String],
    ledger: &mut Ledger,
    revision: &mut u64,
) -> Result<()> {
    let now = clock.now();
    let mut changes: Vec<(String, String, Option<Entry>)> = Vec::new();
    for (name, entry) in ledger.prs.clone() {
        let (repo, pr) = split(&name)?;
        // A competing coordinator may still be installing the first snapshot.
        if deferred.iter().any(|r| r == repo) {
            continue;
        }
        let aged = parse_stamp(&entry.at).is_none_or(|at| now - at > KEEP);
        // A claim whose ask never finished goes with its window, as one whose builds never end.
        if !entry.asked {
            if aged {
                changes.push((name, entry.head.clone(), None));
            }
            continue;
        }
        let mut next = entry.clone();
        for verdict in &entry.names {
            if entry.settled.contains(verdict) {
                continue;
            }
            let (head, base) = entry
                .reused
                .get(verdict)
                .map_or((&entry.head, &entry.main), |source| {
                    (&source.head, &source.base)
                });
            let state = verdict_state(Some(bus), None, repo, pr, verdict, head, base).await?;
            match state {
                VerdictState::Pass(_) => next.settled.push(verdict.clone()),
                VerdictState::Fail(raw) => {
                    // Once on a clean queue only a failure of its projected tree counts.
                    if !s.gate_ahead(repo)
                        || !super::ahead::managed(bus, repo, pr, &entry.head).await?
                    {
                        tell(
                            bus,
                            s,
                            repo,
                            pr,
                            verdict,
                            &Failure {
                                author: &Seat::new(&entry.author)?,
                                head,
                                main: base,
                                base_parts: None,
                            },
                            &raw,
                        )
                        .await?;
                    }
                    next.settled.push(verdict.clone());
                }
                VerdictState::Building(_) | VerdictState::NotRun(_) | VerdictState::Missing(_) => {}
            }
        }
        if next.settled.len() == next.names.len() || aged {
            changes.push((name, entry.head.clone(), None));
        } else if next != entry {
            changes.push((name, entry.head.clone(), Some(next)));
        }
    }
    if changes.is_empty() {
        return Ok(());
    }
    commit(bus, ledger, revision, |l| {
        // Only the entry judged: one a newer Ready replaced meanwhile is left as it is.
        for (name, head, to) in &changes {
            if l.prs.get(name).is_none_or(|now| now.head != *head) {
                continue;
            }
            match to {
                None => {
                    l.prs.remove(name);
                }
                Some(next) => {
                    l.prs.insert(name.clone(), next.clone());
                }
            }
        }
    })
    .await
}

pub(super) struct Failure<'a> {
    pub author: &'a Seat,
    pub head: &'a str,
    pub main: &'a str,
    pub base_parts: Option<(&'a str, &'a [super::ahead::Part])>,
}

/// The note to the author of a failed build: the verdict and what failed, sent under an id
/// fixed by the build, so a restart or a second coordinator sends it once.
pub(super) async fn tell(
    bus: &Bus,
    s: &Settings,
    repo: &str,
    pr: u64,
    verdict: &str,
    entry: &Failure<'_>,
    raw: &str,
) -> Result<()> {
    let author = entry.author.clone();
    let value = VerdictValue::parse(raw);
    let recipe = value.as_ref().and_then(|v| v.recipe).unwrap_or_default();
    let build = value.and_then(|v| v.id).unwrap_or_default();
    let id = format!(
        "atready-fail/{repo}/{pr}/{verdict}/{}/{}/{recipe}/{build}",
        short(entry.head),
        short(entry.main)
    );
    if bus.retained_note(Some(&author), 1, &id).await?.is_some() {
        return Ok(());
    }
    let on = match entry.base_parts {
        Some((main, parts)) if !parts.is_empty() => {
            let list = parts
                .iter()
                .map(|p| format!("#{} {}", p.pr, short(&p.head)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("main {} + {list}", short(main))
        }
        _ => short(entry.main).to_owned(),
    };
    let mut body = format!(
        "[coord] Gate build failed: {repo}#{pr} at {} ({verdict}, on {on}).\n{raw}\n",
        short(entry.head),
    );
    if let Some(run) = failed_run(bus, raw).await? {
        body.push_str(&summary_text(&run));
    }
    let mut note = Note::new(s.coord_seat.clone(), author, Kind::Note, body);
    note.repo = Some(repo.to_string());
    note.issue = pr;
    note.head = Some(entry.head.to_owned());
    bus.send_with_id(&note, &id).await?;
    Ok(())
}

async fn failed_run(bus: &Bus, raw: &str) -> Result<Option<hgl_ai_proto::build::Summary>> {
    let Some(id) = VerdictValue::parse(raw).and_then(|v| v.id) else {
        return Ok(None);
    };
    store::run_get(bus, &id)
        .await
        .map_err(|e| invalid(e.to_string()))
}

/// What failed in a build, in a few lines: its id, each failed step, and the first errors.
fn summary_text(run: &hgl_ai_proto::build::Summary) -> String {
    use hgl_ai_proto::build::StepStatus;
    let failed: Vec<_> = run
        .steps
        .iter()
        .filter(|st| st.status == StepStatus::Fail)
        .map(|st| st.name.as_str())
        .collect();
    let mut text = format!(
        "Build {} on {}: {} steps, failed: {}.\n",
        run.id,
        run.host,
        run.steps.len(),
        if failed.is_empty() {
            "none named".into()
        } else {
            failed.join(", ")
        }
    );
    for d in run.errors.iter().take(5) {
        let at = match (&d.file, d.line) {
            (Some(f), Some(l)) => format!(" {f}:{l}"),
            (Some(f), None) => format!(" {f}"),
            _ => String::new(),
        };
        text.push_str(&format!(
            "- {}{at}: {}\n",
            d.step,
            hgl_ai_proto::redact::single_line(&d.message, 300)
        ));
    }
    if run.status != BuildStatus::Fail {
        text.push_str(&format!("(run status {})\n", run.status));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready(head: &str, at: &str) -> Note {
        let mut n = Note::new(
            Seat::new("w1").unwrap(),
            Seat::new("controller").unwrap(),
            Kind::Ready,
            "[codex] Ready",
        );
        n.repo = Some("demo".into());
        n.issue = 7;
        n.head = Some(head.into());
        n.created_at = at.into();
        n
    }

    #[test]
    fn ready_claims_retry_server_errors_but_release_permanent_responses() {
        let response = |msg: &str| Error::Response {
            what: "pull request".into(),
            msg: msg.into(),
        };
        assert!(retry_claim(&response("HTTP 502")));
        assert!(retry_claim(&response("HTTP 503")));
        assert!(retry_claim(&response("HTTP 408")));
        assert!(retry_claim(&Error::RateLimited("HTTP 429".into())));
        assert!(!retry_claim(&response("HTTP 404 not found")));
        assert!(!retry_claim(&response("HTTP 422")));
        assert!(!retry_claim(&response("invalid pull request")));
    }

    #[test]
    fn github_ready_claims_retry_without_a_definitive_response() {
        let command = |http_status| Error::Command {
            args: "api pulls/7".into(),
            msg: "gh: upstream (HTTP 502) / not found (HTTP 404)".into(),
            http_status,
        };
        assert!(retry_claim(&command(Some(200))));
        assert!(retry_claim(&command(Some(502))));
        assert!(!retry_claim(&command(Some(404))));
        assert!(retry_claim(&command(Some(408))));
        assert!(retry_claim(&command(None)));
    }

    #[test]
    fn a_ready_is_acted_on_only_with_a_head_a_pull_request_and_a_fresh_stamp() {
        let now: DateTime<Utc> = "2026-12-11T12:00:00Z".parse().unwrap();
        let head = "1".repeat(40);
        let fresh = ready(&head, "20261211T110000Z");
        let r = Ready::of(&fresh, now).unwrap();
        assert_eq!(
            (r.repo.as_str(), r.pr, r.author.as_str()),
            ("demo", 7, "w1")
        );
        assert!(Ready::of(&ready(&head, "20261211T050000Z"), now).is_none());
        assert!(Ready::of(&ready("short", "20261211T110000Z"), now).is_none());
        let mut no_pr = fresh.clone();
        no_pr.issue = 0;
        assert!(Ready::of(&no_pr, now).is_none());
        let mut no_head = fresh;
        no_head.head = None;
        assert!(Ready::of(&no_head, now).is_none());
    }

    #[test]
    fn the_ledger_reads_what_it_wrote_and_refuses_what_it_does_not_know() {
        let mut ledger = Ledger {
            cursor: 9,
            ..Ledger::default()
        };
        ledger.prs.insert(
            key("demo", 7),
            Entry {
                head: "1".repeat(40),
                author: "w1".into(),
                at: "20261211T110000Z".into(),
                asked: true,
                main: "2".repeat(40),
                reused: BTreeMap::from([(
                    "linux".into(),
                    VerdictSource {
                        head: "3".repeat(40),
                        base: "4".repeat(40),
                    },
                )]),
                names: vec!["linux".into()],
                settled: Vec::new(),
            },
        );
        let text = serde_json::to_string(&ledger).unwrap();
        assert_eq!(serde_json::from_str::<Ledger>(&text).unwrap(), ledger);
        assert!(serde_json::from_str::<Ledger>(r#"{"cursor":1,"other":2}"#).is_err());
        // An earlier release's stop list is read and not written again.
        let old = r#"{"cursor":1,"stopping":[{"key":"demo#7","head":"1","at":"x","open":true}]}"#;
        let read = serde_json::from_str::<Ledger>(old).unwrap();
        assert_eq!(read.cursor, 1);
        assert!(!serde_json::to_string(&read).unwrap().contains("stopping"));
    }
}
