//! The builder service (BUILD-6, `hgl-ai builder run`): one lane per builder this host
//! runs (its own platform, and each remote it drives as a proxy). A lane takes `build`
//! jobs from its inbox `builder-<label>`, checks out the requested head in a job
//! directory of its own, runs the recipe, keeps the summary in `HGL_BUILD/run.<id>`,
//! sends the `receipt`, and removes the checkout. It advertises itself in
//! `HGL_HOSTS/builder.<label>` with its health, and honours `drain` and `retire`.
//!
//! Handover (hgl-ai#1122): on SIGHUP a lane takes no new job, gives the label's hub lease
//! and host lock to the incoming builder, finishes its running builds (stopping them at
//! the deadline) and ends. The incoming one waits for the lock, leaves the outgoing one's
//! runs, job directories and cache slots alone ([`crate::live`]), and takes at most
//! `concurrency` minus the outgoing one's running builds.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::DateTime;
use hgl_ai_bus::power::{ActiveBuild, PowerEvent, Presence, ServiceRecord};
use hgl_ai_bus::upgrade::fired;
use hgl_ai_bus::{Bus, BusTickSource, Delivery, LeaseTiming, TickClock, TickSubscriber, UtcClock};
use hgl_ai_proto::build::{
    BuildJob, BuildStatus, BuilderRecord, QUEUE_WINDOW, QueueTime, RemoteBoot, RestartWindow,
    SlotUse, StepStatus, Summary, verdict_platform,
};
use hgl_ai_proto::timer::{SCHEDULE_BUILDER_PROBE, SCHEDULE_BUILDER_SWEEP};
use hgl_ai_proto::{Kind, Seat, utc_now_stamp};
use tokio::sync::{Notify, mpsc, watch};

use crate::cache::{Cache, Lease};
use crate::driver::{self, Meta, Options};
use crate::exec::{
    Cancel, CargoPaths, Checkout, Executor, HostError, Prep, Probe, Unremoved, Workspace, ssh,
};
use crate::live::{self, Live};
use crate::orphan;
use crate::preflight;
use crate::store;

mod heartbeat;
mod ownership;
mod publication;
mod queue;
use ownership::lane_loop;
#[cfg(test)]
use publication::{hub_settle, settle};
mod receipts;
use receipts::Settlement;

/// Added to a gate build's step time limits to bound its `running` verdict.
const RUNNING_MARGIN: Duration = Duration::from_secs(15 * 60);

fn running_budget(plan: &[&crate::recipe::Step]) -> Duration {
    driver::plan_budget(plan) + RUNNING_MARGIN
}

/// Verdict keys the hub wrote longer ago than this are swept (the notes' history and a
/// day).
const VERDICT_KEEP_DAYS: i64 = 15;
/// How often a lane writes its record and checks its gate.
pub const HEARTBEAT: Duration = Duration::from_secs(30);
const KEEPALIVE: Duration = Duration::from_secs(60);
/// Builds' log directories kept per lane.
pub const LOGS_KEPT: usize = 100;
const TAKEOVER_BACKOFF_MAX: Duration = Duration::from_secs(300);
const MAINTENANCE_SCHEDULES: [&str; 2] = [SCHEDULE_BUILDER_SWEEP, SCHEDULE_BUILDER_PROBE];

/// Clock driving lease refresh cadence and unconfirmed-refresh expiry.
/// Production uses [`WallLeaseClock`]; tests may inject a controlled clock.
#[doc(hidden)]
pub trait LeaseClock: Send + Sync {
    fn now(&self) -> Duration;
    fn sleep_for(
        &self,
        d: Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    fn timeout_refresh<'a>(
        &'a self,
        d: Duration,
        fut: std::pin::Pin<
            Box<dyn std::future::Future<Output = hgl_ai_bus::Result<()>> + Send + 'a>,
        >,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Option<hgl_ai_bus::Result<()>>> + Send + 'a>,
    >;
}

type BoxFut<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
type TimeoutRefreshFn = for<'a> fn(
    Duration,
    BoxFut<'a, hgl_ai_bus::Result<()>>,
) -> BoxFut<'a, Option<hgl_ai_bus::Result<()>>>;

struct FnLeaseClock {
    origin: tokio::time::Instant,
    sleep: fn(Duration) -> BoxFut<'static, ()>,
    timeout: TimeoutRefreshFn,
}

impl LeaseClock for FnLeaseClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }

    fn sleep_for(&self, d: Duration) -> BoxFut<'_, ()> {
        (self.sleep)(d)
    }

    fn timeout_refresh<'a>(
        &'a self,
        d: Duration,
        fut: BoxFut<'a, hgl_ai_bus::Result<()>>,
    ) -> BoxFut<'a, Option<hgl_ai_bus::Result<()>>> {
        (self.timeout)(d, fut)
    }
}

struct TakeoverRetry {
    next: Option<tokio::time::Instant>,
    delay: Duration,
}

impl TakeoverRetry {
    fn new(heartbeat: Duration) -> Self {
        Self {
            next: None,
            delay: heartbeat.min(TAKEOVER_BACKOFF_MAX),
        }
    }

    fn ready(&self, now: tokio::time::Instant) -> bool {
        self.next.is_none_or(|next| now >= next)
    }

    fn failed(&mut self, now: tokio::time::Instant) -> Duration {
        let delay = self.delay;
        self.next = Some(now + delay);
        self.delay = (delay * 2).min(TAKEOVER_BACKOFF_MAX);
        delay
    }
}

/// Whether a lane takes jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Active,
    Draining,
    Retired,
}

impl Gate {
    pub fn as_str(self) -> &'static str {
        match self {
            Gate::Active => "active",
            Gate::Draining => "draining",
            Gate::Retired => "retired",
        }
    }
}

/// `HGL_LOCKS/builder.<label>`: held by the one process that serves the builder.
pub fn lease_key(label: &str) -> String {
    format!("builder.{label}")
}

/// `HGL_STATE/builder.<label>`: `drain` or `retire` a builder (empty: active).
pub fn gate_key(label: &str) -> String {
    format!("builder.{label}")
}

/// One builder.
pub struct Lane {
    pub label: String,
    pub inbox: Seat,
    pub exec: Arc<dyn Executor>,
    pub slots: u32,
    /// The host label of the proxy, for a remote.
    pub proxy: Option<String>,
    pub conn: Option<Arc<ssh::Conn>>,
    pub kick: Option<Arc<Notify>>,
    /// Local directory of this lane's build logs.
    pub logs: PathBuf,
    snapshot_root: Option<PathBuf>,
    busy: AtomicU32,
    /// First job given a slot, before its worker can race another worker.
    #[cfg(feature = "integration-tests")]
    pub first_dispatch: std::sync::OnceLock<String>,
    #[cfg(feature = "integration-tests")]
    pub observed: watch::Sender<LaneEvents>,
    #[cfg(feature = "integration-tests")]
    pub renew_held: AtomicBool,
    /// The cleanup of leftover job directories and cache slots ran once; no job is taken
    /// before. One that failed is retried each heartbeat beside the jobs (hgl-ai#1250).
    swept: AtomicBool,
    /// The leftovers are gone: no more cleanup passes.
    cleaned: AtomicBool,
    /// Why the last cleanup pass failed, for the record.
    leftovers: Mutex<Option<String>>,
    /// A remote waiting to establish ownership cannot serve builds even if SSH answers.
    takeover_failure: Mutex<Option<String>>,
    gate: Mutex<Gate>,
    restart_schedule: Option<hgl_ai_config::builder::RestartSchedule>,
    restart_clock: Arc<dyn TickClock>,
    lease_clock: Option<Arc<dyn LeaseClock>>,
    probe: Mutex<Probe>,
    /// Workspaces whose cleanup waits for the remote to come back.
    stale: Mutex<Vec<Stale>>,
    /// One stale cleanup pass at a time.
    stale_pass: tokio::sync::Mutex<()>,
    /// Job directories of builds running now; no cleanup touches them.
    live: Mutex<std::collections::BTreeSet<String>>,
    cargo_cache: Option<Arc<Cache>>,
    step_pool: Option<Arc<driver::admission::Host>>,
    /// This host's id (`<data_dir>/host-id`), in the lease's holder.
    pub host_id: String,
    restarts: std::sync::OnceLock<hgl_ai_proto::build::BuilderRestarts>,
    sleep_grace: Option<i64>,
    main_node: Option<(String, bool)>,
    power_claim: std::sync::OnceLock<hgl_ai_bus::power::Claim>,
    power_id: String,
    power_writer: tokio::sync::Mutex<()>,
    power_awake: AtomicBool,
    active_jobs: Mutex<Vec<ActiveBuild>>,
    /// The runs of this lane's builder processes on this host (hgl-ai#1122).
    pub runs: Arc<Live>,
    foreground: Option<orphan::Foreground>,
    turn_timeout: Duration,
    /// The outgoing builder process still running jobs of this lane: its PID and jobs.
    outgoing: Mutex<Option<(u32, u32)>>,
    /// This process handed the lane over: it takes no job and writes no record.
    handed_over: AtomicBool,
    /// Incoming remote lane waiting for in-flight builds under an adopted same-host
    /// handover marker to drain before promoting to its own lease marker (hgl-ai#779, #1122).
    promoting: AtomicBool,
    /// Serializes remote owner marker promotion (write lock) against active builds (read
    /// lock) so `set_owner` + `take_over` never overlaps a build that already left
    /// `inbox.fetch` (hgl-ai#779, #1122).
    owner_gate: Arc<tokio::sync::RwLock<()>>,
    /// The handover deadline passed: builds stopped now end `stopped`, not queued again.
    expired: AtomicBool,
    /// How long the last [`QUEUE_WINDOW`] jobs waited to start, in milliseconds, oldest first.
    queue: Mutex<std::collections::VecDeque<u64>>,
    /// The jobs it accepted and has not started, and why (hgl-ai#1530).
    waiting: Mutex<Option<hgl_ai_proto::build::WaitingJobs>>,
    /// The most jobs it holds accepted and not started ([`HELD_MAX`]); past it, it pulls
    /// only to recover an older job outstanding elsewhere.
    held_max: std::sync::atomic::AtomicUsize,
    /// How long a job handed back at the held limit stays away ([`RETURN_DELAY`]).
    return_delay: Mutex<Duration>,
    /// The most jobs it has held and handed back at once (hgl-ai#1530): what its bound
    /// is checked against.
    high_water: Mutex<(usize, usize)>,
    /// Identical jobs share one execution (BUILD-26, hgl-ai#1662).
    admission: crate::admit::Policy,
    /// Completed admission passes in [`lane_loop`]: advances after each pass records
    /// queue state or dispatches a held job.
    admission_passes: watch::Sender<u64>,
}

/// Test barriers at the points where the lane has pulled a delivery,
/// dispatched a build, or stopped pulling. Each lane has its own history.
#[cfg(feature = "integration-tests")]
#[derive(Default, Clone)]
pub struct LaneEvents {
    pub deliveries: Vec<u64>,
    pub dispatched: Vec<String>,
    pub high_water: (usize, usize),
    pub drained: bool,
    pub swept: bool,
}

impl Lane {
    #[cfg(feature = "integration-tests")]
    pub async fn step_blocked(&self) {
        self.step_pool.as_ref().unwrap().blocked.notified().await;
    }

    /// How this lane runs a build's steps, and why when serial (hgl-ai#2364).
    pub fn step_mode(&self) -> String {
        match self.step_pool.as_deref() {
            None => "serial steps (no memory pool)".into(),
            Some(pool) => pool.mode(),
        }
    }

    /// Read the step pool's figures again whenever `file`, the configuration this
    /// builder was started with, changes (hgl-ai#3066).
    pub fn follow_figures(&self, file: &Path) {
        if let Some(pool) = &self.step_pool {
            pool.follow(file);
        }
    }

    /// Reports run one at a time, each reading the mode under the lock, so the
    /// last report is never older than the last change.
    #[cfg(target_os = "macos")]
    pub fn report_step_mode(&self, report: impl Fn(&str) + Send + Sync + 'static) {
        let report = Arc::new(Mutex::new(report));
        // Installed at startup before any build can reach the watchdog.
        (report.lock().unwrap_or_else(|e| e.into_inner()))(&self.step_mode());
        if let Some(pool) = &self.step_pool {
            let weak = Arc::downgrade(pool);
            let _ = pool.on_mode.set(Arc::new(move || {
                if let Some(pool) = weak.upgrade() {
                    let report = report.lock().unwrap_or_else(|e| e.into_inner());
                    report(&pool.mode())
                }
            }));
        }
    }

    pub fn new(
        label: String,
        inbox: Seat,
        exec: Arc<dyn Executor>,
        slots: u32,
        logs: PathBuf,
    ) -> Lane {
        Lane {
            label,
            inbox,
            exec,
            slots,
            proxy: None,
            conn: None,
            kick: None,
            busy: AtomicU32::new(0),
            #[cfg(feature = "integration-tests")]
            first_dispatch: Default::default(),
            #[cfg(feature = "integration-tests")]
            observed: watch::channel(LaneEvents::default()).0,
            #[cfg(feature = "integration-tests")]
            renew_held: AtomicBool::new(false),
            swept: AtomicBool::new(false),
            cleaned: AtomicBool::new(false),
            leftovers: Mutex::new(None),
            takeover_failure: Mutex::new(None),
            gate: Mutex::new(Gate::Active),
            restart_schedule: None,
            restart_clock: Arc::new(UtcClock),
            lease_clock: None,
            probe: Mutex::new(Probe::default()),
            stale: Mutex::new(Vec::new()),
            stale_pass: tokio::sync::Mutex::new(()),
            live: Mutex::new(std::collections::BTreeSet::new()),
            cargo_cache: None,
            step_pool: None,
            host_id: String::new(),
            sleep_grace: None,
            main_node: None,
            power_claim: Default::default(),
            power_id: hgl_ai_bus::holder::random_id(),
            power_writer: Default::default(),
            restarts: Default::default(),
            power_awake: AtomicBool::new(true),
            active_jobs: Default::default(),
            runs: Live::new(&logs),
            foreground: None,
            turn_timeout: hgl_ai_config::Config::new(String::new()).turn_timeout(),
            outgoing: Mutex::new(None),
            handed_over: AtomicBool::new(false),
            promoting: AtomicBool::new(false),
            owner_gate: Arc::new(tokio::sync::RwLock::new(())),
            expired: AtomicBool::new(false),
            queue: Mutex::new(std::collections::VecDeque::new()),
            waiting: Mutex::new(None),
            held_max: std::sync::atomic::AtomicUsize::new(HELD_MAX),
            return_delay: Mutex::new(RETURN_DELAY),
            high_water: Mutex::new((0, 0)),
            admission: crate::admit::Policy::default(),
            admission_passes: watch::channel(0).0,
            logs,
            snapshot_root: None,
        }
    }

    /// Admission settings (BUILD-26); [`Lane::new`] takes the `[builder]` defaults.
    pub fn with_admission(mut self, policy: crate::admit::Policy) -> Self {
        self.admission = policy;
        self
    }

    pub fn with_snapshots(mut self, root: PathBuf) -> Self {
        self.snapshot_root = Some(root);
        self
    }

    /// Publish this lane's captured work. Full wake confirms the exact builder acquisition.
    pub async fn power_event(
        &self,
        bus: &Bus,
        event: PowerEvent,
    ) -> hgl_ai_bus::Result<hgl_ai_proto::Power> {
        if self.handed_over.load(Ordering::SeqCst) {
            // The incoming builder holds the presence now; this one only finishes.
            return Ok(hgl_ai_proto::Power::Awake);
        }
        if let Some((host, portable)) = &self.main_node {
            bus.main_event(
                host,
                *portable,
                &self.power_id,
                event,
                chrono::Utc::now().timestamp(),
            )
            .await?;
        }
        let Some(grace_secs) = self.sleep_grace else {
            return Ok(hgl_ai_proto::Power::Awake);
        };
        let _writer = self.power_writer.lock().await;
        let claim = self
            .power_claim
            .get()
            .ok_or_else(|| hgl_ai_bus::BusError::LeaseLost {
                name: lease_key(&self.label),
            })?;
        let next = Presence {
            member: ServiceRecord::Builder(Box::new(self.record())),
            claims: vec![claim.clone()],
            grace_secs,
            power: Default::default(),
            released: false,
            recovery: None,
            jobs: self
                .active_jobs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        };
        let result = bus.power_event(&self.power_id, next, event).await;
        self.power_awake
            .store(result.as_ref().is_ok_and(|p| p.awake()), Ordering::SeqCst);
        result
    }

    async fn awake(&self, bus: &Bus) -> bool {
        self.power_event(bus, PowerEvent::Heartbeat)
            .await
            .is_ok_and(|p| p.awake())
    }

    /// A build stopped at a step boundary waits there through a short sleep.
    async fn await_wake(&self, bus: &Bus, cancel: &Cancel) -> bool {
        if self.sleep_grace.is_none() {
            return true;
        }
        while !cancel.is_cancelled() {
            match self.power_event(bus, PowerEvent::Heartbeat).await {
                Ok(p) if p.awake() => return true,
                Err(hgl_ai_bus::BusError::LeaseLost { .. }) => break,
                _ => tokio::time::sleep(Duration::from_millis(500)).await,
            }
        }
        false
    }

    fn with_power(mut self, grace: Option<i64>, cfg: &hgl_ai_config::Config) -> Self {
        self.sleep_grace = grace;
        self.turn_timeout = cfg.turn_timeout();
        self.main_node = cfg
            .node_policy()
            .main_node
            .then(|| (cfg.host.clone(), cfg.power.portable));
        self
    }

    pub fn with_host_id(mut self, id: String) -> Lane {
        self.host_id = id;
        self
    }

    fn with_cargo_cache(mut self, index_root: &std::path::Path, gib: u32) -> Lane {
        let key = format!("{}.{}", self.label, self.exec.platform());
        self.cargo_cache = Some(Arc::new(Cache::new(index_root, key, gib)));
        self
    }

    /// A lane for a remote driven over `conn` by the proxy `proxy`.
    pub fn remote(mut self, proxy: &str, conn: Arc<ssh::Conn>, kick: Arc<Notify>) -> Lane {
        self.proxy = Some(proxy.to_string());
        self.conn = Some(conn);
        self.kick = Some(kick);
        self
    }

    pub fn reachable(&self) -> bool {
        self.conn.as_ref().is_none_or(|c| c.is_reachable())
    }

    /// Supply the wall clock used for this remote's scheduled drain.
    pub fn set_restart_clock(&mut self, clock: impl TickClock + 'static) {
        self.restart_clock = Arc::new(clock);
    }

    /// Supply the clock used for this lane's lease refresh and unconfirmed-refresh deadline.
    #[doc(hidden)]
    pub fn set_lease_clock(&mut self, clock: Arc<dyn LeaseClock>) {
        self.lease_clock = Some(clock);
    }

    fn gate(&self) -> Gate {
        let boot = self.conn.as_ref().and_then(|conn| conn.reachable_boot());
        let window = self.restart_window(boot);
        self.effective_gate(window)
    }

    fn effective_gate(&self, window: Option<RestartWindow>) -> Gate {
        match *self.gate.lock().unwrap_or_else(|e| e.into_inner()) {
            Gate::Active if window.is_some() => Gate::Draining,
            gate => gate,
        }
    }

    fn restart_window(&self, boot: Option<RemoteBoot>) -> Option<RestartWindow> {
        let schedule = self.restart_schedule.as_ref()?;
        let now = DateTime::from_timestamp(self.restart_clock.now_secs(), 0)?;
        schedule.window(now, boot.map(|boot| boot.at))
    }

    fn busy(&self) -> u32 {
        self.busy.load(Ordering::SeqCst)
    }

    /// The outgoing builder process of this lane, while one runs jobs: PID and jobs.
    pub fn outgoing(&self) -> Option<(u32, u32)> {
        *self.outgoing.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reread the outgoing builder's runs; once it has none, never again (it takes no
    /// new job). `force` reads even when none was seen (at the lane's start).
    fn refresh_outgoing(&self, force: bool) {
        if !force && self.outgoing().is_none() {
            return;
        }
        let seen = match self.runs.others() {
            Ok(o) => o.outgoing(),
            Err(e) => {
                tracing::warn!(builder = %self.label, "reading the running builds of this host: {e}");
                return;
            }
        };
        let mut g = self.outgoing.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_some() && seen.is_none() {
            tracing::info!(builder = %self.label, "the outgoing builder finished its builds");
        }
        *g = seen;
    }

    fn step_fence(&self) -> Option<&str> {
        self.step_pool.as_ref()?.fence.get().map(String::as_str)
    }

    /// Called by the inbox owner under the label lock. An older outgoing
    /// daemon can reclaim a dead peer's decimal ledger without checking
    /// profile records. Verify that it has no builds left before starting
    /// any profiled work. It cannot take new jobs after yielding the lock.
    fn step_pause(&self) -> Option<String> {
        if let Some(reason) = self.step_fence() {
            return Some(reason.to_owned());
        }
        let pool = self.step_pool.as_ref()?;
        if let Some(reason) = pool.cleanup_pending() {
            return Some(reason);
        }
        // A serial pool can pass its probe while an accepted build has not yet
        // latched serial: wait for the outgoing daemon whenever it can profile.
        if !pool.profiles {
            return None;
        }
        // The cached outgoing count can be empty after a failed first scan.
        match self.runs.others() {
            Ok(others) => others.outgoing().map(|(pid, jobs)| {
                format!(
                    "waiting for {jobs} builds by outgoing PID {pid} before starting profiled steps"
                )
            }),
            Err(e) => Some(format!("cannot verify outgoing builder drain: {e}")),
        }
    }

    /// Builds running for this lane on this host: this process's and the outgoing one's.
    fn load(&self) -> u32 {
        self.busy() + self.outgoing().map_or(0, |(_, jobs)| jobs)
    }

    /// Why this lane starts no job now (hgl-ai#1530); `None`: it can start one.
    fn waiting_for(&self) -> Option<String> {
        let outgoing = self.outgoing();
        let gate = self.gate();
        let why = if !self.power_awake.load(Ordering::SeqCst) {
            "the builder is asleep".to_string()
        } else if gate != Gate::Active {
            format!("the builder is {}", gate.as_str())
        } else if !self.reachable() {
            "the builder is unreachable".to_string()
        } else if self.promoting.load(Ordering::SeqCst) {
            match self.busy() {
                0 => "remote takeover pending".to_string(),
                n => format!("remote takeover pending: {n} running builds finish first"),
            }
        } else if !self.swept.load(Ordering::SeqCst) {
            "cleaning up leftover job directories first".to_string()
        } else if self.load() >= self.slots {
            let busy = format!("{}/{} slots busy", self.load(), self.slots);
            match outgoing {
                Some((pid, jobs)) => format!("{busy}, {jobs} by outgoing PID {pid}"),
                None => busy,
            }
        } else {
            return None;
        };
        Some(why)
    }

    /// The most jobs it has held, and handed back, at once since it started.
    pub fn queue_high_water(&self) -> (usize, usize) {
        *self.high_water.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Observe completed admission passes in [`lane_loop`].
    pub fn admission_passes(&self) -> watch::Receiver<u64> {
        self.admission_passes.subscribe()
    }

    fn note_admission_pass(&self) {
        self.admission_passes.send_modify(|n| *n += 1);
    }

    /// Hold at most `n` jobs accepted and not started (at least one).
    pub fn set_held_max(&self, n: usize) {
        self.held_max.store(n.max(1), Ordering::SeqCst);
    }

    /// Keep a job handed back at the held limit away for `d` (tests: one that stays away).
    pub fn set_return_delay(&self, d: Duration) {
        *self.return_delay.lock().unwrap_or_else(|e| e.into_inner()) = d;
    }

    /// What the record says of the jobs accepted and not started.
    fn set_waiting(&self, jobs: usize, why: Option<&str>) {
        let w = (jobs > 0).then(|| hgl_ai_proto::build::WaitingJobs {
            jobs: u32::try_from(jobs).unwrap_or(u32::MAX),
            reason: why.unwrap_or("starting").to_owned(),
        });
        *self.waiting.lock().unwrap_or_else(|e| e.into_inner()) = w;
    }

    /// Count a job that waited `ms` to start in the queue time its record shows.
    fn note_queue(&self, ms: u64) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= QUEUE_WINDOW {
            q.pop_front();
        }
        q.push_back(ms);
    }

    fn queue_time(&self) -> Option<QueueTime> {
        let q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        QueueTime::of(&q.iter().copied().collect::<Vec<_>>())
    }

    pub fn set_service_restarts(&self, restarts: hgl_ai_proto::build::BuilderRestarts) {
        let _ = self.restarts.set(restarts);
    }

    pub fn record(&self) -> BuilderRecord {
        let probe = self.probe.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let pending = self
            .step_pool
            .as_ref()
            .and_then(|pool| pool.cleanup_pending())
            .or_else(|| {
                self.takeover_failure
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            });
        let (connected, transport_reason, remote_boot) = self
            .conn
            .as_ref()
            .map_or((true, None, None), |conn| conn.health_snapshot());
        // Another outage within the same window can be a second restart.
        let restart_window = self.restart_window(remote_boot.filter(|_| connected));
        // A promotion waiting for the builds it runs under the adopted marker leaves the
        // lane reachable and busy, not down, and not ready for a new job (hgl-ai#1712).
        let promoting = self.promoting.load(Ordering::SeqCst);
        let ready = self.conn.is_none()
            || (self.swept.load(Ordering::SeqCst) && (!promoting || self.busy() > 0));
        let mut sdks: BTreeSet<_> = self.exec.sdk_names().into_iter().collect();
        // Admission also considers configured keys. Suppress a broken local
        // cache here as well as in the on-demand capabilities.
        if self.exec.kind() == "local" && probe.hgraph_sdks.is_none() && sdks.remove("hgraph-sdks")
        {
            sdks.remove("hgraph-deps");
        }
        BuilderRecord {
            running_version: env!("CARGO_PKG_VERSION").into(),
            running_commit: hgl_ai_bus::upgrade::BUILD_COMMIT.map(String::from),
            started_at: hgl_ai_bus::upgrade::started_at().into(),
            pid: Some(std::process::id()),
            projected_bases: true,
            measurement_jobs: true,
            recipe_schema: Some(crate::preflight::RECIPE_SCHEMA),
            power: Default::default(),
            label: self.label.clone(),
            inbox: self.inbox.clone(),
            platform: self.exec.platform(),
            arch: if self.conn.is_none() {
                std::env::consts::ARCH.to_string()
            } else {
                String::new()
            },
            image_digest: self.exec.image_digest().map(str::to_owned),
            executor: self.exec.kind().to_string(),
            proxy: self.proxy.clone(),
            reachable: connected && ready && pending.is_none(),
            reason: if let Some(why) = pending {
                Some(why)
            } else if !connected {
                transport_reason
            } else if !ready {
                Some("remote takeover pending".into())
            } else {
                self.leftovers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            },
            remote_boot,
            restart_window,
            // Older clients also select only active lanes for unlabelled builds.
            state: match self.effective_gate(restart_window) {
                Gate::Active if self.exec.image_digest().is_some() => "comparison",
                gate => gate.as_str(),
            }
            .to_string(),
            slots: self.slots,
            busy: self.load(),
            queue: self.queue_time(),
            change_slots: self
                .cargo_cache
                .as_ref()
                .map(|cache| cache.change_slots())
                .unwrap_or_default(),
            free_gb: probe.free_gb,
            toolchains: probe.toolchains,
            missing_toolchains: probe.missing_toolchains,
            sdks: Some(sdks),
            provisions: if probe
                .hgraph_sdks
                .as_ref()
                .is_some_and(|sdk| sdk.can_provision)
            {
                ["hgraph-sdks".to_owned(), "hgraph-deps".to_owned()].into()
            } else {
                BTreeSet::new()
            },
            hgraph_sdk_tags: probe
                .hgraph_sdks
                .map(|sdk| sdk.commits.into_keys().collect()),
            updated_at: utc_now_stamp(),
            restarts: self.restarts.get().cloned(),
            outgoing: self
                .outgoing()
                .map(|(pid, jobs)| hgl_ai_proto::build::OutgoingBuilder { pid, jobs }),
            waiting: self
                .waiting
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            takeover_pending: promoting,
            step_mode: self.conn.is_none().then(|| match &self.step_pool {
                Some(pool) => format!("{}; figures: {}", pool.mode(), pool.figures()),
                None => self.step_mode(),
            }),
        }
    }
}

/// Configured tools keep their versions. Recipe tools only need a PATH lookup, so
/// activating a recipe does not run its tool names as commands in the builder service.
fn probe_tools(
    exec: &dyn Executor,
    configured: &[String],
    required: BTreeSet<String>,
) -> Result<Probe, HostError> {
    let mut probe = exec.probe(configured)?;
    let tools: BTreeSet<_> = configured.iter().chain(&required).collect();
    for tool in tools {
        if probe.toolchains.contains_key(tool) {
            continue;
        }
        match exec.has_tool(tool) {
            Ok(true) => {
                probe.toolchains.insert(tool.clone(), "on PATH".into());
            }
            Ok(false) => {
                probe.missing_toolchains.insert(tool.clone());
            }
            Err(_) => {}
        }
    }
    Ok(probe)
}

/// What the service needs besides its lanes.
#[derive(Clone)]
pub struct Settings {
    pub author: hgl_ai_config::CommitIdentity,
    /// Clone URL of a repository.
    pub clone_url: Arc<dyn Fn(&str) -> String + Send + Sync>,
    pub toolchains: Vec<String>,
    pub heartbeat: Duration,
    /// Why the startup probe was denied (BUILD-15). With a denial no lane starts
    /// ([`require_builder_role`], BUILD-16).
    pub verdict_write_denial: Option<String>,
    /// Asks GitHub whether a pull request is merged or closed, so its verdict keys may go;
    /// `None`: they go only by age.
    pub pr_ended: Option<store::PrEnded>,
    /// Started as the incoming builder of a handover (its service manager's): wait for the
    /// outgoing process to give up a label's host lock instead of refusing to start.
    pub wait_for_outgoing: bool,
    /// By default allow both attempts of the longest step ([`handover_timeout`]).
    pub handover_timeout: Option<Duration>,
}

/// Run the lanes until `shutdown` turns true; then cancel running builds (their remote
/// trees killed, job directories removed, jobs returned to the inbox), close the remote
/// connections and remove the records.
pub async fn serve(
    bus: Arc<Bus>,
    lanes: Vec<Arc<Lane>>,
    settings: Settings,
    shutdown: watch::Receiver<bool>,
) -> Result<(), ServiceError> {
    let (_never, handover) = watch::channel(false);
    let (_never_drain, drain) = watch::channel(false);
    serve_with(bus, lanes, settings, shutdown, handover, drain).await
}

/// [`serve`], and hand the lanes over when `handover` turns true (SIGHUP, hgl-ai#1122):
/// take no new job, give each label to the incoming builder, finish the running builds by
/// the deadline, and return `Ok`.
pub async fn serve_with_handover(
    bus: Arc<Bus>,
    lanes: Vec<Arc<Lane>>,
    settings: Settings,
    shutdown: watch::Receiver<bool>,
    handover: watch::Receiver<bool>,
) -> Result<(), ServiceError> {
    let (_never, drain) = watch::channel(false);
    serve_with(bus, lanes, settings, shutdown, handover, drain).await
}

/// [`serve`], and once `drain` turns true take no new job, let the running ones finish
/// and publish, then stop as on `shutdown` (hgl-ai#1136: a replaced binary restarts the
/// builder between jobs, never mid-job). A `shutdown` while draining still cancels them.
pub async fn serve_draining(
    bus: Arc<Bus>,
    lanes: Vec<Arc<Lane>>,
    settings: Settings,
    shutdown: watch::Receiver<bool>,
    drain: watch::Receiver<bool>,
) -> Result<(), ServiceError> {
    let (_never, handover) = watch::channel(false);
    serve_with(bus, lanes, settings, shutdown, handover, drain).await
}

/// [`serve_with_handover`] and [`serve_draining`] in one: a handover (SIGHUP) and a drain
/// (a replaced binary the service manager cannot hand over). A handover requested while
/// draining keeps the running builds and hands the label over.
pub async fn serve_with(
    bus: Arc<Bus>,
    lanes: Vec<Arc<Lane>>,
    settings: Settings,
    shutdown: watch::Receiver<bool>,
    mut handover: watch::Receiver<bool>,
    drain: watch::Receiver<bool>,
) -> Result<(), ServiceError> {
    // Before any lease, executor or write (BUILD-16).
    require_builder_role(settings.verdict_write_denial.as_deref())?;
    if lanes.is_empty() {
        return Ok(());
    }
    let cursor = match bus.events_tail_seq().await {
        Ok(seq) => Some(seq),
        Err(e) => {
            tracing::warn!("opening builder tick stream: {e}");
            None
        }
    };
    let (deadline_tx, deadline) = watch::channel(Handing::No);
    let announce = {
        let (bus, timeout) = (bus.clone(), settings.handover_timeout);
        let platforms: Vec<_> = lanes.iter().map(|l| l.exec.platform()).collect();
        tokio::spawn(async move {
            if handover.wait_for(|h| *h).await.is_err() {
                return;
            }
            let _ = deadline_tx.send(Handing::Requested);
            let timeout = match timeout {
                Some(t) => t,
                None => handover_timeout(&bus, &platforms).await,
            };
            tracing::info!(
                ?timeout,
                "handover requested: taking no new job; finishing running builds"
            );
            let _ = deadline_tx.send(Handing::Until(tokio::time::Instant::now() + timeout));
        })
    };
    // One lane that cannot serve ends them all, with its error, so that the service
    // manager restarts the whole builder (no lane left dead beside the others).
    let (stop_all, all_rx) = watch::channel(false);
    let forward = {
        let (mut outer, tx) = (shutdown, stop_all.clone());
        tokio::spawn(async move {
            while !*outer.borrow() {
                if outer.changed().await.is_err() {
                    break;
                }
            }
            let _ = tx.send(true);
        })
    };
    let mut tasks = tokio::task::JoinSet::new();
    let tick_poll = Arc::new(Notify::new());
    let mut maintenance_requests = Vec::new();
    for lane in lanes {
        let (bus, settings, rx) = (bus.clone(), settings.clone(), all_rx.clone());
        let (deadline, drain) = (deadline.clone(), drain.clone());
        let (tx, maintenance) = mpsc::unbounded_channel();
        maintenance_requests.push(tx);
        let ticks = LaneTicks {
            poll: tick_poll.clone(),
            maintenance,
        };
        tasks
            .spawn(async move { lane_loop(bus, lane, settings, rx, deadline, drain, ticks).await });
    }
    let maintenance = tokio::spawn(builder_ticks(
        bus,
        cursor,
        tick_poll,
        maintenance_requests,
        settings.pr_ended,
    ));
    let mut first_err = None;
    while let Some(t) = tasks.join_next().await {
        let err = match t {
            Ok(Ok(())) => continue,
            Ok(Err(e)) => e,
            Err(e) => ServiceError::Other(format!("a lane stopped: {e}")),
        };
        if first_err.is_none() {
            tracing::error!("{err}; stopping every lane");
            let _ = stop_all.send(true);
            first_err = Some(err);
        }
    }
    maintenance.abort();
    let _ = maintenance.await;
    forward.abort();
    announce.abort();
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

struct LaneTicks {
    poll: Arc<Notify>,
    maintenance: mpsc::UnboundedReceiver<Maintenance>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Maintenance {
    Sweep { not_after: i64 },
    Probe { not_after: i64 },
}

impl Maintenance {
    fn for_tick(schedule: &str, not_after: i64, clock: &impl TickClock) -> Option<Self> {
        if clock.now_secs() > not_after {
            return None;
        }
        match schedule {
            SCHEDULE_BUILDER_SWEEP => Some(Self::Sweep { not_after }),
            SCHEDULE_BUILDER_PROBE => Some(Self::Probe { not_after }),
            _ => None,
        }
    }
}

async fn dispatch_ticks(
    sub: &mut TickSubscriber<BusTickSource<'_>>,
    bus: &Bus,
    lanes: &mut Vec<mpsc::UnboundedSender<Maintenance>>,
    ended: Option<&store::PrEnded>,
) -> hgl_ai_bus::Result<()> {
    while let Some(tick) = sub.next(Duration::ZERO).await? {
        if let Some(maintenance) =
            Maintenance::for_tick(tick.schedule(), tick.not_after_secs(), &UtcClock)
        {
            lanes.retain(|tx| tx.send(maintenance).is_ok());
            if matches!(maintenance, Maintenance::Sweep { .. }) {
                let age = VERDICT_KEEP_DAYS * 86_400;
                match store::verdicts_sweep(bus, UtcClock.now_secs(), age, ended).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("{n} gate build keys swept"),
                    Err(e) => tracing::warn!("sweeping gate build keys: {e}"),
                }
                let keep = crate::admit::ADMISSION_KEEP;
                match crate::admit::sweep(bus, UtcClock.now_secs(), keep).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!("{n} admission records swept"),
                    Err(e) => tracing::warn!("sweeping admission records: {e}"),
                }
            }
        }
    }
    Ok(())
}

async fn builder_ticks(
    bus: Arc<Bus>,
    cursor: Option<u64>,
    poll: Arc<Notify>,
    mut lanes: Vec<mpsc::UnboundedSender<Maintenance>>,
    ended: Option<store::PrEnded>,
) {
    let mut subscriber = None;
    loop {
        // The sequence grant is a nonblocking read. A lane heartbeat wakes the reader
        // to drain available ticks, and the scheduler alone determines when jobs run.
        poll.notified().await;
        if subscriber.is_none() {
            match TickSubscriber::sequence(&bus, MAINTENANCE_SCHEDULES, cursor).await {
                Ok(sub) => subscriber = Some(sub),
                Err(e) => {
                    tracing::warn!("opening builder tick stream: {e}");
                    continue;
                }
            }
        }
        let sub = subscriber.as_mut().expect("builder tick subscriber opened");
        if let Err(e) = dispatch_ticks(sub, &bus, &mut lanes, ended.as_ref()).await {
            tracing::warn!("reading builder ticks: {e}");
        }
    }
}

/// Whether a handover was requested, and the running builds' deadline once known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handing {
    No,
    Requested,
    Until(tokio::time::Instant),
}

/// The default handover deadline covers both attempts of the longest step for the
/// platforms the lanes build (a recipe's default where a step names none); the recipe
/// default when no recipe can be read.
pub async fn handover_timeout(bus: &Bus, platforms: &[hgl_ai_proto::build::Platform]) -> Duration {
    let fallback = hgl_ai_config::parse_duration(crate::recipe::DEFAULT_TIME)
        .expect("a valid default")
        .saturating_mul(2);
    let keys = match bus.build_keys("recipe.").await {
        Ok(k) => k,
        Err(e) => {
            tracing::warn!("reading the recipes for the handover deadline: {e}");
            return fallback;
        }
    };
    let mut longest = None;
    for key in keys {
        let repo = &key["recipe.".len()..];
        let Ok(Some(stored)) = store::recipe_get(bus, repo, None).await else {
            continue;
        };
        for p in platforms {
            for step in stored.recipe.plan(*p, None).unwrap_or_default() {
                longest = longest.max(Some(step.budget()));
            }
        }
    }
    longest.unwrap_or(fallback)
}

fn running_until(
    recipe: &crate::recipe::Recipe,
    platform: hgl_ai_proto::build::Platform,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let limit = plan_budget(recipe, platform);
    hgl_ai_proto::utc_stamp(now + chrono::Duration::from_std(limit).unwrap_or_default())
}

/// The running budget of the platform's whole plan: what an admission record of it
/// holds ([`running_budget`]).
fn plan_budget(
    recipe: &crate::recipe::Recipe,
    platform: hgl_ai_proto::build::Platform,
) -> Duration {
    recipe
        .plan(platform, None)
        .map(|steps| running_budget(&steps))
        .unwrap_or(RUNNING_MARGIN)
}

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error(transparent)]
    Bus(#[from] hgl_ai_bus::BusError),
    /// The hub user may not write `HGL_VERDICTS` (docs/build.md BUILD-16).
    #[error("no lane starts without the `builder` hub role: {0}")]
    NoBuilderRole(String),
    #[error("{0}")]
    Other(String),
}

/// BUILD-16: a lane serves only with a hub user that may write `HGL_VERDICTS`, the probe
/// of BUILD-15 (`denial`, `None` when it passed). A hub with one shared token passes.
pub fn require_builder_role(denial: Option<&str>) -> Result<(), ServiceError> {
    match denial {
        Some(reason) => Err(ServiceError::NoBuilderRole(reason.to_string())),
        None => Ok(()),
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f)
        .await
        .expect("a blocking task panicked")
}

trait LeaseRefresher: Send {
    fn refresh(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = hgl_ai_bus::Result<()>> + Send + '_>>;
}

struct HubLease {
    bus: Arc<Bus>,
    lane: Arc<Lane>,
    lease: hgl_ai_bus::Lease,
}

impl LeaseRefresher for HubLease {
    fn refresh(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = hgl_ai_bus::Result<()>> + Send + '_>>
    {
        Box::pin(async {
            if self
                .lane
                .power_event(&self.bus, PowerEvent::Heartbeat)
                .await?
                .awake()
            {
                self.lease.refresh().await?;
            }
            Ok(())
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_lease_refresher<L: LeaseRefresher>(
    clock: &dyn LeaseClock,
    lease: &tokio::sync::Mutex<Option<L>>,
    lost: &Mutex<Option<String>>,
    stop_tx: &watch::Sender<bool>,
    stop: &mut watch::Receiver<bool>,
    label: &str,
    every: Duration,
    deadline: Duration,
) {
    let mut ok_at = clock.now();
    loop {
        tokio::select! {
            _ = clock.sleep_for(every) => {}
            _ = stop.changed() => break,
        }
        let mut g = lease.lock().await;
        let Some(l) = g.as_mut() else { break };
        let why = match clock.timeout_refresh(every, l.refresh()).await {
            Some(Ok(())) => {
                ok_at = clock.now();
                continue;
            }
            Some(Err(e @ hgl_ai_bus::BusError::LeaseLost { .. })) => Some(e.to_string()),
            Some(Err(e)) => {
                let elapsed = clock.now().saturating_sub(ok_at);
                (elapsed >= deadline).then(|| format!("was not refreshed for {elapsed:?} ({e})"))
            }
            None => {
                let elapsed = clock.now().saturating_sub(ok_at);
                (elapsed >= deadline)
                    .then(|| format!("was not refreshed for {elapsed:?} (no answer)"))
            }
        };
        if let Some(why) = why {
            tracing::error!(builder = %label, "the lease {why}; stopping this builder");
            // Not ours any more: nothing to release.
            g.take();
            *lost.lock().unwrap_or_else(|e| e.into_inner()) = Some(why);
            let _ = stop_tx.send(true);
            break;
        }
        let elapsed = clock.now().saturating_sub(ok_at);
        tracing::warn!(builder = %label, "refreshing the lease: no confirmation for {elapsed:?} of {deadline:?}");
    }
}

/// Whether lease `holder` names a builder of this host (label `host`, host id `id`).
pub(crate) fn same_host(holder: &str, host: &str, id: &str) -> bool {
    holder.starts_with(&format!("{host} pid "))
        && holder.contains(" (builder) ")
        && holder.ends_with(&format!(" id {id}"))
}

/// Startup and scheduled maintenance use the same run guard as an operator stop.
/// The lease fences cross-host writers and the run guard fences this host's jobs.
async fn reconcile_runs(
    bus: &Bus,
    lane: &Lane,
    lease: &tokio::sync::Mutex<Option<HubLease>>,
    now: chrono::DateTime<chrono::Utc>,
    timeout: Option<Duration>,
) -> Result<(), store::StoreError> {
    let builder = orphan::Builder {
        label: &lane.label,
        proxy: lane.proxy.as_deref(),
        logs: &lane.logs,
        runs: &lane.runs,
    };
    let remote = lane.conn.as_ref().map(|conn| (conn, conn.generation()));
    let mut remote_checked = false;
    for key in bus.build_keys("run.").await? {
        let id = &key["run.".len()..];
        if hgl_ai_proto::build::check_build_id(id).is_err() {
            continue;
        }
        let (mut record, revision) = match orphan::read(bus, id).await {
            Ok(Some(entry)) => entry,
            Ok(None) | Err(store::StoreError::Other(_)) => continue,
            Err(e) => return Err(e),
        };
        let s = &record.summary;
        if !orphan::active(s.status)
            || orphan::awaiting_publication(s)
            || record.completion.is_some()
            || timeout.is_some_and(|age| !orphan::overdue(s, now, age))
        {
            continue;
        }
        let Some(idle) =
            orphan::idle(bus, s, Some(&builder), lane.foreground.as_ref(), None).await?
        else {
            continue;
        };
        // A build stopped to run again, whose redelivery claims it: checked under the run's
        // guard, which its job releases only after it has marked it.
        if requeued(&lane.logs.join(id), &idle) {
            continue;
        }
        // The builder saves locally before forwarding. A crash between those
        // writes must not turn the last hub snapshot into the whole history.
        if matches!(idle, orphan::Idle::Builder { .. })
            && let Some(seq) = store::progress_delivery(bus, id, revision).await?
            && let Some(saved) = store::recover_progress(&lane.logs.join(id), s, seq)
        {
            record.summary = saved;
        }
        let _cleanup = if let Some((conn, generation)) = remote
            && matches!(idle, orphan::Idle::Builder { .. })
        {
            if !remote_checked {
                let conn = conn.clone();
                if blocking(move || conn.lost_since(generation)).await {
                    return Err(store::StoreError::Other(
                        "the owning remote is unavailable".into(),
                    ));
                }
                remote_checked = true;
            }
            let cleanup = lane.stale_pass.lock().await;
            if lane
                .stale
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|work| work.id == id)
            {
                continue;
            }
            Some(cleanup)
        } else {
            None
        };
        if !lane.reachable() || !lane.awake(bus).await {
            return Err(store::StoreError::Other(
                "the owning lane is unavailable".into(),
            ));
        }
        // The scan may outlive a lease. Confirm ownership after reading the run,
        // then use its revision so a successor's update always wins.
        let mut lease = lease.lock().await;
        lease
            .as_mut()
            .ok_or_else(|| hgl_ai_bus::BusError::LeaseLost {
                name: lease_key(&lane.label),
            })?
            .lease
            .refresh()
            .await?;
        if remote.is_some_and(|(conn, generation)| {
            !conn.is_reachable() || conn.generation() != generation
        }) {
            return Err(store::StoreError::Other(
                "the owning remote is unavailable".into(),
            ));
        }
        let reason = if timeout.is_none() {
            orphan::RESTARTED
        } else {
            orphan::STALE
        };
        if orphan::stop(bus, record, revision, idle, now, reason)
            .await?
            .is_some()
        {
            tracing::info!(builder = %lane.label, build = id, reason, "stopped orphaned build");
        }
    }
    Ok(())
}

async fn can_start(bus: &Bus, lane: &Lane) -> bool {
    let gate = read_gate(bus, &lane.label).await;
    if gate != Gate::Active {
        *lane.gate.lock().unwrap_or_else(|e| e.into_inner()) = gate;
        return false;
    }
    lane.gate() == Gate::Active && lane.step_fence().is_none()
}

async fn read_gate(bus: &Bus, label: &str) -> Gate {
    let Ok(own) = bus.state_get(&gate_key(label)).await else {
        return Gate::Draining;
    };
    match own.as_ref().map(|e| e.value.trim()) {
        Some("retire") => Gate::Retired,
        Some("drain") => Gate::Draining,
        _ => match bus.state_get("mode").await {
            Ok(mode) if mode.as_ref().is_none_or(|m| m.value.trim() != "drain") => Gate::Active,
            _ => Gate::Draining,
        },
    }
}

/// A job's workspace whose cleanup waits for the remote (hgl-ai#1065).
struct Stale {
    id: String,
    workspace: Workspace,
    slot: Option<Lease>,
    keep: bool,
}

/// Clean up `ws`, then release its slot, kept for the change if `keep`. On a cleanup error
/// the slot stays held and comes back for a later retry, which passes the same `keep`.
fn clean_and_release(
    cleanup: impl FnOnce() -> Result<(), HostError>,
    ex: &dyn Executor,
    lease: Option<Lease>,
    keep: bool,
) -> Result<(), Box<(HostError, Option<Lease>)>> {
    if let Err(e) = cleanup() {
        return Err(Box::new((e, lease)));
    }
    if let Some(lease) = lease {
        lease.finish(ex, keep);
    }
    Ok(())
}

/// Remove the workspaces whose cleanup waited for the remote, one pass at a time (the
/// heartbeat and a retrying job both call this), never one a job is using.
async fn retry_stale(lane: &Arc<Lane>) {
    let _one = lane.stale_pass.lock().await;
    let stale = std::mem::take(&mut *lane.stale.lock().unwrap_or_else(|e| e.into_inner()));
    for mut work in stale {
        let live = work.workspace.job.as_ref().is_some_and(|j| {
            lane.live
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(j)
        });
        if live {
            continue;
        }
        let ex = lane.exec.clone();
        let (w, slot, keep) = (work.workspace.clone(), work.slot.take(), work.keep);
        let done =
            blocking(move || clean_and_release(|| ex.cleanup(&w), ex.as_ref(), slot, keep)).await;
        if let Err(failed) = done {
            let (_, lease) = *failed;
            work.slot = lease;
            lane.stale
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(work);
        }
    }
}

/// Take the executor over from its former holders (BUILD-19); where its roots are
/// replaced, the lane's build slots are too. Returns the executor's root generation.
fn take_over(lane: &Lane, cancel: &Cancel) -> Result<Option<u64>, HostError> {
    let t = lane.exec.take_over(cancel)?;
    if let (Some(n), Some(cache)) = (t.generation, &lane.cargo_cache) {
        cache.set_generation(n);
    }
    let mut slots = 0;
    if t.replaced
        && let Some(cache) = &lane.cargo_cache
    {
        let started = std::time::Instant::now();
        let result = cache.discard_unheld();
        if lane.conn.is_some() {
            ssh::log_startup_step(
                &lane.label,
                "replacing the build slots",
                started.elapsed(),
                result.is_ok(),
            );
        }
        slots = result.map_err(|e| HostError::Failed(format!("replacing the build slots: {e}")))?;
    }
    if t.records > 0 || t.replaced {
        tracing::info!(
            builder = %lane.label,
            records = t.records,
            killed = t.killed,
            live = t.live,
            replaced = t.replaced,
            generation = ?t.generation,
            slots,
            "took the executor over"
        );
    }
    Ok(t.generation)
}

/// Bind and establish the remote marker, publishing it for same-host handover on success.
async fn take_remote_owner(
    lane: &Arc<Lane>,
    stop: &watch::Receiver<bool>,
    locks: i128,
    generation: u64,
) -> Result<(), HostError> {
    let cancel = Cancel::default();
    let stopping = {
        let (c, mut stop) = (cancel.clone(), stop.clone());
        tokio::spawn(async move {
            if stop.wait_for(|v| *v).await.is_ok() {
                c.cancel();
            }
        })
    };
    let l = lane.clone();
    let result = blocking(move || {
        l.exec.set_owner(locks, generation)?;
        take_over(&l, &cancel)
    })
    .await;
    stopping.abort();
    if let Some(roots) = result? {
        write_remote_owner(&lane.logs, locks, generation, roots);
    }
    Ok(())
}

fn remote_owner_path(logs: &Path) -> PathBuf {
    logs.with_extension("remote-owner")
}

/// Record this host's active remote owner `(locks, lease_gen, root_gen)` for a
/// cooperative same-host handover (hgl-ai#1122).
fn write_remote_owner(logs: &Path, locks: i128, lease_gen: u64, root_gen: u64) {
    let path = remote_owner_path(logs);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("remote-owner.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, format!("{locks} {lease_gen} {root_gen}\n")).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn read_remote_owner(logs: &Path) -> Option<(i128, u64, u64)> {
    let text = std::fs::read_to_string(remote_owner_path(logs)).ok()?;
    let mut parts = text.split_whitespace();
    let locks = parts.next()?.parse().ok()?;
    let lease_gen = parts.next()?.parse().ok()?;
    let root_gen = parts.next()?.parse().ok()?;
    Some((locks, lease_gen, root_gen))
}

/// The failures of a cleanup pass, one each, in an order of their own: the passes read
/// directories in any order.
fn leftover_lines(e: HostError) -> BTreeSet<String> {
    match e {
        HostError::Failed(why) => why.lines().map(str::to_string).collect(),
        HostError::Unreachable(why) => [format!("unreachable: {why}")].into(),
    }
}

/// The builder record's `reason` for `failed`; the count leads, to survive shortening.
fn leftover_reason(failed: &BTreeSet<String>) -> String {
    let first = failed.first().map_or("", String::as_str);
    let count = match failed.len() {
        1 => String::new(),
        n => format!("{n} failures, first: "),
    };
    hgl_ai_proto::redact::single_line(&format!("leftovers not cleaned up: {count}{first}"), 200)
}

/// One pass over the leftovers of an earlier run of this builder: the job directories no
/// process of the lane uses, then the cache slots ([`Cache::clean`]). A pass may run beside
/// this process's builds: it keeps every job directory recorded in use, and holds the
/// registry's gate so none is added meanwhile (an outgoing builder's too, hgl-ai#1122).
fn clean_leftovers(lane: &Lane) -> Result<(), HostError> {
    let io = |e: std::io::Error| HostError::Failed(format!("this host's running builds: {e}"));
    let started = std::time::Instant::now();
    let jobs = lane.runs.gate().map_err(io).and_then(|_gate| {
        let keep = lane.runs.in_use().map_err(io)?;
        lane.exec.clean_all(&keep)
    });
    if lane.conn.is_some() {
        ssh::log_startup_step(
            &lane.label,
            "cleaning remote job directories",
            started.elapsed(),
            jobs.is_ok(),
        );
    }
    let cache = match &lane.cargo_cache {
        Some(cache) => {
            let started = std::time::Instant::now();
            let result = cache.clean(lane.exec.as_ref());
            if lane.conn.is_some() {
                ssh::log_startup_step(
                    &lane.label,
                    "cleaning remote Cargo cache slots",
                    started.elapsed(),
                    result.is_ok(),
                );
            }
            result
        }
        None => Ok(()),
    };
    let mut failed = Unremoved::default();
    failed.note(jobs)?;
    failed.note(cache)?;
    failed.into_result()
}

/// Until the lane's remote is reachable; `false` when cancelled first.
/// The cause that a local step's loss gave the build. It explains the restart or the
/// end of the build, never a failure of another step.
fn take_loss(s: &mut Summary) -> Option<String> {
    s.reason.take_if(|why| why != hgl_ai_proto::build::HOST_OOM)
}

/// Why no third attempt follows. `cause` is that of a local step; a remote has none.
fn lost_twice(cause: Option<&str>) -> String {
    match cause {
        Some(why) => format!("a step lost its process count in both attempts: {why}"),
        None => "remote unreachable: the connection dropped twice".into(),
    }
}

async fn wait_reachable(lane: &Lane, cancel: &Cancel) -> bool {
    let Some(conn) = &lane.conn else { return true };
    let mut rx = conn.watch();
    loop {
        if cancel.is_cancelled() {
            return false;
        }
        if conn.is_reachable() {
            return true;
        }
        if let Some(k) = &lane.kick {
            k.notify_one();
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), rx.changed()).await;
    }
}

enum JobOutcome {
    Publish(Box<Summary>),
    Recover,
    Done,
    Retry,
}

/// Arbitrate with cancellations before doing any checkout or executing steps.
#[allow(clippy::too_many_arguments)]
async fn run_job(
    bus: &Arc<Bus>,
    lane: &Arc<Lane>,
    settings: &Settings,
    job: &BuildJob,
    sender: &Seat,
    cancel: &Cancel,
    budget: &StopBudget,
    seq: u64,
    replay: bool,
    moved: bool,
    run: &Arc<Mutex<live::Run>>,
    enqueued: &str,
    renew: &mpsc::Sender<tokio::sync::oneshot::Sender<()>>,
    submission: &mut Submission,
) -> JobOutcome {
    let mut meta = Meta {
        builder_job: true,
        id: job.id.clone(),
        repo: job.repo.clone(),
        head: Some(job.head.clone()),
        base: job.base.clone(),
        base_sha: None,
        dirty: false,
        host: lane.label.clone(),
        proxy: lane.proxy.clone(),
        requester: Some(job.requester.clone()),
        issue: (job.issue > 0).then_some(job.issue),
        recipe_rev: None,
        slot: None,
        worktree: job.worktree,
        reoffered_from: None,
        queued_ms: None,
    };
    if !budget.holds(lane.await_wake(bus, cancel)).await {
        return JobOutcome::Retry;
    }
    let log_dir = lane.logs.join(&job.id);
    if moved
        && log_dir.is_dir()
        && let Err(e) = crate::log::retain_logs(&log_dir, &job.id, &lane.label, seq)
    {
        tracing::warn!("retaining logs for {}: {e}", job.id);
        return JobOutcome::Retry;
    }
    let mut s0 = driver::start(&meta, lane.exec.as_ref(), &log_dir, BuildStatus::Running);
    // A queued cancellation and starting the job compete on one revision.
    // A redelivered abandoned/cancelled job publishes its refusal without running steps.
    let key = hgl_ai_proto::build::run_key(&job.id);
    let Ok(revision) = bus.build_revision(&key).await else {
        return JobOutcome::Retry;
    };
    match store::run_revision(bus, &job.id).await {
        Ok(entry) => {
            // The metric must not block recovery if history is unavailable.
            let history = if entry
                .as_ref()
                .is_some_and(|(s, _)| s.status == BuildStatus::Queued)
            {
                bus.build_history(&key).await.unwrap_or_default()
            } else {
                Vec::new()
            };
            meta.queued_ms = attempt_wait(enqueued, entry.as_ref(), &history, chrono::Utc::now());
            s0.queued_ms = meta.queued_ms;
            let publisher = publication::Hub {
                bus,
                lane,
                job,
                seq,
                cancel,
            };
            if let Some((previous, seen)) = &entry {
                if *seen != revision {
                    return JobOutcome::Retry;
                }
                if previous.repo != job.repo
                    || previous.head.as_ref() != Some(&job.head)
                    || previous.base != job.base
                    || previous.host != lane.label
                {
                    tracing::warn!(
                        "terminating build {}: existing run belongs to another request",
                        job.id
                    );
                    return JobOutcome::Done;
                }
                // Keep placement through queue updates and retries. Only
                // carry a builder label into the builder-authored result.
                if let Some(from) = &previous.reoffered_from
                    && hgl_ai_proto::build::builder_inbox(from).is_ok()
                {
                    meta.reoffered_from = Some(from.clone());
                    s0.reoffered_from.clone_from(&meta.reoffered_from);
                }
                // The queue checked this movement against the exact job and
                // delivery. Import only the reserved number and diagnostics.
                if moved && previous.attempt.is_some() {
                    s0.attempt = previous.attempt;
                    s0.previous_attempts = crate::summary::portable(previous).previous_attempts;
                }
                let stop_progress = |mut fresh: Summary| {
                    let Some(saved) = store::saved_progress(&log_dir, job, &lane.label, seq) else {
                        return fresh;
                    };
                    if saved.attempt >= previous.attempt {
                        return saved;
                    }
                    // A claim can land just before a restart. Rebuild it
                    // from our checkpoint, never from hub verdict inputs.
                    driver::next_attempt(&mut fresh, &saved, &utc_now_stamp());
                    fresh
                };
                if let Some(reason) = store::recorded_refusal(previous) {
                    if orphan::is_orphan_stop(previous) {
                        // Startup may have marked an unsealed run orphaned
                        // before redelivery could publish its saved result.
                        match publication::saved_result(&publisher, true).await {
                            Ok(Some(saved)) => return JobOutcome::Publish(Box::new(saved)),
                            Ok(None) => {}
                            Err(_) => return JobOutcome::Retry,
                        }
                    }
                    s0 = driver::cancelled(stop_progress(s0), reason);
                    // Construct the refusal from the validated job. Never publish a
                    // verdict or receipt derived from an untrusted hub run summary.
                    return JobOutcome::Publish(Box::new(driver::not_run(s0, reason)));
                }
                if job.verdict.is_some() {
                    // Keep the queued recipe identity through checkout. Only the
                    // active recipe read below can authorize a builder verdict.
                    s0.recipe_rev = previous.recipe_rev;
                }
                if let Some(reason) = store::stop_reason(previous) {
                    // The request survived a shutdown or a lost claim response.
                    let own = match store::saved_candidate(bus, &lane.label, job, seq).await {
                        Ok(Some(saved)) => saved,
                        Ok(None) => stop_progress(s0),
                        Err(_) => return JobOutcome::Retry,
                    };
                    return JobOutcome::Publish(Box::new(driver::cancelled(own, reason)));
                }
            }
            if let Some(out) =
                publication::resume(&publisher, entry.as_ref().map(|(s, _)| s), revision, replay)
                    .await
            {
                return out;
            }
            // Only this delivery's local evidence can enter a builder-authored
            // result. A requeue may have lost its last hub progress write.
            match store::load_progress(&log_dir, job, &lane.label, seq) {
                Ok(Some(saved)) => driver::next_attempt(&mut s0, &saved, &utc_now_stamp()),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("reading attempt for {}: {e}", job.id);
                    return JobOutcome::Retry;
                }
            }
            // Under the stop budget: a claim a cancellation catches waiting on the hub
            // gives up with the rest of the job's writes.
            let claimed = budget
                .run(async {
                    match crate::request::owns_delivery(bus, job, &lane.label, seq).await {
                        Ok(true) => {}
                        Ok(false) => return Err(JobOutcome::Done),
                        Err(_) => return Err(JobOutcome::Retry),
                    }
                    // Gate and run live in different buckets. Check on both
                    // sides of the claim and undo only our own write if drain
                    // arrived while the CAS was in flight.
                    let claimed = if Box::pin(can_start(bus, lane)).await {
                        // A restart between this write and the gate recheck
                        // must leave the provisional claim for redelivery.
                        if let Err(e) =
                            std::fs::write(log_dir.join(REQUEUED_MARKER), seq.to_be_bytes())
                        {
                            tracing::warn!("preparing the claim of {}: {e}", job.id);
                            return Err(JobOutcome::Retry);
                        }
                        let rev = store::claim_running(bus, &s0, revision, seq)
                            .await
                            .map_err(|e| {
                                tracing::warn!("claiming build {}: {e}", job.id);
                                JobOutcome::Retry
                            })?;
                        if Box::pin(can_start(bus, lane)).await {
                            return Ok(());
                        }
                        rev
                    } else {
                        revision
                    };
                    let mut queued = match entry {
                        Some((prev, _)) if prev.status == BuildStatus::Queued => prev,
                        _ => crate::request::queued(job, &lane.record()),
                    };
                    queued.recipe_rev = queued.recipe_rev.or(s0.recipe_rev);
                    queued.reoffered_from.clone_from(&s0.reoffered_from);
                    if queued.attempt.is_none() {
                        queued.attempt = s0.attempt;
                        queued.previous_attempts.clone_from(&s0.previous_attempts);
                    }
                    let restored = if claimed == revision {
                        store::run_update_revision(bus, &queued, revision)
                            .await
                            .map(|_| ())
                    } else {
                        store::rollback_claim(bus, &queued, claimed, seq).await
                    };
                    if let Err(e) = restored {
                        tracing::warn!("returning build {} to the queue: {e}", job.id);
                    }
                    Err(JobOutcome::Retry)
                })
                .await;
            match claimed {
                Some(Ok(_)) => {}
                Some(Err(outcome)) => return outcome,
                None => {
                    tracing::warn!("claiming build {}: no answer in time", job.id);
                    return JobOutcome::Retry;
                }
            }
        }
        Err(e) => {
            tracing::warn!("reading build {}: {e}", job.id);
            return JobOutcome::Retry;
        }
    }
    // Commit locally before the first step. A stale marker would let a
    // restart re-execute a job which really did start.
    if let Err(e) = std::fs::remove_file(log_dir.join(REQUEUED_MARKER)) {
        tracing::warn!("committing the claim of {}: {e}", job.id);
        return JobOutcome::Retry;
    }
    if submission.share.is_none()
        && let Some(ms) = meta.queued_ms
    {
        lane.note_queue(ms);
    }
    let reoffered_from = meta.reoffered_from.clone();
    // A client stop interrupts execution only. Shutdown still owns the
    // publication budget and only shutdown can send an unfinished job back.
    let execution = Cancel::default();
    let steps = execution.clone();
    let _shutdown = cancel.hook(move || steps.cancel());
    let work = Box::pin(execute_job(
        bus,
        lane,
        settings,
        job,
        sender,
        &execution,
        cancel,
        budget,
        meta,
        s0.clone(),
        seq,
        run,
        submission,
    ));
    let (result, requested) =
        Box::pin(store::cancellable(bus, &job.id, &execution, renew, work)).await;
    // Admission can return before checkout replaces the last attempt's
    // checkpoint. A retry inside execute_job can also advance beyond s0.
    let claim_progress = || {
        store::saved_progress(&log_dir, job, &lane.label, seq)
            .filter(|saved| saved.attempt >= s0.attempt)
            .unwrap_or_else(|| s0.clone())
    };
    if let Some(reason) = requested {
        // Concurrent shutdown may have returned an unfinished iteration
        // for requeue. The accepted stop still owns its completed steps.
        let own = result.unwrap_or_else(claim_progress);
        return JobOutcome::Publish(Box::new(driver::cancelled(own, &reason)));
    }
    match result {
        Some(summary) => JobOutcome::Publish(Box::new(summary)),
        None => {
            // Claimed, and handed back for its redelivery (a shutdown or a cancellation,
            // in the wait for the remote or before the checkout, or a hub that did not
            // answer): the hub still shows it running, and this run's recovery must not
            // stop it as `owner restarted`. Under the run's guard, which the caller
            // holds until the delivery is settled.
            mark_requeued(&log_dir);
            if let Some(reason) = lane.step_fence().or_else(|| {
                submission
                    .share
                    .is_some()
                    .then_some("waiting for readmission")
            }) {
                let mut queued = crate::request::queued(job, &lane.record());
                let mut own = claim_progress();
                queued.attempt = own.attempt;
                if own.ended_at.is_some() {
                    own.previous_attempts
                        .push(hgl_ai_build_client::summary::attempt(
                            &own,
                            &queued.started_at,
                        ));
                }
                queued.previous_attempts = own.previous_attempts;
                queued.steps = own.steps;
                queued.tree = own.tree;
                queued.reoffered_from = reoffered_from;
                queued.recipe_rev = s0.recipe_rev;
                queued.reason = Some(reason.to_owned());
                let _ = budget
                    .run(store::run_put_claimed(bus, &queued, job, seq))
                    .await;
            }
            JobOutcome::Retry
        }
    }
}

/// A retry transition has the same wake, stop and ownership fences as
/// ordinary step progress, but must finish before the next checkout.
async fn forward_progress(
    bus: &Bus,
    lane: &Lane,
    budget: &StopBudget,
    job: &BuildJob,
    seq: u64,
    s: &Summary,
) -> bool {
    budget
        .holds(async {
            if !lane.awake(bus).await {
                return false;
            }
            match store::run_put_claimed(bus, s, job, seq).await {
                Ok(written) => written,
                Err(e) => {
                    tracing::warn!("writing run {}: {e}", s.id);
                    false
                }
            }
        })
        .await
}

/// An unpinned lookup already read the active key. A pinned lookup can
/// also return a historical revision or the separate review-recipe key.
async fn cache_authority(
    requested: Option<u64>,
    stored: &store::Stored,
    url: &str,
    lookup: impl Future<Output = Result<Option<store::Stored>, store::StoreError>>,
) -> (Option<driver::CxxOrigin>, driver::SdkAuthority) {
    use driver::SdkAuthority;
    let needs_sdk = stored.recipe.steps.iter().any(driver::needs_hgraph);
    let needs_cxx = stored.recipe.steps.iter().any(|s| s.cxx_cache.is_some());
    let active = if requested.is_some() && (needs_sdk || needs_cxx) {
        lookup.await.ok().flatten()
    } else {
        None
    };
    let current = stored.key == hgl_ai_proto::build::recipe_key(&stored.recipe.repo)
        && requested.is_none_or(|rev| {
            rev == stored.revision
                && active
                    .as_ref()
                    .is_some_and(|a| a.revision == rev && a.key == stored.key)
        });
    let cxx = needs_cxx.then(|| driver::CxxOrigin {
        url: url.into(),
        active: current,
    });
    let sdk = if !needs_sdk {
        SdkAuthority::ReadOnly
    } else if current {
        SdkAuthority::Current
    } else if let Some(active) = active
        && active.recipe.steps.iter().any(driver::needs_hgraph)
        && active.recipe.hgraph_repo().is_some()
    {
        SdkAuthority::Active(Box::new(active.recipe))
    } else {
        SdkAuthority::ReadOnly
    };
    (cxx, sdk)
}

/// Execute a claimed job, returning it to the inbox on shutdown or loss of contact.
#[allow(clippy::too_many_arguments)]
async fn execute_job(
    bus: &Arc<Bus>,
    lane: &Arc<Lane>,
    settings: &Settings,
    job: &BuildJob,
    sender: &Seat,
    cancel: &Cancel,
    shutdown: &Cancel,
    budget: &StopBudget,
    meta: Meta,
    mut s0: Summary,
    seq: u64,
    run: &Arc<Mutex<live::Run>>,
    submission: &mut Submission,
) -> Option<Summary> {
    let log_dir = lane.logs.join(&job.id);
    if job.is_bare_pull_request() {
        match sender_is_seat(bus, sender).await {
            Ok(true) => {
                if let Some(why) = job.refused_without_base(sender, true) {
                    return Some(driver::not_run(s0, why));
                }
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(
                    "reading the hosts for the sender of {}: {e}; retrying",
                    job.id
                );
                return None;
            }
        }
    }
    // A worktree build never gives a verdict (hgl-ai#1321), whatever the job says.
    if job.worktree && (job.verdict.is_some() || job.full) {
        return Some(driver::not_run(s0, "a worktree build gives no verdict"));
    }
    let expected_recipe = s0.recipe_rev.take();
    let stored = match store::recipe_get(bus, &job.repo, job.recipe_rev).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return Some(driver::not_run(
                s0,
                store::missing_recipe(&job.repo, job.recipe_rev),
            ));
        }
        Err(e) if retryable_read(&e) => {
            tracing::warn!("reading the recipe of {}: {e}; retrying", job.id);
            return None;
        }
        Err(e) => return Some(driver::not_run(s0, format!("reading the recipe: {e}"))),
    };
    if expected_recipe.is_some_and(|revision| revision != stored.revision) {
        return Some(driver::not_run(
            s0,
            "active recipe changed while the build was queued",
        ));
    }
    s0.recipe_rev = Some(stored.revision);
    match store::verdict_exists(bus, job, stored.revision).await {
        Ok(true) => return Some(driver::not_run(s0, "gate verdict already recorded")),
        Ok(false) => {}
        Err(e) => {
            tracing::warn!("reading the existing verdict of {}: {e}", job.id);
            return if transient(&e) {
                None
            } else {
                Some(driver::not_run(
                    s0,
                    "reading the existing gate verdict failed",
                ))
            };
        }
    }
    let platform = lane.exec.platform();
    let retry = Box::pin(store::rerun::failures(
        bus,
        job,
        platform,
        stored.revision,
        Some(seq),
    ))
    .await;
    let (gate_rerun, projection) = match retry {
        Ok(failed) => (
            !failed.is_empty(),
            store::rerun::projection(&failed).to_vec(),
        ),
        Err(e) => {
            tracing::warn!("checking for a failed gate for {}: {e}", job.id);
            return if retryable_read(&e) {
                None
            } else {
                Some(driver::not_run(s0, "could not read gate failure"))
            };
        }
    };
    // BUILD-26: an identical job running or recently passed answers this one.
    if let Some(Share::Starting(rx)) = &mut submission.share {
        // The claim either names the leader it follows or drops its sender.
        // If it stalls, redeliver instead of claiming leadership without a slot.
        if tokio::time::timeout(HUB_SIGNALS, rx.changed())
            .await
            .is_err()
        {
            return None;
        }
    }
    // A requeued leader may now be a gate rerun under a different toolchain.
    // Clear the previous attempt's binding even when bypassing admission.
    let decision = if let Err(e) = crate::admit::begin_attempt(&log_dir) {
        tracing::warn!(builder = %lane.label, "{}: clearing its admission: {e}; retrying", job.id);
        Admitted::Retry
    } else if gate_rerun {
        // A cached iteration pass cannot supply a new execution.
        Admitted::Run
    } else {
        admit(
            bus, lane, settings, job, &stored, &s0, cancel, seq, submission,
        )
        .await
    };
    submission.starting.take();
    match decision {
        // A changed plan, expired pass or missing leader needs a fresh queue
        // decision. Never let a subscriber start work outside the slot limit.
        Admitted::Run if submission.share.is_some() => return None,
        Admitted::Run => {}
        Admitted::Answer(s) => return Some(*s),
        Admitted::Retry => return None,
    }
    let meta = Meta {
        recipe_rev: Some(stored.revision),
        ..meta
    };
    let checkout = Checkout {
        author: settings.author.clone(),
        train_base: if gate_rerun {
            projection
        } else {
            job.train_base.clone()
        },
        id: job.id.clone(),
        repo: job.repo.clone(),
        url: (settings.clone_url)(&job.repo),
        head: job.head.clone(),
        base: job.base.clone(),
        issue: job.issue,
        shell: false,
        slot: None,
        worktree: job.worktree.then(|| job.source.clone()).flatten(),
    };
    let mut retried = false;
    // The head's record this gate leads (hgl-ai#2354).
    let mut led_head: Option<String> = None;
    // Leave the interrupted steps current until the next checkout starts.
    let mut started: Option<Summary> = None;
    loop {
        if cancel.is_cancelled() {
            return stopped_at_deadline(lane, started);
        }
        if let Some(previous) = started.take() {
            driver::next_attempt(&mut s0, &previous, &utc_now_stamp());
        }
        let number = *s0.attempt.get_or_insert(1);
        if let Err(e) = crate::log::reserve_attempt(&log_dir, number) {
            return Some(driver::not_run(s0, format!("reserving build logs: {e}")));
        }
        // Reserve the number before writing any logs. Redelivery must never
        // reuse a directory whose first step may already have launched.
        if let Err(e) = store::write_builder_progress(&log_dir, &s0, seq) {
            return Some(driver::not_run(s0, format!("saving build attempt: {e}")));
        }
        if retried && !forward_progress(bus, lane, budget, job, seq, &s0).await {
            return None;
        }
        // A retry checks out in a directory of its own (`<id>-r1`): the first attempt's
        // may still be waiting for its cleanup.
        let mut c = checkout.clone();
        if retried {
            c.id = format!("{}-r1", job.id);
        }
        let ex = lane.exec.clone();
        let cache = lane.cargo_cache.clone().filter(|_| !retried && !job.cold);
        let (live, run) = (lane.runs.clone(), run.clone());
        let change = hgl_ai_proto::build::change_key(job.issue, &job.head);
        let (prepared, lease) = blocking(move || {
            let lease =
                cache.and_then(|cache| match cache.reserve(&c.repo, &change, ex.as_ref()) {
                    Ok(lease) => lease,
                    Err(e) => {
                        tracing::warn!("reserving a build slot for {} {change}: {e}", c.repo);
                        None
                    }
                });
            c.slot = lease.as_ref().map(|lease| lease.path.clone());
            // A job directory under `jobs/` is recorded before it exists: an incoming
            // builder's cleanup keeps it. A slot's is not under `jobs/`; its lock keeps it.
            if lease.is_none() {
                let mut run = run.lock().unwrap_or_else(|e| e.into_inner());
                if let Err(e) = live.add_dir(&mut run, &c.id) {
                    return (
                        Err(Prep::NotRun(format!("recording the job directory: {e}"))),
                        None,
                    );
                }
            }
            match ex.prepare(&c) {
                Ok(ws) => (Ok(ws), lease),
                Err(e) => {
                    if let Some(lease) = lease {
                        lease.checkout_failed(ex.as_ref());
                    }
                    (Err(e), None)
                }
            }
        })
        .await;
        let ws = match prepared {
            Ok(ws) => {
                if let Some(j) = &ws.job {
                    lane.live
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(j.clone());
                }
                ws
            }
            Err(Prep::NotRun(r)) => return Some(driver::not_run(s0, r)),
            Err(Prep::Unreachable(r)) => {
                if retried {
                    return Some(driver::not_run(s0, format!("remote unreachable: {r}")));
                }
                let interrupted = driver::interrupted(s0.clone(), utc_now_stamp());
                if let Err(e) = store::write_builder_progress(&log_dir, &interrupted, seq) {
                    return Some(driver::not_run(s0, format!("saving build attempt: {e}")));
                }
                if !forward_progress(bus, lane, budget, job, seq, &interrupted).await {
                    return None;
                }
                retried = true;
                if !wait_reachable(lane, cancel).await {
                    return None;
                }
                started = Some(interrupted);
                continue;
            }
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Summary>();
        let fwd = {
            let job = job.clone();
            let (bus, lane, budget) = (bus.clone(), lane.clone(), budget.clone());
            tokio::spawn(async move {
                while let Some(s) = rx.recv().await {
                    forward_progress(&bus, &lane, &budget, &job, seq, &s).await;
                }
            })
        };
        // What the head was merged onto: the verdict binds it (BUILD-15).
        let meta = Meta {
            base_sha: ws.base_sha.clone(),
            slot: Some(if lease.as_ref().is_some_and(|l| l.warm()) {
                SlotUse::Warm
            } else {
                SlotUse::Cold
            }),
            ..meta.clone()
        };
        // The `running` bound the gate confirmed: one its head admission keeps.
        let confirmed = if job.verdict.is_some() {
            write_running(bus, lane, job, &s0, &ws, &stored, seq, cancel, budget).await
        } else {
            None
        };
        // hgl-ai#2354: a gate whose prepared checkout is its head shares that head's
        // execution with its author jobs, after the proof and before any step.
        // A retry checkout of a gate leading its head's record proves the head again.
        if retried
            && led_head.is_some()
            && prove_head(lane, job, &ws).await.is_none()
            && let Some(key) = led_head.take()
            && budget.run(unbind_head(bus, &s0, &key, seq, &log_dir)).await != Some(true)
        {
            // Its pass could still end the record it leads: judge nothing.
            lease_release(lane, job, ws, lease, false).await;
            return Some(driver::not_run(
                s0,
                "retry checkout not proved as the head, and its admission could not be released",
            ));
        }
        if job.verdict.is_some() && !gate_rerun && !retried && crate::admit::shares_head(job) {
            let shared = Box::pin(share_head(
                bus,
                lane,
                settings,
                job,
                &stored,
                &s0,
                &ws,
                cancel,
                budget,
                seq,
                confirmed,
                submission.observed.as_ref(),
            ))
            .await;
            let answered = match shared {
                Shared::Run { followed, led } => {
                    led_head = led;
                    // The wait spent part of the bound the running verdict gave.
                    if followed {
                        let _ =
                            write_running(bus, lane, job, &s0, &ws, &stored, seq, cancel, budget)
                                .await;
                    }
                    None
                }
                Shared::Answer(s) => Some(Some(*s)),
                Shared::Retry => Some(None),
            };
            if let Some(answer) = answered {
                let keep = answer.as_ref().is_some_and(ran_to_end);
                lease_release(lane, job, ws, lease, keep).await;
                return answer;
            }
        }
        let mut env = driver::build_env(&job.id, &ws);
        // Native lanes without a memory pool still share CPUs between builds.
        // Pooled lanes size jobs at dispatch, after applying recipe settings.
        if lane.step_pool.is_none() && lane.exec.kind() == "local" {
            let cores = std::thread::available_parallelism().map_or(1, usize::from);
            let threads = driver::admission::cores_per_build(cores, lane.slots);
            env.push(("RUST_TEST_THREADS".into(), threads.to_string()));
        }
        env.push((
            "HGL_AI_BUILD_COLD".into(),
            if job.cold { "1" } else { "0" }.into(),
        ));
        let urls =
            |recipe: &crate::Recipe| driver::git_urls(recipe, |repo| (settings.clone_url)(repo));
        let mut git_urls = urls(&stored.recipe);
        let (cxx_origin, sdk_authority) = cache_authority(
            job.recipe_rev,
            &stored,
            &checkout.url,
            store::recipe_get(bus, &job.repo, None),
        )
        .await;
        if let driver::SdkAuthority::Active(recipe) = &sdk_authority {
            // The release and compiler repos may be absent from the review.
            git_urls.extend(urls(recipe));
        }
        let opts = Options {
            gate_rerun,
            sdk_authority,
            cxx_origin,
            admission: lane.step_pool.as_ref().map(|pool| pool.build()),
            only: job.steps.clone(),
            keep_going: job.keep_going,
            // A full PR verdict still skips main/release-only steps while running every
            // PR-applicable step regardless of changed paths (hgl-ai#1385).
            trigger: if gate_rerun {
                crate::selection::Trigger::PullRequest {
                    base: ws.base_sha.clone(),
                    full: true,
                }
            } else {
                crate::selection::job_trigger(job, ws.base_sha.clone())
            },
            gate: job.verdict.is_some(),
            env,
            git_urls,
            cargo: lease
                .as_ref()
                .map(|lease| CargoPaths::BuilderLease((&lease.path).into())),
            log_dir: crate::log::attempt_dir(&log_dir, number),
        };
        // Stopping an obsolete ahead job must not cancel publication or
        // trigger the shutdown path that puts the job back in the queue.
        let step_cancel = if job.at_ready {
            Cancel::default()
        } else {
            cancel.clone()
        };
        let _shutdown = job.at_ready.then(|| {
            let steps = step_cancel.clone();
            cancel.hook(move || steps.cancel())
        });
        let (ex, w, recipe, m, c) = (
            lane.exec.clone(),
            ws.clone(),
            stored.recipe.clone(),
            meta.clone(),
            step_cancel.clone(),
        );
        let check = lane.sleep_grace.map(|_| {
            (
                tokio::runtime::Handle::current(),
                lane.clone(),
                bus.clone(),
                budget.clone(),
                shutdown.clone(),
            )
        });
        let root = log_dir.clone();
        let mut initial = s0.clone();
        let drive = blocking(move || {
            let mut saved = false;
            let mut progress = |s: &Summary| {
                // Persist the completed steps before waiting on wake or hub I/O.
                saved = store::write_builder_progress(&root, s, seq)
                    .inspect_err(|e| tracing::warn!("saving progress for {}: {e}", s.id))
                    .is_ok();
                if let Some((rt, lane, bus, budget, shutdown)) = &check
                    && !rt.block_on(budget.holds(lane.await_wake(bus, &c)))
                    && !c.is_cancelled()
                {
                    shutdown.cancel();
                }
                let _ = tx.send(s.clone());
            };
            // Step offsets and wall time are measured from drive start.
            initial.started_at = utc_now_stamp();
            let mut driven = driver::drive_started::<1>(
                ex.as_ref(),
                &w,
                &recipe,
                &m,
                &opts,
                &c,
                initial,
                &mut progress,
            );
            if driven.unreachable {
                // Loss suppresses the scheduler's last progress event. Queue
                // the drained snapshot in order, before cleanup or a wait.
                driven.summary = driver::interrupted(driven.summary, utc_now_stamp());
                progress(&driven.summary);
            }
            (driven, saved)
        });
        tokio::pin!(drive);
        let ((mut driven, saved), closed) = tokio::select! {
            result = &mut drive => (result, false),
            stop = Box::pin(ahead_stop(bus, job)), if job.at_ready => {
                let closed = stop.unwrap_or_else(|e| {
                    tracing::warn!(id = %job.id, "watching ahead queue: {e}");
                    false
                });
                if closed {
                    step_cancel.cancel();
                }
                (drive.await, closed)
            }
        };
        let _ = fwd.await;
        if closed && driven.summary.status == BuildStatus::Stopped {
            driven.summary.reason = Some("ahead pull request landed or closed".into());
        }
        // Cleanup is part of done.
        let keep = !driven.unreachable && ran_to_end(&driven.summary);
        lease_release(lane, job, ws, lease, keep).await;
        // Fail-fast interrupts siblings too. An ordinary shutdown preserves
        // the failure, but a sibling that lost local supervision needs takeover.
        let fenced = driven.unreachable && lane.step_fence().is_some();
        let lost = (driven.unreachable && !fenced)
            .then(|| take_loss(&mut driven.summary))
            .flatten();
        if settle_failed_gate(job.verdict.is_some(), fenced, &mut driven.summary)
            || (cancel.is_cancelled() && !shutdown.is_cancelled())
        {
            return Some(driven.summary);
        }
        if closed && driven.unreachable {
            return Some(stopped_after_closure(driven.summary));
        }
        if driven.unreachable {
            // A census abort uses the fresh retry checkout, with parallel steps
            // unless the startup probe fails now (hgl-ai#3182).
            // Only a hard fence requires takeover before another attempt.
            // Shutdown can return the job to the inbox during the wait.
            // Redelivery must be able to recover the drive from local disk.
            if !saved {
                return Some(driver::not_run(
                    driven.summary,
                    "could not save interrupted build attempt",
                ));
            }
            if fenced {
                return None;
            }
            if retried {
                let why = lost_twice(lost.as_deref());
                return Some(driver::not_run(driven.summary, why));
            }
            retried = true;
            if let Some(why) = &lost {
                tracing::warn!(id = %job.id, "starting the build again: {why}");
            }
            if let Some(pool) = lane.step_pool.clone() {
                blocking(move || pool.recheck()).await;
            }
            if !wait_reachable(lane, cancel).await {
                return stopped_at_deadline(lane, Some(driven.summary));
            }
            started = Some(driven.summary);
            retry_stale(lane).await;
            continue;
        }
        // Cancelled with work left undone (a stopped step), whatever the other steps did.
        let unfinished = driven
            .summary
            .steps
            .iter()
            .any(|x| x.status == StepStatus::Stopped);
        if cancel.is_cancelled() && unfinished && lane.expired.load(Ordering::SeqCst) {
            return stopped_at_deadline(lane, Some(driven.summary));
        }
        if cancel.is_cancelled() && unfinished {
            // The scheduler can drain stopped steps without another progress
            // callback. Save the end of execution before resetting the queue
            // clock. Waiters see Queued even if an earlier step failed.
            let now = utc_now_stamp();
            let mut s = driver::interrupted(driven.summary, now.clone());
            if let Err(e) = store::write_builder_progress(&log_dir, &s, seq) {
                return Some(driver::not_run(
                    s,
                    format!("saving interrupted attempt: {e}"),
                ));
            }
            s.previous_attempts
                .push(hgl_ai_build_client::summary::attempt(&s, &now));
            s.status = BuildStatus::Queued;
            s.started_at = now;
            s.queued_ms = None;
            s.ended_at = None;
            s.reason = Some(store::SHUTDOWN_REQUEUE.into());
            // The retry intent first, before any wait on the hub: until the delivery is
            // claimed again, a restart or a sweep leaves the hub's running record for it,
            // whether or not the write below lands.
            mark_requeued(&log_dir);
            let _ = budget
                .run(async {
                    if lane.awake(bus).await {
                        let _ = store::run_put_claimed(bus, &s, job, seq).await;
                    }
                })
                .await;
            return None;
        }
        return Some(driven.summary);
    }
}

/// Remove a job's workspace and release (or keep warm) its build slot. A remote that
/// does not answer leaves it for [`retry_stale`].
async fn lease_release(
    lane: &Lane,
    job: &BuildJob,
    ws: Workspace,
    lease: Option<Lease>,
    keep: bool,
) {
    if let Some(j) = &ws.job {
        lane.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(j);
    }
    let (ex, w) = (lane.exec.clone(), ws.clone());
    if let Err(stale) =
        blocking(move || clean_and_release(|| ex.cleanup(&w), ex.as_ref(), lease, keep)).await
    {
        let (e, lease) = *stale;
        tracing::warn!(builder = %lane.label, "cleaning up {}: {e:?}; retrying when the remote answers", job.id);
        lane.stale
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Stale {
                id: job.id.clone(),
                workspace: ws,
                slot: lease,
                keep,
            });
    }
}

/// Write a gate job's `running` verdict from now (BUILD-15).
#[allow(clippy::too_many_arguments)]
async fn write_running(
    bus: &Bus,
    lane: &Lane,
    job: &BuildJob,
    s0: &Summary,
    ws: &Workspace,
    stored: &store::Stored,
    seq: u64,
    cancel: &Cancel,
    budget: &StopBudget,
) -> Option<chrono::DateTime<chrono::Utc>> {
    if !budget.holds(lane.await_wake(bus, cancel)).await {
        return None;
    }
    let mut s = s0.clone();
    s.base_sha = ws.base_sha.clone();
    // Bounded: every step's two attempts and a margin. A builder not done by then
    // is presumed gone, and the gate asks another (BUILD-15).
    let now = chrono::Utc::now();
    let until = running_until(&stored.recipe, lane.exec.platform(), now);
    // Under the stop budget, as the job's other writes.
    match budget
        .run(store::verdict_put_claimed(
            bus,
            job,
            &s,
            Some(until.clone()),
            seq,
        ))
        .await
    {
        Some(Ok(true)) => return hgl_ai_proto::parse_stamp(&until),
        Some(Ok(false)) => {
            tracing::info!(builder = %lane.label, "{}: a later gate build holds the verdict", job.id)
        }
        Some(Err(e)) => {
            tracing::warn!(builder = %lane.label, "writing the verdict of {}: {e}", job.id)
        }
        None => {
            tracing::warn!(builder = %lane.label, "writing the verdict of {}: no answer in time", job.id)
        }
    }
    None
}

/// What a gate job's head admission (hgl-ai#2354) made of it.
enum Shared {
    /// Run its steps. `led`: the head's record it leads (its retry checkout must prove
    /// the head again). `followed`: it waited for a leader first.
    Run { followed: bool, led: Option<String> },
    /// The head's pass, verified against its own prepared checkout, or the stop of a
    /// landed or closed ahead pull request.
    Answer(Box<Summary>),
    /// Stopped or cancelled while waiting: back to the caller, as a claim's retry.
    Retry,
}

/// What admission's outcome becomes for a gate (hgl-ai#2354). `answered`: an answer
/// verified against the gate's checkout (`Some(true)`), a run (`Some(false)`), or an
/// admission that ended on a stop or cancellation (`None`). `stopping`, for an ahead
/// job, is the ahead queue read after admission ended (`None`: unreadable). A stop
/// recorded before then wins over any answer, a cached pass included; an answer that
/// cannot be checked against it is not given.
#[derive(Debug, PartialEq, Eq)]
enum Settle {
    Run,
    /// Run, leading the head's record: BUILD-15 vetoed the answer.
    Lead,
    Answer,
    Stopped,
    Retry,
}

fn settle_head(answered: Option<bool>, stopping: Option<bool>, cancelled: bool) -> Settle {
    if cancelled {
        return Settle::Retry;
    }
    match (answered, stopping) {
        (_, Some(true)) => Settle::Stopped,
        (Some(true), Some(false)) => Settle::Answer,
        (Some(false), _) => Settle::Run,
        (Some(true) | None, None) | (None, Some(false)) => Settle::Retry,
    }
}

/// The proof that a gate's prepared checkout `ws` is its head
/// ([`crate::admit::fast_forward_tree`]): the head's tree, or `None`.
async fn prove_head(lane: &Lane, job: &BuildJob, ws: &Workspace) -> Option<String> {
    let base = job.base.clone()?;
    let (ex, w, head, prepared) = (
        lane.exec.clone(),
        ws.clone(),
        job.head.clone(),
        ws.base_sha.clone(),
    );
    blocking(move || {
        crate::admit::fast_forward_tree(&head, &base, prepared.as_deref(), |args| {
            let out = ex.git(&w.src, args).ok()?;
            // Exit 1 answers `merge-base --is-ancestor` (not an ancestor); any other
            // failure, or a diagnostic, shows nothing.
            matches!(out.code, Some(0 | 1))
                .then_some(())
                .filter(|()| out.stderr.trim().is_empty())
                .map(|()| (out.ok, out.stdout))
        })
    })
    .await
}

/// A gate leading its head's record whose retry checkout no longer proves the head:
/// the record ends unjudged, so its followers run, and this execution is bound to no
/// record (hgl-ai#2354). `false`: neither could be done, and the retry must not judge.
async fn unbind_head(bus: &Bus, s0: &Summary, key: &str, seq: u64, dir: &Path) -> bool {
    let ended = driver::not_run(s0.clone(), "retry checkout not proved as the head");
    let mut hub = crate::admit::BusHub {
        bus,
        show: |_| async {},
    };
    crate::admit::release_lead(&mut hub, dir, key, &ended, Some(seq)).await
}

/// `coord.ahead.<repo>` names `job` as stopping: one read. `None`: the queue cannot be
/// decoded, which tells nothing.
async fn ahead_stopping(bus: &Bus, job: &BuildJob) -> hgl_ai_bus::Result<Option<bool>> {
    let key = format!("coord.ahead.{}", job.repo);
    Ok(match bus.state_get(&key).await? {
        Some(entry) => ahead_queue_stops(&entry.value, &job.id),
        None => Some(false),
    })
}

fn ahead_queue_stops(value: &str, id: &str) -> Option<bool> {
    #[derive(serde::Deserialize)]
    struct Queue {
        #[serde(default)]
        stopping: BTreeSet<String>,
    }
    serde_json::from_str::<Queue>(value)
        .ok()
        .map(|q| q.stopping.contains(id))
}

/// BUILD-15's same-tree veto, read for a gate about to attach or take a pass
/// (hgl-ai#2354).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Veto {
    /// No failure of its tree: it may attach or take a pass.
    Clear,
    /// A failure of its tree, or an answer that cannot be trusted: it builds, leading its
    /// head's record, so its own result replaces the evidence the record holds.
    Failed,
    /// The hub did not answer, or the job stopped: it is retried, never run beside the
    /// record unrecorded.
    Retry,
}

/// The veto a read of the pull request's verdicts gives; `None`: the stop budget ran out.
fn veto_of(read: Option<Result<bool, store::StoreError>>) -> Veto {
    match read {
        Some(Ok(false)) => Veto::Clear,
        Some(Ok(true)) => Veto::Failed,
        Some(Err(e)) if transient(&e) => Veto::Retry,
        Some(Err(_)) => Veto::Failed,
        None => Veto::Retry,
    }
}

/// BUILD-15's same-tree veto for `job` ([`store::SameTree`]), read now under the stop
/// budget.
async fn same_tree_veto(
    bus: &Bus,
    job: &BuildJob,
    recipe: u64,
    tree: &str,
    budget: &StopBudget,
) -> Veto {
    let Some(name) = job.verdict.as_deref() else {
        return Veto::Failed;
    };
    let same = store::SameTree {
        repo: &job.repo,
        pr: job.issue,
        name,
        recipe,
        tree,
    };
    let read = budget.run(same.failed(bus)).await;
    if let Some(Err(e)) = &read {
        tracing::warn!("{}: reading the same-tree verdicts: {e}", job.id);
    }
    veto_of(read)
}

/// A gate's head admission that failed. As an author job's claim, a hub that does not
/// answer retries the job: an older record is never left to answer beside a judgement
/// made unrecorded. Any other error runs it unrecorded (BUILD-26 guarantee 3).
fn gate_admission_failed(e: &store::StoreError, followed: bool) -> Shared {
    if transient(e) {
        Shared::Retry
    } else {
        Shared::Run {
            followed,
            led: None,
        }
    }
}

/// The leader a gate's attempt starts attached to: the one an earlier attempt attached
/// to, else the one its delivery observed under the same record (hgl-ai#2354), as named
/// now. Either is only an observation: admission checks it against the record after the
/// gate's own proof.
fn first_attachment(
    restored: Option<String>,
    observed: Option<&Observed>,
    key: &str,
) -> Option<String> {
    restored.or_else(|| observed.filter(|o| o.key == key).map(Observed::leader))
}

/// A gate's head record and the leader its delivery saw there (hgl-ai#2354): one running
/// at intake, or an author job of the head dispatched on this lane and not yet admitted.
/// That one's claim names the leader it ends up with, before the gate's claim reads it.
struct Observed {
    key: String,
    leader: watch::Receiver<String>,
}

impl Observed {
    fn running(key: String, leader: String) -> Observed {
        Observed {
            key,
            leader: watch::channel(leader).1,
        }
    }

    fn leader(&self) -> String {
        self.leader.borrow().clone()
    }
}

/// An author job of the head under `key` was dispatched and is not yet admitted
/// (`leader` names it, then the leader its claim follows): every held gate of that head
/// observes it, so it waits for its result rather than running the recipe again
/// (hgl-ai#2354).
fn observe_starting<'a>(
    held: impl Iterator<Item = &'a mut Submission>,
    key: &str,
    leader: &watch::Receiver<String>,
) {
    for sub in held.filter(|sub| sub.head.as_deref() == Some(key)) {
        sub.observed = Some(Observed {
            key: key.to_string(),
            leader: leader.clone(),
        });
    }
}

/// Admit a gate job whose checkout is prepared under its head's identity
/// (hgl-ai#2354). The proof comes first: the prepared checkout must be the head
/// itself, `base` its ancestor, clean, submodules present. BUILD-15's veto follows: a
/// failure of that tree for this pull request and verdict name makes it lead the head's
/// record and build. Only then may it join an author job of the head, or another gate
/// whose pass ran every step, on this lane. Each attachment renews its `running`
/// verdict; `bound` is the one it confirmed before. An answer takes the leader's steps
/// and the merged base and tree the gate itself prepared, after its own offline Cargo
/// preflight, the veto read anew and a final read of an ahead job's stop. Admission,
/// its writes and every read after a stop run in the job's stop budget (hgl-ai#1699).
/// Any doubt runs it; a hub that does not answer retries it.
#[allow(clippy::too_many_arguments)]
async fn share_head(
    bus: &Arc<Bus>,
    lane: &Lane,
    settings: &Settings,
    job: &BuildJob,
    stored: &store::Stored,
    s0: &Summary,
    ws: &Workspace,
    cancel: &Cancel,
    budget: &StopBudget,
    seq: u64,
    bound: Option<chrono::DateTime<chrono::Utc>>,
    observed: Option<&Observed>,
) -> Shared {
    use crate::admit::{self, Outcome, Renewal};
    let run = Shared::Run {
        followed: false,
        led: None,
    };
    let Some((identity, mut me)) = gate_identity(lane, settings, job, stored) else {
        return run;
    };
    me.delivery = Some(seq);
    me.bound = bound;
    let Some(tree) = prove_head(lane, job, ws).await else {
        return run;
    };
    match same_tree_veto(bus, job, stored.revision, &tree, budget).await {
        Veto::Clear => {}
        Veto::Failed => me.fresh = true,
        Veto::Retry => return Shared::Retry,
    }
    let dir = lane.logs.join(&job.id);
    let key = identity.key();
    let attached = first_attachment(admit::restore_attached(&dir, &key), observed, &key);
    // A landed or closed ahead pull request stops its follower as it would its steps.
    let closed = Arc::new(AtomicBool::new(false));
    let watch = job.at_ready.then(|| {
        let (bus, job, closed) = (bus.clone(), job.clone(), closed.clone());
        tokio::spawn(async move {
            if ahead_stop(&bus, &job).await.unwrap_or(false) {
                closed.store(true, Ordering::SeqCst);
            }
        })
    });
    let followed = AtomicBool::new(false);
    let platform = lane.exec.platform();
    let mut hub = admit::BusHub {
        bus,
        show: |a: hgl_ai_proto::build::Admission| {
            followed.store(true, Ordering::SeqCst);
            if let Err(e) = admit::save_attached(&dir, &key, &a.leader) {
                tracing::warn!("{}: recording its attachment: {e}", job.id);
            }
            let mut running = s0.clone();
            running.base_sha = ws.base_sha.clone();
            // Another leader may outlast the bound the verdict holds: renew it from now
            // at each attachment (BUILD-15). Confirmed only once written.
            let bound =
                admit::attached_until(plan_budget(&stored.recipe, platform), chrono::Utc::now());
            let until = hgl_ai_proto::utc_stamp(bound);
            let mut s = running.clone();
            s.reason = Some(format!("attached to build {} on {}", a.leader, a.label));
            async move {
                // Under the job's stop budget, as its other writes (hgl-ai#1699).
                let wrote = budget
                    .run(async {
                        if let Err(e) = store::run_put_claimed(bus, &s, job, seq).await {
                            tracing::warn!("writing run {}: {e}", s.id);
                        }
                        if cancel.is_cancelled() {
                            return false;
                        }
                        match store::verdict_put_claimed(bus, job, &running, Some(until), seq).await
                        {
                            Ok(written) => written,
                            Err(e) => {
                                tracing::warn!("writing the verdict of {}: {e}", job.id);
                                false
                            }
                        }
                    })
                    .await;
                if wrote == Some(true) {
                    Renewal::Until(bound)
                } else {
                    Renewal::Failed
                }
            }
        },
    };
    let admitted = Box::pin(admit_within(
        budget,
        &mut hub,
        &me,
        &identity,
        &lane.admission,
        attached,
        || cancel.is_cancelled() || closed.load(Ordering::SeqCst),
    ))
    .await;
    if let Some(w) = watch {
        w.abort();
    }
    let followed = followed.load(Ordering::SeqCst);
    let answer = match admitted {
        // The stop budget ran out on the hub.
        None => return Shared::Retry,
        Some(Ok(Some(Outcome::Answer(leader, how)))) => {
            let now = chrono::Utc::now();
            Some(admit::gate_answer(
                s0.clone(),
                &leader,
                how,
                now,
                ws.base_sha.clone(),
                &tree,
            ))
        }
        Some(Ok(None)) => None,
        Some(other) => return gate_ran(lane, job, &dir, stored.revision, other, followed),
    };
    // `Some(true)`: an answer verified against the gate's checkout.
    let answered = answer.as_ref().map(Option::is_some);
    // What an answer meets in order: the gate's own prerequisite (the reused pass never
    // checked the offline Cargo cache this gate needs, BUILD-15), then the veto read
    // anew, so a failure of its tree recorded while it followed or while the preflight
    // ran still refuses the pass, then the stop as recorded now. A stop recorded while
    // either ran still wins. A watch still subscribing, a cached pass returned at once
    // or a long preflight never lets a pass past it. A queue that cannot be read or
    // decoded, in the stop budget, authorises nothing.
    let (preflight, veto, stopping) = Box::pin(check_answer(
        async {
            if answered != Some(true) || cancel.is_cancelled() {
                return None;
            }
            let (ex, w, log, c) = (
                lane.exec.clone(),
                ws.clone(),
                dir.join("cargo-preflight.log"),
                cancel.clone(),
            );
            blocking(move || ex.gate_preflight(&w, &log, &c)).await
        },
        async {
            if answered == Some(true) {
                same_tree_veto(bus, job, stored.revision, &tree, budget).await
            } else {
                Veto::Clear
            }
        },
        async {
            if !job.at_ready {
                Some(false)
            } else if closed.load(Ordering::SeqCst) {
                Some(true)
            } else {
                budget
                    .run(ahead_stopping(bus, job))
                    .await
                    .and_then(Result::ok)
                    .flatten()
            }
        },
    ))
    .await;
    match settle_checked(answered, veto, stopping, cancel.is_cancelled()) {
        Settle::Run => Shared::Run {
            followed,
            led: None,
        },
        Settle::Retry => Shared::Retry,
        Settle::Stopped => Shared::Answer(Box::new(stopped_after_closure(s0.clone()))),
        Settle::Lead => {
            // The vetoed pass still answers from the record: lead it, so this build's
            // result replaces it.
            tracing::info!(builder = %lane.label, "{}: a failure of its tree vetoes the pass it was answered with", job.id);
            me.fresh = true;
            let mut hub = admit::BusHub {
                bus,
                show: |_| async {},
            };
            let led = admit_within(
                budget,
                &mut hub,
                &me,
                &identity,
                &lane.admission,
                None,
                || cancel.is_cancelled(),
            )
            .await;
            match led {
                None | Some(Ok(None)) => Shared::Retry,
                Some(other) => gate_ran(lane, job, &dir, stored.revision, other, followed),
            }
        }
        Settle::Answer => {
            if let Some(why) = preflight {
                let mut own = s0.clone();
                own.base_sha = ws.base_sha.clone();
                return Shared::Answer(Box::new(driver::not_run(own, why)));
            }
            let s = answer.flatten().expect("a verified answer");
            if let Some(r) = &s.reused {
                tracing::info!(builder = %lane.label, "{}: {} build {} of its head", job.id, r.how.as_str(), r.from);
            }
            Shared::Answer(Box::new(s))
        }
    }
}

/// A gate's head admission in the job's stop budget (hgl-ai#1699): `None` once the
/// budget since its stop is spent, whatever hub read or write was pending.
async fn admit_within<H: crate::admit::Hub>(
    budget: &StopBudget,
    hub: &mut H,
    me: &crate::admit::Me,
    identity: &crate::admit::Identity,
    policy: &crate::admit::Policy,
    attached: Option<String>,
    cancelled: impl Fn() -> bool,
) -> Option<Result<Option<crate::admit::Outcome>, store::StoreError>> {
    budget
        .run(crate::admit::admit(
            hub, me, identity, policy, attached, cancelled,
        ))
        .await
}

/// A gate admitted to run: leading its head's record (kept for its retry), unrecorded,
/// or after an admission error.
fn gate_ran(
    lane: &Lane,
    job: &BuildJob,
    dir: &Path,
    revision: u64,
    admitted: Result<Option<crate::admit::Outcome>, store::StoreError>,
    followed: bool,
) -> Shared {
    use crate::admit::Outcome;
    match admitted {
        Ok(Some(Outcome::Run(Some(led)))) => {
            if let Err(e) = crate::admit::save_lead(dir, &led, revision) {
                tracing::warn!("{}: recording its admission: {e}", job.id);
            }
            Shared::Run {
                followed,
                led: Some(led),
            }
        }
        Err(e) => {
            tracing::warn!(builder = %lane.label, "admitting gate {} by its head: {e}", job.id);
            gate_admission_failed(&e, followed)
        }
        Ok(_) => Shared::Run {
            followed,
            led: None,
        },
    }
}

/// The checks a gate's answer meets after admission, in this order (hgl-ai#2354): its
/// own preflight, BUILD-15's veto read once the preflight ended, then the stop.
async fn check_answer<T>(
    preflight: impl std::future::Future<Output = T>,
    veto: impl std::future::Future<Output = Veto>,
    stop: impl std::future::Future<Output = Option<bool>>,
) -> (T, Veto, Option<bool>) {
    let preflight = preflight.await;
    let veto = veto.await;
    (preflight, veto, stop.await)
}

/// [`settle_head`] with the veto read after the preflight: a failure of its tree turns
/// an answer into a build that leads the head's record; a veto that could not be read
/// gives no answer.
fn settle_checked(
    answered: Option<bool>,
    veto: Veto,
    stopping: Option<bool>,
    cancelled: bool,
) -> Settle {
    let vetoed = answered == Some(true) && veto == Veto::Failed;
    let answered = match (answered, veto) {
        (Some(true), Veto::Failed) => Some(false),
        (Some(true), Veto::Retry) => None,
        (a, _) => a,
    };
    match settle_head(answered, stopping, cancelled) {
        Settle::Run if vetoed => Settle::Lead,
        other => other,
    }
}

fn settle_failed_gate(gate: bool, fenced: bool, summary: &mut Summary) -> bool {
    if !gate || fenced || !summary.steps.iter().any(|s| s.status == StepStatus::Fail) {
        return false;
    }
    // A host OOM invalidates the gate even if a sibling already failed.
    if summary.status == BuildStatus::NotRun
        && summary.reason.as_deref() == Some(hgl_ai_proto::build::HOST_OOM)
    {
        return true;
    }
    // A sibling may have lost its connection and left a partial aggregate.
    summary.status = BuildStatus::Fail;
    summary.ended_at.get_or_insert_with(utc_now_stamp);
    true
}

/// A dropped remote returns a partial summary. A closed PR never needs
/// the retry checkout, even if the drop raced the stop signal.
fn stopped_after_closure(mut s: Summary) -> Summary {
    for step in &mut s.steps {
        if step.status == StepStatus::Running {
            step.status = StepStatus::Stopped;
        }
    }
    s.status = BuildStatus::Stopped;
    s.reason = Some("ahead pull request landed or closed".into());
    s.ended_at.get_or_insert_with(utc_now_stamp);
    s
}

/// Subscribe before reading so a closure during checkout is also observed.
async fn ahead_stop(bus: &Bus, job: &BuildJob) -> hgl_ai_bus::Result<bool> {
    let key = format!("coord.ahead.{}", job.repo);
    let mut changes = bus.state_watch(&[&key]).await?;
    loop {
        if ahead_stopping(bus, job).await? == Some(true) {
            return Ok(true);
        }
        if changes.next().await.transpose()?.is_none() {
            return Ok(false);
        }
    }
}

fn tools_known(r: &BuilderRecord, settings: &Settings) -> bool {
    settings
        .toolchains
        .iter()
        .all(|t| r.toolchains.contains_key(t) || r.missing_toolchains.contains(t))
}

/// Resolve the same inputs at inbox acceptance and again at claim. The
/// submission decision governs queue order only. The claim governs evidence.
fn identity(
    lane: &Lane,
    settings: &Settings,
    job: &BuildJob,
    stored: &store::Stored,
) -> Option<(crate::admit::Identity, crate::admit::Me)> {
    admission_identity(lane, settings, job, stored, crate::admit::Identity::of)
}

/// A gate job's identity once its prepared checkout is its head (hgl-ai#2354): the
/// head's, shared with the author jobs of that head. It holds its slot throughout.
fn gate_identity(
    lane: &Lane,
    settings: &Settings,
    job: &BuildJob,
    stored: &store::Stored,
) -> Option<(crate::admit::Identity, crate::admit::Me)> {
    let (identity, mut me) =
        admission_identity(lane, settings, job, stored, crate::admit::Identity::gate)?;
    me.gate = true;
    Some((identity, me))
}

type IdentityOf =
    fn(&BuildJob, u64, &[&str], &crate::admit::LaneFacts) -> Option<crate::admit::Identity>;

fn admission_identity(
    lane: &Lane,
    settings: &Settings,
    job: &BuildJob,
    stored: &store::Stored,
    of: IdentityOf,
) -> Option<(crate::admit::Identity, crate::admit::Me)> {
    use crate::admit;
    if !lane.admission.dedupe {
        return None;
    }
    let plan = admit::admission_plan(job, &stored.recipe, lane.exec.platform())?;
    let names: Vec<&str> = plan.iter().map(|st| st.name.as_str()).collect();
    let needs: Vec<crate::recipe::Need> = plan.iter().flat_map(|st| st.needs()).collect();
    let r = lane.record();
    // The configured tools (probed with their versions) and the tools the plan needs: not
    // every recipe's tools, which change as other repositories' recipes are activated.
    // Before the configured tools are probed, the lane's tools are unknown: not admitted.
    let needed: BTreeSet<&str> = needs
        .iter()
        .filter_map(|n| match n {
            crate::recipe::Need::Tool(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    if !tools_known(&r, settings) {
        return None;
    }
    let mut toolchains: std::collections::BTreeMap<String, String> = r
        .toolchains
        .into_iter()
        .filter(|(t, _)| settings.toolchains.contains(t) || needed.contains(t.as_str()))
        .collect();
    for t in &settings.toolchains {
        if r.missing_toolchains.contains(t) {
            toolchains.insert(t.clone(), "missing".into());
        }
    }
    let facts = admit::LaneFacts {
        // Admission precedes checkout, so bind the entire marked set. A
        // changed commit under the same tag must invalidate a previous pass.
        sdk_commits: if plan.iter().any(|s| driver::needs_hgraph(s)) {
            let inventory = lane.exec.hgraph_inventory()?;
            if inventory.is_empty() {
                return None;
            }
            inventory
        } else {
            Default::default()
        },
        label: lane.label.clone(),
        sdks: lane
            .exec
            .sdk_names()
            .into_iter()
            .map(|n| {
                let prefix = lane.exec.sdk(&n).unwrap_or_default();
                (n, prefix)
            })
            .collect(),
        platform: r.platform.as_str().to_string(),
        arch: r.arch,
        executor: r.executor,
        image_digest: r.image_digest,
        toolchains,
    };
    let identity = of(job, stored.revision, &names, &facts)?;
    let me = admit::Me {
        handover: None,
        has_slot: true,
        gate: false,
        delivery: None,
        fresh: false,
        bound: None,
        id: job.id.clone(),
        label: lane.label.clone(),
        budget: running_budget(&plan),
    };
    Some((identity, me))
}

/// What admission (BUILD-26) made of a claimed job.
enum Admitted {
    Run,
    Answer(Box<Summary>),
    /// Back to the inbox: its builder stops, or the hub did not answer.
    Retry,
}

/// Admit a claimed non-gate job (BUILD-26, hgl-ai#1662): lead its identity's record
/// (naming it in the job's log directory for [`publication::complete`]), follow the
/// identical build running, or answer from its recent pass.
#[allow(clippy::too_many_arguments)]
async fn admit(
    bus: &Bus,
    lane: &Lane,
    settings: &Settings,
    job: &BuildJob,
    stored: &store::Stored,
    s0: &Summary,
    cancel: &Cancel,
    seq: u64,
    submission: &mut Submission,
) -> Admitted {
    use crate::admit::{self, Outcome};
    let dir = lane.logs.join(&job.id);
    let Some((identity, mut me)) = identity(lane, settings, job, stored) else {
        return Admitted::Run;
    };
    let key = identity.key();
    me.delivery = Some(seq);
    me.has_slot = submission.share.is_none();
    if submission.key.as_deref() == Some(key.as_str()) {
        me.handover.clone_from(&submission.handover);
    } else if !me.has_slot {
        return Admitted::Retry;
    }
    let attached = match &submission.share {
        Some(Share::Attached(id)) => Some(id.clone()),
        Some(Share::Starting(rx)) => Some(rx.borrow().clone()),
        _ => admit::restore_attached(&dir, &key),
    };
    let mut hub = admit::BusHub {
        bus,
        show: |a: hgl_ai_proto::build::Admission| {
            submission.following(&a.leader);
            // Kept for a later attempt: its leader's result decides this job.
            if let Err(e) = admit::save_attached(&dir, &key, &a.leader) {
                tracing::warn!("{}: recording its attachment: {e}", job.id);
            }
            let mut s = s0.clone();
            s.reason = Some(format!("attached to build {} on {}", a.leader, a.label));
            async move {
                if let Err(e) = store::run_put_claimed(bus, &s, job, seq).await {
                    tracing::warn!("writing run {}: {e}", s.id);
                }
            }
        },
    };
    let admitted = admit::admit(&mut hub, &me, &identity, &lane.admission, attached, || {
        cancel.is_cancelled()
    })
    .await;
    match admitted {
        Ok(Some(Outcome::Run(Some(led)))) => {
            if let Err(e) = admit::save_lead(&dir, &led, stored.revision) {
                tracing::warn!("{}: recording its admission: {e}", job.id);
            }
            Admitted::Run
        }
        Ok(Some(Outcome::Run(None))) => Admitted::Run,
        Ok(Some(Outcome::Answer(leader, how))) => {
            tracing::info!(builder = %lane.label, "{}: {} build {}", job.id, how.as_str(), leader.id);
            Admitted::Answer(Box::new(admit::answer(
                s0.clone(),
                &leader,
                how,
                chrono::Utc::now(),
            )))
        }
        Ok(None) => Admitted::Retry,
        Err(e) if transient(&e) => {
            tracing::warn!(builder = %lane.label, "admitting {}: {e}; retrying", job.id);
            Admitted::Retry
        }
        Err(e) => {
            tracing::warn!(builder = %lane.label, "admitting {}: {e}; running unrecorded", job.id);
            Admitted::Run
        }
    }
}

/// Redelivery keeps the original note, even after hours of execution.
/// Count only the current wait. A lost requeue write leaves no start for it.
fn attempt_wait(
    enqueued: &str,
    previous: Option<&(Summary, u64)>,
    history: &[hgl_ai_bus::BuildEntry],
    now: DateTime<chrono::Utc>,
) -> Option<u64> {
    match previous {
        None => queued_ms(enqueued, now),
        Some((s, rev)) if s.status == BuildStatus::Queued => {
            queued_ms(store::queue_origin(*rev, history)?.stamp(enqueued), now)
        }
        Some(_) => None,
    }
}

/// How long a job waited, from its queue stamp (whole seconds) to `now`, in milliseconds:
/// zero when the clocks disagree, `None` for a stamp that is none (hgl-ai#1321).
fn queued_ms(created_at: &str, now: chrono::DateTime<chrono::Utc>) -> Option<u64> {
    let at = hgl_ai_proto::parse_stamp(created_at)?;
    Some(u64::try_from((now - at).num_milliseconds()).unwrap_or(0))
}

/// The build ended by itself, passed, failed or not run, with no step stopped part way: its
/// slot is kept for the change's next build (hgl-ai#1065). A stopped one is not.
fn ran_to_end(s: &Summary) -> bool {
    matches!(
        s.status,
        BuildStatus::Pass | BuildStatus::Fail | BuildStatus::NotRun
    ) && !s
        .steps
        .iter()
        .any(|x| matches!(x.status, StepStatus::Stopped | StepStatus::Running))
}

/// A started build cancelled at the handover deadline (hgl-ai#1122) ends `stopped`, final:
/// the sender may run it again; never back to the inbox, where the incoming builder would
/// run its steps again unasked. `None` (back to the inbox) otherwise, or before any step.
/// An earlier failed step keeps its `fail` verdict (hgl-ai#306): the deadline stopped the
/// later steps, not the failure.
fn stopped_at_deadline(lane: &Lane, started: Option<Summary>) -> Option<Summary> {
    let s = started.filter(|s| !s.steps.is_empty() && lane.expired.load(Ordering::SeqCst))?;
    Some(stop_at_deadline(s))
}

/// The final summary of a build the handover deadline ended: steps still running
/// become `stopped`, and the overall verdict follows the steps, so an earlier
/// failed step keeps its `fail` (hgl-ai#306).
fn stop_at_deadline(mut s: Summary) -> Summary {
    for step in &mut s.steps {
        if step.status == StepStatus::Running {
            step.status = StepStatus::Stopped;
        }
    }
    s.status = crate::summary::overall(&s.steps);
    s.ended_at.get_or_insert_with(utc_now_stamp);
    if s.status == BuildStatus::Stopped {
        s.reason = Some("stopped at the outgoing builder's handover deadline".into());
    }
    s
}

/// A gate build only on a builder of the platform its verdict names: no builder speaks
/// for another platform.
/// Whether `sender` is a seat that a bridge advertises, other than the controller's
/// (hgl-ai#2471): the hub's host records name each seat and its role. The controller, an
/// operator's host and anything unadvertised are not, and their jobs run as asked.
async fn sender_is_seat(bus: &Bus, sender: &Seat) -> Result<bool, hgl_ai_bus::BusError> {
    Ok(bus.hosts().await?.iter().any(|h| {
        h.seats
            .iter()
            .any(|s| &s.seat == sender && s.role != hgl_ai_proto::Role::Controller)
    }))
}

fn check_verdict(lane: &Lane, job: &BuildJob) -> Result<(), String> {
    let Some(v) = &job.verdict else {
        return Ok(());
    };
    let p = lane.exec.platform();
    if verdict_platform(v) != Some(p) {
        return Err(format!("verdict {v} is not this builder's platform ({p})"));
    }
    Ok(())
}

/// The request a log directory belongs to: the job as it came.
const REQUEST_FILE: &str = "request.json";

pub(crate) fn saved_request(dir: &Path) -> Option<BuildJob> {
    std::fs::read(dir.join(REQUEST_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

pub(crate) fn has_request(dir: &Path, run: &Summary) -> bool {
    saved_request(dir).is_some_and(|job| store::matches_request(&job, run))
}

/// What to do with a checked job.
enum Claim {
    /// Build it (a new request, or one stopped before its end).
    Run,
    /// The same request ended here before (a redelivery): publish that result.
    Saved(Box<Summary>),
}

/// The most jobs a lane holds accepted and not started; more wait in its inbox, unseen.
const HELD_MAX: usize = 64;
/// The longest a lane spends signalling the hub about all the jobs it holds at once.
const HUB_SIGNALS: Duration = Duration::from_secs(5);

/// In a job's log directory: a provisional claim (delivery sequence) or a
/// job stopped to run again (empty). The hub may still show it running
/// if the queued write did not land. A start of the builder
/// leaves that record for the redelivery to claim, where it would stop it as `owner
/// restarted`, and a sweep as stale, for [`REQUEUE_GRACE`], after which the delivery is
/// gone (hgl-ai#1699). Cleared when the job is claimed again.
const REQUEUED_MARKER: &str = "requeued";

fn mark_requeued(log_dir: &Path) {
    // Never creates the directory: one without the request file is another request's.
    if let Err(e) = std::fs::write(log_dir.join(REQUEUED_MARKER), b"") {
        tracing::warn!("marking {} to run again: {e}", log_dir.display());
    }
}

/// How long after the marker the redelivery can still come: a lost NAK, a delivery
/// waiting behind a busy slot or a held queue, however long, until the hub's stream has
/// dropped the job's note.
const REQUEUE_GRACE: Duration = hgl_ai_bus::NOTES_MAX_AGE;

/// Whether recovery (a start or a sweep) leaves the run to its redelivery. Takes the run's
/// idle guard: the job writes its marker before it releases the guard, so a check made
/// while holding it cannot miss a marker that is on its way.
fn requeued(log_dir: &Path, _idle: &orphan::Idle) -> bool {
    marker_live(&log_dir.join(REQUEUED_MARKER))
}

/// An interrupted claim or publication can still be recovered while the
/// stream retains the request. On an uncertain read, keep the evidence.
fn marker_live(path: &Path) -> bool {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) => return e.kind() != std::io::ErrorKind::NotFound,
    };
    meta.modified()
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_none_or(|age| age < REQUEUE_GRACE)
}

/// The hub writes of one job after it is cancelled: they share [`HUB_SIGNALS`] from the
/// moment of cancellation, a write already waiting on the hub included, so a lane stopping
/// for a partition or a lost lease waits that long once, not the hub's request timeout for
/// each write. Before cancellation a write runs as it is. A clone shares the deadline.
#[derive(Clone)]
struct StopBudget {
    at: Arc<std::sync::OnceLock<tokio::time::Instant>>,
    cancelled: watch::Receiver<bool>,
    _hook: Arc<crate::exec::Hook>,
}

impl StopBudget {
    fn new(cancel: &Cancel) -> StopBudget {
        let at = Arc::new(std::sync::OnceLock::new());
        let (tx, cancelled) = watch::channel(false);
        let hook = {
            let at = at.clone();
            cancel.hook(move || {
                let _ = at.set(tokio::time::Instant::now() + HUB_SIGNALS);
                tx.send_replace(true);
            })
        };
        StopBudget {
            at,
            cancelled,
            _hook: Arc::new(hook),
        }
    }

    /// `fut`'s answer, `false` once the budget since cancellation is spent: not awake, or
    /// not published (the saved result is for the redelivery).
    async fn holds(&self, fut: impl std::future::Future<Output = bool>) -> bool {
        self.run(fut).await == Some(true)
    }

    /// `fut`, or `None` once the budget since cancellation is spent.
    async fn run<T>(&self, fut: impl std::future::Future<Output = T>) -> Option<T> {
        let mut cancelled = self.cancelled.clone();
        tokio::pin!(fut);
        let at = match self.at.get() {
            Some(at) => *at,
            None => {
                tokio::select! {
                    r = &mut fut => return Some(r),
                    _ = cancelled.wait_for(|c| *c) => {}
                }
                self.at
                    .get()
                    .copied()
                    .unwrap_or_else(|| tokio::time::Instant::now() + HUB_SIGNALS)
            }
        };
        tokio::time::timeout_at(at, fut).await.ok()
    }
}

/// How long a job handed back at the held limit stays away: pulls in between can bring
/// the older job the lane waits for.
const RETURN_DELAY: Duration = Duration::from_secs(1);
/// Beyond its held limit and slots, how many more jobs a lane's inbox hands out
/// unacknowledged: those handed back at the limit, and older ones held elsewhere.
pub const RECOVERY_ALLOWANCE: usize = 4;

/// Only deliveries within the held limit are available for ranking.
fn held_order(held: &std::collections::BTreeMap<u64, Held>) -> Vec<u64> {
    let mut order: Vec<_> = held.keys().copied().collect();
    order.sort_unstable_by_key(|seq| held[seq].job.queue_order(*seq));
    order
}

type Starting = std::collections::BTreeMap<String, watch::Receiver<String>>;

enum Share {
    Starting(watch::Receiver<String>),
    Attached(String),
    Pass,
}

/// Maximum loop-pass retries for a retryable hub read error during [`submit`], so a
/// persistent error never wedges the oldest held job ahead of later work.
const SUBMIT_RETRIES: u8 = 3;

#[derive(Default)]
struct Submission {
    key: Option<String>,
    revision: Option<u64>,
    share: Option<Share>,
    starting: Option<watch::Sender<String>>,
    handover: Option<crate::admit::HandoverCheck>,
    /// A gate's head record (hgl-ai#2354): its key, kept from intake.
    head: Option<String>,
    /// The leader a gate's delivery observed under its head's record: checked against the
    /// record after the gate's own proof, so its result answers it even with no pass
    /// window ([`observe_starting`]).
    observed: Option<Observed>,
    /// Remaining loop-pass retries after a retryable hub read timeout at intake;
    /// once zero, queue publication and dispatch proceed normally.
    retries_left: u8,
}

impl Submission {
    fn pending(&self) -> bool {
        self.retries_left > 0
    }

    /// A slot holder that follows another job has finished claiming. Wake
    /// its subscribers now, naming the actual leader even if it ends before
    /// their next read. Later arrivals can read the admission directly.
    fn following(&mut self, leader: &str) {
        if let Some(tx) = self.starting.take() {
            tx.send_replace(leader.to_owned());
        }
    }
}

/// While the outgoing process drains, read each eligible held key once per
/// poll. The claim still verifies identity, evidence and the leader's budget.
async fn recheck_handover(bus: &Bus, held: &mut std::collections::BTreeMap<u64, Held>) {
    use crate::admit::{BusHub, Hub};
    let mut hub = BusHub {
        bus,
        show: |_| async {},
    };
    let mut leaders = std::collections::BTreeMap::new();
    for h in held.values_mut() {
        let sub = &mut h.submission;
        if sub.share.is_some() {
            continue;
        }
        let (Some(check), Some(key)) = (&sub.handover, &sub.key) else {
            continue;
        };
        if let std::collections::btree_map::Entry::Vacant(slot) = leaders.entry(key) {
            let leader = hub
                .read(key)
                .await
                .ok()
                .flatten()
                .filter(|(a, _)| {
                    a.v == hgl_ai_proto::build::ADMISSION_VERSION
                        && hgl_ai_proto::build::admission_key(&a.identity) == *key
                })
                .map(|(a, _)| a.leader);
            slot.insert(leader);
        }
        if let Some(leader) = &leaders[key]
            && leader != &h.job.id
            && check.newer(leader)
        {
            sub.share = Some(Share::Attached(leader.clone()));
        }
    }
}

/// A gate's intake (hgl-ai#2354): its head's record, and the leader observed under it:
/// an author job of the head dispatched on this lane and not yet admitted, else one
/// running now. Only an observation: a gate still takes no place among the lane's
/// admissions, and its claim admits it afresh against the record after its own proof.
async fn observe_head(
    bus: &Bus,
    lane: &Lane,
    settings: &Settings,
    job: &BuildJob,
    starting: &Starting,
) -> (Option<String>, Option<Observed>) {
    use crate::admit;
    if !admit::shares_head(job) {
        return (None, None);
    }
    let Some(stored) = store::recipe_get(bus, &job.repo, None).await.ok().flatten() else {
        return (None, None);
    };
    let Some((identity, me)) = gate_identity(lane, settings, job, &stored) else {
        return (None, None);
    };
    let key = identity.key();
    if let Some(o) = starting_leader(starting, &key) {
        return (Some(key), Some(o));
    }
    let mut hub = admit::BusHub {
        bus,
        show: |_| async {},
    };
    let seen = admit::matching(&mut hub, &me, &identity, &lane.admission).await;
    (Some(key.clone()), observed_leader(seen, key))
}

/// An author job under `key` dispatched on this lane whose claim has not ended.
fn starting_leader(starting: &Starting, key: &str) -> Option<Observed> {
    starting
        .get(key)
        .filter(|rx| rx.has_changed().is_ok())
        .map(|rx| Observed {
            key: key.to_string(),
            leader: rx.clone(),
        })
}

/// The leader an intake read saw running: attachment, never a pass window's answer
/// or an error.
fn observed_leader(
    seen: Result<crate::admit::Match, store::StoreError>,
    key: String,
) -> Option<Observed> {
    match seen {
        Ok(crate::admit::Match::Hit(leader, hgl_ai_proto::build::ReuseKind::Attached)) => {
            Some(Observed::running(key, leader))
        }
        _ => None,
    }
}

/// The inbox delivery is durable until publication, including through handover.
/// Reconstruct this decision from that envelope on every delivery. Do not give
/// seats a write grant on the run or admission records.
async fn submit(
    bus: &Bus,
    lane: &Lane,
    settings: &Settings,
    job: &BuildJob,
    starting: &Starting,
    seq: u64,
    retries_left: u8,
) -> Submission {
    use crate::admit;
    if !lane.admission.dedupe || job.full {
        return Submission::default();
    }
    if job.verdict.is_some() {
        let (head, observed) = Box::pin(observe_head(bus, lane, settings, job, starting)).await;
        return Submission {
            head,
            observed,
            ..Submission::default()
        };
    }
    let stored = match store::recipe_get(bus, &job.repo, job.recipe_rev).await {
        Ok(Some(stored)) => stored,
        Ok(None) => return Submission::default(),
        Err(e) if retryable_read(&e) => {
            tracing::warn!(builder = %lane.label, "reading recipe for {}: {e}; retrying submission ({retries_left} left)", job.id);
            return Submission {
                retries_left,
                ..Submission::default()
            };
        }
        Err(_) => return Submission::default(),
    };
    if !matches!(
        Box::pin(store::rerun::failures(
            bus,
            job,
            lane.exec.platform(),
            stored.revision,
            Some(seq)
        ))
        .await,
        Ok(failed) if failed.is_empty()
    ) {
        return Submission::default();
    }
    let Some((identity, me)) = identity(lane, settings, job, &stored) else {
        return Submission::default();
    };
    let key = identity.key();
    let mut hub = admit::BusHub {
        bus,
        show: |_| async {},
    };
    let draining = lane.outgoing().is_some();
    let mut handover = None;
    let mut retry = 0;
    let share = if let Some(rx) = starting
        .get(&key)
        .filter(|rx| *rx.borrow() != job.id && rx.has_changed().is_ok())
    {
        Some(Share::Starting(rx.clone()))
    } else {
        match admit::matching(&mut hub, &me, &identity, &lane.admission).await {
            Ok(admit::Match::Hit(id, hgl_ai_proto::build::ReuseKind::Attached)) => {
                Some(Share::Attached(id))
            }
            Ok(admit::Match::Hit(..)) => Some(Share::Pass),
            Ok(admit::Match::Miss(previous)) => {
                if draining {
                    handover = Some(admit::HandoverCheck { previous });
                }
                None
            }
            Err(e) if retryable_read(&e) => {
                tracing::warn!(builder = %lane.label, "reading admission for {}: {e}; retrying submission ({retries_left} left)", job.id);
                retry = retries_left;
                None
            }
            Err(_) => None,
        }
    };
    Submission {
        key: Some(key),
        revision: Some(stored.revision),
        handover,
        share,
        starting: None,
        head: None,
        observed: None,
        retries_left: retry,
    }
}

/// Rank the actual start order, one place per eligible identity. Subscribers
/// of running or completed work need a place only while starts are paused.
fn places(
    held: &std::collections::BTreeMap<u64, Held>,
    order: &[u64],
    paused: bool,
) -> Vec<(u64, u32, u64)> {
    let mut leaders = std::collections::BTreeMap::new();
    let mut n = 0;
    let mut places = Vec::new();
    for &seq in order {
        let sub = &held[&seq].submission;
        if held[&seq].replay || (!paused && sub.share.is_some()) {
            continue;
        }
        let (place, leader) = if let Some(key) = &sub.key {
            *leaders.entry(key).or_insert_with(|| {
                n += 1;
                (n, seq)
            })
        } else {
            n += 1;
            (n, seq)
        };
        places.push((seq, place, leader));
    }
    places
}

/// A job a lane accepted from its inbox and has not started (hgl-ai#1530).
struct Held {
    d: Delivery,
    job: BuildJob,
    replay: bool,
    submission: Submission,
    /// The place and reason its hub record shows; `None` until written.
    shown: Option<(u32, String)>,
}

/// Check one delivery from the inbox: the build job to hold, or `None` once it is dealt
/// with (acknowledged, terminated or returned).
async fn accept(
    bus: &Arc<Bus>,
    lane: &Lane,
    settings: &Settings,
    d: &Delivery,
) -> Option<BuildJob> {
    if d.note.kind != Kind::Build {
        // `landed` or `closed`: a hint, never proof (notes are not authenticated,
        // hgl-ai#16). Cleanup requires GitHub to confirm the pull request ended.
        if d.note.kind.ends_task()
            && let (Some(ended), Some(repo)) = (&settings.pr_ended, d.note.repo.as_deref())
            && d.note.issue > 0
        {
            match store::verdicts_purge(bus, ended, repo, d.note.issue).await {
                Ok(None | Some(0)) => {}
                Ok(Some(n)) => {
                    tracing::info!(builder = %lane.label, "{repo} #{}: ended on GitHub; {n} gate build keys purged", d.note.issue)
                }
                Err(e) => {
                    tracing::warn!(builder = %lane.label, "purging gate build keys of {repo} #{}: {e}", d.note.issue)
                }
            }
        }
        let _ = d.ack().await;
        return None;
    }
    let job: BuildJob = match serde_json::from_str(d.note.body.trim()) {
        Ok(j) => j,
        Err(e) => {
            tracing::warn!(builder = %lane.label, seq = d.seq, "terminating a build note that is no job: {e}");
            let _ = d.term().await;
            return None;
        }
    };
    if job
        .check(&d.note)
        .and_then(|()| check_verdict(lane, &job))
        .is_err()
    {
        tracing::warn!(builder = %lane.label, seq = d.seq, "invalid build job");
        let _ = d.term().await;
        return None;
    }
    // A delivery already in the pull can arrive after the lane retires.
    if lane.gate() == Gate::Retired {
        let _ = d.nak(Duration::from_secs(5)).await;
        return None;
    }
    Some(job)
}

/// A redelivery while the original run is live goes back without credit.
/// Once the run releases its marker its ACK may still be in flight. Read the
/// summary *after* checking the lock: a published result precedes release.
/// Only retry publication for a final job, without crediting it anywhere.
async fn replay_only(bus: &Bus, lane: &Lane, job: &BuildJob, d: &Delivery) -> Option<bool> {
    if d.delivered <= 1 {
        return Some(false);
    }
    let _idle = match lane.runs.try_idle(&job.id) {
        Ok(Some(guard)) => guard,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!("checking redelivered build {}: {e}", job.id);
            return None;
        }
    };
    let dir = lane.logs.join(&job.id);
    if store::saved_builder_result(&dir, &job.id, Some(d.seq)).is_some() {
        return Some(true);
    }
    match store::completion_result(bus, &lane.label, job, d.seq).await {
        Ok(Some(_)) => return Some(true),
        Ok(None) => {}
        Err(e) => {
            tracing::warn!("checking completion for redelivered build {}: {e}", job.id);
            return None;
        }
    }
    match store::run_revision(bus, &job.id).await {
        Ok(Some((s, rev))) => {
            if s.status.is_final() || store::finishing(&s) || store::cancelling(&s) {
                return Some(true);
            }
            // Staging precedes the wake check and the publication seal.
            if s.status == BuildStatus::Running
                && store::saved_candidate(bus, &lane.label, job, d.seq)
                    .await
                    .ok()?
                    .is_some()
            {
                return Some(true);
            }
            // A restart interrupted the gate check or rollback. Restore
            // queue visibility under the idle guard for this delivery only.
            if s.status == BuildStatus::Running
                && s.host == lane.label
                && std::fs::read(dir.join(REQUEUED_MARKER)).is_ok_and(|v| v == d.seq.to_be_bytes())
                && has_request(&dir, &s)
                && crate::request::owns_delivery(bus, job, &lane.label, d.seq)
                    .await
                    .ok()?
            {
                let mut queued = crate::request::queued(job, &lane.record());
                queued.recipe_rev = s.recipe_rev;
                queued.reoffered_from = s.reoffered_from;
                queued.attempt = s.attempt;
                queued.previous_attempts = s.previous_attempts;
                store::rollback_claim(bus, &queued, rev, d.seq).await.ok()?;
            }
            Some(false)
        }
        Ok(None) => {
            // trim keeps active and queued runs while the job is retained.
            // Even a missing reply must not make a trimmed job run again.
            let key = hgl_ai_proto::build::run_key(&job.id);
            Some(bus.build_revision(&key).await.ok()? != 0)
        }
        Err(e) => {
            tracing::warn!("reading redelivered build {}: {e}", job.id);
            None
        }
    }
}

/// The hub's side of a lane's inbox that admission reads (hgl-ai#1530).
trait Outstanding {
    /// Deliveries handed out and not acknowledged, by any reader.
    async fn ack_pending(&mut self) -> hgl_ai_bus::Result<u64>;
    /// The lowest stream sequence the stream still keeps.
    async fn first_kept(&mut self) -> hgl_ai_bus::Result<u64>;
}

impl Outstanding for hgl_ai_bus::Inbox {
    async fn ack_pending(&mut self) -> hgl_ai_bus::Result<u64> {
        hgl_ai_bus::Inbox::ack_pending(self).await
    }
    async fn first_kept(&mut self) -> hgl_ai_bus::Result<u64> {
        hgl_ai_bus::Inbox::first_kept(self).await
    }
}

/// This process's share of its inbox's outstanding deliveries, as admission samples it.
struct Own<R: FnOnce() -> Vec<u64>> {
    /// The stream sequences of the jobs held, oldest first.
    held: Vec<u64>,
    /// The stream sequences of the jobs running now, sampled only after the hub answers.
    running: R,
}

/// Why the oldest held job must not start yet (hgl-ai#1530), or `None`; an error when the
/// hub or the run registry cannot be read (the lane waits on that too).
///
/// The hub's count of deliveries handed out is read first, then the lowest sequence the
/// stream keeps. A delivery below it has aged out: the hub counts it no more and never
/// hands it out again. A job handed back that aged out is forgotten, not waited for (r23,
/// Forge 7770), and no aged-out delivery is credited, held, running here or elsewhere
/// (Forge 7789): a run outlives its delivery, and its credit would hide an older job.
/// Then:
/// - a job handed back that is older than all held starts first, once pulled again;
/// - a live run of an older builder process proves nothing about its delivery (it
///   acknowledges before it releases the run): nothing starts until it ends;
/// - any delivery the hub counts that neither this process (held, handed back, running)
///   nor the lane's other processes provably account for is older: a job a former process
///   took and never returned (it stopped first) or returned with a delay. It comes back
///   here when its `ack_wait` or delay ends; until then nothing newer starts.
async fn held_back<R: FnOnce() -> Vec<u64>>(
    inbox: &mut impl Outstanding,
    live: &Live,
    own: Own<R>,
    returned: &mut std::collections::BTreeSet<u64>,
) -> Result<Option<String>, String> {
    let pending = inbox
        .ack_pending()
        .await
        .map_err(|e| format!("reading the inbox's outstanding jobs: {e}"))?;
    // After the count: a delivery aging out in between is not credited while still counted,
    // and the lane waits a pass; never the other way round (r23).
    let first = inbox
        .first_kept()
        .await
        .map_err(|e| format!("reading what the notes stream keeps: {e}"))?;
    *returned = returned.split_off(&first);
    let Some(&first_held) = own.held.first() else {
        return Ok(None);
    };
    if returned.first().is_some_and(|&back| back < first_held) {
        return Ok(Some(
            "waiting for an earlier job it handed back to come back".into(),
        ));
    }
    unaccounted(pending, || {
        let local = own
            .held
            .into_iter()
            .chain(returned.iter().copied())
            .chain((own.running)());
        accounted(live, local, first)
    })
}

/// What the lane provably accounts for of its inbox's outstanding deliveries.
#[derive(Debug, PartialEq, Eq)]
enum Ours {
    /// This many, each still handed out.
    Counted(u64),
    /// This many runs of an older builder process are live: unknown (hgl-ai#1530 r23).
    Legacy(usize),
}

/// The deliveries this lane provably accounts for: `own` (this process's), and the runs
/// the lane's other processes hold now, from a fresh scan of the run registry; never the
/// heartbeat's cached count, which may be older (hgl-ai#1530 r23). Only runs of processes
/// that release a run before acknowledging its job ([`crate::live::RELEASED_FIRST`])
/// count, and only while the stream keeps their delivery (sequence `first` on). An older
/// builder acknowledges first, so while one of its runs is live the count proves nothing
/// ([`Ours::Legacy`]). A run file that cannot be read is an error.
fn accounted(live: &Live, own: impl IntoIterator<Item = u64>, first: u64) -> std::io::Result<Ours> {
    let others = live.others()?;
    Ok(match others.legacy() {
        0 => {
            // JetStream counts a stream sequence once across all its deliveries.
            let kept: BTreeSet<_> = own
                .into_iter()
                .chain(others.released_first)
                .filter(|&seq| seq >= first)
                .collect();
            Ours::Counted(kept.len() as u64)
        }
        n => Ours::Legacy(n),
    })
}

/// Why the hub's count of deliveries handed out (`pending`, read first) keeps the oldest
/// held job waiting, given what `ours` accounts for (sampled after, hgl-ai#1530 r23). A
/// delivery stops being counted as ours before it stops being pending
/// ([`publication::settle`]). A lane adds to its own only between these reads,
/// so every delivery sampled as ours was pending when the hub answered.
/// A job that ends in between leaves too many unaccounted (the lane waits a pass),
/// never too few (a newer job starting before an older one).
fn unaccounted(
    pending: u64,
    ours: impl FnOnce() -> std::io::Result<Ours>,
) -> Result<Option<String>, String> {
    match ours().map_err(|e| format!("reading the lane's runs: {e}"))? {
        Ours::Legacy(n) => Ok(Some(format!(
            "waiting for {n} jobs of an older builder process to end"
        ))),
        Ours::Counted(ours) => Ok(match pending.saturating_sub(ours) {
            0 => None,
            n => Some(format!(
                "waiting for {n} earlier jobs a former builder process took to come back"
            )),
        }),
    }
}

/// Return every held job to the inbox, at once and in order.
async fn release(held: &mut std::collections::BTreeMap<u64, Held>) {
    // Bounded: a lane stopping for a partition must not wait on the hub. A job not
    // returned comes back when its `ack_wait` ends.
    let by = tokio::time::Instant::now() + HUB_SIGNALS;
    for h in std::mem::take(held).into_values() {
        let _ = tokio::time::timeout_at(by, h.d.nak(Duration::ZERO)).await;
    }
}

/// Show each held job on the hub as queued, with its place and `why`, where that changed.
/// A failed write is tried again on the next pass.
async fn record_queued(
    bus: &Bus,
    lane: &Lane,
    held: &mut std::collections::BTreeMap<u64, Held>,
    places: &[(u64, u32, u64)],
    why: &str,
) {
    let mut builder = None;
    for &(seq, n, leader) in places {
        let reason = if leader == seq {
            why.to_owned()
        } else {
            format!(
                "attached to build {} on {}: {why}",
                held[&leader].job.id, lane.label
            )
        };
        let h = held.get_mut(&seq).expect("a held job");
        if h.submission.pending() {
            continue;
        }
        let place = (n, reason);
        if h.shown.as_ref() == Some(&place) {
            continue;
        }
        let b = builder.get_or_insert_with(|| lane.record());
        let mut s = crate::request::queued(&h.job, b);
        // First publication may be well after dispatch. run_put_queued
        // preserves an existing queue timestamp, including after a retry.
        s.started_at.clone_from(&h.d.note.created_at);
        s.recipe_rev = h.submission.revision;
        s.queue_position = Some(place.0);
        s.reason = Some(place.1.clone());
        let put = store::run_put_queued(bus, &s, &h.job, seq);
        match tokio::time::timeout(Duration::from_secs(5), put).await {
            // `false`: the run started, ended or moved; its record is not this lane's.
            Ok(Ok(_)) => h.shown = Some(place),
            Ok(Err(e)) => {
                tracing::warn!(builder = %lane.label, "recording queued build {}: {e}", h.job.id);
                return;
            }
            Err(_) => {
                tracing::warn!(builder = %lane.label, "recording queued build {}: no answer", h.job.id);
                return;
            }
        }
    }
}

/// Bind the job's id to this request: a new id gets a log directory holding the request;
/// a known id is this request again only if the request is the same (a redelivery or a
/// retry), and is refused when it is another, so no result answers a request it was not
/// built for.
fn claim(
    lane: &Lane,
    job: &BuildJob,
    required_delivery: Option<u64>,
    replay: bool,
) -> Result<Claim, String> {
    let dir = lane.logs.join(&job.id);
    let req = dir.join(REQUEST_FILE);
    match std::fs::read(&req) {
        Ok(b) => {
            let prev: BuildJob =
                serde_json::from_slice(&b).map_err(|e| format!("{}: {e}", req.display()))?;
            if prev != *job {
                return Err(format!("build id {} was used for another request", job.id));
            }
            Ok(
                store::saved_builder_result(&dir, &job.id, required_delivery)
                    .map(|s| Claim::Saved(Box::new(s)))
                    .unwrap_or(Claim::Run),
            )
        }
        Err(_) if dir.exists() => Err(format!(
            "build id {} has a log directory of another request",
            job.id
        )),
        Err(_) => {
            // A receipt-only replay has nothing to log. Recreating a bare
            // request directory would make it look unfinished forever.
            if !replay {
                save_request(&dir, job)?;
            }
            Ok(Claim::Run)
        }
    }
}

fn save_request(dir: &Path, job: &BuildJob) -> Result<(), String> {
    let bytes = serde_json::to_vec(job).map_err(|e| e.to_string())?;
    let req = dir.join(REQUEST_FILE);
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&req, bytes))
        .map_err(|e| format!("{}: {e}", req.display()))
}

/// Transport failure on a hub read (not a permanent NATS error such as an invalid KV key
/// or a permission violation).
fn retryable_read(e: &store::StoreError) -> bool {
    matches!(
        e,
        store::StoreError::Bus(hgl_ai_bus::BusError::Unreachable { .. })
    )
}

/// The hub may recover or the competing writer may finish before the next attempt.
fn transient(e: &store::StoreError) -> bool {
    matches!(
        e,
        store::StoreError::Bus(
            hgl_ai_bus::BusError::Unreachable { .. }
                | hgl_ai_bus::BusError::Nats(_)
                | hgl_ai_bus::BusError::Conflict { .. }
                | hgl_ai_bus::BusError::InvalidBuildMovement { .. }
        )
    )
}

/// Protect a saved result from concurrent log pruning until all recipients
/// have their receipts. The marker survives a restart and a retry.
const PUBLISHING: &str = "publishing";
/// A settled run whose summary did not fit on disk. Keep its step logs
/// under the same retention limit as a run with a summary.
const PUBLISHED: &str = "published";

/// Run the real publication path with a lane that has lost its sleep lease.
#[cfg(feature = "integration-tests")]
pub async fn retry_after_expiry_fixture(
    bus: &Bus,
    lane: &Lane,
    job: &BuildJob,
    s: &Summary,
    seq: u64,
) -> bool {
    matches!(
        publication::finish(bus, lane, job, s, &Cancel::default(), seq).await,
        Settlement::Retry
    )
}

/// Keep the newest `keep` build log directories under `root` (ids sort by start).
pub fn prune_logs(root: &std::path::Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| {
            e.file_type().is_ok_and(|t| t.is_dir())
                && hgl_ai_proto::build::check_build_id(&e.file_name().to_string_lossy()).is_ok()
                // A build that has not ended (with `concurrency > 1`) keeps its logs.
                && (e.path().join(store::SUMMARY_FILE).is_file()
                    || e.path().join(PUBLISHED).is_file()
                    || e.path().join(PUBLISHING).is_file())
        })
        .map(|e| e.path())
        .collect();
    dirs.sort();
    let n = dirs.len().saturating_sub(keep);
    let live = Live::new(root);
    for d in &dirs[..n] {
        // A marker write can fail independently of a summary write.
        let Some(id) = d.file_name().and_then(|id| id.to_str()) else {
            continue;
        };
        let _idle = if live.dir().exists() {
            let Ok(Some(idle)) = live.try_idle(id) else {
                continue;
            };
            Some(idle)
        } else {
            None
        };
        // The summary precedes the last notification. Allow redelivery
        // to finish publication as long as the stream can keep the job.
        let marker = d.join(PUBLISHING);
        if !marker.is_dir() && marker_live(&marker) {
            continue;
        }
        let _ = std::fs::remove_dir_all(d);
    }
}

/// The lanes `cfg` configures: this host's platform (unless `builder.local = false`) and
/// each `[[builder.remote]]`. `ssh` is the ssh program (`HGL_AI_SSH`, default `ssh`).
pub fn lanes(
    cfg: &hgl_ai_config::Config,
    ssh_program: PathBuf,
) -> Result<Vec<Arc<Lane>>, ServiceError> {
    lanes_with(cfg, ssh_program, ssh::Conn::new)
}

/// Construct lanes using the supplied connection factory.
pub fn lanes_with<F>(
    cfg: &hgl_ai_config::Config,
    ssh_program: PathBuf,
    connect: F,
) -> Result<Vec<Arc<Lane>>, ServiceError>
where
    F: Fn(&str, &str, PathBuf, &Path, ssh::Dialect) -> std::io::Result<Arc<ssh::Conn>>,
{
    configured_lanes(cfg, ssh_program, false, connect)
}

pub fn configured_lanes<F>(
    cfg: &hgl_ai_config::Config,
    ssh_program: PathBuf,
    require_seatbelt: bool,
    connect: F,
) -> Result<Vec<Arc<Lane>>, ServiceError>
where
    F: Fn(&str, &str, PathBuf, &Path, ssh::Dialect) -> std::io::Result<Arc<ssh::Conn>>,
{
    use hgl_ai_proto::build::builder_inbox;
    let err = |e: &dyn std::fmt::Display| ServiceError::Other(e.to_string());
    let work_root =
        std::path::absolute(cfg.work_root().map_err(|e| err(&e))?).map_err(|e| err(&e))?;
    let data_dir = cfg.data_dir().map_err(|e| err(&e))?;
    let root = work_root.join("builder");
    let logs = root.join("logs");
    let cache_index = root.join("cargo-cache-index");
    let host_id = hgl_ai_bus::holder::host_id(&data_dir);
    let sleep_grace = cfg
        .power
        .can_sleep
        .then(|| cfg.power.grace().map(|d| d.as_secs() as i64))
        .transpose()
        .map_err(|e| err(&e))?;
    let mut out = Vec::new();
    if cfg.builder.local {
        let exec: Arc<dyn Executor> = if let Some(digest) = &cfg.builder.image_digest {
            Arc::new(ssh::ShellExecutor::container(
                data_dir.join("locks"),
                digest.clone(),
                cfg.builder.sdk.clone(),
            ))
        } else {
            // Every child recorded, its roots replaceable (BUILD-19).
            Arc::new(
                crate::exec::local::Local::new(
                    root.clone(),
                    cfg.builder.sdk.clone(),
                    hgl_ai_tree::Git::default(),
                )
                .proxy_port(cfg.egress.proxy_port)
                .cxx_cache_gib(cfg.builder.cxx_cache_gib)
                .require_seatbelt(require_seatbelt)
                .rust_default(cfg.builder.rust_default.clone())
                .rust(cfg.builder.rust)
                .recorded()
                .map_err(|e| {
                    err(&format!(
                        "the builder's records under {}: {e}",
                        root.display()
                    ))
                })?,
            )
        };
        let mut lane = Lane::new(
            cfg.host.clone(),
            builder_inbox(&cfg.host).map_err(|e| err(&e))?,
            exec,
            cfg.builder.concurrency,
            logs.join(&cfg.host),
        )
        .with_power(sleep_grace, cfg)
        .with_host_id(host_id.clone())
        .with_cargo_cache(&cache_index, cfg.builder.cargo_cache_gib)
        .with_snapshots(cfg.snapshot_dir().map_err(|e| err(&e))?)
        .with_admission(crate::admit::Policy::from_config(&cfg.builder));
        if cfg.builder.step_memory_gib.is_some() {
            #[cfg(target_os = "macos")]
            let profiles = require_seatbelt && cfg.builder.image_digest.is_none();
            #[cfg(not(target_os = "macos"))]
            let profiles = false;
            let pool = driver::admission::Host::native(
                profiles,
                #[cfg(target_os = "macos")]
                crate::exec::record::Records::new(root.join("records")),
                &cfg.builder,
                lane.runs.dir(),
                &lane.logs,
            )
            .map_err(|e| err(&e))?;
            // A failed probe leaves the pool serial, saying why; the heartbeat
            // probes again rather than keeping it serial until restart (hgl-ai#2364).
            #[cfg(target_os = "macos")]
            let pool = {
                let mut pool = pool;
                if profiles {
                    let port = cfg.egress.proxy_port.get();
                    let probe = move || crate::exec::launch::profiles::probe(port);
                    if let Err(e) = probe() {
                        tracing::warn!("serial build steps: cannot verify process isolation: {e}");
                        pool.fall_back(&format!("startup probe failed: {e}"));
                    }
                    Arc::get_mut(&mut pool).expect("new pool").probe = Some(Box::new(probe));
                }
                pool
            };
            tracing::info!(builder = %lane.label, "steps: {}; figures: {}", pool.mode(), pool.figures());
            lane.step_pool = Some(pool);
        }
        out.push(Arc::new(lane));
    }
    let mut refused = false;
    for r in &cfg.builder.remote {
        let label = r.label(&cfg.host);
        // Never connected nor advertised; the other lanes serve (hgl-ai#555).
        if let Err(why) = ssh::supported(r.platform) {
            tracing::warn!("builder {label}: skipped: {why}");
            refused = true;
            continue;
        }
        let dialect = ssh::Dialect::parse(&r.shell)
            .ok_or_else(|| ServiceError::Other(format!("shell {:?}", r.shell)))?;
        let conn = connect(
            &label,
            &r.ssh,
            ssh_program.clone(),
            &data_dir.join("builder").join("ssh"),
            dialect,
        )
        .map_err(|e| err(&e))?;
        let exec = ssh::Ssh::new(
            r.platform,
            dialect,
            &r.work_dir,
            r.sdk.clone(),
            conn.clone(),
        )
        .recorded();
        let kick = exec.kick();
        let mut lane = Lane::new(
            label.clone(),
            builder_inbox(&label).map_err(|e| err(&e))?,
            Arc::new(exec),
            r.concurrency,
            logs.join(&label),
        )
        .remote(&cfg.host, conn, kick)
        .with_power(sleep_grace, cfg)
        .with_host_id(host_id.clone())
        .with_cargo_cache(&cache_index, r.cargo_cache_gib)
        .with_admission(crate::admit::Policy::from_config(&cfg.builder));
        lane.restart_schedule = r
            .restart_window
            .as_ref()
            .map(|window| window.schedule())
            .transpose()
            .map_err(|e| {
                ServiceError::Other(format!("builder.remote {label} restart_window: {e}"))
            })?;
        out.push(Arc::new(lane));
    }
    if out.is_empty() {
        return Err(ServiceError::Other(if !refused {
            "no builder configured: builder.local is false and there is no [[builder.remote]]"
                .into()
        } else {
            "no builder configured: builder.local is false and every [[builder.remote]] is refused"
                .into()
        }));
    }
    Arc::get_mut(&mut out[0]).expect("new lane").foreground =
        Some(orphan::Foreground::new(cfg).map_err(|e| err(&e))?);
    Ok(out)
}

/// The `[[builder.remote]]` entries this builder cannot drive, by label, with why (an
/// SSH-only macOS builder: its steps need a native builder's Seatbelt profile). The
/// lanes skip them; `builder run` alerts the controller ([`refusal_note`]).
pub fn refused_remotes(cfg: &hgl_ai_config::Config) -> Vec<(String, String)> {
    cfg.builder
        .remote
        .iter()
        .filter_map(|r| {
            ssh::supported(r.platform)
                .err()
                .map(|e| (r.label(&cfg.host), e.to_string()))
        })
        .collect()
}

/// The alert for a refused builder entry, from this host's builder to `to`.
pub fn refusal_note(
    host: &str,
    to: &hgl_ai_proto::Seat,
    label: &str,
    why: &str,
) -> Result<hgl_ai_proto::Note, hgl_ai_proto::ProtoError> {
    use hgl_ai_proto::redact::single_line;
    let body = format!(
        "[builder] Alert: builder entry {} refused and skipped: {}. The other builders of {} keep serving; remove the [[builder.remote]] entry or install a native builder there.",
        single_line(label, 80),
        single_line(why, 200),
        single_line(host, 80),
    );
    Ok(hgl_ai_proto::Note::new(
        hgl_ai_proto::build::builder_inbox(host)?,
        to.clone(),
        hgl_ai_proto::Kind::Note,
        body,
    ))
}

/// The ssh program: `HGL_AI_SSH`, else `ssh`.
pub fn ssh_program() -> PathBuf {
    std::env::var_os("HGL_AI_SSH")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("ssh"))
}

#[cfg(test)]
mod tests {
    use hgl_ai_proto::build::StepSummary;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn cxx_writers_include_the_active_revision_by_number_but_never_review_imports() {
        let text = include_str!("../tests/fixtures/ccache.toml");
        let active = store::Stored {
            key: hgl_ai_proto::build::recipe_key("demo"),
            recipe: crate::Recipe::parse(text).unwrap(),
            text: text.into(),
            revision: 7,
            created: 0,
        };
        let writer = async |rev, stored: &store::Stored, current| {
            let (origin, sdk) =
                cache_authority(rev, stored, "", std::future::ready(Ok(current))).await;
            assert!(matches!(sdk, driver::SdkAuthority::ReadOnly));
            origin.unwrap().active
        };
        assert!(writer(None, &active, None).await);
        assert!(writer(Some(7), &active, Some(active.clone())).await);
        assert!(!writer(Some(7), &active, None).await);
        let mut other = active.clone();
        other.revision = 6;
        assert!(!writer(Some(6), &other, Some(active.clone())).await);
        other.revision = 7;
        other.key = "review-recipe.demo".into();
        assert!(!writer(Some(7), &other, Some(active)).await);
        assert!(!writer(None, &other, None).await);
    }

    #[test]
    fn running_deadline_covers_both_attempts_and_the_margin() {
        let recipe = crate::recipe::Recipe::parse(
            r#"
repo = "demo"
[[step]]
name = "check"
run = "true"
memcap_gb = 1
time = "2m"
"#,
        )
        .unwrap();
        let plan = recipe
            .plan(hgl_ai_proto::build::Platform::Linux, None)
            .unwrap();
        assert_eq!(running_budget(&plan), Duration::from_secs(19 * 60));
        let now = hgl_ai_proto::parse_stamp("20261201T120000Z").unwrap();
        assert_eq!(
            running_until(&recipe, hgl_ai_proto::build::Platform::Linux, now),
            "20261201T121900Z"
        );
    }

    /// r25 on #1851: every failure of a pass is kept, however long, and in any order; the
    /// record's reason is bounded and counts them.
    #[test]
    fn leftover_failures_are_compared_whole() {
        let long = "x".repeat(5000);
        let lines = |why: String| leftover_lines(HostError::Failed(why));
        let a = lines(format!("removing /a/{long}\nremoving /b\nremoving /c"));
        assert_eq!(a.len(), 3);
        assert_eq!(
            a,
            lines(format!("removing /c\nremoving /b\nremoving /a/{long}"))
        );
        assert_ne!(
            a,
            lines(format!("removing /a/{long}\nremoving /b\nremoving /d"))
        );
        let reason = leftover_reason(&a);
        assert!(
            reason.starts_with("leftovers not cleaned up: 3 failures, first: removing /a/"),
            "{reason}"
        );
        assert!(reason.chars().count() <= 200, "{reason}");
    }

    /// hgl-ai#1582: a lane stops a lease unconfirmed for half its `max_age` — before the
    /// bucket can expire it and another builder take the label — whatever the heartbeat.
    /// The test holds the deadline arithmetically, so it covers the upper bound a live
    /// run cannot assert without a loaded host stretching it.
    #[test]
    fn a_lease_unconfirmed_for_half_its_max_age_stops_the_lane() {
        let max_age = Duration::from_secs(4);
        let LeaseTiming { every, deadline } = LeaseTiming::of(max_age, Duration::from_millis(300));
        assert_eq!(every, Duration::from_millis(300));
        assert_eq!(deadline, Duration::from_secs(2));
        assert!(deadline < max_age);

        // A heartbeat slower than the lease allows is capped by it; the deadline is
        // still half the max age.
        let LeaseTiming { every, deadline } = LeaseTiming::of(max_age, Duration::from_secs(30));
        assert_eq!(every, max_age / 6);
        assert_eq!(deadline, max_age / 2);

        // A tiny max age keeps the refresh floor, and the deadline scales with it.
        let LeaseTiming { every, deadline } =
            LeaseTiming::of(Duration::from_millis(60), Duration::from_millis(300));
        assert_eq!(every, Duration::from_millis(50));
        assert_eq!(deadline, Duration::from_millis(30));
    }

    #[tokio::test]
    async fn lease_refresher_fences_and_stops_before_expiry_with_injected_clock() {
        enum Reply {
            Ok,
            Unreachable,
            Hang,
            Lost,
        }
        struct TestClock {
            now: watch::Sender<Duration>,
            sleeps: watch::Sender<u64>,
            confirms: watch::Sender<u64>,
        }
        impl TestClock {
            fn new() -> Arc<Self> {
                Arc::new(Self {
                    now: watch::channel(Duration::ZERO).0,
                    sleeps: watch::channel(0).0,
                    confirms: watch::channel(0).0,
                })
            }
            fn advance(&self, d: Duration) {
                self.now.send_modify(|t| *t += d);
            }
            async fn wait_sleep(&self, count: u64) {
                let mut rx = self.sleeps.subscribe();
                rx.wait_for(|&n| n >= count).await.unwrap();
            }
            async fn wait_confirm(&self, count: u64) {
                let mut rx = self.confirms.subscribe();
                rx.wait_for(|&n| n >= count).await.unwrap();
            }
        }
        impl LeaseClock for TestClock {
            fn now(&self) -> Duration {
                *self.now.borrow()
            }
            fn sleep_for(&self, d: Duration) -> BoxFut<'_, ()> {
                let mut rx = self.now.subscribe();
                let target = *rx.borrow_and_update() + d;
                self.sleeps.send_modify(|n| *n += 1);
                Box::pin(async move {
                    let _ = rx.wait_for(|t| *t >= target).await;
                })
            }
            fn timeout_refresh<'a>(
                &'a self,
                d: Duration,
                fut: BoxFut<'a, hgl_ai_bus::Result<()>>,
            ) -> BoxFut<'a, Option<hgl_ai_bus::Result<()>>> {
                let mut rx = self.now.subscribe();
                let target = *rx.borrow_and_update() + d;
                self.confirms.send_modify(|n| *n += 1);
                Box::pin(async move {
                    tokio::select! {
                        res = fut => Some(res),
                        _ = rx.wait_for(|t| *t >= target) => None,
                    }
                })
            }
        }
        struct ScriptedLease(
            Arc<Mutex<std::collections::VecDeque<Reply>>>,
            Arc<AtomicU32>,
        );
        impl LeaseRefresher for ScriptedLease {
            fn refresh(
                &mut self,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = hgl_ai_bus::Result<()>> + Send + '_>,
            > {
                let next = self.0.lock().unwrap().pop_front().unwrap_or(Reply::Ok);
                self.1.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    match next {
                        Reply::Ok => Ok(()),
                        Reply::Unreachable => Err(hgl_ai_bus::BusError::Unreachable {
                            url: "nats://hub".into(),
                            reason: "cut".into(),
                        }),
                        Reply::Hang => std::future::pending().await,
                        Reply::Lost => Err(hgl_ai_bus::BusError::LeaseLost {
                            name: "builder.lab1".into(),
                        }),
                    }
                })
            }
        }

        let max_age = Duration::from_millis(600);
        let LeaseTiming { every, deadline } = LeaseTiming::of(max_age, Duration::from_millis(300));
        assert_eq!(
            (every, deadline),
            (Duration::from_millis(100), Duration::from_millis(300))
        );

        // 1. Refresh resets `ok_at`, transient failures warn before `deadline`, then
        // an unconfirmed refresh at `deadline` (< `max_age`) stops the lane.
        let replies = Arc::new(Mutex::new(std::collections::VecDeque::from([
            Reply::Ok,
            Reply::Unreachable,
            Reply::Hang,
        ])));
        let calls = Arc::new(AtomicU32::new(0));
        let lease = Arc::new(tokio::sync::Mutex::new(Some(ScriptedLease(
            replies,
            calls.clone(),
        ))));
        let lost = Arc::new(Mutex::new(None));
        let (stop_tx, mut stop) = watch::channel(false);
        let clock = TestClock::new();
        let h = {
            let (clock, lease, lost, stop_tx) =
                (clock.clone(), lease.clone(), lost.clone(), stop_tx.clone());
            tokio::spawn(async move {
                run_lease_refresher(
                    clock.as_ref(),
                    &lease,
                    &lost,
                    &stop_tx,
                    &mut stop,
                    "lab1",
                    every,
                    deadline,
                )
                .await;
            })
        };
        // First refresh succeeds at 100ms and resets ok_at.
        clock.wait_sleep(1).await;
        clock.advance(every);
        clock.wait_sleep(2).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(lost.lock().unwrap().is_none());

        // Transient error at 200ms (100ms elapsed < 300ms deadline) warns and continues.
        clock.advance(every);
        clock.wait_sleep(3).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(lost.lock().unwrap().is_none());
        assert!(!*stop_tx.borrow());

        // Hanging refresh starts at 300ms; timing out at 400ms (300ms >= deadline,
        // still < 600ms max_age) stops the lane.
        clock.advance(every);
        clock.wait_confirm(3).await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        clock.advance(every);
        h.await.unwrap();
        let why = lost.lock().unwrap().clone().unwrap();
        assert!(why.contains("was not refreshed for"), "{why}");
        assert!(lease.lock().await.is_none(), "fenced lease is not released");

        // 2. LeaseLost fences immediately without waiting for `deadline`.
        let replies = Arc::new(Mutex::new(std::collections::VecDeque::from([Reply::Lost])));
        let lease = Arc::new(tokio::sync::Mutex::new(Some(ScriptedLease(
            replies,
            Arc::new(AtomicU32::new(0)),
        ))));
        let lost = Arc::new(Mutex::new(None));
        let (stop_tx, mut stop) = watch::channel(false);
        let clock = TestClock::new();
        let h = {
            let (clock, lease, lost, stop_tx) =
                (clock.clone(), lease.clone(), lost.clone(), stop_tx.clone());
            tokio::spawn(async move {
                run_lease_refresher(
                    clock.as_ref(),
                    &lease,
                    &lost,
                    &stop_tx,
                    &mut stop,
                    "lab1",
                    every,
                    deadline,
                )
                .await;
            })
        };
        clock.wait_sleep(1).await;
        clock.advance(every);
        h.await.unwrap();
        assert!(lost.lock().unwrap().is_some());
        assert!(lease.lock().await.is_none());
    }

    #[test]
    fn redelivery_does_not_count_previous_execution_as_queue_time() {
        let note = "20261207T101500Z";
        let now = hgl_ai_proto::parse_stamp("20261207T111530Z").unwrap();
        let entry = |s: &Summary, revision, ago| hgl_ai_bus::BuildEntry {
            revision,
            created: now.timestamp() - ago,
            value: serde_json::to_vec(s).unwrap(),
        };
        let mut run = summary(vec![]);
        run.status = BuildStatus::Running;
        run.started_at = note.into();
        let running = entry(&run, 1, 3600);
        assert_eq!(attempt_wait(note, Some(&(run.clone(), 1)), &[], now), None);
        run.status = BuildStatus::Queued;
        // Old shutdown writers retained the execution's started_at.
        run.reason = Some(store::SHUTDOWN_REQUEUE.into());
        let history = [running, entry(&run, 2, 30), entry(&run, 3, 5)];
        let previous = (run, 3);
        assert_eq!(
            attempt_wait(note, Some(&previous), &history, now),
            Some(30_000)
        );
        assert_eq!(attempt_wait(note, Some(&previous), &[], now), None);
        assert_eq!(attempt_wait(note, None, &[], now), Some(3_630_000));
    }

    #[test]
    fn a_rolled_back_claim_keeps_the_wait_until_the_actual_start() {
        let note = "20261207T101500Z";
        let dispatch = hgl_ai_proto::parse_stamp(note).unwrap();
        let now = dispatch + chrono::Duration::seconds(960);
        let entry = |revision, elapsed: i64, value| hgl_ai_bus::BuildEntry {
            revision,
            created: dispatch.timestamp() + elapsed,
            value: serde_json::to_vec(&value).unwrap(),
        };
        let mut run = summary(vec![]);
        run.status = BuildStatus::Queued;
        let previous = (run, 13);
        let queued = serde_json::json!({"status":"queued"});
        let claimed = serde_json::json!({"status":"running"});
        let restored = serde_json::json!({"status":"queued","rolled_back_claim":7});
        let mut history = [
            entry(2, 0, queued.clone()),
            entry(7, 870, claimed),
            entry(9, 871, restored),
            entry(13, 900, queued),
        ];
        assert_eq!(
            attempt_wait(note, Some(&previous), &history, now),
            Some(960_000)
        );
        // Only the exact revision may be skipped. A new claim is a real boundary.
        history[1].revision = 8;
        assert_eq!(
            attempt_wait(note, Some(&previous), &history, now),
            Some(89_000)
        );
    }

    #[test]
    fn retirement_copies_do_not_split_a_claim_or_hide_an_intervening_start() {
        let note = "20261207T101500Z";
        let dispatch = hgl_ai_proto::parse_stamp(note).unwrap();
        let now = dispatch + chrono::Duration::seconds(960);
        let entry = |revision, elapsed: i64, value| hgl_ai_bus::BuildEntry {
            revision,
            created: dispatch.timestamp() + elapsed,
            value: serde_json::to_vec(&value).unwrap(),
        };
        let mut run = summary(vec![]);
        run.status = BuildStatus::Queued;
        let previous = (run, 10);
        let claim = |base: u64| {
            serde_json::json!({
                "status": "running", "stop_delivery": 42, "claim_base": base
            })
        };
        let mut history = [
            entry(2, 0, serde_json::json!({"status":"queued"})),
            entry(7, 910, claim(2)),
            entry(8, 920, claim(2)),
            entry(9, 925, claim(2)),
            entry(
                10,
                930,
                serde_json::json!({
                    "status":"queued", "stop_delivery":42, "rolled_back_claim":9
                }),
            ),
        ];
        let wait = |rows: &[_]| attempt_wait(note, Some(&previous), rows, now);
        assert_eq!(wait(&history), Some(960_000));

        // The same delivery actually started at r7. Only the later claim
        // against r7 and its copy were provisional, even with identical summaries.
        history[2] = entry(8, 920, claim(7));
        history[3] = entry(9, 925, claim(7));
        assert_eq!(wait(&history), Some(30_000));
    }

    #[test]
    fn late_first_intake_keeps_the_dispatch_wait() {
        let now = hgl_ai_proto::parse_stamp("20261207T111530Z").unwrap();
        let mut run = summary(vec![]);
        run.status = BuildStatus::Queued;
        run.started_at = "20261207T111500Z".into();
        let history = [hgl_ai_bus::BuildEntry {
            revision: 5,
            created: now.timestamp() - 30,
            value: serde_json::to_vec(&run).unwrap(),
        }];
        assert_eq!(
            attempt_wait("20261207T101500Z", Some(&(run, 5)), &history, now),
            Some(3_630_000)
        );
    }

    /// A scripted hub for admission: its answers (`None`: no answer), a hook run while it
    /// counts, and the reads in the order made.
    struct Hub<F: FnMut()> {
        pending: Option<u64>,
        first_kept: Option<u64>,
        while_counting: F,
        reads: Vec<&'static str>,
    }

    fn hub(pending: Option<u64>, first_kept: Option<u64>) -> Hub<impl FnMut()> {
        Hub {
            pending,
            first_kept,
            while_counting: || {},
            reads: Vec::new(),
        }
    }

    fn unanswered() -> hgl_ai_bus::BusError {
        hgl_ai_bus::BusError::Unreachable {
            url: "nats://hub".into(),
            reason: "no answer".into(),
        }
    }

    impl<F: FnMut()> Outstanding for Hub<F> {
        async fn ack_pending(&mut self) -> hgl_ai_bus::Result<u64> {
            self.reads.push("ack_pending");
            (self.while_counting)();
            self.pending.ok_or_else(unanswered)
        }
        async fn first_kept(&mut self) -> hgl_ai_bus::Result<u64> {
            self.reads.push("first_kept");
            self.first_kept.ok_or_else(unanswered)
        }
    }

    /// Admission of a held job at stream sequence `first_held` with `held` held and
    /// nothing running.
    async fn admit(
        hub: &mut impl Outstanding,
        live: &Live,
        first_held: u64,
        held: usize,
        returned: &mut std::collections::BTreeSet<u64>,
    ) -> Result<Option<String>, String> {
        let own = Own {
            held: (first_held..).take(held).collect(),
            running: Vec::new,
        };
        held_back(hub, live, own, returned).await
    }

    const ELSEWHERE_1: &str =
        "waiting for 1 earlier jobs a former builder process took to come back";

    /// The hub has A, B and X outstanding. A is missing, B is held and X
    /// appears both in a local collection and in the outgoing registry.
    #[tokio::test]
    async fn a_redelivery_counts_once_across_the_lane_and_its_predecessor() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("lab1");
        let (outgoing, incoming) = (Live::new(&logs), Live::new(&logs));
        let (b, x) = (2, 3);
        let marker = outgoing.register("20261212-100000-aaaaaa", x).unwrap();
        for (held, back, running) in [
            (vec![b, x], vec![], vec![]),
            (vec![b], vec![x], vec![]),
            (vec![b], vec![], vec![x]),
        ] {
            let own = Own {
                held,
                running: || running,
            };
            let mut returned = back.into_iter().collect();
            let mut inbox = hub(Some(3), Some(1));
            assert_eq!(
                held_back(&mut inbox, &incoming, own, &mut returned).await,
                Ok(Some(ELSEWHERE_1.into()))
            );
        }
        assert_eq!(incoming.others().unwrap().outgoing().unwrap().1, 1);
        drop(marker);
        assert_eq!(
            accounted(&incoming, [b, b, 0], 1).unwrap(),
            Ours::Counted(1)
        );
    }

    /// hgl-ai#1530 r23 (Forge 7724, 7742): the incoming lane holds B, a former process
    /// holds A, and the outgoing builder runs X. While the hub answers (A and B pending),
    /// X releases its run and is acknowledged, and a paused heartbeat publishes its old
    /// count of one outgoing job. Admission scans the run registry afresh after the hub
    /// answers and never reads that cache: X is gone, so A counts as elsewhere and B waits.
    #[tokio::test]
    async fn admission_counts_a_fresh_scan_taken_after_the_hub_answers() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("lab1");
        let (outgoing, incoming) = (Live::new(&logs), Live::new(&logs));
        let x = std::cell::Cell::new(Some(
            outgoing.register("20261210-150000-aaaaaa", 1).unwrap(),
        ));
        let cache = std::cell::Cell::new(None::<(u32, u32)>);
        assert_eq!(
            accounted(&incoming, [7], 1).unwrap(),
            Ours::Counted(2),
            "X counts while it is held"
        );
        let mut hub = Hub {
            while_counting: || {
                drop(x.take());
                cache.set(Some((std::process::id(), 1)));
            },
            pending: Some(2),
            first_kept: Some(1),
            reads: Vec::new(),
        };
        let mut returned = Default::default();
        let why = admit(&mut hub, &incoming, 7, 1, &mut returned).await;
        assert_eq!(why, Ok(Some(ELSEWHERE_1.into())));
        assert!(
            cache.get().is_some(),
            "the stale cache was there, and ignored"
        );
    }

    /// hgl-ai#1530 r23: a scan of the run registry that fails, or a hub count or stream
    /// state that cannot be read, is an error, never zero: the lane waits.
    #[tokio::test]
    async fn an_unread_count_or_scan_makes_the_lane_wait() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("lab1");
        std::fs::write(logs.with_extension("live"), "not a directory").unwrap();
        let broken = Live::new(&logs);
        let none = Default::default;
        let scan = admit(&mut hub(Some(2), Some(1)), &broken, 7, 1, &mut none()).await;
        assert!(scan.unwrap_err().contains("reading the lane's runs"));
        let fine = Live::new(&dir.path().join("lab2"));
        let count = admit(&mut hub(None, Some(1)), &fine, 7, 1, &mut none()).await;
        assert!(count.unwrap_err().contains("outstanding jobs"));
        let mut returned = std::collections::BTreeSet::from([9]);
        let kept = admit(&mut hub(Some(2), None), &fine, 7, 1, &mut returned).await;
        assert!(kept.unwrap_err().contains("what the notes stream keeps"));
    }

    /// hgl-ai#1530 r23 (Forge 7770): B was handed back at the held limit and aged out of
    /// the notes stream while away; JetStream never hands it out again. Admission reads
    /// what the stream keeps after the hub's count and forgets B, so C, newer, starts
    /// instead of waiting for B for ever. While the stream still keeps B, C waits for it;
    /// and B aging out between the two reads makes C wait one pass more, never start early.
    #[tokio::test]
    async fn a_handed_back_job_the_stream_no_longer_keeps_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let live = Live::new(&dir.path().join("lab1"));
        let (b, c) = (5, 7);
        let mut returned = std::collections::BTreeSet::from([b]);
        let mut kept = hub(Some(2), Some(b));
        let why = admit(&mut kept, &live, c, 1, &mut returned).await;
        assert_eq!(
            why,
            Ok(Some(
                "waiting for an earlier job it handed back to come back".into()
            ))
        );
        assert_eq!(returned, [b].into());

        let mut aged = hub(Some(1), Some(b + 1));
        assert_eq!(admit(&mut aged, &live, c, 1, &mut returned).await, Ok(None));
        assert!(returned.is_empty());
        assert_eq!(aged.reads, ["ack_pending", "first_kept"], "count first");

        let mut returned = std::collections::BTreeSet::from([b]);
        let mut between = hub(Some(2), Some(b + 1));
        let why = admit(&mut between, &live, c, 1, &mut returned).await;
        assert_eq!(why, Ok(Some(ELSEWHERE_1.into())));
    }

    /// hgl-ai#1530 r23 (architect 58119, Forge 7770): a builder older than this
    /// acknowledges a job before it releases the run. B is held with a slot free while
    /// such a run X is live; X's ACK has reached the hub, which counts only B. The count
    /// alone would start B with X's run still held: admission waits for the run to end
    /// instead. A run of this builder (it releases first) is credited.
    #[tokio::test]
    async fn a_live_run_of_an_older_builder_holds_admission_until_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("lab1");
        let incoming = Live::new(&logs);
        let legacy = logs.with_extension("live").join("20261210-150001-bbbbbb");
        let lock = crate::lock::FileLock::try_lock(&legacy).unwrap().unwrap();
        lock.rewrite(b"pid 1\njob-dir\n").unwrap();
        assert_eq!(accounted(&incoming, [7], 1).unwrap(), Ours::Legacy(1));
        let none = Default::default;
        let why = admit(&mut hub(Some(1), Some(1)), &incoming, 7, 1, &mut none()).await;
        assert_eq!(
            why,
            Ok(Some(
                "waiting for 1 jobs of an older builder process to end".into()
            ))
        );
        drop(lock);
        let why = admit(&mut hub(Some(1), Some(1)), &incoming, 7, 1, &mut none()).await;
        assert_eq!(why, Ok(None), "once its run ends");
        let current = Live::new(&logs)
            .register("20261210-150002-cccccc", 1)
            .unwrap();
        assert_eq!(accounted(&incoming, [7], 1).unwrap(), Ours::Counted(2));
        drop(current);
    }

    /// hgl-ai#1530 r23 (Forge 7770): a held run file that cannot be read fails admission
    /// (the lane waits), never reads as a run with nothing in it.
    #[tokio::test]
    async fn a_run_file_that_cannot_be_read_holds_admission() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("lab1");
        let incoming = Live::new(&logs);
        let path = logs.with_extension("live").join("20261210-150001-bbbbbb");
        let lock = crate::lock::FileLock::try_lock(&path).unwrap().unwrap();
        lock.rewrite(b"pid 1\n\xff\xfe\n").unwrap();
        let none = Default::default;
        let why = admit(&mut hub(Some(1), Some(1)), &incoming, 7, 1, &mut none()).await;
        let why = why.unwrap_err();
        assert!(
            why.contains("reading the lane's runs: reading run"),
            "{why}"
        );
        drop(lock);
    }

    /// hgl-ai#1530 r23 (Forge 7789): two slots, a held limit of one. In stream order, X
    /// runs (here, or in the outgoing process), a former reader holds A, B is held and C
    /// is handed back. The hub counts four and the lane accounts for three, so B waits for
    /// A. X's delivery then ages out while X still runs: the hub counts three (A, B, C).
    /// X is no longer credited, so B still waits for A, with a slot free.
    #[tokio::test]
    async fn a_running_job_whose_delivery_aged_out_is_not_credited() {
        let (x, b, c) = (1, 3, 4);
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("lab1");
        let incoming = Live::new(&logs);
        let wait = Ok(Some(ELSEWHERE_1.to_string()));
        for here in [true, false] {
            let outgoing = Live::new(&logs);
            let marker = (!here).then(|| outgoing.register("20261210-150000-aaaaaa", x));
            for (pending, first_kept) in [(4, x), (3, x + 1)] {
                let mut returned = std::collections::BTreeSet::from([c]);
                let own = Own {
                    held: vec![b],
                    running: || if here { vec![x] } else { Vec::new() },
                };
                let mut hub = hub(Some(pending), Some(first_kept));
                let why = held_back(&mut hub, &incoming, own, &mut returned).await;
                assert_eq!(why, wait, "X here {here}, X kept {}", first_kept == x);
                assert_eq!(returned, [c].into());
            }
            drop(marker);
        }
    }

    /// hgl-ai#1530 r23: a published job stops counting as this process's before its ack
    /// (the ack lowers the hub's count at once); a returned one only after its nak (it
    /// stays counted on the hub until delivered again).
    #[tokio::test]
    async fn a_job_is_counted_as_ours_only_while_the_hub_counts_it() {
        for (published, want) in [(true, ["forget", "ack"]), (false, ["nak", "forget"])] {
            let seen = std::cell::RefCell::new(Vec::new());
            let confirmed = settle(
                published,
                || seen.borrow_mut().push("forget"),
                || async {
                    seen.borrow_mut().push("ack");
                    true
                },
                || async {
                    seen.borrow_mut().push("nak");
                    true
                },
            )
            .await;
            assert_eq!(confirmed, published);
            assert_eq!(seen.into_inner(), want, "published {published}");
        }
    }

    #[tokio::test]
    async fn an_unconfirmed_termination_does_not_release_the_saved_result() {
        let budget = StopBudget::new(&Cancel::default());
        let disconnected = async { Err(hgl_ai_bus::BusError::Nats("disconnected".into())) };
        let confirmed = settle(
            true,
            || {},
            || hub_settle(&budget, HUB_SIGNALS, disconnected),
            || async { unreachable!() },
        )
        .await;
        assert!(!confirmed);
    }

    /// hgl-ai#1699: a nak (or ack) pending on a partitioned hub after the publication has
    /// used the budget up is given up at once, not after a fresh ten seconds, and the
    /// job is forgotten all the same.
    #[tokio::test(start_paused = true)]
    async fn a_settlement_after_the_budget_is_spent_does_not_wait() {
        use tokio::time::{Instant, advance};

        for published in [false, true] {
            let cancel = Cancel::default();
            let budget = StopBudget::new(&cancel);
            // The publication held pending across the cancellation used the budget.
            let publication = {
                let budget = budget.clone();
                tokio::spawn(async move { budget.holds(std::future::pending::<bool>()).await })
            };
            tokio::task::yield_now().await;
            cancel.cancel();
            advance(HUB_SIGNALS).await;
            assert!(!publication.await.unwrap());
            let before = Instant::now();
            let seen = std::cell::RefCell::new(Vec::new());
            let bound = Duration::from_secs(10);
            let confirmed = settle(
                published,
                || seen.borrow_mut().push("forget"),
                || hub_settle(&budget, bound, std::future::pending()),
                || hub_settle(&budget, bound, std::future::pending()),
            )
            .await;
            assert!(!confirmed);
            assert_eq!(seen.into_inner(), ["forget"], "published {published}");
            assert_eq!(Instant::now(), before, "waited for the hub");
        }
    }

    #[test]
    fn builder_maintenance_requires_a_matching_fresh_tick() {
        let clock = hgl_ai_bus::ScriptedClock::new(100);
        assert_eq!(
            Maintenance::for_tick(SCHEDULE_BUILDER_SWEEP, 101, &clock),
            Some(Maintenance::Sweep { not_after: 101 })
        );
        assert_eq!(
            Maintenance::for_tick(SCHEDULE_BUILDER_PROBE, 100, &clock),
            Some(Maintenance::Probe { not_after: 100 })
        );
        assert_eq!(Maintenance::for_tick("unrelated", 101, &clock), None);
        clock.advance(2);
        for schedule in MAINTENANCE_SCHEDULES {
            assert_eq!(Maintenance::for_tick(schedule, 101, &clock), None);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn remote_takeover_retry_backs_off_up_to_five_minutes() {
        use tokio::time::{Instant, advance};

        let mut retry = TakeoverRetry::new(HEARTBEAT);
        assert!(retry.ready(Instant::now()));
        for seconds in [30, 60, 120, 240, 300, 300] {
            let delay = Duration::from_secs(seconds);
            assert_eq!(retry.failed(Instant::now()), delay);
            advance(delay - Duration::from_secs(1)).await;
            assert!(!retry.ready(Instant::now()));
            advance(Duration::from_secs(1)).await;
            assert!(retry.ready(Instant::now()));
        }
    }

    fn summary(steps: Vec<hgl_ai_proto::build::StepSummary>) -> Summary {
        serde_json::from_value(serde_json::json!({
            "v": 1, "id": "test", "repo": "test", "host": "local",
            "platform": "linux", "executor": "local", "status": "running",
            "started_at": "", "log_dir": "", "steps": steps
        }))
        .unwrap()
    }

    fn step(name: &str, status: StepStatus, exit: Option<i32>) -> hgl_ai_proto::build::StepSummary {
        let mut s = hgl_ai_proto::build::StepSummary::new(name, status);
        s.exit = exit;
        s
    }

    #[test]
    fn closure_settles_a_remote_drop_even_without_a_completed_step() {
        let s = stopped_after_closure(summary(vec![step("check", StepStatus::Running, None)]));
        assert_eq!(s.status, BuildStatus::Stopped);
        assert_eq!(s.steps[0].status, StepStatus::Stopped);
        assert!(s.ended_at.is_some());
    }

    #[test]
    fn a_requested_stop_keeps_an_earlier_failure() {
        let run = summary(vec![
            step("failed", StepStatus::Fail, Some(1)),
            step("busy", StepStatus::Running, None),
        ]);
        let end = driver::cancelled(run, "cancelled by w1");
        assert_eq!(end.status, BuildStatus::Fail);
        assert_eq!(end.steps[1].status, StepStatus::Stopped);
        assert_eq!(end.reason.as_deref(), Some("cancelled by w1"));
    }

    #[test]
    fn host_oom_keeps_a_gate_not_run_despite_a_failed_sibling() {
        use hgl_ai_proto::build::{HOST_OOM, VerdictValue, VerdictWord};

        let mut killed = step("killed", StepStatus::NotRun, Some(137));
        killed.reason = Some(HOST_OOM.into());
        let mut run = summary(vec![step("failed", StepStatus::Fail, Some(1)), killed]);
        run.head = Some("a".repeat(40));
        run.base_sha = Some("b".repeat(40));
        run.status = BuildStatus::NotRun;
        run.reason = Some(HOST_OOM.into());
        run.ended_at = Some("20261213T120000Z".into());

        assert!(settle_failed_gate(true, false, &mut run));
        assert_eq!(run.status, BuildStatus::NotRun);
        assert_eq!(run.reason.as_deref(), Some(HOST_OOM));
        let verdict = VerdictValue::of(&run).unwrap();
        assert_eq!(verdict.word, VerdictWord::NotRun);
        assert_eq!(verdict.reason.as_deref(), Some(HOST_OOM));
    }

    #[test]
    fn a_failed_gate_with_a_stopped_sibling_settles_before_shutdown_requeue() {
        let mut run = summary(vec![
            step("failed", StepStatus::Fail, Some(1)),
            step("interrupted", StepStatus::Stopped, None),
        ]);
        assert!(!settle_failed_gate(false, false, &mut run));
        assert!(!settle_failed_gate(true, true, &mut run));
        assert!(settle_failed_gate(true, false, &mut run));
        assert_eq!(run.status, BuildStatus::Fail);
        assert!(run.ended_at.is_some());
    }

    #[test]
    fn a_cancelled_follower_does_not_inherit_the_leaders_failure() {
        let mut leader = summary(vec![step("bad", StepStatus::Fail, Some(1))]);
        leader.status = BuildStatus::Fail;
        let follower = crate::admit::answer(
            summary(vec![]),
            &leader,
            hgl_ai_proto::build::ReuseKind::Attached,
            hgl_ai_proto::parse_stamp("20261213T120000Z").unwrap(),
        );
        let end = driver::cancelled(follower, "cancelled by w1");
        assert_eq!(end.status, BuildStatus::Stopped);
        assert!(end.reused.is_none());
        assert!(end.steps.is_empty());
        assert_eq!(leader.steps[0].status, StepStatus::Fail);
    }

    #[test]
    fn handover_returns_a_pre_step_interruption_to_the_inbox() {
        let dir = tempfile::tempdir().unwrap();
        let lane = sdk_lane(&dir, dir.path(), dir.path());
        lane.expired.store(true, Ordering::SeqCst);
        let interrupted = driver::interrupted(summary(vec![]), "20261219T180000Z".into());
        assert!(stopped_at_deadline(&lane, Some(interrupted)).is_none());
    }

    #[test]
    fn deadline_keeps_an_earlier_failed_step() {
        let s = stop_at_deadline(summary(vec![
            step("fail", StepStatus::Fail, Some(1)),
            step("test", StepStatus::Stopped, Some(143)),
        ]));
        // The deadline stopped the later step; it did not cause the failure.
        assert_eq!(s.status, BuildStatus::Fail);
        assert!(s.reason.is_none());
        assert!(s.ended_at.is_some());
    }

    #[test]
    fn deadline_stops_a_still_running_step_and_reports_stopped() {
        let s = stop_at_deadline(summary(vec![
            step("a", StepStatus::Pass, Some(0)),
            step("b", StepStatus::Running, None),
        ]));
        assert_eq!(s.status, BuildStatus::Stopped);
        assert_eq!(s.steps[1].status, StepStatus::Stopped);
        assert_eq!(
            s.reason.as_deref(),
            Some("stopped at the outgoing builder's handover deadline")
        );
        assert!(s.ended_at.is_some());
    }

    /// hgl-ai#1065: a build that ends, passed, failed or not run, keeps its slot; one with
    /// a step stopped part way does not.
    #[test]
    fn a_failed_build_keeps_its_slot_and_a_stopped_one_does_not() {
        let with = |status, steps: &[StepStatus]| {
            let mut s = crate::summary::tests::sample();
            s.status = status;
            s.steps = steps.iter().map(|st| StepSummary::new("a", *st)).collect();
            ran_to_end(&s)
        };
        assert!(with(BuildStatus::Pass, &[StepStatus::Pass]));
        assert!(with(
            BuildStatus::Fail,
            &[StepStatus::Fail, StepStatus::Skipped]
        ));
        assert!(with(BuildStatus::NotRun, &[StepStatus::NotRun]));
        assert!(!with(BuildStatus::Stopped, &[StepStatus::Stopped]));
        assert!(
            !with(BuildStatus::Fail, &[StepStatus::Fail, StepStatus::Stopped]),
            "a failure then a stop"
        );
        assert!(!with(BuildStatus::Running, &[StepStatus::Running]));
    }

    /// r18 on #3198: a local loss was reported as a dropped connection.
    #[test]
    fn a_second_loss_names_its_own_cause() {
        assert_eq!(
            lost_twice(Some("incomplete step process or RSS census for 60 s ([])")),
            "a step lost its process count in both attempts: \
             incomplete step process or RSS census for 60 s ([])"
        );
        assert!(lost_twice(None).starts_with("remote unreachable"));
        // A sibling that failed first still decides the gate, without that cause.
        let mut run = summary(vec![
            step("failed", StepStatus::Fail, Some(1)),
            step("lost", StepStatus::Stopped, None),
        ]);
        run.reason = Some("no complete count".into());
        assert_eq!(take_loss(&mut run).as_deref(), Some("no complete count"));
        assert!(settle_failed_gate(true, false, &mut run));
        assert_eq!((run.status, run.reason), (BuildStatus::Fail, None));
    }

    /// r15 F2 on #1173: a slot whose cleanup waited for the remote is released, once the
    /// retry cleans up, as the build left it: a failed build's slot is still kept.
    #[test]
    fn a_slot_whose_cleanup_is_retried_keeps_its_keep() {
        let dir = tempfile::tempdir().unwrap();
        let ex = crate::exec::local::Local::new(
            dir.path().join("builder"),
            Default::default(),
            Default::default(),
        );
        let cache = Arc::new(Cache::new(dir.path(), "index".into(), 1));
        let lease = cache.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        let path = lease.path.clone();
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(Path::new(&path).join("artifact"), "x").unwrap();
        let keep = true;
        let unreachable = || Err(HostError::Unreachable("dropped".into()));
        let Err(failed) = clean_and_release(unreachable, &ex, Some(lease), keep) else {
            panic!("the cleanup failed");
        };
        let (_, held) = *failed;
        assert!(held.is_some(), "the slot stays held until cleanup finishes");
        assert!(cache.change_slots().is_empty(), "not lent while held");
        assert!(clean_and_release(|| Ok(()), &ex, held, keep).is_ok());
        let again = cache.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        assert_eq!(again.path, path, "kept for the change's next build");
        assert!(again.warm());
    }

    #[test]
    fn a_profiled_lane_waits_for_all_legacy_runs_even_with_spare_slots() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let outgoing = Live::new(&logs);
        let held = outgoing.register("20261212-100000-aaaaaa", 1).unwrap();
        let ex = crate::exec::local::Local::new(
            dir.path().join("builder"),
            Default::default(),
            Default::default(),
        );
        let mut lane = Lane::new(
            "lab1".into(),
            hgl_ai_proto::build::builder_inbox("lab1").unwrap(),
            Arc::new(ex),
            4,
            logs,
        );
        let mut pool = driver::admission::Host::new(100, 4, false);
        lane.step_pool = Some(pool.clone());
        assert!(lane.step_pause().is_none());
        lane.step_pool = None;
        let host = Arc::get_mut(&mut pool).unwrap();
        host.profiles = true;
        host.probe = Some(Box::new(|| Ok(())));
        // A pool that can profile waits for the outgoing daemon even while serial:
        // its probe may pass before an accepted build latches serial.
        pool.fall_back("startup probe failed: test");
        lane.step_pool = Some(pool);
        assert!(lane.outgoing().is_none());
        assert!(lane.step_pause().unwrap().contains("outgoing PID"));
        let pool = lane.step_pool.as_mut().unwrap();
        assert!(pool.reprobe().unwrap().is_ok());
        Arc::get_mut(pool).unwrap().probe = None;
        assert!(lane.step_pause().unwrap().contains("outgoing PID"));
        drop(held);
        assert!(lane.step_pause().is_none());
        #[cfg(target_os = "macos")]
        {
            let (tx, rx) = std::sync::mpsc::channel();
            lane.report_step_mode(move |mode| tx.send(mode.to_owned()).unwrap());
            let pool = lane.step_pool.as_ref().unwrap();
            let wait = crate::exec::ResourceWait::new(&Cancel::default());
            let (permit, _, _) = pool.build().provision(60, &wait).unwrap();
            permit.registration().census_lost(&Default::default());
            pool.flush_usage();
            let pending = lane.record();
            assert!(!pending.reachable);
            assert_eq!(pending.reason, lane.step_pause());
            assert!(pending.reason.unwrap().contains("launch records"));
            drop(permit);
            assert!(lane.record().reachable);
            assert_eq!(rx.try_recv().unwrap(), "distinct step trees verified");
            assert_eq!(
                rx.try_recv().unwrap(),
                "distinct step trees verified; 1 census abort since start"
            );
            assert!(rx.try_recv().is_err());
            assert!(lane.step_pause().is_none());
        }
        lane.step_pool
            .as_ref()
            .unwrap()
            .fence
            .set("profile did not drain".into())
            .unwrap();
        assert_eq!(lane.step_pause().as_deref(), Some("profile did not drain"));
    }

    #[test]
    fn read_only_sdk_serves_installed_tags_without_offering_provisioning() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("sdk");
        let deps = root.join("deps");
        let sdk = root.join("hgraph-sdk-1.2.3");
        fs::create_dir_all(deps.join("bin")).unwrap();
        for tool in ["bin/cmake", "bin/ninja"] {
            fs::write(deps.join(tool), "").unwrap();
        }
        fs::create_dir(&sdk).unwrap();
        let sha = "a".repeat(40);
        fs::write(
            sdk.join("hgl-sdk.txt"),
            format!(
                "tag=1.2.3\ncommit={sha}\narrow=off\ndependencies={}\n",
                deps.display()
            ),
        )
        .unwrap();
        fs::write(deps.join(".hgl-ai-complete"), deps.to_str().unwrap()).unwrap();
        fs::write(sdk.join(".hgl-ai-complete"), sha).unwrap();
        let lane = sdk_lane(&dir, &root, &deps);
        let keys = ["hgraph-sdks".to_string(), "hgraph-deps".to_string()].into();
        let original = root.metadata().unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&root, readonly).unwrap();
        *lane.probe.lock().unwrap() = lane.exec.probe(&[]).unwrap();
        let installed = lane.record();
        fs::remove_file(sdk.join(".hgl-ai-complete")).unwrap();
        lane.probe.lock().unwrap().hgraph_sdks = lane.exec.hgraph_sdks();
        let damaged = lane.record();
        fs::set_permissions(&root, original).unwrap();
        assert_eq!(crate::request::serves(&installed, &keys), Some(true));
        assert_eq!(installed.hgraph_sdk_tags, Some(["1.2.3".into()].into()));
        assert!(installed.provisions.is_empty());
        assert_eq!(crate::request::serves(&damaged, &keys), Some(false));
        lane.probe.lock().unwrap().hgraph_sdks = lane.exec.hgraph_sdks();
        assert_eq!(lane.record().provisions, keys);
    }

    fn sdk_lane(dir: &tempfile::TempDir, root: &std::path::Path, deps: &std::path::Path) -> Lane {
        let ex = crate::exec::local::Local::new(
            dir.path().join("builder"),
            [
                ("hgraph-sdks".into(), root.display().to_string()),
                ("hgraph-deps".into(), deps.display().to_string()),
            ]
            .into(),
            Default::default(),
        );
        Lane::new(
            "lab1".into(),
            hgl_ai_proto::build::builder_inbox("lab1").unwrap(),
            Arc::new(ex),
            1,
            dir.path().join("logs"),
        )
    }

    #[test]
    fn broken_sdk_prefixes_do_not_route_jobs_by_configured_keys() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sdk");
        let deps = dir.path().join("external");
        let lane = sdk_lane(&dir, &root, &deps);
        let record = || {
            *lane.probe.lock().unwrap() = lane.exec.probe(&[]).unwrap();
            lane.record()
        };
        let keys = ["hgraph-sdks".to_string(), "hgraph-deps".to_string()].into();
        assert_eq!(record().provisions, keys);
        std::fs::write(&root, "broken").unwrap();
        let broken = record();
        assert!(broken.provisions.is_empty());
        assert_eq!(crate::request::serves(&broken, &keys), Some(false));
        std::fs::remove_file(root).unwrap();
        std::fs::create_dir(deps).unwrap();
        let unmarked = record();
        assert!(unmarked.provisions.is_empty());
        assert_eq!(crate::request::serves(&unmarked, &keys), Some(false));
    }

    /// hgl-ai#1321: a builder's record shows the wait of its last jobs and no more than a
    /// window of them; it shows none before a job ran.
    #[test]
    fn the_record_shows_the_recent_queue_time() {
        let dir = tempfile::tempdir().unwrap();
        let ex = crate::exec::local::Local::new(
            dir.path().join("builder"),
            Default::default(),
            Default::default(),
        );
        let lane = Lane::new(
            "lab1".into(),
            hgl_ai_proto::build::builder_inbox("lab1").unwrap(),
            Arc::new(ex),
            1,
            dir.path().join("logs"),
        );
        assert_eq!(lane.record().queue, None);
        lane.note_queue(4000);
        lane.note_queue(2000);
        let q = lane.record().queue.unwrap();
        assert_eq!(
            (q.jobs, q.last_ms, q.mean_ms, q.max_ms),
            (2, 2000, 3000, 4000)
        );
        for _ in 0..QUEUE_WINDOW {
            lane.note_queue(10);
        }
        let q = lane.record().queue.unwrap();
        assert_eq!(q.jobs as usize, QUEUE_WINDOW);
        assert_eq!(q.max_ms, 10, "the old waits are out of the window");
    }

    #[test]
    fn a_local_lane_knows_the_shared_snapshot_root() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = hgl_ai_config::Config::new("lab1");
        cfg.paths.work_root = dir.path().join("work").display().to_string();
        cfg.paths.data_dir = dir.path().join("data").display().to_string();
        let lanes = configured_lanes(&cfg, "ssh".into(), false, |_, _, _, _, _| {
            unreachable!("no remote")
        })
        .unwrap();
        assert_eq!(
            lanes[0].snapshot_root.as_deref(),
            Some(dir.path().join("work/snapshots").as_path())
        );
        // hgl-ai#1926: a configured directory outside the seat home replaces the default.
        let shared = dir.path().join("shared/snapshots");
        cfg.builder.snapshot_dir = Some(shared.display().to_string());
        let lanes = configured_lanes(&cfg, "ssh".into(), false, |_, _, _, _, _| {
            unreachable!("no remote")
        })
        .unwrap();
        assert_eq!(lanes[0].snapshot_root.as_deref(), Some(shared.as_path()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_holder_releases_its_subscribers_on_first_attachment() {
        let (tx, mut rx) = watch::channel("holder".to_owned());
        let mut second = rx.clone();
        let mut holder = Submission {
            starting: Some(tx),
            ..Submission::default()
        };
        holder.following("leader");
        holder.following("replacement");
        for subscriber in [&mut rx, &mut second] {
            tokio::time::timeout(HUB_SIGNALS, subscriber.changed())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(subscriber.borrow().as_str(), "leader");
            assert!(
                subscriber.has_changed().is_err(),
                "later jobs must read the hub"
            );
        }
    }

    /// hgl-ai#1321: a job's queue time runs from its note's stamp to the start of its
    /// execution; a bad stamp has none and a clock behind the stamp gives zero.
    #[test]
    fn queue_time_runs_from_the_notes_stamp() {
        let now = hgl_ai_proto::parse_stamp("20261207T101530Z").unwrap();
        assert_eq!(queued_ms("20261207T101500Z", now), Some(30_000));
        assert_eq!(queued_ms("20261207T101530Z", now), Some(0));
        assert_eq!(queued_ms("20261207T101600Z", now), Some(0));
        assert_eq!(queued_ms("yesterday", now), None);
        assert_eq!(queued_ms("", now), None);
    }

    /// hgl-ai#1699: a hub write already waiting when the job is cancelled gets
    /// `HUB_SIGNALS` from the cancellation, not the hub's whole request timeout; until
    /// then it is not bounded at all.
    #[tokio::test(start_paused = true)]
    async fn a_write_in_flight_at_cancellation_gets_the_budget_from_then() {
        use tokio::time::advance;

        let cancel = Cancel::default();
        let budget = StopBudget::new(&cancel);
        let write = tokio::spawn(async move { budget.run(std::future::pending::<()>()).await });
        tokio::task::yield_now().await;
        advance(Duration::from_secs(3600)).await;
        assert!(!write.is_finished(), "bounded before any cancellation");
        cancel.cancel();
        tokio::task::yield_now().await;
        advance(HUB_SIGNALS - Duration::from_millis(1)).await;
        assert!(!write.is_finished(), "ended before the budget");
        advance(Duration::from_millis(1)).await;
        assert_eq!(write.await.unwrap(), None);
    }

    /// hgl-ai#1699: several buffered updates share one budget, so the lane waits
    /// `HUB_SIGNALS` in all after the cancellation, and a write that answers in time still
    /// completes.
    #[tokio::test(start_paused = true)]
    async fn buffered_writes_share_one_budget_from_the_cancellation() {
        use tokio::time::{Instant, advance};

        let cancel = Cancel::default();
        let budget = StopBudget::new(&cancel);
        assert_eq!(budget.run(async { 7 }).await, Some(7));
        let writes = tokio::spawn(async move {
            let mut ended = Vec::new();
            for _ in 0..3 {
                ended.push(budget.run(std::future::pending::<()>()).await);
            }
            (ended, Instant::now())
        });
        tokio::task::yield_now().await;
        advance(Duration::from_secs(2)).await;
        let cancelled_at = Instant::now();
        cancel.cancel();
        let (ended, at) = writes.await.unwrap();
        assert_eq!(ended, vec![None, None, None]);
        assert_eq!(at - cancelled_at, HUB_SIGNALS);
    }

    /// hgl-ai#1699: a write that starts after the budget is spent (a checkout that
    /// outlasted it, then the gate's verdict) waits no longer for the hub; and one held
    /// pending across the cancellation is cut at the deadline, not at the hub's timeout.
    #[tokio::test(start_paused = true)]
    async fn a_write_after_the_budget_is_spent_does_not_wait() {
        use tokio::time::{Instant, advance};

        let cancel = Cancel::default();
        let budget = StopBudget::new(&cancel);
        let held = {
            let budget = budget.clone();
            tokio::spawn(async move { budget.run(std::future::pending::<()>()).await })
        };
        tokio::task::yield_now().await;
        cancel.cancel();
        advance(Duration::from_secs(60)).await;
        assert_eq!(held.await.unwrap(), None);
        let before = Instant::now();
        assert_eq!(budget.run(std::future::pending::<()>()).await, None);
        assert_eq!(Instant::now(), before, "waited for the hub");
    }

    /// hgl-ai#1699: the final publication and a wake renewal held pending across the
    /// cancellation end at the budget as not done (the result stays saved for the
    /// redelivery), and an answer in time passes through.
    #[tokio::test(start_paused = true)]
    async fn a_publication_pending_across_cancellation_ends_at_the_budget() {
        use tokio::time::{Instant, advance};

        let cancel = Cancel::default();
        let budget = StopBudget::new(&cancel);
        assert!(budget.holds(async { true }).await);
        assert!(!budget.holds(async { false }).await);
        let publishing = {
            let budget = budget.clone();
            tokio::spawn(async move {
                let ended = budget.holds(std::future::pending::<bool>()).await;
                (ended, Instant::now())
            })
        };
        tokio::task::yield_now().await;
        advance(Duration::from_secs(60)).await;
        assert!(!publishing.is_finished(), "bounded before any cancellation");
        let cancelled_at = Instant::now();
        cancel.cancel();
        let (ended, at) = publishing.await.unwrap();
        assert!(!ended);
        assert_eq!(at - cancelled_at, HUB_SIGNALS);
    }

    /// A job cancelled before its budget exists still gets the budget, from that moment.
    #[tokio::test(start_paused = true)]
    async fn a_budget_made_after_cancellation_starts_at_once() {
        use tokio::time::Instant;

        let cancel = Cancel::default();
        cancel.cancel();
        let budget = StopBudget::new(&cancel);
        let start = Instant::now();
        assert_eq!(budget.run(std::future::pending::<()>()).await, None);
        assert_eq!(Instant::now() - start, HUB_SIGNALS);
    }

    #[test]
    fn retryable_read_rejects_permanent_nats_errors() {
        use hgl_ai_bus::BusError;
        assert!(retryable_read(&store::StoreError::Bus(unanswered())));
        assert!(!retryable_read(&store::StoreError::Bus(BusError::Nats(
            "invalid bucket key \"bad key\"".into()
        ))));
        assert!(!retryable_read(&store::StoreError::Bus(BusError::Nats(
            "permissions violation for subscription".into()
        ))));
        assert!(!retryable_read(&store::StoreError::Bus(
            BusError::Conflict {
                key: "recipe.demo".into(),
                expected: 1,
            }
        )));
        assert!(!retryable_read(&store::StoreError::Other("corrupt".into())));

        let mut s = Submission {
            retries_left: SUBMIT_RETRIES,
            ..Submission::default()
        };
        for _ in 0..SUBMIT_RETRIES {
            assert!(s.pending());
            s.retries_left -= 1;
        }
        assert!(!s.pending());
    }
}

#[cfg(test)]
mod head_share_tests {
    use super::*;

    /// hgl-ai#2354 r23 round 1: a cached pass returned at once, before the stop watch
    /// subscribed, still meets the stop recorded for an ahead gate. A stop read after
    /// admission wins over any answer; an answer the read cannot check is not given.
    #[test]
    fn a_recorded_stop_wins_over_a_cached_pass() {
        // A cache hit while the pull request is already stopping.
        assert_eq!(settle_head(Some(true), Some(true), false), Settle::Stopped);
        // The stop could not be read: no pass is given past it.
        assert_eq!(settle_head(Some(true), None, false), Settle::Retry);
        assert_eq!(settle_head(Some(true), Some(false), false), Settle::Answer);
        // An answer the gate's own checkout refuses runs, unless stopping.
        assert_eq!(settle_head(Some(false), Some(false), false), Settle::Run);
        assert_eq!(settle_head(Some(false), None, false), Settle::Run);
        assert_eq!(settle_head(Some(false), Some(true), false), Settle::Stopped);
        // Admission ended by the stop, or by a cancellation.
        assert_eq!(settle_head(None, Some(true), false), Settle::Stopped);
        assert_eq!(settle_head(None, Some(false), false), Settle::Retry);
        for answered in [Some(true), Some(false), None] {
            assert_eq!(settle_head(answered, Some(true), true), Settle::Retry);
        }
    }

    /// r5 round 1: a hub that does not answer retries the gate; it never runs
    /// unrecorded beside the record it could not read.
    #[test]
    fn a_transient_admission_error_retries_the_gate() {
        let down = store::StoreError::Bus(hgl_ai_bus::BusError::Unreachable {
            url: "nats://hub".into(),
            reason: "no answer".into(),
        });
        assert!(matches!(gate_admission_failed(&down, true), Shared::Retry));
        let other = store::StoreError::Other("malformed".into());
        assert!(matches!(
            gate_admission_failed(&other, false),
            Shared::Run { led: None, .. }
        ));
    }

    /// r5 round 1: an intake read keeps only a running leader: a pass window's hit or an
    /// error is no observation. Only under the same record; an earlier attempt's
    /// attachment comes first.
    #[test]
    fn a_gate_keeps_the_leader_it_saw_at_intake() {
        use crate::admit::Match;
        use hgl_ai_proto::build::ReuseKind;
        let seen = observed_leader(Ok(Match::Hit("a".into(), ReuseKind::Attached)), "k".into());
        assert_eq!(seen.as_ref().map(Observed::leader).as_deref(), Some("a"));
        for other in [
            Ok(Match::Hit("a".into(), ReuseKind::Pass)),
            Ok(Match::Miss(Some("a".into()))),
            Err(store::StoreError::Other("x".into())),
        ] {
            assert!(observed_leader(other, "k".into()).is_none());
        }
        assert_eq!(
            first_attachment(None, seen.as_ref(), "k").as_deref(),
            Some("a")
        );
        assert_eq!(first_attachment(None, seen.as_ref(), "other"), None);
        assert_eq!(
            first_attachment(Some("b".into()), seen.as_ref(), "k").as_deref(),
            Some("b")
        );
    }

    /// The author job and the gate of one head, on a lane with one slot and no pass
    /// window (`reuse_pass_hours = 0`).
    fn one_head() -> (
        crate::admit::Identity,
        crate::admit::Identity,
        crate::admit::Policy,
    ) {
        use crate::admit::{Identity, LaneFacts, tests::job};
        let facts = LaneFacts {
            label: "lab1".into(),
            sdks: Default::default(),
            sdk_commits: Default::default(),
            platform: "linux".into(),
            arch: "x86_64".into(),
            executor: "local".into(),
            image_digest: None,
            toolchains: [("rustc".to_string(), "1.92.0".to_string())].into(),
        };
        let gate = BuildJob {
            verdict: Some("linux".into()),
            base: Some("2".repeat(40)),
            issue: 70,
            requester: "hub, ahead".into(),
            ..job("g")
        };
        let plan = ["fmt", "test"];
        let author = Identity::of(&job("a"), 5, &plan, &facts).unwrap();
        let gate = Identity::gate(&gate, 5, &plan, &facts).unwrap();
        assert_eq!(author.key(), gate.key());
        let policy = crate::admit::Policy {
            dedupe: true,
            reuse_pass: None,
        };
        (author, gate, policy)
    }

    fn one_head_me(id: &str, gate: bool) -> crate::admit::Me {
        crate::admit::Me {
            id: id.into(),
            label: "lab1".into(),
            budget: Duration::from_secs(3600),
            has_slot: true,
            gate,
            delivery: None,
            fresh: false,
            bound: None,
            handover: None,
        }
    }

    /// The author's full-plan pass.
    fn one_head_pass(at: chrono::DateTime<chrono::Utc>) -> Summary {
        use hgl_ai_proto::build::StepSummary;
        let mut s = crate::admit::tests::summary("a", "lab1", BuildStatus::Pass, at);
        s.steps = vec![
            StepSummary::new("fmt", StepStatus::Pass),
            StepSummary::new("test", StepStatus::Pass),
        ];
        s
    }

    /// r5 round 2: on a one-slot lane with no pass window, a gate held while an author
    /// job of its head is dispatched, before that author's admission CAS, observes the
    /// starting author, as does a gate arriving then. At the gate's claim, once the
    /// author's claim and run have ended, the leader that claim named answers it: the
    /// recipe runs once. The claim's name is read at the gate's claim, so an author
    /// that followed another leader passes that leader on.
    #[tokio::test(start_paused = true)]
    async fn a_gate_waits_for_an_author_starting_on_its_one_slot() {
        use crate::admit::{Hub, Outcome, admit, conclude, tests::Fake};
        use hgl_ai_proto::build::ReuseKind;
        let (author, gate, policy) = one_head();
        let key = author.key();
        // Intake: the gate is held; nothing runs yet.
        let mut held = [
            Submission {
                head: Some(key.clone()),
                ..Submission::default()
            },
            Submission {
                head: Some("another head".into()),
                ..Submission::default()
            },
        ];
        let mut starting = Starting::new();
        assert!(starting_leader(&starting, &key).is_none());
        // The author takes the one slot, as the queue dispatches it.
        let (claim, rx) = watch::channel("a".to_string());
        observe_starting(held.iter_mut(), &key, &rx);
        starting.insert(key.clone(), rx);
        assert!(held[1].observed.is_none());
        // A gate arriving before the author's claim ends sees it too.
        let late = starting_leader(&starting, &key).expect("a starting author");

        // The author's claim leads, runs and passes; its slot frees.
        let mut hub = Fake::new();
        assert_eq!(
            admit(
                &mut hub,
                &one_head_me("a", false),
                &author,
                &policy,
                None,
                || false
            )
            .await
            .unwrap(),
            Some(Outcome::Run(Some(key.clone())))
        );
        drop(claim);
        assert!(starting_leader(&starting, &key).is_none());
        let pass = one_head_pass(hub.now());
        conclude(&mut hub, &key, &pass).await.unwrap();

        // The gate's claim, after its checkout.
        for observed in [held[0].observed.as_ref(), Some(&late)] {
            let attached = first_attachment(None, observed, &key);
            assert_eq!(attached.as_deref(), Some("a"));
            let out = admit(
                &mut hub.clone(),
                &one_head_me("g", true),
                &gate,
                &policy,
                attached,
                || false,
            )
            .await
            .unwrap();
            assert!(
                matches!(&out, Some(Outcome::Answer(s, ReuseKind::Attached)) if s.id == "a"),
                "{out:?}"
            );
        }
        // Without the observation it would lead and run the recipe again.
        assert_eq!(
            admit(
                &mut hub,
                &one_head_me("g", true),
                &gate,
                &policy,
                None,
                || false
            )
            .await
            .unwrap(),
            Some(Outcome::Run(Some(key.clone())))
        );

        // An author whose claim follows another leader names that one.
        let (claim, rx) = watch::channel("b".to_string());
        let mut gate_sub = Submission {
            head: Some(key.clone()),
            ..Submission::default()
        };
        observe_starting(std::iter::once(&mut gate_sub), &key, &rx);
        claim.send_replace("x".into());
        drop(claim);
        assert_eq!(
            first_attachment(None, gate_sub.observed.as_ref(), &key).as_deref(),
            Some("x")
        );
    }

    /// r5 round 2: BUILD-15's veto is read after the preflight ends: a failure of the
    /// tree recorded while the preflight runs (the barrier) refuses the pass, and the
    /// gate leads its head's record instead of answering.
    #[tokio::test(start_paused = true)]
    async fn a_failure_recorded_during_the_preflight_vetoes_the_answer() {
        let failed = std::cell::Cell::new(false);
        let (preflight_started, started) = tokio::sync::oneshot::channel::<()>();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let checks = check_answer(
            async {
                preflight_started.send(()).unwrap();
                released.await.unwrap();
                None::<String>
            },
            async {
                if failed.get() {
                    Veto::Failed
                } else {
                    Veto::Clear
                }
            },
            async { Some(false) },
        );
        let another_gate = async {
            started.await.unwrap();
            failed.set(true);
            release.send(()).unwrap();
        };
        let ((preflight, veto, stopping), ()) = tokio::join!(checks, another_gate);
        assert_eq!(
            (preflight, veto, stopping),
            (None, Veto::Failed, Some(false))
        );
        assert_eq!(
            settle_checked(Some(true), veto, stopping, false),
            Settle::Lead
        );
    }

    /// r5 round 2: a veto read the hub did not answer retries the gate, never running it
    /// unrecorded beside the record; a failure, or an answer that cannot be trusted,
    /// makes it lead the record so its result supersedes the pass. A stop still wins.
    #[test]
    fn a_veto_retries_or_supersedes() {
        let down = || {
            store::StoreError::Bus(hgl_ai_bus::BusError::Unreachable {
                url: "nats://hub".into(),
                reason: "no answer".into(),
            })
        };
        assert_eq!(veto_of(Some(Ok(false))), Veto::Clear);
        assert_eq!(veto_of(Some(Ok(true))), Veto::Failed);
        assert_eq!(veto_of(Some(Err(down()))), Veto::Retry);
        assert_eq!(veto_of(None), Veto::Retry);
        assert_eq!(
            veto_of(Some(Err(store::StoreError::Other("malformed".into())))),
            Veto::Failed
        );
        let answered = Some(true);
        assert_eq!(
            settle_checked(answered, Veto::Clear, Some(false), false),
            Settle::Answer
        );
        assert_eq!(
            settle_checked(answered, Veto::Failed, Some(false), false),
            Settle::Lead
        );
        assert_eq!(
            settle_checked(answered, Veto::Retry, Some(false), false),
            Settle::Retry
        );
        for veto in [Veto::Failed, Veto::Retry] {
            assert_eq!(
                settle_checked(answered, veto, Some(true), false),
                Settle::Stopped
            );
            assert_eq!(
                settle_checked(answered, veto, Some(false), true),
                Settle::Retry
            );
        }
        // A run is no answer: the veto does not touch it.
        assert_eq!(
            settle_checked(Some(false), Veto::Failed, Some(false), false),
            Settle::Run
        );
    }

    /// r5 round 2: a gate's head admission runs in the job's stop budget (hgl-ai#1699): a
    /// liveness read pending on a partitioned hub when the job stops ends with the budget,
    /// and the admission returns nothing.
    #[tokio::test(start_paused = true)]
    async fn a_stopped_gates_admission_ends_with_its_budget() {
        use crate::admit::{admit, tests::Fake};
        let (author, gate, policy) = one_head();
        let hub = Fake::new();
        admit(
            &mut hub.clone(),
            &one_head_me("a", false),
            &author,
            &policy,
            None,
            || false,
        )
        .await
        .unwrap();
        hub.stall_live();
        let cancel = Cancel::default();
        let budget = StopBudget::new(&cancel);
        let follower = {
            let mut hub = hub.clone();
            let (budget, cancel) = (&budget, &cancel);
            async move {
                admit_within(
                    budget,
                    &mut hub,
                    &one_head_me("g", true),
                    &gate,
                    &policy,
                    None,
                    || cancel.is_cancelled(),
                )
                .await
            }
        };
        let stops = async {
            hub.a_job_follows().await;
            cancel.cancel();
            tokio::time::Instant::now()
        };
        let (out, stopped) = tokio::join!(follower, stops);
        assert!(out.is_none());
        assert_eq!(tokio::time::Instant::now(), stopped + HUB_SIGNALS);
    }

    #[test]
    fn the_ahead_queue_names_the_stopping_job() {
        let queue = r#"{"stopping":["g","h"],"other":1}"#;
        assert_eq!(ahead_queue_stops(queue, "g"), Some(true));
        assert_eq!(ahead_queue_stops(queue, "a"), Some(false));
        assert_eq!(ahead_queue_stops("{}", "g"), Some(false));
        // Undecodable: unreadable, so it authorises no answer.
        assert_eq!(ahead_queue_stops("not json", "g"), None);
        assert_eq!(ahead_queue_stops(r#"{"stopping":"g"}"#, "g"), None);
        assert_eq!(
            settle_head(Some(true), ahead_queue_stops("not json", "g"), false),
            Settle::Retry
        );
    }
}
