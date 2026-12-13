//! The hgl-ai bridge daemon (docs/protocol.md §2, §3, §5, §6; docs/design.md §4).
//!
//! Per served seat: hold the seat lock and the hub's seat lease, fetch the inbox, and per
//! note either create the task's tree and run one headless agent turn in it (`assign`,
//! `review`, and every other note), or remove the task's trees and send a cleanup receipt
//! (`landed`, `closed`). One turn runs per seat at a time, and one per task directory,
//! enforced by the directory's turn lock. Beside the seats: a heartbeat (`HGL_HOSTS`, and
//! the seat leases' refresh) and a daily report of stale trees and disk use.

mod activity;
mod assign_drops;
pub mod bus;
mod cleanup;
mod completion;
pub mod disk;
mod dispatch_hold;
mod ended;
pub mod failure;
pub mod holder;
#[cfg(all(test, feature = "integration-tests"))]
mod launch_tests;
pub mod lock;
pub mod note_send;
mod reload;
pub mod role_service;
mod screen_intake;
mod seat_usage;
mod service;
pub mod turn;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt;
use hgl_ai_bus::BusError;
use hgl_ai_config::{Binding, Config, SeatConfig};
use hgl_ai_proto::task_tree::Create;
use hgl_ai_proto::{Kind, Note, Runtime, Seat, SeatTurn, TaskKey, seat_lock_key};
use hgl_ai_seats as seats;
use role_service::RoleService;
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::Instant;

pub use bus::{BusApi, DeliveryApi, InboxApi, LeaseApi};
pub use disk::{DiskProbe, Statvfs};
pub use hgl_ai_cap::Method as CapMethod;
use seats::usage;
pub use seats::{adapter, proc};

use crate::assign_drops::AssignDrops;
use crate::cleanup::{Cleanup, DeregisterKey, DeregisterQueue};
use crate::ended::EndedTasks;
use crate::lock::FileLock;
use crate::proc::{Stop, TreeSlot};
use crate::reload::SeatControl;
use crate::turn::{Outcome, Target, TurnOut};
use crate::usage::UsageQueues;

#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error(transparent)]
    Bus(Box<hgl_ai_bus::BusError>),
    #[error(transparent)]
    Tree(Box<dyn std::error::Error + Send + Sync>),
    #[error(transparent)]
    Config(Box<hgl_ai_config::ConfigError>),
    #[error("{0}")]
    Invalid(String),
}

impl From<hgl_ai_bus::BusError> for BridgeError {
    fn from(error: hgl_ai_bus::BusError) -> Self {
        Self::Bus(Box::new(error))
    }
}

impl From<hgl_ai_config::ConfigError> for BridgeError {
    fn from(error: hgl_ai_config::ConfigError) -> Self {
        Self::Config(Box::new(error))
    }
}

pub type Result<T> = std::result::Result<T, BridgeError>;

/// How the bridge should handle work. A handover drains seats independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Serving,
    /// Stop taking notes for one seat and wait for its current turn.
    RetireSeat,
    Handover(Instant),
    Shutdown,
}

/// Timings and limits; [`Options::from_config`] gives the daemon's.
#[derive(Debug, Clone)]
pub struct Options {
    pub fetch_max: usize,
    pub fetch_wait: Duration,
    /// Delay of a nak after a run the bridge will not retry itself (a crash, a memory or
    /// time limit), and of the held deliveries returned on shutdown.
    pub nak_delay: Duration,
    /// The passing causes a failed run is retried for (hgl-ai#1023): nothing else is
    /// retried. An empty table fails a run at once with its `failed` event.
    pub retry: Vec<hgl_ai_config::RetryRule>,
    /// Most failed events one controller batch carries. The next batch takes the rest
    /// oldest first, so a spike is paged rather than dropped (hgl-ai#1023).
    pub controller_failed_max: usize,
    /// First retry of a tree that could not be prepared; it doubles, to 16 times this.
    pub prep_retry: Duration,
    /// Retry of a seat refused for quota with no binding left to move to.
    pub quota_retry: Duration,
    /// Retry of a note whose end the hub could not answer or record (`HGL_ENDED`).
    pub hub_retry: Duration,
    /// How often a held seat reads the dispatch hold again (hgl-ai#1154); also how stale
    /// a delivery's view of it may be.
    pub hold_poll: Duration,
    /// How long a seat stays on a fallback binding before it tries its primary again.
    pub failover_cooldown: Duration,
    /// Retry of a tree whose removal on `landed` or `closed` failed.
    pub cleanup_retry: Duration,
    /// Retry of a task whose turn lock another process holds.
    pub busy_retry: Duration,
    /// How long the first note of a review set waits for the set's other notes before its
    /// turn starts with those that came (hgl-ai#1769).
    pub set_gather: Duration,
    /// Also how often held `assign` notes are looked at again.
    pub in_progress_every: Duration,
    /// Also the refresh of the seat leases.
    pub heartbeat_every: Duration,
    pub report_every: Duration,
    /// How often a critical low-disk alert is repeated while it lasts (hgl-ai#538).
    pub disk_alert_every: Duration,
    /// Idle time between a runtime's collections.
    pub usage_every: Duration,
    /// Minimum wait after a runtime's collection before another can start.
    pub usage_min_every: Duration,
    pub usage_sources: hgl_ai_usage::Sources,
    /// Retry of a seat whose seat lock or lease another process holds.
    pub seat_retry: Duration,
    pub turn_timeout: Duration,
    /// When a still running turn publishes its `soft-limit` event; none publishes nothing.
    pub turn_soft_timeout: Option<Duration>,
    pub shutdown_grace: Duration,
    pub kill_grace: Duration,
    /// Longest line of agent output kept.
    pub max_line: usize,
    /// Turn logs kept per task directory.
    pub keep_logs: usize,
    /// Installed service jobs always apply their own role profile.
    pub require_seatbelt: bool,
    #[cfg(any(test, feature = "test-util"))]
    pub scripted_cli_root: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub bins: BTreeMap<Runtime, PathBuf>,
    /// How turns are capped; `None` detects it (`hgl_ai_cap::Method::detect`).
    pub cap_method: Option<CapMethod>,
}

impl Options {
    pub fn from_config(cfg: &Config) -> Self {
        Options {
            fetch_max: 8,
            fetch_wait: Duration::from_secs(30),
            nak_delay: Duration::from_secs(15),
            retry: cfg.bridge.retry.clone(),
            controller_failed_max: failure::CONTROLLER_BATCH_MAX,
            prep_retry: Duration::from_secs(60),
            quota_retry: Duration::from_secs(600),
            hub_retry: Duration::from_secs(15),
            hold_poll: Duration::from_secs(15),
            failover_cooldown: cfg.failover_cooldown(),
            cleanup_retry: Duration::from_secs(300),
            busy_retry: Duration::from_secs(30),
            set_gather: Duration::from_secs(90),
            in_progress_every: Duration::from_secs(60),
            heartbeat_every: Duration::from_secs(30),
            report_every: Duration::from_secs(86400),
            disk_alert_every: cfg.disk_alert_every(),
            usage_every: Duration::from_secs(15 * 60),
            usage_min_every: Duration::from_secs(60),
            usage_sources: usage::configured_sources(cfg),
            seat_retry: Duration::from_secs(30),
            turn_timeout: cfg.turn_timeout(),
            turn_soft_timeout: cfg.turn_soft_timeout(),
            shutdown_grace: Duration::from_secs(30),
            kill_grace: Duration::from_secs(10),
            max_line: 16 << 20,
            keep_logs: 10,
            require_seatbelt: false,
            #[cfg(any(test, feature = "test-util"))]
            scripted_cli_root: None,
            config_path: Config::default_path().ok(),
            bins: Runtime::ALL
                .iter()
                .map(|&r| (r, seats::runtime_program(r)))
                .collect(),
            cap_method: None,
        }
    }
}

/// `assign` gate state (ROLE-18, ROLE-19).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    Open,
    Drain,
    LowDisk,
}

pub struct Bridge<B: BusApi> {
    cfg: Config,
    bus: B,
    roles: Arc<dyn RoleService<B>>,
    disk: Arc<dyn DiskProbe>,
    opts: Options,
    gate: Mutex<Gate>,
    /// Seats this bridge serves now (it holds their seat lock and lease).
    served: Mutex<BTreeMap<Seat, Arc<SeatRt>>>,
    /// The seat leases held (PROTO-6), refreshed with the heartbeat.
    leases: tokio::sync::Mutex<BTreeMap<Seat, HeldLease<B::Lease>>>,
    /// This host's id in lease holder strings ([`holder`]).
    host_id: String,
    /// Distinguishes overlapping bridges of the same host in `HGL_HOSTS`.
    instance: String,
    /// Serialize heartbeat writes and preserve the start and kind of the current drain.
    heartbeat: tokio::sync::Mutex<Option<(String, bool)>>,
    power_lost: watch::Sender<bool>,
    power_awake: watch::Sender<bool>,
    /// How the seat leases are kept, from the hub's `max_age` ([`LeaseTiming`]).
    lease_timing: Mutex<LeaseTiming>,
    /// A lock per tree key ([`Bridge::registry_lock`]), held by the report from its check
    /// that a listed tree is still there through its write, and by a removal across its
    /// deregistering, so the report never registers a tree removed after its listing
    /// (hgl-ai#58).
    registry: Mutex<BTreeMap<String, Arc<service::RegistryEntry>>>,
    #[cfg(any(test, feature = "test-util"))]
    registry_notify: watch::Sender<u64>,
    #[cfg(any(test, feature = "test-util"))]
    cleanup_retried: watch::Sender<u64>,
    #[cfg(any(test, feature = "test-util"))]
    cleanup_due_delay: watch::Sender<Option<Duration>>,
    #[cfg(any(test, feature = "test-util"))]
    deferred_retried: watch::Sender<u64>,
    /// Write the host record now: a seat's turn started or ended.
    beat_now: Arc<tokio::sync::Notify>,
}

/// The seat leases' refresh, from `HGL_LOCKS`' `max_age` (PROTO-6): written every `every`
/// (the heartbeat, or a sixth of `max_age` when that is shorter), each attempt bounded by
/// `every`. A lease not refreshed for `deadline` (half of `max_age`) stops its seat, so the
/// seat has stopped before the lease can expire and another host take it.
#[derive(Debug, Clone, Copy)]
pub struct LeaseTiming {
    pub every: Duration,
    pub deadline: Duration,
}

impl LeaseTiming {
    fn of(max_age: Duration, heartbeat: Duration) -> LeaseTiming {
        LeaseTiming {
            every: heartbeat.min(max_age / 6).max(Duration::from_millis(50)),
            deadline: max_age / 2,
        }
    }
}

/// Turns started by this process, for [`Bridge::next_turn_id`]: counted per process, not
/// per bridge, so two bridges of one process (tests) never share an id and reap each other.
static TURNS: AtomicU64 = AtomicU64::new(0);

struct HeldLease<L> {
    lease: L,
    seat: Arc<SeatRt>,
    /// The last write of the lease that the hub confirmed.
    ok_at: Instant,
}

/// One seat at run time: its configuration and current binding.
pub struct SeatRt {
    cfg: SeatConfig,
    usage: Arc<UsageQueues>,
    /// 0 is the primary binding, `i` is `fallback[i - 1]` (PROTO-17).
    binding: Mutex<usize>,
    exhausted_told: AtomicBool,
    busy_told: Mutex<HashSet<Target>>,
    /// Targets whose failed preparation the controller was told of (once until it works).
    prep_told: Mutex<HashSet<Target>>,
    /// Targets whose stale tree the controller was told of with a `blocked` note, apart
    /// from `prep_told` so a transient failure just before does not suppress it.
    blocked_told: Mutex<HashSet<Target>>,
    /// Raised when a refresh finds the seat lease no longer ours, or could not refresh it
    /// within the deadline; why, in `lost_why`.
    lost: watch::Sender<bool>,
    lost_why: Mutex<String>,
    ended: Mutex<EndedTasks>,
    assign_drops: Mutex<AssignDrops>,
    /// Tree removals that failed, tried again until they work.
    cleanup: Mutex<Cleanup>,
    /// Post-removal registry deregistrations owed per generation.
    deregister: Mutex<DeregisterQueue>,
    /// No turn starts before this: a quota refusal with no binding left (PROTO-17).
    quota_until: Mutex<Option<Instant>>,
    /// When the seat last moved to a fallback binding; it returns to the primary after the
    /// cool-down.
    failed_over_at: Mutex<Option<Instant>>,
    /// The turn running now, for the heartbeat, with the id of its [`TurnMark`].
    turn: Mutex<Option<(u64, SeatTurn)>>,
    /// The dispatch hold on the seat as the seat loop last saw it, for the heartbeat.
    held: Mutex<Option<hgl_ai_proto::SeatHeld>>,
    /// The seat's turn activity, for the heartbeat (hgl-ai#1467).
    activity: Mutex<activity::Activity>,
}

/// Marks of turns started, for [`TurnMark`].
static MARKS: AtomicU64 = AtomicU64::new(0);

/// A seat's running turn as the heartbeat shows it: made by the turn itself once its task
/// is validated, its tree prepared and its turn lock held, right before the runtime starts
/// (so a note the tree rejects, or a turn lock held elsewhere, never shows as running);
/// cleared when the turn drops it, unless a later turn has replaced it. Either way the host
/// record is written again at once.
pub struct TurnMark {
    seat: Arc<SeatRt>,
    id: u64,
    beat: Arc<tokio::sync::Notify>,
}

impl TurnMark {
    pub(crate) fn new(
        seat: &Arc<SeatRt>,
        target: &Target,
        through: Option<u64>,
        runbook: Option<hgl_ai_proto::turns::TurnRunbook>,
        beat: &Arc<tokio::sync::Notify>,
    ) -> TurnMark {
        let id = MARKS.fetch_add(1, Ordering::Relaxed);
        let (task, review) = match target {
            Target::Inbox => (None, false),
            Target::Tree { task, review } => (Some(task.clone()), *review),
        };
        let turn = SeatTurn {
            through,
            task,
            review,
            started_at: hgl_ai_proto::utc_now_stamp(),
            runbook,
        };
        *lock(&seat.turn) = Some((id, turn));
        beat.notify_one();
        TurnMark {
            seat: seat.clone(),
            id,
            beat: beat.clone(),
        }
    }
}

impl Drop for TurnMark {
    fn drop(&mut self) {
        // Every turn that started ends here, whichever way it ended; recorded before the
        // heartbeat can show the seat without its turn.
        lock(&self.seat.activity).turn_ended(chrono::Utc::now());
        let mut t = lock(&self.seat.turn);
        if t.as_ref().is_some_and(|(id, _)| *id == self.id) {
            *t = None;
            self.beat.notify_one();
        }
    }
}

impl SeatRt {
    fn new(cfg: SeatConfig, usage: Arc<UsageQueues>) -> Self {
        SeatRt {
            lost_why: Mutex::default(),
            cleanup: Mutex::default(),
            deregister: Mutex::default(),
            cfg,
            usage,
            binding: Mutex::new(0),
            exhausted_told: AtomicBool::new(false),
            busy_told: Mutex::default(),
            prep_told: Mutex::default(),
            blocked_told: Mutex::default(),
            lost: watch::Sender::new(false),
            ended: Mutex::default(),
            assign_drops: Mutex::default(),
            quota_until: Mutex::new(None),
            failed_over_at: Mutex::new(None),
            turn: Mutex::new(None),
            held: Mutex::new(None),
            activity: Mutex::default(),
        }
    }
    /// The predecessor may still be writing these when its successor starts.
    fn load_state(&self, data: &std::path::Path) {
        let bridge = data.join("bridge");
        let file = format!("{}.json", self.name());
        *lock(&self.ended) = EndedTasks::load(bridge.join("ended").join(&file));
        *lock(&self.assign_drops) = AssignDrops::load(bridge.join("assign-drops").join(&file));
        *lock(&self.cleanup) = Cleanup::load(bridge.join("cleanup").join(&file));
        *lock(&self.deregister) = DeregisterQueue::load(
            bridge
                .join("cleanup")
                .join(format!("{}.deregister.json", self.name())),
        );
        *lock(&self.activity) =
            activity::Activity::load(bridge.join("activity").join(&file), chrono::Utc::now());
    }
    pub fn name(&self) -> &Seat {
        &self.cfg.name
    }
    pub fn binding_at(&self, i: usize) -> Binding {
        if i == 0 {
            self.cfg.binding.clone()
        } else {
            self.cfg.fallback[i - 1].clone()
        }
    }
    pub fn config(&self) -> &SeatConfig {
        &self.cfg
    }

    pub fn usage(&self) -> &UsageQueues {
        &self.usage
    }

    fn current(&self) -> (usize, Binding) {
        let i = *lock(&self.binding);
        (i, self.binding_at(i))
    }
}

/// How a seat loop ended.
struct LoopEnd {
    /// The seat lease was lost; whether a turn was running then.
    lost: Option<bool>,
    timed_out: bool,
}

/// What a seat loop holds between deliveries.
struct SeatState<D> {
    /// Notes waiting for a turn: queued behind another target, held by a gate, a quota
    /// refusal or a failed preparation (kept alive with `in_progress`, PROTO-8).
    pending: Vec<Arc<D>>,
    /// Originals retained on the durable consumer until their tick turn succeeds.
    tick_batch: std::collections::BTreeMap<u64, Arc<D>>,
    /// The inbox watchdog's record beside `tick_batch` (hgl-ai#731).
    watch: inbox_record::WatchRecord,
    /// Durable, authenticated release decisions and pending notices (hgl-ai#764).
    release: inbox_record::ReleaseRecord,
    /// Deliveries done with, waiting for their release decision and watchdog record update.
    releasing: Vec<inbox_record::PendingRelease<D>>,
    /// Failed runs whose `failed` event the hub has not confirmed yet: their notes are
    /// held, not settled, until the event is published (hgl-ai#1023, r14 P1).
    failed_reports: Vec<FailedReport<D>>,
    /// Published terminal failures whose ordinary-seat ACK did not confirm.
    failed_acks: HashMap<u64, Instant>,
    running: Option<Running<D>>,
    /// Targets not started before the time: a turn lock held elsewhere, a tree that could
    /// not be prepared.
    busy: HashMap<Target, Instant>,
    /// When each review set still missing notes starts anyway, by repository and set id.
    set_gather: HashMap<(String, u64), Instant>,
    /// Notes whose end the hub could not answer or record, looked at again then.
    deferred: Vec<(Arc<D>, Instant)>,
    /// Clean assignments in `deferred` retry only their completion writes.
    finishing_assigns: HashMap<TaskKey, u64>,
    /// Failed preparations in a row, per target: the retry backs off.
    prep_failures: HashMap<Target, u32>,
    /// The dispatch hold as last read (hgl-ai#1154).
    hold: dispatch_hold::HoldView,
    /// Deliveries in `deferred` for the hold, not yet looked at: later ones queue behind.
    hold_deferred: std::collections::BTreeSet<u64>,
    /// Validated protected build receipts and coordinator recovery notices, keyed by seq.
    resolved_receipts: HashMap<u64, hgl_ai_proto::build::ResolvedReceipt>,
    /// Recently completed build completion identities handled cleanly by this seat (bounded).
    completed_completions: std::collections::VecDeque<hgl_ai_proto::build::CompletionDedupKey>,
    /// Contended registry mutex release watchers, keyed by tree registry key.
    deregister_wait: HashMap<String, watch::Receiver<u64>>,
    /// Per-generation retry deadlines for deferred deregistrations.
    deregister_due: HashMap<DeregisterKey, Instant>,
    /// Generations currently waiting on release of their tree key's registry lock.
    deregister_contended: HashSet<DeregisterKey>,
    /// Next retry deadline for local cleanup removals (`seat.cleanup`).
    cleanup_due: Option<Instant>,
    /// Deferred end deliveries (by note sequence) whose initial journal-outage failure receipt
    /// was already reported.
    cleanup_failure_told: HashSet<u64>,
}

const MAX_COMPLETED_COMPLETIONS: usize = 1024;

impl<D> SeatState<D> {
    fn new() -> Self {
        SeatState {
            pending: Vec::new(),
            tick_batch: Default::default(),
            watch: Default::default(),
            release: Default::default(),
            releasing: Vec::new(),
            failed_reports: Vec::new(),
            failed_acks: HashMap::new(),
            running: None,
            busy: HashMap::new(),
            set_gather: HashMap::new(),
            deferred: Vec::new(),
            finishing_assigns: HashMap::new(),
            prep_failures: HashMap::new(),
            hold: Default::default(),
            hold_deferred: Default::default(),
            resolved_receipts: HashMap::new(),
            completed_completions: std::collections::VecDeque::new(),
            deregister_wait: HashMap::new(),
            deregister_due: HashMap::new(),
            deregister_contended: HashSet::new(),
            cleanup_due: None,
            cleanup_failure_told: HashSet::new(),
        }
    }

    fn next_cleanup_due(&self) -> Option<Instant> {
        self.cleanup_due
            .into_iter()
            .chain(self.deregister_due.values().copied())
            .min()
    }

    pub(crate) fn clear_deregister(&mut self, id: &DeregisterKey) {
        self.deregister_contended.remove(id);
        self.deregister_due.remove(id);
        if !self.deregister_contended.iter().any(|k| k.key == id.key) {
            self.deregister_wait.remove(&id.key);
        }
    }

    fn record_completed_completion(&mut self, key: hgl_ai_proto::build::CompletionDedupKey) {
        if self.completed_completions.contains(&key) {
            return;
        }
        if self.completed_completions.len() >= MAX_COMPLETED_COMPLETIONS {
            self.completed_completions.pop_front();
        }
        self.completed_completions.push_back(key);
    }
}

/// A failed run's event and the notes it will settle. The notes stay unacknowledged
/// until the hub confirms the publish, so a transient hub error cannot lose the
/// controller's notification (hgl-ai#1023, r14 P1). Across a restart the notes redeliver
/// and the run republishes the same final event id, which the hub deduplicates.
struct FailedReport<D> {
    event: hgl_ai_proto::Event,
    deliveries: Vec<Arc<D>>,
    /// When to try the publish again.
    retry_at: Instant,
}

/// A turn in flight in a seat loop.
struct Running<D> {
    tick_seqs: Vec<u64>,
    turn_id: String,
    target: Target,
    /// The stream sequence of the note that made the tree the turn runs in (`task.json`
    /// `seq`, or this turn's creating note); `None` when unknown.
    start: Option<u64>,
    deliveries: Arc<Mutex<Vec<Arc<D>>>>,
    stop: watch::Sender<Stop>,
    soft_limit_replies: mpsc::UnboundedSender<hgl_ai_proto::SoftLimitAnswer>,
    handle: JoinHandle<TurnOut>,
    slot: TreeSlot,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

mod dispatch;
mod inbox_record;
mod seat_lease;

impl<B: BusApi> Bridge<B> {
    pub fn new(
        cfg: Config,
        bus: B,
        roles: Arc<dyn RoleService<B>>,
        disk: Arc<dyn DiskProbe>,
        opts: Options,
    ) -> Arc<Self> {
        let host_id = match cfg.data_dir() {
            Ok(d) => holder::host_id(&d),
            Err(e) => {
                tracing::warn!("no data directory for the host id: {e}");
                format!("{:016x}", std::process::id())
            }
        };
        let lease_timing = Mutex::new(LeaseTiming::of(
            hgl_ai_bus::LOCKS_MAX_AGE,
            opts.heartbeat_every,
        ));
        let instance = format!("{host_id}.{}", holder::random_id());
        Arc::new(Bridge {
            host_id,
            instance,
            heartbeat: tokio::sync::Mutex::default(),
            power_lost: watch::channel(false).0,
            power_awake: watch::channel(!cfg.power.can_sleep).0,
            lease_timing,
            cfg,
            bus,
            roles,
            disk,
            opts,
            gate: Mutex::new(Gate::Open),
            served: Mutex::default(),
            leases: tokio::sync::Mutex::default(),
            registry: Mutex::default(),
            #[cfg(any(test, feature = "test-util"))]
            registry_notify: watch::channel(0).0,
            #[cfg(any(test, feature = "test-util"))]
            cleanup_retried: watch::channel(0).0,
            #[cfg(any(test, feature = "test-util"))]
            cleanup_due_delay: watch::channel(None).0,
            #[cfg(any(test, feature = "test-util"))]
            deferred_retried: watch::channel(0).0,
            beat_now: Arc::default(),
        })
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn options(&self) -> &Options {
        &self.opts
    }

    pub fn served_seats(&self) -> Vec<Seat> {
        lock(&self.served).keys().cloned().collect()
    }

    pub fn mark_turn(
        &self,
        seat: &Arc<SeatRt>,
        target: &Target,
        through: Option<u64>,
        runbook: Option<hgl_ai_proto::turns::TurnRunbook>,
    ) -> TurnMark {
        TurnMark::new(seat, target, through, runbook, &self.beat_now)
    }

    fn plan(&self, seat: &SeatRt, note: &Note) -> turn::Plan {
        self.roles.plan(seat.config(), note)
    }

    pub fn bus(&self) -> &B {
        &self.bus
    }

    /// A turn id no other turn of any bridge has: the UTC instant, the configured host
    /// label, the seat, this process and a counter. It is also the `HGL_AI_TURN` marker of
    /// the turn's processes and the id of its published record.
    pub fn next_turn_id(&self, seat: &Seat) -> String {
        let n = TURNS.fetch_add(1, Ordering::Relaxed);
        format!(
            "{}-{}-{seat}-{}-{n}",
            hgl_ai_proto::utc_now_stamp(),
            self.cfg.host,
            std::process::id()
        )
    }

    /// The seats to serve: the named ones, or every configured seat but interactive
    /// controllers (PROTO-6); a controller with `headless = true` is served (OWN-7).
    pub fn select(&self, only: &[Seat]) -> Result<Vec<SeatConfig>> {
        let seats: Vec<_> = if only.is_empty() {
            self.cfg.default_bridge_seats().cloned().collect()
        } else {
            only.iter()
                .map(|n| {
                    self.cfg.seat(n.as_str()).cloned().ok_or_else(|| {
                        BridgeError::Invalid(format!("no seat {n} in the configuration"))
                    })
                })
                .collect::<Result<_>>()?
        };
        self.check_seat_usage(&seats)?;
        Ok(seats)
    }

    fn check_seat_usage(&self, seats: &[SeatConfig]) -> Result<()> {
        // hgl-ai#942: without [usage.kimi] the bridge reports a Kimi seat not
        // signed in and every one of its turns fails. Refuse to start
        // so the missing deployment value is fixed, not discovered by turns.
        let kimi_seats: Vec<String> = seats
            .iter()
            .filter(|s| s.runtimes().any(|rt| rt == Runtime::Kimi))
            .map(|s| s.name.to_string())
            .collect();
        if !kimi_seats.is_empty() && self.cfg.usage.kimi.is_none() {
            return Err(BridgeError::Invalid(format!(
                "seat {} uses Kimi but the configuration has no [usage.kimi]; \
                 without it the bridge reports the seat not signed in and its \
                 turns fail; add [usage.kimi] (managed, default_region \
                 and regions) from examples/hgl-host.toml",
                kimi_seats.join(", ")
            )));
        }
        Ok(())
    }

    /// Serve `only` (or the default seats) until shutdown or handover.
    pub async fn run(
        self: Arc<Self>,
        only: &[Seat],
        control: watch::Receiver<RunState>,
    ) -> Result<()> {
        self.run_reloading(only, control, None, None).await
    }

    /// Serve seats and publish accepted seat edits to the optional observer.
    pub async fn run_reloading(
        self: Arc<Self>,
        only: &[Seat],
        control: watch::Receiver<RunState>,
        config_id: Option<hgl_ai_bus::upgrade::BinaryId>,
        seat_updates: Option<watch::Sender<Vec<SeatConfig>>>,
    ) -> Result<()> {
        let seats = self.select(only)?;
        if seats.is_empty() && !self.cfg.node_policy().main_node {
            return Err(BridgeError::Invalid(
                "no seats to serve; add one with `hgl-ai seat add`".into(),
            ));
        }
        tracing::info!(host = %self.cfg.host, seats = ?seats.iter().map(|s| s.name.to_string()).collect::<Vec<_>>(), "bridge starting");
        // Before any seat takes a note: a turn that cannot start drops its notes.
        self.check_runtimes(&seats).await;
        if self.opts.cap_method.unwrap_or_else(CapMethod::detect) == CapMethod::Scope {
            // Turn slices a bridge of this host left when it died.
            let gone = tokio::task::spawn_blocking(hgl_ai_cap::remove_stale_turn_slices)
                .await
                .unwrap_or_default();
            if !gone.is_empty() {
                tracing::warn!(slices = ?gone, "removed turn slices of bridges that are gone");
            }
        }
        let data = self.cfg.data_dir()?;
        self.retire_dead_heartbeats().await;
        match self.bus.lease_max_age().await {
            Ok(max_age) => {
                let t = LeaseTiming::of(max_age, self.opts.heartbeat_every);
                tracing::info!(?max_age, refresh = ?t.every, deadline = ?t.deadline, "seat leases");
                *lock(&self.lease_timing) = t;
            }
            Err(e) => tracing::warn!(
                "reading the leases' max_age: {e}; assuming {:?}",
                hgl_ai_bus::LOCKS_MAX_AGE
            ),
        }
        let (stop, stopped) = watch::channel(false);
        let mut services = tokio::task::JoinSet::new();
        let (probes_stop, probes_stopped) = watch::channel(false);
        let mut probes_control = control.clone();
        let mut probes_lost = self.power_lost.subscribe();
        services.spawn(async move {
            tokio::select! {
                _ = probes_control.wait_for(|state| *state != RunState::Serving) => {},
                _ = probes_lost.wait_for(|v| *v) => {},
            }
            probes_stop.send_replace(true);
        });
        services.spawn(
            self.clone()
                .heartbeat_loop(stopped.clone(), control.clone()),
        );
        services.spawn(self.clone().lease_loop(stopped.clone()));
        services.spawn(self.clone().report_loop(probes_stopped.clone()));
        let reload = self.opts.config_path.clone().zip(config_id);
        let mut workers = reload::SeatWorkers::new(&self, data, control, seats);
        workers
            .run(only, reload, &mut services, probes_stopped, seat_updates)
            .await;
        stop.send_replace(true);
        while let Some(r) = services.join_next().await {
            if let Err(e) = r {
                tracing::error!("bridge service task failed: {e}");
            }
        }
        self.retire_presence().await;
        workers.drain_usage().await;
        self.check_power_lost()?;
        tracing::info!("bridge stopped");
        Ok(())
    }

    /// Keep advertising a managed bridge while it waits for its first seat.
    pub async fn idle_until<T>(
        self: &Arc<Self>,
        until: impl std::future::Future<Output = T>,
    ) -> Result<T> {
        self.retire_dead_heartbeats().await;
        let (_control, serving) = watch::channel(RunState::Serving);
        let (stop, stopped) = watch::channel(false);
        let mut lost = self.power_lost.subscribe();
        let heartbeat = tokio::spawn(self.clone().heartbeat_loop(stopped, serving));
        let outcome = tokio::select! {
            outcome = until => Some(outcome),
            _ = down(&mut lost) => None,
        };
        stop.send_replace(true);
        if let Err(e) = heartbeat.await {
            tracing::error!("idle bridge heartbeat failed: {e}");
        }
        self.retire_presence().await;
        self.check_power_lost()?;
        Ok(outcome.expect("idle wait completed without losing its power claim"))
    }

    async fn retire_presence(&self) {
        // Only remove this process's heartbeat. A successor may already serve every seat.
        if self.cfg.node_policy().main_node
            && let Err(e) = self.bus.main_exit(&self.cfg.host, &self.instance).await
        {
            tracing::warn!("retiring main node heartbeat: {e}");
        }
        let retired = if self.cfg.power.can_sleep {
            self.bus.power_exit(self.power_id()).await
        } else {
            self.bus
                .host_del(&hgl_ai_proto::bridge_key(&self.cfg.host, &self.instance))
                .await
        };
        if let Err(e) = retired {
            tracing::warn!("removing the host record: {e}");
        }
    }

    fn check_power_lost(&self) -> Result<()> {
        if *self.power_lost.borrow() {
            return Err(BridgeError::Invalid(
                "sleep grace or a reserved claim expired; restart required".into(),
            ));
        }
        Ok(())
    }

    /// Tell the controller, once per seat at startup, which of its runtimes cannot start
    /// here: their turns would drop notes (hgl-ai#713, a handover onto a unit whose `PATH`
    /// lacks the CLI).
    async fn check_runtimes(&self, seats: &[SeatConfig]) {
        for s in seats {
            let mut seen = std::collections::BTreeSet::new();
            let missing: Vec<String> = s
                .runtimes()
                .filter(|rt| seen.insert(*rt))
                .filter_map(|rt| {
                    let program = self
                        .opts
                        .bins
                        .get(&rt)
                        .cloned()
                        .unwrap_or_else(|| PathBuf::from(rt.as_str()));
                    proc::missing_runtime(&program).map(|why| format!("{rt} ({why})"))
                })
                .collect();
            if missing.is_empty() {
                continue;
            }
            tracing::warn!(seat = %s.name, ?missing, "seat runtimes cannot start");
            let body = format!(
                "[bridge] {}/{}: at startup, cannot start {}. Turns on {} drop their notes. Put the CLI on the bridge service's PATH (`hgl-ai doctor` checks it) and restart the bridge.",
                self.cfg.host,
                s.name,
                missing.join(", "),
                if missing.len() == seen.len() {
                    "every runtime of this seat"
                } else {
                    "these runtimes"
                },
            );
            self.tell(&s.name, Kind::Note, None, body).await;
        }
    }

    /// Serve the seat while this bridge holds it (its seat lock and lease, [`Self::take_seat`]);
    /// after a lost lease, wait to take it again.
    async fn seat_main(
        self: Arc<Self>,
        seat: Arc<SeatRt>,
        data: PathBuf,
        mut control: SeatControl,
    ) {
        let path = match self.cfg.seat_lock_path(seat.name()) {
            Ok(p) => p,
            Err(e) => return tracing::error!(seat = %seat.name(), "seat lock path: {e}"),
        };
        loop {
            let Some(held) = self.take_seat(&seat, &path, &mut control).await else {
                return;
            };
            // Advertise the seat before taking notes, so `note wait` refuses it (PROTO-6).
            let mut ended = LoopEnd {
                lost: None,
                timed_out: false,
            };
            if *control.borrow() == RunState::Serving {
                seat.load_state(&data);
                lock(&self.served).insert(seat.name().clone(), seat.clone());
                self.beat(&control.bridge).await;
                ended = self.clone().seat_loop(&seat, control.clone()).await;
            }
            lock(&self.served).remove(seat.name());
            self.beat(&control.bridge).await;
            // Released once the host record no longer lists the seat.
            let lease = self.leases.lock().await.remove(seat.name());
            if let Some(l) = lease {
                match l.lease.release().await {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(seat = %seat.name(), "the seat lease was no longer ours at release")
                    }
                    Err(e) => {
                        tracing::warn!(seat = %seat.name(), "releasing the seat lease: {e}; it expires on its own")
                    }
                }
            }
            if *self.power_lost.borrow()
                && let Err(e) = self.salvage_power(seat.name()).await
            {
                tracing::warn!(seat = %seat.name(), "sleep salvage: {e}");
            }
            drop(held);
            if ended.timed_out {
                let body = format!(
                    "[bridge] {}/{}: handover timed out with a turn still running. The seat was stopped and unacknowledged notes will be redelivered.",
                    self.cfg.host,
                    seat.name()
                );
                if tokio::time::timeout(
                    FETCH_STOP_TIMEOUT,
                    self.tell(seat.name(), Kind::Note, None, body),
                )
                .await
                .is_err()
                {
                    tracing::warn!(seat = %seat.name(), "reporting the handover timeout did not complete");
                }
            }
            if *self.power_lost.borrow() {
                return;
            }
            let Some(stopped) = ended.lost else { return };
            let why = lock(&seat.lost_why).clone();
            let body = format!(
                "[bridge] {}/{}: the seat lease {} {why}; stopped serving the seat{}, naked its notes, and wait to take it again.",
                self.cfg.host,
                seat.name(),
                seat_lock_key(seat.name()),
                if stopped {
                    ", stopped its running turn"
                } else {
                    ""
                }
            );
            self.tell(seat.name(), Kind::Note, None, body).await;
        }
    }

    /// Stop fetching and dispatching on handover, but keep the running turn and its lease.
    /// The fetcher hands back its in-flight deliveries before the seat is released.
    async fn seat_loop(self: Arc<Self>, seat: &Arc<SeatRt>, control: SeatControl) -> LoopEnd {
        let (tx, rx) = mpsc::channel(INBOX_CHANNEL);
        let (sync_tx, sync_rx) = mpsc::unbounded_channel();
        let (fetch_stop, fetch_stop_rx) = watch::channel(false);
        let fetcher =
            tokio::spawn(
                self.clone()
                    .fetch_loop(seat.clone(), tx, sync_rx, fetch_stop_rx),
            );
        self.serve_inbox(seat, control, rx, sync_tx, fetch_stop, fetcher)
            .await
    }

    async fn serve_inbox(
        self: Arc<Self>,
        seat: &Arc<SeatRt>,
        mut control: SeatControl,
        mut rx: mpsc::Receiver<Option<B::Delivery>>,
        sync_tx: mpsc::UnboundedSender<()>,
        fetch_stop: watch::Sender<bool>,
        fetcher: JoinHandle<()>,
    ) -> LoopEnd {
        let mut lost = seat.lost.subscribe();
        let mut end = LoopEnd {
            lost: None,
            timed_out: false,
        };
        let mut fetch_done = false;
        let mut fetch_deadline = None;
        let mut st: SeatState<B::Delivery> = SeatState::new();
        if seat.cfg.headless {
            // Adopt the previous bridge's watchdog and durable release records before
            // taking any delivery, and flush any notices already ready to send.
            let _ = self.sync_watch_record(seat.name(), &mut st).await;
            self.recover_release_state(seat, &mut st).await;
        }
        let mut stopping = false;
        let mut forced = false;
        let mut caught_up = false;
        let mut sync_pending = false;
        // Removals and deregistrations owed from before (a restart) are tried at once, after the
        // inbox has handed over its notes (hgl-ai#872): a reassignment still in the stream proves
        // the tree is the task's again, and it must not be removed first. While local removal
        // still owns a matching generation on disk, suspend that entry's deregistration deadline
        // so a failing removal retry never leaves an expired startup deregistration spinning; keep
        // older generations scheduled.
        let owed_removals = lock(&seat.cleanup).list();
        if !owed_removals.is_empty() {
            st.cleanup_due = Some(Instant::now());
        }
        for d in lock(&seat.deregister).list() {
            let task = d.task();
            let removal_owed = owed_removals
                .iter()
                .any(|o| o.task() == task && o.review == d.review);
            if !(removal_owed && self.deregister_dir_matches(seat.name(), &d)) {
                st.deregister_due.insert(d.generation_key(), Instant::now());
            }
        }
        let mut cleanup_wait_drain: Option<Instant> = None;
        let every = self.opts.in_progress_every;
        let mut tick = tokio::time::interval_at(Instant::now() + every, every);
        loop {
            let state = control.state_and_update();
            let control_open = control.is_open();
            let handover = match state {
                RunState::Handover(deadline) => Some(deadline),
                _ => None,
            };
            let expired = handover.is_some_and(|at| Instant::now() >= at);
            if !stopping && (state != RunState::Serving || *lost.borrow()) {
                stopping = true;
                fetch_stop.send_replace(true);
                fetch_deadline = Some(Instant::now() + FETCH_STOP_TIMEOUT);
            }
            if !forced && (state == RunState::Shutdown || expired || *lost.borrow()) {
                forced = true;
                let grace = if *lost.borrow() {
                    #[cfg(feature = "test-util")]
                    self.bus.seat_lease_stop(seat.name(), false);
                    end.lost = Some(st.running.is_some());
                    Duration::ZERO
                } else if expired {
                    end.timed_out = st.running.is_some();
                    tracing::warn!(seat = %seat.name(), "handover timed out; stopping the seat");
                    Duration::ZERO
                } else {
                    self.opts.shutdown_grace
                };
                stop_turn(&st.running, Stop::Graceful(grace));
            }
            // Service a due extension even when the inbox is always ready.
            if !forced && tick.tick().now_or_never().is_some() {
                self.keep_alive(&st).await;
            }
            if !stopping && st.running.is_none() {
                // Leave room for one receive in select! before checking control again.
                for _ in 1..DELIVERY_BATCH {
                    if *control.borrow() != RunState::Serving || *lost.borrow() {
                        break;
                    }
                    let Ok(event) = rx.try_recv() else { break };
                    match event {
                        Some(d) => {
                            caught_up = false;
                            self.on_delivery(seat, Arc::new(d), &mut st, &control).await;
                        }
                        None => {
                            caught_up = true;
                            sync_pending = false;
                        }
                    }
                }
                if !st.pending.is_empty() && !caught_up && !sync_pending && sync_tx.send(()).is_ok()
                {
                    sync_pending = true;
                }
                // A marker follows a nonblocking drain of JetStream. Later events
                // already buffered must also be considered before choosing a turn.
                if caught_up
                    && rx.is_empty()
                    && *control.borrow() == RunState::Serving
                    && control.is_open()
                    && !*lost.borrow()
                {
                    st.running = self.start_next(seat, &mut st, &control).await;
                    if st.running.is_some() {
                        caught_up = false;
                    }
                }
            }
            if stopping && st.running.is_none() && fetch_done {
                break;
            }
            // When an idle seat may start something it holds: a target no longer busy, the
            // end of a quota hold.
            if seat.cfg.headless && !forced && !*lost.borrow() {
                self.refresh_watch_record(seat.name(), &mut st).await;
                self.flush_releasing(seat, &mut st, 1).await;
            }
            let wake = if !stopping && st.running.is_none() && !st.pending.is_empty() {
                let quota = *lock(&seat.quota_until);
                // A past one is read again by start_next, once caught up.
                let hold = st.hold.recheck_at().filter(|at| *at > Instant::now());
                st.busy.values().copied().chain(quota).chain(hold).min()
            } else {
                None
            };
            let due = st.deferred.iter().map(|(_, t)| *t).min();
            let report_due = st.failed_reports.iter().map(|r| r.retry_at).min();
            let release_due = if seat.cfg.headless && !forced && !stopping {
                st.release.retry_at
            } else {
                None
            };
            let owed_due = st.next_cleanup_due().map(|at| {
                if let Some(drain_at) = cleanup_wait_drain {
                    at.max(drain_at)
                } else {
                    at
                }
            });
            let has_contended = !st.deregister_wait.is_empty();
            #[cfg(any(test, feature = "test-util"))]
            {
                let delay = owed_due.map(|at| at.saturating_duration_since(Instant::now()));
                self.cleanup_due_delay.send_if_modified(|cur| {
                    if *cur == delay {
                        false
                    } else {
                        *cur = delay;
                        true
                    }
                });
            }
            tokio::select! {
                _ = control.changed(), if control_open => {}
                _ = down(&mut lost), if !forced => {}
                _ = tokio::time::sleep_until(handover.unwrap_or_else(Instant::now)), if handover.is_some() && !forced => {}
                d = rx.recv(), if !fetch_done => match d {
                    Some(Some(d)) if stopping => st.pending.push(Arc::new(d)),
                    Some(Some(d)) => {
                        caught_up = false;
                        // A handle fetched before an ack arrives within the channel and
                        // one fetch of it.
                        st.watch.received((INBOX_CHANNEL + self.opts.fetch_max + 1) as u64);
                        self.on_delivery(seat, Arc::new(d), &mut st, &control).await;
                    }
                    Some(None) if !stopping => { caught_up = true; sync_pending = false; },
                    Some(None) => {},
                    None => {
                        fetch_done = true;
                        if !stopping {
                            tracing::error!(seat = %seat.name(), "the inbox fetcher ended; stopping the seat");
                            stopping = true;
                            stop_turn(&st.running, Stop::Graceful(self.opts.shutdown_grace));
                        }
                    }
                },
                _ = tokio::time::sleep_until(fetch_deadline.unwrap_or_else(Instant::now)), if !fetch_done && fetch_deadline.is_some() => {
                    tracing::warn!(seat = %seat.name(), "inbox fetcher did not stop in time");
                    fetcher.abort();
                    rx.close();
                    fetch_done = true;
                }
                out = join(&mut st.running) => {
                    let r = st.running.take().expect("a running turn");
                    self.finish(seat, r, out, &mut st, None, &control).await;
                }
                _ = tick.tick(), if !forced => self.keep_alive(&st).await,
                _ = tokio::time::sleep_until(wake.unwrap_or_else(Instant::now)), if wake.is_some() => {
                    let now = Instant::now();
                    st.busy.retain(|_, until| *until > now);
                }
                _ = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() && !stopping => {
                    let now = Instant::now();
                    let (ready, later): (Vec<_>, Vec<_>) = std::mem::take(&mut st.deferred)
                        .into_iter()
                        .partition(|(_, at)| *at <= now);
                    st.deferred = later;
                    let mut hold_drain = false;
                    for (d, _) in ready {
                        if !hold_drain && d.note().kind.ends_task() && (!caught_up || !rx.is_empty())
                        {
                            hold_drain = true;
                            let _ = sync_tx.send(());
                        }
                        if hold_drain {
                            st.deferred
                                .push((d, Instant::now() + self.opts.fetch_wait));
                            continue;
                        }
                        #[cfg(any(test, feature = "test-util"))]
                        let is_end = d.note().kind.ends_task();
                        self.on_delivery(seat, d, &mut st, &control).await;
                        #[cfg(any(test, feature = "test-util"))]
                        if is_end {
                            self.deferred_retried.send_modify(|n| *n = n.wrapping_add(1));
                        }
                    }
                }
                _ = tokio::time::sleep_until(release_due.unwrap_or_else(Instant::now)), if release_due.is_some() => {
                    self.tick_release_retry(seat, &mut st).await;
                }
                _ = tokio::time::sleep_until(report_due.unwrap_or_else(Instant::now)), if report_due.is_some() && !stopping => {
                    self.flush_failed_reports(seat, &mut st).await;
                }
                Some(released_key) = wait_contended(&mut st.deregister_wait), if has_contended && !stopping => {
                    let now = Instant::now();
                    for id in &st.deregister_contended {
                        if id.key == released_key {
                            st.deregister_due.insert(id.clone(), now);
                        }
                    }
                }
                // A note newer than the end retires the removal (hgl-ai#872); one still
                // in the stream or the channel cannot be seen before the inbox hands it
                // over, so a pass asks for the drain first and removes nothing before it
                // (start_next's idiom: caught up and the channel empty).
                _ = tokio::time::sleep_until(owed_due.unwrap_or_else(Instant::now)), if owed_due.is_some() && !stopping => {
                    if *control.borrow() != RunState::Serving {
                        continue;
                    }
                    if !caught_up || !rx.is_empty() {
                        let _ = sync_tx.send(());
                        cleanup_wait_drain = Some(Instant::now() + self.opts.fetch_wait);
                        continue;
                    }
                    cleanup_wait_drain = None;
                    self.retry_cleanup(seat, &mut st).await;
                    #[cfg(any(test, feature = "test-util"))]
                    self.cleanup_retried.send_modify(|n| *n = n.wrapping_add(1));
                }
            }
        }
        let _ = fetcher.await;
        while let Ok(event) = rx.try_recv() {
            if let Some(d) = event {
                st.pending.push(Arc::new(d));
            }
        }
        let held = st
            .pending
            .drain(..)
            .chain(st.deferred.drain(..).map(|(d, _)| d))
            .chain(st.tick_batch.into_values())
            .chain(st.releasing.drain(..).map(|r| r.delivery))
            .chain(
                st.failed_reports
                    .drain(..)
                    .flat_map(|r| r.deliveries.into_iter()),
            );
        let nak_delay = if matches!(
            *control.borrow(),
            RunState::Handover(_) | RunState::RetireSeat
        ) {
            Duration::ZERO
        } else {
            self.opts.nak_delay
        };
        let naks = newest(held.collect()).into_iter().map(|d| async move {
            let _ = d.nak(nak_delay).await;
        });
        if tokio::time::timeout(FETCH_STOP_TIMEOUT, futures::future::join_all(naks))
            .await
            .is_err()
        {
            tracing::warn!(seat = %seat.name(), "timed out returning held deliveries; they will be redelivered");
        }
        #[cfg(feature = "test-util")]
        if end.lost.is_some() {
            self.bus.seat_lease_stop(seat.name(), true);
        }
        end
    }
}

async fn wait_contended(waits: &mut HashMap<String, watch::Receiver<u64>>) -> Option<String> {
    if waits.is_empty() {
        std::future::pending::<()>().await;
        return None;
    }
    let keys: Vec<String> = waits.keys().cloned().collect();
    let futs = waits.values_mut().map(|rx| Box::pin(rx.changed()));
    let (_, idx, _) = futures::future::select_all(futs).await;
    keys.get(idx).map(|key| {
        let key = key.clone();
        waits.remove(&key);
        key
    })
}

/// The first line of a dead letter's body.
const DEAD_LETTER: &str = "[bridge] Dead letter:";

/// The seat and stream sequence of the note a dead letter dropped, read from its body
/// (`[bridge] Dead letter: <host>/<seat>: note seq <N> (…`); `None` for any other note.
/// `hgl-ai note resend` finds the notes to send again with it (hgl-ai#1084).
pub fn dead_letter_of(body: &str) -> Option<(Seat, u64)> {
    let rest = body.strip_prefix(DEAD_LETTER)?.trim_start();
    let (place, rest) = rest.split_once(": note seq ")?;
    let (_, seat) = place.rsplit_once('/')?;
    let seq = rest.split(' ').next()?.parse().ok()?;
    Some((Seat::new(seat).ok()?, seq))
}

/// One handle per note, the newest of a redelivered one, in order.
fn newest<D: DeliveryApi>(ds: Vec<Arc<D>>) -> Vec<Arc<D>> {
    let mut out: Vec<Arc<D>> = Vec::with_capacity(ds.len());
    for d in ds {
        match out.iter_mut().find(|o| o.seq() == d.seq()) {
            Some(o) => *o = d,
            None => out.push(d),
        }
    }
    out
}

/// Maximum inbox events handled per seat loop iteration.
const DELIVERY_BATCH: usize = 16;

/// Deliveries the fetcher may queue for a seat loop.
const INBOX_CHANNEL: usize = 64;
/// Short pulls bound sync and shutdown latency without cancelling a pull holding deliveries.
pub const FETCH_POLL: Duration = Duration::from_millis(200);
/// Allow an in-flight pull to hand its deliveries back, even if the hub is down.
const FETCH_STOP_TIMEOUT: Duration = Duration::from_secs(2);

async fn fetch_inbox<I: InboxApi>(
    seat: Seat,
    tx: mpsc::Sender<Option<I::Delivery>>,
    mut sync: mpsc::UnboundedReceiver<()>,
    mut stopped: watch::Receiver<bool>,
    mut inbox: I,
    (max, fetch_wait): (usize, Duration),
    mut awake: watch::Receiver<bool>,
) {
    let mut draining = false;
    loop {
        if *stopped.borrow() {
            return;
        }
        if !*awake.borrow() {
            tokio::select! {
                r = awake.wait_for(|v|*v) => if r.is_err() { return },
                _ = down(&mut stopped) => return,
            }
            continue;
        }
        if sync.try_recv().is_ok() {
            draining = true;
        }
        let wait = if draining && inbox.startup_pending() == 0 {
            Duration::ZERO
        } else if draining {
            fetch_wait.min(FETCH_POLL).min(inbox.startup_time_left())
        } else {
            fetch_wait.min(FETCH_POLL)
        };
        // A fetch owns deliveries until it returns. Never select against another
        // future here: dropping it can strand those deliveries in ack_pending.
        match inbox.fetch(max, wait).await {
            Ok(ds) if ds.is_empty() && draining && inbox.startup_pending() == 0 => {
                if tx.send(None).await.is_err() {
                    return;
                }
                draining = false;
            }
            Ok(ds) => {
                let mut deliveries = ds.into_iter();
                while let Some(d) = deliveries.next() {
                    if let Err(e) = tx.send(Some(d)).await {
                        // The seat loop is gone. Hand back every delivery that it
                        // did not receive, including the failed send itself.
                        if let Some(d) = e.0
                            && let Err(err) = d.nak(Duration::ZERO).await
                        {
                            tracing::warn!(%seat, "returning a delivery: {err}");
                        }
                        for d in deliveries {
                            if let Err(err) = d.nak(Duration::ZERO).await {
                                tracing::warn!(%seat, "returning a delivery: {err}");
                            }
                        }
                        return;
                    }
                }
            }
            Err(e) => {
                tracing::warn!(%seat, "fetching: {e}");
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {},
                    _ = down(&mut stopped) => return,
                }
            }
        }
    }
}

/// Resolves once `shutdown` is true (the guard of `wait_for` is not held past it).
pub async fn down(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|d| *d).await;
}

/// Ask the running turn, if any, to stop.
fn stop_turn<D>(running: &Option<Running<D>>, how: Stop) {
    if let Some(r) = running {
        let _ = r.stop.send(how);
    }
}

async fn nak_all<D: DeliveryApi>(ds: &[Arc<D>], delay: Duration) {
    for d in ds {
        let _ = d.nak(delay).await;
    }
}

async fn join<D>(r: &mut Option<Running<D>>) -> std::result::Result<TurnOut, JoinError> {
    match r {
        Some(r) => (&mut r.handle).await,
        None => std::future::pending().await,
    }
}

#[cfg(feature = "test-util")]
#[doc(hidden)]
pub mod testing;
