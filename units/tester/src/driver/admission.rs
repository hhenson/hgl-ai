//! During handover every tester counts the running reservations in all live
//! ledgers. Only ordinary steps wait for earlier pools' queues (#6308). A queue of a fixed
//! main's steps alone is not shown to other pools, and those steps wait for every queue
//! that is, also a later pool's.
use super::capacity::{Capacity, growth};
use super::figures::Rules;
use super::memory::{Blocked, Bound, Holder, Lever, Memory, Since, Waits};
use super::peaks::Peaks;
use crate::Step;
use crate::exec::HostError;
use hgl_ai_kit::admission::{
    LEDGER_PREFIX, Predecessors, StartToken, ledger_path, publish, sidecar, waiter,
};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

// Unlike an Instant relative to service startup this epoch is shared by
// the incoming and outgoing process on the same host.
#[cfg(windows)]
pub(super) fn monotonic() -> Duration {
    // SAFETY: system uptime, no arguments or memory access.
    Duration::from_millis(unsafe {
        windows_sys::Win32::System::SystemInformation::GetTickCount64()
    })
}
#[cfg(unix)]
pub(super) fn monotonic() -> Duration {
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
type Source = Box<dyn Fn() -> Rules + Send + Sync>;

/// How long a step watches the empty pool before the most that was free in that time
/// counts as all that comes free (hgl-ai#4604). Until then the rest is taken to be in
/// use now, as by a builder's step, which is in no ledger of this lane.
const REACH_WATCH: Duration = Duration::from_secs(30 * 60);
#[cfg(test)]
type Clock = Box<dyn Fn(&Host) -> Duration + Send + Sync>;

#[derive(Default)]
struct State {
    reserved: u64,
    next_id: u64,
    running: BTreeMap<u64, Running>,
    // Each ready step keeps its place across backfills, even within one build.
    queue: VecDeque<Waiting>,
    promoted: std::collections::BTreeSet<String>,
    // Time already spent eligible, saved across changes in group eligibility.
    paused: BTreeMap<(u64, usize), WaitTime>,
    waiter_dirty: bool,
    /// The longest waits in the ledger's file. None: not known, as after a failed write.
    waits: Option<Waits>,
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
}

/// What a step waits for.
#[derive(Clone, Copy, PartialEq)]
struct Need {
    small: bool,
    jobs: usize,
    /// What it reserves for the entire grant.
    minimum: u64,
    /// The most that it was measured to use, or the estimate for its jobs. 0: not known.
    peak: u64,
    /// An exclusive launch must still have memory for its requested jobs.
    per_job: u64,
    /// `minimum` as it is where `step_count_percent` is 100.
    full: u64,
    /// Whether `step_count_percent` changes it at all.
    scales: bool,
    /// What makes `minimum` less now.
    lever: Lever,
}

impl Need {
    /// A request of its own size, whatever the settings are.
    #[cfg(test)]
    fn fixed(jobs: usize, minimum: u64) -> Self {
        Self {
            small: false,
            jobs,
            minimum,
            peak: 0,
            per_job: 0,
            full: minimum,
            scales: false,
            lever: Lever::None,
        }
    }

    /// What it waits for when it is alone in the pool, where `reach` comes free: its peak
    /// if that comes free, and else an eighth less than `reach`, as the samples vary, but
    /// no less than `half` of the pool.
    fn alone(&self, reach: u64, half: u64) -> u64 {
        let near = (reach - reach / 8).max(half);
        let enough = match self.peak <= reach {
            true => near.max(self.peak),
            false => near,
        };
        self.minimum.min(enough).max(self.per_job)
    }
}

const MAX_POOL_BYTES: u64 = (u32::MAX as u64) << 30;

impl State {
    // Publish the largest configurable pool to peers before opening a
    // profile's launch gate: a successor cannot spend the old balance.
    // Our own scheduler continues to charge the individual caps.
    fn charge(&self) -> u64 {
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

    fn release(&mut self, id: u64) {
        let running = self.running.remove(&id).expect("live step");
        self.reserved -= running.bytes;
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
                }
                if need.alone(reach, total / 2) > most {
                    // The host's memory is in use, which says nothing of what comes free.
                    // The step does not run in what is left, nor hold up the line for ever.
                    w.starved = Some(most);
                }
            }
        }
        self.reach = Some(reach);
        reach
    }

    fn longest_waits(&self, now: Duration) -> Waits {
        let since = |w: &Waiting, waited: Duration| Since {
            name: w.name(),
            since: now.saturating_sub(waited),
        };
        let oldest = (self.queue.iter()).max_by_key(|w| w.elapsed(now).total());
        let short = self.queue.iter().filter_map(|w| Some((w, w.short?.1)));
        let blocked = short.max_by_key(|(w, _)| w.elapsed(now).memory);
        Waits {
            waiting: self.queue.len(),
            oldest: oldest.map(|w| since(w, w.elapsed(now).total())),
            blocked: blocked
                .map(|(w, bound)| (since(w, w.elapsed(now).memory), bound, w.need.lever)),
        }
    }

    fn notify(&mut self) {
        for wake in std::mem::take(&mut self.wakes).into_values() {
            wake();
        }
    }
}

impl State {
    /// Whether a step waits that other pools have to know of.
    fn shows_queue(&self) -> bool {
        self.queue.iter().any(|w| w.class() < MAIN)
    }
}

#[derive(Clone, Copy, Default)]
struct WaitTime {
    queued: Duration,
    // Only the summary includes contention before joining the FIFO.
    before_queue: Duration,
    /// The part of `queued` in which it was next, and too little memory was free.
    memory: Duration,
}

impl WaitTime {
    fn total(self) -> Duration {
        self.queued.saturating_add(self.before_queue)
    }
}

struct Waiting {
    run: String,
    gate: bool,
    last: bool,
    source: Option<(String, Box<Step>)>,
    key: (u64, usize),
    need: Need,
    since: Duration,
    prior: WaitTime,
    /// Since when it has seen no step in the pool, and the most that was free since.
    watch: Option<(Duration, u64)>,
    /// The most that was free in a whole watch, where that is too little to run in.
    starved: Option<u64>,
    /// Since when only memory holds it up, and which. None: another step goes first.
    short: Option<(Duration, Bound)>,
}

const GATE: u8 = 0;
const ORDINARY: u8 = 1;
const MAIN: u8 = 2;

/// Gates are before all others, and the steps of a fixed main behind them.
fn class(gate: bool, last: bool) -> u8 {
    match (gate, last) {
        (true, _) => GATE,
        (false, false) => ORDINARY,
        (false, true) => MAIN,
    }
}

impl Waiting {
    fn class(&self) -> u8 {
        class(self.gate, self.last)
    }

    fn elapsed(&self, now: Duration) -> WaitTime {
        WaitTime {
            queued: self
                .prior
                .queued
                .saturating_add(now.saturating_sub(self.since)),
            memory: self.prior.memory.saturating_add(
                self.short
                    .map_or(Duration::ZERO, |(since, _)| now.saturating_sub(since)),
            ),
            ..self.prior
        }
    }

    /// What the last look found to hold it up.
    fn held_up(&mut self, bound: Option<Bound>, now: Duration) {
        match (bound, &mut self.short) {
            (Some(bound), Some((_, was))) => *was = bound,
            (Some(bound), None) => self.short = Some((now, bound)),
            (None, _) => {
                self.prior.memory = self.elapsed(now).memory;
                self.short = None;
            }
        }
    }

    fn name(&self) -> String {
        match &self.source {
            Some((_, step)) => format!("{}/{}", self.run, step.name),
            None => self.run.clone(),
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Running {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    holder: Option<String>,
    bytes: u64,
    jobs: usize,
    slice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    #[serde(default)]
    launched: Option<Duration>,
    /// The reservation as it had been with `step_count_percent` at 100. None: a tester
    /// from before this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    full: Option<u64>,
    /// Whether that figure changes it.
    #[serde(default)]
    scales: bool,
    /// It got less than it asked for, and no other step starts beside it in any pool.
    #[serde(skip)]
    exclusive: bool,
}

impl Running {
    fn rss(&self, read: fn(&str) -> Option<u64>) -> u64 {
        self.slice.as_deref().and_then(read).unwrap_or(0)
    }
}

/// A running step with what it had in memory at the first and at the second pass.
struct Charge {
    step: Running,
    before: u64,
    after: u64,
    /// Whether the two were read. If not they are 0, so that the whole reservation counts.
    known: bool,
}

/// What every tester on the host runs, beside what the host has free.
struct Snapshot {
    charges: Vec<Charge>,
    free: Capacity,
    peers: Peers,
}

/// What a request for a start comes to.
enum Answer {
    Start(Permit),
    /// Too little memory is free.
    Short(Bound),
    /// Another step goes first, or no step may start now.
    Later,
}

/// A step's start, for the usage worker: its slice and when it launched.
type Started = (SliceRegistration, Option<String>, Duration);

pub struct Host {
    processors: usize,
    usage: std::sync::mpsc::Sender<Started>,
    /// The figures in force. They change under the state lock, so that one admission
    /// check sees one set.
    rules: RwLock<Rules>,
    /// Where they are read again, at each request.
    source: Option<Source>,
    /// The largest size that the pool has had since it takes steps. A step that asks for
    /// more than a pool made smaller, but no more than this, waits for a larger one.
    largest: AtomicU64,
    sample: Sample,
    pub allows_slices: bool,
    pub profiles: bool,
    #[cfg(unix)]
    records: Option<crate::exec::record::Records>,
    pub(crate) fence: std::sync::OnceLock<String>,
    session: bool,
    #[cfg(test)]
    clock: Option<Clock>,
    /// Where a test gives no `rss`: the live readings of the host.
    readings: Option<Mutex<super::resident::Readings>>,
    rss: fn(&str) -> Option<u64>,
    /// Whether the host is short of memory, where it says so.
    pressure: fn() -> Option<bool>,
    state: Mutex<State>,
    /// What this pool holds beside the lane's other builder processes on the host.
    ledger: Option<Ledger>,
    #[cfg(test)]
    queued: std::sync::Condvar,
    /// Told once a repair has written what was torn or due.
    #[cfg(test)]
    pub(crate) repaired: tokio::sync::Notify,
    #[cfg(feature = "integration")]
    pub(crate) blocked: tokio::sync::Notify,
}

/// The host's memory, which bounds the pool.
#[cfg(windows)]
pub(crate) fn physical_memory() -> std::io::Result<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut info = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: initialized, sized output buffer.
    if unsafe { GlobalMemoryStatusEx(&mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info.ullTotalPhys)
}
#[cfg(unix)]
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

impl Rules {
    fn above_pool(&self, bytes: u64) -> String {
        format!(
            "requests {bytes} bytes, host step budget is {} bytes",
            self.total
        )
    }

    fn check_explicit_cap(&self, step: &Step) -> Result<(), HostError> {
        if let Some(gib) = step.memcap_gb
            && step.memcap_bytes() > self.total
        {
            return Err(HostError::Failed(format!(
                "step {} requests {} bytes, host step budget is {} bytes. In tests.toml, lower the `memcap_gb = {gib}` line for this step",
                step.name,
                step.memcap_bytes(),
                self.total
            )));
        }
        Ok(())
    }

    /// A named host rule wins over the recipe. Clamp to the execution site.
    pub(crate) fn jobs_for(&self, step: &Step, processors: usize) -> Result<usize, String> {
        let explicit = self
            .jobs_by_step
            .get(&step.name)
            .copied()
            .or(step.jobs)
            .or(step.min_jobs);
        let budget = step
            .job_budget_mib
            .map_or(step.memcap_bytes(), |m| u64::from(m) << 20);
        let limit = step
            .memory_per_job_mib
            .map_or(usize::MAX, |_| (budget / step.job_bytes()) as usize);
        let jobs = explicit.map_or_else(|| self.jobs.min(limit.max(1)), |n| n as usize);
        // Before the ceiling below, so that a count is wrong on every host or on none.
        if jobs > limit {
            return Err(format!(
                "step {} requests {jobs} jobs, job budget holds {limit}",
                step.name
            ));
        }
        Ok(jobs.min(processors.max(1)))
    }

    pub(crate) fn check_recipe(
        &self,
        recipe: &crate::Recipe,
        platform: crate::build::Platform,
        arch: &str,
        processors: usize,
    ) -> Result<(), String> {
        for step in &recipe.steps {
            if step.applies(platform) && step.on_arch(Some(arch)) {
                self.jobs_for(step, processors)?;
            }
        }
        Ok(())
    }

    /// Serial lanes have no admission client. Resolve their counts after
    /// computing recipe identity, before preparing the command environment.
    pub(crate) fn set_jobs(
        &self,
        recipe: &mut crate::Recipe,
        platform: crate::build::Platform,
        arch: &str,
        processors: usize,
    ) -> Result<(), String> {
        for step in &mut recipe.steps {
            if step.applies(platform) && step.on_arch(Some(arch)) {
                step.jobs = Some(self.jobs_for(step, processors)? as u32);
                step.min_jobs = None;
            }
        }
        Ok(())
    }
}

impl Host {
    pub(crate) fn check_jobs(
        &self,
        recipe: &crate::Recipe,
        platform: crate::build::Platform,
    ) -> Result<(), String> {
        self.reread();
        self.rules()
            .check_recipe(recipe, platform, std::env::consts::ARCH, self.processors)
    }

    pub(super) fn check_explicit_cap(&self, step: &Step) -> Result<(), HostError> {
        if step.memcap_gb.is_some() {
            self.reread();
            self.rules().check_explicit_cap(step)?;
        }
        Ok(())
    }

    /// The one of `steps` that can never start in this pool, also when it is empty, and why.
    /// Of the limits that the recipe sets it is the largest, and of equal ones the first.
    /// Without such a limit it is the largest estimate. One that a larger pool held before
    /// can wait for it.
    pub(super) fn never_fits<'a>(
        &self,
        scope: &str,
        steps: &[&'a Step],
    ) -> Option<(&'a str, String)> {
        let mut state = self.state.lock().unwrap();
        self.follow_source(&mut state);
        let rules = self.rules();
        let mut limit: Option<(u64, &str, String)> = None;
        for step in steps {
            let bytes = step.memcap_bytes();
            if let Err(HostError::Failed(why)) = rules.check_explicit_cap(step)
                && limit.as_ref().is_none_or(|(most, ..)| bytes > *most)
            {
                limit = Some((bytes, &step.name, why));
            }
        }
        if let Some((_, name, why)) = limit {
            return Some((name, why));
        }
        let most = rules.total.max(self.largest.load(Ordering::SeqCst));
        let mut estimate: Option<(u64, &str)> = None;
        for step in steps {
            // A count of jobs that is wrong is refused for itself.
            if let Ok(need) = self.measure(scope, step, &state.peaks, &rules)
                && need.minimum > estimate.map_or(most, |(bytes, _)| bytes)
            {
                estimate = Some((need.minimum, step.name.as_str()));
            }
        }
        estimate.map(|(bytes, name)| (name, format!("step {name} {}", rules.above_pool(bytes))))
    }

    pub(super) fn jobs(&self, step: &Step) -> Result<usize, String> {
        self.rules().jobs_for(step, self.processors)
    }

    fn measure(
        &self,
        scope: &str,
        step: &Step,
        peaks: &Peaks,
        rules: &Rules,
    ) -> Result<Need, String> {
        let measured = match self.profiles {
            true => Vec::new(),
            false => peaks.recent(scope, &step.name, rules.peak_runs),
        };
        let jobs = rules.jobs_for(step, self.processors)?;
        let job = step.memory_per_job_mib.map(|_| step.job_bytes());
        let reserves = |percent| match job {
            _ if !measured.is_empty() => Reserves {
                runs: measured
                    .iter()
                    .map(|&(peak, jobs)| (rules.above(peak, percent), jobs))
                    .collect(),
                job: job.unwrap_or(0),
                // The margin may ask for more than the step can get. It then has the pool alone.
                most: step.memcap_bytes().min(rules.total),
            },
            // Without a measured run, the recipe's own estimate for its jobs, where it has one.
            Some(job) if !self.reserves_limit() => Reserves {
                job,
                ..Reserves::fixed(0)
            },
            _ => Reserves::fixed(rules.unmeasured(step)),
        };
        let minimum = reserves(rules.count_percent).with(jobs);
        let full = reserves(100).with(jobs);
        let peak = match measured.iter().map(|&(peak, _)| peak).max() {
            Some(peak) => peak,
            None => job.map_or(0, |_| minimum),
        };
        let lever = match job {
            _ if !measured.is_empty() => match reserves(1).with(jobs) < minimum {
                true => Lever::Percent,
                false => Lever::None,
            },
            Some(_) if !self.reserves_limit() => match jobs > 1 {
                true => Lever::Jobs,
                false => Lever::None,
            },
            // The reservation is the limit that ends the step, and that is not for tuning.
            _ if step.memcap_gb.is_some() => Lever::None,
            _ => Lever::Unmeasured,
        };
        Ok(Need {
            small: !measured.is_empty() && peak <= rules.small && rules.small != 0,
            jobs,
            minimum,
            peak,
            per_job: job.unwrap_or(0).saturating_mul(jobs as u64).min(minimum),
            full,
            scales: reserves(1).with(jobs) < full,
            lever,
        })
    }

    fn refresh_waiters(&self, state: &mut State, rules: &Rules) {
        for w in &mut state.queue {
            let Some((scope, step)) = &w.source else {
                continue;
            };
            let next = self
                .measure(scope, step, &state.peaks, rules)
                .unwrap_or(Need {
                    minimum: u64::MAX,
                    ..w.need
                });
            if next != w.need {
                w.watch = None;
                w.starved = None;
                w.need = next;
            }
        }
    }

    /// The memory pool with the figures that `source` gives.
    pub(crate) fn native(
        profiles: bool,
        #[cfg(unix)] records: crate::exec::record::Records,
        cores: usize,
        ledger: &std::path::Path,
        source: impl Fn() -> Rules + Send + Sync + 'static,
    ) -> std::io::Result<Arc<Self>> {
        let rules = source();
        let session = !cfg!(target_os = "linux");
        let sample = move |rules: &Rules| {
            if session {
                return Ok(Capacity { bytes: rules.total });
            }
            Capacity::linux(rules.reserve, &std::fs::read_to_string("/proc/meminfo")?)
        };
        sample(&rules)?;
        let scopes = crate::cap::Method::detect() == crate::cap::Method::Scope;
        let mut pool = Self::with_rules(rules, sample, scopes, Some(Ledger::open(ledger)?));
        let host = Arc::get_mut(&mut pool).expect("new pool");
        host.readings = super::resident::Readings::live().map(Mutex::new);
        host.pressure = super::memory::pressure;
        host.profiles = profiles;
        #[cfg(unix)]
        {
            host.records = Some(records);
        }
        host.processors = cores;
        host.session = session;
        host.source = Some(Box::new(source));
        Ok(pool)
    }

    #[cfg(test)]
    pub fn new(total: u64, cores: usize, allows_slices: bool) -> Arc<Self> {
        let mut pool = Self::with_ledger(
            total,
            move || Ok(Capacity { bytes: total }),
            allows_slices,
            None,
        );
        Arc::get_mut(&mut pool).unwrap().processors = cores;
        pool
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
        let (usage, reports) = std::sync::mpsc::channel::<Started>();
        if let Err(e) = std::thread::Builder::new()
            .name("step-usage".into())
            .spawn(move || {
                for (registration, slice, at) in reports {
                    registration.record_start(slice, at);
                }
            })
        {
            tracing::warn!("step usage worker unavailable: {e}");
        }
        Arc::new(Self {
            processors: usize::MAX,
            usage,
            rules: RwLock::new(rules.clone()),
            source: None,
            largest: AtomicU64::new(rules.total),
            sample: Box::new(sample),
            profiles: false,
            #[cfg(unix)]
            records: None,
            fence: Default::default(),
            session: false,
            #[cfg(test)]
            clock: None,
            readings: None,
            rss: |_| None,
            pressure: || None,
            allows_slices,
            state: Mutex::default(),
            ledger,
            #[cfg(test)]
            queued: Default::default(),
            #[cfg(test)]
            repaired: Default::default(),
            #[cfg(feature = "integration")]
            blocked: Default::default(),
        })
    }

    /// The figures in force.
    fn rules(&self) -> Rules {
        self.rules.read().unwrap().clone()
    }

    /// How often a run that waits on a shared pool looks again.
    pub(crate) fn poll(&self) -> Duration {
        self.rules().poll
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
        let old = std::mem::replace(&mut *self.rules.write().unwrap(), rules.clone());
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
        self.refresh_waiters(state, &rules);
        state.notify();
    }

    /// Without a measured run a session reserves its whole enforced limit, and so does
    /// always a step with a profile, whose record holds the two together.
    fn reserves_limit(&self) -> bool {
        self.profiles || self.session
    }

    fn capacity(&self) -> std::io::Result<Capacity> {
        (self.sample)(&self.rules())
    }

    /// Wake waiting steps in this pool (e.g. after cap recovery clears an orphaned record).
    #[cfg(unix)]
    pub(crate) fn wake(&self) {
        self.state.lock().unwrap().notify();
    }

    /// The ledger's gate covers both the peers' records and the memory sample.
    fn snapshot(&self, state: &State, class: u8, clean_stale: bool) -> std::io::Result<Snapshot> {
        let mut running: Vec<_> = state.running.values().cloned().collect();
        let peers = match &self.ledger {
            Some(ledger) => ledger.peers(&mut running, class, clean_stale)?,
            None => Peers::default(),
        };
        let charge = |step, before, after, known| Charge {
            step,
            before,
            after,
            known,
        };
        let (free, charges);
        if running.iter().all(|r| r.bytes == 0) {
            // The idle watch commits its maximum and can end a step. Read current
            // capacity even inside FRESH. No reservation needs RSS credit here.
            free = self.capacity()?;
            charges = running
                .into_iter()
                .map(|r| charge(r, 0, 0, false))
                .collect();
        } else if let Some(readings) = &self.readings {
            // Credit only residency observed on both sides of MemAvailable.
            let mut readings = readings.lock().unwrap();
            let reading = readings.get(|| self.now(monotonic), || self.capacity())?;
            free = reading.free;
            let read = |r: Running| {
                let (before, after) = reading.of(r.slice.as_deref());
                let known = reading.knows(r.slice.as_deref());
                charge(r, before, after, known)
            };
            charges = running.into_iter().map(read).collect();
        } else {
            let before: Vec<_> = running.iter().map(|r| r.rss(self.rss)).collect();
            free = self.capacity()?;
            let read = |(r, before): (Running, u64)| {
                let after = r.rss(self.rss);
                charge(r, before, after, false)
            };
            charges = running.into_iter().zip(before).map(read).collect();
        }
        Ok(Snapshot {
            charges,
            free,
            peers,
        })
    }

    /// What is free for a start, in the host's memory and in the pool.
    fn free(&self, state: &State, class: u8) -> std::io::Result<(Capacity, u64, Peers)> {
        // Check orphaned launch records under the ledger gate before discounting any dead
        // peer ledger or granting a new step (design/v3/tester-handover.md).
        #[cfg(unix)]
        if let Some(records) = &self.records {
            use crate::exec::launch::{DeadState, RECOVERY, inspect_dead};
            match inspect_dead(records)? {
                DeadState::Clear => {}
                DeadState::Busy | DeadState::Pending => {
                    return Ok((
                        Capacity { bytes: 0 },
                        0,
                        Peers {
                            paused: true,
                            ..Peers::default()
                        },
                    ));
                }
                DeadState::Unproven => {
                    let _ = self.fence.set(RECOVERY.into());
                    return Ok((
                        Capacity { bytes: 0 },
                        0,
                        Peers {
                            paused: true,
                            ..Peers::default()
                        },
                    ));
                }
            }
        }
        let Snapshot {
            charges,
            mut free,
            #[cfg(target_os = "macos")]
            mut peers,
            #[cfg(not(target_os = "macos"))]
            peers,
        } = self.snapshot(state, class, true)?;
        // The pool may be larger now than the one that a reduced grant holds whole.
        let mut pool = match state.running.values().any(|r| r.exclusive) {
            true => 0,
            false => self.rules().total,
        };
        for c in &charges {
            free.deduct(&mut pool, c.step.bytes, c.before, c.after);
        }
        #[cfg(target_os = "macos")]
        if let Some(records) = &self.records {
            let profiles = charges
                .iter()
                .filter_map(|c| c.step.profile.clone().map(|nonce| (nonce, c.step.bytes)))
                .collect();
            use crate::exec::record::ProfileCheck;
            let check = records
                .check_profiles(&profiles, &peers.missing_details, peers.unmapped_full_hold)
                .inspect_err(|e| {
                    let _ = self.fence.set(e.to_string());
                })?;
            match check {
                ProfileCheck::Covered => {}
                ProfileCheck::MissingDetails => {
                    pool = 0;
                    peers.paused = true;
                }
                ProfileCheck::Unreadable(kind) => {
                    return Err(std::io::Error::other(format!(
                        "cannot read charged step profile ({kind:?}). Restore the original launch record and check its permissions"
                    )));
                }
            }
        }
        Ok((free, pool, peers))
    }

    /// What the running steps of every tester on this host hold, and their longest waits,
    /// by the figures as they are now.
    /// Blocks on the ledger and on a pass over the processes.
    pub(crate) fn memory(&self) -> std::io::Result<Memory> {
        let mut state = self.state.lock().unwrap();
        self.follow_source(&mut state);
        let rules = self.rules();
        let (snapshot, mut waits) = {
            let _gate = self.ledger.as_ref().map(Ledger::gate).transpose()?;
            let snapshot = self.snapshot(&state, GATE, false)?;
            let waits = (snapshot.peers.paths.iter())
                .filter_map(|path| Ledger::waits(path).transpose())
                .collect::<std::io::Result<Vec<_>>>()?;
            (snapshot, waits)
        };
        // What a peer charges beyond its steps, for an exclusive one, is no step.
        let steps = (snapshot.charges.into_iter()).filter(|c| c.step.bytes > 0 && c.step.jobs > 0);
        let mut holders: Vec<_> = steps
            .map(|c| {
                // An older peer may say only that it holds the whole pool, whatever its size.
                let reserved = match c.step.bytes {
                    MAX_POOL_BYTES.. => rules.total,
                    bytes => bytes,
                };
                Holder {
                    name: c.step.holder,
                    reserved,
                    full: c.step.full,
                    scales: c.step.scales,
                    in_use: c.known.then_some(c.before.min(c.after)),
                    growth: c.known.then(|| growth(reserved, c.before, c.after)),
                }
            })
            .collect();
        holders.sort_by_key(|h| std::cmp::Reverse(h.reserved));
        let now = self.now(monotonic);
        waits.push(state.longest_waits(now));
        let waiting = waits.iter().map(|w| w.waiting).sum();
        let oldest = (waits.iter().filter_map(|w| w.oldest.clone())).min_by_key(|w| w.since);
        let blocked = (waits.into_iter().filter_map(|w| w.blocked)).min_by_key(|(w, ..)| w.since);
        Ok(Memory {
            rules,
            holders,
            waiting,
            oldest: oldest.map(|w| w.waiter(now)),
            blocked: blocked.map(|(w, bound, lever)| Blocked {
                waiter: w.waiter(now),
                bound,
                lever,
            }),
            available: (!self.session).then_some(snapshot.free.bytes),
            pressure: (self.pressure)(),
        })
    }

    /// Whether a waiting build must look again on its own: another process's release
    /// wakes no waiter here.
    pub(crate) fn shared(&self) -> bool {
        self.ledger.is_some()
    }

    /// Rewrite this pool's record if its last write failed (hgl-ai#1530 r23): a pool that
    /// tore the write of its last release and then went idle would otherwise leave its
    /// peers stopped on that record until it reserved again. The service calls this each
    /// second to the end of its last run (hgl-ai#8360). A write that fails again leaves the
    /// record as it was, read as no capacity, and is tried again next time. So is one that
    /// finds the gate taken: the exit would wait for whoever holds that. It checks no
    /// profiles: a failed check fences the pool for good, and each reservation makes it.
    pub(crate) fn repair(&self) -> std::io::Result<()> {
        let Some(ledger) = &self.ledger else {
            return Ok(());
        };
        let mut state = self.state.lock().unwrap();
        let stale = ledger.stale.load(std::sync::atomic::Ordering::SeqCst);
        if !stale && !state.waiter_dirty {
            return Ok(());
        }
        let Some(_gate) = crate::lock::FileLock::try_lock(&ledger.dir.join(LEDGER_GATE))? else {
            return Ok(());
        };
        if stale {
            ledger.publish_state(&state)?;
        }
        ledger.publish_waiter(&mut state, self.now(monotonic))?;
        #[cfg(test)]
        self.repaired.notify_one();
        Ok(())
    }

    /// A pool of 100 bytes with its record in `dir`.
    #[cfg(test)]
    pub(crate) fn scripted(dir: &std::path::Path) -> Arc<Self> {
        let ledger = Ledger::open(dir).unwrap();
        Self::with_ledger(100, || Ok(Capacity { bytes: 100 }), false, Some(ledger))
    }

    /// Reserve `bytes`, if they are free now.
    #[cfg(all(test, unix))]
    pub(crate) fn hold(self: &Arc<Self>, bytes: u64) -> Option<Permit> {
        self.build().client(|| {}).take(bytes, false)
    }

    /// Have each write of this pool's record stop part way, or work again.
    #[cfg(all(test, unix))]
    pub(crate) fn fail_writes(&self, on: bool) {
        let ledger = self.ledger.as_ref().unwrap();
        ledger.fail_writes.store(on, Ordering::SeqCst);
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
    pub(super) fn session(self: &mut Arc<Self>) {
        Arc::get_mut(self).unwrap().session = true;
    }

    /// A scripted clock, on a host where the whole pool is free and no process counts.
    #[cfg(test)]
    pub(crate) fn script(self: &mut Arc<Self>) -> impl Fn(u64) + use<> {
        use super::resident::{Bytes, Readings};
        let host = Arc::get_mut(self).unwrap();
        host.pressure = || Some(false);
        host.sample = Box::new(|rules| Ok(Capacity { bytes: rules.total }));
        host.readings = Some(Mutex::new(Readings::by(Bytes::new)));
        self.script_clock()
    }

    /// The run `id` has one step that runs and one that waits for the whole pool, as its
    /// runs were measured, until the answer is dropped.
    #[cfg(test)]
    pub(crate) fn hold_and_wait(self: &Arc<Self>, id: &str) -> Box<dyn std::any::Any> {
        let client = self.build().client(|| {}).for_run(id);
        let mut state = self.state.lock().unwrap();
        let mut ask = |index, minimum| {
            let need = Need {
                lever: Lever::Percent,
                ..Need::fixed(1, minimum)
            };
            client.seek(&mut state, index, need, || Duration::ZERO, true, None)
        };
        let held = ask(0, 1).expect("one byte is free");
        assert!(ask(1, self.rules().total).is_none());
        drop(state);
        Box::new((held, client))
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
            && let Err(e) =
                (l.gate()).and_then(|_gate| l.publish_waiter(state, self.now(monotonic)))
        {
            tracing::warn!("step queue update: {e}");
        }
    }

    // Sooner than the next repair, for a build that waits.
    pub(super) fn retry_waiter(&self) {
        self.publish_dirty_waiter(&mut self.state.lock().unwrap());
    }

    fn remove_waiters(&self, state: &mut State, remove: impl Fn((u64, usize)) -> bool) {
        if state.queue.is_empty() {
            return;
        }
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
            if self.ledger.is_some() {
                state.waiter_dirty = true;
                self.publish_dirty_waiter(state);
            }
            state.notify();
        }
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
        let mut state = self.state.lock().unwrap();
        state.peaks.record(scope, run, step);
        self.refresh_peaks(&mut state);
    }

    /// Count what former runs were measured to use.
    pub(crate) fn learn(&self, runs: Peaks) {
        let mut state = self.state.lock().unwrap();
        state.peaks.merge(runs);
        self.refresh_peaks(&mut state);
    }

    fn refresh_peaks(&self, state: &mut State) {
        let rules = self.rules();
        self.refresh_waiters(state, &rules);
        state.notify();
    }

    /// A gate attached to an ordinary leader. Reorder its pending requests
    /// now and carry the priority to later steps of the same run.
    pub(crate) fn promote(&self, run: &str) {
        let mut state = self.state.lock().unwrap();
        if state.promoted.insert(run.to_owned()) {
            for waiter in &mut state.queue {
                waiter.gate |= waiter.run == run;
            }
            // Keep the original join order within each priority.
            state
                .queue
                .make_contiguous()
                .sort_by_key(|w| (w.class(), w.since));
            state.notify();
        }
    }

    pub(crate) fn forget_gate(&self, run: &str) {
        self.state.lock().unwrap().promoted.remove(run);
    }

    pub fn build(self: &Arc<Self>) -> BuildAdmission {
        BuildAdmission {
            host: self.clone(),
            gate: false,
            last: false,
        }
    }
}

/// Selected by the native lane. CLI runners and
/// proxy/container lanes have no policy and remain sequential.
#[derive(Clone)]
pub struct BuildAdmission {
    gate: bool,
    last: bool,
    pub(super) host: Arc<Host>,
}

impl std::fmt::Debug for BuildAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuildAdmission")
            .field("pool_bytes", &self.host.rules().total)
            .finish()
    }
}

impl BuildAdmission {
    pub(crate) fn for_gate(mut self, gate: bool) -> Self {
        self.gate = gate;
        self
    }

    pub(crate) fn last(mut self, last: bool) -> Self {
        self.last = last;
        self
    }

    pub(super) fn client(&self, wake: impl Fn() + Send + Sync + 'static) -> Client {
        let mut state = self.host.state.lock().unwrap();
        let id = state.next_id;
        state.next_id += 1;
        Client {
            run: String::new(),
            gate: self.gate,
            last: self.last,
            wait: Mutex::default(),
            host: self.host.clone(),
            id,
            wake: Arc::new(wake),
        }
    }
}

pub(super) struct Client {
    run: String,
    gate: bool,
    last: bool,
    wait: Mutex<Option<crate::build::Admission>>,
    host: Arc<Host>,
    id: u64,
    wake: Wake,
}

impl Client {
    pub(super) fn for_run(mut self, id: &str) -> Self {
        self.run = id.to_owned();
        self
    }

    pub(super) fn wait(&self) -> Option<crate::build::Admission> {
        self.wait.lock().unwrap().clone()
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
        _starting: usize,
    ) -> Result<Option<Permit>, HostError> {
        self.admit_ready(index, repo, step)
    }

    pub fn admit_ready(
        &self,
        index: usize,
        scope: &str,
        step: &Step,
    ) -> Result<Option<Permit>, HostError> {
        *self.wait.lock().unwrap() = None;
        let attempted = self.host.now(monotonic);
        let mut state = self.host.state.lock().unwrap();
        self.host.follow_source(&mut state);
        let rules = self.host.rules();
        if let Some(reason) = self.host.fence.get() {
            return Err(HostError::Unreachable(reason.clone()));
        }
        // Once queued, retries already include time spent taking the lock.
        let key = (self.id, index);
        if !state.queue.iter().any(|w| w.key == key) {
            let wait = state.paused.entry(key).or_default();
            wait.before_queue = wait
                .before_queue
                .saturating_add(self.host.now(monotonic).saturating_sub(attempted));
        }
        if let Err(error) = rules.check_explicit_cap(step) {
            self.host.remove_waiters(&mut state, |k| k == key);
            return Err(error);
        }
        let need = self
            .host
            .measure(scope, step, &state.peaks, &rules)
            .map_err(HostError::Failed)?;
        let minimum = need.minimum;
        // Also covers a failed sample or an unavailable ledger.
        *self.wait.lock().unwrap() = Some(crate::build::Admission {
            step: step.name.clone(),
            reason: if minimum > rules.total {
                "memory-pool"
            } else {
                "paused"
            }
            .into(),
            request_bytes: minimum,
            pool_bytes: rules.total,
            available_bytes: None,
            pool_free_bytes: None,
            ahead_bytes: None,
        });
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
            return Err(HostError::Failed(rules.above_pool(minimum)));
        }
        let permit = self.seek(
            &mut state,
            index,
            need,
            monotonic,
            true,
            Some((scope, step)),
        );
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
    ) -> Option<Permit> {
        let need = Need::fixed(0, minimum);
        self.seek(state, index, need, clock, queue, None)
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
        source: Option<(&str, &Step)>,
    ) -> Option<Permit> {
        let clock = || self.host.now(&clock);
        let requested = clock();
        let key = (self.id, index);
        let shown = state.shows_queue();
        let ledger = self.host.ledger.as_ref();
        let gate = ledger.map(Ledger::gate).transpose();
        let answer = match &gate {
            Ok(_) => self
                .reserve(
                    state,
                    key,
                    need,
                    clock(),
                    source.map_or("", |(_, s)| &s.name),
                    false,
                )
                .unwrap_or_else(|e| {
                    tracing::warn!("step admission unavailable: {e}");
                    Answer::Later
                }),
            Err(e) => {
                tracing::warn!("step admission gate unavailable: {e}");
                Answer::Later
            }
        };
        let (mut permit, bound) = match answer {
            Answer::Start(permit) => (Some(permit), None),
            Answer::Short(bound) => (None, Some(bound)),
            Answer::Later => (None, None),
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
                waiter.held_up(bound, clock());
            } else if queue {
                let gate = self.gate || state.promoted.contains(&self.run);
                let own = class(gate, self.last);
                let at = state.queue.partition_point(|w| w.class() <= own);
                state.queue.insert(
                    at,
                    Waiting {
                        run: self.run.clone(),
                        gate,
                        last: self.last,
                        source: source.map(|(scope, s)| (scope.to_owned(), Box::new(s.clone()))),
                        key,
                        need,
                        since: requested,
                        prior: state.paused.remove(&key).unwrap_or_default(),
                        watch: None,
                        starved: None,
                        short: bound.map(|bound| (requested, bound)),
                    },
                );
                #[cfg(test)]
                self.host.queued.notify_all();
            }
            state.wakes.insert(self.id, self.wake.clone());
        }
        if let Some(l) = ledger {
            state.waiter_dirty |= shown != state.shows_queue();
            if gate.is_ok()
                && let Err(e) = l.publish_waiter(state, clock())
            {
                tracing::warn!("step queue update: {e}");
            }
        }
        permit
    }

    /// Hold the registry lock across the sample, job sizing and publication. A reading
    /// that serves many questions can only keep a step waiting; a start needs its own.
    fn reserve(
        &self,
        state: &mut State,
        key: (u64, usize),
        need: Need,
        now: Duration,
        step: &str,
        own: bool,
    ) -> std::io::Result<Answer> {
        let ledger = self.host.ledger.as_ref();
        if let Some(l) = ledger
            && l.stale.load(std::sync::atomic::Ordering::SeqCst)
        {
            l.publish_state(state)?;
        }
        let rules = self.host.rules();
        let total = rules.total;
        let gate = self.gate || state.promoted.contains(&self.run);
        let rank = class(gate, self.last);
        let (mut free, left, peers) = self.host.free(state, rank)?;
        let available = (!self.host.session).then_some(free.bytes);
        free.bytes = free.bytes.min(left);
        // Where the sample is of memory that is available (Linux), it can be less than the
        // pool even when nothing runs, and a step that asks for more would wait for good
        // (hgl-ai#4528). With no step in the pool it waits for no more than comes free
        // (hgl-ai#4604), and has what is free.
        let reach = if left >= total && !need.small && !peers.paused && !peers.queued {
            Some(state.watch(key, need, free.bytes, total, now))
        } else {
            if let Some(w) = state.queue.iter_mut().find(|w| w.key == key) {
                w.watch = None;
            }
            None
        };
        if peers.paused {
            return Ok(Answer::Later);
        }
        let request = |n: &Need| reach.map_or(n.minimum, |reach| n.alone(reach, total / 2));
        // A gate need never wait for an ordinary request, even a protected one, and neither
        // of them for a fixed main.
        // A small measured step still records its full grant for subsequent checks.
        let ahead = state.queue.iter().take_while(|w| w.key != key).find(|w| {
            w.need.minimum <= total
                && (if rank == MAIN && w.class() < MAIN {
                    // Also a small step takes memory that the waiter will need.
                    true
                } else if need.small {
                    let gate_request = if left >= total {
                        // A small retry can inspect a gate's exclusive grant without
                        // starting or advancing its empty-pool watch.
                        w.need
                            .alone(state.reach.unwrap_or(total).max(free.bytes), total / 2)
                    } else {
                        w.need.minimum
                    };
                    w.class() < rank && (w.need.small || gate_request <= free.bytes)
                } else if rank != w.class() {
                    w.class() < rank
                } else {
                    request(&w.need) <= free.bytes || w.elapsed(now).queued >= rules.backfill
                })
        });
        let blocked = peers.queued || ahead.is_some();
        if blocked || (!need.small && request(&need) > free.bytes) {
            let bound = match request(&need) > left {
                true => Bound::Pool,
                false => Bound::Host,
            };
            if let Some(wait) = self.wait.lock().unwrap().as_mut() {
                wait.reason = match bound {
                    _ if blocked => "backfill",
                    Bound::Pool => "memory-pool",
                    Bound::Host => "mem-available",
                }
                .into();
                wait.ahead_bytes = ahead.map(|w| w.need.minimum);
                wait.available_bytes = available;
                wait.pool_free_bytes = Some(left);
                wait.request_bytes = request(&need);
            }
            return Ok(match blocked {
                true => Answer::Later,
                false => Answer::Short(bound),
            });
        }
        // An exclusive step keeps its job count even when its peak asked for
        // more. It may still use more than that, so it holds the whole pool: what comes
        // free while it runs is for no other step, here or in a peer.
        let (jobs, granted) = (need.jobs, need.minimum);
        let exclusive = !need.small && need.minimum > free.bytes;
        let (granted, bytes) = match exclusive {
            true => (granted.min(free.bytes), total),
            false => (granted, granted),
        };
        // An empty pool already took this request's own reading for the watch.
        if let Some(readings) = self.host.readings.as_ref().filter(|_| !own && left < total) {
            readings.lock().unwrap().renew();
            return self.reserve(state, key, need, now, step, true);
        }
        let id = state.next_id;
        state.next_id += 1;
        state.running.insert(
            id,
            Running {
                holder: (jobs > 0).then(|| format!("{}/{}", self.run, step)),
                bytes,
                jobs,
                slice: None,
                profile: None,
                launched: None,
                full: Some(need.full.max(bytes)),
                scales: need.scales,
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
        Ok(Answer::Start(Permit {
            waited: Duration::ZERO,
            host: self.host.clone(),
            id,
            jobs,
            reserved: granted,
            pool: total,
            track_profile: self.host.profiles,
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
}

impl SliceRegistration {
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
            let _ = host.usage.send((self.clone(), slice, monotonic()));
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
    pub jobs: usize,
    pub(super) reserved: u64,
    /// The pool's size when it was granted.
    pool: u64,
    pub(super) track_profile: bool,
    #[cfg(test)]
    free: Capacity,
}

impl Permit {
    pub(super) fn step_limit(&self, step: &Step) -> u64 {
        if step.memcap_gb.is_none() {
            step.memcap_bytes().min(self.pool)
        } else {
            self.session_limit(step.memcap_bytes())
        }
    }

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
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.host.state.lock().unwrap();
        state.release(self.id);
        if let Some(ledger) = &self.host.ledger {
            // A release that is not written leaves the file saying more than this pool
            // holds (or nothing a reader can parse): the other pools admit less, never
            // more, until this pool's next reservation or repair rewrites it.
            let written = ledger.gate().and_then(|_gate| {
                // A failed waiter update stays dirty for the next repair. Always
                // publish the release.
                let now = self.host.now(monotonic);
                let waiter = ledger.publish_waiter(&mut state, now);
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
    // Only ledgers already present when we joined can hold up our queue.
    predecessors: Predecessors,
    /// The last write of this pool's count failed: its record may be torn or say more than
    /// it holds. The next reservation or repair rewrites it (hgl-ai#1530 r23).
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

fn details(path: &std::path::Path) -> std::path::PathBuf {
    sidecar(path, "usage")
}

fn longest(path: &std::path::Path) -> std::path::PathBuf {
    sidecar(path, "waits")
}

#[derive(Default)]
struct Peers {
    /// The ledgers of the other live pools.
    paths: Vec<std::path::PathBuf>,
    queued: bool,
    paused: bool,
    #[cfg(target_os = "macos")]
    unmapped_full_hold: bool,
    #[cfg(target_os = "macos")]
    missing_details: std::collections::BTreeSet<u32>,
}

impl Ledger {
    pub(crate) fn open(dir: &std::path::Path) -> std::io::Result<Ledger> {
        #[cfg(unix)]
        let start = |pid| crate::procs::Process::open(pid)?.start_token();
        #[cfg(windows)]
        let start = hgl_ai_kit::windows::start_token;
        Self::open_with(dir, Box::new(start))
    }

    fn open_with(dir: &std::path::Path, start: StartToken) -> std::io::Result<Ledger> {
        // Take the snapshot and register under the same gate. A fresh suffix
        // prevents a reused PID from inheriting a predecessor's place.
        let path = ledger_path(dir);
        let _gate = crate::lock::FileLock::lock(&dir.join(LEDGER_GATE))?;
        let predecessors = Predecessors::snapshot(
            dir,
            |path| Ok(crate::lock::FileLock::try_lock_existing(path)?.is_none()),
            start,
        )?;
        let own = crate::lock::FileLock::try_lock(&path)?
            .filter(|l| l.is_at(&path))
            .ok_or_else(|| {
                std::io::Error::other(format!("{} is held by another pool", path.display()))
            })?;
        own.rewrite(&record(0))?;
        // So only a tester from before these waits has no such file.
        std::fs::write(longest(&path), serde_json::to_vec(&Waits::default())?)?;
        Ok(Ledger {
            predecessors,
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

    /// Write whether the queue holds up other pools, and then the longest waits, each where it changed. What
    /// fails stays dirty and is tried again. Nothing is admitted by the waits.
    fn publish_waiter(&self, state: &mut State, now: Duration) -> std::io::Result<()> {
        if state.waiter_dirty {
            publish(&self.path, state.shows_queue())?;
        }
        let waits = Some(state.longest_waits(now));
        if waits != state.waits {
            state.waiter_dirty = true;
            // A write that fails can leave a part, which equals no waits.
            state.waits = None;
            std::fs::write(longest(&self.path), serde_json::to_vec(&waits)?)?;
            state.waits = waits;
        }
        state.waiter_dirty = false;
        Ok(())
    }

    /// The longest waits of the live pool with the ledger `path`, also where its queue is not
    /// shown, as of a fixed main's steps. None: no step waits, or a tester from before this
    /// does not say. What cannot be read is an error, as it is no sign that nothing waits.
    fn waits(path: &std::path::Path) -> std::io::Result<Option<Waits>> {
        let waits: Waits = match std::fs::read(longest(path)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            data => serde_json::from_slice(&data?)?,
        };
        if waits.waiting > 0 {
            return Ok(Some(waits));
        }
        if waiter(path).try_exists()? {
            let why = "steps wait in another tester, which could not write them down";
            return Err(std::io::Error::other(why));
        }
        Ok(None)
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
                holder: None,
                bytes: charge - state.reserved,
                jobs: 0,
                slice: None,
                profile: None,
                launched: None,
                full: None,
                scales: false,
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

    /// Gates ignore other queues, and a fixed main waits for each. Every step counts all live reservations.
    fn peers(
        &self,
        running: &mut Vec<Running>,
        class: u8,
        clean_stale: bool,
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
                if clean_stale && stale.is_at(&path) {
                    std::fs::remove_file(&path)?;
                    let _ = std::fs::remove_file(details(&path));
                    let _ = std::fs::remove_file(waiter(&path));
                    let _ = std::fs::remove_file(longest(&path));
                    let _ = std::fs::remove_file(sidecar(&path, "wait"));
                    let _ = std::fs::remove_file(sidecar(&path, "deadlines"));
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
            peers.queued |= match class {
                GATE => false,
                ORDINARY => self.predecessors.queued(&path)?,
                _ => waiter(&path).try_exists()? || self.predecessors.queued(&path)?,
            };
            peers.paths.push(path.clone());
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
                    holder: None,
                    bytes,
                    jobs: if bytes == 0 { 0 } else { usize::MAX },
                    slice: None,
                    profile: None,
                    launched: None,
                    full: None,
                    scales: false,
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
            let _ = std::fs::remove_file(longest(&self.path));
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn step(fields: &str) -> Step {
        crate::Recipe::parse(&format!(
            "repo='demo'\n[[step]]\nname='compile'\nrun='true'\n{fields}"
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
                || Ok(Capacity { bytes: 32 << 30 }),
                true,
                Some(Ledger::open(dir.path()).unwrap()),
            )
        };
        let (host, peer) = (pool(), pool());
        let a = host.build().client(|| {});
        let b = peer.build().client(|| {});
        let step = step("jobs=16\nmemory_per_job_mib=1024\njob_budget_mib=24576");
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
        let host = Host::with_ledger(32 << 30, || Ok(Capacity { bytes: 30 << 30 }), true, None);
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
        assert_eq!(whole.jobs, 8);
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
                bytes: read.load(Ordering::SeqCst) << 30,
            })
        };
        let mut host = Host::with_ledger(total << 30, sample, true, None);
        let at = host.script_clock();
        (host, at, move |n| gib.store(n, Ordering::SeqCst))
    }

    /// Exercise the Linux cache with scripted host memory and millisecond ticks.
    fn cached_pool() -> (Arc<Host>, impl Fn(u64), impl Fn(u64)) {
        use super::super::resident::{Bytes, Readings};
        let (mut host, _, free) = sampled(32);
        let millis = Arc::new(AtomicU64::new(0));
        let read = millis.clone();
        let h = Arc::get_mut(&mut host).unwrap();
        h.clock = Some(Box::new(move |_| {
            Duration::from_millis(read.load(Ordering::SeqCst))
        }));
        h.readings = Some(Mutex::new(Readings::by(Bytes::new)));
        (host, move |ms| millis.store(ms, Ordering::SeqCst), free)
    }

    #[test]
    fn the_empty_pool_watch_excludes_the_high_reading_before_release() {
        let (host, at, free) = cached_pool();
        measured(&host, 30, 8);
        let client = host.build().client(|| {});
        let work = step("memory_per_job_mib=1024");
        let ask = || client.admit_ready(0, "demo", &work).unwrap();
        let held = client.take(1 << 30, false).unwrap();
        assert!(client.take(32 << 30, false).is_none()); // Cache the high reading.
        at(100);
        free(20);
        assert!(ask().is_none());
        drop(held);
        at(500);
        assert!(ask().is_none());
        at(500 + REACH_WATCH.as_secs() * 1000);
        assert_eq!(ask().unwrap().reserved, 20 << 30);
    }

    #[test]
    fn the_empty_pool_watch_rechecks_a_shortfall_at_expiry() {
        let (host, at, free) = cached_pool();
        let client = host.build().client(|| {});
        let work = step("jobs=24\nmemory_per_job_mib=1024");
        let ask = || client.admit_ready(0, "demo", &work).unwrap();
        let end = REACH_WATCH.as_secs() * 1000;
        free(13);
        assert!(ask().is_none()); // Queue.
        assert!(ask().is_none()); // Begin the watch.
        at(end - 500);
        assert!(ask().is_none());
        at(end);
        free(32);
        assert_eq!(ask().unwrap().reserved, 24 << 30);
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
        assert_eq!((held.jobs, held.reserved), (8, 31 << 30));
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
            holder: None,
            bytes: 1 << 30,
            jobs: 1,
            slice: None,
            profile: None,
            launched: None,
            full: None,
            scales: false,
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
        assert_eq!(ask(), Some((8, 31)));
        free(28);
        assert_eq!((ask(), ask()), (None, None));
        at(REACH_WATCH.as_secs());
        assert_eq!(ask(), Some((8, 28)));
    }

    #[test]
    fn a_job_estimate_above_idle_memory_releases_the_line_after_a_watch() {
        let (host, at, free) = sampled(32);
        let (head, next) = (host.build().client(|| {}), host.build().client(|| {}));
        let big = step("jobs=24\nmemory_per_job_mib=1024");
        let small = step("jobs=1\nmemory_per_job_mib=1024");
        free(20);
        assert!(head.admit(0, "demo", &big, 1).unwrap().is_none());
        assert!(head.admit(0, "demo", &big, 1).unwrap().is_none());
        drop(next.admit(0, "demo", &small, 1).unwrap().expect("it fits"));
        at(REACH_WATCH.as_secs());
        let Err(HostError::Failed(why)) = head.admit(0, "demo", &big, 1) else {
            panic!("the idle pool never had room for all jobs");
        };
        assert!(why.contains(&(20_u64 << 30).to_string()), "{why}");
        assert_eq!(next.admit(0, "demo", &small, 1).unwrap().unwrap().jobs, 1);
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

    #[tokio::test(start_paused = true)]
    async fn an_implicit_cap_is_reserved_and_enforced_up_to_each_hosts_budget() {
        let mut work = step("");
        work.memcap_gb = None;
        for (budget, limit) in [(24, 24), (48, 32)] {
            let host = Host::new(budget << 30, 8, false);
            let client = host.build().client(|| {});
            let grant = client.admit(0, "demo", &work, 1).unwrap().unwrap();
            assert_eq!(grant.reserved, limit << 30);
            assert_eq!(grant.step_limit(&work), limit << 30);
        }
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
        let sample = |rules: &Rules| Ok(Capacity { bytes: rules.total });
        let rules = Rules::of(gib << 30);
        let mut host = Host::with_rules(rules.clone(), sample, true, None);
        let set = Arc::new(Mutex::new(rules));
        let read = set.clone();
        host.follow(move || read.lock().unwrap().clone());
        let pool = host.clone();
        (host, move |change: Change| {
            change(&mut set.lock().unwrap());
            pool.reread();
        })
    }

    #[test]
    fn a_plan_fits_if_a_larger_pool_held_its_estimates_before() {
        let (host, set) = adjustable(48);
        let estimate = step("jobs=32\nmemory_per_job_mib=1024");
        let limit = step("memcap_gb=32");
        assert!(host.never_fits("demo", &[&estimate, &limit]).is_none());
        set(&|r| r.total = 16 << 30);
        assert!(host.never_fits("demo", &[&estimate]).is_none());
        let (_, why) = host.never_fits("demo", &[&estimate, &limit]).unwrap();
        assert!(why.contains("memcap_gb = 32"), "{why}");
        // No pool here had as much as this asks for.
        let mut larger = step("jobs=32\nmemory_per_job_mib=1024");
        larger.memory_per_job_mib = Some(2048);
        larger.job_budget_mib = Some(65536);
        let (_, why) = host.never_fits("demo", &[&estimate, &larger]).unwrap();
        assert!(why.contains(&(64u64 << 30).to_string()), "{why}");
    }

    #[test]
    fn a_reservation_above_a_lowered_pool_can_wait_for_it_to_grow() {
        let (host, set) = adjustable(48);
        let woken = Arc::new(AtomicUsize::new(0));
        let count = woken.clone();
        let large = host.build().client(move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        let other = host.build().client(|| {});
        // Its job estimate needs 32 GiB, so it first waits in line.
        let step = step("jobs=32\nmemory_per_job_mib=1024");
        let busy = other.take(24 << 30, false).unwrap();
        assert!(large.admit(0, "demo", &step, 1).unwrap().is_none());
        set(&|r| r.total = 28 << 30);
        assert_eq!(woken.load(Ordering::SeqCst), 1);
        assert!(large.admit(0, "demo", &step, 1).unwrap().is_none());
        assert_eq!(busy.reserved, 24 << 30, "a running step keeps its grant");
        drop(busy);
        assert!(host.state.lock().unwrap().queue.is_empty());
        drop(other.take(28 << 30, false).expect("nothing is held back"));
        assert!(large.admit(0, "demo", &step, 1).unwrap().is_none());
        // Nothing changed, so nobody is woken.
        let before = woken.load(Ordering::SeqCst);
        set(&|_| {});
        assert_eq!(woken.load(Ordering::SeqCst), before);
        set(&|r| r.total = 48 << 30);
        assert_eq!(woken.load(Ordering::SeqCst), before + 1);
        assert!(large.admit(0, "demo", &step, 1).unwrap().is_some());
        // A pool that was never large enough refuses it, as before.
        let (small, _) = adjustable(28);
        let refused = small.build().client(|| {}).admit(0, "demo", &step, 1);
        assert!(matches!(refused, Err(HostError::Failed(_))));
    }

    /// The host file's pool, before the rules document lowered it, was offered to no step.
    #[test]
    fn a_pool_that_never_took_steps_holds_none_back() {
        let (host, set) = adjustable(48);
        set(&|r| r.total = 28 << 30);
        host.open();
        let client = host.build().client(|| {});
        let refused = client.admit(0, "demo", &step("jobs=32\nmemory_per_job_mib=1024"), 1);
        assert!(matches!(refused, Err(HostError::Failed(_))));
        set(&|r| r.total = 48 << 30);
        set(&|r| r.total = 28 << 30);
        assert!(
            client
                .admit(0, "demo", &step("jobs=32\nmemory_per_job_mib=1024"), 1)
                .unwrap()
                .is_none()
        );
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
            || Ok(Capacity { bytes: 50 }),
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

    /// A pool of `gib` with twelve processors that shares its ledger in `dir`.
    fn shared_gib(dir: &std::path::Path, gib: u64) -> Arc<Host> {
        Host::with_ledger(
            gib << 30,
            move || Ok(Capacity { bytes: gib << 30 }),
            false,
            Some(Ledger::open(dir).unwrap()),
        )
    }

    #[test]
    fn ordinary_successor_steps_wait_even_before_the_backfill_bound() {
        let dir = tempfile::tempdir().unwrap();
        let pool = || shared_gib(dir.path(), 12);
        let (mut a, mut b) = (pool(), pool());
        let clocks = [a.script_clock(), b.script_clock()];
        let (first, next) = (a.build().client(|| {}), b.build().client(|| {}));
        let large = step("jobs=8\nmemory_per_job_mib=1024");
        let small = step("jobs=1\nmemory_per_job_mib=1024");
        let held = first.admit(0, "demo", &large, 1).unwrap().unwrap();
        assert!(first.admit(1, "demo", &large, 1).unwrap().is_none());
        for at in [119, 120] {
            clocks.iter().for_each(|time| time(at));
            let peer = next.admit(0, "demo", &small, 1).unwrap();
            assert!(peer.is_none(), "{at}");
            let wait = next.wait().unwrap();
            assert_eq!(wait.reason, "backfill");
            assert_eq!(wait.request_bytes, 1 << 30);
            assert_eq!(wait.pool_free_bytes, Some(4 << 30));
            assert_eq!(wait.available_bytes, Some(4 << 30));
        }
        drop(held);
        assert!(first.admit(1, "demo", &large, 1).unwrap().is_some());
    }

    #[test]
    fn waiting_on_a_predecessor_interrupts_the_idle_watch() {
        let dir = tempfile::tempdir().unwrap();
        let old = shared_gib(dir.path(), 32);
        let mut new = Host::with_ledger(
            32 << 30,
            || Ok(Capacity { bytes: 20 << 30 }),
            true,
            Some(Ledger::open(dir.path()).unwrap()),
        );
        let at = new.script_clock();
        let ordinary = new.build().client(|| {});
        let work = step("jobs=24\nmemory_per_job_mib=1024");
        let ask = || ordinary.admit_ready(0, "demo", &work);
        assert!(ask().unwrap().is_none());
        assert!(ask().unwrap().is_none());
        let old_client = old.build().client(|| {});
        let held = old_client.take(16 << 30, false).unwrap();
        assert!(old_client.take(24 << 30, true).is_none());
        drop(held);
        at(REACH_WATCH.as_secs());
        assert!(ask().unwrap().is_none());
        assert_eq!(ordinary.wait().unwrap().reason, "backfill");
        assert!(old_client.take(24 << 30, true).is_some());
        assert!(ask().unwrap().is_none());
        at(2 * REACH_WATCH.as_secs());
        assert!(matches!(ask(), Err(HostError::Failed(_))));
    }

    #[test]
    fn a_gate_can_start_beside_an_aged_local_or_outgoing_waiter() {
        for (peer, ordinary_first) in [(false, true), (true, false), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let mut a = shared_gib(dir.path(), 12);
            let mut b = shared_gib(dir.path(), 12);
            let clocks = [a.script_clock(), b.script_clock()];
            let ordinary = a.build().client(|| {});
            let gate = if peer { &b } else { &a }
                .build()
                .for_gate(true)
                .client(|| {});
            let held = ordinary.take(8 << 30, false).unwrap();
            assert!(ordinary.take(9 << 30, true).is_none());
            clocks.iter().for_each(|at| at(121));
            assert!(gate.take(5 << 30, true).is_none());
            assert!(gate.take(4 << 30, false).is_some());
            drop(held);
            if ordinary_first {
                let grant = ordinary.take(9 << 30, true);
                assert_eq!(grant.is_some(), peer);
                if peer {
                    // The outgoing queue cannot see the successor's waiter.
                    assert!(gate.take(5 << 30, true).is_none());
                    drop(grant);
                    assert!(gate.take(5 << 30, true).is_some());
                    continue;
                }
            }
            let first = gate.take(5 << 30, true).unwrap();
            assert!(ordinary.take(9 << 30, true).is_none());
            drop(first);
            assert!(ordinary.take(9 << 30, true).is_some());
        }
    }

    #[test]
    fn promotion_preserves_local_gate_order_without_ordering_gates_across_pools() {
        for outgoing_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut local = shared_gib(dir.path(), 12);
            let mut peer = shared_gib(dir.path(), 12);
            let times = [local.script_clock(), peer.script_clock()];
            let at = |n| times.iter().for_each(|t| t(n));
            let a = local.build().client(|| {}).for_run("a");
            let b = peer.build().for_gate(true).client(|| {});
            let c = local.build().for_gate(true).client(|| {});
            let ask = |client: &Client| client.take(12 << 30, true);
            let held = ask(&a).unwrap();
            at(1);
            assert!(ask(&a).is_none());
            at(60);
            assert!(ask(&b).is_none());
            at(120);
            assert!(ask(&c).is_none());
            local.promote("a");
            drop(held);
            at(241);
            assert!(ask(&c).is_none());
            let (first, second) = if outgoing_first { (&a, &b) } else { (&b, &a) };
            let held = ask(first).unwrap();
            assert!(ask(second).is_none());
            drop(held);
            assert!(ask(second).is_some());
            assert!(ask(&c).is_some());
        }
    }

    #[test]
    fn small_retries_respect_local_gate_capacity_and_always_yield_to_the_predecessor() {
        for (peer, other_pool, outgoing) in [
            (false, 32, false),
            (true, 32, false),
            (true, 29, false),
            (true, 32, true),
        ] {
            for available in [29, 30] {
                let dir = tempfile::tempdir().unwrap();
                let pool = |gib: u64, reserve: u64| {
                    Host::with_ledger(
                        gib << 30,
                        move || {
                            Ok(Capacity {
                                bytes: (available + 4 - reserve) << 30,
                            })
                        },
                        true,
                        Some(Ledger::open(dir.path()).unwrap()),
                    )
                };
                let (mut a, mut b) = if outgoing {
                    let old = pool(other_pool, 5);
                    (pool(32, 4), old)
                } else {
                    (pool(32, 4), pool(other_pool, 5))
                };
                let clocks = [a.script_clock(), b.script_clock()];
                measured(&a, 30, 8);
                let gate = a.build().for_gate(true).client(|| {});
                let ordinary_host = if peer { &b } else { &a };
                let ordinary = ordinary_host.build().client(|| {});
                let work = step("memory_per_job_mib=1024");
                let held = ordinary.take(2 << 30, false).unwrap();
                assert!(gate.admit_ready(0, "demo", &work).unwrap().is_none());
                clocks.iter().for_each(|at| at(121));
                drop(held);
                let mut passed =
                    crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
                (passed.peak_bytes, passed.jobs) = (Some(1 << 30), Some(8));
                ordinary_host.record("small", "run", &passed);
                let small = ordinary.admit_ready(0, "small", &step("")).unwrap();
                assert_eq!(
                    small.is_some(),
                    outgoing || (!peer && available == 29),
                    "peer={peer}, pool={other_pool}, available={available}, outgoing={outgoing}"
                );
                drop(small);
                if available == 30 {
                    assert_eq!(
                        gate.admit_ready(0, "demo", &work)
                            .unwrap()
                            .unwrap()
                            .reserved,
                        30 << 30
                    );
                }
            }
        }
    }

    #[test]
    fn a_changed_peak_updates_the_gate_minimum_before_a_peer_retries() {
        let dir = tempfile::tempdir().unwrap();
        let a = shared_gib(dir.path(), 32);
        let b = shared_gib(dir.path(), 32);
        {
            let mut rules = a.rules.write().unwrap();
            rules.margin = 0;
            rules.least_margin = 0;
            rules.peak_runs = 1;
        }
        measured(&a, 32, 8);
        measured(&b, 1, 8);
        let gate = a.build().for_gate(true).client(|| {});
        let ordinary = b.build().client(|| {});
        let _held = ordinary.take(24 << 30, false).unwrap();
        let release = ordinary.take(2 << 30, false).unwrap();
        let ask = || gate.admit_ready(0, "demo", &step("")).unwrap();
        assert!(ask().is_none());
        let mut passed = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
        (passed.peak_bytes, passed.jobs) = (Some(8 << 30), Some(8));
        a.record("demo", "second", &passed);
        assert!(ask().is_none());
        drop(release);
        assert!(
            ordinary
                .admit_ready(0, "demo", &step(""))
                .unwrap()
                .is_none()
        );
        assert_eq!(ask().unwrap().reserved, 8 << 30);
    }

    #[test]
    fn an_attached_gate_promotes_queued_and_later_steps_of_its_leader() {
        let (host, at, _) = sampled(12);
        let ordinary = host.build().client(|| {}).for_run("other");
        let leader = host.build().client(|| {}).for_run("ready");
        let held = ordinary.take(12 << 30, false).unwrap();
        assert!(ordinary.take(12 << 30, true).is_none());
        at(121);
        assert!(leader.take(8 << 30, true).is_none());
        host.promote("ready");
        drop(held);
        assert!(ordinary.take(12 << 30, true).is_none());
        let _first = leader.take(8 << 30, true).unwrap();
        assert!(leader.take(4 << 30, true).is_some());
        host.forget_gate("ready");
        assert!(leader.take(4 << 30, true).is_none());
    }

    #[test]
    fn a_fixed_main_waits_for_ordinary_steps_and_never_holds_one_up() {
        let (host, at, _) = sampled(12);
        let ordinary = host.build().client(|| {});
        let main = host.build().last(true).client(|| {});
        let held = ordinary.take(8 << 30, false).unwrap();
        assert!(main.take(9 << 30, true).is_none());
        // Past the backfill bound an ordinary waiter would hold up those after it.
        at(1000);
        let second = ordinary.take(2 << 30, true).unwrap();
        assert!(ordinary.take(10 << 30, true).is_none());
        // What is free is enough for this one, but an ordinary step waits.
        let other = host.build().last(true).client(|| {});
        assert!(other.take(1 << 30, true).is_none());
        drop((held, second));
        assert!(main.take(9 << 30, true).is_none());
        drop(ordinary.take(10 << 30, true).unwrap());
        assert!(main.take(9 << 30, true).is_some());
    }

    #[test]
    fn a_small_step_of_a_fixed_main_yields_to_a_waiter_that_does_not_fit_yet() {
        for gate in [false, true] {
            let (host, _, _) = sampled(12);
            measured(&host, 1, 8);
            let before = host.build().for_gate(gate).client(|| {});
            let main = host.build().last(true).client(|| {});
            let ask = || main.admit_ready(0, "demo", &step("")).unwrap();
            let held = before.take(8 << 30, false).unwrap();
            assert!(before.take(10 << 30, true).is_none());
            assert!(ask().is_none());
            drop(held);
            drop(before.take(10 << 30, true).unwrap());
            assert!(ask().is_some());
        }
    }

    #[test]
    fn a_fixed_main_holds_up_no_other_pool_and_waits_for_each() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (shared_gib(dir.path(), 12), shared_gib(dir.path(), 12));
        let shown = || waiter(&old.ledger.as_ref().unwrap().path).exists();
        let main = old.build().last(true).client(|| {});
        let ready = old.build().client(|| {});
        let next = new.build().client(|| {});
        let held = next.take(8 << 30, false).unwrap();
        assert!(main.take(9 << 30, true).is_none());
        assert!(!shown());
        let second = next.take(2 << 30, true).unwrap();
        // The marker follows the highest class that waits.
        assert!(ready.take(10 << 30, true).is_none());
        assert!(shown());
        assert!(next.take(1 << 30, false).is_none());
        ready.end_wait(10 << 30);
        assert!(!shown());
        // The later pool's own waiter is before the earlier pool's main.
        assert!(next.take(11 << 30, true).is_none());
        drop((held, second));
        assert!(main.take(9 << 30, true).is_none());
        drop(next.take(11 << 30, true).unwrap());
        assert!(main.take(9 << 30, true).is_some());
    }

    #[test]
    fn a_small_step_yields_to_a_gate_that_can_start() {
        let (host, set) = adjustable(12);
        set(&|r| r.small = 0);
        measured(&host, 1, 8);
        let ordinary = host.build().client(|| {});
        let gate = host.build().for_gate(true).client(|| {});
        let small = step("");
        let ask = || ordinary.admit_ready(0, "demo", &small).unwrap();
        let held = ordinary.take(12 << 30, false).unwrap();
        assert!(gate.take(12 << 30, true).is_none());
        assert!(ask().is_none());
        set(&|r| r.small = 1 << 30);
        drop(held);
        assert!(ask().is_none());
        let _gate = gate.take(12 << 30, true).unwrap();
        assert!(ask().is_some());
    }

    #[test]
    fn the_pool_balance_and_the_host_sample_are_distinct() {
        for session in [false, true] {
            let (mut host, _, free) = sampled(12);
            Arc::get_mut(&mut host).unwrap().session = session;
            free(74);
            let client = host.build().client(|| {});
            let _held = client.take(10 << 30, false).unwrap();
            let work = step("jobs=4\nmemory_per_job_mib=1024");
            assert!(client.admit_ready(0, "demo", &work).unwrap().is_none());
            let wait = client.wait().unwrap();
            assert_eq!(wait.pool_free_bytes, Some(2 << 30));
            assert_eq!(wait.available_bytes, (!session).then_some(64 << 30));
        }
    }

    #[test]
    fn live_figures_scale_only_measured_reservations_and_bypass_at_the_raw_peak() {
        let (host, set) = adjustable(12);
        let mut work = step("");
        work.memcap_gb = Some(8);
        let other = host.build().client(|| {});
        let client = host.build().client(|| {});
        let ask = || client.admit_ready(0, "demo", &work).unwrap();
        let full = other.take(12 << 30, false).unwrap();
        assert!(ask().is_none());
        set(&|r| {
            r.count_percent = 50;
            r.small = 0;
        });
        assert!(ask().is_none());
        assert_eq!(client.wait().unwrap().request_bytes, 8 << 30);
        measured(&host, 1, 8);
        assert!(ask().is_none());
        let wait = client.wait().unwrap();
        assert_eq!(wait.reason, "memory-pool");
        assert_eq!(
            (wait.available_bytes, wait.request_bytes),
            (Some(0), 640 << 20)
        );
        set(&|r| r.small = 1023 << 20);
        assert!(ask().is_none());
        set(&|r| r.small = 1024 << 20);
        let grant = ask().unwrap();
        assert_eq!(grant.reserved, 640 << 20);
        assert_eq!(grant.session_limit(work.memcap_bytes()), 8 << 30);
        drop(full);
        assert!(other.take(12 << 30, false).is_none());
        drop(grant);
        assert!(other.take(12 << 30, false).is_some());
    }

    #[test]
    fn a_profile_grant_blocks_a_second_full_request_across_handover() {
        let dir = tempfile::tempdir().unwrap();
        let pool = || {
            let mut pool = shared_gib(dir.path(), 6);
            let host = Arc::get_mut(&mut pool).unwrap();
            host.session = true;
            host.profiles = true;
            pool
        };
        let (a, b) = (pool(), pool());
        let first = a.build().client(|| {});
        let next = b.build().client(|| {});
        let step = step("jobs=8\nmemory_per_job_mib=512\njob_budget_mib=4096");
        let grant = first.admit(0, "demo", &step, 1).unwrap().unwrap();
        assert_eq!(grant.jobs, 8);
        // No PID yet. Both registries must still see the entire grant.
        assert!(next.admit(1, "demo", &step, 1).unwrap().is_none());
        drop(grant);
        assert_eq!(next.admit(1, "demo", &step, 1).unwrap().unwrap().jobs, 8);
    }

    #[test]
    fn serial_lanes_validate_and_apply_the_same_host_rules() {
        let platform = crate::build::Platform::current().unwrap();
        let mut recipe = crate::Recipe::parse("repo='demo'\n[[step]]\nname='suite'\nrun='true'\njobs=9\n[[step]]\nname='lint'\nrun='true'").unwrap();
        let mut rules = Rules::of(0);
        let arch = std::env::consts::ARCH;
        rules.check_recipe(&recipe, platform, arch, 8).unwrap();
        assert_eq!(rules.jobs_for(&recipe.steps[0], 4), Ok(4));
        assert_eq!(rules.jobs_for(&recipe.steps[1], 16), Ok(8));
        assert_eq!(rules.jobs_for(&recipe.steps[1], 3), Ok(3));
        rules.jobs_by_step = std::collections::BTreeMap::from([("suite".into(), 8)]).into();
        rules.set_jobs(&mut recipe, platform, arch, 8).unwrap();
        assert_eq!(
            (recipe.steps[0].jobs, recipe.steps[1].jobs),
            (Some(8), Some(8))
        );
    }

    /// hgl-ai#5971: only the default gives way to the memory budget.
    #[test]
    fn an_explicit_count_is_never_lowered_to_the_memory_budget() {
        const TWO: &str = "memory_per_job_mib=512\njob_budget_mib=1024";
        let mut rules = Rules::of(0);
        assert_eq!(rules.jobs_for(&step(TWO), 16), Ok(2));
        assert_eq!(rules.jobs_for(&step(TWO), 1), Ok(1));
        // The recipe's own check refuses these two earlier.
        let (mut new, mut old) = (step(TWO), step(TWO));
        new.jobs = Some(8);
        old.min_jobs = Some(8);
        // A host with few processors refuses them too.
        let refused = |rules: &Rules, work: &Step| {
            for processors in [16, 2, 1] {
                let why = rules.jobs_for(work, processors).unwrap_err();
                assert!(why.contains("requests 8 jobs"), "{processors}: {why}");
            }
        };
        refused(&rules, &new);
        refused(&rules, &old);
        let work = step(TWO);
        rules.jobs_by_step = std::collections::BTreeMap::from([(work.name.clone(), 8)]).into();
        refused(&rules, &work);
    }

    #[test]
    fn eight_jobs_wait_when_free_memory_would_only_cover_three() {
        const G: u64 = 1 << 30;
        let free = Arc::new(AtomicU64::new(3 * G));
        let sample = free.clone();
        let host = Host::with_ledger(
            8 * G,
            move || {
                Ok(Capacity {
                    bytes: sample.load(Ordering::SeqCst),
                })
            },
            true,
            None,
        );
        let client = host.build().client(|| {});
        let work = step("jobs=8\nmemory_per_job_mib=1024");
        assert!(client.admit(0, "demo", &work, 1).unwrap().is_none());

        assert!(host.state.lock().unwrap().running.is_empty());
        free.store(8 * G, Ordering::SeqCst);
        let grant = client.admit(0, "demo", &work, 1).unwrap().unwrap();
        assert_eq!((grant.jobs, grant.reserved), (8, 8 * G));
    }

    #[tokio::test(start_paused = true)]
    async fn an_explicit_cap_is_refused_even_with_a_small_estimate_or_peak() {
        let mut work = step("jobs=7\nmemory_per_job_mib=2816\njob_budget_mib=21504");
        work.memcap_gb = Some(28);
        for session in [false, true] {
            let mut host = Host::new(24 << 30, 32, false);
            Arc::get_mut(&mut host).unwrap().session = session;
            measured(&host, 1, 7);
            let client = host.build().client(|| {});
            match client.admit_ready(0, "demo", &work) {
                Err(HostError::Failed(reason)) => assert_eq!(
                    reason,
                    format!(
                        "step compile requests {} bytes, host step budget is {} bytes. In tests.toml, lower the `memcap_gb = 28` line for this step",
                        28u64 << 30,
                        24u64 << 30
                    )
                ),
                _ => panic!("oversized explicit cap must be refused"),
            }
            assert!(client.wait().is_none());
        }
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
        let ledger = outgoing.ledger.as_ref().unwrap();
        std::fs::write(details(&ledger.path), b"[").unwrap();
        let json = dir.path().join("records").join(format!("{nonce}.json"));
        let saved = std::fs::read(&json).unwrap();
        std::fs::write(&json, b"{").unwrap();

        let err = repair_and_check(&incoming).unwrap_err();
        assert!(err.to_string().contains("InvalidData"));
        assert!(incoming.fence.get().is_none());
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
        assert!(repair_and_check(&verifier).is_err());
        assert!(verifier.fence.get().unwrap().contains("60 bytes"));
        uncovered.remove().unwrap();

        std::fs::write(&json, saved).unwrap();
        repair_and_check(&incoming).unwrap();
        assert!(peer.take(1, false).is_none());
        let small = Need {
            small: true,
            peak: 1,
            per_job: 1,
            ..Need::fixed(1, 1)
        };
        let try_small = || {
            peer.seek(
                &mut incoming.state.lock().unwrap(),
                0,
                small,
                || Duration::ZERO,
                false,
                None,
            )
        };
        assert!(try_small().is_none());
        record.remove().unwrap();
        drop(permit);
        repair_and_check(&incoming).unwrap();
        assert!(incoming.fence.get().is_none());
        assert!(try_small().is_some());
        assert!(peer.take(100, false).is_some());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_uncovered_profile_fences_a_successor_during_takeover() {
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
        // The owner can use its balance. A successor must wait.
        assert!(old.take(40, false).is_some());
        assert!(new.take(1, false).is_none());
        let json = dir.path().join("records").join(format!("{nonce}.json"));
        let saved = std::fs::read(&json).unwrap();
        std::fs::write(&json, b"{").unwrap();
        let err = repair_and_check(&outgoing).unwrap_err();
        assert!(err.to_string().contains("InvalidData"));
        assert!(err.to_string().contains("Restore"));
        assert!(old.take(1, false).is_none());
        assert!(outgoing.fence.get().is_none());
        std::fs::write(&json, saved).unwrap();
        repair_and_check(&outgoing).unwrap();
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
        repair_and_check(&outgoing).unwrap();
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
    fn session_lanes_keep_their_cap_and_cold_linux_falls_back_to_cap() {
        let mut host = Host::new(64 << 30, 32, false);
        Arc::get_mut(&mut host).unwrap().session = true;
        let a = host.build().client(|| {});
        let b = host.build().client(|| {});
        let held = a
            .admit(
                0,
                "demo",
                &step("jobs=8\nmemory_per_job_mib=512\nmemcap_gb=40"),
                1,
            )
            .unwrap()
            .unwrap();
        assert_eq!(held.jobs, 8);
        assert!(
            b.admit(0, "demo", &step("memcap_gb=40"), 1)
                .unwrap()
                .is_none()
        );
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
        let cold = Host::new(64 << 30, 32, true);
        let c = cold.build().client(|| {});
        let _held = c
            .admit(0, "demo", &step("memcap_gb=40"), 1)
            .unwrap()
            .unwrap();
        assert_eq!(cold.state.lock().unwrap().reserved, 40 << 30);
    }

    #[test]
    fn unmeasured_session_step_without_memcap_uses_unmeasured_gib_even_with_job_estimate() {
        const G: u64 = 1 << 30;
        let mut host = Host::new(24 * G, 8, false);
        Arc::get_mut(&mut host).unwrap().session = true;
        host.rules.write().unwrap().unmeasured = 8 * G;

        let plain = step("");
        let small = step("jobs=2\nmemory_per_job_mib=512");
        let large = step("jobs=8\nmemory_per_job_mib=3584");
        let explicit = step("jobs=2\nmemory_per_job_mib=512\nmemcap_gb=28");

        {
            let state = host.state.lock().unwrap();
            let rules = host.rules();
            for s in [&plain, &small, &large] {
                let need = host.measure("demo", s, &state.peaks, &rules).unwrap();
                assert_eq!(need.minimum, 8 * G, "{}", s.name);
                assert_eq!(need.lever, Lever::Unmeasured, "{}", s.name);
            }
        }
        assert_eq!(host.never_fits("demo", &[&plain, &small, &large]), None);
        assert!(host.never_fits("demo", &[&explicit]).is_some());

        let client = host.build().client(|| {});
        let grant = client.admit_ready(0, "demo", &large).unwrap().unwrap();
        assert_eq!((grant.jobs, grant.reserved), (8, 8 * G));
        assert_eq!(grant.step_limit(&large), 24 * G);
        assert!(matches!(
            client.admit_ready(1, "demo", &explicit),
            Err(HostError::Failed(_))
        ));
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
                    Ok(Capacity { bytes: 32 })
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

    /// hgl-ai#6298: a question costs no pass of its own, and a reading stays whole.
    #[test]
    fn one_reading_of_the_host_serves_the_questions_of_a_second() {
        use super::super::resident::{Bytes, Readings};
        static PASSES: AtomicU64 = AtomicU64::new(0);
        static RSS: AtomicU64 = AtomicU64::new(20);
        static FREE: AtomicU64 = AtomicU64::new(32);
        static NOW: AtomicU64 = AtomicU64::new(0);
        fn pass() -> Bytes {
            PASSES.fetch_add(1, Ordering::SeqCst);
            Bytes::from([("held".into(), RSS.load(Ordering::SeqCst))])
        }
        let mut host = Host::with_ledger(
            100,
            || {
                Ok(Capacity {
                    bytes: FREE.load(Ordering::SeqCst),
                })
            },
            true,
            None,
        );
        let h = Arc::get_mut(&mut host).unwrap();
        h.readings = Some(Mutex::new(Readings::by(pass)));
        h.clock = Some(Box::new(|_| {
            Duration::from_millis(NOW.load(Ordering::SeqCst))
        }));
        let held = host.build().client(|| {}).take(30, false).unwrap();
        held.registration()
            .record_start(Some("held".into()), Duration::ZERO);
        NOW.store(1_000, Ordering::SeqCst);
        PASSES.store(0, Ordering::SeqCst);

        // 32 free, and 10 of the held 30 may still come. A step that waits costs no pass.
        let asks = |bytes| host.build().client(|| {}).take(bytes, false).is_some();
        for _ in 0..50 {
            assert!(!asks(23));
        }
        assert_eq!(PASSES.load(Ordering::SeqCst), 2);
        // Within the second the step lets its memory go, and other work takes it. The
        // step may want it back, so a start on the reading of before would promise it twice.
        RSS.store(0, Ordering::SeqCst);
        assert!(!asks(22));
        assert_eq!(PASSES.load(Ordering::SeqCst), 4);
        assert!(!asks(3) && asks(2));
        // It has more than it reserved: the pool is charged with that.
        RSS.store(90, Ordering::SeqCst);
        FREE.store(200, Ordering::SeqCst);
        NOW.store(2_000, Ordering::SeqCst);
        assert!(!asks(11) && asks(10));
    }

    /// A pool of 32 GiB where the step "held" has 4 GiB in memory.
    fn shown_pool() -> (Arc<Host>, impl Fn(u64), impl Fn(u64)) {
        use super::super::resident::{Bytes, Readings};
        let (mut host, at, free) = sampled(32);
        let h = Arc::get_mut(&mut host).unwrap();
        h.readings = Some(Mutex::new(Readings::by(|| {
            Bytes::from([("held".into(), 4 << 30)])
        })));
        h.pressure = || Some(false);
        (host, at, free)
    }

    fn start(client: &Client, work: &Step) -> Permit {
        let held = client.admit_ready(0, "demo", work).unwrap().unwrap();
        held.registration()
            .record_start(Some("held".into()), Duration::ZERO);
        held
    }

    fn shown(host: &Host) -> serde_json::Value {
        host.memory().unwrap().report("test-a")
    }

    fn gibs<const N: usize>(row: &serde_json::Value, names: [&str; N]) -> [u64; N] {
        names.map(|name| row[format!("{name}_bytes")].as_u64().unwrap() >> 30)
    }

    /// hgl-ai#8091: 48 steps waited beside free memory, and nothing said for what.
    #[test]
    fn the_memory_shown_is_reserved_in_use_and_growth_with_the_longest_wait() {
        let (host, at, free) = shown_pool();
        free(30);
        let work = step("jobs=20\nmemory_per_job_mib=1024");
        let client = |run| host.build().client(|| {}).for_run(run);
        let ask = |c: &Client| c.admit_ready(0, "demo", &work).unwrap();
        let (holder, first, second) = (client("run-a"), client("run-b"), client("run-c"));
        let held = start(&holder, &work);
        at(10);
        assert!(ask(&first).is_none());
        at(100);
        assert!(ask(&second).is_none());
        at(311);
        // Asking again does not begin the wait anew.
        assert!(ask(&first).is_none());
        let row = shown(&host);
        let names = ["reserved", "in_use", "growth", "available"];
        assert_eq!(gibs(&row, names), [20, 4, 16, 30]);
        assert_eq!(row["waiting_steps"], 2);
        assert_eq!(row["oldest_wait"]["step"], "run-b/compile");
        assert_eq!(row["oldest_wait"]["seconds"], 301);
        let alarm = row["alarm"].as_str().unwrap();
        assert!(alarm.contains("held by run-a/compile (20G)"), "{alarm}");
        // All of it is the recipe's estimate.
        assert!(!row["fix"].as_str().unwrap().contains("step_count_percent"));
        assert_eq!(gibs(&row, ["unscaled", "fixed"]), [20, 20]);

        drop((first, second, held));
        let row = shown(&host);
        assert_eq!(row["reserved_bytes"], 0);
        assert_eq!(row["in_use_bytes"], 0);
        assert!(row["oldest_wait"].is_null() && row["alarm"].is_null());
    }

    #[test]
    fn a_wait_behind_another_step_is_no_wait_for_memory() {
        let (host, at, _) = shown_pool();
        let client = |run| host.build().client(|| {}).for_run(run);
        let (holder, gate, next) = (client("run-a"), client("run-b"), client("run-c"));
        let work = step("jobs=20\nmemory_per_job_mib=1024");
        let small = step("jobs=2\nmemory_per_job_mib=1024");
        let held = start(&holder, &work);
        let ask = |c: &Client, step| c.admit_ready(0, "demo", step).unwrap();
        // It would fit, but the first in the line is not passed after two minutes.
        assert!(ask(&gate, &work).is_none());
        at(200);
        assert!(ask(&next, &small).is_none());
        at(900);
        assert!(ask(&gate, &work).is_none());
        assert!(ask(&next, &small).is_none());
        let row = shown(&host);
        assert_eq!(row["oldest_memory_wait"]["step"], "run-b/compile");
        drop(gate);
        let waits = host.state.lock().unwrap();
        let waiter = &waits.queue[0];
        assert_eq!(
            waiter.elapsed(Duration::from_secs(900)).total().as_secs(),
            700
        );
        assert!(waiter.short.is_none());
        drop(waits);
        let row = shown(&host);
        assert_eq!(row["oldest_wait"]["seconds"], 700);
        assert!(row["oldest_memory_wait"].is_null() && row["alarm"].is_null());

        // The time for memory counts from when memory is all that it waits for, and a
        // turn of another step in between does not lose what was counted.
        assert!(ask(&next, &work).is_none());
        at(1000);
        let mut state = host.state.lock().unwrap();
        let waiter = &mut state.queue[0];
        waiter.held_up(None, Duration::from_secs(1000));
        waiter.held_up(Some(Bound::Pool), Duration::from_secs(1100));
        let waited = waiter.elapsed(Duration::from_secs(1150));
        assert_eq!(
            (waited.memory.as_secs(), waited.total().as_secs()),
            (150, 950)
        );
        drop((state, held));
    }

    /// A run goes on in the outgoing tester, and only the other one still shows the host.
    #[test]
    fn a_wait_in_another_tester_counts_and_raises_the_alarm() {
        let dir = tempfile::tempdir().unwrap();
        let [(old, at_old), (new, at_new)] = two_testers(dir.path());
        let work = step("jobs=20\nmemory_per_job_mib=1024");
        let client = |pool: &Arc<Host>, run| pool.build().client(|| {}).for_run(run);
        let ask = |c: &Client, index| c.admit_ready(index, "demo", &work).unwrap();
        let (going, next) = (client(&old, "run-a"), client(&new, "run-b"));
        let held = ask(&going, 0).unwrap();
        assert!(ask(&going, 1).is_none());
        at_new(360);
        let row = shown(&new);
        assert_eq!(row["waiting_steps"], 1);
        let wait = serde_json::json!({"step":"run-a/compile","seconds":360});
        assert_eq!(
            (&row["oldest_wait"], &row["oldest_memory_wait"]),
            (&wait, &wait)
        );
        let alarm = row["alarm"].as_str().unwrap();
        assert!(alarm.contains("held by run-a/compile (20G)"), "{alarm}");
        assert!(row["fix"].as_str().unwrap().contains("fewer jobs"));

        // A later wait here adds to the count alone, and both testers show the same.
        assert!(ask(&next, 0).is_none());
        at_old(400);
        at_new(400);
        let row = shown(&new);
        assert_eq!(
            (&row["waiting_steps"], &row["oldest_wait"]["seconds"]),
            (&2.into(), &400.into())
        );
        assert_eq!(shown(&old), row);

        // The step that waited starts: no look of its tester is needed for the others.
        drop(held);
        let held = ask(&going, 1).unwrap();
        let row = shown(&new);
        assert_eq!(row["waiting_steps"], 1);
        assert_eq!(row["oldest_wait"]["step"], "run-b/compile");
        assert!(row["alarm"].is_null(), "{row}");

        // Nor does a tester that is gone leave a wait behind.
        assert!(ask(&going, 2).is_none());
        drop((held, going, old));
        assert_eq!(shown(&new)["waiting_steps"], 1);
        drop((next, new));
        let left = std::fs::read_dir(dir.path()).unwrap();
        let left = left.map(|f| f.unwrap().file_name().into_string().unwrap());
        assert_eq!(left.filter(|f| f.contains("waits")).count(), 0);
    }

    /// A pool and what sets its clock.
    type Scripted = (Arc<Host>, Box<dyn Fn(u64)>);

    /// Two pools of one host, each with its clock.
    fn two_testers(dir: &std::path::Path) -> [Scripted; 2] {
        [(); 2].map(|()| {
            let mut pool = shared_gib(dir, 32);
            let at = pool.script();
            (pool, Box::new(at) as _)
        })
    }

    /// hgl-ai#8603: a holder without a reading looked as if it used nothing.
    #[test]
    fn only_a_holder_that_was_read_has_figures_and_a_measured_zero_is_one() {
        use super::super::resident::{Bytes, Readings};
        let passes: [(fn() -> Bytes, _); 3] = [
            (|| Bytes::from([("held".into(), 6 << 30)]), Some((6, 2))),
            (|| Bytes::from([("held".into(), 0)]), Some((0, 8))),
            // No process shows the step.
            (Bytes::new, None),
        ];
        for (pass, read) in passes {
            let dir = tempfile::tempdir().unwrap();
            let [(old, _), (mut new, at_new)] = two_testers(dir.path());
            Arc::get_mut(&mut new).unwrap().readings = Some(Mutex::new(Readings::by(pass)));
            let client = old.build().client(|| {}).for_run("run-a");
            let _held = start(&client, &step("jobs=8\nmemory_per_job_mib=1024"));
            // Each figure by itself, in the sums and of the holder. Unknown is null.
            let has = |row: &serde_json::Value, read: Option<(u64, u64)>| {
                let (used, growth) = read.unzip();
                for part in [row, &row["holders"][0]] {
                    for (name, gib) in [("in_use_bytes", used), ("growth_bytes", growth)] {
                        let bytes = serde_json::json!(gib.map(|n| n << 30));
                        assert_eq!(part.get(name), Some(&bytes), "{name}: {row}");
                    }
                }
            };
            let free = || {
                let state = new.state.lock().unwrap();
                let (free, pool, _) = new.free(&state, ORDINARY).unwrap();
                (free.bytes >> 30, pool >> 30)
            };
            has(&shown(&new), read);
            let (used, _) = read.unwrap_or_default();
            assert_eq!(free(), (24 + used, 24));

            // Its details are torn: the whole reservation is charged, and no use is known.
            at_new(10);
            std::fs::write(details(&old.ledger.as_ref().unwrap().path), "[{").unwrap();
            let row = shown(&new);
            assert_eq!(row["reserved_bytes"], 8u64 << 30);
            has(&row, None);
            assert_eq!(free(), (24, 24));
        }
    }

    #[test]
    fn a_look_goes_by_the_settings_in_force() {
        let (mut host, at, _) = shown_pool();
        let percent = Arc::new(AtomicUsize::new(100));
        let read = percent.clone();
        host.follow(move || Rules {
            count_percent: read.load(Ordering::SeqCst) as u32,
            ..Rules::of(32 << 30)
        });
        let _waits = host.hold_and_wait("run-a");
        at(360);
        percent.store(50, Ordering::SeqCst);
        let fix = shown(&host)["fix"].as_str().unwrap().to_owned();
        assert!(fix.contains("step_count_percent (now 50)"), "{fix}");
    }

    #[test]
    fn a_step_that_leaves_the_line_takes_its_wait_with_it_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let [(old, at_old), (new, at_new)] = two_testers(dir.path());
        let work = step("jobs=20\nmemory_per_job_mib=1024");
        let client = |run| old.build().client(|| {}).for_run(run);
        let ask = |c: &Client, index| c.admit_ready(index, "demo", &work).unwrap();
        let (first, second) = (client("run-a"), client("run-b"));
        let _held = ask(&first, 0).unwrap();
        assert!(ask(&first, 1).is_none());
        // Soon enough that the first in the line may still be passed.
        at_old(100);
        assert!(ask(&second, 0).is_none());
        assert!(ask(&second, 1).is_none());
        at_new(360);
        assert!(shown(&new)["alarm"].is_string());
        // It is withdrawn, and no step asks again.
        first.withdraw(|index| index == 1);
        let row = shown(&new);
        assert_eq!(row["waiting_steps"], 2);
        let wait = serde_json::json!({"step":"run-b/compile","seconds":260});
        assert_eq!(row["oldest_wait"], wait);
        assert_eq!(row["oldest_memory_wait"], wait);
        assert!(row["alarm"].is_null(), "{row}");
        second.end_wait(0);
        assert_eq!(shown(&new)["waiting_steps"], 1);
        drop(second);
        assert_eq!(shown(&new)["waiting_steps"], 0);
    }

    /// Its queue holds up no other pool, so no marker shows it.
    #[test]
    fn a_fixed_main_that_waits_in_another_tester_counts_too() {
        let dir = tempfile::tempdir().unwrap();
        let [(old, _), (new, at_new)] = two_testers(dir.path());
        let work = step("jobs=20\nmemory_per_job_mib=1024");
        let main = old.build().last(true).client(|| {}).for_run("run-a");
        let ask = |index| main.admit_ready(index, "demo", &work).unwrap();
        let _held = ask(0).unwrap();
        assert!(ask(1).is_none());
        assert!(!waiter(&old.ledger.as_ref().unwrap().path).exists());
        at_new(360);
        let row = shown(&new);
        assert_eq!(row["waiting_steps"], 1);
        assert_eq!(row["oldest_memory_wait"]["seconds"], 360);
        assert!(row["alarm"].is_string(), "{row}");
        main.end_wait(1);
        let row = shown(&new);
        assert_eq!(row["waiting_steps"], 0);
        assert!(row["alarm"].is_null(), "{row}");
    }

    #[test]
    fn waits_that_cannot_be_read_are_not_taken_for_none() {
        use super::super::memory::{Turn, follow};
        let dir = tempfile::tempdir().unwrap();
        let [(old, _), (new, at_new)] = two_testers(dir.path());
        let _waits = old.hold_and_wait("run-a");
        at_new(360);
        let look = || new.memory().ok().map(|m| m.report("test-a"));
        let (alarm, turn) = follow(&serde_json::Value::Null, look());
        assert_eq!(turn, Some(Turn::Begins));
        let path = longest(&old.ledger.as_ref().unwrap().path);
        let whole = std::fs::read(&path).unwrap();
        let none = serde_json::to_vec(&Waits::default()).unwrap();
        for damaged in [&whole[..whole.len() / 2], &[], &none] {
            std::fs::write(&path, damaged).unwrap();
            let (kept, turn) = follow(&alarm, look());
            assert_eq!((&kept["alarm"], turn), (&alarm["alarm"], None));
            assert_eq!(kept["unavailable"], true);
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(look().is_none());
        std::fs::remove_dir(&path).unwrap();
        // A tester from before this has no such file, and says only that steps wait.
        assert_eq!(look().unwrap()["waiting_steps"], 0);
        std::fs::write(&path, &whole).unwrap();
        assert_eq!(follow(&alarm, look()), (alarm.clone(), None));
    }

    #[test]
    fn waits_that_could_not_be_written_are_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let [(old, _), (new, _)] = two_testers(dir.path());
        let path = longest(&old.ledger.as_ref().unwrap().path);
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let _waits = old.hold_and_wait("run-a");
        assert!(old.state.lock().unwrap().waiter_dirty);
        assert!(new.memory().is_err());
        std::fs::remove_dir(&path).unwrap();
        old.retry_waiter();
        assert!(!old.state.lock().unwrap().waiter_dirty);
        assert_eq!(shown(&new)["waiting_steps"], 1);
    }

    /// The queue is then as it was before the failed write, but the file is not.
    #[test]
    fn a_failed_write_is_made_good_when_the_line_is_as_before() {
        for recovers_first in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let [(old, _), (new, _)] = two_testers(dir.path());
            let work = step("jobs=20\nmemory_per_job_mib=1024");
            let client = |run| old.build().client(|| {}).for_run(run);
            let ask = |c: &Client, index| c.admit_ready(index, "demo", &work).unwrap();
            let (first, second) = (client("run-a"), client("run-b"));
            let _held = ask(&first, 0).unwrap();
            assert!(ask(&first, 1).is_none());
            let before = shown(&new);
            assert_eq!(before["waiting_steps"], 1);

            let path = longest(&old.ledger.as_ref().unwrap().path);
            let whole = std::fs::read(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(&path).unwrap();
            assert!(ask(&second, 0).is_none());
            let recover = || {
                std::fs::remove_dir(&path).unwrap();
                std::fs::write(&path, &whole[..whole.len() / 2]).unwrap();
                assert!(new.memory().is_err());
            };
            if recovers_first {
                recover();
                second.end_wait(0);
            } else {
                second.end_wait(0);
                recover();
                old.retry_waiter();
            }
            assert_eq!(shown(&new), before);
            assert!(!old.state.lock().unwrap().waiter_dirty);
        }
    }

    /// The outgoing tester has no step left that asks, and only repairs its record.
    #[test]
    fn a_repair_clears_the_wait_of_the_last_step_that_left() {
        let dir = tempfile::tempdir().unwrap();
        let [(old, _), (new, at_new)] = two_testers(dir.path());
        let work = step("jobs=20\nmemory_per_job_mib=1024");
        let client = new.build().client(|| {});
        let _held = client.admit_ready(0, "demo", &work).unwrap().unwrap();
        let waits = old.hold_and_wait("run-a");
        let own = &old.ledger.as_ref().unwrap().path;
        let path = longest(own);
        let whole = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        drop(waits);
        assert!(!waiter(own).exists());
        // Its own look does not fail by it.
        assert_eq!(shown(&old)["waiting_steps"], 0);
        assert!(old.state.lock().unwrap().waiter_dirty);

        // The storage is good again, and has the file from before.
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, &whole).unwrap();
        at_new(360);
        assert!(shown(&new)["alarm"].is_string());
        old.repair().unwrap();
        let row = shown(&new);
        assert_eq!(row["waiting_steps"], 0);
        assert!(row["alarm"].is_null(), "{row}");
        assert!(!old.state.lock().unwrap().waiter_dirty);
    }

    #[test]
    fn each_request_knows_the_setting_that_makes_it_less() {
        let host = Host::new(64 << 30, 16, true);
        let lever = |step: &Step, percent: u32| {
            let rules = Rules {
                count_percent: percent,
                ..Rules::of(64 << 30)
            };
            let state = host.state.lock().unwrap();
            let need = host.measure("demo", step, &state.peaks, &rules).unwrap();
            need.lever
        };
        // With `memcap_gb` the reservation is the step's hard limit.
        let limit = step("memcap_gb=40");
        let plain = step("");
        let jobs = step("memory_per_job_mib=1024");
        assert_eq!(lever(&limit, 100), Lever::None);
        assert_eq!(lever(&plain, 100), Lever::Unmeasured);
        assert_eq!(lever(&jobs, 100), Lever::Jobs);
        // No step runs with fewer than one job, also where its budget holds only one.
        for one in ["jobs=1", "job_budget_mib=1024"] {
            let one = step(&format!("memory_per_job_mib=1024\n{one}"));
            assert_eq!(lever(&one, 100), Lever::None);
        }
        measured(&host, 20, 8);
        for step in [&limit, &plain, &jobs] {
            assert_eq!(lever(step, 100), Lever::Percent);
            assert_eq!(lever(step, 1), Lever::None);
        }
    }

    #[test]
    fn a_grant_is_shown_whole_after_the_pool_was_made_smaller() {
        let (host, _, _) = shown_pool();
        let client = host.build().client(|| {});
        let _held = start(&client, &step("jobs=20\nmemory_per_job_mib=1024"));
        host.rules.write().unwrap().total = 8 << 30;
        assert_eq!(gibs(&shown(&host), ["reserved", "growth"]), [20, 16]);
        let (free, left, _) = host.free(&host.state.lock().unwrap(), ORDINARY).unwrap();
        assert_eq!((free.bytes >> 30, left), (16, 0));
    }

    #[test]
    fn a_grant_keeps_what_it_had_reserved_at_the_whole_percentage() {
        let (host, _, _) = shown_pool();
        measured(&host, 20, 8);
        host.rules.write().unwrap().count_percent = 50;
        let client = host.build().client(|| {});
        let _held = start(&client, &step("jobs=8"));
        host.rules.write().unwrap().count_percent = 25;
        let row = shown(&host);
        assert_eq!(gibs(&row, ["reserved", "unscaled", "fixed"]), [11, 22, 0]);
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
        // The sibling joins the line, but its waiter file cannot be written.
        std::fs::create_dir(&path).unwrap();
        assert!(old.take(40, true).is_none());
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
    fn a_waiter_blocks_the_successor_until_admitted_or_cancelled() {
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
            )
        };
        let busy = ask(&old, 60, 0).unwrap();
        assert!(ask(&old, 70, 1).is_none());
        assert!(ask(&new, 10, 120).is_none());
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
    fn only_withdrawing_the_last_waiter_reopens_the_successor() {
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
            )
        };
        assert!(ask(&old, 70, 1).is_none());
        assert!(ask(&old, 80, 2).is_none());
        assert!(ask(&new, 10, 121).is_none());
        old.withdraw(|index| index == 70);
        // The second waiter still blocks admission. Its withdrawal leaves the running step charged.
        assert!(ask(&new, 10, 122).is_none());
        old.withdraw(|_| true);
        assert!(ask(&new, 10, 122).is_some());
        assert!(ask(&new, 41, 122).is_none());
        drop(busy);
        assert!(ask(&new, 41, 123).is_some());
    }

    #[test]
    fn two_backfills_pause_the_local_deadline_but_ordinary_successor_steps_wait() {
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
        // later deadline must not hide the returning step locally.
        time(900);
        assert!(other.take(80, true).is_none());
        time(901);
        assert!(large.take(70, true).is_none());
        for (at, allowed) in [(910, true), (911, false)] {
            time(at);
            peer_time(at);
            assert_eq!(other.take(10, false).is_some(), allowed);
            assert!(peer.take(10, false).is_none());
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
    fn legacy_handover() {
        let dir = tempfile::tempdir().unwrap();
        hgl_ai_kit::testing::admission::legacy(
            dir.path(),
            crate::lock::FileLock::try_lock,
            |start| {
                let mut pool = test_pool(Ledger::open_with(dir.path(), start).unwrap());
                let at = pool.script_clock();
                let next = pool.build().client(|| {});
                let gate = pool.build().for_gate(true).client(|| {});
                (next, gate, pool.ledger.as_ref().unwrap().path.clone(), at)
            },
            Client::take,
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
        assert!(new.request(&mut state, 0, 10, clock, true).is_none());
        assert_eq!(state.queue.front().unwrap().since, Duration::from_secs(119));
    }

    #[test]
    fn a_changed_host_rule_applies_to_the_next_step_only() {
        let (host, set) = adjustable(48);
        let (a, b) = (host.build().client(|| {}), host.build().client(|| {}));
        let work = step("jobs=12\nmemory_per_job_mib=128");
        let held = a.admit(0, "demo", &work, 1).unwrap().unwrap();
        set(&|rules| {
            rules.jobs_by_step = std::collections::BTreeMap::from([("compile".into(), 4)]).into()
        });
        let next = b.admit(0, "demo", &work, 1).unwrap().unwrap();
        assert_eq!((held.jobs, next.jobs), (12, 4));
    }

    #[test]
    fn a_new_peak_that_fits_gives_the_waiter_first_claim() {
        let mut host = Host::new(12 << 30, 16, true);
        let time = host.script_clock();
        let waiting = host.build().client(|| {});
        let later = host.build().client(|| {});
        let _held = later.take(8 << 30, false).unwrap();
        let mut work = step("");
        work.memcap_gb = Some(8);
        assert!(waiting.admit(0, "demo", &work, 1).unwrap().is_none());
        time(1);
        let mut run = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
        run.peak_bytes = Some(2 << 30);
        host.record("demo", "run", &run);
        assert!(later.take(1 << 30, false).is_none());
        assert!(waiting.admit(0, "demo", &work, 1).unwrap().is_some());
    }

    #[test]
    fn queued_steps_are_resized_before_a_later_request_can_pass() {
        let mut host = Host::new(12 << 30, 16, true);
        let rules = Arc::new(Mutex::new(host.rules()));
        let read = rules.clone();
        host.follow(move || read.lock().unwrap().clone());
        let time = host.script_clock();
        hgl_ai_kit::testing::admission::resize(
            || host.build().client(|| {}),
            |client, fields| client.admit(0, "demo", &step(fields), 1).unwrap(),
            || {
                time(1);
                rules.lock().unwrap().jobs = 4;
                host.reread();
            },
            |grant| grant.jobs,
        );
    }

    #[test]
    fn a_step_starts_although_every_processor_is_taken() {
        let host = Host::new(64 << 30, 12, true);
        let (a, b) = (host.build().client(|| {}), host.build().client(|| {}));
        let large = step("jobs=12\nmemory_per_job_mib=128");
        let held = a.admit(0, "demo", &large, 8).unwrap().unwrap();
        let second = b.admit(0, "demo", &large, 1).unwrap().unwrap();
        let small = step("jobs=1\nmemory_per_job_mib=128");
        let third = b.admit(1, "demo", &small, 1).unwrap().unwrap();
        assert_eq!((held.jobs, second.jobs, third.jobs), (12, 12, 1));
        assert_eq!(host.jobs(&step("jobs=13")), Ok(12));
        assert_eq!(
            host.jobs(&step("min_jobs=8\nmemory_per_job_mib=128")),
            Ok(8)
        );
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
        let available = Arc::new(Mutex::new(Capacity { bytes: 5 }));
        let reading = available.clone();
        let host = Host::with_ledger(100, move || Ok(*reading.lock().unwrap()), true, None);
        let blocked = host.build().client(|| {});
        let other = host.build().client(|| {});
        assert!(blocked.take(6, true).is_none());
        let small = other.take(1, true).unwrap();
        assert_eq!(small.free, Capacity { bytes: 5 });
        *available.lock().unwrap() = Capacity { bytes: 89 };
        let admitted = blocked.take(6, false).unwrap();
        assert_eq!(admitted.free, Capacity { bytes: 88 });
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
                || Ok(Capacity { bytes: 100 }),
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
                .free(&outgoing.state.lock().unwrap(), ORDINARY)
                .unwrap()
                .1,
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
        Host::scripted(dir)
    }

    /// A repair, and then the check of the profiles that each reservation makes.
    #[cfg(target_os = "macos")]
    fn repair_and_check(pool: &Host) -> std::io::Result<()> {
        pool.repair()?;
        let state = pool.state.lock().unwrap();
        let _gate = pool.ledger.as_ref().unwrap().gate()?;
        pool.free(&state, ORDINARY).map(drop)
    }

    fn test_pool(ledger: Ledger) -> Arc<Host> {
        Host::with_ledger(100, || Ok(Capacity { bytes: 100 }), false, Some(ledger))
    }

    crate::integration_items!("src_driver_admission_tests.rs");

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
        // A peer that stalls with the gate does not hold the repair up.
        let gate = incoming.ledger.as_ref().unwrap().gate().unwrap();
        outgoing.repair().unwrap();
        assert_eq!(on_disk(), "0", "left for the next repair");
        drop(gate);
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

    /// Under the ledger gate, orphaned launch records pause grants and keep dead ledgers
    /// from being discounted until recovery clears them; an unproven record fences the pool.
    #[cfg(unix)]
    #[test]
    fn dead_ledger_is_kept_and_grants_pause_while_an_orphaned_launch_record_exists() {
        use crate::exec::record::{Container, Record, Records};

        let dir = tempfile::tempdir().unwrap();
        let ledger_dir = dir.path().join("ledger");
        let records_dir = dir.path().join("records");
        let records = Records::new(records_dir.clone());

        let outgoing = shared_pool(&ledger_dir);
        let dead_path = outgoing.ledger.as_ref().unwrap().path.clone();
        let old = outgoing.build().client(|| {});
        let _held = old.take(100, false).unwrap();

        let mut incoming = shared_pool(&ledger_dir);
        Arc::get_mut(&mut incoming).unwrap().records = Some(records.clone());
        let new = incoming.build().client(|| {});

        let nonce = crate::exec::launch::new_nonce().unwrap();
        let rec = records
            .create(Record {
                nonce: nonce.clone(),
                what: "step".into(),
                owner: std::process::id(),
                container: Container::Cap { pid: 1, leader: 1 },
                roots: vec![],
                boot: hgl_ai_kit::way::boot_id(),
            })
            .unwrap();
        let cap = rec.evidence();
        std::fs::write(
            &cap,
            b"{\"cap\":\"result\",\"status\":0,\"command_status\":0,\
              \"memory_limit\":false,\"time_limit\":false,\"stopped\":false}\n",
        )
        .unwrap();

        // Simulate the outgoing tester crashing: its ledger lock and record lock drop,
        // leaving both the ledger file and the launch record behind.
        drop((_held, old));
        // Keep the ledger file on disk as after SIGKILL (Drop unlinks on clean exit).
        std::fs::write(&dead_path, b"100\n").unwrap();
        drop(outgoing);
        std::fs::write(&dead_path, b"100\n").unwrap();
        drop(rec);

        // Pending orphaned record: no grant, dead ledger is NOT removed, pool is not fenced.
        assert!(new.take(50, false).is_none());
        assert!(dead_path.exists(), "dead ledger must not be discounted yet");
        assert!(incoming.fence.get().is_none());

        // Recovery clears the provable record: now the dead ledger is removed and grant succeeds.
        for dead in records.dead().unwrap() {
            dead.remove().unwrap();
        }
        let permit = new.take(100, false).expect("grant after recovery");
        assert!(!dead_path.exists(), "dead ledger removed once clear");
        drop(permit);

        // Unproven orphaned record (empty cap file): no grant and pool fence is raised.
        let bad_nonce = crate::exec::launch::new_nonce().unwrap();
        let bad = records
            .create(Record {
                nonce: bad_nonce,
                what: "step".into(),
                owner: std::process::id(),
                container: Container::Cap { pid: 1, leader: 1 },
                roots: vec![],
                boot: hgl_ai_kit::way::boot_id(),
            })
            .unwrap();
        std::fs::write(bad.evidence(), b"").unwrap();
        drop(bad);
        assert!(new.take(1, false).is_none());
        assert_eq!(
            incoming.fence.get().map(String::as_str),
            Some(crate::exec::launch::RECOVERY)
        );
    }
}
