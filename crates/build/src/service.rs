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
use hgl_ai_bus::{Bus, BusTickSource, Delivery, TickClock, TickSubscriber, UtcClock};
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

    #[cfg(target_os = "macos")]
    pub fn step_mode(&self) -> &'static str {
        match self.step_pool.as_deref() {
            None => "serial steps (no memory pool)",
            Some(pool) if pool.profiles => "distinct step trees verified",
            Some(_) => "serial steps (cannot distinguish process trees)",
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
            power_id: hgl_ai_bridge::holder::random_id(),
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
        if !self.step_pool.as_ref()?.profiles {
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
            .takeover_failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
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
            started_at: hgl_ai_bus::upgrade::started_at().into(),
            pid: Some(std::process::id()),
            projected_bases: true,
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
    let limit = recipe
        .plan(platform, None)
        .map(|steps| running_budget(&steps))
        .unwrap_or(RUNNING_MARGIN);
    hgl_ai_proto::utc_stamp(now + chrono::Duration::from_std(limit).unwrap_or_default())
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

/// How often a lane confirms its lease, and how long a refresh may go unconfirmed before
/// the lane stops: half the bucket's `max_age`. A builder that stops after half of it is
/// gone before the lease can expire and another take the label (PROTO-6).
fn lease_refresh(heartbeat: Duration, max_age: Duration) -> (Duration, Duration) {
    let every = heartbeat.min(max_age / 6).max(Duration::from_millis(50));
    (every, max_age / 2)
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

async fn lane_loop(
    bus: Arc<Bus>,
    lane: Arc<Lane>,
    settings: Settings,
    outer: watch::Receiver<bool>,
    mut handing: watch::Receiver<Handing>,
    mut drain: watch::Receiver<bool>,
    mut ticks: LaneTicks,
) -> Result<(), ServiceError> {
    // One builder takes a label's jobs, before anything is cleaned, connected or fetched:
    // a `flock` on this host and the hub lease `HGL_LOCKS/builder.<label>` across hosts.
    // An outgoing builder (hgl-ai#1122) gives back the lease first, then the `flock`.
    let lock_path = lane.logs.with_extension("lock");
    let mut waiting = false;
    let flock = loop {
        match crate::lock::FileLock::try_lock(&lock_path) {
            Ok(Some(l)) => break l,
            Ok(None) if settings.wait_for_outgoing => {
                if !waiting {
                    tracing::info!(builder = %lane.label, "waiting for the outgoing builder of this host to hand the label over");
                    waiting = true;
                }
                let mut outer = outer.clone();
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    _ = outer.wait_for(|s| *s) => return Ok(()),
                    _ = handing.wait_for(|h| *h != Handing::No) => return Ok(()),
                }
            }
            Ok(None) => {
                return Err(ServiceError::Other(format!(
                    "builder {} already runs on this host (it holds {})",
                    lane.label,
                    lock_path.display()
                )));
            }
            Err(e) => {
                return Err(ServiceError::Other(format!(
                    "builder {}: locking {}: {e}",
                    lane.label,
                    lock_path.display()
                )));
            }
        }
    };
    lane.refresh_outgoing(true);
    if let Some((pid, jobs)) = lane.outgoing() {
        tracing::info!(builder = %lane.label, "taking the label over from PID {pid}, which finishes {jobs} builds");
    }
    let host = lane.proxy.clone().unwrap_or_else(|| lane.label.clone());
    let lease_name = lease_key(&lane.label);
    // `<host> pid <pid> (builder) id <host-id>` (PROTO-6): a host that shares the label
    // by mistake has another id and is never taken over.
    let holder = hgl_ai_bridge::holder::holder(&host, &lane.host_id, "builder");
    let lease = loop {
        match bus.lock_acquire(&lease_name, &holder).await {
            Ok(l) => break l,
            // A builder of this host that is gone: this process holds the host's lock.
            Err(hgl_ai_bus::BusError::Held { holder: old, .. })
                if hgl_ai_bridge::holder::dead_own(&old, &host, &lane.host_id) =>
            {
                break bus.lock_take_over(&lease_name, &holder, &old).await?;
            }
            // The outgoing builder of this host, whose release went unanswered: the lease
            // expires unless it is refreshed, which that builder no longer does.
            Err(hgl_ai_bus::BusError::Held { holder: old, .. })
                if settings.wait_for_outgoing && same_host(&old, &host, &lane.host_id) =>
            {
                tracing::info!(builder = %lane.label, "waiting for {old} to give back the lease");
                let mut outer = outer.clone();
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    _ = outer.wait_for(|s| *s) => return Ok(()),
                    _ = handing.wait_for(|h| *h != Handing::No) => return Ok(()),
                }
            }
            Err(hgl_ai_bus::BusError::Held {
                holder: old, since, ..
            }) => {
                return Err(ServiceError::Other(format!(
                    "builder {} is served by {old} since {since}",
                    lane.label
                )));
            }
            Err(e) => return Err(e.into()),
        }
    };
    tracing::info!(builder = %lane.label, "serving the label");
    let (own_locks, own_gen) = (lease.identity(), lease.generation());
    // Remote executors bind the marker within their retryable takeover.
    if lane.conn.is_none()
        && let Err(e) = lane.exec.set_owner(own_locks, own_gen)
    {
        let _ = tokio::time::timeout(Duration::from_secs(10), lease.release()).await;
        drop(flock);
        return Err(ServiceError::Other(format!(
            "builder {}: {}",
            lane.label,
            hgl_ai_proto::redact::single_line(&format!("{e:?}"), 300)
        )));
    }
    // Refreshed on its own cadence; stopping the lane when it is lost, or when no refresh
    // has been confirmed for half the bucket's `max_age` (a partition: it could expire and
    // another builder take the label while this one still builds).
    if lane.sleep_grace.is_some() {
        lane.power_claim
            .set(lease.claim())
            .map_err(|_| ServiceError::Other("builder incarnation already started".into()))?;
        lane.power_event(&bus, PowerEvent::Heartbeat).await?;
    }
    let max_age = bus
        .locks_max_age()
        .await
        .unwrap_or(hgl_ai_bus::LOCKS_MAX_AGE);
    let (every, deadline) = lease_refresh(settings.heartbeat, max_age);
    let lease = Arc::new(tokio::sync::Mutex::new(Some(HubLease {
        bus: bus.clone(),
        lane: lane.clone(),
        lease,
    })));
    let lost: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    // Stops this lane taking jobs: the service's shutdown, a handover, or the lease lost.
    let (stop_tx, mut shutdown) = watch::channel(false);
    let handover = Arc::new(AtomicBool::new(false));
    let forward = {
        let (mut outer, tx) = (outer.clone(), stop_tx.clone());
        let (mut handing, handover) = (handing.clone(), handover.clone());
        tokio::spawn(async move {
            tokio::select! {
                _ = async {
                    while !*outer.borrow() {
                        if outer.changed().await.is_err() {
                            break;
                        }
                    }
                } => {}
                _ = requested(&mut handing) => handover.store(true, Ordering::SeqCst),
            }
            let _ = tx.send(true);
        })
    };
    let refresher = {
        let clock: Arc<dyn LeaseClock> = lane.lease_clock.clone().unwrap_or_else(|| {
            Arc::new(FnLeaseClock {
                origin: tokio::time::Instant::now(),
                sleep: |d| Box::pin(tokio::time::sleep(d)),
                timeout: |d, fut| Box::pin(async move { tokio::time::timeout(d, fut).await.ok() }),
            })
        });
        let (lease, lost, stop_tx, mut stop, label) = (
            lease.clone(),
            lost.clone(),
            stop_tx.clone(),
            shutdown.clone(),
            lane.label.clone(),
        );
        tokio::spawn(async move {
            run_lease_refresher(
                clock.as_ref(),
                &lease,
                &lost,
                &stop_tx,
                &mut stop,
                &label,
                every,
                deadline,
            )
            .await;
        })
    };
    // BUILD-19: the commands former holders of this executor left, killed, and the roots
    // they may still write replaced (a session lane's rustup home provisioned again),
    // before anything is cleaned or a job is taken. The `flock` and the lease are this
    // process's now: a holder of this host is gone, or is the outgoing builder, whose
    // live records are left alone (hgl-ai#1122). After the refresher starts: a
    // provisioning can outlast half the lease's `max_age`.
    // A shutdown, a handover or a lost lease meanwhile stops it where it waits or runs a
    // child: a provisioning can take minutes (hgl-ai#778 r3 7203).
    //
    // A remote lane (`lane.conn.is_some()`) connects through `ssh::supervise` first (it
    // may start unreachable and advertise `reachable = false`) and runs its remote
    // takeover in the heartbeat loop once reachable and any outgoing same-host builder
    // has finished, before `clean_leftovers`, `probe`, or any job.
    if lane.conn.is_none() {
        let cancel = Cancel::default();
        let stopping = {
            let (c, mut stop) = (cancel.clone(), shutdown.clone());
            tokio::spawn(async move {
                if stop.wait_for(|s| *s).await.is_ok() {
                    c.cancel();
                }
            })
        };
        let taken = {
            let (l, c) = (lane.clone(), cancel.clone());
            blocking(move || take_over(&l, &c)).await
        };
        stopping.abort();
        if let Err(e) = taken {
            refresher.abort();
            let _ = refresher.await;
            forward.abort();
            if let Some(l) = lease.lock().await.take() {
                let _ = tokio::time::timeout(Duration::from_secs(10), l.lease.release()).await;
            }
            drop(flock);
            if cancel.is_cancelled() {
                // Stopped before it served: a lost lease is still an error, a shutdown not.
                return match lost.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    Some(why) => Err(ServiceError::Other(format!(
                        "builder {}: the lease {why}",
                        lane.label
                    ))),
                    None => {
                        tracing::info!(builder = %lane.label, "stopped during its takeover");
                        Ok(())
                    }
                };
            }
            return Err(ServiceError::Other(format!(
                "builder {}: {}",
                lane.label,
                hgl_ai_proto::redact::single_line(&format!("{e:?}"), 300)
            )));
        }
    }
    let (conn_stop_tx, conn_stop) = watch::channel(false);
    let mut supervisor = match (&lane.conn, &lane.kick) {
        (Some(c), Some(k)) => Some(tokio::spawn(ssh::supervise(
            c.clone(),
            settings.heartbeat,
            k.clone(),
            conn_stop,
        ))),
        _ => None,
    };
    // The inbox loop sweeps between pulls, when it knows all deliveries
    // still held locally even if the stream has just expired them.
    let (sweep_snapshots, mut snapshot_sweeps) = mpsc::channel(1);
    // Heartbeat: gate, takeover (remote), probe, record.
    let hb = {
        let fence = stop_tx.clone();
        let (bus, lane, settings, mut stop, lost, lease) = (
            bus.clone(),
            lane.clone(),
            settings.clone(),
            shutdown.clone(),
            lost.clone(),
            lease.clone(),
        );
        tokio::spawn(async move {
            let mut was_ready = false;
            let mut probed = false;
            let mut probe_tick = None;
            let mut sweep_tick = None;
            let mut recipes = None;
            // The cleanup failures last logged.
            let mut reported = BTreeSet::new();
            let mut recovered = false;
            let mut taken_over = lane.conn.is_none();
            let mut adopted = false;
            let mut retry = TakeoverRetry::new(settings.heartbeat);
            while !*stop.borrow() {
                let gate = read_gate(&bus, &lane.label).await;
                *lane.gate.lock().unwrap_or_else(|e| e.into_inner()) = gate;
                lane.refresh_outgoing(false);
                // A step pool whose last ledger write failed rewrites its record even
                // while idle, so a peer is not stopped on it (hgl-ai#1530 r23).
                if let Some(pool) = lane.step_pool.clone() {
                    let checking = pool.clone();
                    match blocking(move || checking.repair()).await {
                        Ok(()) => {}
                        Err(e) => {
                            tracing::warn!(builder = %lane.label, "repairing the step pool ledger: {e}")
                        }
                    }
                    if let Some(reason) = pool.fence.get() {
                        tracing::error!(builder = %lane.label, "step admission fenced: {reason}");
                        *lost.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason.clone());
                        let _ = fence.send(true);
                        break;
                    }
                }
                let reachable = lane.reachable();
                let outgoing = lane.outgoing().is_some();
                let promoting = adopted && !outgoing;
                if reachable
                    && (!taken_over || promoting)
                    && retry.ready(tokio::time::Instant::now())
                {
                    let attempt = if !taken_over && outgoing {
                        // Share the outgoing builder's active marker while it finishes.
                        if let Some((locks, generation, roots)) = read_remote_owner(&lane.logs) {
                            let l = lane.clone();
                            let result =
                                blocking(move || l.exec.adopt_owner(locks, generation, roots))
                                    .await;
                            if result.is_ok() {
                                if let Some(cache) = &lane.cargo_cache {
                                    cache.set_generation(roots);
                                }
                                adopted = true;
                            }
                            Some(("remote handover adopt", result))
                        } else {
                            None
                        }
                    } else {
                        // Drain builds under the adopted marker before switching owners: no
                        // job starts while `promoting`, and jobs that fetched concurrently
                        // recheck it under this lock. Never awaited here: those builds run
                        // for as long as their steps take, and this heartbeat keeps the
                        // lane's record on the hub meanwhile (hgl-ai#1712). The next
                        // heartbeat tries again.
                        let owner = if promoting {
                            lane.promoting.store(true, Ordering::SeqCst);
                            lane.owner_gate.clone().try_write_owned().ok().map(Some)
                        } else {
                            Some(None)
                        };
                        match owner {
                            None => None,
                            Some(_owner) => {
                                let result =
                                    take_remote_owner(&lane, &stop, own_locks, own_gen).await;
                                if result.is_ok() {
                                    adopted = false;
                                    if promoting {
                                        let l = lane.clone();
                                        let cleaned =
                                            blocking(move || clean_leftovers(&l)).await.is_ok();
                                        lane.cleaned.store(cleaned, Ordering::SeqCst);
                                        lane.promoting.store(false, Ordering::SeqCst);
                                    }
                                }
                                let step = if promoting {
                                    "remote marker promotion"
                                } else {
                                    "remote takeover"
                                };
                                Some((step, result))
                            }
                        }
                    };
                    if *stop.borrow() {
                        break;
                    }
                    if let Some((step, result)) = attempt {
                        let pending = match result {
                            Ok(()) => {
                                taken_over = true;
                                retry = TakeoverRetry::new(settings.heartbeat);
                                None
                            }
                            Err(HostError::Failed(why) | HostError::Unreachable(why)) => {
                                let why = hgl_ai_proto::redact::single_line(&why, 250);
                                let delay = retry.failed(tokio::time::Instant::now());
                                tracing::warn!(builder = %lane.label, "{step} failed: {why}; retrying in {delay:?}");
                                Some(format!("{step} failed: {why}"))
                            }
                        };
                        *lane
                            .takeover_failure
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = pending;
                    }
                }
                let ready =
                    taken_over && lane.reachable() && !lane.promoting.load(Ordering::SeqCst);
                let scheduled = sweep_tick
                    .take()
                    .is_some_and(|not_after| UtcClock.now_secs() <= not_after);
                if (!recovered || scheduled) && ready && !adopted && lane.awake(&bus).await {
                    if lane.snapshot_root.is_some() {
                        let _ = sweep_snapshots.try_send(());
                    }
                    let timeout = recovered.then_some(lane.turn_timeout);
                    match reconcile_runs(&bus, &lane, &lease, chrono::Utc::now(), timeout).await {
                        Ok(()) => recovered = true,
                        Err(e) => {
                            tracing::warn!(builder = %lane.label, "recovering builder runs: {e}")
                        }
                    }
                }
                if ready && (recovered || adopted) && !lane.cleaned.load(Ordering::SeqCst) {
                    // Leftovers of an earlier run of this builder. Jobs wait for the first
                    // pass only: a leftover that cannot be removed (a file a stray process
                    // holds open on Windows) must not hold the lane's queue (hgl-ai#1250).
                    let l = lane.clone();
                    let done = blocking(move || clean_leftovers(&l)).await;
                    let failed = done.err().map(leftover_lines);
                    let why = failed.as_ref().map(leftover_reason);
                    let was = std::mem::replace(
                        &mut *lane.leftovers.lock().unwrap_or_else(|e| e.into_inner()),
                        why.clone(),
                    );
                    match failed {
                        None => {
                            lane.cleaned.store(true, Ordering::SeqCst);
                            reported.clear();
                            if was.is_some() {
                                tracing::info!(builder = %lane.label, "leftovers cleaned up");
                            }
                        }
                        // The record has room for a summary; the log names each one.
                        Some(failed) if failed != reported => {
                            let n = failed.len();
                            for (i, line) in failed.iter().enumerate() {
                                let line = hgl_ai_proto::redact::single_line(line, 1000);
                                tracing::warn!(builder = %lane.label, "leftover {}/{n}: {line}", i + 1);
                            }
                            tracing::warn!(builder = %lane.label, "{n} leftover failures; jobs are taken meanwhile and the cleanup retried each heartbeat");
                            reported = failed;
                        }
                        Some(_) => {}
                    }
                    lane.swept.store(true, Ordering::SeqCst);
                } else if ready
                    && let Some(cache) = lane.cargo_cache.as_ref().filter(|c| c.needs_retry())
                {
                    let (cache, ex) = (cache.clone(), lane.exec.clone());
                    if let Err(e) = blocking(move || cache.prune(ex.as_ref())).await {
                        tracing::warn!(builder = %lane.label, "retrying Cargo cache cleanup: {e:?}");
                    }
                }
                let scheduled_probe = probe_tick.take();
                if ready {
                    retry_stale(&lane).await;
                    let changed =
                        match preflight::active_recipe_tools(&bus, lane.exec.platform()).await {
                            Ok(snapshot) if recipes.as_ref() != Some(&snapshot) => {
                                recipes = Some(snapshot);
                                true
                            }
                            _ => false,
                        };
                    if changed
                        || !probed
                        || !was_ready
                        || scheduled_probe.is_some_and(|not_after| UtcClock.now_secs() <= not_after)
                    {
                        let (ex, configured) = (lane.exec.clone(), settings.toolchains.clone());
                        let required = recipes
                            .as_ref()
                            .map(|snapshot| snapshot.tools.clone())
                            .unwrap_or_default();
                        let result =
                            blocking(move || probe_tools(ex.as_ref(), &configured, required)).await;
                        probed = result.is_ok();
                        if let Ok(p) = result {
                            *lane.probe.lock().unwrap_or_else(|e| e.into_inner()) = p;
                        }
                    } else if lane.exec.sdk("hgraph-sdks").is_some() {
                        // A successful install can precede the end of its build
                        // by hours. Refresh both tags and write access on each heartbeat.
                        let ex = lane.exec.clone();
                        let inventory = blocking(move || ex.hgraph_sdks()).await;
                        lane.probe
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .hgraph_sdks = inventory;
                    }
                }
                was_ready = ready;
                lane.refresh_outgoing(false);
                if lost.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                    // The record is the new holder's now.
                    break;
                }
                let res = if lane.sleep_grace.is_some() {
                    lane.power_event(&bus, PowerEvent::Heartbeat)
                        .await
                        .map(drop)
                } else if gate == Gate::Retired && lane.load() == 0 {
                    bus.builder_del(&lane.label).await
                } else {
                    bus.builder_put(&lane.record()).await
                };
                if let Err(e) = res {
                    tracing::warn!(builder = %lane.label, "writing the builder record: {e}");
                }
                ticks.poll.notify_one();
                let mut rx = lane.conn.as_ref().map(|c| c.watch());
                tokio::select! {
                    _ = tokio::time::sleep(settings.heartbeat) => {}
                    _ = stop.changed() => break,
                    Some(maintenance) = ticks.maintenance.recv() => match maintenance {
                        Maintenance::Probe { not_after } => probe_tick = Some(not_after),
                        Maintenance::Sweep { not_after } => sweep_tick = Some(not_after),
                    },
                    _ = async { match rx.as_mut() { Some(r) => { let _ = r.changed().await; } None => std::future::pending().await } } => {}
                }
            }
        })
    };
    // From here every way out goes through the cleanup below: the tasks above stop and
    // the lease is given back.
    // The most jobs this inbox hands out unacknowledged: what the lane holds, what its
    // slots run and a fixed allowance for jobs handed back or held elsewhere (hgl-ai#1530).
    // Set on the durable in place; pending jobs and the ack floor are kept.
    let cap = lane.held_max.load(Ordering::SeqCst) + lane.slots as usize + RECOVERY_ALLOWANCE;
    let options = hgl_ai_bus::InboxOptions {
        max_ack_pending: Some(i64::try_from(cap).unwrap_or(i64::MAX)),
        ..Default::default()
    };
    let (mut inbox, mut fatal) = match bus.inbox_with(&lane.inbox, options).await {
        Ok(i) => (Some(i), None),
        Err(e) => (None, Some(ServiceError::from(e))),
    };
    let log_error = Arc::new(Mutex::new(None));
    let log_server = inbox.as_ref().map(|_| {
        let (bus, lane, stop, stop_tx, log_error) = (
            bus.clone(),
            lane.clone(),
            shutdown.clone(),
            stop_tx.clone(),
            log_error.clone(),
        );
        tokio::spawn(async move {
            if let Err(e) = crate::log::serve(bus, lane, stop).await {
                *log_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
                let _ = stop_tx.send(true);
            }
        })
    });
    // Each running job's cancel and its delivery's stream sequence.
    let running = Arc::new(Mutex::new(std::collections::BTreeMap::<
        String,
        (Cancel, u64),
    >::new()));
    let mut jobs = tokio::task::JoinSet::new();
    let idle = Arc::new(Notify::new());
    // The jobs accepted and not started, by stream sequence: the lane starts the oldest
    // first, and each shows on the hub as queued with its place (hgl-ai#1530).
    let mut held = std::collections::BTreeMap::<u64, Held>::new();
    // Bridge only the gap from dispatch to the claim's admission CAS.
    let mut starting = Starting::new();
    let mut draining = lane.outgoing().is_some();
    let mut next_handover_check = tokio::time::Instant::now();
    let mut awaiting_probe = lane.admission.dedupe && !settings.toolchains.is_empty();
    // Jobs handed back at the held limit, by stream sequence, until pulled again or aged
    // out of the stream: still this lane's to account for, not older jobs elsewhere
    // (hgl-ai#1530 r23). Each is one the hub counts as handed out, so there are never more
    // than the cap, or than the durable had handed out when it opened where a former
    // setting allowed more: above the cap the hub hands out nothing new, so that excess
    // only shrinks. Remembering fewer would leave an inherited excess unaccounted for, and
    // the oldest job could never be shown to be the oldest (hgl-ai#1530 r23, Forge 7770).
    let returned_max = cap.max(inbox.as_ref().map_or(0, |i| {
        usize::try_from(i.opened_pending()).unwrap_or(usize::MAX)
    }));
    let mut returned = std::collections::BTreeSet::<u64>::new();
    let mut kept_at = tokio::time::Instant::now();
    let mut sweep = crate::worktree::Sweep::default();
    while let Some(inbox) = inbox.as_mut() {
        if *shutdown.borrow() || *drain.borrow() {
            break;
        }
        while jobs.try_join_next().is_some() {}
        if snapshot_sweeps.try_recv().is_ok()
            && let Some(root) = &lane.snapshot_root
        {
            sweep.start(crate::worktree::expired(
                bus.clone(),
                root.clone(),
                lane.inbox.clone(),
                std::time::SystemTime::now(),
            ));
        }
        // A delivery may have become local while the scan was in flight.
        if let Some(expired) = sweep.completed()
            && !expired.is_empty()
            && let Ok(other) = lane.runs.others()
        {
            let mut keep: BTreeSet<_> = other.runs.into_keys().collect();
            keep.extend(held.values().map(|h| h.job.id.clone()));
            keep.extend(
                running
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .keys()
                    .cloned(),
            );
            for bundle in expired {
                bundle.remove_unclaimed(&keep);
            }
            #[cfg(feature = "integration-tests")]
            lane.observed.send_modify(|e| e.swept = true);
        }
        lane.refresh_outgoing(false);
        // With the outgoing builder's running builds: `concurrency` for both processes. The
        // pools count peers through the ledger (hgl-ai#1530). Profiled
        // lanes also wait for the outgoing builder to drain.
        // Drain pauses starts, but still records deliveries in the bounded queue.
        // Retirement, sleep and process handover give the deliveries back.
        let accepting = lane.gate() != Gate::Retired && lane.power_awake.load(Ordering::SeqCst);
        if !accepting {
            release(&mut held).await;
        }
        let step_pause = lane.step_pause();
        let paused_for_steps = step_pause.is_some();
        let mut waiting = step_pause.or_else(|| lane.waiting_for());
        // A final delivery may already be acknowledged. Settle it through
        // the normal claim path before using the pending count for new work.
        let replay = held.iter().find_map(|(&seq, h)| h.replay.then_some(seq));
        // An older job outstanding elsewhere comes back only through a pull: the lane pulls
        // for it even with its queue full (hgl-ai#1530 r23).
        let mut older_elsewhere = false;
        if waiting.is_none() && !held.is_empty() && replay.is_none() {
            let running = || {
                let running = running.lock().unwrap_or_else(|e| e.into_inner());
                running.values().map(|(_, seq)| *seq).collect()
            };
            let own = Own {
                held: held.keys().copied().collect(),
                running,
            };
            waiting = match held_back(inbox, &lane.runs, own, &mut returned).await {
                Ok(why) => why,
                Err(why) => {
                    tracing::warn!(builder = %lane.label, "{why}");
                    Some("cannot account for the jobs outstanding in its inbox".into())
                }
            };
            older_elsewhere = waiting.is_some();
        }
        let held_max = lane.held_max.load(Ordering::SeqCst);
        // An incoming builder can pull the old queue before its first tool
        // probe, or hit a retryable hub read timeout during submission. Reconsider
        // those deliveries once the lane is identifiable, bounding retries so a
        // persistent failure never blocks later jobs.
        if tools_known(&lane.record(), &settings) {
            let first_probe = std::mem::take(&mut awaiting_probe);
            for h in held.values_mut().filter(|h| {
                !h.replay && (h.submission.pending() || (first_probe && h.submission.key.is_none()))
            }) {
                let retries_left = if h.submission.pending() {
                    h.submission.retries_left - 1
                } else {
                    SUBMIT_RETRIES
                };
                h.submission =
                    submit(&bus, &lane, &settings, &h.job, &starting, retries_left).await;
            }
        }
        // A predecessor can register its slot before its admission CAS.
        // Check through its last release, including a quick terminal result.
        if draining {
            draining = lane.outgoing().is_some();
            if !draining || tokio::time::Instant::now() >= next_handover_check {
                recheck_handover(&bus, &mut held).await;
                next_handover_check = tokio::time::Instant::now() + Duration::from_millis(500);
            }
        }
        let paused = paused_for_steps || lane.gate() != Gate::Active;
        let order = held_order(&held);
        let places = places(&held, &order, paused);
        lane.set_waiting(
            places.iter().map(|p| p.1).max().unwrap_or_default() as usize,
            waiting.as_deref(),
        );
        let next = order
            .iter()
            .find(|&&seq| held[&seq].submission.share.is_some())
            .or_else(|| {
                replay
                    .as_ref()
                    .or(order.first())
                    .filter(|&&seq| waiting.is_none() && !held[&seq].submission.pending())
            })
            .filter(|_| !paused);
        // A submission can see a drain before the next heartbeat, even while
        // this lane is in a pull. Check before starting, including subscribers.
        if next.is_some() && !Box::pin(can_start(&bus, &lane)).await {
            continue;
        }
        let Some(Held {
            d,
            job,
            replay,
            mut submission,
            ..
        }) = next.and_then(|seq| held.remove(seq))
        else {
            if let Some(why) = &waiting {
                record_queued(&bus, &lane, &mut held, &places, why).await;
            }
            lane.note_admission_pass();
            if !held.is_empty() && kept_at.elapsed() >= KEEPALIVE {
                let by = tokio::time::Instant::now() + HUB_SIGNALS;
                for h in held.values() {
                    let _ = tokio::time::timeout_at(by, h.d.in_progress()).await;
                }
                // A full or drained lane may not reach the claim check for
                // a long time. Release retired deliveries within this same
                // maintenance budget so they stop occupying inbox credit.
                let mut retired = Vec::new();
                for (&seq, h) in &mut held {
                    if !crate::request::automatic(&h.job.id, h.d.msg_id.as_deref()) {
                        continue;
                    }
                    let owner = crate::request::owns_delivery(&bus, &h.job, &lane.label, seq);
                    match tokio::time::timeout_at(by, owner).await {
                        Ok(Ok(false)) => {
                            // Keep accounting for a renewed delivery until
                            // the broker confirms it has left the inbox.
                            if let Ok(Ok(())) = tokio::time::timeout_at(by, h.d.ack()).await {
                                publication_ended(&lane, &h.job, seq, false);
                                retired.push(seq);
                            } else {
                                // The ACK may have landed without a reply.
                                // Settle it before counting pending credit.
                                h.replay = true;
                            }
                        }
                        Err(_) => break,
                        _ => {}
                    }
                }
                for seq in retired {
                    held.remove(&seq);
                }
                kept_at = tokio::time::Instant::now();
            }
            if !accepting || (held.len() >= held_max && !older_elsewhere) {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    _ = idle.notified() => {}
                    _ = shutdown.changed() => {}
                    () = fired(&mut drain) => {}
                }
                continue;
            }
            // Wait long only with nothing to start or show; otherwise look again soon.
            let wait = if held.is_empty() && waiting.is_none() {
                Duration::from_secs(2)
            } else {
                Duration::from_millis(500)
            };
            // Never cancelled here, by a shutdown, a drain or a timeout: a pull dropped after
            // the hub sent its job would hide that job from every builder until `ack_wait`
            // ends. The read bounds itself and hands back what it took (hgl-ai#1530).
            let got = inbox
                .fetch(held_max.saturating_sub(held.len()).max(1), wait)
                .await;
            let deliveries = match got {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!(builder = %lane.label, "reading the inbox: {e}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };
            for d in deliveries {
                #[cfg(feature = "integration-tests")]
                lane.observed.send_modify(|e| e.deliveries.push(d.seq));
                returned.remove(&d.seq);
                if let Some(job) = accept(&bus, &lane, &settings, &d).await {
                    let Some(replay) = Box::pin(replay_only(&bus, &lane, &job, &d)).await else {
                        let _ = d.nak(Duration::from_secs(15)).await;
                        continue;
                    };
                    let submission = if replay {
                        Submission::default()
                    } else {
                        submit(&bus, &lane, &settings, &job, &starting, SUBMIT_RETRIES).await
                    };
                    // A redelivery of a held job replaces it: the newer delivery is live.
                    held.insert(
                        d.seq,
                        Held {
                            d,
                            job,
                            replay,
                            submission,
                            shown: None,
                        },
                    );
                }
                // Make room for an older job or a replay at capacity. A replay
                // must never leave credit in the handed-back set.
                if held.len() > held_max
                    && let Some(seq) = held
                        .iter()
                        .rev()
                        .find_map(|(&seq, h)| (!h.replay).then_some(seq))
                {
                    let newest = held.remove(&seq).expect("held job");
                    let delay = *lane.return_delay.lock().unwrap_or_else(|e| e.into_inner());
                    let back = newest.d.nak(delay);
                    let _ = tokio::time::timeout(HUB_SIGNALS, back).await;
                    returned.insert(seq);
                    // Never more than the hub can have handed out: one forgotten counts as
                    // an older job elsewhere (the lane waits) until it is pulled again.
                    while returned.len() > returned_max {
                        returned.pop_last();
                    }
                }
                let mut high = lane.high_water.lock().unwrap_or_else(|e| e.into_inner());
                *high = (high.0.max(held.len()), high.1.max(returned.len()));
                #[cfg(feature = "integration-tests")]
                lane.observed.send_modify(|e| {
                    e.high_water = *high;
                });
            }
            continue;
        };
        lane.note_admission_pass();
        let required_delivery = match crate::request::movement(&bus, &job.id).await {
            Ok(Some(m)) if !m.owns_delivery(&job, &lane.label, d.seq) => {
                // The handoff may have followed an unconfirmed settlement.
                if let Err(e) = store::retire_candidate(&bus, d.seq).await {
                    tracing::warn!("retiring displaced result of {}: {e}", job.id);
                    let _ = d.nak(Duration::from_secs(5)).await;
                    continue;
                }
                if d.ack().await.is_ok() {
                    publication_ended(&lane, &job, d.seq, false);
                }
                continue;
            }
            Err(_) => {
                let _ = d.nak(Duration::from_secs(5)).await;
                continue;
            }
            Ok(m) => m.map(|_| d.seq),
        };
        let claim = match claim(&lane, &job, required_delivery, replay) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(builder = %lane.label, seq = d.seq, from = %d.note.sender, "terminating a build job: {e}");
                let _ = d.term().await;
                continue;
            }
        };
        let cancel = Cancel::default();
        // Stream sequences start at one. A replay still occupies its slot,
        // but zero is below every retention floor, here and across handover.
        let credit = if replay { 0 } else { d.seq };
        let occupied = {
            let mut jobs = running.lock().unwrap_or_else(|e| e.into_inner());
            match jobs.entry(job.id.clone()) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert((cancel.clone(), credit));
                    false
                }
                std::collections::btree_map::Entry::Occupied(_) => true,
            }
        };
        if occupied {
            let _ = d.nak(Duration::from_secs(15)).await;
            continue;
        }
        // Held on this host's disk while it runs: an incoming builder leaves it alone.
        let run = match lane
            .runs
            .register_job(&job.id, credit, submission.share.is_some())
        {
            Ok(r) => Arc::new(Mutex::new(r)),
            Err(e) => {
                tracing::warn!(builder = %lane.label, "registering build {}: {e}", job.id);
                running
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&job.id);
                let _ = d.nak(Duration::from_secs(15)).await;
                continue;
            }
        };
        if lane.sleep_grace.is_some() {
            lane.active_jobs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(ActiveBuild {
                    seq: d.seq,
                    job: job.clone(),
                });
            if !lane.awake(&bus).await {
                lane.active_jobs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|j| j.seq != d.seq);
                running
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&job.id);
                drop(run);
                let _ = d.nak(Duration::from_secs(5)).await;
                continue;
            }
        }
        let uses_slot = submission.share.is_none();
        if uses_slot {
            lane.busy.fetch_add(1, Ordering::SeqCst);
            #[cfg(feature = "integration-tests")]
            lane.first_dispatch.get_or_init(|| job.id.clone());
            #[cfg(feature = "integration-tests")]
            lane.observed
                .send_modify(|e| e.dispatched.push(job.id.clone()));
            if let Some(key) = &submission.key {
                starting.retain(|_, rx| rx.has_changed().is_ok());
                let (tx, rx) = watch::channel(job.id.clone());
                submission.starting = Some(tx);
                for h in held.values_mut() {
                    if h.submission.key.as_ref() == Some(key) && h.submission.share.is_none() {
                        h.submission.share = Some(Share::Starting(rx.clone()));
                    }
                }
                starting.insert(key.clone(), rx);
            }
        }
        let (bus, lane, settings, running, idle) = (
            bus.clone(),
            lane.clone(),
            settings.clone(),
            running.clone(),
            idle.clone(),
        );
        jobs.spawn(async move {
            let snapshot =
                crate::worktree::ConsumedSnapshot::of(lane.snapshot_root.as_deref(), &job);
            let d = Arc::new(d);
            let (renew, mut early) = mpsc::channel::<tokio::sync::oneshot::Sender<()>>(1);
            let keep = {
                let d = d.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = tokio::time::sleep(KEEPALIVE) => {}
                            // A lost run subscription needs a fresh reader
                            // sooner than the normal one-minute renewal.
                            Some(resume) = early.recv() => {
                                tokio::time::sleep(Duration::from_secs(1)).await;
                                let _ = resume.send(());
                            }
                        }
                        let _ = d.in_progress().await;
                    }
                })
            };
            // The job's hub writes after a cancellation share one budget, from the
            // cancellation, to the last: the wake renewals, the claim, the verdict's, the
            // forwarder's, the requeue and the final publication. Registered before the
            // first of them.
            let budget = StopBudget::new(&cancel);
            // A redelivered job that ended before (its receipt not yet published):
            // publish that result, build nothing again.
            let out = match claim {
                Claim::Saved(s) => JobOutcome::Publish(s),
                Claim::Run => {
                    let _owner_guard = lane.owner_gate.clone().read_owned().await;
                    if lane.promoting.load(Ordering::SeqCst) || lane.gate() != Gate::Active {
                        JobOutcome::Retry
                    } else {
                        let at = d.note.created_at.clone();
                        Box::pin(run_job(
                            &bus,
                            &lane,
                            &settings,
                            &job,
                            &cancel,
                            &budget,
                            d.seq,
                            replay,
                            &run,
                            &at,
                            &renew,
                            &mut submission,
                        ))
                        .await
                    }
                }
            };
            let mut settlement = match &out {
                JobOutcome::Publish(s) => {
                    budget
                        .run(finish(&bus, &lane, &job, s, &cancel, d.seq))
                        .await
                }
                JobOutcome::Recover => {
                    budget
                        .run(Box::pin(receipts::recover(&bus, &lane, &job, d.seq)))
                        .await
                }
                JobOutcome::Done => Some(Settlement::Ack),
                JobOutcome::Retry => None,
            }
            .unwrap_or(Settlement::Retry);
            if !matches!(settlement, Settlement::Retry) {
                match budget.run(store::retire_candidate(&bus, d.seq)).await {
                    Some(Ok(())) => {}
                    Some(Err(e)) => {
                        tracing::warn!("retiring staged result of {}: {e}", job.id);
                        if transient(&e) {
                            settlement = Settlement::Retry;
                        }
                    }
                    None => settlement = Settlement::Retry,
                }
            }
            if let Settlement::Lost(why) = &settlement {
                budget
                    .run(receipts::record_loss(&bus, &lane, &job, &d, why))
                    .await;
            }
            let terminal = !matches!(settlement, Settlement::Retry);
            keep.abort();
            // Bounded: a lane stopping for a partition must not wait on the hub.
            let bounded = Duration::from_secs(10);
            let forget = || {
                running
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&job.id);
                drop(run);
            };
            let confirmed = settle(
                terminal,
                forget,
                || async {
                    if matches!(settlement, Settlement::Lost(_)) {
                        hub_settle(&budget, bounded, d.term()).await
                    } else {
                        hub_settle(&budget, bounded, d.ack()).await
                    }
                },
                // A shutdown or transient failure returns the delivery.
                || hub_settle(&budget, bounded, d.nak(Duration::from_secs(15))),
            )
            .await;
            if !confirmed {
                snapshot.retain();
            } else if matches!(out, JobOutcome::Publish(_) | JobOutcome::Recover) {
                publication_ended(&lane, &job, d.seq, true);
            }
            lane.active_jobs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|j| j.seq != d.seq);
            if uses_slot {
                lane.busy.fetch_sub(1, Ordering::SeqCst);
            }
            idle.notify_one();
        });
    }
    drop(sweep);
    // Jobs accepted and not started go back to the inbox, for the incoming builder of a
    // handover or this one when it runs again.
    release(&mut held).await;
    #[cfg(feature = "integration-tests")]
    if *drain.borrow() {
        lane.observed.send_modify(|e| e.drained = true);
    }
    // Draining (hgl-ai#1136): the running builds finish and publish first, unless a
    // shutdown (or a lost lease) comes before they do; a handover keeps them running.
    if !handover.load(Ordering::SeqCst) && !*shutdown.borrow() && !jobs.is_empty() {
        tracing::info!(builder = %lane.label, running = jobs.len(), "draining: finishing running builds");
        loop {
            tokio::select! {
                j = jobs.join_next() => if j.is_none() { break },
                _ = shutdown.changed() => break,
            }
        }
    }
    let handing_over = handover.load(Ordering::SeqCst)
        && fatal.is_none()
        && lost.lock().unwrap_or_else(|e| e.into_inner()).is_none()
        && log_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none();
    if handing_over {
        // From here the incoming builder speaks for the label: no presence, no record,
        // and the borrowers' link to an SSH master is its to set.
        lane.handed_over.store(true, Ordering::SeqCst);
        if let Some(conn) = &lane.conn {
            conn.retire_link();
        }
    } else {
        // Shutdown: stop running builds; they clean up and return their jobs.
        for (c, _) in running.lock().unwrap_or_else(|e| e.into_inner()).values() {
            c.cancel();
        }
        while jobs.join_next().await.is_some() {}
    }
    if let Some(log_server) = log_server {
        log_server.abort();
        let _ = log_server.await;
    }
    hb.abort();
    let _ = hb.await;
    if !handing_over {
        let _ = conn_stop_tx.send(true);
        if let Some(s) = &mut supervisor {
            let _ = s.await;
        }
    }
    refresher.abort();
    let _ = refresher.await;
    // Bounded: the hub may not answer (a partition ended this lane). The record and the
    // lease are this lane's only while it holds the lease: after a loss they are the new
    // holder's.
    let bounded = Duration::from_secs(10);
    if let Some(l) = lease.lock().await.take() {
        let retire = async {
            if let Some((host, _)) = &lane.main_node {
                bus.main_exit(host, &lane.power_id).await?;
            }
            if lane.sleep_grace.is_some() {
                bus.power_exit(&lane.power_id).await
            } else if handing_over {
                // The label stays `active`: the incoming builder rewrites its record.
                Ok(())
            } else {
                bus.builder_del(&lane.label).await
            }
        };
        match tokio::time::timeout(bounded, retire).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(builder = %lane.label, "removing the builder record: {e}")
            }
            Err(_) => {
                tracing::warn!(builder = %lane.label, "removing the builder record: no answer")
            }
        }
        let _ = tokio::time::timeout(bounded, l.lease.release()).await;
    }
    if handing_over {
        // The lease went first: the incoming builder takes the label with this lock.
        drop(flock);
        finish_handed_over(&lane, &mut jobs, &running, outer, handing).await;
        let _ = conn_stop_tx.send(true);
        if let Some(s) = supervisor {
            let _ = s.await;
        }
    } else {
        drop(flock);
    }
    forward.abort();
    if let Some(why) = lost.lock().unwrap_or_else(|e| e.into_inner()).take() {
        return Err(ServiceError::Other(format!(
            "builder {}: the lease {why}",
            lane.label
        )));
    }
    if let Some(e) = log_error.lock().unwrap_or_else(|e| e.into_inner()).take() {
        return Err(ServiceError::Other(format!(
            "builder {}: log service failed: {e}",
            lane.label
        )));
    }
    match fatal.take() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Until a handover is requested; never when nobody can request one any more.
async fn requested(handing: &mut watch::Receiver<Handing>) {
    if handing.wait_for(|h| *h != Handing::No).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Whether lease `holder` names a builder of this host (label `host`, host id `id`).
pub(crate) fn same_host(holder: &str, host: &str, id: &str) -> bool {
    holder.starts_with(&format!("{host} pid "))
        && holder.contains(" (builder) ")
        && holder.ends_with(&format!(" id {id}"))
}

/// After a lane is handed over: its running builds finish. At the deadline they are
/// stopped and end `stopped` (the sender may run them again); on a shutdown they are
/// stopped and their jobs go back to the inbox.
async fn finish_handed_over(
    lane: &Lane,
    jobs: &mut tokio::task::JoinSet<()>,
    running: &Mutex<std::collections::BTreeMap<String, (Cancel, u64)>>,
    mut outer: watch::Receiver<bool>,
    mut handing: watch::Receiver<Handing>,
) {
    let stop_all = || {
        let running = running.lock().unwrap_or_else(|e| e.into_inner());
        for (c, _) in running.values() {
            c.cancel();
        }
        running.len()
    };
    tracing::info!(builder = %lane.label, "handed over; finishing {} running builds", jobs.len());
    let (mut stopping, mut announced) = (false, true);
    loop {
        let until = match *handing.borrow() {
            Handing::Until(t) => Some(t),
            _ => None,
        };
        tokio::select! {
            j = jobs.join_next() => if j.is_none() { break },
            _ = async move {
                match until {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending().await,
                }
            }, if !stopping => {
                lane.expired.store(true, Ordering::SeqCst);
                let n = stop_all();
                tracing::warn!(builder = %lane.label, "the handover deadline passed: stopping {n} running builds");
                stopping = true;
            }
            r = handing.changed(), if announced => announced = r.is_ok(),
            _ = outer.wait_for(|s| *s), if !stopping => {
                let n = stop_all();
                tracing::info!(builder = %lane.label, "stopping: cancelling {n} running builds");
                stopping = true;
            }
        }
    }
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
        let (record, revision) = match orphan::read(bus, id).await {
            Ok(Some(entry)) => entry,
            Ok(None) | Err(store::StoreError::Other(_)) => continue,
            Err(e) => return Err(e),
        };
        let s = &record.summary;
        if !orphan::active(s.status)
            // Redelivery publishes the requested stop, including its receipt.
            || store::cancelling(s)
            || store::finishing(s)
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
    cancel: &Cancel,
    budget: &StopBudget,
    seq: u64,
    replay: bool,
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
        queued_ms: queued_ms(enqueued, chrono::Utc::now()),
    };
    if !budget.holds(lane.await_wake(bus, cancel)).await {
        return JobOutcome::Retry;
    }
    let log_dir = lane.logs.join(&job.id);
    let mut s0 = driver::start(&meta, lane.exec.as_ref(), &log_dir, BuildStatus::Running);
    // A queued cancellation and starting the job compete on one revision.
    // A redelivered abandoned/cancelled job publishes its refusal without running steps.
    let key = hgl_ai_proto::build::run_key(&job.id);
    let Ok(revision) = bus.build_revision(&key).await else {
        return JobOutcome::Retry;
    };
    match store::run_revision(bus, &job.id).await {
        Ok(entry) => {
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
                if let Some(reason) = store::recorded_refusal(previous) {
                    if orphan::is_orphan_stop(previous) {
                        match store::completion_result(bus, &lane.label, job, seq).await {
                            Ok(Some((saved, _))) => return JobOutcome::Publish(Box::new(saved)),
                            Ok(None) => {}
                            Err(_) => return JobOutcome::Retry,
                        }
                    }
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
                        Ok(None) => {
                            store::saved_progress(&log_dir, job, &lane.label, seq).unwrap_or(s0)
                        }
                        Err(_) => return JobOutcome::Retry,
                    };
                    return JobOutcome::Publish(Box::new(driver::cancelled(own, reason)));
                }
                if previous.status.is_final() {
                    return JobOutcome::Recover;
                }
            }
            // A trimmed result still owes exactly the same recipients.
            if replay && entry.is_none() && revision != 0 {
                return JobOutcome::Recover;
            }
            match store::completion_result(bus, &lane.label, job, seq).await {
                Ok(Some((saved, _))) => return JobOutcome::Publish(Box::new(saved)),
                Ok(None) => {}
                Err(_) => return JobOutcome::Retry,
            }
            if entry.as_ref().is_some_and(|(s, _)| store::finishing(s)) {
                return match store::saved_candidate(bus, &lane.label, job, seq).await {
                    Ok(Some(saved)) => JobOutcome::Publish(Box::new(saved)),
                    _ => JobOutcome::Retry,
                };
            }
            if replay {
                // A non-final run needs normal admission before execution.
                return JobOutcome::Retry;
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
                    if let Err(e) = store::run_update_revision(bus, &queued, claimed).await {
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
    if let Some(reason) = requested {
        // Concurrent shutdown may have returned an unfinished iteration
        // for requeue. The accepted stop still owns its completed steps.
        let own = result
            .or_else(|| store::saved_progress(&log_dir, job, &lane.label, seq))
            .unwrap_or(s0);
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

/// Execute a claimed job, returning it to the inbox on shutdown or loss of contact.
#[allow(clippy::too_many_arguments)]
async fn execute_job(
    bus: &Arc<Bus>,
    lane: &Arc<Lane>,
    settings: &Settings,
    job: &BuildJob,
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
    let decision = admit(
        bus, lane, settings, job, &stored, &s0, cancel, seq, submission,
    )
    .await;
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
        train_base: job.train_base.clone(),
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
    // The first attempt's steps, while a retry waits for the remote.
    let mut started: Option<Summary> = None;
    loop {
        if cancel.is_cancelled() {
            return stopped_at_deadline(lane, started);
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
                retried = true;
                if !wait_reachable(lane, cancel).await {
                    return None;
                }
                continue;
            }
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Summary>();
        let fwd = {
            let job = job.clone();
            let (bus, lane, budget) = (bus.clone(), lane.clone(), budget.clone());
            tokio::spawn(async move {
                while let Some(s) = rx.recv().await {
                    let put = budget.run(async {
                        if lane.awake(&bus).await {
                            store::run_put_claimed(&bus, &s, &job, seq).await.err()
                        } else {
                            None
                        }
                    });
                    if let Some(Some(e)) = put.await {
                        tracing::warn!("writing run {}: {e}", s.id);
                    }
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
        if job.verdict.is_some() && budget.holds(lane.await_wake(bus, cancel)).await {
            let mut s = s0.clone();
            s.base_sha = ws.base_sha.clone();
            // Bounded: every step's two attempts and a margin. A builder not done by then
            // is presumed gone, and the gate asks another (BUILD-15).
            let until = running_until(&stored.recipe, lane.exec.platform(), chrono::Utc::now());
            // Under the stop budget, as the job's other writes.
            match budget
                .run(store::verdict_put_claimed(bus, job, &s, Some(until), seq))
                .await
            {
                Some(Ok(true)) => {}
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
        // An explicit revision selects the steps, never the cache writer.
        // The release and compiler repos may be absent from the review.
        use driver::SdkAuthority;
        let sdk_authority = if !stored.recipe.steps.iter().any(driver::needs_hgraph) {
            SdkAuthority::ReadOnly
        } else if job.recipe_rev.is_none() {
            SdkAuthority::Current
        } else {
            match store::recipe_get(bus, &job.repo, None).await {
                Ok(Some(active))
                    if active.revision == stored.revision && active.key == stored.key =>
                {
                    SdkAuthority::Current
                }
                Ok(Some(active))
                    if active.recipe.steps.iter().any(driver::needs_hgraph)
                        && active.recipe.hgraph_repo().is_some() =>
                {
                    git_urls.extend(urls(&active.recipe));
                    SdkAuthority::Active(Box::new(active.recipe))
                }
                _ => SdkAuthority::ReadOnly,
            }
        };
        let opts = Options {
            sdk_authority,
            admission: lane.step_pool.as_ref().map(|pool| pool.build()),
            only: job.steps.clone(),
            keep_going: job.keep_going,
            // A full PR verdict still skips main/release-only steps while running every
            // PR-applicable step regardless of changed paths (hgl-ai#1385).
            trigger: crate::selection::job_trigger(job, ws.base_sha.clone()),
            gate: job.verdict.is_some(),
            env,
            git_urls,
            cargo: lease
                .as_ref()
                .map(|lease| CargoPaths::BuilderLease((&lease.path).into())),
            log_dir: log_dir.clone(),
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
        let drive = blocking(move || {
            driver::drive(ex.as_ref(), &w, &recipe, &m, &opts, &c, &mut |s| {
                // Persist the completed steps before waiting on wake or hub I/O.
                if let Err(e) = store::write_builder_progress(&opts.log_dir, s, seq) {
                    tracing::warn!("saving progress for {}: {e}", s.id);
                }
                if let Some((rt, lane, bus, budget, shutdown)) = &check
                    && !rt.block_on(budget.holds(lane.await_wake(bus, &c)))
                    && !c.is_cancelled()
                {
                    shutdown.cancel();
                }
                let _ = tx.send(s.clone());
            })
        });
        tokio::pin!(drive);
        let (mut driven, closed) = tokio::select! {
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
        if let Some(j) = &ws.job {
            lane.live
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(j);
        }
        let (ex, w) = (lane.exec.clone(), ws.clone());
        let keep = !driven.unreachable && ran_to_end(&driven.summary);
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
        // Fail-fast interrupts siblings too. An ordinary shutdown preserves
        // the failure, but a sibling that lost local supervision needs takeover.
        let fenced = driven.unreachable && lane.step_fence().is_some();
        if settle_failed_gate(job.verdict.is_some(), fenced, &mut driven.summary)
            || (cancel.is_cancelled() && !shutdown.is_cancelled())
        {
            return Some(driven.summary);
        }
        if closed && driven.unreachable {
            return Some(stopped_after_closure(driven.summary));
        }
        if driven.unreachable {
            // Local profile failures require takeover. A local lane always
            // looks reachable to the SSH retry loop, so requeue directly.
            if fenced {
                return None;
            }
            if retried {
                return Some(driver::not_run(
                    driven.summary,
                    "remote unreachable: the connection dropped twice",
                ));
            }
            retried = true;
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
            // Not the partial aggregate (a failed step before it under --keep-going): the
            // job runs again, so what waiters see is that it is queued.
            let mut s = driven.summary;
            s.status = BuildStatus::Queued;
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
    #[derive(serde::Deserialize)]
    struct Queue {
        #[serde(default)]
        stopping: BTreeSet<String>,
    }
    let key = format!("coord.ahead.{}", job.repo);
    let mut changes = bus.state_watch(&[&key]).await?;
    loop {
        if let Some(entry) = bus.state_get(&key).await?
            && let Ok(queue) = serde_json::from_str::<Queue>(&entry.value)
            && queue.stopping.contains(&job.id)
        {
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
    use crate::admit;
    if !lane.admission.dedupe {
        return None;
    }
    let Ok(plan) = stored
        .recipe
        .plan(lane.exec.platform(), job.steps.as_deref())
    else {
        return None;
    };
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
    let identity = admit::Identity::of(job, stored.revision, &names, &facts)?;
    let me = admit::Me {
        handover: None,
        has_slot: true,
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
/// (naming it in the job's log directory, for [`finish`]), follow the identical build
/// running, or answer from its recent pass.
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
    // Whatever an earlier attempt led does not describe this one (hgl-ai#1710 r6).
    if let Err(e) = admit::begin_attempt(&dir) {
        tracing::warn!(builder = %lane.label, "{}: clearing its admission: {e}; retrying", job.id);
        return Admitted::Retry;
    }
    let Some((identity, mut me)) = identity(lane, settings, job, stored) else {
        return Admitted::Run;
    };
    let key = identity.key();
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

/// How long a job waited, from its note's stamp (whole seconds) to `now`, in milliseconds:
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
    let s = started.filter(|_| lane.expired.load(Ordering::SeqCst))?;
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

pub(crate) fn has_request(dir: &Path, run: &Summary) -> bool {
    std::fs::read(dir.join(REQUEST_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<BuildJob>(&bytes).ok())
        .is_some_and(|job| {
            job.id == run.id
                && job.repo == run.repo
                && Some(&job.head) == run.head.as_ref()
                && job.base == run.base
                && Some(&job.requester) == run.requester.as_ref()
        })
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

/// The order the lane starts the jobs it holds: those asked for a landing or by hand first,
/// then those the coordinator asked at a Ready (hgl-ai#1741), each by stream sequence. A
/// landing's build is never behind one asked at Ready. Among the jobs this lane holds only:
/// one still in the inbox, past its held limit, is not ranked.
fn start_order(jobs: impl Iterator<Item = (u64, bool)>) -> Vec<u64> {
    let (ready, first): (Vec<_>, Vec<_>) = jobs.partition(|(_, at_ready)| *at_ready);
    first.into_iter().chain(ready).map(|(seq, _)| seq).collect()
}

fn held_order(held: &std::collections::BTreeMap<u64, Held>) -> Vec<u64> {
    start_order(held.iter().map(|(seq, h)| (*seq, h.job.at_ready)))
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

/// The inbox delivery is durable until publication, including through handover.
/// Reconstruct this decision from that envelope on every delivery. Do not give
/// seats a write grant on the run or admission records.
async fn submit(
    bus: &Bus,
    lane: &Lane,
    settings: &Settings,
    job: &BuildJob,
    starting: &Starting,
    retries_left: u8,
) -> Submission {
    use crate::admit;
    if !lane.admission.dedupe || job.verdict.is_some() || job.full {
        return Submission::default();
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
                store::run_update_revision(bus, &queued, rev).await.ok()?;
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
/// delivery stops being counted as ours before it stops being pending ([`settle`]), and a
/// lane adds to its own only between these reads, so every delivery sampled as ours was
/// pending when the hub answered. A job that ends in between leaves too many unaccounted
/// (the lane waits a pass), never too few (a newer job starting before an older one).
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

/// End a started job's delivery: `ack` or terminate a settled job, else `nak` it
/// back to the inbox. `forget` stops counting it as this process's (its entry among the
/// running jobs, and the run marker the incoming builder of a handover counts). What a
/// lane counts as accounted for must never include a delivery the hub no longer counts as
/// handed out, or an older job outstanding elsewhere goes unseen ([`held_back`],
/// hgl-ai#1530 r23). An acknowledged delivery leaves the hub's count at once, so it is
/// forgotten first. A returned one stays in that count until it is delivered again, so it
/// is forgotten after, and its run marker keeps its unfinished record from looking
/// orphaned until then. Release saved evidence only on a confirmed ACK or TERM.
async fn settle<A, N>(
    terminal: bool,
    forget: impl FnOnce(),
    ack: impl FnOnce() -> A,
    nak: impl FnOnce() -> N,
) -> bool
where
    A: std::future::Future<Output = bool>,
    N: std::future::Future<Output = bool>,
{
    if terminal {
        forget();
        ack().await
    } else {
        nak().await;
        forget();
        false
    }
}

/// A delivery's ack or nak at the hub: given up after `bound`, and once the job is
/// cancelled when its stop budget is spent, whichever comes first, so the wait for the
/// final publication and for this one together are the budget (hgl-ai#1699).
async fn hub_settle(
    budget: &StopBudget,
    bound: Duration,
    fut: impl std::future::Future<Output = hgl_ai_bus::Result<()>>,
) -> bool {
    matches!(
        tokio::time::timeout(bound, budget.run(fut)).await,
        Ok(Some(Ok(())))
    )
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
        finish(bus, lane, job, s, &Cancel::default(), seq).await,
        Settlement::Retry
    )
}

/// Keep the summary (log directory first, then a gate build's verdict, then the hub) and
/// send the receipts. A local save failure alone must not discard the in-memory
/// result. After the first receipt the hub also has a copy for recovery.
async fn finish(
    bus: &Bus,
    lane: &Lane,
    job: &BuildJob,
    s: &Summary,
    cancel: &Cancel,
    seq: u64,
) -> Settlement {
    let dir = lane.logs.join(&job.id);
    // A queued refusal or a concurrent prune can leave no log directory.
    // Never recreate one with just a summary and no binding to the request.
    let mut saved = false;
    if !dir.exists()
        && let Err(e) = save_request(&dir, job)
    {
        tracing::warn!("saving the request for {}: {e}", job.id);
    } else {
        if let Err(e) = std::fs::write(dir.join(PUBLISHING), seq.to_be_bytes()) {
            tracing::warn!("protecting the result of {}: {e}", job.id);
        }
        if let Err(e) = store::write_builder_final(&dir, s, seq) {
            tracing::warn!("writing {}: {e}", dir.display());
        } else {
            saved = true;
        }
    }
    // The cancellation/recovery CAS already stored the full run. Preserve its steps
    // and timestamps when acknowledging a subsequent delivery.
    let mut run_kept = store::recorded_refusal(s).is_some();
    let mut verdict_kept = job.verdict.is_none();
    // The record this job leads (BUILD-26) gets its result before anyone is told.
    // Only the record the execution that produced `s` led (hgl-ai#1710 r6).
    let admission = crate::admit::bound_lead(&dir, s);
    let mut concluded = admission.is_none();
    let mut to: Vec<_> = std::iter::once(&job.reply_to).chain(&job.notify).collect();
    let mut refused = Vec::new();
    let mut pause = Duration::ZERO;
    let mut sealed = run_kept;
    let mut resolved = None;
    loop {
        let deadline = std::time::Instant::now() + pause;
        while std::time::Instant::now() < deadline {
            if cancel.is_cancelled() {
                return Settlement::Retry;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        pause = (pause * 2).clamp(Duration::from_secs(1), Duration::from_secs(30));
        // Expiry can make the wake check fail permanently. Save the steps
        // before that wait, even when this incarnation can no longer publish.
        // Redelivery rechecks ownership and applies any stop to the backup.
        if !saved && !sealed && lane.sleep_grace.is_some() {
            match store::stage_candidate(bus, job, seq, s).await {
                Ok(()) => saved = true,
                Err(e) if transient(&e) => {
                    tracing::warn!("staging {} before wake: {e}; retrying", s.id);
                    continue;
                }
                Err(e) => return Settlement::Lost(format!("staging result before wake: {e}")),
            }
        }
        // The verdict before the final run: a requester that sees the run ended finds its
        // verdict written (or refused).
        if !lane.await_wake(bus, cancel).await {
            return Settlement::Retry;
        }
        if !sealed {
            match Box::pin(store::begin_publication(bus, job, seq, s, saved)).await {
                Ok(replacement) => {
                    resolved = replacement;
                    if let Some(result) = &resolved
                        && let Err(e) = store::write_builder_final(&dir, result, seq)
                    {
                        tracing::warn!("updating the saved result of {}: {e}", s.id);
                    }
                    sealed = true;
                }
                Err(e) if transient(&e) => {
                    tracing::warn!("checking the stop request of {}: {e}; retrying", s.id);
                    continue;
                }
                Err(e) => return Settlement::Lost(format!("checking stop request: {e}")),
            }
        }
        let s = resolved.as_ref().unwrap_or(s);
        if let Some(key) = admission.as_deref().filter(|_| !concluded) {
            let mut hub = crate::admit::BusHub {
                bus,
                show: |_| async {},
            };
            match crate::admit::conclude(&mut hub, key, s).await {
                Ok(()) => concluded = true,
                Err(e) if transient(&e) => {
                    tracing::warn!("recording the admission of {}: {e}; retrying", s.id)
                }
                Err(e) => {
                    tracing::warn!("recording the admission of {}: {e}; not retried", s.id);
                    concluded = true;
                }
            }
        }
        if !verdict_kept {
            match store::verdict_put_claimed(bus, job, s, None, seq).await {
                Ok(true) => verdict_kept = true,
                Ok(false) => {
                    tracing::info!("{}: a later gate build holds the verdict", s.id);
                    verdict_kept = true;
                }
                Err(e) if transient(&e) => {
                    tracing::warn!("writing the verdict of {}: {e}; retrying", s.id)
                }
                Err(e) => {
                    tracing::error!("writing the verdict of {}: {e}; not retried", s.id);
                    verdict_kept = true;
                }
            }
        }
        if !run_kept && verdict_kept {
            match store::run_put_claimed(bus, s, job, seq).await {
                Ok(true) => run_kept = true,
                Ok(false) => return Settlement::Ack,
                Err(e) if transient(&e) => tracing::warn!("writing run {}: {e}; retrying", s.id),
                // A refusal or a malformed value stays so: not retried.
                Err(e) => {
                    tracing::warn!("writing run {}: {e}", s.id);
                    return Settlement::Lost("run publication refused".into());
                }
            }
        }
        if run_kept && verdict_kept && concluded {
            // Keep the in-memory result through transport outages. A permanent
            // refusal applies only to its recipient; finish the other sends.
            let mut left = Vec::new();
            for seat in to {
                let sent = match crate::request::owns_delivery(bus, job, &lane.label, seq).await {
                    Ok(true) => {
                        store::publish_job_receipt(bus, &lane.inbox, seat, s, job, seq).await
                    }
                    Ok(false) => return Settlement::Ack,
                    Err(e) => Err(e),
                };
                match sent {
                    Ok(()) => {}
                    Err(e) if transient(&e) => {
                        tracing::warn!("sending the receipt of {} to {seat}: {e}; retrying", s.id);
                        left.push(seat);
                    }
                    Err(e) => {
                        tracing::warn!("sending the receipt of {} to {seat}: {e}", s.id);
                        refused.push(seat.as_str());
                    }
                }
            }
            if left.is_empty() {
                return if refused.is_empty() {
                    Settlement::Ack
                } else {
                    Settlement::Lost(format!("receipt for {} failed", refused.join(", ")))
                };
            }
            to = left;
        }
    }
}

/// The hub confirmed ACK or TERM. We had to release the run before sending
/// that signal, so exclude a new writer and leave a later delivery's marker
/// alone. Before claiming the job we can only retire an exact match. After
/// a claim, also handle failed writes and older builders' empty markers.
fn publication_ended(lane: &Lane, job: &BuildJob, seq: u64, claimed: bool) {
    let dir = lane.logs.join(&job.id);
    if !dir.is_dir() {
        return;
    }
    let Ok(Some(idle)) = lane.runs.try_idle(&job.id) else {
        return;
    };
    let marker = dir.join(PUBLISHING);
    match std::fs::read(&marker) {
        Ok(owner) if owner == seq.to_be_bytes() || (claimed && owner.is_empty()) => {}
        Err(e) if claimed && (e.kind() == std::io::ErrorKind::NotFound || marker.is_dir()) => {}
        _ => return,
    }
    if dir.join(store::SUMMARY_FILE).is_file() {
        let _ = std::fs::remove_file(marker);
    } else {
        // Rename needs no new inode on a full disk. If even the marker
        // failed, try to leave the same evidence once the hub has settled.
        let ended = dir.join(PUBLISHED);
        let marked = if marker.is_file() {
            std::fs::rename(marker, ended)
        } else {
            std::fs::write(ended, b"")
        };
        if let Err(e) = marked {
            tracing::warn!("marking the logs of {} for retention: {e}", job.id);
        }
    }
    drop(idle);
    prune_logs(&lane.logs, LOGS_KEPT);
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
    let host_id = hgl_ai_bridge::holder::host_id(&data_dir);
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
        if let Some(gib) = cfg.builder.step_memory_gib {
            #[cfg(target_os = "macos")]
            let profiles = require_seatbelt
                && cfg.builder.image_digest.is_none()
                && match crate::exec::launch::profiles::probe(cfg.egress.proxy_port.get()) {
                    Ok(()) => true,
                    Err(e) => {
                        tracing::warn!("serial build steps: cannot verify process isolation: {e}");
                        false
                    }
                };
            #[cfg(not(target_os = "macos"))]
            let profiles = false;
            let pool = driver::admission::Host::native(
                profiles,
                #[cfg(target_os = "macos")]
                crate::exec::record::Records::new(root.join("records")),
                gib,
                &cfg.builder,
                lane.runs.dir(),
                &lane.logs,
            )
            .map_err(|e| err(&e))?;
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
        let (every, deadline) = lease_refresh(Duration::from_millis(300), max_age);
        assert_eq!(every, Duration::from_millis(300));
        assert_eq!(deadline, Duration::from_secs(2));
        assert!(deadline < max_age);

        // A heartbeat slower than the lease allows is capped by it; the deadline is
        // still half the max age.
        let (every, deadline) = lease_refresh(Duration::from_secs(30), max_age);
        assert_eq!(every, max_age / 6);
        assert_eq!(deadline, max_age / 2);

        // A tiny max age keeps the refresh floor, and the deadline scales with it.
        let (every, deadline) =
            lease_refresh(Duration::from_millis(300), Duration::from_millis(60));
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
        let (every, deadline) = lease_refresh(Duration::from_millis(300), max_age);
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

    /// hgl-ai#1741: a landing's build starts before every build asked at Ready, whatever
    /// their order in the inbox; each kind keeps its own order.
    #[test]
    fn a_landings_build_starts_before_the_builds_asked_at_ready() {
        let held = [(3, true), (4, false), (5, true), (9, false)];
        assert_eq!(start_order(held.into_iter()), [4, 9, 3, 5]);
        assert_eq!(start_order([(1, true), (2, true)].into_iter()), [1, 2]);
        assert_eq!(start_order([(2, false), (1, false)].into_iter()), [2, 1]);
        assert!(start_order(std::iter::empty()).is_empty());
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
        Arc::get_mut(&mut pool).unwrap().profiles = true;
        lane.step_pool = Some(pool);
        assert!(lane.outgoing().is_none());
        assert!(lane.step_pause().unwrap().contains("outgoing PID"));
        drop(held);
        assert!(lane.step_pause().is_none());
        lane.step_pool
            .as_ref()
            .unwrap()
            .fence
            .set("census failed".into())
            .unwrap();
        assert_eq!(lane.step_pause().as_deref(), Some("census failed"));
    }

    #[test]
    fn read_only_sdk_serves_installed_tags_without_offering_provisioning() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("sdk");
        let deps = root.join("deps");
        let sdk = root.join("hgraph-sdk-1.2.3");
        crate::exec::local::tests::sdk_files(&sdk, &deps);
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
        fs::rename(sdk.join("lib"), sdk.join("removed")).unwrap();
        lane.probe.lock().unwrap().hgraph_sdks = lane.exec.hgraph_sdks();
        let missing_lib = lane.record();
        fs::rename(sdk.join("removed"), sdk.join("lib")).unwrap();
        fs::remove_file(sdk.join(".hgl-ai-complete")).unwrap();
        lane.probe.lock().unwrap().hgraph_sdks = lane.exec.hgraph_sdks();
        let damaged = lane.record();
        fs::set_permissions(&root, original).unwrap();
        assert_eq!(crate::request::serves(&installed, &keys), Some(true));
        assert_eq!(installed.hgraph_sdk_tags, Some(["1.2.3".into()].into()));
        assert!(installed.provisions.is_empty());
        assert_eq!(crate::request::serves(&missing_lib, &keys), Some(false));
        assert!(missing_lib.hgraph_sdk_tags.is_none());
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
