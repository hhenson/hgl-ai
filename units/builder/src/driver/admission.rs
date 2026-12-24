//! One pool for the native builder service on the execution host. During a handover
//! each builder process's pool also counts the steps the lane's other processes on the
//! host hold, through their [`Ledger`]s (hgl-ai#1530), instead of waiting for them to end.
use super::capacity::{Capacity, CpuWindow, Growth, Hold, Sizing};
use super::figures::Rules;
use super::peaks::Peaks;
use crate::Step;
use crate::build::{AdmissionBlock, AdmissionWait};
use crate::exec::HostError;
use crate::turn::{Turn, gates_first};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

// Unlike an Instant relative to service startup this epoch is shared by
// the incoming and outgoing process on the same host.
pub(crate) fn monotonic() -> Duration {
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
type Sample = Box<dyn Fn(&Rules) -> std::io::Result<Capacity> + Send + Sync>;
/// The resident bytes of each step, by its nonce and the [`monotonic`] time of its launch.
type Residency = Box<dyn Fn(&[(&str, Duration)]) -> Vec<Option<u64>> + Send + Sync>;
type Probe = Box<dyn Fn() -> std::io::Result<()> + Send + Sync>;

#[cfg(test)]
type Clock = Box<dyn Fn(&Host) -> Duration + Send + Sync>;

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
    /// Every build, also one that is full and so asks for no permit: a changed figure
    /// can raise its width.
    builds: BTreeMap<u64, Wake>,
    /// The most each launch has been seen to hold, local or a peer's.
    reached: BTreeMap<String, u64>,
}

/// The pool as one admission check saw it (hgl-ai#2904).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PoolView {
    pub total: u64,
    /// What the running steps are charged: residency plus the held share of
    /// their expected growth.
    pub charged: u64,
    /// What the steps with both RSS reads hold now.
    pub resident: u64,
    /// Running steps with both RSS reads, and those without (charged whole).
    pub read: u32,
    pub unread: u32,
    /// A peer's step count and RSS are unknown. A whole-pool hold also
    /// conceals how much of its ledger is charged to steps.
    missing_peer_rss: bool,
    unmapped_full_hold: bool,
    /// The pool left after the charges.
    pub pool: u64,
    /// The live sample less the held share of the running steps' expected
    /// growth: MemAvailable less the host reserve on Linux, the pool limit elsewhere.
    pub available: u64,
    pub cores: usize,
    /// What the sample measured: MemAvailable, and idle cores rather than a
    /// fixed share.
    pub mem_available: bool,
    pub idle_cores: bool,
    /// Another builder process's protected waiter of unknown size, a cleanup, a peer's
    /// whole-pool hold or a failed check.
    pub paused: bool,
    /// Reserved by the steps that passed a protected request, or that may have.
    passed: u64,
}

impl PoolView {
    /// No step runs in any builder process of the lane, as far as this check can tell.
    fn idle(&self) -> bool {
        !self.paused && self.charged == 0 && self.read == 0 && self.unread == 0
    }

    /// Whether a request may start with `free` bytes. One for the whole pool that runs alone
    /// starts with what is free: MemAvailable less the reserve is always below a pool of all
    /// memory less that reserve, so it would wait without end (hgl-ai#4491).
    fn holds(&self, bytes: u64, free: u64) -> bool {
        bytes <= free || (bytes == self.total && free > 0 && self.idle())
    }

    /// Which limit refuses `bytes`: the smaller of the two. Without a
    /// MemAvailable reading both are the pool's own accounting.
    fn refuses(&self, bytes: u64) -> AdmissionBlock {
        if self.paused {
            AdmissionBlock::Paused
        } else if !self.mem_available || (bytes > self.pool && self.pool <= self.available) {
            AdmissionBlock::MemoryPool
        } else {
            AdmissionBlock::MemAvailable
        }
    }
}

/// Which figures the host's sampler measures (hgl-ai#2904).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Measures {
    mem_available: bool,
}

/// Why a step's last request was refused, and the pool it saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Blocked {
    pub reason: AdmissionBlock,
    pub request: u64,
    /// The earlier request that goes first, for a backfill block.
    pub ahead: Option<u64>,
    /// The pool's size.
    pub total: u64,
    /// What this check saw; `None` when its gate or sample failed.
    pub view: Option<PoolView>,
}

impl Blocked {
    /// Only measured figures from this check: a failed check, an unread step
    /// or a sampler without MemAvailable or idle cores leaves its figure out.
    pub fn report(self, step: &str) -> AdmissionWait {
        let view = self.view;
        AdmissionWait {
            step: step.to_owned(),
            reason: self.reason,
            request_bytes: self.request,
            ahead_bytes: self.ahead,
            pool_bytes: self.total,
            charged_bytes: view.filter(|v| !v.unmapped_full_hold).map(|v| v.charged),
            resident_bytes: view
                .filter(|v| v.read > 0 || (v.unread == 0 && !v.missing_peer_rss))
                .map(|v| v.resident),
            unread_steps: view.map_or(0, |v| v.unread),
            available_bytes: view.filter(|v| v.mem_available).map(|v| v.available),
            idle_cores: view
                .filter(|v| v.idle_cores)
                .map(|v| u32::try_from(v.cores).unwrap_or(u32::MAX)),
        }
    }
}

type Deadline = (Duration, Duration);

/// What a waiting step asks for: at least `minimum`, and with `sizing` more as the free
/// cores and memory allow more jobs.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Ask {
    /// As when it was last tried. `need` gives it as it is now.
    minimum: u64,
    sizing: Option<Sizing>,
    /// `None` for a request of a fixed size.
    #[serde(default)]
    need: Option<Need>,
}

/// What sets the least that a step asks for besides the figures in force and its last
/// peaks. Both can change while it waits, and neither of the builders tries it then.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Need {
    /// The runs that it is measured with ([`super::peaks::scope`]). An older builder has
    /// the repository and the unit alone here.
    repo: String,
    step: String,
    cap: u64,
    /// The recipe sets that cap. An older builder does not say, and reserves it.
    #[serde(default = "yes")]
    capped: bool,
    /// `None` without a job estimate.
    job_bytes: Option<u64>,
    /// It reserves its limit, as a former builder on macOS does (hgl-ai#4486). That one
    /// cannot read a request without this.
    limit: bool,
}

impl Need {
    fn new(scope: &str, step: &Step) -> Self {
        Self {
            repo: scope.to_owned(),
            step: step.name.clone(),
            cap: step.memcap_bytes(),
            capped: step.memcap_gb.is_some(),
            job_bytes: step.memory_per_job_mib.map(|_| step.job_bytes()),
            limit: false,
        }
    }

    /// What it reserves with a number of jobs.
    fn reserves(&self, peaks: &Peaks, rules: &Rules) -> Reserves {
        let fixed = |bytes| Reserves {
            runs: vec![(bytes, 0)],
            job: 0,
            most: u64::MAX,
        };
        if self.limit {
            let whole = self.job_bytes.filter(|_| self.cap > rules.total);
            return fixed(whole.map_or(self.cap, |job| rules.total.max(job)));
        }
        let runs = peaks.recent(&self.repo, &self.step, rules.peak_runs);
        if !runs.is_empty() {
            return Reserves {
                runs: runs
                    .iter()
                    .map(|&(p, jobs)| (rules.above(p), jobs))
                    .collect(),
                job: self.job_bytes.unwrap_or(0),
                // One that needs more than the pool has it alone. Refused, it would never be
                // measured again, and its peak would never drop out (hgl-ai#4482).
                most: self.cap.min(rules.total),
            };
        }
        // Without a measured run, the recipe's own estimate for its jobs, where it has one.
        match self.job_bytes {
            Some(job) => Reserves { job, ..fixed(0) },
            None if self.capped => fixed(self.cap),
            None => fixed(self.cap.min(rules.unmeasured)),
        }
    }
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
    fn with(&self, jobs: usize) -> u64 {
        let of = |&(bytes, had): &(u64, usize)| {
            let more = self.job.saturating_mul(jobs.saturating_sub(had) as u64);
            bytes.saturating_add(more)
        };
        let highest = self.runs.iter().map(of).max().unwrap_or(0);
        highest.min(self.most)
    }

    /// As many of `jobs` as `free` bytes hold, or as reserve no more than one does, and what
    /// they reserve.
    fn within(&self, jobs: usize, free: u64) -> (usize, u64) {
        let free = free.max(self.with(1));
        let mut each = (1..=jobs).rev().map(|n| (n, self.with(n)));
        each.find(|(_, bytes)| *bytes <= free)
            .unwrap_or((jobs.min(1), self.with(1)))
    }
}

fn yes() -> bool {
    true
}

impl From<u64> for Ask {
    fn from(minimum: u64) -> Self {
        Self {
            minimum,
            sizing: None,
            need: None,
        }
    }
}

impl Ask {
    /// The least it asks for now, and the bytes with its least number of jobs. Neither
    /// depends on the idle cores: the two builders measure those at other times, and must
    /// agree on whether it may start.
    fn least(&self, peaks: &Peaks, rules: &Rules, free: Capacity) -> (u64, u64) {
        let busy = Capacity { cores: 0, ..free };
        let sizing = self.sizing.as_ref();
        let jobs = sizing.map_or(1, |s| busy.sized(s, rules.min_jobs));
        if let Some(need) = &self.need {
            let reserves = need.reserves(peaks, rules);
            return (reserves.with(1), reserves.within(jobs, free.bytes).1);
        }
        let job = sizing.and_then(|s| s.job_bytes).unwrap_or(0);
        let sized = job.saturating_mul(jobs as u64);
        (self.minimum, self.minimum.max(sized))
    }
}

/// A waiting step's place in line: when it joined, when its backfill bound ends, what
/// it asks for and how its build stands to a gate.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Place {
    since: Duration,
    deadline: Duration,
    ask: Ask,
    /// An older builder writes none and reads past it.
    #[serde(default, skip_serializing_if = "Turn::is_asked")]
    turn: Turn,
}

#[derive(PartialEq, serde::Serialize, serde::Deserialize)]
struct Protection {
    head: Deadline,
    earlier: Vec<Deadline>,
    /// Every waiting step in line, in a file of its own that older builders ignore.
    #[serde(skip)]
    places: Vec<Place>,
}

#[cfg(target_os = "macos")]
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

    fn eligible(&self) -> impl Iterator<Item = &Waiting> {
        self.queue.iter().filter(|w| w.suspended_at.is_none())
    }

    // A later join only affects peers if it expires before every earlier
    // join. Keep each such deadline paired with its own FIFO timestamp.
    fn protection(&self, bound: Duration) -> Option<Protection> {
        let places: Vec<_> = self.eligible().map(|w| w.place(bound)).collect();
        let mut pairs = places.iter().map(|p| (p.since, p.deadline));
        let head = pairs.next()?;
        let mut earliest = head.1;
        let mut earlier = Vec::new();
        for pair in pairs {
            if pair.1 < earliest {
                earliest = pair.1;
                earlier.push(pair);
            }
        }
        Some(Protection {
            head,
            earlier,
            places,
        })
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
    ask: Ask,
    turn: Turn,
    since: Duration,
    suspended_at: Option<Duration>,
    prior: WaitTime,
}

impl Waiting {
    fn place(&self, bound: Duration) -> Place {
        let remaining = bound.saturating_sub(self.prior.queued);
        Place {
            since: self.since,
            deadline: self.since.saturating_add(remaining),
            ask: self.ask.clone(),
            turn: self.turn,
        }
    }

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
    /// The protective remainder a pool publishes beyond its steps while it
    /// cleans up or holds a macOS profile, not a step (hgl-ai#2904).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hold: bool,
    /// A small step that passed a protected request (hgl-ai#3155).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    passed: bool,
}

impl Running {
    /// An older pool's remainder carries no flag: a row with no step detail
    /// in a record that holds the whole pool.
    fn is_hold(&self, whole: bool) -> bool {
        self.hold
            || (whole
                && self.jobs == 0
                && self.slice.is_none()
                && self.profile.is_none()
                && self.launched.is_none())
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
    /// The figures in force. A change holds the state lock too, so that one
    /// admission check sees one set.
    rules: RwLock<Rules>,
    /// The pool's size at the start, by the host file.
    start: u64,
    /// The largest size it has had since. A step that asks for more than a pool made
    /// smaller, but no more than this, waits for a larger one.
    largest: AtomicU64,
    /// The built-in check that asks for the most: a figure must leave room for it.
    check: Option<(String, u64)>,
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
    /// Physical memory and one build's share of the cores, which bound the figures.
    ram: u64,
    share: usize,
    measures: Measures,
    #[cfg(test)]
    clock: Option<Clock>,
    rss: Residency,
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
/// One pass over the host's processes for all `steps`: a step costs no pass of its own
/// (hgl-ai#3319).
pub(crate) fn live_rss(steps: &[(&str, Duration)]) -> Vec<Option<u64>> {
    let mut sums = vec![None; steps.len()];
    let known = |(nonce, _): &(&str, Duration)| crate::container::valid_nonce(nonce);
    let valid: Vec<_> = (0..steps.len()).filter(|i| known(&steps[*i])).collect();
    if !cfg!(target_os = "linux") || valid.is_empty() {
        return sums;
    }
    let Ok(own) = crate::procs::cgroup(std::process::id()) else {
        return sums;
    };
    let nonces: Vec<_> = valid.iter().map(|i| steps[*i].0).collect();
    let read = |pid| {
        let process = crate::procs::Process::open(pid)?;
        let step = match process.carried(crate::container::NONCE_ENV, &nonces) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                let cgroup = crate::procs::cgroup(pid)?;
                let start = process.start_token()?;
                let may_be = |i: &usize| may_be_the_steps(&own, &cgroup, start, steps[*i].1);
                return Ok(Reading::Hidden(valid.iter().map(may_be).collect()));
            }
            step => step?,
        };
        let Some(step) = step else {
            return Ok(Reading::Other);
        };
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
        // The pid is still this process, so the file was its own.
        process.signal(0)?;
        let Some(line) = status.lines().find_map(|l| l.strip_prefix("RssAnon:")) else {
            // It has given back its memory: it exits.
            return Ok(Reading::Step(step, 0));
        };
        let kib = line.split_whitespace().next().map(str::parse::<u64>);
        let kib = kib
            .and_then(Result::ok)
            .ok_or(std::io::ErrorKind::InvalidData)?;
        Ok(Reading::Step(step, kib.saturating_mul(1024)))
    };
    let found = residency(crate::procs::table(), nonces.len(), read);
    for (i, sum) in valid.iter().zip(found) {
        sums[*i] = sum;
    }
    sums
}

/// Whether a process that may not be read can be of a step launched at `launched`. It is
/// not where it is older: `start` is in clock ticks since boot, rounded down, and that
/// clock is never behind [`monotonic`]. It is not where it is outside the tree of this
/// user's service manager either: what a step starts stays in there, a detached or
/// set-user-ID helper too. Without a manager only the age tells.
fn may_be_the_steps(own: &str, cgroup: &str, start: u64, launched: Duration) -> bool {
    // SAFETY: sysconf has no preconditions.
    let ticks = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).unwrap_or(0);
    let older = ticks > 0
        && u128::from(start.saturating_add(1)) * 1_000_000_000
            <= launched.as_nanos() * u128::from(ticks);
    let manager = own
        .split_inclusive('/')
        .scan(0, |end, part| {
            *end += part.len();
            Some((*end, part))
        })
        .find(|(_, part)| part.starts_with("user@") && part.ends_with(".service/"));
    !older && manager.is_none_or(|(end, _)| cgroup.starts_with(&own[..end]))
}

/// What one process is to the steps of a pass.
enum Reading {
    /// That step's, with its resident bytes.
    Step(usize, u64),
    Other,
    /// What it holds is not known, and whether it may be each step's.
    Hidden(Vec<bool>),
}

/// For each of the `steps`, the sum of what `read` finds in the processes of `table` that
/// are its own. `None` where it can be too low: a read failed, a process that may be the
/// step's is hidden, or no process was found, though a step that was started has one. Its
/// charge then stays whole. A process that has gone holds nothing.
fn residency(
    table: std::io::Result<Vec<crate::procs::Proc>>,
    steps: usize,
    read: impl Fn(u32) -> std::io::Result<Reading>,
) -> Vec<Option<u64>> {
    let mut sums = vec![None; steps];
    let mut hidden = vec![false; steps];
    let Ok(table) = table else { return sums };
    for p in table.into_iter().filter(|p| !p.zombie) {
        match read(p.pid) {
            Ok(Reading::Step(step, bytes)) => {
                sums[step] = Some(bytes.saturating_add(sums[step].unwrap_or(0)));
            }
            Ok(Reading::Other) => {}
            Ok(Reading::Hidden(may_be)) => {
                hidden.iter_mut().zip(may_be).for_each(|(h, m)| *h |= m);
            }
            Err(e) if crate::procs::is_gone(&e) => {}
            // It may be any step's.
            Err(_) => return vec![None; steps],
        }
    }
    let sums = sums.into_iter().zip(hidden);
    sums.map(|(sum, hidden)| sum.filter(|_| !hidden)).collect()
}

impl Host {
    pub fn native(
        profiles: bool,
        #[cfg(target_os = "macos")] records: crate::exec::record::Records,
        cfg: &crate::config::Builder,
        ledger: &std::path::Path,
    ) -> std::io::Result<Arc<Self>> {
        // SAFETY: sysconf reads immutable host properties and takes no pointers.
        let pages = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) };
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let ram = u64::try_from(pages)
            .ok()
            .and_then(|p| p.checked_mul(u64::try_from(page_size).ok()?))
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                std::io::Error::other("cannot determine physical memory for step admission")
            })?;
        let cores = std::thread::available_parallelism()?.get();
        let cpu = Mutex::new(CpuWindow::default());
        let share = cores_per_build(cores, cfg.concurrency);
        let rules = Rules::new(cfg, ram)
            .map_err(|e| std::io::Error::other(format!("builder.resources: {e}")))?;
        let session = (!cfg!(target_os = "linux")).then_some(share);
        let sample = move |rules: &Rules| {
            #[cfg(target_os = "macos")]
            if profiles {
                let (cores, since, idle_measured) =
                    super::mac_cpu::free(cores, monotonic(), rules.times)?;
                return Ok(Capacity {
                    idle_measured,
                    since,
                    bytes: rules.total,
                    cores,
                });
            }
            if let Some(share) = session {
                return Ok(Capacity {
                    idle_measured: false,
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
            free.idle_measured = window.measured();
            Ok(free)
        };
        sample(&rules)?;
        let scopes = crate::cap::Method::detect() == crate::cap::Method::Scope;
        let mut pool = Self::with_rules(rules, sample, scopes, Some(Ledger::open(ledger)?));
        let host = Arc::get_mut(&mut pool).expect("new pool");
        host.rss = Box::new(live_rss);
        host.profiles = profiles;
        host.measures = Measures {
            mem_available: session.is_none() && !(cfg!(target_os = "macos") && profiles),
        };
        #[cfg(target_os = "macos")]
        {
            host.records = Some(records);
        }
        host.session_jobs = session;
        (host.ram, host.share) = (ram, share);
        host.check = Some(crate::lane::largest_check());
        let peaks = &mut host.state.get_mut().unwrap().peaks;
        peaks.share(ledger.join(PEAKS));
        peaks.kept = rules.peaks_kept;
        Ok(pool)
    }

    #[cfg(test)]
    pub fn new(total: u64, cores: usize, allows_slices: bool) -> Arc<Self> {
        Self::with_ledger(
            total,
            move || {
                Ok(Capacity {
                    idle_measured: true,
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
    pub(super) fn with_sample(
        total: u64,
        sample: impl Fn() -> std::io::Result<Capacity> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Self::with_ledger(total, sample, true, None)
    }

    /// The wake of a release, without one.
    #[cfg(test)]
    pub(super) fn wake_waiters(&self) {
        self.state.lock().unwrap().notify();
    }

    /// A scripted pool of a few bytes, where nothing is small enough to pass a
    /// protected request.
    #[cfg(test)]
    fn with_ledger(
        total: u64,
        sample: impl Fn() -> std::io::Result<Capacity> + Send + Sync + 'static,
        allows_slices: bool,
        ledger: Option<Ledger>,
    ) -> Arc<Self> {
        let rules = Rules {
            small: 0,
            passed: 0,
            ..Rules::of(total)
        };
        Self::with_rules(rules, move |_| sample(), allows_slices, ledger)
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
            start: rules.total,
            largest: AtomicU64::new(rules.total),
            check: None,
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
            ram: rules.total,
            share: usize::MAX,
            measures: Measures {
                mem_available: true,
            },
            #[cfg(test)]
            clock: None,
            rss: Box::new(|steps| vec![None; steps.len()]),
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
    pub(super) fn rules(&self) -> Rules {
        *self.rules.read().unwrap()
    }

    /// The figures in force under their settings' names, and the pool's bytes.
    pub(crate) fn figures(&self) -> (serde_json::Value, u64) {
        let rules = self.rules();
        (rules.report(), rules.total)
    }

    /// Apply `cfg` to every later admission check, those of waiting steps included. A
    /// running step keeps its grant. A bad set changes nothing, and one that makes the
    /// pool too small for a built-in check is bad: every build has those.
    pub(crate) fn adjust(&self, cfg: &crate::config::Builder) -> Result<(), String> {
        let rules = Rules::new(cfg, self.ram)?;
        if let Some((name, bytes)) = &self.check
            && rules.total < *bytes.min(&self.start)
        {
            let gib = |n: u64| n as f64 / (1u64 << 30) as f64;
            return Err(format!(
                "step_pool_gib and step_reserve_gib leave a pool of {:.1} GiB, and {name} asks for {:.1} GiB",
                gib(rules.total),
                gib(*bytes)
            ));
        }
        let mut state = self.state.lock().unwrap();
        let old = std::mem::replace(&mut *self.rules.write().unwrap(), rules);
        if old == rules {
            return Ok(());
        }
        self.largest.fetch_max(rules.total, Ordering::SeqCst);
        state.peaks.kept = rules.peaks_kept;
        if old.reprobe != rules.reprobe && rules.reprobe > 0 {
            // A countdown begun under the former bound ends within the new one. While
            // probing is off it stands still.
            let mut reprobe = self.reprobe.lock().unwrap();
            reprobe.0 = reprobe.0.min(rules.reprobe);
            reprobe.1 = reprobe.1.min(rules.reprobe);
        }
        // The deadlines that a peer reads move with the backfill bound.
        state.waiter_dirty = true;
        self.publish_dirty_waiter(&mut state);
        let State { wakes, builds, .. } = &mut *state;
        wakes.extend(builds.iter().map(|(id, wake)| (*id, wake.clone())));
        state.notify();
        drop(state);
        // The mode's text holds figures.
        self.report_mode();
        Ok(())
    }

    /// Nothing but its cap bounds a step where there is no cgroup, so its limit is no more
    /// than the pool.
    fn limits_to_pool(&self) -> bool {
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
        let rules = self.rules();
        let growth = format!(
            "{}% of remaining growth held back, at least {}% of the largest step's",
            rules.growth_percent, rules.largest_percent
        );
        if self.allows_slices {
            return format!("parallel steps (step slices; {growth})");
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
            // The builds beside each other still share the growth.
            None if cfg!(target_os = "linux") => {
                format!("serial steps (cannot distinguish process trees; {growth})")
            }
            None => "serial steps (cannot distinguish process trees)".into(),
            Some(why) => {
                // The backoff, not the countdown: the text changes only when a probe
                // ends, which reports it.
                let (_, every, failed) = self.reprobe.lock().unwrap().clone();
                let next = match (self.probe.is_some(), failed) {
                    (false, _) => String::new(),
                    (true, _) if self.rules().reprobe == 0 => "; probing is off".into(),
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
        if self.rules().reprobe == 0
            || !self.profiles
            || !self.is_serial()
            || !self.settled(&self.state.lock().unwrap())
        {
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
            // The bound may have changed while the probe ran.
            let longest = self.rules().reprobe.max(1);
            let mut reprobe = self.reprobe.lock().unwrap();
            reprobe.1 = (reprobe.1 * 2).min(longest);
            reprobe.0 = reprobe.1;
            reprobe.2 = Some(e.to_string());
        }
        self.report_mode();
        Some(result)
    }

    fn width(&self) -> usize {
        if self.allows_slices || self.profiling() {
            self.rules().parallel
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

    /// The resident bytes of each of `running`, all from one pass.
    fn residents(&self, running: &[Running]) -> Vec<Option<u64>> {
        let launched = |r: &Running| r.launched.unwrap_or_default();
        let steps: Vec<_> = running
            .iter()
            .filter_map(|r| Some((r.slice.as_deref()?, launched(r))))
            .collect();
        let mut read = (self.rss)(&steps).into_iter();
        let of = |r: &Running| r.slice.as_ref().and_then(|_| read.next().flatten());
        running.iter().map(of).collect()
    }

    /// The gate covers both ledger generations and the live memory sample.
    /// Also returns what this check saw, and the peers' waiting steps that joined
    /// before `since`.
    fn free(
        &self,
        state: &mut State,
        since: Option<Duration>,
        now: Duration,
    ) -> std::io::Result<(Capacity, PoolView, Vec<PeerPlace>)> {
        let rules = self.rules();
        let mut pool = rules.total;
        let mut running: Vec<_> = state.running.values().cloned().collect();
        let peers = match &self.ledger {
            Some(ledger) => ledger.peers(&mut running, since, now)?,
            None => Peers::default(),
        };
        let paused = peers.blocked || peers.held || state.draining;
        if paused {
            pool = 0;
        }
        // Bracket MemAvailable with the same local and peer RSS reads.
        // Credit only residency observed on both sides of the sample.
        let before = self.residents(&running);
        let mut free = self.capacity().inspect_err(|_| {
            // A failed sample ends this check, but the next one still owes any
            // peak observed before the failure.
            for (r, first) in running.iter().zip(&before) {
                if let (Some(slice), Some(bytes)) = (&r.slice, first) {
                    let peak = state.reached.entry(slice.clone()).or_default();
                    *peak = (*peak).max(*bytes);
                }
            }
        })?;
        let after = self.residents(&running);
        // Without step details the durable charge gets no RSS credit.
        let unitemized = Hold::new(peers.unitemized, 0, None, None);
        free.deduct(&mut pool, unitemized, 0);
        let mut view = PoolView {
            total: rules.total,
            charged: peers.unitemized,
            missing_peer_rss: peers.unitemized > 0 || peers.unmapped_full_hold,
            unmapped_full_hold: peers.unmapped_full_hold,
            cores: free.cores,
            mem_available: self.measures.mem_available,
            idle_cores: free.idle_measured,
            paused,
            passed: peers.unitemized,
            ..PoolView::default()
        };
        // Keep the most each live launch has held, through failed reads. One
        // that ended drops out.
        let mut reached = BTreeMap::new();
        let (mut growth, mut regrowth) = (Growth::default(), Growth::default());
        for (r, (first, last)) in running.iter().zip(before.into_iter().zip(after)) {
            let peak = r.slice.as_ref().and_then(|s| state.reached.get(s));
            let peak = peak.copied().unwrap_or(0);
            let hold = Hold::new(r.bytes, peak, first, last);
            if let Some(slice) = &r.slice {
                reached.insert(slice.clone(), peak.max(hold.seen));
            }
            view.charged = view.charged.saturating_add(hold.charged);
            if r.passed {
                view.passed = view.passed.saturating_add(r.bytes);
            }
            match hold.resident {
                Some(bytes) => {
                    view.resident = view.resident.saturating_add(bytes);
                    view.read += 1;
                }
                None => view.unread += 1,
            }
            growth.add(hold.growth);
            regrowth.add(hold.regrowth);
            free.deduct(&mut pool, hold, r.starting_jobs(free.since));
        }
        let expected = growth.held(rules.growth_percent, rules.largest_percent);
        view.charged = view.charged.saturating_add(expected);
        pool = pool.saturating_sub(expected);
        free.bytes = free
            .bytes
            .saturating_sub(regrowth.held(rules.growth_percent, rules.largest_percent));
        state.reached = reached;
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
                ProfileCheck::MissingDetails => {
                    pool = 0;
                    view.paused = true;
                }
                ProfileCheck::Unreadable(kind) => {
                    let reason = format!(
                        "cannot read charged step profile ({kind:?}). Restore the original launch record and check its permissions"
                    );
                    *pending = Some(reason.clone());
                    return Err(std::io::Error::other(reason));
                }
            }
        }
        view.pool = pool;
        view.available = free.bytes;
        free.bytes = free.bytes.min(pool);
        Ok((free, view, peers.places))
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
            self.free(&mut state, None, monotonic())?;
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
    pub(super) fn script_clock(self: &mut Arc<Self>) -> impl Fn(u64) + use<> {
        use std::sync::atomic::{AtomicU64, Ordering};
        let seconds = Arc::new(AtomicU64::new(0));
        let read = seconds.clone();
        Arc::get_mut(self).unwrap().clock = Some(Box::new(move |_| {
            Duration::from_secs(read.load(Ordering::SeqCst))
        }));
        move |at| seconds.store(at, Ordering::SeqCst)
    }

    /// Give the lane's other process the peaks that it does not have yet. False when that
    /// failed: each later check tries again, and the lane does before its process ends.
    pub(crate) fn share_peaks(&self) -> bool {
        self.publish_peaks(&mut self.state.lock().unwrap())
    }

    fn publish_peaks(&self, state: &mut State) -> bool {
        let Some(l) = self.ledger.as_ref().filter(|_| state.peaks.unshared) else {
            return true;
        };
        match l.gate() {
            Ok(_gate) => state.peaks.sync(),
            Err(e) => {
                tracing::warn!("sharing step peaks: {e}");
                false
            }
        }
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
        let mut state = self.state.lock().unwrap();
        self.publish_dirty_waiter(&mut state);
        self.publish_peaks(&mut state);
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
        let (state, _) = self
            .queued
            .wait_timeout_while(
                self.state.lock().unwrap(),
                std::time::Duration::from_secs(60),
                |s| s.queue.is_empty(),
            )
            .unwrap();
        assert!(!state.queue.is_empty(), "build never queued for admission");
    }

    pub(super) fn record(&self, scope: &str, id: &str, step: &crate::build::StepSummary) {
        let mut state = self.state.lock().unwrap();
        if state.peaks.record(scope, id, step) {
            self.publish_peaks(&mut state);
        }
    }

    /// Count what the records of former builds of `host` show that their steps used.
    pub(crate) fn learn(&self, builds: &[serde_json::Value], host: &str) {
        let mut state = self.state.lock().unwrap();
        state.peaks.learn(builds, host);
        state.notify();
    }

    pub fn build(self: &Arc<Self>) -> BuildAdmission {
        BuildAdmission {
            host: self.clone(),
            serial: Arc::default(),
            turn: Turn::default(),
        }
    }

    /// The retry of a build whose census was lost: serial to its end, whatever the
    /// pool's mode by then, as the failed step promised (hgl-ai#2364).
    pub fn retry_build(self: &Arc<Self>) -> BuildAdmission {
        BuildAdmission {
            host: self.clone(),
            serial: Arc::new(AtomicBool::new(self.profiles)),
            turn: Turn::default(),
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
    turn: Turn,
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
    /// Its steps wait as a build of `turn` does.
    pub(crate) fn of(self, turn: Turn) -> Self {
        Self { turn, ..self }
    }

    pub(super) fn width(&self) -> usize {
        self.host.build_width(&self.serial)
    }

    /// Every step this build ran so far was profiled.
    pub(super) fn profiling(&self) -> bool {
        self.host.build_profiling(&self.serial)
    }

    /// A preparation command runs alone, before the scheduler starts the plan. `show`
    /// gets what it waits for at the pool, as a waiting step does, and `None` once that
    /// wait ends, however it does.
    pub(crate) fn provision(
        &self,
        bytes: u64,
        wait: &crate::exec::ResourceWait,
        show: &mut dyn FnMut(Option<AdmissionWait>),
    ) -> Result<(Permit, usize, bool), String> {
        let mut shown = None;
        let result = self.provision_when_free(bytes, wait, |new| {
            let rules = self.host.rules();
            if rules.wait_moved(Some(&new), shown.as_ref()) {
                shown = Some(new.clone());
                show(Some(new));
            }
        });
        if shown.is_some() {
            show(None);
        }
        result
    }

    fn provision_when_free(
        &self,
        bytes: u64,
        wait: &crate::exec::ResourceWait,
        mut refused: impl FnMut(AdmissionWait),
    ) -> Result<(Permit, usize, bool), String> {
        let wake = wait.wake();
        let client = self.client(move || {
            let _ = wake.try_send(());
        });
        loop {
            wait.check()?;
            // The installer has its own client and holds its entire cap until exit.
            let mut state = self.host.state.lock().unwrap();
            let permit = if bytes > self.host.rules().total {
                if !client.awaits_pool(&mut state, 0, bytes) {
                    return Err("SDK provisioning exceeds the builder memory pool".into());
                }
                None
            } else {
                client.request(&mut state, 0, bytes, monotonic, true, |free| {
                    (
                        self.host
                            .session_jobs
                            .unwrap_or(free.cores)
                            .clamp(1, self.host.rules().sdk_jobs.min(self.host.share)),
                        bytes,
                    )
                })
            };
            drop(state);
            if let Some(permit) = permit {
                let jobs = permit.jobs;
                return Ok((permit, jobs, self.host.allows_slices));
            }
            if let Some(why) = client.blocked() {
                refused(why.report("SDK installation"));
            }
            wait.again()?;
        }
    }

    pub(super) fn client(&self, wake: impl Fn() + Send + Sync + 'static) -> Client {
        let mut state = self.host.state.lock().unwrap();
        let id = state.next_id;
        state.next_id += 1;
        let wake: Wake = Arc::new(wake);
        state.builds.insert(id, wake.clone());
        Client {
            host: self.host.clone(),
            serial: self.serial.clone(),
            turn: self.turn,
            id,
            wake,
            blocked: Mutex::default(),
        }
    }
}

pub(super) struct Client {
    host: Arc<Host>,
    serial: Arc<AtomicBool>,
    turn: Turn,
    id: u64,
    wake: Wake,
    /// Why its last request was refused.
    blocked: Mutex<Option<Blocked>>,
}

impl Client {
    /// Why the last request was refused; `None` after a grant.
    pub(super) fn blocked(&self) -> Option<Blocked> {
        *self.blocked.lock().unwrap()
    }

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

    /// The build runs all the steps its width allows, perhaps since a figure lowered
    /// it: none of its requests can be granted, so none may hold back another build.
    /// A request suspended by the serial fallback holds nothing back and stays.
    pub(super) fn withdraw_all(&self) {
        let mut state = self.host.state.lock().unwrap();
        let eligible: Vec<_> = state
            .eligible()
            .map(|w| w.key)
            .filter(|k| k.0 == self.id)
            .collect();
        self.host
            .remove_waiters(&mut state, |k| eligible.contains(&k));
    }

    /// Whether a request for more than the whole pool waits for a larger one: only where
    /// a figure made the pool smaller. It leaves the line, since it cannot start and must
    /// hold nothing back, and the next change of a figure wakes it.
    fn awaits_pool(&self, state: &mut State, index: usize, bytes: u64) -> bool {
        self.host.remove_waiters(state, |k| k == (self.id, index));
        if bytes > self.host.largest.load(Ordering::SeqCst) {
            return false;
        }
        *self.blocked.lock().unwrap() = Some(Blocked {
            reason: AdmissionBlock::MemoryPool,
            request: bytes,
            ahead: None,
            total: self.host.rules().total,
            view: None,
        });
        true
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
        if let Some(reason) = self.host.fence.get() {
            return Err(HostError::Unreachable(reason.clone()));
        }
        if width != self.width() {
            // Fallback raced preparation. The coordinator must recheck
            // running siblings and order before requesting a serial permit.
            return Ok(None);
        }
        if width == 1 {
            // A dependency or group can make an earlier step eligible after the width
            // fell to one. Only this step can run next for this build, and a later one
            // left in the queue would hold it back for good.
            self.host
                .remove_waiters(&mut state, |k| k.0 == self.id && k.1 != index);
        }
        state.peaks.refresh();
        let rules = self.host.rules();
        let need = Need::new(scope, step);
        let reserves = need.reserves(&state.peaks, &rules);
        let minimum = reserves.with(1);
        // The other ready steps, with the least that each one asks for. Only a build with
        // profiles uses it, and one that is serial here stays so.
        let profiling = self.profiling();
        let others: Vec<_> = ready
            .iter()
            .filter(|_| profiling)
            .map(|s| {
                let least = Need::new(scope, s).reserves(&state.peaks, &rules).with(1);
                (*s, least)
            })
            .collect();
        // Once queued, retries already include time spent taking the lock.
        let key = (self.id, index);
        if !state.queue.iter().any(|w| w.key == key) {
            let wait = state.paused.entry(key).or_default();
            wait.before_queue = wait
                .before_queue
                .saturating_add(self.host.now(monotonic).saturating_sub(attempted));
        }
        if minimum > rules.total {
            if self.awaits_pool(&mut state, index, minimum) {
                return Ok(None);
            }
            return Err(HostError::Failed(format!(
                "requests {minimum} bytes, host step budget is {} bytes",
                rules.total
            )));
        }
        // The part of its size that follows the capacity, as the closure below grants it.
        let sizing = step
            .memory_per_job_mib
            .is_some()
            .then(|| Sizing::new(step, starting));
        let need = Some(need);
        let ask = Ask {
            minimum,
            sizing,
            need,
        };
        let permit = self.request(&mut state, index, ask, monotonic, true, |free| {
            // A pool that can profile sizes serial steps from idle cores too.
            let jobs = match self.host.session_jobs.filter(|_| !self.host.profiles) {
                // The recipe's check keeps `min_jobs` within the step's memory.
                Some(share) => {
                    let most = share.max(step.min_jobs.map_or(0, |n| n as usize));
                    step.job_budget_mib.map_or(most, |mib| {
                        most.min(((u64::from(mib) << 20) / step.job_bytes()) as usize)
                    })
                }
                None if self.profiling() => {
                    let mut bytes = free.bytes.saturating_sub(minimum);
                    let group = |s: &Step| {
                        s.cargo_group
                            .clone()
                            .unwrap_or_else(|| "default".to_owned())
                    };
                    let mut groups = std::collections::HashSet::from([group(step)]);
                    for (candidate, least) in &others {
                        if groups.len() >= starting {
                            break;
                        }
                        if *least <= bytes && groups.insert(group(candidate)) {
                            bytes -= least;
                        }
                    }
                    free.jobs(step, groups.len(), rules.min_jobs)
                }
                None => free.jobs(step, starting, rules.min_jobs),
            };
            reserves.within(jobs, free.bytes)
        });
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

    /// Keep one queue entry per waiting step, including siblings in a busy
    /// build. A successful backfill removes only its own entry.
    fn request(
        &self,
        state: &mut State,
        index: usize,
        ask: impl Into<Ask>,
        clock: impl Fn() -> Duration,
        queue: bool,
        size: impl Fn(Capacity) -> (usize, u64),
    ) -> Option<Permit> {
        let ask = ask.into();
        let minimum = ask.minimum;
        let clock = || self.host.now(&clock);
        let requested = clock();
        let key = (self.id, index);
        let before = state.protection(self.host.rules().backfill);
        let ledger = self.host.ledger.as_ref();
        let gate = ledger.map(Ledger::gate).transpose();
        let paused = Blocked {
            reason: AdmissionBlock::Paused,
            request: minimum,
            ahead: None,
            total: self.host.rules().total,
            view: None,
        };
        let decided = match &gate {
            Ok(_) => self
                .reserve(state, key, minimum, clock(), size)
                .unwrap_or_else(|e| {
                    tracing::warn!("step admission unavailable: {e}");
                    Err(paused)
                }),
            Err(e) => {
                tracing::warn!("step admission gate unavailable: {e}");
                Err(paused)
            }
        };
        let mut permit = decided
            .map_err(|why| *self.blocked.lock().unwrap() = Some(why))
            .ok();
        if permit.is_some() {
            *self.blocked.lock().unwrap() = None;
        }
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
                waiter.ask = ask;
            } else if queue {
                state.queue.push_back(Waiting {
                    key,
                    ask,
                    turn: self.turn,
                    since: requested,
                    prior: state.paused.remove(&key).unwrap_or_default(),
                    suspended_at: None,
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
    /// A refusal says which limit refused it.
    fn reserve(
        &self,
        state: &mut State,
        key: (u64, usize),
        minimum: u64,
        now: Duration,
        size: impl Fn(Capacity) -> (usize, u64),
    ) -> std::io::Result<Result<Permit, Blocked>> {
        let ledger = self.host.ledger.as_ref();
        if let Some(l) = ledger
            && l.stale.load(std::sync::atomic::Ordering::SeqCst)
        {
            l.publish_state(state)?;
        }
        // An earlier step asks by the peaks that either builder has measured by now.
        state.peaks.sync();
        let since = state.queue.iter().find(|w| w.key == key).map(|w| w.since);
        let (free, view, peers) = self.host.free(state, since, now)?;
        let rules = self.host.rules();
        let total = rules.total;
        let refused = |reason, request, ahead| {
            Ok(Err(Blocked {
                reason,
                request,
                ahead,
                total,
                view: Some(view),
            }))
        };
        #[cfg(target_os = "macos")]
        if self.host.census_holds.load(Ordering::SeqCst) != 0 {
            return refused(AdmissionBlock::Paused, minimum, None);
        }
        if !view.holds(minimum, free.bytes) {
            return refused(view.refuses(minimum), minimum, None);
        }
        // A protected request that does not fit holds back all but small steps
        // (hgl-ai#3155). What it holds back does not in turn stop a small one.
        let may_pass =
            |bytes: u64| bytes <= rules.small && view.passed.saturating_add(bytes) <= rules.passed;
        // One line over both builder processes, so that each earlier step is held back
        // only by those before it. The path breaks a tie as it does for the peer.
        let own = ledger.map(|l| l.path.as_path());
        let (earlier, others): (Vec<_>, Vec<_>) = peers
            .iter()
            .map(|(path, p)| (Some(path.as_path()), p.clone()))
            .partition(|(path, p)| since.is_none_or(|ours| (p.since, *path) < (ours, own)));
        let mut mine = state.eligible().map(|w| (w.key, w.place(rules.backfill)));
        let before = mine.by_ref().take_while(|(k, _)| *k != key);
        let mut line: Vec<_> = before.map(|(_, p)| (own, p)).chain(earlier).collect();
        let mut later: Vec<_> = mine.map(|(_, p)| (own, p)).chain(others).collect();
        line.sort_by_key(|(path, p)| (p.since, *path));
        later.sort_by_key(|(path, p)| (p.since, *path));
        let waited = match state.queue.iter().find(|w| w.key == key) {
            Some(w) => w.elapsed(now).queued,
            None => state.paused.get(&key).map_or(Duration::ZERO, |t| t.queued),
        };
        let turn = self.turn.when(waited >= rules.backfill);
        // `None` is this step. A gate that joined later can be ahead of it, and one that
        // yields can be behind it. All steps see one order, so no two wait for each other.
        let mut all: Vec<_> = line.into_iter().map(Some).collect();
        all.push(None);
        all.extend(later.into_iter().map(Some));
        let line = gates_first(all, |w| match w {
            Some((_, p)) => p.turn.when(now >= p.deadline),
            None => turn,
        });
        let line = line.into_iter().map_while(|w| w);
        let behind = |(path, ahead): (_, u64), request| {
            if path == own {
                refused(AdmissionBlock::Backfill, request, Some(ahead))
            } else {
                refused(AdmissionBlock::Paused, request, None)
            }
        };
        let mut protected = None;
        // The peer's first step that fits but is not past its bound.
        let mut early = None;
        // As for each earlier step: with the least number of jobs.
        let (_, least) = size(Capacity { cores: 0, ..free });
        for (path, place) in line {
            let (minimum, sized) = place.ask.least(&state.peaks, &rules, free);
            // It cannot start before the pool grows again, which wakes it.
            if minimum > total {
                continue;
            }
            let first = (path, minimum);
            let fits = view.holds(minimum, free.bytes) && (protected.is_none() || may_pass(sized));
            let due = now >= place.deadline;
            if !fits && due {
                protected.get_or_insert(first);
            }
            // A gate of the other builder goes at once before a later gate and before a
            // step that yields.
            let passes = place.turn == Turn::Gate && turn != Turn::Asked;
            if fits && path != own && !due && !passes {
                early.get_or_insert(first);
            } else if fits || (protected.is_some() && !may_pass(least)) {
                return behind(first, least);
            }
        }
        // A step that passes a protected request takes no more jobs than it may pass with.
        let room = match protected {
            Some(_) => rules.small.min(rules.passed.saturating_sub(view.passed)),
            None => u64::MAX,
        };
        let (jobs, bytes) = size(Capacity {
            bytes: free.bytes.min(room),
            ..free
        });
        if !view.holds(bytes, free.bytes) {
            return refused(view.refuses(bytes), bytes, None);
        }
        let passed = protected.is_some();
        if let Some(first) = protected {
            if !may_pass(bytes) {
                return behind(first, bytes);
            }
            // Until a request is protected the two processes backfill freely. Passing one
            // is an exception, and an earlier step that fits has the first claim to it.
            if let Some(first) = early {
                return behind(first, bytes);
            }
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
                hold: false,
                passed,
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
            return refused(AdmissionBlock::Paused, bytes, None);
        }
        Ok(Ok(Permit {
            waited: Duration::ZERO,
            host: self.host.clone(),
            id,
            jobs,
            reserved: bytes,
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
    pub fn profile(&self, nonce: &str, reserved: u64) -> std::io::Result<()> {
        self.register(|r| {
            if reserved != r.bytes {
                return Err(std::io::Error::other(
                    "profile record differs from its reservation",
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
        state.builds.remove(&self.id);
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
    /// The pool's size when it was granted: a later change moves no running step's limit.
    pool: u64,
    pub(super) track_profile: bool,
    #[cfg(test)]
    free: Capacity,
}

impl Permit {
    pub(super) fn session_limit(&self, cap: u64) -> u64 {
        if self.host.limits_to_pool() {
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
/// The lane's step peaks, shared by its processes on this host (hgl-ai#3149).
const PEAKS: &str = ".peaks";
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

/// Beside the waiter's deadlines, every step in line with its size (hgl-ai#3155). While
/// it cannot be read, a protected request there pauses the other builder's grants.
fn asks(path: &std::path::Path) -> std::path::PathBuf {
    path.with_file_name(format!(
        ".asks{}",
        path.file_name().unwrap().to_string_lossy()
    ))
}

/// A peer's waiting step and the peer's ledger path.
type PeerPlace = (std::path::PathBuf, Place);

#[derive(Default)]
struct Peers {
    /// A protected waiter of unknown size goes first.
    blocked: bool,
    /// The waiters of known size, also those that joined after ours: a gate can be one.
    places: Vec<PeerPlace>,
    /// A pool holds the whole of it: cleanup or a macOS profile handover.
    held: bool,
    #[cfg(target_os = "macos")]
    draining: bool,
    /// Durable reservations from peers without readable step details.
    unitemized: u64,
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
        let _ = std::fs::remove_file(asks(&path));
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
        // Without this file the deadlines alone count, so remove it first and write it
        // last: a write that stops part way never leaves old sizes in force.
        remove_if_present(asks(&self.path))?;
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
            std::fs::write(asks(&self.path), serde_json::to_vec(&protection.places)?)?;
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
        // Preserve each real profile's exact reservation for takeover checks.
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
                hold: true,
                passed: false,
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
                    let _ = std::fs::remove_file(asks(&path));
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
                    let before = |start: Duration| {
                        since.is_none_or(|ours| (start, &path) < (ours, &self.path))
                    };
                    let blocks = |(start, deadline): Deadline| now >= deadline && before(start);
                    let mut blocked = blocks(head);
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
                        blocked |= extra.earlier.into_iter().any(blocks);
                    }
                    // An older owner reusing the path leaves the sizes of another line.
                    let places = std::fs::read(asks(&path))
                        .ok()
                        .and_then(|data| serde_json::from_slice::<Vec<Place>>(&data).ok())
                        .filter(|line| {
                            line.first()
                                .is_some_and(|first| (first.since, first.deadline) == head)
                        });
                    match places {
                        Some(line) => {
                            let line = line.into_iter().map(|p| (path.clone(), p));
                            peers.places.extend(line);
                        }
                        None => peers.blocked |= blocked,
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
            // A record that holds the whole pool closes admission as a hold,
            // not as steps or usage (hgl-ai#2904).
            #[cfg(target_os = "macos")]
            let whole = bytes >= MAX_POOL_BYTES;
            #[cfg(not(target_os = "macos"))]
            let whole = bytes == u64::MAX;
            if let Some(entries) = entries {
                for row in entries {
                    if row.is_hold(whole) {
                        peers.held = true;
                    } else {
                        running.push(row);
                    }
                }
            } else {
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
                if whole {
                    peers.held = true;
                    peers.unmapped_full_hold = true;
                } else {
                    peers.unitemized = peers.unitemized.saturating_add(bytes);
                }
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
            let _ = std::fs::remove_file(asks(&self.path));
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
    fn sdk_preparation_holds_a_step_permit_and_observes_cancellation() {
        let mut host = Host::new(100, 6, true);
        rules_of(&mut host).sdk_jobs = cores_per_build(6, 2);
        let policy = host.build();
        let cancel = crate::exec::Cancel::default();
        let wait = crate::exec::ResourceWait::new(&cancel);
        let (permit, jobs, slices) = policy.provision(70, &wait, &mut |_| ()).unwrap();
        assert_eq!(jobs, 3);
        assert!(slices);
        let client = policy.client(|| {});
        assert!(client.take(40, false).is_none());
        cancel.cancel();
        assert_eq!(
            policy.provision(40, &wait, &mut |_| ()).err().as_deref(),
            Some("stopped")
        );
        drop(permit);
        assert!(client.take(40, false).is_some());
    }

    #[test]
    fn expected_peak_is_reserved_before_spawn_in_both_pools() {
        let dir = tempfile::tempdir().unwrap();
        let pool = || {
            Host::with_ledger(
                32 << 30,
                || {
                    Ok(Capacity {
                        idle_measured: true,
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
        passed.peak_bytes = Some(20 << 30);
        passed.jobs = Some(16);
        passed.peak_at_us = Some(1);
        host.record("demo", "20261222-100000-aaaaaa", &passed);
        let large = a.admit(1, "demo", &step, 2).unwrap().unwrap();
        assert_eq!(host.state.lock().unwrap().reserved, 22 << 30);
        assert!(b.take(11 << 30, false).is_none());
        drop(large);
        assert!(b.take(32 << 30, false).is_some());
    }

    #[test]
    fn peer_rss_offsets_growth_only_and_old_ledgers_remain_conservative() {
        let dir = tempfile::tempdir().unwrap();
        let outgoing = shared_pool(dir.path());
        let mut incoming = Host::with_ledger(
            100,
            || {
                Ok(Capacity {
                    idle_measured: true,
                    since: None,
                    bytes: 50,
                    cores: 16,
                })
            },
            true,
            Some(Ledger::open(dir.path()).unwrap()),
        );
        Arc::get_mut(&mut incoming).unwrap().rss =
            each(|name, _| (name == "resident").then_some(60));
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

    thread_local! {
        // Admission reads residency on the requesting thread.
        static RESIDENT: std::cell::RefCell<BTreeMap<String, u64>> = Default::default();
        // Scripted outcomes of the next reads, `false` failing one: either
        // side of a bracket. Reads past the script succeed.
        static SCRIPT: std::cell::RefCell<std::collections::VecDeque<bool>> = Default::default();
    }

    fn resident(slice: &str, _: Duration) -> Option<u64> {
        if SCRIPT.with(|s| s.borrow_mut().pop_front()) == Some(false) {
            return None;
        }
        RESIDENT.with(|r| r.borrow().get(slice).copied())
    }

    fn each(read: fn(&str, Duration) -> Option<u64>) -> Residency {
        Box::new(move |steps| steps.iter().map(|(nonce, at)| read(nonce, *at)).collect())
    }

    fn script(reads: &[bool]) {
        SCRIPT.with(|s| *s.borrow_mut() = reads.iter().copied().collect());
    }

    fn set_resident(slice: &str, bytes: u64) {
        RESIDENT.with(|r| r.borrow_mut().insert(slice.into(), bytes));
    }

    fn unread(slice: &str) {
        RESIDENT.with(|r| r.borrow_mut().remove(slice));
    }

    fn rules_of(host: &mut Arc<Host>) -> &mut Rules {
        Arc::get_mut(host).unwrap().rules.get_mut().unwrap()
    }

    /// A pool whose sample reads `available`, reading RSS from [`RESIDENT`].
    fn measured_pool(total: u64, available: Arc<Mutex<u64>>, ledger: Option<Ledger>) -> Arc<Host> {
        let sample = move || {
            Ok(Capacity {
                idle_measured: true,
                since: None,
                bytes: *available.lock().unwrap(),
                cores: 16,
            })
        };
        let mut host = Host::with_ledger(total, sample, true, ledger);
        Arc::get_mut(&mut host).unwrap().rss = each(resident);
        host
    }

    /// What an admission check leaves to a new step.
    fn left(host: &Host) -> u64 {
        let mut state = host.state.lock().unwrap();
        host.free(&mut state, None, Duration::ZERO).unwrap().0.bytes
    }

    /// hgl-ai#3008: a step past its peak holds what it holds plus the growth
    /// still expected, so a waiting build gets the rest of the pool.
    #[test]
    fn steps_past_their_peak_leave_the_pool_to_waiting_builds() {
        // MemAvailable is ample here; the pool's accounting decides.
        let host = measured_pool(100, Arc::new(Mutex::new(200)), None);
        let (a, b, c) = (
            host.build().client(|| {}),
            host.build().client(|| {}),
            host.build().client(|| {}),
        );
        let first = a.take(60, false).unwrap();
        first
            .registration()
            .record_start(Some("past-peak".into()), Duration::ZERO);
        set_resident("past-peak", 55);
        // Rising toward its 60: charged in full.
        assert!(b.take(50, false).is_none());
        assert_eq!(left(&host), 40);
        // It reached 55 and fell back to 10: 10 held and 5 still expected.
        set_resident("past-peak", 10);
        let second = b.take(50, false).expect("the pool holds 15 for it now");
        // The new step has no reading yet: its whole 50 counts.
        assert!(c.take(36, false).is_none());
        assert_eq!(left(&host), 35);
        let third = c.take(35, false).unwrap();
        drop(third);
        drop(second);
        // Back near its peak it owes the reservation again; past it, what it holds.
        set_resident("past-peak", 58);
        assert_eq!(left(&host), 40);
        set_resident("past-peak", 70);
        assert_eq!(left(&host), 30);
        drop(first);
        assert!(c.take(100, false).is_some());
        assert!(host.state.lock().unwrap().reached.is_empty());
    }

    /// The peak discount must not spend the MemAvailable margin: a step that fell
    /// from 55 of its 60 to 10 can peak again while a competing grant runs. At 100
    /// percent MemAvailable covers its whole regrowth to the grant, also while a
    /// retry relaunches on the same permit.
    #[test]
    fn a_second_peak_after_a_competing_grant_stays_above_the_floor() {
        // 90 above the floor while A holds 10: 100 for steps in all.
        let available = Arc::new(Mutex::new(90));
        let mut host = measured_pool(100, available.clone(), None);
        rules_of(&mut host).growth_percent = 100;
        let (a, b) = (host.build().client(|| {}), host.build().client(|| {}));
        let first = a.take(60, false).unwrap();
        first
            .registration()
            .record_start(Some("first".into()), Duration::ZERO);
        set_resident("first", 55);
        left(&host);
        set_resident("first", 10);
        // The pool would lend 85 (15 charged); MemAvailable lends 40.
        assert!(b.take(41, false).is_none());
        let why = b.blocked().unwrap();
        let view = why.view.unwrap();
        assert_eq!(why.reason, AdmissionBlock::MemAvailable);
        assert_eq!((view.pool, view.available, view.charged), (85, 40, 15));
        let second = b.take(40, false).expect("within the floor");
        second
            .registration()
            .record_start(Some("second".into()), Duration::ZERO);
        // A peaks again at 55 while B uses all 40 of its grant: 95 of 100.
        set_resident("first", 55);
        set_resident("second", 40);
        *available.lock().unwrap() = 90 - 45 - 40;
        assert_eq!(left(&host), 0);
        // A retry relaunches on A's permit before its new launch is reported:
        // the old one reads empty, and MemAvailable covers the whole grant.
        set_resident("first", 0);
        *available.lock().unwrap() = 90 - 40 + 10;
        assert_eq!(left(&host), 0);
        drop((first, second));
    }

    /// hgl-ai#3066: running steps reach their peaks at different times, so the
    /// pool and MemAvailable hold back the same share of their summed growth,
    /// and a waiting build starts on the rest.
    #[test]
    fn many_running_steps_hold_back_a_share_of_their_summed_growth() {
        // Five steps of 20 hold 4 each: 80 may still come. A sixth asks for 50.
        for (percent, held) in [(None, 20), (Some(0), 16), (Some(50), 40), (Some(100), 80)] {
            // Either limit alone: the pool's 100 less the 20 held, or the 80
            // that MemAvailable reads with the 20 already gone.
            for (total, available) in [(100, 1000), (1000, 80)] {
                let sampled = Arc::new(Mutex::new(1000));
                let mut host = measured_pool(total, sampled.clone(), None);
                if let Some(percent) = percent {
                    rules_of(&mut host).growth_percent = percent;
                }
                let running = host.build().client(|| {});
                let waiting = host.build().client(|| {});
                let steps: Vec<_> = (0..5).map(|_| running.take(20, false).unwrap()).collect();
                for (n, step) in steps.iter().enumerate() {
                    let slice = format!("joint-{n}");
                    set_resident(&slice, 4);
                    step.registration()
                        .record_start(Some(slice), Duration::ZERO);
                }
                *sampled.lock().unwrap() = available;
                assert_eq!(left(&host), 80 - held, "{percent:?} of {total}");
                assert_eq!(waiting.take(50, false).is_some(), held <= 30, "{percent:?}");
                // A step without a reading counts whole, outside the share: 20
                // more against MemAvailable, 16 more than its residency in the pool.
                unread("joint-0");
                let rest = (64 * u64::from(percent.unwrap_or(25)))
                    .div_ceil(100)
                    .max(16);
                let whole = if total == 100 { 100 - 36 } else { 80 - 20 };
                assert_eq!(
                    left(&host),
                    u64::saturating_sub(whole, rest),
                    "{percent:?} of {total}"
                );
                drop(steps);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_native_pool_loads_the_growth_percent() {
        let native = |set| {
            let dir = tempfile::tempdir().unwrap();
            let cfg = crate::config::Builder {
                concurrency: 1,
                step_pool_gib: Some(1),
                step_reserve_gib: Some(0),
                step_growth_percent: set,
                ..Default::default()
            };
            Host::native(false, &cfg, dir.path())
        };
        for (set, percent) in [(None, 25), (Some(0), 0), (Some(100), 100)] {
            let host = native(set).unwrap();
            let rules = host.rules();
            assert_eq!(rules.growth_percent, percent);
            assert_eq!((rules.small, rules.passed), (1 << 30, 4 << 30));
            // With step slices or without, as the machine has them.
            let growth =
                format!("{percent}% of remaining growth held back, at least 100% of the largest");
            assert!(host.mode().contains(&growth), "{}", host.mode());
            for (slices, start) in [(true, "parallel steps ("), (false, "serial steps (")] {
                let mut host = Host::new(100, 32, slices);
                rules_of(&mut host).growth_percent = percent;
                let mode = host.mode();
                assert!(mode.starts_with(start) && mode.contains(&growth), "{mode}");
            }
        }
        let refused = native(Some(101)).err().unwrap().to_string();
        assert!(refused.contains("from 0 to 100"), "{refused}");
    }

    /// hgl-ai#3128: the owner corrects a figure that holds a step, and the same process
    /// starts it. A running step keeps its grant and its limit.
    #[test]
    fn a_held_step_starts_when_the_figure_that_holds_it_changes() {
        use crate::config::Builder;
        let cfg = |change: fn(&mut Builder)| {
            let mut cfg = Builder {
                step_pool_gib: Some(4),
                step_reserve_gib: Some(0),
                ..Default::default()
            };
            change(&mut cfg);
            cfg
        };
        const G: u64 = 1 << 30;
        let pool = || {
            let rules = Rules::new(&cfg(|_| {}), 64 * G).unwrap();
            let sample = |rules: &Rules| {
                Ok(Capacity {
                    idle_measured: true,
                    since: None,
                    bytes: 64 * G - rules.reserve,
                    cores: 16,
                })
            };
            let mut host = Host::with_rules(rules, sample, true, None);
            Arc::get_mut(&mut host).unwrap().ram = 64 * G;
            host
        };
        // A step of `held` runs, one of `first` waits past the bound, and `next` waits
        // behind it, until the change.
        type Case = (u64, u64, u64, fn(&mut Builder), bool);
        let cases: [Case; 5] = [
            (3, 2, 2, |c| c.step_pool_gib = Some(5), false),
            (3, 2, 2, |c| c.step_pool_gib = Some(0), false),
            (1, 4, 2, |c| c.step_backfill_seconds = Some(0), true),
            (1, 4, 2, |c| c.step_backfill_seconds = Some(600), true),
            (1, 4, 2, |c| c.step_small_mib = Some(2048), true),
        ];
        for (n, (held, first, next, change, passes)) in cases.into_iter().enumerate() {
            let mut host = pool();
            let time = host.script_clock();
            let woken = Arc::new(AtomicUsize::new(0));
            let count = woken.clone();
            let running = host.build().client(|| {}).take(held * G, false).unwrap();
            let ahead = host.build().client(|| {});
            let waiting = host.build().client(move || {
                count.fetch_add(1, Ordering::SeqCst);
            });
            assert!(ahead.take(first * G, true).is_none(), "{n}");
            time(120);
            assert!(waiting.take(next * G, true).is_none(), "{n}");
            // A bad set changes nothing and wakes nobody.
            let before = host.figures();
            assert!(
                host.adjust(&cfg(|c| c.step_growth_percent = Some(101)))
                    .is_err()
            );
            assert!(
                host.adjust(&cfg(|c| c.step_reserve_gib = Some(64)))
                    .is_err()
            );
            assert_eq!((host.figures(), woken.load(Ordering::SeqCst)), (before, 0));
            host.adjust(&cfg(change)).unwrap();
            assert_eq!(woken.load(Ordering::SeqCst), 1, "{n}");
            let started = if passes { &waiting } else { &ahead };
            let bytes = if passes { next } else { first };
            assert!(started.take(bytes * G, true).is_some(), "{n}");
            assert_eq!(host.state.lock().unwrap().reserved, held * G);
            // The same set again is no change.
            assert!(waiting.take(64 * G, true).is_none());
            host.adjust(&cfg(change)).unwrap();
            assert_eq!(woken.load(Ordering::SeqCst), 1, "{n}");
            drop(running);
        }
        // A smaller pool than its grant: the running step keeps its enforced limit.
        let mut host = pool();
        Arc::get_mut(&mut host).unwrap().session_jobs = Some(4);
        let client = host.build().client(|| {});
        let running = client.take(3 * G, false).unwrap();
        host.adjust(&cfg(|c| c.step_pool_gib = Some(1))).unwrap();
        assert_eq!(running.session_limit(3 * G), 3 * G);
        assert!(client.take(G, false).is_none());
    }

    /// hgl-ai#3154: a builder that started before the only run measuring a step
    /// ended asked for the step's whole cap until its own first pass.
    #[test]
    fn a_running_builder_uses_the_peak_its_peer_measured() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::Builder {
            concurrency: 1,
            step_pool_gib: Some(1),
            step_reserve_gib: Some(0),
            ..Default::default()
        };
        let open = || {
            Host::native(
                cfg!(target_os = "macos"),
                #[cfg(target_os = "macos")]
                crate::exec::record::Records::new(dir.path().join("records")),
                &cfg,
                dir.path(),
            )
            .unwrap()
        };
        let (outgoing, incoming) = (open(), open());
        let step = step("");
        let client = incoming.build().client(|| {});
        let asks = || match client.admit(0, "demo", &step, 1) {
            Err(HostError::Failed(why)) => why,
            _ => panic!("the pool holds 1 GiB"),
        };
        assert!(asks().starts_with(&format!("requests {} bytes", 40u64 << 30)));
        let mut done = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
        done.peak_bytes = Some(200 << 20);
        done.peak_at_us = Some(1);
        outgoing.record("demo", "20261222-084810-e20dc0", &done);
        // Now the pool can hold it, whatever the host has free at this moment.
        assert!(client.admit(0, "demo", &step, 1).is_ok());
    }

    /// A request that a former builder on macOS publishes asks for its whole limit there,
    /// so a step of this one that fits beside its peak alone must not go first.
    #[test]
    fn a_former_builders_request_counts_with_the_limit_it_reserves() {
        let mut peaks = Peaks::default();
        let mut ran = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
        (ran.peak_bytes, ran.peak_at_us) = (Some(1 << 30), Some(1));
        assert!(peaks.record("demo", "run", &ran));
        let rules = Rules::of(48 << 30);
        let ours = serde_json::to_value(Need::new("demo", &step(""))).unwrap();
        // It cannot read a request that lacks this.
        assert_eq!(ours["limit"], false);
        let mut former = ours.clone();
        former["limit"] = true.into();
        let least = |need| {
            let need: Need = serde_json::from_value(need).unwrap();
            need.reserves(&peaks, &rules).with(1)
        };
        assert_eq!(least(ours), (1 << 30) + (256 << 20));
        assert_eq!(least(former), 40 << 30);
    }

    /// hgl-ai#4486: a former builder compares each profile's record with what its step
    /// reserves, by the check that is still here. Where the two differ it stops its pool
    /// for good. A step that reserves less than its limit must not do that.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_step_that_reserves_its_peak_leaves_a_former_builders_pool_running() {
        use crate::exec::record::{Container, Record, Records};
        let dir = tempfile::tempdir().unwrap();
        let records = Records::new(dir.path().join("records"));
        let pool = || {
            let (total, ledger) = (48 << 30, Ledger::open(dir.path()).unwrap());
            let sample = move || {
                Ok(Capacity {
                    idle_measured: true,
                    since: None,
                    bytes: total,
                    cores: 8,
                })
            };
            let mut host = Host::with_ledger(total, sample, false, Some(ledger));
            let pool = Arc::get_mut(&mut host).unwrap();
            pool.profiles = true;
            pool.records = Some(records.clone());
            host
        };
        let (former, next) = (pool(), pool());
        let mut ran = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
        (ran.peak_bytes, ran.peak_at_us) = (Some(1 << 30), Some(1));
        next.record("demo", "run", &ran);
        let (old, new) = (former.build().client(|| {}), next.build().client(|| {}));
        let step = step("");
        // As the builder records a step now, and with the record of a profile.
        for profile in [false, true] {
            // The former one's step has its limit.
            let running = old.take(40 << 30, false).unwrap();
            let held = new.admit(0, "demo", &step, 1).unwrap().unwrap();
            let reserved = (1 << 30) + (256 << 20);
            assert_eq!(held.reserved, reserved);
            assert_eq!(held.session_limit(step.memcap_bytes()), 40 << 30);
            let nonce = "0123456789abcdef0123456789abcdef";
            let container = if profile {
                held.registration().profile(nonce, reserved).unwrap();
                Container::Profile {
                    sid: 123,
                    leader: 456,
                    cap_bytes: reserved,
                }
            } else {
                Container::Session {
                    sid: Some(123),
                    leader: Some(456),
                }
            };
            let record = records
                .create(Record {
                    nonce: nonce.into(),
                    what: "step".into(),
                    owner: std::process::id(),
                    roots: vec![],
                    boot: None,
                    slice: None,
                    container,
                })
                .unwrap();
            former.repair().unwrap();
            assert!(former.fence.get().is_none() && former.cleanup_pending().is_none());
            // Its next step starts beside this one, unless a profile holds the whole pool.
            let beside = old.take(1 << 30, false);
            assert_eq!(beside.is_some(), !profile);
            drop(beside);
            record.remove().unwrap();
            drop((held, running));
            assert!(old.take(48 << 30, false).is_some());
            assert!(former.fence.get().is_none());
        }
    }

    /// A failed read after a good sample, on either side of the MemAvailable
    /// sample, gets no RSS credit and no peak discount. The read that succeeded
    /// still counts, above the grant too, and stays its peak. The step is this
    /// pool's own, or a peer's in its ledger.
    #[test]
    fn a_failed_read_after_a_good_sample_charges_the_whole_grant() {
        for peer in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let ledger = peer.then(|| Ledger::open(dir.path()).unwrap());
            let host = measured_pool(100, Arc::new(Mutex::new(200)), ledger);
            let owner = if peer {
                shared_pool(dir.path())
            } else {
                host.clone()
            };
            let (a, b) = (owner.build().client(|| {}), host.build().client(|| {}));
            let held = a.take(60, false).unwrap();
            held.registration()
                .record_start(Some("flaky".into()), Duration::ZERO);
            let charged = |reads: &[bool]| {
                script(reads);
                100 - left(&host)
            };
            set_resident("flaky", 55);
            assert_eq!(charged(&[]), 60);
            set_resident("flaky", 10);
            assert_eq!(charged(&[]), 15);
            // The read after MemAvailable fails, then the one before, then both.
            assert_eq!(charged(&[true, false]), 60);
            assert_eq!(charged(&[false, true]), 60);
            assert_eq!(charged(&[false, false]), 60);
            // Above the grant, either half alone counts and is kept.
            set_resident("flaky", 80);
            assert_eq!(charged(&[true, false]), 80);
            script(&[true, false]);
            assert!(b.take(40, false).is_none(), "20 left beside the 80");
            assert_eq!(charged(&[false, false]), 80);
            set_resident("flaky", 90);
            assert_eq!(charged(&[false, true]), 90);
            // No reading at all: the most it held.
            unread("flaky");
            assert_eq!(charged(&[]), 90);
            // A good read again keeps the peak it reached.
            set_resident("flaky", 10);
            assert_eq!(charged(&[]), 10);
            drop(held);
        }
    }

    /// A check whose own sample fails still keeps the peak it read first.
    #[test]
    fn a_failed_capacity_sample_keeps_the_first_rss() {
        for peer in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let fail = Arc::new(AtomicBool::new(false));
            let failing = fail.clone();
            let sample = move || {
                if failing.load(Ordering::SeqCst) {
                    return Err(std::io::Error::other("scripted sample failure"));
                }
                Ok(Capacity {
                    idle_measured: true,
                    since: None,
                    bytes: 200,
                    cores: 16,
                })
            };
            let ledger = peer.then(|| Ledger::open(dir.path()).unwrap());
            let mut host = Host::with_ledger(100, sample, true, ledger);
            Arc::get_mut(&mut host).unwrap().rss = each(resident);
            let owner = if peer {
                shared_pool(dir.path())
            } else {
                host.clone()
            };
            let (running, waiting) = (owner.build().client(|| {}), host.build().client(|| {}));
            let held = running.take(60, false).unwrap();
            held.registration()
                .record_start(Some("spike".into()), Duration::ZERO);
            set_resident("spike", 80);
            fail.store(true, Ordering::SeqCst);
            assert!(waiting.take(20, false).is_none());
            unread("spike");
            fail.store(false, Ordering::SeqCst);
            assert!(waiting.take(40, false).is_none(), "peer={peer}");
            assert!(waiting.take(20, false).is_some());
            drop(held);
        }
    }

    /// r5 on #2914: a peer's whole-pool hold (cleanup, or a macOS profile
    /// handover) still closes admission, reported as paused, and is neither a
    /// step nor usage, flagged or from an older pool without the flag.
    #[test]
    fn a_peer_hold_is_paused_not_a_step() {
        for legacy in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let outgoing = shared_pool(dir.path());
            let mut incoming = Host::with_ledger(
                100,
                || {
                    Ok(Capacity {
                        idle_measured: true,
                        since: None,
                        bytes: 200,
                        cores: 16,
                    })
                },
                true,
                Some(Ledger::open(dir.path()).unwrap()),
            );
            Arc::get_mut(&mut incoming).unwrap().rss = each(resident);
            let old = outgoing.build().client(|| {});
            let new = incoming.build().client(|| {});
            let held = old.take(8, false).unwrap();
            held.registration()
                .record_start(Some("handover".into()), Duration::ZERO);
            set_resident("handover", 6);
            let ledger = outgoing.ledger.as_ref().unwrap();
            {
                let mut state = outgoing.state.lock().unwrap();
                state.draining = true;
                let _gate = ledger.gate().unwrap();
                ledger.publish_state(&state).unwrap();
            }
            assert_eq!(
                std::fs::read_to_string(&ledger.path).unwrap(),
                format!("{}\n", u64::MAX)
            );
            if legacy {
                let path = details(&ledger.path);
                let mut rows: Vec<serde_json::Value> =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                for row in &mut rows {
                    row.as_object_mut().unwrap().remove("hold");
                }
                std::fs::write(&path, serde_json::to_vec(&rows).unwrap()).unwrap();
            }
            assert!(new.take(1, false).is_none());
            let why = new.blocked().unwrap();
            let view = why.view.unwrap();
            assert_eq!(why.reason, AdmissionBlock::Paused, "legacy {legacy}");
            assert_eq!(
                (
                    view.charged,
                    view.resident,
                    view.read,
                    view.unread,
                    view.pool
                ),
                (8, 6, 1, 0, 0),
                "legacy {legacy}"
            );
            std::fs::write(details(&ledger.path), b"[").unwrap();
            assert!(new.take(1, false).is_none());
            let report = new.blocked().unwrap().report("compile");
            assert_eq!(report.reason, AdmissionBlock::Paused);
            assert_eq!(report.charged_bytes, None);
            assert_eq!((report.resident_bytes, report.unread_steps), (None, 0));
            outgoing.state.lock().unwrap().draining = false;
            drop(held);
        }
    }

    /// r5 on #2914: before its first tick delta a pool assumes every core is
    /// idle; the wait reports no idle cores until a real reading.
    #[test]
    fn idle_cores_show_only_from_the_first_tick_delta() {
        let reading = Arc::new(Mutex::new(None::<Capacity>));
        let sampled = reading.clone();
        let host = Host::with_ledger(
            100,
            move || Ok(sampled.lock().unwrap().expect("a scripted reading")),
            true,
            None,
        );
        let (busy, waiting) = (host.build().client(|| {}), host.build().client(|| {}));
        let mut cpu = CpuWindow::default();
        let mut idle_at = |ms, stat| {
            let cores = cpu.update(128, Duration::from_millis(ms), stat).unwrap();
            *reading.lock().unwrap() = Some(Capacity {
                bytes: 100,
                cores,
                idle_measured: cpu.measured(),
                since: cpu.since,
            });
            assert!(waiting.take(50, false).is_none());
            waiting.blocked().unwrap().report("compile").idle_cores
        };
        let _held = {
            *reading.lock().unwrap() = Some(Capacity {
                bytes: 100,
                cores: 128,
                idle_measured: false,
                since: None,
            });
            busy.take(60, false).unwrap()
        };
        // Busy ticks only: 128 assumed at first and at 100 ms, 0 measured at 251.
        assert_eq!(idle_at(0, "cpu 0 0 0 0"), None);
        assert_eq!(idle_at(100, "cpu 12800 0 0 0"), None);
        assert_eq!(idle_at(251, "cpu 32128 0 0 0"), Some(0));
    }

    #[test]
    fn a_refusal_names_the_limit_and_reports_only_measured_figures() {
        let fail = Arc::new(AtomicBool::new(false));
        let failing = fail.clone();
        let mut host = Host::with_ledger(
            100,
            move || {
                if failing.load(Ordering::SeqCst) {
                    return Err(std::io::Error::other("scripted sample failure"));
                }
                Ok(Capacity {
                    idle_measured: true,
                    since: None,
                    bytes: 100,
                    cores: 16,
                })
            },
            true,
            None,
        );
        Arc::get_mut(&mut host).unwrap().rss = each(resident);
        let a = host.build().client(|| {});
        let b = host.build().client(|| {});
        let held = a.take(60, false).unwrap();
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
        assert_eq!(a.blocked().unwrap().reason, AdmissionBlock::MemoryPool);
        // Five bytes fit, but the head has waited past the bound.
        assert!(ask(&b, 0, 5, 121).is_none());
        let why = b.blocked().unwrap();
        assert_eq!(
            (why.reason, why.request, why.ahead),
            (AdmissionBlock::Backfill, 5, Some(70))
        );
        let report = why.report("fmt");
        assert_eq!(report.step, "fmt");
        assert_eq!(report.reason, AdmissionBlock::Backfill);
        assert_eq!(
            (
                report.request_bytes,
                report.ahead_bytes,
                report.pool_bytes,
                report.charged_bytes,
                report.available_bytes,
                report.idle_cores
            ),
            (5, Some(70), 100, Some(60), Some(40), Some(16))
        );
        // The held step has no slice: no RSS figure, one unread step.
        assert_eq!((report.resident_bytes, report.unread_steps), (None, 1));
        host.state.lock().unwrap().draining = true;
        assert!(ask(&b, 0, 5, 122).is_none());
        assert_eq!(b.blocked().unwrap().reason, AdmissionBlock::Paused);
        host.state.lock().unwrap().draining = false;
        // A failed sample: paused, and no figures from an earlier check.
        fail.store(true, Ordering::SeqCst);
        assert!(ask(&b, 0, 5, 123).is_none());
        let report = b.blocked().unwrap().report("fmt");
        assert_eq!(report.reason, AdmissionBlock::Paused);
        assert_eq!(
            (
                report.charged_bytes,
                report.resident_bytes,
                report.available_bytes,
                report.idle_cores,
                report.pool_bytes
            ),
            (None, None, None, None, 100)
        );
        fail.store(false, Ordering::SeqCst);
        // A sampler without MemAvailable or idle cores (macOS, a fixed CPU
        // share): the pool's own accounting refuses, and neither figure shows.
        let mut mac = Host::with_ledger(
            100,
            || {
                Ok(Capacity {
                    idle_measured: false,
                    since: None,
                    bytes: 100,
                    cores: 4,
                })
            },
            true,
            None,
        );
        Arc::get_mut(&mut mac).unwrap().measures = Measures {
            mem_available: false,
        };
        let (busy, waiting) = (mac.build().client(|| {}), mac.build().client(|| {}));
        let _busy = busy.take(60, false).unwrap();
        assert!(waiting.take(50, false).is_none());
        let report = waiting.blocked().unwrap().report("compile");
        assert_eq!(report.reason, AdmissionBlock::MemoryPool);
        assert_eq!(
            (
                report.charged_bytes,
                report.available_bytes,
                report.idle_cores
            ),
            (Some(60), None, None)
        );
        drop(held);
        // A head that fits goes first, before the bound too.
        assert!(ask(&b, 0, 5, 125).is_none());
        assert_eq!(b.blocked().unwrap().reason, AdmissionBlock::Backfill);
        assert!(ask(&a, 1, 70, 126).is_some());
        assert_eq!(a.blocked(), None);
        assert!(ask(&b, 0, 5, 127).is_some());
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

    /// A step of `job_bytes` a job, `budget` in all.
    fn jobs_of(job_bytes: u64, budget: u64) -> Sizing {
        Sizing {
            job_bytes: Some(job_bytes),
            budget,
            min_jobs: None,
            starting: 1,
        }
    }

    /// hgl-ai#3155: a 56 GiB request that did not fit held back eleven later
    /// steps for up to 482 s, eight of them under 1 GiB.
    #[test]
    fn small_steps_pass_a_protected_request_that_does_not_fit_up_to_a_total() {
        let mut host = Host::new(100, 16, true);
        let pool = rules_of(&mut host);
        (pool.small, pool.passed) = (5, 12);
        let time = host.script_clock();
        let client = || host.build().client(|| {});
        let (large, other) = (client(), client());
        let busy = other.take(60, false).unwrap();
        assert!(large.take(70, true).is_none());
        time(120);
        // Over the small limit by its estimate, or with its two jobs: waits as before, and
        // holds back no small step behind it.
        let (middle, sized) = (client(), client());
        assert!(middle.take(6, true).is_none());
        let ask = |job| {
            let mut state = host.state.lock().unwrap();
            let sizing = jobs_of(job, 6);
            let ask = Ask {
                minimum: job,
                sizing: Some(sizing),
                need: None,
            };
            let size = |free: Capacity| {
                let jobs = free.sized(&sizing, 2);
                (jobs, job * jobs as u64)
            };
            sized.request(&mut state, 0, ask, || Duration::ZERO, true, size)
        };
        // The free cores allow it six jobs. It may pass with five.
        assert_eq!(ask(1).unwrap().jobs, 5);
        assert!(ask(3).is_none());
        let why = sized.blocked().unwrap();
        assert_eq!(
            (why.reason, why.request, why.ahead),
            (AdmissionBlock::Backfill, 6, Some(70))
        );
        let first = other.take(5, false).unwrap();
        let _second = other.take(5, false).unwrap();
        assert!(other.take(5, false).is_none(), "12 together at most");
        let _third = other.take(2, false).unwrap();
        assert!(other.take(1, false).is_none());
        drop(first);
        assert!(other.take(5, false).is_some());
        // Once the large request fits it goes first.
        drop(busy);
        assert!(other.take(1, false).is_none());
        assert!(large.take(70, true).is_some());
    }

    /// The peaks and the pool can change while a step waits and nobody tries it.
    #[test]
    fn a_waiting_step_asks_by_the_peaks_and_the_pool_of_now() {
        const G: u64 = 1 << 30;
        for peer in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let available = Arc::new(Mutex::new(39 * G));
            let ([a, b], time) = sharing_pools(dir.path(), &available, (G, 4 * G));
            for pool in [&a, &b] {
                let mut state = pool.state.lock().unwrap();
                state.peaks.share(dir.path().join(PEAKS));
                pool.rules.write().unwrap().peak_runs = 1;
            }
            // Without a peak it asks for its cap of 40 GiB.
            let (waiting, host) = (a.build().client(|| {}), if peer { &b } else { &a });
            let small = host.build().client(|| {});
            assert!(waiting.admit(0, "demo", &step(""), 1).unwrap().is_none());
            time(120);
            drop(small.take(G, false).expect("the step does not fit"));
            // In a pool below that it cannot start, and holds nothing back.
            host.rules.write().unwrap().total = 30 * G;
            drop(small.take(2 * G, false).expect("nothing is protected"));
            host.rules.write().unwrap().total = 100 * G;
            assert!(small.take(2 * G, false).is_none());
            let mut run = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
            (run.peak_bytes, run.peak_at_us) = (Some(G / 2), Some(1));
            host.record("demo", "20261222-100000-aaaaaa", &run);
            assert!(
                small.take(G, false).is_none(),
                "now it fits, so it is first"
            );
            assert!(waiting.admit(0, "demo", &step(""), 1).unwrap().is_some());
        }
    }

    /// The builders measure the idle cores at other times. This one sees 16, with which the
    /// peer's step would be too large to pass. It can start all the same.
    #[test]
    fn a_peers_step_that_may_pass_is_first_at_any_number_of_idle_cores() {
        const G: u64 = 1 << 30;
        let dir = tempfile::tempdir().unwrap();
        let available = Arc::new(Mutex::new(0));
        let ([a, b], time) = sharing_pools(dir.path(), &available, (G, 4 * G));
        let (large, other) = (a.build().client(|| {}), b.build().client(|| {}));
        assert!(large.take(56 * G, true).is_none());
        let earlier = step("memory_per_job_mib=512");
        let next = a.build().client(|| {});
        assert!(next.admit(0, "demo", &earlier, 1).unwrap().is_none());
        time(120);
        *available.lock().unwrap() = 2 * G;
        assert!(other.take(G, false).is_none());
        assert_eq!(other.blocked().unwrap().reason, AdmissionBlock::Paused);
        let grant = next.admit(0, "demo", &earlier, 1).unwrap().unwrap();
        assert_eq!((grant.jobs, a.state.lock().unwrap().reserved), (2, G));
    }

    /// A peak that could not be shared when its step passed. No later step may pass.
    #[test]
    fn a_peak_that_could_not_be_shared_is_shared_at_the_next_check_or_at_the_end() {
        for look in [
            (|host, client| drop((client.take(1, false), host))) as fn(&Arc<Host>, &Client),
            |host, _| host.retry_waiter(),
            |host, _| assert!(host.share_peaks()),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (host, peer) = (shared_pool(dir.path()), shared_pool(dir.path()));
            // A directory in place of the file cannot be read or replaced.
            let file = dir.path().join(PEAKS);
            std::fs::create_dir(&file).unwrap();
            for pool in [&host, &peer] {
                pool.state.lock().unwrap().peaks.share(file.clone());
            }
            let mut run = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
            (run.peak_bytes, run.peak_at_us) = (Some(20), Some(1));
            host.record("demo", "20261222-100000-aaaaaa", &run);
            assert!(!host.share_peaks());
            std::fs::remove_dir(&file).unwrap();
            look(&host, &host.build().client(|| {}));
            let mut state = peer.state.lock().unwrap();
            state.peaks.refresh();
            assert_eq!(state.peaks.highest("demo", "compile", 1), Some(20));
        }
    }

    #[test]
    fn a_running_pool_keeps_as_many_peaks_as_the_figure_says() {
        let host = Host::new(100, 4, true);
        let longest = |kept: Option<u32>, runs: std::ops::Range<i64>| {
            let cfg = crate::config::Builder {
                step_pool_gib: Some(1),
                step_reserve_gib: Some(0),
                step_peaks_kept: kept,
                ..Default::default()
            };
            host.adjust(&cfg).unwrap();
            for i in runs {
                let mut run =
                    crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
                // The older, the higher.
                (run.peak_bytes, run.peak_at_us) = (Some(1000 - i as u64), Some(i));
                host.record("demo", &format!("run-{i:03}"), &run);
            }
            let state = host.state.lock().unwrap();
            state.peaks.highest("demo", "compile", 1000)
        };
        assert_eq!(longest(None, 1..101), Some(1000 - 51));
        assert_eq!(longest(Some(70), 101..121), Some(1000 - 51));
        assert_eq!(longest(Some(70), 121..122), Some(1000 - 52));
        assert_eq!(longest(Some(12), 122..123), Some(1000 - 111));
    }

    /// The total counts both builder processes, and each may pass the other's
    /// protected request.
    #[test]
    fn small_steps_pass_a_peers_protected_request_within_one_total() {
        let dir = tempfile::tempdir().unwrap();
        let pool = || {
            let mut host = shared_pool(dir.path());
            let pool = rules_of(&mut host);
            (pool.small, pool.passed) = (5, 8);
            host.script_clock()(120);
            host
        };
        let (outgoing, incoming) = (pool(), pool());
        let old = outgoing.build().client(|| {});
        let new = incoming.build().client(|| {});
        let _busy = old.take(60, false).unwrap();
        let mut state = outgoing.state.lock().unwrap();
        let large = old.request(&mut state, 0, 70, || Duration::ZERO, true, |_| (1, 70));
        assert!(large.is_none());
        state.queue[0].since = Duration::ZERO;
        state.waiter_dirty = true;
        drop(state);
        outgoing.retry_waiter();
        assert!(new.take(6, false).is_none());
        assert_eq!(new.blocked().unwrap().reason, AdmissionBlock::Paused);
        let _here = new.take(5, false).unwrap();
        assert!(old.take(4, false).is_none(), "5 of the 8 are the peer's");
        assert!(old.take(3, false).is_some());
    }

    /// Two builder processes on one host, whose memory for steps is `available`. Each
    /// takes the clock's time and lets steps of `small` pass, `total` together.
    fn sharing_pools(
        dir: &std::path::Path,
        available: &Arc<Mutex<u64>>,
        (small, total): (u64, u64),
    ) -> ([Arc<Host>; 2], impl Fn(u64) + use<>) {
        let seconds = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let pools = [(); 2].map(|()| {
            let available = available.clone();
            let sample = move || {
                Ok(Capacity {
                    idle_measured: true,
                    since: None,
                    bytes: *available.lock().unwrap(),
                    cores: 16,
                })
            };
            let ledger = Some(Ledger::open(dir).unwrap());
            let mut host = Host::with_ledger(100 << 30, sample, true, ledger);
            let rules = rules_of(&mut host);
            (rules.small, rules.passed) = (small, total);
            let read = seconds.clone();
            Arc::get_mut(&mut host).unwrap().clock = Some(Box::new(move |_| {
                Duration::from_secs(read.load(Ordering::SeqCst))
            }));
            host
        });
        (pools, move |at| seconds.store(at, Ordering::SeqCst))
    }

    /// As in v2's #3164: the other builder took 1 GiB of the 56 GiB that had just become
    /// free for the protected request, before that request was tried again.
    #[test]
    fn a_peers_protected_request_that_fits_goes_first() {
        let dir = tempfile::tempdir().unwrap();
        let available = Arc::new(Mutex::new(10));
        let ([a, b], time) = sharing_pools(dir.path(), &available, (5, 20));
        let (large, small) = (a.build().client(|| {}), b.build().client(|| {}));
        assert!(large.take(56, true).is_none());
        time(120);
        drop(small.take(5, false).expect("the request does not fit"));
        // An older builder publishes no size, and a torn file gives none.
        let sizes = asks(&a.ledger.as_ref().unwrap().path);
        let written = std::fs::read(&sizes).unwrap();
        std::fs::write(&sizes, &written[..written.len() - 1]).unwrap();
        assert!(small.take(5, false).is_none());
        std::fs::remove_file(&sizes).unwrap();
        assert!(small.take(5, false).is_none());
        assert_eq!(small.blocked().unwrap().reason, AdmissionBlock::Paused);
        std::fs::write(&sizes, &written).unwrap();
        *available.lock().unwrap() = 56;
        assert!(small.take(1, false).is_none());
        assert_eq!(small.blocked().unwrap().reason, AdmissionBlock::Paused);
        let held = large.take(56, true).unwrap();
        assert!(!sizes.exists(), "nothing waits");
        drop(held);
        assert!(small.take(1, false).is_some());
    }

    /// hgl-ai#4491: the pool is never free as a whole on Linux.
    #[test]
    fn a_request_for_the_whole_pool_starts_when_neither_builder_runs_a_step() {
        const G: u64 = 1 << 30;
        let dir = tempfile::tempdir().unwrap();
        let available = Arc::new(Mutex::new(99 * G));
        let ([a, b], time) = sharing_pools(dir.path(), &available, (G, 4 * G));
        let (whole, other) = (a.build().client(|| {}), b.build().client(|| {}));
        let held = other.take(G, false).unwrap();
        assert!(whole.take(100 * G, true).is_none());
        time(120);
        drop(other.take(G, false).expect("the request does not fit"));
        drop(held);
        let small = other.take(G, false);
        assert!(small.is_none(), "now the request can start, so it is first");
        // Without any free memory it waits as before.
        *available.lock().unwrap() = 0;
        assert!(whole.take(100 * G, true).is_none());
        *available.lock().unwrap() = 99 * G;
        let grant = whole.take(100 * G, true).unwrap();
        assert_eq!(grant.reserved, 100 * G);
        assert!(other.take(1, false).is_none());
        drop(grant);
        assert!(other.take(G, false).is_some());
    }

    /// As in v2's #3164: a peer's protected request counted against every step of this
    /// builder, also against one that had waited longer and could run.
    #[test]
    fn a_step_older_than_the_peers_protected_request_keeps_its_turn() {
        let dir = tempfile::tempdir().unwrap();
        let available = Arc::new(Mutex::new(0));
        let ([a, b], time) = sharing_pools(dir.path(), &available, (1, 4));
        let (first, new) = (a.build().client(|| {}), a.build().client(|| {}));
        let peer = b.build().client(|| {});
        assert!(first.take(2, true).is_none());
        time(1);
        assert!(peer.take(8, true).is_none());
        time(200);
        *available.lock().unwrap() = 2;
        assert!(new.take(1, false).is_none());
        let why = new.blocked().unwrap();
        assert_eq!((why.reason, why.ahead), (AdmissionBlock::Backfill, Some(2)));
        let held = first.take(2, true).expect("the oldest, and it fits");
        // Behind the peer's request alone, the small step passes and a larger one waits.
        *available.lock().unwrap() = 5;
        assert!(new.take(2, false).is_none());
        assert!(new.take(1, false).is_some());
        drop(held);
    }

    fn asks_for(host: &Arc<Host>, purpose: &str) -> Client {
        host.build().of(Turn::of(purpose)).client(|| {})
    }

    /// hgl-ai#3139
    #[test]
    fn a_gates_step_goes_before_a_waiting_step_that_is_not_overdue() {
        let mut host = Host::new(100, 16, true);
        let time = host.script_clock();
        let (iterate, gate) = (asks_for(&host, "iterate"), asks_for(&host, "gate"));
        let busy = host.build().client(|| {}).take(100, false).unwrap();
        assert!(iterate.take(60, true).is_none());
        time(119);
        assert!(gate.take(60, true).is_none());
        drop(busy);
        assert!(iterate.take(60, true).is_none());
        let why = iterate.blocked().unwrap();
        assert_eq!(
            (why.reason, why.ahead),
            (AdmissionBlock::Backfill, Some(60))
        );
        let held = gate.take(60, true).unwrap();
        // At its bound the older step is passed no more.
        let next = asks_for(&host, "gate");
        assert!(next.take(60, true).is_none());
        time(120);
        drop(held);
        assert!(next.take(60, true).is_none());
        drop(iterate.take(60, true).unwrap());
        assert!(next.take(60, true).is_some());
    }

    /// hgl-ai#3139
    #[test]
    fn the_steps_of_two_gates_keep_their_order() {
        let mut host = Host::new(100, 16, true);
        let time = host.script_clock();
        let busy = host.build().client(|| {}).take(100, false).unwrap();
        let [ready, first, second] = ["ready", "gate", "gate"].map(|p| asks_for(&host, p));
        for (at, client) in [&ready, &first, &second].into_iter().enumerate() {
            time(at as u64);
            assert!(client.take(60, true).is_none());
        }
        drop(busy);
        assert!(second.take(60, true).is_none());
        drop(first.take(60, true).unwrap());
        assert!(ready.take(60, true).is_none());
        drop(second.take(60, true).unwrap());
        assert!(ready.take(60, true).is_some());
    }

    /// hgl-ai#3139
    #[test]
    fn the_gates_of_two_builders_keep_their_order() {
        let dir = tempfile::tempdir().unwrap();
        let available = Arc::new(Mutex::new(0));
        let ([a, b], time) = sharing_pools(dir.path(), &available, (1, 4));
        let (first, second) = (asks_for(&a, "gate"), asks_for(&b, "gate"));
        assert!(first.take(2, true).is_none());
        time(1);
        assert!(second.take(2, true).is_none());
        *available.lock().unwrap() = 2;
        assert!(second.take(2, true).is_none());
        assert_eq!(second.blocked().unwrap().reason, AdmissionBlock::Paused);
        drop(first.take(2, true).unwrap());
        assert!(second.take(2, true).is_some());
    }

    /// hgl-ai#3139: in a handover the gate can be the other builder's.
    #[test]
    fn a_peers_gate_goes_before_a_waiting_step_that_is_not_overdue() {
        let dir = tempfile::tempdir().unwrap();
        let available = Arc::new(Mutex::new(0));
        let ([a, b], time) = sharing_pools(dir.path(), &available, (1, 4));
        let (iterate, gate) = (asks_for(&a, "iterate"), asks_for(&b, "gate"));
        assert!(iterate.take(2, true).is_none());
        time(1);
        assert!(gate.take(2, true).is_none());
        *available.lock().unwrap() = 2;
        assert!(iterate.take(2, true).is_none());
        assert_eq!(iterate.blocked().unwrap().reason, AdmissionBlock::Paused);
        drop(gate.take(2, true).unwrap());
        *available.lock().unwrap() = 0;
        assert!(gate.take(2, true).is_none());
        time(120);
        *available.lock().unwrap() = 2;
        assert!(gate.take(2, true).is_none());
        assert!(iterate.take(2, true).is_some());
    }

    /// Before any request is protected, a step may still pass a fitting one of the other
    /// builder that is within its bound.
    #[test]
    fn a_peers_request_within_its_bound_holds_nothing_back_alone() {
        let dir = tempfile::tempdir().unwrap();
        let available = Arc::new(Mutex::new(0));
        let ([a, b], time) = sharing_pools(dir.path(), &available, (1, 4));
        let (first, other) = (a.build().client(|| {}), b.build().client(|| {}));
        assert!(first.take(2, true).is_none());
        *available.lock().unwrap() = 2;
        time(119);
        drop(other.take(1, false).unwrap());
        time(120);
        assert!(other.take(1, false).is_none(), "it fits and is protected");
    }

    /// As in v2's #3164: a step refused at four jobs was held to that size after less
    /// memory had made it small enough to go, and a later step took its memory.
    #[test]
    fn an_earlier_step_is_sized_for_the_memory_free_now() {
        const GIB: u64 = 1 << 30;
        // The later step asks its own builder, or the other one. The earlier step fits
        // before its own bound ends (121) or after it.
        for (other, at) in [(0, 121), (1, 121), (0, 240), (1, 240)] {
            let dir = tempfile::tempdir().unwrap();
            let available = Arc::new(Mutex::new(8 * GIB));
            let (pools, time) = sharing_pools(dir.path(), &available, (GIB, 4 * GIB));
            let client = |i: usize| pools[i].build().client(|| {});
            let (large, sized, later) = (client(0), client(0), client(other));
            assert!(large.take(56 * GIB, true).is_none());
            time(120);
            let step = step("memory_per_job_mib=512\njob_budget_mib=2048\nmin_jobs=4");
            assert!(sized.admit(0, "demo", &step, 1).unwrap().is_none());
            let why = sized.blocked().unwrap();
            assert_eq!(why.request, 2 * GIB, "its four jobs are too large to pass");
            time(at);
            // At that size it holds back no small step.
            drop(later.take(GIB, false).unwrap());
            *available.lock().unwrap() = GIB;
            assert!(later.take(GIB, false).is_none(), "builder {other} at {at}");
            let held = sized.admit(0, "demo", &step, 1).unwrap().unwrap();
            assert_eq!(held.jobs, 2);
        }
    }

    /// A pool of `gib` that `adjust` can change, on a host of 64 GiB.
    fn adjustable(gib: u32, ledger: Option<Ledger>) -> (Arc<Host>, crate::config::Builder) {
        let cfg = crate::config::Builder {
            step_pool_gib: Some(gib),
            step_reserve_gib: Some(0),
            ..Default::default()
        };
        let sample = |rules: &Rules| {
            Ok(Capacity {
                idle_measured: true,
                since: None,
                bytes: rules.total,
                cores: 16,
            })
        };
        let rules = Rules::new(&cfg, 64 << 30).unwrap();
        let mut host = Host::with_rules(rules, sample, true, ledger);
        Arc::get_mut(&mut host).unwrap().ram = 64 << 30;
        (host, cfg)
    }

    /// As in v2's #3152: a build full at its width asks for no permit, so nothing told
    /// it that the width was raised.
    #[test]
    fn a_raised_width_wakes_a_full_build() {
        let (host, mut cfg) = adjustable(1, None);
        cfg.step_max_parallel = Some(1);
        host.adjust(&cfg).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let client = host.build().client(move || tx.send(()).unwrap());
        let _running = client.take(10, false).unwrap();
        assert_eq!(client.width(), 1);
        host.adjust(&cfg).unwrap();
        assert!(rx.try_recv().is_err(), "nothing changed");
        cfg.step_max_parallel = Some(2);
        host.adjust(&cfg).unwrap();
        assert_eq!(rx.try_recv(), Ok(()));
        assert_eq!(client.width(), 2);
    }

    /// As in v2's #3152: a step queued while the width was larger headed the queue for
    /// good once an earlier step became the only one that could run next.
    #[test]
    fn a_width_lowered_to_one_does_not_leave_a_later_step_at_the_head() {
        let (host, mut cfg) = adjustable(48, None);
        let client = host.build().client(|| {});
        let first = client.take(24 << 30, false).unwrap();
        let large = step("");
        assert!(client.admit(2, "demo", &large, 1).unwrap().is_none());
        cfg.step_max_parallel = Some(1);
        host.adjust(&cfg).unwrap();
        drop(first);
        let second = step("memory_per_job_mib=1024\njob_budget_mib=4096");
        assert!(client.admit(1, "demo", &second, 1).unwrap().is_some());
        assert!(client.admit(2, "demo", &large, 1).unwrap().is_some());
    }

    /// As in v2's #3152: a lowered bound left the countdown begun under the former one.
    #[test]
    fn a_changed_probe_bound_applies_to_the_current_countdown() {
        let (mut host, mut cfg) = adjustable(1, None);
        let pool = Arc::get_mut(&mut host).unwrap();
        pool.allows_slices = false;
        pool.profiles = true;
        pool.probe = Some(Box::new(|| Err(std::io::Error::other("no profile"))));
        let reports = Arc::new(AtomicUsize::new(0));
        let seen = reports.clone();
        let _ = host.on_mode.set(Arc::new(move || {
            seen.fetch_add(1, Ordering::SeqCst);
        }));
        host.fall_back("census abort");
        let probed = (0..31).filter(|_| host.reprobe().is_some()).count();
        assert_eq!(probed, 5);
        assert!(host.mode().contains("probing every 32 heartbeats"));
        let mut set = |bound| {
            let before = reports.load(Ordering::SeqCst);
            cfg.step_reprobe_heartbeats = Some(bound);
            host.adjust(&cfg).unwrap();
            assert_eq!(reports.load(Ordering::SeqCst), before + 1);
        };
        set(1);
        assert!(host.mode().contains("probing every 1 heartbeats"));
        assert!(host.reprobe().is_some());
        set(0);
        let mode = host.mode();
        assert!(
            mode.contains("; probing is off") && !mode.contains("every"),
            "{mode}"
        );
        assert!(host.reprobe().is_none());
        set(4);
        assert!(host.reprobe().is_some());
        assert!(host.mode().contains("probing every 2 heartbeats"));
    }

    /// The operator, 22 December 2026: a step that asks for more than a lowered pool
    /// must not end as not run.
    #[test]
    fn a_step_larger_than_a_lowered_pool_waits_for_a_larger_one_and_holds_nothing_back() {
        let (mut host, mut cfg) = adjustable(48, None);
        let time = host.script_clock();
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
        cfg.step_pool_gib = Some(36);
        host.adjust(&cfg).unwrap();
        assert_eq!(woken.load(Ordering::SeqCst), 1);
        assert!(large.admit(0, "demo", &step, 1).unwrap().is_none());
        let why = large.blocked().unwrap();
        assert_eq!(
            (why.reason, why.request, why.total),
            (AdmissionBlock::MemoryPool, 40 << 30, 36 << 30)
        );
        drop(busy);
        time(600);
        drop(other.take(36 << 30, false).expect("nothing is held back"));
        cfg.step_pool_gib = Some(48);
        host.adjust(&cfg).unwrap();
        assert_eq!(woken.load(Ordering::SeqCst), 2);
        assert!(large.admit(0, "demo", &step, 1).unwrap().is_some());
        // A pool that was never large enough refuses it, as before.
        let (small, _) = adjustable(36, None);
        let refused = small.build().client(|| {}).admit(0, "demo", &step, 1);
        assert!(matches!(refused, Err(HostError::Failed(_))));
    }

    /// The operator, 22 December 2026: refuse a pool that is under the largest request
    /// of a built-in check, and name that request.
    #[test]
    fn a_pool_too_small_for_a_built_in_check_is_refused_by_name() {
        let set = |start, gib| {
            let (mut host, mut cfg) = adjustable(start, None);
            Arc::get_mut(&mut host).unwrap().check = Some(crate::lane::largest_check());
            cfg.step_pool_gib = Some(gib);
            let set = host.adjust(&cfg);
            let total = if set.is_ok() { gib } else { start };
            assert_eq!(host.rules().total, u64::from(total) << 30);
            set
        };
        assert_eq!(
            set(48, 31).unwrap_err(),
            "step_pool_gib and step_reserve_gib leave a pool of 31.0 GiB, and checks-units asks for 32.0 GiB"
        );
        assert_eq!(set(48, 32), Ok(()));
        // A small host may keep the pool that its own file gives, and enlarge it.
        assert_eq!(set(16, 20), Ok(()));
        assert!(set(16, 15).is_err());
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
                        idle_measured: true,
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
            assert_eq!(second.free.bytes, 76 << 30);
        }
        drop(grant);
        assert_eq!(next.admit(1, "demo", &step, 1).unwrap().unwrap().jobs, 8);
    }

    /// The reservation follows the granted jobs, and never passes free memory.
    #[test]
    fn min_jobs_reserves_what_it_grants_and_stays_inside_free_memory() {
        let step = step("memory_per_job_mib=512\njob_budget_mib=6144\nmin_jobs=8");
        for (gib, jobs, reserved) in [(64, 8, 4 << 30), (3, 6, 3 << 30)] {
            let pool = Host::with_ledger(
                64 << 30,
                move || {
                    Ok(Capacity {
                        idle_measured: true,
                        since: None,
                        bytes: gib << 30,
                        cores: 0,
                    })
                },
                true,
                None,
            );
            let grant = pool
                .build()
                .client(|| {})
                .admit(0, "demo", &step, 8)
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
    fn an_estimated_session_step_can_use_a_pool_smaller_than_its_limit() {
        let mut step = step("memory_per_job_mib=2816\njob_budget_mib=21504");
        step.memcap_gb = Some(28);
        for profiles in [false, true] {
            let mut host = Host::new(24 << 30, 32, false);
            let pool = Arc::get_mut(&mut host).unwrap();
            pool.session_jobs = Some(12);
            pool.profiles = profiles;
            let a = host.build().client(|| {});
            let b = host.build().client(|| {});
            let held = a.admit(0, "demo", &step, 1).unwrap().unwrap();
            let reserved = (7 * 2816) << 20;
            assert_eq!((held.jobs, held.reserved), (7, reserved));
            assert_eq!(held.session_limit(step.memcap_bytes()), 24 << 30);
            #[cfg(target_os = "macos")]
            if profiles {
                held.registration()
                    .profile("0123456789abcdef0123456789abcdef", reserved)
                    .unwrap();
            }
            let rest = (24 << 30) - reserved;
            assert!(b.take(rest + 1, false).is_none());
            assert!(b.take(rest, false).is_some());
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
                slice: None,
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
                slice: None,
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
                slice: None,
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
    fn session_lanes_keep_their_cpu_share_and_a_cold_step_falls_back_to_its_cap() {
        let mut host = Host::new(64 << 30, 32, false);
        Arc::get_mut(&mut host).unwrap().session_jobs = Some(8);
        let a = host.build().client(|| {});
        let b = host.build().client(|| {});
        let held = a
            .admit(0, "demo", &step("memory_per_job_mib=512"), 1)
            .unwrap()
            .unwrap();
        assert_eq!((held.jobs, held.reserved), (8, 4 << 30));
        let cold = b.admit(0, "demo", &step(""), 1).unwrap().unwrap();
        assert_eq!(cold.reserved, 40 << 30);
        drop((held, cold));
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
        // hgl-ai#3076: the floor holds above the share, and memory still bounds it.
        let floored = |total: u64, fields: &str| {
            let mut host = Host::new(total << 30, 2, false);
            Arc::get_mut(&mut host).unwrap().session_jobs = Some(2);
            let client = host.build().client(|| {});
            client
                .admit(0, "demo", &step(fields), 1)
                .unwrap()
                .unwrap()
                .jobs
        };
        let fields = "memory_per_job_mib=512\nmin_jobs=8";
        assert_eq!(floored(64, fields), 8);
        assert_eq!(floored(64, &format!("{fields}\njob_budget_mib=4096")), 8);
        assert_eq!(floored(3, fields), 6);
        assert_eq!(floored(64, "memory_per_job_mib=512"), 2);
        let cold = Host::new(64 << 30, 32, true);
        let c = cold.build().client(|| {});
        let _held = c.admit(0, "demo", &step(""), 1).unwrap().unwrap();
        assert_eq!(cold.state.lock().unwrap().reserved, 40 << 30);
    }

    /// hgl-ai#3008: a reading that can be too low is none, so the step pays its grant.
    #[test]
    fn a_residency_with_a_failed_read_is_none() {
        use std::io::{Error, ErrorKind};
        let proc = |pid, ppid| crate::procs::Proc {
            pid,
            ppid,
            pgid: 1,
            zombie: false,
            rss: 0,
        };
        let table = || Ok(vec![proc(10, 1), proc(11, 10), proc(20, 1), proc(30, 1)]);
        let sum = |third: fn() -> std::io::Result<Reading>, at: u32| {
            residency(table(), 2, move |pid| match pid {
                pid if pid == at => third(),
                10 => Ok(Reading::Step(0, 40)),
                11 => Ok(Reading::Step(0, 15)),
                30 => Ok(Reading::Step(1, 7)),
                _ => Ok(Reading::Other),
            })
        };
        let gone = || Err(Error::from_raw_os_error(libc::ESRCH));
        let denied = || Err(ErrorKind::PermissionDenied.into());
        let no_descriptor = || Err(Error::from_raw_os_error(libc::EMFILE));
        assert_eq!(sum(|| Ok(Reading::Other), 20), [Some(55), Some(7)]);
        assert_eq!(sum(gone, 11), [Some(40), Some(7)]);
        assert_eq!(
            sum(|| Err(ErrorKind::NotFound.into()), 11),
            [Some(40), Some(7)]
        );
        for pid in [10, 11, 20] {
            // It may be of the first step alone: the other keeps its reading.
            let hidden = || Ok(Reading::Hidden(vec![true, false]));
            assert_eq!(sum(hidden, pid), [None, Some(7)]);
            assert_eq!(sum(denied, pid), [None, None]);
            assert_eq!(sum(no_descriptor, pid), [None, None]);
        }
        let none = |_| Ok(Reading::Other);
        assert_eq!(
            residency(table(), 1, none),
            [None],
            "no process of the step"
        );
        assert_eq!(residency(Err(ErrorKind::Other.into()), 1, none), [None]);
        let hold = Hold::new(60, 55, None, None);
        assert_eq!((hold.charged, hold.growth), (60, 0), "whole, no share");
    }

    /// hgl-ai#3008: a detached helper that may not be read has no parent of the step, so
    /// only its age or its place proves it another's.
    #[test]
    fn a_hidden_process_is_anothers_only_by_age_or_place() {
        // SAFETY: sysconf has no preconditions.
        let ticks = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).unwrap();
        let launched = Duration::from_secs(100);
        let user = "/user.slice/user-7.slice/user@7.service/";
        let own = format!("{user}app.slice/builder.service");
        let ours = |cgroup: &str, start| may_be_the_steps(&own, cgroup, start, launched);
        let step = format!("{user}app.slice/step.scope");
        assert!(ours(&step, 101 * ticks), "a detached helper");
        assert!(ours(&step, 100 * ticks), "started as the step was");
        assert!(!ours(&step, 100 * ticks - 1), "older than the step");
        assert!(!ours("/", 101 * ticks), "a kernel thread");
        assert!(!ours("/system.slice/cron.service", 101 * ticks));
        assert!(!ours(
            "/user.slice/user-7.slice/user@70.service/a",
            101 * ticks
        ));
        // Without a launch time, or a manager to look in, nothing is ruled out by it.
        assert!(may_be_the_steps(&own, &step, 1, Duration::ZERO));
        let system = |start| may_be_the_steps("/system.slice/b.service", "/", start, launched);
        assert!(system(101 * ticks) && !system(99 * ticks));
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
                        idle_measured: true,
                        since: None,
                        bytes: 32,
                        cores: 32,
                    })
                },
                true,
                Some(Ledger::open(dir.path()).unwrap()),
            );
            Arc::get_mut(&mut h).unwrap().rss = each(|_, _| Some(RSS.load(Ordering::SeqCst)));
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
            places: Vec::new(),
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
            idle_measured: true,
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
                idle_measured: true,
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
                idle_measured: true,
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
            idle_measured: true,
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
            idle_measured: true,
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
        pass.peak_at_us = Some(1);
        host.record("demo", "20261222-100000-aaaaaa", &pass);
        let _permit = c.admit(0, "demo", &compile, 1).unwrap().unwrap();
        assert_eq!(host.state.lock().unwrap().reserved, 12 << 30);
    }

    #[test]
    fn waiting_steps_sample_again_at_dispatch() {
        let available = Arc::new(Mutex::new(Capacity {
            idle_measured: true,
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
                idle_measured: true,
                since: None,
                bytes: 5,
                cores: 2
            }
        );
        *available.lock().unwrap() = Capacity {
            idle_measured: true,
            since: None,
            bytes: 89,
            cores: 42,
        };
        let admitted = blocked.take(6, false).unwrap();
        assert_eq!(
            admitted.free,
            Capacity {
                idle_measured: true,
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
                        idle_measured: true,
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
                .free(&mut outgoing.state.lock().unwrap(), None, Duration::ZERO)
                .unwrap()
                .0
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
                    idle_measured: true,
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
        let launch = Launcher::unrecorded().start("step", &[], &[]).unwrap();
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
                launch.run(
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
