//! One pool for the native builder service on the execution host. During a handover
//! each builder process's pool also counts the steps the lane's other processes on the
//! host hold, through their [`Ledger`]s (hgl-ai#1530), instead of waiting for them to end.
use super::capacity::{Capacity, CpuWindow};
use super::figures::Rules;
use super::peaks::Peaks;
use crate::Step;
use crate::exec::HostError;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

// Unlike an Instant relative to service startup this epoch is shared by
// the incoming and outgoing process on the same host.
fn monotonic() -> Duration {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: CLOCK_MONOTONIC is a supported clock and t is writable.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    assert_eq!(rc, 0);
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

type Wake = Arc<dyn Fn() + Send + Sync>;
type Probe = Box<dyn Fn() -> std::io::Result<()> + Send + Sync>;
type Sample = Box<dyn Fn(&Rules) -> std::io::Result<Capacity> + Send + Sync>;
type Source = Box<dyn Fn() -> Rules + Send + Sync>;

/// The longest wait, in heartbeats, between two probes of a serial pool.
const REPROBE_MAX_HEARTBEATS: u32 = 32;
/// How long a step watches the empty pool before the most that was free in that time
/// counts as all that comes free (hgl-ai#4604). Until then the rest is taken to be in
/// use now, as by a builder's step, which is in no ledger of this lane.
const REACH_WATCH: Duration = Duration::from_secs(30 * 60);
#[cfg(test)]
type Clock = Box<dyn Fn(&Host) -> Duration + Send + Sync>;

/// The start log's line for `resources.step_min_jobs`, with where it applies. A
/// session share (`session`: the host's cores over its builds, not on Linux, and
/// not where steps are sized from idle cores) takes no floor: only a step that
/// has the whole pool to itself does.
fn min_jobs_text(min_jobs: usize, session: Option<usize>, profiles: bool) -> String {
    let applies = match session.filter(|_| !profiles) {
        Some(share) => format!(
            "only to a step that has the pool to itself; a step takes the session share of {share} jobs"
        ),
        None => "to the jobs that a step gets from idle cores".into(),
    };
    format!("resources.step_min_jobs in force: {min_jobs}, applies {applies}")
}

pub(crate) fn cores_per_build(cores: usize, slots: u32) -> usize {
    (cores / slots as usize).max(1)
}

#[derive(Default)]
struct State {
    reserved: u64,
    next_id: u64,
    running: BTreeMap<u64, Running>,
    /// The step worker still owns the permit, even after its heartbeat stops.
    draining: bool,
    // Each ready step keeps its place across backfills, even within one build.
    queue: VecDeque<Waiting>,
    // Time already spent eligible, saved across group and width changes.
    paused: BTreeMap<(u64, usize), WaitTime>,
    waiter_dirty: bool,
    peaks: Peaks,
    wakes: BTreeMap<u64, Wake>,
    /// The most that comes free with no step in the pool, once a watch showed it to be
    /// less than the pool. None: the whole pool.
    reach: Option<u64>,
}

/// What a step reserves, by the jobs that it gets.
struct Reserves {
    /// What each run that counts asks for, and the jobs that it had.
    runs: Vec<(u64, usize)>,
    /// The recipe's estimate for each job above those (hgl-ai#4461): a peak measured with
    /// few jobs says nothing of more.
    job: u64,
    most: u64,
}

impl Reserves {
    fn fixed(bytes: u64) -> Self {
        Self {
            runs: vec![(bytes, 0)],
            job: 0,
            most: u64::MAX,
        }
    }

    fn with(&self, jobs: usize) -> u64 {
        let of = |&(bytes, had): &(u64, usize)| {
            let more = self.job.saturating_mul(jobs.saturating_sub(had) as u64);
            bytes.saturating_add(more)
        };
        let highest = self.runs.iter().map(of).max().unwrap_or(0);
        highest.min(self.most)
    }

    /// As many of `jobs` as `free` bytes hold, at least one, and what they reserve.
    /// A step that has the pool alone may get less than one job reserves: then all of
    /// `free`, and the jobs for that.
    fn within(&self, jobs: usize, free: u64) -> (usize, u64) {
        if self.with(1) > free {
            return (self.cut(jobs, free), free);
        }
        let mut each = (1..=jobs).rev().map(|n| (n, self.with(n)));
        each.find(|(_, bytes)| *bytes <= free)
            .unwrap_or((jobs.min(1), self.with(1)))
    }

    /// The jobs for a grant below the reservation: of a run that used more, its jobs in
    /// proportion. A run that does not say how many it had leaves `jobs` as they are.
    fn cut(&self, jobs: usize, free: u64) -> usize {
        let of = |&(bytes, had): &(u64, usize)| match free.checked_sub(bytes) {
            None if had > 0 => (had as u128 * u128::from(free) / u128::from(bytes)) as usize,
            Some(rest) if self.job > 0 => had.saturating_add((rest / self.job) as usize),
            _ => usize::MAX,
        };
        let fit = self.runs.iter().map(of).min().unwrap_or(usize::MAX);
        jobs.min(fit).max(1)
    }
}

/// What a step waits for.
#[derive(Clone, Copy)]
struct Need {
    /// What it reserves with one job.
    minimum: u64,
    /// The most that it was measured to use, or the estimate for one job. 0: not known.
    peak: u64,
}

impl Need {
    /// What it waits for when it is alone in the pool, where `reach` comes free: its peak
    /// if that comes free, and else an eighth less than `reach`, as the samples vary, but
    /// no less than `half` of the pool.
    fn alone(&self, reach: u64, half: u64) -> u64 {
        let near = (reach - reach / 8).max(half);
        let enough = match self.peak <= reach {
            true => near.max(self.peak),
            false => near,
        };
        self.minimum.min(enough)
    }
}

type Deadline = (Duration, Duration);

#[derive(PartialEq, serde::Serialize, serde::Deserialize)]
struct Protection {
    head: Deadline,
    earlier: Vec<Deadline>,
}

const MAX_POOL_BYTES: u64 = (u32::MAX as u64) << 30;

impl State {
    // Publish the largest configurable pool to peers before opening a
    // profile's launch gate. Even if the watchdog later loses access to
    // the ledger, a serial successor cannot spend the old balance.
    // Our own scheduler continues to charge the individual caps.
    fn charge(&self) -> u64 {
        if self.draining {
            return u64::MAX;
        }
        #[cfg(target_os = "macos")]
        if self.running.values().any(|r| r.profile.is_some()) {
            return MAX_POOL_BYTES;
        }
        // A peer's pool may be larger than ours.
        if self.running.values().any(|r| r.exclusive) {
            return MAX_POOL_BYTES;
        }
        self.reserved
    }

    fn release(&mut self, id: u64, host: &Host) {
        let running = self.running.remove(&id).expect("live step");
        self.reserved -= running.bytes;
        if let Some(waiter) = self
            .queue
            .iter_mut()
            .find(|w| w.suspended_at.is_some() && w.key.0 == running.client)
            && !self.running.values().any(|r| r.client == running.client)
        {
            let paused = host
                .now(monotonic)
                .saturating_sub(waiter.suspended_at.take().unwrap());
            waiter.prior.suspended = waiter.prior.suspended.saturating_add(paused);
            self.waiter_dirty = true;
        }
        self.notify();
    }

    /// Take in what is free with no step in the pool, as the step `key` sees it, and
    /// return the most that comes free. `need` is what the step asks for now: the one in
    /// the line is of its last request, and the settings may have changed since.
    fn watch(
        &mut self,
        key: (u64, usize),
        need: Need,
        free: u64,
        total: u64,
        now: Duration,
    ) -> u64 {
        let mut reach = self.reach.unwrap_or(total).max(free);
        if let Some(w) = self.queue.iter_mut().find(|w| w.key == key) {
            let (since, most) = w.watch.unwrap_or((now, 0));
            let most = most.max(free);
            w.watch = Some((since, most));
            if now.saturating_sub(since) >= REACH_WATCH {
                w.watch = Some((now, free));
                if most >= total / 2 {
                    reach = most;
                } else if need.alone(reach, total / 2) > most {
                    // The host's memory is in use, which says nothing of what comes free.
                    // The step does not run in what is left, nor hold up the line for ever.
                    w.starved = Some(most);
                }
            }
        }
        self.reach = Some(reach);
        reach
    }

    fn eligible(&self) -> impl Iterator<Item = &Waiting> {
        self.queue.iter().filter(|w| w.suspended_at.is_none())
    }

    // A later join only affects peers if it expires before every earlier
    // join. Keep each such deadline paired with its own FIFO timestamp.
    fn protection(&self, bound: Duration) -> Option<Protection> {
        let mut pairs = self.eligible().map(|w| {
            let remaining = bound.saturating_sub(w.prior.queued);
            (w.since, w.since.saturating_add(remaining))
        });
        let head = pairs.next()?;
        let mut earliest = head.1;
        let mut earlier = Vec::new();
        for pair in pairs {
            if pair.1 < earliest {
                earliest = pair.1;
                earlier.push(pair);
            }
        }
        Some(Protection { head, earlier })
    }

    fn notify(&mut self) {
        for wake in std::mem::take(&mut self.wakes).into_values() {
            wake();
        }
    }
}

#[derive(Clone, Copy, Default)]
struct WaitTime {
    queued: Duration,
    // Only the summary includes contention before joining the FIFO.
    before_queue: Duration,
    // Serial fallback preserves FIFO age but excludes the drain from the summary.
    suspended: Duration,
}

impl WaitTime {
    fn total(self) -> Duration {
        self.queued
            .saturating_sub(self.suspended)
            .saturating_add(self.before_queue)
    }
}

struct Waiting {
    key: (u64, usize),
    need: Need,
    since: Duration,
    suspended_at: Option<Duration>,
    prior: WaitTime,
    /// Since when it has seen no step in the pool, and the most that was free since.
    watch: Option<(Duration, u64)>,
    /// The most that was free in a whole watch, where that is too little to run in.
    starved: Option<u64>,
}

impl Waiting {
    fn elapsed(&self, now: Duration) -> WaitTime {
        WaitTime {
            queued: self
                .prior
                .queued
                .saturating_add(self.suspended_at.unwrap_or(now).saturating_sub(self.since)),
            ..self.prior
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Running {
    #[serde(skip)]
    client: u64,
    bytes: u64,
    jobs: usize,
    slice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    #[serde(default)]
    launched: Option<Duration>,
    /// It got less than it asked for, and no other step starts beside it in any pool.
    #[serde(skip)]
    exclusive: bool,
}

impl Running {
    fn rss(&self, read: fn(&str) -> Option<u64>) -> u64 {
        self.slice.as_deref().and_then(read).unwrap_or(0)
    }

    fn starting_jobs(&self, since: Option<Duration>) -> usize {
        if self
            .launched
            .zip(since)
            .is_some_and(|(launch, start)| launch <= start)
        {
            0
        } else {
            self.jobs
        }
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
struct CensusHold {
    lost: AtomicBool,
    queued: AtomicBool,
}

enum Usage {
    Start(SliceRegistration, Option<String>, Duration),
    #[cfg(target_os = "macos")]
    CensusLost(SliceRegistration, String),
    #[cfg(all(target_os = "macos", test))]
    Flush(std::sync::mpsc::Sender<()>),
}

pub struct Host {
    usage: std::sync::mpsc::Sender<Usage>,
    #[cfg(target_os = "macos")]
    census_holds: AtomicUsize,
    /// The figures in force. They change under the state lock, so that one admission
    /// check sees one set.
    rules: RwLock<Rules>,
    /// Where they are read again, at each request.
    source: Option<Source>,
    /// The largest size that the pool has had since it takes steps. A step that asks for more than a pool made
    /// smaller, but no more than this, waits for a larger one.
    largest: AtomicU64,
    sample: Sample,
    pub allows_slices: bool,
    pub profiles: bool,
    /// Why this pool dispatches one step at a time per build; `None` while
    /// profiles keep step trees apart. A probe can clear it (hgl-ai#2364).
    serial: Mutex<Option<String>>,
    /// Census aborts since startup.
    aborts: AtomicUsize,
    /// Checks again that two profiles keep their trees apart (the startup probe).
    pub(crate) probe: Option<Probe>,
    /// Heartbeats until the next probe, the current backoff, and the last failure.
    reprobe: Mutex<(u32, u32, Option<String>)>,
    /// Told each time the step mode changes.
    pub(crate) on_mode: std::sync::OnceLock<Wake>,
    #[cfg(target_os = "macos")]
    records: Option<crate::exec::record::Records>,
    // Health reporting on the async runtime must not wait on ledger I/O.
    // Writers hold state first and mirror non-emptiness in state.draining.
    #[cfg(target_os = "macos")]
    cleanup: Mutex<BTreeMap<u64, String>>,
    #[cfg(target_os = "macos")]
    shared_cleanup: Mutex<Option<String>>,
    pub(crate) fence: std::sync::OnceLock<String>,
    session_jobs: Option<usize>,
    #[cfg(test)]
    clock: Option<Clock>,
    rss: fn(&str) -> Option<u64>,
    state: Mutex<State>,
    /// What this pool holds beside the lane's other builder processes on the host.
    ledger: Option<Ledger>,
    #[cfg(test)]
    queued: std::sync::Condvar,
    #[cfg(feature = "integration")]
    pub(crate) blocked: tokio::sync::Notify,
}

// The cap command owns the cgroup name. The private record nonce
// identifies the processes of one reservation across launcher restarts.
fn live_rss(nonce: &str) -> Option<u64> {
    if !cfg!(target_os = "linux") || !crate::container::valid_nonce(nonce) {
        return None;
    }
    let mut bytes = 0u64;
    for process in crate::container::nonce_carriers(nonce) {
        let Ok(status) = std::fs::read_to_string(format!("/proc/{}/status", process.pid())) else {
            continue;
        };
        if let Some(kib) = status.lines().find_map(|l| {
            l.strip_prefix("RssAnon:")?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        }) && process
            .carries(crate::container::NONCE_ENV, nonce)
            .unwrap_or(false)
        {
            bytes = bytes.saturating_add(kib.saturating_mul(1024));
        }
    }
    Some(bytes)
}

/// The host's memory, which bounds the pool.
pub(crate) fn physical_memory() -> std::io::Result<u64> {
    // SAFETY: sysconf reads immutable host properties and takes no pointers.
    let pages = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) };
    // SAFETY: as above.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    u64::try_from(pages)
        .ok()
        .and_then(|p| p.checked_mul(u64::try_from(page_size).ok()?))
        .filter(|n| *n > 0)
        .ok_or_else(|| std::io::Error::other("cannot determine physical memory for step admission"))
}

impl Host {
    /// A pool for `concurrency` runs at a time, with the figures that `source` gives.
    pub(crate) fn native(
        profiles: bool,
        #[cfg(target_os = "macos")] records: crate::exec::record::Records,
        concurrency: u32,
        ledger: &std::path::Path,
        source: impl Fn() -> Rules + Send + Sync + 'static,
    ) -> std::io::Result<Arc<Self>> {
        let rules = source();
        let cores = std::thread::available_parallelism()?.get();
        let cpu = Mutex::new(CpuWindow::default());
        let share = cores_per_build(cores, concurrency);
        let session = (!cfg!(target_os = "linux")).then_some(share);
        let sample = move |rules: &Rules| {
            #[cfg(target_os = "macos")]
            if profiles {
                let (cores, since) = super::mac_cpu::free(cores, monotonic(), rules.times)?;
                return Ok(Capacity {
                    since,
                    bytes: rules.total,
                    cores,
                });
            }
            if let Some(share) = session {
                return Ok(Capacity {
                    since: None,
                    bytes: rules.total,
                    cores: share,
                });
            }
            let mut window = cpu.lock().unwrap();
            window.times = rules.times;
            let idle =
                window.update(cores, monotonic(), &std::fs::read_to_string("/proc/stat")?)?;
            let mut free = Capacity::linux(
                idle,
                rules.reserve,
                &std::fs::read_to_string("/proc/meminfo")?,
            )?;
            free.since = window.since;
            Ok(free)
        };
        sample(&rules)?;
        let scopes = crate::cap::Method::detect() == crate::cap::Method::Scope;
        let mut pool = Self::with_rules(rules, sample, scopes, Some(Ledger::open(ledger)?));
        let host = Arc::get_mut(&mut pool).expect("new pool");
        host.rss = live_rss;
        host.profiles = profiles;
        #[cfg(target_os = "macos")]
        {
            host.records = Some(records);
        }
        host.session_jobs = session;
        host.source = Some(Box::new(source));
        tracing::info!("{}", min_jobs_text(rules.min_jobs, session, profiles));
        Ok(pool)
    }

    #[cfg(test)]
    pub fn new(total: u64, cores: usize, allows_slices: bool) -> Arc<Self> {
        Self::with_ledger(
            total,
            move || {
                Ok(Capacity {
                    since: None,
                    bytes: total,
                    cores,
                })
            },
            allows_slices,
            None,
        )
    }

    #[cfg(test)]
    fn with_ledger(
        total: u64,
        sample: impl Fn() -> std::io::Result<Capacity> + Send + Sync + 'static,
        allows_slices: bool,
        ledger: Option<Ledger>,
    ) -> Arc<Self> {
        Self::with_rules(Rules::of(total), move |_| sample(), allows_slices, ledger)
    }

    fn with_rules(
        rules: Rules,
        sample: impl Fn(&Rules) -> std::io::Result<Capacity> + Send + Sync + 'static,
        allows_slices: bool,
        ledger: Option<Ledger>,
    ) -> Arc<Self> {
        // Never wait on a pool lock or ledger I/O between spawn and child.wait().
        // The worker holds only weak registrations while idle. If unavailable,
        // the full byte and job reservations remain in force until release.
        let (usage, reports) = std::sync::mpsc::channel();
        if let Err(e) = std::thread::Builder::new()
            .name("step-usage".into())
            .spawn(move || {
                for report in reports {
                    match report {
                        Usage::Start(registration, slice, at) => {
                            registration.record_start(slice, at)
                        }
                        #[cfg(target_os = "macos")]
                        Usage::CensusLost(registration, reason) => {
                            registration.publish_loss(reason)
                        }
                        #[cfg(all(target_os = "macos", test))]
                        Usage::Flush(done) => done.send(()).unwrap(),
                    }
                }
            })
        {
            tracing::warn!("step usage worker unavailable: {e}");
        }
        Arc::new(Self {
            usage,
            #[cfg(target_os = "macos")]
            census_holds: AtomicUsize::new(0),
            rules: RwLock::new(rules),
            source: None,
            largest: AtomicU64::new(rules.total),
            sample: Box::new(sample),
            profiles: false,
            serial: Default::default(),
            aborts: AtomicUsize::new(0),
            probe: None,
            reprobe: Mutex::new((1, 1, None)),
            on_mode: Default::default(),
            #[cfg(target_os = "macos")]
            records: None,
            #[cfg(target_os = "macos")]
            cleanup: Mutex::default(),
            #[cfg(target_os = "macos")]
            shared_cleanup: Mutex::default(),
            fence: Default::default(),
            session_jobs: None,
            #[cfg(test)]
            clock: None,
            rss: |_| None,
            allows_slices,
            state: Mutex::default(),
            ledger,
            #[cfg(test)]
            queued: Default::default(),
            #[cfg(feature = "integration")]
            blocked: Default::default(),
        })
    }

    /// The figures in force.
    fn rules(&self) -> Rules {
        *self.rules.read().unwrap()
    }

    /// How often a run that waits on a shared pool looks again.
    pub(crate) fn poll(&self) -> Duration {
        self.rules().times.poll
    }

    /// Told as a waiting run is, once.
    #[cfg(test)]
    pub(crate) fn woken(&self) -> Arc<tokio::sync::Notify> {
        let told = Arc::new(tokio::sync::Notify::new());
        let wake = told.clone();
        let wake: Wake = Arc::new(move || wake.notify_one());
        self.state.lock().unwrap().wakes.insert(u64::MAX, wake);
        told
    }

    /// The pool takes steps from now on, with the figures as they are now. A larger one
    /// that only the host file named before was never offered to a step.
    pub(crate) fn open(&self) {
        let _state = self.state.lock().unwrap();
        if let Some(source) = &self.source {
            *self.rules.write().unwrap() = source();
        }
        self.largest.store(self.rules().total, Ordering::SeqCst);
    }

    /// Take the figures as they are now, and have the waiting steps ask again if they
    /// changed.
    pub(crate) fn reread(&self) {
        self.follow_source(&mut self.state.lock().unwrap());
    }

    /// Every later admission check goes by the figures as they are now, those of waiting
    /// steps included. A running step keeps its grant.
    fn follow_source(&self, state: &mut State) {
        let Some(source) = &self.source else {
            return;
        };
        let rules = source();
        let old = std::mem::replace(&mut *self.rules.write().unwrap(), rules);
        if old == rules {
            return;
        }
        self.largest.fetch_max(rules.total, Ordering::SeqCst);
        if (old.total, old.reserve) != (rules.total, rules.reserve) {
            // What came free was measured against the former pool.
            state.reach = None;
            for waiter in &mut state.queue {
                waiter.watch = None;
            }
        }
        // The deadlines that a peer reads move with the backfill bound.
        state.waiter_dirty = true;
        self.publish_dirty_waiter(state);
        state.notify();
    }

    /// Without a measured run a session reserves its whole enforced limit, and so does
    /// always a step with a profile, whose record holds the two together.
    fn reserves_limit(&self) -> bool {
        self.profiles || self.session_jobs.is_some()
    }

    pub(crate) fn profiling(&self) -> bool {
        self.profiles && !self.is_serial()
    }

    fn is_serial(&self) -> bool {
        self.serial.lock().unwrap().is_some()
    }

    /// A build that ran a step while the pool was serial stays serial to its end:
    /// its steps' trees were never kept apart, and its C++ cache must say so.
    fn build_serial(&self, latched: &AtomicBool) -> bool {
        if latched.load(Ordering::SeqCst) {
            return true;
        }
        if self.profiles && self.is_serial() {
            latched.store(true, Ordering::SeqCst);
            return true;
        }
        false
    }

    fn build_width(&self, latched: &AtomicBool) -> usize {
        if self.build_serial(latched) {
            1
        } else {
            self.width()
        }
    }

    fn build_profiling(&self, latched: &AtomicBool) -> bool {
        self.profiles && !self.build_serial(latched)
    }

    /// The step mode `builder list` and `doctor` show, on one line.
    pub fn mode(&self) -> String {
        if self.allows_slices {
            return "parallel steps (step slices)".into();
        }
        let aborts = self.aborts.load(Ordering::SeqCst);
        let aborted = match aborts {
            0 => String::new(),
            1 => "; 1 census abort since start".into(),
            n => format!("; {n} census aborts since start"),
        };
        // Each reason keeps its first line and a bound, so the probe status, the
        // abort count and the closing parenthesis always show.
        let brief = |s: &str| crate::redact::single_line(s.lines().next().unwrap_or(""), 200);
        let serial = self.serial.lock().unwrap().clone();
        match serial {
            None if self.profiles => format!("distinct step trees verified{aborted}"),
            None => "serial steps (cannot distinguish process trees)".into(),
            Some(why) => {
                // The backoff, not the countdown: the text changes only when a probe
                // ends, which reports it.
                let (_, every, failed) = self.reprobe.lock().unwrap().clone();
                let next = match (self.probe.is_some(), failed) {
                    (false, _) => String::new(),
                    (true, None) => "; probing again".into(),
                    (true, Some(e)) => {
                        let e = brief(&e);
                        format!("; probe failed again: {e}; probing every {every} heartbeats")
                    }
                };
                let why = brief(&why);
                format!("serial steps (cannot distinguish process trees: {why}{next}{aborted})")
            }
        }
    }

    fn report_mode(&self) {
        if let Some(report) = self.on_mode.get() {
            report();
        }
    }

    /// Nothing a lost census left behind: no hold, cleanup, drain or fence.
    fn settled(&self, state: &State) -> bool {
        !state.draining && self.fence.get().is_none() && self.cleanup_pending().is_none()
    }

    /// Each heartbeat (hgl-ai#2364): while this pool is serial and a lost census
    /// left nothing to clean up, run the startup probe again, after one heartbeat
    /// and then a doubling backoff. When it passes, builds that have not run a
    /// serial step get profiled, parallel steps again. `Some` when a probe ran.
    pub fn reprobe(&self) -> Option<std::io::Result<()>> {
        let probe = self.probe.as_ref()?;
        if !self.profiles || !self.is_serial() || !self.settled(&self.state.lock().unwrap()) {
            return None;
        }
        {
            let mut reprobe = self.reprobe.lock().unwrap();
            if reprobe.0 > 1 {
                reprobe.0 -= 1;
                return None;
            }
        }
        let result = probe().and_then(|()| {
            let state = self.state.lock().unwrap();
            if !self.settled(&state) {
                return Err(std::io::Error::other(
                    "step profile cleanup started during the probe",
                ));
            }
            *self.serial.lock().unwrap() = None;
            *self.reprobe.lock().unwrap() = (1, 1, None);
            Ok(())
        });
        if let Err(e) = &result {
            let mut reprobe = self.reprobe.lock().unwrap();
            reprobe.1 = (reprobe.1 * 2).min(REPROBE_MAX_HEARTBEATS);
            reprobe.0 = reprobe.1;
            reprobe.2 = Some(e.to_string());
        }
        self.report_mode();
        Some(result)
    }

    fn width(&self) -> usize {
        if self.allows_slices || self.profiling() {
            8
        } else {
            1
        }
    }

    /// Dispatch one step at a time per build, saying why, until a probe passes.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn fall_back(&self, why: &str) {
        self.fall_back_for(why, None);
    }

    /// As [`Self::fall_back`], only while step `id` still holds its permit: a census
    /// loss reported after its step was released must not undo a later probe.
    /// True when the pool entered serial mode, which reports the new mode.
    #[cfg(any(target_os = "macos", test))]
    fn fall_back_for(&self, why: &str, id: Option<u64>) -> bool {
        let mut state = self.state.lock().unwrap();
        if id.is_some_and(|id| !state.running.contains_key(&id)) {
            return false;
        }
        let entered = {
            let mut serial = self.serial.lock().unwrap();
            serial.is_none() && {
                *serial = Some(why.to_owned());
                true
            }
        };
        if entered {
            *self.reprobe.lock().unwrap() = (1, 1, None);
            // Keep each client's earliest recipe step in its original
            // position, including single-request SDK clients.
            let mut first = BTreeMap::new();
            for w in &state.queue {
                let (client, step) = w.key;
                let index = first.entry(client).or_insert(step);
                *index = (*index).min(step);
            }
            // A serial build cannot launch another step until its last
            // permit drops. Keep its place without blocking backfills.
            let before = state.protection(self.rules().backfill);
            let now = self.now(monotonic);
            let State {
                queue,
                running,
                paused,
                ..
            } = &mut *state;
            queue.retain_mut(|w| {
                let (client, step) = w.key;
                if first[&client] != step {
                    paused.insert(w.key, w.elapsed(now));
                    return false;
                }
                if running.values().any(|r| r.client == client) {
                    w.suspended_at = Some(now);
                }
                true
            });
            self.waiters_changed(&mut state, before);
            drop(state);
            self.report_mode();
        }
        entered
    }

    pub fn cleanup_pending(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        return self
            .cleanup
            .lock()
            .unwrap()
            .values()
            .next()
            .cloned()
            .or_else(|| {
                (self.census_holds.load(Ordering::SeqCst) != 0)
                    .then(|| "step profile cleanup pending, waiting for the usage worker".into())
            })
            .or_else(|| self.shared_cleanup.lock().unwrap().clone());
        #[cfg(not(target_os = "macos"))]
        None
    }

    /// A pool that can profile samples idle cores in serial mode too (hgl-ai#2364).
    fn capacity(&self) -> std::io::Result<Capacity> {
        (self.sample)(&self.rules())
    }

    /// The gate covers both ledger generations and the live memory sample.
    fn free(
        &self,
        state: &State,
        since: Option<Duration>,
        now: Duration,
    ) -> std::io::Result<Capacity> {
        self.free_in_pool(state, since, now).map(|(free, _)| free)
    }

    /// [`Host::free`], and with it what is left of the pool after the steps that
    /// hold some of it, here and in the peers' ledgers.
    fn free_in_pool(
        &self,
        state: &State,
        since: Option<Duration>,
        now: Duration,
    ) -> std::io::Result<(Capacity, u64)> {
        let mut pool = self.rules().total;
        let mut running: Vec<_> = state.running.values().cloned().collect();
        let peers = match &self.ledger {
            Some(ledger) => ledger.peers(&mut running, since, now)?,
            None => Peers::default(),
        };
        // The pool may be larger now than the one that a reduced grant holds whole.
        if peers.blocked || state.draining || state.running.values().any(|r| r.exclusive) {
            pool = 0;
        }
        // Bracket MemAvailable with the same local and peer RSS reads.
        // Credit only residency observed on both sides of the sample.
        let before: Vec<_> = running.iter().map(|r| r.rss(self.rss)).collect();
        let mut free = self.capacity()?;
        for (r, first) in running.iter().zip(before) {
            free.deduct(
                &mut pool,
                r.bytes,
                first,
                r.rss(self.rss),
                r.starting_jobs(free.since),
            );
        }
        #[cfg(target_os = "macos")]
        if let Some(records) = &self.records {
            let profiles = running
                .iter()
                .filter_map(|r| r.profile.clone().map(|nonce| (nonce, r.bytes)))
                .collect();
            use crate::exec::record::ProfileCheck;
            let check = records
                .check_profiles(&profiles, &peers.missing_details, peers.unmapped_full_hold)
                .inspect_err(|e| {
                    let _ = self.fence.set(e.to_string());
                })?;
            let mut pending = self.shared_cleanup.lock().unwrap();
            *pending = peers.draining.then(|| "outgoing builder step profile cleanup pending. Check access to its launch records if this persists".into());
            match check {
                ProfileCheck::Covered => {}
                ProfileCheck::MissingDetails => pool = 0,
                ProfileCheck::Unreadable(kind) => {
                    let reason = format!(
                        "cannot read charged step profile ({kind:?}). Restore the original launch record and check its permissions"
                    );
                    *pending = Some(reason.clone());
                    return Err(std::io::Error::other(reason));
                }
            }
        }
        let left = pool;
        free.bytes = free.bytes.min(pool);
        Ok((free, left))
    }

    /// Whether a waiting build must look again on its own: another process's release
    /// wakes no waiter here.
    pub(crate) fn shared(&self) -> bool {
        self.ledger.is_some()
    }

    /// Use the existing ledger wake to keep a recent CPU baseline even
    /// when all steps are running. Admission still samples under the gate.
    pub(super) fn refresh_capacity(&self) {
        let _ = self.capacity();
    }

    /// Rewrite this pool's record if its last write failed (hgl-ai#1530 r23): a pool that
    /// tore the write of its last release and then went idle would otherwise leave its
    /// peers stopped on that record until it reserved again. The lane calls this each
    /// heartbeat. A write that fails again leaves the record as it was, read as no
    /// capacity, and is tried again next time.
    pub fn repair(&self) -> std::io::Result<()> {
        let Some(ledger) = &self.ledger else {
            return Ok(());
        };
        // Keep an interval baseline even while the lane is idle.
        self.capacity()?;
        let mut state = self.state.lock().unwrap();
        let stale = ledger.stale.load(std::sync::atomic::Ordering::SeqCst);
        #[cfg(target_os = "macos")]
        let check_profiles = self.records.is_some();
        #[cfg(not(target_os = "macos"))]
        let check_profiles = false;
        if !stale && !state.waiter_dirty && !check_profiles {
            return Ok(());
        }
        let _gate = ledger.gate()?;
        if stale {
            ledger.publish_state(&state)?;
        }
        ledger.publish_waiter(&mut state, self.rules().backfill)?;
        if check_profiles {
            self.free(&state, None, monotonic())?;
        }
        Ok(())
    }

    fn now(&self, clock: impl FnOnce() -> Duration) -> Duration {
        #[cfg(test)]
        if let Some(read) = &self.clock {
            return read(self);
        }
        clock()
    }

    #[cfg(test)]
    pub(super) fn follow(self: &mut Arc<Self>, set: impl Fn() -> Rules + Send + Sync + 'static) {
        Arc::get_mut(self).unwrap().source = Some(Box::new(set));
    }

    #[cfg(test)]
    pub(super) fn session(self: &mut Arc<Self>, jobs: usize) {
        Arc::get_mut(self).unwrap().session_jobs = Some(jobs);
    }

    #[cfg(test)]
    pub(super) fn script_clock(self: &mut Arc<Self>) -> impl Fn(u64) + use<> {
        use std::sync::atomic::{AtomicU64, Ordering};
        let seconds = Arc::new(AtomicU64::new(0));
        let read = seconds.clone();
        Arc::get_mut(self).unwrap().clock = Some(Box::new(move |_| {
            Duration::from_secs(read.load(Ordering::SeqCst))
        }));
        move |at| seconds.store(at, Ordering::SeqCst)
    }

    fn publish_dirty_waiter(&self, state: &mut State) {
        if state.waiter_dirty
            && let Some(l) = &self.ledger
            && let Err(e) = l
                .gate()
                .and_then(|_gate| l.publish_waiter(state, self.rules().backfill))
        {
            tracing::warn!("step queue update: {e}");
        }
    }

    // The outgoing heartbeat stops before its last worker drains.
    pub(super) fn retry_waiter(&self) {
        self.publish_dirty_waiter(&mut self.state.lock().unwrap());
    }

    fn remove_waiters(&self, state: &mut State, remove: impl Fn((u64, usize)) -> bool) {
        if state.queue.is_empty() {
            return;
        }
        let before = state.protection(self.rules().backfill);
        let len = state.queue.len();
        let now = self.now(monotonic);
        state.queue.retain(|w| {
            if remove(w.key) {
                state.paused.insert(w.key, w.elapsed(now));
                false
            } else {
                true
            }
        });
        if state.queue.len() != len {
            self.waiters_changed(state, before);
        }
    }

    fn waiters_changed(&self, state: &mut State, before: Option<Protection>) {
        if self.ledger.is_some() && state.protection(self.rules().backfill) != before {
            state.waiter_dirty = true;
            self.publish_dirty_waiter(state);
        }
        // Any earlier fundable waiter can block backfill, even when the
        // oldest timestamp published to peers stays the same.
        state.notify();
    }

    #[cfg(all(target_os = "macos", test))]
    pub(crate) fn flush_usage(&self) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.usage.send(Usage::Flush(tx)).unwrap();
        rx.recv().unwrap();
    }

    #[cfg(test)]
    pub(super) fn wait_for_queued(&self) {
        let state = self
            .queued
            .wait_while(self.state.lock().unwrap(), |s| s.queue.is_empty())
            .unwrap();
        assert!(!state.queue.is_empty(), "build never queued for admission");
    }

    pub(super) fn record(&self, scope: &str, run: &str, step: &crate::build::StepSummary) {
        self.state.lock().unwrap().peaks.record(scope, run, step);
    }

    /// Count what former runs were measured to use.
    pub(crate) fn learn(&self, runs: Peaks) {
        let mut state = self.state.lock().unwrap();
        state.peaks.merge(runs);
        state.notify();
    }

    pub fn build(self: &Arc<Self>) -> BuildAdmission {
        BuildAdmission {
            host: self.clone(),
            serial: Arc::default(),
        }
    }

    /// The retry of a build whose census was lost: serial to its end, whatever the
    /// pool's mode by then, as the failed step promised (hgl-ai#2364).
    pub fn retry_build(self: &Arc<Self>) -> BuildAdmission {
        BuildAdmission {
            host: self.clone(),
            serial: Arc::new(AtomicBool::new(self.profiles)),
        }
    }
}

/// Selected by the native lane. CLI runners and
/// proxy/container lanes have no policy and remain sequential.
#[derive(Clone)]
pub struct BuildAdmission {
    pub(super) host: Arc<Host>,
    /// This build ran, or was about to run, a step while the pool was serial.
    serial: Arc<AtomicBool>,
}

impl std::fmt::Debug for BuildAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuildAdmission")
            .field("pool_bytes", &self.host.rules().total)
            .field("width", &self.host.width())
            .finish()
    }
}

impl BuildAdmission {
    pub(super) fn width(&self) -> usize {
        self.host.build_width(&self.serial)
    }

    /// Every step this build ran so far was profiled.
    #[cfg(test)]
    pub(super) fn profiling(&self) -> bool {
        self.host.build_profiling(&self.serial)
    }

    pub(super) fn client(&self, wake: impl Fn() + Send + Sync + 'static) -> Client {
        let mut state = self.host.state.lock().unwrap();
        let id = state.next_id;
        state.next_id += 1;
        Client {
            host: self.host.clone(),
            serial: self.serial.clone(),
            id,
            wake: Arc::new(wake),
        }
    }
}

pub(super) struct Client {
    host: Arc<Host>,
    serial: Arc<AtomicBool>,
    id: u64,
    wake: Wake,
}

impl Client {
    fn width(&self) -> usize {
        self.host.build_width(&self.serial)
    }

    fn profiling(&self) -> bool {
        self.host.build_profiling(&self.serial)
    }

    pub(super) fn end_wait(&self, index: usize) -> Option<u64> {
        let mut state = self.host.state.lock().unwrap();
        let key = (self.id, index);
        self.host.remove_waiters(&mut state, |k| k == key);
        state
            .paused
            .remove(&key)
            .map(|d| d.total().as_millis() as u64)
    }

    /// A sibling just occupied a Cargo group or the last worker slot.
    /// Withdraw only this build's ineligible requests, including from the
    /// handover ledger. Continuously ready steps keep their queue age.
    pub(super) fn withdraw(&self, blocked: impl Fn(usize) -> bool) {
        let mut state = self.host.state.lock().unwrap();
        self.host
            .remove_waiters(&mut state, |(id, index)| id == self.id && blocked(index));
    }

    #[cfg(test)]
    pub fn admit(
        &self,
        index: usize,
        repo: &str,
        step: &Step,
        starting: usize,
    ) -> Result<Option<Permit>, HostError> {
        self.admit_ready(index, repo, step, starting, &[], self.width())
    }

    pub fn admit_ready(
        &self,
        index: usize,
        scope: &str,
        step: &Step,
        starting: usize,
        ready: &[&Step],
        width: usize,
    ) -> Result<Option<Permit>, HostError> {
        let attempted = self.host.now(monotonic);
        let mut state = self.host.state.lock().unwrap();
        self.host.follow_source(&mut state);
        let rules = self.host.rules();
        if let Some(reason) = self.host.fence.get() {
            return Err(HostError::Unreachable(reason.clone()));
        }
        if width != self.width() {
            // Fallback raced preparation. The coordinator must recheck
            // running siblings and order before requesting a serial permit.
            return Ok(None);
        }
        if width == 1 && self.host.profiles {
            // A dependency or group can make an earlier step eligible
            // after fallback. Only this step can run next for this build.
            self.host
                .remove_waiters(&mut state, |k| k.0 == self.id && k.1 != index);
        }
        let measured = match self.host.profiles {
            true => Vec::new(),
            false => (state.peaks).recent(scope, &step.name, rules.peak_runs),
        };
        let job = step.memory_per_job_mib.map(|_| step.job_bytes());
        // An estimated session step may use a smaller pool exclusively.
        // Lower its enforced limit to that same grant at dispatch.
        let exclusive =
            self.host.reserves_limit() && step.memcap_bytes() > rules.total && job.is_some();
        let reserves = match job {
            _ if !measured.is_empty() => Reserves {
                runs: measured
                    .iter()
                    .map(|&(peak, jobs)| (rules.above(peak), jobs))
                    .collect(),
                job: job.unwrap_or(0),
                // The margin may ask for more than the step can get. It then has the pool alone.
                most: step.memcap_bytes().min(rules.total),
            },
            Some(job) if exclusive => Reserves::fixed(rules.total.max(job)),
            // Without a measured run, the recipe's own estimate for its jobs, where it has one.
            Some(job) if !self.host.reserves_limit() => Reserves {
                job,
                ..Reserves::fixed(0)
            },
            _ => Reserves::fixed(rules.unmeasured(step)),
        };
        let minimum = reserves.with(1);
        let peak = match measured.iter().map(|&(peak, _)| peak).max() {
            Some(peak) => peak,
            None => job.map_or(0, |_| minimum),
        };
        // Once queued, retries already include time spent taking the lock.
        let key = (self.id, index);
        if !state.queue.iter().any(|w| w.key == key) {
            let wait = state.paused.entry(key).or_default();
            wait.before_queue = wait
                .before_queue
                .saturating_add(self.host.now(monotonic).saturating_sub(attempted));
        }
        if minimum > rules.total {
            // It cannot start, so it holds no other step back.
            self.host.remove_waiters(&mut state, |k| k == key);
            if minimum <= self.host.largest.load(Ordering::SeqCst) {
                // A figure made the pool smaller. The next change of one wakes the step.
                state.wakes.insert(self.id, self.wake.clone());
                #[cfg(feature = "integration")]
                self.host.blocked.notify_one();
                return Ok(None);
            }
            return Err(HostError::Failed(format!(
                "requests {minimum} bytes, host step budget is {} bytes",
                rules.total
            )));
        }
        let need = Need { minimum, peak };
        let permit = self.seek(&mut state, index, need, monotonic, true, |free| {
            let least = rules.min_jobs;
            // A pool that can profile sizes serial steps from idle cores too.
            let jobs = match self.host.session_jobs.filter(|_| !self.host.profiles) {
                // The recipe's check keeps `min_jobs` within the step's memory.
                Some(share) => {
                    let most = share.max(step.min_jobs.map_or(0, |n| n as usize));
                    if exclusive {
                        free.jobs(step, 1, least).min(most)
                    } else {
                        // The step's job budget, else its cap, bounds the share.
                        step.memory_jobs().map_or(most, |n| most.min(n))
                    }
                }
                None if self.profiling() => {
                    let mut bytes = free.bytes.saturating_sub(minimum);
                    let group = |s: &Step| {
                        s.cargo_group
                            .clone()
                            .unwrap_or_else(|| "default".to_owned())
                    };
                    let mut groups = std::collections::HashSet::from([group(step)]);
                    for candidate in ready {
                        if groups.len() >= starting {
                            break;
                        }
                        if candidate.memcap_bytes() <= bytes && groups.insert(group(candidate)) {
                            bytes -= candidate.memcap_bytes();
                        }
                    }
                    free.jobs(step, groups.len(), least)
                }
                None => free.jobs(step, starting, least),
            };
            reserves.within(jobs, free.bytes)
        });
        let starved = (state.queue.iter().find(|w| w.key == key)).and_then(|w| w.starved);
        if let Some(most) = starved {
            self.host.remove_waiters(&mut state, |k| k == key);
            return Err(HostError::Failed(format!(
                "requests {minimum} bytes, and with no step in the pool the host had at most {most} bytes free for {} minutes",
                REACH_WATCH.as_secs() / 60
            )));
        }
        drop(state);
        match self.host.fence.get() {
            Some(reason) => Err(HostError::Unreachable(reason.clone())),
            None => Ok(permit),
        }
    }

    #[cfg(test)]
    pub(super) fn take(&self, bytes: u64, queue: bool) -> Option<Permit> {
        self.request(
            &mut self.host.state.lock().unwrap(),
            bytes as usize,
            bytes,
            || Duration::ZERO,
            queue,
            |_| (0, bytes),
        )
    }

    #[cfg(test)]
    fn request(
        &self,
        state: &mut State,
        index: usize,
        minimum: u64,
        clock: impl Fn() -> Duration,
        queue: bool,
        size: impl FnOnce(Capacity) -> (usize, u64),
    ) -> Option<Permit> {
        let need = Need { minimum, peak: 0 };
        self.seek(state, index, need, clock, queue, size)
    }

    /// Keep one queue entry per waiting step, including siblings in a busy
    /// build. A successful backfill removes only its own entry.
    fn seek(
        &self,
        state: &mut State,
        index: usize,
        need: Need,
        clock: impl Fn() -> Duration,
        queue: bool,
        size: impl FnOnce(Capacity) -> (usize, u64),
    ) -> Option<Permit> {
        let clock = || self.host.now(&clock);
        let requested = clock();
        let key = (self.id, index);
        let before = state.protection(self.host.rules().backfill);
        let ledger = self.host.ledger.as_ref();
        let gate = ledger.map(Ledger::gate).transpose();
        let mut permit = match &gate {
            Ok(_) => self
                .reserve(state, key, need, clock(), size)
                .unwrap_or_else(|e| {
                    tracing::warn!("step admission unavailable: {e}");
                    None
                }),
            Err(e) => {
                tracing::warn!("step admission gate unavailable: {e}");
                None
            }
        };
        if let Some(grant) = &mut permit {
            let now = clock();
            grant.waited = if let Some(pos) = state.queue.iter().position(|w| w.key == key) {
                let waiter = state.queue.remove(pos).unwrap();
                state.notify();
                waiter.elapsed(now).total()
            } else {
                state
                    .paused
                    .remove(&key)
                    .unwrap_or_default()
                    .total()
                    .saturating_add(now.saturating_sub(requested))
            };
            if !state.queue.iter().any(|w| w.key.0 == self.id) {
                state.wakes.remove(&self.id);
            }
        } else {
            #[cfg(feature = "integration")]
            self.host.blocked.notify_one();
            if let Some(waiter) = state.queue.iter_mut().find(|w| w.key == key) {
                waiter.need = need;
            } else if queue {
                state.queue.push_back(Waiting {
                    key,
                    need,
                    since: requested,
                    prior: state.paused.remove(&key).unwrap_or_default(),
                    suspended_at: None,
                    watch: None,
                    starved: None,
                });
                #[cfg(test)]
                self.host.queued.notify_all();
            }
            state.wakes.insert(self.id, self.wake.clone());
        }
        if let Some(l) = ledger {
            state.waiter_dirty |= state.protection(self.host.rules().backfill) != before;
            if gate.is_ok()
                && let Err(e) = l.publish_waiter(state, self.host.rules().backfill)
            {
                tracing::warn!("step queue update: {e}");
            }
        }
        permit
    }

    /// Hold the registry lock across the sample, job sizing and publication.
    fn reserve(
        &self,
        state: &mut State,
        key: (u64, usize),
        need: Need,
        now: Duration,
        size: impl FnOnce(Capacity) -> (usize, u64),
    ) -> std::io::Result<Option<Permit>> {
        let ledger = self.host.ledger.as_ref();
        if let Some(l) = ledger
            && l.stale.load(std::sync::atomic::Ordering::SeqCst)
        {
            l.publish_state(state)?;
        }
        let rules = self.host.rules();
        let total = rules.total;
        let since = state.queue.iter().find(|w| w.key == key).map(|w| w.since);
        let (free, left) = self.host.free_in_pool(state, since, now)?;
        #[cfg(target_os = "macos")]
        if self.host.census_holds.load(Ordering::SeqCst) != 0 {
            return Ok(None);
        }
        // Where the sample is of memory that is available (Linux), it can be less than the
        // pool even when nothing runs, and a step that asks for more would wait for good
        // (hgl-ai#4528). With no step in the pool it waits for no more than comes free
        // (hgl-ai#4604), and has what is free.
        let reach = if left >= total {
            Some(state.watch(key, need, free.bytes, total, now))
        } else {
            if let Some(w) = state.queue.iter_mut().find(|w| w.key == key) {
                w.watch = None;
            }
            None
        };
        let fits =
            |n: &Need| reach.map_or(n.minimum, |reach| n.alone(reach, total / 2)) <= free.bytes;
        if !fits(&need)
            || state
                .eligible()
                .take_while(|w| w.key != key)
                .any(|w| fits(&w.need) || w.elapsed(now).queued >= rules.backfill)
        {
            return Ok(None);
        }
        // The jobs are sized by what is free, and so is the grant of a step that asked for
        // more. It may still use more than that, so it holds the whole pool: what comes
        // free while it runs is for no other step, here or in a peer.
        let (jobs, granted) = size(free);
        let exclusive = need.minimum > free.bytes;
        let (granted, bytes) = match exclusive {
            true => (granted.min(free.bytes), total),
            false => (granted, granted),
        };
        if granted > free.bytes {
            return Ok(None);
        }
        let id = state.next_id;
        state.next_id += 1;
        state.running.insert(
            id,
            Running {
                client: self.id,
                bytes,
                jobs,
                slice: None,
                profile: None,
                launched: None,
                exclusive,
            },
        );
        state.reserved += bytes;
        if let Some(l) = ledger
            && let Err(e) = l.publish_state(state)
        {
            state.running.remove(&id);
            state.reserved -= bytes;
            let _ = l.publish_state(state);
            return Err(e);
        }
        // A watchdog may have closed admission while the gate was held.
        // Roll back before returning the permit to the scheduler.
        #[cfg(target_os = "macos")]
        if self.host.census_holds.load(Ordering::SeqCst) != 0 {
            state.running.remove(&id);
            state.reserved -= bytes;
            if let Some(l) = ledger {
                l.publish_state(state)?;
            }
            return Ok(None);
        }
        Ok(Some(Permit {
            waited: Duration::ZERO,
            host: self.host.clone(),
            id,
            jobs,
            reserved: granted,
            pool: total,
            track_profile: self.profiling(),
            #[cfg(target_os = "macos")]
            census: Arc::default(),
            #[cfg(test)]
            free,
        }))
    }
}

/// Publish the kernel slice under the same registry gate as its peak.
/// Until installation other processes allow no RSS credit for this step.
#[derive(Clone, Debug)]
pub struct SliceRegistration {
    host: Weak<Host>,
    id: u64,
    #[cfg(target_os = "macos")]
    census: Arc<CensusHold>,
}

impl SliceRegistration {
    #[cfg(target_os = "macos")]
    fn pause(&self, cause: String) {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let mut state = host.state.lock().unwrap();
        if !state.running.contains_key(&self.id) {
            return;
        }
        let reason = format!(
            "step profile cleanup pending ({cause}), retrying automatically. Check access to the builder launch records"
        );
        let mut cleanup = host.cleanup.lock().unwrap();
        if cleanup.get(&self.id) != Some(&reason) {
            tracing::warn!("{reason}");
            cleanup.insert(self.id, reason);
        }
        drop(cleanup);
        let first = !state.draining;
        state.draining = true;
        // During handover the worker may be the only remaining writer.
        if let Some(ledger) = &host.ledger
            && (first || ledger.stale.load(std::sync::atomic::Ordering::SeqCst))
            && let Err(e) = ledger.gate().and_then(|_gate| ledger.publish_state(&state))
        {
            ledger
                .stale
                .store(true, std::sync::atomic::Ordering::SeqCst);
            tracing::error!("publishing step cleanup reservation: {e}");
        }
    }

    #[cfg(target_os = "macos")]
    pub fn census_lost(&self, gap: &crate::procs::macos::IncompleteCensus) {
        let host = self.host.upgrade().expect("live permit");
        // Neither the pool mutex nor the registry gate may delay KILL.
        // The prelaunch reservation already excludes peer grants.
        if !self.census.lost.swap(true, Ordering::SeqCst) {
            host.census_holds.fetch_add(1, Ordering::SeqCst);
            host.aborts.fetch_add(1, Ordering::SeqCst);
        }
        if self.census.queued.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = host
            .usage
            .send(Usage::CensusLost(self.clone(), gap.to_string()));
    }

    #[cfg(target_os = "macos")]
    fn publish_loss(&self, reason: String) {
        if let Some(host) = self.host.upgrade() {
            let why = format!("census abort: {reason}");
            self.pause(reason);
            // Off the watchdog and outside the locks: the abort count changed
            // even when the pool was already serial. Entering serial mode
            // already reported it, once.
            if !host.fall_back_for(&why, Some(self.id)) {
                host.report_mode();
            }
        }
        self.census.queued.store(false, Ordering::SeqCst);
    }

    #[cfg(target_os = "macos")]
    pub fn retire_profile(&self, removed: std::io::Result<()>) -> bool {
        if let Err(e) = removed {
            self.pause(format!("removing launch record: {e}"));
            return false;
        }
        true
    }

    #[cfg(target_os = "macos")]
    pub fn profile_failure(&self, error: &std::io::Error) -> String {
        let host = self.host.upgrade().expect("live permit");
        if error
            .get_ref()
            .is_some_and(|cause| cause.is::<crate::procs::macos::IncompleteCensus>())
        {
            return format!("retrying with serial steps: {error}");
        }
        // A hard wait failure still leaves the record for takeover.
        let reason = format!("builder step profile fenced: {error}");
        tracing::error!("{reason}");
        let mut state = host.state.lock().unwrap();
        let _ = host.fence.set(reason.clone());
        state.notify();
        reason
    }

    #[cfg(target_os = "macos")]
    pub fn profile(&self, nonce: &str, cap: u64) -> std::io::Result<()> {
        self.register(|r| {
            if cap != r.bytes {
                return Err(std::io::Error::other(
                    "profile cap differs from its reservation",
                ));
            }
            r.profile = Some(nonce.to_owned());
            Ok(())
        })
    }

    #[cfg(target_os = "macos")]
    fn register(
        &self,
        update: impl FnOnce(&mut Running) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let host = self
            .host
            .upgrade()
            .ok_or_else(|| std::io::Error::other("step pool closed"))?;
        let mut state = host.state.lock().unwrap();
        if let Some(reason) = host.fence.get() {
            return Err(std::io::Error::other(reason.clone()));
        }
        update(
            state
                .running
                .get_mut(&self.id)
                .ok_or_else(|| std::io::Error::other("released step"))?,
        )?;
        if let Some(ledger) = &host.ledger {
            let _gate = ledger.gate()?;
            ledger.publish_state(&state)?;
        }
        Ok(())
    }

    pub fn started(&self, slice: Option<String>) {
        if let Some(host) = self.host.upgrade() {
            let _ = host
                .usage
                .send(Usage::Start(self.clone(), slice, monotonic()));
        }
    }

    fn record_start(&self, slice: Option<String>, now: Duration) {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let mut state = host.state.lock().unwrap();
        let Some(running) = state.running.get_mut(&self.id) else {
            return;
        };
        running.slice = slice;
        running.launched = Some(now);
        // This is optional telemetry. Never rewrite the durable byte charge
        // here. A missing or incomplete update gets no peer RSS credit.
        if let Some(ledger) = &host.ledger
            && let Err(e) = ledger
                .gate()
                .and_then(|_gate| ledger.publish_details(&state))
        {
            ledger
                .stale
                .store(true, std::sync::atomic::Ordering::SeqCst);
            tracing::warn!("step usage update: {e}");
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let mut state = self.host.state.lock().unwrap();
        state.wakes.remove(&self.id);
        self.host.remove_waiters(&mut state, |k| k.0 == self.id);
        state.paused.retain(|(id, _), _| *id != self.id);
    }
}

pub struct Permit {
    pub(super) waited: Duration,
    host: Arc<Host>,
    id: u64,
    #[cfg(target_os = "macos")]
    census: Arc<CensusHold>,
    pub jobs: usize,
    pub(super) reserved: u64,
    /// The pool's size when it was granted.
    pool: u64,
    pub(super) track_profile: bool,
    #[cfg(test)]
    free: Capacity,
}

impl Permit {
    pub(super) fn session_limit(&self, cap: u64) -> u64 {
        if self.host.reserves_limit() {
            cap.min(self.pool)
        } else {
            cap
        }
    }

    pub fn registration(&self) -> SliceRegistration {
        SliceRegistration {
            host: Arc::downgrade(&self.host),
            id: self.id,
            #[cfg(target_os = "macos")]
            census: self.census.clone(),
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if self.census.lost.load(Ordering::SeqCst) {
            // The worker may still be queued, or unavailable. The leader
            // has been reaped, so it is safe to wait for the transition.
            self.host.fall_back("census abort");
        }
        let mut state = self.host.state.lock().unwrap();
        #[cfg(target_os = "macos")]
        if state.draining {
            let mut cleanup = self.host.cleanup.lock().unwrap();
            cleanup.remove(&self.id);
            state.draining = !cleanup.is_empty();
        }
        state.release(self.id, &self.host);
        // Released and unheld in one section under the state lock, so a probe never
        // sees the hold gone while a late census loss can still find the step.
        #[cfg(target_os = "macos")]
        if self.census.lost.load(Ordering::SeqCst) {
            self.host.census_holds.fetch_sub(1, Ordering::SeqCst);
        }
        if let Some(ledger) = &self.host.ledger {
            // A release that is not written leaves the file saying more than this pool
            // holds (or nothing a reader can parse): the other pools admit less, never
            // more, until this pool's next reservation rewrites it.
            let written = ledger.gate().and_then(|_gate| {
                // A failed waiter update stays dirty. The outgoing heartbeat
                // may already have stopped, so always publish the release.
                let waiter = ledger.publish_waiter(&mut state, self.host.rules().backfill);
                let charge = ledger.publish_state(&state);
                if let Err(e) = waiter {
                    tracing::warn!("step queue update: {e}");
                }
                charge
            });
            if let Err(e) = written {
                ledger
                    .stale
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                tracing::warn!("step pool ledger {}: {e}", ledger.dir.display());
            }
        }
    }
}

/// Prefix of a pool's ledger file in the lane's run registry (`<logs>.live`), beside the
/// run files, whose names are build ids.
const LEDGER_PREFIX: &str = ".pool.";
/// The registry's gate, shared with its job-directory updates.
const LEDGER_GATE: &str = ".gate";

/// The step reservations of one pool, published beside those of the lane's other builder
/// processes on this host (hgl-ai#1530). Each pool holds `<dir>/.pool.<pid>.<n>` with
/// `flock` and writes its reserved bytes there; a pool counts what the other held files
/// say. A file nobody holds was left by a process that is gone, and is removed. A process
/// without a ledger (no pool, or older than this) is not counted.
///
/// It fails closed: every check and every write is made under the registry's gate, and a
/// gate, directory, entry, read or parse error, or a held file that does not hold a
/// number, admits nothing. A reservation counts only once it is written.
///
/// A record is the count in decimal digits and a newline, the last byte written: a write
/// that stopped part way leaves a prefix without it, which no reader counts (hgl-ai#1530
/// r24), never a smaller number.
pub(crate) struct Ledger {
    dir: std::path::PathBuf,
    path: std::path::PathBuf,
    own: crate::lock::FileLock,
    /// The last write of this pool's count failed: its record may be torn or say more than
    /// it holds. The next reservation rewrites it first (hgl-ai#1530 r23).
    stale: std::sync::atomic::AtomicBool,
    /// Scripted write failures: each rewrite writes only the first byte of the record
    /// and then fails, as a full disk can part way.
    #[cfg(test)]
    fail_writes: std::sync::atomic::AtomicBool,
}

/// A pool's ledger record: its reserved bytes in decimal and a newline.
fn record(reserved: u64) -> Vec<u8> {
    format!("{reserved}\n").into_bytes()
}

/// The count a whole record holds; `None` for anything else, a write's prefix included.
fn parse_count(text: &str) -> Option<u64> {
    let digits = text.strip_suffix('\n')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

// Old peers must still find exactly one decimal record. A separate file
// outside their prefix describes how much of it is already resident.
fn waiter(path: &std::path::Path) -> std::path::PathBuf {
    path.with_file_name(format!(
        ".wait{}",
        path.file_name().unwrap().to_string_lossy()
    ))
}

// Older builders write a compact JSON pair and accept leading whitespace.
// A leading newline means this writer also requires the supplemental file.
const WITH_DEADLINES: &[u8] = b"\n";

fn deadlines(path: &std::path::Path) -> std::path::PathBuf {
    path.with_file_name(format!(
        ".deadlines{}",
        path.file_name().unwrap().to_string_lossy()
    ))
}

fn remove_if_present(path: std::path::PathBuf) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn details(path: &std::path::Path) -> std::path::PathBuf {
    path.with_file_name(format!(
        ".usage{}",
        path.file_name().unwrap().to_string_lossy()
    ))
}

#[derive(Default)]
struct Peers {
    blocked: bool,
    #[cfg(target_os = "macos")]
    draining: bool,
    #[cfg(target_os = "macos")]
    unmapped_full_hold: bool,
    #[cfg(target_os = "macos")]
    missing_details: std::collections::BTreeSet<u32>,
}

impl Ledger {
    pub(crate) fn open(dir: &std::path::Path) -> std::io::Result<Ledger> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("{LEDGER_PREFIX}{}.{n}", std::process::id()));
        // Made, locked and written under the gate: no other pool reads it before it
        // holds a number, or takes it for stale before it is locked.
        let _gate = crate::lock::FileLock::lock(&dir.join(LEDGER_GATE))?;
        let own = crate::lock::FileLock::try_lock(&path)?
            .filter(|l| l.is_at(&path))
            .ok_or_else(|| {
                std::io::Error::other(format!("{} is held by another pool", path.display()))
            })?;
        own.rewrite(&record(0))?;
        let _ = std::fs::remove_file(details(&path));
        let _ = std::fs::remove_file(waiter(&path));
        let _ = std::fs::remove_file(deadlines(&path));
        Ok(Ledger {
            dir: dir.to_path_buf(),
            path,
            own,
            stale: Default::default(),
            #[cfg(test)]
            fail_writes: Default::default(),
        })
    }

    /// Order a check and its reservation against the other pools'.
    fn gate(&self) -> std::io::Result<crate::lock::FileLock> {
        crate::lock::FileLock::lock(&self.dir.join(LEDGER_GATE))
    }

    fn publish_waiter(&self, state: &mut State, bound: Duration) -> std::io::Result<()> {
        if !state.waiter_dirty {
            return Ok(());
        }
        let path = waiter(&self.path);
        if let Some(protection) = state.protection(bound) {
            if protection.earlier.is_empty() {
                std::fs::write(path, serde_json::to_vec(&protection.head)?)?;
                remove_if_present(deadlines(&self.path))?;
            } else {
                // Invalidate the old pair first. Until the final ']' both
                // generations of reader fail closed, including on a retry.
                use std::io::Write;
                let mut head = std::fs::File::create(path)?;
                head.write_all(WITH_DEADLINES)?;
                std::fs::write(deadlines(&self.path), serde_json::to_vec(&protection)?)?;
                head.write_all(&serde_json::to_vec(&protection.head)?)?;
            }
        } else {
            remove_if_present(path)?;
            remove_if_present(deadlines(&self.path))?;
        }
        state.waiter_dirty = false;
        Ok(())
    }

    fn publish_state(&self, state: &State) -> std::io::Result<()> {
        // Publish under the gate. Missing or torn details fall back to the
        // full decimal charge, as with an older writer.
        self.publish(state.charge())?;
        self.publish_details(state).inspect_err(|_| {
            self.stale.store(true, std::sync::atomic::Ordering::SeqCst);
        })
    }

    fn publish_details(&self, state: &State) -> std::io::Result<()> {
        let mut entries: Vec<_> = state.running.values().collect();
        // Preserve each real profile's exact cap for takeover checks.
        let remainder;
        let charge = state.charge();
        if charge > state.reserved {
            remainder = Running {
                client: 0,
                bytes: charge - state.reserved,
                jobs: 0,
                slice: None,
                profile: None,
                launched: None,
                exclusive: false,
            };
            entries.push(&remainder);
        }
        std::fs::write(details(&self.path), serde_json::to_vec(&entries)?)
    }

    /// Write this pool's reserved bytes. Call it under the gate.
    fn publish(&self, reserved: u64) -> std::io::Result<()> {
        let written = self.write(reserved);
        self.stale
            .store(written.is_err(), std::sync::atomic::Ordering::SeqCst);
        written
    }

    fn write(&self, reserved: u64) -> std::io::Result<()> {
        #[cfg(test)]
        if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
            self.own.rewrite(&record(reserved)[..1])?;
            return Err(std::io::Error::other("scripted write failure"));
        }
        self.own.rewrite(&record(reserved))
    }

    /// Append peer charges and check for an older protected waiter.
    fn peers(
        &self,
        running: &mut Vec<Running>,
        since: Option<Duration>,
        now: Duration,
    ) -> std::io::Result<Peers> {
        let mut peers = Peers::default();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            if path == self.path
                || !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(LEDGER_PREFIX)
            {
                continue;
            }
            if let Some(stale) = crate::lock::FileLock::try_lock_existing(&path)? {
                if stale.is_at(&path) {
                    std::fs::remove_file(&path)?;
                    let _ = std::fs::remove_file(details(&path));
                    let _ = std::fs::remove_file(waiter(&path));
                    let _ = std::fs::remove_file(deadlines(&path));
                }
                continue;
            }
            let held = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                // Removed since it was listed: by its pool, which is gone and holds
                // nothing, or by another reader as stale.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let bytes = parse_count(&held).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "{} holds {:?}, not a byte count",
                        path.display(),
                        held.chars().take(32).collect::<String>()
                    ),
                )
            })?;
            #[cfg(target_os = "macos")]
            {
                // The decimal hold survives a torn usage update.
                peers.draining |= bytes == u64::MAX;
            }
            match std::fs::read(waiter(&path)) {
                Ok(data) => {
                    let head: Deadline = serde_json::from_slice(&data)?;
                    // A consistent tie-break prevents two equally old heads
                    // from waiting on one another during handover.
                    let blocks = |(start, deadline): Deadline| {
                        now >= deadline
                            && since.is_none_or(|ours| (start, &path) < (ours, &self.path))
                    };
                    peers.blocked |= blocks(head);
                    // A legacy owner reusing the path leaves any torn
                    // supplement behind. Only a marked head claims it.
                    if data.starts_with(WITH_DEADLINES) {
                        let extra: Protection =
                            serde_json::from_slice(&std::fs::read(deadlines(&path))?)?;
                        if extra.head != head {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "waiter and supplemental deadlines disagree",
                            ));
                        }
                        peers.blocked |= extra.earlier.into_iter().any(blocks);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            let entries = std::fs::read(details(&path))
                .ok()
                .and_then(|data| serde_json::from_slice::<Vec<Running>>(&data).ok())
                .filter(|rows| {
                    rows.iter().try_fold(0u64, |n, r| n.checked_add(r.bytes)) == Some(bytes)
                });
            if let Some(entries) = entries {
                running.extend(entries);
            } else {
                #[cfg(target_os = "macos")]
                {
                    // The same live ledger must have both the full byte
                    // reservation and the missing profile mappings.
                    peers.unmapped_full_hold |= bytes >= MAX_POOL_BYTES;
                }
                #[cfg(target_os = "macos")]
                if let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_prefix(LEDGER_PREFIX))
                    .and_then(|name| name.split_once('.'))
                    .and_then(|(pid, _)| pid.parse::<u32>().ok())
                {
                    peers.missing_details.insert(pid);
                }
                running.push(Running {
                    client: 0,
                    bytes,
                    jobs: 0,
                    slice: None,
                    profile: None,
                    launched: None,
                    exclusive: false,
                });
            }
        }
        Ok(peers)
    }
}

impl Drop for Ledger {
    fn drop(&mut self) {
        if self.own.is_at(&self.path) {
            let _ = std::fs::remove_file(details(&self.path));
            let _ = std::fs::remove_file(waiter(&self.path));
            let _ = std::fs::remove_file(deadlines(&self.path));
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(fields: &str) -> Step {
        crate::Recipe::parse(&format!(
            "repo='demo'\n[[step]]\nname='compile'\nrun='true'\nmemcap_gb=40\n{fields}"
        ))
        .unwrap()
        .steps
        .remove(0)
    }

    #[test]
    fn expected_peak_is_reserved_before_spawn_in_both_pools() {
        let dir = tempfile::tempdir().unwrap();
        let pool = || {
            Host::with_ledger(
                32 << 30,
                || {
                    Ok(Capacity {
                        since: None,
                        bytes: 32 << 30,
                        cores: 32,
                    })
                },
                true,
                Some(Ledger::open(dir.path()).unwrap()),
            )
        };
        let (host, peer) = (pool(), pool());
        let a = host.build().client(|| {});
        let b = peer.build().client(|| {});
        let step = step("memory_per_job_mib=1024\njob_budget_mib=24576");
        let first = a.admit(0, "demo", &step, 2).unwrap().unwrap();
        assert_eq!(first.jobs, 16);
        let second = b.admit(0, "demo", &step, 1).unwrap().unwrap();
        assert_eq!(second.jobs, 16);
        assert!(a.admit(1, "demo", &step, 1).unwrap().is_none());
        assert_eq!(host.state.lock().unwrap().reserved, 16 << 30);
        assert_eq!(peer.state.lock().unwrap().reserved, 16 << 30);
        drop((first, second));
        let mut passed = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
        (passed.peak_bytes, passed.jobs) = (Some(20 << 30), Some(16));
        host.record("demo", "run", &passed);
        let large = a.admit(1, "demo", &step, 2).unwrap().unwrap();
        assert_eq!(host.state.lock().unwrap().reserved, 22 << 30);
        assert!(b.take(11 << 30, false).is_none());
        drop(large);
        assert!(b.take(32 << 30, false).is_some());
    }

    /// hgl-ai#4528: on Linux what is free (MemAvailable less the reserve) is below
    /// the pool even when no step runs, so a step that asks for all of the pool
    /// never started.
    #[test]
    fn a_step_that_asks_for_the_whole_pool_has_what_is_free_when_it_is_alone() {
        let host = Host::with_ledger(
            32 << 30,
            || {
                Ok(Capacity {
                    since: None,
                    bytes: 30 << 30,
                    cores: 32,
                })
            },
            true,
            None,
        );
        let a = host.build().client(|| {});
        let step = step("memory_per_job_mib=1024");
        // A peak above the pool, with its margin, asks for the pool.
        let mut passed = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
        (passed.peak_bytes, passed.jobs) = (Some(40 << 30), Some(16));
        host.record("demo", "run", &passed);
        // It waits for the steps that hold some of the pool ...
        let small = a.take(1 << 30, false).unwrap();
        assert!(a.admit(1, "demo", &step, 1).unwrap().is_none());
        drop(small);
        // ... and then has what is free, and the pool to itself.
        let whole = a.admit(1, "demo", &step, 1).unwrap().unwrap();
        assert_eq!(whole.reserved, 30 << 30);
        assert_eq!(host.state.lock().unwrap().reserved, 32 << 30);
        // Its 16 jobs asked for 44 GiB, so 30 GiB are for 10.
        assert_eq!(whole.jobs, 10);
        assert!(a.take(1 << 30, false).is_none());
        drop(whole);
        assert_eq!(host.state.lock().unwrap().reserved, 0);
        assert!(a.take(1 << 30, false).is_some());
    }

    /// A pool of `total` GiB on a scripted clock, and what is free on its host, in GiB.
    fn sampled(total: u64) -> (Arc<Host>, impl Fn(u64), impl Fn(u64)) {
        use std::sync::atomic::AtomicU64;
        let gib = Arc::new(AtomicU64::new(total));
        let read = gib.clone();
        let sample = move || {
            Ok(Capacity {
                since: None,
                bytes: read.load(Ordering::SeqCst) << 30,
                cores: 32,
            })
        };
        let mut host = Host::with_ledger(total << 30, sample, true, None);
        let at = host.script_clock();
        (host, at, move |n| gib.store(n, Ordering::SeqCst))
    }

    /// hgl-ai#4604: memory that others use now comes free again, so the step waits for it.
    #[test]
    fn a_whole_pool_step_waits_while_the_hosts_memory_is_in_use() {
        let (host, at, free) = sampled(32);
        let a = host.build().client(|| {});
        let step = step("memory_per_job_mib=1024");
        let mut passed = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
        (passed.peak_bytes, passed.jobs) = (Some(30 << 30), Some(16));
        host.record("demo", "run", &passed);
        for (second, gib) in [(0, 1), (1, 1), (600, 20), (601, 27)] {
            at(second);
            free(gib);
            assert!(a.admit(0, "demo", &step, 1).unwrap().is_none(), "{gib}");
        }
        free(31);
        let held = a.admit(0, "demo", &step, 1).unwrap().unwrap();
        assert_eq!((held.jobs, held.reserved), (15, 31 << 30));
    }

    /// hgl-ai#4604: 100 GiB are less than the pool, and more than is ever free.
    #[test]
    fn a_step_just_below_the_pool_starts_when_it_is_alone() {
        let (host, _at, free) = sampled(104);
        free(98);
        let a = host.build().client(|| {});
        let mut large = step("");
        large.memcap_gb = Some(100);
        let mut passed = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
        passed.peak_bytes = Some(95 << 30);
        host.record("demo", "run", &passed);
        let small = a.take(1 << 30, false).unwrap();
        assert!(a.admit(1, "demo", &large, 1).unwrap().is_none());
        drop(small);
        let held = a.admit(1, "demo", &large, 1).unwrap().unwrap();
        assert_eq!(held.reserved, 98 << 30);
    }

    /// hgl-ai#4604: a pool set too high for its host still runs its largest steps, once
    /// a watch without a break showed what comes free.
    #[test]
    fn what_comes_free_is_learnt_from_a_watch_of_the_empty_pool() {
        let (host, at, free) = sampled(32);
        let a = host.build().client(|| {});
        let ask = || a.take(32 << 30, true).map(|p| p.reserved >> 30);
        let watch = REACH_WATCH.as_secs();
        free(20);
        // The first request joins the line, and the second begins the watch.
        assert_eq!((ask(), ask()), (None, None));
        at(watch - 1);
        assert_eq!(ask(), None);
        // A step in the pool ends the watch.
        let peer = Running {
            client: 0,
            bytes: 1 << 30,
            jobs: 1,
            slice: None,
            profile: None,
            launched: None,
            exclusive: false,
        };
        host.state.lock().unwrap().running.insert(99, peer);
        assert_eq!(ask(), None);
        host.state.lock().unwrap().running.remove(&99);
        at(watch);
        assert_eq!(ask(), None);
        at(2 * watch - 1);
        assert_eq!(ask(), None);
        at(2 * watch);
        assert_eq!(ask(), Some(20));
        // It is known from then on, and only a step near it goes at once.
        free(17);
        assert_eq!(ask(), None);
        free(18);
        assert_eq!(ask(), Some(18));
        // More that comes free counts at once.
        free(32);
        assert_eq!(ask(), Some(32));
    }

    fn measured(host: &Host, peak: u64, jobs: usize) {
        let mut passed = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
        (passed.peak_bytes, passed.jobs) = (Some(peak << 30), Some(jobs));
        host.record("demo", "run", &passed);
    }

    /// Fewer jobs do not make a peak of one job smaller, so the step waits for it until a
    /// watch showed that it does not come free.
    #[test]
    fn a_step_waits_for_its_measured_peak_while_that_may_come_free() {
        let (host, at, free) = sampled(32);
        measured(&host, 31, 1);
        let a = host.build().client(|| {});
        let step = step("memory_per_job_mib=1024");
        let ask = || {
            let permit = a.admit(0, "demo", &step, 1).unwrap();
            permit.map(|p| (p.jobs, p.reserved >> 30))
        };
        free(28);
        assert_eq!((ask(), ask()), (None, None));
        free(30);
        assert_eq!(ask(), None);
        free(31);
        assert_eq!(ask(), Some((1, 31)));
        free(28);
        assert_eq!((ask(), ask()), (None, None));
        at(REACH_WATCH.as_secs());
        assert_eq!(ask(), Some((1, 28)));
    }

    /// Each watch of a nearly full host ends in a result, and the line goes on.
    #[test]
    fn a_step_does_not_run_where_less_than_half_of_the_pool_comes_free() {
        let (host, at, free) = sampled(32);
        measured(&host, 30, 1);
        let (a, b) = (host.build().client(|| {}), host.build().client(|| {}));
        let step = step("memory_per_job_mib=1024");
        let watch = REACH_WATCH.as_secs();
        // 15 GiB are more than seven eighths of half of the pool. The last round shows
        // that the one before left nothing behind that lets the next request start.
        for (round, gib) in (0..).zip([13, 15, 15]) {
            free(gib);
            at(round * watch);
            for _ in 0..2 {
                assert!(a.admit(0, "demo", &step, 1).unwrap().is_none());
            }
            at((round + 1) * watch - 1);
            assert!(a.admit(0, "demo", &step, 1).unwrap().is_none());
            assert!(b.take(1 << 30, false).is_none());
            at((round + 1) * watch);
            let Err(HostError::Failed(why)) = a.admit(0, "demo", &step, 1) else {
                panic!("round {round} has no result");
            };
            assert!(why.contains("for 30 minutes"), "{why}");
            assert!(a.end_wait(0).is_some());
            assert!(b.take(1 << 30, false).is_some());
        }
    }

    /// A step that had room, and only waited for its turn, is not refused.
    #[test]
    fn a_step_that_fits_but_waits_in_line_is_not_refused() {
        let (host, at, free) = sampled(32);
        measured(&host, 30, 1);
        let (a, b) = (host.build().client(|| {}), host.build().client(|| {}));
        let large = step("memory_per_job_mib=1024");
        let mut small = step("");
        small.memcap_gb = Some(12);
        let next = || b.admit(0, "other", &small, 1).unwrap();
        free(13);
        assert!(a.admit(0, "demo", &large, 1).unwrap().is_none());
        // The large one is past the backfill bound, so the small one stands behind it.
        at(120);
        assert!(next().is_none());
        assert!(next().is_none());
        free(10);
        at(120 + REACH_WATCH.as_secs());
        assert!(next().is_none());
        // Once the large one has left the line, it has its turn.
        drop(a);
        free(13);
        assert_eq!(next().unwrap().reserved, 12 << 30);
        // Without room in a whole watch it is refused too.
        free(10);
        assert!(next().is_none());
        assert!(next().is_none());
        at(120 + 2 * REACH_WATCH.as_secs());
        assert!(b.admit(0, "other", &small, 1).is_err());
    }

    /// The figures are read again at each request, also at the one that ends a watch.
    #[test]
    fn a_watch_ends_with_what_the_step_asks_for_then() {
        let (mut host, at, free) = sampled(32);
        let gib = Arc::new(AtomicU64::new(32));
        let read = gib.clone();
        host.follow(move || Rules {
            unmeasured: read.load(Ordering::SeqCst) << 30,
            ..Rules::of(32 << 30)
        });
        let a = host.build().client(|| {});
        let mut plain = step("");
        plain.memcap_gb = None;
        let ask = || a.admit(0, "demo", &plain, 1).unwrap();
        free(13);
        assert!(ask().is_none());
        assert!(ask().is_none());
        free(10);
        gib.store(12, Ordering::SeqCst);
        at(REACH_WATCH.as_secs());
        // 13 GiB were free, which is enough for the 12 that it asks for now.
        assert!(ask().is_none());
        free(13);
        assert_eq!(ask().unwrap().reserved, 12 << 30);
    }

    type Change<'a> = &'a dyn Fn(&mut Rules);

    /// A pool of `gib` whose figures the test changes, as the rules document does.
    fn adjustable(gib: u64) -> (Arc<Host>, impl Fn(Change)) {
        let sample = |rules: &Rules| {
            Ok(Capacity {
                since: None,
                bytes: rules.total,
                cores: 16,
            })
        };
        let rules = Rules::of(gib << 30);
        let mut host = Host::with_rules(rules, sample, true, None);
        let set = Arc::new(Mutex::new(rules));
        let read = set.clone();
        host.follow(move || *read.lock().unwrap());
        let pool = host.clone();
        (host, move |change: Change| {
            change(&mut set.lock().unwrap());
            pool.reread();
        })
    }

    /// hgl-ai#3191, as the builder: the pool may grow again, so the step has no result yet.
    #[test]
    fn a_step_larger_than_a_lowered_pool_waits_for_a_larger_one_and_holds_nothing_back() {
        let (host, set) = adjustable(48);
        let woken = Arc::new(AtomicUsize::new(0));
        let count = woken.clone();
        let large = host.build().client(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let other = host.build().client(|| {});
        // It asks for its cap, 40 GiB, and first waits in line.
        let step = step("");
        let busy = other.take(16 << 30, false).unwrap();
        assert!(large.admit(0, "demo", &step, 1).unwrap().is_none());
        set(&|r| r.total = 36 << 30);
        assert_eq!(woken.load(Ordering::SeqCst), 1);
        assert!(large.admit(0, "demo", &step, 1).unwrap().is_none());
        assert_eq!(busy.reserved, 16 << 30, "a running step keeps its grant");
        drop(busy);
        assert!(host.state.lock().unwrap().queue.is_empty());
        drop(other.take(36 << 30, false).expect("nothing is held back"));
        assert!(large.admit(0, "demo", &step, 1).unwrap().is_none());
        // Nothing changed, so nobody is woken.
        let before = woken.load(Ordering::SeqCst);
        set(&|_| {});
        assert_eq!(woken.load(Ordering::SeqCst), before);
        set(&|r| r.total = 48 << 30);
        assert_eq!(woken.load(Ordering::SeqCst), before + 1);
        assert!(large.admit(0, "demo", &step, 1).unwrap().is_some());
        // A pool that was never large enough refuses it, as before.
        let (small, _) = adjustable(36);
        let refused = small.build().client(|| {}).admit(0, "demo", &step, 1);
        assert!(matches!(refused, Err(HostError::Failed(_))));
    }

    /// The host file's pool, before the rules document lowered it, was offered to no step.
    #[test]
    fn a_pool_that_never_took_steps_holds_none_back() {
        let (host, set) = adjustable(48);
        set(&|r| r.total = 36 << 30);
        host.open();
        let client = host.build().client(|| {});
        let refused = client.admit(0, "demo", &step(""), 1);
        assert!(matches!(refused, Err(HostError::Failed(_))));
        set(&|r| r.total = 48 << 30);
        set(&|r| r.total = 36 << 30);
        assert!(client.admit(0, "demo", &step(""), 1).unwrap().is_none());
    }

    #[test]
    fn a_reduced_grant_keeps_the_pool_when_that_grows() {
        let (mut host, _at, free) = sampled(32);
        let total = Arc::new(AtomicU64::new(32));
        let read = total.clone();
        host.follow(move || Rules::of(read.load(Ordering::SeqCst) << 30));
        measured(&host, 40, 16);
        let (a, b) = (host.build().client(|| {}), host.build().client(|| {}));
        free(28);
        let step = step("memory_per_job_mib=1024");
        let held = a.admit(0, "demo", &step, 1).unwrap().unwrap();
        assert_eq!(held.reserved, 28 << 30);
        total.store(64, Ordering::SeqCst);
        free(60);
        host.reread();
        assert!(b.take(1, false).is_none());
        drop(held);
        assert!(b.take(1, false).is_some());
    }

    /// What came free of a smaller pool says nothing of a larger one.
    #[test]
    fn a_larger_pool_is_watched_anew() {
        let (host, set) = adjustable(32);
        let a = host.build().client(|| {});
        assert!(a.take(32 << 30, true).is_some());
        assert_eq!(host.state.lock().unwrap().reach, Some(32 << 30));
        set(&|r| r.total = 64 << 30);
        assert_eq!(host.state.lock().unwrap().reach, None);
        assert!(a.take(64 << 30, true).is_some());
    }

    #[test]
    fn a_changed_backfill_bound_applies_to_a_step_that_waits_already() {
        let bound = Arc::new(AtomicU64::new(120));
        let read = bound.clone();
        let mut host = Host::new(100, 16, true);
        host.follow(move || Rules {
            backfill: match read.load(Ordering::SeqCst) {
                0 => Duration::MAX,
                seconds => Duration::from_secs(seconds),
            },
            ..Rules::of(100)
        });
        let time = host.script_clock();
        let (a, b) = (host.build().client(|| {}), host.build().client(|| {}));
        let _busy = a.take(60, false).unwrap();
        assert!(a.take(70, true).is_none());
        time(130);
        assert!(b.take(10, false).is_none(), "past the bound none passes it");
        // 0: always.
        for (seconds, passes) in [(0, true), (200, true), (90, false)] {
            bound.store(seconds, Ordering::SeqCst);
            host.reread();
            assert_eq!(b.take(10, false).is_some(), passes, "{seconds}");
        }
    }

    /// What comes free beside a step that got less than it asked for is still its own.
    #[test]
    fn a_reduced_grant_keeps_the_pool_when_more_comes_free() {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, _at, free) = sampled(32);
        // The next builder may have a larger pool.
        let mut peer = Host::new(32 << 30, 32, true);
        let mut larger = Host::new(64 << 30, 32, true);
        for pool in [&mut host, &mut peer, &mut larger] {
            let ledger = Ledger::open(dir.path()).unwrap();
            Arc::get_mut(pool).unwrap().ledger = Some(ledger);
        }
        measured(&host, 40, 16);
        let (a, b) = (host.build().client(|| {}), host.build().client(|| {}));
        let others = [&peer, &larger].map(|p| p.build().client(|| {}));
        free(28);
        let step = step("memory_per_job_mib=1024");
        let held = a.admit(0, "demo", &step, 1).unwrap().unwrap();
        assert_eq!(held.reserved, 28 << 30);
        free(32);
        assert!(b.take(1, false).is_none());
        assert!(others.iter().all(|o| o.take(1, false).is_none()));
        drop(held);
        assert!(b.take(1, false).is_some());
        assert!(others.iter().all(|o| o.take(1, false).is_some()));
    }

    #[test]
    fn peer_rss_offsets_growth_only_and_old_ledgers_remain_conservative() {
        let dir = tempfile::tempdir().unwrap();
        let outgoing = shared_pool(dir.path());
        let mut incoming = Host::with_ledger(
            100,
            || {
                Ok(Capacity {
                    since: None,
                    bytes: 50,
                    cores: 16,
                })
            },
            true,
            Some(Ledger::open(dir.path()).unwrap()),
        );
        Arc::get_mut(&mut incoming).unwrap().rss = |name| (name == "resident").then_some(60);
        let old = outgoing.build().client(|| {});
        let new = incoming.build().client(|| {});
        let held = old.take(60, false).unwrap();
        assert!(new.take(1, false).is_none());
        held.registration()
            .record_start(Some("resident".into()), Duration::ZERO);
        assert!(new.take(40, false).is_some());
        assert!(new.take(41, false).is_none());
        let path = &outgoing.ledger.as_ref().unwrap().path;
        assert_eq!(std::fs::read_to_string(path).unwrap(), "60\n");
        std::fs::remove_file(details(path)).unwrap();
        assert!(new.take(1, false).is_none());
    }

    #[test]
    fn backfill_stops_at_the_age_bound_including_siblings() {
        let host = Host::new(100, 16, true);
        let a = host.build().client(|| {});
        let b = host.build().client(|| {});
        let first = a.take(60, false).unwrap();
        let ask = |client: &Client, index, bytes, seconds| {
            client.request(
                &mut host.state.lock().unwrap(),
                index,
                bytes,
                || Duration::from_secs(seconds),
                true,
                |_| (1, bytes),
            )
        };
        assert!(ask(&a, 1, 70, 1).is_none());
        assert!(ask(&a, 2, 10, 120).is_some());
        assert!(ask(&b, 0, 5, 121).is_none());
        assert!(ask(&a, 3, 5, 122).is_none());
        drop(first);
        let head = ask(&a, 1, 70, 123).unwrap();
        assert!(ask(&b, 0, 5, 124).is_some());
        drop(head);
    }

    #[test]
    fn fallback_preserves_backfill_age_and_order_across_clients() {
        let host = Host::new(100, 16, false);
        let build = host.build().client(|| {});
        let sdk = host.build().client(|| {});
        let small = host.build().client(|| {});
        let busy = small.take(60, false).unwrap();
        let ask = |client: &Client, index, bytes, seconds| {
            client.request(
                &mut host.state.lock().unwrap(),
                index,
                bytes,
                || Duration::from_secs(seconds),
                true,
                |_| (1, bytes),
            )
        };
        assert!(ask(&build, 4, 80, 1).is_none());
        assert!(ask(&sdk, 0, 75, 2).is_none());
        assert!(ask(&build, 2, 70, 3).is_none());
        host.fall_back("test");
        let queue = host
            .state
            .lock()
            .unwrap()
            .queue
            .iter()
            .map(|w| (w.key, w.since.as_secs()))
            .collect::<Vec<_>>();
        assert_eq!(queue, [((sdk.id, 0), 2), ((build.id, 2), 3)]);
        assert!(ask(&small, 0, 5, 130).is_none());
        drop(busy);
        assert!(ask(&sdk, 0, 75, 131).is_some());
        assert!(ask(&build, 2, 70, 132).is_some());
    }

    #[test]
    fn fallback_suspends_a_sibling_until_its_clients_last_permit_drops() {
        let dir = tempfile::tempdir().unwrap();
        let host = shared_pool(dir.path());
        let incoming = shared_pool(dir.path());
        let build = host.build().client(|| {});
        let other = host.build().client(|| {});
        let sdk = host.build().client(|| {});
        let peer = incoming.build().client(|| {});
        let ask = |c: &Client, bytes: u64, sec| {
            c.request(
                &mut c.host.state.lock().unwrap(),
                bytes as usize,
                bytes,
                || Duration::from_secs(sec),
                true,
                |_| (1, bytes),
            )
        };
        let first = ask(&build, 10, 0).unwrap();
        let last = ask(&build, 20, 0).unwrap();
        let lost = ask(&other, 50, 0).unwrap();
        assert!(ask(&build, 40, 1).is_none());
        host.fall_back("test");
        assert!(ask(&sdk, 10, 121).is_some());
        drop(lost);
        assert!(ask(&sdk, 10, 122).is_some());
        drop(first);
        assert!(ask(&other, 10, 130).is_some());
        assert!(ask(&peer, 10, 130).is_some());
        assert!(ask(&sdk, 90, 130).is_none());

        drop(last);
        assert!(ask(&peer, 10, 131).is_none());
        assert!(ask(&sdk, 90, 131).is_none());
        assert!(ask(&build, 40, 132).is_some());
        assert!(ask(&sdk, 90, 133).is_some());
        assert!(ask(&peer, 10, 134).is_some());
    }

    #[test]
    fn a_profile_grant_counts_against_the_same_idle_reading_before_launch() {
        let dir = tempfile::tempdir().unwrap();
        let pool = || {
            let mut pool = Host::with_ledger(
                80 << 30,
                || {
                    Ok(Capacity {
                        since: None,
                        bytes: 80 << 30,
                        cores: 12,
                    })
                },
                false,
                Some(Ledger::open(dir.path()).unwrap()),
            );
            let host = Arc::get_mut(&mut pool).unwrap();
            host.session_jobs = Some(3);
            host.profiles = true;
            pool
        };
        let (a, b) = (pool(), pool());
        let first = a.build().client(|| {});
        let next = b.build().client(|| {});
        let step = step("memory_per_job_mib=512\njob_budget_mib=4096");
        let grant = first.admit(0, "demo", &step, 1).unwrap().unwrap();
        assert_eq!(grant.jobs, 8);
        // No PID yet. Both registries must still see the entire grant.
        for client in [&next, &first] {
            let second = client.admit(1, "demo", &step, 1).unwrap().unwrap();
            assert_eq!(second.jobs, 4);
            assert_eq!(second.free.bytes, 40 << 30);
        }
        drop(grant);
        assert_eq!(next.admit(1, "demo", &step, 1).unwrap().unwrap().jobs, 8);
    }

    /// The reservation follows the granted jobs, and never passes free memory.
    /// The recipe's `min_jobs` wins over the host's setting.
    #[test]
    fn min_jobs_reserves_what_it_grants_and_stays_inside_free_memory() {
        let fields = "memory_per_job_mib=512\njob_budget_mib=6144";
        let plain = step(fields);
        let long = step(&format!("{fields}\nmin_jobs=8"));
        for (step, least, gib, jobs, reserved) in [
            (&long, 2, 64, 8, 4 << 30),
            (&long, 2, 3, 6, 3 << 30),
            (&long, 5, 64, 8, 4 << 30),
            (&plain, 2, 64, 2, 1 << 30),
            (&plain, 5, 64, 5, 5 << 29),
        ] {
            let mut pool = Host::with_ledger(
                64 << 30,
                move || {
                    Ok(Capacity {
                        since: None,
                        bytes: gib << 30,
                        cores: 0,
                    })
                },
                true,
                None,
            );
            let host = Arc::get_mut(&mut pool).unwrap();
            host.rules.get_mut().unwrap().min_jobs = least;
            let grant = pool
                .build()
                .client(|| {})
                .admit(0, "demo", step, 8)
                .unwrap()
                .unwrap();
            assert_eq!(grant.jobs, jobs);
            assert_eq!(pool.state.lock().unwrap().reserved, reserved);
        }
    }

    #[test]
    fn serial_fallback_rechecks_stale_dispatch_and_sizes_jobs_from_idle_cores() {
        let mut host = Host::new(80 << 30, 12, false);
        let pool = Arc::get_mut(&mut host).unwrap();
        pool.profiles = true;
        pool.session_jobs = Some(3);
        let policy = host.build();
        let client = policy.client(|| {});
        let width = policy.width();
        let step = step("memory_per_job_mib=512\njob_budget_mib=4096");
        let running = client.admit(0, "demo", &step, 1).unwrap().unwrap();
        host.fall_back("test");
        assert!(running.track_profile);
        assert!(
            client
                .admit_ready(1, "demo", &step, 1, &[], width)
                .unwrap()
                .is_none()
        );
        drop(running);
        let serial = client.admit(1, "demo", &step, 1).unwrap().unwrap();
        assert!(!serial.track_profile);
        // Idle cores (12) bounded by the step budget (4 GiB at 512 MiB a job), not
        // the fixed 3-core session share (hgl-ai#2364).
        assert_eq!(serial.jobs, 8);
        assert_eq!(policy.width(), 1);
        assert_eq!(serial.session_limit(step.memcap_bytes()), 40 << 30);
    }

    #[test]
    fn a_serial_pool_says_why_and_probes_again_with_backoff() {
        let result = Arc::new(Mutex::new(Err::<(), _>("no profile")));
        let probes = Arc::new(AtomicUsize::new(0));
        let mut host = Host::new(80 << 30, 12, false);
        let pool = Arc::get_mut(&mut host).unwrap();
        pool.profiles = true;
        pool.session_jobs = Some(3);
        let (answer, count) = (result.clone(), probes.clone());
        pool.probe = Some(Box::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            (*answer.lock().unwrap()).map_err(std::io::Error::other)
        }));
        let reports = Arc::new(AtomicUsize::new(0));
        let seen = reports.clone();
        let _ = host.on_mode.set(Arc::new(move || {
            seen.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(host.mode(), "distinct step trees verified");
        // No probe while profiled.
        assert!(host.reprobe().is_none());
        host.fall_back("startup probe failed: x");
        host.fall_back("census abort: later");
        assert_eq!(reports.load(Ordering::SeqCst), 1);
        assert_eq!(
            host.mode(),
            "serial steps (cannot distinguish process trees: startup probe failed: x; probing again)"
        );
        // A long, multi-line reason keeps the probe status and closing parenthesis.
        let long = Host::new(80 << 30, 12, false);
        long.fall_back(&format!(
            "startup probe failed: {}\nsupervisor pid=1",
            "y".repeat(900)
        ));
        let mode = long.mode();
        assert!(mode.len() < 300 && mode.ends_with("…)") && !mode.contains("pid=1"));
        let old = host.build();
        assert_eq!(old.width(), 1);
        // A drain left by a lost census holds the probe off.
        host.state.lock().unwrap().draining = true;
        assert!(host.reprobe().is_none());
        host.state.lock().unwrap().draining = false;
        // Failures back off: 2, then 4 heartbeats. Only a probe changes the text,
        // and each one reports it, so doctor's copy is never stale.
        let mut ran = Vec::new();
        let mut shown = host.mode();
        for beat in 0..8 {
            let before = reports.load(Ordering::SeqCst);
            if let Some(r) = host.reprobe() {
                assert!(r.is_err());
                assert_eq!(reports.load(Ordering::SeqCst), before + 1);
                ran.push(beat);
            } else {
                assert_eq!(host.mode(), shown);
                assert_eq!(reports.load(Ordering::SeqCst), before);
            }
            shown = host.mode();
        }
        assert_eq!(ran, [0, 2, 6]);
        assert!(
            host.mode()
                .contains("probe failed again: no profile; probing every 8 heartbeats")
        );
        *result.lock().unwrap() = Ok(());
        let mut beats = 0;
        let passed = loop {
            beats += 1;
            if let Some(r) = host.reprobe() {
                break r;
            }
        };
        assert!(passed.is_ok());
        assert_eq!(beats, 7);
        assert_eq!(probes.load(Ordering::SeqCst), 4);
        assert_eq!(reports.load(Ordering::SeqCst), 5);
        assert_eq!(host.mode(), "distinct step trees verified");
        assert!(host.reprobe().is_none());
        // The build that saw the pool serial stays serial; a new one is profiled.
        assert_eq!(old.width(), 1);
        assert!(!old.profiling());
        let new = host.build();
        assert_eq!(new.width(), 8);
        let step = step("memory_per_job_mib=512\njob_budget_mib=4096");
        let grant = new
            .client(|| {})
            .admit(0, "demo", &step, 1)
            .unwrap()
            .unwrap();
        assert!(grant.track_profile);
        let serial = old
            .client(|| {})
            .admit(0, "demo", &step, 1)
            .unwrap()
            .unwrap();
        assert!(!serial.track_profile);
    }

    #[test]
    fn an_estimated_session_step_can_use_a_smaller_pool_exclusively() {
        let mut step = step("memory_per_job_mib=2816\njob_budget_mib=21504");
        step.memcap_gb = Some(28);
        for profiles in [false, true] {
            let mut host = Host::new(24 << 30, 32, false);
            let pool = Arc::get_mut(&mut host).unwrap();
            pool.session_jobs = Some(12);
            pool.profiles = profiles;
            let a = host.build().client(|| {});
            let b = host.build().client(|| {});
            let busy = b.take(1, false).unwrap();
            assert!(a.admit(0, "demo", &step, 1).unwrap().is_none());
            drop(busy);
            let held = a.admit(0, "demo", &step, 1).unwrap().unwrap();
            assert_eq!(held.jobs, 7);
            let cap = held.session_limit(step.memcap_bytes());
            assert_eq!(cap, 24 << 30);
            #[cfg(target_os = "macos")]
            if profiles {
                held.registration()
                    .profile("0123456789abcdef0123456789abcdef", cap)
                    .unwrap();
            }
            assert!(b.take(1, false).is_none());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_overlapping_census_loss_reports_its_count_while_already_serial() {
        let mut host = Host::new(100, 4, false);
        Arc::get_mut(&mut host).unwrap().profiles = true;
        let reports = Arc::new(AtomicUsize::new(0));
        let seen = reports.clone();
        let _ = host.on_mode.set(Arc::new(move || {
            seen.fetch_add(1, Ordering::SeqCst);
        }));
        let client = host.build().client(|| {});
        let (a, b) = (
            client.take(1, false).unwrap(),
            client.take(2, false).unwrap(),
        );
        a.registration().census_lost(&Default::default());
        host.flush_usage();
        // Once each: entering serial mode reports the first loss itself.
        assert_eq!(reports.load(Ordering::SeqCst), 1);
        assert!(host.mode().ends_with("; 1 census abort since start)"));
        b.registration().census_lost(&Default::default());
        host.flush_usage();
        assert_eq!(reports.load(Ordering::SeqCst), 2);
        assert!(host.mode().ends_with("; 2 census aborts since start)"));
        drop((a, b));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_census_loss_reported_after_release_does_not_undo_a_probe() {
        let mut host = Host::new(100, 4, false);
        let pool = Arc::get_mut(&mut host).unwrap();
        pool.profiles = true;
        pool.probe = Some(Box::new(|| Ok(())));
        let permit = host.build().client(|| {}).take(1, false).unwrap();
        let registration = permit.registration();
        // The watchdog marks the loss; its report is still queued for the worker.
        registration.census.lost.store(true, Ordering::SeqCst);
        host.census_holds.fetch_add(1, Ordering::SeqCst);
        drop(permit);
        assert_eq!(host.census_holds.load(Ordering::SeqCst), 0);
        assert!(host.reprobe().unwrap().is_ok());
        registration.publish_loss("late".into());
        assert_eq!(host.mode(), "distinct step trees verified");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn census_loss_closes_admission_while_the_pool_and_ledger_are_locked() {
        let dir = tempfile::tempdir().unwrap();
        let host = shared_pool(dir.path());
        let client = host.build().client(|| {});
        let permit = client.take(60, false).unwrap();
        let registration = permit.registration();
        // Sizing runs with both locks held. Loss must return immediately
        // and deny even the grant already being calculated.
        let grant = client.request(
            &mut host.state.lock().unwrap(),
            1,
            1,
            || Duration::ZERO,
            false,
            |_| {
                registration.census_lost(&Default::default());
                registration.census_lost(&Default::default());
                assert_eq!(host.census_holds.load(Ordering::SeqCst), 1);
                assert!(host.cleanup_pending().is_some());
                (1, 1)
            },
        );
        assert!(grant.is_none());
        host.flush_usage();
        assert!(client.take(1, false).is_none());
        drop(permit);
        assert!(client.take(100, false).is_some());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn worker_drains_through_handover_and_retries_unlink_before_release() {
        use crate::exec::record::{Container, Record, Records};
        let dir = tempfile::tempdir().unwrap();
        let records = Records::new(dir.path().join("records"));
        let mut host = shared_pool(dir.path());
        let pool = Arc::get_mut(&mut host).unwrap();
        pool.records = Some(records.clone());
        pool.profiles = true;
        let mut other = shared_pool(dir.path());
        Arc::get_mut(&mut other).unwrap().records = Some(records.clone());
        let peer = other.build().client(|| {});
        let client = host.build().client(|| {});
        let nonce = "0123456789abcdef0123456789abcdef";
        let permit = client.take(60, false).unwrap();
        let registration = permit.registration();
        registration.profile(nonce, 60).unwrap();
        let record = records
            .create(Record {
                nonce: nonce.into(),
                what: "step".into(),
                owner: std::process::id(),
                roots: vec![],
                boot: None,
                container: Container::Profile {
                    sid: 123,
                    leader: 456,
                    cap_bytes: 60,
                },
            })
            .unwrap();
        let lost = crate::procs::macos::IncompleteCensus::default();
        assert!(client.take(40, false).is_some());
        // Simulate a gate open failure for the outgoing process alone.
        // The successor still sees the valid pre-abort ledger.
        let gate = dir.path().join(LEDGER_GATE);
        std::fs::remove_file(&gate).unwrap();
        std::fs::create_dir(&gate).unwrap();
        registration.census_lost(&lost);
        host.flush_usage();
        std::fs::remove_dir(&gate).unwrap();
        let ledger = host.ledger.as_ref().unwrap();
        assert!(ledger.stale.load(std::sync::atomic::Ordering::SeqCst));
        other.repair().unwrap();
        assert!(peer.take(1, false).is_none());

        // No outgoing heartbeat. The same gap drives a second publication.
        registration.census_lost(&lost);
        host.flush_usage();
        assert!(!ledger.stale.load(std::sync::atomic::Ordering::SeqCst));
        other.repair().unwrap();
        assert!(other.cleanup_pending().unwrap().contains("outgoing"));
        assert_eq!(host.build().width(), 1);
        assert!(host.cleanup_pending().unwrap().contains("incomplete"));
        assert!(client.take(1, false).is_none());
        assert!(peer.take(1, false).is_none());

        // A failed unlink after the final sweep must retain the lock and
        // the reservation. Only the incoming builder has a heartbeat.
        let json = dir.path().join("records").join(format!("{nonce}.json"));
        let saved = json.with_extension("saved");
        std::fs::rename(&json, &saved).unwrap();
        std::fs::create_dir(&json).unwrap();
        assert!(!registration.retire_profile(record.try_remove()));
        assert!(
            host.cleanup_pending()
                .unwrap()
                .contains("removing launch record")
        );
        assert_eq!(records.live().unwrap(), 1);
        assert!(
            other
                .repair()
                .unwrap_err()
                .to_string()
                .contains("launch record")
        );
        assert!(peer.take(1, false).is_none());
        std::fs::remove_dir(&json).unwrap();
        std::fs::rename(&saved, &json).unwrap();
        assert!(peer.take(1, false).is_none());
        assert!(registration.retire_profile(record.try_remove()));
        assert_eq!(records.live().unwrap(), 0);
        assert!(peer.take(1, false).is_none());
        let why = registration.profile_failure(&std::io::Error::other(lost));
        assert!(why.contains("serial steps"));
        drop(permit);
        assert!(host.cleanup_pending().is_none());
        assert!(host.fence.get().is_none());
        drop((client, host));
        other.repair().unwrap();
        assert!(other.cleanup_pending().is_none());
        assert!(other.fence.get().is_none());
        assert!(peer.take(100, false).is_some());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn admission_waits_for_the_last_worker_even_after_a_sibling_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let host = shared_pool(dir.path());
        let peer = shared_pool(dir.path()).build().client(|| {});
        let client = host.build().client(|| {});
        let a = client.take(20, false).unwrap();
        let b = client.take(30, false).unwrap();
        let sibling = client.take(10, false).unwrap();
        a.registration().census_lost(&Default::default());
        b.registration().census_lost(&Default::default());
        host.flush_usage();
        drop((sibling, a));
        assert!(host.cleanup_pending().is_some());
        assert!(client.take(1, false).is_none());
        assert!(peer.take(1, false).is_none());
        drop(b);
        assert!(host.cleanup_pending().is_none());
        assert!(peer.take(100, false).is_some());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn r22_torn_usage_and_unreadable_profile_recover_without_fencing() {
        use crate::exec::record::{Container, Record, Records};
        let dir = tempfile::tempdir().unwrap();
        let records = Records::new(dir.path().join("records"));
        let outgoing = shared_pool(dir.path());
        let mut incoming = shared_pool(dir.path());
        Arc::get_mut(&mut incoming).unwrap().records = Some(records.clone());
        let peer = incoming.build().client(|| {});
        let nonce = "0123456789abcdef0123456789abcdef";
        let permit = outgoing.build().client(|| {}).take(60, false).unwrap();
        let registration = permit.registration();
        registration.profile(nonce, 60).unwrap();
        let record = records
            .create(Record {
                nonce: nonce.into(),
                what: "step".into(),
                owner: std::process::id(),
                roots: vec![],
                boot: None,
                container: Container::Profile {
                    sid: 123,
                    leader: 456,
                    cap_bytes: 60,
                },
            })
            .unwrap();
        registration.census_lost(&Default::default());
        outgoing.flush_usage();
        let ledger = outgoing.ledger.as_ref().unwrap();
        std::fs::write(details(&ledger.path), b"[").unwrap();
        let json = dir.path().join("records").join(format!("{nonce}.json"));
        let saved = std::fs::read(&json).unwrap();
        std::fs::write(&json, b"{").unwrap();

        assert!(incoming.repair().is_err());
        assert!(incoming.fence.get().is_none());
        assert!(incoming.cleanup_pending().unwrap().contains("InvalidData"));
        assert!(peer.take(1, false).is_none());

        // The same hold cannot excuse a readable profile owned by a
        // different process with no ledger. Check with a fresh successor.
        let uncovered = records
            .create(Record {
                nonce: "abcdef0123456789abcdef0123456789".into(),
                owner: std::process::id() + 1,
                ..record.record().clone()
            })
            .unwrap();
        let mut verifier = shared_pool(dir.path());
        Arc::get_mut(&mut verifier).unwrap().records = Some(records.clone());
        assert!(verifier.repair().is_err());
        assert!(verifier.fence.get().unwrap().contains("60 bytes"));
        uncovered.remove().unwrap();

        std::fs::write(&json, saved).unwrap();
        incoming.repair().unwrap();
        assert!(incoming.cleanup_pending().unwrap().contains("outgoing"));
        assert!(peer.take(1, false).is_none());
        record.remove().unwrap();
        drop(permit);
        incoming.repair().unwrap();
        assert!(incoming.fence.get().is_none());
        assert!(incoming.cleanup_pending().is_none());
        assert!(peer.take(100, false).is_some());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_uncovered_profile_fences_even_a_serial_successor_during_takeover() {
        use crate::exec::record::{Container, Record, Records};
        let dir = tempfile::tempdir().unwrap();
        let records = Records::new(dir.path().join("records"));
        let pool = || {
            let mut host = shared_pool(dir.path());
            Arc::get_mut(&mut host).unwrap().records = Some(records.clone());
            host
        };
        let outgoing = pool();
        let incoming = pool();
        let old = outgoing.build().client(|| {});
        let new = incoming.build().client(|| {});
        let nonce = "0123456789abcdef0123456789abcdef";
        let held = old.take(60, false).unwrap();
        assert!(held.registration().profile(nonce, 59).is_err());
        held.registration().profile(nonce, 60).unwrap();
        let record = records
            .create(Record {
                nonce: nonce.into(),
                what: "step".into(),
                owner: std::process::id(),
                roots: vec![],
                boot: None,
                container: Container::Profile {
                    sid: 123,
                    leader: 456,
                    cap_bytes: 60,
                },
            })
            .unwrap();
        // The owner can use its balance. A serial successor must wait.
        assert!(old.take(40, false).is_some());
        assert!(new.take(1, false).is_none());
        let json = dir.path().join("records").join(format!("{nonce}.json"));
        let saved = std::fs::read(&json).unwrap();
        std::fs::write(&json, b"{").unwrap();
        let err = outgoing.repair().unwrap_err();
        assert!(err.to_string().contains("InvalidData"));
        assert!(outgoing.cleanup_pending().unwrap().contains("Restore"));
        assert!(old.take(1, false).is_none());
        assert!(outgoing.fence.get().is_none());
        std::fs::write(&json, saved).unwrap();
        outgoing.repair().unwrap();
        assert!(outgoing.cleanup_pending().is_none());
        assert!(old.take(40, false).is_some());
        // Even a telemetry-only update can tear the details. No admission
        // until repair, but the live owner need not be restarted.
        let ledger = outgoing.ledger.as_ref().unwrap();
        let usage = details(&ledger.path);
        std::fs::remove_file(&usage).unwrap();
        std::fs::create_dir(&usage).unwrap();
        held.registration().record_start(None, Duration::ZERO);
        std::fs::remove_dir(&usage).unwrap();
        std::fs::write(&usage, b"[").unwrap();
        assert!(new.take(1, false).is_none());
        assert!(incoming.fence.get().is_none());
        outgoing.repair().unwrap();
        assert!(new.take(1, false).is_none());
        drop(record);
        // Lost the pool owner before the worker, including its ledger.
        drop((held, old, outgoing));
        let recovering = records.dead().unwrap().pop().unwrap();
        assert!(new.take(1, false).is_none());
        assert!(incoming.fence.get().unwrap().contains("60 bytes"));
        recovering.remove().unwrap();
        assert!(pool().build().client(|| {}).take(100, false).is_some());
    }

    #[test]
    fn session_lanes_keep_their_cap_and_cpu_share_and_cold_linux_falls_back_to_cap() {
        let mut host = Host::new(64 << 30, 32, false);
        Arc::get_mut(&mut host).unwrap().session_jobs = Some(8);
        let a = host.build().client(|| {});
        let b = host.build().client(|| {});
        let held = a
            .admit(0, "demo", &step("memory_per_job_mib=512"), 1)
            .unwrap()
            .unwrap();
        assert_eq!(held.jobs, 8);
        assert!(b.admit(0, "demo", &step(""), 1).unwrap().is_none());
        drop(held);
        let limited = b
            .admit(
                0,
                "demo",
                &step("memory_per_job_mib=512\njob_budget_mib=1024"),
                1,
            )
            .unwrap()
            .unwrap();
        assert_eq!(limited.jobs, 2);
        drop(limited);
        // hgl-ai#3204: with an estimate and no job budget the step's cap bounds the
        // share: 1 GiB holds two jobs of 512 MiB, not eight.
        let mut small = step("memory_per_job_mib=512");
        small.memcap_gb = Some(1);
        let capped = b.admit(0, "demo", &small, 1).unwrap().unwrap();
        assert_eq!(capped.jobs, 2);
        drop(capped);
        // The recipe's floor holds above the share, and memory still bounds it.
        let floored = |total: u64, fields: &str| {
            let mut host = Host::new(total << 30, 2, false);
            Arc::get_mut(&mut host).unwrap().session_jobs = Some(2);
            let client = host.build().client(|| {});
            let step = step(&format!("memory_per_job_mib=512\n{fields}"));
            client.admit(0, "demo", &step, 1).unwrap().unwrap().jobs
        };
        for fields in ["min_jobs=8", "min_jobs=8\njob_budget_mib=4096"] {
            assert_eq!(floored(64, fields), 8, "{fields}");
            assert_eq!(floored(3, fields), 6, "{fields}");
        }
        assert_eq!(floored(64, "job_budget_mib=4096"), 2);
        assert_eq!(floored(3, "job_budget_mib=4096"), 2);
        let cold = Host::new(64 << 30, 32, true);
        let c = cold.build().client(|| {});
        let _held = c.admit(0, "demo", &step(""), 1).unwrap().unwrap();
        assert_eq!(cold.state.lock().unwrap().reserved, 40 << 30);
    }

    /// hgl-ai#3204: the start log says where the floor applies.
    #[test]
    fn the_log_of_the_job_floor_says_where_it_applies() {
        let idle = "applies to the jobs that a step gets from idle cores";
        for (session, profiles) in [(None, false), (None, true), (Some(8), true)] {
            let text = min_jobs_text(4, session, profiles);
            assert_eq!(text, format!("resources.step_min_jobs in force: 4, {idle}"));
        }
        let text = min_jobs_text(4, Some(8), false);
        assert!(
            text.contains("only to a step that has the pool to itself"),
            "{text}"
        );
        assert!(text.contains("session share of 8 jobs"), "{text}");
    }

    #[test]
    fn growth_during_memavailable_is_not_free_for_either_pool() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static RSS: AtomicU64 = AtomicU64::new(0);
        let dir = tempfile::tempdir().unwrap();
        let pool = || {
            let mut h = Host::with_ledger(
                100,
                || {
                    RSS.store(20, Ordering::SeqCst);
                    Ok(Capacity {
                        since: None,
                        bytes: 32,
                        cores: 32,
                    })
                },
                true,
                Some(Ledger::open(dir.path()).unwrap()),
            );
            Arc::get_mut(&mut h).unwrap().rss = |_| Some(RSS.load(Ordering::SeqCst));
            h
        };
        let (a, b) = (pool(), pool());
        let owner = a.build().client(|| {});
        let held = owner.take(30, false).unwrap();
        held.registration()
            .record_start(Some("growing".into()), Duration::ZERO);
        for h in [&a, &b] {
            RSS.store(0, Ordering::SeqCst);
            let c = h.build().client(|| {});
            assert!(c.take(3, false).is_none());
            RSS.store(0, Ordering::SeqCst);
            assert!(c.take(2, false).is_some());
        }
    }

    #[test]
    fn optional_usage_write_failure_keeps_the_durable_charge() {
        let dir = tempfile::tempdir().unwrap();
        let a = shared_pool(dir.path());
        let b = shared_pool(dir.path());
        let owner = a.build().client(|| {});
        let peer = b.build().client(|| {});
        let held = owner.take(80, false).unwrap();
        let path = &a.ledger.as_ref().unwrap().path;
        std::fs::remove_file(details(path)).unwrap();
        std::fs::create_dir(details(path)).unwrap();
        held.registration()
            .record_start(Some("resident".into()), Duration::ZERO);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "80\n");
        assert!(peer.take(21, false).is_none());
        assert!(peer.take(20, false).is_some());
        std::fs::remove_dir(details(path)).unwrap();
    }

    #[test]
    fn failed_waiter_write_still_releases_the_charge_without_a_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let outgoing = shared_pool(dir.path());
        let incoming = shared_pool(dir.path());
        let old = outgoing.build().client(|| {});
        let peer = incoming.build().client(|| {});
        let ledger = outgoing.ledger.as_ref().unwrap();
        let path = waiter(&ledger.path);
        let last = old.take(100, false).unwrap();
        assert!(old.take(40, true).is_none());
        outgoing.fall_back("test");

        // Reactivating the sibling cannot write its waiter file.
        std::fs::create_dir(&path).unwrap();
        drop(last);
        std::fs::remove_dir(&path).unwrap();
        assert!(peer.take(100, false).is_some());
        assert!(!ledger.stale.load(std::sync::atomic::Ordering::SeqCst));
        assert!(outgoing.state.lock().unwrap().waiter_dirty);
        outgoing.repair().unwrap();
        assert!(path.is_file());
        assert!(!outgoing.state.lock().unwrap().waiter_dirty);
    }

    #[test]
    fn an_aged_waiter_blocks_the_incoming_builder_until_admitted_or_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let a = shared_pool(dir.path());
        let b = shared_pool(dir.path());
        let old = a.build().client(|| {});
        let new = b.build().client(|| {});
        let ask = |c: &Client, bytes: u64, sec| {
            c.request(
                &mut c.host.state.lock().unwrap(),
                bytes as usize,
                bytes,
                || Duration::from_secs(sec),
                true,
                |_| (1, bytes),
            )
        };
        let busy = ask(&old, 60, 0).unwrap();
        assert!(ask(&old, 70, 1).is_none());
        assert!(ask(&new, 10, 120).is_some());
        assert!(ask(&new, 10, 121).is_none());
        drop(busy);
        assert!(ask(&new, 10, 122).is_none());
        let held = ask(&old, 70, 123).unwrap();
        assert!(ask(&new, 10, 124).is_some());
        assert!(ask(&old, 80, 125).is_none());
        assert!(ask(&new, 10, 245).is_none());
        drop(old);
        assert!(ask(&new, 10, 246).is_some());
        drop(held);
    }

    #[test]
    fn withdrawing_a_sibling_updates_the_protected_head_for_peers() {
        let dir = tempfile::tempdir().unwrap();
        let outgoing = shared_pool(dir.path());
        let incoming = shared_pool(dir.path());
        let old = outgoing.build().client(|| {});
        let new = incoming.build().client(|| {});
        let busy = old.take(60, false).unwrap();
        let ask = |client: &Client, bytes, at| {
            client.request(
                &mut client.host.state.lock().unwrap(),
                bytes as usize,
                bytes,
                || Duration::from_secs(at),
                true,
                |_| (1, bytes),
            )
        };
        assert!(ask(&old, 70, 1).is_none());
        assert!(ask(&old, 80, 2).is_none());
        assert!(ask(&new, 10, 121).is_none());
        old.withdraw(|index| index == 70);
        assert!(ask(&new, 10, 121).is_some());
        // The other group still has its original deadline. Withdrawing
        // that request too must leave the running step charged.
        assert!(ask(&new, 10, 122).is_none());
        old.withdraw(|_| true);
        assert!(ask(&new, 10, 122).is_some());
        assert!(ask(&new, 41, 122).is_none());
        drop(busy);
        assert!(ask(&new, 41, 123).is_some());
    }

    #[test]
    fn two_backfills_pause_the_same_deadline_locally_and_across_handover() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = shared_pool(dir.path());
        let mut incoming = shared_pool(dir.path());
        let time = host.script_clock();
        let peer_time = incoming.script_clock();
        let large = host.build().client(|| {});
        let other = host.build().client(|| {});
        let peer = incoming.build().client(|| {});
        let busy = other.take(60, false).unwrap();
        // Two separate eligible intervals of 50 and 60 seconds.
        for (start, end) in [(0, 50), (500, 560)] {
            time(start);
            assert!(large.take(70, true).is_none());
            time(end);
            let sibling = large.take(5, true).unwrap();
            large.withdraw(|_| true);
            time(end + 300);
            assert!(other.take(10, false).is_some());
            drop(sibling);
        }
        // A fresh, unfundable head precedes the resumed request. Its
        // later deadline must not hide the returning step from peers.
        time(900);
        assert!(other.take(80, true).is_none());
        time(901);
        assert!(large.take(70, true).is_none());
        for (at, allowed) in [(910, true), (911, false)] {
            time(at);
            peer_time(at);
            assert_eq!(other.take(10, false).is_some(), allowed);
            assert_eq!(peer.take(10, false).is_some(), allowed);
        }
        drop(busy);
        assert!(large.take(70, true).is_none());
        drop(other.take(80, true).unwrap());
        assert_eq!(
            large.take(70, true).unwrap().waited,
            Duration::from_secs(120)
        );
    }

    #[test]
    fn a_rejoining_waiter_cannot_apply_its_deadline_to_an_older_peer() {
        let dir = tempfile::tempdir().unwrap();
        let mut outgoing = shared_pool(dir.path());
        let mut incoming = shared_pool(dir.path());
        let time = outgoing.script_clock();
        let peer_time = incoming.script_clock();
        let head = outgoing.build().client(|| {});
        let returning = outgoing.build().client(|| {});
        let peer = incoming.build().client(|| {});
        let _held = head.take(60, false).unwrap();
        let release = head.take(40, false).unwrap();
        assert!(returning.take(70, true).is_none());
        time(110);
        returning.withdraw(|_| true);
        time(900);
        assert!(head.take(80, true).is_none());
        peer_time(901);
        assert!(peer.take(20, true).is_none());
        // Fail the supplemental write after the writer has started
        // updating the head, then leave the supplemental path absent.
        let path = &outgoing.ledger.as_ref().unwrap().path;
        std::fs::create_dir(deadlines(path)).unwrap();
        time(902);
        assert!(returning.take(70, true).is_none());
        std::fs::remove_dir(deadlines(path)).unwrap();
        drop(release);
        peer_time(912);
        // A third pool has no local queue to mask lost protection.
        let mut third = shared_pool(dir.path());
        third.script_clock()(912);
        let fresh = third.build().client(|| {});
        assert!(fresh.take(20, false).is_none());
        outgoing.retry_waiter();

        // A previous-generation reader still sees the head's own pair.
        let legacy: Deadline =
            serde_json::from_slice(&std::fs::read(waiter(path)).unwrap()).unwrap();
        assert_eq!(
            legacy,
            (Duration::from_secs(900), Duration::from_secs(1020))
        );
        // A marked head cannot stand alone or use a different head's data.
        let extra = std::fs::read(deadlines(path)).unwrap();
        std::fs::remove_file(deadlines(path)).unwrap();
        assert!(fresh.take(20, false).is_none());
        let other = Protection {
            head: (Duration::ZERO, legacy.1),
            earlier: vec![(Duration::from_secs(903), Duration::from_secs(920))],
        };
        std::fs::write(deadlines(path), serde_json::to_vec(&other).unwrap()).unwrap();
        assert!(fresh.take(20, false).is_none());
        std::fs::write(deadlines(path), extra).unwrap();

        // Only the 902 request is protected. The 901 request precedes
        // it, but a fresh request must still wait.
        assert!(peer.take(20, true).is_some());
        assert!(peer.take(20, false).is_none());
        time(913);
        returning.withdraw(|_| true);
        peer_time(913);
        assert!(peer.take(20, false).is_some());
        peer_time(1020);
        assert!(peer.take(20, false).is_none());
    }

    #[test]
    fn a_legacy_writer_reusing_a_path_does_not_own_torn_deadlines() {
        let dir = tempfile::tempdir().unwrap();
        let mut incoming = shared_pool(dir.path());
        let time = incoming.script_clock();
        let peer = incoming.build().client(|| {});
        let path = dir.path().join(format!("{LEDGER_PREFIX}1.0"));
        // The previous process died during the supplemental write.
        std::fs::write(waiter(&path), b"\n").unwrap();
        std::fs::write(deadlines(&path), b"{").unwrap();
        // A legacy pool takes over the path and replaces only the head.
        let legacy = crate::lock::FileLock::lock(&path).unwrap();
        legacy.rewrite(&record(0)).unwrap();
        std::fs::remove_file(waiter(&path)).unwrap();
        let pair = (Duration::from_secs(900), Duration::from_secs(1020));
        std::fs::write(waiter(&path), serde_json::to_vec(&pair).unwrap()).unwrap();
        time(912);
        assert!(peer.take(20, false).is_some());
        time(1020);
        assert!(peer.take(20, false).is_none());
    }

    #[test]
    fn serial_width_pauses_waits_while_existing_workers_drain() {
        let mut host = Host::new(100, 16, false);
        Arc::get_mut(&mut host).unwrap().profiles = true;
        let time = host.script_clock();
        let build = host.build().client(|| {});
        let first = build.take(40, false).unwrap();
        let second = build.take(50, false).unwrap();
        assert!(build.take(70, true).is_none());
        assert!(build.take(60, true).is_none());
        assert_eq!(host.width(), 8);
        time(20);
        host.fall_back("test");
        time(300);
        drop(first);
        assert_eq!(host.width(), 1);
        assert!(host.build().client(|| {}).take(5, false).is_some());
        time(500);
        drop(second);
        let next = build.take(60, true).unwrap();
        assert_eq!(next.waited, Duration::from_secs(20));
        time(600);
        drop(next);
        assert_eq!(
            build.take(70, true).unwrap().waited,
            Duration::from_secs(20)
        );
    }

    #[test]
    fn ledger_wake_retries_a_failed_withdrawal_without_the_outgoing_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let mut outgoing = shared_pool(dir.path());
        let mut incoming = shared_pool(dir.path());
        let time = outgoing.script_clock();
        let peer_time = incoming.script_clock();
        let old = outgoing.build().client(|| {});
        let peer = incoming.build().client(|| {});
        let _busy = old.take(60, false).unwrap();
        assert!(old.take(70, true).is_none());
        time(10);
        let gate = dir.path().join(LEDGER_GATE);
        std::fs::remove_file(&gate).unwrap();
        std::fs::create_dir(&gate).unwrap();
        old.withdraw(|_| true);
        outgoing.retry_waiter();
        std::fs::remove_dir(&gate).unwrap();
        peer_time(130);
        assert!(peer.take(10, false).is_none());
        outgoing.retry_waiter();
        assert!(peer.take(10, false).is_some());
        assert!(peer.take(41, false).is_none());
    }

    #[test]
    fn first_mutex_wait_counts_once_in_the_summary_but_not_in_fifo_age() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let mut host = Host::new(40 << 30, 16, true);
        let seconds = AtomicU64::new(0);
        Arc::get_mut(&mut host).unwrap().clock = Some(Box::new(move |host| {
            // Script ten seconds between the pre-lock and locked samples.
            let at = if host.state.try_lock().is_ok() {
                seconds.fetch_add(10, Ordering::SeqCst)
            } else {
                seconds.load(Ordering::SeqCst)
            };
            Duration::from_secs(at)
        }));
        let client = host.build().client(|| {});
        let ask = |i| client.admit(i, "demo", &step(""), 1).unwrap();
        let held = ask(0).unwrap();
        assert_eq!(held.waited, Duration::from_secs(10));
        assert!(ask(1).is_none());
        {
            let state = host.state.lock().unwrap();
            let waiter = state.queue.front().unwrap();
            assert_eq!(waiter.since, Duration::from_secs(20));
            assert_eq!(waiter.elapsed(waiter.since).queued, Duration::ZERO);
        }
        // The retry's mutex wait already falls inside the queued interval.
        drop(held);
        assert_eq!(ask(1).unwrap().waited, Duration::from_secs(20));

        let mut impossible = step("");
        impossible.memcap_gb = Some(41);
        assert!(matches!(
            client.admit(2, "demo", &impossible, 1),
            Err(HostError::Failed(_))
        ));
        assert_eq!(client.end_wait(2), Some(10_000));
    }

    #[test]
    fn gate_wait_counts_toward_both_backfill_age_and_the_new_request() {
        let dir = tempfile::tempdir().unwrap();
        let outgoing = shared_pool(dir.path());
        let incoming = shared_pool(dir.path());
        let old = outgoing.build().client(|| {});
        let new = incoming.build().client(|| {});
        let _busy = old.take(60, false).unwrap();
        assert!(old.take(70, true).is_none());
        let clock = || {
            // The other pool's head ages past the bound while we wait for the gate.
            let held = crate::lock::FileLock::try_lock(&dir.path().join(LEDGER_GATE))
                .unwrap()
                .is_none();
            Duration::from_secs(if held { 121 } else { 119 })
        };
        let mut state = incoming.state.lock().unwrap();
        assert!(
            new.request(&mut state, 0, 10, clock, true, |_| (1, 10))
                .is_none()
        );
        assert_eq!(state.queue.front().unwrap().since, Duration::from_secs(119));
    }

    #[test]
    fn late_cpu_ramp_limits_local_and_handover_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let measured = Arc::new(Mutex::new(Capacity {
            bytes: 128 << 30,
            cores: 32,
            since: None,
        }));
        let pool = || {
            let reading = measured.clone();
            Host::with_ledger(
                128 << 30,
                move || Ok(*reading.lock().unwrap()),
                true,
                Some(Ledger::open(dir.path()).unwrap()),
            )
        };
        let (local, incoming) = (pool(), pool());
        let client = local.build().client(|| {});
        let step = step("memory_per_job_mib=512");
        let first = client.admit(0, "demo", &step, 2).unwrap().unwrap();
        let second = client.admit(1, "demo", &step, 1).unwrap().unwrap();
        for held in [&first, &second] {
            assert_eq!(held.jobs, 16);
            held.registration()
                .record_start(None, Duration::from_secs(1));
        }
        let check = |window: &mut CpuWindow, at, ticks, expected| {
            let cores = window.update(32, Duration::from_secs(at), ticks).unwrap();
            *measured.lock().unwrap() = Capacity {
                bytes: 128 << 30,
                cores,
                since: window.since,
            };
            for pool in [&local, &incoming] {
                let c = pool.build().client(|| {});
                assert_eq!(
                    c.admit(0, "demo", &step, 1).unwrap().unwrap().jobs,
                    expected
                );
            }
        };
        // Two one-core setups from seconds 1 to 3, then all 32 cores busy.
        // The four-second average still shows 23 idle cores.
        let mut sparse = CpuWindow::default();
        check(&mut sparse, 0, "cpu 0 0 0 0", 2);
        check(&mut sparse, 4, "cpu 36 0 0 92", 2);
        let mut delayed = CpuWindow::default();
        check(&mut delayed, 0, "cpu 0 0 0 0", 2);
        check(&mut delayed, 1, "cpu 0 0 0 32", 2);
        check(&mut delayed, 4, "cpu 36 0 0 92", 2);
        let mut sampled = CpuWindow::default();
        check(&mut sampled, 0, "cpu 0 0 0 0", 2);
        check(&mut sampled, 1, "cpu 0 0 0 32", 2);
        check(&mut sampled, 2, "cpu 2 0 0 62", 30);
        check(&mut sampled, 3, "cpu 4 0 0 92", 30);
        check(&mut sampled, 4, "cpu 36 0 0 92", 2);
    }

    #[test]
    fn staggered_legacy_steps_keep_the_sdk_job_budget() {
        let mut window = CpuWindow::default();
        let mut read = |ms, stat| {
            let cores = window.update(128, Duration::from_millis(ms), stat).unwrap();
            Capacity {
                bytes: 128 << 30,
                cores,
                since: window.since,
            }
        };
        let measured = Arc::new(Mutex::new(read(0, "cpu 0 0 0 0")));
        let reading = measured.clone();
        let host = Host::with_ledger(128 << 30, move || Ok(*reading.lock().unwrap()), true, None);
        let first = host.build().client(|| {});
        let next = host.build().client(|| {});
        let legacy = step("");
        let held = first.admit(0, "demo", &legacy, 1).unwrap().unwrap();
        assert_eq!(held.jobs, 128);
        held.registration()
            .record_start(None, Duration::from_millis(100));

        let sdk_jobs = || {
            let permit = next.admit(0, "demo", &legacy, 1).unwrap().unwrap();
            let mut env = vec![("CMAKE_BUILD_PARALLEL_LEVEL".into(), "16".into())];
            super::super::capacity::bound_jobs(permit.jobs, &mut env)
        };
        assert_eq!(sdk_jobs(), 2); // No ticks yet, keep the whole starting grant.
        *measured.lock().unwrap() = read(4000, "cpu 112 0 0 400");
        assert_eq!(sdk_jobs(), 2); // The only delta straddles launch.
        *measured.lock().unwrap() = read(5000, "cpu 140 0 0 500");
        assert_eq!(sdk_jobs(), 16);
    }

    #[test]
    fn only_unmeasured_launches_reduce_sampled_idle_cores() {
        let dir = tempfile::tempdir().unwrap();
        let measured = Arc::new(Mutex::new(Capacity {
            bytes: 64 << 30,
            cores: 32,
            since: None,
        }));
        let pool = || {
            let reading = measured.clone();
            Host::with_ledger(
                64 << 30,
                move || Ok(*reading.lock().unwrap()),
                true,
                Some(Ledger::open(dir.path()).unwrap()),
            )
        };
        let (a, b) = (pool(), pool());
        let c = a.build().client(|| {});
        let step = step("memory_per_job_mib=512");
        let held = c.admit(0, "demo", &step, 2).unwrap().unwrap();
        assert_eq!(held.jobs, 16);
        let check = |h: &Arc<Host>| {
            let peer = h.build().client(|| {});
            let permit = peer.admit(0, "demo", &step, 1).unwrap().unwrap();
            assert_eq!(permit.jobs, 16);
        };
        check(&a);
        check(&b);
        held.registration()
            .record_start(None, Duration::from_secs(1));
        *measured.lock().unwrap() = Capacity {
            bytes: 64 << 30,
            cores: 16,
            since: Some(Duration::from_secs(2)),
        };
        check(&a);
        check(&b);
    }

    #[test]
    fn margin_on_a_pass_cannot_disqualify_the_same_cap() {
        let host = Host::new(12 << 30, 32, true);
        let c = host.build().client(|| {});
        let mut compile = step("memory_per_job_mib=512");
        compile.memcap_gb = Some(12);
        let mut pass = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
        pass.peak_bytes = Some(23 << 29);
        host.record("demo", "run", &pass);
        let _permit = c.admit(0, "demo", &compile, 1).unwrap().unwrap();
        assert_eq!(host.state.lock().unwrap().reserved, 12 << 30);
    }

    #[test]
    fn waiting_steps_sample_again_at_dispatch() {
        let available = Arc::new(Mutex::new(Capacity {
            since: None,
            bytes: 5,
            cores: 2,
        }));
        let reading = available.clone();
        let host = Host::with_ledger(100, move || Ok(*reading.lock().unwrap()), true, None);
        let blocked = host.build().client(|| {});
        let other = host.build().client(|| {});
        assert!(blocked.take(6, true).is_none());
        let small = other.take(1, true).unwrap();
        assert_eq!(
            small.free,
            Capacity {
                since: None,
                bytes: 5,
                cores: 2
            }
        );
        *available.lock().unwrap() = Capacity {
            since: None,
            bytes: 89,
            cores: 42,
        };
        let admitted = blocked.take(6, false).unwrap();
        assert_eq!(
            admitted.free,
            Capacity {
                since: None,
                bytes: 88,
                cores: 42
            }
        );
    }

    #[test]
    fn cancelling_a_fundable_waiter_wakes_backfill_with_the_same_head_time() {
        for order in [[80, 50], [50, 80]] {
            let policy = Host::new(100, 8, true).build();
            let busy = policy.client(|| {});
            let _held = busy.take(40, false).unwrap();
            let releasing = busy.take(20, false).unwrap();
            let large = policy.client(|| {});
            let cancelling = policy.client(|| {});
            for bytes in order {
                let client = if bytes == 80 { &large } else { &cancelling };
                assert!(client.take(bytes, true).is_none());
            }
            // Both queued at time zero. Only the 50-byte waiter now fits.
            drop(releasing);
            let (tx, rx) = std::sync::mpsc::channel();
            let small = policy.client(move || tx.send(()).unwrap());
            assert!(small.take(20, true).is_none());
            drop(cancelling);
            assert_eq!(rx.try_recv(), Ok(()));
            assert!(small.take(20, false).is_some());
        }
    }

    #[test]
    fn small_steps_pass_a_blocked_head_but_not_a_fundable_one() {
        let host = Host::new(100, 64, true);
        let policy = host.build();
        assert_eq!(policy.width(), 8);
        assert_eq!(Host::new(100, 64, false).build().width(), 1);
        let first = policy.client(|| {});
        let second = policy.client(|| {});
        let third = policy.client(|| {});
        let p = first.take(60, true).unwrap();
        assert!(second.take(70, true).is_none());
        assert!(third.take(65, true).is_none());
        assert!(first.take(5, false).is_some());
        drop(p);
        assert!(third.take(65, false).is_none());
        let p = second.take(70, false).unwrap();
        assert!(third.take(65, true).is_none());
        drop(p);
        assert!(third.take(65, false).is_some());
    }

    /// hgl-ai#1530: the outgoing and incoming builders of a handover each have a pool on
    /// one registry. Each counts what the other holds, in both directions, and what the
    /// other released; a pool that is gone counts for nothing, nor does a file nobody holds.
    #[test]
    fn pools_on_one_registry_count_each_others_reservations() {
        let dir = tempfile::tempdir().unwrap();
        let pool = |dir: &std::path::Path| {
            Host::with_ledger(
                100,
                || {
                    Ok(Capacity {
                        since: None,
                        bytes: 100,
                        cores: 8,
                    })
                },
                false,
                Some(Ledger::open(dir).unwrap()),
            )
        };
        let (outgoing, incoming) = (pool(dir.path()), pool(dir.path()));
        assert!(outgoing.shared() && !Host::new(100, 8, false).shared());
        let old = outgoing.build().client(|| {});
        let new = incoming.build().client(|| {});
        let held = old.take(60, false).unwrap();
        assert!(
            new.take(50, false).is_none(),
            "60 of 100 are the outgoing pool's"
        );
        let small = new.take(40, false).unwrap();
        assert!(
            old.take(1, false).is_none(),
            "and the incoming pool's 40 count there"
        );
        drop(held);
        let big = new.take(50, false).expect("released bytes are free again");
        drop((small, big));
        assert_eq!(
            outgoing
                .free(&outgoing.state.lock().unwrap(), None, Duration::ZERO)
                .unwrap()
                .bytes,
            100
        );

        // A stale file (its process gone) is removed and counts for nothing.
        let stale = dir.path().join(format!("{LEDGER_PREFIX}1.99"));
        std::fs::write(&stale, "70\n").unwrap();
        assert!(new.take(100, false).is_some());
        assert!(!stale.exists());
        drop(outgoing);
        drop(old);
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with(LEDGER_PREFIX))
            .collect();
        assert_eq!(left.len(), 1, "only the live pool's file: {left:?}");
    }

    fn shared_pool(dir: &std::path::Path) -> Arc<Host> {
        Host::with_ledger(
            100,
            || {
                Ok(Capacity {
                    since: None,
                    bytes: 100,
                    cores: 8,
                })
            },
            false,
            Some(Ledger::open(dir).unwrap()),
        )
    }

    #[cfg(feature = "integration")]
    #[test]
    fn stalled_usage_ledger_does_not_block_supervising_a_running_step() {
        use crate::exec::{Cancel, launch::Launcher};
        let dir = tempfile::tempdir().unwrap();
        let pool = shared_pool(dir.path());
        let client = pool.build().client(|| {});
        let _permit = client.take(10, false).unwrap();
        let launch = Launcher::unrecorded().start("step", &[dir.path()]).unwrap();
        let fifo = dir.path().join("started");
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path in this test's directory.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let cancel = Cancel::default();
        // The shell opens the FIFO for writing to announce startup, then
        // waits for input. Keep the ledger locked through cancellation AND reap.
        let _gate = pool.ledger.as_ref().unwrap().gate().unwrap();
        std::thread::scope(|s| {
            let run = s.spawn(|| {
                let mut cmd = std::process::Command::new("sh");
                cmd.args(["-c", r#"exec 3>"$1"; read line <"$1""#, "step"])
                    .arg(&fifo);
                launch.run_piped(
                    &cmd,
                    crate::cap::CapSpec::new(1 << 30).with_address_limit(false),
                    &dir.path().join("log"),
                    &cancel,
                )
            });
            let _started = std::fs::File::open(&fifo).unwrap();
            cancel.cancel();
            let result = run.join().unwrap();
            assert!(result.stopped, "{result:?}");
        });
    }

    /// hgl-ai#1530 r24: the registry's gate cannot be taken. No pool checks or writes
    /// without it, so none admits a step; once it can be taken again, they do.
    #[test]
    fn a_pool_admits_nothing_without_the_gate() {
        let dir = tempfile::tempdir().unwrap();
        let pool = shared_pool(dir.path());
        let client = pool.build().client(|| {});
        let gate = dir.path().join(LEDGER_GATE);
        std::fs::remove_file(&gate).unwrap();
        std::fs::create_dir(&gate).unwrap();
        assert!(client.take(1, false).is_none(), "no gate, no step");
        std::fs::remove_dir(&gate).unwrap();
        assert!(client.take(1, false).is_some());
    }

    /// hgl-ai#1530 r24: another pool's file that cannot be read, or that holds no byte
    /// count (torn, garbage), is no capacity, never zero.
    #[test]
    fn an_unreadable_or_malformed_ledger_entry_admits_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let pool = shared_pool(dir.path());
        let client = pool.build().client(|| {});

        // Held by a live pool, and not a number.
        let held = dir.path().join(format!("{LEDGER_PREFIX}1.1"));
        let lock = crate::lock::FileLock::try_lock(&held).unwrap().unwrap();
        for text in [
            "",
            "lots\n",
            "-5\n",
            "+5\n",
            "99",
            "9 9\n",
            "18446744073709551616\n",
        ] {
            lock.rewrite(text.as_bytes()).unwrap();
            assert!(
                client.take(1, false).is_none(),
                "{text:?} counted as nothing"
            );
        }
        lock.rewrite(b"99\n").unwrap();
        assert!(client.take(2, false).is_none(), "99 of 100 held elsewhere");
        let one = client.take(1, false).expect("1 byte is free");
        drop((one, lock));

        // An entry that cannot be opened.
        let odd = dir.path().join(format!("{LEDGER_PREFIX}2.2"));
        std::fs::create_dir(&odd).unwrap();
        assert!(client.take(1, false).is_none(), "an unreadable entry");
        std::fs::remove_dir(&odd).unwrap();
        assert!(client.take(1, false).is_some());
    }

    /// hgl-ai#1530 r24: a pool whose write fails (truncated first, as on a full disk)
    /// grants no permit, and the other pool, finding the file empty, admits nothing
    /// either. Once writes succeed, the next reservation is written and both admit
    /// against it. A release that cannot be written leaves the others admitting less.
    #[test]
    fn a_reservation_counts_only_once_it_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let (outgoing, incoming) = (shared_pool(dir.path()), shared_pool(dir.path()));
        let old = outgoing.build().client(|| {});
        let new = incoming.build().client(|| {});
        let fail = |pool: &Host, on: bool| {
            pool.ledger
                .as_ref()
                .unwrap()
                .fail_writes
                .store(on, std::sync::atomic::Ordering::SeqCst);
        };

        fail(&outgoing, true);
        assert!(old.take(60, false).is_none(), "not written, not granted");
        assert_eq!(outgoing.state.lock().unwrap().reserved, 0);
        assert!(new.take(1, false).is_none(), "a torn record is no capacity");

        fail(&outgoing, false);
        let held = old.take(60, false).expect("written now");
        assert!(new.take(41, false).is_none());
        let small = new.take(40, false).unwrap();

        // The release cannot be written: the file is left torn, so no capacity.
        fail(&outgoing, true);
        drop(held);
        drop(small);
        assert!(
            new.take(41, false).is_none(),
            "the others admit less, never more"
        );
        fail(&outgoing, false);
        let again = old
            .take(10, false)
            .expect("its next reservation rewrites it");
        assert!(new.take(90, false).is_some());
        drop(again);
    }

    /// hgl-ai#1530 r24: a write that stops part way leaves a numeric prefix of the record
    /// (`6` of `60\n`). No reader counts it as a smaller reservation: after a release
    /// written part way, and after a failed reservation whose restore is written part
    /// way, the other pool admits nothing until a whole record is written again.
    #[test]
    fn a_partly_written_record_is_never_a_smaller_count() {
        let dir = tempfile::tempdir().unwrap();
        let (outgoing, incoming) = (shared_pool(dir.path()), shared_pool(dir.path()));
        let old = outgoing.build().client(|| {});
        let new = incoming.build().client(|| {});
        let ledger = outgoing.ledger.as_ref().unwrap();
        let fail = |on: bool| {
            ledger
                .fail_writes
                .store(on, std::sync::atomic::Ordering::SeqCst)
        };
        let on_disk = || std::fs::read_to_string(&ledger.path).unwrap();

        // A release written part way: 60 still held, the file says "6".
        let held = old.take(60, false).unwrap();
        let more = old.take(15, false).unwrap();
        fail(true);
        drop(more);
        assert_eq!(on_disk(), "6");
        assert!(
            new.take(1, false).is_none(),
            "a prefix counts as no capacity"
        );
        fail(false);
        let one = old.take(1, false).expect("a whole record again");
        assert_eq!(on_disk(), "61\n");
        drop(one);
        let p = new.take(40, false).expect("40 of 100 are free");
        drop(p);

        // A reservation that fails, and whose restore of 60 also stops part way.
        fail(true);
        assert!(old.take(15, false).is_none());
        assert_eq!(outgoing.state.lock().unwrap().reserved, 60);
        assert_eq!(on_disk(), "6");
        assert!(
            new.take(1, false).is_none(),
            "a prefix counts as no capacity"
        );
        fail(false);
        let one = old.take(1, false).expect("a whole record again");
        assert!(new.take(40, false).is_none(), "61 held there");
        assert!(new.take(39, false).is_some());
        drop((one, held));
    }

    /// hgl-ai#1530 r23 (Forge 7719): both pools' last releases are written part way, so
    /// each pool's record is torn and each check stops on the other's. Once writes work
    /// again, a pool's next reservation rewrites its own record before it reads its
    /// peer's, so the two recover instead of waiting on each other for ever.
    #[test]
    fn two_torn_pools_recover_once_writes_work() {
        let dir = tempfile::tempdir().unwrap();
        let (outgoing, incoming) = (shared_pool(dir.path()), shared_pool(dir.path()));
        let old = outgoing.build().client(|| {});
        let new = incoming.build().client(|| {});
        let fail = |pool: &Host, on: bool| {
            pool.ledger
                .as_ref()
                .unwrap()
                .fail_writes
                .store(on, std::sync::atomic::Ordering::SeqCst)
        };
        let on_disk =
            |pool: &Host| std::fs::read_to_string(&pool.ledger.as_ref().unwrap().path).unwrap();

        let (a, b) = (old.take(30, false).unwrap(), new.take(20, false).unwrap());
        fail(&outgoing, true);
        fail(&incoming, true);
        drop(a);
        drop(b);
        assert_eq!(
            (on_disk(&outgoing), on_disk(&incoming)),
            ("0".into(), "0".into())
        );
        fail(&outgoing, false);
        fail(&incoming, false);

        // The first pool to try rewrites its own record, then stops on its peer's.
        assert!(
            old.take(1, false).is_none(),
            "its peer's record is still torn"
        );
        assert_eq!(on_disk(&outgoing), "0\n");
        // The peer rewrites its own, finds the first whole, and admits.
        let p = new.take(60, false).expect("the peer recovers");
        assert_eq!(on_disk(&incoming), "60\n");
        // And the first admits against it.
        assert!(old.take(41, false).is_none(), "60 held by the peer");
        let q = old.take(40, false).expect("the first recovers");
        drop((p, q));
    }

    /// hgl-ai#1530 r23 (Forge, a3cfb444): the outgoing pool tears the write of its last
    /// release and goes idle; it never reserves again. Only the blocked peer retries:
    /// its checks keep stopping on the torn record, until the idle owner's heartbeat
    /// repair rewrites the count it holds (0), after which the peer admits. A repair while
    /// writes still fail changes nothing, and one with nothing to repair writes nothing.
    #[test]
    fn an_idle_pool_repairs_its_torn_record_for_a_waiting_peer() {
        let dir = tempfile::tempdir().unwrap();
        let (outgoing, incoming) = (shared_pool(dir.path()), shared_pool(dir.path()));
        let old = outgoing.build().client(|| {});
        let new = incoming.build().client(|| {});
        let ledger = outgoing.ledger.as_ref().unwrap();
        let fail = |on: bool| {
            ledger
                .fail_writes
                .store(on, std::sync::atomic::Ordering::SeqCst)
        };
        let on_disk = || std::fs::read_to_string(&ledger.path).unwrap();

        let last = old.take(70, false).unwrap();
        fail(true);
        drop(last);
        drop(old);
        assert_eq!(on_disk(), "0");
        assert!(outgoing.repair().is_err(), "writes still fail");
        fail(false);
        for _ in 0..3 {
            assert!(
                new.take(1, false).is_none(),
                "only the peer retries: still torn"
            );
        }
        outgoing.repair().unwrap();
        assert_eq!(on_disk(), "0\n");
        let all = new
            .take(100, false)
            .expect("the peer admits after the repair");
        let before = std::fs::metadata(&ledger.path).unwrap().modified().unwrap();
        outgoing.repair().unwrap();
        assert_eq!(on_disk(), "0\n", "nothing to repair");
        assert_eq!(
            std::fs::metadata(&ledger.path).unwrap().modified().unwrap(),
            before
        );
        drop(all);
    }
}
