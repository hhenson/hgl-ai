use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use futures::StreamExt;
use hgl_ai_kit::{
    About, Changed, Ctx, Doc, Draft, Handled, Hub, HubError, Message, Override, Reply, Revision,
    Service, Unit, WayOutcome, clock::utc_stamp, testing::player::Contracts,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
type Bus = Arc<dyn Hub>;
pub(crate) const PREFIX: &str = "doc.tester.run.";
// Reserve room for the event envelope, the verdict word and publication flags.
// The run includes the original ask and about, which publication strips.
const RUN_LIMIT: usize = hgl_ai_kit::hub::nats::MAX_MESSAGE_BYTES - (64 << 10);

/// Keep the outcome, the build's plan and the resources supplied or missing.
const KEPT: [&str; 9] = [
    "carried_from",
    "tests",
    "name",
    "status",
    "flaky",
    "selection",
    "trigger_skip",
    "left_for",
    "resources",
];
/// What a row keeps beside it while there is room: a restart reserves by these.
const MEASURED: [&str; 3] = ["jobs", "peak_bytes", "reserved_bytes"];
/// What the contract of a fixed main needs of a row besides.
const MAIN: &str = "reason";

/// Whether the run fits a message, if need be with only the kept part of its
/// rows: every suite's identity and outcome, even for verbose recipes.
fn fit_rows(run: &mut Value) -> Result<bool> {
    if serde_json::to_vec(run)?.len() <= RUN_LIMIT {
        return Ok(true);
    }
    let main = plan::fixed::is(run);
    for more in [&MEASURED[..], &[]] {
        for row in run["steps"].as_array_mut().into_iter().flatten() {
            if let Some(row) = row.as_object_mut() {
                row.retain(|k, _| {
                    let k = k.as_str();
                    KEPT.contains(&k) || more.contains(&k) || (main && k == MAIN)
                });
            }
        }
        if serde_json::to_vec(run)?.len() <= RUN_LIMIT {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Halve what the failed tests show of their output, but for the first line of each and the
/// one that names the log. Then those lines go, and then all but the first tests. False if
/// there is no more to give.
fn shorten_failures(run: &mut Value) -> bool {
    let Some(rows) = run
        .get_mut("tests")
        .and_then(|tests| tests.get_mut("failures"))
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let mut give = |less: fn(&str) -> Option<String>| {
        let mut shorter = false;
        for row in rows.iter_mut() {
            if let Some(message) = row["message"].as_str().and_then(less) {
                row["message"] = message.into();
                shorter = true;
            }
        }
        shorter
    };
    if give(crate::reason::shorten) || give(crate::reason::first_line) {
        return true;
    }
    let most = crate::render::SHOWN;
    let more = rows.len() > most;
    rows.truncate(most);
    more
}

/// The longest reason that the ended run `r` has room for.
fn reason_room(r: &Value) -> Result<usize> {
    let rest = serde_json::to_vec(r)?.len() + (1 << 10);
    Ok(RUN_LIMIT.saturating_sub(rest).max(HUB_MESSAGE))
}

fn fit_result(run: &mut Value) -> Result<()> {
    // The output is also in the log. A verdict and its rows are only here.
    while serde_json::to_vec(run)?.len() > RUN_LIMIT && shorten_failures(run) {}
    if !fit_rows(run)? {
        // A partial list cannot substantiate a verdict. Keep the evidence
        // local and report why the result could not be delivered.
        run["compacted_failure"] = plan::resume::failed(run).into();
        run["steps"] = json!([]);
        run["status"] = "not-run".into();
        run["reason"] = "test result exceeds the hub message limit".into();
        if let Some(tests) = run.get_mut("tests").and_then(Value::as_object_mut) {
            tests.remove("failures");
        }
        for field in ["errors", "warnings", "reused"] {
            run.as_object_mut().unwrap().remove(field);
        }
        if plan::fixed::is(run) {
            plan::fixed::explain(run);
        }
    }
    ensure!(
        serde_json::to_vec(run)?.len() <= RUN_LIMIT,
        "oversized run metadata"
    );
    Ok(())
}

fn key(id: &str) -> String {
    format!("{PREFIX}{id}")
}
fn judged(r: &Value) -> bool {
    // Only a fixed main is `skipped`: it has no test that applies.
    matches!(r["status"].as_str(), Some("pass" | "fail" | "skipped"))
}
/// Whether a verdict is saved that is still to be published.
fn owes_verdict(r: &Value) -> bool {
    judged(r) && r["published"] != true && r["sent_verdict"] != true
}
fn pending(r: &Value) -> bool {
    matches!(r["status"].as_str(), Some("running" | "queued"))
}
/// The command that gets past the state of the run `r`, for one that waits, runs or has
/// ended without a pass. A run that waits for another names that one's.
pub(crate) fn way_out(r: &Value) -> Option<String> {
    let id = r["id"].as_str()?;
    let over = "hgl-ai test override";
    Some(match r["status"].as_str()? {
        "queued" => {
            let why = r["reason"].as_str().unwrap_or_default();
            let other = why.strip_prefix(line::WAITS_FOR_RUN);
            let id = other.and_then(|o| o.split(' ').next()).unwrap_or(id);
            format!("{over} end {id} --reason TEXT")
        }
        "running" => format!("{over} end {id} --reason TEXT"),
        _ if r["kind"] == "rehearsal" || r["kept_gate"].is_string() || plan::fixed::is(r) => {
            return None;
        }
        "not-run" if r["ready_rebuild"] == true => return None,
        "not-run" => format!("hgl-ai test again {id}"),
        _ if r["replaced"].is_object() => format!("hgl-ai test again {id}"),
        "fail" if r["kind"] == "release" => format!("{over} fresh {id} --reason TEXT"),
        _ => return None,
    })
}
/// The same, as the end of a refusal.
fn past(r: &Value) -> String {
    if r["kept_gate"].is_string() {
        return format!(": {}", kept::ONCE);
    }
    if plan::fixed::is(r) && !pending(r) {
        return format!(": {}", plan::fixed::ONCE);
    }
    let way = match judged(r) && r["kind"] == "release" && r["replaced"].is_null() {
        true => r["id"]
            .as_str()
            .map(|id| format!("hgl-ai test override fresh {id} --reason TEXT")),
        false => way_out(r),
    };
    way.map(|way| format!(": `{way}` gets past that"))
        .unwrap_or_default()
}
fn work(r: &Value) -> &str {
    r["reused"]["from"]
        .as_str()
        .unwrap_or_else(|| r["id"].as_str().unwrap())
}
async fn get(h: &dyn Hub, id: &str) -> Result<Doc> {
    crate::build::check_build_id(id)?;
    h.doc_get(&key(id)).await?.context("unknown run")
}

/// Change a run's record where it stands. Start, end, closure, `fresh` and
/// publication all write it. A write that lost the race reads what won, and
/// decides again: no committed flag is lost and no outcome is overridden.
/// `change` answers false when nothing is left to write.
async fn amend(
    h: &dyn Hub,
    id: &str,
    change: impl FnMut(&mut Value) -> Result<bool>,
) -> Result<Doc> {
    crate::build::check_build_id(id)?;
    amend_document(h, &key(id), "unknown run", change).await
}

async fn amend_document(
    h: &dyn Hub,
    name: &str,
    missing: &'static str,
    mut change: impl FnMut(&mut Value) -> Result<bool>,
) -> Result<Doc> {
    loop {
        let mut d = h.doc_get(name).await?.context(missing)?;
        if !change(&mut d.value)? {
            return Ok(d);
        }
        match h.doc_update(&d.name, d.value.clone(), d.revision).await {
            Ok(revision) => return Ok(Doc { revision, ..d }),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// A step of the job itself. It stops when the run already has an outcome.
async fn advance(
    h: &dyn Hub,
    id: &str,
    claim: (&str, usize),
    change: impl Fn(&mut Value),
) -> Result<Doc> {
    amend(h, id, |r| {
        ensure!(pending(r) && rescue::claim(r) == claim, "ended");
        change(r);
        Ok(true)
    })
    .await
}

async fn visible_run(h: &dyn Hub, name: &str) -> Result<Doc> {
    visible_after(h, name, None).await
}

// A transfer starts with a visible row. Only a later revision can settle it.
async fn visible_after(h: &dyn Hub, name: &str, previous: Option<Revision>) -> Result<Doc> {
    let visible = |doc: &Doc| !doc.is_deleted() && Some(doc.revision) > previous;
    // A renewal can use a committed row even at the pull consumer limit.
    if let Some(doc) = h.doc_get(name).await?.filter(visible) {
        return Ok(doc);
    }
    // Watch setup can spend seconds waiting for a consumer slot. Keep
    // point reads independent of setup and of the stream that follows.
    let watch = async {
        let rows = h.doc_watch(name).await;
        // A concurrent create can be skipped during setup or land just
        // before setup fails. Only the row proves the writer's result.
        if let Ok(Some(doc)) = h.doc_get(name).await
            && visible(&doc)
        {
            return Some(doc);
        }
        if let Ok(mut rows) = rows {
            while let Some(Ok(doc)) = rows.next().await {
                if visible(&doc) {
                    return Some(doc);
                }
            }
        }
        None
    };
    let clock = h.clock();
    let reads = retry_on_clock(
        clock.clone(),
        clock.now(),
        name,
        std::future::pending(),
        || async {
            match h.doc_get(name).await {
                Ok(doc) => Ok(doc.filter(visible).map(Ok)),
                Err(e @ HubError::Unreachable { .. }) => Err(e.into()),
                Err(e) => Ok(Some(Err(e.into()))),
            }
        },
    );
    tokio::select! {
        Some(doc) = watch => Ok(doc),
        result = reads => result,
    }
}
fn next_id(m: &Message, part: &str) -> String {
    run_id(&m.env.id, m.env.time, part)
}

fn run_id(event: &str, time: hgl_ai_kit::Time, part: &str) -> String {
    let hash = crate::lane::digest(format!("{event}:{part}").as_bytes());
    format!("{}-{:06x}", time.format("%Y%m%d-%H%M%S"), hash & 0xffffff)
}

pub struct Tester {
    contracts: Mutex<Contracts>,
    jobs: Worker,
}
impl Tester {
    pub(crate) const WAYS: &[&str] = &["end", "fresh"];

    pub fn new(contracts: Contracts, jobs: Worker) -> Self {
        Self {
            contracts: Mutex::new(contracts),
            jobs,
        }
    }
    pub fn service(hub: Bus) -> Service {
        Service::new("tester", env!("CARGO_PKG_VERSION"), hub)
            .consume(&[
                "evt.builder.built",
                "evt.coordinator.decision",
                "evt.scheduler.tick",
            ])
            // Findings use their own durable replay record. Keep the serial
            // service free for gate arrivals and end overrides.
            .read_only(&["programs"])
            .override_versions(&[2])
            .ways(Self::WAYS)
    }
    fn check(&self, m: &Message) -> Result<()> {
        let id = match m.env.kind.as_str() {
            "evt.coordinator.decision" => "evt.coordinator.decision.v2".into(),
            "req.tester.override" => "override.tester.v2".into(),
            "req.tester.programs" => {
                ensure!(
                    m.env.sender == "lander",
                    "only the lander may ask for programs"
                );
                ensure!(matches!(m.env.v, 1 | 2), "unsupported version");
                format!("req.tester.programs.v{}", m.env.v)
            }
            "evt.builder.built" => {
                // Validate the declared version without falling back to an older reader.
                ensure!(
                    matches!(m.env.v, 1..=plan::fixed::BUILT),
                    "unsupported version"
                );
                format!("evt.builder.built.v{}", m.env.v)
            }
            kind => format!("{kind}.v1"),
        };
        let errors = self.contracts.lock().unwrap().check(&id, &m.to_json());
        ensure!(errors.is_empty(), "{}", errors.join(", "));
        if m.env.kind == "evt.builder.built" {
            crate::lane::check_artifacts_total(&m.body)?;
        }
        match m.env.kind.as_str() {
            "evt.builder.built" if m.env.v == plan::fixed::BUILT => {
                let mut contracts = self.contracts.lock().unwrap();
                let errors = contracts.check_value("main-envelope.v1", &m.to_json()["env"]);
                ensure!(errors.is_empty(), "{}", errors.join(", "));
            }
            "evt.builder.built"
                if m.body["status"] == "pass"
                    && !m.body["test"].is_null()
                    && m.body["purpose"].as_str().is_some_and(plan::needs_asker) =>
            {
                ensure!(
                    m.env.about.as_ref().and_then(|a| a.ask.as_ref()).is_some(),
                    "missing original ask"
                );
            }
            "evt.coordinator.decision"
                if m.body["state"] == "applied"
                    && matches!(m.body["action"].as_str(), Some("landed" | "closed")) =>
            {
                ensure!(
                    m.env
                        .about
                        .as_ref()
                        .is_some_and(|a| a.repo.is_some() && a.issue.is_some()),
                    "missing decision task"
                );
            }
            _ => {}
        }
        Ok(())
    }
}
#[async_trait]
impl Unit for Tester {
    async fn checks(&self, _: &Ctx) -> Vec<hgl_ai_kit::Check> {
        use hgl_ai_kit::Check;
        let lane = &self.jobs.lane;
        let mut checks = vec![
            Check::ok("tester", &lane.cfg.host),
            lane.figures_check(),
            lane.rustup_check(),
        ];
        #[cfg(unix)]
        {
            checks.extend(lane.apple_check());
            checks.push(lane.weight_check());
        }
        if self.jobs.serving.lock().unwrap().is_some() {
            checks.extend(lane.scratch_check());
            checks.extend(lane.memory_check());
        }
        checks.extend(cap_check(lane));
        checks
    }
    async fn request_host(
        &self,
        ctx: &Ctx,
        m: &Message,
    ) -> hgl_ai_kit::hub::Result<Option<String>> {
        // A bad request is refused by `request`, here. After a failed read
        // nobody has the request yet, and the hub gives it again.
        if self.check(m).is_err() {
            return Ok(None);
        }
        match self.jobs.route(ctx.hub.as_ref(), m).await {
            Ok(host) => Ok(host),
            Err(e) => e.downcast::<HubError>().map_or(Ok(None), Err),
        }
    }
    async fn request(&self, ctx: &Ctx, m: &Message) -> Reply {
        if let Err(e) = self.check(m) {
            return Reply::refused(self.jobs.told(m, &e));
        }
        let result = if m.env.kind == "req.tester.programs" {
            let jobs = self.jobs.clone();
            let hub = ctx.hub.clone();
            let message = m.clone();
            self.jobs
                .track_programs(programs::key(m), move |cancel| async move {
                    let h = hub.as_ref();
                    let m = &message;
                    jobs.diagnose(h, m, cancel, |build, id, cancel, progress| {
                        jobs.run_programs(h, m, build, id, cancel, progress)
                    })
                    .await
                })
                .await
        } else {
            self.jobs.request(ctx.hub.as_ref(), m).await
        };
        result.unwrap_or_else(|e| {
            if e.is::<cancel::Later>() {
                let mut later = self.jobs.later.lock().unwrap();
                later.insert(m.env.id.clone());
                // Nobody gets this one, so the log does not call it a refusal either.
                return Reply::refused(e.to_string());
            }
            Reply::refused(self.jobs.told(m, &e))
        })
    }
    async fn answer_or_later(
        &self,
        ctx: &Ctx,
        m: &Message,
        reply: Reply,
    ) -> hgl_ai_kit::hub::Result<bool> {
        if self.jobs.later.lock().unwrap().remove(&m.env.id) {
            return Ok(false);
        }
        if m.env.kind == "req.tester.programs" && reply.state == hgl_ai_kit::State::Refused {
            // During drain a journal write may have been interrupted. Give
            // the delivery back even if replay itself is waiting on the hub.
            tokio::select! {
                biased;
                _ = self.jobs.quieted() => Ok(false),
                result = self.answer(ctx,m,reply) => result.map(|()|true),
            }
        } else {
            self.answer(ctx, m, reply).await.map(|()| true)
        }
    }

    async fn answer(
        &self,
        ctx: &Ctx,
        m: &Message,
        mut reply: Reply,
    ) -> hgl_ai_kit::hub::Result<()> {
        // A refusal (including a late redelivery) must not settle a
        // claimed request with an unfinished event pair.
        if m.env.kind == "req.tester.programs"
            && reply.state == hgl_ai_kit::State::Refused
            && self.check(m).is_ok()
        {
            let key = programs::key(m);
            let _lock = self
                .jobs
                .queues
                .get(key.clone())
                .acquire_owned()
                .await
                .expect("open request lock");
            if let Some(d) = ctx.hub.doc_get(&key).await? {
                reply = match self.jobs.replay_programs(ctx.hub.as_ref(), m, d).await {
                    Ok(saved) => saved,
                    Err(e) => match e.downcast::<HubError>() {
                        Ok(hub) => return Err(hub),
                        Err(e) => Reply::refused(self.jobs.told(m, &e)),
                    },
                };
            }
        }
        ctx.hub.answer(m, reply.body(&m.env.id)).await
    }

    async fn way_or_later(&self, ctx: &Ctx, m: &Message, ov: &Override) -> Option<WayOutcome> {
        if ov.way == "end" && self.check(m).is_ok() {
            match self.jobs.end_waits(ctx.hub.as_ref(), m).await {
                Ok(false) => {}
                Ok(true) => return None,
                Err(e) => return Some(WayOutcome::Refused(self.jobs.told(m, &e))),
            }
        }
        Some(self.way(ctx, m, ov).await)
    }
    async fn way(&self, ctx: &Ctx, m: &Message, ov: &Override) -> WayOutcome {
        if let Err(e) = self.check(m) {
            return WayOutcome::Refused(self.jobs.told(m, &e));
        }
        match self.jobs.way(ctx.hub.clone(), m, ov).await {
            Ok(c) => WayOutcome::Done(c),
            Err(e) => WayOutcome::Refused(self.jobs.told(m, &e)),
        }
    }
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        if let Err(e) = self.check(m) {
            return Handled::Refused(self.jobs.told(m, &e));
        }
        match self.jobs.handle(ctx.hub.as_ref(), m).await {
            Ok(()) => Handled::Done,
            Err(e) if e.is::<Refusal>() => Handled::Refused(self.jobs.told(m, &e)),
            Err(e) => Handled::Stuck(self.jobs.told(m, &e)),
        }
    }
}

/// What is wrong with a message itself. No later try would take it, so it
/// must not hold up those that follow.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Refusal(String);

fn refusal(e: anyhow::Error) -> anyhow::Error {
    Refusal(crate::recipe::told(&e)).into()
}

async fn cancelled(cancel: &Cancel) {
    let stop = Arc::new(tokio::sync::Notify::new());
    let wake = stop.clone();
    let _hook = cancel.hook(move || wake.notify_one());
    stop.notified().await
}

pub async fn records(h: &dyn Hub) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for name in h.doc_keys(PREFIX).await? {
        if let Some(d) = h.doc_get(&name).await? {
            out.push(d.value);
        }
    }
    Ok(out)
}
use crate::client::summary::HUB_MESSAGE;
use crate::{
    build::{BuildStatus, NotRunCause, ReuseKind, StepStatus, Summary},
    exec::{Cancel, Why, launch::RECOVERY},
    lane::{self, Lane, field, task},
    plan,
};
mod admission;
mod automatic;
mod beside;
#[cfg(all(test, unix))]
mod beside_tests;
mod cancel;
mod closing;
mod ends;
mod fixed;
mod gone;
mod hosts;
#[cfg(test)]
mod hosts_tests;
mod in_force;
mod kept;
mod line;
mod nightly;
mod offer;
mod programs;
mod progress;
mod publish;
mod ready;
crate::integration_items! {
    #[cfg(all(test, feature = "integration"))]
    #[path = "../integration/recovery_tests.rs"]
    mod recovery_tests;
}
mod replaced;
mod request;
mod rescue;
pub(crate) mod resources;

type Active = Arc<Mutex<HashMap<String, (Cancel, tokio::sync::watch::Receiver<bool>)>>>;
enum Recovery {
    Nights,
    OutputScan,
    BindingList(Arc<BTreeSet<String>>),
    Binding(Arc<BTreeSet<String>>, Option<Revision>),
    Run,
    Finish(Box<Result<Summary>>),
    Replacement(Value),
}

fn retry_delays() -> impl Iterator<Item = chrono::Duration> {
    std::iter::successors(Some(chrono::Duration::seconds(1)), |delay| {
        Some((*delay * 2).min(chrono::Duration::minutes(1)))
    })
}

// Set the first deadline before spawning background work. A stop can
// interrupt a wait, but must not cancel a write already in progress.
// An unchanged revision (None) needs another attempt without a warning.
async fn retry_on_clock<T, F: Future<Output = Result<Option<T>>>>(
    clock: Arc<dyn hgl_ai_kit::Clock>,
    start: hgl_ai_kit::Time,
    id: &str,
    stop: impl Future<Output = T>,
    mut attempt: impl FnMut() -> F,
) -> T {
    let mut delays = retry_delays();
    let mut next = start + delays.next().unwrap();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            biased;
            result = &mut stop => return result,
            _ = clock.until(next) => {}
        }
        match attempt().await {
            Ok(Some(value)) => return value,
            Ok(None) => {}
            Err(e) => tracing::warn!(%id,%e,"still recovering run"),
        }
        next = clock.now() + delays.next().unwrap();
    }
}

fn retry_ended(ended: std::result::Result<(), tokio::task::JoinError>) {
    if let Err(e) = ended {
        tracing::error!(%e, "recovery failed");
    }
}

async fn join_retries(set: &Mutex<tokio::task::JoinSet<()>>) {
    let mut retries = std::mem::take(&mut *set.lock().unwrap());
    while let Some(ended) = retries.join_next().await {
        retry_ended(ended);
    }
}

fn unreachable(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<HubError>(),
        Some(HubError::Unreachable { .. })
    )
}

// A delivery can resume after a write took effect but before the
// kit recorded its answer. Retry reads and idempotent operations only.
pub(crate) async fn retry_unreachable<T, F: Future<Output = Result<T>>>(
    h: &dyn Hub,
    id: &str,
    operation: impl Fn() -> F,
) -> Result<T> {
    match operation().await {
        Err(e) if unreachable(&e) => {
            tracing::warn!(%id, %e, "delivery needs recovery");
            retry_failed(h, id, h.clock().now(), operation).await
        }
        result => result,
    }
}

async fn retry_failed<T, F: Future<Output = Result<T>>>(
    h: &dyn Hub,
    id: &str,
    start: hgl_ai_kit::Time,
    operation: impl Fn() -> F,
) -> Result<T> {
    retry_on_clock(h.clock(), start, id, std::future::pending(), || async {
        match operation().await {
            Err(e) if unreachable(&e) => Err(e),
            result => Ok(Some(result)),
        }
    })
    .await
}

// The kit binds the request ID to the fixed envelope and body. Preserve
// the original value under that same ID before changing the run, even
// if the kit's later override record write is lost.
async fn override_before(h: &dyn Hub, request: &str, run: &Value) -> Result<Value> {
    let name = format!("doc.tester.override-before.{request}");
    // A request that comes again has it, and needs no write that can be refused.
    if let Some(saved) = h.doc_get(&name).await? {
        return before_of(saved, run);
    }
    match h.doc_create(&name, run.clone()).await {
        Ok(_) => Ok(run.clone()),
        Err(HubError::Conflict { .. }) => {
            let saved = h.doc_get(&name).await?.context("missing original run")?;
            before_of(saved, run)
        }
        Err(e) => Err(e.into()),
    }
}

fn before_of(saved: Doc, run: &Value) -> Result<Value> {
    ensure!(saved.value["id"] == run["id"], "override names another run");
    Ok(saved.value)
}

// Only active callers retain a queue lock.
#[derive(Clone, Default)]
struct KeyLocks(Arc<Mutex<HashMap<String, std::sync::Weak<tokio::sync::Semaphore>>>>);

impl KeyLocks {
    fn get(&self, key: String) -> Arc<tokio::sync::Semaphore> {
        let mut locks = self.0.lock().unwrap();
        locks.retain(|_, w| w.strong_count() != 0);
        let entry = locks.entry(key).or_default();
        if let Some(lock) = entry.upgrade() {
            return lock;
        }
        let lock = Arc::new(tokio::sync::Semaphore::new(1));
        *entry = Arc::downgrade(&lock);
        lock
    }
}

struct Cleanup {
    job: tokio::task::JoinHandle<()>,
    changed: tokio::sync::watch::Sender<()>,
}

#[derive(Default)]
struct Intake {
    // A replacement owns its id from the leader write through creation,
    // including any interval where the write's outcome is unknown.
    reserved: BTreeSet<String>,
    // Task and run ID to the revision before a transfer, or None for a create.
    // The hub can expose a write before its reply, or lose the reply altogether.
    creating: HashMap<String, BTreeMap<String, Option<Revision>>>,
    // Only local runs with output still to retire. None until startup.
    by_task: Option<HashMap<String, BTreeSet<String>>>,
    // Recovery can queue a gate retry after the single history read.
    starting: Option<BTreeMap<String, usize>>,
}

impl Intake {
    fn starting() -> Self {
        Self {
            by_task: Some(HashMap::new()),
            starting: Some(BTreeMap::new()),
            ..Self::default()
        }
    }

    fn finish_create(&mut self, name: &str, id: &str) -> bool {
        let Some(ids) = self.creating.get_mut(name) else {
            return false;
        };
        let present = ids.remove(id).is_some();
        if ids.is_empty() {
            self.creating.remove(name);
        }
        present
    }

    fn remember(&mut self, r: &Value) {
        if let Some(index) = &mut self.by_task
            && let Some(t) = task(r)
            && let Some(id) = r["id"].as_str()
        {
            index.entry(t.to_string()).or_default().insert(id.into());
        }
    }

    fn forget(&mut self, task: &str, id: &str) {
        if let Some(index) = &mut self.by_task
            && let Some(ids) = index.get_mut(task)
        {
            ids.remove(id);
            if ids.is_empty() {
                index.remove(task);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum ReturnCheck {
    Restore,
    PendingWrite,
    Registration,
}

#[derive(Clone)]
pub struct Worker {
    // Fixed on the clone doing a job, including its delayed outcome retries.
    generation: usize,
    // Only fetches handed back during this drain replace startup markers.
    // Serialize replacement and retirement across all claim generations.
    return_generations: Arc<Mutex<HashMap<String, usize>>>,
    rescue: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    pub(crate) lane: Arc<Lane>,
    active: Active,
    findings: Arc<Mutex<HashMap<String, Cancel>>>,
    program_slots: Arc<tokio::sync::Semaphore>,
    line: Arc<tokio::sync::watch::Sender<line::Line>>,
    queues: KeyLocks,
    ending: KeyLocks,
    intake: Arc<tokio::sync::Mutex<Intake>>,
    // The saved runs of all testers.
    history: Arc<tokio::sync::OnceCell<hgl_ai_kit::Held>>,
    builds: Arc<tokio::sync::OnceCell<hgl_ai_kit::Held>>,
    // Serialize closure and watch cleanup. A blocking removal or startup
    // takeover can outlive its caller, so shutdown also waits on this lock.
    root_cleanup: Arc<tokio::sync::Mutex<()>>,
    cleanups: Arc<Mutex<HashMap<String, Cleanup>>>,
    discovery: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    binding_reads: Arc<tokio::sync::Semaphore>,
    // Shutdown joins these. A send or write under way must end before the root
    // is released, or the successor repeats it.
    retries: Arc<Mutex<tokio::task::JoinSet<()>>>,
    /// Runs whose tester is still to be woken by one of `retries`.
    waking: Arc<Mutex<BTreeSet<String>>>,
    /// Requests that get no answer at this delivery, from `request` to `answer_or_later`.
    later: Arc<Mutex<BTreeSet<String>>>,
    // Those of runs whose files this process holds. They outlast its hold on the work.
    finishing: Arc<Mutex<tokio::task::JoinSet<()>>>,
    finishing_count: tokio::sync::watch::Sender<usize>,
    // Set once this tester has no part in `root` but the runs whose files it holds.
    stop: tokio::sync::watch::Sender<bool>,
    // Set by the shutdown, which ends those too.
    over: tokio::sync::watch::Sender<bool>,
    // The runs here that are past their preparation.
    executing: tokio::sync::watch::Sender<BTreeSet<String>>,
    // The runs that earlier testers of this host still have.
    beside: Arc<Mutex<BTreeSet<String>>>,
    // Whether this tester writes the resource row. Held during each write.
    reports: Arc<tokio::sync::Mutex<bool>>,
    // Set by a stop: no run begins, and those that have begun go on.
    quiet: tokio::sync::watch::Sender<bool>,
    // Follows the step figures of the rules document.
    figures: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    // Only the worker's startup connection may outlive a delivery. The kit
    // fences the hub passed to an unskip handler as soon as it returns.
    serving: Arc<Mutex<Option<Bus>>>,
}
/// Why no test starts where a command may be left, and the way past that.
fn cap_check(lane: &Lane) -> Option<hgl_ai_kit::Check> {
    let (why, fix) = match lane.launcher.health_why()? {
        Why::Unseen => (
            "the launch records of an earlier tester cannot be read, and no test starts",
            "the tester looks again each second: if this stays, read its log",
        ),
        Why::Pending => (
            "a cap ended without its result, and recovery is under way",
            "wait for cap recovery; if this stays, restart this host with `hgl-ai restart HOST`",
        ),
        Why::Unproven => (
            "a cap ended without its result, and no test starts",
            "restart this host with `hgl-ai restart HOST`",
        ),
    };
    Some(hgl_ai_kit::Check::warn("cap recovery", why, fix))
}
/// `r` ends with no result. Its rows are the last ones stated, and nothing runs now.
fn not_run(r: &mut Value, reason: &str, cause: Option<&str>) {
    r["status"] = "not-run".into();
    r["reason"] = reason.into();
    if let Some(cause) = cause {
        r["not_run_cause"] = cause.into();
    }
    for row in r["steps"].as_array_mut().into_iter().flatten() {
        if row["status"] == "running" {
            row["status"] = "stopped".into();
        }
    }
    if plan::fixed::is(r) {
        plan::fixed::explain(r);
    }
}
/// Send what is still to be said of a run that has ended.
async fn announce(worker: &Worker, h: &dyn Hub, mut r: Value) -> Result<()> {
    worker.forget_end(h, field(&r, "id")?).await?;
    if r["starting"] == true && r["sent_start"] != true {
        publish::started(h, &r).await?;
        publish::mark(h, field(&r, "id")?, "sent_start").await?;
        r["sent_start"] = true.into();
    }
    publish::settle(worker, h, &r).await
}
impl Worker {
    pub fn new(lane: Lane) -> Self {
        let limits = line::Limits::of_file(&lane.cfg.resources);
        Self {
            generation: 0,
            return_generations: Default::default(),
            rescue: Default::default(),
            program_slots: Arc::new(tokio::sync::Semaphore::new(
                lane.cfg.figures.program_slots as usize,
            )),
            findings: Default::default(),
            lane: Arc::new(lane),
            active: Default::default(),
            queues: Default::default(),
            ending: Default::default(),
            line: Arc::new(tokio::sync::watch::Sender::new(line::Line::with(limits))),
            intake: Default::default(),
            history: Default::default(),
            builds: Default::default(),
            root_cleanup: Default::default(),
            cleanups: Default::default(),
            discovery: Default::default(),
            binding_reads: Arc::new(tokio::sync::Semaphore::new(request::MAX_READS)),
            retries: Default::default(),
            waking: Default::default(),
            later: Default::default(),
            finishing: Default::default(),
            finishing_count: tokio::sync::watch::channel(0).0,
            executing: tokio::sync::watch::channel(BTreeSet::new()).0,
            beside: Default::default(),
            reports: Arc::new(tokio::sync::Mutex::new(true)),
            figures: Default::default(),
            serving: Default::default(),
            stop: tokio::sync::watch::channel(false).0,
            over: tokio::sync::watch::channel(false).0,
            quiet: tokio::sync::watch::channel(false).0,
        }
    }
    pub async fn start(&self, h: Bus) -> Result<()> {
        let activate = self.prepare(h).await?;
        activate();
        Ok(())
    }

    /// Keep recovered runs (including newly created replacements) queued until
    /// the caller commits to serving. Dropping the activation leaves them queued.
    pub(crate) async fn prepare(&self, h: Bus) -> Result<impl FnOnce() + '_> {
        self.check_identity(h.as_ref())?;
        let lane = self.lane.clone();
        let held = self.root_cleanup.clone().lock_owned().await;
        // The work is held, so no earlier tester takes one more.
        let (beside, beside_held, local) = tokio::task::spawn_blocking(move || {
            let _held = held;
            // This also removes the files that nobody holds: what a stop left, also of a
            // run whose directory is gone.
            let others = lane.live.others().context("runs of an earlier tester")?;
            let beside: BTreeSet<_> = others.runs.into_keys().collect();
            if let Err(e) = ends::sweep(lane.live.dir(), &beside) {
                tracing::warn!(%e, "lock files of tasks are left for the next start");
            }
            #[cfg(unix)]
            {
                let survey = match beside.is_empty() {
                    true => lane.launcher.take_over()?,
                    false => lane.launcher.take_over_beside()?,
                };
                ensure!(
                    (survey.live == 0 || !beside.is_empty()) && survey.unproven.is_empty(),
                    "cap takeover incomplete, retaining run claims (records {}): {RECOVERY}",
                    survey.kept.join(" ")
                );
            }
            #[cfg(windows)]
            lane.launcher.take_over()?;
            for process in &others.gone {
                lane.live.forget(process);
            }
            // The runs of an earlier tester use the scratch. The next start that has the
            // root alone does this.
            if beside.is_empty() {
                lane.prepare_scratch();
                // What a kill left: the commands of those runs have ended.
                lane.clear_scratch(None);
            }
            // Also beside an earlier tester, whose disk stays.
            lane.count_memory_disk()?;
            let local = lane::unmarked_runs(&lane.cfg.root);
            Ok::<_, anyhow::Error>((beside, others.held, local))
        })
        .await??;
        if !beside.is_empty() {
            let runs = beside.iter().cloned().collect::<Vec<_>>().join(" ");
            tracing::info!(%runs, "an earlier tester finishes these");
        }
        *self.beside.lock().unwrap() = beside.clone();
        let local = local.unwrap_or_else(|e| {
            tracing::warn!(%e,"local test output needs another scan");
            self.retry(h.clone(), "local test output".into(), Recovery::OutputScan);
            BTreeSet::new()
        });
        let saved = retry_unreachable(h.as_ref(), PREFIX, || self.history(h.as_ref())).await?;
        let rows = saved.values().map(|d| &d.value);
        let mut recovered = HashMap::new();
        let mut intake = Intake::starting();
        let known: BTreeSet<_> = rows
            .clone()
            .filter_map(|r| r["id"].as_str().map(str::to_owned))
            .collect();
        // Reserve promised replacements before recovery can create gate retries.
        let mut missing = Vec::new();
        let mut returns = Vec::new();
        let mut owed = Vec::new();
        for r in rows.clone() {
            if let Ok(id) = field(r, "id") {
                self.register(&mut intake, id, r);
            }
            let run = &r["replacement"];
            if self.owns(run) {
                let next = field(run, "id")?;
                if !known.contains(next) && intake.reserved.insert(next.into()) {
                    missing.push((next.to_owned(), run.clone()));
                }
            }
        }
        *self.intake.lock().await = intake;
        self.count_beside(rows.clone());
        // The tester before this one can have ended before it woke the one that has the run.
        let unwoken: Vec<_> = rows
            .clone()
            .filter(|r| pending(r) && ends::asked(r))
            .filter_map(|r| {
                Some((
                    r["id"].as_str()?.to_owned(),
                    r["ending"].as_str()?.to_owned(),
                ))
            })
            .filter(|(id, _)| beside.contains(id))
            .collect();
        for r in rows.clone() {
            if r["id"].as_str().is_some_and(|id| beside.contains(id)) {
                continue;
            }
            if !self.owns(r) {
                if self.former(r)
                    && let Ok(id) = field(r, "id")
                    && crate::build::check_build_id(id).is_ok()
                {
                    // A transfer may have outlasted our last return write.
                    // Shared runs have no task cleanup to remove the marker.
                    if let Err(e) = self.retire_return(id) {
                        tracing::warn!(%id, %e, "could not retire former queue return");
                    }
                    if task(r).is_some() || self.left_behind(r) {
                        self.schedule_cleanup(&h, id);
                    }
                }
                continue;
            }
            let Ok(id) = field(r, "id") else { continue };
            if r["status"] == "running"
                && crate::build::check_build_id(id).is_ok()
                && self.return_marker(id).try_exists()?
            {
                returns.push((id.to_owned(), self.for_run(r)));
                continue;
            }
            // Its recovery and its removal are one piece of work, with one retry.
            if self.owes_removal(r) {
                owed.push(id.to_owned());
                continue;
            }
            if r["status"] == "queued" || r["published"] == true {
                if r["published"] == true && Self::disposable(r) && local.contains(id) {
                    self.schedule_cleanup(&h, id);
                }
                continue;
            }
            if let Err(e) = self.for_run(r).recover(h.as_ref(), id).await {
                tracing::warn!(%id,%e,"run needs recovery");
                self.for_run(r).retry(h.clone(), id.into(), Recovery::Run);
            }
            // A saved result can add measurements that were absent at the crash.
            if r["status"] == "running" {
                let doc = retry_unreachable(h.as_ref(), id, || get(h.as_ref(), id)).await?;
                recovered.insert(id, doc.value);
            }
        }
        self.lane.learn(rows.map(|r| {
            r["id"]
                .as_str()
                .and_then(|id| recovered.get(id))
                .unwrap_or(r)
        }));
        drop(saved);
        for (next, run) in missing {
            self.submit_replacement(h.clone(), &next, run).await;
        }
        let mut intake = self.intake.lock().await;
        Ok(move || {
            *self.serving.lock().unwrap() = Some(h.clone());
            let queued = intake.starting.take().unwrap();
            drop(intake);
            for held in beside_held {
                self.follow_former(h.clone(), held);
            }
            for (id, by) in unwoken {
                self.wake_later(id, by);
            }
            for id in owed {
                self.settle_later(h.clone(), id);
            }
            self.resume(h, queued, known, returns);
        })
    }

    fn resume(
        &self,
        h: Bus,
        queued: BTreeMap<String, usize>,
        known: BTreeSet<String>,
        returns: Vec<(String, Self)>,
    ) {
        for (id, generation) in queued {
            Self {
                generation,
                ..self.clone()
            }
            .dispatch(id);
        }

        let watcher = self.clone();
        let bus = h.clone();
        *self.rescue.lock().unwrap() = Some(tokio::spawn(async move {
            let peers = async {
                if bus.host().is_some() {
                    watcher.watch_claims(&bus).await;
                }
            };
            #[cfg(unix)]
            tokio::join!(
                peers,
                watcher.watch_builds(&bus),
                watcher.watch_host_commands(&bus)
            );
            #[cfg(windows)]
            tokio::join!(peers, watcher.watch_builds(&bus));
        }));
        // A blocked queue write must not delay unrelated runs or startup.
        for (id, worker) in returns {
            drop(worker.follow_return(h.clone(), id, ReturnCheck::Restore));
        }
        // Discovery can wait on historical documents. The kit must be
        // able to serve requests while this worker fills gaps in the queue.
        let worker = self.clone();
        *self.discovery.lock().unwrap() = Some(tokio::spawn(async move {
            let nights = async {
                if let Err(e) = worker.restore_nights(h.as_ref()).await {
                    tracing::warn!(%e, "nightly plans need recovery");
                    worker.retry(h.clone(), "nightly plans".into(), Recovery::Nights);
                }
            };
            let ends = async {
                if let Err(e) = ends::clear_left(h.as_ref()).await {
                    tracing::warn!(%e, "ends of earlier runs are left for the next start");
                }
            };
            tokio::join!(worker.restore_requests(&h, Arc::new(known)), nights, ends);
        }));
    }
    async fn recover(&self, h: &dyn Hub, id: &str) -> Result<()> {
        if self.is_beside(id) {
            return Ok(());
        }
        let r = get(h, id).await?.value;
        if !self.current(&r) || r["status"] == "queued" {
            return Ok(());
        }
        if pending(&r) {
            let kept = kept::handed(h, &r).await?;
            let lane = self.lane.clone();
            let saved = tokio::task::spawn_blocking(move || lane.saved_result(&r)).await?;
            let result = match saved {
                Err(e) if kept => Err(e),
                other => other?.context("tester restarted"),
            };
            self.finish(h, id, &result).await
        } else {
            if owes_verdict(&r) {
                let fault = if plan::fixed::is(&r) {
                    plan::fixed::check_run(&r).err().map(|e| e.to_string())
                } else if kept::handed(h, &r).await? {
                    self.kept_fault(h, &r).await?
                } else {
                    None
                };
                if let Some(why) = fault {
                    self.withdraw(h, id, &why).await?;
                }
            }
            self.complete(h, id).await
        }
    }

    /// End a run as not run whose saved verdict nobody was told and that proves nothing.
    async fn withdraw(&self, h: &dyn Hub, id: &str, why: &str) -> Result<()> {
        amend(h, id, |r| {
            let ours = self.current(r) && owes_verdict(r);
            if ours {
                not_run(r, why, None);
            }
            Ok(ours)
        })
        .await
        .map(drop)
    }

    // One failed delivery must not hold a slot or block other runs. Retry
    // from the durable flags, using the hub clock even in the scripted tier.
    fn retry(&self, h: Bus, id: String, work: Recovery) {
        self.retry_held(h, id, work, None);
    }

    /// With the file of the run in `held` this goes on after the work is given up, and
    /// the next tester leaves the run alone until it ends.
    fn retry_held(&self, h: Bus, id: String, work: Recovery, held: beside::Held) {
        struct FinishingGuard(tokio::sync::watch::Sender<usize>);
        impl Drop for FinishingGuard {
            fn drop(&mut self) {
                self.0.send_modify(|n| *n = n.saturating_sub(1));
            }
        }
        let worker = self.clone();
        let (mut stop, set, finishing_guard) = match held {
            Some(_) => {
                self.finishing_count.send_modify(|n| *n += 1);
                (
                    self.over.subscribe(),
                    &self.finishing,
                    Some(FinishingGuard(self.finishing_count.clone())),
                )
            }
            None => (self.stop.subscribe(), &self.retries, None),
        };
        let clock = h.clock();
        let start = clock.now();
        let task = async move {
            let _finishing = finishing_guard;
            let _held = held;
            retry_on_clock(
                clock,
                start,
                &id,
                async {
                    let _ = stop.wait_for(|s| *s).await;
                },
                || async {
                    match &work {
                        Recovery::Nights => worker.restore_nights(h.as_ref()).await,
                        Recovery::OutputScan => worker.rescan_output(&h).await,
                        Recovery::BindingList(known) => worker.restore_prefix(&h, &id, known).await,
                        Recovery::Binding(known, expected) => {
                            return worker
                                .restore_binding(h.as_ref(), &id, known, *expected)
                                .await;
                        }
                        Recovery::Finish(outcome) => {
                            worker.finish(h.as_ref(), &id, outcome).await?;
                            let (lane, run) = (worker.lane.clone(), id.clone());
                            tokio::task::spawn_blocking(move || lane.clear_scratch(Some(&run)))
                                .await?;
                            Ok(())
                        }
                        Recovery::Run => worker.recover(h.as_ref(), &id).await,
                        Recovery::Replacement(run) => {
                            worker.submit(h.as_ref(), run.clone()).await.map(|_| ())
                        }
                    }
                    .map(Some)
                },
            )
            .await
        };
        let mut retries = set.lock().unwrap();
        // Those that have ended stay in the set until they are joined.
        while let Some(ended) = retries.try_join_next() {
            retry_ended(ended);
        }
        retries.spawn(task);
    }

    /// Begin no run from now on (hgl-ai#4091). One that waits leaves its place
    /// and stays `queued` in its record, for the next start to take up.
    pub fn quiesce(&self) {
        self.line.send_modify(|line| {
            line.draining = true;
            self.quiet.send_replace(true);
        });
    }
    async fn quieted(&self) {
        let mut quiet = self.quiet.subscribe();
        let _ = quiet.wait_for(|q| *q).await;
    }
    /// The outcome of a run's `work`, or `None` if a stop came before it had
    /// `begun`.
    async fn unless_quiet<T>(
        &self,
        begun: &AtomicBool,
        work: impl Future<Output = T>,
    ) -> Option<T> {
        tokio::pin!(work);
        tokio::select! {
            biased;
            _ = self.quieted() => {}
            done = &mut work => return Some(done),
        }
        // This task alone polls the work, so it cannot begin in between.
        match begun.load(Ordering::Relaxed) {
            true => Some(work.await),
            false => None,
        }
    }
    /// The work that a stop waits for.
    pub(crate) fn at_work(&self) -> Vec<String> {
        let active = self.active.lock().unwrap();
        let mut ids: Vec<_> = active.keys().cloned().collect();
        ids.sort_unstable();
        ids
    }
    pub async fn drained(&self) {
        loop {
            let next = self.active.lock().unwrap().values().next().cloned();
            let Some((_, mut done)) = next else { return };
            let _ = done.wait_for(|v| *v).await;
        }
    }
    /// Wait until every run whose `Live` file this tester held after handover has
    /// finished its publication retries and scratch cleanup.
    pub(crate) async fn finishing_done(&self) {
        let mut count = self.finishing_count.subscribe();
        let _ = count.wait_for(|&n| n == 0).await;
    }
    pub(crate) async fn finish_discovery(&self) {
        let task = self.discovery.lock().unwrap().take();
        if let Some(task) = task
            && let Err(e) = task.await
        {
            tracing::error!(%e, "request discovery failed");
        }
    }
    /// End what is left, as not run. Wait for startup to finish with the former
    /// tester's launch records and scratch before releasing the root.
    pub async fn shutdown(&self) {
        self.stop.send_replace(true);
        self.over.send_replace(true);
        for cancel in self.findings.lock().unwrap().values() {
            cancel.cancel();
        }
        *self.serving.lock().unwrap() = None;
        self.cancel_runs();
        self.leave().await;
        self.drained().await;
        // `over` ends their waits too.
        join_retries(&self.finishing).await;
        // To the end of the last run, whose steps may wait for a figure.
        if let Some(following) = self.figures.lock().unwrap().take() {
            following.abort();
        }
        self.root_free().await;
    }
    pub(crate) fn cancel_runs(&self) {
        for (cancel, _) in self.active.lock().unwrap().values() {
            cancel.cancel()
        }
    }
    /// End all work for `root` but the runs that have begun.
    async fn leave(&self) {
        self.stop.send_replace(true);
        *self.serving.lock().unwrap() = None;
        let rescue = self.rescue.lock().unwrap().take();
        if let Some(task) = rescue {
            task.abort();
            let _ = task.await;
        }
        // No watch can schedule more cleanup. Cancel drains and backoff waits
        // before the root lock below fences any removal already on a blocking thread.
        let cleanups = std::mem::take(&mut *self.cleanups.lock().unwrap());
        for cleanup in cleanups.into_values() {
            cleanup.job.abort();
            let _ = cleanup.job.await;
        }
        self.finish_discovery().await;
        // `stop` ends their waits. One that is added from here on makes no attempt.
        join_retries(&self.retries).await;
    }
    /// Wait for what still removes files on a thread of its own.
    async fn root_free(&self) {
        if self.root_cleanup.try_lock().is_err() {
            tracing::info!("the exit waits for takeover or output cleanup");
            drop(self.root_cleanup.lock().await);
        }
    }
    /// The error in full goes to this host's log. Others get it without paths.
    fn told(&self, m: &Message, e: &anyhow::Error) -> String {
        let (error, cause) = self.logged(e);
        tracing::warn!(id = %m.env.id, kind = %m.env.kind, %error, %cause, "refused");
        // A reader that cannot see the steps needs each name: all that a reply can hold.
        let max = match e.is::<crate::log::NoStep>() {
            true => RUN_LIMIT,
            false => HUB_MESSAGE,
        };
        self.shared(&crate::recipe::told(e), max)
    }
    /// An error and its first cause for this host's log.
    fn logged(&self, e: &anyhow::Error) -> (String, String) {
        self.lane.with_roots(|roots| {
            let known: Vec<_> = roots.iter().map(|root| (*root, "[root]")).collect();
            let line = |e: &(dyn std::error::Error + 'static)| {
                crate::redact::local(&crate::recipe::logged(e), &known, HUB_MESSAGE)
            };
            (line(e.as_ref()), line(e.root_cause()))
        })
    }
    fn shared(&self, text: &str, max: usize) -> String {
        self.lane
            .with_roots(|roots| crate::redact::shared(text, roots, max))
    }
    /// The reason that refuses the named tests of `r`. The asker corrects the request from
    /// it, so where the record has no room for all of `why`, the run's log has it.
    fn refusal(&self, r: &Value, why: &str) -> Result<String> {
        let room = reason_room(r)?;
        let whole = self.shared(why, usize::MAX);
        if whole.len() <= room {
            return Ok(whole);
        }
        let id = field(r, "id")?;
        let rest = match self.lane.keep_refusal(r, why) {
            Ok(bytes) => {
                let part = crate::log::MAX;
                format!(
                    "; the whole reason has {bytes} bytes, read {part} at a time: \
                     `hgl-ai test log {id} --bytes 0-{part}`, then {part}-{} and so on",
                    2 * part
                )
            }
            Err(e) => {
                tracing::warn!(%id, %e, "could not keep the whole reason");
                "; the rest of the reason could not be saved".into()
            }
        };
        Ok(self.shared(why, room.saturating_sub(rest.len())) + &rest)
    }
    fn check_submission(r: &Value) -> Result<(&str, Option<crate::asker::Asker>)> {
        let id = field(r, "id")?;
        crate::build::check_build_id(id)?;
        let asker = crate::asker::of(r)?;
        ensure!(
            serde_json::to_vec(r)?.len() <= RUN_LIMIT - (64 << 10),
            "test request leaves no space for results"
        );
        Ok((id, asker))
    }

    async fn submit_replacement(&self, h: Bus, id: &str, run: Value) {
        if let Err(e) = self.submit(h.as_ref(), run.clone()).await {
            tracing::warn!(%id,%e,"committed replacement needs recovery");
            self.retry(h, id.into(), Recovery::Replacement(run));
        }
    }

    async fn submit(&self, h: &dyn Hub, r: Value) -> Result<Reply> {
        // Startup recovery and committed replacements have their own
        // retry loops. A delivery must reconcile a lost reply in place.
        let delivery = !plan::is_replacement(&r);
        self.queue(h, r, delivery).await
    }

    fn check_replay(old: &Value, r: &Value) -> Result<()> {
        ensure!(
            plan::same_ask(&old["asked"], &r["asked"])
                && old["replaces"] == r["replaces"]
                && old["retry_of"] == r["retry_of"]
                && old["retry_request"] == r["retry_request"],
            "run id is already taken"
        );
        // The row answers for its run, not the submission that repeats it.
        crate::asker::of(old)?;
        Ok(())
    }

    async fn queue(&self, h: &dyn Hub, r: Value, delivery: bool) -> Result<Reply> {
        self.queue_for(h, r, delivery, None).await
    }

    async fn queue_for(
        &self,
        h: &dyn Hub,
        mut r: Value,
        delivery: bool,
        night: Option<&str>,
    ) -> Result<Reply> {
        if let Some(name) = night {
            r["night_pending"] = name.into();
        }
        let (id, _) = Self::check_submission(&r)?;
        self.queue_checked(h, &r, id, delivery).await
    }

    async fn queue_checked(
        &self,
        h: &dyn Hub,
        r: &Value,
        id: &str,
        delivery: bool,
    ) -> Result<Reply> {
        let mut reply = Reply {
            value: Some(json!({"id":id})),
            ..Reply::accepted()
        };
        // The kit serves requests serially. While another writer owns
        // dispatch, a visible row is enough to answer a renewal or collision.
        let _queue = tokio::select! {
            biased;
            permit = self.queues.get(id.into()).acquire_owned() => permit?,
            row = async { visible_run(h, &key(id)).await }, if delivery => {
                Self::check_replay(&row?.value, r)?;
                return Ok(reply.repeated());
            }
        };
        let creating = {
            let mut intake = self.intake.lock().await;
            ensure!(
                !intake.reserved.contains(id) || plan::is_replacement(r),
                "replacement id reserved"
            );
            self.begin_write(&mut intake, id, r, None)
        };
        let old;
        let saved = match h.doc_create(&key(id), r.clone()).await {
            Ok(_) => r,
            // A lost create reply needs the same proof as redelivery.
            Err(e)
                if matches!(e, HubError::Conflict { .. })
                    || (delivery && matches!(e, HubError::Unreachable { .. })) =>
            {
                let saved = if delivery {
                    retry_unreachable(h, id, || async { Ok(h.doc_get(&key(id)).await?) }).await?
                } else {
                    h.doc_get(&key(id)).await?
                };
                let Some(doc) = saved else {
                    return Err(e.into());
                };
                old = doc.value;
                Self::check_replay(&old, r)?;
                reply.repeated = true;
                &old
            }
            Err(e) => return Err(e.into()),
        };
        // Keep dispatch ordered with the task closure fence.
        let mut intake = self.intake.lock().await;
        self.register_create(&mut intake, creating, id, saved);
        intake.reserved.remove(id);
        Ok(reply)
    }

    // The caller holds the per-ID permit through registration. Leave the
    // entry for closure to reconcile if the outcome of the write is unknown.
    fn begin_write(
        &self,
        intake: &mut Intake,
        id: &str,
        r: &Value,
        previous: Option<Revision>,
    ) -> Option<String> {
        let name = task(r).filter(|_| self.owns(r))?.to_string();
        let ids = intake.creating.entry(name.clone()).or_default();
        ids.insert(id.into(), previous);
        Some(name)
    }

    // Call only after a committed write or a verified replay. Closure may already
    // have taken responsibility for the row before the reply arrived.
    fn register_create(
        &self,
        intake: &mut Intake,
        creating: Option<String>,
        id: &str,
        saved: &Value,
    ) {
        if creating.is_none_or(|name| intake.finish_create(&name, id)) {
            self.register(intake, id, saved);
        }
    }

    fn track_output(&self, intake: &mut Intake, row: &Value) {
        // A remote owner's gone flag says nothing about our earlier attempt.
        if (self.owns(row) && row["gone"] != true) || self.former(row) {
            intake.remember(row);
        }
    }

    fn register(&self, intake: &mut Intake, id: &str, saved: &Value) {
        self.track_output(intake, saved);
        if self.owns(saved) && saved["status"] == "queued" && saved["night_pending"].is_null() {
            if let Some(starting) = &mut intake.starting {
                starting.insert(id.into(), rescue::claim(saved).1);
            } else {
                self.for_run(saved).dispatch(id.into());
            }
        }
    }
    fn dispatch(&self, id: String) {
        if *self.quiet.borrow() {
            return;
        }
        self.activate(id, |worker, h, id, cancel| async move {
            let begun = AtomicBool::new(false);
            // Kept until the result is sent, also by a retry of that.
            let mut held = None;
            let job = worker.run_job(h.clone(), &id, &cancel, &begun, &mut held);
            match worker.unless_quiet(&begun, job).await {
                None => {
                    drop(held);
                    // Registration already saw a queued row. Count it even
                    // if the first job read stalled, then check for a later
                    // settlement or transfer without holding up the drain.
                    worker.count_queued(&id);
                }
                Some(Err(e)) => {
                    tracing::warn!(%id,%e,"test run needs recovery");
                    return worker.finish_job(h, &id, Err(e), held).await;
                }
                Some(Ok(())) => drop(held),
            }
            // Includes returns from admission, reuse and interrupted fetches.
            if worker.line.borrow().returned.contains(&id) {
                drop(worker.follow_return(h, id, ReturnCheck::Registration));
            }
        });
    }
    /// Work under `id` beside the service, once at a time. Shutdown cancels
    /// it and waits for its end.
    fn activate<F>(&self, id: String, work: impl FnOnce(Self, Bus, String, Cancel) -> F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut active = self.active.lock().unwrap();
        let Some(h) = self.serving.lock().unwrap().clone() else {
            return;
        };
        if active.contains_key(&id) {
            return;
        }
        let cancel = Cancel::default();
        let (tx, rx) = tokio::sync::watch::channel(false);
        active.insert(id.clone(), (cancel.clone(), rx));
        let worker = self.clone();
        let work = work(self.clone(), h, id.clone(), cancel);
        tokio::spawn(async move {
            work.await;
            worker.executing.send_if_modified(|runs| runs.remove(&id));
            worker.active.lock().unwrap().remove(&id);
            tx.send_replace(true);
        });
    }
    /// The builder's record of the build of `r`: a pass still in force, of what `r` tests.
    async fn build_of(&self, h: &dyn Hub, r: &Value) -> Result<Value> {
        let b = self.lane.build(h, field(r, "build")?).await?;
        ensure!(
            b["unit"] == r["unit"]
                && b["repo"] == r["repo"]
                && b["head"] == r["head"]
                && b["base_sha"] == r["base_sha"]
                && self.lane.here.runs(&b),
            "different build"
        );
        lane::check_version(r, &b)?;
        self.lane.check_placement(r, &b)?;
        crate::asker::check_build(r, &b)?;
        self.lane.in_force(h, &b, None).await?;
        Ok(b)
    }
    /// Set `begun` before the record says that the run runs.
    async fn run_job(
        &self,
        h: Bus,
        id: &str,
        cancel: &Cancel,
        begun: &AtomicBool,
        held: &mut beside::Held,
    ) -> Result<()> {
        // It is looked at again once that tester lets it go.
        if self.is_beside(id) {
            return Ok(());
        }
        // We are registered in active. If end already looked there, wait
        // for its settlement before reading the queue. Otherwise it sees
        // us and can cancel us even while we wait for this permit.
        tokio::select! {
            biased;
            // Service failure also cancels jobs, without an end caller
            // to settle them. Let dispatch publish the ended outcome.
            () = cancelled(cancel) => bail!("ended"),
            permit = self.ending.get(id.into()).acquire_owned() => drop(permit?),
        }
        let mut d = tokio::select! {
            biased;
            () = cancelled(cancel) => bail!("ended"),
            read = retry_unreachable(h.as_ref(), id, || get(h.as_ref(), id)) => read?,
        };
        if d.value["status"] != "queued"
            || !d.value["night_pending"].is_null()
            || !self.current(&d.value)
        {
            return Ok(());
        }
        // A peer's claim transfer fences its writes. Never execute a kept handoff or a
        // fixed main again if any previous owner could have started it.
        if d.value["claims"]
            .as_array()
            .is_some_and(|claims| claims.iter().any(|c| c["state"] == "running"))
            && (plan::fixed::is(&d.value) || kept::handed(h.as_ref(), &d.value).await?)
        {
            bail!("tester restarted");
        }
        // Retire the previous attempt before this one can become running.
        self.retire_return(id)?;
        if let Some(reason) = cancel::reason(h.as_ref(), &d.value).await? {
            bail!(reason);
        }
        // The tester that had it was asked to end it, and let it go before it did.
        ensure!(!ends::asked(&d.value), "ended");
        // A peer closed it. The task can be open again, and this run stays over.
        ensure!(d.value["closed"] != true, "ended");
        in_force::check_gate(h.as_ref(), &d.value).await?;
        *held = Some(self.lane.live.register(id, d.revision.0)?);
        let r = &d.value;
        ensure!(r["kind"] != "rehearsal", "rehearsals retired");
        ensure!(self.lane.here.runs(r), "no tester for this platform");
        if let Some(t) = task(r) {
            ensure!(!closing::is_closed(h.as_ref(), &t).await?, "ended")
        }
        let b = tokio::select! {
            biased;
            () = cancelled(cancel) => bail!("ended"),
            result = self.build_of(h.as_ref(), r) => result?,
        };
        if plan::placed_ready(r, &b) {
            // The closer may not have marked it, and it must not take the place of a run
            // that is made since.
            ensure!(!closing::ended(h.as_ref(), r).await?, "ended");
            if let Some(why) = self.claim_ready(h.as_ref(), r).await? {
                bail!(why);
            }
        }
        // Here, so that it does not wait, and again after each wait.
        replaced::check(h.as_ref(), r, &b).await?;
        // Before admission, so that no reused verdict answers for a bad plan.
        plan::same_plan(r, &b)?;
        plan::check_plan(r, &b)?;
        // `full` is from the event, and the steps that run are from the record.
        ensure!(
            r["kind"] != "release" || r["full"].is_null() || r["full"] == plan::full(r, &b),
            "build leaves out other steps than its event says"
        );
        let empty = tokio::select! {
            biased;
            () = cancelled(cancel) => bail!("ended"),
            result = self.lane.release_recipe(h.as_ref(), r, &b, false) => result?,
        };
        if let lane::ReleaseRecipe::Empty(steps, revision) = empty {
            self.finish_empty(h, r, &b, (cancel, begun), (steps, revision), held)
                .await?;
            return Ok(());
        }
        if r["kind"] == "release" && r["purpose"] != "nightly" {
            let name = crate::admit::identity(r, &b)?;
            d = advance(h.as_ref(), id, self.claim(), |r| {
                r["fingerprint"] = name.clone().into();
            })
            .await?;
            if let Some((leader, how)) =
                admission::admit(self, h.as_ref(), &d.value, &name, cancel).await?
            {
                replaced::check(h.as_ref(), &d.value, &b).await?;
                // Only the answer starts it: until then it waited for the leader.
                begun.store(true, Ordering::Relaxed);
                let Some(d) = self.begin(h.as_ref(), id, None).await? else {
                    return Ok(());
                };
                let own: Summary = serde_json::from_value(d.value)?;
                let answer = crate::admit::answer(own, &leader, how, h.clock().now());
                self.finish_job(h, id, Ok(answer), held.take()).await;
                return Ok(());
            }
        }
        let r = &d.value;
        let repo = r["repo"].as_str().unwrap_or_default();
        let check_ready = tokio::select! {
            biased;
            () = cancelled(cancel) => bail!("ended"),
            result = self.lane.needs_ready_recipe(h.as_ref(), r, &b) => result?,
        };
        let mut turn = self.enter_run_checking(
            id,
            repo,
            crate::lane::landing(r),
            check_ready,
            plan::fixed::is(r),
            offer::Ask::of(r, h.clock().now()),
        );
        let checked = if check_ready {
            // A queued Ready needs this artifact for execution anyway. Keep its
            // entry ineligible until the recipe establishes that it has work.
            let empty = line::beside(
                async {
                    tokio::select! {
                        biased;
                        () = cancelled(cancel) => bail!("ended"),
                        result = self.lane.release_recipe(h.as_ref(), r, &b, true) => result,
                    }
                },
                self.keep_stated(h.as_ref(), id),
            )
            .await?;
            match empty {
                lane::ReleaseRecipe::Empty(steps, revision) => {
                    drop(turn);
                    self.finish_empty(h, r, &b, (cancel, begun), (steps, revision), held)
                        .await?;
                    return Ok(());
                }
                lane::ReleaseRecipe::Runnable(recipe) => {
                    turn.recipe_checked();
                    Some(*recipe)
                }
                lane::ReleaseRecipe::Unchecked => bail!("Ready recipe was not checked"),
            }
        } else {
            None
        };
        let follow = admission::follow_gate(self, h.as_ref(), id, r);
        line::beside(
            async {
                self.wait_for_place(h.as_ref(), r, &b, &turn, cancel, checked.as_ref())
                    .await?;
                // The newer build can be known before its event has ended this run.
                replaced::check(h.as_ref(), r, &b).await?;
                ensure!(!cancel.is_cancelled(), "ended");
                begun.store(true, Ordering::Relaxed);
                let Some(d) = self.begin(h.as_ref(), id, Some(&mut turn)).await? else {
                    return Ok(());
                };
                let r = &d.value;
                let lane = self.lane.clone();
                let record = r.clone();
                // Before any filesystem work: after a crash the record alone tells
                // that this run can have output.
                advance(h.as_ref(), id, self.claim(), |r| r["taking"] = true.into()).await?;
                self.check_open(h.as_ref(), r, cancel).await?;
                let guard = cancel.clone();
                let dir = tokio::task::spawn_blocking(move || {
                    ensure!(!guard.is_cancelled(), "ended");
                    lane.take(&record)
                })
                .await??;
                #[cfg(test)]
                {
                    let play = self.lane.play.lock().unwrap().clone();
                    if let Some(play) = play {
                        self.executes(id);
                        let result = play(r.clone()).await;
                        return self.end_job(h.clone(), id, result, held).await;
                    }
                }
                // Stop preparation without cancelling the run itself on handover.
                let fetch = Cancel::default();
                let guard = fetch.clone();
                let hook = cancel.hook(move || guard.cancel());
                let (send, updates) = tokio::sync::watch::channel(Value::Null);
                let prepared = tokio::select! {
                    biased;
                    _ = self.quieted() => None,
                    result = line::beside(
                        self.lane.prepare(h.as_ref(), r, dir.clone(), &fetch, send, checked.map(|recipe| (&b, recipe))),
                        progress::fetching(h.as_ref(), id, self.claim(), updates.clone()),
                    ) => Some(result),
                };
                drop(hook);
                let Some(prepared) = prepared.filter(|_| !*self.quiet.borrow()) else {
                    progress::stop_fetch(&fetch, updates).await;
                    return self.give_back(h.clone(), id, dir, cancel).await;
                };
                if prepared.is_err() {
                    // A failed fetch may still have a blocking sibling using work.
                    progress::stop_fetch(&fetch, updates).await;
                }
                // For a prepared run nothing waits between this and the look for a stop above.
                self.executes(id);
                let result = async {
                    let job = prepared?;
                    advance(h.as_ref(), id, self.claim(), |r| {
                        r.as_object_mut().unwrap().remove("fetching");
                        r["recipe_rev"] = json!(job.meta.recipe_rev);
                        r["flakes"] = json!(job.recipe.flakes.unwrap_or_default());
                    })
                    .await?;
                    self.check_open(h.as_ref(), r, cancel).await?;
                    self.execute(h.clone(), r, job, cancel.clone()).await
                }
                .await;
                self.end_job(h.clone(), id, result, held).await
            },
            follow,
        )
        .await
    }

    /// The run has its `result`. Its file is free once that is sent and the scratch is gone.
    async fn end_job(
        &self,
        h: Bus,
        id: &str,
        result: Result<Summary>,
        held: &mut beside::Held,
    ) -> Result<()> {
        self.note_ended(held);
        if let Some(result) = self.try_finish(h.as_ref(), id, result).await {
            self.retry_held(h, id.into(), Recovery::Finish(result), held.take());
            return Ok(());
        }
        let (lane, run) = (self.lane.clone(), id.to_owned());
        tokio::task::spawn_blocking(move || lane.clear_scratch(Some(&run))).await?;
        Ok(())
    }

    fn return_marker(&self, id: &str) -> std::path::PathBuf {
        let index = self.lane.cfg.root.join("index");
        index.join(format!("{id}.return"))
    }

    fn retire_return(&self, id: &str) -> Result<()> {
        let generations = self.return_generations.lock().unwrap();
        if generations.get(id).is_some_and(|g| *g != self.generation) {
            return Ok(());
        }
        if let Err(e) = std::fs::remove_file(self.return_marker(id))
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(e.into());
        }
        self.line.send_if_modified(|line| line.returned.remove(id));
        Ok(())
    }

    fn count_queued(&self, id: &str) {
        self.line
            .send_if_modified(|line| line.returned.insert(id.to_owned()));
    }

    fn count_return(&self, id: &str) {
        // An end or a later claim may have replaced the marker since the read.
        let generations = self.return_generations.lock().unwrap();
        if generations.get(id).is_none_or(|g| *g == self.generation)
            && self.return_marker(id).exists()
        {
            self.count_queued(id);
        }
    }

    fn still_queued(&self, row: &Value) -> bool {
        self.current(row) && row["status"] == "queued" && row["night_pending"].is_null()
    }

    // Shutdown sets stop before releasing the root. Hold the read guard
    // through removal so a late observer cannot unlink a successor's marker.
    fn retire_observed(&self, id: &str) -> Result<()> {
        let stopped = self.stop.borrow();
        if !*stopped {
            self.retire_return(id)?;
        }
        Ok(())
    }

    // The ordinary claim watch ends at quiesce. This watch only removes
    // waiters. Its initial value covers transfers since the preceding read.
    async fn watch_return(&self, h: &dyn Hub, id: &str) -> Result<()> {
        let mut changes = h.doc_watch(&key(id)).await?;
        while let Some(change) = changes.next().await {
            if !self.still_queued(&change?.value) {
                return self.retire_observed(id);
            }
        }
        bail!("queue return watch ended")
    }

    // Only the successor writes. Observers hold no place, never join
    // the drain and can drop a pending hub request at shutdown.
    fn follow_return(
        &self,
        h: Bus,
        id: String,
        check_for: ReturnCheck,
    ) -> tokio::task::JoinHandle<()> {
        let worker = self.clone();
        let restore = matches!(check_for, ReturnCheck::Restore);
        let mut stop = self.stop.subscribe();
        tokio::spawn(async move {
            let check = || async {
                let saved = if restore {
                    worker.requeue(h.as_ref(), &id, None).await?
                } else {
                    get(h.as_ref(), &id).await?
                };
                if !worker.still_queued(&saved.value) {
                    if matches!(check_for, ReturnCheck::PendingWrite)
                        && worker.current(&saved.value)
                        && saved.value["status"] == "running"
                    {
                        // The timed-out write may still commit.
                        return Ok(None);
                    }
                    worker.retire_observed(&id)?;
                    return Ok(Some(()));
                }
                if restore {
                    // Order dispatch with closure, never the slow hub write.
                    let _intake = worker.intake.lock().await;
                    if !*worker.quiet.borrow() {
                        worker.dispatch(id.clone());
                        return Ok(Some(()));
                    }
                }
                if !matches!(check_for, ReturnCheck::Registration) {
                    worker.count_return(&id);
                }
                worker.watch_return(h.as_ref(), &id).await?;
                Ok(Some(()))
            };
            let follow = async {
                if !matches!(check().await, Ok(Some(()))) {
                    let clock = h.clock();
                    let start = clock.now();
                    retry_on_clock(clock, start, &id, std::future::pending(), check).await;
                }
            };
            tokio::select! {
                biased;
                _ = stop.wait_for(|s| *s) => {}
                () = follow => {}
            }
        })
    }

    async fn requeue(&self, h: &dyn Hub, id: &str, cancel: Option<&Cancel>) -> Result<Doc> {
        // One compare-and-set per attempt, even under continuous contention.
        // A later attempt retires the marker before writing "running".
        let mut d = get(h, id).await?;
        if d.value["status"] == "running"
            && self.current(&d.value)
            && !cancel.is_some_and(Cancel::is_cancelled)
            && self.return_marker(id).try_exists()?
        {
            d.value["status"] = "queued".into();
            line::clear_for_requeue(&mut d.value);
            d.value.as_object_mut().unwrap().remove("taking");
            d.revision = h.doc_update(&d.name, d.value.clone(), d.revision).await?;
        }
        Ok(d)
    }

    /// Keep the task and place until partial files are gone. A concurrent
    /// cancellation or terminal write must never be undone by a hand-over.
    async fn give_back(
        &self,
        h: Bus,
        id: &str,
        dir: std::path::PathBuf,
        cancel: &Cancel,
    ) -> Result<()> {
        let (lane, run) = (self.lane.clone(), id.to_owned());
        let marker = self.return_marker(id);
        let generations = self.return_generations.clone();
        let generation = self.generation;
        tokio::task::spawn_blocking(move || -> Result<()> {
            lane.clear_scratch(Some(&run));
            crate::lane::cleanup::task(&dir)?;
            // Leave proof for the next lock holder that no step ran, even
            // if the hub never answers or the update loses its reply.
            let mut generations = generations.lock().unwrap();
            std::fs::rename(lane.cfg.root.join("index").join(&run), marker)?;
            generations.insert(run, generation);
            Ok(())
        })
        .await??;
        let clock = h.clock();
        let until = clock.now() + chrono::Duration::seconds(5);
        let attempts = async {
            for _ in 0..2 {
                let result = self.requeue(h.as_ref(), id, Some(cancel)).await;
                let retry = result.as_ref().is_err_and(|e| {
                    matches!(
                        e.downcast_ref::<HubError>(),
                        Some(HubError::Unreachable { .. } | HubError::Conflict { .. })
                    )
                });
                if !retry {
                    return result;
                }
            }
            self.requeue(h.as_ref(), id, Some(cancel)).await
        };
        let result = tokio::select! {
            biased;
            () = clock.until(until) => Err(anyhow::anyhow!("queue return timed out")),
            result = attempts => result,
        };
        let saved = match result {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(%id, %e, "leaving queue return for the next tester");
                let check = ReturnCheck::PendingWrite;
                drop(self.follow_return(h, id.to_owned(), check));
                return Ok(());
            }
        };
        if !self.current(&saved.value) {
            self.retire_return(id)?;
            return Ok(());
        }
        if saved.value["status"] == "running" && cancel.is_cancelled() {
            bail!("ended");
        }
        if saved.value["status"] == "queued" {
            self.count_return(id);
        } else if !pending(&saved.value) {
            self.retire_return(id)?;
        }
        Ok(())
    }

    async fn finish_empty(
        &self,
        h: Bus,
        r: &Value,
        b: &Value,
        (cancel, begun): (&Cancel, &AtomicBool),
        (steps, revision): (Vec<crate::build::StepSummary>, Option<u64>),
        held: &mut beside::Held,
    ) -> Result<()> {
        let id = field(r, "id")?;
        replaced::check(h.as_ref(), r, b).await?;
        // It starts no command, so the fence of the launcher is nothing to it.
        self.check_task(h.as_ref(), r, cancel).await?;
        begun.store(true, Ordering::Relaxed);
        if let Some(d) = self.begin(h.as_ref(), id, None).await? {
            let mut summary: Summary = serde_json::from_value(d.value)?;
            summary.status = BuildStatus::Pass;
            summary.recipe_rev = revision;
            summary.total_steps = Some(steps.len() as u32);
            summary.steps = steps;
            self.finish_job(h, id, Ok(summary), held.take()).await;
        }
        Ok(())
    }

    /// A queued run starts: its record says so, and then its event. `None`
    /// when something else took the run on, or ended it.
    async fn begin(
        &self,
        h: &dyn Hub,
        id: &str,
        turn: Option<&mut line::Turn>,
    ) -> Result<Option<Doc>> {
        // The start is written at a revision that a closure from now on changes first.
        let row = get(h, id).await?.value;
        if row["status"] == "queued"
            && self.current(&row)
            && self.placement(h, &row).await?.is_some()
        {
            ensure!(closing::stays_open(h, &row).await?, "ended");
        }
        let mut started = false;
        let mut result = amend(h, id, |r| {
            let waits = self.current(r) && r["status"] == "queued";
            ensure!(!waits || (r["closed"] != true && !ends::asked(r)), "ended");
            started = waits && !*self.quiet.borrow();
            if started {
                line::clear(r);
                r["status"] = "running".into();
                r["starting"] = true.into();
                r["started_at"] = utc_stamp(h.clock().now()).into();
            }
            Ok(started)
        })
        .await;
        // A lost reply need not mean the run is still queued. Only count
        // confirmed returns, never an error going to finish_job.
        if started && result.as_ref().is_err_and(unreachable) {
            let readback = match get(h, id).await {
                Err(e) if unreachable(&e) => get(h, id).await,
                other => other,
            };
            match readback {
                Ok(d) if d.value["status"] == "queued" && !*self.quiet.borrow() => {}
                Ok(d) => {
                    started = d.value["status"] == "running" && self.current(&d.value);
                    result = Ok(d);
                }
                Err(e) => result = Err(e),
            }
        }
        let queued = result
            .as_ref()
            .is_ok_and(|d| self.current(&d.value) && d.value["status"] == "queued");
        if let Some(turn) = turn {
            turn.queued = queued;
        } else if queued && *self.quiet.borrow() {
            // Reusing a leader's result takes no Turn. A stop during
            // the read leaves this run for the next holder.
            self.count_queued(id);
        }
        let d = result?;
        if !started {
            return Ok(None);
        }
        // A fetch handed back to the queue already announced this run.
        if d.value["sent_start"] == true {
            return Ok(Some(d));
        }
        publish::started(h, &d.value).await?;
        let d = advance(h, id, self.claim(), |r| r["sent_start"] = true.into()).await?;
        Ok(Some(d))
    }

    // A failed write or release is not a new test outcome. Retry the same
    // result until the final record has committed and publication succeeds.
    async fn finish_job(&self, h: Bus, id: &str, result: Result<Summary>, held: beside::Held) {
        self.note_ended(&held);
        if let Some(result) = self.try_finish(h.as_ref(), id, result).await {
            self.retry_held(h, id.into(), Recovery::Finish(result), held);
        }
    }
    /// The result again if it is still to be saved or sent.
    async fn try_finish(
        &self,
        h: &dyn Hub,
        id: &str,
        result: Result<Summary>,
    ) -> Option<Box<Result<Summary>>> {
        if self.finish(h, id, &result).await.is_err()
            && let Err(e) = self.finish(h, id, &result).await
        {
            tracing::warn!(%id,%e,"publication needs recovery");
            return Some(Box::new(result));
        }
        None
    }
    async fn check_open(&self, h: &dyn Hub, r: &Value, cancel: &Cancel) -> Result<()> {
        loop {
            self.check_task(h, r, cancel).await?;
            #[cfg(unix)]
            match self.lane.launcher.recheck() {
                Ok(()) => return Ok(()),
                Err(_) if self.lane.launcher.why() == Some(Why::Pending) => {
                    let mut changes = self.lane.launcher.fenced.changes();
                    if self.lane.launcher.why() != Some(Why::Pending) {
                        continue;
                    }
                    let clock = h.clock();
                    tokio::select! {
                        biased;
                        () = cancelled(cancel) => bail!("ended"),
                        _ = changes.changed() => {}
                        () = beside::pause(clock.as_ref()) => {}
                    }
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
            #[cfg(windows)]
            return Ok(self.lane.launcher.recheck()?);
        }
    }
    async fn check_task(&self, h: &dyn Hub, r: &Value, cancel: &Cancel) -> Result<()> {
        if let Some(t) = task(r) {
            ensure!(!closing::is_closed(h, &t).await?, "ended");
            // After the tombstone: once that is lifted, the gate run has its mark.
            in_force::check_gate(h, r).await?;
        }
        ensure!(!cancel.is_cancelled(), "ended");
        Ok(())
    }

    async fn finish(&self, h: &dyn Hub, id: &str, result: &Result<Summary>) -> Result<()> {
        // The first outcome committed stands. A write that lost to another
        // outcome publishes that one; one that lost to a flag is tried again.
        while !self.conclude(h, id, result).await? {}
        self.complete(h, id).await
    }

    /// Whether the run now has an outcome, this one or an earlier one.
    async fn conclude(&self, h: &dyn Hub, id: &str, result: &Result<Summary>) -> Result<bool> {
        let d = get(h, id).await?;
        let mut r = d.value;
        // Only its owner knows how a run ended.
        if !pending(&r) || !self.current(&r) {
            return Ok(true);
        }
        // What it tested can be replaced since it was read, also while the tester was down.
        let replaced = match result {
            Ok(s) if matches!(s.status, BuildStatus::Pass | BuildStatus::Fail) => {
                let from = json!(s.reused.as_ref().map(|reused| &reused.from));
                let other = if kept::handed(h, &r).await? {
                    self.kept_error(h, &r, s).await?
                } else if self.placement(h, &r).await?.is_some() {
                    self.claim_ready(h, &r).await?
                } else {
                    None
                };
                match other {
                    None => in_force::why(h, &r, &from).await?,
                    why => why,
                }
            }
            _ => None,
        };
        let replaced = replaced.map(anyhow::Error::msg);
        // Up to the write: what another tester of this host decides comes before or after it.
        let _fence = self.fence_run(&r).await?;
        // Order a pending outcome against the coordinator's tombstone.
        // A restarted or retrying run may no longer have a cancellation hook.
        let (_guard, was_closed) = if let Some(t) = task(&r) {
            let guard = self.intake.lock().await;
            (Some(guard), closing::is_closed(h, &t).await?)
        } else {
            (None, false)
        };
        let stop = cancel::reason(h, &r).await?;
        let cancelled = r["closed"] == true
            || stop.is_some()
            || ends::asked(&r)
            || was_closed
            || self
                .active
                .lock()
                .unwrap()
                .get(id)
                .is_some_and(|(c, _)| c.is_cancelled());
        // What it waited for is no reason of its end.
        line::clear_finished(&mut r);
        let ended = anyhow::anyhow!("ended");
        let void = match cancelled {
            true => Some(&ended),
            false => replaced.as_ref(),
        };
        let result = if let Some(why) = void {
            if let Ok(summary) = result {
                let bounded = self
                    .lane
                    .with_roots(|roots| crate::summary::shared(summary, roots));
                r["tests"] = json!(bounded.tests);
                r["steps"] = json!(bounded.steps);
                r["errors"] = json!(bounded.errors);
                r["errors_total"] = json!(bounded.errors_total);
            }
            Err(why)
        } else {
            result.as_ref()
        };
        match result {
            Ok(s) => {
                let bounded = self
                    .lane
                    .with_roots(|roots| crate::summary::shared(s, roots));
                let mut summary = serde_json::to_value(&bounded)?;
                summary["tests"] = json!(bounded.tests);
                for k in [
                    "steps",
                    "status",
                    "wall_ms",
                    "tests",
                    "errors_total",
                    "errors",
                    "warnings",
                    "warnings_total",
                    "total_steps",
                    "reused",
                    "reason",
                    "recipe_rev",
                    "not_run_cause",
                ] {
                    if let Some(v) = summary.get(k) {
                        r[k] = v.clone()
                    }
                }
                if s.status == BuildStatus::Fail {
                    r["kept"] = true.into()
                }
                if s.not_run_cause == Some(NotRunCause::InvalidRequest)
                    && let Some(why) = &s.reason
                {
                    r["reason"] = self.refusal(&r, why)?.into()
                } else if !judged(&r) {
                    r["reason"] = self
                        .shared(
                            &bounded
                                .not_run_reason()
                                .unwrap_or_else(|| "tests could not run".into()),
                            240,
                        )
                        .into()
                }
                if plan::fixed::is(&r)
                    && let Err(e) = plan::fixed::settle(&mut r, &bounded)
                {
                    not_run(&mut r, &e.to_string(), None);
                }
            }
            Err(e) => {
                let (error, cause) = self.logged(e);
                tracing::warn!(%id, %error, %cause, "run ends without a result");
                // The error itself tells the cause, not what is left to share.
                let whole = e.to_string();
                let refused = e.downcast_ref::<crate::driver::NoPlan>();
                let refused = refused.is_some_and(|e| e.invalid);
                let reason = match refused {
                    true => self.refusal(&r, &whole)?,
                    false => self.shared(&crate::recipe::told(e), 240),
                };
                let cause = match whole.as_str() {
                    _ if refused => Some("invalid-request"),
                    "ended" | "tester restarted" => Some("ended"),
                    "no tester for this platform" => Some("no-tester"),
                    _ => None,
                };
                not_run(&mut r, stop.as_deref().unwrap_or(&reason), cause);
            }
        }
        r["ended_at"] = utc_stamp(h.clock().now()).into();
        fit_result(&mut r)?;
        match h.doc_update(&d.name, r, d.revision).await {
            Ok(_) => Ok(true),
            Err(HubError::Conflict { .. }) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    async fn complete(&self, h: &dyn Hub, id: &str) -> Result<()> {
        // Its own tester sends it.
        if self.is_beside(id) {
            return Ok(());
        }
        // Closure and recovery can complete the same run at the same time.
        let r = get(h, id).await?.value;
        if pending(&r) || !self.owns(&r) {
            return Ok(());
        }
        if let Err(e) = self.retire_return(id) {
            tracing::warn!(%id, %e, "could not retire queue return");
        }
        if r["published"] != true && r["taking"] == true {
            if let Err(e) = self.lane.launcher.recheck() {
                bail!("retaining claim, {e}");
            }
            if r["freed"] != true && task(&r).is_some() {
                publish::mark(h, id, "freed").await?;
            }
        }
        // A transfer clears taking, but a previous attempt here can
        // still have output even if the final attempt never took a directory.
        let prune = Self::disposable(&r);
        let diagnostic = r["status"] != "pass";
        if r["published"] != true {
            announce(self, h, r).await?;
        } else {
            // One from before hgl-ai#7289 leaves it.
            self.forget_end(h, id).await?;
        }
        if prune {
            // A job can publish from inside its own active registration.
            // Defer removal until its last local copy and live lock are gone.
            let bus = self.serving.lock().unwrap().clone();
            if let Some(bus) = bus
                && self.active.lock().unwrap().contains_key(id)
            {
                self.schedule_cleanup(&bus, id);
            } else {
                self.retire_output(id, diagnostic).await?;
            }
        }
        Ok(())
    }

    fn disposable(r: &Value) -> bool {
        task(r).is_none()
            && (r["status"] == "pass"
                || (lane::shared(r)
                    && matches!(
                        r["status"].as_str(),
                        Some("not-run" | "stopped" | "skipped")
                    )))
    }

    async fn rescan_output(&self, h: &Bus) -> Result<()> {
        let held = self.root_cleanup.clone().lock_owned().await;
        let root = self.lane.cfg.root.clone();
        let ids = tokio::task::spawn_blocking(move || {
            let _held = held;
            lane::unmarked_runs(&root)
        })
        .await??;
        for id in ids {
            self.schedule_cleanup(h, &id);
        }
        Ok(())
    }

    async fn retire_output(&self, id: &str, diagnostic: bool) -> Result<()> {
        let held = self.root_cleanup.clone().lock_owned().await;
        self.lane.launcher.check()?;
        let root = self.lane.cfg.root.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let _held = held;
            if lane::unmarked(&root, &id)? {
                if diagnostic {
                    lane::retire_copy(&root, &id)?;
                } else {
                    lane::age_out(&root, &id)?;
                }
            }
            Ok(())
        })
        .await?
    }
    fn former(&self, r: &Value) -> bool {
        !self.owns(r)
            && r["claims"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| self.owns(row)))
    }

    /// A run outside a task that another host took over and settled. Its result is sent,
    /// so what an earlier attempt left here is no longer evidence.
    fn superseded(&self, r: &Value) -> bool {
        self.former(r) && Self::disposable(r) && r["published"] == true
    }

    /// Whether this host still runs such a run, or has output of it that cannot age out.
    fn left_behind(&self, r: &Value) -> bool {
        self.superseded(r)
            && field(r, "id").is_ok_and(|id| {
                self.active.lock().unwrap().contains_key(id)
                    // A failed probe needs the same retry job as missing markers.
                    || lane::unmarked(&self.lane.cfg.root, id).unwrap_or(true)
            })
    }

    // Keep one retry loop per run across watch reconnects. A failed removal
    // or a job still draining must not hold up discovery of unrelated claims.
    fn schedule_cleanup(&self, h: &Bus, id: &str) {
        let mut jobs = self.cleanups.lock().unwrap();
        if *self.stop.borrow() {
            return;
        }
        if let Some(cleanup) = jobs.get(id) {
            // A closure can arrive after the startup read found the task open.
            cleanup.changed.send_replace(());
            return;
        }
        let worker = self.clone();
        let h = h.clone();
        let id = id.to_owned();
        let key = id.clone();
        let (changed, mut updates) = tokio::sync::watch::channel(());
        let job = tokio::spawn(async move {
            loop {
                updates.mark_unchanged();
                worker.clean_with_retry(h.as_ref(), &id).await;
                // Check and unregister under the same lock as scheduling.
                let mut jobs = worker.cleanups.lock().unwrap();
                if !updates.has_changed().unwrap_or(false) {
                    jobs.remove(&id);
                    return;
                }
            }
        });
        jobs.insert(key, Cleanup { job, changed });
    }

    async fn clean_with_retry(&self, h: &dyn Hub, id: &str) {
        let attempt = || async {
            if let Some(row) = h.doc_get(&key(id)).await? {
                ensure!(row.value["id"] == id, "run key mismatch");
                self.clean_output(h, &row.value).await?;
            }
            Ok(Some(()))
        };
        if let Err(e) = attempt().await {
            tracing::warn!(%id, %e, "published or former run needs cleanup");
            let clock = h.clock();
            let start = clock.now();
            retry_on_clock(clock, start, id, std::future::pending(), attempt).await;
        }
    }

    // A closed run stays closed even after another assignment of its task.
    // Only its own directory and index belong to the former attempt.
    async fn clean_output(&self, h: &dyn Hub, r: &Value) -> Result<()> {
        // Tried again until that tester lets the run go.
        self.check_not_beside(field(r, "id")?)?;
        if self.former(r)
            && let Some(t) = task(r)
            && (r["gone"] == true
                || r["closed"] == true
                || closing::is_closed(h, &t).await?
                // The peer may never mark the retry of a closed gate: its row is its own.
                || in_force::closed_before(h, r).await?)
        {
            let id = field(r, "id")?;
            self.stop_local(id).await;
            let name = t.to_string();
            self.remove_local(t, vec![id.into()]).await?;
            self.intake.lock().await.forget(&name, id);
        } else if self.superseded(r) {
            let id = field(r, "id")?.to_owned();
            self.stop_local(&id).await;
            self.retire_output(&id, r["status"] != "pass").await?;
        } else if self.owns(r) && r["published"] == true && Self::disposable(r) {
            let id = field(r, "id")?;
            let active = self.active.lock().unwrap().get(id).cloned();
            if let Some((_, mut done)) = active {
                let _ = done.wait_for(|v| *v).await;
            }
            self.retire_output(id, r["status"] != "pass").await?;
        }
        Ok(())
    }

    async fn remove_local(&self, task: Value, ids: Vec<String>) -> Result<()> {
        let held = self.root_cleanup.clone().lock_owned().await;
        self.lane.launcher.check()?;
        let lane = self.lane.clone();
        tokio::task::spawn_blocking(move || {
            let _held = held;
            lane.remove(&task, &ids)
        })
        .await?
    }

    async fn stop_local(&self, id: &str) {
        let active = self.active.lock().unwrap().get(id).cloned();
        if let Some((cancel, mut done)) = active {
            cancel.cancel();
            let _ = done.wait_for(|v| *v).await;
        }
    }

    async fn end(&self, h: &dyn Hub, id: &str) -> Result<Doc> {
        if self.is_beside(id) {
            let d = get(h, id).await?;
            ensure!(self.owns(&d.value), "only the owner can end a run");
            if pending(&d.value) {
                self.check_not_beside(id)?;
            }
            return Ok(d);
        }
        // A late dispatch (including a restored fetch) cannot pass the
        // start check between this lookup and the terminal write.
        let _ending = self.ending.get(id.into()).acquire_owned().await?;
        self.stop_local(id).await;
        let d = get(h, id).await?;
        ensure!(self.owns(&d.value), "only the owner can end a run");
        if pending(&d.value) {
            self.for_run(&d.value)
                .finish(h, id, &Err(anyhow::anyhow!("ended")))
                .await?;
            return get(h, id).await;
        }
        Ok(d)
    }
    /// `gone`: this tester acts for the one of `old`.
    async fn fresh(&self, h: Bus, m: &Message, old: &Value, gone: bool) -> Result<Value> {
        ensure!(
            judged(old) && old["kind"] == "release",
            "no verdict to replace{}",
            match judged(old) {
                true => ": ask for named tests again with `hgl-ai test run`".into(),
                false => past(old),
            }
        );
        let read_leader = || get(h.as_ref(), work(old));
        let id = next_id(m, "fresh");
        // Wait for an earlier create of this ID before taking intake.
        // Once we have intake, no new create can pass its reservation
        // check until the replacement is reserved or abandoned.
        let (mut intake, mut leader) = retry_unreachable(h.as_ref(), work(old), || async {
            let _queue = self.queues.get(id.clone()).acquire_owned().await?;
            let guard = self.intake.lock().await;
            Ok((guard, read_leader().await?))
        })
        .await?;
        while leader.value["replaced"].is_null() {
            ensure!(
                !intake.reserved.contains(&id) && h.doc_get(&key(&id)).await?.is_none(),
                "replacement id taken"
            );
            let mut r = plan::repeat(h.as_ref(), &self.lane.cfg.host, &id, old);
            r["replaces"] = leader.value["id"].clone();
            self.date_ready(h.as_ref(), &mut r).await?;
            Self::check_submission(&r)?;
            leader.value["replaced"] = json!({"by":id,"override":m.env.id});
            leader.value["replacement"] = r;
            ensure!(
                serde_json::to_vec(&leader.value)?.len() <= hgl_ai_kit::hub::nats::MAX_DOC_BYTES,
                "replacement exceeds hub document limit"
            );
            // This write invalidates the verdict and commits the frozen
            // successor together. The kit must never record a refusal
            // just because the subsequent create needs another attempt.
            if let Err(e) = h
                .doc_update(&leader.name, leader.value.clone(), leader.revision)
                .await
            {
                // The kit records even a refusal for replay. Keep this id
                // reserved, but let unrelated intake proceed while we wait
                // for a definitive read of the leader.
                intake.reserved.insert(id.clone());
                drop(intake);
                // An unchanged read can race a delayed update. Fence that
                // revision with its original value before freeing the id.
                let expected = leader.revision;
                let resolve = || async {
                    let mut current = read_leader().await?;
                    ensure!(current.revision >= expected, "stale replacement read");
                    if matches!(e, HubError::Unreachable { .. }) && current.revision == expected {
                        match h
                            .doc_update(&current.name, current.value.clone(), expected)
                            .await
                        {
                            Ok(rev) => current.revision = rev,
                            Err(HubError::Conflict { .. }) => {
                                current = read_leader().await?;
                                ensure!(current.revision > expected, "stale replacement read");
                            }
                            Err(error) => return Err(error.into()),
                        }
                    }
                    Ok::<_, anyhow::Error>(current)
                };
                leader = match resolve().await {
                    Ok(current) => current,
                    Err(read) => {
                        tracing::warn!(%id, %e, %read, "replacement commit uncertain");
                        let clock = h.clock();
                        let start = clock.now();
                        retry_on_clock(clock, start, &id, std::future::pending(), || async {
                            resolve().await.map(Some)
                        })
                        .await
                    }
                };
                // What won can be the tester of `old`, back again.
                let still = match gone && leader.value["replaced"].is_null() {
                    true => {
                        let look = || self.acts_for(h.as_ref(), old, "fresh");
                        retry_unreachable(h.as_ref(), &id, look).await
                    }
                    false => Ok(gone),
                };
                intake = self.intake.lock().await;
                intake.reserved.remove(&id);
                // A flag written in between is no reason to refuse.
                if leader.value["replaced"].is_null() && !matches!(e, HubError::Conflict { .. }) {
                    return Err(e.into());
                }
                still?;
            }
        }
        ensure!(
            leader.value["replaced"]["override"] == m.env.id,
            "already replaced by {0}: name that run, and see `hgl-ai test status {0}`",
            leader.value["replaced"]["by"].as_str().unwrap_or("another")
        );
        let run = leader.value["replacement"].take();
        let id = field(&run, "id")?.to_owned();
        if intake.reserved.insert(id.clone()) {
            drop(intake);
            self.submit_replacement(h, &id, run).await;
        }
        Ok(json!({"id":id}))
    }

    async fn way(&self, h: Bus, m: &Message, ov: &Override) -> Result<Changed> {
        let id = field(&m.body["item"], "id")?;
        let way = ov.way.as_str();
        if way == "end"
            && let Some(cancel) = self.findings.lock().unwrap().get(id)
        {
            cancel.cancel();
            return Ok(Changed {
                after: Some(json!({"id":id,"ended":true})),
                ..Default::default()
            });
        }
        let (d, done, gone) = retry_unreachable(h.as_ref(), id, || async {
            let d = self.named(h.as_ref(), id, way).await?;
            if way == "fresh" {
                kept::allow_repeat(h.as_ref(), &d.value).await?;
            }
            // Its own tester can be back since, and the kit may have no record of it.
            if gone::committed(h.as_ref(), &d.value, &m.env.id, way).await? {
                return Ok((d, true, false));
            }
            let gone = self.acts_for(h.as_ref(), &d.value, way).await?;
            Ok((d, false, gone))
        })
        .await?;
        let before = retry_unreachable(h.as_ref(), id, || {
            override_before(h.as_ref(), &m.env.id, &d.value)
        })
        .await?;
        let mut change = Changed {
            before: Some(before),
            ..Changed::default()
        };
        match way {
            "end" => {
                let ended = retry_unreachable(h.as_ref(), id, || async {
                    match gone || done {
                        true => self.end_of_gone(h.as_ref(), id, &m.env.id).await,
                        false => self.end(h.as_ref(), id).await,
                    }
                })
                .await?;
                // One that was applied left the run without a result, so
                // its redelivery never comes here with one.
                ensure!(
                    !judged(&ended.value),
                    "run already has a result{}",
                    past(&ended.value)
                );
                change.revision = Some(ended.revision.0);
                change.after = Some(ended.value)
            }
            "fresh" => {
                if !done {
                    self.check_repeat(h.as_ref(), &d.value).await?;
                }
                ensure!(
                    !gone || self.lane.here.runs(&d.value),
                    "tester {} does not run these artifacts: name one that does with --host",
                    self.lane.cfg.host
                );
                change.after = Some(self.fresh(h, m, &d.value, gone).await?);
                change.set_aside.push("reuse".into());
            }
            _ => bail!("unknown override"),
        }
        Ok(change)
    }
    /// A run for a role names it from its start to its end. So the builder's
    /// record must show that role's request first: without one there is no
    /// run, and nobody is told of any.
    async fn check_asked(
        &self,
        h: &dyn Hub,
        r: &Value,
        asker: &crate::asker::Asker,
    ) -> Result<bool> {
        let name = format!("{}{}", lane::BUILDS, field(r, "build")?);
        // One read for each delivery. The kit gives the event again after an
        // unreachable hub, and takes requests until then.
        let doc = h.doc_get(&name).await?;
        let doc = doc.context("unknown build").map_err(refusal)?;
        if let Some(why) = self.lane.judge_build(&name, &doc.value) {
            return Err(Refusal(why).into());
        }
        crate::asker::check_build_with_asker(r, &doc.value, Some(asker)).map_err(refusal)?;
        let placed = plan::placed_ready(r, &doc.value);
        if placed {
            lane::check_ready_build(r, &doc.value).map_err(refusal)?;
        }
        Ok(placed)
    }
    async fn handle(&self, h: &dyn Hub, m: &Message) -> Result<()> {
        let b = &m.body;
        match m.env.kind.as_str() {
            "evt.builder.built" if m.env.v == plan::fixed::BUILT => {
                if b["status"] == "pass" {
                    self.take_main(h, m).await?;
                }
            }
            "evt.builder.built"
                if b["compile_only"].is_null()
                    && b["status"] == "pass"
                    && b["test"].is_object() =>
            {
                self.automatic(h, b, &m.env.id, m.env.time, m.env.about.as_ref())
                    .await?;
            }
            "evt.scheduler.tick" if b["schedule"] == "nightly" => {
                self.plan_night(h, m).await?;
            }
            "evt.coordinator.decision" if closing::gives_work(m) => {
                if let Some(t) = closing::decided(m) {
                    let _fence = self.fence(&t).await?;
                    closing::open_again(h, &t, m.place.seq).await?;
                }
            }
            "evt.coordinator.decision"
                if b["state"] == "applied"
                    && matches!(b["action"].as_str(), Some("landed" | "closed")) =>
            {
                let t = closing::decided(m).context("no task")?;
                let fence = self.fence(&t).await?;
                let Some(mut lock) = self.intake_for_close(h, &t, m.place.seq).await? else {
                    return Ok(());
                };
                let name = t.to_string();
                let ids: Vec<_> = lock
                    .by_task
                    .as_ref()
                    .and_then(|index| index.get(&name))
                    .into_iter()
                    .flatten()
                    .cloned()
                    .collect();
                // Fence every launch before publishing closure. Do not wait
                // for any child or release while holding intake.
                let hooks: Vec<_> = {
                    let active = self.active.lock().unwrap();
                    ids.iter()
                        .filter_map(|id| active.get(id).map(|(c, _)| c.begin_cancel()))
                        .collect()
                };
                // One that an earlier tester still has is marked first, so that no result is
                // saved and no step starts there after the closure. That tester then ends it.
                // The rest follows once it is let go (`settle_former`), which reads the
                // tombstone after it leaves this set.
                let (beside, ids): (Vec<_>, Vec<_>) =
                    ids.into_iter().partition(|id| self.is_beside(id));
                let close = async {
                    for id in &beside {
                        self.close_beside(h, id).await?;
                    }
                    self.close_task(h, &t, m.place.seq).await
                };
                let tombstone = close.await;
                if tombstone.is_ok() {
                    lock.creating.remove(&name);
                }
                drop(lock);
                drop(fence);
                for hook in hooks {
                    hook();
                }
                tombstone?;
                let mut owned = Vec::new();
                for id in &ids {
                    self.stop_local(id).await;
                    if !self.owns(&get(h, id).await?.value) {
                        continue;
                    }
                    let d = self.end(h, id).await?;
                    owned.push(id.clone());
                    if d.value["taking"] == true
                        && d.value["freed"] != true
                        && d.value["published"] != true
                    {
                        self.complete(h, id).await?;
                    }
                }
                self.retire(h, t, ids, owned).await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// The task `t` is over: remove the output of its runs `ids`, all of which have ended.
    /// This tester has the records of `owned`.
    async fn retire(
        &self,
        h: &dyn Hub,
        t: Value,
        ids: Vec<String>,
        owned: Vec<String>,
    ) -> Result<()> {
        // Before the output goes: once the task is open again, this alone tells a
        // run of its former life from one that has no output yet.
        for id in &owned {
            publish::mark(h, id, "closed").await?;
        }
        if ids.is_empty() {
            return Ok(());
        }
        let name = t.to_string();
        self.remove_local(t, ids.clone()).await?;
        for id in owned {
            amend(h, &id, |r| {
                r["gone"] = true.into();
                r["kept"] = false.into();
                Ok(true)
            })
            .await?;
        }
        let mut intake = self.intake.lock().await;
        for id in ids {
            intake.forget(&name, &id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::examples::{Examples, example, message};
    use hgl_ai_kit::testing::player::{Player, UnitToml};

    #[tokio::test(start_paused = true)]
    async fn admission_derives_the_asker_once_before_binding_or_queueing() {
        use crate::asker::DERIVATIONS;

        let examples = Examples::new();
        let p = Player::new(&examples.roots()).unwrap();
        let h = p.connect("tester");
        let dir = tempfile::tempdir().unwrap();
        let cfg = serde_json::from_value(json!({"host":"test-a","root":dir.path()})).unwrap();
        let w = Worker::new(Lane::new(cfg).unwrap());
        let build = example(&p, "doc.builder.build.v2", "ready-worker.json");
        p.connect("builder")
            .doc_create(
                &format!("{}{}", lane::BUILDS, field(&build, "id").unwrap()),
                build.clone(),
            )
            .await
            .unwrap();
        let built = message(&example(&p, "evt.builder.built.v2", "ready-worker.json"));
        DERIVATIONS.with(|count| count.set(0));
        w.handle(h.as_ref(), &built).await.unwrap();
        assert_eq!(DERIVATIONS.with(|count| count.get()), 1);

        let direct = example(&p, "doc.tester.run.v2", "direct-topic.json");
        let mut ask = message(&direct["asked"]["request"]);
        ask.env.until = Some(h.clock().now() + chrono::Duration::seconds(60));
        let binding = format!("doc.tester.request.{}", ask.env.id);
        let cut = crate::cut::Cut::new(h.clone());
        let _held = cut.hold_create_reply(&binding);
        let mut writes = h.doc_watch(&binding).await.unwrap();
        DERIVATIONS.with(|count| count.set(0));
        tokio::select! {
            reply = w.request(cut.as_ref(), &ask) => panic!("request finished early: {reply:?}"),
            doc = writes.next() => assert_eq!(doc.unwrap().unwrap().value["id"], ask.body["id"]),
        }
        assert_eq!(DERIVATIONS.with(|count| count.get()), 1);
    }

    /// hgl-ai#7431
    #[test]
    fn a_refusal_whose_rest_cannot_be_saved_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = serde_json::from_value(json!({"host":"test-a","root":dir.path()})).unwrap();
        let w = Worker::new(Lane::new(cfg).unwrap());
        // The run has no directory for a log.
        let r = json!({"id":"20261218-181500-6e7f80"});
        assert_eq!(w.refusal(&r, "no step a").unwrap(), "no step a");
        let why = format!("no step {}", "a, ".repeat(RUN_LIMIT / 3));
        let told = w.refusal(&r, &why).unwrap();
        assert!(told.starts_with("no step a, a, "));
        assert!(told.ends_with("…; the rest of the reason could not be saved"));
        assert!(told.len() <= reason_room(&r).unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_preserves_the_answer_to_an_already_submitted_retry() {
        for seconds_after_deadline in [-1, 1] {
            let examples = Examples::new();
            let p = Player::new(&examples.roots()).unwrap();
            let h = p.connect("tester");
            let dir = tempfile::tempdir().unwrap();
            let cfg = serde_json::from_value(json!({"host":"test-a","root":dir.path()})).unwrap();
            let w = Worker::new(Lane::new(cfg).unwrap());
            let mut old = example(&p, "doc.tester.run.v2", "ready-worker.json");
            old["status"] = "not-run".into();
            h.doc_create(&key(field(&old, "id").unwrap()), old.clone())
                .await
                .unwrap();
            let mut ask = message(&example(&p, "req.tester.again.v1", "coordinator.json"));
            ask.body["id"] = old["id"].clone();
            let deadline = h.clock().now() + chrono::Duration::seconds(60);
            ask.env.until = Some(deadline);
            let retry = next_id(&ask, "again");
            let name = key(&retry);
            let cut = crate::cut::Cut::new(h.clone());
            let _held = cut.hold_create_reply(&name);
            let mut writes = h.doc_watch(&name).await.unwrap();
            tokio::select! {
                reply = w.request(cut.as_ref(), &ask) => panic!("request finished early: {reply:?}"),
                doc = writes.next() => assert_eq!(doc.unwrap().unwrap().value["id"], retry),
            }

            let build = field(&old, "build").unwrap();
            let reason = format!("ended: replaced by {}", "a".repeat(40));
            p.connect("lander")
                .doc_create(
                    &format!("doc.lander.cancel.{build}"),
                    json!({"id":build,"reason":reason}),
                )
                .await
                .unwrap();
            let saved = h.doc_get(&name).await.unwrap().unwrap();
            let mut stopped = saved.value;
            stopped["status"] = "not-run".into();
            stopped["reason"] = reason.clone().into();
            let revision = h.doc_update(&name, stopped, saved.revision).await.unwrap();

            p.clock
                .set(deadline + chrono::Duration::seconds(seconds_after_deadline));
            let reply = w.request(h.as_ref(), &ask).await.unwrap();
            assert_eq!(reply.value, Some(json!({"id":retry})));
            assert!(reply.repeated);
            assert_eq!(h.doc_get(&name).await.unwrap().unwrap().revision, revision);

            ask.env.id = "fresh-coordinator-retry".into();
            ask.env.until = Some(h.clock().now() + chrono::Duration::seconds(60));
            assert_eq!(
                w.request(h.as_ref(), &ask).await.unwrap_err().to_string(),
                reason
            );
            assert_eq!(records(h.as_ref()).await.unwrap().len(), 2);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn competing_renewals_bind_one_retry_and_reject_a_different_ask() {
        let examples = Examples::new();
        let p = Player::new(&examples.roots()).unwrap();
        let hub = p.connect("tester");
        let root = tempfile::tempdir().unwrap();
        let cfg = serde_json::from_value(json!({"host":"test-a","root":root.path()})).unwrap();
        let w = Worker::new(Lane::new(cfg).unwrap());
        let first = message(&example(&p, "req.tester.again.v1", "coordinator.json"));
        let id = field(&first.body, "id").unwrap();
        let old = json!({"id":id,"host":"test-a","status":"not-run"});
        hub.doc_create(&key(id), old.clone()).await.unwrap();
        let mut renewed = first.clone();
        renewed.env.time += chrono::Duration::seconds(1);
        let winner = next_id(&first, "again");
        assert_ne!(winner, next_id(&renewed, "again"));
        let binding = format!("doc.tester.again.{}", first.env.id);
        let cut = crate::cut::Cut::new(hub.clone());
        let held = cut.hold_create_reply(&binding);
        let mut writes = hub.doc_watch(&binding).await.unwrap();
        let pending = w.request(cut.as_ref(), &first);
        tokio::pin!(pending);
        tokio::select! {
            result = &mut pending => panic!("first delivery finished early: {result:?}"),
            doc = writes.next() => assert_eq!(doc.unwrap().unwrap().value["id"], winner),
        }
        assert!(hub.doc_get(&key(&winner)).await.unwrap().is_none());
        let b = w.request(hub.as_ref(), &renewed).await.unwrap();
        assert_eq!(b.value, Some(json!({"id":winner})));
        assert!(!b.repeated);
        held.send(()).unwrap();
        let a = pending.await.unwrap();
        assert_eq!(a.value, b.value);
        assert!(a.repeated);
        assert_eq!(
            get(hub.as_ref(), &winner).await.unwrap().value["status"],
            "queued"
        );
        renewed.env.sender = "deploy".into();
        let err = w.request(hub.as_ref(), &renewed).await.unwrap_err();
        assert_eq!(err.to_string(), "request id names another retry");
        assert_eq!(records(hub.as_ref()).await.unwrap().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_outcome_write_retains_the_result_in_memory_and_across_restart() {
        use hgl_ai_kit::hub::nats::MAX_MESSAGE_BYTES;
        let examples = Examples::new();
        let manifest = UnitToml::load(&examples.manifest()).unwrap();
        for restart in [false, true] {
            let mut p = Player::new(&examples.roots()).unwrap();
            let hub = p.connect("tester");
            let ready = p
                .contracts
                .examples("doc.tester.run.v1")
                .unwrap()
                .0
                .into_iter()
                .find(|e| e.file.ends_with("ready-from-built.json"))
                .unwrap()
                .value;
            let id = field(&ready, "id").unwrap();
            let mut run = plan::repeat(hub.as_ref(), "test-a", id, &ready);
            run["status"] = "running".into();
            run["recipe_rev"] = ready["recipe_rev"].clone();
            run["taking"] = true.into();
            let dir = tempfile::tempdir().unwrap();
            let worker = || {
                let cfg =
                    serde_json::from_value(json!({"host":"test-a","root":dir.path()})).unwrap();
                Worker::new(Lane::new(cfg).unwrap())
            };
            let w = worker();
            let logs = w.lane.take(&run).unwrap();
            let mut summary: Summary = serde_json::from_value(ready.clone()).unwrap();
            if restart {
                summary.status = BuildStatus::Fail;
                summary.steps[0].status = StepStatus::Fail;
            }
            summary.steps[0].artifacts = (1..=1000)
                .flat_map(|n| {
                    (0..39).map(move |i| format!("artifacts/unit/{n}/0/suite-report-{i}.xml"))
                })
                .collect();
            assert!(serde_json::to_vec(&summary).unwrap().len() > MAX_MESSAGE_BYTES);
            crate::store::write_final(&logs, &summary).unwrap();
            hub.doc_create(&key(id), run).await.unwrap();
            p.hub.cut(&key(id), 0);
            if restart {
                assert!(w.finish(hub.as_ref(), id, &Ok(summary)).await.is_err());
                assert_eq!(
                    get(hub.as_ref(), id).await.unwrap().value["status"],
                    "running"
                );
                drop(w);
                worker().start(hub.clone()).await.unwrap();
            } else {
                w.finish_job(hub.clone(), id, Ok(summary), None).await;
            }
            let expected = if restart { "fail" } else { "pass" };
            let record = get(hub.as_ref(), id).await.unwrap().value;
            assert_eq!(record["status"], expected);
            assert_eq!(record["published"], true);
            assert!(serde_json::to_vec(&record).unwrap().len() < MAX_MESSAGE_BYTES);
            assert_eq!(
                crate::store::read_status(&logs).unwrap().steps[0]
                    .artifacts
                    .len(),
                39_000
            );
            let mut sent = Vec::new();
            for event in p.hub.stored() {
                assert!(event.bytes.len() <= MAX_MESSAGE_BYTES);
                let m = event.decode().unwrap();
                if m.env.kind != "evt.tester.run" {
                    assert_eq!(m.body["status"], expected);
                    sent.push(m.env.kind);
                }
            }
            assert_eq!(sent, ["evt.tester.verdict", "note.test"]);
            let errors = p.check_published(&manifest);
            assert!(errors.is_empty(), "{errors:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failed_worker_note_includes_only_redacted_failed_step_excerpts() {
        let examples = Examples::new();
        let mut p = Player::new(&examples.roots()).unwrap();
        let manifest = UnitToml::load(&examples.manifest()).unwrap();
        let hub = p.connect("tester");
        let mut run = example(&p, "doc.tester.run.v2", "ready-worker.json");
        run["status"] = "fail".into();
        run["steps"] = json!([
            {"name":"unit","status":"fail"},
            {"name":"check","status":"fail"},
            {"name":"missing","status":"fail"},
            {"name":"passed","status":"pass"}
        ]);
        run["tests"] = json!({
            "passed": 1, "failed": 3, "skipped": 0,
            "failures": [{"step":"unit","name":"assertion","message":"reader failure line",
                          "start":0,"end":19}]
        });
        let id = field(&run, "id").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cfg = serde_json::from_value(json!({"host":"test-a","root":dir.path()})).unwrap();
        let worker = Worker::new(Lane::new(cfg).unwrap());
        let logs = worker.lane.take(&run).unwrap();
        let checkout = if cfg!(windows) {
            "C:/srv/worker&scratch/work/artifacts/pack"
        } else {
            "/srv/worker&scratch/work/artifacts/pack"
        };
        std::fs::write(logs.join(crate::log::CHECKOUT_FILE), checkout).unwrap();
        let encoded = checkout.replace('&', "&amp;");
        // The source tail fits 64 KiB, but its masks expand beyond that limit.
        let output = format!(
            "{}assertion at {checkout}/src/lib.rs:42: password=TAIL_SENTINEL\nassertion at {checkout}/src/lib.rs:43\n<failure message=\"{encoded}/src/lib.rs:44\"/>\n",
            "token=x\n".repeat(8100),
        );
        std::fs::write(logs.join("unit.log"), output).unwrap();
        std::fs::write(
            logs.join("check.log"),
            format!(
                "{}second failed step\n",
                "verbose check output\n".repeat(1600)
            ),
        )
        .unwrap();
        std::fs::write(logs.join("passed.log"), "passing log").unwrap();
        let mut summary: Summary = serde_json::from_value(run.clone()).unwrap();
        for step in &mut summary.steps {
            step.log = Some(format!("{}.log", step.name));
        }
        crate::store::write_final(&logs, &summary).unwrap();
        hub.doc_create(&key(id), run.clone()).await.unwrap();
        worker.complete(hub.as_ref(), id).await.unwrap();

        let record = get(hub.as_ref(), id).await.unwrap().value;
        assert!(record.get("failure_logs").is_none());
        assert!(crate::store::read_status(&logs).is_some());
        let events: Vec<_> = p.hub.stored().iter().map(|s| s.decode().unwrap()).collect();
        let verdict = events
            .iter()
            .find(|m| m.env.kind == "evt.tester.verdict")
            .unwrap();
        assert!(verdict.body.get("failure_logs").is_none());
        let note = events.iter().find(|m| m.env.kind == "note.test").unwrap();
        let rows = note.body["failure_logs"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["step"], "unit");
        assert_eq!(rows[1]["step"], "check");
        let unit = rows[0]["text"].as_str().unwrap();
        let check = rows[1]["text"].as_str().unwrap();
        assert!(unit.starts_with("reader failure line\n"));
        assert!(unit.contains("assertion at src/lib.rs:43"));
        assert!(unit.contains("[redacted]"));
        assert!(!unit.contains("TAIL_SENTINEL"));
        assert!(unit.contains(r#"<failure message="src/lib.rs:44"/>"#));
        assert!(!unit.contains(checkout));
        assert!(!unit.contains(&encoded));
        assert!(check.ends_with("second failed step\n"));
        assert!(unit.len() + check.len() <= 24 * 1024);
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn encoded_size_limit_keeps_all_suite_outcomes() {
        let rows = (0..4000)
            .map(|i| {
                json!({"name":format!("suite-{i}"),"status":"skipped","selection":"unrelated",
                "reason":"x".repeat(300)})
            })
            .collect::<Vec<_>>();
        let mut run = json!({"steps":rows,"status":"fail"});
        assert!(serde_json::to_vec(&run).unwrap().len() > RUN_LIMIT);
        fit_result(&mut run).unwrap();
        assert!(serde_json::to_vec(&run).unwrap().len() <= RUN_LIMIT);
        assert_eq!(run["steps"].as_array().unwrap().len(), 4000);
        assert_eq!(
            run["steps"][3999],
            json!({"name":"suite-3999","status":"skipped","selection":"unrelated"})
        );
    }

    /// hgl-ai#4461: a restart reads them, and reserves by them.
    #[test]
    fn a_run_that_is_too_large_keeps_what_its_steps_were_measured_to_use() {
        let of = |rows: usize| {
            let row = |i| {
                json!({"name":format!("suite-{i}"),"status":"pass","jobs":4,
                    "peak_bytes":3u64 << 30,"reserved_bytes":4u64 << 30,"reason":"x".repeat(300)})
            };
            let mut run = json!({"id":"r01","repo":"demo","unit":"demo","purpose":"gate",
                "platform":"linux","arch":"x86_64","status":"pass",
                "steps":(0..rows).map(row).collect::<Vec<_>>()});
            assert!(serde_json::to_vec(&run).unwrap().len() > RUN_LIMIT);
            fit_result(&mut run).unwrap();
            assert_eq!(run["steps"].as_array().unwrap().len(), rows);
            run
        };
        let run = of(4000);
        let row = json!({"name":"suite-7","status":"pass","jobs":4,
            "peak_bytes":3u64 << 30,"reserved_bytes":4u64 << 30});
        assert_eq!(run["steps"][7], row);
        // The outcomes come first where not even these fit.
        let many = of(RUN_LIMIT / 70);
        assert_eq!(many["steps"][7], json!({"name":"suite-7","status":"pass"}));
        assert_eq!(many["status"], "pass");
    }

    #[test]
    fn compact_run_keeps_taken_keys_and_missing_reasons() {
        let resources = json!([
            {"name":"support","mode":"plain","status":"taken","key":"1".repeat(64)},
            {"name":"other","status":"missing","reason":"ambiguous"}
        ]);
        let mut run = json!({"status":"pass","steps":[{
            "name":"suite","status":"pass","resources":resources,
            "artifacts":["x".repeat(RUN_LIMIT)]
        }]});
        assert!(serde_json::to_vec(&run).unwrap().len() > RUN_LIMIT);
        fit_result(&mut run).unwrap();
        assert_eq!(run["status"], "pass");
        assert_eq!(run["steps"][0]["resources"], resources);
        assert!(run["steps"][0].get("artifacts").is_none());
    }

    #[test]
    fn compact_run_status_keeps_a_flaky_pass_visible() {
        let ended = "20261218T000000Z";
        let mut run = json!({
            "v":1, "id":"20261218-000000-001102", "repo":"demo", "unit":"demo",
            "host":"lab1", "platform":"linux", "executor":"local", "status":"pass",
            "started_at":ended, "ended_at":ended, "log_dir":"",
            "steps":[{
                "name":"suite", "status":"pass", "wall_ms":8000, "flaky":true,
                "first_attempt":{"exit":124, "wall_ms":5000, "log_bytes":0,
                    "errors":0, "warnings":0, "artifacts":[]},
                "reason":"x".repeat(RUN_LIMIT)
            }, {"name":"other", "status":"pass", "wall_ms":2000}]
        });
        let status = |row: &Value| {
            let summary = serde_json::from_value(row.clone()).unwrap();
            crate::render::status(row, &summary, None)
        };
        let full = status(&run);
        assert!(full.contains("flaky (suite@first failed exit 124 in 5.0s)"));
        fit_result(&mut run).unwrap();
        assert!(run.get("tests").is_none());
        let compact = status(&run);
        let suite = compact
            .lines()
            .find(|line| line.starts_with("  suite "))
            .unwrap();
        let other = compact
            .lines()
            .find(|line| line.starts_with("  other "))
            .unwrap();
        assert!(suite.ends_with("- flaky"), "{suite}");
        assert!(other.ends_with('-'), "{other}");
        let now = crate::parse_stamp(ended).unwrap();
        let groups = crate::flakes::rates(vec![run], now, |_| true).unwrap();
        let rate = groups["demo/demo"]
            .iter()
            .find(|rate| rate.step == "suite")
            .unwrap();
        assert_eq!((rate.flakes, rate.runs), (1, 1));
    }

    #[test]
    fn a_result_that_is_too_large_loses_output_before_rows() {
        let shown = format!("why{}\nlast", "\nx".repeat(5000));
        let failures = vec![json!({"step":"unit","name":"t","message":shown}); 200];
        let mut run = json!({"status":"fail","steps":[{"name":"unit","status":"fail","exit":101}],
            "tests":{"passed":0,"failed":200,"skipped":0,"failures":failures}});
        let steps = run["steps"].clone();
        fit_result(&mut run).unwrap();
        assert!(serde_json::to_vec(&run).unwrap().len() <= RUN_LIMIT);
        assert_eq!((&run["status"], &run["steps"]), (&json!("fail"), &steps));
        assert_eq!(run["tests"]["failures"].as_array().unwrap().len(), 200);
        let message = run["tests"]["failures"][199]["message"].as_str().unwrap();
        assert!(message.starts_with("why\nx\n") && message.ends_with("\nlast"));

        // Where the reasons come first, they stay, with a count of those that do.
        let mut fitted = |count: usize, message: &str| {
            let row = json!({"step":"unit","name":"t","message":message});
            run["tests"]["failures"] = json!(vec![row; count]);
            fit_result(&mut run).unwrap();
            let rows = run["tests"]["failures"].as_array().unwrap();
            (rows.len(), rows[0]["message"].as_str().unwrap().to_owned())
        };
        let blocks: String = (0..5000).map(|n| format!("error: e{n}\n")).collect();
        let closing = |n| {
            format!(
                "[reasons 5001, shown {n}; parser 1; block lines {}; output: LOG]",
                vec!["1"; n].join(",")
            )
        };
        let (rows, message) = fitted(200, &format!("why\n{blocks}{}", closing(5000)));
        let left = message.matches("error: ").count();
        assert!(rows == 200 && message.starts_with("why\nerror: e0\n"));
        assert!(message.ends_with(&closing(left)));
        // The line that names the log goes after all other output, and before a test does.
        let bare = format!("why\nerror: {}\n{}", "e".repeat(60), closing(1));
        let closed = "why\n[reasons 5001, shown 0; parser 1; block lines -; output: LOG]";
        assert_eq!(fitted(8_000, &bare), (8_000, closed.to_owned()));
        assert_eq!(fitted(18_000, &bare), (18_000, "why".to_owned()));

        // Without more output to lose, the first tests stay.
        let failures = vec![json!({"step":"unit","name":"n".repeat(300)}); 4000];
        run["tests"]["failures"] = json!(failures);
        fit_result(&mut run).unwrap();
        assert_eq!((&run["status"], &run["steps"]), (&json!("fail"), &steps));
        assert_eq!(run["tests"]["failures"].as_array().unwrap().len(), 20);
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn takeover_keeps_tree_claim_and_queued_work_until_cap_is_proven() {
        let examples = Examples::new();
        let p = Player::new(&examples.roots()).unwrap();
        let hub = p.connect("tester");
        let dir = tempfile::tempdir().unwrap();
        let cfg = serde_json::from_value(json!({"host":"test-a","root":dir.path()})).unwrap();
        let lane = Lane::new(cfg).unwrap();
        let records = lane.launcher.records().unwrap().clone();
        use crate::exec::record::{Container, Record};
        let held = records
            .create(Record {
                nonce: crate::exec::launch::new_nonce().unwrap(),
                what: "step".into(),
                owner: std::process::id(),
                container: Container::Cap {
                    pid: std::process::id(),
                    leader: u64::MAX,
                },
                roots: vec![],
                boot: None,
            })
            .unwrap();
        drop(held);
        let worker = Worker::new(lane);
        let running = "20261218-111111-111111";
        let queued = "20261218-111111-222222";
        for (id, status) in [(running, "running"), (queued, "queued")] {
            hub.doc_create(&key(id),json!({"id":id,"host":"test-a","repo":"demo","about":{"issue":12},"status":status,"taking":status=="running"})).await.unwrap();
        }
        assert!(worker.start(hub.clone()).await.is_err());
        assert_eq!(records.dead().unwrap().len(), 1);
        assert_eq!(
            get(hub.as_ref(), running).await.unwrap().value["status"],
            "running"
        );
        assert_eq!(
            get(hub.as_ref(), queued).await.unwrap().value["status"],
            "queued"
        );
        assert!(p.hub.stored().is_empty());
    }

    crate::integration_items!("src_service_tests.rs");

    #[tokio::test(start_paused = true)]
    async fn restart_finishes_only_missing_sends_and_ends_interrupted_runs() {
        let examples = Examples::new();
        let mut p = Player::new(&examples.roots()).unwrap();
        let manifest = UnitToml::load(&examples.manifest()).unwrap();
        let h = p.connect("tester");
        let mut ready = p
            .contracts
            .examples("doc.tester.run.v1")
            .unwrap()
            .0
            .into_iter()
            .find(|e| e.file.ends_with("ready-from-built.json"))
            .unwrap()
            .value;
        ready["sent_end"] = true.into();
        ready["sent_verdict"] = true.into();
        // A persistent send failure on an unrelated run must not abort startup.
        let mut broken = ready.clone();
        broken["id"] = "20261218-100000-aabbcc".into();
        broken["sent_verdict"] = false.into();
        p.hub.cut("evt.tester.verdict", 0);
        p.hub.cut("evt.tester.verdict", 0);
        h.doc_create(&key(field(&broken, "id").unwrap()), broken)
            .await
            .unwrap();
        h.doc_create(&key(field(&ready, "id").unwrap()), ready.clone())
            .await
            .unwrap();
        let id = "20261218-221010-eec111";
        let mut interrupted = plan::repeat(h.as_ref(), "test-a", id, &ready);
        interrupted["status"] = "running".into();
        h.doc_create(&key(id), interrupted).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            let cfg = serde_json::from_value(json!({"host":"test-a","root":dir.path()})).unwrap();
            let worker = Worker::new(Lane::new(cfg).unwrap());
            worker.start(h.clone()).await.unwrap();
            worker.shutdown().await;
        }
        let events: Vec<_> = p
            .hub
            .stored()
            .iter()
            .filter_map(|s| s.decode().ok())
            .collect();
        assert_eq!(events.len(), 2, "{events:?}");
        let note = events.iter().find(|e| e.env.kind == "note.test").unwrap();
        assert_eq!(
            note.env.about.as_ref().unwrap().ask.as_deref(),
            ready["asked"]["event"]["ask"].as_str()
        );
        let ended = events
            .iter()
            .find(|e| e.env.kind == "evt.tester.not_run")
            .unwrap();
        assert_eq!(ended.body["id"], id);
        assert_eq!(
            get(h.as_ref(), id).await.unwrap().value["status"],
            "not-run"
        );
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn built_event_refuses_artifacts_total_not_greater_than_artifacts() {
        let examples = Examples::new();
        let p = Player::new(&examples.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cfg = serde_json::from_value(json!({"host":"test-a","root":dir.path()})).unwrap();
        let tester = Tester::new(
            Contracts::open(&examples.roots()).unwrap(),
            Worker::new(Lane::with_method(cfg, crate::cap::Method::Rlimit).unwrap()),
        );
        let bad_summary: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/summary.v1.examples/reader-bad/artifacts-total-not-greater.json"
        ))
        .unwrap();
        let ok_summary: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/summary.v1.examples/ok/bounded-artifacts.json"
        ))
        .unwrap();
        let mut built = example(&p, "evt.builder.built.v2", "ready-worker.json");
        built["body"]["steps"] = ok_summary["steps"].clone();
        tester.check(&message(&built)).unwrap();

        built["body"]["steps"] = bad_summary["steps"].clone();
        assert!(tester.check(&message(&built)).is_err());
    }
}
