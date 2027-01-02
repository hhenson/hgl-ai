//! During handover every builder counts the running reservations in all live
//! ledgers. Only ordinary steps wait for earlier pools' queues (#6308).
use super::capacity::{Capacity, Growth, Hold};
use super::figures::Rules;
use super::weights::Weights;
use crate::Step;
use crate::build::{AdmissionBlock, AdmissionWait, StepStatus, StepSummary};
use crate::exec::HostError;
use crate::rank::{self, Order};
use hgl_ai_kit::admission::{
    LEDGER_PREFIX, Predecessors, StartToken, ledger_path, publish, sidecar, waiter,
};
use hgl_ai_kit::clock::{Clock as WallClock, Time};
use hgl_ai_kit::fleet::Asked;
use hgl_ai_kit::peaks::{Figures as PeakFigures, Measured as PeakMeasured, Peaks as KitPeaks};
use hgl_ai_kit::rank::Rank;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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
/// A launched step, its slice and the [`monotonic`] time of its launch.
type Started = (SliceRegistration, Option<String>, Duration);

#[cfg(test)]
type Clock = Box<dyn Fn(&Host) -> Duration + Send + Sync>;

struct State {
    reserved: u64,
    next_id: u64,
    running: BTreeMap<u64, Running>,
    // Each ready step keeps its place across backfills, even within one build.
    queue: VecDeque<Waiting>,
    attached: std::collections::BTreeSet<String>,
    order: Order,
    // Time already spent eligible, saved across group and width changes.
    paused: BTreeMap<(u64, usize), WaitTime>,
    waiter_dirty: bool,
    peaks: PeakHistory,
    wakes: BTreeMap<u64, Wake>,
    /// Every build, also one that is full and so asks for no permit: a changed figure
    /// can raise its width.
    builds: BTreeMap<u64, Building>,
    /// The most each launch has been seen to hold, local or a peer's.
    reached: BTreeMap<String, u64>,
    reading: Option<PoolReading>,
}

impl State {
    fn new(peaks: PeakHistory) -> Self {
        Self {
            reserved: 0,
            next_id: 0,
            running: BTreeMap::new(),
            queue: VecDeque::new(),
            attached: std::collections::BTreeSet::new(),
            order: Order::default(),
            paused: BTreeMap::new(),
            waiter_dirty: false,
            peaks,
            wakes: BTreeMap::new(),
            builds: BTreeMap::new(),
            reached: BTreeMap::new(),
            reading: None,
        }
    }
}

/// A build that has a place on the host, as long as it can ask for a permit.
struct Building {
    wake: Wake,
    run: String,
    rank: Rank,
    repo: String,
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
    pub mem_available: bool,
    /// A predecessor's queue, a peer's whole-pool hold or a failed check.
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
    pub jobs: Option<usize>,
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
    /// or a sampler without MemAvailable leaves its figure out.
    pub fn report(self, step: &str) -> AdmissionWait {
        let view = self.view;
        AdmissionWait {
            other_jobs: Default::default(),
            held_jobs: Default::default(),
            step: step.to_owned(),
            jobs: self.jobs,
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
        }
    }
}

#[derive(Clone, PartialEq)]
struct Ask {
    small: bool,
    minimum: u64,
    jobs: usize,
    step: Option<(String, Box<Step>)>,
}

impl Ask {
    fn fits(&self, view: PoolView, free: u64, rules: &Rules) -> bool {
        let minimum = self.minimum;
        if self.small {
            return true;
        }
        // A whole-pool job estimate also needs the minimum idle percentage (#4491).
        let estimate = self
            .step
            .as_ref()
            .and_then(|(_, s)| s.memory_per_job_mib.map(|_| s.job_bytes()))
            .unwrap_or(0)
            .saturating_mul(self.jobs as u64)
            .min(minimum);
        let whole = estimate == rules.total
            && u128::from(free) * 100
                >= u128::from(rules.total) * u128::from(rules.idle_min_percent);
        view.holds(minimum, free) && (estimate <= free || whole)
    }
}

/// Exact key for `(scope, step)`, and a unit-wide fallback key across purposes
/// when `scope` is `[repo, unit, purpose]`.
fn peak_key(scope: &str, step: &str) -> String {
    serde_json::json!([scope, step]).to_string()
}

fn fallback_key(scope: &str, step: &str) -> Option<String> {
    let [repo, unit, _] = serde_json::from_str::<[serde_json::Value; 3]>(scope).ok()?;
    Some(serde_json::json!([[repo, unit], step]).to_string())
}

fn peak_keys(scope: &str, step: &str) -> Vec<String> {
    let mut keys = vec![peak_key(scope, step)];
    if let Some(fallback) = fallback_key(scope, step) {
        keys.push(fallback);
    }
    keys
}

/// A step that failed used its memory too. One that was stopped did not show its peak.
/// A running step is credited without its page cache, so its peak is taken without it too
/// where that was sampled: the cache would count as growth that never comes (hgl-ai#3068).
fn measured_step(step: &StepSummary, at_us: i64) -> Option<PeakMeasured> {
    let ended = matches!(step.status, StepStatus::Pass | StepStatus::Fail);
    let peak = step.peak_bytes.filter(|n| *n > 0 && ended)?;
    let held_peak = step.held_bytes.filter(|n| *n > 0).unwrap_or(peak);
    Some(PeakMeasured {
        held_peak,
        jobs: step.jobs.unwrap_or(0),
        at_us,
    })
}

type SavedPeaks = BTreeMap<String, BTreeMap<String, PeakMeasured>>;
type FileVersion = (u64, i64, i64, u64);

fn file_version(file: &Path) -> std::io::Result<Option<FileVersion>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Ok(meta) => Ok(Some((
            meta.ino(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.len(),
        ))),
        Err(e) => Err(e),
    }
}

fn peaks_lock_path(file: &Path) -> std::io::Result<PathBuf> {
    let name = file.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "peaks file has no name")
    })?;
    let mut lock = name.to_os_string();
    lock.push(".lock");
    Ok(file.with_file_name(lock))
}

/// Measured step peaks backed by [`KitPeaks`]. Handles peer refreshes, retries
/// after transient file errors, and startup learning from hub build records.
struct PeakHistory {
    file: PathBuf,
    _scratch: Option<tempfile::TempDir>,
    scratch_file: Option<PathBuf>,
    peaks: KitPeaks,
    attached: bool,
    has_peaks: bool,
    kept: usize,
    kept_dirty: bool,
    seen: Option<FileVersion>,
    pending: Vec<(String, String, PeakMeasured)>,
    fallback: Option<(tempfile::TempDir, PathBuf, KitPeaks)>,
    scaled_cache: Option<SavedPeaks>,
    failed: Option<String>,
}

impl PeakHistory {
    fn new(shared: Option<PathBuf>, kept: usize) -> Self {
        if let Some(file) = shared {
            let version = file_version(&file).ok().flatten();
            match KitPeaks::open(&file, kept) {
                Ok(peaks) => {
                    return Self {
                        file,
                        _scratch: None,
                        scratch_file: None,
                        peaks,
                        attached: true,
                        has_peaks: version.is_some(),
                        kept,
                        kept_dirty: false,
                        seen: version,
                        pending: Vec::new(),
                        fallback: None,
                        scaled_cache: None,
                        failed: None,
                    };
                }
                Err(error) => {
                    let why = error.to_string();
                    tracing::warn!("sharing the step peaks: {why}");
                    let scratch = tempfile::tempdir().expect("scratch dir for step peaks");
                    let scratch_file = scratch.path().join("peaks");
                    let peaks = KitPeaks::open(&scratch_file, kept).expect("empty scratch peaks");
                    return Self {
                        file,
                        _scratch: Some(scratch),
                        scratch_file: Some(scratch_file),
                        peaks,
                        attached: false,
                        has_peaks: false,
                        kept,
                        kept_dirty: false,
                        seen: None,
                        pending: Vec::new(),
                        fallback: None,
                        scaled_cache: None,
                        failed: Some(why),
                    };
                }
            }
        }
        let scratch = tempfile::tempdir().expect("scratch dir for step peaks");
        let file = scratch.path().join("peaks");
        let peaks = KitPeaks::open(&file, kept).expect("empty scratch peaks");
        Self {
            file,
            _scratch: Some(scratch),
            scratch_file: None,
            peaks,
            attached: true,
            has_peaks: false,
            kept,
            kept_dirty: false,
            seen: None,
            pending: Vec::new(),
            fallback: None,
            scaled_cache: None,
            failed: None,
        }
    }

    fn unshared(&self) -> bool {
        !self.pending.is_empty()
    }

    fn set_kept(&mut self, kept: usize) {
        if self.kept == kept {
            return;
        }
        self.kept = kept;
        if self.attached && self.pending.is_empty() {
            match file_version(&self.file) {
                Ok(None) if self.has_peaks => {
                    self.kept_dirty = true;
                }
                Ok(version) => match KitPeaks::open(&self.file, kept) {
                    Ok(peaks) => {
                        self.peaks = peaks;
                        self.seen = version;
                        self.has_peaks |= version.is_some();
                        self.kept_dirty = false;
                        self.fallback = None;
                        self.scaled_cache = None;
                        self.told(Ok(()));
                    }
                    Err(e) => {
                        self.kept_dirty = true;
                        self.told(Err(e));
                    }
                },
                Err(e) => {
                    self.kept_dirty = true;
                    self.told(Err(e));
                }
            }
        } else {
            self.kept_dirty = true;
        }
    }

    fn told(&mut self, done: std::io::Result<()>) -> bool {
        let failed = done.err().map(|e| e.to_string());
        if let Some(why) = &failed
            && self.failed != failed
        {
            tracing::warn!("sharing the step peaks: {why}");
        }
        self.failed = failed;
        self.failed.is_none()
    }

    fn record_fallback(&mut self, key: &str, run: &str, m: PeakMeasured) {
        let (_, _, fb) = self.fallback.get_or_insert_with(|| {
            let dir = tempfile::tempdir().expect("fallback dir for step peaks");
            let path = dir.path().join("peaks");
            let peaks = KitPeaks::open(&path, self.kept).expect("empty fallback peaks");
            (dir, path, peaks)
        });
        let _ = fb.record(key, run, m);
    }

    /// Flush any measurements that failed to write, or reload the file if a peer updated it.
    fn sync(&mut self) -> bool {
        if !self.attached {
            let version = match file_version(&self.file) {
                Ok(v) => v,
                Err(e) => return self.told(Err(e)),
            };
            let mut real = match KitPeaks::open(&self.file, self.kept) {
                Ok(peaks) => peaks,
                Err(e) => return self.told(Err(e)),
            };
            let wrote = !self.pending.is_empty();
            for (key, run, m) in &self.pending {
                if let Err(e) = real.record(key, run, *m) {
                    return self.told(Err(e));
                }
            }
            self.peaks = real;
            self.attached = true;
            self.has_peaks = wrote || version.is_some();
            self.pending.clear();
            self.kept_dirty = false;
            self.fallback = None;
            self.scaled_cache = None;
            self.seen = if wrote { None } else { version };
            return self.told(Ok(()));
        }
        if !self.pending.is_empty() {
            for (key, run, m) in &self.pending {
                if let Err(e) = self.peaks.record(key, run, *m) {
                    return self.told(Err(e));
                }
            }
            self.has_peaks = true;
            self.pending.clear();
            self.fallback = None;
            self.scaled_cache = None;
            self.seen = None;
            if self.kept_dirty {
                let version = file_version(&self.file).ok().flatten();
                if let Ok(peaks) = KitPeaks::open(&self.file, self.kept) {
                    self.peaks = peaks;
                    self.seen = version;
                    self.kept_dirty = false;
                }
            }
            return self.told(Ok(()));
        }
        let version = match file_version(&self.file) {
            Ok(v) => v,
            Err(e) => return self.told(Err(e)),
        };
        if version.is_none() {
            if self.kept_dirty
                && !self.has_peaks
                && let Ok(peaks) = KitPeaks::open(&self.file, self.kept)
            {
                self.peaks = peaks;
                self.kept_dirty = false;
            }
            return self.told(Ok(()));
        }
        if version == self.seen && !self.kept_dirty && self.fallback.is_none() {
            return self.told(Ok(()));
        }
        match KitPeaks::open(&self.file, self.kept) {
            Ok(peaks) => {
                self.peaks = peaks;
                self.seen = version;
                self.has_peaks |= version.is_some();
                self.kept_dirty = false;
                self.fallback = None;
                self.scaled_cache = None;
                self.told(Ok(()))
            }
            Err(e) => self.told(Err(e)),
        }
    }

    fn record_one(&mut self, key: String, run: String, m: PeakMeasured) {
        if m.held_peak == 0 {
            return;
        }
        self.scaled_cache = None;
        if !self.attached || !self.pending.is_empty() {
            self.sync();
        }
        if self.attached && self.pending.is_empty() {
            match self.peaks.record(&key, &run, m) {
                Ok(()) => {
                    self.has_peaks = true;
                    self.seen = None;
                    self.fallback = None;
                    if self.kept_dirty {
                        let version = file_version(&self.file).ok().flatten();
                        if let Ok(peaks) = KitPeaks::open(&self.file, self.kept) {
                            self.peaks = peaks;
                            self.seen = version;
                            self.kept_dirty = false;
                        }
                    }
                    self.told(Ok(()));
                    return;
                }
                Err(e) => {
                    self.told(Err(e));
                    self.record_fallback(&key, &run, m);
                }
            }
        } else if self.attached {
            self.record_fallback(&key, &run, m);
        } else {
            let _ = self.peaks.record(&key, &run, m);
        }
        self.pending.push((key, run, m));
    }

    fn record(&mut self, scope: &str, id: &str, step: &StepSummary) -> bool {
        let Some(m) = step.peak_at_us.and_then(|at| measured_step(step, at)) else {
            return false;
        };
        for key in peak_keys(scope, &step.name) {
            self.record_one(key, id.to_owned(), m);
        }
        true
    }

    fn learn_on_disk(&mut self, by_key: &SavedPeaks) -> std::io::Result<()> {
        let lock = peaks_lock_path(&self.file)?;
        if let Some(parent) = lock.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let gate = std::fs::File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock)?;
        let _gate = hgl_ai_kit::standby::lock::Lock::acquire(gate, true)?
            .expect("waiting for the peaks lock");
        let mut saved: SavedPeaks = match std::fs::read(&self.file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => SavedPeaks::new(),
            Ok(data) => serde_json::from_slice(&data).map_err(std::io::Error::other)?,
            Err(e) => return Err(e),
        };
        let mut changed = false;
        for (key, runs) in by_key {
            let known = saved.entry(key.clone()).or_default();
            known.retain(|_, m| m.held_peak > 0);
            let mut key_changed = false;
            for (run, m) in runs {
                if m.held_peak > 0 && !known.contains_key(run) {
                    known.insert(run.clone(), *m);
                    key_changed = true;
                }
            }
            if key_changed {
                changed = true;
                if known.len() > self.kept {
                    let mut order: Vec<_> = known
                        .iter()
                        .map(|(id, m)| (std::cmp::Reverse((m.at_us, id.clone())), id.clone()))
                        .collect();
                    order.sort_unstable();
                    let keep: std::collections::BTreeSet<_> = order
                        .into_iter()
                        .take(self.kept)
                        .map(|(_, id)| id)
                        .collect();
                    known.retain(|id, _| keep.contains(id));
                }
            }
        }
        saved.retain(|_, runs| !runs.is_empty());
        if changed {
            let data = serde_json::to_vec(&saved).map_err(std::io::Error::other)?;
            crate::store::write_atomic(&self.file, &data)?;
        }
        let version = file_version(&self.file)?;
        let peaks = KitPeaks::open(&self.file, self.kept)?;
        drop(_gate);
        self.peaks = peaks;
        self.attached = true;
        self.has_peaks |= version.is_some();
        self.kept_dirty = false;
        self.seen = version;
        self.fallback = None;
        self.scaled_cache = None;
        Ok(())
    }

    /// Merge missing historical runs from the hub's records of former builds on `host`.
    /// Existing runs in the shared file are kept untouched so hub records (which omit
    /// `held_bytes`) never overwrite live held peaks (#3068).
    fn learn<'a>(&mut self, builds: impl IntoIterator<Item = &'a serde_json::Value>, host: &str) {
        let mut by_key = SavedPeaks::new();
        for build in builds {
            let Some(id) = build["id"].as_str() else {
                continue;
            };
            if build["host"] != host || !build["reused"].is_null() {
                continue;
            }
            let scope = super::peaks::scope(build);
            let ended = build["ended_at"].as_str().and_then(crate::parse_stamp);
            let ended = ended.map_or(0, |t| t.timestamp_micros());
            for row in build["steps"].as_array().into_iter().flatten() {
                let Ok(step) = serde_json::from_value::<StepSummary>(row.clone()) else {
                    continue;
                };
                let at_us = step.peak_at_us.unwrap_or(ended);
                let Some(m) = measured_step(&step, at_us) else {
                    continue;
                };
                for key in peak_keys(&scope, &step.name) {
                    let entry = by_key
                        .entry(key)
                        .or_default()
                        .entry(id.to_owned())
                        .or_insert(m);
                    entry.at_us = entry.at_us.max(m.at_us);
                    if (m.held_peak, m.jobs) > (entry.held_peak, entry.jobs) {
                        (entry.held_peak, entry.jobs) = (m.held_peak, m.jobs);
                    }
                }
            }
        }
        if by_key.is_empty() {
            return;
        }
        if !self.pending.is_empty() {
            self.sync();
        }
        if self.pending.is_empty() {
            match self.learn_on_disk(&by_key) {
                Ok(()) => {
                    self.told(Ok(()));
                    return;
                }
                Err(e) => {
                    self.told(Err(e));
                }
            }
        }
        // Disk unavailable: keep hub records in local scratch only, never in `pending`,
        // so hub `peak_bytes` cannot overwrite live `held_bytes` when disk recovers (#3068).
        self.scaled_cache = None;
        let pending_set: std::collections::BTreeSet<(String, String)> = self
            .pending
            .iter()
            .map(|(k, r, _)| (k.clone(), r.clone()))
            .collect();
        for (key, runs) in by_key {
            if self.attached && Self::raw_peak_in(&self.peaks, &key, usize::MAX, self.kept) > 0 {
                continue;
            }
            let mut newest: Vec<_> = runs
                .into_iter()
                .filter(|(run, _)| !pending_set.contains(&(key.clone(), run.clone())))
                .collect();
            newest.sort_unstable_by(|(id_a, a), (id_b, b)| (b.at_us, id_b).cmp(&(a.at_us, id_a)));
            for (run, m) in newest.into_iter().take(self.kept) {
                if self.attached {
                    self.record_fallback(&key, &run, m);
                } else {
                    let _ = self.peaks.record(&key, &run, m);
                }
            }
        }
    }

    fn raw_peak_in(peaks: &KitPeaks, key: &str, runs: usize, kept: usize) -> u64 {
        let f = PeakFigures {
            runs,
            kept,
            margin_percent: 0,
            margin_least: 0,
            unmeasured: 0,
        };
        peaks.expect(key, u64::MAX, 0, 0, &f)
    }

    fn raw_peak(&self, key: &str, runs: usize) -> u64 {
        let main = Self::raw_peak_in(&self.peaks, key, runs, self.kept);
        match &self.fallback {
            Some((_, _, fb)) => main.max(Self::raw_peak_in(fb, key, runs, self.kept)),
            None => main,
        }
    }

    /// Resolve the key to query (exact scope, or unit-wide fallback across purposes)
    /// and its highest raw measured peak over `runs` (0 when unmeasured).
    fn resolve(&self, scope: &str, step: &str, runs: usize) -> (String, u64) {
        let exact = peak_key(scope, step);
        let raw = self.raw_peak(&exact, runs);
        if raw > 0 {
            return (exact, raw);
        }
        if let Some(fallback) = fallback_key(scope, step) {
            let fb_raw = self.raw_peak(&fallback, runs);
            if fb_raw > 0 {
                return (fallback, fb_raw);
            }
        }
        (exact, 0)
    }

    fn expect(&self, key: &str, limit: u64, jobs: usize, per_job: u64, f: &PeakFigures) -> u64 {
        let Some((_, _, fb)) = &self.fallback else {
            return self.peaks.expect(key, limit, jobs, per_job, f);
        };
        let main_raw = Self::raw_peak_in(&self.peaks, key, f.runs, self.kept);
        let fb_raw = Self::raw_peak_in(fb, key, f.runs, self.kept);
        match (main_raw > 0, fb_raw > 0) {
            (true, true) => self
                .peaks
                .expect(key, limit, jobs, per_job, f)
                .max(fb.expect(key, limit, jobs, per_job, f)),
            (false, true) => fb.expect(key, limit, jobs, per_job, f),
            _ => self.peaks.expect(key, limit, jobs, per_job, f),
        }
    }

    fn load_scaled_cache(&mut self) -> Option<&SavedPeaks> {
        if self.scaled_cache.is_none() {
            let path = if self.attached {
                Some(self.file.as_path())
            } else {
                self.scratch_file.as_deref()
            };
            let mut saved = path
                .and_then(|p| std::fs::read(p).ok())
                .and_then(|data| serde_json::from_slice::<SavedPeaks>(&data).ok())
                .unwrap_or_default();
            if let Some((_, fb_path, _)) = &self.fallback
                && let Ok(data) = std::fs::read(fb_path)
                && let Ok(fb) = serde_json::from_slice::<SavedPeaks>(&data)
            {
                for (key, runs) in fb {
                    let target = saved.entry(key).or_default();
                    for (run, m) in runs {
                        if m.held_peak > 0 {
                            let known = target.entry(run).or_insert(m);
                            known.at_us = known.at_us.max(m.at_us);
                            if (m.held_peak, m.jobs) > (known.held_peak, known.jobs) {
                                (known.held_peak, known.jobs) = (m.held_peak, m.jobs);
                            }
                        }
                    }
                }
            }
            self.scaled_cache = Some(saved);
        }
        self.scaled_cache.as_ref()
    }

    /// Expectation when `step_count_percent < 100` and `per_job > 0`: scale each run's
    /// padded peak by `count_percent` while keeping extra-job estimates whole.
    fn expect_scaled(
        &mut self,
        key: &str,
        limit: u64,
        jobs: usize,
        per_job: u64,
        f: &PeakFigures,
        count_percent: u32,
    ) -> u64 {
        if let Some(runs) = self
            .load_scaled_cache()
            .and_then(|saved| saved.get(key))
            .filter(|_| f.runs > 0)
        {
            let mut newest: Vec<_> = runs.iter().filter(|(_, m)| m.held_peak > 0).collect();
            newest.sort_unstable_by_key(|(id, m)| std::cmp::Reverse((m.at_us, *id)));
            if let Some(peak) = newest
                .into_iter()
                .take(f.runs)
                .map(|(_, m)| {
                    let share = m
                        .held_peak
                        .saturating_mul(f.margin_percent.into())
                        .div_ceil(100);
                    let padded = m.held_peak.saturating_add(share.max(f.margin_least));
                    let charge =
                        (u128::from(padded) * u128::from(count_percent)).div_ceil(100) as u64;
                    let extra = jobs.saturating_sub(m.jobs) as u64;
                    charge.saturating_add(per_job.saturating_mul(extra))
                })
                .max()
            {
                return peak.min(limit);
            }
        }
        let expected = self.expect(key, u64::MAX, jobs, per_job, f);
        let charge = (u128::from(expected) * u128::from(count_percent)).div_ceil(100) as u64;
        charge.min(limit)
    }

    #[cfg(test)]
    fn highest(&self, scope: &str, step: &str, runs: usize) -> Option<u64> {
        let (_, raw) = self.resolve(scope, step, runs);
        (raw > 0).then_some(raw)
    }
}

/// What a step reserves and whether its raw measured peak qualifies as small.
fn size_step(
    peaks: &mut PeakHistory,
    rules: &Rules,
    scope: &str,
    step: &Step,
    jobs: usize,
) -> (u64, bool) {
    let cap = step.memcap_bytes();
    let per_job = step.memory_per_job_mib.map_or(0, |_| step.job_bytes());
    let figures = PeakFigures {
        runs: rules.peak_runs,
        kept: rules.peaks_kept,
        margin_percent: rules.margin,
        margin_least: rules.least_margin,
        unmeasured: if step.memcap_gb.is_some() {
            cap
        } else {
            rules.unmeasured
        },
    };
    let (key, raw_peak) = peaks.resolve(scope, &step.name, rules.peak_runs);
    if raw_peak > 0 {
        let small = rules.small > 0 && raw_peak <= rules.small;
        let limit = cap.min(rules.total);
        let bytes = if rules.count_percent == 100 {
            peaks.expect(&key, limit, jobs, per_job, &figures)
        } else if per_job == 0 {
            let expected = peaks.expect(&key, u64::MAX, jobs, 0, &figures);
            let charge =
                (u128::from(expected) * u128::from(rules.count_percent)).div_ceil(100) as u64;
            charge.min(limit)
        } else {
            peaks.expect_scaled(&key, limit, jobs, per_job, &figures, rules.count_percent)
        };
        (bytes, small)
    } else {
        (peaks.expect(&key, cap, jobs, per_job, &figures), false)
    }
}

impl From<u64> for Ask {
    fn from(minimum: u64) -> Self {
        Self {
            minimum,
            small: false,
            jobs: 0,
            step: None,
        }
    }
}

#[cfg(target_os = "macos")]
const MAX_POOL_BYTES: u64 = (u32::MAX as u64) << 30;

impl State {
    fn is_gate(&self, run: &str, rank: &Rank) -> bool {
        rank::is_gate(rank) || self.attached.contains(run)
    }

    /// The place of a build's steps in the line, as the line of builds gives it. The gates
    /// of a repository count while they run, also between two steps.
    fn places(&self, now: Option<Time>) -> impl Fn(&str, &Rank, &str) -> rank::Place {
        let gates: std::collections::BTreeSet<(&str, &str)> = (self.builds.values())
            .filter(|b| self.is_gate(&b.run, &b.rank))
            .map(|b| (b.repo.as_str(), b.run.as_str()))
            .collect();
        let running: Vec<Asked> = gates
            .into_iter()
            .map(|(repo, run)| rank::asked(run, &rank::of("gate"), repo, false))
            .collect();
        move |run, rank, repo| {
            let joined = self.attached.contains(run);
            self.order.place(run, rank, repo, joined, &running, now)
        }
    }

    fn refresh_waiters(&mut self, rules: &Rules, processors: usize) {
        for w in &mut self.queue {
            let Some((scope, step)) = &w.ask.step else {
                continue;
            };
            let jobs = rules.jobs_for(step, processors);
            let (minimum, small) = match &jobs {
                Ok(n) => size_step(&mut self.peaks, rules, scope, step, *n),
                Err(_) => {
                    let (_, raw) = self.peaks.resolve(scope, &step.name, rules.peak_runs);
                    (u64::MAX, rules.small > 0 && raw > 0 && raw <= rules.small)
                }
            };
            let jobs = jobs.unwrap_or_default();
            if (minimum, jobs, small) != (w.ask.minimum, w.ask.jobs, w.ask.small) {
                w.ask.small = small;
                w.idle_since = None;
                (w.ask.minimum, w.ask.jobs) = (minimum, jobs);
            }
        }
    }

    // Publish the largest configurable pool to peers before opening a
    // profile's launch gate. Even if this process later loses access to
    // the ledger, a successor cannot spend the old balance.
    // Our own scheduler continues to charge the individual caps.
    fn charge(&self) -> u64 {
        #[cfg(target_os = "macos")]
        if self.running.values().any(|r| r.profile.is_some()) {
            return MAX_POOL_BYTES;
        }
        self.reserved
    }

    fn release(&mut self, id: u64) {
        let running = self.running.remove(&id).expect("live step");
        self.reserved -= running.bytes;
        self.notify();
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
}

impl WaitTime {
    fn total(self) -> Duration {
        self.queued.saturating_add(self.before_queue)
    }
}

struct Waiting {
    run: String,
    key: (u64, usize),
    ask: Ask,
    rank: Rank,
    repo: String,
    since: Duration,
    prior: WaitTime,
    /// Continuous MemAvailable shortfall while first in an otherwise idle pool.
    idle_since: Option<Duration>,
}

impl Waiting {
    fn elapsed(&self, now: Duration) -> WaitTime {
        WaitTime {
            queued: self
                .prior
                .queued
                .saturating_add(now.saturating_sub(self.since)),
            ..self.prior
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
    /// The protective remainder a pool publishes beyond its steps while it
    /// holds a macOS profile, not a step (hgl-ai#2904).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hold: bool,
    /// A small step that passed a protected request (hgl-ai#3155).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    passed: bool,
}

type Observations = (Option<u64>, Option<u64>);

// One coherent Linux sample for the waiters. Keep only observations,
// never a balance or a decision. A new launch has no credit in this sample.
struct PoolReading {
    until: Duration,
    available: Capacity,
    by_launch: BTreeMap<(String, Option<Duration>), Observations>,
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
}

pub struct Host {
    processors: usize,
    usage: std::sync::mpsc::Sender<Started>,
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
    /// Each step's tree is kept apart by a profile, so steps may overlap without slices.
    pub profiles: bool,
    #[cfg(target_os = "macos")]
    records: Option<crate::exec::record::Records>,
    pub(crate) fence: std::sync::OnceLock<String>,
    session: bool,
    /// Physical memory of this host.
    ram: u64,
    measures: Measures,
    /// The hub's clock, by which the age of a build counts as in the line of builds. Until
    /// it is known no age does.
    wall: std::sync::OnceLock<Arc<dyn WallClock>>,
    #[cfg(test)]
    clock: Option<Clock>,
    #[cfg(test)]
    pub(super) next_admission_width: Mutex<Option<usize>>,
    rss: Residency,
    cache_readings: bool,
    state: Mutex<State>,
    /// The CPU weights of the running steps' builds: no part of the pool.
    weights: Arc<Weights>,
    /// What this pool holds beside the lane's other builder processes on the host.
    ledger: Option<Ledger>,
    #[cfg(test)]
    queued: std::sync::Condvar,
    /// Notified once the pool knows of a launch.
    #[cfg(test)]
    known: std::sync::Condvar,
    #[cfg(test)]
    pub(crate) blocked: tokio::sync::Notify,
    #[cfg(test)]
    pub(crate) idle: tokio::sync::Notify,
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
    // A process name can end in the middle of a UTF-8 character.
    #[cfg(target_os = "linux")]
    let read_status = |pid| crate::read_limited(format!("/proc/{pid}/status"), crate::SMALL_READ);
    #[cfg(not(target_os = "linux"))]
    let read_status =
        |_| -> std::io::Result<String> { Err(std::io::ErrorKind::Unsupported.into()) };
    let read = |pid| {
        let process = crate::procs::Process::open(pid)?;
        let step = match process.carried(crate::container::NONCE_ENV, &nonces) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                if !holds_memory(&read_status(pid)?) {
                    return Ok(Reading::Other);
                }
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
        let status = read_status(pid)?;
        // The pid is still this process, so the file was its own.
        process.signal(0)?;
        let Some(line) = status.lines().find_map(|l| l.strip_prefix("RssAnon:")) else {
            // Its address space has detached and can no longer grow.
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

/// Whether the process of this `/proc/PID/status` has an address space. When it exits,
/// Linux hides its environment and drops `RssAnon` once the address space detaches.
/// Memory reclamation can continue, but the address space can no longer grow.
fn holds_memory(status: &str) -> bool {
    status.lines().any(|line| line.starts_with("RssAnon:"))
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

impl Rules {
    /// A named host rule wins over the recipe. Clamp to the execution site.
    pub(crate) fn jobs_for(&self, step: &Step, processors: usize) -> Result<usize, String> {
        let explicit = self
            .jobs_by_step
            .get(&step.name)
            .copied()
            .or(step.jobs)
            .or(step.min_jobs);
        let bytes = step
            .job_budget_mib
            .map_or_else(|| step.memcap_bytes(), |m| u64::from(m) << 20);
        let limit = step
            .memory_per_job_mib
            .map_or(usize::MAX, |_| (bytes / step.job_bytes()) as usize);
        let jobs = explicit
            .map_or_else(|| self.jobs.min(limit.max(1)), |n| n as usize)
            .min(processors.max(1));
        if jobs > limit {
            return Err(format!(
                "step {} requests {jobs} jobs, job budget holds {limit}",
                step.name
            ));
        }
        Ok(jobs)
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
    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        if let Ok(state) = self.state.try_lock() {
            return state;
        }
        let _idle = crate::service::suspend_budget();
        self.state.lock().unwrap()
    }

    #[cfg(test)]
    pub(crate) fn hold_gate(&self) -> (crate::lock::FileLock, &tokio::sync::Notify) {
        let ledger = self.ledger.as_ref().unwrap();
        (ledger.gate().unwrap(), &ledger.contended)
    }

    pub(crate) fn check_jobs(
        &self,
        recipe: &crate::Recipe,
        platform: crate::build::Platform,
    ) -> Result<(), String> {
        self.rules()
            .check_recipe(recipe, platform, std::env::consts::ARCH, self.processors)
    }

    pub(super) fn jobs(&self, step: &Step) -> Result<usize, String> {
        self.rules().jobs_for(step, self.processors)
    }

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
        let cores = std::thread::available_parallelism().map_or(usize::MAX, usize::from);
        let rules = Rules::new(cfg, ram)
            .map_err(|e| std::io::Error::other(format!("builder.resources: {e}")))?;
        let session = !cfg!(target_os = "linux");
        let sample = move |rules: &Rules| {
            if session {
                return Ok(Capacity { bytes: rules.total });
            }
            Capacity::linux(rules.reserve, &std::fs::read_to_string("/proc/meminfo")?)
        };
        sample(&rules)?;
        let scopes = crate::cap::Method::detect() == crate::cap::Method::Scope;
        let mut pool = Self::with_rules(rules.clone(), sample, scopes, Some(Ledger::open(ledger)?));
        let host = Arc::get_mut(&mut pool).expect("new pool");
        host.rss = Box::new(live_rss);
        host.cache_readings = cfg!(target_os = "linux");
        host.profiles = profiles;
        host.measures = Measures {
            mem_available: !session,
        };
        #[cfg(target_os = "macos")]
        {
            host.records = Some(records);
        }
        host.processors = cores;
        host.session = session;
        host.ram = ram;
        host.check = Some(crate::lane::largest_check());
        Ok(pool)
    }

    /// Real admission and shared peak accounting, independent of the test host's load.
    #[cfg(test)]
    pub(crate) fn scripted(
        cfg: &crate::config::Builder,
        ledger: &std::path::Path,
    ) -> std::io::Result<Arc<Self>> {
        let ram = 128 << 30;
        let rules = Rules::new(cfg, ram).map_err(std::io::Error::other)?;
        let mut pool = Self::with_rules(
            rules,
            |rules| Ok(Capacity { bytes: rules.total }),
            true,
            Some(Ledger::open(ledger)?),
        );
        let host = Arc::get_mut(&mut pool).unwrap();
        host.ram = ram;
        host.processors = crate::lane::scripted::PROCESSORS;
        host.check = Some(crate::lane::largest_check());
        host.clock = Some(Box::new(|_| Duration::ZERO));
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
    pub(super) fn with_sample(
        total: u64,
        sample: impl Fn() -> std::io::Result<Capacity> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Self::with_ledger(total, sample, true, None)
    }

    /// The wake of a release, without one.
    #[cfg(test)]
    pub(crate) fn wake_waiters(&self) {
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
        let peaks = PeakHistory::new(ledger.as_ref().map(|l| l.dir.join(PEAKS)), rules.peaks_kept);
        Arc::new(Self {
            processors: usize::MAX,
            usage,
            rules: RwLock::new(rules.clone()),
            start: rules.total,
            largest: AtomicU64::new(rules.total),
            check: None,
            sample: Box::new(sample),
            profiles: false,
            #[cfg(target_os = "macos")]
            records: None,
            fence: Default::default(),
            session: false,
            ram: rules.total,
            measures: Measures {
                mem_available: true,
            },
            wall: Default::default(),
            #[cfg(test)]
            clock: None,
            #[cfg(test)]
            next_admission_width: Mutex::default(),
            cache_readings: false,
            rss: Box::new(|steps| vec![None; steps.len()]),
            allows_slices,
            state: Mutex::new(State::new(peaks)),
            weights: Weights::new(&rules),
            ledger,
            #[cfg(test)]
            queued: Default::default(),
            #[cfg(test)]
            known: Default::default(),
            #[cfg(test)]
            blocked: Default::default(),
            #[cfg(test)]
            idle: Default::default(),
        })
    }

    /// The figures in force.
    pub(super) fn rules(&self) -> Rules {
        self.rules.read().unwrap().clone()
    }

    /// The figures in force under their settings' names, and the pool's bytes.
    pub(crate) fn figures(&self) -> (serde_json::Value, u64) {
        let mut rules = self.rules();
        rules.jobs = rules.jobs.min(self.processors);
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
        let mut state = self.lock_state();
        let old = std::mem::replace(&mut *self.rules.write().unwrap(), rules.clone());
        if old == rules {
            return Ok(());
        }
        self.largest.fetch_max(rules.total, Ordering::SeqCst);
        state.reading = None;
        state.peaks.set_kept(rules.peaks_kept);
        if old.total != rules.total
            || old.reserve != rules.reserve
            || old.idle_min_percent != rules.idle_min_percent
        {
            for waiter in &mut state.queue {
                waiter.idle_since = None;
            }
        }
        state.refresh_waiters(&rules, self.processors);
        let State { wakes, builds, .. } = &mut *state;
        wakes.extend(builds.iter().map(|(id, b)| (*id, b.wake.clone())));
        state.notify();
        self.weights.adjust(&rules);
        Ok(())
    }

    /// The order of the line of builds, which that of the steps follows at once.
    pub(crate) fn set_order(&self, order: Order) {
        let mut state = self.lock_state();
        if state.order != order {
            state.order = order;
            state.notify();
        }
    }

    pub(crate) fn set_wall(&self, clock: impl FnOnce() -> Arc<dyn WallClock>) {
        self.wall.get_or_init(clock);
    }

    /// Nothing but its cap bounds a step where there is no cgroup, so its limit is no more
    /// than the pool.
    fn limits_to_pool(&self) -> bool {
        self.profiles || self.session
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
        if self.profiles {
            return "distinct step trees verified".into();
        }
        // The builds beside each other still share the growth.
        if cfg!(target_os = "linux") {
            return format!("serial steps (cannot distinguish process trees; {growth})");
        }
        "serial steps (cannot distinguish process trees)".into()
    }

    fn width(&self) -> usize {
        if self.allows_slices || self.profiles {
            self.rules().parallel
        } else {
            1
        }
    }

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

    /// Two process-table passes per sample, independent of the number of waiters.
    fn sample_running(
        &self,
        state: &mut State,
        running: &[Running],
        now: Duration,
    ) -> std::io::Result<(Capacity, Vec<Observations>)> {
        if running.is_empty() {
            // An idle shortfall can end a request. Sample it on every check.
            state.reading = None;
            return Ok((self.capacity()?, Vec::new()));
        }
        let key = |r: &Running| Some((r.slice.clone()?, r.launched));
        if let Some(last) = &state.reading
            && now < last.until
        {
            let reads = running
                .iter()
                .map(|r| {
                    key(r)
                        .and_then(|id| last.by_launch.get(&id).copied())
                        .unwrap_or_default()
                })
                .collect();
            return Ok((last.available, reads));
        }
        state.reading = None;
        let before = self.residents(running);
        let available = self.capacity().inspect_err(|_| {
            // Even a failed capacity sample owes peaks observed before it.
            for (r, first) in running.iter().zip(&before) {
                if let (Some(slice), Some(bytes)) = (&r.slice, first) {
                    let peak = state.reached.entry(slice.clone()).or_default();
                    *peak = (*peak).max(*bytes);
                }
            }
        })?;
        let reads: Vec<_> = before.into_iter().zip(self.residents(running)).collect();
        if self.cache_readings {
            let by_launch = running
                .iter()
                .zip(&reads)
                .filter_map(|(r, pair)| Some((key(r)?, *pair)))
                .collect();
            state.reading = Some(PoolReading {
                until: self.now(monotonic).saturating_add(Duration::from_secs(1)),
                available,
                by_launch,
            });
        }
        Ok((available, reads))
    }

    /// The gate covers both ledger generations and the live memory sample.
    fn free(
        &self,
        state: &mut State,
        now: Duration,
        gate: bool,
    ) -> std::io::Result<(Capacity, PoolView, Vec<Running>)> {
        let rules = self.rules();
        let mut pool = rules.total;
        let mut running: Vec<_> = state.running.values().cloned().collect();
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut peers = match &self.ledger {
            Some(ledger) => ledger.peers(&mut running, gate)?,
            None => Peers::default(),
        };
        #[cfg(target_os = "macos")]
        peers.living.insert(std::process::id());
        if peers.paused {
            pool = 0;
        }
        let (mut free, reads) = self.sample_running(state, &running, now)?;
        // Without step details the durable charge gets no RSS credit.
        let unitemized = Hold::new(peers.unitemized, 0, None, None);
        free.deduct(&mut pool, unitemized);
        let mut view = PoolView {
            total: rules.total,
            charged: peers.unitemized,
            missing_peer_rss: peers.unitemized > 0 || peers.unmapped_full_hold,
            unmapped_full_hold: peers.unmapped_full_hold,
            mem_available: self.measures.mem_available,
            paused: peers.paused,
            passed: peers.unitemized,
            ..PoolView::default()
        };
        // Keep the most each live launch has held, through failed reads. One
        // that ended drops out.
        let mut reached = BTreeMap::new();
        let (mut growth, mut regrowth) = (Growth::default(), Growth::default());
        for (r, (first, last)) in running.iter().zip(reads) {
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
            free.deduct(&mut pool, hold);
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
                .check_profiles(
                    &profiles,
                    &peers.missing_details,
                    &peers.living,
                    peers.unmapped_full_hold,
                )
                .inspect_err(|e| {
                    let _ = self.fence.set(e.to_string());
                })?;
            match check {
                ProfileCheck::Covered => {}
                ProfileCheck::Paused => {
                    pool = 0;
                    view.paused = true;
                }
                ProfileCheck::Unreadable(kind) => {
                    return Err(std::io::Error::other(format!(
                        "cannot read charged step profile ({kind:?}). Restore the original launch record and check its permissions"
                    )));
                }
            }
        }
        view.pool = pool;
        view.available = free.bytes;
        free.bytes = free.bytes.min(pool);
        Ok((free, view, running))
    }

    /// Whether the pool uses a ledger shared with other builders.
    pub(crate) fn shared(&self) -> bool {
        self.ledger.is_some()
    }

    /// A peer cannot notify us across processes. With a scripted clock the
    /// test supplies that event explicitly, even for a shared ledger.
    pub(super) fn polls_ledger(&self) -> bool {
        #[cfg(test)]
        if self.clock.is_some() {
            return false;
        }
        self.shared()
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
        let mut state = self.lock_state();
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
        ledger.publish_waiter(&mut state)?;
        if check_profiles {
            self.free(&mut state, monotonic(), false)?;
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
        self.publish_peaks(&mut self.lock_state())
    }

    fn publish_peaks(&self, state: &mut State) -> bool {
        if self.ledger.is_none() || !state.peaks.unshared() {
            return true;
        }
        state.peaks.sync()
    }

    fn publish_dirty_waiter(&self, state: &mut State) {
        if state.waiter_dirty
            && let Some(l) = &self.ledger
            && let Err(e) = l.gate().and_then(|_gate| l.publish_waiter(state))
        {
            tracing::warn!("step queue update: {e}");
        }
    }

    // The outgoing heartbeat stops before its last worker drains.
    pub(super) fn retry_waiter(&self) {
        let mut state = self.lock_state();
        self.publish_dirty_waiter(&mut state);
        self.publish_peaks(&mut state);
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
            if state.queue.is_empty() && self.ledger.is_some() {
                state.waiter_dirty = true;
                self.publish_dirty_waiter(state);
            }
            state.notify();
        }
    }

    /// A pool that reads `held` bytes for each step whose launch it knows, and expects no
    /// growth.
    #[cfg(all(test, target_os = "linux", feature = "integration"))]
    pub(crate) fn reading(total: u64, held: u64) -> Arc<Self> {
        let mut host = Self::new(total, 8, true);
        let own = Arc::get_mut(&mut host).unwrap();
        own.rss = Box::new(move |steps| vec![Some(held); steps.len()]);
        let rules = own.rules.get_mut().unwrap();
        (rules.growth_percent, rules.largest_percent) = (0, 0);
        host
    }

    /// What the running steps are charged, once the pool knows of the launch `nonce`, if
    /// one is given. `None`: it was not told of that one.
    #[cfg(all(test, target_os = "linux", feature = "integration"))]
    pub(crate) fn charged(&self, nonce: Option<&str>) -> Option<u64> {
        let state = self.state.lock().unwrap();
        let (mut state, waited) = self
            .known
            // test-sleeps: exception: guards the event wait for a launch that is never told
            .wait_timeout_while(state, Duration::from_secs(60), |s| {
                nonce.is_some() && !s.running.values().any(|r| r.slice.as_deref() == nonce)
            })
            .unwrap();
        if waited.timed_out() {
            return None;
        }
        let (_, view, _) = self.free(&mut state, monotonic(), false).unwrap();
        Some(view.charged)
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
        let mut state = self.lock_state();
        if state.peaks.record(scope, id, step) {
            state.refresh_waiters(&self.rules(), self.processors);
            state.notify();
        }
    }

    /// Count what the records of former builds of `host` show that their steps used.
    pub(crate) fn learn<'a>(
        &self,
        builds: impl IntoIterator<Item = &'a serde_json::Value>,
        host: &str,
    ) {
        let mut state = self.lock_state();
        state.peaks.learn(builds, host);
        state.refresh_waiters(&self.rules(), self.processors);
        state.notify();
    }

    /// Promote only local work. A follower of an outgoing leader waits for it.
    pub(crate) fn gate_attached(&self, run: &str, attached: bool) {
        let mut state = self.lock_state();
        if attached {
            state.attached.insert(run.to_owned());
        } else {
            state.attached.remove(run);
        }
        self.weights.gate_attached(run, attached);
        if state.queue.iter().any(|w| w.run == run) {
            state.notify();
        }
    }

    pub fn build(self: &Arc<Self>) -> BuildAdmission {
        BuildAdmission {
            run: String::new(),
            host: self.clone(),
            rank: rank::of(""),
            repo: String::new(),
        }
    }
}

/// Selected by the native lane. CLI runners and
/// proxy/container lanes have no policy and remain sequential.
#[derive(Clone)]
pub struct BuildAdmission {
    run: String,
    pub(super) host: Arc<Host>,
    rank: Rank,
    repo: String,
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
    pub(crate) fn for_run(mut self, id: &str) -> Self {
        self.run = id.to_owned();
        self
    }

    #[cfg(test)]
    pub(super) fn of(self, purpose: &str) -> Self {
        self.ranked(rank::of(purpose), "")
    }

    /// Its steps wait with the rank of the build, one of `repo`.
    pub(crate) fn ranked(self, rank: Rank, repo: &str) -> Self {
        let repo = repo.to_owned();
        Self { rank, repo, ..self }
    }

    pub(super) fn width(&self) -> usize {
        self.host.width()
    }

    /// Its steps are profiled.
    pub(super) fn profiling(&self) -> bool {
        self.host.profiles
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
            // The installer has its own client. It holds the permit until it ends, and once
            // it is launched it is charged as a step is.
            let mut state = self.host.lock_state();
            let permit = if bytes > self.host.rules().total {
                if !client.awaits_pool(&mut state, 0, bytes) {
                    return Err("SDK provisioning exceeds the builder memory pool".into());
                }
                None
            } else {
                let jobs = self.host.rules().jobs.min(self.host.processors);
                let ask = Ask {
                    jobs,
                    ..bytes.into()
                };
                client.request_fixed(&mut state, 0, ask)?
            };
            drop(state);
            if let Some(permit) = permit {
                let jobs = permit.jobs;
                return Ok((permit, jobs, self.host.allows_slices));
            }
            if let Some(why) = client.blocked() {
                refused(why.report("SDK installation"));
            }
            #[cfg(test)]
            if self.host.clock.is_some() {
                wait.notified();
                continue;
            }
            wait.again()?;
        }
    }

    pub(super) fn client(&self, wake: impl Fn() + Send + Sync + 'static) -> Client {
        let mut state = self.host.lock_state();
        let id = state.next_id;
        state.next_id += 1;
        let wake: Wake = Arc::new(wake);
        let building = Building {
            wake: wake.clone(),
            run: self.run.clone(),
            rank: self.rank.clone(),
            repo: self.repo.clone(),
        };
        state.builds.insert(id, building);
        Client {
            run: self.run.clone(),
            holders: Mutex::default(),
            host: self.host.clone(),
            rank: self.rank.clone(),
            repo: self.repo.clone(),
            id,
            wake,
            blocked: Mutex::default(),
        }
    }
}

pub(super) struct Client {
    run: String,
    holders: Mutex<BTreeMap<String, usize>>,
    host: Arc<Host>,
    rank: Rank,
    repo: String,
    id: u64,
    wake: Wake,
    /// Why its last request was refused.
    blocked: Mutex<Option<Blocked>>,
}

pub(super) enum Admission {
    Start(Permit),
    Wait,
    Retry,
}

impl Client {
    pub(super) fn for_run(mut self, id: &str) -> Self {
        self.run = id.to_owned();
        self
    }

    /// The grants in the local and peer pools at the last admission check.
    pub(super) fn holders(&self) -> BTreeMap<String, usize> {
        self.holders.lock().unwrap().clone()
    }

    /// Why the last request was refused; `None` after a grant.
    pub(super) fn blocked(&self) -> Option<Blocked> {
        *self.blocked.lock().unwrap()
    }

    fn width(&self) -> usize {
        #[cfg(test)]
        if let Some(width) = self.host.next_admission_width.lock().unwrap().take() {
            return width;
        }
        self.host.width()
    }

    fn profiling(&self) -> bool {
        self.host.profiles
    }

    pub(super) fn end_wait(&self, index: usize) -> Option<u64> {
        let mut state = self.host.lock_state();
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
        let mut state = self.host.lock_state();
        self.host
            .remove_waiters(&mut state, |(id, index)| id == self.id && blocked(index));
    }

    /// The build runs all the steps its width allows, perhaps since a figure lowered
    /// it: none of its requests can be granted, so none may hold back another build.
    pub(super) fn withdraw_all(&self) {
        let mut state = self.host.lock_state();
        self.host
            .remove_waiters(&mut state, |(id, _)| id == self.id);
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
            jobs: None,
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
        _starting: usize,
    ) -> Result<Option<Permit>, HostError> {
        Ok(match self.admit_ready(index, repo, step, self.width())? {
            Admission::Start(permit) => Some(permit),
            Admission::Wait => None,
            Admission::Retry => panic!("unexpected width change"),
        })
    }

    pub fn admit_ready(
        &self,
        index: usize,
        scope: &str,
        step: &Step,
        width: usize,
    ) -> Result<Admission, HostError> {
        self.holders.lock().unwrap().clear();
        let attempted = self.host.now(monotonic);
        let mut state = self.host.lock_state();
        if let Some(reason) = self.host.fence.get() {
            return Err(HostError::Unreachable(reason.clone()));
        }
        if width != self.width() {
            // A changed figure raced preparation. The coordinator must recheck
            // running siblings and order before requesting a permit.
            return Ok(Admission::Retry);
        }
        if width == 1 {
            // A dependency or group can make an earlier step eligible after the width
            // fell to one. Only this step can run next for this build, and a later one
            // left in the queue would hold it back for good.
            self.host
                .remove_waiters(&mut state, |k| k.0 == self.id && k.1 != index);
        }
        let jobs = self.host.jobs(step).map_err(HostError::Failed)?;
        // Once queued, retries already include time spent taking the lock.
        let key = (self.id, index);
        if !state.queue.iter().any(|w| w.key == key) {
            let wait = state.paused.entry(key).or_default();
            wait.before_queue = wait
                .before_queue
                .saturating_add(self.host.now(monotonic).saturating_sub(attempted));
        }
        let ask = Ask {
            small: false,
            minimum: 0, // Sized under the ledger gate in request.
            jobs,
            step: Some((scope.to_owned(), Box::new(step.clone()))),
        };
        let permit = self
            .request_fixed(&mut state, index, ask)
            .map_err(HostError::Failed)?;
        drop(state);
        match self.host.fence.get() {
            Some(reason) => Err(HostError::Unreachable(reason.clone())),
            None => Ok(permit.map_or(Admission::Wait, Admission::Start)),
        }
    }

    #[cfg(test)]
    pub(super) fn take(&self, bytes: u64, queue: bool) -> Option<Permit> {
        self.request(
            &mut self.host.lock_state(),
            bytes as usize,
            bytes,
            || Duration::ZERO,
            queue,
        )
    }

    /// An empty Linux pool can have permanently less available memory than its
    /// nominal size. End such a request and release its place, also for peers.
    fn request_fixed(
        &self,
        state: &mut State,
        index: usize,
        ask: Ask,
    ) -> Result<Option<Permit>, String> {
        let key = (self.id, index);
        let jobs = ask.jobs;
        if let Some(grant) = self.request(state, index, ask, monotonic, true) {
            return Ok(Some(grant));
        }
        let why = self.blocked().expect("refused request");
        let minimum = why.request;
        if minimum > why.total {
            if self.awaits_pool(state, index, minimum) {
                self.blocked.lock().unwrap().as_mut().unwrap().jobs = Some(jobs);
                return Ok(None);
            }
            return Err(format!(
                "requests {minimum} bytes, host step budget is {} bytes",
                why.total
            ));
        }
        let waiter = state
            .queue
            .iter_mut()
            .find(|w| w.key == key)
            .expect("queued request");
        if why.reason != AdmissionBlock::MemAvailable || !why.view.is_some_and(|v| v.idle()) {
            waiter.idle_since = None;
            return Ok(None);
        }
        let now = self.host.now(monotonic);
        let since = *waiter.idle_since.get_or_insert(now);
        let bound = self.host.rules().idle_wait;
        if now.saturating_sub(since) < bound {
            return Ok(None);
        }
        self.host.remove_waiters(state, |k| k == key);
        Err(format!(
            "requests {minimum} bytes, insufficient available memory for {} seconds in the idle pool",
            bound.as_secs()
        ))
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
    ) -> Option<Permit> {
        let mut ask = ask.into();
        let clock = || self.host.now(&clock);
        let requested = clock();
        let key = (self.id, index);
        let was_empty = state.queue.is_empty();
        let ledger = self.host.ledger.as_ref();
        let gate = ledger.map(Ledger::gate).transpose();
        let rules = self.host.rules();
        // Size this attempt and the local queue from one snapshot.
        if gate.is_ok() {
            state.peaks.sync();
            state.refresh_waiters(&rules, self.host.processors);
        }
        if let Some((scope, step)) = &ask.step {
            (ask.minimum, ask.small) = size_step(&mut state.peaks, &rules, scope, step, ask.jobs);
        }
        let minimum = ask.minimum;
        let paused = Blocked {
            jobs: (ask.jobs > 0).then_some(ask.jobs),
            reason: AdmissionBlock::Paused,
            request: minimum,
            ahead: None,
            total: self.host.rules().total,
            view: None,
        };
        if ask.step.is_some() && minimum > rules.total {
            // request_fixed withdraws the old place after this gate is released.
            *self.blocked.lock().unwrap() = Some(Blocked {
                reason: AdmissionBlock::MemoryPool,
                ..paused
            });
            return None;
        }
        let decided = match &gate {
            Ok(_) => match self.reserve(state, key, &ask, clock()) {
                Ok(decision) => decision,
                Err(e) => {
                    tracing::warn!("step admission unavailable: {e}");
                    Err(paused)
                }
            },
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
            #[cfg(test)]
            self.host.blocked.notify_one();
            if let Some(waiter) = state.queue.iter_mut().find(|w| w.key == key) {
                if waiter.ask != ask {
                    waiter.idle_since = None;
                }
                waiter.ask = ask;
            } else if queue {
                state.queue.push_back(Waiting {
                    run: self.run.clone(),
                    key,
                    ask,
                    rank: self.rank.clone(),
                    repo: self.repo.clone(),
                    idle_since: None,
                    since: requested,
                    prior: state.paused.remove(&key).unwrap_or_default(),
                });
                #[cfg(test)]
                self.host.queued.notify_all();
            }
            state.wakes.insert(self.id, self.wake.clone());
        }
        if let Some(l) = ledger {
            state.waiter_dirty |= was_empty != state.queue.is_empty();
            if gate.is_ok()
                && let Err(e) = l.publish_waiter(state)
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
        ask: &Ask,
        now: Duration,
    ) -> std::io::Result<Result<Permit, Blocked>> {
        let ledger = self.host.ledger.as_ref();
        if let Some(l) = ledger
            && l.stale.load(std::sync::atomic::Ordering::SeqCst)
        {
            l.publish_state(state)?;
        }
        let cached = state.reading.as_ref().is_some_and(|r| now < r.until);
        let is_gate = state.is_gate(&self.run, &self.rank);
        let (free, view, running) = self.host.free(state, now, is_gate)?;
        *self.holders.lock().unwrap() = running
            .into_iter()
            .filter_map(|r| Some((r.holder?, r.jobs)))
            .collect();
        let (jobs, bytes) = (ask.jobs, ask.minimum);
        let rules = self.host.rules();
        let total = rules.total;
        let refused = |reason, ahead| {
            Ok(Err(Blocked {
                jobs: (jobs > 0).then_some(jobs),
                reason,
                request: bytes,
                ahead,
                total,
                view: Some(view),
            }))
        };
        if view.paused || !ask.fits(view, free.bytes, &rules) {
            return refused(view.refuses(bytes), None);
        }
        let behind = |ahead| refused(AdmissionBlock::Backfill, Some(ahead));
        let may_pass = |n: u64| n <= rules.small && view.passed.saturating_add(n) <= rules.passed;
        let mut passed = false;
        let places = state.places(self.host.wall.get().map(|clock| clock.now()));
        let own = places(&self.run, &self.rank, &self.repo);
        // Those that go before this step, in their order, without those that the pool can
        // never hold. Of equal places the earlier request goes first.
        let arrived = state.queue.iter().position(|w| w.key == key);
        let arrived = arrived.unwrap_or(state.queue.len());
        let mut line: Vec<_> = (state.queue.iter().enumerate())
            .filter(|(_, w)| w.key != key && w.ask.minimum <= total)
            .map(|(n, w)| (places(&w.run, &w.rank, &w.repo), n, w))
            .filter(|(place, n, _)| (place, *n) < (&own, arrived))
            .collect();
        line.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        // Whoever can run now goes first. What cannot is passed until the backfill bound, but
        // for a gate, and nothing passes for main. A small request passes what cannot run,
        // and another one as small for one more interval, by the shared byte limit.
        for (_, _, w) in &line {
            let ahead = w.ask.minimum;
            let gate = !is_gate && state.is_gate(&w.run, &w.rank);
            let fits = w.ask.fits(view, free.bytes, &rules);
            if (rank::is_main(&self.rank) && !rank::is_main(&w.rank))
                || (gate && !ask.small)
                || (fits && (gate || !passed || may_pass(ahead)))
            {
                return behind(ahead);
            }
            let age = w.elapsed(now).queued;
            if !ask.small && age >= rules.backfill {
                if !may_pass(bytes) || age >= rules.backfill.saturating_mul(2) {
                    return behind(ahead);
                }
                passed = true;
            }
        }
        drop(line);
        drop(places);
        // A shared reading may defer a start, never authorize one. Recheck
        // under the same ledger gate with fresh RSS on both sides of MemAvailable.
        if cached && state.reading.is_some() {
            state.reading = None;
            return self.reserve(state, key, ask, now);
        }
        let id = state.next_id;
        state.next_id += 1;
        state.running.insert(
            id,
            Running {
                holder: ask
                    .step
                    .as_ref()
                    .map(|(_, step)| format!("{}/{}", self.run, step.name)),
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
        let gate = rank::is_gate(&self.rank);
        self.host.weights.enter(id, &self.run, gate);
        Ok(Ok(Permit {
            waited: Duration::ZERO,
            host: self.host.clone(),
            id,
            jobs,
            reserved: bytes,
            pool: total,
            track_profile: self.profiling(),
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

    /// The slice of the step's build, inside `start`, the slice of this start's commands. It
    /// gets its CPU weight while the step runs.
    pub(crate) fn slice_in(&self, start: &str) -> Option<String> {
        self.host.upgrade()?.weights.slice_in(self.id, start)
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
        #[cfg(test)]
        host.known.notify_all();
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
        let mut state = self.host.lock_state();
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
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.host.lock_state();
        state.release(self.id);
        self.host.weights.leave(self.id);
        if let Some(ledger) = &self.host.ledger {
            // A release that is not written leaves the file saying more than this pool
            // holds (or nothing a reader can parse): the other pools admit less, never
            // more, until this pool's next reservation rewrites it.
            let written = ledger.gate().and_then(|_gate| {
                // A failed waiter update stays dirty. The outgoing heartbeat
                // may already have stopped, so always publish the release.
                let waiter = ledger.publish_waiter(&mut state);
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

/// The lane's step peaks, shared by its processes on this host (hgl-ai#3149, hgl-ai#8999).
/// Distinct from the pre-kit `.peaks` format so a live roll never reads the old shape.
const PEAKS: &str = ".peaks.v2";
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
    /// it holds. The next reservation rewrites it first (hgl-ai#1530 r23).
    stale: std::sync::atomic::AtomicBool,
    /// Scripted write failures: each rewrite writes only the first byte of the record
    /// and then fails, as a full disk can part way.
    #[cfg(test)]
    fail_writes: std::sync::atomic::AtomicBool,
    /// Gets the path of each peer's file once it is listed, before this pool looks at it.
    #[cfg(test)]
    listed: Option<Listed>,
    #[cfg(test)]
    contended: tokio::sync::Notify,
}

#[cfg(test)]
type Listed = Box<dyn Fn(&std::path::Path) + Send + Sync>;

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

#[derive(Default)]
struct Peers {
    /// An earlier queue blocks ordinary work. A whole-pool hold blocks all work.
    paused: bool,
    /// Durable reservations from peers without readable step details.
    unitemized: u64,
    unmapped_full_hold: bool,
    #[cfg(target_os = "macos")]
    missing_details: std::collections::BTreeSet<u32>,
    /// The processes that hold a ledger.
    #[cfg(any(test, target_os = "macos"))]
    living: std::collections::BTreeSet<u32>,
}

impl Ledger {
    pub(crate) fn open(dir: &std::path::Path) -> std::io::Result<Ledger> {
        Self::open_with(
            dir,
            Box::new(|pid| crate::procs::Process::open(pid)?.start_token()),
        )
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
        Ok(Ledger {
            predecessors,
            dir: dir.to_path_buf(),
            path,
            own,
            stale: Default::default(),
            #[cfg(test)]
            fail_writes: Default::default(),
            #[cfg(test)]
            listed: None,
            #[cfg(test)]
            contended: Default::default(),
        })
    }

    /// Order a check and its reservation against the other pools'.
    fn gate(&self) -> std::io::Result<crate::lock::FileLock> {
        crate::lock::FileLock::lock_waiting(&self.dir.join(LEDGER_GATE), || {
            let idle = crate::service::suspend_budget();
            #[cfg(test)]
            self.contended.notify_one();
            idle
        })
    }

    fn publish_waiter(&self, state: &mut State) -> std::io::Result<()> {
        if state.waiter_dirty {
            publish(&self.path, !state.queue.is_empty())?;
            state.waiter_dirty = false;
        }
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
                holder: None,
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

    /// Gates ignore other queues. Every step counts all live reservations.
    fn peers(&self, running: &mut Vec<Running>, gate: bool) -> std::io::Result<Peers> {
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
            #[cfg(test)]
            if let Some(listed) = &self.listed {
                listed(&path);
            }
            if let Some(stale) = crate::lock::FileLock::try_lock_existing(&path)? {
                if stale.is_at(&path) {
                    std::fs::remove_file(&path)?;
                    let _ = std::fs::remove_file(details(&path));
                    let _ = std::fs::remove_file(waiter(&path));
                    let _ = std::fs::remove_file(sidecar(&path, "wait"));
                    let _ = std::fs::remove_file(sidecar(&path, "deadlines"));
                    let _ = std::fs::remove_file(sidecar(&path, "asks"));
                }
                continue;
            }
            #[cfg(any(test, target_os = "macos"))]
            let owner = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix(LEDGER_PREFIX))
                .and_then(|name| name.split_once('.'))
                .and_then(|(pid, _)| pid.parse::<u32>().ok());
            let held = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                // Removed since it was listed: by its pool, which is gone and holds
                // nothing, or by another reader as stale.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            // Only now: the lock is refused too where the file has gone since the list.
            #[cfg(any(test, target_os = "macos"))]
            peers.living.extend(owner);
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
            peers.paused |= !gate && self.predecessors.queued(&path)?;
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
                        peers.paused = true;
                    } else {
                        running.push(row);
                    }
                }
            } else {
                #[cfg(target_os = "macos")]
                peers.missing_details.extend(owner);
                if whole {
                    peers.paused = true;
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
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::ScriptedClock;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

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
        rules_of(&mut host).jobs = 5;
        let policy = host.build();
        let cancel = crate::exec::Cancel::default();
        let wait = crate::exec::ResourceWait::new(&cancel);
        let (permit, jobs, slices) = policy.provision(70, &wait, &mut |_| ()).unwrap();
        assert_eq!(jobs, 5);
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
            || Ok(Capacity { bytes: 50 }),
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
                bytes: *available.lock().unwrap(),
            })
        };
        let mut host = Host::with_ledger(total, sample, true, ledger);
        Arc::get_mut(&mut host).unwrap().rss = each(resident);
        host
    }

    /// What an admission check leaves to a new step.
    fn left(host: &Host) -> u64 {
        let mut state = host.state.lock().unwrap();
        host.free(&mut state, Duration::ZERO, false)
            .unwrap()
            .0
            .bytes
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
                    bytes: 64 * G - rules.reserve,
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
        Arc::get_mut(&mut host).unwrap().session = true;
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
            let sample = move || Ok(Capacity { bytes: total });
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
            assert!(former.fence.get().is_none());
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
                Ok(Capacity { bytes: 200 })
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

    /// r5 on #2914: a peer's whole-pool hold (a macOS profile
    /// handover) still closes admission, reported as paused, and is neither a
    /// step nor usage, flagged or from an older pool without the flag.
    #[test]
    fn a_peer_hold_is_paused_not_a_step() {
        for legacy in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let outgoing = shared_pool(dir.path());
            let mut incoming = Host::with_ledger(
                100,
                || Ok(Capacity { bytes: 200 }),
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
            // The step's own row and the remainder, as a pool on macOS writes them.
            let path = details(&ledger.path);
            let mut rows: Vec<serde_json::Value> =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let mut rest = serde_json::json!({"bytes": u64::MAX - 8, "jobs": 0, "slice": null, "launched": null});
            if !legacy {
                rest["hold"] = true.into();
            }
            rows.push(rest);
            {
                let _gate = ledger.gate().unwrap();
                ledger.publish(u64::MAX).unwrap();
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
            drop(held);
        }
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
                Ok(Capacity { bytes: 100 })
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
            ),
            (5, Some(70), 100, Some(60), Some(40))
        );
        // The held step has no slice: no RSS figure, one unread step.
        assert_eq!((report.resident_bytes, report.unread_steps), (None, 1));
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
                report.pool_bytes
            ),
            (None, None, None, 100)
        );
        fail.store(false, Ordering::SeqCst);
        // Without MemAvailable only the memory pool is reported.
        let mut mac = Host::with_ledger(100, || Ok(Capacity { bytes: 100 }), true, None);
        Arc::get_mut(&mut mac).unwrap().measures = Measures {
            mem_available: false,
        };
        let (busy, waiting) = (mac.build().client(|| {}), mac.build().client(|| {}));
        let _busy = busy.take(60, false).unwrap();
        assert!(waiting.take(50, false).is_none());
        let report = waiting.blocked().unwrap().report("compile");
        assert_eq!(report.reason, AdmissionBlock::MemoryPool);
        assert_eq!(
            (report.charged_bytes, report.available_bytes,),
            (Some(60), None)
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
        let ask = |jobs| {
            let ask = Ask {
                jobs,
                ..(jobs as u64).into()
            };
            sized.request(
                &mut host.state.lock().unwrap(),
                0,
                ask,
                || Duration::ZERO,
                true,
            )
        };
        // A fixed grant can pass a legacy request only if it fits whole.
        assert_eq!(ask(5).unwrap().jobs, 5);
        assert!(ask(6).is_none());
        let why = sized.blocked().unwrap();
        assert_eq!(
            (why.reason, why.request, why.ahead),
            (AdmissionBlock::Backfill, 6, Some(70))
        );
        sized.withdraw_all();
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

    #[test]
    fn a_retry_sizes_the_request_with_the_peaks_at_the_gate() {
        const G: u64 = 1 << 30;
        let dir = tempfile::tempdir().unwrap();
        let available = Arc::new(Mutex::new(G));
        let ([a, b], _) = sharing_pools(dir.path(), &available, (G, 4 * G));
        for pool in [&a, &b] {
            let mut rules = pool.rules.write().unwrap();
            (rules.peak_runs, rules.margin, rules.least_margin) = (1, 0, 0);
        }
        let record = |n| {
            let mut run = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
            (run.peak_bytes, run.peak_at_us) = (Some(n * G), Some(n as i64));
            b.record("demo", &format!("run-{n}"), &run);
        };
        record(2);
        let waiting = a.build().client(|| {});
        assert!(waiting.admit(0, "demo", &step(""), 1).unwrap().is_none());
        let mut state = a.state.lock().unwrap();
        let ask = state.queue[0].ask.clone();
        assert_eq!(ask.minimum, 2 * G);
        *available.lock().unwrap() = 4 * G;
        record(8);
        assert!(
            waiting
                .request(&mut state, 0, ask, || Duration::ZERO, true)
                .is_none()
        );
        assert_eq!(state.queue[0].ask.minimum, 8 * G);
        drop(state);
        *available.lock().unwrap() = 10 * G;
        assert_eq!(
            waiting
                .admit(0, "demo", &step(""), 1)
                .unwrap()
                .unwrap()
                .reserved,
            8 * G
        );
    }

    /// The peaks and the pool can change while a step waits and nobody tries it.
    #[test]
    fn small_steps_pass_a_step_that_waits_for_twice_its_bound_only() {
        const G: u64 = 1 << 30;
        let dir = tempfile::tempdir().unwrap();
        let available = Arc::new(Mutex::new(39 * G));
        let ([a, _], time) = sharing_pools(dir.path(), &available, (G, 4 * G));
        a.rules.write().unwrap().total = 40 * G;
        let waiting = a.build().client(|| {});
        let small = a.build().client(|| {});
        let first = small.take(G, false).unwrap();
        assert!(waiting.admit(0, "demo", &step(""), 1).unwrap().is_none());
        let second = small.take(G, false).expect("it may pass for a while");
        drop(first);
        time(239);
        let third = small.take(G, false).expect("a small one still passes");
        drop(second);
        time(240);
        assert!(small.take(G, false).is_none(), "the pool must run empty");
        drop(third);
        assert!(waiting.admit(0, "demo", &step(""), 1).unwrap().is_some());
    }

    #[test]
    fn a_waiting_step_asks_by_the_peaks_and_the_pool_of_now() {
        const G: u64 = 1 << 30;
        let dir = tempfile::tempdir().unwrap();
        let available = Arc::new(Mutex::new(39 * G));
        let ([host, _], time) = sharing_pools(dir.path(), &available, (G, 4 * G));
        host.rules.write().unwrap().peak_runs = 1;
        let waiting = host.build().client(|| {});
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
        assert!(waiting.admit(0, "demo", &step(""), 1).unwrap().is_some());
    }

    #[test]
    fn a_peers_step_that_may_pass_is_first() {
        const G: u64 = 1 << 30;
        let dir = tempfile::tempdir().unwrap();
        let available = Arc::new(Mutex::new(0));
        let ([a, b], time) = sharing_pools(dir.path(), &available, (G, 4 * G));
        let (large, other) = (a.build().client(|| {}), b.build().client(|| {}));
        assert!(large.take(56 * G, true).is_none());
        let earlier = step("memory_per_job_mib=512\njobs=2");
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
            let mut run = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
            (run.peak_bytes, run.peak_at_us) = (Some(20), Some(1));
            host.record("demo", "20261222-100000-aaaaaa", &run);
            assert!(!host.share_peaks());
            std::fs::remove_dir(&file).unwrap();
            look(&host, &host.build().client(|| {}));
            let mut state = peer.state.lock().unwrap();
            state.peaks.sync();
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

    #[test]
    fn learning_from_records_preserves_live_held_peaks_and_recovers_from_unreadable_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(PEAKS);
        // Corrupt file at startup: admission still works and recovers once cleared.
        std::fs::write(&file, "{").unwrap();
        let host = shared_pool(dir.path());
        let id = "20261222-100000-aaaaaa";
        let build = json!({"id":id,"host":"h","repo":"demo","unit":"common","purpose":"gate",
            "ended_at":"20261222T100005Z","steps":[
                {"name":"compile","status":"pass","peak_bytes":90,"peak_at_us":1}]});
        let scope = super::super::peaks::scope(&build);
        let mut live = StepSummary::new("compile", StepStatus::Pass);
        (live.peak_bytes, live.held_bytes, live.peak_at_us) = (Some(90), Some(7), Some(1));
        host.record(&scope, id, &live);
        assert_eq!(
            host.state
                .lock()
                .unwrap()
                .peaks
                .highest(&scope, "compile", 10),
            Some(7)
        );
        assert!(!host.share_peaks());
        std::fs::remove_file(&file).unwrap();
        assert!(host.share_peaks());

        // A restart opens the shared file and must not clobber held_bytes with peak_bytes.
        let next = shared_pool(dir.path());
        next.learn(std::slice::from_ref(&build), "h");
        assert_eq!(
            next.state
                .lock()
                .unwrap()
                .peaks
                .highest(&scope, "compile", 10),
            Some(7)
        );
    }

    #[test]
    fn step_count_percent_scales_measured_peaks_and_keeps_extra_job_estimates_whole() {
        const G: u64 = 1 << 30;
        const M: u64 = 1 << 20;
        let host = Host::new(48 * G, 32, true);
        host.adjust(&crate::config::Builder {
            step_reserve_gib: Some(0),
            step_count_percent: Some(50),
            ..Default::default()
        })
        .unwrap();
        let work = step("jobs=16\nmemory_per_job_mib=1024\njob_budget_mib=16384");
        let record = |id: &str, at: i64, jobs: usize, peak: u64| {
            let mut s = StepSummary::new("compile", StepStatus::Pass);
            (s.peak_bytes, s.jobs, s.peak_at_us) = (Some(peak), Some(jobs), Some(at));
            host.record("demo", id, &s);
        };
        // Run 1: 14 GiB @ 16 jobs -> padded 15.4 GiB; scaled 50% = 7.7 GiB + 0 extra.
        // Run 2: 2 GiB @ 8 jobs -> padded 2 GiB + 256 MiB = 2304 MiB;
        //   scaled 50% = 1152 MiB + 8 * 1024 MiB = 9344 MiB (wins only when scaled before adding extra jobs).
        record("run-1", 1, 16, 14 * G);
        record("run-2", 2, 8, 2 * G);
        let grant = host
            .build()
            .client(|| {})
            .admit(0, "demo", &work, 1)
            .unwrap()
            .unwrap();
        assert_eq!(grant.reserved, (1152 + 8 * 1024) * M);
    }

    #[test]
    fn learning_merges_missing_hub_runs_without_clobbering_live_held_peaks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(PEAKS);
        let build = |id: &str, purpose: &str, at: i64, peak: u64| {
            json!({"id":id,"host":"h","repo":"demo","unit":"common","purpose":purpose,
                "ended_at":"20261222T100005Z","steps":[
                    {"name":"compile","status":"pass","peak_bytes":peak,"peak_at_us":at}]})
        };
        let ready = super::super::peaks::scope(&build("r", "ready", 1, 1));
        let iterate = super::super::peaks::scope(&build("r", "iterate", 1, 1));

        let outgoing = shared_pool(dir.path());
        let mut live = StepSummary::new("compile", StepStatus::Pass);
        (live.peak_bytes, live.held_bytes, live.peak_at_us) = (Some(90), Some(7), Some(2));
        outgoing.record(&ready, "run-2", &live);

        // Next process opens before outgoing writes run-4, then calls learn.
        let next = shared_pool(dir.path());
        (live.peak_bytes, live.held_bytes, live.peak_at_us) = (Some(120), Some(8), Some(4));
        outgoing.record(&ready, "run-4", &live);

        let history = [
            build("run-1", "ready", 1, 50),
            build("run-2", "ready", 2, 90),
            build("run-3", "gate", 3, 40),
            build("run-4", "ready", 4, 120),
        ];
        next.learn(&history, "h");
        let state = next.state.lock().unwrap();
        // run-4 kept live held_bytes=8, run-2 kept live held_bytes=7, run-1 learned 50.
        assert_eq!(state.peaks.highest(&ready, "compile", 1), Some(8));
        assert_eq!(state.peaks.highest(&ready, "compile", 2), Some(8));
        assert_eq!(state.peaks.highest(&ready, "compile", 3), Some(50));
        // Cross-purpose fallback sees gate's run-3 (40) beside ready's run-4 (8).
        assert_eq!(state.peaks.highest(&iterate, "compile", 2), Some(40));
        drop(state);

        // When disk is unreadable at startup, learn must not queue hub peak_bytes into pending.
        let broken_dir = tempfile::tempdir().unwrap();
        let broken_file = broken_dir.path().join(PEAKS);
        std::fs::write(&broken_file, "{").unwrap();
        let offline = shared_pool(broken_dir.path());
        offline.learn(&[build("run-2", "ready", 2, 90)], "h");
        assert!(!offline.state.lock().unwrap().peaks.unshared());
        std::fs::copy(&file, &broken_file).unwrap();
        let mut state = offline.state.lock().unwrap();
        assert!(state.peaks.sync());
        assert_eq!(state.peaks.highest(&ready, "compile", 1), Some(8));
    }

    #[test]
    fn a_corrupt_peaks_file_after_startup_keeps_earlier_in_memory_peaks_on_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(PEAKS);
        let host = shared_pool(dir.path());
        let record = |id: &str, at: i64, peak: u64| {
            let mut s = StepSummary::new("compile", StepStatus::Pass);
            (s.peak_bytes, s.peak_at_us) = (Some(peak), Some(at));
            host.record("demo", id, &s);
        };
        record("run-1", 1, 22);
        // Corrupt the shared file after startup.
        std::fs::write(&file, "{").unwrap();
        record("run-2", 2, 7);
        record("run-3", 3, 5);
        assert_eq!(
            host.state
                .lock()
                .unwrap()
                .peaks
                .highest("demo", "compile", 10),
            Some(22)
        );
        assert!(!host.share_peaks());
        // Once the corrupt file is removed, recovery writes BOTH earlier and new peaks.
        std::fs::remove_file(&file).unwrap();
        assert!(host.share_peaks());
        let peer = shared_pool(dir.path());
        let state = peer.state.lock().unwrap();
        assert_eq!(state.peaks.highest("demo", "compile", 10), Some(22));
        assert_eq!(state.peaks.highest("demo", "compile", 2), Some(7));
        assert_eq!(state.peaks.highest("demo", "compile", 1), Some(5));
    }

    #[test]
    fn set_kept_and_sync_keep_in_memory_peaks_when_file_is_removed_after_a_record() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(PEAKS);
        let host = shared_pool(dir.path());
        let mut s = StepSummary::new("compile", StepStatus::Pass);
        (s.peak_bytes, s.peak_at_us) = (Some(22), Some(1));
        host.record("demo", "run-1", &s);
        // Deleting the file right after record (while seen is None) + changing kept must not wipe memory.
        std::fs::remove_file(&file).unwrap();
        host.adjust(&crate::config::Builder {
            step_reserve_gib: Some(0),
            step_peaks_kept: Some(70),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            host.state
                .lock()
                .unwrap()
                .peaks
                .highest("demo", "compile", 10),
            Some(22)
        );
        // Corrupt -> set_kept -> delete -> sync must also keep earlier in-memory peaks.
        std::fs::write(&file, "{").unwrap();
        host.adjust(&crate::config::Builder {
            step_reserve_gib: Some(0),
            step_peaks_kept: Some(60),
            ..Default::default()
        })
        .unwrap();
        std::fs::remove_file(&file).unwrap();
        let mut state = host.state.lock().unwrap();
        assert!(state.peaks.sync());
        assert_eq!(state.peaks.highest("demo", "compile", 10), Some(22));
    }

    #[test]
    fn offline_learn_after_attached_startup_never_shadows_live_peaks_or_sticks_after_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(PEAKS);
        let build = |id: &str, unit: &str, at: i64, peak: u64| {
            json!({"id":id,"host":"h","repo":"demo","unit":unit,"purpose":"ready",
                "ended_at":"20261222T100005Z","steps":[
                    {"name":"compile","status":"pass","peak_bytes":peak,"peak_at_us":at}]})
        };
        let known_scope = super::super::peaks::scope(&build("r", "known", 1, 1));
        let other_scope = super::super::peaks::scope(&build("r", "other", 1, 1));

        let seed = shared_pool(dir.path());
        let mut live = StepSummary::new("compile", StepStatus::Pass);
        (live.peak_bytes, live.held_bytes, live.peak_at_us) = (Some(90), Some(7), Some(1));
        seed.record(&known_scope, "run-1", &live);

        // Next process opens valid file (attached == true), then file becomes corrupt before learn.
        let host = shared_pool(dir.path());
        let saved = std::fs::read(&file).unwrap();
        std::fs::write(&file, "{").unwrap();
        host.learn(
            &[
                build("run-1", "known", 1, 90),
                build("run-2", "other", 2, 40),
            ],
            "h",
        );
        // Live held_bytes=7 is not shadowed by hub peak_bytes=90; unmeasured key gets offline 40.
        {
            let state = host.state.lock().unwrap();
            assert_eq!(state.peaks.highest(&known_scope, "compile", 10), Some(7));
            assert_eq!(state.peaks.highest(&other_scope, "compile", 10), Some(40));
        }
        // Once the file recovers and sync runs, fallback is cleared and does not stick forever.
        std::fs::write(&file, saved).unwrap();
        assert!(host.state.lock().unwrap().peaks.sync());
        (live.peak_bytes, live.held_bytes, live.peak_at_us) = (Some(5), Some(5), Some(3));
        host.record(&other_scope, "run-3", &live);
        assert_eq!(
            host.state
                .lock()
                .unwrap()
                .peaks
                .highest(&other_scope, "compile", 1),
            Some(5)
        );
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
                    bytes: *available.lock().unwrap(),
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

    #[test]
    fn small_gate_steps_share_the_passed_byte_limit_across_pools() {
        let dir = tempfile::tempdir().unwrap();
        let free = Arc::new(Mutex::new(10));
        let ([a, b], at) = sharing_pools(dir.path(), &free, (5, 8));
        let left = a.build().of("gate").client(|| {});
        let right = b.build().of("gate").client(|| {});
        assert!(left.take(70, true).is_none());
        assert!(right.take(70, true).is_none());
        at(120);
        let _pass = left.take(5, false).unwrap();
        assert!(right.take(4, false).is_none());
        assert!(right.take(3, false).is_some());
    }

    // #6308, review 15043. The legacy reader must never see a successor's
    // waiter, even when its own Ready and gate have both passed the bound.
    #[test]
    fn a_successor_gate_can_start_while_outgoing_ready_and_gate_steps_wait() {
        let dir = tempfile::tempdir().unwrap();
        let free = Arc::new(Mutex::new(0));
        let ([old, new], at) = sharing_pools(dir.path(), &free, (0, 0));
        let ready = old.build().of("ready").client(|| {});
        let gate = old.build().of("gate").client(|| {});
        let next = new.build().of("gate").client(|| {});
        let work = step("jobs=8\nmemory_per_job_mib=1024");
        let ask = |c: &Client| c.admit(0, "demo", &work, 1).unwrap();
        at(1);
        assert!(ask(&ready).is_none());
        at(2);
        assert!(ask(&gate).is_none());
        at(3);
        assert!(ask(&next).is_none());
        let path = &new.ledger.as_ref().unwrap().path;
        assert!(!sidecar(path, "wait").exists());
        at(125);
        *free.lock().unwrap() = 8 << 30;
        let first = ask(&next).expect("the successor gate has 8 GiB free");
        assert!(ask(&gate).is_none());
        assert!(ask(&ready).is_none());
        drop(first);
        assert!(ask(&ready).is_none());
        let second = ask(&gate).unwrap();
        assert!(ask(&ready).is_none());
        drop(second);
        assert!(ask(&ready).is_some());
    }

    #[test]
    fn only_local_gates_reorder_an_aged_ordinary_waiter() {
        for (peer, ordinary_first) in [(false, true), (true, false), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let available = Arc::new(Mutex::new(0));
            let ([a, b], at) = sharing_pools(dir.path(), &available, (0, 0));
            let ordinary = a.build().of("ready").client(|| {});
            let gate = if peer { &b } else { &a }.build().of("gate").client(|| {});
            let work = step("jobs=1\nmemory_per_job_mib=1024");
            let run = |client: &Client| client.admit(0, "demo", &work, 1).unwrap();
            assert!(run(&ordinary).is_none());
            at(241);
            assert!(run(&gate).is_none());
            *available.lock().unwrap() = 1 << 30;
            if peer && ordinary_first {
                let grant = run(&ordinary).unwrap();
                assert!(run(&gate).is_none());
                drop(grant);
                assert!(run(&gate).is_some());
                continue;
            }
            if ordinary_first {
                assert!(run(&ordinary).is_none());
            }
            let grant = run(&gate).unwrap();
            assert!(run(&ordinary).is_none());
            drop(grant);
            assert!(run(&ordinary).is_some());
        }
    }

    #[test]
    fn a_waiting_main_yields_to_a_later_hand_in() {
        let dir = tempfile::tempdir().unwrap();
        let free = Arc::new(Mutex::new(0));
        let ([_, host], at) = sharing_pools(dir.path(), &free, (0, 0));
        let main = host.build().of("main").for_run("main").client(|| {});
        let ready = host.build().of("ready").for_run("ready").client(|| {});
        let work = step("jobs=8\nmemory_per_job_mib=1024");
        let ask = |c: &Client| c.admit(0, "demo", &work, 1).unwrap();
        at(1);
        assert!(ask(&main).is_none());
        at(122);
        assert!(ask(&ready).is_none());
        *free.lock().unwrap() = 8 << 30;
        assert!(ask(&main).is_none());
        assert!(ask(&ready).is_some());
        assert!(ask(&main).is_some());
    }

    /// hgl-ai#8247: what waits at a full pool starts in the order of the line of builds.
    #[test]
    fn steps_wait_in_the_order_of_the_line_of_builds() {
        let now = crate::parse_stamp("20261218T163500Z").unwrap();
        let ready_first = json!({"queue_order":{"a":["ready","gate","artifact","iterate"]}});
        let none = json!({"queue_order":{"a":[]}});
        let ranked = |class: &str, priority, minutes| Rank {
            priority,
            asked: Some(now - chrono::Duration::minutes(minutes)),
            ..rank::of(class)
        };
        let line = || {
            [
                ("iterate", ranked("iterate", false, 0)),
                ("aged", ranked("iterate", false, 60)),
                ("ready", ranked("ready", false, 59)),
                ("priority", ranked("ready", true, 0)),
                ("gate", ranked("gate", false, 0)),
            ]
        };
        for (section, expected) in [
            (json!({}), ["aged", "gate", "priority", "ready", "iterate"]),
            (
                ready_first,
                ["aged", "priority", "ready", "gate", "iterate"],
            ),
            (none, ["gate", "iterate", "aged", "ready", "priority"]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let free = Arc::new(Mutex::new(0));
            let ([_, host], at) = sharing_pools(dir.path(), &free, (0, 0));
            host.set_order(Order::read(&section, "a").unwrap());
            host.set_wall(|| Arc::new(ScriptedClock::new(now)));
            let work = step("jobs=8\nmemory_per_job_mib=1024");
            let ask = |c: &Client| c.admit(0, "demo", &work, 1).unwrap();
            let mut waiting: Vec<_> = line()
                .map(|(name, rank)| (name, host.build().ranked(rank, name).for_run(name)))
                .map(|(name, build)| (name, build.client(|| {})))
                .into();
            at(1);
            for (_, client) in &waiting {
                assert!(ask(client).is_none());
            }
            *free.lock().unwrap() = 8 << 30;
            for next in expected {
                let mut granted = Vec::new();
                for (name, client) in &waiting {
                    granted.extend(ask(client).map(|permit| (*name, permit)));
                }
                let names: Vec<_> = granted.iter().map(|(name, _)| *name).collect();
                assert_eq!(names, [next], "{section}");
                waiting.retain(|(name, _)| *name != next);
            }
        }
    }

    #[test]
    fn a_step_goes_to_the_repository_with_fewer_running_gates() {
        let dir = tempfile::tempdir().unwrap();
        let free = Arc::new(Mutex::new(0));
        let ([_, host], at) = sharing_pools(dir.path(), &free, (0, 0));
        let gate = |run: &str, repo: &str| {
            let build = host.build().ranked(rank::of("gate"), repo);
            build.for_run(run).client(|| {})
        };
        // The second gate of `a` runs here without a step that waits.
        let (first, second) = (gate("1", "a"), gate("2", "a"));
        let other = gate("3", "b");
        let work = step("jobs=8\nmemory_per_job_mib=1024");
        let ask = |c: &Client| c.admit(0, "demo", &work, 1).unwrap();
        at(1);
        assert!(ask(&first).is_none());
        assert!(ask(&other).is_none());
        *free.lock().unwrap() = 8 << 30;
        assert!(ask(&first).is_none());
        // With one gate each, the order of arrival counts.
        drop(second);
        assert!(ask(&other).is_none());
        assert!(ask(&first).is_some());
    }

    /// Two builds that are alike, of which the one asked first came here last.
    #[test]
    fn the_steps_of_the_earlier_ask_go_first_whatever_came_first() {
        let now = crate::parse_stamp("20261218T163500Z").unwrap();
        for (section, older_first) in [(json!({}), true), (json!({"queue_order":{"a":[]}}), false)]
        {
            let dir = tempfile::tempdir().unwrap();
            let free = Arc::new(Mutex::new(0));
            let ([_, host], at) = sharing_pools(dir.path(), &free, (0, 0));
            host.set_order(Order::read(&section, "a").unwrap());
            host.set_wall(|| Arc::new(ScriptedClock::new(now)));
            let gate = |run: &str, seconds| {
                let rank = Rank {
                    asked: Some(now - chrono::Duration::seconds(seconds)),
                    ..rank::of("gate")
                };
                host.build().ranked(rank, run).for_run(run).client(|| {})
            };
            let (newer, older) = (gate("newer", 10), gate("older", 40));
            let work = step("jobs=8\nmemory_per_job_mib=1024");
            let ask = |c: &Client| c.admit(0, "demo", &work, 1).unwrap();
            at(1);
            assert!(ask(&newer).is_none());
            at(2);
            assert!(ask(&older).is_none());
            *free.lock().unwrap() = 8 << 30;
            let (first, second) = match older_first {
                true => (&older, &newer),
                false => (&newer, &older),
            };
            assert!(ask(second).is_none(), "{section}");
            assert!(ask(first).is_some(), "{section}");
        }
    }

    #[test]
    fn a_small_gate_passes_a_ready_only_while_that_cannot_run() {
        let host = Host::new(100, 8, true);
        let ready_first = json!({"queue_order":{"a":["ready","gate","artifact","iterate"]}});
        host.set_order(Order::read(&ready_first, "a").unwrap());
        let busy = host.build().client(|| {}).take(60, false).unwrap();
        let ready = host.build().of("ready").client(|| {});
        let gate = host.build().of("gate").client(|| {});
        let small = || {
            let ask = Ask {
                small: true,
                ..5.into()
            };
            let mut state = host.state.lock().unwrap();
            gate.request(&mut state, 0, ask, || Duration::ZERO, true)
        };
        assert!(ready.take(70, true).is_none());
        assert!(small().is_some());
        drop(busy);
        assert!(small().is_none());
        assert!(ready.take(70, true).is_some());
        assert!(small().is_some());
    }

    /// An idle pool with too little free for the estimate of a whole-pool step.
    #[test]
    fn a_step_that_the_idle_minimum_holds_back_is_passed_by_one_that_fits() {
        const G: u64 = 1 << 30;
        let host = measured_pool(16 * G, Arc::new(Mutex::new(4 * G)), None);
        let ready_first = json!({"queue_order":{"a":["ready","gate","artifact","iterate"]}});
        host.set_order(Order::read(&ready_first, "a").unwrap());
        let ready = host.build().of("ready").client(|| {});
        let gate = host.build().of("gate").client(|| {});
        let whole = step("jobs=16\nmemory_per_job_mib=1024");
        assert!(ready.admit(0, "demo", &whole, 1).unwrap().is_none());
        let one = step("jobs=1\nmemory_per_job_mib=1024");
        assert!(gate.admit(0, "demo", &one, 1).unwrap().is_some());
    }

    /// Only a gate holds back what would fit, until the backfill window expires.
    #[test]
    fn a_step_passes_an_earlier_class_that_does_not_fit_but_no_gate() {
        for (class, passes) in [("ready", true), ("gate", false)] {
            let dir = tempfile::tempdir().unwrap();
            let free = Arc::new(Mutex::new(8 << 30));
            let ([_, host], at) = sharing_pools(dir.path(), &free, (0, 0));
            let large = host.build().of(class).client(|| {});
            let small = host.build().of("iterate").client(|| {});
            let ask = |c: &Client, jobs| {
                let work = step(&format!("jobs={jobs}\nmemory_per_job_mib=1024"));
                c.admit(0, "demo", &work, 1).unwrap().is_some()
            };
            at(1);
            assert!(!ask(&large, 12));
            assert_eq!(ask(&small, 1), passes, "{class}");
            at(600);
            assert!(!ask(&small, 1), "{class}");
        }
    }

    #[test]
    fn a_gate_attachment_promotes_queued_and_future_steps_until_it_leaves() {
        let dir = tempfile::tempdir().unwrap();
        let free = Arc::new(Mutex::new(0));
        let ([_, b], at) = sharing_pools(dir.path(), &free, (0, 0));
        let first = b.build().of("ready").client(|| {});
        let ready = b.build().of("ready").for_run("ready");
        let leader = ready.client(|| {});
        let work = step("jobs=8\nmemory_per_job_mib=1024");
        let ask = |c: &Client| c.admit(0, "demo", &work, 1).unwrap();
        at(1);
        assert!(ask(&first).is_none());
        at(122);
        assert!(ask(&leader).is_none());
        b.gate_attached("ready", true);
        *free.lock().unwrap() = 8 << 30;
        assert!(ask(&first).is_none());
        assert!(ask(&leader).is_some());
        assert!(ask(&ready.client(|| {})).is_some());
        b.gate_attached("ready", false);
        assert!(ask(&leader).is_none());
        assert!(ask(&first).is_some());
    }

    /// hgl-ai#6634: the running step is not launched again.
    #[test]
    fn a_build_has_the_weight_of_a_gate_while_one_is_attached() {
        const START: &str = "app-builder_1.slice";
        let host = Host::new(100, 8, true);
        let start = |run: &str, purpose: &str| {
            let build = host.build().of(purpose).for_run(run);
            build.client(|| {}).take(1, false).unwrap()
        };
        // Each weight in the order of the slices, the start's own last.
        let weights = || host.weights.within(START).into_values().collect::<Vec<_>>();
        assert_eq!(weights(), [100]);
        let build = start("ready", "ready");
        let other = start("other", "artifact");
        assert_eq!(weights(), [100, 100, 200]);
        host.gate_attached("ready", true);
        assert_eq!(weights(), [400, 100, 500]);
        host.gate_attached("ready", false);
        assert_eq!(weights(), [100, 100, 200]);
        let gate = start("landing", "gate");
        assert_eq!(weights(), [100, 100, 400, 600]);
        // A changed setting counts for what runs.
        let cfg = crate::config::Builder {
            build_cpu_weight: Some(50),
            gate_cpu_weight: Some(1000),
            step_reserve_gib: Some(0),
            ..Default::default()
        };
        host.adjust(&cfg).unwrap();
        assert_eq!(weights(), [50, 50, 1000, 1100]);
        drop(gate);
        assert_eq!(weights(), [50, 50, 100]);
        drop((build, other));
        assert_eq!(weights(), [50]);
    }

    #[test]
    fn a_successor_attachment_leaves_the_outgoing_order_alone() {
        let dir = tempfile::tempdir().unwrap();
        let free = Arc::new(Mutex::new(0));
        let ([old, new], at) = sharing_pools(dir.path(), &free, (0, 0));
        let first = old.build().of("ready").client(|| {});
        let ready = old.build().of("ready").for_run("ready");
        let leader = ready.client(|| {});
        let other = new.build().client(|| {});
        let work = step("jobs=8\nmemory_per_job_mib=1024");
        let ask = |c: &Client| c.admit(0, "demo", &work, 1).unwrap();
        at(1);
        assert!(ask(&first).is_none());
        at(2);
        assert!(ask(&leader).is_none());
        new.gate_attached("ready", true);
        at(250);
        *free.lock().unwrap() = 8 << 30;
        assert!(ask(&leader).is_none());
        assert!(ask(&other).is_none());
        assert!(ask(&first).is_some());
        assert!(ask(&leader).is_some());
        new.gate_attached("ready", false);
        assert!(ask(&other).is_some());
    }

    fn small_retry(host: &Arc<Host>) -> bool {
        let mut run = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
        (run.peak_bytes, run.peak_at_us) = (Some(512 << 20), Some(1));
        host.record("small", "previous", &run);
        host.build()
            .client(|| {})
            .admit(0, "small", &step("jobs=1"), 1)
            .unwrap()
            .is_some()
    }

    #[test]
    fn a_small_retry_uses_the_gate_owners_idle_requirement() {
        for (owner, peer, reserve, outgoing) in [
            (50, 75, 4, false),
            (75, 50, 4, false),
            (50, 25, 8, false),
            (50, 75, 4, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let available = Arc::new(Mutex::new(0u64));
            let pool = |percent, keep| {
                let available = available.clone();
                let sample = move || {
                    Ok(Capacity {
                        bytes: available.lock().unwrap().saturating_sub(keep),
                    })
                };
                let ledger = Some(Ledger::open(dir.path()).unwrap());
                let mut host = Host::with_ledger(16 << 30, sample, true, ledger);
                let rules = rules_of(&mut host);
                rules.idle_min_percent = percent;
                rules.small = 1 << 30;
                host
            };
            let (a, b) = if outgoing {
                let old = pool(peer, reserve << 30);
                (pool(owner, 4 << 30), old)
            } else {
                (pool(owner, 4 << 30), pool(peer, reserve << 30))
            };
            let gate = a.build().of("gate").client(|| {});
            let work = step("jobs=16\nmemory_per_job_mib=1024");
            let ask = || gate.admit(0, "demo", &work, 1).unwrap();
            assert!(ask().is_none());
            *available.lock().unwrap() = 12 << 30;
            assert_eq!(small_retry(&b), outgoing);
            assert_eq!(ask().is_some(), owner == 50);
        }
    }

    #[test]
    fn the_owner_refreshes_a_gate_as_small_while_the_successor_waits() {
        let dir = tempfile::tempdir().unwrap();
        let free = Arc::new(Mutex::new(0));
        let ([a, b], _) = sharing_pools(dir.path(), &free, (1 << 30, 0));
        a.rules.write().unwrap().peak_runs = 1;
        let record = |id: &str, peak, time| {
            let mut s = crate::build::StepSummary::new("compile", crate::build::StepStatus::Pass);
            (s.peak_bytes, s.peak_at_us) = (Some(peak), Some(time));
            b.record("demo", id, &s);
        };
        record("large", 8 << 30, 1);
        let gate = a.build().of("gate").client(|| {});
        let ask = || gate.admit(0, "demo", &step(""), 1).unwrap();
        assert!(ask().is_none());
        assert!(!small_retry(&b));
        record("small", 512 << 20, 2);
        assert!(!small_retry(&b));
        assert!(ask().is_some());
        assert!(small_retry(&b));
        b.rules.write().unwrap().small = 0;
        assert!(!small_retry(&b));
    }

    #[test]
    fn idle_memory_recovery_inside_the_last_second_starts_the_step() {
        const G: u64 = 1 << 30;
        let free = Arc::new(Mutex::new(14 * G));
        let mut host = measured_pool(16 * G, free.clone(), None);
        let end = host.rules().idle_wait.as_secs() * 1000;
        let ticks = Arc::new(AtomicU64::new(0));
        let read = ticks.clone();
        let pool = Arc::get_mut(&mut host).unwrap();
        pool.cache_readings = true;
        pool.clock = Some(Box::new(move |_| {
            Duration::from_millis(read.load(Ordering::SeqCst))
        }));
        let client = host.build().client(|| {});
        let work = step("jobs=15\nmemory_per_job_mib=1024");
        let ask = || client.admit(0, "demo", &work, 1).unwrap();
        assert!(ask().is_none());
        ticks.store(end - 500, Ordering::SeqCst);
        assert!(ask().is_none());
        ticks.store(end, Ordering::SeqCst);
        *free.lock().unwrap() = 16 * G;
        assert_eq!(ask().unwrap().jobs, 15);
    }

    #[test]
    fn only_ordinary_successors_yield_regardless_of_arrival_order() {
        for (class, old_queued_first, old_retries_first) in [
            ("gate", true, false),
            ("gate", true, true),
            ("gate", false, false),
            ("ready", false, false),
            ("ready", true, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let free = Arc::new(Mutex::new(0));
            let ([a, b], at) = sharing_pools(dir.path(), &free, (0, 0));
            let old = a.build().of(class).client(|| {});
            let new = b.build().of(class).client(|| {});
            let work = step("jobs=8\nmemory_per_job_mib=1024");
            let ask = |c: &Client| c.admit(0, "demo", &work, 1).unwrap();
            at(1);
            assert!(ask(if old_queued_first { &old } else { &new }).is_none());
            at(2);
            assert!(ask(if old_queued_first { &new } else { &old }).is_none());
            at(if class == "gate" { 3 } else { 250 });
            *free.lock().unwrap() = 8 << 30;
            if class != "gate" {
                assert!(ask(&new).is_none());
            }
            let (first, second) = if class != "gate" || old_retries_first {
                (&old, &new)
            } else {
                (&new, &old)
            };
            let held = ask(first).unwrap();
            assert!(ask(second).is_none());
            drop(held);
            assert!(ask(second).is_some());
        }
    }

    #[test]
    fn a_small_step_yields_to_any_outgoing_waiter_and_to_a_runnable_local_gate() {
        let dir = tempfile::tempdir().unwrap();
        let free = Arc::new(Mutex::new(0));
        let ([a, b], _) = sharing_pools(dir.path(), &free, (1 << 30, 0));
        let gate = a.build().of("gate").client(|| {});
        let work = step("jobs=16\nmemory_per_job_mib=1024");
        assert!(gate.admit(0, "demo", &work, 1).unwrap().is_none());
        assert!(small_retry(&a));
        assert!(!small_retry(&b));
        *free.lock().unwrap() = 16 << 30;
        assert!(!small_retry(&a));
        assert!(!small_retry(&b));
        assert!(gate.admit(0, "demo", &work, 1).unwrap().is_some());
        assert!(small_retry(&b));
    }

    #[test]
    fn waiting_checks_share_the_bracket_but_a_start_rechecks_both_sides() {
        let available = Arc::new(Mutex::new(100));
        let mut host = measured_pool(100, available.clone(), None);
        let at = host.script_clock();
        let calls = Arc::new(AtomicUsize::new(0));
        let passes = calls.clone();
        let pool = Arc::get_mut(&mut host).unwrap();
        pool.cache_readings = true;
        pool.rss = Box::new(move |steps| {
            if !steps.is_empty() {
                passes.fetch_add(1, Ordering::SeqCst);
            }
            steps.iter().map(|(nonce, t)| resident(nonce, *t)).collect()
        });
        let owner = host.build().client(|| {});
        let running = owner.take(30, false).unwrap();
        running
            .registration()
            .record_start(Some("work".into()), Duration::ZERO);
        at(1);
        set_resident("work", 20);
        *available.lock().unwrap() = 32;
        let fits = |bytes| owner.take(bytes, false).is_some();
        for _ in 0..80 {
            assert!(!fits(23));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // The cached 22 bytes cannot be granted after the step releases
        // 20 and another process takes them.
        set_resident("work", 0);
        assert!(!fits(22));
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        assert!(!fits(3));
        assert!(fits(2));
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        at(2);
        set_resident("work", 90);
        *available.lock().unwrap() = 100;
        assert!(!fits(11));
        assert_eq!(calls.load(Ordering::SeqCst), 8);
        assert!(fits(10));
    }

    /// A pool of `gib` that `adjust` can change, on a host of 64 GiB.
    fn adjustable(gib: u32, ledger: Option<Ledger>) -> (Arc<Host>, crate::config::Builder) {
        let cfg = crate::config::Builder {
            step_pool_gib: Some(gib),
            step_reserve_gib: Some(0),
            ..Default::default()
        };
        let sample = |rules: &Rules| Ok(Capacity { bytes: rules.total });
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
    fn a_profile_grant_blocks_a_second_full_request_across_handover() {
        let dir = tempfile::tempdir().unwrap();
        let pool = || {
            let mut pool = Host::with_ledger(
                6 << 30,
                || Ok(Capacity { bytes: 6 << 30 }),
                false,
                Some(Ledger::open(dir.path()).unwrap()),
            );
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

    #[test]
    fn a_whole_pool_job_estimate_runs_exclusively_with_idle_linux_overhead() {
        const G: u64 = 1 << 30;
        let host = measured_pool(16 * G, Arc::new(Mutex::new(15 * G)), None);
        let (a, b) = (host.build().client(|| {}), host.build().client(|| {}));
        let full = step("jobs=16\nmemory_per_job_mib=1024");
        let held = b.take(G, false).unwrap();
        assert!(a.admit(0, "demo", &full, 1).unwrap().is_none());
        drop(held);
        host.rules.write().unwrap().idle_min_percent = 100;
        assert!(a.admit(0, "demo", &full, 1).unwrap().is_none());
        host.rules.write().unwrap().idle_min_percent = 90;
        let grant = a.admit(0, "demo", &full, 1).unwrap().unwrap();
        assert_eq!((grant.jobs, grant.reserved), (16, 16 * G));
        assert!(b.take(G, false).is_none());
    }

    #[test]
    fn an_idle_memory_shortfall_releases_the_fifo_across_handover() {
        const G: u64 = 1 << 30;
        let dir = tempfile::tempdir().unwrap();
        let free = Arc::new(Mutex::new(14 * G));
        let pool = || {
            measured_pool(
                16 * G,
                free.clone(),
                Some(Ledger::open(dir.path()).unwrap()),
            )
        };
        let (mut a, mut b) = (pool(), pool());
        let at = a.script_clock();
        let later = b.script_clock();
        let head = a.build().client(|| {});
        let next = b.build().client(|| {});
        let large = step("jobs=15\nmemory_per_job_mib=1024");
        let small = step("jobs=1\nmemory_per_job_mib=1024");
        let bound = a.rules().idle_wait.as_secs();
        let held = next.take(G, false).unwrap();
        assert!(head.admit(0, "demo", &large, 1).unwrap().is_none());
        at(bound);
        drop(held);
        assert!(head.admit(0, "demo", &large, 1).unwrap().is_none());
        later(bound + 1);
        assert!(next.admit(0, "demo", &small, 1).unwrap().is_none());
        at(2 * bound - 1);
        assert!(head.admit(0, "demo", &large, 1).unwrap().is_none());
        at(2 * bound);
        let Err(HostError::Failed(why)) = head.admit(0, "demo", &large, 1) else {
            panic!("idle memory shortfall must end the request");
        };
        assert!(why.contains("idle pool"), "{why}");
        assert_eq!(next.admit(0, "demo", &small, 1).unwrap().unwrap().jobs, 1);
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
        assert_eq!(client.blocked().unwrap().jobs, Some(8));
        assert!(host.state.lock().unwrap().running.is_empty());
        free.store(8 * G, Ordering::SeqCst);
        let grant = client.admit(0, "demo", &work, 1).unwrap().unwrap();
        assert_eq!((grant.jobs, grant.reserved), (8, 8 * G));
    }

    #[test]
    fn a_dispatch_from_before_a_changed_width_is_checked_again() {
        let (host, mut cfg) = adjustable(48, None);
        let client = host.build().client(|| {});
        let step = step("memory_per_job_mib=1024\njob_budget_mib=4096");
        let width = client.width();
        cfg.step_max_parallel = Some(1);
        host.adjust(&cfg).unwrap();
        let ask = |width| client.admit_ready(0, "demo", &step, width).unwrap();
        assert!(matches!(ask(width), Admission::Retry));
        assert!(matches!(ask(1), Admission::Start(_)));
    }

    #[test]
    fn an_estimated_session_step_can_use_a_pool_smaller_than_its_limit() {
        let mut step = step("jobs=7\nmemory_per_job_mib=2816\njob_budget_mib=21504");
        step.memcap_gb = Some(28);
        for profiles in [false, true] {
            let mut host = Host::new(24 << 30, 32, false);
            let pool = Arc::get_mut(&mut host).unwrap();
            pool.session = true;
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
        let ledger = outgoing.ledger.as_ref().unwrap();
        std::fs::write(details(&ledger.path), b"[").unwrap();
        let json = dir.path().join("records").join(format!("{nonce}.json"));
        let saved = std::fs::read(&json).unwrap();
        std::fs::write(&json, b"{").unwrap();

        let err = incoming.repair().unwrap_err();
        assert!(err.to_string().contains("InvalidData"));
        assert!(incoming.fence.get().is_none());
        assert!(peer.take(1, false).is_none());

        // A readable profile of a process with no ledger is one of a builder that is
        // gone: it pauses the pool too, and the unreadable one is still named.
        let uncovered = records
            .create(Record {
                nonce: "abcdef0123456789abcdef0123456789".into(),
                owner: std::process::id() + 1,
                ..record.record().clone()
            })
            .unwrap();
        let mut verifier = shared_pool(dir.path());
        Arc::get_mut(&mut verifier).unwrap().records = Some(records.clone());
        let err = verifier.repair().unwrap_err();
        assert!(err.to_string().contains("InvalidData"));
        assert!(verifier.fence.get().is_none());
        uncovered.remove().unwrap();

        std::fs::write(&json, saved).unwrap();
        incoming.repair().unwrap();
        assert!(peer.take(1, false).is_none());
        record.remove().unwrap();
        drop(permit);
        incoming.repair().unwrap();
        assert!(incoming.fence.get().is_none());
        assert!(peer.take(100, false).is_some());
    }

    /// hgl-ai#4955: a pool that ends removes its file without the gate.
    #[test]
    fn a_peer_whose_ledger_goes_after_the_list_is_not_a_living_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = Ledger::open(dir.path()).unwrap();
        let peer = dir.path().join(format!("{LEDGER_PREFIX}1.0"));
        let held = crate::lock::FileLock::try_lock(&peer).unwrap().unwrap();
        held.rewrite(&record(0)).unwrap();
        let look = |ledger: &Ledger| ledger.peers(&mut Vec::new(), false);
        assert!(look(&ledger).unwrap().living.contains(&1));
        ledger.listed = Some(Box::new(|path| std::fs::remove_file(path).unwrap()));
        assert!(look(&ledger).unwrap().living.is_empty());
        assert!(!peer.exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_uncovered_profile_fences_a_successor_only_while_its_builder_lives() {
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
        // The owner can use its balance. A successor must wait.
        assert!(old.take(40, false).is_some());
        assert!(new.take(1, false).is_none());
        let json = dir.path().join("records").join(format!("{nonce}.json"));
        let saved = std::fs::read(&json).unwrap();
        std::fs::write(&json, b"{").unwrap();
        let err = outgoing.repair().unwrap_err();
        let err = err.to_string();
        assert!(err.contains("InvalidData") && err.contains("Restore"));
        assert!(old.take(1, false).is_none());
        assert!(outgoing.fence.get().is_none());
        std::fs::write(&json, saved).unwrap();
        outgoing.repair().unwrap();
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
        let uncovered = record.record().clone();
        record.remove().unwrap();
        drop((held, old, outgoing));
        assert!(new.take(100, false).is_some());
        // Its builder is gone: nobody holds a ledger of that process. That a takeover has
        // the record's lock by now changes nothing.
        let gone = Record {
            owner: std::process::id() + 1,
            ..uncovered.clone()
        };
        drop(records.create(gone).unwrap());
        assert!(new.take(1, false).is_none());
        let recovering = records.dead().unwrap().pop().unwrap();
        assert!(new.take(1, false).is_none());
        incoming.repair().unwrap();
        assert!(incoming.fence.get().is_none());
        recovering.remove().unwrap();
        assert!(new.take(100, false).is_some());
        // One of a process that holds a ledger, which does not cover it.
        let living = records.create(uncovered).unwrap();
        assert!(new.take(1, false).is_none());
        assert!(incoming.fence.get().unwrap().contains("60 bytes"));
        living.remove().unwrap();
        assert!(pool().build().client(|| {}).take(100, false).is_some());
    }

    #[test]
    fn session_lanes_a_cold_step_falls_back_to_its_cap() {
        let mut host = Host::new(64 << 30, 32, false);
        Arc::get_mut(&mut host).unwrap().session = true;
        let a = host.build().client(|| {});
        let b = host.build().client(|| {});
        let held = a
            .admit(0, "demo", &step("jobs=8\nmemory_per_job_mib=512"), 1)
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

    /// A compiler that exits is hidden while its memory goes back, and it is no step's.
    #[test]
    fn an_exiting_process_has_detached_its_address_space() {
        let running = "Name:\tcc1plus\nState:\tR (running)\nVmRSS:\t  900 kB\nRssAnon:\t  800 kB\nThreads:\t1\n";
        assert!(holds_memory(running));
        let exits = "Name:\tcc1plus\nState:\tR (running)\nThreads:\t1\n";
        assert!(!holds_memory(exits));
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
                    Ok(Capacity { bytes: 32 })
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
        // Neither the request nor the release can write the waiter file.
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
                let gate = pool.build().of("gate").client(|| {});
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
        let (host, mut cfg) = adjustable(48, None);
        let (a, b) = (host.build().client(|| {}), host.build().client(|| {}));
        let work = step("jobs=12\nmemory_per_job_mib=128");
        let held = a.admit(0, "demo", &work, 1).unwrap().unwrap();
        cfg.jobs_by_step.insert("compile".into(), 4);
        host.adjust(&cfg).unwrap();
        cfg.jobs_by_step.insert("compile".into(), 0);
        assert!(host.adjust(&cfg).is_err());
        assert_eq!(host.figures().0["jobs_by_step"]["compile"], 4);
        let next = b.admit(0, "demo", &work, 1).unwrap().unwrap();
        assert_eq!((held.jobs, next.jobs), (12, 4));
    }

    #[test]
    fn queued_steps_are_resized_before_a_later_request_can_pass() {
        let (mut host, mut cfg) = adjustable(12, None);
        let time = host.script_clock();
        hgl_ai_kit::testing::admission::resize(
            || host.build().client(|| {}),
            |client, fields| client.admit(0, "demo", &step(fields), 1).unwrap(),
            || {
                time(1);
                cfg.step_jobs = Some(4);
                host.adjust(&cfg).unwrap();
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
        pass.peak_at_us = Some(1);
        host.record("demo", "20261222-100000-aaaaaa", &pass);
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
                .free(&mut outgoing.state.lock().unwrap(), Duration::ZERO, false)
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
        test_pool(Ledger::open(dir).unwrap())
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
