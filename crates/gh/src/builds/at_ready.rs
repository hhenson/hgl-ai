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
//!   attaches to one build. A Ready at a head the pull request no longer has asks for
//!   nothing (PC-1).
//! - **A newer Ready stops the older head's builds** this rule asked for while they are
//!   still queued. It never stops a build a landing asked for, and none that has started:
//!   a builder cannot yet be told to stop a running build (a limit, hgl-ai#1741).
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
use hgl_ai_build::store;
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{BuildStatus, VerdictValue};
use hgl_ai_proto::{Kind, Note, Seat, parse_stamp, utc_stamp};
use serde::{Deserialize, Serialize};

use super::{GateBuilds, VerdictState, verdict_state};
use crate::{Error, Result, Settings, invalid, short};

/// `HGL_STATE` key of the cursor and of what each pull request was asked at.
pub const KEY: &str = "coord.atready";
/// Between looks at the notes and at the builds asked.
const LOOK: Duration = Duration::from_secs(10);
/// A Ready older than this is left to the controller's own `build gate` and the landing.
const FRESH: TimeDelta = TimeDelta::hours(6);
/// A pull request's record is dropped this long after its ask, built or not.
const KEEP: TimeDelta = TimeDelta::hours(48);
const PAGE: usize = 256;

/// What a look needs of the forge and the gate, so the module stays apart from how they are
/// reached and a test scripts them.
#[allow(async_fn_in_trait)]
pub trait Ports {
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    head: String,
    /// The seat that sent the Ready: it gets a failed build.
    author: String,
    /// When it was claimed (a note stamp).
    at: String,
    /// The ask was made; until then a restart makes it.
    #[serde(default)]
    asked: bool,
    /// `main` the verdicts were asked on.
    #[serde(default)]
    main: String,
    /// The verdict names asked for.
    #[serde(default)]
    names: Vec<String>,
    /// The builds this rule sent, which a newer Ready may stop while queued.
    #[serde(default)]
    ids: Vec<String>,
    /// Verdict names whose end is settled: passed, or failed and the author told.
    #[serde(default)]
    settled: Vec<String>,
}

fn key(repo: &str, pr: u64) -> String {
    format!("{repo}#{pr}")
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

/// A look that must be tried again; any other error ends only the one Ready it came from.
fn transient(e: &Error) -> bool {
    matches!(
        e,
        Error::Bus(_)
            | Error::RateLimited(_)
            | Error::Held { .. }
            | Error::LeaseLost(_)
            | Error::Auth(_)
    )
}

/// Serve it beside the coordinator's rounds, until the process ends. `sender` is the seat
/// the build requests come from, as the coordinator's train sends its own.
pub async fn watch(ports: &impl Ports, bus: &Bus, s: &Settings, sender: &Seat) {
    loop {
        if let Err(e) = look(ports, bus, s, sender, &Wall).await {
            tracing::warn!("gate builds at Ready: {e}");
        }
        tokio::time::sleep(LOOK).await;
    }
}

/// One look: the Ready notes since the cursor, then the builds asked. Two coordinators may
/// look at once: a Ready is claimed by compare-and-set before it is asked.
pub async fn look(
    ports: &impl Ports,
    bus: &Bus,
    s: &Settings,
    sender: &Seat,
    clock: &dyn Clock,
) -> Result<()> {
    if s.repos.iter().all(|r| !wants(s, r)) {
        return Ok(());
    }
    match Box::pin(serve(ports, bus, s, sender, clock)).await {
        // Another coordinator wrote the record first: it has the look, and the next one
        // starts from what it wrote.
        Err(Error::Bus(hgl_ai_bus::BusError::Conflict { .. })) => Ok(()),
        done => done,
    }
}

fn wants(s: &Settings, repo: &str) -> bool {
    s.gate_at_ready(repo) && !s.gate_rules(repo).verdicts.is_empty()
}

async fn serve(
    ports: &impl Ports,
    bus: &Bus,
    s: &Settings,
    sender: &Seat,
    clock: &dyn Clock,
) -> Result<()> {
    let inbox = [s.coord_seat.clone(), s.controller.clone()];
    let (mut ledger, mut revision) = load(bus).await?;
    loop {
        let from = ledger.cursor.max(1);
        let (notes, last) = bus.read_page(&inbox, from, PAGE).await?;
        for item in notes {
            let n = &item.note;
            if n.kind == Kind::Ready {
                let ready = Ready::of(n, clock.now());
                if let Some(ready) = ready.filter(|r| wants(s, &r.repo)) {
                    let at = Look {
                        ports,
                        bus,
                        sender,
                        clock,
                    };
                    match handle(&at, &mut ledger, &mut revision, &ready).await {
                        Ok(()) => {}
                        Err(e) if transient(&e) => return Err(e),
                        Err(e) => {
                            tracing::info!(repo = %ready.repo, pr = ready.pr, "no gate build at Ready: {e}");
                        }
                    }
                }
            }
            ledger.cursor = item.seq + 1;
        }
        let Some(last) = last else { break };
        ledger.cursor = ledger.cursor.max(last + 1);
        revision = save(bus, &ledger, revision).await?;
    }
    check(bus, s, clock, &mut ledger, &mut revision).await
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

/// What one Ready is handled with.
struct Look<'a, P> {
    ports: &'a P,
    bus: &'a Bus,
    sender: &'a Seat,
    clock: &'a dyn Clock,
}

async fn handle<P: Ports>(
    at: &Look<'_, P>,
    ledger: &mut Ledger,
    revision: &mut u64,
    ready: &Ready,
) -> Result<()> {
    let (bus, name) = (at.bus, key(&ready.repo, ready.pr));
    let held = ledger.prs.get(&name).cloned();
    // A Ready already asked at this head (redelivered, or forwarded by the coordinator):
    // nothing more. One claimed and not asked (a restart): the ask is made again, and
    // shares the dispatch intent of the first.
    if held
        .as_ref()
        .is_some_and(|e| e.head == ready.head && e.asked)
    {
        return Ok(());
    }
    // PC-1: a Ready at a head that is not the pull request's head asks for nothing.
    let pr = at.ports.pull(&ready.repo, ready.pr).await?;
    if !pr.open || pr.head != ready.head {
        return Ok(());
    }
    if let Some(old) = held.as_ref().filter(|e| e.head != ready.head) {
        stop(bus, &ready.repo, ready.pr, old).await;
    }
    let claimed = match held {
        Some(e) if e.head == ready.head => e,
        _ => Entry {
            head: ready.head.clone(),
            author: ready.author.to_string(),
            at: utc_stamp(at.clock.now()),
            asked: false,
            main: String::new(),
            names: Vec::new(),
            ids: Vec::new(),
            settled: Vec::new(),
        },
    };
    // The claim comes before the ask: a second coordinator loses this write.
    let mut next = ledger.clone();
    next.prs.insert(name.clone(), claimed.clone());
    *revision = match save(bus, &next, *revision).await {
        Ok(r) => r,
        Err(Error::Bus(hgl_ai_bus::BusError::Conflict { .. })) => {
            let (fresh, r) = load(bus).await?;
            *ledger = Ledger {
                cursor: ledger.cursor.max(fresh.cursor),
                ..fresh
            };
            *revision = r;
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    *ledger = next;
    let builds = GateBuilds::at_ready(at.sender.clone(), format!("{}, at Ready", at.sender));
    let (main, states) = match at
        .ports
        .gate(bus, &builds, &ready.repo, ready.pr, &ready.head)
        .await
    {
        Ok(asked) => asked,
        Err(e) => {
            // A claim that can ask no more is let go, so a later Ready may try again.
            if !transient(&e) {
                ledger.prs.remove(&name);
                *revision = save(bus, ledger, *revision).await?;
            }
            return Err(e);
        }
    };
    let done = Entry {
        asked: true,
        main,
        names: states.iter().map(|(n, _)| n.clone()).collect(),
        ids: builds.made(),
        ..claimed
    };
    ledger.prs.insert(name, done);
    *revision = save(bus, ledger, *revision).await?;
    Ok(())
}

/// Stop the builds `old` sent that no builder has started. Never one a landing asked for:
/// only the ids this rule sent are named, and a landing that needs one takes it over as its
/// own.
async fn stop(bus: &Bus, repo: &str, pr: u64, old: &Entry) {
    for id in &old.ids {
        match store::cancel_queued(bus, id).await {
            Ok(_) => tracing::info!(
                repo,
                pr,
                id,
                "stopped a build asked at Ready for {}",
                short(&old.head)
            ),
            // Started, ended or unknown: not stopped here.
            Err(e) => tracing::debug!(repo, pr, id, "not stopped: {e}"),
        }
    }
}

/// Read each build asked, and tell its author of one that failed, once.
async fn check(
    bus: &Bus,
    s: &Settings,
    clock: &dyn Clock,
    ledger: &mut Ledger,
    revision: &mut u64,
) -> Result<()> {
    let now = clock.now();
    let mut changed = false;
    for (name, entry) in ledger.prs.clone() {
        let (repo, pr) = name.rsplit_once('#').expect("a key of repo#pr");
        let pr: u64 = pr
            .parse()
            .map_err(|_| invalid("invalid coord.atready key"))?;
        let aged = parse_stamp(&entry.at).is_none_or(|at| now - at > KEEP);
        // A claim whose ask never finished goes with its window, as one whose builds never end.
        if !entry.asked {
            if aged {
                ledger.prs.remove(&name);
                changed = true;
            }
            continue;
        }
        let mut next = entry.clone();
        for verdict in &entry.names {
            if entry.settled.contains(verdict) {
                continue;
            }
            let state =
                verdict_state(Some(bus), None, repo, pr, verdict, &entry.head, &entry.main).await?;
            match state {
                VerdictState::Pass(_) => next.settled.push(verdict.clone()),
                VerdictState::Fail(raw) => {
                    tell(bus, s, repo, pr, verdict, &entry, &raw).await?;
                    next.settled.push(verdict.clone());
                }
                VerdictState::Building(_) | VerdictState::NotRun(_) | VerdictState::Missing(_) => {}
            }
        }
        let over = next.settled.len() == next.names.len()
            || parse_stamp(&next.at).is_none_or(|at| now - at > KEEP);
        if over {
            ledger.prs.remove(&name);
            changed = true;
        } else if next != entry {
            ledger.prs.insert(name, next);
            changed = true;
        }
    }
    if changed {
        *revision = save(bus, ledger, *revision).await?;
    }
    Ok(())
}

/// The note to the author of a failed build: the verdict and what failed, sent under an id
/// fixed by the build, so a restart or a second coordinator sends it once.
async fn tell(
    bus: &Bus,
    s: &Settings,
    repo: &str,
    pr: u64,
    verdict: &str,
    entry: &Entry,
    raw: &str,
) -> Result<()> {
    let author = Seat::new(&entry.author)?;
    let id = format!(
        "atready-fail/{repo}/{pr}/{verdict}/{}/{}",
        short(&entry.head),
        short(&entry.main)
    );
    if bus.retained_note(Some(&author), 1, &id).await?.is_some() {
        return Ok(());
    }
    let mut body = format!(
        "[coord] Gate build failed: {repo}#{pr} at {} ({verdict}, on {}).\n{raw}\n",
        short(&entry.head),
        short(&entry.main)
    );
    if let Some(run) = failed_run(bus, raw).await? {
        body.push_str(&summary_text(&run));
    }
    let mut note = Note::new(s.coord_seat.clone(), author, Kind::Note, body);
    note.repo = Some(repo.to_string());
    note.issue = pr;
    note.head = Some(entry.head.clone());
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
                names: vec!["linux".into()],
                ids: vec!["20261211-110000-abcdef".into()],
                settled: Vec::new(),
            },
        );
        let text = serde_json::to_string(&ledger).unwrap();
        assert_eq!(serde_json::from_str::<Ledger>(&text).unwrap(), ledger);
        assert!(serde_json::from_str::<Ledger>(r#"{"cursor":1,"other":2}"#).is_err());
    }
}
