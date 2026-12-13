//! One pool for the native builder service on the execution host. During a handover
//! each builder process's pool also counts the steps the lane's other processes on the
//! host hold, through their [`Ledger`]s (hgl-ai#1530), instead of waiting for them to end.
use super::capacity::{Capacity, CpuWindow};
use super::peaks::Peaks;
use crate::Step;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

type Wake = Arc<dyn Fn() + Send + Sync>;

pub(crate) fn cores_per_build(cores: usize, slots: u32) -> usize {
    (cores / slots as usize).max(1)
}

#[derive(Default)]
struct State {
    reserved: u64,
    next_id: u64,
    running: BTreeMap<u64, Running>,
    // Each ready step keeps its place across backfills, even within one build.
    queue: VecDeque<Waiting>,
    peaks: Peaks,
    wakes: BTreeMap<u64, Wake>,
}

impl State {
    fn notify(&mut self) {
        for wake in std::mem::take(&mut self.wakes).into_values() {
            wake();
        }
    }
}

struct Waiting {
    key: (u64, usize),
    minimum: u64,
    since: Duration,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Running {
    bytes: u64,
    jobs: usize,
    slice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
}

impl Running {
    fn deduct(&self, free: &mut Capacity, pool: &mut u64, rss: fn(&str) -> Option<u64>) {
        let resident = self.slice.as_deref().and_then(rss).unwrap_or(0);
        free.deduct(pool, self.bytes, resident, self.jobs);
    }
}

pub(crate) struct Host {
    pub total: u64,
    sample: Box<dyn Fn() -> std::io::Result<Capacity> + Send + Sync>,
    pub allows_slices: bool,
    pub profiles: bool,
    #[cfg(target_os = "macos")]
    records: Option<crate::exec::record::Records>,
    pub(crate) fence: std::sync::OnceLock<String>,
    session_jobs: Option<usize>,
    margin: u32,
    backfill: Duration,
    epoch: Instant,
    rss: fn(&str) -> Option<u64>,
    state: Mutex<State>,
    /// What this pool holds beside the lane's other builder processes on the host.
    ledger: Option<Ledger>,
    #[cfg(test)]
    queued: std::sync::Condvar,
}

impl Host {
    pub fn native(
        profiles: bool,
        #[cfg(target_os = "macos")] records: crate::exec::record::Records,
        gib: u32,
        cfg: &hgl_ai_config::Builder,
        ledger: &std::path::Path,
        logs: &std::path::Path,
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
        let reserve = if cfg!(target_os = "linux") {
            u64::from(cfg.step_reserve_gib.unwrap_or(24)) << 30
        } else {
            ram / 8
        };
        let total = (u64::from(gib) << 30).min(ram.saturating_sub(reserve));
        if total == 0 {
            return Err(std::io::Error::other(
                "builder.step_reserve_gib leaves no memory for steps",
            ));
        }
        let cores = std::thread::available_parallelism()?.get();
        let epoch = Instant::now();
        let cpu = Mutex::new(CpuWindow::default());
        let session = (!cfg!(target_os = "linux")).then(|| cores_per_build(cores, cfg.concurrency));
        let sample = move || {
            #[cfg(target_os = "macos")]
            if profiles {
                return Ok(Capacity {
                    bytes: total,
                    cores: super::mac_cpu::free(cores)?,
                });
            }
            if let Some(share) = session {
                return Ok(Capacity {
                    bytes: total,
                    cores: share,
                });
            }
            let idle = cpu.lock().unwrap().update(
                cores,
                epoch.elapsed(),
                &std::fs::read_to_string("/proc/stat")?,
            )?;
            Capacity::linux(idle, reserve, &std::fs::read_to_string("/proc/meminfo")?)
        };
        sample()?;
        let mut pool = Self::with_ledger(
            total,
            sample,
            hgl_ai_cap::container::step_slices_supported(),
            Some(Ledger::open(ledger)?),
        );
        let host = Arc::get_mut(&mut pool).expect("new pool");
        host.profiles = profiles;
        #[cfg(target_os = "macos")]
        {
            host.records = Some(records);
        }
        host.session_jobs = session;
        host.margin = cfg.step_peak_margin_percent.unwrap_or(10);
        host.backfill = Duration::from_secs(cfg.step_backfill_seconds.unwrap_or(120).into());
        if session.is_none() {
            host.state.get_mut().unwrap().peaks = Peaks::load(logs);
        }
        Ok(pool)
    }

    #[cfg(test)]
    pub fn new(total: u64, cores: usize, allows_slices: bool) -> Arc<Self> {
        Self::with_ledger(
            total,
            move || {
                Ok(Capacity {
                    bytes: total,
                    cores,
                })
            },
            allows_slices,
            None,
        )
    }

    fn with_ledger(
        total: u64,
        sample: impl Fn() -> std::io::Result<Capacity> + Send + Sync + 'static,
        allows_slices: bool,
        ledger: Option<Ledger>,
    ) -> Arc<Self> {
        Arc::new(Self {
            total,
            sample: Box::new(sample),
            profiles: false,
            #[cfg(target_os = "macos")]
            records: None,
            fence: Default::default(),
            session_jobs: None,
            margin: 10,
            backfill: Duration::from_secs(120),
            epoch: Instant::now(),
            rss: hgl_ai_cap::container::step_rss,
            allows_slices,
            state: Mutex::default(),
            ledger,
            #[cfg(test)]
            queued: Default::default(),
        })
    }

    /// The gate covers both ledger generations and the live memory sample.
    fn free(&self, state: &State) -> std::io::Result<Capacity> {
        let mut profiles = BTreeMap::new();
        let mut pool = self.total;
        let mut free = (self.sample)()?;
        if let Some(ledger) = &self.ledger {
            ledger.deduct_others(&mut free, &mut pool, self.rss, &mut profiles)?;
        }
        for running in state.running.values() {
            running.deduct(&mut free, &mut pool, self.rss);
            if let Some(nonce) = &running.profile {
                profiles.insert(nonce.clone(), running.bytes);
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(records) = &self.records {
            records.check_profiles(&profiles).inspect_err(|e| {
                let _ = self.fence.set(e.to_string());
            })?;
        }
        free.bytes = free.bytes.min(pool);
        Ok(free)
    }

    /// Whether a waiting build must look again on its own: another process's release
    /// wakes no waiter here.
    pub(crate) fn shared(&self) -> bool {
        self.ledger.is_some()
    }

    /// Rewrite this pool's record if its last write failed (hgl-ai#1530 r23): a pool that
    /// tore the write of its last release and then went idle would otherwise leave its
    /// peers stopped on that record until it reserved again. The lane calls this each
    /// heartbeat. A write that fails again leaves the record as it was, read as no
    /// capacity, and is tried again next time.
    pub(crate) fn repair(&self) -> std::io::Result<()> {
        let Some(ledger) = &self.ledger else {
            return Ok(());
        };
        #[cfg(target_os = "macos")]
        if self.records.is_some() {
            let state = self.state.lock().unwrap();
            let _gate = ledger.gate()?;
            if ledger.stale.load(std::sync::atomic::Ordering::SeqCst) {
                ledger.publish_state(&state)?;
            }
            self.free(&state)?;
            return Ok(());
        }
        // Keep an interval baseline even while the lane is idle.
        (self.sample)()?;
        if !ledger.stale.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        let state = self.state.lock().unwrap();
        let _gate = ledger.gate()?;
        ledger.publish_state(&state)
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

    pub(super) fn record(&self, repo: &str, step: &hgl_ai_proto::build::StepSummary) {
        self.state.lock().unwrap().peaks.record(repo, step);
    }

    pub fn build(self: &Arc<Self>) -> BuildAdmission {
        let width = if self.allows_slices || self.profiles {
            8
        } else {
            1
        };
        BuildAdmission {
            host: self.clone(),
            width,
        }
    }
}

/// Selected by the native lane. CLI runners and
/// proxy/container lanes have no policy and remain sequential.
#[derive(Clone)]
pub struct BuildAdmission {
    pub(super) host: Arc<Host>,
    pub(super) width: usize,
}

impl std::fmt::Debug for BuildAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuildAdmission")
            .field("pool_bytes", &self.host.total)
            .field("width", &self.width)
            .finish()
    }
}

impl BuildAdmission {
    pub(super) fn client(&self, wake: impl Fn() + Send + Sync + 'static) -> Client {
        let mut state = self.host.state.lock().unwrap();
        let id = state.next_id;
        state.next_id += 1;
        Client {
            host: self.host.clone(),
            id,
            wake: Arc::new(wake),
        }
    }
}

pub(super) struct Client {
    host: Arc<Host>,
    id: u64,
    wake: Wake,
}

impl Client {
    #[cfg(test)]
    pub fn admit(
        &self,
        index: usize,
        repo: &str,
        step: &Step,
        starting: usize,
    ) -> Result<Option<Permit>, String> {
        self.admit_ready(index, repo, step, starting, &[])
    }

    pub fn admit_ready(
        &self,
        index: usize,
        repo: &str,
        step: &Step,
        starting: usize,
        ready: &[&Step],
    ) -> Result<Option<Permit>, String> {
        let mut state = self.host.state.lock().unwrap();
        if let Some(reason) = self.host.fence.get() {
            return Err(reason.clone());
        }
        let expected = state.peaks.expected(repo, &step.name, self.host.margin);
        // A serial session with an explicit estimate may use a smaller
        // pool exclusively. Lower its enforced limit to that same grant.
        let exclusive = !self.host.profiles
            && self.host.session_jobs.is_some()
            && step.memcap_bytes() > self.host.total
            && step.memory_per_job_mib.is_some();
        let minimum = if exclusive {
            self.host.total.max(step.job_bytes())
        } else if self.host.profiles || self.host.session_jobs.is_some() {
            step.memcap_bytes()
        } else if step.memory_per_job_mib.is_some() {
            expected.unwrap_or(0).max(step.job_bytes())
        } else {
            expected.unwrap_or_else(|| step.memcap_bytes())
        };
        if minimum > self.host.total {
            state.queue.retain(|w| w.key != (self.id, index));
            state.notify();
            return Err(format!(
                "requests {minimum} bytes, host step budget is {} bytes",
                self.host.total
            ));
        }
        let permit = self.request(
            &mut state,
            index,
            minimum,
            self.host.epoch.elapsed(),
            true,
            |free| {
                let jobs = match self.host.session_jobs.filter(|_| !self.host.profiles) {
                    Some(share) if exclusive => free.jobs(step, 1).min(share),
                    Some(share) => step.job_budget_mib.map_or(share, |mib| {
                        share.min(((u64::from(mib) << 20) / step.job_bytes()) as usize)
                    }),
                    None if self.host.profiles => {
                        let mut bytes = free.bytes - minimum;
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
                            if candidate.memcap_bytes() <= bytes && groups.insert(group(candidate))
                            {
                                bytes -= candidate.memcap_bytes();
                            }
                        }
                        free.jobs(step, groups.len())
                    }
                    None => free.jobs(step, starting),
                };
                let bytes = if !self.host.profiles
                    && self.host.session_jobs.is_none()
                    && step.memory_per_job_mib.is_some()
                {
                    minimum.max(step.job_bytes().saturating_mul(jobs as u64))
                } else {
                    minimum
                };
                (jobs, bytes)
            },
        );
        drop(state);
        match self.host.fence.get() {
            Some(reason) => Err(reason.clone()),
            None => Ok(permit),
        }
    }

    #[cfg(test)]
    pub(super) fn take(&self, bytes: u64, queue: bool) -> Option<Permit> {
        self.request(
            &mut self.host.state.lock().unwrap(),
            bytes as usize,
            bytes,
            Duration::ZERO,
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
        minimum: u64,
        now: Duration,
        queue: bool,
        size: impl FnOnce(Capacity) -> (usize, u64),
    ) -> Option<Permit> {
        let key = (self.id, index);
        let permit = self
            .reserve(state, key, minimum, now, size)
            .unwrap_or_else(|e| {
                tracing::warn!("step admission unavailable: {e}");
                None
            });
        if permit.is_none() {
            if let Some(waiter) = state.queue.iter_mut().find(|w| w.key == key) {
                waiter.minimum = minimum;
            } else if queue {
                state.queue.push_back(Waiting {
                    key,
                    minimum,
                    since: now,
                });
                #[cfg(test)]
                self.host.queued.notify_all();
            }
            state.wakes.insert(self.id, self.wake.clone());
        } else {
            if let Some(pos) = state.queue.iter().position(|w| w.key == key) {
                state.queue.remove(pos);
                state.notify();
            }
            if !state.queue.iter().any(|w| w.key.0 == self.id) {
                state.wakes.remove(&self.id);
            }
        }
        permit
    }

    /// Hold the registry lock across the sample, job sizing and publication.
    fn reserve(
        &self,
        state: &mut State,
        key: (u64, usize),
        minimum: u64,
        now: Duration,
        size: impl FnOnce(Capacity) -> (usize, u64),
    ) -> std::io::Result<Option<Permit>> {
        let ledger = self.host.ledger.as_ref();
        let _gate = ledger.map(Ledger::gate).transpose()?;
        if let Some(l) = ledger
            && l.stale.load(std::sync::atomic::Ordering::SeqCst)
        {
            l.publish_state(state)?;
        }
        let free = self.host.free(state)?;
        if minimum > free.bytes
            || state.queue.iter().take_while(|w| w.key != key).any(|w| {
                w.minimum <= free.bytes || now.saturating_sub(w.since) >= self.host.backfill
            })
        {
            return Ok(None);
        }
        let (jobs, bytes) = size(free);
        if bytes > free.bytes {
            return Ok(None);
        }
        let id = state.next_id;
        state.next_id += 1;
        state.running.insert(
            id,
            Running {
                bytes,
                jobs,
                slice: None,
                profile: None,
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
        Ok(Some(Permit {
            host: self.host.clone(),
            id,
            jobs,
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
    pub(crate) fn set(&self, slice: String) -> std::io::Result<()> {
        self.register(|r| {
            r.slice = Some(slice);
            Ok(())
        })
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn fence(&self, reason: &str) {
        if let Some(host) = self.host.upgrade() {
            let mut state = host.state.lock().unwrap();
            let _ = host.fence.set(reason.to_owned());
            state.notify();
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn profile(&self, nonce: &str, cap: u64) -> std::io::Result<()> {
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
}

impl Drop for Client {
    fn drop(&mut self) {
        let mut state = self.host.state.lock().unwrap();
        state.wakes.remove(&self.id);
        let head = state.queue.front().is_some_and(|w| w.key.0 == self.id);
        state.queue.retain(|w| w.key.0 != self.id);
        if head {
            state.notify();
        }
    }
}

pub(super) struct Permit {
    host: Arc<Host>,
    id: u64,
    pub jobs: usize,
    #[cfg(test)]
    free: Capacity,
}

impl Permit {
    pub(super) fn session_limit(&self, cap: u64) -> u64 {
        if self.host.session_jobs.is_some() && !self.host.profiles {
            cap.min(self.host.total)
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
        let running = state.running.remove(&self.id).expect("live step");
        state.reserved -= running.bytes;
        if let Some(ledger) = &self.host.ledger {
            // A release that is not written leaves the file saying more than this pool
            // holds (or nothing a reader can parse): the other pools admit less, never
            // more, until this pool's next reservation rewrites it.
            let written = ledger.gate().and_then(|_gate| ledger.publish_state(&state));
            if let Err(e) = written {
                ledger
                    .stale
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                tracing::warn!("step pool ledger {}: {e}", ledger.dir.display());
            }
        }
        state.notify();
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
fn details(path: &std::path::Path) -> std::path::PathBuf {
    path.with_file_name(format!(
        ".usage{}",
        path.file_name().unwrap().to_string_lossy()
    ))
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

    fn publish_state(&self, state: &State) -> std::io::Result<()> {
        let entries: Vec<_> = state.running.values().collect();
        let data = serde_json::to_vec(&entries)?;
        // Publish under the gate. Missing or torn details fall back to the
        // full decimal charge, as with an older writer.
        self.publish(state.reserved)?;
        std::fs::write(details(&self.path), data).inspect_err(|_| {
            self.stale.store(true, std::sync::atomic::Ordering::SeqCst);
        })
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

    /// The bytes the other pools hold now. Call it under the gate.
    fn deduct_others(
        &self,
        free: &mut Capacity,
        pool: &mut u64,
        rss: fn(&str) -> Option<u64>,
        profiles: &mut BTreeMap<String, u64>,
    ) -> std::io::Result<()> {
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
            let entries = std::fs::read(details(&path))
                .ok()
                .and_then(|data| serde_json::from_slice::<Vec<Running>>(&data).ok())
                .filter(|rows| {
                    rows.iter().try_fold(0u64, |n, r| n.checked_add(r.bytes)) == Some(bytes)
                });
            if let Some(entries) = entries {
                for entry in entries {
                    entry.deduct(free, pool, rss);
                    if let Some(nonce) = entry.profile {
                        profiles.insert(nonce, entry.bytes);
                    }
                }
            } else {
                free.deduct(pool, bytes, 0, 0);
            }
        }
        Ok(())
    }
}

impl Drop for Ledger {
    fn drop(&mut self) {
        if self.own.is_at(&self.path) {
            let _ = std::fs::remove_file(details(&self.path));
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
        let mut passed =
            hgl_ai_proto::build::StepSummary::new("compile", hgl_ai_proto::build::StepStatus::Pass);
        passed.peak_bytes = Some(20 << 30);
        host.record("demo", &passed);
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
        held.registration().set("resident".into()).unwrap();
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
                Duration::from_secs(seconds),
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
    fn a_profile_grant_counts_against_the_same_idle_reading_before_launch() {
        let dir = tempfile::tempdir().unwrap();
        let pool = || {
            let mut pool = Host::with_ledger(
                80 << 30,
                || {
                    Ok(Capacity {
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

    #[test]
    fn an_estimated_serial_step_can_use_a_smaller_pool_exclusively() {
        let mut host = Host::new(24 << 30, 32, false);
        Arc::get_mut(&mut host).unwrap().session_jobs = Some(12);
        let a = host.build().client(|| {});
        let b = host.build().client(|| {});
        let mut step = step("memory_per_job_mib=2816\njob_budget_mib=21504");
        step.memcap_gb = Some(28);
        let held = a.admit(0, "demo", &step, 1).unwrap().unwrap();
        assert_eq!(held.jobs, 7);
        assert_eq!(held.session_limit(step.memcap_bytes()), 24 << 30);
        assert!(b.take(1, false).is_none());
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
                owner: 42,
                roots: vec![],
                container: Container::Profile {
                    sid: 123,
                    leader: 456,
                    cap_bytes: 60,
                },
            })
            .unwrap();
        assert!(new.take(40, false).is_some());
        assert!(new.take(41, false).is_none());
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
        let cold = Host::new(64 << 30, 32, true);
        let c = cold.build().client(|| {});
        let _held = c.admit(0, "demo", &step(""), 1).unwrap().unwrap();
        assert_eq!(cold.state.lock().unwrap().reserved, 40 << 30);
    }

    #[test]
    fn waiting_steps_sample_again_at_dispatch() {
        let available = Arc::new(Mutex::new(Capacity { bytes: 5, cores: 2 }));
        let reading = available.clone();
        let host = Host::with_ledger(100, move || Ok(*reading.lock().unwrap()), true, None);
        let blocked = host.build().client(|| {});
        let other = host.build().client(|| {});
        assert!(blocked.take(6, true).is_none());
        let small = other.take(1, true).unwrap();
        assert_eq!(small.free, Capacity { bytes: 5, cores: 2 });
        *available.lock().unwrap() = Capacity {
            bytes: 89,
            cores: 42,
        };
        let admitted = blocked.take(6, false).unwrap();
        assert_eq!(
            admitted.free,
            Capacity {
                bytes: 88,
                cores: 42
            }
        );
    }

    #[test]
    fn small_steps_pass_a_blocked_head_but_not_a_fundable_one() {
        let host = Host::new(100, 64, true);
        let policy = host.build();
        assert_eq!(policy.width, 8);
        assert_eq!(Host::new(100, 64, false).build().width, 1);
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
                .free(&outgoing.state.lock().unwrap())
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
                    bytes: 100,
                    cores: 8,
                })
            },
            false,
            Some(Ledger::open(dir).unwrap()),
        )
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
